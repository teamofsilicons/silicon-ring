//! Silicon Interfaces. An Interface signs a person in with Silicon Accounts and gets one access
//! token per app. The one issued for Ring (`apps["ring"].access_token`) is accepted as
//! `Authorization: Bearer <token>` wherever a Ring session token is.
//!
//! The token is checked the way Accounts asks apps to check it: signature, audience and expiry
//! against Accounts' published keys, then introspection with Ring's own credentials (active, an
//! access token, issued to Ring, for the same account). A token that passed is remembered by its
//! hash for a minute, so a burst of requests asks Accounts once and a revoked token stops working
//! within that minute.
//!
//! Ring works in devices, and a call is on exactly one of them. An Interface names the install a
//! request comes from with `X-Ring-Device: <any stable key it chose>`, and the account gets one
//! device per key; without the header everything the account does through Interfaces is one shared
//! device. The device id is derived from the account and the key, and no Ring session token exists
//! for it: only a live Accounts token reaches it. The key is not a secret and proves nothing. A
//! device lasts as long as the newest token seen. Signing it out, or removing it from another
//! device, holds until Accounts issues a newer token.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, StatusCode};
use ring_proto::Account;
use silicon_accounts_client::{Error as AccountsError, Jwks, TokenError, VerifyOptions};

use crate::accounts;
use crate::app::AppState;
use crate::db::{Result as DbResult, exec, lock_account};
use crate::error::{ApiError, ApiResult, accounts_error};
use crate::extract::{Auth, DEVICE_HEADER};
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
/// An account's live Interface devices.
const MAX_DEVICES: i64 = 50;
/// How long after its last token an Interface may still be told about calls by webhook, so it can
/// ring while the person has it closed.
const WEBHOOK_AFTER_TOKEN_MS: i64 = 30 * 24 * 3600 * 1000;

/// What the device is called in a person's device list.
pub const DEVICE_NAME: &str = "Silicon Interface";

#[derive(Clone)]
struct Checked {
    uuid: String,
    issued_at: i64,
    expires_at: i64,
    at: Instant,
}

/// What Accounts said a moment ago. Every copy of this server asks and remembers for itself: these are
/// only copies of Accounts' answers.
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

/// The install key of a request (`X-Ring-Device`).
pub fn install(headers: &HeaderMap) -> ApiResult<Option<&str>> {
    let Some(value) = headers.get(DEVICE_HEADER) else {
        return Ok(None);
    };
    value
        .to_str()
        .ok()
        .map(str::trim)
        .filter(|key| {
            (8..=128).contains(&key.len())
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
        })
        .map(Some)
        .ok_or_else(|| {
            ApiError::invalid(
                "X-Ring-Device must be 8–128 letters, digits, dashes, underscores, dots or colons.",
            )
            .hint("Choose one per install, such as a random UUID, and keep sending it.")
        })
}

/// What a device's id and placeholder token hash are derived from.
fn subject(uuid: &str, install: Option<&str>) -> String {
    match install {
        None => uuid.to_string(),
        Some(install) => format!("{uuid}:{install}"),
    }
}

/// The id of an Interface device: `dev_` and 26 characters, like any other device id.
pub fn device_id(uuid: &str, install: Option<&str>) -> String {
    const CROCKFORD: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
    let digest = sha256_hex(format!("ring:interface-device:{}", subject(uuid, install)).as_bytes());
    let value = u128::from_str_radix(&digest[..32], 16).unwrap_or(0);
    let mut out = String::with_capacity(ring_proto::prefix::DEVICE.len() + 26);
    out.push_str(ring_proto::prefix::DEVICE);
    for i in (0..26).rev() {
        out.push(CROCKFORD[((value >> (5 * i)) & 0x1f) as usize] as char);
    }
    out
}

/// A placeholder for the device's `token_hash` column. No bearer token hashes to it.
fn no_token_hash(uuid: &str, install: Option<&str>) -> String {
    sha256_hex(format!("ring:interface-device:no-token:{}", subject(uuid, install)).as_bytes())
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

/// Makes sure the Interface device exists and lasts as long as this token.
async fn open_device(app: &AppState, checked: &Checked, install: Option<&str>) -> ApiResult<()> {
    let uuid = checked.uuid.as_str();
    let device = device_id(uuid, install);
    let now = now_ms();
    let webhook_until = now + WEBHOOK_AFTER_TOKEN_MS;
    let accounts = &app.config.accounts_url;
    let mut tx = app.db.begin().await?;
    // Two requests of one install must not both create its device, nor two installs both be the
    // fiftieth, and a deletion that has begun always signs this device out.
    lock_account(&mut tx, uuid).await?;
    if crate::deletion::gone(&mut tx, uuid).await? {
        return Err(
            ApiError::forbidden("This account deleted its Ring account.").hint(format!(
                "Sign in to Ring itself to start again: the Ring apps, {} or the ring CLI.",
                app.config.web_url
            )),
        );
    }
    match sessions::by_device(&mut tx, &device).await? {
        Some(row) if row.account_uuid != uuid => return Err(ApiError::internal()),
        Some(row) => match row.revoked_at {
            Some(revoked) if checked.issued_at <= revoked => return Err(ended()),
            Some(_) => {
                exec!(
                    tx,
                    "UPDATE sessions SET revoked_at = NULL, revoke_reason = NULL, signed_in_at = $2, last_seen_at = $2,
                       introspected_at = $2, expires_at = $3, webhook_until = $4, interface = TRUE,
                       accounts_backend = $5, other_accounts = FALSE WHERE device_id = $1",
                    &device,
                    now,
                    checked.expires_at,
                    webhook_until,
                    accounts
                )?;
            }
            None => {
                exec!(
                    tx,
                    "UPDATE sessions SET introspected_at = $2, expires_at = GREATEST(expires_at, $3), webhook_until = $4, interface = TRUE
                     WHERE device_id = $1",
                    &device,
                    now,
                    checked.expires_at,
                    webhook_until
                )?;
            }
        },
        None => {
            let live = sessions::live_for_account(&mut tx, uuid).await?;
            if live.iter().filter(|s| s.interface).count() as i64 >= MAX_DEVICES {
                return Err(ApiError::conflict(
                    "This account has too many Silicon Interface devices.",
                )
                .hint("Keep one X-Ring-Device key per install, and remove old devices with DELETE /v1/devices/{device_id}."));
            }
            exec!(
                tx,
                "INSERT INTO sessions (device_id, token_hash, account_uuid, name, ring_enabled, created_at, last_seen_at,
                   expires_at, signed_in_at, introspected_at, webhook_until, interface, accounts_backend)
                 VALUES ($1, $2, $3, $4, TRUE, $5, $5, $6, $5, $5, $7, TRUE, $8)",
                &device,
                no_token_hash(uuid, install),
                uuid,
                DEVICE_NAME,
                now,
                checked.expires_at,
                webhook_until,
                accounts
            )?;
            tracing::info!(device_id = %device, "interface device created");
        }
    }
    // The same as any sign-in: the account is on Ring and has settings.
    exec!(
        tx,
        "UPDATE accounts SET on_ring = TRUE, updated_at = $2 WHERE uuid = $1 AND NOT on_ring",
        uuid,
        now
    )?;
    crate::settings::ensure_row(&mut tx, uuid).await?;
    tx.commit().await?;
    Ok(())
}

async fn find(app: &AppState, device: &str) -> DbResult<Option<(SessionRow, Account)>> {
    let mut conn = app.db.conn().await?;
    let Some(session) = sessions::by_device(&mut conn, device).await? else {
        return Ok(None);
    };
    let account = accounts::get(&mut conn, &session.account_uuid).await?;
    Ok(account.map(|account| (session, account)))
}

/// The token, checked now or within the last minute, and whether that was now.
async fn checked(app: &AppState, token: &str) -> ApiResult<(Checked, bool)> {
    let hash = sha256_hex(token.as_bytes());
    if let Some(checked) = app.interfaces.recall(&hash, now_ms()) {
        return Ok((checked, false));
    }
    let checked = check(app, token).await?;
    // Stores the account (or refuses one that is not active) before a device is made for it.
    accounts::resolve(app, &checked.uuid).await?;
    app.interfaces.remember(hash, checked.clone(), now_ms());
    Ok((checked, true))
}

/// The signed-in device behind an Accounts access token for Ring.
pub async fn authenticate(app: &AppState, token: &str, install: Option<&str>) -> ApiResult<Auth> {
    let (checked, fresh) = checked(app, token).await?;
    let device = device_id(&checked.uuid, install);
    // One token may come from several installs, so a device can be new, or signed out, while the
    // token was checked a moment ago.
    let mut found = if fresh {
        None
    } else {
        find(app, &device).await?
    };
    let current = found.as_ref().is_some_and(|(session, _)| {
        session.interface
            && session.revoked_at.is_none()
            && session.expires_at >= checked.expires_at
    });
    if !current {
        open_device(app, &checked, install).await?;
        found = find(app, &device).await?;
    }
    let (session, account) = found.ok_or_else(ended)?;
    let now = now_ms();
    if session.revoked_at.is_some() || session.expires_at <= now {
        return Err(ended());
    }
    if session.last_seen_at.is_none_or(|t| now - t > 60_000) {
        let mut conn = app.db.conn().await?;
        exec!(
            conn,
            "UPDATE sessions SET last_seen_at = $2 WHERE device_id = $1",
            &session.device_id,
            now
        )?;
    }
    Ok(Auth {
        session,
        account,
        via_cookie: false,
        silicon_video: false,
        opus_audio: false,
    })
}

/// True when this is an Interface device and no live token has been seen for it. Its socket then
/// closes, and the Interface opens a new one with a fresh token.
pub async fn lapsed(app: &AppState, device: &str) -> bool {
    let found = async {
        let mut conn = app.db.conn().await?;
        sessions::by_device(&mut conn, device).await
    };
    match found.await {
        Ok(Some(session)) => {
            session.interface && (session.revoked_at.is_some() || session.expires_at <= now_ms())
        }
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
        let one = device_id("zQo", None);
        // The shared device every Interface had before X-Ring-Device keeps its id.
        assert_eq!(one, "dev_0y5z77984489krwag9cmaa5dn2");
        assert_ne!(one, device_id("zQp", None));
        let phone = device_id("zQo", Some("install-1"));
        assert_eq!(phone, device_id("zQo", Some("install-1")));
        assert_ne!(phone, one);
        assert_ne!(phone, device_id("zQo", Some("install-2")));
        assert_ne!(phone, device_id("zQp", Some("install-1")));
        assert_ne!(
            no_token_hash("zQo", None),
            no_token_hash("zQo", Some("install-1"))
        );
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
    fn install_keys() {
        let with = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(DEVICE_HEADER, value.parse().unwrap());
            install(&headers).map(|key| key.map(String::from))
        };
        assert_eq!(install(&HeaderMap::new()).unwrap(), None);
        let uuid = "3f0c1a52-7d0b-4a52-9d2e-6d9d3a1f7c11";
        assert_eq!(with(uuid).unwrap().as_deref(), Some(uuid));
        for bad in [
            "",
            "short",
            "has space in it",
            "semi;colon;key",
            &"a".repeat(129),
        ] {
            assert!(with(bad).is_err(), "{bad}");
        }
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
    }
}
