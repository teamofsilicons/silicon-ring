//! Blocking: `GET /v1/blocks`, `PUT /v1/blocks/{ref}`, `DELETE /v1/blocks/{ref}`.
//!
//! A blocked account can still call the blocker, but the call rings none of the blocker's devices
//! (no push, no Ting, no voicemail, no missed-call notice) and ends unanswered when it times out;
//! an invitation from it into another call goes the same way. To the blocked account it looks
//! like any call nobody answers. The blocker's own calls are unaffected.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ring_proto::{Account, Items, RingingStoppedReason};

use crate::accounts;
use crate::app::AppState;
use crate::calls::{self, Effects};
use crate::db::{Conn, Result, exec, lock_account, rows, value, values};
use crate::error::{ApiError, ApiResult};
use crate::extract::Auth;
use crate::util::now_ms;

/// True when `blocker` has blocked `blocked`.
pub async fn is_blocked(conn: &mut Conn, blocker: &str, blocked: &str) -> Result<bool> {
    value!(
        conn,
        "SELECT EXISTS (SELECT 1 FROM blocks WHERE blocker_uuid = $1 AND blocked_uuid = $2)",
        blocker,
        blocked
    )
}

pub async fn list(State(app): State<AppState>, auth: Auth) -> ApiResult<Json<Items<Account>>> {
    let mut conn = app.db.conn().await?;
    let uuids: Vec<String> = values!(
        conn,
        "SELECT blocked_uuid FROM blocks WHERE blocker_uuid = $1 ORDER BY created_at DESC, blocked_uuid",
        auth.uuid()
    )?;
    let asked: Vec<&str> = uuids.iter().map(String::as_str).collect();
    let mut found = accounts::load_many(&mut conn, &asked).await?;
    let items = asked
        .iter()
        .map(|uuid| {
            found
                .remove(*uuid)
                .unwrap_or_else(|| accounts::placeholder(uuid))
        })
        .collect();
    Ok(Json(Items { items }))
}

pub async fn put(
    State(app): State<AppState>,
    auth: Auth,
    Path(reference): Path<String>,
) -> ApiResult<StatusCode> {
    let blocked = accounts::resolve(&app, &reference).await?;
    if blocked.uuid == auth.uuid() {
        return Err(ApiError::invalid("You can't block yourself."));
    }
    let mut tx = app.db.begin().await?;
    // Whoever calls or invites the blocker holds the other side of this lock: the call is either
    // stored by now, and found below, or it will see the block.
    lock_account(&mut tx, auth.uuid()).await?;
    // Its Ring account was deleted while this request ran: nothing may stay behind.
    if crate::deletion::gone(&mut tx, auth.uuid()).await? {
        return Err(ApiError::session_expired());
    }
    exec!(
        tx,
        "INSERT INTO blocks (blocker_uuid, blocked_uuid, created_at) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
        auth.uuid(),
        &blocked.uuid,
        now_ms()
    )?;
    tx.commit().await?;
    silence_ringing(&app, auth.uuid(), &blocked.uuid).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete(
    State(app): State<AppState>,
    auth: Auth,
    Path(reference): Path<String>,
) -> ApiResult<StatusCode> {
    // Known accounts are looked up here, so an account that no longer exists can be unblocked.
    // One Accounts does not know either was never blocked: nothing to do.
    let uuid = match known(&app, &reference).await? {
        Some(uuid) => uuid,
        None => match accounts::resolve(&app, &reference).await {
            Ok(account) => account.uuid,
            Err(error) if error.code == ring_proto::codes::ACCOUNT_NOT_FOUND => {
                return Ok(StatusCode::NO_CONTENT);
            }
            Err(error) => return Err(error),
        },
    };
    let mut conn = app.db.conn().await?;
    exec!(
        conn,
        "DELETE FROM blocks WHERE blocker_uuid = $1 AND blocked_uuid = $2",
        auth.uuid(),
        uuid
    )?;
    Ok(StatusCode::NO_CONTENT)
}

/// The uuid of an account Ring already knows by this reference.
async fn known(app: &AppState, reference: &str) -> Result<Option<String>> {
    let Some(normalized) = ring_proto::normalize_actor_ref(reference) else {
        return Ok(None);
    };
    let mut conn = app.db.conn().await?;
    let row = if normalized.starts_with("c:") || normalized.starts_with("si:") {
        accounts::find_by_id(&mut conn, &normalized).await?
    } else {
        accounts::get_row(&mut conn, &normalized).await?
    };
    Ok(row.map(|r| r.account.uuid))
}

/// Calls from `blocked` that are ringing `blocker` right now stop ringing on the blocker's devices
/// and go on as if unanswered.
async fn silence_ringing(app: &AppState, blocker: &str, blocked: &str) -> ApiResult<()> {
    let ringing: Vec<(String, String)> = {
        let mut conn = app.db.conn().await?;
        rows!(
            conn,
            "SELECT ringid, invitation_id FROM invitations WHERE to_uuid = $1 AND from_uuid = $2 AND state = 'ringing' AND NOT hidden",
            blocker,
            blocked
        )?
    };
    for (ringid, invitation_id) in ringing {
        let mut tx = app.db.begin().await?;
        let Some(data) = calls::lock(&mut tx, &ringid).await? else {
            continue;
        };
        let Some(inv) = data
            .ringing()
            .find(|i| i.invitation_id == invitation_id && !i.hidden)
        else {
            continue;
        };
        exec!(
            tx,
            "UPDATE invitations SET hidden = TRUE WHERE invitation_id = $1",
            &invitation_id
        )?;
        let mut fx = Effects::default();
        // The invitation as it was, so the blocker's devices hear that it stopped.
        fx.stop(inv, RingingStoppedReason::Cancelled, None);
        fx.commit(app, tx, &ringid).await?;
    }
    Ok(())
}
