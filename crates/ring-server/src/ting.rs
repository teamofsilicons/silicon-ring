//! Ting notifications to silicons: a transactional outbox (exact body bytes, stable keys,
//! exponential backoff) that one copy of this server at a time sends from, the App verification proof used to send, and subscription
//! registration with a User verification proof.

use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use ring_proto::{Account, AccountKind, Notifications, SetNotifications, TingStatus};
use serde_json::{Value, json};
use silicon_accounts_client::{IssueAppVerification, IssueUserVerification};
use sqlx::FromRow;
use tokio::sync::{Mutex, Notify};

use crate::app::{App, AppState};
use crate::db::{self, Conn, exec, maybe, row, rows};
use crate::error::{ApiError, ApiResult};
use crate::events::Wake;
use crate::extract::{ApiJson, Auth};
use crate::leases;
use crate::util::now_ms;

/// Ring's notification types. Ting (0.4.0 and later) takes only registered two-part names,
/// `ring.<letters and digits>`; each is registered with its description and the JSON Schema of
/// its `data` from `deploy/ting-types.json` (`deploy/ting-types.py --apply`), before a release
/// that sends it.
pub mod types {
    pub const CALL_INCOMING: &str = "ring.callIncoming";
    pub const CALL_ACCEPTED: &str = "ring.callAccepted";
    pub const CALL_DECLINED: &str = "ring.callDeclined";
    pub const CALL_TIMEOUT: &str = "ring.callTimeout";
    pub const CALL_WHILE_BUSY: &str = "ring.callWhileBusy";
    pub const CALL_ENDED: &str = "ring.callEnded";
    pub const PARTICIPANT_LEFT: &str = "ring.participantLeft";
    pub const DELEGATION_CREATED: &str = "ring.delegationCreated";
    pub const TRANSCRIPT_BATCH: &str = "ring.transcriptBatch";
    pub const VOICEMAIL_OFFERED: &str = "ring.voicemailOffered";
    pub const VOICEMAIL_RECEIVED: &str = "ring.voicemailReceived";
    pub const REPRESENTATIVE_FAILED: &str = "ring.representativeFailed";
    pub const RECORDING_UPDATED: &str = "ring.recordingUpdated";

    /// Every type above, for the test that checks them against `deploy/ting-types.json`.
    #[cfg(test)]
    pub const ALL: [&str; 13] = [
        CALL_INCOMING,
        CALL_ACCEPTED,
        CALL_DECLINED,
        CALL_TIMEOUT,
        CALL_WHILE_BUSY,
        CALL_ENDED,
        PARTICIPANT_LEFT,
        DELEGATION_CREATED,
        TRANSCRIPT_BATCH,
        VOICEMAIL_OFFERED,
        VOICEMAIL_RECEIVED,
        REPRESENTATIVE_FAILED,
        RECORDING_UPDATED,
    ];
}

pub const PRIORITY_DELEGATION: i64 = 0;
pub const PRIORITY_INCOMING: i64 = 1;
pub const PRIORITY_NORMAL: i64 = 5;
pub const PRIORITY_BATCH: i64 = PRIORITY_NORMAL;

const PROOF_TTL_SECONDS: u32 = 1800;
/// Mint a fresh App verification proof when fewer than 3 minutes remain.
const PROOF_REFRESH_MARGIN_MS: i64 = 3 * 60 * 1000;
const MAX_ATTEMPTS: i64 = 12;
const MAX_BACKOFF_MS: i64 = 10 * 60 * 1000;
/// The longest a copy sleeps without looking into the outbox.
const LOOK_EVERY: Duration = Duration::from_secs(30);
/// How soon it looks again while another copy sends.
const TURN_EVERY: Duration = Duration::from_secs(2);

pub struct Ting {
    http: reqwest::Client,
    url: String,
    /// Accounts issues as many as are asked for, so each copy has its own.
    proof: Mutex<Option<(String, i64)>>,
    notify: Notify,
}

impl Ting {
    pub fn new(url: &str) -> Ting {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("ring-server/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("HTTP client");
        Ting {
            http,
            url: url.trim_end_matches('/').to_string(),
            proof: Mutex::new(None),
            notify: Notify::new(),
        }
    }

    /// Wakes the outbox worker after new rows were committed.
    pub fn wake(&self) {
        self.notify.notify_one();
    }

    async fn app_proof(&self, app: &App, force: bool) -> Result<String, String> {
        let mut cached = self.proof.lock().await;
        if !force
            && let Some((token, expires)) = cached.as_ref()
            && *expires - now_ms() > PROOF_REFRESH_MARGIN_MS
        {
            return Ok(token.clone());
        }
        let request = IssueAppVerification {
            receiving_app: "ting".into(),
            scopes: vec![
                "tings.send".into(),
                "subscriptions.revoke".into(),
                "subscriptions.read".into(),
            ],
            access_ttl_seconds: Some(PROOF_TTL_SECONDS),
        };
        let key = uuid::Uuid::new_v4().to_string();
        let issued = app
            .accounts
            .app()
            .issue_app_verification(&request, Some(&key))
            .await
            .map_err(|e| format!("proof: {}", e.code()))?;
        let expires = issued
            .expires_at
            .map(|t| (t.unix_timestamp_nanos() / 1_000_000) as i64)
            .unwrap_or_else(|| now_ms() + PROOF_TTL_SECONDS as i64 * 1000);
        let token = issued.proof_token.expose().to_string();
        *cached = Some((token.clone(), expires));
        Ok(token)
    }
}

/// Queues one ting for a silicon with notifications on, in the transaction of the change it reports,
/// which wakes the sender when it commits. `data` always gains `to` (the silicon's id).
pub async fn enqueue(
    conn: &mut Conn,
    recipient: &Account,
    ty: &str,
    key: &str,
    mut data: Value,
    priority: i64,
) -> db::Result<()> {
    if recipient.kind != AccountKind::Silicon {
        return Ok(());
    }
    if let Value::Object(map) = &mut data {
        map.insert("to".into(), Value::String(recipient.id.clone()));
    }
    // Keys are unique per sending app across all recipients, and at most 200 bytes.
    let key = if key.len() > 200 {
        crate::util::sha256_hex(key.as_bytes())
    } else {
        key.to_string()
    };
    let body =
        json!({"type": ty, "for": recipient.uuid, "key": key, "data": data, "metadata": {}});
    exec!(
        conn,
        "WITH queued AS (
             INSERT INTO ting_outbox (key, recipient_uuid, type, body, priority, status, next_attempt_at, created_at, updated_at)
             SELECT $1, account_uuid, $3, $4, $5, 'pending', $6, $6, $6 FROM ting_subscriptions WHERE account_uuid = $2 AND enabled
             ON CONFLICT (key) DO NOTHING RETURNING id
         ) SELECT pg_notify('ring_wake', $7) FROM queued",
        &key,
        &recipient.uuid,
        ty,
        body.to_string().into_bytes(),
        priority,
        now_ms(),
        Wake::Ting.to_string()
    )?;
    Ok(())
}

#[derive(FromRow)]
struct OutboxRow {
    id: i64,
    recipient_uuid: String,
    #[sqlx(rename = "type")]
    ty: String,
    body: Vec<u8>,
    attempts: i64,
}

enum Outcome {
    Delivered,
    Retry(String),
    Terminal(String),
    ProofRejected(String),
}

/// Sends from the outbox until the server stops. A ting that was sent when a copy died is sent again
/// with the same key, which Ting takes as the same one.
pub async fn worker(app: AppState) {
    while !app.stopping.is_cancelled() {
        let pause = take_turn(&app).await.unwrap_or_else(|error| {
            tracing::warn!(%error, "could not read the Ting outbox");
            TURN_EVERY
        });
        tokio::select! {
            _ = app.ting.notify.notified() => {}
            _ = tokio::time::sleep(pause) => {}
            _ = app.stopping.cancelled() => return,
        }
    }
}

/// Sends what is due, unless another copy does. Returns how long there is nothing to do.
async fn take_turn(app: &AppState) -> db::Result<Duration> {
    loop {
        match due_in(app).await? {
            None => return Ok(LOOK_EVERY),
            Some(ms) if ms > 0 => return Ok(LOOK_EVERY.min(Duration::from_millis(ms as u64))),
            Some(_) => {}
        }
        // One sender at a time keeps the order: calls first, then as they happened.
        let Some(lease) = leases::try_take(&app.db, "ting").await? else {
            return Ok(TURN_EVERY);
        };
        let sent = drain(app).await;
        lease.release().await;
        sent?;
        if app.stopping.is_cancelled() {
            return Ok(TURN_EVERY);
        }
    }
}

async fn due_in(app: &AppState) -> db::Result<Option<i64>> {
    let mut conn = app.db.conn().await?;
    let next: Option<Option<i64>> = maybe!(
        conn,
        "SELECT min(next_attempt_at) FROM ting_outbox WHERE status IN ('pending', 'sending')"
    )?;
    Ok(next.flatten().map(|at| at - now_ms()))
}

/// Sends rows until none is due.
async fn drain(app: &AppState) -> db::Result<()> {
    loop {
        let mut conn = app.db.conn().await?;
        let due: Vec<OutboxRow> = rows!(
            conn,
            "SELECT id, recipient_uuid, type, body, attempts FROM ting_outbox
             WHERE status IN ('pending', 'sending') AND next_attempt_at <= $1 ORDER BY priority, id LIMIT 20",
            now_ms()
        )?;
        drop(conn);
        if due.is_empty() {
            return Ok(());
        }
        for row in due {
            if app.stopping.is_cancelled() {
                return Ok(());
            }
            let mut outcome = send(app, &row.body, false).await;
            if let Outcome::ProofRejected(_) = outcome {
                outcome = send(app, &row.body, true).await;
            }
            store_outcome(app, &row, outcome).await?;
        }
    }
}

async fn store_outcome(app: &AppState, row: &OutboxRow, outcome: Outcome) -> db::Result<()> {
    let attempts = row.attempts + 1;
    let now = now_ms();
    let mut tx = app.db.begin().await?;
    match outcome {
        Outcome::Delivered => {
            tracing::debug!(id = row.id, ty = row.ty.as_str(), "ting delivered");
            exec!(
                tx,
                "UPDATE ting_outbox SET status = 'delivered', attempts = $2, last_error = NULL, updated_at = $3 WHERE id = $1",
                row.id,
                attempts,
                now
            )?;
        }
        Outcome::Retry(error) if attempts < MAX_ATTEMPTS => {
            let backoff = (1000i64 << attempts.min(20)).min(MAX_BACKOFF_MS);
            tracing::warn!(
                id = row.id,
                ty = row.ty.as_str(),
                attempts,
                error = error.as_str(),
                "ting will be retried"
            );
            exec!(
                tx,
                "UPDATE ting_outbox SET status = 'pending', attempts = $2, next_attempt_at = $3, last_error = $4, updated_at = $5
                 WHERE id = $1",
                row.id,
                attempts,
                now + backoff,
                error,
                now
            )?;
        }
        Outcome::Retry(error) | Outcome::Terminal(error) | Outcome::ProofRejected(error) => {
            tracing::warn!(
                id = row.id,
                ty = row.ty.as_str(),
                error = error.as_str(),
                "ting failed"
            );
            if error.contains("recipient_not_registered") {
                exec!(
                    tx,
                    "UPDATE ting_subscriptions SET last_error = 'recipient_not_registered', updated_at = $2 WHERE account_uuid = $1",
                    &row.recipient_uuid,
                    now
                )?;
            }
            exec!(
                tx,
                "UPDATE ting_outbox SET status = 'failed', attempts = $2, last_error = $3, updated_at = $4 WHERE id = $1",
                row.id,
                attempts,
                error,
                now
            )?;
        }
    }
    tx.commit().await
}

async fn send(app: &AppState, body: &[u8], fresh_proof: bool) -> Outcome {
    let proof = match app.ting.app_proof(app, fresh_proof).await {
        Ok(p) => p,
        Err(error) => return Outcome::Retry(error),
    };
    let response = app
        .ting
        .http
        .post(format!("{}/v1/tings", app.ting.url))
        .bearer_auth(proof)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body.to_vec())
        .send()
        .await;
    let response = match response {
        Ok(r) => r,
        Err(e) => {
            return Outcome::Retry(if e.is_timeout() {
                "timeout".into()
            } else {
                "network".into()
            });
        }
    };
    let status = response.status().as_u16();
    if (200..300).contains(&status) {
        return Outcome::Delivered;
    }
    let code = response
        .json::<Value>()
        .await
        .ok()
        .and_then(|v| v["error"]["code"].as_str().map(String::from))
        .unwrap_or_default();
    let error = format!("{status} {code}");
    match status {
        429 | 500..=599 => Outcome::Retry(error),
        401 | 403 if code == "permission_denied" && !fresh_proof => Outcome::ProofRejected(error),
        _ => Outcome::Terminal(error),
    }
}

// ---- subscriptions ----------------------------------------------------------------------------

async fn set_status(
    app: &App,
    uuid: &str,
    enabled: bool,
    subscription_id: Option<&str>,
    last_error: Option<&str>,
) -> db::Result<()> {
    let mut tx = app.db.begin().await?;
    db::share_accounts(&mut tx, &[uuid]).await?;
    // The answer may come after the Ring account was deleted, which leaves nothing behind.
    if crate::deletion::gone(&mut tx, uuid).await? {
        return Ok(());
    }
    exec!(
        tx,
        "INSERT INTO ting_subscriptions (account_uuid, enabled, subscription_id, last_error, updated_at) VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (account_uuid) DO UPDATE SET enabled = excluded.enabled, subscription_id = excluded.subscription_id,
           last_error = excluded.last_error, updated_at = excluded.updated_at",
        uuid,
        enabled,
        subscription_id,
        last_error,
        now_ms()
    )?;
    tx.commit().await
}

/// Registers the silicon's Ting subscription with a User verification proof minted from its
/// fresh access token. Returns the subscription id.
async fn register(app: &App, uuid: &str, access_token: &str) -> Result<String, String> {
    let request = IssueUserVerification {
        subject_token: access_token.to_string(),
        receiving_app: "ting".into(),
        scopes: vec!["subscriptions.register".into()],
        access_ttl_seconds: Some(60),
    };
    let key = uuid::Uuid::new_v4().to_string();
    let proof = app
        .accounts
        .app()
        .issue_user_verification(&request, Some(&key))
        .await
        .map_err(|e| format!("proof_failed: {}", e.code()))?;
    let response = app
        .ting
        .http
        .post(format!("{}/v1/subscriptions", app.ting.url))
        .bearer_auth(proof.proof_token.expose())
        .json(&json!({"app_id": app.accounts.app_id(), "for": uuid}))
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "ting_timeout".to_string()
            } else {
                "ting_unreachable".to_string()
            }
        })?;
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        let code = body["error"]["code"].as_str().unwrap_or("ting_error");
        return Err(format!("{code} ({status})"));
    }
    body["id"]
        .as_str()
        .map(String::from)
        .ok_or_else(|| "ting_unexpected_response".to_string())
}

/// Best-effort registration right after a silicon signs in. Signing in turns notifications on
/// (udd/cli.md), even if the silicon had turned them off before.
pub fn spawn_register(app: &AppState, uuid: String, access_token: String) {
    let app2 = app.clone();
    app.tasks.spawn(async move {
        if let Err(error) = enable(&app2, &uuid, &access_token).await {
            tracing::error!(%error, "could not store Ting subscription status");
        }
    });
}

/// Registers the subscription and records the outcome; notifications stay enabled either way so
/// a later sign-in or `POST /v1/notifications` can retry.
async fn enable(app: &App, uuid: &str, access_token: &str) -> db::Result<()> {
    match register(app, uuid, access_token).await {
        Ok(id) => {
            tracing::info!("Ting subscription registered");
            set_status(app, uuid, true, Some(&id), None).await
        }
        Err(error) => {
            tracing::warn!(
                error = error.as_str(),
                "Ting subscription registration failed"
            );
            let current = subscription(app, uuid).await?;
            set_status(app, uuid, true, current.as_deref(), Some(&error)).await
        }
    }
}

async fn subscription(app: &App, uuid: &str) -> db::Result<Option<String>> {
    let mut conn = app.db.conn().await?;
    let id: Option<Option<String>> = maybe!(
        conn,
        "SELECT subscription_id FROM ting_subscriptions WHERE account_uuid = $1",
        uuid
    )?;
    Ok(id.flatten())
}

/// Stops notifying an account whose Ring account is being deleted and revokes its Ting
/// subscription (best effort). The row goes with the rest of the account's data.
pub async fn forget(app: &App, uuid: &str) {
    let stopped = async {
        let mut conn = app.db.conn().await?;
        exec!(
            conn,
            "UPDATE ting_subscriptions SET enabled = FALSE, updated_at = $2 WHERE account_uuid = $1",
            uuid,
            now_ms()
        )?;
        drop(conn);
        subscription(app, uuid).await
    };
    let id = stopped.await.unwrap_or_else(|error| {
        tracing::error!(%error, "could not turn off notifications");
        None
    });
    if let Some(id) = id
        && let Err(error) = revoke(app, &id).await
    {
        tracing::warn!(error = error.as_str(), "Ting subscription revoke failed");
    }
}

async fn revoke(app: &App, subscription_id: &str) -> Result<(), String> {
    let proof = app.ting.app_proof(app, false).await?;
    let response = app
        .ting
        .http
        .post(format!("{}/v1/subscriptions/revoke", app.ting.url))
        .bearer_auth(proof)
        .json(&json!({"app_id": app.accounts.app_id(), "id": subscription_id}))
        .send()
        .await
        .map_err(|_| "ting_unreachable".to_string())?;
    let status = response.status().as_u16();
    if (200..300).contains(&status) || status == 404 {
        Ok(())
    } else {
        let body: Value = response.json().await.unwrap_or(Value::Null);
        Err(format!(
            "{} ({status})",
            body["error"]["code"].as_str().unwrap_or("ting_error")
        ))
    }
}

async fn status(app: &App, uuid: &str) -> ApiResult<Notifications> {
    let mut conn = app.db.conn().await?;
    let found: Option<(bool, Option<String>, Option<String>)> = row!(
        conn,
        "SELECT enabled, subscription_id, last_error FROM ting_subscriptions WHERE account_uuid = $1",
        uuid
    )?;
    let (enabled, subscription_id, last_error) = found.unwrap_or_default();
    Ok(Notifications {
        ting: TingStatus {
            enabled,
            subscription_id,
            last_error,
        },
    })
}

pub async fn get_notifications(
    State(app): State<AppState>,
    auth: Auth,
) -> ApiResult<Json<Notifications>> {
    if !auth.is_silicon() {
        return Err(ApiError::forbidden(
            "Ring notifies silicons through Ting; carbons get push notifications.",
        ));
    }
    Ok(Json(status(&app, auth.uuid()).await?))
}

pub async fn set_notifications(
    State(app): State<AppState>,
    auth: Auth,
    headers: HeaderMap,
    ApiJson(req): ApiJson<SetNotifications>,
) -> ApiResult<Json<Notifications>> {
    if !auth.is_silicon() {
        return Err(ApiError::forbidden(
            "Ring notifies silicons through Ting; carbons get push notifications.",
        ));
    }
    let uuid = auth.uuid().to_string();
    if req.enabled {
        // Ring holds no refresh token of an Interface's; the access token it sent will do.
        if auth.session.interface {
            let (token, _) =
                crate::extract::session_token(&headers).ok_or_else(ApiError::unauthenticated)?;
            enable(&app, &uuid, &token).await?;
        } else {
            let access = crate::accounts::fresh_access_token(&app, auth.device_id()).await?;
            enable(&app, &uuid, access.expose()).await?;
        }
    } else {
        let current = status(&app, &uuid).await?.ting.subscription_id;
        let mut last_error = None;
        if let Some(id) = current
            && let Err(error) = revoke(&app, &id).await
        {
            tracing::warn!(error = error.as_str(), "Ting subscription revoke failed");
            last_error = Some(error);
        }
        set_status(&app, &uuid, false, None, last_error.as_deref()).await?;
    }
    Ok(Json(status(&app, &uuid).await?))
}

#[cfg(test)]
mod tests {
    use super::types;

    /// Every type ring-server sends is registered from `deploy/ting-types.json`, with the
    /// two-part name Ting accepts, and that file lists nothing Ring does not send.
    #[test]
    fn types_match_the_registered_catalog() {
        let catalog: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(include_str!("../../../deploy/ting-types.json")).unwrap();
        for name in types::ALL {
            let (app, id) = name.split_once('.').unwrap();
            assert_eq!(app, "ring", "{name}");
            assert!(
                !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric()),
                "{name} is not ring.<letters and digits>"
            );
            let spec = &catalog[name];
            assert!(
                spec["description"].as_str().is_some_and(|d| !d.is_empty()),
                "{name}"
            );
            assert!(spec["schema"].is_object(), "{name}");
        }
        let mut listed: Vec<&str> = catalog.keys().map(String::as_str).collect();
        let mut sent = types::ALL.to_vec();
        listed.sort_unstable();
        sent.sort_unstable();
        assert_eq!(listed, sent);
    }
}
