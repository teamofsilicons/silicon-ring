//! `Idempotency-Key` for call creation, invites, messages and voicemail: a retry with the same
//! key and body within 24 h returns the original response; a different body is a conflict.
//!
//! Whoever writes the key's row runs the request, and its `created_at` says which run it belongs
//! to: one that took too long and lost the key to another cannot store its answer over that one's.

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tracing::Instrument;

use crate::app::AppState;
use crate::db::{Conn, Result, exec, maybe, row};
use crate::error::ApiError;
use crate::extract::{authenticate_any, session_token};
use crate::util::{now_ms, sha256_hex};

const MAX_BODY: usize = 1024 * 1024;
const RETENTION_MS: i64 = 24 * 3600 * 1000;
/// An in-flight marker older than this belongs to a request that never finished.
const ABANDONED_MS: i64 = 2 * 60 * 1000;
/// A longer scope is kept as its hash: the path is the client's, and an index takes about 2700 bytes.
const MAX_SCOPE: usize = 1000;

/// What a request finds under its key.
#[derive(Debug, PartialEq)]
enum Found {
    /// Nothing. The request runs, and gives this number back with its answer.
    Mine(i64),
    /// The same request, still running.
    Running,
    /// The same request, answered.
    Answered(i64, Vec<u8>),
    /// Another request.
    Other,
}

/// Starts with the account, whose deletion deletes these too.
fn scope(uuid: &str, method: &str, path: &str, key: &str) -> String {
    let scope = format!("{uuid}:{method}:{path}:{key}");
    if scope.len() <= MAX_SCOPE {
        scope
    } else {
        format!("{uuid}:{}", sha256_hex(scope.as_bytes()))
    }
}

/// Takes the key for one request, or says what is there.
async fn claim(conn: &mut Conn, scope: &str, hash: &str, now: i64) -> Result<Found> {
    loop {
        let mine: Option<i64> = maybe!(
            conn,
            "INSERT INTO idempotency (scope, request_hash, created_at) VALUES ($1, $2, $3)
             ON CONFLICT (scope) DO UPDATE SET request_hash = excluded.request_hash, status = NULL, body = NULL, created_at = excluded.created_at
             WHERE idempotency.created_at < $4 OR (idempotency.status IS NULL AND idempotency.created_at < $5)
             RETURNING created_at",
            scope,
            hash,
            now,
            now - RETENTION_MS,
            now - ABANDONED_MS
        )?;
        if let Some(run) = mine {
            return Ok(Found::Mine(run));
        }
        let stored: Option<(String, Option<i64>, Option<Vec<u8>>)> = row!(
            conn,
            "SELECT request_hash, status, body FROM idempotency WHERE scope = $1",
            scope
        )?;
        return Ok(match stored {
            // It failed in between, which frees the key.
            None => continue,
            Some((stored, _, _)) if stored != hash => Found::Other,
            Some((_, Some(status), Some(body))) => Found::Answered(status, body),
            Some(_) => Found::Running,
        });
    }
}

/// Stores the answer of a run. Failures are not remembered, so the client can retry with the same
/// key.
async fn finish(
    conn: &mut Conn,
    scope: &str,
    run: i64,
    status: StatusCode,
    body: &[u8],
) -> Result<()> {
    if status.is_success() {
        exec!(
            conn,
            "UPDATE idempotency SET status = $3, body = $4 WHERE scope = $1 AND created_at = $2 AND status IS NULL",
            scope,
            run,
            status.as_u16() as i64,
            body
        )?;
    } else {
        exec!(
            conn,
            "DELETE FROM idempotency WHERE scope = $1 AND created_at = $2 AND status IS NULL",
            scope,
            run
        )?;
    }
    Ok(())
}

fn valid_key(key: &str) -> bool {
    (8..=200).contains(&key.len()) && key.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

pub async fn layer(State(app): State<AppState>, request: Request, next: Next) -> Response {
    let Some(key) = request
        .headers()
        .get("idempotency-key")
        .map(|v| v.to_str().map(str::to_string))
    else {
        return next.run(request).await;
    };
    let Some(key) = key.ok().filter(|k| valid_key(k)) else {
        return ApiError::invalid("Idempotency-Key must be 8–200 printable ASCII characters.")
            .into_response();
    };
    // Unauthenticated requests go straight to the handler, which rejects them.
    let Some((token, cookie)) = session_token(request.headers()) else {
        return next.run(request).await;
    };
    let auth = match authenticate_any(&app, request.headers(), &token, cookie).await {
        Ok(auth) => auth,
        // Not known who asks, so not known either whether this is a retry.
        Err(error) if error.status.is_server_error() => return error.into_response(),
        Err(_) => return next.run(request).await,
    };
    let (parts, body) = request.into_parts();
    let Ok(bytes) = to_bytes(body, MAX_BODY).await else {
        return ApiError::invalid("The request body is too large.").into_response();
    };
    let scope = scope(
        &auth.account.uuid,
        parts.method.as_str(),
        parts.uri.path(),
        &key,
    );
    let hash = sha256_hex(
        &[
            parts.method.as_str().as_bytes(),
            b" ",
            parts.uri.path().as_bytes(),
            b"\n",
            &bytes,
        ]
        .concat(),
    );
    let found = async {
        let mut conn = app.db.conn().await?;
        claim(&mut conn, &scope, &hash, now_ms()).await
    };
    let run = match found.await {
        Ok(Found::Mine(run)) => run,
        Ok(Found::Running) => {
            return ApiError::conflict(
                "A request with this Idempotency-Key is still being processed.",
            )
            .retryable()
            .into_response();
        }
        Ok(Found::Answered(status, body)) => {
            let mut response = Response::new(Body::from(body));
            *response.status_mut() = StatusCode::from_u16(status as u16).unwrap_or(StatusCode::OK);
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            response
                .headers_mut()
                .insert("idempotent-replayed", HeaderValue::from_static("true"));
            return response;
        }
        Ok(Found::Other) => {
            return ApiError::new(
                StatusCode::CONFLICT,
                ring_proto::codes::IDEMPOTENCY_CONFLICT,
                "This Idempotency-Key was used with a different request.",
            )
            .hint("Use a new key for a new request.")
            .into_response();
        }
        Err(error) => return ApiError::from(error).into_response(),
    };

    // Goes on when the client hangs up: its retry has to find this answer.
    let app2 = app.clone();
    let work = async move {
        let response = next
            .run(Request::from_parts(parts, Body::from(bytes)))
            .await;
        let (parts, body) = response.into_parts();
        let body = to_bytes(body, 16 * MAX_BODY).await.unwrap_or_default();
        let stored = async {
            let mut conn = app2.db.conn().await?;
            finish(&mut conn, &scope, run, parts.status, &body).await
        };
        if let Err(error) = stored.await {
            tracing::error!(%error, "could not store idempotent response");
        }
        Response::from_parts(parts, Body::from(body))
    };
    match app.tasks.spawn(work.in_current_span()).await {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(%error, "a request with an Idempotency-Key broke off");
            ApiError::internal().into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::testing::database;

    #[test]
    fn a_long_path_fits_the_index_and_keeps_its_account() {
        let short = scope("a", "POST", "/v1/calls", "key-0001");
        assert_eq!(short, "a:POST:/v1/calls:key-0001");
        let path = format!("/v1/calls/{}/invite", "x".repeat(5000));
        let long = scope("a", "POST", &path, "key-0001");
        assert!(long.len() < 100 && long.starts_with("a:"));
        assert_ne!(long, scope("a", "POST", &path, "key-0002"));
    }

    #[tokio::test]
    async fn only_one_of_many_runs() {
        let Some(test) = database().await else { return };
        let mut tries = tokio::task::JoinSet::new();
        for _ in 0..12 {
            let db = test.db.clone();
            tries.spawn(async move {
                let mut conn = db.conn().await.unwrap();
                claim(&mut conn, "a:k", "h", 1_000).await.unwrap()
            });
        }
        let found = tries.join_all().await;
        let mine = found.iter().filter(|f| **f == Found::Mine(1_000)).count();
        let running = found.iter().filter(|f| **f == Found::Running).count();
        assert_eq!((mine, running), (1, 11));
        test.remove().await;
    }

    #[tokio::test]
    async fn an_answer_is_kept_and_a_failure_is_not() {
        let Some(test) = database().await else { return };
        let mut c = test.db.conn().await.unwrap();
        assert_eq!(claim(&mut c, "a:k", "h", 1).await.unwrap(), Found::Mine(1));
        finish(&mut c, "a:k", 1, StatusCode::CONFLICT, b"no")
            .await
            .unwrap();
        assert_eq!(claim(&mut c, "a:k", "h", 2).await.unwrap(), Found::Mine(2));
        finish(&mut c, "a:k", 2, StatusCode::CREATED, b"yes")
            .await
            .unwrap();
        let answered = Found::Answered(201, b"yes".to_vec());
        assert_eq!(claim(&mut c, "a:k", "h", 3).await.unwrap(), answered);
        assert_eq!(claim(&mut c, "a:k", "x", 3).await.unwrap(), Found::Other);
        let later = 3 + RETENTION_MS;
        assert_eq!(
            claim(&mut c, "a:k", "x", later).await.unwrap(),
            Found::Mine(later)
        );
        drop(c);
        test.remove().await;
    }

    #[tokio::test]
    async fn a_run_that_never_finished_is_replaced_after_two_minutes() {
        let Some(test) = database().await else { return };
        let mut c = test.db.conn().await.unwrap();
        assert_eq!(claim(&mut c, "a:k", "h", 1).await.unwrap(), Found::Mine(1));
        let still = ABANDONED_MS + 1;
        assert_eq!(
            claim(&mut c, "a:k", "h", still).await.unwrap(),
            Found::Running
        );
        let over = ABANDONED_MS + 2;
        assert_eq!(
            claim(&mut c, "a:k", "h", over).await.unwrap(),
            Found::Mine(over)
        );
        // The first one was only slow. Its answer changes nothing any more, good or bad.
        for status in [StatusCode::OK, StatusCode::CONFLICT] {
            finish(&mut c, "a:k", 1, status, b"late").await.unwrap();
            assert_eq!(
                claim(&mut c, "a:k", "h", over).await.unwrap(),
                Found::Running
            );
        }
        drop(c);
        test.remove().await;
    }
}
