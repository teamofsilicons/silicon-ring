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
    /// A participant's camera went on or off, this device's own included, or they started or
    /// stopped sharing their `screen`. Their pictures are of the screen for as long as they share it.
    Camera {
        identity: String,
        on: bool,
        /// What shows is their screen: show it whole, and never mirrored.
        screen: bool,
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
            let deadline = tokio::time::Instant::now() + Duration::from_millis(700);
            while !unlocked {
                let Ok(Some(event)) = tokio::time::timeout_at(deadline, self.events.recv()).await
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
    /// This device's camera or shared screen while it is on: a person sends one of them at a time.
    /// The lock is held across publishing, so turning them on and off in quick succession happens
    /// in order.
    video: Arc<tokio::sync::Mutex<Option<video::Published>>>,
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

        let mut shown = Shown::default();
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
                    } else if let Some(screen) = picture(publication.source()) {
                        let on = !publication.is_muted();
                        if let Some(event) = shown.set(publication.sid(), &identity, screen, on) {
                            let _ = tx.send(event);
                        }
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
                shown,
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
                    video: Arc::default(),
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
    /// are the size the app captures, at most 1280×720 (or 720×1280 upright). It takes the place
    /// of a camera or screen that is already on, which is how to change a camera's size.
    ///
    /// The future does not borrow the call, so it can run on another task or thread.
    pub fn start_camera(
        &self,
        width: u32,
        height: u32,
    ) -> impl Future<Output = Result<CameraFeed>> + Send + 'static {
        self.start_video(false, width, height)
    }

    /// Shares this device's screen in place of its camera, and returns where to push its frames.
    /// `width` and `height` are the size of the screen or window now; frames of any size are
    /// taken, scaled down to what Ring sends, and sent again while nothing changes. The server
    /// has to list `screen_share`.
    pub fn start_screen(
        &self,
        width: u32,
        height: u32,
    ) -> impl Future<Output = Result<CameraFeed>> + Send + 'static {
        self.start_video(true, width, height)
    }

    fn start_video(
        &self,
        screen: bool,
        width: u32,
        height: u32,
    ) -> impl Future<Output = Result<CameraFeed>> + Send + 'static {
        let parts = self
            .inner
            .as_ref()
            .map(|inner| (inner.room.clone(), inner.video.clone()));
        async move {
            let (room, video) = parts.ok_or_else(disconnected)?;
            let mut video = video.lock().await;
            if let Some(previous) = video.take() {
                video::unpublish(&room, previous).await;
            }
            let (feed, published) = if screen {
                video::publish_screen(&room, width, height).await?
            } else {
                video::publish_camera(&room, width, height).await?
            };
            *video = Some(published);
            Ok(feed)
        }
    }

    /// Takes this device's camera or screen off the call for everyone. Release the camera or the
    /// capture itself in the app.
    pub fn stop_video(&self) -> impl Future<Output = ()> + Send + 'static {
        let parts = self
            .inner
            .as_ref()
            .map(|inner| (inner.room.clone(), inner.video.clone()));
        async move {
            let Some((room, video)) = parts else { return };
            if let Some(published) = video.lock().await.take() {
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
    mut shown: Shown,
    tx: mpsc::UnboundedSender<MediaEvent>,
) {
    let mut present: HashSet<String> = HashSet::new();
    let mut watching = video::Watching::default();
    while let Some(event) = events.recv().await {
        let mut out = Vec::new();
        match &event {
            RoomEvent::TrackSubscribed {
                track: RemoteTrack::Video(track),
                publication,
                participant,
            } if picture(publication.source()).is_some() => {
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
            RoomEvent::TrackMuted { .. } | RoomEvent::TrackUnmuted { .. } => watching.choose(),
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
        camera_change(&event, &local, &mut shown, &mut out);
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

/// Whether a track of this source is a picture, and if so whether it is a shared screen.
fn picture(source: TrackSource) -> Option<bool> {
    match source {
        TrackSource::Camera => Some(false),
        TrackSource::Screenshare => Some(true),
        _ => None,
    }
}

/// Who shows a picture now. A camera or a shared screen is on while its track is published and not
/// muted. The tracks are held with their owners: a camera that is replaced announces the new track
/// before the old one ends, and must not look switched off.
#[derive(Default)]
struct Shown(HashMap<TrackSid, (String, bool)>);

impl Shown {
    /// What `identity` shows: nothing, or a picture that is their screen or not. The screen counts
    /// for somebody who has their camera on too.
    fn of(&self, identity: &str) -> Option<bool> {
        self.0
            .values()
            .filter(|(owner, _)| owner == identity)
            .map(|(_, screen)| *screen)
            .max()
    }

    /// Takes in that a track went on or off, and says what that changed.
    fn set(&mut self, sid: TrackSid, identity: &str, screen: bool, on: bool) -> Option<MediaEvent> {
        let before = self.of(identity);
        if on {
            self.0.insert(sid, (identity.to_owned(), screen));
        } else {
            self.0.remove(&sid);
        }
        self.changed(identity, before)
    }

    fn forget(&mut self, identity: &str) -> Option<MediaEvent> {
        let before = self.of(identity);
        self.0.retain(|_, (owner, _)| owner != identity);
        self.changed(identity, before)
    }

    fn changed(&self, identity: &str, before: Option<bool>) -> Option<MediaEvent> {
        let now = self.of(identity);
        (now != before).then(|| MediaEvent::Camera {
            identity: identity.to_owned(),
            on: now.is_some(),
            screen: now.unwrap_or_default(),
        })
    }
}

/// Reports whose camera or screen an event turned on or off.
fn camera_change(event: &RoomEvent, local: &str, shown: &mut Shown, out: &mut Vec<MediaEvent>) {
    let mut set = |sid: TrackSid, source: TrackSource, identity: &str, on: bool| {
        if let Some(screen) = picture(source) {
            out.extend(shown.set(sid, identity, screen, on));
        }
    };
    match event {
        RoomEvent::Connected {
            participants_with_tracks,
        } => {
            for (participant, publications) in participants_with_tracks {
                for publication in publications {
                    set(
                        publication.sid(),
                        publication.source(),
                        participant.identity().as_str(),
                        !publication.is_muted(),
                    );
                }
            }
        }
        RoomEvent::TrackPublished {
            publication,
            participant,
        } => set(
            publication.sid(),
            publication.source(),
            participant.identity().as_str(),
            !publication.is_muted(),
        ),
        RoomEvent::TrackUnpublished {
            publication,
            participant,
        } => set(
            publication.sid(),
            publication.source(),
            participant.identity().as_str(),
            false,
        ),
        RoomEvent::LocalTrackPublished { publication, .. } => {
            set(publication.sid(), publication.source(), local, true);
        }
        RoomEvent::LocalTrackUnpublished { publication, .. } => {
            set(publication.sid(), publication.source(), local, false);
        }
        RoomEvent::TrackMuted {
            participant,
            publication,
        } => set(
            publication.sid(),
            publication.source(),
            participant.identity().as_str(),
            false,
        ),
        RoomEvent::TrackUnmuted {
            participant,
            publication,
        } => set(
            publication.sid(),
            publication.source(),
            participant.identity().as_str(),
            true,
        ),
        RoomEvent::ParticipantDisconnected(participant) => {
            out.extend(shown.forget(participant.identity().as_str()));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_screen_counts_before_the_camera_of_the_same_person() {
        let sid = |id: &str| TrackSid::try_from(id.to_owned()).unwrap();
        let event = |on, screen| {
            Some(MediaEvent::Camera {
                identity: "carbon:a:1".into(),
                on,
                screen,
            })
        };
        let mut shown = Shown::default();
        let mut set = |id, screen, on| shown.set(sid(id), "carbon:a:1", screen, on);
        assert_eq!(set("TR_camera", false, true), event(true, false));
        assert_eq!(set("TR_screen", true, true), event(true, true));
        // The camera behind the screen changes nothing that shows.
        assert_eq!(set("TR_camera", false, false), None);
        assert_eq!(set("TR_camera", false, true), None);
        assert_eq!(set("TR_screen", true, false), event(true, false));
        // A camera that is replaced announces the new track first.
        assert_eq!(set("TR_other", false, true), None);
        assert_eq!(set("TR_camera", false, false), None);
        assert_eq!(set("TR_other", false, false), event(false, false));

        shown.set(sid("TR_screen"), "carbon:a:1", true, true);
        shown.set(sid("TR_b"), "carbon:b:1", false, true);
        assert_eq!(shown.forget("carbon:a:1"), event(false, false));
        assert_eq!(shown.forget("carbon:a:1"), None);
        assert_eq!(shown.of("carbon:b:1"), Some(false));
    }
}
