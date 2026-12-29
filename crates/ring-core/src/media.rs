//! Call media through LiveKit (feature `media`): one microphone track published, every remote
//! audio track played, and cameras through [`crate::video`]. Uses LiveKit's `PlatformAudio` (WASAPI on Windows, PulseAudio/ALSA on
//! Linux, CoreAudio on macOS) with WebRTC echo cancellation, noise suppression and AGC. The
//! platform module captures at the device's own rate and WebRTC encodes mono Opus at 48 kHz;
//! the SDK has no capture-rate setting.
//!
//! With the platform audio device module active, WebRTC itself mixes every subscribed remote
//! audio track into the selected output device, so playout needs no code here: subscribing is
//! enough, and LiveKit auto-subscribes.
//!
//! On Apple targets the final binary must be linked with `-ObjC` (for example
//! `println!("cargo:rustc-link-arg=-ObjC")` in its build script). Without it the linker drops
//! libwebrtc's Objective-C categories and one of its static initializers aborts before `main`. A
//! library's build script cannot pass this on to the binaries that use it.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use livekit::options::{AudioEncoding, TrackPublishOptions};
use livekit::prelude::*;
use livekit::webrtc::stats::RtcStats;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::proto::MediaGrant;
use crate::video::{self, CameraFeed, FrameSink};
use crate::{Error, Result};

/// An audio device as reported by the platform.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Clone, Default)]
pub struct MediaOptions {
    /// Input device id (None = system default).
    pub input_device: Option<String>,
    /// Output device id (None = system default).
    pub output_device: Option<String>,
    /// Start muted.
    pub muted: bool,
    /// Where remote camera frames go. Without it no video is received at all.
    pub frames: Option<FrameSink>,
}

/// Connection state of the call media.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaState {
    Connecting,
    Connected,
    Reconnecting,
    Disconnected { reason: String },
}

#[derive(Clone, Debug, PartialEq)]
pub enum MediaEvent {
    State(MediaState),
    /// A remote participant joined the room. `identity` matches `Participant.media_identity`.
    ParticipantJoined {
        identity: String,
    },
    ParticipantLeft {
        identity: String,
    },
    /// Active speakers changed (identities, loudest first). Includes the local identity.
    ActiveSpeakers {
        identities: Vec<String>,
    },
    /// Local microphone level 0.0–1.0, ~10 Hz, for a level meter.
    LocalLevel {
        level: f32,
    },
    /// A remote participant muted/unmuted their mic.
    RemoteMuted {
        identity: String,
        muted: bool,
    },
    /// A participant's camera went on or off, this device's own included.
    Camera {
        identity: String,
        on: bool,
    },
}

/// How often the microphone level is sampled for [`MediaEvent::LocalLevel`].
const LEVEL_INTERVAL: Duration = Duration::from_millis(100);

/// Opus bitrate for the microphone: full-band mono speech, above LiveKit's 24 kbps `SPEECH`
/// preset. Unset, the SDK would use its 48 kbps music preset, which RED's redundant copy doubles
/// on the wire for little gain in speech.
const MICROPHONE_BITRATE: u64 = 32_000;

/// A connected call. Dropping it disconnects.
pub struct CallMedia {
    pub(crate) inner: Option<Inner>,
}

/// A silent, hidden LiveKit connection prepared while a call rings. Opens no audio devices and
/// publishes nothing until [`Self::activate`] promotes it after `accept`.
pub struct StandbyMedia {
    room: Arc<Room>,
    events: mpsc::UnboundedReceiver<RoomEvent>,
    identity: String,
}

impl StandbyMedia {
    /// Connects silently while the call rings.
    pub async fn connect(grant: &MediaGrant) -> Result<StandbyMedia> {
        let mut room_options = RoomOptions::default();
        room_options.dynacast = true;
        let (room, events) = Room::connect(&grant.url, &grant.token, room_options)
            .await
            .map_err(|e| Error::Media(format!("could not prepare standby audio: {e}")))?;
        Ok(StandbyMedia {
            room: Arc::new(room),
            events,
            identity: grant.identity.clone(),
        })
    }

    pub fn identity(&self) -> &str {
        &self.identity
    }

    /// Promotes this standby room once `accept` unlocked its permissions, avoiding a second
    /// WebRTC handshake. Falls back to [`CallMedia::connect`] if not unlocked in time.
    pub async fn activate(
        mut self,
        grant: &MediaGrant,
        options: MediaOptions,
    ) -> Result<(CallMedia, mpsc::UnboundedReceiver<MediaEvent>)> {
        if self.identity != grant.identity {
            let _ = self.room.close().await;
            return CallMedia::connect(grant, options).await;
        }
        let mut unlocked = self
            .room
            .local_participant()
            .permission()
            .is_some_and(|p| p.can_publish);
        if !unlocked {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
            while !unlocked {
                let Ok(Some(event)) =
                    tokio::time::timeout_at(deadline, self.events.recv()).await
                else {
                    break;
                };
                match event {
                    RoomEvent::ParticipantPermissionChanged {
                        participant: Participant::Local(_),
                        permission,
                    } if permission.as_ref().is_some_and(|p| p.can_publish) => {
                        unlocked = true;
                    }
                    RoomEvent::Disconnected { .. } => break,
                    _ => {}
                }
            }
        }
        if !unlocked {
            let _ = self.room.close().await;
            return CallMedia::connect(grant, options).await;
        }
        CallMedia::finish_connect(self.room, self.events, options, true).await
    }

    pub async fn disconnect(self) {
        let _ = self.room.close().await;
    }
}

pub(crate) struct Inner {
    room: Arc<Room>,
    audio: PlatformAudio,
    track: LocalAudioTrack,
    muted: Arc<AtomicBool>,
    /// This device's camera while it is on. The lock is held across publishing, so turning the
    /// camera on and off in quick succession happens in order.
    camera: Arc<tokio::sync::Mutex<Option<video::Published>>>,
    tasks: Vec<JoinHandle<()>>,
}

impl CallMedia {
    /// Connects to `grant.url` with `grant.token`, publishes the microphone and plays all remote
    /// audio. Returns once connected; events stream on the receiver until disconnect.
    pub async fn connect(
        grant: &MediaGrant,
        options: MediaOptions,
    ) -> Result<(CallMedia, mpsc::UnboundedReceiver<MediaEvent>)> {
        // Dynacast stops encoding the camera sizes nobody is watching.
        let mut room_options = RoomOptions::default();
        room_options.dynacast = true;
        let (room, room_events) = Room::connect(&grant.url, &grant.token, room_options)
            .await
            .map_err(|e| Error::Media(format!("could not join the call audio: {e}")))?;
        Self::finish_connect(Arc::new(room), room_events, options, false).await
    }

    async fn finish_connect(
        room: Arc<Room>,
        room_events: mpsc::UnboundedReceiver<RoomEvent>,
        options: MediaOptions,
        already_connected: bool,
    ) -> Result<(CallMedia, mpsc::UnboundedReceiver<MediaEvent>)> {
        let audio = PlatformAudio::new()
            .map_err(|e| Error::Media(format!("could not open the audio devices: {e}")))?;
        if let Some(id) = &options.input_device {
            let device = find_input(&audio, id)?;
            audio
                .set_recording_device(&device)
                .map_err(|e| Error::Media(format!("could not select the microphone: {e}")))?;
        }
        if let Some(id) = &options.output_device {
            let device = find_output(&audio, id)?;
            audio
                .set_playout_device(&device)
                .map_err(|e| Error::Media(format!("could not select the speaker: {e}")))?;
        }

        let (tx, rx) = mpsc::unbounded_channel();
        let _ = tx.send(MediaEvent::State(if already_connected {
            MediaState::Connected
        } else {
            MediaState::Connecting
        }));

        let track = LocalAudioTrack::create_audio_track("microphone", audio.rtc_source());
        // Muting before publishing announces the track as muted, so nothing leaks at the start.
        if options.muted {
            track.mute();
        }
        // RED carries each frame again in the next packet, so a lost packet is rebuilt rather
        // than concealed. DTX stays off: it stops sending in pauses and clips the first syllable
        // when speech resumes, which the transcript, the representative and the recording hear.
        let publish = TrackPublishOptions {
            source: TrackSource::Microphone,
            audio_encoding: Some(AudioEncoding {
                max_bitrate: MICROPHONE_BITRATE,
            }),
            dtx: false,
            red: true,
            ..Default::default()
        };
        if let Err(e) = room
            .local_participant()
            .publish_track(LocalTrack::Audio(track.clone()), publish)
            .await
        {
            let _ = room.close().await;
            return Err(Error::Media(format!(
                "could not publish the microphone: {e}"
            )));
        }

        if already_connected {
            for participant in room.remote_participants().into_values() {
                let identity = participant.identity().to_string();
                let _ = tx.send(MediaEvent::ParticipantJoined {
                    identity: identity.clone(),
                });
                for publication in participant.track_publications().into_values() {
                    if publication.kind() == TrackKind::Audio {
                        let _ = tx.send(MediaEvent::RemoteMuted {
                            identity: identity.clone(),
                            muted: publication.is_muted(),
                        });
                    } else if publication.source() == TrackSource::Camera && !publication.is_muted()
                    {
                        let _ = tx.send(MediaEvent::Camera {
                            identity: identity.clone(),
                            on: true,
                        });
                    }
                }
            }
        }

        let muted = Arc::new(AtomicBool::new(options.muted));
        let tasks = vec![
            tokio::spawn(forward_events(
                room_events,
                room.local_participant().identity().to_string(),
                options.frames,
                tx.clone(),
            )),
            tokio::spawn(report_local_level(track.clone(), muted.clone(), tx)),
        ];
        Ok((
            CallMedia {
                inner: Some(Inner {
                    room,
                    audio,
                    track,
                    muted,
                    camera: Arc::default(),
                    tasks,
                }),
            },
            rx,
        ))
    }

    pub fn set_muted(&self, muted: bool) {
        let Some(inner) = &self.inner else { return };
        inner.muted.store(muted, Ordering::SeqCst);
        if muted {
            inner.track.mute();
        } else {
            inner.track.unmute();
        }
    }

    pub fn is_muted(&self) -> bool {
        self.inner
            .as_ref()
            .is_none_or(|inner| inner.track.is_muted())
    }

    pub fn set_input_device(&self, id: &str) -> Result<()> {
        let inner = self.inner.as_ref().ok_or_else(disconnected)?;
        let device = find_input(&inner.audio, id)?;
        inner
            .audio
            .switch_recording_device(&device)
            .map_err(|e| Error::Media(format!("could not switch the microphone: {e}")))
    }

    pub fn set_output_device(&self, id: &str) -> Result<()> {
        let inner = self.inner.as_ref().ok_or_else(disconnected)?;
        let device = find_output(&inner.audio, id)?;
        inner
            .audio
            .switch_playout_device(&device)
            .map_err(|e| Error::Media(format!("could not switch the speaker: {e}")))
    }

    /// Turns this device's camera on and returns where to push its frames. `width` and `height`
    /// are the size the app captures, at most 1280×720 (or 720×1280 upright). When the camera is
    /// already on it is replaced, which is how to change its size.
    ///
    /// The future does not borrow the call, so it can run on another task or thread.
    pub fn start_camera(
        &self,
        width: u32,
        height: u32,
    ) -> impl Future<Output = Result<CameraFeed>> + Send + 'static {
        let parts = self
            .inner
            .as_ref()
            .map(|inner| (inner.room.clone(), inner.camera.clone()));
        async move {
            let (room, camera) = parts.ok_or_else(disconnected)?;
            let mut camera = camera.lock().await;
            if let Some(previous) = camera.take() {
                video::unpublish(&room, previous).await;
            }
            let (feed, published) = video::publish(&room, width, height).await?;
            *camera = Some(published);
            Ok(feed)
        }
    }

    /// Turns this device's camera off for everyone. Release the camera itself in the app.
    pub fn stop_camera(&self) -> impl Future<Output = ()> + Send + 'static {
        let parts = self
            .inner
            .as_ref()
            .map(|inner| (inner.room.clone(), inner.camera.clone()));
        async move {
            let Some((room, camera)) = parts else { return };
            if let Some(published) = camera.lock().await.take() {
                video::unpublish(&room, published).await;
            }
        }
    }

    /// Leaves the room and releases audio devices.
    pub async fn disconnect(mut self) {
        if let Some(inner) = self.inner.take() {
            for task in &inner.tasks {
                task.abort();
            }
            if let Err(e) = inner.room.close().await {
                tracing::debug!(error = %e, "closing the call audio failed");
            }
            drop(inner);
        }
    }
}

impl Drop for CallMedia {
    fn drop(&mut self) {
        let Some(inner) = self.inner.take() else {
            return;
        };
        for task in &inner.tasks {
            task.abort();
        }
        // A LiveKit room stays connected until closed, so close it in the background.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = inner.room.close().await;
                drop(inner);
            });
        }
    }
}

/// Lists input (microphone) devices.
pub fn input_devices() -> Result<Vec<AudioDevice>> {
    let audio = PlatformAudio::new()
        .map_err(|e| Error::Media(format!("could not open the audio devices: {e}")))?;
    Ok(with_default(
        audio
            .recording_devices()
            .map(|d| (d.id.as_str().to_owned(), d.name))
            .collect(),
    ))
}

/// Lists output (speaker/headset) devices.
pub fn output_devices() -> Result<Vec<AudioDevice>> {
    let audio = PlatformAudio::new()
        .map_err(|e| Error::Media(format!("could not open the audio devices: {e}")))?;
    Ok(with_default(
        audio
            .playout_devices()
            .map(|d| (d.id.as_str().to_owned(), d.name))
            .collect(),
    ))
}

/// WebRTC lists the system default first and names it "default …" on macOS and Linux and
/// "Default …" on Windows; when no entry says so, the first one is what it opens by default.
fn with_default(devices: Vec<(String, String)>) -> Vec<AudioDevice> {
    let named = devices
        .iter()
        .position(|(_, name)| name.to_ascii_lowercase().starts_with("default"));
    let default_index = named.or(if devices.is_empty() { None } else { Some(0) });
    devices
        .into_iter()
        .enumerate()
        .map(|(index, (id, name))| AudioDevice {
            id,
            name,
            is_default: Some(index) == default_index,
        })
        .collect()
}

fn find_input(audio: &PlatformAudio, id: &str) -> Result<RecordingDeviceId> {
    audio
        .recording_devices()
        .find(|d| d.id.as_str() == id)
        .map(|d| d.id)
        .ok_or_else(|| Error::Media(format!("no microphone with id {id:?}")))
}

fn find_output(audio: &PlatformAudio, id: &str) -> Result<PlayoutDeviceId> {
    audio
        .playout_devices()
        .find(|d| d.id.as_str() == id)
        .map(|d| d.id)
        .ok_or_else(|| Error::Media(format!("no speaker with id {id:?}")))
}

fn disconnected() -> Error {
    Error::Media("the call audio is disconnected".into())
}

async fn forward_events(
    mut events: mpsc::UnboundedReceiver<RoomEvent>,
    local: String,
    frames: Option<FrameSink>,
    tx: mpsc::UnboundedSender<MediaEvent>,
) {
    let mut present: HashSet<String> = HashSet::new();
    let mut cameras: HashMap<TrackSid, String> = HashMap::new();
    let mut watching = video::Watching::default();
    while let Some(event) = events.recv().await {
        let mut out = Vec::new();
        match &event {
            RoomEvent::TrackSubscribed {
                track: RemoteTrack::Video(track),
                publication,
                participant,
            } if publication.source() == TrackSource::Camera => {
                if let Some(sink) = &frames {
                    watching.start(
                        participant.identity().to_string(),
                        track,
                        publication.clone(),
                        sink.clone(),
                    );
                }
            }
            RoomEvent::TrackUnsubscribed { publication, .. }
            | RoomEvent::TrackUnpublished { publication, .. } => watching.stop(&publication.sid()),
            // Nothing draws the video, so do not pay for it.
            RoomEvent::TrackPublished { publication, .. }
                if frames.is_none() && publication.kind() == TrackKind::Video =>
            {
                publication.set_subscribed(false);
            }
            RoomEvent::Connected {
                participants_with_tracks,
            } if frames.is_none() => participants_with_tracks
                .iter()
                .flat_map(|(_, publications)| publications)
                .filter(|publication| publication.kind() == TrackKind::Video)
                .for_each(|publication| publication.set_subscribed(false)),
            _ => {}
        }
        camera_change(&event, &local, &mut cameras, &mut out);
        match event {
            RoomEvent::Connected {
                participants_with_tracks,
            } => {
                out.push(MediaEvent::State(MediaState::Connected));
                for (participant, publications) in participants_with_tracks {
                    let identity = participant.identity().to_string();
                    if present.insert(identity.clone()) {
                        out.push(MediaEvent::ParticipantJoined {
                            identity: identity.clone(),
                        });
                    }
                    if let Some(publication) =
                        publications.iter().find(|p| p.kind() == TrackKind::Audio)
                    {
                        out.push(MediaEvent::RemoteMuted {
                            identity,
                            muted: publication.is_muted(),
                        });
                    }
                }
            }
            RoomEvent::ParticipantConnected(participant) => {
                let identity = participant.identity().to_string();
                if present.insert(identity.clone()) {
                    out.push(MediaEvent::ParticipantJoined { identity });
                }
            }
            RoomEvent::ParticipantDisconnected(participant) => {
                let identity = participant.identity().to_string();
                if present.remove(&identity) {
                    out.push(MediaEvent::ParticipantLeft { identity });
                }
            }
            RoomEvent::TrackPublished {
                publication,
                participant,
            } if publication.kind() == TrackKind::Audio => {
                out.push(MediaEvent::RemoteMuted {
                    identity: participant.identity().to_string(),
                    muted: publication.is_muted(),
                });
            }
            RoomEvent::ActiveSpeakersChanged { mut speakers } => {
                speakers.sort_by(|a, b| b.audio_level().total_cmp(&a.audio_level()));
                out.push(MediaEvent::ActiveSpeakers {
                    identities: speakers.iter().map(|p| p.identity().to_string()).collect(),
                });
            }
            RoomEvent::TrackMuted {
                participant: Participant::Remote(participant),
                publication,
            } if publication.kind() == TrackKind::Audio => {
                out.push(MediaEvent::RemoteMuted {
                    identity: participant.identity().to_string(),
                    muted: true,
                });
            }
            RoomEvent::TrackUnmuted {
                participant: Participant::Remote(participant),
                publication,
            } if publication.kind() == TrackKind::Audio => {
                out.push(MediaEvent::RemoteMuted {
                    identity: participant.identity().to_string(),
                    muted: false,
                });
            }
            RoomEvent::Reconnecting => out.push(MediaEvent::State(MediaState::Reconnecting)),
            RoomEvent::Reconnected => out.push(MediaEvent::State(MediaState::Connected)),
            RoomEvent::Disconnected { reason } => {
                let _ = tx.send(MediaEvent::State(MediaState::Disconnected {
                    reason: format!("{reason:?}"),
                }));
                return;
            }
            _ => {}
        }
        for event in out {
            if tx.send(event).is_err() {
                return;
            }
        }
    }
    let _ = tx.send(MediaEvent::State(MediaState::Disconnected {
        reason: "closed".into(),
    }));
}

/// Reports whose camera an event turned on or off. A camera is on while a camera track is
/// published and not muted. `live` holds those tracks with their owners: a camera that is
/// replaced announces the new track before the old one ends, and must not look switched off.
fn camera_change(
    event: &RoomEvent,
    local: &str,
    live: &mut HashMap<TrackSid, String>,
    out: &mut Vec<MediaEvent>,
) {
    let mut set = |sid: TrackSid, identity: String, on: bool| {
        let was_on = live.values().any(|owner| *owner == identity);
        if on {
            live.insert(sid, identity.clone());
        } else {
            live.remove(&sid);
        }
        let is_on = live.values().any(|owner| *owner == identity);
        if was_on != is_on {
            out.push(MediaEvent::Camera {
                identity,
                on: is_on,
            });
        }
    };
    match event {
        RoomEvent::Connected {
            participants_with_tracks,
        } => {
            for (participant, publications) in participants_with_tracks {
                for publication in publications {
                    if publication.source() == TrackSource::Camera && !publication.is_muted() {
                        set(publication.sid(), participant.identity().to_string(), true);
                    }
                }
            }
        }
        RoomEvent::TrackPublished {
            publication,
            participant,
        } if publication.source() == TrackSource::Camera => set(
            publication.sid(),
            participant.identity().to_string(),
            !publication.is_muted(),
        ),
        RoomEvent::TrackUnpublished {
            publication,
            participant,
        } if publication.source() == TrackSource::Camera => {
            set(publication.sid(), participant.identity().to_string(), false);
        }
        RoomEvent::LocalTrackPublished { publication, .. }
            if publication.source() == TrackSource::Camera =>
        {
            set(publication.sid(), local.to_owned(), true);
        }
        RoomEvent::LocalTrackUnpublished { publication, .. }
            if publication.source() == TrackSource::Camera =>
        {
            set(publication.sid(), local.to_owned(), false);
        }
        RoomEvent::TrackMuted {
            participant,
            publication,
        } if publication.source() == TrackSource::Camera => {
            set(publication.sid(), participant.identity().to_string(), false);
        }
        RoomEvent::TrackUnmuted {
            participant,
            publication,
        } if publication.source() == TrackSource::Camera => {
            set(publication.sid(), participant.identity().to_string(), true);
        }
        RoomEvent::ParticipantDisconnected(participant) => {
            let identity = participant.identity().to_string();
            let tracks: Vec<TrackSid> = live
                .iter()
                .filter(|(_, owner)| **owner == identity)
                .map(|(sid, _)| sid.clone())
                .collect();
            for sid in &tracks {
                live.remove(sid);
            }
            if !tracks.is_empty() {
                out.push(MediaEvent::Camera {
                    identity,
                    on: false,
                });
            }
        }
        _ => {}
    }
}

/// Samples the microphone level from WebRTC's media-source stats, which the platform capture path
/// fills in. Only changes are reported, so a silent or muted mic costs nothing downstream.
async fn report_local_level(
    track: LocalAudioTrack,
    muted: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<MediaEvent>,
) {
    let mut tick = tokio::time::interval(LEVEL_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last = 0.0f32;
    loop {
        tick.tick().await;
        let level = if muted.load(Ordering::SeqCst) {
            0.0
        } else {
            match track.get_stats().await {
                Ok(stats) => stats
                    .iter()
                    .find_map(|s| match s {
                        RtcStats::MediaSource(m) if m.source.kind == "audio" => {
                            Some(m.audio.audio_level as f32)
                        }
                        _ => None,
                    })
                    .unwrap_or(0.0)
                    .clamp(0.0, 1.0),
                Err(_) => continue,
            }
        };
        if (level - last).abs() < 0.005 {
            continue;
        }
        last = level;
        if tx.send(MediaEvent::LocalLevel { level }).is_err() {
            return;
        }
    }
}
