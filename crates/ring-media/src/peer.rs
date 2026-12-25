//! GPT-Live over WebRTC, the only way it takes video. The session's events go over a data channel
//! and are the same as over the WebSocket; the call's audio and one video track are sent as media,
//! and the voice comes back as a media track. Ring is the client here: OpenAI answers its offer.

use std::{
    collections::VecDeque,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::StreamExt;
use livekit::webrtc::{
    MediaType, audio_source::native::NativeAudioSource, audio_stream::native::NativeAudioStream,
    peer_connection_factory::native::PeerConnectionFactoryExt, prelude::*,
    video_source::native::NativeVideoSource,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use crate::{
    audio::LIVE_RATE,
    live::AUDIBLE,
    room::{Playout, voice_options},
};

const SESSIONS_URL: &str = "https://api.openai.com/v1/live/sessions";
/// The data channel OpenAI expects.
const EVENTS: &str = "oai-events";
/// How long to wait for this host's own network addresses before offering those found so far.
const GATHER_TIMEOUT: Duration = Duration::from_secs(3);
/// Jitter allowance for the call's audio on its way to GPT-Live. It is mixed on a steady 20 ms
/// tick, so little is enough.
const MIC_PRIME: Duration = Duration::from_millis(40);
/// Media runs in real time, so what a voice said before its track arrived (the pre-roll) puts the
/// call's audio behind. While it is further behind than this, pauses are cut short.
const MIC_BEHIND: Duration = Duration::from_millis(80);
/// The part of a pause that is always kept, so that words stay apart.
const PAUSE_KEPT: usize = 4;
/// GPT-Live's track goes on through its silences. They are left out after this long, so that
/// nothing it says waits behind them.
const VOICE_TAIL: usize = 30;
/// What is kept from before it speaks again: the soft start of a word.
const VOICE_LEAD: usize = 4;
/// Enough for a sharp 1280×720 picture a couple of times a second, from the first one on.
const VIDEO_BITRATE: BitrateSettings = BitrateSettings {
    min_bitrate_bps: None,
    start_bitrate_bps: Some(1_000_000),
    max_bitrate_bps: Some(2_500_000),
};

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(reqwest::Client::new);

/// The one video format GPT-Live takes.
fn h264(factory: &PeerConnectionFactory) -> Vec<RtpCodecCapability> {
    factory
        .get_rtp_sender_capabilities(MediaType::Video)
        .codecs
        .into_iter()
        .filter(|c| c.mime_type.eq_ignore_ascii_case("video/h264"))
        .collect()
}

/// Whether this build of libwebrtc can encode video for GPT-Live.
pub fn can_show() -> bool {
    !h264(&PeerConnectionFactory::default()).is_empty()
}

/// What arrives from GPT-Live.
pub enum Incoming {
    Event(Value),
    Audio(Vec<i16>),
    /// The connection failed or was closed.
    Lost(&'static str),
}

pub struct Peer {
    connection: PeerConnection,
    events: DataChannel,
    incoming: mpsc::UnboundedReceiver<Incoming>,
    mic: Playout,
    pauses: Pauses,
    camera: RtpSender,
    /// Made with the first picture: a source sends black frames until it is given one.
    pictures: Option<NativeVideoSource>,
    showing: bool,
    /// Reads the voice's track.
    voice: Arc<Mutex<Option<tokio::task::AbortHandle>>>,
    /// This connection's own. libwebrtc shuts a factory's audio down when its last connection
    /// closes, and the LiveKit binding never starts it again: every later voice would be silent.
    factory: PeerConnectionFactory,
}

impl Peer {
    /// Opens a session and returns once GPT-Live reports it started. `session` is the
    /// `session.start` object without an audio format, which WebRTC negotiates itself.
    pub async fn connect(api_key: &str, session: &Value) -> Result<Self> {
        let (tx, incoming) = mpsc::unbounded_channel();
        let mut config = RtcConfiguration::default();
        config.continual_gathering_policy = ContinualGatheringPolicy::GatherOnce;
        let factory = PeerConnectionFactory::default();
        let connection = factory
            .create_peer_connection(config)
            .map_err(rtc("create the connection"))?;

        let source =
            NativeAudioSource::new(voice_options(), LIVE_RATE, 1, Playout::SOURCE_QUEUE_MS);
        let track = factory.create_audio_track("call", source.clone());
        connection
            .add_transceiver(track.into(), transceiver(RtpTransceiverDirection::SendRecv))
            .map_err(rtc("add the audio"))?;
        // One video track, there from the start: adding it later would take a new session.
        let video = connection
            .add_transceiver_for_media(
                MediaType::Video,
                transceiver(RtpTransceiverDirection::SendOnly),
            )
            .map_err(rtc("add the video"))?;
        video
            .set_codec_preferences(h264(&factory))
            .map_err(rtc("choose H.264"))?;

        let events = connection
            .create_data_channel(EVENTS, DataChannelInit::default())
            .map_err(rtc("open the data channel"))?;
        let on_event = tx.clone();
        events.on_message(Some(Box::new(
            move |message| match serde_json::from_slice(message.data) {
                Ok(event) => drop(on_event.send(Incoming::Event(event))),
                Err(e) => tracing::warn!("malformed GPT-Live event: {e}"),
            },
        )));
        let on_channel = tx.clone();
        events.on_state_change(Some(Box::new(move |state| {
            if state == DataChannelState::Closed {
                let _ = on_channel.send(Incoming::Lost("the event channel closed"));
            }
        })));
        let on_state = tx.clone();
        connection.on_connection_state_change(Some(Box::new(move |state| {
            if state == PeerConnectionState::Failed {
                let _ = on_state.send(Incoming::Lost("the media connection failed"));
            }
        })));
        let voice = Arc::new(Mutex::new(None));
        let (runtime, reader) = (tokio::runtime::Handle::current(), voice.clone());
        connection.on_track(Some(Box::new(move |event| {
            if let MediaStreamTrack::Audio(track) = event.track {
                let task = runtime.spawn(read_voice(track, tx.clone()));
                *reader.lock().unwrap() = Some(task.abort_handle());
            }
        })));

        let mut peer = Self {
            camera: video.sender(),
            mic: Playout::start(source, LIVE_RATE, MIC_PRIME),
            pauses: Pauses::default(),
            connection,
            events,
            incoming,
            pictures: None,
            showing: false,
            voice,
            factory,
        };
        let offer = peer.offer().await?;
        let answer = negotiate(api_key, session, &offer).await?;
        let answer = SessionDescription::parse(&answer, SdpType::Answer)
            .map_err(|e| anyhow!("GPT-Live's answer is not valid: {e}"))?;
        peer.connection
            .set_remote_description(answer)
            .await
            .map_err(rtc("accept GPT-Live's answer"))?;
        if let Err(e) = peer.connection.set_bitrate(VIDEO_BITRATE) {
            tracing::debug!("video bitrate not set: {}", e.message);
        }
        loop {
            match peer.next().await? {
                Incoming::Event(event) if event["type"] == "session.started" => return Ok(peer),
                Incoming::Event(event) if event["type"] == "error" => bail!(
                    "GPT-Live refused the session: {}",
                    event["error"]["code"].as_str().unwrap_or("unknown error")
                ),
                _ => {}
            }
        }
    }

    /// The offer with this host's addresses in it. OpenAI's API takes a single, complete offer.
    async fn offer(&self) -> Result<String> {
        let candidates = Arc::new(Mutex::new(Vec::new()));
        let found = candidates.clone();
        self.connection
            .on_ice_candidate(Some(Box::new(move |candidate| {
                let line = (candidate.sdp_mline_index(), candidate.candidate());
                found.lock().unwrap().push(line);
            })));
        let (done, mut gathered) = watch::channel(false);
        self.connection
            .on_ice_gathering_state_change(Some(Box::new(move |state| {
                if state == IceGatheringState::Complete {
                    let _ = done.send(true);
                }
            })));
        let offer = self
            .connection
            .create_offer(OfferOptions {
                offer_to_receive_audio: true,
                ..Default::default()
            })
            .await
            .map_err(rtc("make an offer"))?;
        let sdp = offer.to_string();
        self.connection
            .set_local_description(offer)
            .await
            .map_err(rtc("use the offer"))?;
        if tokio::time::timeout(GATHER_TIMEOUT, gathered.wait_for(|done| *done))
            .await
            .is_err()
        {
            tracing::debug!("still gathering addresses; offering those found so far");
        }
        let candidates = candidates.lock().unwrap().clone();
        Ok(with_candidates(&sdp, &candidates))
    }

    pub fn send(&self, event: &Value) -> Result<()> {
        self.events
            .send(event.to_string().as_bytes(), false)
            .map_err(|e| anyhow!("GPT-Live connection lost: {e}"))
    }

    /// The next event or piece of the voice. Cancel-safe.
    pub async fn next(&mut self) -> Result<Incoming> {
        match self.incoming.recv().await {
            Some(Incoming::Lost(why)) => bail!("GPT-Live connection lost: {why}"),
            Some(incoming) => Ok(incoming),
            None => bail!("GPT-Live connection lost"),
        }
    }

    /// Queues call audio, which plays to GPT-Live in real time. While it is behind, pauses are
    /// cut short, so it catches up without losing a word.
    pub fn hear(&mut self, samples: &[i16]) {
        for part in samples.chunks(LIVE_RATE as usize / 50) {
            let behind = self.mic.queued() as u128 * 1000 / LIVE_RATE as u128;
            let paused = self.pauses.follow(part);
            if paused <= PAUSE_KEPT || behind <= MIC_BEHIND.as_millis() {
                self.mic.push(part);
            }
        }
    }

    /// Shows GPT-Live the next picture.
    pub fn show(&mut self, picture: I420Buffer) -> Result<()> {
        let source = match &self.pictures {
            Some(source) => source.clone(),
            None => {
                let resolution = VideoResolution {
                    width: picture.width(),
                    height: picture.height(),
                };
                // A couple of pictures a second to be read, not watched: like a shared screen,
                // sharpness goes before smoothness.
                let source = NativeVideoSource::new(resolution, true);
                let track = self.factory.create_video_track("cameras", source.clone());
                self.camera
                    .set_track(Some(track.into()))
                    .map_err(rtc("show video"))?;
                self.showing = true;
                self.pictures.insert(source).clone()
            }
        };
        if !self.showing {
            self.send_video(true)?;
        }
        source.capture_frame(&VideoFrame::new(VideoRotation::VideoRotation0, picture));
        Ok(())
    }

    /// Stops sending video. The track stays, ready for the next picture.
    pub fn stop_showing(&mut self) -> Result<()> {
        if self.showing {
            self.send_video(false)?;
        }
        Ok(())
    }

    fn send_video(&mut self, active: bool) -> Result<()> {
        let mut parameters = self.camera.parameters();
        for encoding in &mut parameters.encodings {
            encoding.active = active;
        }
        self.camera
            .set_parameters(parameters)
            .map_err(rtc("switch video"))?;
        self.showing = active;
        Ok(())
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.connection.close();
        if let Some(reader) = self.voice.lock().unwrap().take() {
            reader.abort();
        }
    }
}

/// Tells pauses from speech by how loud the call's own background is.
#[derive(Default)]
struct Pauses {
    /// Loudness of the last two seconds, in 20 ms parts.
    recent: VecDeque<u32>,
    parts: usize,
}

impl Pauses {
    /// Takes the next 20 ms; returns how many such parts the current pause has lasted, 0 in
    /// speech.
    fn follow(&mut self, part: &[i16]) -> usize {
        let energy: u64 = part.iter().map(|&s| (s as i64 * s as i64) as u64).sum();
        let loudness = (energy / part.len().max(1) as u64).isqrt() as u32;
        self.recent.push_back(loudness);
        if self.recent.len() > 100 {
            self.recent.pop_front();
        }
        let mut sorted: Vec<u32> = self.recent.iter().copied().collect();
        sorted.sort_unstable();
        let background = sorted[sorted.len() / 10];
        let pause = loudness <= (background * 2).max(AUDIBLE as u32 / 2);
        self.parts = if pause { self.parts + 1 } else { 0 };
        self.parts
    }
}

/// Passes on what GPT-Live says, without the silence between.
async fn read_voice(track: RtcAudioTrack, tx: mpsc::UnboundedSender<Incoming>) {
    let mut voice = NativeAudioStream::new(track, LIVE_RATE as i32, 1);
    let mut lead: VecDeque<Vec<i16>> = VecDeque::new();
    let mut silent = VOICE_TAIL;
    while let Some(frame) = voice.next().await {
        let samples = frame.data.into_owned();
        if samples.iter().any(|s| s.unsigned_abs() > AUDIBLE as u16) {
            silent = 0;
        } else {
            silent += 1;
        }
        lead.push_back(samples);
        if silent > VOICE_TAIL {
            if lead.len() > VOICE_LEAD {
                lead.pop_front();
            }
            continue;
        }
        let said = lead.drain(..).flatten().collect();
        if tx.send(Incoming::Audio(said)).is_err() {
            break;
        }
    }
}

/// Has OpenAI start the session for `offer`; returns its answer.
async fn negotiate(api_key: &str, session: &Value, offer: &str) -> Result<String> {
    let response = HTTP
        .post(SESSIONS_URL)
        .bearer_auth(api_key)
        .json(&json!({"session": session, "transport": {"type": "webrtc", "sdp": offer}}))
        .send()
        .await
        .context("could not reach GPT-Live")?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or_default();
    match body["transport"]["sdp"].as_str() {
        Some(answer) if status.is_success() => Ok(answer.to_owned()),
        _ => bail!(
            "GPT-Live refused the session: {} ({status})",
            body["error"]["code"].as_str().unwrap_or("unknown error")
        ),
    }
}

fn transceiver(direction: RtpTransceiverDirection) -> RtpTransceiverInit {
    RtpTransceiverInit {
        direction,
        stream_ids: Vec::new(),
        send_encodings: Vec::new(),
    }
}

fn rtc(what: &'static str) -> impl Fn(RtcError) -> anyhow::Error {
    move |e| anyhow!("could not {what}: {}", e.message)
}

/// Adds each candidate to its media section.
fn with_candidates(sdp: &str, candidates: &[(i32, String)]) -> String {
    let mut out = String::with_capacity(sdp.len() + candidates.len() * 100);
    let mut section = -1;
    let finish = |out: &mut String, section: i32| {
        for (_, candidate) in candidates.iter().filter(|(index, _)| *index == section) {
            out.push_str(&format!("a={candidate}\r\n"));
        }
        if section >= 0 {
            out.push_str("a=end-of-candidates\r\n");
        }
    };
    for line in sdp.lines() {
        if line.starts_with("m=") {
            finish(&mut out, section);
            section += 1;
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    finish(&mut out, section);
    out
}

#[cfg(test)]
mod tests {
    use super::{Pauses, with_candidates};

    /// 20 ms of a tone this loud.
    fn sound(amplitude: i16) -> Vec<i16> {
        (0..480)
            .map(|i| if i % 48 < 24 { amplitude } else { -amplitude })
            .collect()
    }

    #[test]
    fn pauses_are_told_from_speech_in_a_quiet_room_and_a_noisy_one() {
        for (background, speech) in [(0, 2000), (900, 6000)] {
            let mut pauses = Pauses::default();
            for _ in 0..25 {
                pauses.follow(&sound(background));
            }
            assert_eq!(pauses.follow(&sound(background)), 26);
            assert_eq!(pauses.follow(&sound(speech)), 0);
            assert_eq!(pauses.follow(&sound(background)), 1);
        }
    }

    #[test]
    fn this_build_can_encode_video() {
        assert!(super::can_show());
    }

    #[test]
    fn candidates_go_to_their_sections() {
        let sdp = "v=0\r\nm=audio 9\r\na=mid:0\r\nm=video 9\r\na=mid:1\r\n";
        let found = [(0, "candidate:1".to_owned()), (1, "candidate:2".to_owned())];
        assert_eq!(
            with_candidates(sdp, &found),
            "v=0\r\nm=audio 9\r\na=mid:0\r\na=candidate:1\r\na=end-of-candidates\r\n\
             m=video 9\r\na=mid:1\r\na=candidate:2\r\na=end-of-candidates\r\n"
        );
    }
}
