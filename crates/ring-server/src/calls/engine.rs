//! The call state machine. Every change is one transaction that starts by locking the call
//! (`calls::lock`) and ends with its side effects (`Effects::commit`).

use std::time::Duration;

use ring_proto::internal::ToMedia;
use ring_proto::{
    AcceptCall, Account, AccountKind, Call, CallState, CallWithMedia, ContextAction, CreateCall,
    CreatedCall, DeclineCall, EndReason, EntryKind, Event, HandedOff, Invitation, InvitationState,
    InviteToCall, InvitedCall, MediaGrant, Platform, RepresentativeStatus, RingingStoppedReason,
    VoicemailReason, limits,
};
use serde_json::json;

use super::{
    CallData, Effects, InvitationRow, ParticipantRow, accept_late, enum_str, insert_invitation,
    load, lock, render, render_invitation, set_invitation_state,
};
use crate::accounts;
use crate::app::AppState;
use crate::db::{self, Conn, Result, Tx, exec, maybe, rows, value, values};
use crate::error::{ApiError, ApiResult};
use crate::extract::Auth;
use crate::livekit;
use crate::settings;
use crate::timers::{self, Job};
use crate::transcript::{append, flush_batches};
use crate::util::{check_len, clean, new_id, now_ms};
use crate::{media, ratelimit, ting};

pub const RINGING_MS: i64 = ring_proto::RINGING_SECONDS as i64 * 1000;
const MEDIA_GRACE: Duration = Duration::from_secs(30);
const JOIN_DEADLINE: Duration = Duration::from_secs(45);
const HANDOFF_REMOVE_AFTER: Duration = Duration::from_secs(2);
/// A silicon caller has this long to leave text after its call goes to voicemail.
const SILICON_VOICEMAIL_WINDOW: Duration = Duration::from_secs(180);
/// Safety net after a carbon's recording should have stopped on its own.
const CARBON_VOICEMAIL_SLACK: Duration = Duration::from_secs(60);
/// A reservation whose call was never made is left from a request that stopped half-way.
const RESERVED_WITHOUT_CALL_MS: i64 = 2 * 60 * 1000;
/// How often the running calls are compared with who LiveKit says is there.
const CHECK_ROOMS_EVERY: Duration = Duration::from_secs(5 * 60);
/// Room deletions are tried this often. LiveKit closes an empty room by itself.
const DELETE_ROOM_TRIES: i64 = 3;
/// A finished recording normally arrives long before it is asked for again.
const RECORDING_DUE: Duration = Duration::from_secs(10 * 60);
/// How long silicons may talk with each other while no carbon is on the call. Their voices cost money
/// for as long as they are on it, also while they are silent, and nobody is there to notice.
const SILICONS_ALONE: Duration = Duration::from_secs(30 * 60);
/// Such a call ends earlier when nothing has been said or done on it for this long.
const SILICONS_SILENT: Duration = Duration::from_secs(5 * 60);

fn voicemail_reason_to_end(reason: VoicemailReason) -> EndReason {
    match reason {
        VoicemailReason::Busy => EndReason::Busy,
        VoicemailReason::Declined => EndReason::Declined,
        VoicemailReason::Missed => EndReason::Missed,
    }
}

fn new_invitation(ringid: &str, from: &str, to: &str, state: InvitationState) -> InvitationRow {
    let now = now_ms();
    InvitationRow {
        invitation_id: new_id(ring_proto::prefix::INVITATION),
        ringid: ringid.to_string(),
        from_uuid: from.to_string(),
        to_uuid: to.to_string(),
        state,
        reason: None,
        created_at: now,
        expires_at: now + RINGING_MS,
        answered_at: None,
        silenced: false,
        call_uuid: uuid::Uuid::new_v4().to_string(),
        hidden: false,
    }
}

// ---- silicon reservations ---------------------------------------------------------------------

/// Reserves a silicon for `ringid` (one call at a time). Stale reservations are cleared first.
async fn reserve(conn: &mut Conn, uuid: &str, ringid: &str) -> Result<bool> {
    let now = now_ms();
    exec!(
        conn,
        "DELETE FROM silicon_reservations r WHERE r.account_uuid = $1
           AND (EXISTS (SELECT 1 FROM calls c WHERE c.ringid = r.ringid AND c.state = 'ended')
             OR (r.created_at < $2 AND NOT EXISTS (SELECT 1 FROM calls c WHERE c.ringid = r.ringid)))",
        uuid,
        now - RESERVED_WITHOUT_CALL_MS
    )?;
    // When another call is taking the silicon right now, this waits to see whether it does.
    let inserted = exec!(
        conn,
        "INSERT INTO silicon_reservations (account_uuid, ringid, created_at) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
        uuid,
        ringid,
        now
    )?;
    if inserted == 1 {
        return Ok(true);
    }
    let current: Option<String> = maybe!(
        conn,
        "SELECT ringid FROM silicon_reservations WHERE account_uuid = $1",
        uuid
    )?;
    Ok(current.as_deref() == Some(ringid))
}

async fn reserved_elsewhere(conn: &mut Conn, uuid: &str, ringid: &str) -> Result<bool> {
    value!(
        conn,
        "SELECT EXISTS (SELECT 1 FROM silicon_reservations r JOIN calls c ON c.ringid = r.ringid
           WHERE r.account_uuid = $1 AND r.ringid != $2 AND c.state != 'ended')",
        uuid,
        ringid
    )
}

async fn release(conn: &mut Conn, uuid: &str, ringid: &str) -> Result<()> {
    exec!(
        conn,
        "DELETE FROM silicon_reservations WHERE account_uuid = $1 AND ringid = $2",
        uuid,
        ringid
    )?;
    Ok(())
}

// ---- helpers used under the call lock ---------------------------------------------------------

async fn ting_to_silicons(
    tx: &mut Tx,
    data: &CallData,
    except: Option<&str>,
    ty: &str,
    key: &str,
    payload: serde_json::Value,
) -> Result<()> {
    for p in data.joined() {
        if Some(p.account_uuid.as_str()) == except || !data.is_silicon(&p.account_uuid) {
            continue;
        }
        let recipient = data.account(&p.account_uuid);
        ting::enqueue(
            tx,
            &recipient,
            ty,
            &format!("{key}:{}", recipient.uuid),
            payload.clone(),
            ting::PRIORITY_NORMAL,
        )
        .await?;
    }
    Ok(())
}

async fn ting_incoming(tx: &mut Tx, data: &CallData, inv: &InvitationRow) -> Result<()> {
    let recipient = data.account(&inv.to_uuid);
    let participants: Vec<_> = data
        .joined()
        .map(|p| data.account(&p.account_uuid))
        .collect();
    let payload = json!({
        "ringid": inv.ringid,
        "invitation_id": inv.invitation_id,
        "from": data.account(&inv.from_uuid),
        "participants": participants,
        "expires_at": crate::util::time(inv.expires_at),
        "hint": format!("ring call accept {} --start …", inv.ringid),
    });
    ting::enqueue(
        tx,
        &recipient,
        ting::types::CALL_INCOMING,
        &format!("incoming:{}", inv.invitation_id),
        payload,
        ting::PRIORITY_INCOMING,
    )
    .await
}

async fn ting_busy(tx: &mut Tx, data: &CallData, inv: &InvitationRow) -> Result<()> {
    let recipient = data.account(&inv.to_uuid);
    let payload = json!({"ringid": inv.ringid, "invitation_id": inv.invitation_id, "from": data.account(&inv.from_uuid)});
    ting::enqueue(
        tx,
        &recipient,
        ting::types::CALL_WHILE_BUSY,
        &format!("busy:{}", inv.invitation_id),
        payload,
        ting::PRIORITY_INCOMING,
    )
    .await
}

/// A representative that was started and has not stopped.
fn rep_running(p: &ParticipantRow) -> bool {
    matches!(
        p.rep_status,
        Some(RepresentativeStatus::Starting | RepresentativeStatus::Live)
    )
}

/// Stops the running representatives of a call nobody answered (a silicon caller's, started while
/// ringing so it is ready when the callee answers).
async fn stop_unanswered_representatives(
    tx: &mut Tx,
    data: &CallData,
    fx: &mut Effects,
) -> Result<()> {
    if data.call.answered_at.is_some() {
        return Ok(());
    }
    let ringid = data.call.ringid.as_str();
    for p in data
        .joined()
        .filter(|p| data.is_silicon(&p.account_uuid) && rep_running(p))
    {
        exec!(
            tx,
            "UPDATE participants SET rep_status = 'ended' WHERE ringid = $1 AND account_uuid = $2",
            ringid,
            &p.account_uuid
        )?;
        fx.media.push(ToMedia::RepresentativeStop {
            ringid: ringid.to_string(),
            silicon_uuid: p.account_uuid.clone(),
        });
    }
    Ok(())
}

/// Starts the representative of each listed silicon (status `starting`) with fresh tokens.
async fn start_representatives(
    app: &AppState,
    tx: &mut Tx,
    ringid: &str,
    silicons: &[String],
    fx: &mut Effects,
) -> Result<()> {
    if silicons.is_empty() {
        return Ok(());
    }
    exec!(
        tx,
        "UPDATE participants SET rep_status = 'starting' WHERE ringid = $1 AND account_uuid = ANY($2)",
        ringid,
        silicons
    )?;
    let Some(data) = load(tx, ringid).await? else {
        return Ok(());
    };
    let roster = data.roster();
    for uuid in silicons {
        let Some(p) = data.participant(uuid) else {
            continue;
        };
        let silicon = data.account(uuid);
        match app.livekit.representative_token(ringid, &silicon) {
            Ok(token) => fx.media.push(ToMedia::RepresentativeStart {
                ringid: ringid.to_string(),
                silicon,
                voice: p
                    .rep_voice
                    .clone()
                    .unwrap_or_else(|| ring_proto::DEFAULT_SILICON_VOICE.into()),
                context: p.rep_context.clone().unwrap_or_default(),
                start: p.rep_start.clone(),
                roster: roster.clone(),
                token,
            }),
            Err(error) => tracing::error!(%error, "could not mint a representative token"),
        }
    }
    Ok(())
}

async fn start_recorder(
    app: &AppState,
    tx: &mut Tx,
    data: &CallData,
    fx: &mut Effects,
) -> Result<()> {
    let key = crate::recordings::recording_key(app, &data.call.ringid);
    exec!(
        tx,
        "UPDATE calls SET recording_status = 'recording', recording_key = $2 WHERE ringid = $1",
        &data.call.ringid,
        &key
    )?;
    match app.livekit.recorder_token(&data.call.ringid) {
        Ok(token) => fx.media.push(ToMedia::RecorderStart {
            ringid: data.call.ringid.clone(),
            token,
            roster: data.roster(),
            s3_key: key,
        }),
        Err(error) => tracing::error!(%error, "could not mint a recorder token"),
    }
    Ok(())
}

pub fn recording_timer(ringid: &str) -> String {
    format!("recording:{ringid}")
}

/// Has `finish_recording` look after a call's recording in a while.
pub async fn recording_due(conn: &mut Conn, ringid: &str, after: Duration) -> Result<()> {
    let job = Job::Recording {
        ringid: ringid.to_string(),
    };
    timers::schedule(conn, &recording_timer(ringid), after, &job).await
}

/// Ends the call: cancels ringing, closes delegations, flushes silicons' transcript, tells
/// ring-media and LiveKit, and notifies everyone.
pub async fn end_call_tx(
    tx: &mut Tx,
    data: &CallData,
    reason: EndReason,
    fx: &mut Effects,
) -> Result<()> {
    let ringid = data.call.ringid.as_str();
    let now = now_ms();
    for inv in data.ringing() {
        stop_ringing(tx, inv, fx).await?;
    }
    stop_unanswered_representatives(tx, data, fx).await?;
    let was_recording = data.call.recording_status == ring_proto::RecordingStatus::Recording;
    exec!(
        tx,
        "UPDATE calls SET state = 'ended', ended_at = $2, end_reason = $3,
           recording_status = CASE recording_status WHEN 'recording' THEN 'processing' ELSE recording_status END WHERE ringid = $1",
        ringid,
        now,
        enum_str(&reason)
    )?;
    exec!(
        tx,
        "UPDATE participants SET state = 'left', left_at = $2 WHERE ringid = $1 AND state = 'joined'",
        ringid,
        now
    )?;
    exec!(
        tx,
        "UPDATE participants SET rep_status = 'ended' WHERE ringid = $1 AND rep_status IN ('starting', 'live')",
        ringid
    )?;
    exec!(
        tx,
        "DELETE FROM silicon_reservations WHERE ringid = $1",
        ringid
    )?;
    exec!(
        tx,
        "UPDATE delegations SET status = 'closed' WHERE ringid = $1",
        ringid
    )?;
    if let Some(vm) = &data.call.voicemail_id {
        let stopped = exec!(
            tx,
            "UPDATE voicemails SET audio_status = 'processing' WHERE voicemail_id = $1 AND audio_status = 'recording'",
            vm
        )?;
        if stopped == 1 {
            fx.media.push(ToMedia::VoicemailStop {
                voicemail_id: vm.clone(),
            });
        }
    }
    let entry = append(
        tx,
        ringid,
        EntryKind::CallEnded,
        None,
        None,
        json!({"reason": reason}),
        None,
    )
    .await?;
    fx.entry(entry, None);

    // Silicons that were ever on the call get the rest of the transcript, then the end.
    let silicons: Vec<String> = data
        .participants
        .iter()
        .filter(|p| data.is_silicon(&p.account_uuid))
        .map(|p| p.account_uuid.clone())
        .collect();
    if !silicons.is_empty()
        && let Some(after) = load(tx, ringid).await?
    {
        flush_batches(tx, &after, &silicons).await?;
    }
    let duration_ms = data.call.answered_at.map(|a| (now - a).max(0)).unwrap_or(0);
    for uuid in &silicons {
        let recipient = data.account(uuid);
        let payload = json!({"ringid": ringid, "reason": reason, "duration_ms": duration_ms});
        ting::enqueue(
            tx,
            &recipient,
            ting::types::CALL_ENDED,
            &format!("ended:{ringid}:{uuid}"),
            payload,
            ting::PRIORITY_NORMAL,
        )
        .await?;
    }
    if was_recording {
        fx.media.push(ToMedia::RecorderStop {
            ringid: ringid.to_string(),
        });
        recording_due(tx, ringid, RECORDING_DUE).await?;
    }
    fx.media.push(ToMedia::CallClosed {
        ringid: ringid.to_string(),
    });
    fx.delete_room = true;
    fx.call_ended = true;
    super::handoff::call_ended(tx, ringid).await?;
    timers::cancel_prefix(tx, &format!("grace:{ringid}:")).await?;
    timers::cancel(tx, &format!("voicemail:{ringid}")).await?;
    timers::cancel(tx, &silicons_timer(ringid)).await?;
    tracing::info!(ringid, reason = enum_str(&reason), "call ended");
    Ok(())
}

/// Stops an invitation that nobody answered from ringing any longer.
async fn stop_ringing(tx: &mut Tx, inv: &InvitationRow, fx: &mut Effects) -> Result<()> {
    if set_invitation_state(
        tx,
        &inv.invitation_id,
        InvitationState::Cancelled,
        None,
        None,
    )
    .await?
    {
        fx.stop(inv, RingingStoppedReason::Cancelled, None);
        timers::cancel(tx, &expiry_timer(&inv.invitation_id)).await?;
    }
    Ok(())
}

fn expiry_timer(invitation_id: &str) -> String {
    format!("expiry:{invitation_id}")
}

/// Has the voicemail end after `after`, whatever happens.
async fn limit_voicemail(tx: &mut Tx, ringid: &str, after: Duration) -> Result<()> {
    let job = Job::Voicemail {
        ringid: ringid.to_string(),
    };
    timers::schedule(tx, &format!("voicemail:{ringid}"), after, &job).await
}

/// Why the call went to voicemail.
fn voicemail_reason(data: &CallData) -> VoicemailReason {
    data.call
        .voicemail_reason
        .as_deref()
        .and_then(super::enum_from::<VoicemailReason>)
        .unwrap_or(VoicemailReason::Missed)
}

/// Moves a direct call whose invitation failed into voicemail (or ends it when the callee has
/// voicemail off).
async fn enter_voicemail(
    app: &AppState,
    tx: &mut Tx,
    data: &CallData,
    reason: VoicemailReason,
    decline_reason: Option<&str>,
    fx: &mut Effects,
) -> Result<()> {
    let ringid = data.call.ringid.as_str();
    let caller_uuid = data.call.created_by.as_str();
    let Some(callee_invitation) = data.invitations.first() else {
        return end_call_tx(tx, data, voicemail_reason_to_end(reason), fx).await;
    };
    // The callee blocked the caller, or its Ring account is deleted (or being deleted): no
    // voicemail, as if the callee had it off.
    if callee_invitation.hidden || crate::deletion::gone(tx, &callee_invitation.to_uuid).await? {
        return end_call_tx(tx, data, voicemail_reason_to_end(reason), fx).await;
    }
    let callee_uuid = callee_invitation.to_uuid.clone();
    let callee = data.account(&callee_uuid);
    let callee_settings = settings::load(tx, &callee_uuid).await?.settings;
    let caller_joined = data.participant(caller_uuid).is_some_and(|p| p.joined());
    if !callee_settings.voicemail.enabled || !caller_joined {
        return end_call_tx(tx, data, voicemail_reason_to_end(reason), fx).await;
    }
    exec!(
        tx,
        "UPDATE calls SET state = 'voicemail', voicemail_reason = $2, decline_reason = $3 WHERE ringid = $1",
        ringid,
        reason.as_str(),
        decline_reason
    )?;
    stop_unanswered_representatives(tx, data, fx).await?;
    if data.is_silicon(caller_uuid) {
        let caller = data.account(caller_uuid);
        let payload = json!({
            "ringid": ringid,
            "reason": reason,
            "callee": callee,
            "decline_reason": decline_reason,
            "hint": format!("ring voicemail leave {ringid} --text …"),
        });
        ting::enqueue(
            tx,
            &caller,
            ting::types::VOICEMAIL_OFFERED,
            &format!("vm-offer:{ringid}"),
            payload,
            ting::PRIORITY_INCOMING,
        )
        .await?;
        limit_voicemail(tx, ringid, SILICON_VOICEMAIL_WINDOW).await?;
    } else {
        let voicemail_id = new_id(ring_proto::prefix::VOICEMAIL);
        exec!(
            tx,
            "INSERT INTO voicemails (voicemail_id, ringid, from_uuid, to_uuid, reason, decline_reason, created_at, audio_status, transcript_status)
             VALUES ($1, $2, $3, $4, $5, $6, $7, 'recording', 'pending')",
            &voicemail_id,
            ringid,
            caller_uuid,
            &callee_uuid,
            reason.as_str(),
            decline_reason,
            now_ms()
        )?;
        exec!(
            tx,
            "UPDATE calls SET voicemail_id = $2 WHERE ringid = $1",
            ringid,
            &voicemail_id
        )?;
        let participant = data.participant(caller_uuid);
        let caller_identity = participant
            .and_then(|p| p.media_identity.clone())
            .or_else(|| {
                participant
                    .and_then(|p| p.device_id.as_deref())
                    .map(|d| livekit::carbon_identity(caller_uuid, d))
            })
            .unwrap_or_default();
        match app.livekit.voicemail_token(ringid) {
            Ok(token) => fx.media.push(ToMedia::VoicemailStart {
                ringid: ringid.to_string(),
                voicemail_id: voicemail_id.clone(),
                caller_identity,
                greeting_text: settings::greeting_text(&callee_settings, &callee, reason),
                voice: callee_settings.voice.clone(),
                max_seconds: ring_proto::VOICEMAIL_MAX_SECONDS,
                token,
                s3_key: crate::recordings::voicemail_key(app, &voicemail_id),
            }),
            Err(error) => tracing::error!(%error, "could not mint a voicemail token"),
        }
        let limit = Duration::from_secs(ring_proto::VOICEMAIL_MAX_SECONDS) + CARBON_VOICEMAIL_SLACK;
        limit_voicemail(tx, ringid, limit).await?;
    }
    fx.call_updated = true;
    tracing::info!(ringid, reason = reason.as_str(), "call went to voicemail");
    Ok(())
}

/// After an invitation stops ringing (declined, missed, busy) or someone leaves: decide whether
/// the call goes on, goes to voicemail, or ends.
async fn settle(
    app: &AppState,
    tx: &mut Tx,
    ringid: &str,
    reason: VoicemailReason,
    decline_reason: Option<&str>,
    fx: &mut Effects,
) -> Result<()> {
    let Some(data) = load(tx, ringid).await? else {
        return Ok(());
    };
    match data.call.state {
        CallState::Ringing => {
            if data.ringing().next().is_some() {
                return Ok(());
            }
            if data.is_direct() {
                enter_voicemail(app, tx, &data, reason, decline_reason, fx).await
            } else {
                end_call_tx(tx, &data, voicemail_reason_to_end(reason), fx).await
            }
        }
        CallState::Active => continuation(tx, &data, fx).await,
        _ => Ok(()),
    }
}

/// An active call goes on while 2+ people remain, or 1 remains with someone still ringing.
async fn continuation(tx: &mut Tx, data: &CallData, fx: &mut Effects) -> Result<()> {
    let joined = data.joined().count();
    let ringing = data.ringing().count();
    if joined >= 2 || (joined == 1 && ringing > 0) {
        return watch_silicons(tx, data).await;
    }
    end_call_tx(tx, data, EndReason::Completed, fx).await
}

// ---- silicons among themselves -------------------------------------------------------------------

fn silicons_timer(ringid: &str) -> String {
    format!("silicons:{ringid}")
}

/// Whether an active call has no carbon on it.
fn silicons_only(data: &CallData) -> bool {
    data.call.state == CallState::Active && data.joined().all(|p| data.is_silicon(&p.account_uuid))
}

/// Has `limit_silicons` look at the call when no carbon is on it. It says itself when to look again, so
/// asking for it once too often moves nothing.
async fn watch_silicons(conn: &mut Conn, data: &CallData) -> Result<()> {
    if !silicons_only(data) {
        return Ok(());
    }
    let ringid = data.call.ringid.clone();
    let name = silicons_timer(&ringid);
    timers::schedule_once(conn, &name, Duration::ZERO, &Job::Silicons { ringid }).await
}

/// Ends a call on which silicons have been alone for `SILICONS_ALONE`, or silent for
/// `SILICONS_SILENT`. Otherwise says when to look again; once a carbon is on the call, nobody looks
/// until the last one leaves.
pub async fn limit_silicons(app: &AppState, ringid: &str) -> ApiResult<Option<Duration>> {
    let mut tx = app.db.begin().await?;
    let Some(data) = lock(&mut tx, ringid).await? else {
        return Ok(None);
    };
    if !silicons_only(&data) {
        return Ok(None);
    }
    let last_entry: Option<i64> = value!(
        tx,
        "SELECT max(at) FROM transcript_entries WHERE ringid = $1",
        ringid
    )?;
    let carbons = data
        .participants
        .iter()
        .filter(|p| !data.is_silicon(&p.account_uuid));
    let alone_since = carbons
        .filter_map(|p| p.left_at)
        .chain(data.call.answered_at)
        .max()
        .unwrap_or(data.call.created_at);
    let now = now_ms();
    let alone = alone_since + SILICONS_ALONE.as_millis() as i64 - now;
    let silent =
        last_entry.unwrap_or(0).max(alone_since) + SILICONS_SILENT.as_millis() as i64 - now;
    let left = alone.min(silent);
    if left > 0 {
        return Ok(Some(Duration::from_millis(left as u64)));
    }
    let note = if alone <= 0 {
        "Silicons can talk with each other for 30 minutes."
    } else {
        "Nobody said anything for 5 minutes."
    };
    let mut fx = Effects::default();
    let entry = append(
        &mut tx,
        ringid,
        EntryKind::Note,
        None,
        Some(note),
        json!({}),
        None,
    )
    .await?;
    fx.entry(entry, None);
    end_call_tx(&mut tx, &data, EndReason::Completed, &mut fx).await?;
    fx.commit(app, tx, ringid).await?;
    Ok(None)
}

// ---- create -----------------------------------------------------------------------------------

pub async fn create(app: &AppState, auth: &Auth, req: CreateCall) -> ApiResult<CreatedCall> {
    let caller = auth.account.clone();
    let silicon = auth.is_silicon();
    let key = format!("calls:{}", caller.uuid);
    ratelimit::check(app, &key, 30, Duration::from_secs(60)).await?;
    if !silicon
        && (req.start.is_some()
            || req.context.is_some()
            || req.context_mode.is_some()
            || req.approval_id.is_some())
    {
        return Err(ApiError::invalid(
            "start, context, context_mode and approval_id are for silicons.",
        ));
    }
    if !silicon && auth.session.platform == Some(Platform::Cli) {
        return Err(ApiError::forbidden("Carbons call from the Ring apps."));
    }
    if silicon && req.video {
        return Err(ApiError::invalid("Silicons call with voice only."));
    }
    let start = clean(req.start);
    if let Some(start) = &start {
        check_len("start", start, limits::START)?;
    }
    let callee = accounts::resolve(app, &req.to).await?;
    if callee.uuid == caller.uuid {
        return Err(ApiError::invalid("You can't call yourself."));
    }
    let rep = if silicon {
        let context = settings::resolve_context(
            app,
            &caller.uuid,
            ContextAction::Init,
            &callee.id,
            req.context,
            req.context_mode,
            req.approval_id,
        )
        .await?;
        let mut conn = app.db.conn().await?;
        let voice = settings::load(&mut conn, &caller.uuid)
            .await?
            .settings
            .voice;
        Some((context.text, voice))
    } else {
        None
    };
    let ringid = new_id(ring_proto::prefix::CALL);
    let mut conn = app.db.conn().await?;
    if silicon && !reserve(&mut conn, &caller.uuid, &ringid).await? {
        return Err(ApiError::already_in_call());
    }
    let seen = silicons_see(&mut conn, auth).await?;
    drop(conn);
    let new = NewCall {
        ringid: ringid.clone(),
        callee,
        video: req.video,
        start,
        rep,
        silicons_see: seen,
    };
    let created = make(app, auth, new).await;
    if created.is_err() {
        // Nothing of it was stored but the reservation.
        let app2 = app.clone();
        app.tasks.spawn(async move {
            if silicon {
                let released = async {
                    let mut conn = app2.db.conn().await?;
                    release(&mut conn, &caller.uuid, &ringid).await
                };
                if let Err(error) = released.await {
                    tracing::warn!(%error, "could not release a silicon; it is free in two minutes");
                }
            }
            let _ = app2.livekit.delete_room(&ringid).await;
        });
    }
    created
}

/// A call that is about to be made, with everything checked that needs no transaction.
struct NewCall {
    ringid: String,
    callee: Account,
    video: bool,
    start: Option<String>,
    /// A silicon caller's context and voice.
    rep: Option<(String, String)>,
    silicons_see: bool,
}

async fn make(app: &AppState, auth: &Auth, new: NewCall) -> ApiResult<CreatedCall> {
    let NewCall {
        ringid,
        callee,
        video,
        start,
        rep,
        silicons_see,
    } = new;
    let caller = &auth.account;
    let silicon = auth.is_silicon();
    if let Err(error) = app.livekit.create_room(&ringid).await {
        tracing::error!(%error, "could not create the LiveKit room");
        return Err(ApiError::no_calls());
    }
    let media: Option<MediaGrant> = if silicon {
        None
    } else {
        // The call only rings: nobody records the caller's first words yet.
        let grant =
            app.livekit
                .device_grant(&ringid, caller, auth.device_id(), false, silicons_see);
        Some(grant.map_err(no_grant)?)
    };
    let device_id = (!silicon).then(|| auth.device_id());
    let mut tx = app.db.begin().await?;
    db::share_accounts(&mut tx, &[&caller.uuid, &callee.uuid]).await?;
    // Checked under that lock, so a deletion that has begun always sees this call.
    if crate::deletion::pending(&mut tx, &caller.uuid).await? {
        return Err(ApiError::session_expired());
    }
    // A call from someone the callee blocked rings silently until it times out unanswered.
    let hidden = crate::blocks::is_blocked(&mut tx, &callee.uuid, &caller.uuid).await?;
    // A callee whose Ring account is deleted (or being deleted) is like one not on Ring:
    // nothing rings, and the call times out unanswered without voicemail.
    let gone = crate::deletion::gone(&mut tx, &callee.uuid).await?;
    let busy = !hidden
        && !gone
        && callee.kind == AccountKind::Silicon
        && reserved_elsewhere(&mut tx, &callee.uuid, &ringid).await?;
    let now = now_ms();
    exec!(
        tx,
        "INSERT INTO calls (ringid, state, created_by, created_at, video) VALUES ($1, 'ringing', $2, $3, $4)",
        &ringid,
        &caller.uuid,
        now,
        video
    )?;
    exec!(
        tx,
        "INSERT INTO participants (ringid, account_uuid, state, joined_at, device_id, media_identity, rep_voice, rep_context, rep_start)
         VALUES ($1, $2, 'joined', $3, $4, $5, $6, $7, $8)",
        &ringid,
        &caller.uuid,
        now,
        device_id,
        media.as_ref().map(|m| m.identity.as_str()),
        rep.as_ref().map(|r| r.1.as_str()),
        rep.as_ref().map(|r| r.0.as_str()),
        start
    )?;
    let state = if busy {
        InvitationState::Busy
    } else {
        InvitationState::Ringing
    };
    let mut inv = new_invitation(&ringid, &caller.uuid, &callee.uuid, state);
    inv.hidden = hidden;
    insert_invitation(&mut tx, &inv).await?;
    let mut fx = Effects::default();
    let entry = append(
        &mut tx,
        &ringid,
        EntryKind::CallStarted,
        Some(caller),
        None,
        json!({}),
        None,
    )
    .await?;
    fx.entry(entry, None);
    fx.call_updated = true;
    let data = load(&mut tx, &ringid)
        .await?
        .ok_or_else(ApiError::internal)?;
    if busy {
        let entry = append(
            &mut tx,
            &ringid,
            EntryKind::Busy,
            Some(&callee),
            None,
            json!({}),
            None,
        )
        .await?;
        fx.entry(entry, None);
        ting_busy(&mut tx, &data, &inv).await?;
        settle(app, &mut tx, &ringid, VoicemailReason::Busy, None, &mut fx).await?;
    } else {
        if !hidden && !gone {
            if callee.kind == AccountKind::Silicon {
                ting_incoming(&mut tx, &data, &inv).await?;
            }
            fx.incoming.push(inv.invitation_id.clone());
            if !silicon {
                // A carbon caller who reaches voicemail hears the callee's greeting: have it ready.
                let stored = settings::load(&mut tx, &callee.uuid).await?;
                settings::prepare_greetings(&mut tx, Some(&ringid), &stored.settings, &callee)
                    .await?;
            }
        }
        fx.schedule_expiry.push(inv.clone());
        // A silicon caller's representative connects while the call rings, so it is ready
        // to speak the moment the callee answers (ring-media holds the start text until then).
        if silicon {
            let caller = std::slice::from_ref(&caller.uuid);
            start_representatives(app, &mut tx, &ringid, caller, &mut fx).await?;
        }
    }
    if let Some(grant) = &media {
        expect_media(&mut tx, &ringid, &caller.uuid, &grant.identity).await?;
    }
    let data = fx.commit(app, tx, &ringid).await?;
    tracing::info!(ringid = %ringid, caller_kind = caller.kind.as_str(), callee_kind = callee.kind.as_str(), "call created");
    Ok(CreatedCall {
        call: render(&data, &caller.uuid),
        invitation: rendered_invitation(&data, &inv.invitation_id)?,
        media,
    })
}

fn no_grant(error: String) -> ApiError {
    tracing::error!(%error, "could not mint a media grant");
    ApiError::internal()
}

fn rendered_invitation(data: &CallData, invitation_id: &str) -> ApiResult<Invitation> {
    data.invitations
        .iter()
        .find(|i| i.invitation_id == invitation_id)
        .map(|i| render_invitation(data, i))
        .ok_or_else(ApiError::internal)
}

pub async fn schedule_expiry(conn: &mut Conn, inv: &InvitationRow) -> Result<()> {
    let delay = Duration::from_millis((inv.expires_at - now_ms()).max(0) as u64);
    let job = Job::Expiry {
        ringid: inv.ringid.clone(),
        invitation_id: inv.invitation_id.clone(),
    };
    timers::schedule(conn, &expiry_timer(&inv.invitation_id), delay, &job).await
}

// ---- answering ---------------------------------------------------------------------------------

fn invitation_for<'a>(
    data: &'a CallData,
    uuid: &str,
    invitation_id: Option<&str>,
) -> ApiResult<&'a InvitationRow> {
    let mine = data.visible_invitations().filter(|i| i.to_uuid == uuid);
    let inv = match invitation_id {
        Some(id) => mine.clone().find(|i| i.invitation_id == id),
        None => mine
            .clone()
            .find(|i| i.state == InvitationState::Ringing)
            .or_else(|| mine.clone().next_back()),
    };
    let inv = inv.ok_or_else(|| ApiError::not_found("Invitation"))?;
    if inv.state != InvitationState::Ringing {
        return Err(no_longer_ringing().details(json!({"state": inv.state})));
    }
    if inv.expires_at <= now_ms() {
        return Err(ApiError::new(
            axum::http::StatusCode::GONE,
            ring_proto::codes::INVITATION_EXPIRED,
            "The invitation expired.",
        )
        .hint("Start a new call."));
    }
    Ok(inv)
}

/// The call, for somebody who may see it.
pub async fn load_for(conn: &mut Conn, ringid: &str, uuid: &str) -> ApiResult<CallData> {
    may_view(load(conn, ringid).await?, uuid)
}

/// `load_for`, with the call locked until the transaction ends.
pub async fn lock_for(tx: &mut Tx, ringid: &str, uuid: &str) -> ApiResult<CallData> {
    may_view(lock(tx, ringid).await?, uuid)
}

fn may_view(data: Option<CallData>, uuid: &str) -> ApiResult<CallData> {
    let data = data.ok_or_else(|| ApiError::not_found("Call"))?;
    if !data.can_view(uuid) {
        return Err(ApiError::not_participant());
    }
    Ok(data)
}

fn no_longer_ringing() -> ApiError {
    ApiError::new(
        axum::http::StatusCode::CONFLICT,
        ring_proto::codes::INVITATION_NOT_RINGING,
        "This invitation is no longer ringing.",
    )
}

pub async fn accept(
    app: &AppState,
    auth: &Auth,
    ringid: &str,
    req: AcceptCall,
) -> ApiResult<CallWithMedia> {
    let account = auth.account.clone();
    let silicon = auth.is_silicon();
    if !silicon
        && (req.start.is_some()
            || req.context.is_some()
            || req.context_mode.is_some()
            || req.approval_id.is_some())
    {
        return Err(ApiError::invalid(
            "start, context, context_mode and approval_id are for silicons.",
        ));
    }
    if !silicon && auth.session.platform == Some(Platform::Cli) {
        return Err(ApiError::forbidden("Carbons answer from the Ring apps."));
    }
    let start = clean(req.start);
    if let Some(start) = &start {
        check_len("start", start, limits::START)?;
    }
    // Validate the invitation before asking the silicon to approve anything.
    let silicons_see = {
        let mut conn = app.db.conn().await?;
        let data = load_for(&mut conn, ringid, &account.uuid).await?;
        if data.call.state == CallState::Ended {
            return Err(ApiError::call_ended());
        }
        invitation_for(&data, &account.uuid, req.invitation_id.as_deref())?;
        silicons_see(&mut conn, auth).await?
    };
    let rep = if silicon {
        let context = settings::resolve_context(
            app,
            &account.uuid,
            ContextAction::Accept,
            ringid,
            req.context,
            req.context_mode,
            req.approval_id,
        )
        .await?;
        let mut conn = app.db.conn().await?;
        let voice = settings::load(&mut conn, &account.uuid)
            .await?
            .settings
            .voice;
        Some((context.text, voice))
    } else {
        None
    };

    let mut tx = app.db.begin().await?;
    db::share_accounts(&mut tx, &[&account.uuid]).await?;
    // Of two devices that answer at once, the second waits here and then finds the invitation
    // answered.
    let data = lock_for(&mut tx, ringid, &account.uuid).await?;
    if data.call.state == CallState::Ended {
        return Err(ApiError::call_ended());
    }
    let inv = invitation_for(&data, &account.uuid, req.invitation_id.as_deref())?.clone();
    if crate::deletion::pending(&mut tx, &account.uuid).await? {
        return Err(ApiError::session_expired());
    }
    if silicon && !reserve(&mut tx, &account.uuid, ringid).await? {
        return Err(ApiError::already_in_call());
    }
    let coming = Coming {
        answers: Some(inv),
        rep,
        start,
        silicons_see,
    };
    come_in(app, auth, tx, &data, coming).await
}

/// How somebody comes onto a call.
#[derive(Default)]
struct Coming {
    /// The ringing invitation they answer. Without one they join late.
    answers: Option<InvitationRow>,
    /// A silicon's context and voice.
    rep: Option<(String, String)>,
    start: Option<String>,
    silicons_see: bool,
}

/// Puts an account on a call that `tx` holds the lock of, and commits it.
async fn come_in(
    app: &AppState,
    auth: &Auth,
    mut tx: Tx,
    data: &CallData,
    coming: Coming,
) -> ApiResult<CallWithMedia> {
    let Coming {
        answers,
        rep,
        start,
        silicons_see,
    } = coming;
    let account = auth.account.clone();
    let silicon = auth.is_silicon();
    let ringid = data.call.ringid.as_str();
    let device_id = auth.device_id();
    let mut fx = Effects::default();
    for inv in data.ringing().filter(|i| i.to_uuid == account.uuid) {
        if answers
            .as_ref()
            .is_some_and(|a| a.invitation_id == inv.invitation_id)
        {
            let accepted = InvitationState::Accepted;
            let id = &inv.invitation_id;
            if !set_invitation_state(&mut tx, id, accepted, None, Some(device_id)).await? {
                return Err(no_longer_ringing());
            }
        } else {
            // From someone they blocked: it has nobody to ring for any more.
            stop_ringing(&mut tx, inv, &mut fx).await?;
        }
    }
    if answers.is_none()
        && let Some(inv) = data.newest_invitation(&account.uuid)
    {
        accept_late(&mut tx, &inv.invitation_id, device_id).await?;
    }
    let invited_by = answers
        .as_ref()
        .or_else(|| data.newest_invitation(&account.uuid))
        .map(|i| i.from_uuid.as_str());
    let media = if silicon {
        None
    } else {
        let grant = app
            .livekit
            .device_grant(ringid, &account, device_id, true, silicons_see);
        Some(grant.map_err(no_grant)?)
    };
    let now = now_ms();
    exec!(
        tx,
        "INSERT INTO participants (ringid, account_uuid, state, joined_at, invited_by, device_id, media_identity, rep_voice, rep_context, rep_start)
         VALUES ($1, $2, 'joined', $3, $4, $5, $6, $7, $8, $9)
         ON CONFLICT (ringid, account_uuid) DO UPDATE SET state = 'joined', removed = FALSE, joined_at = excluded.joined_at, left_at = NULL,
           invited_by = excluded.invited_by, device_id = excluded.device_id, media_identity = excluded.media_identity,
           rep_voice = excluded.rep_voice, rep_context = excluded.rep_context, rep_start = excluded.rep_start, rep_status = NULL",
        ringid,
        &account.uuid,
        now,
        invited_by,
        (!silicon).then_some(device_id),
        media.as_ref().map(|m| m.identity.as_str()),
        rep.as_ref().map(|r| r.1.as_str()),
        rep.as_ref().map(|r| r.0.as_str()),
        start
    )?;
    let first_answer = data.call.state == CallState::Ringing;
    if first_answer {
        exec!(
            tx,
            "UPDATE calls SET state = 'active', answered_at = $2 WHERE ringid = $1",
            ringid,
            now
        )?;
    }
    let (kind, details) = if first_answer {
        let rang_at = answers
            .as_ref()
            .map_or(data.call.created_at, |i| i.created_at);
        (EntryKind::Answered, json!({"after_ms": now - rang_at}))
    } else {
        (EntryKind::Joined, json!({}))
    };
    let entry = append(&mut tx, ringid, kind, Some(&account), None, details, None).await?;
    fx.entry(entry, None);
    let after = load(&mut tx, ringid)
        .await?
        .ok_or_else(ApiError::internal)?;
    // A silicon caller's representative is usually running already (started while ringing).
    let prewarmed = after
        .joined()
        .any(|p| after.is_silicon(&p.account_uuid) && rep_running(p));
    let to_start: Vec<String> = if first_answer {
        after
            .joined()
            .filter(|p| after.is_silicon(&p.account_uuid) && !rep_running(p))
            .map(|p| p.account_uuid.clone())
            .collect()
    } else if silicon {
        vec![account.uuid.clone()]
    } else {
        vec![]
    };
    if first_answer {
        start_recorder(app, &mut tx, &after, &mut fx).await?;
    }
    if !first_answer || prewarmed {
        fx.media.push(ToMedia::RosterChanged {
            ringid: ringid.to_string(),
            roster: after.roster(),
            joined: Some(account.clone()),
            left: None,
        });
    }
    start_representatives(app, &mut tx, ringid, &to_start, &mut fx).await?;
    let key = match &answers {
        Some(inv) => format!("accepted:{}", inv.invitation_id),
        None => format!("joined:{ringid}:{}:{now}", account.uuid),
    };
    ting_to_silicons(
        &mut tx,
        &after,
        Some(&account.uuid),
        ting::types::CALL_ACCEPTED,
        &key,
        json!({"ringid": ringid, "by": account}),
    )
    .await?;
    if let Some(inv) = &answers {
        fx.stop(
            inv,
            RingingStoppedReason::AcceptedElsewhere,
            Some(device_id),
        );
        timers::cancel(&mut tx, &expiry_timer(&inv.invitation_id)).await?;
    }
    fx.call_updated = true;
    watch_silicons(&mut tx, &after).await?;
    if let Some(grant) = &media {
        expect_media(&mut tx, ringid, &account.uuid, &grant.identity).await?;
    }
    let data = fx.commit(app, tx, ringid).await?;
    if !silicon && let Some(grant) = &media {
        if let Err(error) = app
            .livekit
            .unlock_participant(ringid, &grant.identity, true)
            .await
        {
            tracing::warn!(ringid, %error, "could not unlock standby participant; client will connect with grant");
        }
        let app2 = app.clone();
        let room = ringid.to_string();
        let uuid = account.uuid.clone();
        let keep = device_id.to_string();
        app.tasks.spawn(async move {
            app2.livekit
                .remove_standby_participants(&room, &uuid, Some(&keep))
                .await;
        });
    }
    tracing::info!(
        ringid,
        kind = account.kind.as_str(),
        late = answers.is_none(),
        "came onto the call"
    );
    Ok(CallWithMedia {
        call: render(&data, &account.uuid),
        media,
        handoff: None,
    })
}

/// A carbon comes onto a call that is going on, without being rung (again): they missed or declined
/// their ring, or were on the call and left. While it still rings for them, this answers it.
pub async fn join(app: &AppState, auth: &Auth, ringid: &str) -> ApiResult<CallWithMedia> {
    if auth.is_silicon() {
        return Err(
            ApiError::forbidden("Silicons join a call by accepting an invitation.")
                .hint("Ask someone on the call to invite you."),
        );
    }
    if auth.session.platform == Some(Platform::Cli) {
        return Err(ApiError::forbidden("Carbons join from the Ring apps."));
    }
    let uuid = auth.uuid();
    let silicons_see = {
        let mut conn = app.db.conn().await?;
        silicons_see(&mut conn, auth).await?
    };
    let mut tx = app.db.begin().await?;
    db::share_accounts(&mut tx, &[uuid]).await?;
    let data = lock_for(&mut tx, ringid, uuid).await?;
    match data.call.state {
        CallState::Ended => return Err(ApiError::call_ended()),
        CallState::Voicemail => return Err(ApiError::conflict("This call is in voicemail.")),
        CallState::Ringing | CallState::Active => {}
    }
    if data.participant(uuid).is_some_and(|p| p.joined()) {
        return Err(ApiError::conflict("You are already on this call.")
            .hint("POST /v1/calls/{ringid}/media brings it to this device."));
    }
    // Also one that ran out a moment ago and is not marked as missed yet.
    let answers = data
        .newest_invitation(uuid)
        .filter(|i| i.state == InvitationState::Ringing)
        .cloned();
    if answers.is_none() && !data.may_come_in(uuid) {
        return Err(ApiError::forbidden(
            "Someone on this call has to invite you again first.",
        ));
    }
    if crate::deletion::pending(&mut tx, uuid).await? {
        return Err(ApiError::session_expired());
    }
    let coming = Coming {
        answers,
        silicons_see,
        ..Default::default()
    };
    come_in(app, auth, tx, &data, coming).await
}

/// Issues a hidden, locked LiveKit token to a ringing carbon device so its connection is warm
/// before the person presses Answer. Nothing can be heard or spoken until `accept` unlocks it.
pub async fn standby(
    app: &AppState,
    auth: &Auth,
    ringid: &str,
    req: ring_proto::StandbyCall,
) -> ApiResult<CallWithMedia> {
    if auth.is_silicon() {
        return Err(ApiError::forbidden(
            "Silicons are represented on the server and need no media.",
        ));
    }
    if auth.session.platform == Some(Platform::Cli) {
        return Err(ApiError::forbidden("Carbons answer from the Ring apps."));
    }
    let account = auth.account.clone();
    let mut conn = app.db.conn().await?;
    let data = load_for(&mut conn, ringid, &account.uuid).await?;
    if data.call.state == CallState::Ended {
        return Err(ApiError::call_ended());
    }
    if data.call.state == CallState::Voicemail {
        return Err(no_longer_ringing());
    }
    if data.participant(&account.uuid).is_some_and(|p| p.joined()) {
        return Err(ApiError::conflict("You are already on this call."));
    }
    invitation_for(&data, &account.uuid, req.invitation_id.as_deref())?;
    if crate::deletion::pending(&mut conn, &account.uuid).await? {
        return Err(ApiError::session_expired());
    }
    let silicons_see = silicons_see(&mut conn, auth).await?;
    drop(conn);
    let grant = app
        .livekit
        .standby_grant(ringid, &account, auth.device_id(), silicons_see)
        .map_err(no_grant)?;
    Ok(CallWithMedia {
        call: render(&data, &account.uuid),
        media: Some(grant),
        handoff: None,
    })
}

pub async fn decline(
    app: &AppState,
    auth: &Auth,
    ringid: &str,
    req: DeclineCall,
) -> ApiResult<Call> {
    let account = auth.account.clone();
    let reason = clean(req.reason);
    if let Some(reason) = &reason {
        check_len("reason", reason, limits::DECLINE_REASON)?;
    }
    if auth.is_silicon() && reason.is_none() && !req.give_no_reason {
        return Err(ApiError::invalid(
            "Silicons must give a reason or decline with give_no_reason.",
        )
        .hint("Pass --reason TEXT or --give-no-reason."));
    }
    let mut tx = app.db.begin().await?;
    let data = lock_for(&mut tx, ringid, &account.uuid).await?;
    if data.call.state == CallState::Ended {
        return Err(ApiError::call_ended());
    }
    let inv = invitation_for(&data, &account.uuid, req.invitation_id.as_deref())?.clone();
    let device_id = auth.device_id();
    let declined = InvitationState::Declined;
    if !set_invitation_state(
        &mut tx,
        &inv.invitation_id,
        declined,
        reason.as_deref(),
        Some(device_id),
    )
    .await?
    {
        return Err(no_longer_ringing());
    }
    let mut fx = Effects::default();
    let entry = append(
        &mut tx,
        ringid,
        EntryKind::Declined,
        Some(&account),
        None,
        json!({"reason": reason}),
        None,
    )
    .await?;
    fx.entry(entry, None);
    ting_to_silicons(
        &mut tx,
        &data,
        Some(&account.uuid),
        ting::types::CALL_DECLINED,
        &format!("declined:{}", inv.invitation_id),
        json!({"ringid": ringid, "by": account, "reason": reason}),
    )
    .await?;
    fx.stop(&inv, RingingStoppedReason::Declined, Some(device_id));
    fx.call_updated = true;
    timers::cancel(&mut tx, &expiry_timer(&inv.invitation_id)).await?;
    settle(
        app,
        &mut tx,
        ringid,
        VoicemailReason::Declined,
        reason.as_deref(),
        &mut fx,
    )
    .await?;
    let data = fx.commit(app, tx, ringid).await?;
    if data.call.state != CallState::Ended
        && !data.participant(&account.uuid).is_some_and(|p| p.joined())
    {
        let app2 = app.clone();
        let room = ringid.to_string();
        let uuid = account.uuid.clone();
        app.tasks.spawn(async move {
            app2.livekit
                .remove_standby_participants(&room, &uuid, None)
                .await;
        });
    }
    Ok(render(&data, &account.uuid))
}

pub async fn silence(
    app: &AppState,
    auth: &Auth,
    ringid: &str,
    invitation_id: Option<String>,
) -> ApiResult<Call> {
    let mut tx = app.db.begin().await?;
    let data = lock_for(&mut tx, ringid, auth.uuid()).await?;
    if data.call.state == CallState::Ended {
        return Err(ApiError::call_ended());
    }
    let inv = invitation_for(&data, auth.uuid(), invitation_id.as_deref())?.clone();
    if inv.silenced {
        return Ok(render(&data, auth.uuid()));
    }
    exec!(
        tx,
        "UPDATE invitations SET silenced = TRUE WHERE invitation_id = $1",
        &inv.invitation_id
    )?;
    let mut fx = Effects::default();
    fx.stop(&inv, RingingStoppedReason::Silenced, Some(auth.device_id()));
    fx.call_updated = true;
    let data = fx.commit(app, tx, ringid).await?;
    Ok(render(&data, auth.uuid()))
}

// ---- leaving -----------------------------------------------------------------------------------

/// Removes `uuid` from the call (hang up, cancel, or finish a voicemail). Runs in a transaction.
async fn leave_tx(tx: &mut Tx, data: &CallData, uuid: &str, fx: &mut Effects) -> ApiResult<()> {
    off_the_call(tx, data, uuid, None, fx).await
}

/// `leave_tx`, and with `removed_by`: that carbon takes `uuid` off the call.
async fn off_the_call(
    tx: &mut Tx,
    data: &CallData,
    uuid: &str,
    removed_by: Option<&Account>,
    fx: &mut Effects,
) -> ApiResult<()> {
    let ringid = data.call.ringid.as_str();
    let participant = data
        .participant(uuid)
        .filter(|p| p.joined())
        .ok_or_else(ApiError::not_participant)?;
    let is_creator = data.call.created_by == uuid;
    match data.call.state {
        CallState::Ringing if is_creator => {
            end_call_tx(tx, data, EndReason::Cancelled, fx).await?;
        }
        CallState::Voicemail if is_creator => {
            let reason = voicemail_reason_to_end(voicemail_reason(data));
            end_call_tx(tx, data, reason, fx).await?;
        }
        _ => {
            let now = now_ms();
            exec!(
                tx,
                "UPDATE participants SET state = 'left', left_at = $3, removed = $4,
                   rep_status = CASE WHEN rep_status IN ('starting', 'live') THEN 'ended' ELSE rep_status END
                 WHERE ringid = $1 AND account_uuid = $2",
                ringid,
                uuid,
                now,
                removed_by.is_some()
            )?;
            let account = data.account(uuid);
            let mut details = json!({});
            let mut payload = json!({"ringid": ringid, "account": account});
            if let Some(by) = removed_by {
                details["removed_by"] = json!(by);
                payload["removed_by"] = json!(by);
            }
            let entry = append(
                tx,
                ringid,
                EntryKind::Left,
                Some(&account),
                None,
                details,
                None,
            )
            .await?;
            fx.entry(entry, None);
            if account.kind == AccountKind::Silicon {
                release(tx, uuid, ringid).await?;
                if participant.rep_status.is_some() {
                    fx.media.push(ToMedia::RepresentativeStop {
                        ringid: ringid.to_string(),
                        silicon_uuid: uuid.to_string(),
                    });
                }
                if let Some(after) = load(tx, ringid).await? {
                    flush_batches(tx, &after, &[uuid.to_string()]).await?;
                }
                // One that leaves knows. One that is removed has lost its voice, and is told.
                if removed_by.is_some() {
                    ting::enqueue(
                        tx,
                        &account,
                        ting::types::PARTICIPANT_LEFT,
                        &format!("removed:{ringid}:{uuid}:{now}"),
                        payload.clone(),
                        ting::PRIORITY_INCOMING,
                    )
                    .await?;
                }
            }
            timers::cancel(tx, &grace_timer(ringid, uuid)).await?;
            super::handoff::take(tx, ringid, uuid).await?;
            let after = load(tx, ringid).await?.ok_or_else(ApiError::internal)?;
            fx.media.push(ToMedia::RosterChanged {
                ringid: ringid.to_string(),
                roster: after.roster(),
                joined: None,
                left: Some(account.clone()),
            });
            ting_to_silicons(
                tx,
                &after,
                None,
                ting::types::PARTICIPANT_LEFT,
                &format!("left:{ringid}:{uuid}:{now}"),
                payload,
            )
            .await?;
            fx.call_updated = true;
            if after.call.state == CallState::Active {
                continuation(tx, &after, fx).await?;
            } else if after.joined().next().is_none() {
                end_call_tx(tx, &after, EndReason::Completed, fx).await?;
            }
        }
    }
    Ok(())
}

pub async fn leave(app: &AppState, auth: &Auth, ringid: &str) -> ApiResult<Call> {
    let mut tx = app.db.begin().await?;
    let data = lock_for(&mut tx, ringid, auth.uuid()).await?;
    if data.call.state == CallState::Ended {
        return Err(ApiError::call_ended());
    }
    let mut fx = Effects::default();
    leave_tx(&mut tx, &data, auth.uuid(), &mut fx).await?;
    let data = fx.commit(app, tx, ringid).await?;
    Ok(render(&data, auth.uuid()))
}

/// A carbon on the call takes somebody else off it, or stops them from being rung. Whoever placed the
/// call may do that to anyone, the others to those they invited themselves.
pub async fn remove(app: &AppState, auth: &Auth, ringid: &str, to: &str) -> ApiResult<Call> {
    if auth.is_silicon() {
        return Err(ApiError::forbidden(
            "Only carbons can remove someone from a call.",
        ));
    }
    let me = auth.uuid();
    let uuid = super::api::resolve_uuid(app, to).await?;
    if uuid == me {
        return Err(ApiError::invalid("You can't remove yourself.").hint("Leave the call instead."));
    }
    let mut tx = app.db.begin().await?;
    let data = lock_for(&mut tx, ringid, me).await?;
    if data.call.state == CallState::Ended {
        return Err(ApiError::call_ended());
    }
    if !data.participant(me).is_some_and(|p| p.joined()) {
        return Err(ApiError::not_participant());
    }
    let account = data.account(&uuid);
    let on_it = data.participant(&uuid).filter(|p| p.joined());
    let ringing: Vec<&InvitationRow> = data.ringing().filter(|i| i.to_uuid == uuid).collect();
    let invited_by_me = match on_it {
        Some(p) => p.invited_by.as_deref() == Some(me),
        None if ringing.is_empty() => {
            return Err(ApiError::conflict(format!(
                "{} is not on this call.",
                if data.accounts.contains_key(&uuid) {
                    account.id.as_str()
                } else {
                    to.trim()
                }
            )));
        }
        None => ringing.iter().all(|i| i.from_uuid == me),
    };
    if data.call.created_by != me && !invited_by_me {
        return Err(ApiError::forbidden(format!(
            "Only whoever placed this call, or invited {}, can remove them.",
            account.id
        )));
    }
    let mut fx = Effects::default();
    for inv in &ringing {
        stop_ringing(&mut tx, inv, &mut fx).await?;
    }
    let rang = !ringing.is_empty();
    if on_it.is_some() {
        put_out(&mut tx, &data, &uuid).await?;
        let data = load(&mut tx, ringid)
            .await?
            .ok_or_else(ApiError::internal)?;
        off_the_call(&mut tx, &data, &uuid, Some(&auth.account), &mut fx).await?;
    } else {
        let data = load(&mut tx, ringid)
            .await?
            .ok_or_else(ApiError::internal)?;
        match data.call.state {
            CallState::Active => continuation(&mut tx, &data, &mut fx).await?,
            // Nobody else is rung: like hanging up before anyone answered.
            CallState::Ringing if data.ringing().next().is_none() => {
                end_call_tx(&mut tx, &data, EndReason::Cancelled, &mut fx).await?;
            }
            _ => {}
        }
    }
    fx.call_updated = true;
    let data = fx.commit(app, tx, ringid).await?;
    tracing::info!(
        ringid,
        kind = account.kind.as_str(),
        rang,
        "removed from the call"
    );
    if rang && data.call.state != CallState::Ended {
        // The devices that waited for the answer.
        let (app2, room) = (app.clone(), ringid.to_string());
        app.tasks.spawn(async move {
            app2.livekit
                .remove_standby_participants(&room, &uuid, None)
                .await;
        });
    }
    Ok(render(&data, me))
}

// ---- inviting -----------------------------------------------------------------------------------

pub async fn invite(
    app: &AppState,
    auth: &Auth,
    ringid: &str,
    req: InviteToCall,
) -> ApiResult<InvitedCall> {
    let inviter = auth.account.clone();
    let invitee = accounts::resolve(app, &req.to).await?;
    if invitee.uuid == inviter.uuid {
        return Err(ApiError::invalid("You are already on this call."));
    }
    let mut tx = app.db.begin().await?;
    db::share_accounts(&mut tx, &[&inviter.uuid, &invitee.uuid]).await?;
    let data = lock_for(&mut tx, ringid, &inviter.uuid).await?;
    match data.call.state {
        CallState::Ended => return Err(ApiError::call_ended()),
        CallState::Voicemail => return Err(ApiError::conflict("This call is in voicemail.")),
        _ => {}
    }
    if !data.participant(&inviter.uuid).is_some_and(|p| p.joined()) {
        return Err(ApiError::not_participant());
    }
    if data.participant(&invitee.uuid).is_some_and(|p| p.joined()) {
        return Err(ApiError::conflict(format!(
            "{} is already on this call.",
            invitee.id
        )));
    }
    if data.ringing().any(|i| i.to_uuid == invitee.uuid) {
        return Err(ApiError::conflict(format!(
            "{} is already being rung.",
            invitee.id
        )));
    }
    // This call stopped being theirs when they deleted their Ring account.
    if data.departed.contains(&invitee.uuid) {
        return Err(ApiError::conflict(format!(
            "{} can't be added back to this call.",
            invitee.id
        ))
        .hint("Start a new call."));
    }
    if crate::deletion::pending(&mut tx, &inviter.uuid).await? {
        return Err(ApiError::session_expired());
    }
    // An invitation from someone the invitee blocked rings silently until it times out.
    let hidden = crate::blocks::is_blocked(&mut tx, &invitee.uuid, &inviter.uuid).await?;
    // So does one to an account whose Ring account is deleted (or being deleted).
    let gone = crate::deletion::gone(&mut tx, &invitee.uuid).await?;
    let busy = !hidden
        && !gone
        && invitee.kind == AccountKind::Silicon
        && reserved_elsewhere(&mut tx, &invitee.uuid, ringid).await?;
    let state = if busy {
        InvitationState::Busy
    } else {
        InvitationState::Ringing
    };
    let mut inv = new_invitation(ringid, &inviter.uuid, &invitee.uuid, state);
    inv.hidden = hidden;
    insert_invitation(&mut tx, &inv).await?;
    let mut fx = Effects::default();
    let entry = append(
        &mut tx,
        ringid,
        EntryKind::Invited,
        Some(&inviter),
        None,
        json!({"invitee": invitee}),
        None,
    )
    .await?;
    fx.entry(entry, None);
    let after = load(&mut tx, ringid)
        .await?
        .ok_or_else(ApiError::internal)?;
    if busy {
        let entry = append(
            &mut tx,
            ringid,
            EntryKind::Busy,
            Some(&invitee),
            None,
            json!({}),
            None,
        )
        .await?;
        fx.entry(entry, None);
        ting_busy(&mut tx, &after, &inv).await?;
    } else {
        if !hidden && !gone {
            if invitee.kind == AccountKind::Silicon {
                ting_incoming(&mut tx, &after, &inv).await?;
            }
            fx.incoming.push(inv.invitation_id.clone());
        }
        fx.schedule_expiry.push(inv.clone());
    }
    fx.call_updated = true;
    let data = fx.commit(app, tx, ringid).await?;
    Ok(InvitedCall {
        call: render(&data, &inviter.uuid),
        invitation: rendered_invitation(&data, &inv.invitation_id)?,
    })
}

// ---- media: rejoin and handoff -------------------------------------------------------------------

/// Whether silicons see the camera of the device making this request: its app tells its user so, and
/// ring-media can show it to them.
async fn silicons_see(conn: &mut Conn, auth: &Auth) -> Result<bool> {
    Ok(auth.silicon_video && media::silicon_video(conn).await?)
}

pub async fn media(app: &AppState, auth: &Auth, ringid: &str) -> ApiResult<CallWithMedia> {
    if auth.is_silicon() {
        return Err(ApiError::forbidden(
            "Silicons are represented on the server and need no media.",
        ));
    }
    let account = auth.account.clone();
    let device_id = auth.device_id();
    let on_call = |data: &CallData| -> ApiResult<ParticipantRow> {
        if data.call.state == CallState::Ended {
            return Err(ApiError::call_ended());
        }
        data.participant(&account.uuid)
            .filter(|p| p.joined())
            .cloned()
            .ok_or_else(ApiError::not_participant)
    };
    let mut conn = app.db.conn().await?;
    let participant = on_call(&load_for(&mut conn, ringid, &account.uuid).await?)?;
    let silicons_see = silicons_see(&mut conn, auth).await?;
    drop(conn);
    // Asked before anything changes: the old device leaves as soon as it hears of the handoff.
    let asked = participant.media_identity.clone();
    let before = match asked
        .as_deref()
        .filter(|_| participant.device_id.as_deref() != Some(device_id))
    {
        Some(identity) => app.livekit.on_device(ringid, identity).await,
        None => None,
    };

    let mut tx = app.db.begin().await?;
    let data = lock_for(&mut tx, ringid, &account.uuid).await?;
    let participant = on_call(&data)?;
    let grant = app
        .livekit
        .device_grant(
            ringid,
            &account,
            device_id,
            data.call.state == CallState::Active,
            silicons_see,
        )
        .map_err(no_grant)?;
    let mut fx = Effects::default();
    let mut handoff = None;
    if participant.device_id.as_deref() != Some(device_id) {
        let from = match participant.device_id.as_deref() {
            Some(old) => Some(super::device_ref(&mut tx, old).await?),
            None => None,
        };
        // Another device may have taken the call while LiveKit was asked about the one before it.
        let before = before
            .filter(|_| participant.media_identity == asked)
            .unwrap_or_default();
        handoff = Some(HandedOff {
            from,
            muted: before.muted,
            camera: before.camera,
        });
        super::handoff::take(&mut tx, ringid, &account.uuid).await?;
        exec!(
            tx,
            "UPDATE participants SET device_id = $3, media_identity = $4 WHERE ringid = $1 AND account_uuid = $2",
            ringid,
            &account.uuid,
            device_id,
            &grant.identity
        )?;
        fx.events.push((
            account.uuid.clone(),
            Event::CallHandoff {
                ringid: ringid.to_string(),
                device_id: device_id.to_string(),
                device: Some(super::device_ref(&mut tx, device_id).await?),
            },
        ));
        fx.media.push(ToMedia::AuthorityChanged {
            ringid: ringid.to_string(),
            account_uuid: account.uuid.clone(),
            identity: grant.identity.clone(),
        });
        fx.call_updated = true;
        // The call may come back to a device that was about to be taken out of the room.
        timers::cancel(&mut tx, &remove_timer(ringid, &grant.identity)).await?;
        if let Some(old) = participant
            .media_identity
            .filter(|old| *old != grant.identity)
        {
            let job = Job::RemoveFromRoom {
                ringid: ringid.to_string(),
                identity: old.clone(),
            };
            let name = remove_timer(ringid, &old);
            timers::schedule(&mut tx, &name, HANDOFF_REMOVE_AFTER, &job).await?;
        }
        tracing::info!(ringid, "call handed off to another device");
    }
    expect_media(&mut tx, ringid, &account.uuid, &grant.identity).await?;
    let data = fx.commit(app, tx, ringid).await?;
    Ok(CallWithMedia {
        call: render(&data, &account.uuid),
        media: Some(grant),
        handoff,
    })
}

fn remove_timer(ringid: &str, identity: &str) -> String {
    format!("remove:{ringid}:{identity}")
}

// ---- timers and media events -------------------------------------------------------------------

pub async fn expire_invitation(app: &AppState, ringid: &str, invitation_id: &str) -> ApiResult<()> {
    let mut tx = app.db.begin().await?;
    let Some(data) = lock(&mut tx, ringid).await? else {
        return Ok(());
    };
    let Some(inv) = data
        .invitations
        .iter()
        .find(|i| i.invitation_id == invitation_id && i.state == InvitationState::Ringing)
        .cloned()
    else {
        return Ok(());
    };
    let missed = InvitationState::Missed;
    if !set_invitation_state(&mut tx, &inv.invitation_id, missed, None, None).await? {
        return Ok(());
    }
    let mut fx = Effects::default();
    let invitee = data.account(&inv.to_uuid);
    let entry = append(
        &mut tx,
        ringid,
        EntryKind::Missed,
        Some(&invitee),
        None,
        json!({}),
        None,
    )
    .await?;
    fx.entry(entry, None);
    // The invitation never rang an invitee who blocked the inviter, or whose Ring account is
    // deleted (or being deleted), and nothing tells it that it missed a call.
    let unreachable = inv.hidden || crate::deletion::gone(&mut tx, &inv.to_uuid).await?;
    if !unreachable {
        fx.stop(&inv, RingingStoppedReason::Missed, None);
        fx.missed.push(inv.clone());
    }
    let payload = json!({"ringid": ringid, "invitation_id": inv.invitation_id, "invitee": invitee});
    let notified = if unreachable {
        vec![&inv.from_uuid]
    } else {
        vec![&inv.to_uuid, &inv.from_uuid]
    };
    for uuid in notified {
        if data.is_silicon(uuid) {
            ting::enqueue(
                &mut tx,
                &data.account(uuid),
                ting::types::CALL_TIMEOUT,
                &format!("timeout:{}:{uuid}", inv.invitation_id),
                payload.clone(),
                ting::PRIORITY_NORMAL,
            )
            .await?;
        }
    }
    fx.call_updated = true;
    settle(app, &mut tx, ringid, VoicemailReason::Missed, None, &mut fx).await?;
    let data = fx.commit(app, tx, ringid).await?;
    if data.call.state != CallState::Ended
        && !data.participant(&inv.to_uuid).is_some_and(|p| p.joined())
    {
        let app2 = app.clone();
        let room = ringid.to_string();
        let uuid = inv.to_uuid.clone();
        app.tasks.spawn(async move {
            app2.livekit
                .remove_standby_participants(&room, &uuid, None)
                .await;
        });
    }
    Ok(())
}

/// The voicemail is over: the recording finished, the silicon caller never left text, or a carbon
/// recording ran past its limit. Ends the call if it is still in voicemail.
pub async fn finish_voicemail(app: &AppState, ringid: &str) -> ApiResult<()> {
    let mut tx = app.db.begin().await?;
    let Some(data) = lock(&mut tx, ringid).await? else {
        return Ok(());
    };
    if data.call.state != CallState::Voicemail {
        return Ok(());
    }
    let mut fx = Effects::default();
    let reason = voicemail_reason_to_end(voicemail_reason(&data));
    end_call_tx(&mut tx, &data, reason, &mut fx).await?;
    fx.commit(app, tx, ringid).await?;
    Ok(())
}

/// LiveKit says a participant connected: a carbon's media is back, so cancel its grace timer.
pub async fn media_joined(app: &AppState, ringid: &str, identity: &str) -> ApiResult<()> {
    let Some((uuid, _)) = livekit::parse_carbon_identity(identity) else {
        return Ok(());
    };
    let mut conn = app.db.conn().await?;
    if carries_now(&mut conn, ringid, identity).await? {
        timers::cancel(&mut conn, &grace_timer(ringid, uuid)).await?;
        return Ok(());
    }
    // Only a device that carries the call belongs in the room, or one that waits while it rings
    // (`standby`). Whoever left may not come back with the token from before, which LiveKit takes
    // for some minutes, also not while they are called again.
    let stray: bool = value!(
        conn,
        "SELECT EXISTS (SELECT 1 FROM calls WHERE ringid = $1 AND state != 'ended')
           AND (EXISTS (SELECT 1 FROM participants WHERE ringid = $1 AND account_uuid = $2)
             OR NOT EXISTS (SELECT 1 FROM invitations WHERE ringid = $1 AND to_uuid = $2 AND state = 'ringing'))",
        ringid,
        uuid
    )?;
    if stray {
        let job = Job::RemoveFromRoom {
            ringid: ringid.to_string(),
            identity: identity.to_string(),
        };
        let name = remove_timer(ringid, identity);
        timers::schedule(&mut conn, &name, Duration::ZERO, &job).await?;
    }
    Ok(())
}

/// Someone turned a camera on: from now on the call counts as a video call.
pub async fn camera_published(app: &AppState, ringid: &str, identity: &str) -> ApiResult<()> {
    if livekit::parse_carbon_identity(identity).is_none() {
        return Ok(());
    }
    let mut tx = app.db.begin().await?;
    let changed = exec!(
        tx,
        "UPDATE calls SET video = TRUE WHERE ringid = $1 AND NOT video AND state != 'ended'",
        ringid
    )?;
    if changed == 1 {
        let fx = Effects {
            call_updated: true,
            ..Default::default()
        };
        fx.commit(app, tx, ringid).await?;
    }
    Ok(())
}

/// LiveKit says a carbon's authoritative device dropped: give it 30 s to come back.
pub async fn media_left(app: &AppState, ringid: &str, identity: &str) -> ApiResult<()> {
    let Some((uuid, _)) = livekit::parse_carbon_identity(identity) else {
        return Ok(());
    };
    let mut tx = app.db.begin().await?;
    let Some(data) = lock(&mut tx, ringid).await? else {
        return Ok(());
    };
    if data.call.state != CallState::Ended && carries(&data, uuid, identity) {
        schedule_media_check(&mut tx, ringid, uuid, identity, MEDIA_GRACE, false).await?;
        tx.commit().await?;
    }
    Ok(())
}

/// Whether this device is the one that carries the call for the account.
fn carries(data: &CallData, uuid: &str, identity: &str) -> bool {
    data.participant(uuid)
        .is_some_and(|p| p.joined() && p.media_identity.as_deref() == Some(identity))
}

/// A device was just handed a media grant: if it never shows up in the room (the app crashed or
/// lost the network right after answering), treat its account as gone once the deadline passes.
/// `media_joined` cancels the check.
async fn expect_media(conn: &mut Conn, ringid: &str, uuid: &str, identity: &str) -> Result<()> {
    schedule_media_check(conn, ringid, uuid, identity, JOIN_DEADLINE, true).await
}

fn grace_timer(ringid: &str, uuid: &str) -> String {
    format!("grace:{ringid}:{uuid}")
}

async fn schedule_media_check(
    conn: &mut Conn,
    ringid: &str,
    uuid: &str,
    identity: &str,
    delay: Duration,
    only_if_absent: bool,
) -> Result<()> {
    let job = Job::MediaLost {
        ringid: ringid.to_string(),
        uuid: uuid.to_string(),
        identity: identity.to_string(),
        only_if_absent,
    };
    timers::schedule(conn, &grace_timer(ringid, uuid), delay, &job).await
}

/// Removes a carbon whose media is gone. LiveKit is asked first, so a device that is in fact
/// connected is kept; with `only_if_absent`, an unanswered question also keeps it.
pub async fn media_lost(
    app: &AppState,
    ringid: &str,
    uuid: &str,
    identity: &str,
    only_if_absent: bool,
) -> ApiResult<()> {
    match app.livekit.has_participant(ringid, identity).await {
        Some(true) => return Ok(()),
        None if only_if_absent => return Ok(()),
        _ => {}
    }
    drop_carbon(app, ringid, uuid, identity).await
}

/// Takes a carbon off the call, unless it is over or another device carries it by now.
pub async fn drop_carbon(
    app: &AppState,
    ringid: &str,
    uuid: &str,
    identity: &str,
) -> ApiResult<()> {
    let mut tx = app.db.begin().await?;
    let Some(data) = lock(&mut tx, ringid).await? else {
        return Ok(());
    };
    if data.call.state == CallState::Ended || !carries(&data, uuid, identity) {
        return Ok(());
    }
    tracing::info!(ringid, "carbon media did not come back; treating as left");
    let mut fx = Effects::default();
    leave_tx(&mut tx, &data, uuid, &mut fx).await?;
    fx.commit(app, tx, ringid).await?;
    Ok(())
}

/// Closes the room of a call that is over. Returns when to try again.
pub async fn delete_room(
    app: &AppState,
    ringid: &str,
    attempts: i64,
) -> ApiResult<Option<Duration>> {
    match app.livekit.delete_room(ringid).await {
        Ok(()) => Ok(None),
        Err(error) if attempts < DELETE_ROOM_TRIES => {
            tracing::debug!(%error, ringid, "could not delete the LiveKit room yet");
            Err(ApiError::dependency("Ring media"))
        }
        Err(error) => {
            tracing::warn!(%error, ringid, "could not delete the LiveKit room; it closes when it is empty");
            Ok(None)
        }
    }
}

/// Compares the running calls with who LiveKit says is there, now and then and after every start:
/// what LiveKit reported while this server was away is lost. A carbon that is in no room gets the
/// same time to come back as one whose leaving was reported, and a call ends only when that is over.
/// When LiveKit does not answer, nothing happens.
pub async fn check_rooms(app: &AppState) -> ApiResult<Duration> {
    let mut conn = app.db.conn().await?;
    let live: Vec<String> = values!(
        conn,
        "SELECT ringid FROM calls WHERE state IN ('ringing', 'active', 'voicemail')"
    )?;
    let ringids: Vec<&str> = live.iter().map(String::as_str).collect();
    let calls = super::load_many(&mut conn, &ringids).await?;
    drop(conn);
    let now = now_ms();
    for data in &calls {
        if let Err(error) = check_room(app, data, now).await {
            tracing::warn!(error = error.message, "could not check a running call");
        }
    }
    let mut conn = app.db.conn().await?;
    exec!(
        conn,
        "DELETE FROM silicon_reservations r WHERE r.created_at < $1
           AND NOT EXISTS (SELECT 1 FROM calls c WHERE c.ringid = r.ringid AND c.state != 'ended')",
        now - RESERVED_WITHOUT_CALL_MS
    )?;
    Ok(CHECK_ROOMS_EVERY)
}

async fn check_room(app: &AppState, data: &CallData, now: i64) -> ApiResult<()> {
    let ringid = data.call.ringid.as_str();
    let mut conn = app.db.conn().await?;
    // Their timers are written with the call, so this only finds calls from before there were any.
    for inv in data.ringing() {
        let job = Job::Expiry {
            ringid: ringid.to_string(),
            invitation_id: inv.invitation_id.clone(),
        };
        let left = Duration::from_millis((inv.expires_at - now).max(0) as u64);
        timers::schedule_once(&mut conn, &expiry_timer(&inv.invitation_id), left, &job).await?;
    }
    if data.call.state == CallState::Voicemail {
        let limit = Duration::from_secs(ring_proto::VOICEMAIL_MAX_SECONDS) + CARBON_VOICEMAIL_SLACK;
        let job = Job::Voicemail {
            ringid: ringid.to_string(),
        };
        let name = format!("voicemail:{ringid}");
        timers::schedule_once(&mut conn, &name, limit, &job).await?;
    }
    watch_silicons(&mut conn, data).await?;
    drop(conn);
    if data.call.state != CallState::Active {
        return Ok(());
    }
    // An active call that nobody is on any more, with nobody left whose leaving could end it.
    if data.joined().next().is_none() && data.ringing().next().is_none() {
        let mut tx = app.db.begin().await?;
        let Some(data) = lock(&mut tx, ringid).await? else {
            return Ok(());
        };
        if data.call.state == CallState::Active && data.joined().next().is_none() {
            let mut fx = Effects::default();
            continuation(&mut tx, &data, &mut fx).await?;
            fx.commit(app, tx, ringid).await?;
        }
        return Ok(());
    }
    let Some(present) = app.livekit.participants(ringid).await else {
        return Ok(());
    };
    for p in data.joined() {
        let Some(identity) = p.media_identity.as_deref() else {
            continue;
        };
        // One that is still joining has its own deadline.
        let settled = now - p.joined_at > JOIN_DEADLINE.as_millis() as i64;
        if !settled || data.is_silicon(&p.account_uuid) || present.iter().any(|i| i == identity) {
            continue;
        }
        tracing::info!(ringid, "a carbon on a running call is not in its room");
        let job = Job::MediaLost {
            ringid: ringid.to_string(),
            uuid: p.account_uuid.clone(),
            identity: identity.to_string(),
            only_if_absent: true,
        };
        let mut conn = app.db.conn().await?;
        let name = grace_timer(ringid, &p.account_uuid);
        timers::schedule_once(&mut conn, &name, MEDIA_GRACE, &job).await?;
    }
    Ok(())
}

/// Has a recording finished that is due: its worker is gone, or could not do it. While the call runs,
/// the recorder just starts again and goes on with the same recording. Returns when to look again.
pub async fn finish_recording(app: &AppState, ringid: &str) -> ApiResult<Option<Duration>> {
    use ring_proto::RecordingStatus::{Processing, Recording};
    let mut tx = app.db.begin().await?;
    let Some(data) = lock(&mut tx, ringid).await? else {
        return Ok(None);
    };
    let (Recording | Processing, Some(s3_key)) =
        (data.call.recording_status, data.call.recording_key.clone())
    else {
        return Ok(None);
    };
    let over = data.call.state == CallState::Ended;
    let token = if over {
        // There is nothing to join any more: ring-media only puts the pieces together.
        String::new()
    } else {
        app.livekit.recorder_token(ringid).map_err(|error| {
            tracing::error!(%error, "could not mint a recorder token");
            ApiError::internal()
        })?
    };
    let start = ToMedia::RecorderStart {
        ringid: ringid.to_string(),
        token,
        roster: if over { vec![] } else { data.roster() },
        s3_key,
    };
    let sent = media::send_to_call(&mut tx, ringid, &[start]).await?;
    tx.commit().await?;
    if !over {
        return Ok(None);
    }
    if !sent {
        return Ok(Some(Duration::from_secs(60)));
    }
    tracing::info!(ringid, "asked ring-media to finish a recording");
    let waited = now_ms() - data.call.ended_at.unwrap_or_default();
    Ok(Some(
        Duration::from_millis(waited as u64).clamp(RECORDING_DUE, Duration::from_secs(6 * 3600)),
    ))
}

/// A representative changed status in ring-media.
///
/// A silicon is on a call only through its representative, and a representative is never
/// restarted once it has stopped on its own (failed, or ended without being told to). The
/// silicon then leaves the call, so nobody is left on a call with a voice that has gone: with
/// one person left and nobody ringing, the call ends.
pub async fn representative_status(
    app: &AppState,
    ringid: &str,
    silicon_uuid: &str,
    status: RepresentativeStatus,
    error: Option<String>,
) -> ApiResult<()> {
    let mut tx = app.db.begin().await?;
    let Some(data) = lock(&mut tx, ringid).await? else {
        return Ok(());
    };
    let Some(p) = data.participant(silicon_uuid) else {
        return Ok(());
    };
    if data.call.state == CallState::Ended || !p.joined() || p.rep_status == Some(status) {
        return Ok(());
    }
    // A representative stopped when the call went to voicemail may still report in late.
    if data.call.state == CallState::Voicemail
        && matches!(
            status,
            RepresentativeStatus::Starting | RepresentativeStatus::Live
        )
    {
        return Ok(());
    }
    let was_running = rep_running(p);
    exec!(
        tx,
        "UPDATE participants SET rep_status = $3 WHERE ringid = $1 AND account_uuid = $2",
        ringid,
        silicon_uuid,
        enum_str(&status)
    )?;
    if status == RepresentativeStatus::Failed {
        let silicon = data.account(silicon_uuid);
        let payload = json!({"ringid": ringid, "error": error.unwrap_or_else(|| "The representative stopped.".into())});
        ting::enqueue(
            &mut tx,
            &silicon,
            ting::types::REPRESENTATIVE_FAILED,
            &format!("rep-failed:{ringid}:{silicon_uuid}:{}", now_ms()),
            payload,
            ting::PRIORITY_INCOMING,
        )
        .await?;
    }
    let mut fx = Effects {
        call_updated: true,
        ..Default::default()
    };
    let gone = matches!(
        status,
        RepresentativeStatus::Failed | RepresentativeStatus::Ended
    );
    if gone && was_running && matches!(data.call.state, CallState::Ringing | CallState::Active) {
        tracing::info!(
            ringid,
            status = enum_str(&status),
            "the representative stopped; its silicon leaves the call"
        );
        let after = load(&mut tx, ringid)
            .await?
            .ok_or_else(ApiError::internal)?;
        leave_tx(&mut tx, &after, silicon_uuid, &mut fx).await?;
    }
    fx.commit(app, tx, ringid).await?;
    Ok(())
}

/// The representative hung up for its silicon (its delegation backend's `end_call`): the
/// silicon leaves the call. With one person left and nobody ringing, the call ends.
pub async fn representative_hangup(
    app: &AppState,
    ringid: &str,
    silicon_uuid: &str,
) -> ApiResult<()> {
    let mut tx = app.db.begin().await?;
    let Some(data) = lock(&mut tx, ringid).await? else {
        return Ok(());
    };
    let joined = data.participant(silicon_uuid).is_some_and(|p| p.joined());
    if data.call.state == CallState::Ended || !joined {
        return Ok(());
    }
    tracing::info!(ringid, "the representative hung up for its silicon");
    let mut fx = Effects::default();
    leave_tx(&mut tx, &data, silicon_uuid, &mut fx).await?;
    fx.commit(app, tx, ringid).await?;
    Ok(())
}

// ---- the end of a sign-in ------------------------------------------------------------------------

/// Takes a device that is being signed out off the call it carries: its account leaves, and the
/// device hears and says nothing more.
pub async fn sign_out(app: &AppState, device_id: &str) -> ApiResult<()> {
    let mut conn = app.db.conn().await?;
    let found: Vec<(String, String)> = rows!(
        conn,
        "SELECT p.ringid, p.account_uuid FROM sessions s JOIN participants p USING (account_uuid) JOIN calls c USING (ringid)
         WHERE s.device_id = $1 AND p.device_id = $1 AND p.state = 'joined' AND c.state IN ('ringing', 'active', 'voicemail')",
        device_id
    )?;
    drop(conn);
    for (ringid, uuid) in found {
        let mut tx = app.db.begin().await?;
        let Some(data) = lock(&mut tx, &ringid).await? else {
            continue;
        };
        // The call may have ended, or moved to another device.
        let carried = data
            .participant(&uuid)
            .is_some_and(|p| p.joined() && p.device_id.as_deref() == Some(device_id));
        if data.call.state == CallState::Ended || !carried {
            continue;
        }
        let mut fx = Effects::default();
        put_out(&mut tx, &data, &uuid).await?;
        leave_tx(&mut tx, &data, &uuid, &mut fx).await?;
        fx.commit(app, tx, &ringid).await?;
    }
    Ok(())
}

/// Takes a device out of a call's room (`Job::RemoveFromRoom`), unless it carries the call by now, or
/// waits there while the call rings and can neither hear nor speak.
pub async fn remove_from_room(app: &AppState, ringid: &str, identity: &str) -> ApiResult<()> {
    let mut conn = app.db.conn().await?;
    if carries_now(&mut conn, ringid, identity).await? {
        return Ok(());
    }
    let uuid = livekit::parse_carbon_identity(identity).map_or("", |(uuid, _)| uuid);
    let ringing: bool = value!(
        conn,
        "SELECT EXISTS (SELECT 1 FROM invitations WHERE ringid = $1 AND to_uuid = $2 AND state = 'ringing')",
        ringid,
        uuid
    )?;
    if ringing {
        drop(conn);
        if app.livekit.is_locked(ringid, identity).await {
            return Ok(());
        }
        // It may have answered meanwhile, which is also what let it hear and speak.
        conn = app.db.conn().await?;
        if carries_now(&mut conn, ringid, identity).await? {
            return Ok(());
        }
    }
    drop(conn);
    if let Err(error) = app.livekit.remove_participant(ringid, identity).await {
        tracing::debug!(%error, "the device was already gone from the room");
    }
    Ok(())
}

async fn carries_now(conn: &mut Conn, ringid: &str, identity: &str) -> Result<bool> {
    value!(
        conn,
        "SELECT EXISTS (SELECT 1 FROM participants WHERE ringid = $1 AND media_identity = $2 AND state = 'joined')",
        ringid,
        identity
    )
}

/// Takes the device that carries the call for an account out of the room. One that leaves by itself
/// goes on its own; one that may not be there any more is not waited for.
async fn put_out(conn: &mut Conn, data: &CallData, uuid: &str) -> Result<()> {
    let identity = data
        .participant(uuid)
        .filter(|p| p.joined())
        .and_then(|p| p.media_identity.as_deref());
    let Some(identity) = identity.filter(|i| livekit::parse_carbon_identity(i).is_some()) else {
        return Ok(());
    };
    let ringid = data.call.ringid.as_str();
    let job = Job::RemoveFromRoom {
        ringid: ringid.to_string(),
        identity: identity.to_string(),
    };
    timers::schedule(conn, &remove_timer(ringid, identity), Duration::ZERO, &job).await
}

/// Takes an account whose Ring account is being deleted, or whose access was removed, off every live
/// call: it leaves the calls it is on, invitations to or from it stop ringing, and a voicemail being
/// left for it ends.
pub async fn withdraw(app: &AppState, uuid: &str) -> ApiResult<()> {
    let mut conn = app.db.conn().await?;
    let ringids: Vec<String> = values!(
        conn,
        "SELECT ringid FROM calls WHERE state IN ('ringing', 'active', 'voicemail') AND (created_by = $1
           OR ringid IN (SELECT ringid FROM participants WHERE account_uuid = $1)
           OR ringid IN (SELECT ringid FROM invitations WHERE to_uuid = $1 OR from_uuid = $1))",
        uuid
    )?;
    drop(conn);
    for ringid in ringids {
        let mut tx = app.db.begin().await?;
        let Some(data) = lock(&mut tx, &ringid).await? else {
            continue;
        };
        if data.call.state == CallState::Ended {
            continue;
        }
        let mut fx = Effects::default();
        withdraw_tx(&mut tx, &data, uuid, &mut fx).await?;
        fx.commit(app, tx, &ringid).await?;
    }
    Ok(())
}

async fn withdraw_tx(tx: &mut Tx, data: &CallData, uuid: &str, fx: &mut Effects) -> ApiResult<()> {
    let ringid = data.call.ringid.as_str();
    let mut stopped = false;
    for inv in data
        .ringing()
        .filter(|i| i.to_uuid == uuid || i.from_uuid == uuid)
    {
        stop_ringing(tx, inv, fx).await?;
        stopped = true;
    }
    let data = load(tx, ringid).await?.ok_or_else(ApiError::internal)?;
    if data.participant(uuid).is_some_and(|p| p.joined()) {
        put_out(tx, &data, uuid).await?;
        return leave_tx(tx, &data, uuid, fx).await;
    }
    let callee = data.is_direct() && data.invitations.first().is_some_and(|i| i.to_uuid == uuid);
    match data.call.state {
        // Nobody would receive the message.
        CallState::Voicemail if callee => {
            let reason = voicemail_reason_to_end(voicemail_reason(&data));
            end_call_tx(tx, &data, reason, fx).await?;
        }
        // Like a decline with voicemail off.
        CallState::Ringing if stopped && data.ringing().next().is_none() => {
            end_call_tx(tx, &data, EndReason::Declined, fx).await?;
        }
        CallState::Active if stopped => continuation(tx, &data, fx).await?,
        _ => {}
    }
    fx.call_updated |= stopped;
    Ok(())
}

/// Silicon caller leaves a text voicemail (`POST /calls/{ringid}/voicemail`).
pub async fn leave_text_voicemail(
    app: &AppState,
    auth: &Auth,
    ringid: &str,
    text: String,
) -> ApiResult<ring_proto::Voicemail> {
    if !auth.is_silicon() {
        return Err(ApiError::forbidden(
            "Carbons leave voicemail by speaking after the beep.",
        ));
    }
    let text = text.trim().to_string();
    if text.is_empty() {
        return Err(ApiError::invalid("text is required."));
    }
    check_len("text", &text, limits::VOICEMAIL_TEXT)?;
    let uuid = auth.uuid();
    let mut tx = app.db.begin().await?;
    let data = load_for(&mut tx, ringid, uuid).await?;
    let callee_uuid = data
        .invitations
        .first()
        .map(|i| i.to_uuid.clone())
        .ok_or_else(ApiError::internal)?;
    db::share_accounts(&mut tx, &[&callee_uuid]).await?;
    let data = lock_for(&mut tx, ringid, uuid).await?;
    if data.call.created_by != uuid {
        return Err(ApiError::forbidden(
            "Only the caller can leave a voicemail.",
        ));
    }
    if data.call.state != CallState::Voicemail {
        return Err(if data.call.state == CallState::Ended {
            ApiError::call_ended()
        } else {
            ApiError::conflict("This call is not in voicemail.")
        });
    }
    if data.call.voicemail_id.is_some() {
        return Err(ApiError::conflict(
            "You already left a voicemail on this call.",
        ));
    }
    let reason = voicemail_reason(&data);
    let end = voicemail_reason_to_end(reason);
    let mut fx = Effects::default();
    // The callee began deleting its Ring account after the call went to voicemail: it takes
    // no voicemail, so the call just ends.
    if crate::deletion::gone(&mut tx, &callee_uuid).await? {
        end_call_tx(&mut tx, &data, end, &mut fx).await?;
        fx.commit(app, tx, ringid).await?;
        return Err(ApiError::call_ended());
    }
    let voicemail_id = new_id(ring_proto::prefix::VOICEMAIL);
    let voice = settings::load(&mut tx, uuid).await?.settings.voice;
    exec!(
        tx,
        "INSERT INTO voicemails (voicemail_id, ringid, from_uuid, to_uuid, reason, decline_reason, created_at, audio_status, transcript,
           transcript_status, text) VALUES ($1, $2, $3, $4, $5, $6, $7, 'processing', $8, 'ready', $8)",
        &voicemail_id,
        ringid,
        uuid,
        &callee_uuid,
        reason.as_str(),
        data.call.decline_reason.as_deref(),
        now_ms(),
        &text
    )?;
    exec!(
        tx,
        "UPDATE calls SET voicemail_id = $2 WHERE ringid = $1",
        ringid,
        &voicemail_id
    )?;
    let entry = append(
        &mut tx,
        ringid,
        EntryKind::Voicemail,
        Some(&data.account(uuid)),
        None,
        json!({"voicemail_id": voicemail_id}),
        None,
    )
    .await?;
    fx.entry(entry, None);
    fx.media.push(ToMedia::VoicemailSynthesize {
        voicemail_id: voicemail_id.clone(),
        text,
        voice,
        s3_key: crate::recordings::voicemail_key(app, &voicemail_id),
    });
    let after = load(&mut tx, ringid)
        .await?
        .ok_or_else(ApiError::internal)?;
    end_call_tx(&mut tx, &after, end, &mut fx).await?;
    crate::voicemail::deliver_tx(&mut tx, &voicemail_id).await?;
    let voicemail = crate::voicemail::load(&mut tx, &voicemail_id)
        .await?
        .ok_or_else(ApiError::internal)?;
    fx.voicemail = Some(voicemail_id);
    fx.commit(app, tx, ringid).await?;
    Ok(voicemail)
}
