//! Voicemail: the player (`ring:voicemail`) that greets a carbon caller, beeps and records them,
//! and the synthesis of a silicon's text message in its own voice.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use anyhow::{Result, bail};
use ring_proto::internal::FromMedia;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    audio::{self, Buffering, Clock, Feeds, LIVE_RATE, RECORD_RATE, WavWriter},
    live,
    recorder::file_name,
    room::{self, Change, Voice},
    services::{PATIENCE, patiently},
    stt,
    supervisor::Supervisor,
};

pub struct Params {
    pub ringid: String,
    pub voicemail_id: String,
    pub caller_identity: String,
    pub greeting_text: String,
    pub voice: String,
    pub max_seconds: u64,
    pub token: String,
    pub s3_key: String,
}

/// How long to wait for the caller's audio before greeting anyway, and how long the caller may
/// be missing from the room before the voicemail ends.
const CALLER_WAIT: Duration = Duration::from_secs(5);

pub async fn run(supervisor: Arc<Supervisor>, params: Params, stop: CancellationToken) {
    tracing::info!(ringid = %params.ringid, voicemail_id = %params.voicemail_id, "voicemail starting");
    let finished = match record(&supervisor, &params, &stop).await {
        // The caller has not been recorded yet, or another worker does it now: report nothing, so
        // ring-server starts this voicemail again (greeting first) on the next worker instead of
        // dropping it.
        Err(e) if e.is::<Restarting>() => {
            tracing::info!(voicemail_id = %params.voicemail_id, "voicemail left to another worker");
            return;
        }
        Ok((path, duration_ms)) => {
            deliver(
                &supervisor,
                &params.voicemail_id,
                &path,
                &params.s3_key,
                duration_ms,
            )
            .await
        }
        Err(e) => {
            tracing::info!(voicemail_id = %params.voicemail_id, "no voicemail recorded: {e:#}");
            FromMedia::VoicemailFinished {
                voicemail_id: params.voicemail_id.clone(),
                s3_key: None,
                duration_ms: None,
                transcript: None,
                error: Some(format!("{e:#}")),
            }
        }
    };
    supervisor.reporter.send(finished);
}

/// Uploads the recorded message and transcribes it. A failed transcription is reported as an
/// error next to the audio; a transcript is never made up.
async fn deliver(
    supervisor: &Supervisor,
    voicemail_id: &str,
    path: &Path,
    s3_key: &str,
    duration_ms: u64,
) -> FromMedia {
    let failed = |error: String| FromMedia::VoicemailFinished {
        voicemail_id: voicemail_id.to_owned(),
        s3_key: None,
        duration_ms: Some(duration_ms),
        transcript: None,
        error: Some(error),
    };
    if let Err(e) = supervisor.services.store(path, s3_key).await {
        tracing::error!(%voicemail_id, "voicemail not stored: {e:#}");
        let _ = std::fs::remove_file(path);
        return failed(format!("{e:#}"));
    }
    let wav = std::fs::read(path);
    let _ = std::fs::remove_file(path);
    let transcription = match (wav, supervisor.config.deepgram_key()) {
        (Ok(wav), Ok(key)) => {
            stt::transcribe(&supervisor.services.http, key, wav, "audio/wav").await
        }
        (Err(e), _) => Err(e.into()),
        (_, Err(e)) => Err(e),
    };
    let (transcript, error) = match transcription {
        Ok(text) => (Some(text), None),
        Err(e) => {
            tracing::warn!(%voicemail_id, "voicemail transcription failed: {e:#}");
            (None, Some(format!("transcription failed: {e:#}")))
        }
    };
    tracing::info!(%voicemail_id, duration_ms, "voicemail delivered");
    FromMedia::VoicemailFinished {
        voicemail_id: voicemail_id.to_owned(),
        s3_key: Some(s3_key.to_owned()),
        duration_ms: Some(duration_ms),
        transcript,
        error,
    }
}

async fn record(
    supervisor: &Supervisor,
    p: &Params,
    stop: &CancellationToken,
) -> Result<(PathBuf, u64)> {
    let greeting = async {
        tokio::select! {
            greeting = greeting(supervisor, &p.voice, &p.greeting_text) => Some(greeting),
            _ = stop.cancelled() => None,
        }
    };
    // The join itself is not cancelled: a half-finished join would leave a participant behind.
    let (greeting, joined) = tokio::join!(
        greeting,
        room::join(
            &supervisor.config.livekit_url,
            &p.token,
            room::Joining::Speaker,
            room::Cameras::Refused,
        )
    );
    let (room, events) = joined?;
    let Some(greeting) = greeting.filter(|_| !stop.is_cancelled()) else {
        let _ = room.close().await;
        if supervisor.shutdown.is_cancelled() {
            return Err(Restarting.into());
        }
        bail!("the caller hung up before the greeting");
    };
    let greeting = greeting.unwrap_or_else(|e| {
        tracing::warn!(voicemail_id = %p.voicemail_id, "greeting unavailable, beeping only: {e:#}");
        Vec::new()
    });
    let mut player = Player {
        room: &room,
        events,
        feeds: Feeds::new(RECORD_RATE, Buffering::RECORDING).reporting(&p.ringid),
        caller: &p.caller_identity,
        stop,
    };
    let result = async {
        let voice = Voice::publish(&room, LIVE_RATE, Duration::from_secs(600)).await?;
        if let Err(e) = player.greet(&voice, greeting).await {
            return Err(if supervisor.shutdown.is_cancelled() {
                Restarting.into()
            } else {
                e
            });
        }
        let path = supervisor
            .config
            .scratch_dir
            .join("voicemails")
            .join(format!("{}.wav", file_name(&p.voicemail_id)));
        let max_seconds = match p.max_seconds {
            0 => ring_proto::VOICEMAIL_MAX_SECONDS,
            seconds => seconds,
        };
        player.record(&path, Duration::from_secs(max_seconds)).await
    }
    .await;
    let _ = room.close().await;
    result
}

/// The worker is shutting down before the caller was recorded, or another one took over.
#[derive(Debug)]
struct Restarting;

impl std::fmt::Display for Restarting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another worker takes this voicemail")
    }
}

impl std::error::Error for Restarting {}

/// Why the voicemail cannot go on.
enum Interrupt {
    /// voicemail.stop, call.closed, shutdown, or the caller left the room.
    HungUp,
    /// Another worker plays this voicemail.
    Replaced,
    RoomGone(String),
}

struct Player<'a> {
    room: &'a livekit::Room,
    events: mpsc::UnboundedReceiver<livekit::RoomEvent>,
    feeds: Feeds,
    caller: &'a str,
    stop: &'a CancellationToken,
}

impl Player<'_> {
    /// Whether the caller is in the room. A caller who never joined (or left before this player
    /// did) produces no leave event, so presence is checked as well.
    fn caller_present(&self) -> bool {
        self.room
            .remote_participants()
            .keys()
            .any(|identity| identity.as_str() == self.caller)
    }

    /// Handles one room event (or the stop signal); returns what ended the voicemail, if anything.
    async fn event(&mut self) -> Option<Interrupt> {
        let event = tokio::select! {
            _ = self.stop.cancelled() => return Some(Interrupt::HungUp),
            event = self.events.recv() => event,
        };
        match event.map(|e| room::apply(&mut self.feeds, e, room::Cameras::Refused)) {
            Some(Change::Left(who)) if who == self.caller => Some(Interrupt::HungUp),
            Some(Change::Ended | Change::Closed) => Some(Interrupt::HungUp),
            Some(Change::Replaced) => Some(Interrupt::Replaced),
            Some(Change::Disconnected(reason)) => Some(Interrupt::RoomGone(reason)),
            None => Some(Interrupt::RoomGone("closed".into())),
            _ => None,
        }
    }

    /// Plays the greeting and the beep, once the caller is there to hear them.
    async fn greet(&mut self, voice: &Voice, greeting: Vec<i16>) -> Result<()> {
        let deadline = tokio::time::Instant::now() + CALLER_WAIT;
        while !self.feeds.has_identity(self.caller) {
            match tokio::time::timeout_at(deadline, self.event()).await {
                Err(_) => break,
                Ok(Some(interrupt)) => return Err(interrupted(interrupt)),
                Ok(None) => {}
            }
        }
        if !self.caller_present() {
            bail!("the caller is not in the call");
        }
        let mut prompt = greeting;
        prompt.extend(audio::silence(LIVE_RATE, Duration::from_millis(350)));
        prompt.extend(audio::beep(LIVE_RATE));
        let playback = voice.play(&prompt);
        tokio::pin!(playback);
        loop {
            tokio::select! {
                _ = &mut playback => return Ok(()),
                interrupt = self.event() => if let Some(interrupt) = interrupt {
                    return Err(interrupted(interrupt));
                },
            }
        }
    }

    /// Records only the caller, from the end of the beep until they hang up or `max` passes.
    async fn record(&mut self, path: &Path, max: Duration) -> Result<(PathBuf, u64)> {
        self.feeds.clear();
        let max_samples = (max.as_millis() as usize) * RECORD_RATE as usize / 1000;
        let mut wav = WavWriter::create(path, RECORD_RATE)?;
        let mut written = 0usize;
        let mut clock = Clock::new(RECORD_RATE);
        let mut tick = audio::tick_interval();
        let mut presence = tokio::time::interval(Duration::from_secs(1));
        let mut missing_since: Option<tokio::time::Instant> = None;
        while written < max_samples {
            tokio::select! {
                _ = tick.tick() => {
                    let (n, mut pulled) = self.feeds.pull(&mut clock, max_samples - written);
                    if n > 0 {
                        let samples = pulled.remove(self.caller);
                        wav.write(&samples.map_or_else(|| vec![0; n], |s| audio::clip(&s)))?;
                        written += n;
                    }
                }
                _ = presence.tick() => {
                    if self.caller_present() {
                        missing_since = None;
                    } else if missing_since.get_or_insert_with(tokio::time::Instant::now).elapsed() >= CALLER_WAIT {
                        break;
                    }
                }
                interrupt = self.event() => match interrupt {
                    Some(interrupt @ Interrupt::Replaced) => return Err(interrupted(interrupt)),
                    Some(_) => break,
                    None => {}
                },
            }
        }
        // The jitter buffer still holds the caller's last words.
        let (_, mut tail) = self.feeds.drain();
        if let Some(samples) = tail.remove(self.caller) {
            let n = samples.len().min(max_samples - written);
            wav.write(&audio::clip(&samples[..n]))?;
        }
        if wav.duration_ms() == 0 {
            let (path, _) = wav.finish()?;
            let _ = std::fs::remove_file(path);
            bail!("the caller hung up at the beep");
        }
        wav.finish()
    }
}

fn interrupted(interrupt: Interrupt) -> anyhow::Error {
    match interrupt {
        Interrupt::HungUp => anyhow::anyhow!("the caller hung up before the beep"),
        Interrupt::Replaced => Restarting.into(),
        Interrupt::RoomGone(reason) => anyhow::anyhow!("disconnected from the room ({reason})"),
    }
}

/// Kept greetings not used for this long are deleted (an account's old greetings, or one that
/// deleted its Ring account).
const GREETING_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 3600);
/// A greeting older than this is written again when it is used, so the sweep keeps it.
const GREETING_RENEW_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
/// How often the greetings are swept.
const GREETING_SWEEP_EVERY: Duration = Duration::from_secs(6 * 3600);

/// Where the greetings are in the bucket, so that every worker finds them.
fn greetings_prefix(supervisor: &Supervisor) -> String {
    format!("{}greetings/", supervisor.config.s3_prefix)
}

/// The name of a greeting: a digest of its voice and text.
fn greeting_name(voice: &str, text: &str) -> String {
    let digest = Sha256::digest(format!("{voice}|{text}").as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// A greeting in `voice`, kept by voice and text. Concurrent requests for the same greeting share
/// one synthesis.
async fn greeting(supervisor: &Supervisor, voice: &str, text: &str) -> Result<Vec<i16>> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let name = greeting_name(voice, text);
    let key = format!("{}{name}.wav", greetings_prefix(supervisor));
    if let Some(samples) = kept(supervisor, &key).await {
        tracing::debug!(%voice, "greeting already made");
        return Ok(samples);
    }
    // Whoever gets the lock first synthesizes; the others then find the greeting. Two workers may
    // still both make it, which only costs a synthesis.
    let lock = supervisor.greetings.lock_for(&name);
    let _synthesizing = lock.lock().await;
    if let Some(samples) = kept(supervisor, &key).await {
        tracing::debug!(%voice, "greeting already made");
        return Ok(samples);
    }
    let samples = live::synthesize(supervisor.config.openai_key()?, voice, text).await?;
    tracing::info!(
        %voice,
        duration_ms = samples.len() as u64 * 1000 / LIVE_RATE as u64,
        "greeting synthesized"
    );
    let wav = audio::wav_bytes(&samples, LIVE_RATE);
    if let Err(e) = supervisor.services.put(&key, wav, "audio/wav").await {
        // The caller who waits for it hears it all the same.
        tracing::warn!(%voice, "could not keep the greeting: {e:#}");
    }
    Ok(samples)
}

/// A greeting made earlier.
async fn kept(supervisor: &Supervisor, key: &str) -> Option<Vec<i16>> {
    let object = match supervisor.services.get(key).await {
        Ok(object) => object?,
        Err(e) => {
            tracing::warn!("could not look for a greeting: {e:#}");
            return None;
        }
    };
    let Ok((LIVE_RATE, samples)) = audio::parse_wav(&object.bytes) else {
        tracing::warn!(%key, "ignoring an unreadable greeting");
        return None;
    };
    if object.age.is_some_and(|age| age > GREETING_RENEW_AGE)
        && let Err(e) = supervisor
            .services
            .put(key, object.bytes, "audio/wav")
            .await
    {
        tracing::warn!("could not renew a greeting: {e:#}");
    }
    (!samples.is_empty()).then_some(samples)
}

/// Greetings being synthesized, by name.
#[derive(Default)]
pub struct Greetings {
    synthesizing: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

impl Greetings {
    /// The lock held while the greeting called `name` is synthesized.
    fn lock_for(&self, name: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut synthesizing = self.synthesizing.lock().unwrap();
        synthesizing.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = synthesizing.get(name).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        synthesizing.insert(name.to_owned(), Arc::downgrade(&lock));
        lock
    }
}

/// `greeting.prepare`: synthesizes a greeting ahead of need, so a caller who reaches voicemail
/// hears it at once. Nothing is reported back.
pub async fn prepare(supervisor: Arc<Supervisor>, voice: String, text: String) {
    let prepared = tokio::select! {
        prepared = greeting(&supervisor, &voice, &text) => prepared,
        // Only a hint: the next worker makes the greeting when it is needed.
        _ = supervisor.shutdown.cancelled() => return,
    };
    match prepared {
        Ok(_) => tracing::debug!(%voice, "greeting ready"),
        Err(e) => tracing::warn!(%voice, "could not prepare a greeting: {e:#}"),
    }
}

/// `greeting.forget`: deletes these greetings in `voice`.
pub async fn forget(supervisor: Arc<Supervisor>, voice: String, texts: Vec<String>) {
    let prefix = greetings_prefix(&supervisor);
    for text in texts.iter().map(|t| t.trim()).filter(|t| !t.is_empty()) {
        let key = format!("{prefix}{}.wav", greeting_name(&voice, text));
        let deleted = patiently(PATIENCE, "forgetting a greeting", || {
            supervisor.services.delete(&key)
        })
        .await;
        if let Err(e) = deleted {
            tracing::error!(%key, "a greeting was not deleted: {e:#}");
        }
    }
    tracing::info!("forgot an account's greetings");
}

/// Deletes greetings nobody used for `GREETING_MAX_AGE`, now and then. Every worker does it: a
/// second deletion of the same greeting changes nothing.
pub async fn sweep_greetings(supervisor: Arc<Supervisor>) {
    let prefix = greetings_prefix(&supervisor);
    while supervisor.services.bucket().is_ok() {
        match supervisor.services.list(&prefix).await {
            Ok(greetings) => {
                let old: Vec<_> = greetings
                    .iter()
                    .filter(|g| g.age.is_some_and(|age| age > GREETING_MAX_AGE))
                    .collect();
                for greeting in &old {
                    if let Err(e) = supervisor.services.delete(&greeting.key).await {
                        tracing::warn!("could not delete an old greeting: {e:#}");
                    }
                }
                if !old.is_empty() {
                    tracing::info!(removed = old.len(), "deleted greetings unused for 30 days");
                }
            }
            Err(e) => tracing::warn!("could not look for old greetings: {e:#}"),
        }
        tokio::select! {
            _ = tokio::time::sleep(GREETING_SWEEP_EVERY) => {}
            _ = supervisor.draining.cancelled() => return,
        }
    }
}

/// A silicon's text voicemail, spoken in its own voice and uploaded.
pub async fn synthesize(
    supervisor: Arc<Supervisor>,
    voicemail_id: String,
    text: String,
    voice: String,
    s3_key: String,
) {
    tracing::info!(%voicemail_id, "synthesizing a voicemail");
    let result = async {
        let samples = live::synthesize(supervisor.config.openai_key()?, &voice, &text).await?;
        let path = supervisor
            .config
            .scratch_dir
            .join("voicemails")
            .join(format!("{}.wav", file_name(&voicemail_id)));
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, audio::wav_bytes(&samples, LIVE_RATE))?;
        let uploaded = supervisor.services.store(&path, &s3_key).await;
        let _ = std::fs::remove_file(&path);
        uploaded.map(|_| samples.len() as u64 * 1000 / LIVE_RATE as u64)
    }
    .await;
    let finished = match result {
        Ok(duration_ms) => FromMedia::VoicemailFinished {
            voicemail_id,
            s3_key: Some(s3_key),
            duration_ms: Some(duration_ms),
            transcript: Some(text),
            error: None,
        },
        Err(e) => {
            tracing::warn!(%voicemail_id, "voicemail synthesis failed: {e:#}");
            FromMedia::VoicemailFinished {
                voicemail_id,
                s3_key: None,
                duration_ms: None,
                transcript: None,
                error: Some(format!("{e:#}")),
            }
        }
    };
    supervisor.reporter.send(finished);
}
