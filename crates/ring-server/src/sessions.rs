//! Ring sessions and devices (one session is one device), sign-in flows and device endpoints.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ring_proto::{
    Account, AccountKind, CarbonLogin, Device, DevicePatch, DeviceRef, DeviceUpdate, Items, Me,
    Platform, PushEnvironment, PushInfo, PushKind, PushRegistration, Session, SiliconLogin,
    endpoints, limits,
};
use serde::{Deserialize, Serialize};
use silicon_accounts_client::{AccountForApp, TokenResponse};
use sqlx::FromRow;

use crate::accounts::{self, Liveness};
use crate::app::{App, AppState};
use crate::db::{self, Conn, Result, exec, maybe, row, rows};
use crate::error::{ApiError, ApiResult};
use crate::extract::{
    ApiJson, ApiQuery, Auth, LOGIN_COOKIE, Peer, SESSION_COOKIE, client_ip, cookie,
};
use crate::util::{
    b64url, b64url_decode, check_len, clean, new_id, new_session_token, now_ms, sha256_hex, time,
};
use crate::{copies, events, ratelimit, realtime};

/// Sessions without an Accounts expiry fall back to the longest Accounts sign-in (900 days).
const DEFAULT_SESSION_MS: i64 = 900 * 24 * 3600 * 1000;
const LOGIN_COOKIE_TTL_MS: i64 = 10 * 60 * 1000;
/// How long a sign-in counts without Accounts confirming it, and how many are asked about in one go.
const CONFIRM_EVERY_MS: i64 = 3600 * 1000;
const CONFIRM_AT_ONCE: i64 = 500;
pub const NATIVE_REDIRECT_URI: &str = "com.teamofsilicons.ring:/auth/callback";
pub const LOOPBACK_REDIRECT_URI: &str = "http://127.0.0.1/auth/callback";

#[derive(Clone, Debug)]
pub struct SessionRow {
    pub device_id: String,
    pub account_uuid: String,
    pub name: Option<String>,
    pub platform: Option<Platform>,
    pub app_version: Option<String>,
    pub ring_enabled: bool,
    pub created_at: i64,
    pub last_seen_at: Option<i64>,
    pub expires_at: i64,
    pub revoked_at: Option<i64>,
    /// A Silicon Interface's device (see `interface`).
    pub interface: bool,
    /// The name an Interface gave itself.
    pub app: Option<String>,
}

impl SessionRow {
    /// The app on this device, as `Device.app` names it.
    pub fn app_name(&self) -> Option<String> {
        if self.interface {
            self.app.clone()
        } else {
            Some(RING_APP.to_string())
        }
    }
}

/// `Device.app` of Ring's own apps. No Interface may call itself this.
const RING_APP: &str = "Ring";

pub fn parse_platform(s: &str) -> Option<Platform> {
    parse(s)
}

#[derive(FromRow)]
struct Stored {
    device_id: String,
    account_uuid: String,
    name: Option<String>,
    platform: Option<String>,
    app_version: Option<String>,
    ring_enabled: bool,
    created_at: i64,
    last_seen_at: Option<i64>,
    expires_at: i64,
    revoked_at: Option<i64>,
    interface: bool,
    app: Option<String>,
    other_accounts: bool,
}

impl From<Stored> for SessionRow {
    fn from(r: Stored) -> SessionRow {
        SessionRow {
            device_id: r.device_id,
            account_uuid: r.account_uuid,
            name: r.name,
            platform: r.platform.as_deref().and_then(parse_platform),
            app_version: r.app_version,
            ring_enabled: r.ring_enabled,
            created_at: r.created_at,
            last_seen_at: r.last_seen_at,
            expires_at: r.expires_at,
            // A sign-in with another Accounts counts as ended before any sign-in with this one.
            revoked_at: if r.other_accounts {
                Some(0)
            } else {
                r.revoked_at
            },
            interface: r.interface,
            app: r.app,
        }
    }
}

/// `SELECT` for `Stored`, followed by what comes after `WHERE`.
macro_rules! select_session {
    ($wanted:literal) => {
        concat!(
            "SELECT s.device_id, s.account_uuid, s.name, s.platform, s.app_version, s.ring_enabled, s.created_at, s.last_seen_at, \
               s.expires_at, s.revoked_at, s.interface, s.app, s.other_accounts FROM sessions s WHERE ",
            $wanted
        )
    };
}

/// A session still in use: not revoked, from the Accounts this server uses, and either not expired or
/// an Interface's that asked to be told about calls by webhook. `$2` is now.
macro_rules! live {
    () => {
        "s.revoked_at IS NULL AND NOT s.other_accounts AND (s.expires_at > $2 OR (s.webhook_until > $2 \
           AND EXISTS (SELECT 1 FROM push_tokens w WHERE w.device_id = s.device_id AND w.kind = 'webhook')))"
    };
}

/// Sorts the sign-ins by the Accounts that issued them. After this server is pointed at another
/// Accounts, everyone signs in again and no old token goes to the new one. Pointing it back brings
/// the old sign-ins back. Part of `ring-server migrate`.
pub async fn bind_to_accounts(conn: &mut Conn, accounts_url: &str) -> Result<()> {
    let other = exec!(
        conn,
        "UPDATE sessions SET other_accounts = (COALESCE(accounts_backend, $2) != $1)
         WHERE other_accounts != (COALESCE(accounts_backend, $2) != $1)",
        accounts_url,
        endpoints::ACCOUNTS_BACKEND.default
    )?;
    if other > 0 {
        tracing::warn!(
            sessions = other,
            "this server changed Silicon Accounts; only sign-ins with the current one count"
        );
    }
    Ok(())
}

pub async fn by_token_hash(conn: &mut Conn, hash: &str) -> Result<Option<(SessionRow, Account)>> {
    let session: Option<Stored> = row!(conn, select_session!("s.token_hash = $1"), hash)?;
    let Some(session) = session.map(SessionRow::from) else {
        return Ok(None);
    };
    let account = accounts::get(conn, &session.account_uuid)
        .await?
        .unwrap_or_else(|| accounts::placeholder(&session.account_uuid));
    Ok(Some((session, account)))
}

pub async fn by_device(conn: &mut Conn, device_id: &str) -> Result<Option<SessionRow>> {
    let session: Option<Stored> = row!(conn, select_session!("s.device_id = $1"), device_id)?;
    Ok(session.map(SessionRow::from))
}

/// Devices as they are named on a call. Unknown ones are left out.
pub async fn device_refs(conn: &mut Conn, devices: &[&str]) -> Result<HashMap<String, DeviceRef>> {
    if devices.is_empty() {
        return Ok(HashMap::new());
    }
    let found: Vec<Stored> = rows!(conn, select_session!("s.device_id = ANY($1)"), devices)?;
    Ok(found
        .into_iter()
        .map(SessionRow::from)
        .map(|row| {
            let device = DeviceRef {
                device_id: row.device_id.clone(),
                app: row.app_name(),
                platform: row.platform,
                name: row.name,
            };
            (row.device_id, device)
        })
        .collect())
}

/// Live sessions of an account.
pub async fn live_for_account(conn: &mut Conn, uuid: &str) -> Result<Vec<SessionRow>> {
    let found: Vec<Stored> = rows!(
        conn,
        concat!(
            select_session!("s.account_uuid = $1 AND "),
            live!(),
            " ORDER BY s.created_at"
        ),
        uuid,
        now_ms()
    )?;
    Ok(found.into_iter().map(SessionRow::from).collect())
}

pub async fn render_device(
    conn: &mut Conn,
    row: &SessionRow,
    current_device: &str,
) -> Result<Device> {
    let mut devices = render_devices(conn, std::slice::from_ref(row), current_device).await?;
    devices.pop().ok_or(sqlx::Error::RowNotFound)
}

pub async fn render_devices(
    conn: &mut Conn,
    rows: &[SessionRow],
    current_device: &str,
) -> Result<Vec<Device>> {
    let ids: Vec<&str> = rows.iter().map(|r| r.device_id.as_str()).collect();
    let online: HashSet<String> = copies::online(conn, &ids).await?;
    let tokens: Vec<(String, String, Option<String>)> = rows!(
        conn,
        "SELECT device_id, kind, environment FROM push_tokens WHERE device_id = ANY($1) ORDER BY kind",
        &ids
    )?;
    let push = |device_id: &str| {
        tokens
            .iter()
            .filter(|(device, _, _)| device == device_id)
            .filter_map(|(_, kind, environment)| {
                Some(PushInfo {
                    kind: parse(kind)?,
                    environment: environment.as_deref().and_then(parse),
                })
            })
            .collect()
    };
    Ok(rows
        .iter()
        .map(|row| Device {
            device_id: row.device_id.clone(),
            name: row.name.clone(),
            platform: row.platform,
            app_version: row.app_version.clone(),
            app: row.app_name(),
            created_at: time(row.created_at),
            last_seen_at: row.last_seen_at.map(time),
            online: online.contains(&row.device_id),
            ring_enabled: row.ring_enabled,
            current: row.device_id == current_device,
            push: push(&row.device_id),
        })
        .collect())
}

fn parse<T: serde::de::DeserializeOwned>(name: &str) -> Option<T> {
    crate::calls::enum_from(name)
}

/// Creates a session for a fresh Accounts sign-in and returns it with the stored account.
async fn create_session(
    app: &AppState,
    tokens: &TokenResponse,
    account: &AccountForApp,
    platform: Option<Platform>,
    name: Option<String>,
) -> ApiResult<(Session, Account)> {
    let token = new_session_token();
    let device_id = new_id(ring_proto::prefix::DEVICE);
    let now = now_ms();
    let expires_at = tokens
        .refresh_token_expires_at
        .map(|t| (t.unix_timestamp_nanos() / 1_000_000) as i64)
        .unwrap_or(now + DEFAULT_SESSION_MS);
    let refresh = tokens
        .refresh_token
        .as_ref()
        .ok_or_else(|| ApiError::dependency("Silicon Accounts"))?;
    let sealed = accounts::seal_refresh(app, &device_id, refresh.expose());
    let mut tx = app.db.begin().await?;
    db::share_accounts(&mut tx, &[&account.uuid]).await?;
    // Checked under that lock, so a deletion that has begun always signs this session out.
    if crate::deletion::pending(&mut tx, &account.uuid).await? {
        accounts::spawn_revoke(app, refresh.expose().to_string());
        return Err(
            ApiError::conflict("Your Ring account is still being deleted.")
                .hint("Try again in a minute.")
                .retryable(),
        );
    }
    let stored = accounts::upsert_from_login(&mut tx, account).await?;
    exec!(
        tx,
        "INSERT INTO sessions (device_id, token_hash, account_uuid, name, platform, ring_enabled, created_at, last_seen_at,
           expires_at, refresh_sealed, signed_in_at, introspected_at, accounts_backend)
         VALUES ($1, $2, $3, $4, $5, TRUE, $6, $6, $7, $8, $6, $6, $9)",
        &device_id,
        sha256_hex(token.as_bytes()),
        &stored.uuid,
        name,
        platform.map(|p| p.as_str()),
        now,
        expires_at,
        sealed,
        &app.config.accounts_url
    )?;
    crate::settings::ensure_row(&mut tx, &stored.uuid).await?;
    if stored.kind == AccountKind::Silicon {
        exec!(
            tx,
            "INSERT INTO ting_subscriptions (account_uuid, enabled, updated_at) VALUES ($1, TRUE, $2)
             ON CONFLICT (account_uuid) DO UPDATE SET enabled = TRUE, updated_at = excluded.updated_at",
            &stored.uuid,
            now
        )?;
    }
    tx.commit().await?;
    tracing::info!(device_id = %device_id, kind = stored.kind.as_str(), "session created");
    Ok((
        Session {
            session_token: token,
            expires_at: time(expires_at),
            account: stored.clone(),
            device_id,
        },
        stored,
    ))
}

/// Claims a single-use credential by hash before it is sent anywhere, so it is never replayed.
async fn claim_once(app: &App, kind: &str, secret: &str) -> ApiResult<()> {
    let hash = sha256_hex(format!("{kind}:{secret}").as_bytes());
    let mut conn = app.db.conn().await?;
    let inserted = exec!(
        conn,
        "INSERT INTO auth_claims (hash, kind, created_at) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
        hash,
        kind,
        now_ms()
    )?;
    if inserted == 0 {
        return Err(
            ApiError::conflict("This sign-in token was already used.").hint(if kind == "slt" {
                "Mint a new one: silicon-accounts login --app ring -q | ring login --slt-stdin"
            } else {
                "Start the sign-in again."
            }),
        );
    }
    Ok(())
}

fn exchange_error(e: &silicon_accounts_client::Error, slt: bool) -> ApiError {
    if e.is_transport() || matches!(e.status(), Some(429) | Some(500..=599)) {
        tracing::warn!(code = e.code(), "Accounts exchange failed");
        let error = ApiError::dependency("Silicon Accounts");
        return if slt {
            error.hint("Mint a new token and try again; a token is never reused.")
        } else {
            error
        };
    }
    tracing::info!(code = e.code(), "Accounts refused an exchange");
    let error = ApiError::new(
        StatusCode::UNAUTHORIZED,
        ring_proto::codes::UNAUTHENTICATED,
        "Silicon Accounts did not accept this sign-in.",
    );
    if slt {
        error
            .hint("Mint a new token: silicon-accounts login --app ring -q | ring login --slt-stdin")
    } else {
        error.hint("Start the sign-in again.")
    }
}

async fn rate_limit_auth(app: &App, headers: &HeaderMap, peer: Peer) -> ApiResult<()> {
    // Without an address of their own, people would use up each other's attempts.
    let Some(ip) = client_ip(headers, peer.0, &app.config.trusted_proxies) else {
        return Ok(());
    };
    ratelimit::check(app, &format!("auth:{ip}"), 30, Duration::from_secs(60)).await
}

// ---- POST /v1/auth/silicon --------------------------------------------------------------------

pub async fn silicon_login(
    State(app): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    ApiJson(body): ApiJson<SiliconLogin>,
) -> ApiResult<Json<Session>> {
    rate_limit_auth(&app, &headers, peer).await?;
    let slt = body.slt.trim().to_string();
    if slt.is_empty() || slt.len() > 512 {
        return Err(ApiError::invalid("slt is required."));
    }
    let label = clean(body.label);
    if let Some(label) = &label {
        check_len("label", label, limits::DEVICE_NAME)?;
    }
    claim_once(&app, "slt", &slt).await?;
    let tokens = app
        .accounts
        .app()
        .exchange_slt(&slt)
        .await
        .map_err(|e| exchange_error(&e, true))?;
    let account = tokens
        .account
        .clone()
        .ok_or_else(|| ApiError::dependency("Silicon Accounts"))?;
    if account.kind.as_str() != "silicon" {
        if let Some(refresh) = &tokens.refresh_token {
            accounts::spawn_revoke(&app, refresh.expose().to_string());
        }
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            ring_proto::codes::CARBON_USE_APP,
            "The ring CLI is for silicons.",
        )
        .hint(format!(
            "Carbons use the Ring apps or {}.",
            app.config.web_url
        )));
    }
    let (session, stored) = create_session(
        &app,
        &tokens,
        &account,
        Some(Platform::Cli),
        Some(label.unwrap_or_else(|| "ring CLI".into())),
    )
    .await?;
    crate::ting::spawn_register(
        &app,
        stored.uuid.clone(),
        tokens.access_token.expose().to_string(),
    );
    Ok(Json(session))
}

// ---- POST /v1/auth/carbon ---------------------------------------------------------------------

fn allowed_native_redirect(uri: &str) -> bool {
    if uri == NATIVE_REDIRECT_URI {
        return true;
    }
    let Ok(parsed) = url::Url::parse(uri) else {
        return false;
    };
    parsed.scheme() == "http"
        && parsed.host_str() == Some("127.0.0.1")
        && parsed.path() == "/auth/callback"
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && parsed.username().is_empty()
}

pub async fn carbon_login(
    State(app): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    ApiJson(body): ApiJson<CarbonLogin>,
) -> ApiResult<Json<Session>> {
    rate_limit_auth(&app, &headers, peer).await?;
    let code = body.code.trim().to_string();
    if code.is_empty() || code.len() > 512 {
        return Err(ApiError::invalid("code is required."));
    }
    let verifier = body.code_verifier.trim();
    if !(43..=128).contains(&verifier.len()) {
        return Err(ApiError::invalid(
            "code_verifier must be 43–128 characters.",
        ));
    }
    if !allowed_native_redirect(&body.redirect_uri) {
        return Err(
            ApiError::invalid("redirect_uri is not one of Ring's native redirect URIs.").hint(
                format!("Use {NATIVE_REDIRECT_URI} or http://127.0.0.1:<port>/auth/callback."),
            ),
        );
    }
    let label = clean(body.label);
    if let Some(label) = &label {
        check_len("label", label, limits::DEVICE_NAME)?;
    }
    claim_once(&app, "code", &code).await?;
    let tokens = app
        .accounts
        .app()
        .exchange_code(&code, &body.redirect_uri, Some(verifier))
        .await
        .map_err(|e| exchange_error(&e, false))?;
    let account = tokens
        .account
        .clone()
        .ok_or_else(|| ApiError::dependency("Silicon Accounts"))?;
    if account.kind.as_str() != "carbon" {
        if let Some(refresh) = &tokens.refresh_token {
            accounts::spawn_revoke(&app, refresh.expose().to_string());
        }
        return Err(silicon_use_cli());
    }
    let (session, _) = create_session(&app, &tokens, &account, None, label).await?;
    Ok(Json(session))
}

fn silicon_use_cli() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        ring_proto::codes::SILICON_USE_CLI,
        "Silicons use the ring CLI.",
    )
    .hint("silicon-accounts login --app ring -q | ring login --slt-stdin")
}

// ---- web sign-in ------------------------------------------------------------------------------

/// `302 Found` to `location`.
fn found(location: &str) -> Response {
    let mut response = StatusCode::FOUND.into_response();
    if let Ok(value) = HeaderValue::from_str(location) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    response
}

#[derive(Serialize, Deserialize)]
struct LoginCookie {
    s: String,
    v: String,
    n: String,
    e: i64,
}

#[derive(Deserialize)]
pub struct WebStartQuery {
    next: Option<String>,
}

/// Only same-site relative paths are allowed as `next`.
fn safe_next(next: Option<&str>) -> String {
    match next {
        Some(n)
            if n.starts_with('/')
                && !n.starts_with("//")
                && !n.contains('\\')
                && !n.chars().any(char::is_control) =>
        {
            n.to_string()
        }
        _ => "/".to_string(),
    }
}

pub fn cookie_attrs(app: &App, path: &str, max_age: i64) -> String {
    let secure = if app.config.secure { "; Secure" } else { "" };
    format!("Path={path}; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}")
}

pub async fn web_start(
    State(app): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    ApiQuery(q): ApiQuery<WebStartQuery>,
) -> ApiResult<Response> {
    rate_limit_auth(&app, &headers, peer).await?;
    let pkce = silicon_accounts_client::pkce_pair();
    let state = silicon_accounts_client::random_state();
    let payload = LoginCookie {
        s: state.clone(),
        v: pkce.verifier.clone(),
        n: safe_next(q.next.as_deref()),
        e: now_ms() + LOGIN_COOKIE_TTL_MS,
    };
    let sealed = app.sealer.seal(
        &serde_json::to_vec(&payload).unwrap_or_default(),
        b"ring:login",
    );
    let url = app
        .accounts
        .authorize_url(&app.config.web_callback_uri(), &state, &pkce)
        .await;
    let cookie = format!(
        "{LOGIN_COOKIE}={}; {}",
        b64url(&sealed),
        cookie_attrs(&app, "/v1/auth/web", LOGIN_COOKIE_TTL_MS / 1000)
    );
    let mut response = found(&url);
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).map_err(|_| ApiError::internal())?,
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

#[derive(Deserialize)]
pub struct WebCallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

pub async fn web_callback(
    State(app): State<AppState>,
    headers: HeaderMap,
    ApiQuery(q): ApiQuery<WebCallbackQuery>,
) -> Response {
    let clear_login = format!("{LOGIN_COOKIE}=; {}", cookie_attrs(&app, "/v1/auth/web", 0));
    let result = web_callback_inner(&app, &headers, q).await;
    let (location, session_cookie) = match result {
        Ok((session, next)) => {
            let max_age = ((session.expires_at.millis() - now_ms()) / 1000).max(0);
            let cookie = format!(
                "{SESSION_COOKIE}={}; {}",
                session.session_token,
                cookie_attrs(&app, "/", max_age)
            );
            (format!("{}{}", app.config.web_url, next), Some(cookie))
        }
        Err(code) => (format!("{}/?signin_error={code}", app.config.web_url), None),
    };
    let mut response = found(&location);
    let headers = response.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&clear_login) {
        headers.append(header::SET_COOKIE, v);
    }
    if let Some(cookie) = session_cookie
        && let Ok(v) = HeaderValue::from_str(&cookie)
    {
        headers.append(header::SET_COOKIE, v);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn web_callback_inner(
    app: &AppState,
    headers: &HeaderMap,
    q: WebCallbackQuery,
) -> std::result::Result<(Session, String), &'static str> {
    let sealed = cookie(headers, LOGIN_COOKIE)
        .and_then(b64url_decode)
        .ok_or("login_expired")?;
    let login: LoginCookie = app
        .sealer
        .open(&sealed, b"ring:login")
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or("login_expired")?;
    if login.e < now_ms() {
        return Err("login_expired");
    }
    if q.state.as_deref() != Some(login.s.as_str()) {
        return Err("state_mismatch");
    }
    if let Some(error) = q.error {
        return Err(if error == "access_denied" {
            "access_denied"
        } else {
            "signin_failed"
        });
    }
    let code = q
        .code
        .filter(|c| !c.is_empty() && c.len() <= 512)
        .ok_or("signin_failed")?;
    claim_once(app, "code", &code)
        .await
        .map_err(|_| "signin_failed")?;
    let tokens = app
        .accounts
        .app()
        .exchange_code(&code, &app.config.web_callback_uri(), Some(&login.v))
        .await
        .map_err(|e| {
            tracing::info!(code = e.code(), "web sign-in exchange failed");
            if e.is_transport() {
                "dependency_unavailable"
            } else {
                "signin_failed"
            }
        })?;
    let account = tokens.account.clone().ok_or("signin_failed")?;
    if account.kind.as_str() != "carbon" {
        if let Some(refresh) = &tokens.refresh_token {
            accounts::spawn_revoke(app, refresh.expose().to_string());
        }
        return Err("silicon_use_cli");
    }
    let (session, _) = create_session(
        app,
        &tokens,
        &account,
        Some(Platform::Web),
        Some("Web browser".into()),
    )
    .await
    .map_err(|_| "signin_failed")?;
    Ok((session, login.n))
}

// ---- session endpoints ------------------------------------------------------------------------

pub async fn me(State(app): State<AppState>, auth: Auth) -> ApiResult<Json<Me>> {
    let mut conn = app.db.conn().await?;
    let device = render_device(&mut conn, &auth.session, auth.device_id()).await?;
    Ok(Json(Me {
        account: auth.account,
        device,
    }))
}

pub async fn logout(State(app): State<AppState>, auth: Auth) -> ApiResult<Response> {
    revoke_session(&app, auth.device_id(), "signed_out_by_user", true).await?;
    let mut response = StatusCode::NO_CONTENT.into_response();
    if auth.via_cookie {
        let cookie = format!("{SESSION_COOKIE}=; {}", cookie_attrs(&app, "/", 0));
        if let Ok(v) = HeaderValue::from_str(&cookie) {
            response.headers_mut().insert(header::SET_COOKIE, v);
        }
    }
    Ok(response)
}

/// Ends a session: off its call, no more requests, no more pushes, open sockets close. When `revoke_accounts`
/// is set, the device's Accounts sign-in is revoked too.
pub async fn revoke_session(
    app: &AppState,
    device_id: &str,
    reason: &str,
    revoke_accounts: bool,
) -> ApiResult<()> {
    // First, because it is not tried again once the session is over.
    crate::calls::engine::sign_out(app, device_id).await?;
    let mut tx = app.db.begin().await?;
    let sealed: Option<Option<Vec<u8>>> = maybe!(
        tx,
        "SELECT CASE WHEN NOT other_accounts THEN refresh_sealed END FROM sessions
         WHERE device_id = $1 AND revoked_at IS NULL FOR UPDATE",
        device_id
    )?;
    exec!(
        tx,
        "UPDATE sessions SET revoked_at = $2, revoke_reason = $3, refresh_sealed = NULL WHERE device_id = $1 AND revoked_at IS NULL",
        device_id,
        now_ms(),
        reason
    )?;
    exec!(
        tx,
        "DELETE FROM push_tokens WHERE device_id = $1",
        device_id
    )?;
    events::revoke_device(&mut tx, device_id).await?;
    tx.commit().await?;
    tracing::info!(device_id, reason, "session revoked");
    if revoke_accounts
        && let Some(sealed) = sealed.flatten()
        && let Some(refresh) = accounts::open_refresh(app, device_id, &sealed)
    {
        accounts::spawn_revoke(app, refresh);
    }
    Ok(())
}

/// The account's devices that signed in before `signed_in_before` and are not signed out.
async fn signed_in(
    app: &AppState,
    uuid: &str,
    signed_in_before: Option<i64>,
) -> Result<Vec<String>> {
    let mut conn = app.db.conn().await?;
    db::values!(
        conn,
        "SELECT device_id FROM sessions WHERE account_uuid = $1 AND revoked_at IS NULL AND ($2::BIGINT IS NULL OR signed_in_at <= $2)",
        uuid,
        signed_in_before
    )
}

/// Ends every session of an account (Accounts sign-out, access removed, account deleted).
pub async fn revoke_account(
    app: &AppState,
    uuid: &str,
    reason: &str,
    signed_in_before: Option<i64>,
) -> ApiResult<()> {
    for device in signed_in(app, uuid, signed_in_before).await? {
        revoke_session(app, &device, reason, false).await?;
    }
    Ok(())
}

/// `membership.signed_out` reports that one (or every) Accounts sign-in of an account ended, for
/// example when Ring itself revoked one device. Each Ring session is its own sign-in, so only the
/// sessions whose refresh token Accounts now reports inactive are ended.
///
/// Fails when Accounts gave no clear answer about one of them, so that the message comes again.
///
/// Ring holds no refresh token of an Interface's, so it cannot tell whether that sign-in is the one
/// that ended. An Interface therefore has to show a token that Accounts calls live now, and to open its
/// socket again. By webhook it is told nothing more once the token Ring last saw expires, until it does.
pub async fn revoke_ended_sign_ins(
    app: &AppState,
    uuid: &str,
    signed_in_before: Option<i64>,
) -> ApiResult<()> {
    let mut tx = app.db.begin().await?;
    let interfaces: Vec<String> = db::values!(
        tx,
        "UPDATE sessions SET webhook_until = LEAST(webhook_until, expires_at), expires_at = LEAST(expires_at, $2)
         WHERE account_uuid = $1 AND interface AND revoked_at IS NULL RETURNING device_id",
        uuid,
        now_ms()
    )?;
    for device in &interfaces {
        events::revoke_device(&mut tx, device).await?;
    }
    tx.commit().await?;
    let mut unclear = false;
    for device in signed_in(app, uuid, signed_in_before).await? {
        match accounts::session_liveness(app, &device, uuid).await {
            Liveness::Inactive => {
                revoke_session(app, &device, "accounts_signed_out", false).await?
            }
            Liveness::Unknown => unclear = true,
            Liveness::Active | Liveness::NotHeld => {}
        }
    }
    if unclear {
        return Err(ApiError::dependency("Silicon Accounts"));
    }
    Ok(())
}

/// Asks Accounts about the sign-ins it has not confirmed for an hour (`timers::Job::SignIns`), in
/// case its message about one that ended never arrived. Sign-outs normally arrive at once through
/// Accounts' signed webhook, so open sockets do not poll Accounts on their own. Returns when to
/// look again.
pub async fn check_sign_ins(app: &AppState) -> ApiResult<Duration> {
    let mut conn = app.db.conn().await?;
    // In no order, so that a few without an answer do not keep the others waiting.
    let due: Vec<(String, String)> = rows!(
        conn,
        "SELECT device_id, account_uuid FROM sessions
         WHERE revoked_at IS NULL AND NOT other_accounts AND refresh_sealed IS NOT NULL AND expires_at > $1
           AND COALESCE(introspected_at, 0) < $1 - $2 ORDER BY random() LIMIT $3",
        now_ms(),
        CONFIRM_EVERY_MS,
        CONFIRM_AT_ONCE
    )?;
    drop(conn);
    let mut silent = 0;
    for (device, uuid) in &due {
        if app.stopping.is_cancelled() {
            break;
        }
        match accounts::session_liveness(app, device, uuid).await {
            Liveness::Inactive => {
                silent = 0;
                revoke_session(app, device, "accounts_signed_out", false).await?;
            }
            // Accounts is away: look again later instead of asking it about everybody.
            Liveness::Unknown => {
                silent += 1;
                if silent == 5 {
                    break;
                }
            }
            Liveness::Active | Liveness::NotHeld => silent = 0,
        }
    }
    Ok(if due.len() as i64 == CONFIRM_AT_ONCE {
        Duration::from_secs(60)
    } else {
        Duration::from_secs(600)
    })
}

/// Whether a device's sign-in is over: signed out, or an Interface's for which no live token has been
/// seen. Its socket then closes; an Interface opens a new one with a fresh token.
pub async fn over(app: &AppState, device_id: &str) -> bool {
    let found = async {
        let mut conn = app.db.conn().await?;
        by_device(&mut conn, device_id).await
    };
    match found.await {
        Ok(Some(session)) => {
            session.revoked_at.is_some() || (session.interface && session.expires_at <= now_ms())
        }
        Ok(None) => true,
        Err(_) => false,
    }
}

// ---- devices ----------------------------------------------------------------------------------

#[derive(Deserialize)]
struct WebPushSubscription {
    endpoint: String,
    keys: WebPushKeys,
}

#[derive(Deserialize)]
struct WebPushKeys {
    p256dh: String,
    auth: String,
}

/// Checks a registration and returns the token to store.
fn check_push(app: &App, auth: &Auth, reg: &PushRegistration) -> ApiResult<String> {
    let token = reg.token.trim();
    if token.is_empty() || token.len() > 4096 {
        return Err(ApiError::invalid("push token is empty or too long."));
    }
    match reg.kind {
        PushKind::Webhook => {
            if !auth.session.interface {
                return Err(ApiError::invalid(
                    "The webhook push kind is for Silicon Interfaces.",
                ));
            }
            return crate::webhook::store(app, token);
        }
        PushKind::ApnsVoip | PushKind::Apns => {
            if token.len() < 32 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(ApiError::invalid("APNs tokens are hex strings."));
            }
        }
        PushKind::Fcm => {}
        PushKind::Webpush => {
            let sub: WebPushSubscription = serde_json::from_str(token).map_err(|_| {
                ApiError::invalid("A webpush token is the JSON of the browser's PushSubscription.")
            })?;
            let endpoint = url::Url::parse(&sub.endpoint)
                .map_err(|_| ApiError::invalid("The PushSubscription endpoint is not a URL."))?;
            if endpoint.scheme() != "https" {
                return Err(ApiError::invalid(
                    "The PushSubscription endpoint must be https.",
                ));
            }
            if b64url_decode(&sub.keys.p256dh).is_none_or(|k| k.len() != 65)
                || b64url_decode(&sub.keys.auth).is_none_or(|k| k.len() != 16)
            {
                return Err(ApiError::invalid("The PushSubscription keys are invalid."));
            }
        }
    }
    Ok(token.to_string())
}

/// The name an Interface gives itself on its device.
fn check_app(auth: &Auth, name: Option<String>) -> ApiResult<Option<String>> {
    let Some(name) = clean(name) else {
        return Ok(None);
    };
    if !auth.session.interface {
        return Err(ApiError::invalid("app is for Silicon Interfaces."));
    }
    check_len("app", &name, limits::DEVICE_APP)?;
    if name.chars().any(char::is_control) {
        return Err(ApiError::invalid("app must be plain text."));
    }
    if name.eq_ignore_ascii_case(RING_APP) {
        return Err(ApiError::invalid("app must be your Interface's own name."));
    }
    Ok(Some(name))
}

pub async fn update_current(
    State(app): State<AppState>,
    auth: Auth,
    ApiJson(update): ApiJson<DeviceUpdate>,
) -> ApiResult<Json<Device>> {
    let name = clean(update.name);
    if let Some(name) = &name {
        check_len("name", name, limits::DEVICE_NAME)?;
    }
    let app_name = check_app(&auth, update.app)?;
    if let Some(version) = &update.app_version
        && version.len() > 64
    {
        return Err(ApiError::invalid("app_version is too long."));
    }
    match update.platform {
        Some(Platform::Cli) if !auth.is_silicon() => {
            return Err(ApiError::invalid("The cli platform is for silicons."));
        }
        Some(platform) if platform != Platform::Cli && auth.is_silicon() => {
            return Err(ApiError::invalid("Silicons use the cli platform."));
        }
        _ => {}
    }
    if auth.is_silicon() && update.push.as_ref().is_some_and(|p| !p.is_empty()) {
        return Err(ApiError::invalid(
            "Silicons are notified through Ting, not push.",
        ));
    }
    let push = match &update.push {
        None => None,
        Some(push) if push.len() > 8 => {
            return Err(ApiError::invalid("Too many push registrations."));
        }
        Some(push) => Some(
            push.iter()
                .map(|reg| Ok((reg, check_push(&app, &auth, reg)?)))
                .collect::<ApiResult<Vec<_>>>()?,
        ),
    };
    let device_id = auth.device_id().to_string();
    let now = now_ms();
    let mut tx = app.db.begin().await?;
    exec!(
        tx,
        "UPDATE sessions SET name = COALESCE($2, name), platform = COALESCE($3, platform), app_version = COALESCE($4, app_version),
           ring_enabled = COALESCE($5, ring_enabled), last_seen_at = $6, app = COALESCE($7, app) WHERE device_id = $1",
        &device_id,
        name,
        update.platform.map(|p| p.as_str()),
        update.app_version,
        update.ring_enabled,
        now,
        app_name
    )?;
    if let Some(push) = &push {
        let tokens: Vec<&str> = push.iter().map(|(_, token)| token.as_str()).collect();
        // A token belongs to one install; drop it from any older session that still holds it.
        exec!(
            tx,
            "DELETE FROM push_tokens WHERE device_id = $1 OR token = ANY($2)",
            &device_id,
            tokens
        )?;
        for (reg, token) in push {
            let environment = match reg.kind {
                PushKind::ApnsVoip | PushKind::Apns => {
                    Some(reg.environment.unwrap_or(PushEnvironment::Production))
                }
                _ => None,
            };
            exec!(
                tx,
                "INSERT INTO push_tokens (device_id, kind, token, environment, created_at) VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (device_id, kind) DO UPDATE SET token = excluded.token, environment = excluded.environment,
                   created_at = excluded.created_at",
                &device_id,
                crate::calls::enum_str(&reg.kind),
                token,
                environment.map(|e| if e == PushEnvironment::Sandbox { "sandbox" } else { "production" }),
                now
            )?;
        }
    }
    let device = device_changed(&mut tx, auth.uuid(), &device_id, &device_id).await?;
    tx.commit().await?;
    Ok(Json(device))
}

/// Re-reads a device, tells the account's devices, and returns it as seen from `current`.
async fn device_changed(
    conn: &mut Conn,
    uuid: &str,
    device_id: &str,
    current: &str,
) -> Result<Device> {
    realtime::announce_device(conn, uuid, device_id).await?;
    let row = by_device(conn, device_id)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    render_device(conn, &row, current).await
}

pub async fn list_devices(
    State(app): State<AppState>,
    auth: Auth,
) -> ApiResult<Json<Items<Device>>> {
    let mut conn = app.db.conn().await?;
    let live = live_for_account(&mut conn, auth.uuid()).await?;
    let items = render_devices(&mut conn, &live, auth.device_id()).await?;
    Ok(Json(Items { items }))
}

async fn own_device(conn: &mut Conn, auth: &Auth, device_id: &str) -> ApiResult<SessionRow> {
    match by_device(conn, device_id).await? {
        Some(row) if row.account_uuid == auth.account.uuid && row.revoked_at.is_none() => Ok(row),
        _ => Err(ApiError::not_found("Device")),
    }
}

pub async fn patch_device(
    State(app): State<AppState>,
    auth: Auth,
    Path(device_id): Path<String>,
    ApiJson(patch): ApiJson<DevicePatch>,
) -> ApiResult<Json<Device>> {
    let mut tx = app.db.begin().await?;
    own_device(&mut tx, &auth, &device_id).await?;
    let name = clean(patch.name);
    if let Some(name) = &name {
        check_len("name", name, limits::DEVICE_NAME)?;
    }
    exec!(
        tx,
        "UPDATE sessions SET name = COALESCE($2, name), ring_enabled = COALESCE($3, ring_enabled) WHERE device_id = $1",
        &device_id,
        name,
        patch.ring_enabled
    )?;
    let device = device_changed(&mut tx, auth.uuid(), &device_id, auth.device_id()).await?;
    tx.commit().await?;
    Ok(Json(device))
}

pub async fn delete_device(
    State(app): State<AppState>,
    auth: Auth,
    Path(device_id): Path<String>,
) -> ApiResult<StatusCode> {
    let mut conn = app.db.conn().await?;
    own_device(&mut conn, &auth, &device_id).await?;
    drop(conn);
    revoke_session(&app, &device_id, "revoked_by_user", true).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Devices of an account that can be reached by push, with their tokens.
pub struct PushTarget {
    pub device_id: String,
    pub platform: Option<Platform>,
    pub ring_enabled: bool,
    pub kind: PushKind,
    pub token: String,
    pub environment: Option<String>,
}

/// `PushTarget` as it is stored, in the same order.
type StoredTarget = (String, Option<String>, bool, String, String, Option<String>);

pub async fn push_targets(conn: &mut Conn, uuid: &str) -> Result<Vec<PushTarget>> {
    let found: Vec<StoredTarget> = rows!(
        conn,
        concat!(
            "SELECT s.device_id, s.platform, s.ring_enabled, p.kind, p.token, p.environment
             FROM sessions s JOIN push_tokens p ON p.device_id = s.device_id
             WHERE s.account_uuid = $1 AND ",
            live!(),
            " AND (s.expires_at > $2 OR p.kind = 'webhook')"
        ),
        uuid,
        now_ms()
    )?;
    Ok(found
        .into_iter()
        .filter_map(
            |(device_id, platform, ring_enabled, kind, token, environment)| {
                Some(PushTarget {
                    device_id,
                    platform: platform.as_deref().and_then(parse_platform),
                    ring_enabled,
                    kind: parse(&kind)?,
                    token,
                    environment,
                })
            },
        )
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::testing::database;

    const OURS: &str = endpoints::ACCOUNTS_BACKEND.default;
    const THEIRS: &str = "https://backend.accounts.example";

    async fn live(conn: &mut Conn) -> Vec<String> {
        let mut devices: Vec<String> = live_for_account(conn, "someone")
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.device_id)
            .collect();
        devices.sort();
        devices
    }

    /// A sign-in counts only with the Accounts that issued it, and one from before that was
    /// recorded is Team of Silicons'.
    #[tokio::test]
    async fn a_sign_in_belongs_to_the_accounts_that_issued_it() {
        let Some(test) = database().await else { return };
        let mut conn = test.db.conn().await.unwrap();
        exec!(
            conn,
            "INSERT INTO accounts (uuid, id, kind, updated_at) VALUES ('someone', 'c:someone', 'carbon', 1)"
        )
        .unwrap();
        for (device, accounts) in [
            ("old", None),
            ("ours", Some(OURS)),
            ("theirs", Some(THEIRS)),
        ] {
            exec!(
                conn,
                "INSERT INTO sessions (device_id, token_hash, account_uuid, created_at, last_seen_at, expires_at, refresh_sealed,
                   signed_in_at, accounts_backend) VALUES ($1, $1, 'someone', 1, 1, $2, '\\x00', 1, $3)",
                device,
                i64::MAX,
                accounts
            )
            .unwrap();
        }
        bind_to_accounts(&mut conn, OURS).await.unwrap();
        assert_eq!(live(&mut conn).await, ["old", "ours"]);
        bind_to_accounts(&mut conn, THEIRS).await.unwrap();
        assert_eq!(live(&mut conn).await, ["theirs"]);
        let old = by_token_hash(&mut conn, "old").await.unwrap().unwrap().0;
        assert_eq!(old.revoked_at, Some(0));
        bind_to_accounts(&mut conn, OURS).await.unwrap();
        assert_eq!(live(&mut conn).await, ["old", "ours"]);
        let old = by_device(&mut conn, "old").await.unwrap().unwrap();
        assert_eq!(old.revoked_at, None);
        drop(conn);
        test.remove().await;
    }
}
