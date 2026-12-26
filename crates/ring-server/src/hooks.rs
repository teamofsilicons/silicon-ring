//! Inbound webhooks: Silicon Accounts (HMAC-signed) and LiveKit (JWT-signed, on the internal port).
//!
//! An event counts as handled once its work is stored. When that fails the sender gets an error and
//! delivers it again, so handling one twice must do no harm.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use silicon_accounts_client::{
    DEFAULT_WEBHOOK_TOLERANCE, SIGNATURE_HEADER, TIMESTAMP_HEADER, WebhookPayload,
    verify_and_parse_webhook,
};

use crate::accounts;
use crate::app::AppState;
use crate::calls::engine;
use crate::db::{Conn, Result, exec, value};
use crate::deletion::{self, Initiator};
use crate::error::{ApiError, ApiResult};
use crate::sessions;
use crate::util::now_ms;

/// Whether an event was handled already (retries and replays reuse its id).
async fn handled(app: &AppState, event: &str) -> Result<bool> {
    let mut conn = app.db.conn().await?;
    value!(
        conn,
        "SELECT EXISTS (SELECT 1 FROM webhook_events WHERE event_id = $1)",
        event
    )
}

/// Records that an event is handled; false when it already was. `event` is `<source>:<its id>`.
async fn mark(conn: &mut Conn, event: &str) -> Result<bool> {
    let marked = exec!(
        conn,
        "INSERT INTO webhook_events (event_id, source, received_at) VALUES ($1, split_part($1, ':', 1), $2) ON CONFLICT DO NOTHING",
        event,
        now_ms()
    )?;
    Ok(marked == 1)
}

pub async fn accounts_webhook(
    State(app): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(secret) = app.config.accounts_webhook_secret.clone() else {
        return ApiError::not_found("Route").into_response();
    };
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    };
    let event = match verify_and_parse_webhook(
        &secret,
        &header(TIMESTAMP_HEADER),
        &header(SIGNATURE_HEADER),
        &body,
        DEFAULT_WEBHOOK_TOLERANCE,
    ) {
        Ok(event) => event,
        Err(error) => {
            tracing::warn!(%error, "rejected an Accounts webhook");
            return ApiError::new(
                StatusCode::UNAUTHORIZED,
                ring_proto::codes::UNAUTHENTICATED,
                "Invalid webhook signature.",
            )
            .into_response();
        }
    };
    if event
        .app_id
        .as_deref()
        .is_some_and(|a| a != app.accounts.app_id())
    {
        return ApiError::forbidden("This webhook is for another app.").into_response();
    }
    let id = format!("accounts:{}", event.event_id);
    let event_type = event.event_type.clone();
    // Accounts waits ten seconds. What takes longer goes on, and the next delivery finds it done.
    let app2 = app.clone();
    let work = async move {
        let occurred = event
            .occurred_at
            .map(|t| (t.unix_timestamp_nanos() / 1_000_000) as i64);
        accounts_event(&app2, &id, event.payload, occurred).await
    };
    match app.tasks.spawn(work).await {
        Ok(Ok(())) => {
            tracing::info!(event_type = event_type.as_str(), "Accounts webhook");
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Err(error)) => {
            tracing::error!(error = %error.message, event_type = event_type.as_str(), "an Accounts webhook failed");
            error.into_response()
        }
        Err(error) => {
            tracing::error!(%error, "an Accounts webhook broke off");
            ApiError::internal().into_response()
        }
    }
}

async fn accounts_event(
    app: &AppState,
    id: &str,
    payload: WebhookPayload,
    occurred: Option<i64>,
) -> ApiResult<()> {
    if handled(app, id).await? {
        return Ok(());
    }
    match payload {
        WebhookPayload::AccountIdChanged(e) => {
            let new_id = e.new_id.trim().to_ascii_lowercase();
            changed(app, id, &e.uuid, Some(new_id).filter(|id| !id.is_empty())).await?;
        }
        WebhookPayload::AccountUpdated(e) => changed(app, id, &e.uuid, None).await?,
        WebhookPayload::MembershipSignedOut(e) => {
            // One sign-in ended (Ring revoking a single device sends this too), so check each
            // session instead of signing the account out everywhere.
            sessions::revoke_ended_sign_ins(app, &e.uuid, occurred).await?;
            let mut conn = app.db.conn().await?;
            mark(&mut conn, id).await?;
        }
        WebhookPayload::MembershipAccessRemoved(e) => {
            sessions::revoke_account(app, &e.uuid, "accounts_access_removed", occurred).await?;
            let mut conn = app.db.conn().await?;
            let gone = sessions::live_for_account(&mut conn, &e.uuid)
                .await?
                .is_empty();
            drop(conn);
            // A silicon's representative too, which speaks without a device.
            if gone {
                engine::withdraw(app, &e.uuid).await?;
            }
            let mut tx = app.db.begin().await?;
            // Unless they came back since: this may be a late delivery.
            exec!(
                tx,
                "UPDATE accounts SET on_ring = FALSE WHERE uuid = $1
                   AND NOT EXISTS (SELECT 1 FROM sessions WHERE account_uuid = $1 AND revoked_at IS NULL)",
                &e.uuid
            )?;
            mark(&mut tx, id).await?;
            tx.commit().await?;
        }
        WebhookPayload::AccountDeleted(e) => {
            // The same deletion as DELETE /v1/me. The event is marked handled in the transaction
            // that queues it, so it is never lost; Accounts has already ended the sign-ins.
            let mut tx = app.db.begin().await?;
            if !mark(&mut tx, id).await? {
                return Ok(());
            }
            deletion::enqueue(&mut tx, &e.uuid, Initiator::Accounts).await?;
            tx.commit().await?;
            // A failure is retried by the timer.
            let app2 = app.clone();
            app.tasks.spawn(async move {
                let _ = deletion::attempt(&app2, &e.uuid).await;
            });
        }
        _ => {
            let mut conn = app.db.conn().await?;
            mark(&mut conn, id).await?;
        }
    }
    Ok(())
}

/// An account's profile (or id) changed. It is read again now, and whenever it is needed next if
/// that fails.
async fn changed(app: &AppState, event: &str, uuid: &str, new_id: Option<String>) -> Result<()> {
    let mut tx = app.db.begin().await?;
    if !mark(&mut tx, event).await? {
        return Ok(());
    }
    exec!(
        tx,
        "UPDATE accounts SET id = COALESCE($2, id), profile_checked_at = 0, updated_at = $3 WHERE uuid = $1",
        uuid,
        new_id,
        now_ms()
    )?;
    tx.commit().await?;
    let (app2, uuid) = (app.clone(), uuid.to_string());
    app.tasks.spawn(async move {
        accounts::refresh_profile(&app2, &uuid).await;
    });
    Ok(())
}

pub async fn livekit_webhook(
    State(app): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let authorization = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Ok(body) = std::str::from_utf8(&body) else {
        return ApiError::invalid("Body is not UTF-8.").into_response();
    };
    let event = match app.livekit.verify_webhook(body, authorization) {
        Ok(event) => event,
        Err(error) => {
            tracing::warn!(%error, "rejected a LiveKit webhook");
            return ApiError::unauthenticated().into_response();
        }
    };
    match livekit_event(&app, event).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(error) => {
            tracing::warn!(error = %error.message, "a LiveKit webhook failed; LiveKit sends it again");
            error.into_response()
        }
    }
}

async fn livekit_event(app: &AppState, event: crate::livekit::WebhookEvent) -> ApiResult<()> {
    let id = (!event.id.is_empty()).then(|| format!("livekit:{}", event.id));
    if let Some(id) = &id
        && handled(app, id).await?
    {
        return Ok(());
    }
    if let Some(identity) = event.identity.as_deref() {
        let done = match event.event.as_str() {
            "participant_joined" => engine::media_joined(app, &event.room, identity).await,
            "participant_left" | "participant_connection_aborted" => {
                engine::media_left(app, &event.room, identity).await
            }
            "track_published" if event.camera => {
                engine::camera_published(app, &event.room, identity).await
            }
            _ => Ok(()),
        };
        match done {
            // Sending it again would not help.
            Err(error) if !error.status.is_server_error() => {
                tracing::debug!(error = %error.message, "a LiveKit event that changes nothing");
            }
            done => done?,
        }
    }
    if let Some(id) = &id {
        let mut conn = app.db.conn().await?;
        mark(&mut conn, id).await?;
    }
    Ok(())
}
