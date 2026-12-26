//! The running copies of this server: each says every few seconds that it is there, and clears up
//! after one that stopped saying so.

use std::collections::HashSet;
use std::time::Duration;

use crate::app::AppState;
use crate::db::{Conn, Result, exec, rows, value, values};

const BEAT_EVERY: Duration = Duration::from_secs(5);
/// A copy not heard from for this long is gone: its sockets count as closed.
const GONE_MS: i64 = 15_000;
/// Beats in a row before this copy may say another one is gone. After Postgres was away for a while
/// everybody looks gone, until they had the time to say otherwise. The same holds for ring-media after
/// this server was away: it tries to connect every 10 seconds.
const SURE_AFTER: u32 = 6;

/// Beats until the server stops. The first beat makes this copy known, which its sockets need.
pub async fn worker(app: AppState) {
    let mut in_a_row = 0u32;
    let mut known = false;
    let mut tick = tokio::time::interval(BEAT_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = app.stopping_done.cancelled() => return,
        }
        match tokio::time::timeout(BEAT_EVERY * 2, beat(&app)).await {
            Ok(Ok(new)) => {
                if new && known {
                    // Another copy took this one for dead, and told people that devices went offline.
                    tracing::warn!("this copy was taken for gone; its sockets reconnect");
                    app.hub.close_all();
                }
                known = true;
                in_a_row += 1;
            }
            failed => {
                if let Ok(Err(error)) = failed {
                    tracing::warn!(%error, "could not say that this copy is running");
                } else {
                    tracing::warn!("Postgres took too long to hear that this copy is running");
                }
                in_a_row = 0;
                continue;
            }
        }
        if app.hub.take_unforgotten()
            && let Err(error) = forget_closed(&app).await
        {
            tracing::warn!(%error, "could not store which sockets are closed");
            app.hub.forget_later();
        }
        if in_a_row >= SURE_AFTER {
            if let Err(error) = clear_up(&app).await {
                tracing::warn!(%error, "could not clear up after a copy that is gone");
            }
        }
        crate::media::tend(&app, in_a_row >= SURE_AFTER).await;
    }
}

/// Returns whether this copy was not known (any more).
async fn beat(app: &AppState) -> Result<bool> {
    let mut conn = app.db.conn().await?;
    let new: bool = value!(
        conn,
        "INSERT INTO server_copies (copy_id, started_at, seen_at) VALUES ($1, ring_now(), ring_now())
         ON CONFLICT (copy_id) DO UPDATE SET seen_at = excluded.seen_at RETURNING xmax = 0",
        &app.copy_id
    )?;
    crate::events::echo(&mut conn, &app.copy_id).await?;
    Ok(new)
}

/// Removes sockets of this copy that could not be removed when they closed.
async fn forget_closed(app: &AppState) -> Result<()> {
    let open = app.hub.open_sockets();
    let mut conn = app.db.conn().await?;
    exec!(
        conn,
        "DELETE FROM open_sockets WHERE copy_id = $1 AND NOT (socket_id = ANY($2))",
        &app.copy_id,
        open
    )?;
    Ok(())
}

/// Removes the copies that are gone, and tells accounts which of their devices went offline.
async fn clear_up(app: &AppState) -> Result<()> {
    let mut conn = app.db.conn().await?;
    let gone: Vec<String> = values!(
        conn,
        "SELECT copy_id FROM server_copies WHERE seen_at < ring_now() - $1",
        GONE_MS
    )?;
    drop(conn);
    for copy_id in gone {
        let mut tx = app.db.begin().await?;
        let removed = exec!(
            tx,
            "SELECT 1 FROM server_copies WHERE copy_id = $1 AND seen_at < ring_now() - $2 FOR UPDATE SKIP LOCKED",
            &copy_id,
            GONE_MS
        )?;
        if removed == 0 {
            continue;
        }
        remove(&mut tx, &copy_id).await?;
        tx.commit().await?;
        tracing::warn!(copy_id, "a copy of this server is gone");
    }
    Ok(())
}

/// Takes a copy and its sockets out, and announces the devices that are offline now.
async fn remove(conn: &mut Conn, copy_id: &str) -> Result<()> {
    let devices: Vec<(String, String)> = rows!(
        conn,
        "DELETE FROM open_sockets WHERE copy_id = $1 RETURNING account_uuid, device_id",
        copy_id
    )?;
    exec!(
        conn,
        "DELETE FROM server_copies WHERE copy_id = $1",
        copy_id
    )?;
    let devices: HashSet<_> = devices.into_iter().collect();
    for (uuid, device_id) in devices {
        crate::realtime::announce_device(conn, &uuid, &device_id).await?;
    }
    Ok(())
}

/// The last thing a copy does: its devices are offline until they are connected to another one.
pub async fn leave(app: &AppState) -> Result<()> {
    let mut tx = app.db.begin().await?;
    remove(&mut tx, &app.copy_id).await?;
    tx.commit().await
}

/// Which of these devices have a socket open on any living copy.
pub async fn online(conn: &mut Conn, devices: &[&str]) -> Result<HashSet<String>> {
    if devices.is_empty() {
        return Ok(HashSet::new());
    }
    let online: Vec<String> = values!(
        conn,
        "SELECT DISTINCT o.device_id FROM open_sockets o JOIN server_copies c ON c.copy_id = o.copy_id
         WHERE o.device_id = ANY($1) AND c.seen_at >= ring_now() - $2",
        devices,
        GONE_MS
    )?;
    Ok(online.into_iter().collect())
}
