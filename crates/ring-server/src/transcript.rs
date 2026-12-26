//! Transcript entries, delegations and representative messages, plus the 10 s Ting batches.

use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ring_proto::internal::ToMedia;
use ring_proto::{
    Account, CallState, Delegation, DelegationReply, DelegationStatus, EntryKind, Event, Items,
    MessageKind, MessageStatus, RepresentativeStatus, SendMessage, SentMessage, TranscriptEntry,
    TranscriptPage, limits,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::FromRow;

use crate::accounts;
use crate::app::AppState;
use crate::calls::{self, CallData, Effects, enum_from, enum_str};
use crate::db::{Conn, Result, exec, row, rows, value, values};
use crate::error::{ApiError, ApiResult};
use crate::extract::{ApiJson, ApiQuery, Auth};
use crate::timers::{self, Job};
use crate::util::{check_len, new_id, now_ms, time};
use crate::{events, media, ratelimit, ting};

/// Delegations carry the transcript of the last 30 seconds as context.
const DELEGATION_CONTEXT_MS: i64 = 30_000;
/// Ting bodies must stay below 256 KiB; batches are split well below that.
const BATCH_LIMIT_BYTES: usize = 190 * 1024;
/// Silicons on a live call get what was said at most this long after it.
const BATCH_EVERY: Duration = Duration::from_secs(10);
/// How many of a call's last entries a repeated one is looked for in.
const REPEATED_WITHIN: i64 = 1000;

/// Appends one entry with the call's next sequence number. Must run inside a transaction: the
/// number stays taken, and the call locked, until it ends.
pub async fn append(
    conn: &mut Conn,
    ringid: &str,
    kind: EntryKind,
    actor: Option<&Account>,
    text: Option<&str>,
    data: Value,
    owner: Option<&str>,
) -> Result<TranscriptEntry> {
    let numbered: Option<(i64, Option<i64>)> = row!(
        conn,
        "UPDATE calls SET next_seq = next_seq + 1 WHERE ringid = $1 RETURNING next_seq - 1, answered_at",
        ringid
    )?;
    let (seq, answered_at) = numbered.ok_or(sqlx::Error::RowNotFound)?;
    let at = now_ms();
    let offset_ms = answered_at.map(|a| (at - a).max(0));
    // Postgres keeps no NUL characters, and what somebody said must not fail for one.
    let text = text.map(|t| t.replace('\0', ""));
    exec!(
        conn,
        "INSERT INTO transcript_entries (ringid, seq, at, offset_ms, kind, actor_uuid, text, data, owner_uuid)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        ringid,
        seq,
        at,
        offset_ms,
        kind.as_str(),
        actor.map(|a| a.uuid.as_str()),
        text.as_deref(),
        data.to_string(),
        owner
    )?;
    Ok(TranscriptEntry {
        seq: seq as u64,
        at: time(at),
        offset_ms,
        kind,
        actor: actor.cloned(),
        text,
        data,
    })
}

/// Entries visible to `viewer` after `after_seq`.
pub async fn entries(
    conn: &mut Conn,
    ringid: &str,
    viewer: &str,
    after_seq: i64,
    limit: i64,
) -> Result<Vec<TranscriptEntry>> {
    entries_where(conn, ringid, viewer, after_seq, None, limit, true).await
}

#[derive(FromRow)]
struct StoredEntry {
    seq: i64,
    at: i64,
    offset_ms: Option<i64>,
    kind: String,
    actor_uuid: Option<String>,
    text: Option<String>,
    data: String,
}

async fn entries_where(
    conn: &mut Conn,
    ringid: &str,
    viewer: &str,
    after_seq: i64,
    since_at: Option<i64>,
    limit: i64,
    with_words: bool,
) -> Result<Vec<TranscriptEntry>> {
    let found: Vec<StoredEntry> = rows!(
        conn,
        "SELECT seq, at, offset_ms, kind, actor_uuid, text, data FROM transcript_entries
         WHERE ringid = $1 AND seq > $2 AND (owner_uuid IS NULL OR owner_uuid = $3) AND ($4::BIGINT IS NULL OR at >= $4)
           AND ($6 OR kind NOT IN ('speech', 'note'))
         ORDER BY seq LIMIT $5",
        ringid,
        after_seq,
        viewer,
        since_at,
        limit,
        with_words
    )?;
    let actors: Vec<&str> = found
        .iter()
        .filter_map(|r| r.actor_uuid.as_deref())
        .collect();
    let actors = accounts::load_many(conn, &actors).await?;
    Ok(found
        .into_iter()
        .map(|r| TranscriptEntry {
            seq: r.seq as u64,
            at: time(r.at),
            offset_ms: r.offset_ms,
            kind: enum_from(&r.kind).unwrap_or(EntryKind::Note),
            actor: r.actor_uuid.and_then(|uuid| actors.get(&uuid).cloned()),
            text: r.text,
            data: serde_json::from_str(&r.data).unwrap_or_else(|_| json!({})),
        })
        .collect())
}

/// Queues `ring.transcriptBatch` tings for each silicon in `silicons` with the entries they have
/// not been sent yet. The call must be locked, and `data` read after that.
pub async fn flush_batches(conn: &mut Conn, data: &CallData, silicons: &[String]) -> Result<()> {
    let ringid = data.call.ringid.as_str();
    for uuid in silicons {
        let Some(p) = data.participant(uuid) else {
            continue;
        };
        let pending = entries(conn, ringid, uuid, p.ting_seq, 2000).await?;
        // Entries the silicon may not see still advance its cursor.
        let newest: i64 = value!(
            conn,
            "SELECT next_seq - 1 FROM calls WHERE ringid = $1",
            ringid
        )?;
        let last = pending.last().map(|e| e.seq as i64).unwrap_or(newest);
        if last <= p.ting_seq {
            continue;
        }
        let recipient = data.account(uuid);
        for batch in batches(pending) {
            let from_seq = batch.first().map(|e| e.seq).unwrap_or_default();
            let to_seq = batch.last().map(|e| e.seq).unwrap_or_default();
            ting::enqueue(
                conn,
                &recipient,
                ting::types::TRANSCRIPT_BATCH,
                &format!("transcript:{ringid}:{uuid}:{from_seq}-{to_seq}"),
                json!({"ringid": ringid, "from_seq": from_seq, "to_seq": to_seq, "entries": batch}),
                ting::PRIORITY_BATCH,
            )
            .await?;
        }
        exec!(
            conn,
            "UPDATE participants SET ting_seq = $3 WHERE ringid = $1 AND account_uuid = $2",
            ringid,
            uuid,
            last
        )?;
    }
    Ok(())
}

/// Splits entries into batches that fit into a ting.
fn batches(entries: Vec<TranscriptEntry>) -> Vec<Vec<TranscriptEntry>> {
    let mut out: Vec<Vec<TranscriptEntry>> = Vec::new();
    let mut size = 0usize;
    for entry in entries {
        let entry_size = serde_json::to_vec(&entry).map(|v| v.len()).unwrap_or(0);
        match out.last_mut() {
            Some(batch) if size + entry_size <= BATCH_LIMIT_BYTES => {
                size += entry_size;
                batch.push(entry);
            }
            _ => {
                size = entry_size;
                out.push(vec![entry]);
            }
        }
    }
    out
}

fn batch_timer(ringid: &str) -> String {
    format!("batch:{ringid}")
}

/// Has the silicons on the call told about its new entries soon, in the transaction that wrote them.
pub async fn schedule_batch(conn: &mut Conn, data: &CallData) -> Result<()> {
    let ringid = data.call.ringid.as_str();
    if data.call.state == CallState::Ended
        || !data.joined().any(|p| data.is_silicon(&p.account_uuid))
    {
        return Ok(());
    }
    let job = Job::TranscriptBatch {
        ringid: ringid.to_string(),
    };
    timers::schedule_once(conn, &batch_timer(ringid), BATCH_EVERY, &job).await
}

/// Sends silicons on a live call the transcript entries since their last batch.
pub async fn send_batch(app: &AppState, ringid: &str) -> ApiResult<()> {
    let mut tx = app.db.begin().await?;
    let Some(data) = calls::lock(&mut tx, ringid).await? else {
        return Ok(());
    };
    // One that ended has told them everything already.
    if data.call.state == CallState::Ended {
        return Ok(());
    }
    let silicons: Vec<String> = data
        .joined()
        .filter(|p| data.is_silicon(&p.account_uuid))
        .map(|p| p.account_uuid.clone())
        .collect();
    flush_batches(&mut tx, &data, &silicons).await?;
    tx.commit().await?;
    Ok(())
}

// ring-media sends a message again when it is not sure that this server stored it, so each of these
// changes nothing the second time.

// ---- inbound from ring-media ------------------------------------------------------------------

pub async fn speech_final(
    app: &AppState,
    ringid: &str,
    account_uuid: &str,
    segment_id: &str,
    text: &str,
) -> ApiResult<()> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(());
    }
    let mut tx = app.db.begin().await?;
    let Some(data) = calls::lock(&mut tx, ringid).await? else {
        return Ok(());
    };
    if data.call.state == CallState::Ended || data.participant(account_uuid).is_none() {
        return Ok(());
    }
    let segment = json!({"segment_id": segment_id});
    let repeated: bool = value!(
        tx,
        "SELECT EXISTS (SELECT 1 FROM transcript_entries e JOIN calls c ON c.ringid = e.ringid
           WHERE e.ringid = $1 AND e.seq >= c.next_seq - $3 AND e.kind = 'speech' AND e.data = $2)",
        ringid,
        segment.to_string(),
        REPEATED_WITHIN
    )?;
    if repeated {
        return Ok(());
    }
    let actor = data.account(account_uuid);
    let mut fx = Effects::default();
    let entry = append(
        &mut tx,
        ringid,
        EntryKind::Speech,
        Some(&actor),
        Some(text),
        segment,
        None,
    )
    .await?;
    fx.entry(entry, None);
    fx.commit(app, tx, ringid).await?;
    Ok(())
}

/// What somebody is saying right now. Shown, never stored.
pub async fn speech_partial(
    app: &AppState,
    ringid: &str,
    account_uuid: &str,
    segment_id: &str,
    text: &str,
) -> ApiResult<()> {
    let mut conn = app.db.conn().await?;
    let joined: Vec<String> = values!(
        conn,
        "SELECT p.account_uuid FROM participants p JOIN calls c ON c.ringid = p.ringid
         WHERE p.ringid = $1 AND p.state = 'joined' AND c.state != 'ended'",
        ringid
    )?;
    if joined.is_empty() {
        return Ok(());
    }
    let speaker = accounts::get(&mut conn, account_uuid)
        .await?
        .unwrap_or_else(|| accounts::placeholder(account_uuid));
    let event = Event::TranscriptPartial {
        ringid: ringid.to_string(),
        speaker,
        segment_id: segment_id.to_string(),
        text: text.replace('\0', ""),
    };
    let to: Vec<&str> = joined.iter().map(String::as_str).collect();
    events::send_frame(&mut conn, &to, &crate::realtime::frame(&event)).await?;
    Ok(())
}

pub async fn delegation_created(
    app: &AppState,
    ringid: &str,
    silicon_uuid: &str,
    delegation_id: &str,
    request: Option<String>,
) -> ApiResult<()> {
    let request = request
        .map(|r| r.replace('\0', "").trim().to_string())
        .filter(|r| !r.is_empty());
    let mut tx = app.db.begin().await?;
    let Some(data) = calls::lock(&mut tx, ringid).await? else {
        return Ok(());
    };
    let joined = data.participant(silicon_uuid).is_some_and(|p| p.joined());
    if data.call.state == CallState::Ended || !joined || !data.is_silicon(silicon_uuid) {
        return Ok(());
    }
    let since = now_ms() - DELEGATION_CONTEXT_MS;
    let context = entries_where(&mut tx, ringid, silicon_uuid, 0, Some(since), 500, true).await?;
    let now = now_ms();
    let inserted = exec!(
        tx,
        "INSERT INTO delegations (delegation_id, ringid, silicon_uuid, created_at, status, request, context)
         VALUES ($1, $2, $3, $4, 'open', $5, $6) ON CONFLICT (delegation_id) DO NOTHING",
        delegation_id,
        ringid,
        silicon_uuid,
        now,
        request.as_deref(),
        serde_json::to_string(&context).unwrap_or_else(|_| "[]".into())
    )?;
    if inserted == 0 {
        return Ok(());
    }
    let mut fx = Effects::default();
    let silicon = data.account(silicon_uuid);
    let entry = append(
        &mut tx,
        ringid,
        EntryKind::Delegation,
        Some(&silicon),
        request.as_deref(),
        json!({"delegation_id": delegation_id, "request": request}),
        Some(silicon_uuid),
    )
    .await?;
    fx.entry(entry, Some(silicon_uuid.to_string()));
    ting::enqueue(
        &mut tx,
        &silicon,
        ting::types::DELEGATION_CREATED,
        &format!("delegation:{delegation_id}"),
        json!({"ringid": ringid, "delegation_id": delegation_id, "request": request, "context": context}),
        ting::PRIORITY_DELEGATION,
    )
    .await?;
    let delegation = Delegation {
        delegation_id: delegation_id.to_string(),
        ringid: ringid.to_string(),
        silicon,
        created_at: time(now),
        status: DelegationStatus::Open,
        request,
        context,
        replies: vec![],
    };
    fx.events.push((
        silicon_uuid.to_string(),
        Event::DelegationCreated { delegation },
    ));
    fx.commit(app, tx, ringid).await?;
    Ok(())
}

pub async fn message_delivered(app: &AppState, message_id: &str) -> ApiResult<()> {
    let mut conn = app.db.conn().await?;
    exec!(
        conn,
        "UPDATE messages SET status = 'delivered', delivered_at = $2 WHERE message_id = $1 AND status != 'delivered'",
        message_id,
        now_ms()
    )?;
    Ok(())
}

// ---- HTTP -------------------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct TranscriptQuery {
    after_seq: Option<i64>,
    limit: Option<i64>,
}

pub async fn get_transcript(
    State(app): State<AppState>,
    auth: Auth,
    Path(ringid): Path<String>,
    ApiQuery(q): ApiQuery<TranscriptQuery>,
) -> ApiResult<Json<TranscriptPage>> {
    let after = q.after_seq.unwrap_or(0).max(0);
    let limit = q.limit.unwrap_or(200).clamp(1, 1000);
    let mut conn = app.db.conn().await?;
    let data = calls::engine::load_for(&mut conn, &ringid, auth.uuid()).await?;
    // An invitee who never joined sees what happened to the call, not what was said.
    let joined_ever = data.participant(auth.uuid()).is_some();
    let items = entries_where(
        &mut conn,
        &ringid,
        auth.uuid(),
        after,
        None,
        limit,
        joined_ever,
    )
    .await?;
    let next_after_seq = items.last().map(|e| e.seq).unwrap_or(after as u64);
    Ok(Json(TranscriptPage {
        items,
        next_after_seq,
    }))
}

#[derive(FromRow)]
struct StoredDelegation {
    delegation_id: String,
    ringid: String,
    silicon_uuid: String,
    created_at: i64,
    status: String,
    request: Option<String>,
    context: String,
}

async fn render_delegations(
    conn: &mut Conn,
    found: Vec<StoredDelegation>,
) -> Result<Vec<Delegation>> {
    let ids: Vec<&str> = found.iter().map(|d| d.delegation_id.as_str()).collect();
    let replies: Vec<(String, String, String, i64)> = rows!(
        conn,
        "SELECT delegation_id, kind, text, at FROM delegation_replies WHERE delegation_id = ANY($1) ORDER BY id",
        &ids
    )?;
    let silicons: Vec<&str> = found.iter().map(|d| d.silicon_uuid.as_str()).collect();
    let silicons = accounts::load_many(conn, &silicons).await?;
    Ok(found
        .into_iter()
        .map(|d| Delegation {
            replies: replies
                .iter()
                .filter(|(id, ..)| *id == d.delegation_id)
                .map(|(_, kind, text, at)| DelegationReply {
                    kind: enum_from(kind).unwrap_or(MessageKind::Thinking),
                    text: text.clone(),
                    at: time(*at),
                })
                .collect(),
            silicon: silicons
                .get(&d.silicon_uuid)
                .cloned()
                .unwrap_or_else(|| accounts::placeholder(&d.silicon_uuid)),
            delegation_id: d.delegation_id,
            ringid: d.ringid,
            created_at: time(d.created_at),
            status: if d.status == "closed" {
                DelegationStatus::Closed
            } else {
                DelegationStatus::Open
            },
            request: d.request,
            context: serde_json::from_str(&d.context).unwrap_or_default(),
        })
        .collect())
}

#[derive(Deserialize)]
pub struct DelegationQuery {
    status: Option<String>,
}

pub async fn list_delegations(
    State(app): State<AppState>,
    auth: Auth,
    Path(ringid): Path<String>,
    ApiQuery(q): ApiQuery<DelegationQuery>,
) -> ApiResult<Json<Items<Delegation>>> {
    let status = match q.status.as_deref() {
        None | Some("") => None,
        Some(s @ ("open" | "closed")) => Some(s.to_string()),
        Some(_) => return Err(ApiError::invalid("status must be open or closed.")),
    };
    let mut conn = app.db.conn().await?;
    let data = calls::load(&mut conn, &ringid)
        .await?
        .ok_or_else(|| ApiError::not_found("Call"))?;
    if !data.can_view(auth.uuid()) {
        return Ok(Json(Items { items: vec![] }));
    }
    let found: Vec<StoredDelegation> = rows!(
        conn,
        "SELECT delegation_id, ringid, silicon_uuid, created_at, status, request, context FROM delegations
         WHERE ringid = $1 AND silicon_uuid = $2 AND ($3::TEXT IS NULL OR status = $3) ORDER BY created_at, delegation_id",
        &ringid,
        auth.uuid(),
        status
    )?;
    let items = render_delegations(&mut conn, found).await?;
    Ok(Json(Items { items }))
}

pub async fn get_delegation(
    State(app): State<AppState>,
    auth: Auth,
    Path(delegation_id): Path<String>,
) -> ApiResult<Json<Delegation>> {
    let mut conn = app.db.conn().await?;
    let found: Vec<StoredDelegation> = rows!(
        conn,
        "SELECT delegation_id, ringid, silicon_uuid, created_at, status, request, context FROM delegations
         WHERE delegation_id = $1 AND silicon_uuid = $2",
        &delegation_id,
        auth.uuid()
    )?;
    render_delegations(&mut conn, found)
        .await?
        .pop()
        .map(Json)
        .ok_or_else(|| ApiError::not_found("Delegation"))
}

pub async fn send_message(
    State(app): State<AppState>,
    auth: Auth,
    Path(ringid): Path<String>,
    ApiJson(body): ApiJson<SendMessage>,
) -> ApiResult<(StatusCode, Json<SentMessage>)> {
    if !auth.is_silicon() {
        return Err(ApiError::forbidden("Only silicons feed a representative."));
    }
    let key = format!("messages:{}", auth.uuid());
    ratelimit::check(&app, &key, 120, Duration::from_secs(60)).await?;
    let text = body.text.trim().to_string();
    if text.is_empty() {
        return Err(ApiError::invalid("text is required."));
    }
    check_len("text", &text, limits::MESSAGE)?;
    let delegation_id = body
        .delegation_id
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty());
    let uuid = auth.uuid();
    let message_id = new_id(ring_proto::prefix::MESSAGE);
    let mut tx = app.db.begin().await?;
    let data = calls::lock(&mut tx, &ringid)
        .await?
        .ok_or_else(|| ApiError::not_found("Call"))?;
    if data.call.state == CallState::Ended {
        return Err(ApiError::call_ended());
    }
    let p = data
        .participant(uuid)
        .filter(|p| p.joined())
        .ok_or_else(ApiError::not_participant)?;
    // A silicon caller's representative is live while the call rings, but nobody can hear
    // it until someone answers.
    if data.call.state == CallState::Ringing {
        return Err(ApiError::conflict("Nobody has answered this call yet.")
            .hint("Send messages once the call is active."));
    }
    if p.rep_status != Some(RepresentativeStatus::Live) {
        return Err(
            ApiError::conflict("Your representative on this call is not live.")
                .details(json!({"representative": p.rep_status.map(|s| enum_str(&s))})),
        );
    }
    if let Some(id) = &delegation_id {
        let mine: bool = value!(
            tx,
            "SELECT EXISTS (SELECT 1 FROM delegations WHERE delegation_id = $1 AND ringid = $2 AND silicon_uuid = $3)",
            id,
            &ringid,
            uuid
        )?;
        if !mine {
            return Err(ApiError::not_found("Delegation"));
        }
    }
    let kind = match body.kind {
        MessageKind::Thinking => EntryKind::Thinking,
        MessageKind::Commentary => EntryKind::Commentary,
    };
    let mut fx = Effects::default();
    let actor = data.account(uuid);
    let entry = append(
        &mut tx,
        &ringid,
        kind,
        Some(&actor),
        Some(&text),
        json!({"delegation_id": delegation_id}),
        Some(uuid),
    )
    .await?;
    let now = now_ms();
    let connected = media::is_connected(&mut tx).await?;
    exec!(
        tx,
        "INSERT INTO messages (message_id, ringid, silicon_uuid, kind, text, delegation_id, seq, status, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        &message_id,
        &ringid,
        uuid,
        body.kind.as_str(),
        &text,
        delegation_id.as_deref(),
        entry.seq as i64,
        if connected { "sent" } else { "queued" },
        now
    )?;
    if let Some(id) = &delegation_id {
        exec!(
            tx,
            "INSERT INTO delegation_replies (delegation_id, message_id, kind, text, at) VALUES ($1, $2, $3, $4, $5)",
            id,
            &message_id,
            body.kind.as_str(),
            &text,
            now
        )?;
    }
    let sent = SentMessage {
        message_id: message_id.clone(),
        seq: entry.seq,
        status: if connected {
            MessageStatus::Delivered
        } else {
            MessageStatus::Queued
        },
    };
    fx.entry(entry, Some(uuid.to_string()));
    fx.media.push(ToMedia::RepresentativeMessage {
        ringid: ringid.clone(),
        silicon_uuid: uuid.to_string(),
        message_id,
        kind: body.kind,
        text,
        delegation_id,
    });
    fx.commit(&app, tx, &ringid).await?;
    Ok((StatusCode::CREATED, Json(sent)))
}
