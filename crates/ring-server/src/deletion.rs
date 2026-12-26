//! Deleting a Ring account: `DELETE /v1/me`, and Accounts' `account.deleted`. The account leaves
//! its live calls, every device is signed out, and its own data is deleted. A call it shared with
//! someone who still uses Ring stays for them unchanged; any other call is deleted entirely. The
//! Silicon Account itself is never touched.
//!
//! A deletion is recorded (`pending_deletions`) before it starts and the record goes in the same
//! transaction that deletes the data, so one interrupted by an error or a restart is retried until
//! it completes. While it is pending the account cannot sign in, start, answer or join a call (the
//! checks run inside those transactions, so the deletion always sees what they did). Stored audio
//! is deleted from S3 the same way: its keys are recorded (`pending_files`) with the change that
//! made it unneeded and retried until S3 confirms. A key that ends in `/` stands for the pieces of
//! one call's recording (`recordings::call_of_pieces`), and is looked at twice, because ring-media
//! may still have been storing the last one.
//!
//! Locks, in the order they are taken: the account (`db::lock_account`), its `pending_deletions`
//! row, its calls by id, then everything else.

use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ring_proto::internal::ToMedia;
use ring_proto::{DeleteAccount, VoicemailReason};

use crate::app::AppState;
use crate::db::{Conn, Result, exec, lock_account, maybe, row, rows, value, values};
use crate::error::{ApiError, ApiResult};
use crate::events::Wake;
use crate::extract::{CLIENT_HEADER, SESSION_COOKIE, authenticate, session_token};
use crate::recordings::{call_of_pieces, copies, voicemail_key};
use crate::s3::S3;
use crate::util::{now_ms, sha256_hex};
use crate::{leases, media};

/// How often pending deletions and stored audio are retried.
const RETRY_EVERY: Duration = Duration::from_secs(60);
/// How long a request waits while the same account's deletion is already running.
const TURN_WAIT: Duration = Duration::from_secs(20);
/// When the pieces of a deleted recording are looked at again. An upload is long over by then.
const SECOND_LOOK_MS: i64 = 10 * 60 * 1000;
/// Failures in a row after which S3 is left alone until the next round.
const MAX_FAILURES: usize = 5;

/// Who deleted the account. It decides the sessions' revoke reason and whether their Accounts
/// sign-ins are revoked (after `account.deleted` Accounts has already ended them).
#[derive(Clone, Copy, PartialEq)]
pub enum Initiator {
    /// The person, with `DELETE /v1/me`.
    User,
    /// Silicon Accounts, which deleted the whole account.
    Accounts,
}

impl Initiator {
    fn revoke_reason(self) -> &'static str {
        match self {
            Initiator::User => "account_deleted",
            Initiator::Accounts => "accounts_deleted",
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Initiator::User => "user",
            Initiator::Accounts => "accounts",
        }
    }

    fn parse(s: &str) -> Initiator {
        match s {
            "accounts" => Initiator::Accounts,
            _ => Initiator::User,
        }
    }
}

// ---- DELETE /v1/me ----------------------------------------------------------------------------

pub async fn delete_me(
    State(app): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let (token, via_cookie) = session_token(&headers).ok_or_else(ApiError::unauthenticated)?;
    if via_cookie && !headers.contains_key(CLIENT_HEADER) {
        return Err(ApiError::csrf());
    }
    // Only Ring itself deletes a Ring account. No Accounts token can, whoever holds it.
    if !via_cookie && crate::interface::looks_like_access_token(&token) {
        return Err(
            ApiError::forbidden("A Silicon Interface can't delete a Ring account.")
                .hint("The person does that in Ring's own settings."),
        );
    }
    // A device this deletion signed out may repeat the request (its response was lost): that
    // succeeds again, and finishes the deletion if it is still pending.
    let target = match authenticate(&app, &token, via_cookie).await {
        Ok(auth) => Some(auth.account.uuid),
        Err(error) => {
            let mut conn = app.db.conn().await?;
            match deleted_session(&mut conn, &token).await? {
                Some(uuid) => pending(&mut conn, &uuid).await?.then_some(uuid),
                None => return Err(error),
            }
        }
    };
    let confirmed = serde_json::from_slice::<DeleteAccount>(&body)
        .is_ok_and(|request| request.confirm == DeleteAccount::CONFIRM);
    if !confirmed {
        return Err(ApiError::invalid(
            "Send {\"confirm\":\"delete\"} to delete your Ring account.",
        )
        .hint("This cannot be undone."));
    }
    if let Some(uuid) = target {
        delete_account(&app, &uuid, Initiator::User).await?;
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    if via_cookie {
        let cookie = format!(
            "{SESSION_COOKIE}=; {}",
            crate::sessions::cookie_attrs(&app, "/", 0)
        );
        if let Ok(v) = HeaderValue::from_str(&cookie) {
            response.headers_mut().insert(header::SET_COOKIE, v);
        }
    }
    Ok(response)
}

/// For a session that an account deletion signed out: the account.
async fn deleted_session(conn: &mut Conn, token: &str) -> Result<Option<String>> {
    maybe!(
        conn,
        "SELECT account_uuid FROM sessions
         WHERE token_hash = $1 AND revoked_at IS NOT NULL AND revoke_reason IN ('account_deleted', 'accounts_deleted')",
        sha256_hex(token.as_bytes())
    )
}

// ---- the queue --------------------------------------------------------------------------------

/// True while the account's Ring account is being deleted. Whoever gives the account something new
/// calls `db::share_accounts` first, so the deletion sees it or it sees the deletion.
pub async fn pending(conn: &mut Conn, uuid: &str) -> Result<bool> {
    value!(
        conn,
        "SELECT EXISTS (SELECT 1 FROM pending_deletions WHERE account_uuid = $1)",
        uuid
    )
}

/// True while the account's Ring account is being deleted, and after it was deleted until the
/// account signs in to Ring again (signing in creates its settings anew). A call or invitation to
/// it then goes as to an account that is not on Ring: it reaches none of its devices (it may still
/// have some while the deletion runs) and times out unanswered, and nobody can leave it a
/// voicemail either.
pub async fn gone(conn: &mut Conn, uuid: &str) -> Result<bool> {
    value!(
        conn,
        "SELECT EXISTS (SELECT 1 FROM pending_deletions WHERE account_uuid = $1)
           OR EXISTS (SELECT 1 FROM accounts WHERE uuid = $1 AND ring_deleted_at IS NOT NULL
                        AND NOT EXISTS (SELECT 1 FROM settings WHERE account_uuid = $1))",
        uuid
    )
}

/// Records that the account's Ring account is to be deleted, once everything that is giving it
/// something new right now is done. Accounts' deletion wins over the person's own if both are
/// pending. Takes the account's lock, so it needs a transaction.
pub async fn enqueue(conn: &mut Conn, uuid: &str, initiator: Initiator) -> Result<()> {
    lock_account(conn, uuid).await?;
    let now = now_ms();
    exec!(
        conn,
        "INSERT INTO pending_deletions (account_uuid, initiator, requested_at, next_attempt_at) VALUES ($1, $2, $3, $4)
         ON CONFLICT (account_uuid) DO UPDATE SET
           initiator = CASE WHEN excluded.initiator = 'accounts' THEN 'accounts' ELSE pending_deletions.initiator END",
        uuid,
        initiator.as_str(),
        now,
        now + RETRY_EVERY.as_millis() as i64
    )?;
    Ok(())
}

/// Deletes an account's Ring data: records the deletion, then runs it. When it fails part-way the
/// error is returned and the deletion is retried in the background until it completes.
pub async fn delete_account(app: &AppState, uuid: &str, initiator: Initiator) -> ApiResult<()> {
    let mut tx = app.db.begin().await?;
    enqueue(&mut tx, uuid, initiator).await?;
    tx.commit().await?;
    attempt(app, uuid).await
}

/// Runs a pending deletion; on failure, schedules the next attempt.
pub async fn attempt(app: &AppState, uuid: &str) -> ApiResult<()> {
    let Some(lease) = leases::take(&app.db, &format!("deletion:{uuid}"), TURN_WAIT).await? else {
        return Err(ApiError::dependency("Account deletion"));
    };
    let result = run(app, uuid).await;
    lease.release().await;
    if let Err(error) = &result {
        tracing::warn!(error = %error.message, "Ring account deletion failed; it will be retried");
        if let Err(error) = postpone(app, uuid, &error.message).await {
            tracing::error!(%error, "could not store when to retry a Ring account deletion");
        }
    }
    result
}

/// The next attempt comes after 1, 2, 4 … minutes, at most an hour later.
async fn postpone(app: &AppState, uuid: &str, error: &str) -> Result<()> {
    let mut conn = app.db.conn().await?;
    exec!(
        conn,
        "UPDATE pending_deletions SET attempts = attempts + 1, last_error = $3,
           next_attempt_at = $2 + LEAST(60000::BIGINT << LEAST(attempts, 6)::INT, 3600000) WHERE account_uuid = $1",
        uuid,
        now_ms(),
        error
    )?;
    Ok(())
}

/// Retries the pending deletions that are due. Returns when to look again.
pub async fn run_due(app: &AppState) -> ApiResult<Duration> {
    let due: Vec<String> = {
        let mut conn = app.db.conn().await?;
        values!(
            conn,
            "SELECT account_uuid FROM pending_deletions WHERE next_attempt_at <= $1 ORDER BY requested_at",
            now_ms()
        )?
    };
    for uuid in due {
        if app.stopping.is_cancelled() {
            break;
        }
        let _ = attempt(app, &uuid).await;
    }
    Ok(RETRY_EVERY)
}

// ---- the deletion -----------------------------------------------------------------------------

/// Deletes a pending account's Ring data. Running it again is safe: each step only finds what is
/// left, and it does nothing once the deletion has completed.
async fn run(app: &AppState, uuid: &str) -> ApiResult<()> {
    let initiator: Option<String> = {
        let mut conn = app.db.conn().await?;
        maybe!(
            conn,
            "SELECT initiator FROM pending_deletions WHERE account_uuid = $1",
            uuid
        )?
    };
    let Some(initiator) = initiator.map(|i| Initiator::parse(&i)) else {
        return Ok(());
    };

    // 1. Off every live call, on every device.
    crate::calls::engine::withdraw(app, uuid).await?;

    // 2. Every device signed out: no requests, push tokens or Web Push subscriptions, sockets
    //    closed, and (for silicons) no Ting subscription.
    let devices: Vec<String> = {
        let mut conn = app.db.conn().await?;
        values!(
            conn,
            "SELECT device_id FROM sessions WHERE account_uuid = $1 AND revoked_at IS NULL",
            uuid
        )?
    };
    for device in &devices {
        crate::sessions::revoke_session(
            app,
            device,
            initiator.revoke_reason(),
            matches!(initiator, Initiator::User),
        )
        .await?;
    }
    crate::ting::forget(app, uuid).await;

    // 3. Its own data, and the calls nobody else keeps, in one transaction that also records
    //    their stored audio for deletion and completes the pending deletion.
    let mut tx = app.db.begin().await?;
    // Looked at again: should this account have been deleted meanwhile, and the person be back,
    // what is there now is not to be deleted.
    let initiator: Option<String> = maybe!(
        tx,
        "SELECT initiator FROM pending_deletions WHERE account_uuid = $1 FOR UPDATE",
        uuid
    )?;
    let Some(initiator) = initiator.map(|i| Initiator::parse(&i)) else {
        return Ok(());
    };
    // Its voicemail greetings, read before its settings go, so ring-media forgets them too.
    let greetings = greetings(&mut tx, uuid).await?;
    let removed = delete_data(app, &mut tx, uuid, initiator, now_ms()).await?;
    let files = removed.files.len();
    delete_stored(&mut tx, removed.files).await?;
    if let Some(greetings) = greetings {
        media::send(&mut tx, &[greetings]).await?;
    }
    exec!(
        tx,
        "DELETE FROM pending_deletions WHERE account_uuid = $1",
        uuid
    )?;
    tx.commit().await?;
    tracing::info!(
        devices = devices.len(),
        calls_deleted = removed.calls_deleted,
        calls_kept = removed.calls_kept,
        files,
        "Ring account deleted"
    );
    Ok(())
}

/// What makes ring-media forget the account's three effective voicemail greetings.
async fn greetings(conn: &mut Conn, uuid: &str) -> Result<Option<ToMedia>> {
    let Some(account) = crate::accounts::get(conn, uuid).await? else {
        return Ok(None);
    };
    let settings = crate::settings::load(conn, uuid).await?.settings;
    let texts = [
        VoicemailReason::Busy,
        VoicemailReason::Declined,
        VoicemailReason::Missed,
    ]
    .into_iter()
    .map(|reason| crate::settings::greeting_text(&settings, &account, reason))
    .collect();
    Ok(Some(ToMedia::GreetingForget {
        voice: settings.voice,
        texts,
    }))
}

struct Removed {
    files: Vec<String>,
    calls_deleted: usize,
    calls_kept: usize,
}

async fn delete_data(
    app: &AppState,
    conn: &mut Conn,
    uuid: &str,
    initiator: Initiator,
    now: i64,
) -> Result<Removed> {
    // Its calls (since any earlier deletion) and those with a voicemail for it, locked until the
    // end. Two people of one call who delete their accounts at the same time go one after the
    // other, so the second one sees that nobody keeps the call.
    let since = crate::accounts::ring_deleted_at(conn, uuid)
        .await?
        .unwrap_or(0);
    let calls: Vec<(String, bool)> = rows!(
        conn,
        "SELECT ringid, created_at >= $2 FROM calls
         WHERE ringid IN (SELECT ringid FROM voicemails WHERE to_uuid = $1)
           OR created_at >= $2 AND (created_by = $1
             OR ringid IN (SELECT ringid FROM participants WHERE account_uuid = $1)
             OR ringid IN (SELECT ringid FROM invitations WHERE to_uuid = $1 OR from_uuid = $1))
         ORDER BY ringid FOR UPDATE",
        uuid,
        since
    )?;
    let calls: Vec<String> = calls
        .into_iter()
        .filter_map(|(ringid, its_own)| its_own.then_some(ringid))
        .collect();

    // Voicemails left for it. A call that keeps going for its caller no longer points at one.
    exec!(
        conn,
        "UPDATE calls SET voicemail_id = NULL WHERE (ringid, voicemail_id) IN (SELECT ringid, voicemail_id FROM voicemails WHERE to_uuid = $1)",
        uuid
    )?;
    let voicemails: Vec<(String, Option<String>)> = rows!(
        conn,
        "DELETE FROM voicemails WHERE to_uuid = $1 RETURNING voicemail_id, audio_key",
        uuid
    )?;
    let mut files = audio_files(app, voicemails);

    // What only it could see: private transcript entries (a silicon's thinking, commentary and
    // delegations), delegations with their replies, representative messages and context.
    exec!(
        conn,
        "DELETE FROM transcript_entries WHERE owner_uuid = $1",
        uuid
    )?;
    exec!(
        conn,
        "DELETE FROM delegation_replies WHERE delegation_id IN (SELECT delegation_id FROM delegations WHERE silicon_uuid = $1)",
        uuid
    )?;
    exec!(
        conn,
        "DELETE FROM delegations WHERE silicon_uuid = $1",
        uuid
    )?;
    exec!(conn, "DELETE FROM messages WHERE silicon_uuid = $1", uuid)?;
    exec!(
        conn,
        "UPDATE participants SET rep_context = NULL WHERE account_uuid = $1",
        uuid
    )?;

    // Settings (voice, greetings, default context), context approvals, notifications, offers to
    // move a call and remembered responses.
    exec!(conn, "DELETE FROM settings WHERE account_uuid = $1", uuid)?;
    exec!(
        conn,
        "DELETE FROM context_preparations WHERE account_uuid = $1",
        uuid
    )?;
    exec!(
        conn,
        "DELETE FROM context_approvals WHERE account_uuid = $1",
        uuid
    )?;
    exec!(
        conn,
        "DELETE FROM ting_subscriptions WHERE account_uuid = $1",
        uuid
    )?;
    exec!(
        conn,
        "DELETE FROM ting_outbox WHERE recipient_uuid = $1",
        uuid
    )?;
    exec!(
        conn,
        "DELETE FROM recording_requests WHERE account_uuid = $1",
        uuid
    )?;
    exec!(
        conn,
        "DELETE FROM silicon_reservations WHERE account_uuid = $1",
        uuid
    )?;
    exec!(
        conn,
        "DELETE FROM handoff_offers WHERE account_uuid = $1",
        uuid
    )?;
    exec!(
        conn,
        "DELETE FROM idempotency WHERE starts_with(scope, $1 || ':')",
        uuid
    )?;
    // The blocks it made. Blocks others made of it are theirs and stay.
    exec!(conn, "DELETE FROM blocks WHERE blocker_uuid = $1", uuid)?;

    // Devices stay only as signed-out rows without names, so a repeated request is recognised.
    exec!(
        conn,
        "DELETE FROM push_tokens WHERE device_id IN (SELECT device_id FROM sessions WHERE account_uuid = $1)",
        uuid
    )?;
    exec!(
        conn,
        "DELETE FROM invitation_pushes WHERE device_id IN (SELECT device_id FROM sessions WHERE account_uuid = $1)",
        uuid
    )?;
    // With `revoked_at` for one that signed in while the others were signed out.
    exec!(
        conn,
        "UPDATE sessions SET name = NULL, app_version = NULL, refresh_sealed = NULL,
           revoke_reason = CASE WHEN revoked_at IS NULL THEN $3 ELSE revoke_reason END,
           revoked_at = COALESCE(revoked_at, $2) WHERE account_uuid = $1",
        uuid,
        now,
        initiator.revoke_reason()
    )?;

    // A call that someone else still has stays for them; the rest are deleted with everything in
    // them.
    let unkept = kept_by_nobody_else(conn, &calls, uuid).await?;
    delete_calls(app, conn, &unkept, &mut files).await?;

    // The profile: no longer on Ring, and nothing from before now is its own. Name and photo stay
    // as the Silicon Account shows them, for the calls the others keep. After Accounts deleted the
    // account it is `deleted` too.
    exec!(
        conn,
        "UPDATE accounts SET on_ring = FALSE, ring_deleted_at = $2, updated_at = $2,
           status = CASE WHEN $3 THEN 'deleted' ELSE status END WHERE uuid = $1",
        uuid,
        now,
        initiator == Initiator::Accounts
    )?;
    Ok(Removed {
        files,
        calls_deleted: unkept.len(),
        calls_kept: calls.len() - unkept.len(),
    })
}

/// Where the audio of these voicemails is, or would be if it is stored after all.
fn audio_files(app: &AppState, voicemails: Vec<(String, Option<String>)>) -> Vec<String> {
    voicemails
        .into_iter()
        .map(|(id, key)| key.unwrap_or_else(|| voicemail_key(app, true, &id)))
        .collect()
}

/// Those of these calls that are over and that nobody else on them still has. Someone has a call
/// when they can see it (an invitation from someone they blocked does not count), they use Ring
/// (they have settings, which signing in creates) and they have not deleted their Ring account
/// since the call.
async fn kept_by_nobody_else(
    conn: &mut Conn,
    ringids: &[String],
    uuid: &str,
) -> Result<Vec<String>> {
    // A call still live here has other people on it (the account just left it).
    values!(
        conn,
        "SELECT c.ringid FROM calls c WHERE c.ringid = ANY($1) AND c.state = 'ended' AND NOT EXISTS (
           SELECT 1 FROM (
             SELECT c.created_by AS uuid
             UNION SELECT account_uuid FROM participants WHERE ringid = c.ringid
             UNION SELECT to_uuid FROM invitations WHERE ringid = c.ringid AND NOT hidden
             UNION SELECT from_uuid FROM invitations WHERE ringid = c.ringid
           ) m JOIN settings s ON s.account_uuid = m.uuid LEFT JOIN accounts a ON a.uuid = m.uuid
           WHERE m.uuid <> $2 AND (a.ring_deleted_at IS NULL OR a.ring_deleted_at <= c.created_at)
         )",
        ringids,
        uuid
    )
}

/// Deletes calls with their transcripts, delegations, messages, voicemails, invitations and
/// participants. Their recordings and voicemail audio are added to `files`.
async fn delete_calls(
    app: &AppState,
    conn: &mut Conn,
    ringids: &[String],
    files: &mut Vec<String>,
) -> Result<()> {
    macro_rules! delete {
        ($($what:literal),+) => {
            $(exec!(conn, concat!("DELETE FROM ", $what, " WHERE ringid = ANY($1)"), ringids)?;)+
        };
    }
    exec!(
        conn,
        "DELETE FROM delegation_replies WHERE delegation_id IN (SELECT delegation_id FROM delegations WHERE ringid = ANY($1))",
        ringids
    )?;
    exec!(
        conn,
        "DELETE FROM invitation_pushes WHERE invitation_id IN (SELECT invitation_id FROM invitations WHERE ringid = ANY($1))",
        ringids
    )?;
    let voicemails: Vec<(String, Option<String>)> = rows!(
        conn,
        "DELETE FROM voicemails WHERE ringid = ANY($1) RETURNING voicemail_id, audio_key",
        ringids
    )?;
    files.extend(audio_files(app, voicemails));
    delete!(
        "delegations",
        "messages",
        "transcript_entries",
        "invitations",
        "participants",
        "silicon_reservations",
        "recording_restores",
        "recording_requests"
    );
    // A call has its recording's key from the moment it is recorded, finished or not.
    let recordings: Vec<Option<String>> = values!(
        conn,
        "DELETE FROM calls WHERE ringid = ANY($1) RETURNING recording_key",
        ringids
    )?;
    files.extend(recordings.into_iter().flatten());
    Ok(())
}

// ---- stored audio -----------------------------------------------------------------------------

/// Records stored audio (S3 keys) to delete with every copy of it, in the transaction that made it
/// unneeded. A copy already waiting to be deleted later goes now.
pub async fn queue_files(conn: &mut Conn, keys: &[String]) -> Result<()> {
    let keys: Vec<String> = keys.iter().flat_map(|key| copies(key)).collect();
    exec!(
        conn,
        "INSERT INTO pending_files (key, created_at, next_attempt_at)
         SELECT DISTINCT key, $2::BIGINT, $2::BIGINT FROM unnest($1::TEXT[]) AS files(key) ORDER BY key
         ON CONFLICT (key) DO UPDATE SET attempts = 0,
           next_attempt_at = LEAST(pending_files.next_attempt_at, excluded.next_attempt_at)",
        keys,
        now_ms()
    )?;
    Ok(())
}

/// Records stored audio to delete, and has it deleted as soon as the transaction commits.
pub async fn delete_stored(conn: &mut Conn, keys: Vec<String>) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    queue_files(conn, &keys).await?;
    // Never waits for a round that is running or starting: that one finds the files, or the next
    // one does a minute later.
    exec!(
        conn,
        "WITH due AS (
           UPDATE timers SET due_at = ring_now()
           WHERE name = (SELECT name FROM timers WHERE name = 'every:files' AND claim IS NULL FOR UPDATE SKIP LOCKED)
           RETURNING name
         ) SELECT pg_notify('ring_wake', $1) FROM due",
        Wake::Timers { in_ms: 0 }.to_string()
    )?;
    Ok(())
}

/// Stored audio that is being deleted now.
#[derive(Debug)]
pub struct Doomed {
    pub key: String,
    /// Which try this is, from 1. 0 is the second look at a recording's pieces.
    attempt: i64,
    /// When it is tried again, unless this one says it is done. Also tells whether the same key was
    /// recorded again meanwhile: then it stays.
    pub next: i64,
}

/// The next stored audio to delete. The try after this one is scheduled right away, so nothing is
/// forgotten when this server stops half-way, and nobody else gets the key until then.
pub async fn next_file(conn: &mut Conn, now: i64) -> Result<Option<Doomed>> {
    loop {
        let due: Option<(String, i64, i64)> = row!(
            conn,
            "UPDATE pending_files SET attempts = attempts + 1,
               next_attempt_at = $1 + LEAST(60000::BIGINT << LEAST(GREATEST(attempts, 0), 6)::INT, 3600000)
             WHERE key = (SELECT key FROM pending_files WHERE next_attempt_at <= $1 ORDER BY next_attempt_at LIMIT 1 FOR UPDATE SKIP LOCKED)
             RETURNING key, attempts, next_attempt_at",
            now
        )?;
        let Some((key, attempt, next)) = due else {
            return Ok(None);
        };
        if !in_use(conn, &key).await? {
            return Ok(Some(Doomed { key, attempt, next }));
        }
        tracing::warn!("stored audio is in use again; not deleting it");
        exec!(conn, "DELETE FROM pending_files WHERE key = $1", &key)?;
    }
}

/// Whether a call or voicemail points at a file, or these are the pieces of a call that is still
/// there. Whatever deletes stored audio drops the pointer in the same transaction, so one that is
/// there again was put back by hand, to undo a bad compression. The pieces can be the only copy of
/// what was said: while the call is there, only ring-media deletes them.
async fn in_use(conn: &mut Conn, key: &str) -> Result<bool> {
    value!(
        conn,
        "SELECT EXISTS (SELECT 1 FROM calls WHERE recording_key = $1)
             OR EXISTS (SELECT 1 FROM voicemails WHERE audio_key = $1)
             OR EXISTS (SELECT 1 FROM calls WHERE ringid = $2)",
        key,
        call_of_pieces(key)
    )
}

/// Deletes the stored audio that is due. Returns when to look again.
pub async fn delete_files(app: &AppState) -> ApiResult<Duration> {
    let Some(s3) = &app.s3 else {
        let mut conn = app.db.conn().await?;
        let files: i64 = value!(conn, "SELECT COUNT(*) FROM pending_files")?;
        if files > 0 {
            tracing::warn!(
                files,
                "storage is not configured; stored audio waiting to be deleted stays queued"
            );
        }
        return Ok(Duration::from_secs(60 * 60));
    };
    let mut failures = 0;
    while failures < MAX_FAILURES && !app.stopping.is_cancelled() {
        let file = {
            let mut conn = app.db.conn().await?;
            next_file(&mut conn, now_ms()).await?
        };
        let Some(file) = file else {
            break;
        };
        let result = delete_from(s3, &file.key).await;
        match &result {
            Ok(()) => failures = 0,
            Err(error) => {
                failures += 1;
                tracing::warn!(%error, attempts = file.attempt, "could not delete stored audio; it will be retried");
            }
        }
        let mut conn = app.db.conn().await?;
        tried(&mut conn, &file, result.err(), now_ms()).await?;
    }
    Ok(RETRY_EVERY)
}

/// Deletes what one key stands for: a file, or the pieces of one call's recording.
async fn delete_from(s3: &S3, key: &str) -> std::result::Result<(), String> {
    if !key.ends_with('/') {
        return s3.delete(key).await;
    }
    if call_of_pieces(key).is_none() {
        return Err(format!("{key} is not a recording's pieces"));
    }
    loop {
        let pieces = s3.list(key).await?;
        if pieces.is_empty() {
            return Ok(());
        }
        for piece in pieces {
            if !piece.starts_with(key) {
                return Err(format!("{piece} is not under {key}"));
            }
            s3.delete(&piece).await?;
        }
    }
}

/// Stores how a try went. The key goes from the queue once S3 has confirmed (deleting an object
/// that is already gone succeeds), a recording's pieces after the second look.
async fn tried(conn: &mut Conn, file: &Doomed, error: Option<String>, now: i64) -> Result<()> {
    if let Some(error) = error {
        exec!(
            conn,
            "UPDATE pending_files SET last_error = $2 WHERE key = $1",
            &file.key,
            error
        )?;
    } else if file.key.ends_with('/') && file.attempt > 0 {
        exec!(
            conn,
            "UPDATE pending_files SET attempts = -1, last_error = NULL, next_attempt_at = $3 WHERE key = $1 AND next_attempt_at = $2",
            &file.key,
            file.next,
            now + SECOND_LOOK_MS
        )?;
    } else {
        exec!(
            conn,
            "DELETE FROM pending_files WHERE key = $1 AND next_attempt_at = $2",
            &file.key,
            file.next
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::testing::{TestDb, database};

    const ID: &str = "ring_01jz8k2m4n6p8q0r2s4t6v8w0x";
    const OTHER: &str = "ring_01jz8k2m4n6p8q0r2s4t6v8w0y";

    async fn account(conn: &mut Conn, uuid: &str) {
        exec!(
            conn,
            "INSERT INTO accounts (uuid, id, kind, on_ring, updated_at) VALUES ($1, 'c:' || $1, 'carbon', TRUE, 1)",
            uuid
        )
        .unwrap();
        crate::settings::ensure_row(conn, uuid).await.unwrap();
    }

    /// A call these people were on, which was recorded.
    async fn call(conn: &mut Conn, ringid: &str, people: &[&str]) {
        exec!(
            conn,
            "INSERT INTO calls (ringid, state, created_by, created_at, recording_status, recording_key)
             VALUES ($1, 'ended', $2, 100, 'processing', 'p/calls/' || $1 || '.m4a')",
            ringid,
            people[0]
        )
        .unwrap();
        for uuid in people {
            exec!(
                conn,
                "INSERT INTO participants (ringid, account_uuid, state, joined_at) VALUES ($1, $2, 'left', 100)",
                ringid,
                uuid
            )
            .unwrap();
        }
    }

    async fn queued(conn: &mut Conn) -> Vec<String> {
        values!(conn, "SELECT key FROM pending_files ORDER BY key").unwrap()
    }

    async fn calls(conn: &mut Conn) -> i64 {
        value!(conn, "SELECT COUNT(*) FROM calls").unwrap()
    }

    async fn delete(test: &TestDb, uuid: &str) -> crate::db::Tx {
        let app = crate::app::testing::app(test.db.clone()).await;
        let mut tx = test.db.begin().await.unwrap();
        let removed = delete_data(&app, &mut tx, uuid, Initiator::User, 200)
            .await
            .unwrap();
        delete_stored(&mut tx, removed.files).await.unwrap();
        tx
    }

    #[tokio::test]
    async fn a_shared_call_goes_with_the_last_person_who_has_it() {
        let Some(test) = database().await else { return };
        let mut c = test.db.conn().await.unwrap();
        account(&mut c, "a").await;
        account(&mut c, "b").await;
        call(&mut c, ID, &["a", "b"]).await;
        exec!(
            c,
            "INSERT INTO voicemails (voicemail_id, ringid, from_uuid, to_uuid, reason, created_at, audio_status, audio_key, transcript_status)
             VALUES ('vm_1', $1, 'a', 'b', 'missed', 100, 'ready', 'p/voicemail/vm_1.m4a', 'ready')",
            ID
        )
        .unwrap();
        exec!(c, "UPDATE calls SET voicemail_id = 'vm_1'").unwrap();

        delete(&test, "b").await.commit().await.unwrap();
        assert_eq!(calls(&mut c).await, 1);
        let voicemail: Option<String> = value!(c, "SELECT voicemail_id FROM calls").unwrap();
        assert_eq!(voicemail, None);
        assert_eq!(
            queued(&mut c).await,
            [
                "p/playback/vm_1.wav",
                "p/voicemail/vm_1.m4a",
                "p/voicemail/vm_1.wav"
            ]
            .map(|key| key.to_string())
        );

        // Never finished: its pieces go all the same, and so does a file that comes later.
        delete(&test, "a").await.commit().await.unwrap();
        assert_eq!(calls(&mut c).await, 0);
        let left = queued(&mut c).await;
        for key in [
            format!("p/calls/{ID}.m4a"),
            format!("p/pieces/{ID}/"),
            format!("p/playback/{ID}.wav"),
        ] {
            assert!(left.contains(&key), "{key}");
        }
        drop(c);
        test.remove().await;
    }

    #[tokio::test]
    async fn two_people_deleting_at_once_leave_no_call_behind() {
        let Some(test) = database().await else { return };
        let mut c = test.db.conn().await.unwrap();
        account(&mut c, "a").await;
        account(&mut c, "b").await;
        call(&mut c, ID, &["a", "b"]).await;
        let first = delete(&test, "a").await;
        let (test, second) = {
            let test = std::sync::Arc::new(test);
            let test2 = test.clone();
            let second = tokio::spawn(async move {
                delete(&test2, "b").await.commit().await.unwrap();
            });
            (test, second)
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!second.is_finished());
        first.commit().await.unwrap();
        second.await.unwrap();
        assert_eq!(calls(&mut c).await, 0);
        drop(c);
        let Ok(test) = std::sync::Arc::try_unwrap(test) else {
            panic!("the test database is still in use");
        };
        test.remove().await;
    }

    #[tokio::test]
    async fn accounts_deletion_wins() {
        let Some(test) = database().await else { return };
        let mut tx = test.db.begin().await.unwrap();
        for initiator in [Initiator::User, Initiator::Accounts, Initiator::User] {
            enqueue(&mut tx, "a", initiator).await.unwrap();
        }
        assert!(pending(&mut tx, "a").await.unwrap());
        assert!(gone(&mut tx, "a").await.unwrap());
        assert!(!gone(&mut tx, "b").await.unwrap());
        let initiator: String = value!(tx, "SELECT initiator FROM pending_deletions").unwrap();
        assert_eq!(initiator, "accounts");
        drop(tx);
        test.remove().await;
    }

    #[tokio::test]
    async fn a_file_is_deleted_by_one_and_retried_later_when_that_fails() {
        let Some(test) = database().await else { return };
        let mut c = test.db.conn().await.unwrap();
        queue_files(&mut c, &["voicemail/vm_1.mp3".to_string()])
            .await
            .unwrap();
        let now = now_ms();
        let file = next_file(&mut c, now).await.unwrap().unwrap();
        assert_eq!(file.next, now + 60_000);
        assert!(next_file(&mut c, now).await.unwrap().is_none());

        // S3 did not answer.
        tried(&mut c, &file, Some("no answer".into()), now)
            .await
            .unwrap();
        assert!(next_file(&mut c, now + 59_999).await.unwrap().is_none());
        let again = next_file(&mut c, now + 60_000).await.unwrap().unwrap();
        assert_eq!((again.attempt, again.next), (2, now + 180_000));

        // It was uploaded again while it was being deleted, so it is deleted once more.
        queue_files(&mut c, &["voicemail/vm_1.mp3".to_string()])
            .await
            .unwrap();
        tried(&mut c, &again, None, now + 60_000).await.unwrap();
        let last = next_file(&mut c, now_ms()).await.unwrap().unwrap();
        tried(&mut c, &last, None, now_ms()).await.unwrap();
        assert!(queued(&mut c).await.is_empty());
        drop(c);
        test.remove().await;
    }

    #[tokio::test]
    async fn pieces_are_looked_at_twice_and_never_while_the_call_is_there() {
        let Some(test) = database().await else { return };
        let mut c = test.db.conn().await.unwrap();
        call(&mut c, OTHER, &["a"]).await;
        for id in [ID, OTHER] {
            exec!(
                c,
                "INSERT INTO pending_files (key, created_at, next_attempt_at) VALUES ('p/pieces/' || $1 || '/', 0, 0)",
                id
            )
            .unwrap();
        }
        let mine = format!("p/pieces/{ID}/");
        let first = next_file(&mut c, 1).await.unwrap().unwrap();
        assert_eq!(first.key, mine);
        // The other call exists, so its pieces are off the queue.
        assert!(next_file(&mut c, 1).await.unwrap().is_none());
        assert_eq!(queued(&mut c).await, std::slice::from_ref(&mine));

        tried(&mut c, &first, None, 1).await.unwrap();
        assert!(next_file(&mut c, SECOND_LOOK_MS).await.unwrap().is_none());
        let second = next_file(&mut c, 1 + SECOND_LOOK_MS)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((second.key.as_str(), second.attempt), (mine.as_str(), 0));
        tried(&mut c, &second, None, 1 + SECOND_LOOK_MS)
            .await
            .unwrap();
        assert!(queued(&mut c).await.is_empty());
        drop(c);
        test.remove().await;
    }

    #[tokio::test]
    async fn only_one_calls_pieces_are_deleted() {
        let Some(s3) = S3::stand_in().await else {
            return;
        };
        let folder = format!("test-{}/", uuid::Uuid::new_v4().simple());
        let mine = format!("{folder}pieces/{ID}/");
        let kept = [
            format!("{folder}pieces/{OTHER}/run-1-1"),
            format!("{folder}pieces/{ID}"),
            format!("{folder}calls/{ID}.m4a"),
        ];
        for piece in 1..=3 {
            s3.put(&format!("{mine}run-1-{piece}")).await;
        }
        for key in &kept {
            s3.put(key).await;
        }
        for wrong in [
            folder.clone(),
            format!("{folder}pieces/"),
            format!("{folder}calls/"),
            format!("{mine}run/"),
        ] {
            assert!(delete_from(&s3, &wrong).await.is_err(), "{wrong}");
        }
        assert_eq!(s3.list(&folder).await.unwrap().len(), 6);
        delete_from(&s3, &mine).await.unwrap();
        // Nothing left there is fine too.
        delete_from(&s3, &mine).await.unwrap();
        let mut left = s3.list(&folder).await.unwrap();
        left.sort();
        let mut kept = kept.to_vec();
        kept.sort();
        assert_eq!(left, kept);
    }
}
