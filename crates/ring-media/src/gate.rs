//! What of a carbon's microphone is sent to speech-to-text: their speech, with some of what
//! surrounds it, as Opus. Deepgram charges for the audio it is sent, and on a call each person
//! is quiet, or muted, for most of it.

use std::{collections::VecDeque, time::Duration};

use anyhow::Result;

use crate::{
    audio::{RECORD_RATE, TICK},
    codec::{Encoder, Vad},
    stt::Chunk,
};

/// Well above what the call itself uses, so encoding once more costs the words nothing.
const BITRATE: i32 = 48_000;
/// Enough for a live stream on a small host.
const COMPLEXITY: i32 = 5;
/// The frames both the detector and Deepgram get.
const FRAME: usize = (RECORD_RATE as u128 * TICK.as_millis() / 1000) as usize;
/// Sent from before the first frame with speech in it, so a soft first sound is not lost.
const LEAD: usize = frames(Duration::from_millis(500));
/// Quiet after speech that is still sent: pauses between words and sentences stay as they were.
pub const HANG: Duration = Duration::from_millis(1500);
const HANG_FRAMES: usize = frames(HANG);

const fn frames(time: Duration) -> usize {
    (time.as_millis() / TICK.as_millis()) as usize
}

/// One thing to send.
#[derive(Debug, PartialEq)]
pub enum Send {
    /// An Opus packet of 20 ms.
    Audio(Vec<u8>),
    /// The speaker went quiet: whatever was sent can be finished now.
    Pause,
}

pub struct Gate {
    vad: Vad,
    encoder: Encoder,
    /// Samples that do not fill a frame yet, and where on the call's timeline they start.
    partial: Vec<i16>,
    partial_at: i64,
    /// The latest frames not sent, oldest first, with their positions.
    lead: VecDeque<(i64, Vec<i16>)>,
    /// Frames without speech since the last one with it; `None` while nothing is being sent.
    quiet: Option<usize>,
    timeline: Timeline,
}

impl Gate {
    pub fn new() -> Result<Self> {
        Ok(Self {
            vad: Vad::new()?,
            encoder: Encoder::new(BITRATE, COMPLEXITY)?,
            partial: Vec::with_capacity(FRAME),
            partial_at: 0,
            lead: VecDeque::with_capacity(LEAD + 1),
            quiet: None,
            timeline: Timeline::default(),
        })
    }

    /// A new connection, whose times start at zero again.
    pub fn restart(&mut self) {
        self.timeline = Timeline::default();
    }

    pub fn timeline(&self) -> &Timeline {
        &self.timeline
    }

    /// Takes the next audio of the call and adds what is to be sent of it to `out`.
    pub fn push(&mut self, chunk: &Chunk, out: &mut Vec<Send>) -> Result<()> {
        let mut at = chunk.position_ms;
        let mut samples = chunk.samples.as_slice();
        while !samples.is_empty() {
            if self.partial.is_empty() {
                self.partial_at = at;
            }
            let take = (FRAME - self.partial.len()).min(samples.len());
            let (now, rest) = samples.split_at(take);
            self.partial.extend_from_slice(now);
            samples = rest;
            at += (take * 1000 / RECORD_RATE as usize) as i64;
            if self.partial.len() == FRAME {
                let frame = std::mem::replace(&mut self.partial, Vec::with_capacity(FRAME));
                self.frame(self.partial_at, frame, out)?;
            }
        }
        Ok(())
    }

    fn frame(&mut self, at: i64, frame: Vec<i16>, out: &mut Vec<Send>) -> Result<()> {
        let speech = self.vad.speech(&frame);
        if let Some(quiet) = &mut self.quiet {
            *quiet = if speech { 0 } else { *quiet + 1 };
            let ended = *quiet >= HANG_FRAMES;
            self.send(at, &frame, out)?;
            if ended {
                self.quiet = None;
                out.push(Send::Pause);
            }
            return Ok(());
        }
        self.lead.push_back((at, frame));
        if speech {
            self.quiet = Some(0);
            while let Some((at, frame)) = self.lead.pop_front() {
                self.send(at, &frame, out)?;
            }
        } else if self.lead.len() > LEAD {
            self.lead.pop_front();
        }
        Ok(())
    }

    fn send(&mut self, at: i64, frame: &[i16], out: &mut Vec<Send>) -> Result<()> {
        out.push(Send::Audio(self.encoder.encode(frame)?.to_vec()));
        self.timeline.sent(at);
        Ok(())
    }
}

/// Where on the call the audio that was sent belongs. Deepgram counts only what it received.
#[derive(Default)]
pub struct Timeline {
    sent_ms: i64,
    /// Where each unbroken stretch starts: in what was sent, and on the call.
    stretches: Vec<(i64, i64)>,
}

impl Timeline {
    fn sent(&mut self, at: i64) {
        let unbroken = self
            .stretches
            .last()
            .is_some_and(|(sent, call)| (call + self.sent_ms - sent - at).abs() <= 1);
        if !unbroken {
            self.stretches.push((self.sent_ms, at));
        }
        self.sent_ms += TICK.as_millis() as i64;
    }

    /// Milliseconds of audio sent.
    pub fn sent_ms(&self) -> i64 {
        self.sent_ms
    }

    /// The place on the call of a moment in what was sent.
    pub fn position(&self, sent_ms: i64) -> i64 {
        let after = self.stretches.partition_point(|(sent, _)| *sent <= sent_ms);
        match self.stretches.get(after.saturating_sub(1)) {
            Some((sent, call)) => call + sent_ms - sent,
            None => sent_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Something the detector takes for a voice: a buzz with a voice's pitch and formants.
    fn voice(ms: usize) -> Vec<i16> {
        (0..ms * 48)
            .map(|i| {
                let t = i as f64 / 48_000.0;
                let swell = 0.6 + 0.4 * (t * 4.0 * std::f64::consts::TAU).sin();
                let sum: f64 = (1..=24)
                    .map(|h| {
                        let f = 140.0 * h as f64;
                        let gain = (-((f - 600.0) / 500.0).powi(2)).exp()
                            + 0.5 * (-((f - 1700.0) / 600.0).powi(2)).exp();
                        gain * (t * f * std::f64::consts::TAU).sin()
                    })
                    .sum();
                (sum * swell * 3000.0).clamp(-30_000.0, 30_000.0) as i16
            })
            .collect()
    }

    /// Runs `samples` through in the uneven pieces the mixer delivers.
    fn run(gate: &mut Gate, start_ms: i64, samples: &[i16]) -> Vec<Send> {
        let mut out = Vec::new();
        let mut at = 0;
        for size in [960, 1440, 480, 1920].into_iter().cycle() {
            let piece = &samples[at..(at + size).min(samples.len())];
            let chunk = Chunk {
                position_ms: start_ms + (at / 48) as i64,
                samples: piece.to_vec(),
            };
            gate.push(&chunk, &mut out).unwrap();
            at += piece.len();
            if at == samples.len() {
                return out;
            }
        }
        unreachable!()
    }

    fn audio_ms(sent: &[Send]) -> usize {
        sent.iter().filter(|s| matches!(s, Send::Audio(_))).count() * 20
    }

    #[test]
    fn a_muted_microphone_sends_nothing() {
        let mut gate = Gate::new().unwrap();
        assert_eq!(run(&mut gate, 0, &vec![0; 48_000 * 60]), []);
    }

    #[test]
    fn speech_is_sent_whole_with_what_surrounds_it() {
        let mut gate = Gate::new().unwrap();
        let mut call = vec![0i16; 48_000 * 10];
        call.extend(voice(2_000));
        call.extend(vec![0i16; 48_000 * 10]);
        let sent = run(&mut gate, 0, &call);
        // The speech, half a second before it and a second and a half after.
        let ms = audio_ms(&sent);
        assert!((3_900..=4_300).contains(&ms), "{ms} ms sent");
        assert_eq!(sent.last(), Some(&Send::Pause));
        assert!(gate.quiet.is_none());
        let start = gate.timeline().position(0);
        assert!((9_400..=9_600).contains(&start), "starts at {start} ms");
    }

    #[test]
    fn a_pause_for_breath_is_not_cut() {
        let mut gate = Gate::new().unwrap();
        let mut call = voice(1_000);
        call.extend(vec![0i16; 48_000]);
        call.extend(voice(1_000));
        let sent = run(&mut gate, 0, &call);
        assert_eq!(audio_ms(&sent), 3_000);
        assert!(!sent.contains(&Send::Pause));
    }

    #[test]
    fn words_after_a_gap_keep_their_place_on_the_call() {
        let mut gate = Gate::new().unwrap();
        let mut call = voice(1_000);
        call.extend(vec![0i16; 48_000 * 20]);
        call.extend(voice(1_000));
        run(&mut gate, 5_000, &call);
        let timeline = gate.timeline();
        assert_eq!(timeline.position(400), 5_400);
        // The second stretch was sent right after the first one's 2.5 s.
        let second = timeline.position(timeline.sent_ms() - 500);
        assert!((26_400..=26_600).contains(&second), "{second}");
    }

    #[test]
    fn a_new_connection_counts_from_zero() {
        let mut gate = Gate::new().unwrap();
        run(&mut gate, 0, &voice(1_000));
        gate.restart();
        run(&mut gate, 1_000, &voice(1_000));
        assert_eq!(gate.timeline().position(0), 1_000);
    }
}
