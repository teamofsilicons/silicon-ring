//! What Ring stores: speech as Opus in an MP4 file (`.m4a`), about a fiftieth of the WAV it is
//! made from. The codec is the calls' own, and browsers, Apple's players, Android and GStreamer
//! all play it in this container.

use std::{
    collections::VecDeque,
    fs::File,
    io::{BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};

use crate::{
    audio::{RECORD_RATE, TICK, WavWriter},
    codec::{Decoder, Encoder, Vad},
};

pub const MIME: &str = "audio/mp4";
pub const EXTENSION: &str = "m4a";

/// While someone speaks. Everyone on a call shares one mono track.
const BITRATE: i32 = 24_000;
/// While nobody does: the least that keeps a room's noise sounding like itself. Opus's own way to
/// skip silence (DTX) is no option: ffmpeg's decoder, which many players use, answers it with a
/// loud burst after each pause, and the first sound of a word comes out dull.
const QUIET_BITRATE: i32 = 10_000;
/// Packets on either side of speech that get the full bitrate, for its first and last sounds.
const MARGIN: usize = 2;
/// The slowest, smallest setting: this runs once per recording, off the calls' threads.
const COMPLEXITY: i32 = 10;
/// 60 ms, the longest Opus frame, so the fewest packets to describe.
const FRAME: usize = RECORD_RATE as usize * 60 / 1000;
const VAD_FRAME: usize = (RECORD_RATE as u128 * TICK.as_millis() / 1000) as usize;
/// Packets per chunk of the file: a player finds its place to within three seconds from the
/// index alone.
const CHUNK: usize = 50;
/// A decoder needs 80 ms before the point it seeks to.
const ROLL_PACKETS: i16 = 2;
/// Samples on either side that a sample between two others is worked out from. Enough to keep
/// speech clean up to 7 kHz of a 16 kHz recording.
const REACH: usize = 16;

/// Compresses a WAV written by [`crate::audio`] into an `.m4a` beside it and returns its path.
/// Blocking, and a minute of audio takes tens of milliseconds: run it on a blocking thread.
pub fn wav_file(wav: &Path) -> Result<PathBuf> {
    lower_priority();
    let out = wav.with_extension(EXTENSION);
    let (times, pcm) = open_wav(wav)?;
    let mut frames = Frames::new(pcm, times)?;
    let mut encoder = Encoder::new(BITRATE, COMPLEXITY)?;
    let skip = encoder.lookahead()?;
    let mut packets = Packets::default();
    let mut ahead = VecDeque::with_capacity(MARGIN + 1);
    let mut quiet = 0;
    let mut bitrate = BITRATE;
    loop {
        while ahead.len() <= MARGIN
            && let Some(frame) = frames.next()?
        {
            ahead.push_back(frame);
        }
        let speech = ahead.iter().any(|(_, speech)| *speech);
        // The encoder is `skip` samples behind, so the last words may need one more frame.
        let (frame, _) = match ahead.pop_front() {
            Some(frame) => frame,
            None if packets.samples() < frames.samples + skip as u64 => (vec![0; FRAME], false),
            None => break,
        };
        quiet = if speech { 0 } else { quiet + 1 };
        let wanted = if quiet > MARGIN {
            QUIET_BITRATE
        } else {
            BITRATE
        };
        if wanted != bitrate {
            encoder.set_bitrate(wanted)?;
            bitrate = wanted;
        }
        packets.push(encoder.encode(&frame)?);
    }
    let samples = frames.samples;
    if samples == 0 {
        bail!("{} holds no audio", wav.display());
    }
    let mut file = BufWriter::new(
        File::create(&out).with_context(|| format!("cannot create {}", out.display()))?,
    );
    file.write_all(&packets.header(samples, skip)?)?;
    file.write_all(&packets.data)?;
    file.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    Ok(out)
}

/// The packets' worth of audio in a WAV, at [`RECORD_RATE`]. The first recordings were 16 kHz and
/// synthesised voicemail is 24 kHz: the samples missing between theirs are worked out with a
/// windowed sinc, which adds no sound that was not there.
struct Frames<R> {
    pcm: R,
    /// What each sample around a new one counts for, for every new sample from one read to the
    /// next. The first of these is the read sample itself.
    weights: Vec<[f32; 2 * REACH]>,
    /// Samples read and still needed: `REACH - 1` that were played, then those to play.
    window: Vec<i16>,
    /// Samples played, at [`RECORD_RATE`].
    samples: u64,
    vad: Vad,
}

impl<R: Read> Frames<R> {
    fn new(pcm: R, times: usize) -> Result<Self> {
        let weights = (0..times)
            .map(|step| {
                let mut weights = [0.0; 2 * REACH];
                for (i, weight) in weights.iter_mut().enumerate() {
                    let away = i as f32 - (REACH - 1) as f32 - step as f32 / times as f32;
                    let x = std::f32::consts::PI * away;
                    let sinc = if away == 0.0 { 1.0 } else { x.sin() / x };
                    *weight = sinc * (x / (2 * REACH) as f32).cos().powi(2);
                }
                let sum: f32 = weights.iter().sum();
                weights.map(|weight| weight / sum)
            })
            .collect();
        Ok(Self {
            pcm,
            weights,
            window: vec![0; REACH - 1],
            samples: 0,
            vad: Vad::new()?,
        })
    }

    /// The next frame, filled up with silence at the end, and whether someone speaks in it.
    fn next(&mut self) -> Result<Option<(Vec<i16>, bool)>> {
        let times = self.weights.len();
        let full = REACH - 1 + FRAME / times + REACH;
        let mut bytes = vec![0u8; (full - self.window.len()) * 2];
        let read = read_full(&mut self.pcm, &mut bytes)? / 2 * 2;
        let pairs = bytes[..read].as_chunks::<2>().0;
        self.window
            .extend(pairs.iter().map(|pair| i16::from_le_bytes(*pair)));
        let held = self.window.len();
        let play = (held - (REACH - 1)).min(FRAME / times);
        if play == 0 {
            return Ok(None);
        }
        let mut frame = Vec::with_capacity(FRAME);
        if times == 1 {
            frame.extend_from_slice(&self.window[REACH - 1..][..play]);
        } else {
            self.window.resize(full, 0);
            for around in self.window.windows(2 * REACH).take(play) {
                for weights in &self.weights {
                    let sum: f32 = around.iter().zip(weights).map(|(s, w)| *s as f32 * w).sum();
                    frame.push(sum.round() as i16);
                }
            }
            self.window.truncate(held);
        }
        self.window.drain(..play);
        self.samples += frame.len() as u64;
        frame.resize(FRAME, 0);
        let mut speech = false;
        for tick in frame.as_chunks::<VAD_FRAME>().0 {
            speech |= self.vad.speech(tick);
        }
        Ok(Some((frame, speech)))
    }
}

/// Turns a file made by [`wav_file`] back into a WAV at `wav`, for players that know no Opus.
/// Returns how long it plays, in milliseconds. Blocking, like [`wav_file`].
pub fn to_wav(compressed: &Path, wav: &Path) -> Result<u64> {
    lower_priority();
    let file = std::fs::read(compressed)
        .with_context(|| format!("cannot read {}", compressed.display()))?;
    let stored = Stored::parse(&file)
        .with_context(|| format!("{} is not a stored recording", compressed.display()))?;
    let mut decoder = Decoder::new()?;
    let mut out = WavWriter::create(wav, RECORD_RATE)?;
    let mut skip = stored.skip;
    let mut left = stored.samples;
    let mut at = 0;
    for size in stored.sizes {
        let packet = stored
            .data
            .get(at..at + size)
            .context("the recording is cut short")?;
        at += size;
        let decoded = decoder.decode(packet)?;
        let from = skip.min(decoded.len());
        skip -= from;
        let take = left.min(decoded.len() - from);
        left -= take;
        out.write(&decoded[from..from + take])?;
    }
    if left > 0 {
        bail!("the recording ends early");
    }
    Ok(out.finish()?.1)
}

/// The parts of a stored file that decoding needs.
struct Stored<'a> {
    samples: usize,
    skip: usize,
    sizes: Vec<usize>,
    data: &'a [u8],
}

impl<'a> Stored<'a> {
    fn parse(file: &'a [u8]) -> Option<Self> {
        let word = |b: &[u8], at: usize| {
            Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize)
        };
        let moov = child(file, b"moov")?;
        let samples = word(child(moov, b"mvhd")?, 16)?;
        let mut stbl = moov;
        for kind in [b"trak", b"mdia", b"minf", b"stbl"] {
            stbl = child(stbl, kind)?;
        }
        let stsz = child(stbl, b"stsz")?;
        let sizes = (0..word(stsz, 8)?)
            .map(|i| word(stsz, 12 + i * 4))
            .collect::<Option<Vec<_>>>()?;
        // stsd: version and flags, the count, then the entry: its header and 28 bytes of its own.
        let entry = child(stbl, b"stsd")?.get(8..)?;
        let dops = child(child(entry, b"Opus")?.get(28..)?, b"dOps")?;
        Some(Self {
            samples,
            skip: u16::from_be_bytes(dops.get(2..4)?.try_into().ok()?) as usize,
            sizes,
            data: child(file, b"mdat")?,
        })
    }
}

/// The contents of the first box of `kind` directly inside `boxes`.
fn child<'a>(mut boxes: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    while boxes.len() >= 8 {
        let size = u32::from_be_bytes(boxes[..4].try_into().ok()?) as usize;
        let body = boxes.get(8..size)?;
        if &boxes[4..8] == kind {
            return Some(body);
        }
        boxes = &boxes[size..];
    }
    None
}

/// The bytes of audio in a WAV once it is at [`RECORD_RATE`], which its compressed copy must play.
pub fn full_length(wav: &Path) -> Result<u64> {
    let (times, _) = open_wav(wav)?;
    Ok((std::fs::metadata(wav)?.len() - 44) / 2 * 2 * times as u64)
}

/// How many times [`RECORD_RATE`] is the rate of a WAV this service wrote, and its samples. The
/// length comes from the file, not its header, so a recording past WAV's 4 GB limit is still
/// compressed whole.
fn open_wav(path: &Path) -> Result<(usize, impl Read)> {
    let mut file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let mut header = [0u8; 44];
    file.read_exact(&mut header)
        .with_context(|| format!("{} is not a recording", path.display()))?;
    let mono_16_bit = header[20..24] == [1, 0, 1, 0] && header[34..36] == [16, 0];
    if &header[0..4] != b"RIFF" || &header[36..40] != b"data" || !mono_16_bit {
        bail!("{} is not a recording", path.display());
    }
    let rate = u32::from_le_bytes(header[24..28].try_into()?);
    let times = match RECORD_RATE.checked_div(rate) {
        Some(n) if n > 0 && rate * n == RECORD_RATE => n as usize,
        _ => bail!("cannot compress {rate} Hz audio"),
    };
    Ok((times, BufReader::with_capacity(1 << 16, file)))
}

fn read_full(from: &mut impl Read, into: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < into.len() {
        match from.read(&mut into[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

/// Calls in progress come first: on Linux priorities are per thread, and this one is lowered.
fn lower_priority() {
    #[cfg(target_os = "linux")]
    {
        unsafe extern "C" {
            fn setpriority(which: u32, who: u32, priority: i32) -> i32;
        }
        // SAFETY: a plain system call; `PRIO_PROCESS` with 0 is the calling thread. Failing
        // leaves the priority as it was.
        unsafe { setpriority(0, 0, 19) };
    }
}

/// Encoded packets, and the MP4 (ISO 14496-12, Opus in ISOBMFF) that describes them.
#[derive(Default)]
struct Packets {
    data: Vec<u8>,
    sizes: Vec<u32>,
}

impl Packets {
    fn push(&mut self, packet: &[u8]) {
        self.data.extend_from_slice(packet);
        self.sizes.push(packet.len() as u32);
    }

    /// Samples the packets decode to.
    fn samples(&self) -> u64 {
        (self.sizes.len() * FRAME) as u64
    }

    /// Everything before the audio, index first, so playing can start before the whole file has
    /// arrived.
    fn header(&self, samples: u64, skip: u16) -> Result<Vec<u8>> {
        let ftyp = boxed(b"ftyp", &[b"M4A \0\0\0\0M4A mp42isom"]);
        // The index holds file offsets, and its own length does not depend on them.
        let length = ftyp.len() + self.moov(samples, skip, 0)?.len() + 8;
        let mut out = ftyp;
        out.extend(self.moov(samples, skip, u32::try_from(length)?)?);
        let size = u32::try_from(self.data.len() + 8).context("the recording is too long")?;
        out.extend(size.to_be_bytes());
        out.extend(b"mdat");
        Ok(out)
    }

    fn moov(&self, samples: u64, skip: u16, data_at: u32) -> Result<Vec<u8>> {
        let rate = RECORD_RATE.to_be_bytes();
        let count = u32::try_from(self.sizes.len())?.to_be_bytes();
        let decoded = u32::try_from(self.samples())
            .context("the recording is too long")?
            .to_be_bytes();
        let played = u32::try_from(samples)
            .context("the recording is too long")?
            .to_be_bytes();
        let matrix: Vec<u8> = [0x10000u32, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000]
            .iter()
            .flat_map(|v| v.to_be_bytes())
            .collect();

        let mvhd = full(
            b"mvhd",
            0,
            &[
                &[0; 8],
                &rate,
                &played,
                &0x10000u32.to_be_bytes(),
                &[1, 0],
                &[0; 10],
                &matrix,
                &[0; 24],
                &2u32.to_be_bytes(),
            ],
        );
        let tkhd = full(
            b"tkhd",
            3, // enabled, in the movie
            &[
                &[0; 8],
                &1u32.to_be_bytes(),
                &[0; 4],
                &played,
                &[0; 12],
                &[1, 0, 0, 0],
                &matrix,
                &[0; 8],
            ],
        );
        // Plays exactly what was recorded: not the encoder's lead-in, nor the last frame's filling.
        let elst = full(
            b"elst",
            0,
            &[
                &1u32.to_be_bytes(),
                &played,
                &u32::from(skip).to_be_bytes(),
                &0x10000u32.to_be_bytes(),
            ],
        );
        let mdhd = full(b"mdhd", 0, &[&[0; 8], &rate, &decoded, &[0x55, 0xC4, 0, 0]]);
        let hdlr = full(b"hdlr", 0, &[&[0; 4], b"soun", &[0; 12], b"Ring\0"]);
        let dops = boxed(
            b"dOps",
            &[&[0, 1], &skip.to_be_bytes(), &rate, &[0, 0], &[0]],
        );
        let entry = boxed(
            b"Opus",
            &[
                &[0, 0, 0, 0, 0, 0, 0, 1],
                &[0; 8],
                &[0, 1, 0, 16, 0, 0, 0, 0],
                &(RECORD_RATE << 16).to_be_bytes(),
                &dops,
            ],
        );
        let stsd = full(b"stsd", 0, &[&1u32.to_be_bytes(), &entry]);
        let stts = full(
            b"stts",
            0,
            &[&1u32.to_be_bytes(), &count, &(FRAME as u32).to_be_bytes()],
        );
        let sizes: Vec<u8> = self.sizes.iter().flat_map(|s| s.to_be_bytes()).collect();
        let stsz = full(b"stsz", 0, &[&[0; 4], &count, &sizes]);
        let stbl = boxed(
            b"stbl",
            &[
                &stsd,
                &stts,
                &self.chunk_lengths(),
                &stsz,
                &self.chunk_offsets(data_at),
                &full(
                    b"sgpd",
                    1 << 24,
                    &[
                        b"roll",
                        &2u32.to_be_bytes(),
                        &1u32.to_be_bytes(),
                        &(-ROLL_PACKETS).to_be_bytes(),
                    ],
                ),
                &full(
                    b"sbgp",
                    0,
                    &[b"roll", &1u32.to_be_bytes(), &count, &1u32.to_be_bytes()],
                ),
            ],
        );
        let dref = full(b"dref", 0, &[&1u32.to_be_bytes(), &full(b"url ", 1, &[])]);
        let minf = boxed(
            b"minf",
            &[
                &full(b"smhd", 0, &[&[0; 4]]),
                &boxed(b"dinf", &[&dref]),
                &stbl,
            ],
        );
        let mdia = boxed(b"mdia", &[&mdhd, &hdlr, &minf]);
        let trak = boxed(b"trak", &[&tkhd, &boxed(b"edts", &[&elst]), &mdia]);
        Ok(boxed(b"moov", &[&mvhd, &trak]))
    }

    fn chunk_lengths(&self) -> Vec<u8> {
        let (whole, rest) = (self.sizes.len() / CHUNK, self.sizes.len() % CHUNK);
        let mut runs: Vec<[u32; 3]> = Vec::new();
        if whole > 0 {
            runs.push([1, CHUNK as u32, 1]);
        }
        if rest > 0 {
            runs.push([whole as u32 + 1, rest as u32, 1]);
        }
        let body: Vec<u8> = runs
            .iter()
            .flatten()
            .flat_map(|v| v.to_be_bytes())
            .collect();
        full(b"stsc", 0, &[&(runs.len() as u32).to_be_bytes(), &body])
    }

    fn chunk_offsets(&self, data_at: u32) -> Vec<u8> {
        let mut at = data_at;
        let mut body = Vec::new();
        let mut chunks = 0u32;
        for chunk in self.sizes.chunks(CHUNK) {
            body.extend(at.to_be_bytes());
            at = at.wrapping_add(chunk.iter().sum());
            chunks += 1;
        }
        full(b"stco", 0, &[&chunks.to_be_bytes(), &body])
    }
}

fn boxed(kind: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
    let length = 8 + parts.iter().map(|p| p.len()).sum::<usize>();
    let mut out = Vec::with_capacity(length);
    out.extend((length as u32).to_be_bytes());
    out.extend(kind);
    parts.iter().for_each(|p| out.extend(*p));
    out
}

/// A box with a version (the top byte of `flags`) and flags.
fn full(kind: &[u8; 4], flags: u32, parts: &[&[u8]]) -> Vec<u8> {
    let flags = flags.to_be_bytes();
    let mut all: Vec<&[u8]> = vec![&flags];
    all.extend(parts);
    boxed(kind, &all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio;

    fn tone(rate: u32, seconds: f64) -> Vec<i16> {
        (0..(rate as f64 * seconds) as usize)
            .map(|i| {
                let t = i as f64 / rate as f64;
                ((t * 220.0 * std::f64::consts::TAU).sin() * 9000.0) as i16
            })
            .collect()
    }

    fn compress(name: &str, samples: &[i16], rate: u32) -> Vec<u8> {
        let dir = std::env::temp_dir().join(format!("ring-compress-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("a.wav");
        std::fs::write(&wav, audio::wav_bytes(samples, rate)).unwrap();
        let out = std::fs::read(wav_file(&wav).unwrap()).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        out
    }

    fn after<'a>(file: &'a [u8], kind: &[u8; 4]) -> &'a [u8] {
        let at = file.windows(4).position(|w| w == kind).unwrap();
        &file[at + 4..]
    }

    fn word(bytes: &[u8]) -> u32 {
        u32::from_be_bytes(bytes[..4].try_into().unwrap())
    }

    #[test]
    fn a_recording_keeps_its_length_and_shrinks() {
        let samples = tone(48_000, 10.01);
        let file = compress("length", &samples, 48_000);
        // mvhd: version and flags, two dates, the timescale, the duration.
        assert_eq!(word(&after(&file, b"mvhd")[12..]), 48_000);
        assert_eq!(word(&after(&file, b"mvhd")[16..]) as usize, samples.len());
        assert!(file.len() * 20 < samples.len() * 2, "{} bytes", file.len());
    }

    #[test]
    fn synthesised_speech_at_half_the_rate_keeps_its_length() {
        let file = compress("half", &tone(24_000, 2.0), 24_000);
        assert_eq!(word(&after(&file, b"mvhd")[16..]), 96_000);
    }

    /// The strength of one pitch in some audio.
    fn strength(samples: &[i16], hz: f64) -> f64 {
        let (mut re, mut im) = (0.0, 0.0);
        for (i, s) in samples.iter().enumerate() {
            let turn = std::f64::consts::TAU * hz * i as f64 / RECORD_RATE as f64;
            re += *s as f64 * turn.cos();
            im += *s as f64 * turn.sin();
        }
        2.0 * re.hypot(im) / samples.len() as f64
    }

    #[test]
    fn a_lower_rate_is_raised_without_new_sounds() {
        for (rate, hz) in [(16_000u32, 6_000.0), (24_000, 9_000.0)] {
            let samples: Vec<u8> = (0..rate)
                .map(|i| (std::f64::consts::TAU * hz * i as f64 / rate as f64).sin() * 10_000.0)
                .flat_map(|s| (s as i16).to_le_bytes())
                .collect();
            let times = (RECORD_RATE / rate) as usize;
            let mut frames = Frames::new(&samples[..], times).unwrap();
            let mut played = vec![];
            while let Some((frame, _)) = frames.next().unwrap() {
                played.extend(frame);
            }
            assert_eq!(frames.samples, RECORD_RATE as u64);
            let middle = &played[4_800..43_200];
            let kept = strength(middle, hz);
            assert!((9_700.0..10_300.0).contains(&kept), "{rate}: {kept}");
            let mirrored = strength(middle, rate as f64 - hz);
            assert!(mirrored < 50.0, "{rate}: {mirrored}");
        }
    }

    #[test]
    fn full_rate_audio_is_left_as_it_is() {
        let samples = tone(RECORD_RATE, 0.5);
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut frames = Frames::new(&bytes[..], 1).unwrap();
        let mut played = vec![];
        while let Some((frame, _)) = frames.next().unwrap() {
            played.extend(frame);
        }
        assert_eq!(played[..samples.len()], samples);
        assert!(played[samples.len()..].iter().all(|s| *s == 0));
    }

    #[test]
    fn the_index_points_at_the_audio() {
        let file = compress("index", &tone(48_000, 7.0), 48_000);
        let sizes = after(&file, b"stsz");
        let packets = word(&sizes[8..]) as usize;
        let total: u32 = (0..packets).map(|i| word(&sizes[12 + i * 4..])).sum();
        let data_at = file.windows(4).position(|w| w == b"mdat").unwrap() + 4;
        let offsets = after(&file, b"stco");
        assert_eq!(word(&offsets[8..]) as usize, data_at);
        assert_eq!(word(&offsets[4..]) as usize, packets.div_ceil(CHUNK));
        assert_eq!(file.len() - data_at, total as usize);
        // The last words are in the file: the packets cover the audio and the encoder's delay.
        let skip = u16::from_be_bytes(after(&file, b"dOps")[2..4].try_into().unwrap());
        assert!(packets * FRAME >= 7 * 48_000 + skip as usize);
    }

    #[test]
    fn it_plays_back_what_was_recorded_where_it_was() {
        // A tone that starts and stops, so a shift or a lost end would show.
        let mut samples = vec![0i16; 48_000];
        samples.extend(tone(48_000, 1.5));
        samples.extend(vec![0i16; 24_123]);
        samples.extend(tone(48_000, 0.5));
        let dir = std::env::temp_dir().join(format!("ring-compress-{}-back", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("a.wav");
        std::fs::write(&wav, audio::wav_bytes(&samples, 48_000)).unwrap();
        let back = dir.join("b.wav");
        to_wav(&wav_file(&wav).unwrap(), &back).unwrap();
        let (rate, decoded) = audio::parse_wav(&std::fs::read(&back).unwrap()).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((rate, decoded.len()), (48_000, samples.len()));
        let energy =
            |s: &[i16]| s.iter().map(|&v| (v as f64).powi(2)).sum::<f64>() / s.len() as f64;
        for (i, (a, b)) in samples.chunks(4_800).zip(decoded.chunks(4_800)).enumerate() {
            let (a, b) = (energy(a).sqrt(), energy(b).sqrt());
            assert!((a - b).abs() < 1_500.0, "block {i}: {a:.0} became {b:.0}");
        }
    }

    #[test]
    fn a_damaged_file_is_refused() {
        let file = compress("damaged", &tone(48_000, 1.0), 48_000);
        let dir = std::env::temp_dir().join(format!("ring-compress-{}-bad", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for length in [0, 6, 40, file.len() / 2, file.len() - 3] {
            let cut = dir.join("cut.m4a");
            std::fs::write(&cut, &file[..length]).unwrap();
            assert!(
                to_wav(&cut, &dir.join("cut.wav")).is_err(),
                "{length} bytes"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn silence_costs_less_than_speech() {
        let file = compress("silence", &vec![0; 48_000 * 60], 48_000);
        assert!(file.len() < 70_000, "{} bytes a minute", file.len());
    }

    #[test]
    fn an_empty_recording_is_refused() {
        let dir = std::env::temp_dir().join(format!("ring-compress-{}-none", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("a.wav");
        std::fs::write(&wav, audio::wav_bytes(&[], 48_000)).unwrap();
        assert!(wav_file(&wav).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
