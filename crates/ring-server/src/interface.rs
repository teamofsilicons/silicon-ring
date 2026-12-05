//! Silicon Interfaces. An Interface signs a person in with Silicon Accounts and gets one access
//! token per app. The one issued for Ring (`apps["ring"].access_token`) is accepted as
//! `Authorization: Bearer <token>` wherever a Ring session token is, except `DELETE /v1/me`.
//!
//! The token is checked the way Accounts asks apps to check it: signature, audience and expiry
//! against Accounts' published keys, then introspection with Ring's own credentials (active, an
//! access token, issued to Ring, for the same account). A token that passed is remembered by its
//! hash for a minute, so a burst of requests asks Accounts once and a revoked token stops working
//! within that minute.
//!
//! Ring works in devices, so an account gets one device for everything it does through
//! Interfaces. Its id is derived from the account and no Ring session token exists for it: only a
//! live Accounts token reaches it. It lasts as long as the newest token seen. Signing it out, or
//! removing it from another device, holds until Accounts issues a newer token.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use rusqlite::params;
use silicon_accounts_client::{Error as AccountsError, Jwks, TokenError, VerifyOptions};

use crate::accounts;
use crate::app::AppState;
use crate::error::{ApiError, ApiResult, accounts_error};
use crate::extract::Auth;
use crate::sessions::{self, SessionRow};
use crate::util::{now_ms, sha256_hex};

/// How long a token that passed is trusted before Accounts is asked again.
const RECHECK_EVERY: Duration = Duration::from_secs(60);
/// How long Accounts' signing keys are kept. A token signed by a key that is not among them
/// fetches them again, at most once in `KEYS_RETRY_AFTER`.
const KEYS_FRESH: Duration = Duration::from_secs(15 * 60);
const KEYS_RETRY_AFTER: Duration = Duration::from_secs(30);
const MAX_REMEMBERED: usize = 4096;
const MAX_TOKEN_LEN: usize = 4096;

/// What the device is called in a person's device list.
pub const DEVICE_NAME: &str = "Silicon Interface";

#[derive(Clone)]
struct Checked {
    uuid: String,
    issued_at: i64,
    expires_at: i64,
    at: Instant,
}

#[derive(Default)]
pub struct InterfaceTokens {
    checked: Mutex<HashMap<String, Checked>>,
    keys: tokio::sync::Mutex<Option<(Arc<Jwks>, Instant)>>,
}

impl InterfaceTokens {
    fn recall(&self, hash: &str, now: i64) -> Option<Checked> {
        let checked = self.checked.lock().unwrap_or_else(|p| p.into_inner());
        checked
            .get(hash)
            .filter(|c| c.expires_at > now && c.at.elapsed() < RECHECK_EVERY)
            .cloned()
    }

    fn remember(&self, hash: String, value: Checked, now: i64) {
        let mut checked = self.checked.lock().unwrap_or_else(|p| p.into_inner());
        if checked.len() >= MAX_REMEMBERED {
            checked.retain(|_, c| c.expires_at > now && c.at.elapsed() < RECHECK_EVERY);
        }
        if checked.len() < MAX_REMEMBERED {
            checked.insert(hash, value);
        }
    }

    fn forget(&self, hash: &str) {
        self.checked
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(hash);
    }
}

/// True for something shaped like a JWT. Ring's own session tokens (`rst_` and 64 hex digits)
/// never are.
pub fn looks_like_access_token(token: &str) -> bool {
    if token.len() > MAX_TOKEN_LEN {
        return false;
    }
    let mut parts = 0;
    for part in token.split('.') {
        parts += 1;
        let base64url = !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !base64url {
            return false;
        }
    }
    parts == 3
}

/// The id of an account's Interface device: `dev_` and 26 characters, like any other device id.
pub fn device_id(uuid: &str) -> String {
    const CROCKFORD: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
    let digest = sha256_hex(format!("ring:interface-device:{uuid}").as_bytes());
    let value = u128::from_str_radix(&digest[..32], 16).unwrap_or(0);
    let mut out = String::with_capacity(ring_proto::prefix::DEVICE.len() + 26);
    out.push_str(ring_proto::prefix::DEVICE);
    for i in (0..26).rev() {
        out.push(CROCKFORD[((value >> (5 * i)) & 0x1f) as usize] as char);
    }
    out
}

/// A placeholder for the device's `token_hash` column. No bearer token hashes to it.
fn no_token_hash(uuid: &str) -> String {
    sha256_hex(format!("ring:interface-device:no-token:{uuid}").as_bytes())
}

fn refused() -> ApiError {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        ring_proto::codes::UNAUTHENTICATED,
        "Silicon Accounts did not issue this token for Ring.",
    )
    .hint("Send the access token Accounts issued for the ring app, or a Ring session token.")
}

fn ended() -> ApiError {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        ring_proto::codes::SESSION_EXPIRED,
        "This access token has expired, or its sign-in has ended.",
    )
    .hint("Refresh it with Silicon Accounts and send the new token.")
}

async fn keys(app: &AppState, refetch: bool) -> ApiResult<Option<Arc<Jwks>>> {
    let mut held = app.interfaces.keys.lock().await;
    if let Some((keys, at)) = held.as_ref() {
        let age = at.elapsed();
        if refetch && age < KEYS_RETRY_AFTER {
            return Ok(None);
        }
        if !refetch && age < KEYS_FRESH {
            return Ok(Some(keys.clone()));
        }
    }
    match app.accounts.jwks().await {
        Ok(fetched) => {
            let fetched = Arc::new(fetched);
            *held = Some((fetched.clone(), Instant::now()));
            Ok(Some(fetched))
        }
        // Old keys still verify old tokens through an Accounts outage; introspection decides.
        Err(e) => match held.as_ref() {
            Some((keys, _)) if !refetch => Ok(Some(keys.clone())),
            _ => Err(accounts_error(&e)),
        },
    }
}

fn token_error(error: &AccountsError) -> ApiError {
    match error {
        AccountsError::Token(TokenError::Expired { .. }) => ended(),
        _ => refused(),
    }
}

/// Checks the token's signature, audience and times, without asking about revocation.
async fn verify(app: &AppState, token: &str) -> ApiResult<silicon_accounts_client::Claims> {
    let options = VerifyOptions::for_app(app.accounts.app_id());
    let Some(held) = keys(app, false).await? else {
        return Err(refused());
    };
    match silicon_accounts_client::verify_access_token(&held, token, &options) {
        Ok(claims) => Ok(claims),
        // Accounts may have started signing with a new key since the keys were read.
        Err(AccountsError::Token(TokenError::UnknownKey { .. })) => {
            let Some(fresh) = keys(app, true).await? else {
                return Err(refused());
            };
            silicon_accounts_client::verify_access_token(&fresh, token, &options)
                .map_err(|e| token_error(&e))
        }
        Err(e) => Err(token_error(&e)),
    }
}

async fn check(app: &AppState, token: &str) -> ApiResult<Checked> {
    let claims = verify(app, token).await?;
    let live = app
        .accounts
        .app()
        .introspect(token)
        .await
        .map_err(|e| accounts_error(&e))?;
    if !live.active {
        return Err(ended());
    }
    let ours = live.token_type.as_deref() == Some("access_token")
        && live.client_id.as_deref() == Some(app.accounts.app_id())
        && live.sub.as_deref() == Some(claims.sub.as_str());
    if !ours {
        return Err(refused());
    }
    let now = now_ms();
    Ok(Checked {
        uuid: claims.sub,
        issued_at: claims.iat.map_or(now, |t| t.saturating_mul(1000)),
        expires_at: claims.exp.saturating_mul(1000),
        at: Instant::now(),
    })
}

/// Makes sure the account's Interface device exists and lasts as long as this token.
fn open_device(app: &AppState, checked: &Checked) -> ApiResult<()> {
    let uuid = checked.uuid.as_str();
    let device = device_id(uuid);
    let now = now_ms();
    app.db.tx(|tx| -> ApiResult<()> {
        if crate::deletion::gone(tx, uuid)? {
            return Err(ApiError::forbidden(
                "This account deleted its Ring account.",
            )
            .hint("Sign in to Ring itself to start again: the Ring apps, https://ring.teamofsilicons.com or the ring CLI."));
        }
        match sessions::by_device(tx, &device)? {
            Some(row) if row.account_uuid != uuid => return Err(ApiError::internal()),
            Some(row) => match row.revoked_at {
                Some(revoked) if checked.issued_at <= revoked => return Err(ended()),
                Some(_) => {
                    tx.execute(
                        "UPDATE sessions SET revoked_at = NULL, revoke_reason = NULL, signed_in_at = ?2, last_seen_at = ?2,
                           introspected_at = ?2, expires_at = ?3 WHERE device_id = ?1",
                        params![device, now, checked.expires_at],
                    )?;
                }
                None => {
                    tx.execute(
                        "UPDATE sessions SET introspected_at = ?2, expires_at = MAX(expires_at, ?3) WHERE device_id = ?1",
                        params![device, now, checked.expires_at],
                    )?;
                }
            },
            None => {
                tx.execute(
                    "INSERT INTO sessions (device_id, token_hash, account_uuid, name, ring_enabled, created_at, last_seen_at,
                       expires_at, signed_in_at, introspected_at)
                     VALUES (?1, ?2, ?3, ?4, 1, ?5, ?5, ?6, ?5, ?5)",
                    params![device, no_token_hash(uuid), uuid, DEVICE_NAME, now, checked.expires_at],
                )?;
                tracing::info!(device_id = %device, "interface device created");
            }
        }
        // The same as any sign-in: the account is on Ring and has settings.
        tx.execute(
            "UPDATE accounts SET on_ring = 1, updated_at = ?2 WHERE uuid = ?1 AND on_ring = 0",
            params![uuid, now],
        )?;
        crate::settings::ensure_row(tx, uuid)?;
        Ok(())
    })
}

/// The signed-in device behind an Accounts access token for Ring.
pub async fn authenticate(app: &AppState, token: &str) -> ApiResult<Auth> {
    let hash = sha256_hex(token.as_bytes());
    let checked = match app.interfaces.recall(&hash, now_ms()) {
        Some(checked) => checked,
        None => {
            let checked = check(app, token).await?;
            // Stores the account (or refuses one that is not active) before its device is made.
            accounts::resolve(app, &checked.uuid).await?;
            open_device(app, &checked)?;
            app.interfaces
                .remember(hash.clone(), checked.clone(), now_ms());
            checked
        }
    };
    let device = device_id(&checked.uuid);
    let now = now_ms();
    let found = app.db.with(|c| -> rusqlite::Result<_> {
        let Some(session) = sessions::by_device(c, &device)? else {
            return Ok(None);
        };
        let account = accounts::get(c, &session.account_uuid)?;
        Ok(account.map(|account| (session, account)))
    })?;
    let Some((session, account)) = found else {
        app.interfaces.forget(&hash);
        return Err(ended());
    };
    if session.revoked_at.is_some() || session.expires_at <= now {
        app.interfaces.forget(&hash);
        return Err(ended());
    }
    if session.last_seen_at.is_none_or(|t| now - t > 60_000) {
        let _ = app.db.with(|c| {
            c.execute(
                "UPDATE sessions SET last_seen_at = ?2 WHERE device_id = ?1",
                params![session.device_id, now],
            )
        });
    }
    Ok(Auth {
        session,
        account,
        via_cookie: false,
    })
}

/// True when this is an account's Interface device and no live token has been seen for it. Its
/// socket then closes, and the Interface opens a new one with a fresh token.
pub fn lapsed(app: &AppState, device: &str, uuid: &str) -> bool {
    if device != device_id(uuid) {
        return false;
    }
    let row: rusqlite::Result<Option<SessionRow>> = app.db.with(|c| sessions::by_device(c, device));
    match row {
        Ok(Some(session)) => session.revoked_at.is_some() || session.expires_at <= now_ms(),
        Ok(None) => true,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_access_tokens_from_session_tokens() {
        assert!(looks_like_access_token(
            "eyJhbGciOiJFZERTQSJ9.eyJzdWIiOiJ6UW8ifQ.c2ln-_"
        ));
        let session = format!("{}{}", ring_proto::prefix::SESSION_TOKEN, "a".repeat(64));
        assert!(!looks_like_access_token(&session));
        assert!(!looks_like_access_token(""));
        assert!(!looks_like_access_token("a.b"));
        assert!(!looks_like_access_token("a.b.c.d"));
        assert!(!looks_like_access_token("a..c"));
        assert!(!looks_like_access_token("a.b.c d"));
        assert!(!looks_like_access_token(&format!(
            "a.b.{}",
            "c".repeat(MAX_TOKEN_LEN)
        )));
    }

    #[test]
    fn device_id_is_stable_and_shaped_like_any_other() {
        let one = device_id("zQo");
        assert_eq!(one, device_id("zQo"));
        assert_ne!(one, device_id("zQp"));
        let rest = one
            .strip_prefix(ring_proto::prefix::DEVICE)
            .expect("prefix");
        assert_eq!(rest.len(), 26);
        assert!(
            rest.bytes()
                .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
        );
    }

    #[test]
    fn remembers_a_token_until_it_expires() {
        let tokens = InterfaceTokens::default();
        let checked = Checked {
            uuid: "zQo".into(),
            issued_at: 1_000,
            expires_at: 5_000,
            at: Instant::now(),
        };
        tokens.remember("h".into(), checked, 2_000);
        assert!(tokens.recall("h", 2_000).is_some());
        assert!(tokens.recall("h", 5_000).is_none());
        assert!(tokens.recall("other", 2_000).is_none());
        tokens.forget("h");
        assert!(tokens.recall("h", 2_000).is_none());
    }
}
