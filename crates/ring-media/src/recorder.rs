//! The call recorder (`ring:recorder`): mixes every voice into one continuous recording, which goes
//! to S3 in pieces while the call runs (see [`crate::pieces`]), and streams each carbon's
//! authoritative track to Deepgram.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use ring_proto::internal::{FromMedia, RosterMember};
use tokio::{sync::mpsc, task::JoinHandle};

use crate::{
    audio::{self, Buffering, Clock, Feeds, Late, RECORD_RATE},
    pieces::{self, Recording},
    room::{self, Change},
    roster::{self, Roster},
    services::{PATIENCE, patiently},
    stt,
    supervisor::{RecControl, Session, Supervisor},
};

pub struct Params {
    pub ringid: String,
    /// Empty when the call is over and only its recording has to be finished.
    pub token: String,
    pub roster: Vec<RosterMember>,
    pub s3_key: String,
}

/// About ten seconds of 20 ms chunks; Deepgram falling further behind than that drops audio.
const STT_QUEUE: usize = 500;
/// The longest a new track's audio waits for its pre-roll before it is transcribed. It is in
/// the recording either way: late audio is mixed in where it belongs.
pub const PREROLL_HOLD: Duration = Duration::from_secs(4);
/// The longest wait before joining the room again after the connection to LiveKit failed.
const MAX_REJOIN_DELAY: Duration = Duration::from_secs(10);
/// How often the recorder looks who is in the room.
const LOOK_EVERY: Duration = Duration::from_secs(10);
/// A carbon that is nowhere in the room for this long is reported. It is longer than any app goes on
/// trying to come back by itself, which is about two minutes.
const ABSENT_AFTER: Duration = Duration::from_secs(3 * 60);

/// Why a recorder stopped.
enum Ended {
    /// The call is over: ring-server said so, or its room was closed.
    Over,
    /// The call goes on with another worker's recorder, which this one's pieces are left to.
    HandedOver,
    /// The connection to LiveKit failed, and the call may well go on.
    Lost(String),
}

pub async fn run(supervisor: Arc<Supervisor>, params: Params, mut session: Session<RecControl>) {
    tracing::info!(ringid = %params.ringid, "recorder starting");
    let key = pieces::file_key(&params.s3_key);
    // Without a token there is no call to join any more: its worker died before it could finish the
    // recording, and only that is left to do.
    if !params.token.is_empty()
        && let Ended::HandedOver = record(&supervisor, &params, &key, &mut session).await
    {
        tracing::info!(ringid = %params.ringid, "recorder left; another worker continues this recording");
        return;
    }
    let services = &supervisor.services;
    let finished = match services.bucket() {
        Ok(_) => tokio::select! {
            finished = patiently(PATIENCE, "finishing the recording", || {
                pieces::finish(services, &key)
            }) => finished,
            // Its pieces are safe. ring-server hears nothing, so it has another worker finish them.
            _ = supervisor.shutdown.cancelled() => {
                tracing::warn!(ringid = %params.ringid, "recording left unfinished; its pieces are in S3");
                return;
            }
        },
        Err(e) => Err(e),
    };
    supervisor.reporter.send(match finished {
        Ok(Some(duration_ms)) if duration_ms > 0 => {
            tracing::info!(ringid = %params.ringid, duration_ms, "recording stored");
            FromMedia::RecordingFinished {
                ringid: params.ringid.clone(),
                s3_key: Some(key),
                duration_ms: Some(duration_ms),
                error: None,
            }
        }
        Ok(_) => failed(&params.ringid, "no audio was recorded".into()),
        Err(e) => {
            tracing::error!(ringid = %params.ringid, "the recording cannot be stored: {e:#}");
            failed(&params.ringid, format!("{e:#}"))
        }
    });
}

fn failed(ringid: &str, error: String) -> FromMedia {
    FromMedia::RecordingFinished {
        ringid: ringid.to_owned(),
        s3_key: None,
        duration_ms: None,
        error: Some(error),
    }
}

pub fn file_name(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Records until the call is over or another worker has it, and stores all of it in pieces. When
/// the connection to LiveKit fails, it joins the room again: what it has so far is kept, and the
/// recording goes on from there.
async fn record(
    supervisor: &Supervisor,
    p: &Params,
    key: &str,
    session: &mut Session<RecControl>,
) -> Ended {
    let mut recording = Recording::begin(supervisor.services.clone(), key, &supervisor.worker_id);
    let mut recorder = Recorder {
        supervisor,
        ringid: p.ringid.clone(),
        roster: Roster::new(p.roster.clone()),
        transcribers: HashMap::new(),
        retired: Vec::new(),
    };
    let mut delay = Duration::from_millis(500);
    let ended = loop {
        let joined = room::join(
            &supervisor.config.livekit_url,
            &p.token,
            room::Joining::Listener,
            room::Cameras::Refused,
        )
        .await;
        let ended = match joined {
            Ok((room, events)) => {
                delay = Duration::from_millis(500);
                let ended = recorder.run(&room, events, session, &mut recording).await;
                let _ = room.close().await;
                ended
            }
            Err(e) => Ended::Lost(format!("{e:#}")),
        };
        let ended = if supervisor.shutdown.is_cancelled() {
            Ended::HandedOver
        } else if session.stop.is_cancelled() {
            Ended::Over
        } else {
            ended
        };
        let Ended::Lost(reason) = ended else {
            break ended;
        };
        tracing::warn!(ringid = %p.ringid, "the recorder is not in the call, joining again: {reason}");
        let _ = tokio::time::timeout(delay, session.stop.cancelled()).await;
        delay = (delay * 2).min(MAX_REJOIN_DELAY);
    };
    recorder.close_transcribers().await;
    let samples = recording.samples();
    match recording.close().await {
        Ok(()) => {
            tracing::info!(ringid = %p.ringid, duration_ms = samples * 1000 / RECORD_RATE as u64, "recorder finished")
        }
        Err(e) => {
            tracing::error!(ringid = %p.ringid, "part of the recording was not stored: {e:#}")
        }
    }
    ended
}

/// Since when each carbon on the call is missing from the room. ring-server hears from LiveKit when
/// somebody leaves, but not when LiveKit itself dies, and the next LiveKit still names whoever was
/// there before. The recorder is in the room, so it knows.
#[derive(Default)]
struct Absences(HashMap<String, Instant>);

impl Absences {
    /// The carbons that have been away for too long now, with the device each one was on. One that
    /// stays away is named again after the same time.
    fn look(&mut self, roster: &Roster, present: &[String], now: Instant) -> Vec<(String, String)> {
        let away: Vec<&str> = roster
            .carbons()
            .map(|m| m.uuid.as_str())
            .filter(|uuid| {
                !present
                    .iter()
                    .any(|identity| roster::carbon_account(identity) == Some(uuid))
            })
            .collect();
        self.0.retain(|uuid, _| away.contains(&uuid.as_str()));
        let mut absent = Vec::new();
        for uuid in away {
            let since = self.0.entry(uuid.to_owned()).or_insert(now);
            if now.duration_since(*since) >= ABSENT_AFTER
                && let Some(identity) = roster.authority(uuid)
            {
                *since = now;
                absent.push((uuid.to_owned(), identity.to_owned()));
            }
        }
        absent
    }
}

struct Transcriber {
    audio: mpsc::Sender<stt::Chunk>,
    task: JoinHandle<()>,
}

struct Recorder<'a> {
    supervisor: &'a Supervisor,
    ringid: String,
    roster: Roster,
    /// Live Deepgram streams by carbon account uuid.
    transcribers: HashMap<String, Transcriber>,
    /// Streams of carbons who left, finishing their last words.
    retired: Vec<JoinHandle<()>>,
}

impl Recorder<'_> {
    async fn run(
        &mut self,
        room: &livekit::Room,
        mut events: mpsc::UnboundedReceiver<livekit::RoomEvent>,
        session: &mut Session<RecControl>,
        recording: &mut Recording,
    ) -> Ended {
        let mut feeds = Feeds::new(RECORD_RATE, Buffering::RECORDING)
            .reporting(&self.ringid)
            .with_prerolls(self.supervisor.prerolls.clone(), &self.ringid, PREROLL_HOLD);
        let mut clock = Clock::new(RECORD_RATE);
        // Where this timeline starts in the recording, which may continue after a lost connection.
        let base = recording.samples();
        let mut tick = audio::tick_interval();
        let mut look = tokio::time::interval(LOOK_EVERY);
        look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut absences = Absences::default();
        let ended = loop {
            tokio::select! {
                _ = session.stop.cancelled() => break Ended::Over,
                _ = tick.tick() => {
                    for late in feeds.take_prerolls(&clock) {
                        if let Err(e) = self.place(&feeds, late, base, recording) {
                            tracing::warn!(ringid = %self.ringid, "pre-roll not recorded: {e:#}");
                        }
                    }
                    let position_ms = clock.position_ms();
                    let (n, pulled) = feeds.pull(&mut clock, usize::MAX);
                    if n > 0 {
                        self.step(&feeds, &pulled, position_ms, n, recording);
                    }
                }
                _ = look.tick() => self.look(room, &mut absences),
                Some(command) = session.control.recv() => self.command(command),
                event = events.recv() => {
                    let Some(event) = event else { break Ended::Lost("the room closed".into()) };
                    match room::apply(&mut feeds, event, room::Cameras::Refused) {
                        Change::Ended => {
                            tracing::info!(ringid = %self.ringid, "the room ended");
                            break Ended::Over;
                        }
                        // Only ring-server knows whether the call is over. A carbon may still come back.
                        Change::Closed => break Ended::Lost("LiveKit closed the room".into()),
                        Change::Replaced => break Ended::HandedOver,
                        Change::Disconnected(reason) => break Ended::Lost(reason),
                        Change::None | Change::Left(_) => {}
                    }
                }
            }
        };
        // The jitter buffers still hold the last moments of the call.
        let (n, tail) = feeds.drain();
        if n > 0 {
            self.step(&feeds, &tail, clock.position_ms(), n, recording);
        }
        ended
    }

    /// Tells ring-server about carbons that are not in the room, whoever says they are.
    fn look(&self, room: &livekit::Room, absences: &mut Absences) {
        if room.connection_state() != livekit::ConnectionState::Connected {
            // It cannot see the room now, so nobody counts as missing.
            *absences = Absences::default();
            return;
        }
        let present: Vec<String> = room
            .remote_participants()
            .into_keys()
            .map(|identity| identity.to_string())
            .collect();
        for (account_uuid, identity) in absences.look(&self.roster, &present, Instant::now()) {
            tracing::warn!(ringid = %self.ringid, "a carbon on this call has not been in its room for minutes");
            self.supervisor.reporter.send(FromMedia::CarbonAbsent {
                ringid: self.ringid.clone(),
                account_uuid,
                identity,
            });
        }
    }

    fn command(&mut self, command: RecControl) {
        match command {
            RecControl::Roster(roster) => {
                self.roster.replace(roster);
                self.retire_departed();
            }
            RecControl::Authority {
                account_uuid,
                identity,
            } => self.roster.set_authority(&account_uuid, &identity),
        }
    }

    fn step(
        &mut self,
        feeds: &Feeds,
        pulled: &HashMap<String, Vec<i32>>,
        position_ms: i64,
        n: usize,
        recording: &mut Recording,
    ) {
        let mut mix = vec![0i32; n];
        for (identity, samples) in pulled {
            if self.roster.audible(identity) {
                audio::mix_into(&mut mix, samples);
            }
        }
        recording.write(&audio::clip(&mix));
        self.transcribe(feeds, pulled, position_ms, n);
    }

    /// Puts audio that belongs before what is already recorded where it belongs: a carbon's
    /// pre-roll, and their live audio held back while it was awaited. It also opens the
    /// carbon's transcript, unless their speech is already being transcribed from another
    /// device, whose stream cannot go back in time.
    fn place(
        &mut self,
        feeds: &Feeds,
        late: Late,
        base: u64,
        recording: &mut Recording,
    ) -> Result<()> {
        if !self.roster.audible(&late.identity) {
            return Ok(());
        }
        // Whatever came before the recording began is left out.
        let skip = usize::try_from(-late.start).unwrap_or(0);
        let Some(samples) = late.samples.get(skip..).filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        let start = late.start.max(0) as u64;
        recording.mix_at(base + start, samples)?;
        let Some(uuid) = roster::carbon_account(&late.identity) else {
            return Ok(());
        };
        let current = self.roster.resolve(uuid, feeds.identities());
        if self.transcribers.contains_key(uuid)
            || current.as_deref() != Some(late.identity.as_str())
            || !self.roster.carbons().any(|m| m.uuid == uuid)
        {
            return Ok(());
        }
        let Some(transcriber) = self.start_transcriber(uuid) else {
            return Ok(());
        };
        let chunk = (RECORD_RATE as u128 * audio::TICK.as_millis() / 1000) as usize;
        for (i, piece) in samples.chunks(chunk).enumerate() {
            let position = start + (i * chunk) as u64;
            let sent = transcriber.audio.try_send(stt::Chunk {
                position_ms: (position * 1000 / RECORD_RATE as u64) as i64,
                samples: piece.to_vec(),
            });
            if sent.is_err() {
                tracing::debug!(ringid = %self.ringid, "speech-to-text is behind; dropped late audio");
                break;
            }
        }
        self.transcribers.insert(uuid.to_owned(), transcriber);
        Ok(())
    }

    /// Feeds each carbon's authoritative audio to its own Deepgram stream. A stream starts once
    /// the carbon is heard and then follows the account across device handoffs.
    fn transcribe(
        &mut self,
        feeds: &Feeds,
        pulled: &HashMap<String, Vec<i32>>,
        position_ms: i64,
        n: usize,
    ) {
        let carbons: Vec<(String, Option<String>)> = self
            .roster
            .carbons()
            .map(|m| {
                (
                    m.uuid.clone(),
                    self.roster.resolve(&m.uuid, feeds.identities()),
                )
            })
            .collect();
        for (uuid, identity) in carbons {
            let samples = identity.as_ref().and_then(|id| pulled.get(id));
            if !self.transcribers.contains_key(&uuid) {
                if samples.is_none() {
                    continue;
                }
                let Some(transcriber) = self.start_transcriber(&uuid) else {
                    continue;
                };
                self.transcribers.insert(uuid.clone(), transcriber);
            }
            let samples = samples
                .map(|s| audio::clip(s))
                .unwrap_or_else(|| vec![0; n]);
            if let Some(t) = self.transcribers.get(&uuid)
                && t.audio
                    .try_send(stt::Chunk {
                        position_ms,
                        samples,
                    })
                    .is_err()
            {
                tracing::debug!(ringid = %self.ringid, "speech-to-text is behind; dropped 20 ms of audio");
            }
        }
    }

    fn start_transcriber(&self, account_uuid: &str) -> Option<Transcriber> {
        let key = match self.supervisor.config.deepgram_key() {
            Ok(key) => key.to_owned(),
            Err(e) => {
                tracing::warn!(ringid = %self.ringid, "no live transcription: {e}");
                return None;
            }
        };
        let (audio, rx) = mpsc::channel(STT_QUEUE);
        let task = tokio::spawn(stt::run_live(
            key,
            self.ringid.clone(),
            account_uuid.to_owned(),
            rx,
            self.supervisor.reporter.clone(),
        ));
        Some(Transcriber { audio, task })
    }

    fn retire_departed(&mut self) {
        let carbons: Vec<String> = self.roster.carbons().map(|m| m.uuid.clone()).collect();
        let departed: Vec<String> = self
            .transcribers
            .keys()
            .filter(|u| !carbons.contains(u))
            .cloned()
            .collect();
        for uuid in departed {
            if let Some(t) = self.transcribers.remove(&uuid) {
                self.retired.push(t.task);
            }
        }
    }

    /// Closes every Deepgram stream, letting each deliver its final words.
    async fn close_transcribers(&mut self) {
        let tasks = self
            .transcribers
            .drain()
            .map(|(_, t)| t.task)
            .chain(self.retired.drain(..));
        let all = futures_util::future::join_all(tasks);
        if tokio::time::timeout(Duration::from_secs(8), all)
            .await
            .is_err()
        {
            tracing::warn!(ringid = %self.ringid, "speech-to-text did not finish in time");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring_proto::AccountKind;

    fn member(uuid: &str, kind: AccountKind, identity: &str) -> RosterMember {
        RosterMember {
            uuid: uuid.into(),
            id: format!("c:{uuid}"),
            display_name: None,
            kind,
            identity: Some(identity.into()),
        }
    }

    #[test]
    fn a_carbon_that_stays_away_is_named_and_nobody_else() {
        let mut roster = Roster::new(vec![
            member("one", AccountKind::Carbon, "carbon:one:dev_1"),
            member("two", AccountKind::Carbon, "carbon:two:dev_2"),
            member("bot", AccountKind::Silicon, "rep:bot"),
        ]);
        let mut absences = Absences::default();
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let both = ["carbon:one:dev_1".to_owned(), "carbon:two:dev_2".to_owned()];
        let one = &both[..1];
        let two_is_away = vec![("two".to_owned(), "carbon:two:dev_2".to_owned())];

        assert!(absences.look(&roster, &both, at(0)).is_empty());
        assert!(absences.look(&roster, one, at(10)).is_empty());
        assert!(absences.look(&roster, one, at(180)).is_empty());
        // Back just in time, so it counts from the start again.
        assert!(absences.look(&roster, &both, at(185)).is_empty());
        assert!(absences.look(&roster, one, at(190)).is_empty());
        assert!(absences.look(&roster, one, at(360)).is_empty());
        assert_eq!(absences.look(&roster, one, at(370)), two_is_away);
        // Said once, and again when nothing has changed after the same time.
        assert!(absences.look(&roster, one, at(380)).is_empty());
        assert_eq!(absences.look(&roster, one, at(550)), two_is_away);

        // Another device of the same person is that person.
        let moved = [both[0].clone(), "carbon:two:dev_9".to_owned()];
        assert!(absences.look(&roster, &moved, at(560)).is_empty());
        assert!(absences.look(&roster, &moved, at(900)).is_empty());

        // Somebody who left the call is not missed.
        roster.replace(vec![member("one", AccountKind::Carbon, "carbon:one:dev_1")]);
        assert!(absences.look(&roster, one, at(910)).is_empty());
        assert!(absences.look(&roster, one, at(2000)).is_empty());
    }
}
