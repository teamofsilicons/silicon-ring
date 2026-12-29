//! The `/v1/ws` socket, and the sockets this copy holds. Events come from `events`, which hears them
//! from every copy.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use ring_proto::{Event, EventFrame, Time};
use tokio::sync::{broadcast, watch};

use crate::accounts::{self, Liveness};
use crate::app::AppState;
use crate::db::{self, Conn, exec, value};
use crate::error::ApiError;
use crate::events;
use crate::extract::{authenticate_any, session_token};
use crate::util::new_id;

const CHANNEL_CAPACITY: usize = 512;
const PING_EVERY: Duration = Duration::from_secs(20);
const IDLE_LIMIT: Duration = Duration::from_secs(90);

#[derive(Debug)]
struct Outbound {
    /// Only this device receives the frame (`None`: every device of the account).
    device: Option<String>,
    frame: Arc<str>,
    /// Close the socket after sending (session revoked).
    close: bool,
}

/// The sockets on this copy. Only what this process itself has open, so it may live in memory; which
/// devices are online anywhere is in `open_sockets` (`copies::online`).
#[derive(Default)]
pub struct Hub {
    channels: Mutex<HashMap<String, broadcast::Sender<Arc<Outbound>>>>,
    /// socket id -> (account uuid, device id)
    open: Mutex<HashMap<String, (String, String)>>,
    /// A socket closed that Postgres still has as open.
    unforgotten: AtomicBool,
    /// Whether events arrive, counted up on every change. Sockets work only while it is `Some`, and
    /// only as long as it stays the same: after a gap they close with 1013.
    listening: watch::Sender<Option<u64>>,
}

pub fn frame(event: &Event) -> String {
    let frame = EventFrame {
        event: event.clone(),
        at: Time::now(),
    };
    serde_json::to_string(&frame).unwrap_or_else(|_| "{}".into())
}

impl Hub {
    fn subscribe(&self, uuid: &str) -> broadcast::Receiver<Arc<Outbound>> {
        let mut channels = self.channels.lock().unwrap_or_else(|p| p.into_inner());
        channels
            .entry(uuid.to_string())
            .or_insert_with(|| broadcast::channel(CHANNEL_CAPACITY).0)
            .subscribe()
    }

    fn publish(&self, uuid: &str, outbound: Outbound) {
        let mut channels = self.channels.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(sender) = channels.get(uuid) {
            if sender.receiver_count() == 0 {
                channels.remove(uuid);
            } else {
                let _ = sender.send(Arc::new(outbound));
            }
        }
    }

    /// Gives a frame to the account's sockets on this copy. To send one, use `events`.
    pub fn give(&self, uuid: &str, frame: Arc<str>) {
        self.publish(
            uuid,
            Outbound {
                device: None,
                frame,
                close: false,
            },
        );
    }

    /// Closes the device's sockets on this copy: its session ended.
    pub fn revoked(&self, device_id: &str) {
        let owner = self
            .open()
            .values()
            .find(|(_, device)| device == device_id)
            .map(|(uuid, _)| uuid.clone());
        if let Some(uuid) = owner {
            self.publish(
                &uuid,
                Outbound {
                    device: Some(device_id.to_string()),
                    frame: frame(&Event::SessionRevoked {}).into(),
                    close: true,
                },
            );
        }
    }

    /// Events arrive from now on.
    pub fn listening(&self) {
        self.listening.send_modify(|state| {
            static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            *state = Some(COUNT.fetch_add(1, Ordering::Relaxed));
        });
    }

    /// Events do not arrive any more: closes every socket with 1013. Returns whether they did.
    pub fn interrupted(&self) -> bool {
        self.listening.send_replace(None).is_some()
    }

    pub fn is_listening(&self) -> bool {
        self.listening.borrow().is_some()
    }

    /// Closes every socket with 1013, though events still arrive.
    pub fn close_all(&self) {
        if self.is_listening() {
            self.listening();
        }
    }

    /// Closes every open socket with 1013 so clients reconnect to another copy, waiting up to
    /// `grace` for them to close.
    pub async fn shut_down(&self, grace: Duration) {
        self.listening.send_replace(None);
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline && !self.open().is_empty() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn open(&self) -> std::sync::MutexGuard<'_, HashMap<String, (String, String)>> {
        self.open.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn open_sockets(&self) -> Vec<String> {
        self.open().keys().cloned().collect()
    }

    #[cfg(test)]
    pub fn test_watch(&self, uuid: &str, device_id: &str) -> broadcast::Receiver<(String, bool)> {
        let sock = new_id("test_sock_");
        self.open()
            .insert(sock, (uuid.to_string(), device_id.to_string()));
        let mut rx = self.subscribe(uuid);
        let (tx, out_rx) = broadcast::channel(16);
        let target = device_id.to_string();
        tokio::spawn(async move {
            while let Ok(msg) = rx.recv().await {
                if msg.device.as_deref().is_none_or(|d| d == target) {
                    let _ = tx.send((msg.frame.to_string(), msg.close));
                }
            }
        });
        out_rx
    }

    /// Has the next beat remove closed sockets from Postgres.
    pub fn forget_later(&self) {
        self.unforgotten.store(true, Ordering::Relaxed);
    }

    pub fn take_unforgotten(&self) -> bool {
        self.unforgotten.swap(false, Ordering::Relaxed)
    }
}

fn origin_allowed(app: &AppState, headers: &HeaderMap) -> bool {
    let Some(origin) = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    else {
        return true; // native clients send no Origin
    };
    let origin = origin.trim_end_matches('/');
    app.config.allowed_origins.iter().any(|o| o == origin) || app.config.public_url == origin
}

pub async fn ws(
    State(app): State<AppState>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if app.stopping.is_cancelled() || !app.hub.is_listening() {
        // Another copy, or this one in a moment, tells the device about everything.
        return ApiError::dependency("Ring").into_response();
    }
    if !origin_allowed(&app, &headers) {
        return ApiError::forbidden("This origin may not open the Ring socket.").into_response();
    }
    let Some((token, via_cookie)) = session_token(&headers) else {
        return ApiError::unauthenticated().into_response();
    };
    let auth = match authenticate_any(&app, &headers, &token, via_cookie).await {
        Ok(auth) => auth,
        Err(e) => return e.into_response(),
    };
    if !check_live(&app, &auth.session.device_id, &auth.account.uuid).await {
        return ApiError::session_expired().into_response();
    }
    let device_id = auth.session.device_id.clone();
    let account = auth.account.clone();
    upgrade
        .max_message_size(64 * 1024)
        .on_upgrade(move |socket| serve(app, socket, account, device_id))
}

/// Introspects the session's refresh token; ends the session when Accounts says it is over.
/// Network trouble keeps the session.
async fn check_live(app: &AppState, device_id: &str, uuid: &str) -> bool {
    match accounts::session_liveness(app, device_id, uuid).await {
        Liveness::Inactive => {
            let ended = crate::sessions::revoke_session(app, device_id, "signed_out", false).await;
            if let Err(error) = ended {
                // Accounts says the same again when the device comes back.
                tracing::warn!(error = error.message, "could not end a session");
            }
            false
        }
        Liveness::Active | Liveness::Unknown | Liveness::NotHeld => true,
    }
}

/// Stores that the device is connected here, and tells the account when it was offline before.
async fn connected(app: &AppState, socket_id: &str, uuid: &str, device_id: &str) -> db::Result<()> {
    let mut tx = app.db.begin().await?;
    let online: bool = value!(
        tx,
        "SELECT EXISTS (SELECT 1 FROM open_sockets WHERE device_id = $1)",
        device_id
    )?;
    exec!(
        tx,
        "INSERT INTO open_sockets (socket_id, copy_id, account_uuid, device_id) VALUES ($1, $2, $3, $4)",
        socket_id,
        &app.copy_id,
        uuid,
        device_id
    )?;
    if !online {
        announce_device(&mut tx, uuid, device_id).await?;
    }
    tx.commit().await
}

async fn disconnected(
    app: &AppState,
    socket_id: &str,
    uuid: &str,
    device_id: &str,
) -> db::Result<()> {
    let mut tx = app.db.begin().await?;
    let removed = exec!(
        tx,
        "DELETE FROM open_sockets WHERE socket_id = $1",
        socket_id
    )?;
    let online: bool = value!(
        tx,
        "SELECT EXISTS (SELECT 1 FROM open_sockets WHERE device_id = $1)",
        device_id
    )?;
    if removed == 1 && !online {
        announce_device(&mut tx, uuid, device_id).await?;
    }
    tx.commit().await
}

async fn serve(app: AppState, socket: WebSocket, account: ring_proto::Account, device_id: String) {
    let uuid = account.uuid.clone();
    let socket_id = new_id("sock_");
    let mut listening = app.hub.listening.subscribe();
    let heard_since = *listening.borrow_and_update();
    let mut rx = app.hub.subscribe(&uuid);
    app.hub
        .open()
        .insert(socket_id.clone(), (uuid.clone(), device_id.clone()));
    let stored = connected(&app, &socket_id, &uuid, &device_id).await;
    let (mut sink, mut stream) = socket.split();
    let mut alive = match stored {
        // Signed out after its request was let in, and before this socket could be told.
        Ok(()) if crate::sessions::over(&app, &device_id).await => {
            say_over(&mut sink).await;
            false
        }
        Ok(()) if heard_since.is_some() => {
            let ready = frame(&Event::Ready {
                account,
                device_id: device_id.clone(),
            });
            sink.send(Message::Text(ready.into())).await.is_ok()
        }
        stored => {
            if let Err(error) = stored {
                tracing::warn!(%error, "could not store that a device is connected");
            }
            let _ = sink.send(Message::Close(Some(reconnect()))).await;
            false
        }
    };
    if alive {
        match crate::calls::handoff::waiting(&app, &uuid, &device_id).await {
            Ok(events) => {
                for event in events {
                    alive = alive && sink.send(Message::Text(frame(&event).into())).await.is_ok();
                }
            }
            Err(error) => tracing::warn!(%error, "could not read the offers for a device"),
        }
    }

    let mut ping = tokio::time::interval(PING_EVERY);
    ping.tick().await;
    let mut last_inbound = Instant::now();

    while alive {
        tokio::select! {
            outbound = rx.recv() => match outbound {
                Ok(out) => {
                    if out.device.as_deref().is_some_and(|d| d != device_id) {
                        continue;
                    }
                    if sink.send(Message::Text(out.frame.as_ref().into())).await.is_err() {
                        break;
                    }
                    if out.close {
                        let _ = sink.send(Message::Close(Some(CloseFrame { code: 4401, reason: "session revoked".into() }))).await;
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // The client missed events; closing makes it reconnect and reconcile over REST.
                    let _ = sink.send(Message::Close(Some(reconnect()))).await;
                    break;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            inbound = stream.next() => match inbound {
                Some(Ok(Message::Text(text))) => {
                    last_inbound = Instant::now();
                    if is_ping(text.as_str()) {
                        let pong = frame(&Event::Pong {});
                        alive = sink.send(Message::Text(pong.into())).await.is_ok();
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => last_inbound = Instant::now(),
            },
            _ = ping.tick() => {
                if last_inbound.elapsed() > IDLE_LIMIT {
                    let _ = sink.send(Message::Close(Some(CloseFrame { code: 1001, reason: "idle".into() }))).await;
                    break;
                }
                alive = sink.send(Message::Ping(Default::default())).await.is_ok();
            },
            // This copy stops, or missed events: the device reads the state again on a new socket.
            _ = async { drop(listening.wait_for(|now| *now != heard_since).await) } => {
                let _ = sink.send(Message::Close(Some(reconnect()))).await;
                break;
            },
        }
    }
    app.hub.open().remove(&socket_id);
    if let Err(error) = disconnected(&app, &socket_id, &uuid, &device_id).await {
        tracing::warn!(%error, "could not store that a device disconnected");
        app.hub.forget_later();
    }
}

async fn say_over(sink: &mut futures_util::stream::SplitSink<WebSocket, Message>) {
    let revoked = frame(&Event::SessionRevoked {});
    let _ = sink.send(Message::Text(revoked.into())).await;
    let _ = sink
        .send(Message::Close(Some(CloseFrame {
            code: 4401,
            reason: "session revoked".into(),
        })))
        .await;
}

fn reconnect() -> CloseFrame {
    CloseFrame {
        code: 1013,
        reason: "reconnect".into(),
    }
}

fn is_ping(text: &str) -> bool {
    serde_json::from_str::<ring_proto::ClientFrame>(text)
        .is_ok_and(|f| matches!(f, ring_proto::ClientFrame::Ping))
}

/// Tells the account's devices about one of them (online, name, …), as it is in this transaction.
pub async fn announce_device(conn: &mut Conn, uuid: &str, device_id: &str) -> db::Result<()> {
    let Some(row) = crate::sessions::by_device(conn, device_id).await? else {
        return Ok(());
    };
    let device = crate::sessions::render_device(conn, &row, "").await?;
    events::send(conn, uuid, &Event::DeviceUpdated { device }).await
}
