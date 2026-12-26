//! A call's recording on its way to S3.
//!
//! While the call runs, its audio is compressed and stored in pieces of a few seconds, and nothing
//! of it is on the disk. When the call is over, all pieces are put together into one file, and
//! they are deleted once S3 has that file. A worker that dies therefore loses the seconds it had
//! not stored yet, and the one that takes the call over stores its own pieces after the earlier
//! ones.
//!
//! A piece is called `<run>-<worker>-<number>`. Each worker that records the call starts the next
//! run, so the names sort in the order of the audio, and two workers never write the same one. The
//! finished file's metadata says which pieces are in it, so finishing a recording twice, or once
//! more after a crash in the middle of it, neither loses nor repeats anything.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use futures_util::{StreamExt, TryStreamExt};
use tokio::{sync::mpsc, task::JoinHandle};

use crate::{
    audio::{Buffering, RECORD_RATE},
    compress::{self, Compressor, Packets},
    preroll, recorder,
    services::{Services, patiently},
};

/// How long audio stays here before it is compressed, because a pre-roll that arrives late is still
/// mixed into it. The earliest it can belong is as long before now as a track is held back for its
/// pre-roll, plus how far the mix may lag and then catch up meanwhile, plus the longest pre-roll.
const OPEN: Duration = Duration::from_secs(
    recorder::PREROLL_HOLD.as_secs()
        + Buffering::RECORDING.patience.as_secs()
        + preroll::MAX_DURATION.as_secs()
        + 1,
);
/// How much audio goes into a piece. With [`OPEN`], a worker that dies loses less than 30 seconds.
const PIECE: Duration = Duration::from_secs(4);
/// While the call runs nothing is given up: compressed audio is small enough to wait in memory.
const PATIENCE: Duration = Duration::from_secs(24 * 3600);
/// Pieces read at the same time when a recording is put together.
const READS: usize = 16;
/// Which pieces a finished file holds: `<run>-<worker>:<how many>`, separated by commas.
const INSIDE: &str = "ring-pieces";

/// The newest part of a recording, which can still change.
#[derive(Default)]
struct Window {
    samples: VecDeque<i16>,
    /// Samples that left it.
    closed: u64,
}

impl Window {
    /// Adds the next samples. Returns the oldest ones once nothing can change them any more and
    /// there are enough for a piece.
    fn write(&mut self, samples: &[i16]) -> Option<Vec<i16>> {
        self.samples.extend(samples);
        let (open, piece) = (length(OPEN), length(PIECE));
        (self.samples.len() >= open + piece).then(|| self.close(self.samples.len() - open))
    }

    fn close(&mut self, count: usize) -> Vec<i16> {
        self.closed += count as u64;
        self.samples.drain(..count).collect()
    }

    /// Mixes `samples` into what was already written, from sample `position` on.
    fn mix_at(&mut self, position: u64, samples: &[i16]) -> Result<()> {
        if position + samples.len() as u64 > self.closed + self.samples.len() as u64 {
            bail!("late audio runs past the end of the recording");
        }
        // Audio for a part that is already closed cannot come, see `OPEN`.
        let lost = usize::try_from(self.closed.saturating_sub(position))?.min(samples.len());
        if lost > 0 {
            tracing::warn!(samples = lost, "audio came too late for the recording");
        }
        let start = usize::try_from(position.saturating_sub(self.closed))?;
        for (mixed, late) in self.samples.range_mut(start..).zip(&samples[lost..]) {
            *mixed = mixed.saturating_add(*late);
        }
        Ok(())
    }
}

fn length(duration: Duration) -> usize {
    duration.as_secs() as usize * RECORD_RATE as usize
}

/// A recording while its call runs.
pub struct Recording {
    window: Window,
    closed: mpsc::UnboundedSender<Vec<i16>>,
    storing: JoinHandle<Result<()>>,
}

impl Recording {
    /// Starts this worker's part of the recording that will be stored under `key`.
    pub fn begin(services: Arc<Services>, key: &str, worker: &str) -> Self {
        let (closed, audio) = mpsc::unbounded_channel();
        Self {
            window: Window::default(),
            closed,
            storing: tokio::spawn(store(
                services,
                Place::of(key),
                worker.chars().take(8).collect(),
                audio,
            )),
        }
    }

    pub fn write(&mut self, samples: &[i16]) {
        if let Some(piece) = self.window.write(samples) {
            let _ = self.closed.send(piece);
        }
    }

    pub fn mix_at(&mut self, position: u64, samples: &[i16]) -> Result<()> {
        self.window.mix_at(position, samples)
    }

    /// Samples this worker recorded.
    pub fn samples(&self) -> u64 {
        self.window.closed + self.window.samples.len() as u64
    }

    /// Stores everything that is still here and returns when S3 has it.
    pub async fn close(mut self) -> Result<()> {
        let rest = self.window.close(self.window.samples.len());
        let _ = self.closed.send(rest);
        drop(self.closed);
        self.storing
            .await
            .context("storing the recording stopped")?
    }
}

/// Where a recording and its pieces are in the bucket.
#[derive(Clone, Debug, PartialEq)]
struct Place {
    file: String,
    pieces: String,
}

impl Place {
    /// `production/calls/<ringid>.m4a` has its pieces under `production/pieces/<ringid>/`. They are
    /// not next to it, because what is under `calls/` goes into the archive after a day.
    fn of(key: &str) -> Self {
        let (folder, name) = key.rsplit_once('/').unwrap_or(("", key));
        let parent = folder.rsplit_once('/').map(|(parent, _)| parent);
        let name = name.rsplit_once('.').map_or(name, |(name, _)| name);
        let pieces = match parent {
            Some(parent) => format!("{parent}/pieces/{name}/"),
            None => format!("pieces/{name}/"),
        };
        Self {
            file: file_key(key),
            pieces,
        }
    }
}

/// The key of the finished file: what ring-server asked for, which is a WAV only as long as it has
/// not heard from any worker.
pub fn file_key(key: &str) -> String {
    match key.strip_suffix(".wav") {
        Some(name) => format!("{name}.{}", compress::EXTENSION),
        None => key.to_owned(),
    }
}

/// A piece's run (with its worker) and its number.
fn parse(name: &str) -> Option<(&str, u32)> {
    let (run, number) = name.rsplit_once('-')?;
    Some((run, number.parse().ok()?))
}

/// Compresses audio as it is closed and stores it, a piece at a time and in order. What comes while
/// a piece is on its way goes into the next one.
async fn store(
    services: Arc<Services>,
    place: Place,
    worker: String,
    mut audio: mpsc::UnboundedReceiver<Vec<i16>>,
) -> Result<()> {
    services.bucket()?;
    let mut compressor = Some(Compressor::new()?);
    let mut packets = Packets::default();
    let mut number = 0;
    let first = async {
        let names = patiently(
            PATIENCE,
            "looking for an earlier part of the recording",
            || services.list(&place.pieces),
        )
        .await?;
        let last = names
            .iter()
            .filter_map(|stored| stored.key.strip_prefix(&place.pieces)?.split('-').next())
            .filter_map(|run| run.parse::<u32>().ok())
            .max();
        if last.is_some() {
            tracing::info!(pieces = names.len(), "continuing an interrupted recording");
        }
        anyhow::Ok(last.map_or(0, |last| last + 1))
    };
    // One thing at a time is on its way to S3: first the question which run this is, then pieces.
    let mut run = None;
    tokio::pin!(first);
    let mut upload: Option<std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send>>> = None;
    loop {
        if let (Some(run), None, false) = (run, &upload, packets.is_empty()) {
            let piece = std::mem::take(&mut packets).to_piece();
            let key = format!("{}{run:04}-{worker}-{number:06}", place.pieces);
            number += 1;
            let services = services.clone();
            upload = Some(Box::pin(async move {
                patiently(PATIENCE, "storing a piece of the recording", || {
                    services.put(&key, piece.clone(), "application/octet-stream")
                })
                .await
            }));
        }
        if compressor.is_none() && upload.is_none() && packets.is_empty() {
            return Ok(());
        }
        tokio::select! {
            found = &mut first, if run.is_none() => run = Some(found?),
            stored = async { upload.as_mut().expect("checked").await }, if upload.is_some() => {
                upload = None;
                stored?;
            }
            samples = audio.recv(), if compressor.is_some() => {
                let Some(mut working) = compressor.take() else { continue };
                let (next, left) = tokio::task::spawn_blocking(move || match samples {
                    Some(samples) => {
                        let next = working.push(&samples)?;
                        anyhow::Ok((next, Some(working)))
                    }
                    None => Ok((working.finish()?, None)),
                })
                .await
                .context("compressing stopped")??;
                packets.append(next);
                compressor = left;
            }
        }
    }
}

/// Puts a recording's pieces together under `key` and returns how long it plays, in milliseconds,
/// or None when nothing of it was ever stored. Call it once the call is over; after an error, it
/// can be called again.
pub async fn finish(services: &Services, key: &str) -> Result<Option<u64>> {
    let place = Place::of(key);
    loop {
        let names: Vec<String> = services
            .list(&place.pieces)
            .await?
            .into_iter()
            .map(|stored| stored.key)
            .collect();
        let (mut packets, mut inside, etag) = match services.get(&place.file).await? {
            Some(file) => (
                Packets::from_file(&file.bytes)
                    .with_context(|| format!("{} is not a recording", place.file))?,
                file.metadata
                    .get(INSIDE)
                    .map(|i| read(i))
                    .unwrap_or_default(),
                file.etag,
            ),
            None => (Packets::default(), BTreeMap::new(), None),
        };
        let (stored, new): (Vec<_>, Vec<_>) = names
            .iter()
            .filter_map(|key| Some((key, parse(key.strip_prefix(&place.pieces)?)?)))
            .partition(|(_, (run, number))| inside.get(*run).is_some_and(|count| number < count));
        if new.is_empty() {
            remove(services, stored.into_iter().map(|(key, _)| key)).await;
            return Ok((!packets.is_empty()).then(|| milliseconds(&packets)));
        }
        let keys: Vec<String> = new.iter().map(|(key, _)| (*key).clone()).collect();
        let contents: Vec<_> = futures_util::stream::iter(keys)
            .map(|key| async move { services.get(&key).await })
            .buffered(READS)
            .try_collect()
            .await?;
        if contents.iter().any(Option::is_none) {
            // Another worker finished this recording meanwhile: look again.
            continue;
        }
        let mut used = Vec::new();
        for ((key, (run, number)), piece) in new.into_iter().zip(contents.into_iter().flatten()) {
            let Some(piece) = Packets::from_piece(&piece.bytes) else {
                tracing::error!(%key, "a piece of a recording cannot be read; it is left out and kept");
                continue;
            };
            packets.append(piece);
            let count = inside.entry(run.to_owned()).or_default();
            *count = (*count).max(number + 1);
            used.push(key);
        }
        if used.is_empty() {
            bail!("no piece of the recording can be read");
        }
        let duration = milliseconds(&packets);
        let metadata = HashMap::from([(INSIDE.to_owned(), written(&inside))]);
        let file = packets.file()?;
        if !services
            .replace(&place.file, file, compress::MIME, metadata, etag)
            .await?
        {
            continue;
        }
        remove(
            services,
            used.into_iter()
                .chain(stored.into_iter().map(|(key, _)| key)),
        )
        .await;
        return Ok(Some(duration));
    }
}

fn milliseconds(packets: &Packets) -> u64 {
    packets.played() * 1000 / u64::from(RECORD_RATE)
}

fn read(inside: &str) -> BTreeMap<String, u32> {
    inside
        .split(',')
        .filter_map(|part| part.split_once(':'))
        .filter_map(|(run, count)| Some((run.to_owned(), count.parse().ok()?)))
        .collect()
}

fn written(inside: &BTreeMap<String, u32>) -> String {
    let parts: Vec<String> = inside
        .iter()
        .map(|(run, count)| format!("{run}:{count}"))
        .collect();
    parts.join(",")
}

/// Deletes pieces that are in the finished file. One that stays does no harm: the file says that it
/// holds it.
async fn remove(services: &Services, keys: impl Iterator<Item = &String>) {
    let keys: Vec<String> = keys.cloned().collect();
    futures_util::stream::iter(keys)
        .for_each_concurrent(READS, |key| async move {
            if let Err(e) = services.delete(&key).await {
                tracing::warn!(%key, "a stored piece was not deleted: {e:#}");
            }
        })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn late_audio_is_mixed_in_until_it_is_closed() {
        let mut window = Window::default();
        let second = RECORD_RATE as usize;
        let mut closed = vec![];
        // 40 seconds of 100, in steps of 20 ms.
        for _ in 0..40 * 50 {
            closed.extend(window.write(&vec![100; second / 50]).unwrap_or_default());
        }
        // The oldest that can still change is `OPEN` back; everything before has left.
        assert!(window.samples.len() >= length(OPEN));
        assert!(window.samples.len() < length(OPEN) + length(PIECE));
        assert_eq!(closed.len() + window.samples.len(), 40 * second);
        assert!(OPEN + PIECE < Duration::from_secs(28));

        let at = (40 * second - length(OPEN)) as u64;
        window.mix_at(at, &vec![11; second]).unwrap();
        // Louder than fits is cut, not wrapped.
        window.mix_at(39 * second as u64, &[i16::MAX; 5]).unwrap();
        // The part that is closed already is lost, the rest is not.
        let edge = window.closed;
        window.mix_at(edge - 2, &[1000; 4]).unwrap();
        assert!(window.mix_at(40 * second as u64 - 1, &[1, 1]).is_err());

        closed.extend(window.close(window.samples.len()));
        let edge = edge as usize;
        assert_eq!(closed[edge - 1..edge + 3], [100, 1100, 1100, 100]);
        let at = at as usize;
        assert_eq!(closed[at - 1..at + 1], [100, 111]);
        assert_eq!(closed[at + second - 1..at + second + 1], [111, 100]);
        assert_eq!(
            closed[39 * second..39 * second + 6],
            [i16::MAX, i16::MAX, i16::MAX, i16::MAX, i16::MAX, 100]
        );
    }

    #[test]
    fn pieces_are_not_where_the_archive_takes_them() {
        let place = Place::of("production/calls/ring_1.m4a");
        assert_eq!(place.file, "production/calls/ring_1.m4a");
        assert_eq!(place.pieces, "production/pieces/ring_1/");
        assert_eq!(Place::of("calls/ring_1.m4a").pieces, "pieces/ring_1/");
        assert_eq!(Place::of("p/recordings/r.wav").file, "p/recordings/r.m4a");
        assert_eq!(parse("0001-ab12cd34-000017"), Some(("0001-ab12cd34", 17)));
        let inside = BTreeMap::from([("0000-a".to_owned(), 3), ("0001-b".to_owned(), 1)]);
        assert_eq!(read(&written(&inside)), inside);
        assert!(read("").is_empty());
    }

    /// Ring's bucket on a test server, or None without `RING_TEST_S3_ENDPOINT`.
    fn bucket() -> Option<Arc<Services>> {
        let Ok(endpoint) = std::env::var("RING_TEST_S3_ENDPOINT") else {
            eprintln!(
                "skipped: RING_TEST_S3_ENDPOINT is not set, and this test needs an S3 server"
            );
            return None;
        };
        // SAFETY: every test sets the same values, before anything here reads them.
        unsafe {
            std::env::set_var("AWS_ENDPOINT_URL", endpoint);
            std::env::set_var("AWS_ACCESS_KEY_ID", "test");
            std::env::set_var("AWS_SECRET_ACCESS_KEY", "test");
        }
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        Some(Arc::new(Services::new(Arc::new(Config::for_tests()))))
    }

    fn tone(seconds: usize) -> Vec<i16> {
        (0..seconds * RECORD_RATE as usize)
            .map(|i| ((i as f64 * 0.03).sin() * 9000.0) as i16)
            .collect()
    }

    async fn names(services: &Services, key: &str) -> Vec<String> {
        let pieces = Place::of(key).pieces;
        let stored = services.list(&pieces).await.unwrap();
        stored
            .into_iter()
            .map(|s| s.key.strip_prefix(&pieces).unwrap().to_owned())
            .collect()
    }

    #[tokio::test]
    async fn a_recording_survives_its_worker() {
        let Some(services) = bucket() else { return };
        let key = format!("test/calls/{}.m4a", uuid::Uuid::new_v4());
        assert_eq!(finish(&services, &key).await.unwrap(), None);

        // The first worker dies after 60 seconds: what it had closed is there.
        let audio = tone(60);
        let mut first = Recording::begin(services.clone(), &key, "first-worker");
        for part in audio.chunks(960) {
            first.write(part);
        }
        let mut stored = vec![];
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let now = names(&services, &key).await;
            if !now.is_empty() && now == stored {
                break;
            }
            stored = now;
        }
        first.storing.abort();
        assert!(stored[0].starts_with("0000-first-wo-"), "{stored:?}");

        // The second one goes on, and is told that the call is over.
        let mut second = Recording::begin(services.clone(), &key, "second");
        for part in audio[..960_000].chunks(960) {
            second.write(part);
        }
        second.close().await.unwrap();
        let before = names(&services, &key).await;
        assert!(
            before.iter().any(|n| n.starts_with("0001-second-")),
            "{before:?}"
        );
        let duration = finish(&services, &key).await.unwrap().unwrap();
        assert!(
            (20_000 + 32_000..20_000 + 40_000).contains(&duration),
            "{duration}"
        );
        assert!(names(&services, &key).await.is_empty());
        let file = services.get(&key).await.unwrap().unwrap();
        assert_eq!(
            milliseconds(&Packets::from_file(&file.bytes).unwrap()),
            duration
        );

        // Asked again, it says the same and changes nothing.
        assert_eq!(finish(&services, &key).await.unwrap(), Some(duration));
        assert_eq!(services.get(&key).await.unwrap().unwrap().etag, file.etag);

        // A piece that is in the file already (its deletion was interrupted) is not added again,
        // and one that comes later is.
        let place = Place::of(&key);
        let piece = Compressor::new().unwrap().push(&tone(3)).unwrap();
        let old = format!("{}{}", place.pieces, before[0]);
        services.put(&old, piece.to_piece(), "x/y").await.unwrap();
        assert_eq!(finish(&services, &key).await.unwrap(), Some(duration));
        assert!(names(&services, &key).await.is_empty());
        let late = format!("{}0002-late-000000", place.pieces);
        services.put(&late, piece.to_piece(), "x/y").await.unwrap();
        let longer = finish(&services, &key).await.unwrap().unwrap();
        assert!(
            (duration + 2_700..duration + 3_100).contains(&longer),
            "{longer}"
        );
        assert!(names(&services, &key).await.is_empty());
        services.delete(&key).await.unwrap();
    }

    #[tokio::test]
    async fn somebody_elses_write_is_not_overwritten() {
        let Some(services) = bucket() else { return };
        let key = format!("test/replace/{}", uuid::Uuid::new_v4());
        let put = |bytes: &[u8], etag| {
            services.replace(&key, bytes.to_vec(), "x/y", HashMap::new(), etag)
        };
        assert!(put(b"one", None).await.unwrap());
        assert!(!put(b"two", None).await.unwrap());
        let etag = services.get(&key).await.unwrap().unwrap().etag;
        assert!(put(b"three", etag.clone()).await.unwrap());
        assert!(!put(b"four", etag).await.unwrap());
        assert_eq!(services.get(&key).await.unwrap().unwrap().bytes, b"three");
        services.delete(&key).await.unwrap();
        assert!(services.get(&key).await.unwrap().is_none());
    }
}
