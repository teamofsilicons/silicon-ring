//! Voicemail: storage, delivery (WebSocket, alert push, Ting) and the voicemail endpoints.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ring_proto::{
    AccountKind, AudioStatus, CallState, EntryKind, Event, Page, Time, TranscriptStatus, Voicemail,
    VoicemailPatch, VoicemailReason,
};
use serde::Deserialize;
use serde_json::json;
use sqlx::FromRow;

use crate::accounts;
use crate::app::AppState;
use crate::calls::api::{decode_cursor, encode_cursor, resolve_uuid};
use crate::calls::{self, Effects, enum_from};
use crate::db::{Conn, Result, exec, maybe, row, rows};
use crate::deletion;
use crate::error::{ApiError, ApiResult};
use crate::events;
use crate::extract::{ApiJson, ApiQuery, Auth};
use crate::ting;
use crate::util::{now_ms, time};

/// Recordings shorter than this with no words are a hang-up during the greeting, not a message.
const MIN_MESSAGE_MS: u64 = 1500;

struct Row {
    vm: Voicemail,
    audio_key: Option<String>,
    delivered: bool,
    deleted: bool,
    recorded: bool,
}

macro_rules! select {
    ($rest:literal) => {
        concat!(
            "SELECT voicemail_id, ringid, from_uuid, to_uuid, reason, decline_reason, created_at, duration_ms, audio_status, transcript,
               transcript_status, read, audio_key, delivered, deleted_at, text FROM voicemails ",
            $rest
        )
    };
}

#[derive(FromRow)]
struct Stored {
    voicemail_id: String,
    ringid: String,
    from_uuid: String,
    to_uuid: String,
    reason: String,
    decline_reason: Option<String>,
    created_at: i64,
    duration_ms: Option<i64>,
    audio_status: String,
    transcript: Option<String>,
    transcript_status: String,
    read: bool,
    audio_key: Option<String>,
    delivered: bool,
    deleted_at: Option<i64>,
    text: Option<String>,
}

async fn with_accounts(conn: &mut Conn, stored: Vec<Stored>) -> Result<Vec<Row>> {
    let uuids: Vec<&str> = stored
        .iter()
        .flat_map(|r| [r.from_uuid.as_str(), r.to_uuid.as_str()])
        .collect();
    let accounts = accounts::load_many(conn, &uuids).await?;
    let account = |uuid: &str| {
        accounts
            .get(uuid)
            .cloned()
            .unwrap_or_else(|| accounts::placeholder(uuid))
    };
    Ok(stored
        .into_iter()
        .map(|r| Row {
            vm: Voicemail {
                from: account(&r.from_uuid),
                to: account(&r.to_uuid),
                voicemail_id: r.voicemail_id,
                ringid: r.ringid,
                reason: enum_from(&r.reason).unwrap_or(VoicemailReason::Missed),
                decline_reason: r.decline_reason,
                created_at: time(r.created_at),
                duration_ms: r.duration_ms.map(|d| d.max(0) as u64),
                audio_status: enum_from(&r.audio_status).unwrap_or(AudioStatus::Failed),
                transcript: r.transcript,
                transcript_status: enum_from(&r.transcript_status)
                    .unwrap_or(TranscriptStatus::Pending),
                read: r.read,
                audio_url: None,
            },
            audio_key: r.audio_key,
            delivered: r.delivered,
            deleted: r.deleted_at.is_some(),
            recorded: r.text.is_none(),
        })
        .collect())
}

async fn load_row(conn: &mut Conn, id: &str) -> Result<Option<Row>> {
    let stored: Option<Stored> = row!(conn, select!("WHERE voicemail_id = $1"), id)?;
    let stored = stored.into_iter().collect();
    Ok(with_accounts(conn, stored).await?.pop())
}

/// The same, kept as it is until the transaction ends.
async fn lock_row(conn: &mut Conn, id: &str) -> Result<Option<Row>> {
    exec!(
        conn,
        "SELECT 1 FROM voicemails WHERE voicemail_id = $1 FOR UPDATE",
        id
    )?;
    load_row(conn, id).await
}

pub async fn load(conn: &mut Conn, id: &str) -> Result<Option<Voicemail>> {
    Ok(load_row(conn, id).await?.map(|r| r.vm))
}

/// Marks a voicemail delivered and queues the Ting for a silicon recipient, once.
pub async fn deliver_tx(conn: &mut Conn, id: &str) -> Result<()> {
    let delivered = exec!(
        conn,
        "UPDATE voicemails SET delivered = TRUE WHERE voicemail_id = $1 AND NOT delivered AND deleted_at IS NULL",
        id
    )?;
    if delivered == 0 {
        return Ok(());
    }
    let Some(vm) = load(conn, id).await? else {
        return Ok(());
    };
    let payload = json!({
        "voicemail_id": id,
        "ringid": vm.ringid,
        "from": vm.from,
        "reason": vm.reason,
        "transcript": vm.transcript,
    });
    ting::enqueue(
        conn,
        &vm.to,
        ting::types::VOICEMAIL_RECEIVED,
        &format!("voicemail:{id}"),
        payload,
        ting::PRIORITY_INCOMING,
    )
    .await
}

/// Tells the recipient (and the sender) about a new or changed voicemail, when the transaction
/// commits. Returns the voicemail when it should also be pushed to the recipient's devices then.
pub async fn announce(conn: &mut Conn, id: &str, received: bool) -> Result<Option<Voicemail>> {
    let Some(vm) = load(conn, id).await? else {
        return Ok(None);
    };
    tell(conn, &vm, received).await?;
    Ok((received && vm.to.kind == AccountKind::Carbon).then_some(vm))
}

async fn tell(conn: &mut Conn, vm: &Voicemail, received: bool) -> Result<()> {
    let updated = Event::VoicemailUpdated {
        voicemail: vm.clone(),
    };
    if received {
        let event = Event::VoicemailReceived {
            voicemail: vm.clone(),
        };
        events::send(conn, &vm.to.uuid, &event).await?;
    } else {
        events::send(conn, &vm.to.uuid, &updated).await?;
    }
    // Not once the sender has deleted the Ring account it left this voicemail from.
    let kept = accounts::ring_deleted_at(conn, &vm.from.uuid)
        .await?
        .is_none_or(|at| vm.created_at.millis() >= at);
    if kept {
        events::send(conn, &vm.from.uuid, &updated).await?;
    }
    Ok(())
}

/// ring-media finished recording/transcribing or synthesising a voicemail. It may say so twice.
pub async fn finished(
    app: &AppState,
    id: &str,
    s3_key: Option<String>,
    duration_ms: Option<u64>,
    transcript: Option<String>,
    error: Option<String>,
) -> ApiResult<()> {
    if let Some(error) = &error {
        tracing::warn!(
            voicemail_id = id,
            error = error.as_str(),
            "ring-media reported a voicemail problem"
        );
    }
    let transcript = transcript
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let mut tx = app.db.begin().await?;
    let ringid: Option<String> = maybe!(
        tx,
        "SELECT ringid FROM voicemails WHERE voicemail_id = $1",
        id
    )?;
    // The call before the voicemail, as everything that changes both does.
    let call = match &ringid {
        Some(ringid) => calls::lock(&mut tx, ringid).await?,
        None => None,
    };
    // Still in voicemail, ring-media stopped on its own (time limit reached): the message is
    // complete, and the call ends with it.
    let over = call
        .as_ref()
        .is_some_and(|c| c.call.state == CallState::Voicemail);
    let found = lock_row(&mut tx, id).await?.filter(|r| !r.deleted);
    let gone = found.is_none();
    let new = found.filter(|r| r.vm.audio_status != AudioStatus::Ready);
    let (Some(call), Some(r)) = (call, new) else {
        // The voicemail was deleted (or its Ring account was) while the audio was uploading.
        if gone && let Some(key) = s3_key {
            deletion::delete_stored(&mut tx, vec![key]).await?;
        }
        tx.commit().await?;
        // Said twice, because the first time did not get this far.
        if over && let Some(ringid) = &ringid {
            calls::engine::finish_voicemail(app, ringid).await?;
        }
        return Ok(());
    };
    let ringid = call.call.ringid.as_str();
    let mut fx = Effects::default();
    let empty =
        r.recorded && transcript.is_none() && duration_ms.is_none_or(|d| d < MIN_MESSAGE_MS);
    if empty || (r.recorded && s3_key.is_none() && transcript.is_none()) {
        // A hang-up during the greeting leaves nothing worth delivering.
        exec!(
            tx,
            "UPDATE voicemails SET deleted_at = $2, audio_status = 'failed', transcript_status = 'failed' WHERE voicemail_id = $1",
            id,
            now_ms()
        )?;
        exec!(
            tx,
            "UPDATE calls SET voicemail_id = NULL WHERE ringid = $1 AND voicemail_id = $2",
            ringid,
            id
        )?;
        deletion::delete_stored(&mut tx, s3_key.into_iter().collect()).await?;
    } else {
        let audio_status = if s3_key.is_some() { "ready" } else { "failed" };
        let transcript_status = if r.recorded && transcript.is_none() {
            "failed"
        } else {
            "ready"
        };
        exec!(
            tx,
            "UPDATE voicemails SET audio_status = $2, audio_key = COALESCE($3, audio_key), duration_ms = COALESCE($4, duration_ms),
               transcript = CASE WHEN text IS NULL THEN $5 ELSE transcript END, transcript_status = $6 WHERE voicemail_id = $1",
            id,
            audio_status,
            s3_key,
            duration_ms.map(|d| d as i64),
            transcript,
            transcript_status
        )?;
        if r.recorded {
            let entry = crate::transcript::append(
                &mut tx,
                ringid,
                EntryKind::Voicemail,
                Some(&r.vm.from),
                None,
                json!({"voicemail_id": id}),
                None,
            )
            .await?;
            fx.entry(entry, None);
        }
        if r.delivered {
            announce(&mut tx, id, false).await?;
        } else {
            deliver_tx(&mut tx, id).await?;
            fx.voicemail = Some(id.to_string());
        }
    }
    fx.call_ended = call.call.state == CallState::Ended;
    fx.call_updated = !over && !fx.call_ended;
    fx.commit(app, tx, ringid).await?;
    if over {
        calls::engine::finish_voicemail(app, ringid).await?;
    }
    Ok(())
}

// ---- HTTP -------------------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct ListQuery {
    unread: Option<bool>,
    from: Option<String>,
    since: Option<String>,
    until: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

fn parse_time(field: &str, value: Option<&str>) -> ApiResult<Option<i64>> {
    match value.filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(v) => Time::parse(v)
            .map(|t| Some(t.millis()))
            .ok_or_else(|| ApiError::invalid(format!("{field} must be an RFC 3339 timestamp."))),
    }
}

pub async fn list(
    State(app): State<AppState>,
    auth: Auth,
    ApiQuery(q): ApiQuery<ListQuery>,
) -> ApiResult<Json<Page<Voicemail>>> {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let from = match q.from.as_deref().filter(|f| !f.is_empty()) {
        Some(f) => Some(resolve_uuid(&app, f).await?),
        None => None,
    };
    let since = parse_time("since", q.since.as_deref())?;
    let until = parse_time("until", q.until.as_deref())?;
    let cursor = decode_cursor(q.cursor.as_deref())?;
    let (before, before_id) = cursor.unzip();
    let mut conn = app.db.conn().await?;
    let mut stored: Vec<Stored> = rows!(
        conn,
        select!(
            "WHERE to_uuid = $1 AND deleted_at IS NULL AND delivered AND (NOT $2 OR NOT read)
               AND ($3::TEXT IS NULL OR from_uuid = $3)
               AND ($4::BIGINT IS NULL OR created_at >= $4)
               AND ($5::BIGINT IS NULL OR created_at < $5)
               AND ($6::BIGINT IS NULL OR created_at < $6 OR (created_at = $6 AND voicemail_id < $7))
             ORDER BY created_at DESC, voicemail_id DESC LIMIT $8"
        ),
        auth.uuid(),
        q.unread == Some(true),
        from,
        since,
        until,
        before,
        before_id,
        limit + 1
    )?;
    let more = stored.len() as i64 > limit;
    stored.truncate(limit as usize);
    let next_cursor = stored
        .last()
        .filter(|_| more)
        .map(|r| encode_cursor(r.created_at, &r.voicemail_id));
    let items = with_accounts(&mut conn, stored).await?;
    Ok(Json(Page {
        items: items.into_iter().map(|r| r.vm).collect(),
        next_cursor,
    }))
}

/// The recipient sees a delivered voicemail; the sender sees what it left, unless that was from a
/// Ring account it has since deleted (`mine_since`).
fn visible(auth: &Auth, r: &Row, mine_since: i64) -> bool {
    !r.deleted
        && (r.vm.to.uuid == auth.account.uuid && r.delivered
            || r.vm.from.uuid == auth.account.uuid && r.vm.created_at.millis() >= mine_since)
}

pub async fn get(
    State(app): State<AppState>,
    auth: Auth,
    Path(id): Path<String>,
) -> ApiResult<Json<Voicemail>> {
    let (row, mine_since) = {
        let mut conn = app.db.conn().await?;
        let row = load_row(&mut conn, &id).await?;
        let deleted_at = accounts::ring_deleted_at(&mut conn, auth.uuid()).await?;
        (row, deleted_at.unwrap_or(0))
    };
    let r = row
        .filter(|r| visible(&auth, r, mine_since))
        .ok_or_else(|| ApiError::not_found("Voicemail"))?;
    let mut vm = r.vm;
    if vm.audio_status == AudioStatus::Ready
        && let (Some(key), Some(s3)) = (&r.audio_key, &app.s3)
    {
        match crate::recordings::playable(&app, &auth, key).await {
            Ok(Some(key)) => match s3.presign_get(&key).await {
                Ok((url, _)) => vm.audio_url = Some(url),
                Err(error) => tracing::warn!(%error, "could not presign voicemail audio"),
            },
            // Its words are there either way, and the audio the next time it is opened.
            Ok(None) => {}
            Err(error) => tracing::warn!(error = %error.message, "no voicemail audio to play"),
        }
    }
    Ok(Json(vm))
}

pub async fn patch(
    State(app): State<AppState>,
    auth: Auth,
    Path(id): Path<String>,
    ApiJson(patch): ApiJson<VoicemailPatch>,
) -> ApiResult<Json<Voicemail>> {
    let mut tx = app.db.begin().await?;
    let changed = exec!(
        tx,
        "UPDATE voicemails SET read = $2 WHERE voicemail_id = $1 AND to_uuid = $3 AND delivered AND deleted_at IS NULL",
        &id,
        patch.read,
        auth.uuid()
    )?;
    let vm = load(&mut tx, &id).await?.filter(|_| changed == 1);
    let vm = vm.ok_or_else(|| ApiError::not_found("Voicemail"))?;
    tell(&mut tx, &vm, false).await?;
    tx.commit().await?;
    Ok(Json(vm))
}

pub async fn delete(
    State(app): State<AppState>,
    auth: Auth,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let mut tx = app.db.begin().await?;
    let r = lock_row(&mut tx, &id)
        .await?
        .filter(|r| !r.deleted && r.delivered && r.vm.to.uuid == auth.account.uuid)
        .ok_or_else(|| ApiError::not_found("Voicemail"))?;
    // The row stays as a marker (the call still points at it); its words and audio go. The audio
    // is deleted from S3 durably, retried until it is gone.
    exec!(
        tx,
        "UPDATE voicemails SET deleted_at = $2, transcript = NULL, text = NULL, audio_key = NULL WHERE voicemail_id = $1",
        &id,
        now_ms()
    )?;
    // A silicon's notification carried the transcript.
    exec!(
        tx,
        "DELETE FROM ting_outbox WHERE key = $1",
        format!("voicemail:{id}")
    )?;
    // Without a key its audio is still being made: this is where it would be.
    let audio = r
        .audio_key
        .unwrap_or_else(|| crate::recordings::voicemail_key(&app, true, &id));
    deletion::delete_stored(&mut tx, vec![audio]).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
