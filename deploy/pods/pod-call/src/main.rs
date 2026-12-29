//! The other ends of a call, for `deploy/pods/two-copies.sh`: people who play a tone and say whom
//! they hear, a stand-in for ring-server's inner port, and a check of a finished recording. It is
//! never part of the image that runs, and outside the workspace, so that its own image is built
//! again only when it changes.
//!
//!   pod-call join URL RING NAME HZ SECONDS   a person on a call
//!   pod-call node URL RING                   which LiveKit copy has the call, and its TURN address
//!   pod-call ring-server                     ring-server's port 8081, directed by POST requests
//!   pod-call listen URL HZ…                  what is in a WAV
//!   pod-call balancer                        a load balancer for LiveKit's port 7880
//!
//! The LiveKit key pair and the media secret come from the environment, as for the real programs. A
//! person whose token comes from ring-server gets it as LIVEKIT_TOKEN, and one who can use nothing but
//! TURN has RELAY_ONLY. A track's name says its tone.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use axum::{
    Router,
    extract::{
        Path, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::StreamExt;
use livekit::{
    options::TrackPublishOptions,
    prelude::*,
    webrtc::{
        audio_frame::AudioFrame,
        audio_source::{AudioSourceOptions, RtcAudioSource, native::NativeAudioSource},
        audio_stream::native::NativeAudioStream,
        peer_connection_factory::IceTransportsType,
    },
};
use livekit_api::access_token::{AccessToken, VideoGrants};
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{broadcast, mpsc},
};

const RATE: u32 = 48_000;
/// How finely hearing is measured.
const WINDOW: Duration = Duration::from_millis(100);

#[tokio::main]
async fn main() -> Result<()> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["join", url, ring, name, hz, seconds] => {
            join(url, ring, name, hz.parse()?, seconds.parse()?).await
        }
        ["node", url, ring] => node(url, ring).await,
        ["ring-server"] => ring_server().await,
        ["listen", url, ref tones @ ..] => listen(url, tones).await,
        ["balancer"] => balancer().await,
        _ => bail!("see the top of this file for how to call it"),
    }
}

fn say(what: &str) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = now.as_secs() % 86_400;
    println!(
        "{:02}:{:02}:{:02}.{} {what}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        now.subsec_millis() / 100
    );
}

fn token(identity: &str, ring: &str, hidden: bool) -> Result<String> {
    let key = std::env::var("RING_LIVEKIT_API_KEY").context("RING_LIVEKIT_API_KEY")?;
    let secret = std::env::var("RING_LIVEKIT_API_SECRET").context("RING_LIVEKIT_API_SECRET")?;
    let grants = VideoGrants {
        room_join: true,
        room: ring.to_owned(),
        can_publish: Some(!hidden),
        can_subscribe: Some(true),
        hidden,
        recorder: hidden,
        ..Default::default()
    };
    Ok(AccessToken::with_api_key(&key, &secret)
        .with_identity(identity)
        .with_ttl(Duration::from_secs(6 * 3600))
        .with_grants(grants)
        .to_jwt()?)
}

/// How much of the sound in `samples` is a tone of `hz`, from 0 to 1 (Goertzel's algorithm).
fn share(samples: &[i16], hz: f64) -> f64 {
    let step = 2.0 * (std::f64::consts::TAU * hz / f64::from(RATE)).cos();
    let (mut last, mut before, mut energy) = (0.0, 0.0, 0.0);
    for sample in samples {
        let sample = f64::from(*sample);
        energy += sample * sample;
        (last, before) = (sample + step * last - before, last);
    }
    // Quieter than any tone here: comfort noise.
    if energy / (samples.len().max(1) as f64) < 10_000.0 {
        return 0.0;
    }
    let power = last * last + before * before - step * last * before;
    2.0 * power / (samples.len() as f64 * energy)
}

/// Two people at once leave half of the sound to each.
const HEARD: f64 = 0.2;

/// So many windows without a tone are a hole that the recording's codec made, and not a gap.
const HOLE: u32 = 4;

/// When somebody was heard.
#[derive(Default)]
struct Hearing {
    windows: u32,
    gap: u32,
    longest: u32,
}

impl Hearing {
    /// Notes the next window. Returns how long somebody was away once they are heard again.
    fn note(&mut self, heard: bool) -> Option<Duration> {
        if !heard {
            self.gap += 1;
            // Silence before the first sound is not a gap.
            if self.windows > 0 {
                self.longest = self.longest.max(self.gap);
            }
            return None;
        }
        self.windows += 1;
        let gap = std::mem::take(&mut self.gap);
        (gap > 2 || self.windows == 1).then(|| WINDOW * gap)
    }

    fn summary(&self) -> String {
        format!(
            "{:.1} s, longest gap {:.1} s",
            (WINDOW * self.windows).as_secs_f64(),
            (WINDOW * self.longest).as_secs_f64()
        )
    }
}

/// A person on a call: plays a tone, and says whom they hear and what happens to the connection.
/// When LiveKit ends the connection for good, they join again, as Ring's apps do.
async fn join(url: &str, ring: &str, name: &str, hz: f64, seconds: u64) -> Result<()> {
    let token = match std::env::var("LIVEKIT_TOKEN") {
        Ok(token) => token,
        Err(_) => token(name, ring, false)?,
    };
    let until = tokio::time::Instant::now() + Duration::from_secs(seconds);
    let heard: Arc<Mutex<HashMap<String, Hearing>>> = Arc::default();
    while tokio::time::Instant::now() < until {
        let started = Instant::now();
        let connected = Room::connect(url, &token, {
            let mut options = RoomOptions::default();
            options.auto_subscribe = true;
            if std::env::var("RELAY_ONLY").is_ok() {
                options.rtc_config.ice_transport_type = IceTransportsType::Relay;
            }
            options
        })
        .await;
        let (room, mut events) = match connected {
            Ok(connected) => connected,
            Err(e) => {
                say(&format!("cannot join: {e}"));
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        say(&format!(
            "joined in {:.1} s, room {}",
            started.elapsed().as_secs_f64(),
            room.maybe_sid().map_or_else(String::new, |s| s.to_string())
        ));
        let tone = tokio::spawn(play(publish(&room, hz).await?, hz));
        loop {
            let event = tokio::select! {
                event = events.recv() => event,
                _ = tokio::time::sleep_until(until) => break,
            };
            match event {
                Some(RoomEvent::TrackSubscribed {
                    track: RemoteTrack::Audio(track),
                    publication,
                    participant,
                }) => {
                    let who = participant.identity().to_string();
                    let Ok(hz) = publication.name().parse() else {
                        continue;
                    };
                    let heard = heard.clone();
                    tokio::spawn(hear(track, who, hz, heard));
                }
                Some(RoomEvent::Disconnected { reason }) => {
                    say(&format!("disconnected: {reason:?}"));
                    break;
                }
                Some(RoomEvent::ConnectionStateChanged(state)) => say(&format!("{state:?}")),
                Some(RoomEvent::ParticipantConnected(p)) => say(&format!("{} came", p.identity())),
                Some(RoomEvent::ParticipantDisconnected(p)) => {
                    say(&format!("{} left", p.identity()));
                }
                Some(_) => {}
                None => break,
            }
        }
        tone.abort();
        let _ = room.close().await;
    }
    let heard = heard.lock().unwrap();
    for (who, hearing) in heard.iter() {
        say(&format!("total: heard {who} for {}", hearing.summary()));
    }
    if heard.is_empty() {
        say("total: heard nobody");
    }
    Ok(())
}

async fn publish(room: &Room, hz: f64) -> Result<NativeAudioSource> {
    let source = AudioSourceOptions {
        echo_cancellation: false,
        noise_suppression: false,
        auto_gain_control: false,
    };
    let source = NativeAudioSource::new(source, RATE, 1, 100);
    let track = LocalAudioTrack::create_audio_track(
        &hz.to_string(),
        RtcAudioSource::Native(source.clone()),
    );
    let options = TrackPublishOptions {
        source: TrackSource::Microphone,
        dtx: false,
        ..Default::default()
    };
    room.local_participant()
        .publish_track(LocalTrack::Audio(track), options)
        .await
        .context("could not publish the tone")?;
    Ok(source)
}

async fn play(source: NativeAudioSource, hz: f64) {
    let mut at = 0u64;
    loop {
        let data: Vec<i16> = (0..RATE / 100)
            .map(|_| {
                at += 1;
                let angle = std::f64::consts::TAU * hz * at as f64 / f64::from(RATE);
                (angle.sin() * 8000.0) as i16
            })
            .collect();
        let frame = AudioFrame {
            samples_per_channel: data.len() as u32,
            data: data.into(),
            sample_rate: RATE,
            num_channels: 1,
        };
        if source.capture_frame(&frame).await.is_err() {
            return;
        }
    }
}

/// Listens to one track until it ends.
async fn hear(
    track: RemoteAudioTrack,
    who: String,
    hz: f64,
    heard: Arc<Mutex<HashMap<String, Hearing>>>,
) {
    let mut stream = NativeAudioStream::new(track.rtc_track(), RATE as i32, 1);
    let mut samples: Vec<i16> = Vec::new();
    let length = RATE as usize / 10;
    let mut last = Instant::now();
    while let Some(frame) = stream.next().await {
        samples.extend_from_slice(&frame.data);
        // A track that stopped for a while: those windows were silent.
        let stalled = (last.elapsed().as_millis() / WINDOW.as_millis()).saturating_sub(2);
        last = Instant::now();
        while samples.len() >= length {
            let window: Vec<i16> = samples.drain(..length).collect();
            let mut heard = heard.lock().unwrap();
            let hearing = heard.entry(who.clone()).or_default();
            for _ in 0..stalled {
                hearing.note(false);
            }
            if let Some(gap) = hearing.note(share(&window, hz) > HEARD) {
                say(&format!("hears {who} after {:.1} s", gap.as_secs_f64()));
            }
        }
    }
    say(&format!("{who}'s track ended"));
}

/// Joins without sound and tells what LiveKit answered.
async fn node(url: &str, ring: &str) -> Result<()> {
    let token = token("observer", ring, true)?;
    let (client, answer, _events) =
        livekit_signaling::SignalClient::connect(url, &token, Default::default(), None).await?;
    let node = answer.server_info.unwrap_or_default().node_id;
    let turn: Vec<String> = answer
        .ice_servers
        .into_iter()
        .flat_map(|s| s.urls)
        .collect();
    println!("{node} {}", turn.join(" "));
    client.close().await;
    Ok(())
}

/// The stand-in for ring-server: its workers, what they said, and what LiveKit reported.
#[derive(Clone, Default)]
struct Server(Arc<Mutex<Inner>>);

#[derive(Default)]
struct Inner {
    workers: HashMap<String, mpsc::UnboundedSender<Value>>,
    said: Vec<String>,
}

impl Server {
    fn note(&self, line: String) {
        say(&line);
        self.0.lock().unwrap().said.push(line);
    }

    fn send(&self, worker: &str, command: Value) -> StatusCode {
        let sent = self
            .0
            .lock()
            .unwrap()
            .workers
            .get(worker)
            .is_some_and(|w| w.send(command).is_ok());
        if sent {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        }
    }
}

async fn ring_server() -> Result<()> {
    let router = Router::new()
        .route("/internal/media", get(media))
        .route("/internal/livekit/webhook", post(webhook))
        .route("/test/said", get(said))
        .route("/test/start/{worker}/{ring}", post(start))
        .route("/test/stop/{worker}/{ring}", post(stop))
        .route("/test/finish/{worker}/{ring}", post(finish))
        .route("/test/convert/{worker}/{ring}", post(convert))
        .with_state(Server::default());
    let listener = TcpListener::bind("0.0.0.0:8081").await?;
    axum::serve(listener, router).await?;
    Ok(())
}

async fn said(State(server): State<Server>) -> String {
    server.0.lock().unwrap().said.join("\n") + "\n"
}

async fn webhook(State(server): State<Server>, body: String) {
    let event: Value = serde_json::from_str(&body).unwrap_or_default();
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    server.note(format!(
        "livekit {} {} {}",
        text(&event["event"]),
        text(&event["room"]["name"]),
        text(&event["participant"]["identity"])
    ));
}

async fn start(
    State(server): State<Server>,
    Path((worker, ringid)): Path<(String, String)>,
) -> StatusCode {
    match token("ring:recorder", &ringid, true) {
        Ok(token) => record(&server, &worker, ringid, token),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// The call is over and its worker is gone: only its recording has to be finished.
async fn finish(
    State(server): State<Server>,
    Path((worker, ringid)): Path<(String, String)>,
) -> StatusCode {
    record(&server, &worker, ringid, String::new())
}

fn record(server: &Server, worker: &str, ringid: String, token: String) -> StatusCode {
    // Whoever is not a carbon with a device is heard anyway: nobody is transcribed here.
    let command = json!({
        "type": "recorder.start",
        "ringid": ringid,
        "token": token,
        "roster": [],
        "s3_key": format!("test/calls/{ringid}.m4a"),
    });
    server.send(worker, command)
}

async fn stop(
    State(server): State<Server>,
    Path((worker, ringid)): Path<(String, String)>,
) -> StatusCode {
    server.send(&worker, json!({"type": "recorder.stop", "ringid": ringid}))
}

async fn convert(
    State(server): State<Server>,
    Path((worker, ring)): Path<(String, String)>,
) -> StatusCode {
    let command = json!({
        "type": "audio.convert",
        "from_key": format!("test/calls/{ring}.m4a"),
        "to_key": format!("test/converted/{ring}.wav"),
    });
    server.send(&worker, command)
}

async fn media(
    State(server): State<Server>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let wanted = format!(
        "Bearer {}",
        std::env::var("RING_MEDIA_SECRET").unwrap_or_default()
    );
    if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some(&wanted) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    upgrade.on_upgrade(move |socket| worker(server, socket))
}

async fn worker(server: Server, mut socket: WebSocket) {
    let (commands, mut outgoing) = mpsc::unbounded_channel::<Value>();
    let mut id = String::new();
    loop {
        tokio::select! {
            Some(command) = outgoing.recv() => {
                if socket.send(Message::Text(command.to_string().into())).await.is_err() { break }
            }
            message = socket.recv() => match message {
                Some(Ok(Message::Text(text))) => {
                    let message: Value = serde_json::from_str(&text).unwrap_or_default();
                    if message["type"] == "hello" {
                        id = message["worker_id"].as_str().unwrap_or_default().to_owned();
                        server.0.lock().unwrap().workers.insert(id.clone(), commands.clone());
                    }
                    server.note(format!("{id} {text}"));
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => break,
            }
        }
    }
    server.0.lock().unwrap().workers.remove(&id);
    server.note(format!("{id} gone"));
}

/// Stands in for the load balancer before LiveKit's copies. New connections go to its hosts in turn,
/// and to the next one when a host does not answer. On port 7000 the test directs it:
/// `POST /hosts/a,b` says which hosts get new connections from now on, and `POST /cut/a` ends the
/// connections to a host, as a load balancer does when a stopping copy takes too long.
async fn balancer() -> Result<()> {
    let hosts = Arc::new(Mutex::new(Vec::<String>::new()));
    let (cut, _) = broadcast::channel::<String>(16);
    let set = {
        let hosts = hosts.clone();
        move |Path(names): Path<String>| async move {
            say(&format!("new connections go to {names}"));
            *hosts.lock().unwrap() = names.split(',').map(str::to_owned).collect();
        }
    };
    let end = {
        let cut = cut.clone();
        move |Path(host): Path<String>| async move {
            let _ = cut.send(host);
        }
    };
    let control = TcpListener::bind("0.0.0.0:7000").await?;
    let router = Router::new()
        .route("/hosts/{names}", post(set))
        .route("/cut/{host}", post(end));
    tokio::spawn(async move { axum::serve(control, router).await });
    let listener = TcpListener::bind("0.0.0.0:7880").await?;
    let turn = Arc::new(AtomicUsize::new(0));
    loop {
        let (mut from, _) = listener.accept().await?;
        let mut hosts = hosts.lock().unwrap().clone();
        let mut cut = cut.subscribe();
        let turn = turn.fetch_add(1, Ordering::Relaxed);
        tokio::spawn(async move {
            let first = turn % hosts.len().max(1);
            hosts.rotate_left(first);
            for host in hosts {
                let connect = TcpStream::connect((host.as_str(), 7880));
                let Ok(Ok(mut to)) = tokio::time::timeout(Duration::from_secs(1), connect).await
                else {
                    say(&format!("no connection to {host}"));
                    continue;
                };
                say(&format!("a connection to {host}"));
                let gone = async { while cut.recv().await.is_ok_and(|cut| cut != host) {} };
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut from, &mut to) => {}
                    () = gone => say(&format!("cut a connection to {host}")),
                }
                return;
            }
        });
    }
}

/// Which tones are in a WAV, and where one is missing.
async fn listen(url: &str, tones: &[&str]) -> Result<()> {
    let wav = reqwest::get(url).await?.error_for_status()?.bytes().await?;
    let samples: Vec<i16> = wav
        .get(44..)
        .context("not a WAV")?
        .as_chunks()
        .0
        .iter()
        .map(|pair| i16::from_le_bytes(*pair))
        .collect();
    println!("{:.1} s", samples.len() as f64 / f64::from(RATE));
    // How loud each second is, and how much of it is each tone. It tells silence from noise.
    for (second, part) in samples.chunks(RATE as usize).enumerate() {
        let power = part.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / part.len() as f64;
        let shares: Vec<String> = tones
            .iter()
            .filter_map(|tone| Some(format!("{:.2}", share(part, tone.parse().ok()?))))
            .collect();
        println!(
            "second {second}: loudness {:.0}, {}",
            power.sqrt(),
            shares.join(" ")
        );
    }
    for tone in tones {
        let hz: f64 = tone.parse()?;
        let mut hearing = Hearing::default();
        let mut holes = 0;
        for window in samples.chunks(RATE as usize / 10) {
            // Is this person there at all? The recording's codec is made for voices. After a long
            // silence it leaves holes in a steady tone, but none in speech.
            let there = window
                .chunks(RATE as usize / 50)
                .any(|part| share(part, hz) > HEARD);
            let gap = hearing.gap;
            if there && hearing.windows > 0 && gap <= HOLE {
                holes += gap;
            }
            hearing.note(there);
        }
        // Somebody who is back after less than half a second was there all the time.
        hearing.windows += holes;
        println!(
            "{tone} Hz: {}, {:.1} s of it in short holes",
            hearing.summary(),
            (WINDOW * holes).as_secs_f64()
        );
    }
    Ok(())
}
