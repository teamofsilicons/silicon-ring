//! HTTP handlers for `/v1/calls…` and `/v1/people/recent`.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use base64::Engine as _;
use ring_proto::{
    AcceptCall, Call, CallEnvelope, CallState, CallWithMedia, CreateCall, CreatedCall, DeclineCall,
    InviteToCall, InvitedCall, Items, LeaveVoicemail, OfferHandoff, OfferedHandoff, Page,
    RecentPerson, RemoveFromCall, SilenceCall, StandbyCall, Time, Voicemail,
};
use serde::Deserialize;

use super::{engine, handoff, load_many, render};
use crate::accounts;
use crate::app::AppState;
use crate::db::rows;
use crate::error::{ApiError, ApiResult};
use crate::extract::{ApiJson, ApiQuery, Auth, JsonOrEmpty};
use crate::util::time;

pub async fn create(
    State(app): State<AppState>,
    auth: Auth,
    ApiJson(req): ApiJson<CreateCall>,
) -> ApiResult<(StatusCode, Json<CreatedCall>)> {
    Ok((
        StatusCode::CREATED,
        Json(engine::create(&app, &auth, req).await?),
    ))
}

pub async fn accept(
    State(app): State<AppState>,
    auth: Auth,
    Path(ringid): Path<String>,
    JsonOrEmpty(req): JsonOrEmpty<AcceptCall>,
) -> ApiResult<Json<CallWithMedia>> {
    Ok(Json(engine::accept(&app, &auth, &ringid, req).await?))
}

pub async fn decline(
    State(app): State<AppState>,
    auth: Auth,
    Path(ringid): Path<String>,
    JsonOrEmpty(req): JsonOrEmpty<DeclineCall>,
) -> ApiResult<Json<CallEnvelope>> {
    Ok(Json(CallEnvelope {
        call: engine::decline(&app, &auth, &ringid, req).await?,
    }))
}

pub async fn silence(
    State(app): State<AppState>,
    auth: Auth,
    Path(ringid): Path<String>,
    JsonOrEmpty(req): JsonOrEmpty<SilenceCall>,
) -> ApiResult<Json<CallEnvelope>> {
    Ok(Json(CallEnvelope {
        call: engine::silence(&app, &auth, &ringid, req.invitation_id).await?,
    }))
}

pub async fn leave(
    State(app): State<AppState>,
    auth: Auth,
    Path(ringid): Path<String>,
) -> ApiResult<Json<CallEnvelope>> {
    Ok(Json(CallEnvelope {
        call: engine::leave(&app, &auth, &ringid).await?,
    }))
}

pub async fn remove(
    State(app): State<AppState>,
    auth: Auth,
    Path(ringid): Path<String>,
    ApiJson(req): ApiJson<RemoveFromCall>,
) -> ApiResult<Json<CallEnvelope>> {
    Ok(Json(CallEnvelope {
        call: engine::remove(&app, &auth, &ringid, &req.to).await?,
    }))
}

pub async fn join(
    State(app): State<AppState>,
    auth: Auth,
    Path(ringid): Path<String>,
) -> ApiResult<Json<CallWithMedia>> {
    Ok(Json(engine::join(&app, &auth, &ringid).await?))
}

pub async fn invite(
    State(app): State<AppState>,
    auth: Auth,
    Path(ringid): Path<String>,
    ApiJson(req): ApiJson<InviteToCall>,
) -> ApiResult<(StatusCode, Json<InvitedCall>)> {
    Ok((
        StatusCode::CREATED,
        Json(engine::invite(&app, &auth, &ringid, req).await?),
    ))
}

pub async fn media(
    State(app): State<AppState>,
    auth: Auth,
    Path(ringid): Path<String>,
) -> ApiResult<Json<CallWithMedia>> {
    Ok(Json(engine::media(&app, &auth, &ringid).await?))
}

pub async fn standby(
    State(app): State<AppState>,
    auth: Auth,
    Path(ringid): Path<String>,
    JsonOrEmpty(req): JsonOrEmpty<StandbyCall>,
) -> ApiResult<Json<CallWithMedia>> {
    Ok(Json(engine::standby(&app, &auth, &ringid, req).await?))
}

pub async fn offer_handoff(
    State(app): State<AppState>,
    auth: Auth,
    Path(ringid): Path<String>,
    ApiJson(req): ApiJson<OfferHandoff>,
) -> ApiResult<Json<OfferedHandoff>> {
    Ok(Json(
        handoff::offer(&app, &auth, &ringid, req.device_id.trim()).await?,
    ))
}

pub async fn withdraw_handoff(
    State(app): State<AppState>,
    auth: Auth,
    Path(ringid): Path<String>,
) -> ApiResult<Json<CallEnvelope>> {
    Ok(Json(CallEnvelope {
        call: handoff::withdraw(&app, &auth, &ringid).await?,
    }))
}

pub async fn leave_voicemail(
    State(app): State<AppState>,
    auth: Auth,
    Path(ringid): Path<String>,
    ApiJson(req): ApiJson<LeaveVoicemail>,
) -> ApiResult<(StatusCode, Json<Voicemail>)> {
    Ok((
        StatusCode::CREATED,
        Json(engine::leave_text_voicemail(&app, &auth, &ringid, req.text).await?),
    ))
}

pub async fn get(
    State(app): State<AppState>,
    auth: Auth,
    Path(ringid): Path<String>,
) -> ApiResult<Json<Call>> {
    let mut conn = app.db.conn().await?;
    let data = engine::load_for(&mut conn, &ringid, auth.uuid()).await?;
    Ok(Json(render(&data, auth.uuid())))
}

#[derive(Deserialize)]
pub struct ListQuery {
    state: Option<String>,
    direction: Option<String>,
    with: Option<String>,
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

pub fn encode_cursor(at: i64, id: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("{at}|{id}"))
}

pub fn decode_cursor(cursor: Option<&str>) -> ApiResult<Option<(i64, String)>> {
    let Some(cursor) = cursor.filter(|c| !c.is_empty()) else {
        return Ok(None);
    };
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .ok_or_else(|| ApiError::invalid("cursor is invalid."))?;
    let (at, id) = raw
        .split_once('|')
        .ok_or_else(|| ApiError::invalid("cursor is invalid."))?;
    Ok(Some((
        at.parse()
            .map_err(|_| ApiError::invalid("cursor is invalid."))?,
        id.to_string(),
    )))
}

/// Resolves an actor reference to a uuid, preferring the local cache.
pub async fn resolve_uuid(app: &AppState, reference: &str) -> ApiResult<String> {
    let normalized = ring_proto::normalize_actor_ref(reference)
        .ok_or_else(|| ApiError::invalid(format!("{reference:?} is not an account reference.")))?;
    if !(normalized.starts_with("c:") || normalized.starts_with("si:")) {
        return Ok(normalized);
    }
    let mut conn = app.db.conn().await?;
    if let Some(row) = accounts::find_by_id(&mut conn, &normalized).await? {
        return Ok(row.account.uuid);
    }
    drop(conn);
    Ok(accounts::resolve(app, &normalized).await?.uuid)
}

pub async fn list(
    State(app): State<AppState>,
    auth: Auth,
    ApiQuery(q): ApiQuery<ListQuery>,
) -> ApiResult<Json<Page<Call>>> {
    let states: Vec<String> = match q.state.as_deref().filter(|s| !s.is_empty()) {
        None => vec![],
        Some(list) => list
            .split(',')
            .map(|s| {
                CallState::parse(s.trim())
                    .map(|c| c.as_str().to_string())
                    .ok_or_else(|| ApiError::invalid(format!("Unknown call state {s:?}.")))
            })
            .collect::<ApiResult<_>>()?,
    };
    let outgoing = match q.direction.as_deref() {
        None | Some("") | Some("all") => None,
        Some("outgoing") => Some(true),
        Some("incoming") => Some(false),
        Some(_) => {
            return Err(ApiError::invalid(
                "direction must be incoming, outgoing or all.",
            ));
        }
    };
    let with = match q.with.as_deref().filter(|w| !w.is_empty()) {
        Some(w) => Some(resolve_uuid(&app, w).await?),
        None => None,
    };
    let since = parse_time("since", q.since.as_deref())?;
    let until = parse_time("until", q.until.as_deref())?;
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let cursor = decode_cursor(q.cursor.as_deref())?;
    let viewer = auth.uuid();
    let mut conn = app.db.conn().await?;
    // Calls from before the viewer deleted a previous Ring account are not theirs.
    let mine_since = accounts::ring_deleted_at(&mut conn, viewer)
        .await?
        .unwrap_or(0);
    let (before, before_id) = match &cursor {
        Some((at, id)) => (Some(*at), Some(id.as_str())),
        None => (None, None),
    };
    let mut found: Vec<(String, i64)> = rows!(
        conn,
        "SELECT ringid, created_at FROM calls c
         WHERE (c.ringid IN (SELECT ringid FROM participants WHERE account_uuid = $1)
             OR c.ringid IN (SELECT ringid FROM invitations WHERE to_uuid = $1 AND NOT hidden))
           AND c.created_at >= $2
           AND (cardinality($3::TEXT[]) = 0 OR c.state = ANY($3))
           AND ($4::BOOLEAN IS NULL OR (c.created_by = $1) = $4)
           AND ($5::TEXT IS NULL OR c.ringid IN (SELECT ringid FROM participants WHERE account_uuid = $5)
             OR c.ringid IN (SELECT ringid FROM invitations WHERE to_uuid = $5))
           AND ($6::BIGINT IS NULL OR c.created_at >= $6)
           AND ($7::BIGINT IS NULL OR c.created_at < $7)
           AND ($8::BIGINT IS NULL OR (c.created_at, c.ringid) < ($8, $9::TEXT))
         ORDER BY c.created_at DESC, c.ringid DESC LIMIT $10",
        viewer,
        mine_since,
        states,
        outgoing,
        with,
        since,
        until,
        before,
        before_id,
        limit + 1
    )?;
    let next_cursor = if found.len() as i64 > limit {
        found.truncate(limit as usize);
        found.last().map(|(id, at)| encode_cursor(*at, id))
    } else {
        None
    };
    let ringids: Vec<&str> = found.iter().map(|(id, _)| id.as_str()).collect();
    let calls = load_many(&mut conn, &ringids).await?;
    Ok(Json(Page {
        items: calls.iter().map(|data| render(data, viewer)).collect(),
        next_cursor,
    }))
}

#[derive(Deserialize)]
pub struct RecentQuery {
    q: Option<String>,
    limit: Option<i64>,
}

pub async fn recent_people(
    State(app): State<AppState>,
    auth: Auth,
    ApiQuery(q): ApiQuery<RecentQuery>,
) -> ApiResult<Json<Items<RecentPerson>>> {
    let limit = q.limit.unwrap_or(50).clamp(1, 200) as usize;
    let needle =
        q.q.map(|s| s.trim().trim_start_matches('@').to_lowercase())
            .filter(|s| !s.is_empty());
    let viewer = auth.uuid();
    let mut conn = app.db.conn().await?;
    let mine_since = accounts::ring_deleted_at(&mut conn, viewer)
        .await?
        .unwrap_or(0);
    let found: Vec<(String, i64, i64, String)> = rows!(
        conn,
        "WITH mine AS (
           SELECT c.ringid, c.created_at FROM calls c JOIN (
             SELECT ringid FROM participants WHERE account_uuid = $1
             UNION SELECT ringid FROM invitations WHERE to_uuid = $1 AND NOT hidden
           ) m ON m.ringid = c.ringid WHERE c.created_at >= $2
         ), others AS (
           SELECT p.ringid, p.account_uuid AS other FROM participants p JOIN mine m ON m.ringid = p.ringid
           UNION SELECT i.ringid, i.to_uuid FROM invitations i JOIN mine m ON m.ringid = i.ringid
           UNION SELECT i.ringid, i.from_uuid FROM invitations i JOIN mine m ON m.ringid = i.ringid
         )
         SELECT o.other, max(m.created_at) AS last, count(*), (array_agg(m.ringid ORDER BY m.created_at DESC, m.ringid DESC))[1]
         FROM others o JOIN mine m ON m.ringid = o.ringid
         WHERE o.other != $1
         GROUP BY o.other ORDER BY last DESC, o.other LIMIT 1000",
        viewer,
        mine_since
    )?;
    let uuids: Vec<&str> = found.iter().map(|r| r.0.as_str()).collect();
    let accounts = accounts::load_many(&mut conn, &uuids).await?;
    let mut items = Vec::new();
    for (uuid, last, count, ringid) in found {
        let account = accounts
            .get(&uuid)
            .cloned()
            .unwrap_or_else(|| accounts::placeholder(&uuid));
        if let Some(n) = &needle {
            let name = account
                .display_name
                .clone()
                .unwrap_or_default()
                .to_lowercase();
            if !account.id.contains(n.as_str()) && !name.contains(n.as_str()) {
                continue;
            }
        }
        items.push(RecentPerson {
            account,
            last_call_at: time(last),
            last_ringid: ringid,
            calls: count as u64,
        });
        if items.len() >= limit {
            break;
        }
    }
    Ok(Json(Items { items }))
}
