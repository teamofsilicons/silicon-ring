//! The links to ring-media (`GET /internal/media` on the internal port).
//!
//! Each call belongs to one worker, which is one ring-media process. A command is a row written with
//! the change it follows from; the copy that holds the worker's socket sends it and deletes it once
//! the worker has it. So a command may arrive twice, but it is never lost, and those of one call
//! arrive in their order. When a worker is gone, its calls move to another one, which gets their
//! state as it is then.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::SinkExt;
use futures_util::stream::{SplitSink, StreamExt};
use ring_proto::internal::{FromMedia, RosterMember, ToMedia};
use ring_proto::{AccountKind, CallState, RecordingStatus, RepresentativeStatus};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use crate::app::AppState;
use crate::calls::{self, CallData, Effects, engine};
use crate::db::{Conn, Result, exec, maybe, rows, value, values};
use crate::error::{ApiError, ApiResult};
use crate::events::{self, Wake};
use crate::timers;
use crate::util::{new_id, secret_eq};

/// A worker that does not say its own id. There is only one of those.
const LEGACY: &str = "legacy";
/// A worker that has answered nothing for this long gets no new calls, and is gone soon after.
const GONE_MS: i64 = 15_000;
const PING_EVERY: Duration = Duration::from_secs(5);
/// A worker is there as long as it answered within this time.
const ANSWERS_WITHIN: Duration = Duration::from_secs(10);
/// A socket that brings nothing for this long is dead.
const SILENCE: Duration = Duration::from_secs(20);
/// What ring-media says when it heard nobody. Asking again would not change it.
const NO_AUDIO: &str = "no audio was recorded";
/// A recording that failed is tried again this long after its call, and during it.
const RECORD_AGAIN: Duration = Duration::from_secs(5);
const FINISH_AGAIN: Duration = Duration::from_secs(120);

/// The workers connected to this copy: only what wakes the task that writes to each of them, so it
/// may live in memory.
#[derive(Default)]
pub struct MediaLinks {
    open: Mutex<HashMap<String, (String, Arc<Notify>)>>,
}

impl MediaLinks {
    fn open(&self) -> std::sync::MutexGuard<'_, HashMap<String, (String, Arc<Notify>)>> {
        self.open.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// There are commands for this worker.
    pub fn wake(&self, worker_id: &str) {
        if let Some((_, wake)) = self.open().get(worker_id) {
            wake.notify_one();
        }
    }

    pub fn wake_all(&self) {
        for (_, wake) in self.open().values() {
            wake.notify_one();
        }
    }

    fn attach(&self, worker_id: &str, connection: &str, wake: Arc<Notify>) {
        self.open()
            .insert(worker_id.into(), (connection.into(), wake));
    }

    fn detach(&self, worker_id: &str, connection: &str) {
        let mut open = self.open();
        if open.get(worker_id).is_some_and(|(c, _)| c == connection) {
            open.remove(worker_id);
        }
    }
}

// ---- sending -------------------------------------------------------------------------------------

/// The call a command belongs to.
fn call_of(command: &ToMedia) -> Option<&str> {
    match command {
        ToMedia::RepresentativeStart { ringid, .. }
        | ToMedia::RepresentativeStop { ringid, .. }
        | ToMedia::RepresentativeMessage { ringid, .. }
        | ToMedia::RosterChanged { ringid, .. }
        | ToMedia::AuthorityChanged { ringid, .. }
        | ToMedia::RecorderStart { ringid, .. }
        | ToMedia::RecorderStop { ringid }
        | ToMedia::VoicemailStart { ringid, .. }
        | ToMedia::CallClosed { ringid } => Some(ringid),
        _ => None,
    }
}

/// Whether a command begins something, for which its call needs a worker.
fn starts(command: &ToMedia) -> bool {
    matches!(
        command,
        ToMedia::RepresentativeStart { .. }
            | ToMedia::RecorderStart { .. }
            | ToMedia::VoicemailStart { .. }
    )
}

/// The name of work that belongs to no call and that a worker reports back on.
fn job_of(command: &ToMedia) -> Option<String> {
    match command {
        ToMedia::VoicemailSynthesize { voicemail_id, .. } => Some(synthesis(voicemail_id)),
        ToMedia::AudioConvert { to_key, .. } => Some(conversion(to_key)),
        _ => None,
    }
}

fn synthesis(voicemail_id: &str) -> String {
    format!("synthesize:{voicemail_id}")
}

fn conversion(to_key: &str) -> String {
    format!("convert:{to_key}")
}

/// Sends commands, when the transaction commits. Those of a call need the call's lock.
///
/// While no worker is there, a call's commands are not kept: the worker that gets the call later is
/// told its state as it is then. Work that belongs to no call waits for a worker.
pub async fn send(conn: &mut Conn, commands: &[ToMedia]) -> Result<()> {
    for command in commands {
        if let Some(ringid) = call_of(command) {
            send_to_call(conn, ringid, std::slice::from_ref(command)).await?;
        } else if let Some(key) = job_of(command) {
            let worker = pick(conn, needs_opus(command)).await?;
            exec!(
                conn,
                "INSERT INTO media_jobs (key, worker_id, command, created_at) VALUES ($1, $2, $3, ring_now())
                 ON CONFLICT (key) DO UPDATE SET command = excluded.command",
                &key,
                worker.as_deref(),
                json(command)
            )?;
            if let Some(worker_id) = worker {
                events::wake(conn, &Wake::Media { worker_id }).await?;
            }
        } else if let ToMedia::VoicemailStop { voicemail_id } = command {
            let ringid: Option<String> = maybe!(
                conn,
                "SELECT ringid FROM voicemails WHERE voicemail_id = $1",
                voicemail_id
            )?;
            if let Some(ringid) = ringid {
                send_to_call(conn, &ringid, std::slice::from_ref(command)).await?;
            }
        } else {
            let worker = pick(conn, false).await?;
            // A greeting that is only prepared is made again when somebody needs it.
            if worker.is_some() || !matches!(command, ToMedia::GreetingPrepare { .. }) {
                store(conn, worker.as_deref(), None, std::slice::from_ref(command)).await?;
            }
        }
    }
    Ok(())
}

/// Sends what a call may need soon (its greetings) to the worker that has the call, else to any.
pub async fn send_for(conn: &mut Conn, ringid: &str, commands: &[ToMedia]) -> Result<()> {
    if !send_to_call(conn, ringid, commands).await? {
        send(conn, commands).await?;
    }
    Ok(())
}

/// Sends commands to the call's worker. Returns whether it has one; the first command that starts
/// something gives it one.
pub async fn send_to_call(conn: &mut Conn, ringid: &str, commands: &[ToMedia]) -> Result<bool> {
    let closed = commands
        .iter()
        .any(|c| matches!(c, ToMedia::CallClosed { .. }));
    let has: Option<(String, bool)> = crate::db::row!(
        conn,
        "SELECT m.worker_id, m.closed_at IS NOT NULL AND NOT EXISTS (
             SELECT 1 FROM media_workers w WHERE w.worker_id = m.worker_id AND w.seen_at >= ring_now() - $2)
         FROM media_calls m WHERE m.ringid = $1",
        ringid,
        GONE_MS
    )?;
    let worker_id = match has {
        // The calls of a worker that is gone move all at once (`tend`), but only running ones.
        Some((worker_id, false)) => worker_id,
        _ if commands.iter().any(starts) => {
            let Some(worker_id) = pick(conn, false).await? else {
                return Ok(false);
            };
            assign(conn, ringid, &worker_id).await?;
            worker_id
        }
        _ => return Ok(false),
    };
    if closed {
        exec!(
            conn,
            "UPDATE media_calls SET closed_at = ring_now() WHERE ringid = $1",
            ringid
        )?;
    }
    store(conn, Some(&worker_id), Some(ringid), commands).await?;
    Ok(true)
}

async fn assign(conn: &mut Conn, ringid: &str, worker_id: &str) -> Result<()> {
    exec!(
        conn,
        "INSERT INTO media_calls (ringid, worker_id, closed_at)
           SELECT ringid, $2, CASE WHEN state = 'ended' THEN ring_now() END FROM calls WHERE ringid = $1
         ON CONFLICT (ringid) DO UPDATE SET worker_id = excluded.worker_id, closed_at = excluded.closed_at",
        ringid,
        worker_id
    )?;
    Ok(())
}

/// The connected worker with the fewest calls that takes new ones. It is not taken for gone before
/// this transaction ends.
async fn pick(conn: &mut Conn, opus: bool) -> Result<Option<String>> {
    maybe!(
        conn,
        "SELECT w.worker_id FROM media_workers w
         WHERE NOT w.draining AND w.seen_at >= ring_now() - $1 AND (w.stores_opus OR NOT $2)
         ORDER BY (SELECT count(*) FROM media_calls m WHERE m.worker_id = w.worker_id AND m.closed_at IS NULL), w.worker_id
         LIMIT 1 FOR KEY SHARE OF w SKIP LOCKED",
        GONE_MS,
        opus
    )
}

fn needs_opus(command: &ToMedia) -> bool {
    matches!(command, ToMedia::AudioConvert { .. })
}

fn json(command: &ToMedia) -> String {
    serde_json::to_string(command).unwrap_or_default()
}

async fn store(
    conn: &mut Conn,
    worker_id: Option<&str>,
    ringid: Option<&str>,
    commands: &[ToMedia],
) -> Result<()> {
    for command in commands {
        exec!(
            conn,
            "INSERT INTO media_commands (worker_id, ringid, command, created_at) VALUES ($1, $2, $3, ring_now())",
            worker_id,
            ringid,
            json(command)
        )?;
    }
    if let Some(worker_id) = worker_id {
        let worker_id = worker_id.to_string();
        events::wake(conn, &Wake::Media { worker_id }).await?;
    }
    Ok(())
}

// ---- what the workers can do -----------------------------------------------------------------------

/// Whether a worker is there to give something to.
pub async fn is_connected(conn: &mut Conn) -> Result<bool> {
    value!(
        conn,
        "SELECT EXISTS (SELECT 1 FROM media_workers WHERE NOT draining AND seen_at >= ring_now() - $1)",
        GONE_MS
    )
}

/// Whether silicons on a call can see cameras: every worker a call can go to shows them.
pub async fn silicon_video(conn: &mut Conn) -> Result<bool> {
    value!(
        conn,
        "SELECT COALESCE(bool_and(silicon_video), FALSE) FROM media_workers WHERE NOT draining AND seen_at > 0"
    )
}

/// Whether audio is stored compressed. Only a worker from before that does not.
pub async fn stores_opus(conn: &mut Conn) -> Result<bool> {
    value!(
        conn,
        "SELECT COALESCE(bool_and(stores_opus), TRUE) FROM media_workers WHERE NOT draining AND seen_at > 0"
    )
}

// ---- the socket ------------------------------------------------------------------------------------

pub async fn internal_media(
    State(app): State<AppState>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let presented = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    if !secret_eq(presented, &app.config.media_secret) {
        return ApiError::unauthenticated().into_response();
    }
    if app.stopping.is_cancelled() {
        return ApiError::dependency("Ring").into_response();
    }
    upgrade
        .max_message_size(4 * 1024 * 1024)
        .on_upgrade(move |socket| serve(app, socket))
}

/// One worker's socket, between the task that reads it and the one that writes to it.
struct Link {
    worker_id: String,
    /// This connection. A worker that connects again replaces it.
    connection: String,
    wake: Arc<Notify>,
    /// When the worker last sent anything.
    heard: Mutex<Instant>,
    /// A message is being stored, so the worker's next one is not read yet.
    busy: AtomicBool,
    /// This side ends the connection.
    closing: CancellationToken,
}

impl Link {
    fn heard(&self) -> Duration {
        if self.busy.load(Ordering::Relaxed) {
            return Duration::ZERO;
        }
        self.heard
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .elapsed()
    }
}

async fn serve(app: AppState, socket: WebSocket) {
    let (sink, mut stream) = socket.split();
    let hello = match tokio::time::timeout(Duration::from_secs(15), stream.next()).await {
        Ok(Some(Ok(Message::Text(text)))) => serde_json::from_str::<FromMedia>(text.as_str()).ok(),
        _ => None,
    };
    let Some(FromMedia::Hello {
        version,
        worker_id,
        draining,
        active_rings,
        silicon_video,
        stores_opus,
    }) = hello
    else {
        tracing::warn!("ring-media connected without a hello");
        return;
    };
    let worker_id = if worker_id.is_empty() {
        LEGACY.to_string()
    } else {
        worker_id
    };
    let link = Arc::new(Link {
        worker_id,
        connection: new_id("link_"),
        wake: Arc::new(Notify::new()),
        heard: Mutex::new(Instant::now()),
        busy: AtomicBool::new(false),
        closing: app.stopping.child_token(),
    });
    let known = async {
        let mut conn = app.db.conn().await?;
        exec!(
            conn,
            "INSERT INTO media_workers (worker_id, copy_id, connection, version, draining, silicon_video, stores_opus, seen_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, ring_now())
             ON CONFLICT (worker_id) DO UPDATE SET copy_id = excluded.copy_id, connection = excluded.connection,
               version = excluded.version, draining = excluded.draining, silicon_video = excluded.silicon_video,
               stores_opus = excluded.stores_opus, seen_at = excluded.seen_at",
            &link.worker_id,
            &app.copy_id,
            &link.connection,
            &version,
            draining,
            silicon_video,
            stores_opus
        )?;
        drop(conn);
        greet(&app, &link.worker_id, &active_rings).await
    };
    if let Err(error) = known.await {
        // Without an answer the worker connects again.
        tracing::warn!(%error, "could not take in a ring-media worker");
        return;
    }
    tracing::info!(
        worker_id = link.worker_id,
        version,
        draining,
        active = active_rings.len(),
        "ring-media connected"
    );
    app.media
        .attach(&link.worker_id, &link.connection, link.wake.clone());
    let (pongs, answered) = mpsc::unbounded_channel();
    let writer = tokio::spawn(write(app.clone(), link.clone(), sink, answered));
    // There may be calls that waited for a worker.
    tend(&app, false).await;

    let mut left = false;
    loop {
        let message = tokio::select! {
            biased;
            _ = link.closing.cancelled() => break,
            message = stream.next() => message,
        };
        *link.heard.lock().unwrap_or_else(|p| p.into_inner()) = Instant::now();
        match message {
            // Each message is stored before the next one is read. The worker takes the answer to its
            // next ping as proof that this side has everything it sent before.
            Some(Ok(Message::Text(text))) => {
                let message = match serde_json::from_str::<FromMedia>(text.as_str()) {
                    Ok(message) => message,
                    Err(error) => {
                        tracing::warn!(%error, "unreadable message from ring-media");
                        continue;
                    }
                };
                link.busy.store(true, Ordering::Relaxed);
                let handled = handle(&app, &link.worker_id, message).await;
                *link.heard.lock().unwrap_or_else(|p| p.into_inner()) = Instant::now();
                link.busy.store(false, Ordering::Relaxed);
                match handled {
                    Ok(()) => {}
                    Err(error) if error.status == StatusCode::SERVICE_UNAVAILABLE => {
                        // Not stored: on its next connection the worker sends it again.
                        tracing::warn!(
                            error = error.message,
                            "could not store what ring-media said; it says it again"
                        );
                        break;
                    }
                    Err(error) => {
                        tracing::error!(
                            error = error.message,
                            "could not use a message of ring-media"
                        );
                    }
                }
            }
            Some(Ok(Message::Pong(payload))) => {
                if let Ok(number) = <[u8; 8]>::try_from(payload.as_ref()) {
                    let _ = pongs.send(u64::from_be_bytes(number));
                }
            }
            Some(Ok(Message::Close(_))) => {
                // The answer to a close of this side says nothing about the worker.
                left = !link.closing.is_cancelled();
                break;
            }
            Some(Ok(_)) => {}
            Some(Err(_)) | None => break,
        }
    }
    app.media.detach(&link.worker_id, &link.connection);
    link.closing.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
    if left {
        tracing::info!(worker_id = link.worker_id, "a ring-media worker left");
        if let Err(error) = forget(&app, &link).await {
            tracing::warn!(%error, "could not store that a ring-media worker left");
        }
        tend(&app, false).await;
    } else {
        tracing::warn!(worker_id = link.worker_id, "ring-media disconnected");
    }
}

/// The worker left for good.
async fn forget(app: &AppState, link: &Link) -> Result<()> {
    let mut conn = app.db.conn().await?;
    exec!(
        conn,
        "UPDATE media_workers SET seen_at = 0 WHERE worker_id = $1 AND connection = $2",
        &link.worker_id,
        &link.connection
    )?;
    Ok(())
}

/// Sends the worker its commands, in their order, until the connection ends.
async fn write(
    app: AppState,
    link: Arc<Link>,
    mut sink: SplitSink<WebSocket, Message>,
    mut answered: mpsc::UnboundedReceiver<u64>,
) {
    // What was sent on this connection. On a new one everything unconfirmed is sent again.
    let mut sent: HashSet<i64> = HashSet::new();
    let mut sent_jobs: HashSet<String> = HashSet::new();
    let mut unanswered: VecDeque<(u64, Vec<i64>)> = VecDeque::new();
    let mut confirmed: Vec<i64> = Vec::new();
    let mut number = 0u64;
    let mut tick = tokio::time::interval(PING_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let mut look = false;
        tokio::select! {
            _ = link.closing.cancelled() => break,
            _ = tick.tick() => {
                look = true;
                if link.heard() > SILENCE {
                    tracing::warn!(worker_id = link.worker_id, "ring-media says nothing any more");
                    break;
                }
                match seen(&app, &link).await {
                    Ok(true) => {}
                    // It has a newer connection, or was taken for gone and must say hello again.
                    Ok(false) => break,
                    Err(error) => tracing::warn!(%error, "could not store that ring-media is there"),
                }
                number += 1;
                if ping(&mut sink, number).await.is_err() {
                    break;
                }
            }
            _ = link.wake.notified() => look = true,
            Some(pong) = answered.recv() => {
                while unanswered.front().is_some_and(|(n, _)| *n <= pong) {
                    confirmed.extend(unanswered.pop_front().into_iter().flat_map(|(_, ids)| ids));
                }
            }
        }
        if !confirmed.is_empty() {
            match forget_sent(&app, &confirmed).await {
                Ok(()) => {
                    for id in confirmed.drain(..) {
                        sent.remove(&id);
                    }
                }
                Err(error) => tracing::warn!(%error, "could not delete commands ring-media has"),
            }
        }
        if !look {
            continue;
        }
        let new = match unsent(&app, &link.worker_id, &sent, &sent_jobs).await {
            Ok(new) => new,
            Err(error) => {
                tracing::warn!(%error, "could not read the commands for ring-media");
                continue;
            }
        };
        if new.commands.is_empty() && new.jobs.is_empty() {
            continue;
        }
        let mut lost = false;
        let mut ids = Vec::with_capacity(new.commands.len());
        for (id, command) in new.commands {
            lost = lost || sink.send(Message::Text(command.into())).await.is_err();
            sent.insert(id);
            ids.push(id);
        }
        for (key, command) in new.jobs {
            lost = lost || sink.send(Message::Text(command.into())).await.is_err();
            sent_jobs.insert(key);
        }
        number += 1;
        unanswered.push_back((number, ids));
        if lost || ping(&mut sink, number).await.is_err() {
            break;
        }
        // There may be more than one look returns.
        link.wake.notify_one();
    }
    link.closing.cancel();
    let reconnect = CloseFrame {
        code: 1013,
        reason: "reconnect".into(),
    };
    let _ = sink.send(Message::Close(Some(reconnect))).await;
}

/// A ping with a number, which comes back once the worker has read everything before it.
async fn ping(
    sink: &mut SplitSink<WebSocket, Message>,
    number: u64,
) -> std::result::Result<(), axum::Error> {
    let payload = number.to_be_bytes().to_vec();
    sink.send(Message::Ping(payload.into())).await
}

/// Stores that the worker is there, while it answers. Returns whether this is still its connection.
async fn seen(app: &AppState, link: &Link) -> Result<bool> {
    let answers = link.heard() < ANSWERS_WITHIN;
    let mut conn = app.db.conn().await?;
    let mine = exec!(
        conn,
        "UPDATE media_workers SET seen_at = CASE WHEN $3 THEN ring_now() ELSE seen_at END WHERE worker_id = $1 AND connection = $2",
        &link.worker_id,
        &link.connection,
        answers
    )?;
    Ok(mine == 1)
}

struct Unsent {
    commands: Vec<(i64, String)>,
    jobs: Vec<(String, String)>,
}

async fn unsent(
    app: &AppState,
    worker_id: &str,
    sent: &HashSet<i64>,
    sent_jobs: &HashSet<String>,
) -> Result<Unsent> {
    let sent: Vec<i64> = sent.iter().copied().collect();
    let sent_jobs: Vec<&str> = sent_jobs.iter().map(String::as_str).collect();
    let mut conn = app.db.conn().await?;
    Ok(Unsent {
        commands: rows!(
            conn,
            "SELECT id, command FROM media_commands WHERE worker_id = $1 AND NOT (id = ANY($2)) ORDER BY id LIMIT 200",
            worker_id,
            sent
        )?,
        jobs: rows!(
            conn,
            "SELECT key, command FROM media_jobs WHERE worker_id = $1 AND NOT (key = ANY($2)) ORDER BY created_at, key LIMIT 50",
            worker_id,
            sent_jobs
        )?,
    })
}

async fn forget_sent(app: &AppState, ids: &[i64]) -> Result<()> {
    let mut conn = app.db.conn().await?;
    exec!(conn, "DELETE FROM media_commands WHERE id = ANY($1)", ids)?;
    Ok(())
}

// ---- which worker has which call ---------------------------------------------------------------------

const LIVE: &str = "('ringing', 'active', 'voicemail')";

/// Brings a worker that (re)connected up to date with its calls.
async fn greet(app: &AppState, worker_id: &str, active_rings: &[String]) -> Result<()> {
    let mut conn = app.db.conn().await?;
    // Calls it has that belong to nobody, from before calls belonged to a worker.
    exec!(
        conn,
        "INSERT INTO media_calls (ringid, worker_id) SELECT ringid, $2 FROM calls WHERE ringid = ANY($1) AND state != 'ended'
         ON CONFLICT (ringid) DO NOTHING",
        active_rings,
        worker_id
    )?;
    // Calls that ended meanwhile. One that another worker took over is not closed here: this worker
    // would finish a recording that goes on there.
    let over: Vec<String> = values!(
        conn,
        "SELECT r FROM unnest($1::TEXT[]) r WHERE NOT EXISTS (SELECT 1 FROM calls c WHERE c.ringid = r AND c.state != 'ended')
           AND NOT EXISTS (SELECT 1 FROM media_calls m WHERE m.ringid = r AND m.worker_id != $2)",
        active_rings,
        worker_id
    )?;
    for ringid in over {
        let closed = ToMedia::CallClosed {
            ringid: ringid.clone(),
        };
        store(&mut conn, Some(worker_id), Some(&ringid), &[closed]).await?;
    }
    let mine: Vec<String> = values!(
        conn,
        "SELECT m.ringid FROM media_calls m JOIN calls c ON c.ringid = m.ringid WHERE m.worker_id = $1 AND c.state != 'ended'",
        worker_id
    )?;
    drop(conn);
    for ringid in mine {
        let has_it = active_rings.contains(&ringid);
        reissue(app, &ringid, Some((worker_id, has_it))).await?;
    }
    Ok(())
}

/// Sends a call's worker the state of the call. Without `to`, the call moves to another worker if its
/// own is gone.
async fn reissue(app: &AppState, ringid: &str, to: Option<(&str, bool)>) -> Result<()> {
    let mut tx = app.db.begin().await?;
    let Some(data) = calls::lock(&mut tx, ringid).await? else {
        return Ok(());
    };
    if data.call.state == CallState::Ended {
        return Ok(());
    }
    let owner: Option<String> = maybe!(
        tx,
        "SELECT m.worker_id FROM media_calls m JOIN media_workers w ON w.worker_id = m.worker_id WHERE m.ringid = $1",
        ringid
    )?;
    let worker_id = match (to, owner) {
        (Some((worker_id, _)), Some(owner)) if owner == worker_id => owner,
        (None, None) => {
            let Some(worker_id) = pick(&mut tx, false).await? else {
                return Ok(());
            };
            assign(&mut tx, ringid, &worker_id).await?;
            exec!(tx, "DELETE FROM media_commands WHERE ringid = $1", ringid)?;
            tracing::info!(ringid, worker_id, "a call got a ring-media worker");
            worker_id
        }
        _ => return Ok(()),
    };
    let has_it = to.is_some_and(|(_, has_it)| has_it);
    let mut commands = state_of(app, &mut tx, &data, has_it).await?;
    if to.is_none() {
        commands.extend(undelivered(&mut tx, ringid).await?);
    }
    store(&mut tx, Some(&worker_id), Some(ringid), &commands).await?;
    tx.commit().await
}

/// What a worker needs to know to go on with a call. It ignores what it does already.
async fn state_of(
    app: &AppState,
    conn: &mut Conn,
    data: &CallData,
    has_it: bool,
) -> Result<Vec<ToMedia>> {
    let mut out = Vec::new();
    let ringid = data.call.ringid.clone();
    let roster = data.roster();
    match data.call.state {
        // A silicon caller's representative waits in the room while the call rings; it has
        // not spoken its start text yet.
        CallState::Ringing => out.extend(representative_starts(app, data, &roster, true)),
        CallState::Active => {
            if data.call.recording_status == RecordingStatus::Recording
                && let (Some(key), Ok(token)) = (
                    data.call.recording_key.clone(),
                    app.livekit.recorder_token(&ringid),
                )
            {
                out.push(ToMedia::RecorderStart {
                    ringid: ringid.clone(),
                    token,
                    roster: roster.clone(),
                    s3_key: key,
                });
            }
            out.extend(representative_starts(app, data, &roster, false));
            for p in data.joined().filter(|p| !data.is_silicon(&p.account_uuid)) {
                if let Some(identity) = &p.media_identity {
                    out.push(ToMedia::AuthorityChanged {
                        ringid: ringid.clone(),
                        account_uuid: p.account_uuid.clone(),
                        identity: identity.clone(),
                    });
                }
            }
            out.push(ToMedia::RosterChanged {
                ringid,
                roster,
                joined: None,
                left: None,
            });
        }
        CallState::Voicemail if !has_it => out.extend(voicemail_start(app, conn, data).await?),
        _ => {}
    }
    Ok(out)
}

/// `voicemail.start` for a call whose caller is leaving one.
async fn voicemail_start(
    app: &AppState,
    conn: &mut Conn,
    data: &CallData,
) -> Result<Option<ToMedia>> {
    let Some(voicemail_id) = data.call.voicemail_id.clone() else {
        return Ok(None);
    };
    let recording: bool = value!(
        conn,
        "SELECT EXISTS (SELECT 1 FROM voicemails WHERE voicemail_id = $1 AND audio_status = 'recording')",
        &voicemail_id
    )?;
    if !recording {
        return Ok(None);
    }
    let callee = data
        .invitations
        .first()
        .map(|i| i.to_uuid.clone())
        .unwrap_or_default();
    let settings = crate::settings::load(conn, &callee).await?.settings;
    let reason = data
        .call
        .voicemail_reason
        .as_deref()
        .and_then(calls::enum_from)
        .unwrap_or(ring_proto::VoicemailReason::Missed);
    let opus = stores_opus(conn).await?;
    let ringid = data.call.ringid.clone();
    let Ok(token) = app.livekit.voicemail_token(&ringid) else {
        return Ok(None);
    };
    Ok(Some(ToMedia::VoicemailStart {
        ringid,
        caller_identity: data
            .participant(&data.call.created_by)
            .and_then(|p| p.media_identity.clone())
            .unwrap_or_default(),
        greeting_text: crate::settings::greeting_text(&settings, &data.account(&callee), reason),
        voice: settings.voice,
        max_seconds: ring_proto::VOICEMAIL_MAX_SECONDS,
        token,
        s3_key: crate::recordings::voicemail_key(app, opus, &voicemail_id),
        voicemail_id,
    }))
}

/// `representative.start` for each running representative of a call; `with_start` when its start
/// text has not been spoken yet (the call is still ringing).
fn representative_starts(
    app: &AppState,
    data: &CallData,
    roster: &[RosterMember],
    with_start: bool,
) -> Vec<ToMedia> {
    let ringid = &data.call.ringid;
    let mut out = Vec::new();
    for p in data.joined() {
        let account = data.account(&p.account_uuid);
        if account.kind != AccountKind::Silicon
            || !matches!(
                p.rep_status,
                Some(RepresentativeStatus::Starting | RepresentativeStatus::Live)
            )
        {
            continue;
        }
        let Ok(token) = app.livekit.representative_token(ringid, &account) else {
            continue;
        };
        out.push(ToMedia::RepresentativeStart {
            ringid: ringid.clone(),
            silicon: account,
            voice: p
                .rep_voice
                .clone()
                .unwrap_or_else(|| ring_proto::DEFAULT_SILICON_VOICE.into()),
            context: p.rep_context.clone().unwrap_or_default(),
            start: if with_start {
                p.rep_start.clone()
            } else {
                None
            },
            roster: roster.to_vec(),
            token,
        });
    }
    out
}

/// What silicons said to their representatives on this call that did not reach them.
async fn undelivered(conn: &mut Conn, ringid: &str) -> Result<Vec<ToMedia>> {
    let messages: Vec<(String, String, String, String, Option<String>)> = rows!(
        conn,
        "SELECT message_id, silicon_uuid, kind, text, delegation_id FROM messages
         WHERE ringid = $1 AND status != 'delivered' ORDER BY seq",
        ringid
    )?;
    Ok(messages
        .into_iter()
        .filter_map(|(message_id, silicon_uuid, kind, text, delegation_id)| {
            Some(ToMedia::RepresentativeMessage {
                ringid: ringid.to_string(),
                silicon_uuid,
                message_id,
                kind: calls::enum_from(&kind)?,
                text,
                delegation_id,
            })
        })
        .collect())
}

/// Gives the calls and the work of workers that are gone to those that are there. With `sure`, one
/// that said nothing for a while is gone; without, only one that left.
pub async fn tend(app: &AppState, sure: bool) {
    if let Err(error) = try_tend(app, sure).await {
        tracing::warn!(%error, "could not give calls to another ring-media worker");
    }
}

async fn try_tend(app: &AppState, sure: bool) -> Result<()> {
    let silent = if sure { GONE_MS } else { i64::MAX / 4 };
    let mut conn = app.db.conn().await?;
    let gone: Vec<String> = values!(
        conn,
        "SELECT worker_id FROM media_workers WHERE seen_at = 0 OR seen_at < ring_now() - $1",
        silent
    )?;
    drop(conn);
    for worker_id in gone {
        remove(app, &worker_id, silent).await?;
    }
    let mut conn = app.db.conn().await?;
    if !is_connected(&mut conn).await? {
        return Ok(());
    }
    let waiting: Vec<String> = values!(
        conn,
        sqlx::AssertSqlSafe(format!(
            "SELECT c.ringid FROM calls c LEFT JOIN media_calls m ON m.ringid = c.ringid
             LEFT JOIN media_workers w ON w.worker_id = m.worker_id WHERE c.state IN {LIVE} AND w.worker_id IS NULL
               AND (m.ringid IS NOT NULL OR c.recording_status = 'recording' OR c.voicemail_id IS NOT NULL
                 OR EXISTS (SELECT 1 FROM participants p WHERE p.ringid = c.ringid AND p.rep_status IN ('starting', 'live')))
             ORDER BY c.created_at"
        ))
    )?;
    let jobs: Vec<(String, String)> = rows!(
        conn,
        "SELECT key, command FROM media_jobs j WHERE NOT EXISTS (SELECT 1 FROM media_workers w WHERE w.worker_id = j.worker_id)
         ORDER BY created_at LIMIT 100"
    )?;
    let commands: bool = value!(
        conn,
        "SELECT EXISTS (SELECT 1 FROM media_commands WHERE worker_id IS NULL)"
    )?;
    drop(conn);
    for ringid in waiting {
        reissue(app, &ringid, None).await?;
    }
    for (key, command) in jobs {
        let opus = command.contains("audio.convert");
        let mut tx = app.db.begin().await?;
        if let Some(worker_id) = pick(&mut tx, opus).await? {
            exec!(
                tx,
                "UPDATE media_jobs j SET worker_id = $2 WHERE key = $1
                   AND NOT EXISTS (SELECT 1 FROM media_workers w WHERE w.worker_id = j.worker_id)",
                &key,
                &worker_id
            )?;
            events::wake(&mut tx, &Wake::Media { worker_id }).await?;
            tx.commit().await?;
        }
    }
    if commands {
        let mut tx = app.db.begin().await?;
        if let Some(worker_id) = pick(&mut tx, false).await? {
            exec!(
                tx,
                "UPDATE media_commands SET worker_id = $1 WHERE worker_id IS NULL",
                &worker_id
            )?;
            events::wake(&mut tx, &Wake::Media { worker_id }).await?;
            tx.commit().await?;
        }
    }
    Ok(())
}

/// Takes a worker out that is gone. Its calls and jobs then belong to a worker that does not exist,
/// which is how `try_tend` finds them.
async fn remove(app: &AppState, worker_id: &str, silent: i64) -> Result<()> {
    let mut tx = app.db.begin().await?;
    let removed = exec!(
        tx,
        "DELETE FROM media_workers WHERE worker_id = $1 AND (seen_at = 0 OR seen_at < ring_now() - $2)",
        worker_id,
        silent
    )?;
    if removed == 0 {
        return Ok(());
    }
    // What was for no call in particular goes to anybody.
    exec!(
        tx,
        "UPDATE media_commands SET worker_id = NULL WHERE worker_id = $1 AND ringid IS NULL",
        worker_id
    )?;
    // Nobody finishes these recordings any more unless they are asked for again.
    let unfinished: Vec<String> = values!(
        tx,
        "SELECT c.ringid FROM media_calls m JOIN calls c ON c.ringid = m.ringid
         WHERE m.worker_id = $1 AND c.state = 'ended' AND c.recording_status IN ('recording', 'processing')",
        worker_id
    )?;
    for ringid in unfinished {
        engine::recording_due(&mut tx, &ringid, Duration::ZERO).await?;
    }
    tx.commit().await?;
    tracing::warn!(
        worker_id,
        "a ring-media worker is gone; its calls move to another one"
    );
    Ok(())
}

// ---- what the workers say ------------------------------------------------------------------------------

/// Whether the call is this worker's. One that lost it to another worker may still talk about it.
async fn has(app: &AppState, worker_id: &str, ringid: &str) -> Result<bool> {
    let mut conn = app.db.conn().await?;
    let owner: Option<String> = maybe!(
        conn,
        "SELECT worker_id FROM media_calls WHERE ringid = $1",
        ringid
    )?;
    Ok(owner.is_none_or(|owner| owner == worker_id))
}

async fn handle(app: &AppState, worker_id: &str, message: FromMedia) -> ApiResult<()> {
    match message {
        FromMedia::Hello { .. } => Ok(()),
        FromMedia::Draining => {
            tracing::info!(worker_id, "a ring-media worker takes no new calls");
            let mut conn = app.db.conn().await?;
            exec!(
                conn,
                "UPDATE media_workers SET draining = TRUE WHERE worker_id = $1",
                worker_id
            )?;
            Ok(())
        }
        FromMedia::SpeechPartial {
            ringid,
            account_uuid,
            segment_id,
            text,
        } => {
            let shown =
                crate::transcript::speech_partial(app, &ringid, &account_uuid, &segment_id, &text);
            // The next one says the same and more, so losing one is no reason to connect again.
            if let Err(error) = shown.await {
                tracing::debug!(
                    error = error.message,
                    "could not show what somebody is saying"
                );
            }
            Ok(())
        }
        FromMedia::SpeechFinal {
            ringid,
            account_uuid,
            segment_id,
            text,
            ..
        } => crate::transcript::speech_final(app, &ringid, &account_uuid, &segment_id, &text).await,
        FromMedia::DelegationCreated {
            ringid,
            silicon_uuid,
            delegation_id,
            request,
        } => {
            crate::transcript::delegation_created(
                app,
                &ringid,
                &silicon_uuid,
                &delegation_id,
                request,
            )
            .await
        }
        FromMedia::RepresentativeStatus {
            ringid,
            silicon_uuid,
            status,
            error,
        } => {
            if has(app, worker_id, &ringid).await? {
                engine::representative_status(app, &ringid, &silicon_uuid, status, error).await?;
            }
            Ok(())
        }
        FromMedia::RepresentativeHangup {
            ringid,
            silicon_uuid,
        } => {
            if has(app, worker_id, &ringid).await? {
                engine::representative_hangup(app, &ringid, &silicon_uuid).await?;
            }
            Ok(())
        }
        FromMedia::CarbonAbsent {
            ringid,
            account_uuid,
            identity,
        } => {
            // LiveKit is not asked: after a crash it still names whoever was there before. Such a call
            // would stay open for ever, with a silicon that talks to nobody and is busy for others.
            if has(app, worker_id, &ringid).await? {
                engine::drop_carbon(app, &ringid, &account_uuid, &identity).await?;
            }
            Ok(())
        }
        FromMedia::MessageDelivered { message_id, .. } => {
            crate::transcript::message_delivered(app, &message_id).await
        }
        FromMedia::RecordingFinished {
            ringid,
            s3_key,
            duration_ms,
            error,
        } => {
            let stored = s3_key.is_some() && error.is_none();
            if stored || has(app, worker_id, &ringid).await? {
                recording_finished(app, &ringid, s3_key, duration_ms, error).await?;
            }
            Ok(())
        }
        FromMedia::AudioConverted { to_key, error } => {
            crate::recordings::converted(app, &to_key, error).await?;
            done(app, &conversion(&to_key)).await
        }
        FromMedia::VoicemailFinished {
            voicemail_id,
            s3_key,
            duration_ms,
            transcript,
            error,
        } => {
            let stored = s3_key.is_some() && error.is_none();
            if !stored {
                let mut conn = app.db.conn().await?;
                // One spoken from text is no call's work, so any worker may have it.
                let ringid: Option<String> = maybe!(
                    conn,
                    "SELECT ringid FROM voicemails WHERE voicemail_id = $1 AND NOT EXISTS (SELECT 1 FROM media_jobs WHERE key = $2)",
                    &voicemail_id,
                    synthesis(&voicemail_id)
                )?;
                drop(conn);
                if let Some(ringid) = ringid
                    && !has(app, worker_id, &ringid).await?
                {
                    return Ok(());
                }
            }
            crate::voicemail::finished(app, &voicemail_id, s3_key, duration_ms, transcript, error)
                .await?;
            done(app, &synthesis(&voicemail_id)).await
        }
    }
}

/// A worker reported back on this work.
async fn done(app: &AppState, key: &str) -> ApiResult<()> {
    let mut conn = app.db.conn().await?;
    exec!(conn, "DELETE FROM media_jobs WHERE key = $1", key)?;
    Ok(())
}

async fn recording_finished(
    app: &AppState,
    ringid: &str,
    s3_key: Option<String>,
    duration_ms: Option<u64>,
    error: Option<String>,
) -> ApiResult<()> {
    let mut tx = app.db.begin().await?;
    let Some(data) = calls::lock(&mut tx, ringid).await? else {
        // The call was deleted with its Ring accounts while the recording was made.
        let key = s3_key.unwrap_or_else(|| crate::recordings::recording_key(app, true, ringid));
        crate::deletion::delete_stored(&mut tx, vec![key]).await?;
        tx.commit().await?;
        return Ok(());
    };
    // Said twice, or finished by two workers: it is the same file.
    if data.call.recording_status == RecordingStatus::Ready {
        return Ok(());
    }
    let ready = s3_key.is_some() && error.is_none();
    if !ready {
        let error = error.unwrap_or_else(|| "no file".into());
        tracing::warn!(ringid, error, "recording failed");
        if error != NO_AUDIO {
            // What was recorded so far is in S3, so another try can still finish it.
            let after = if data.call.state == CallState::Ended {
                FINISH_AGAIN
            } else {
                RECORD_AGAIN
            };
            engine::recording_due(&mut tx, ringid, after).await?;
            tx.commit().await?;
            return Ok(());
        }
    }
    let status = if ready { "ready" } else { "failed" };
    exec!(
        tx,
        "UPDATE calls SET recording_status = $2, recording_key = COALESCE($3, recording_key), recording_duration_ms = $4 WHERE ringid = $1",
        ringid,
        status,
        s3_key,
        duration_ms.map(|d| d as i64)
    )?;
    timers::cancel(&mut tx, &engine::recording_timer(ringid)).await?;
    for p in &data.participants {
        if data.is_silicon(&p.account_uuid) {
            let recipient = data.account(&p.account_uuid);
            let payload = serde_json::json!({"ringid": ringid, "status": status});
            crate::ting::enqueue(
                &mut tx,
                &recipient,
                crate::ting::types::RECORDING_UPDATED,
                &format!("recording:{ringid}:{}", recipient.uuid),
                payload,
                crate::ting::PRIORITY_NORMAL,
            )
            .await?;
        }
    }
    let fx = Effects {
        call_updated: true,
        ..Default::default()
    };
    fx.commit(app, tx, ringid).await?;
    Ok(())
}
