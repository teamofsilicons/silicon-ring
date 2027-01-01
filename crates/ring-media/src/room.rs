//! LiveKit room plumbing shared by every server-side participant.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use livekit::{
    options::{AudioEncoding, TrackPublishOptions},
    prelude::*,
    webrtc::{
        audio_frame::AudioFrame,
        audio_source::{AudioSourceOptions, RtcAudioSource, native::NativeAudioSource},
    },
};
use ring_proto::internal::SILICON_VIDEO_ATTRIBUTE;
use tokio::{sync::Notify, sync::mpsc::UnboundedReceiver, task::JoinHandle};

use crate::{audio::Feeds, preroll};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// How a participant's connection is set up.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Joining {
    /// Publishes as well as subscribes.
    Speaker,
    /// Only subscribes (the recorder). On LiveKit's single peer connection every new
    /// subscription waits for the participant to renegotiate, which the SDK debounces by 150 ms
    /// unless it may publish, so the first 150 ms of each new track would never arrive. With a
    /// separate subscriber connection the server offers each new track itself, within 10 ms.
    Listener,
}

pub async fn join(
    url: &str,
    token: &str,
    joining: Joining,
    cameras: Cameras,
) -> Result<(Room, UnboundedReceiver<RoomEvent>)> {
    let mut options = RoomOptions::default();
    options.auto_subscribe = true;
    options.single_peer_connection = joining == Joining::Speaker;
    let (room, events) = tokio::time::timeout(CONNECT_TIMEOUT, Room::connect(url, token, options))
        .await
        .context("timed out joining the LiveKit room")?
        .context("could not join the LiveKit room")?;
    for participant in room.remote_participants().into_values() {
        for publication in participant.track_publications().into_values() {
            cameras.admit(&publication, &participant);
        }
    }
    tracing::debug!(room = %room.name(), identity = %room.local_participant().identity(), "joined room");
    Ok((room, events))
}

/// Which cameras, and screens in place of them, a server-side participant receives.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Cameras {
    /// None: the recorder and voicemail only listen, and so does a representative that can't see.
    Refused,
    /// Those whose app tells its user that silicons on the call see their video.
    Shared,
}

impl Cameras {
    fn admit(self, publication: &RemoteTrackPublication, participant: &RemoteParticipant) {
        if publication.kind() == TrackKind::Video
            && !(self == Self::Shared && shares_camera(participant))
        {
            publication.set_subscribed(false);
        }
    }
}

/// Whether this participant's app says that silicons see its camera, or the screen it shares. ring-server puts it in the
/// token, for the apps that ask for it; a participant can't change it.
pub fn shares_camera(participant: &RemoteParticipant) -> bool {
    participant
        .attributes()
        .get(SILICON_VIDEO_ATTRIBUTE)
        .is_some_and(|v| v == "1")
}

/// What a session needs to know after the shared bookkeeping of a room event.
pub enum Change {
    None,
    /// A participant left the room.
    Left(String),
    /// ring-server ended the call's room or removed this participant.
    Ended,
    /// LiveKit closed the room because it saw no carbon there.
    Closed,
    /// Another worker joined under the same identity: the call is its now.
    Replaced,
    /// The connection to the room failed for good.
    Disconnected(String),
}

/// Keeps `feeds` in step with the room's audio subscriptions, and takes only the `cameras` wanted.
pub fn apply(feeds: &mut Feeds, event: RoomEvent, cameras: Cameras) -> Change {
    match event {
        RoomEvent::TrackSubscribed {
            track: RemoteTrack::Audio(track),
            publication,
            participant,
        } => {
            let announced = publication
                .audio_features()
                .contains(&AudioTrackFeature::TfPreconnectBuffer);
            feeds.add(
                publication.sid().to_string(),
                participant.identity().to_string(),
                track,
                announced,
            );
            Change::None
        }
        RoomEvent::TrackPublished {
            publication,
            participant,
        } => {
            cameras.admit(&publication, &participant);
            Change::None
        }
        RoomEvent::ByteStreamOpened {
            reader,
            topic,
            participant_identity,
        } if topic == preroll::TOPIC => {
            if let Some(reader) = reader.take() {
                feeds.receive_preroll(participant_identity.as_str(), reader);
            }
            Change::None
        }
        RoomEvent::TrackUnsubscribed { publication, .. } => {
            feeds.remove(publication.sid().as_str());
            Change::None
        }
        RoomEvent::ParticipantDisconnected(participant) => {
            let identity = participant.identity().to_string();
            feeds.remove_identity(&identity);
            Change::Left(identity)
        }
        RoomEvent::Disconnected { reason } => match reason {
            livekit::DisconnectReason::RoomDeleted
            | livekit::DisconnectReason::ParticipantRemoved
            | livekit::DisconnectReason::ClientInitiated => Change::Ended,
            livekit::DisconnectReason::RoomClosed => Change::Closed,
            livekit::DisconnectReason::DuplicateIdentity => Change::Replaced,
            reason => Change::Disconnected(format!("{reason:?}")),
        },
        RoomEvent::Reconnecting => {
            tracing::info!("LiveKit connection interrupted; reconnecting");
            Change::None
        }
        RoomEvent::Reconnected => {
            tracing::info!("LiveKit connection restored");
            Change::None
        }
        _ => Change::None,
    }
}

/// Samples per 10 ms frame, which is what libwebrtc consumes.
fn frame_len(rate: u32) -> usize {
    (rate / 100) as usize
}

struct Queue {
    samples: Mutex<VecDeque<i16>>,
    pushed: Notify,
    /// Samples to have before (re)starting.
    prime: AtomicUsize,
}

/// A published microphone track fed from PCM pushed by the session. A pump task hands it to
/// libwebrtc in 10 ms frames; `capture_frame` blocks while the source's own short queue is
/// full, which paces playback in real time. Audio arrives in bursts (GPT-Live sends about
/// 100 ms at a time), so playback starts only once `PRIME` is queued; otherwise every slightly
/// late burst would be heard as a gap.
pub struct Voice {
    playout: Playout,
    max_backlog: usize,
    rate: u32,
    _track: LocalAudioTrack,
}

/// PCM played into a libwebrtc audio source in real time.
pub struct Playout {
    queue: Arc<Queue>,
    pump: JoinHandle<()>,
}

/// Synthesized or already mixed audio: libwebrtc leaves it alone.
pub fn voice_options() -> AudioSourceOptions {
    AudioSourceOptions {
        echo_cancellation: false,
        noise_suppression: false,
        auto_gain_control: false,
    }
}

impl Playout {
    /// libwebrtc-side buffering; kept short so interruptions are heard quickly.
    pub const SOURCE_QUEUE_MS: u32 = 50;

    /// Plays what is pushed into `source`, starting once `prime` is queued.
    pub fn start(source: NativeAudioSource, rate: u32, prime: Duration) -> Self {
        let queue = Arc::new(Queue {
            samples: Mutex::new(VecDeque::new()),
            pushed: Notify::new(),
            prime: AtomicUsize::new(samples_in(rate, prime)),
        });
        let pump = tokio::spawn(pump(source, queue.clone(), rate));
        Self { queue, pump }
    }

    pub fn push(&self, samples: &[i16]) {
        self.queue.samples.lock().unwrap().extend(samples);
        self.queue.pushed.notify_one();
    }

    /// Drops the oldest samples beyond `max`; returns how many.
    fn trim(&self, max: usize) -> usize {
        let mut queue = self.queue.samples.lock().unwrap();
        let excess = queue.len().saturating_sub(max);
        queue.drain(..excess);
        excess
    }

    pub fn queued(&self) -> usize {
        self.queue.samples.lock().unwrap().len()
    }
}

impl Drop for Playout {
    fn drop(&mut self) {
        self.pump.abort();
    }
}

/// Jitter allowance before (re)starting a voice in the room.
pub const PRIME: Duration = Duration::from_millis(120);
/// A queue this quiet means the stream ended; play out whatever is left.
const TAIL_FLUSH: Duration = Duration::from_millis(150);

impl Voice {
    pub async fn publish(room: &Room, rate: u32, max_backlog: Duration) -> Result<Self> {
        let source = NativeAudioSource::new(voice_options(), rate, 1, Playout::SOURCE_QUEUE_MS);
        let track =
            LocalAudioTrack::create_audio_track("voice", RtcAudioSource::Native(source.clone()));
        room.local_participant()
            .publish_track(
                LocalTrack::Audio(track.clone()),
                TrackPublishOptions {
                    source: TrackSource::Microphone,
                    dtx: false,
                    // What Ring's own apps send for a voice; the SDK's default is twice that.
                    audio_encoding: Some(AudioEncoding {
                        max_bitrate: 32_000,
                    }),
                    ..Default::default()
                },
            )
            .await
            .context("could not publish the audio track")?;
        Ok(Self {
            playout: Playout::start(source, rate, PRIME),
            max_backlog: samples_in(rate, max_backlog),
            rate,
            _track: track,
        })
    }

    /// The jitter allowance from here on, in place of [`PRIME`].
    pub fn set_prime(&self, prime: Duration) {
        let prime = samples_in(self.rate, prime);
        self.playout.queue.prime.store(prime, Ordering::Relaxed);
    }

    pub fn push(&self, samples: &[i16]) {
        self.playout.push(samples);
        let excess = self.playout.trim(self.max_backlog);
        if excess > 0 {
            tracing::debug!(dropped_samples = excess, "voice backlog trimmed");
        }
    }

    /// Queues a prepared clip in full, past the backlog limit, so none of it is cut.
    pub fn push_clip(&self, samples: &[i16]) {
        self.playout.push(samples);
    }

    pub fn queued(&self) -> usize {
        self.playout.queued()
    }

    /// Plays `samples` and returns once they have been handed to the network.
    pub async fn play(&self, samples: &[i16]) {
        self.push(samples);
        while self.queued() > 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(Playout::SOURCE_QUEUE_MS as u64 + 40)).await;
    }
}

fn samples_in(rate: u32, time: Duration) -> usize {
    (rate as u128 * time.as_millis() / 1000) as usize
}

async fn pump(source: NativeAudioSource, queue: Arc<Queue>, rate: u32) {
    let n = frame_len(rate);
    let mut playing = false;
    // Set once the stream went quiet: whatever is still queued plays out without re-priming.
    let mut draining = false;
    loop {
        let frame = {
            let mut samples = queue.samples.lock().unwrap();
            if samples.len() >= queue.prime.load(Ordering::Relaxed) {
                playing = true;
            }
            if samples.is_empty() {
                draining = false;
            }
            if playing && !draining && samples.len() < n {
                playing = false;
                if !samples.is_empty() {
                    tracing::trace!("voice underrun");
                }
            }
            ((playing || draining) && !samples.is_empty()).then(|| {
                let take = n.min(samples.len());
                let mut frame: Vec<i16> = samples.drain(..take).collect();
                frame.resize(n, 0);
                frame
            })
        };
        let Some(frame) = frame else {
            if tokio::time::timeout(TAIL_FLUSH, queue.pushed.notified())
                .await
                .is_err()
            {
                // Nothing new arrived: the stream ended, so play out what is left.
                draining = true;
            }
            continue;
        };
        let frame = AudioFrame {
            data: frame.into(),
            sample_rate: rate,
            num_channels: 1,
            samples_per_channel: n as u32,
        };
        if let Err(e) = source.capture_frame(&frame).await {
            tracing::warn!("audio capture failed: {}", e.message);
        }
    }
}
