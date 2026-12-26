//! Live events between copies, with Postgres `LISTEN`/`NOTIFY`.
//!
//! An event is sent on the connection of the change it reports. Postgres passes it on when that
//! change commits, to every copy, in the order of the commits; each copy gives it to the sockets it
//! holds. Nothing is kept for a copy that was not listening. So when a copy loses its listening
//! connection it closes its sockets with 1013, and their devices connect again and read the state.

use std::time::Duration;

use ring_proto::Event;
use serde::{Deserialize, Serialize};
use sqlx::postgres::PgListener;

use crate::app::AppState;
use crate::db::{Conn, Result, exec, maybe};
use crate::realtime::frame;

/// Frames for sockets, and sessions that ended.
const EVENTS: &str = "ring_events";
/// Work that is due. Missing one only delays the work.
const WAKE: &str = "ring_wake";
/// NOTIFY takes less than 8000 bytes.
const MAX_PAYLOAD: usize = 7900;
/// Every copy sends itself a heartbeat (`copies::beat`). Without one for this long, the listening
/// connection is dead, whatever the socket says.
const SILENCE: Duration = Duration::from_secs(16);

/// Something for the copies themselves.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "for", rename_all = "snake_case")]
pub enum Wake {
    Timers {
        in_ms: i64,
    },
    /// The Ting outbox has new rows.
    Ting,
    /// There are commands for this media worker.
    Media {
        worker_id: String,
    },
    /// A file is made, or could not be (`recordings`).
    Converted {
        to_key: String,
        made: bool,
    },
}

impl std::fmt::Display for Wake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&serde_json::to_string(self).unwrap_or_default())
    }
}

/// Sends one event to every device of an account.
pub async fn send(conn: &mut Conn, uuid: &str, event: &Event) -> Result<()> {
    send_frame(conn, &[uuid], &frame(event)).await
}

/// Sends the same frame to every device of several accounts.
pub async fn send_frame(conn: &mut Conn, uuids: &[&str], frame: &str) -> Result<()> {
    if uuids.is_empty() {
        return Ok(());
    }
    publish(conn, &format!("to {}\n{frame}", uuids.join(","))).await
}

/// Tells one device its session ended, and closes its sockets.
pub async fn revoke_device(conn: &mut Conn, device_id: &str) -> Result<()> {
    publish(conn, &format!("revoked {device_id}\n")).await
}

async fn publish(conn: &mut Conn, payload: &str) -> Result<()> {
    if payload.len() <= MAX_PAYLOAD {
        exec!(conn, "SELECT pg_notify($1, $2)", EVENTS, payload)?;
    } else {
        exec!(
            conn,
            "WITH large AS (INSERT INTO event_frames (payload, created_at) VALUES ($2, ring_now()) RETURNING id)
             SELECT pg_notify($1, 'stored ' || id || chr(10)) FROM large",
            EVENTS,
            payload
        )?;
    }
    Ok(())
}

pub async fn wake(conn: &mut Conn, wake: &Wake) -> Result<()> {
    exec!(conn, "SELECT pg_notify($1, $2)", WAKE, wake.to_string())?;
    Ok(())
}

/// The channel a copy hears only itself on.
fn own_channel(copy_id: &str) -> String {
    format!("ring_{copy_id}")
}

/// The copy's heartbeat, which must come back to it.
pub async fn echo(conn: &mut Conn, copy_id: &str) -> Result<()> {
    exec!(conn, "SELECT pg_notify($1, '')", own_channel(copy_id))?;
    Ok(())
}

/// Listens until the server stops, and connects again whenever the connection is lost.
pub async fn listen(app: AppState) {
    let mut pause = Duration::from_millis(200);
    loop {
        let result = tokio::select! {
            result = listen_once(&app, &mut pause) => result,
            _ = app.stopping_done.cancelled() => return,
        };
        if app.hub.interrupted() {
            tracing::warn!("lost the listening connection; the open sockets reconnect");
        }
        if let Err(error) = result {
            tracing::warn!(%error, "could not listen for events");
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(Duration::from_secs(5));
    }
}

async fn listen_once(app: &AppState, pause: &mut Duration) -> Result<()> {
    let pool = app.db.listening().await?;
    let mut listener = PgListener::connect_with(&pool).await?;
    listener.eager_reconnect(false);
    let own = own_channel(&app.copy_id);
    listener.listen_all([EVENTS, WAKE, own.as_str()]).await?;
    app.hub.listening();
    // Work may have become due while nobody listened.
    app.timers.wake(Duration::ZERO);
    app.ting.wake();
    app.media.wake_all();
    *pause = Duration::from_millis(200);
    loop {
        // Dropped with its connection when it says nothing for too long, never used again after.
        let Ok(heard) = tokio::time::timeout(SILENCE, listener.try_recv()).await else {
            return Ok(());
        };
        let Some(heard) = heard? else {
            return Ok(());
        };
        match heard.channel() {
            EVENTS => pass_on(app, heard.payload()).await?,
            WAKE => match serde_json::from_str(heard.payload()) {
                Ok(wake) => woken(app, wake),
                // From a newer copy, during an update.
                Err(error) => tracing::debug!(%error, "a wake-up this version does not know"),
            },
            _ => {}
        }
    }
}

/// Gives an event to this copy's sockets. One at a time, so their order stays. What a newer copy
/// sends in another form is ignored.
async fn pass_on(app: &AppState, payload: &str) -> Result<()> {
    let Some((head, body)) = payload.split_once('\n') else {
        return Ok(());
    };
    if let Some(id) = head.strip_prefix("stored ") {
        let id: i64 = id.parse().unwrap_or_default();
        let mut conn = app.db.conn().await?;
        let stored: Option<String> =
            maybe!(conn, "SELECT payload FROM event_frames WHERE id = $1", id)?;
        drop(conn);
        if let Some((head, body)) = stored.as_deref().and_then(|p| p.split_once('\n')) {
            give(app, head, body);
        }
    } else {
        give(app, head, body);
    }
    Ok(())
}

fn give(app: &AppState, head: &str, body: &str) {
    if let Some(uuids) = head.strip_prefix("to ") {
        let frame: std::sync::Arc<str> = body.into();
        for uuid in uuids.split(',') {
            app.hub.give(uuid, frame.clone());
        }
    } else if let Some(device_id) = head.strip_prefix("revoked ") {
        app.hub.revoked(device_id);
    }
}

fn woken(app: &AppState, wake: Wake) {
    match wake {
        Wake::Timers { in_ms } => app
            .timers
            .wake(Duration::from_millis(in_ms.max(0) as u64)),
        Wake::Ting => app.ting.wake(),
        Wake::Media { worker_id } => app.media.wake(&worker_id),
        Wake::Converted { to_key, made } => app.conversions.finish(&to_key, made),
    }
}

/// How many frames wait in the table for the hourly cleanup.
#[cfg(test)]
pub async fn stored(conn: &mut Conn) -> Result<i64> {
    crate::db::value!(conn, "SELECT count(*) FROM event_frames")
}
