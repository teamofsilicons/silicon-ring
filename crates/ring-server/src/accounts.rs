//! Silicon Accounts: the local profile cache keyed by uuid, callee resolution, liveness checks
//! (introspection without rotation), refreshing sign-ins, and sign-in revocation.
//!
//! **Refresh tokens.** Accounts takes each one once, and treats a second use as theft: the person is
//! signed out. Two things make sure that never happens, whichever copy of this server refreshes and
//! wherever it stops:
//! - `refresh:{device}` is a lease, so one copy at a time works with a device's token. It reads the
//!   token after it got the lease, and stores the new one before it gives the lease back.
//! - A key is stored before the token is sent (`refresh_operations`) and sent with it. When the answer
//!   is lost, the next one sends the same token with the same key, and Accounts repeats its answer
//!   instead of seeing a second use.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ring_proto::{Account, AccountKind, endpoints};
use silicon_accounts_client::{
    AccountForApp, AccountsClient, AppClient, Secret, TokenChecker, TokenResponse,
};
use sqlx::FromRow;
use tokio::sync::Mutex;
use url::Url;

use crate::app::{App, AppState};
use crate::config::Config;
use crate::db::{Conn, Result, exec, row, rows};
use crate::error::{ApiError, ApiResult, accounts_error};
use crate::leases;
use crate::util::{now_ms, sha256_hex};

const LOOKUP_FRESH_MS: i64 = 60_000;
const PROFILE_FRESH_MS: i64 = 10 * 60_000;
/// How long the sign-in page Accounts named is used before asking again, and how long after a
/// failed ask. Pages and apps wait for the answer, so asking gives up quickly.
const PAGE_FRESH: Duration = Duration::from_secs(3600);
const PAGE_RETRY_AFTER: Duration = Duration::from_secs(30);
const PAGE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a request waits for another copy to finish with the same device's sign-in.
const REFRESH_WAIT: Duration = Duration::from_secs(40);
/// How often one refresh is repeated while Accounts still works on it.
const REFRESH_TRIES: u32 = 5;

pub struct Accounts {
    client: AccountsClient,
    checker: TokenChecker,
    app_id: String,
    secret: String,
    /// The sign-in page when Accounts has not said: from the environment, else a guess.
    page: Url,
    /// The environment named the page, so Accounts is not asked.
    page_is_set: bool,
    /// Also take http to a private network (`RING_ALLOW_INSECURE_HTTP`).
    allow_insecure_http: bool,
    /// A copy of what Accounts said, so each server asks for itself.
    asked: Mutex<Option<AskedPage>>,
}

struct AskedPage {
    page: Option<Url>,
    failed: bool,
    at: Instant,
}

impl Accounts {
    pub fn new(config: &Config) -> std::result::Result<Accounts, String> {
        let _ = PHOTOS.set(format!("{}/v1/photos/", config.accounts_url));
        let client = AccountsClient::builder()
            .base_url(config.accounts_url.clone())
            .user_agent(format!("ring-server/{}", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(15))
            .allow_insecure_http(config.allow_insecure_http)
            .build()
            .map_err(|e| format!("Silicon Accounts client: {e}"))?;
        let pages = config.accounts_pages_url.as_deref().unwrap_or_else(|| {
            if config.accounts_url == endpoints::ACCOUNTS_BACKEND.default {
                endpoints::ACCOUNTS_PAGES.default
            } else {
                &config.accounts_url
            }
        });
        let page = Url::parse(&format!("{pages}/authorize"))
            .map_err(|_| "the Silicon Accounts address is not valid".to_string())?;
        let checker = TokenChecker::new(
            client.clone(),
            &config.accounts_app_id,
            &config.accounts_app_secret,
        );
        Ok(Accounts {
            page,
            page_is_set: config.accounts_pages_url.is_some(),
            asked: Mutex::new(None),
            client,
            checker,
            app_id: config.accounts_app_id.clone(),
            secret: config.accounts_app_secret.clone(),
            allow_insecure_http: config.allow_insecure_http,
        })
    }

    pub fn app(&self) -> AppClient<'_> {
        self.client.as_app(&self.app_id, &self.secret)
    }

    pub fn checker(&self) -> &TokenChecker {
        &self.checker
    }

    pub fn app_id(&self) -> &str {
        &self.app_id
    }

    /// Where people sign in. Accounts serves its pages on another address than its API and says
    /// which one in `/.well-known/openid-configuration`.
    async fn sign_in_page(&self) -> Url {
        if self.page_is_set {
            return self.page.clone();
        }
        let mut asked = self.asked.lock().await;
        if let Some(last) = asked.as_ref() {
            let fresh = if last.failed {
                PAGE_RETRY_AFTER
            } else {
                PAGE_FRESH
            };
            if last.at.elapsed() < fresh {
                return last.page.clone().unwrap_or_else(|| self.page.clone());
            }
        }
        let answer = tokio::time::timeout(PAGE_TIMEOUT, self.client.oidc_discovery()).await;
        let page = match answer {
            Ok(Ok(discovery)) => {
                sign_in_page_from(&discovery.authorization_endpoint, self.allow_insecure_http)
            }
            _ => None,
        };
        let failed = page.is_none();
        if failed {
            tracing::warn!("Silicon Accounts did not say where its sign-in page is");
        }
        let page = page.or_else(|| asked.take().and_then(|last| last.page));
        *asked = Some(AskedPage {
            page: page.clone(),
            failed,
            at: Instant::now(),
        });
        page.unwrap_or_else(|| self.page.clone())
    }

    /// The address of Accounts' pages, as apps are told it: they open `/authorize` on it to sign
    /// in, and the page itself to manage the account.
    pub async fn pages_url(&self) -> String {
        pages_of(&self.sign_in_page().await)
    }

    pub async fn authorize_url(
        &self,
        redirect_uri: &str,
        state: &str,
        pkce: &silicon_accounts_client::PkcePair,
    ) -> String {
        let mut page = self.sign_in_page().await;
        page.set_query(None);
        page.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("app_id", &self.app_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("state", state)
            .append_pair("code_challenge", &pkce.challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("scope", "profile");
        page.to_string()
    }
}

/// The sign-in page Accounts named, if a person may be sent there.
fn sign_in_page_from(endpoint: &str, allow_insecure_http: bool) -> Option<Url> {
    let page = Url::parse(endpoint).ok()?;
    let safe = endpoints::is_safe(page.scheme(), page.host_str()?);
    (safe || (allow_insecure_http && page.scheme() == "http")).then_some(page)
}

fn pages_of(sign_in: &Url) -> String {
    let url = sign_in.as_str();
    url.strip_suffix("/authorize").unwrap_or(url).to_string()
}

pub fn kind_from_str(s: &str) -> AccountKind {
    if s == "silicon" {
        AccountKind::Silicon
    } else {
        AccountKind::Carbon
    }
}

fn non_empty(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

// ---- local cache ------------------------------------------------------------------------------

/// Uploaded photos were at this address before Accounts' backend got its own. Links saved then stay
/// as they are in the database; whoever reads an account gets the address that works.
const OLD_PHOTOS: &str = "https://accounts.teamofsilicons.com/v1/photos/";
/// Where the Accounts this server uses has them now.
static PHOTOS: OnceLock<String> = OnceLock::new();

fn photo_url(saved: String, photos: &str) -> String {
    match saved.strip_prefix(OLD_PHOTOS) {
        Some(photo) => format!("{photos}{photo}"),
        None => saved,
    }
}

pub struct AccountRow {
    pub account: Account,
    pub on_ring: bool,
    pub status: String,
    pub profile_checked_at: i64,
    pub lookup_checked_at: i64,
    pub ring_deleted_at: Option<i64>,
}

#[derive(FromRow)]
struct Stored {
    uuid: String,
    id: String,
    kind: String,
    display_name: Option<String>,
    pfp_url: Option<String>,
    on_ring: bool,
    status: String,
    profile_checked_at: i64,
    lookup_checked_at: i64,
    ring_deleted_at: Option<i64>,
}

/// The one place an account comes out of the database.
impl From<Stored> for AccountRow {
    fn from(r: Stored) -> AccountRow {
        let photos = PHOTOS.get().map_or(OLD_PHOTOS, String::as_str);
        AccountRow {
            account: Account {
                uuid: r.uuid,
                id: r.id,
                kind: kind_from_str(&r.kind),
                display_name: r.display_name,
                pfp_url: r.pfp_url.map(|url| photo_url(url, photos)),
            },
            on_ring: r.on_ring,
            status: r.status,
            profile_checked_at: r.profile_checked_at,
            lookup_checked_at: r.lookup_checked_at,
            ring_deleted_at: r.ring_deleted_at,
        }
    }
}

async fn read(conn: &mut Conn, uuids: &[&str]) -> Result<Vec<AccountRow>> {
    let found: Vec<Stored> = rows!(
        conn,
        "SELECT uuid, id, kind, display_name, pfp_url, on_ring, status, profile_checked_at, lookup_checked_at, ring_deleted_at
         FROM accounts WHERE uuid = ANY($1)",
        uuids
    )?;
    Ok(found.into_iter().map(AccountRow::from).collect())
}

pub async fn get_row(conn: &mut Conn, uuid: &str) -> Result<Option<AccountRow>> {
    Ok(read(conn, &[uuid]).await?.pop())
}

pub async fn find_by_id(conn: &mut Conn, id: &str) -> Result<Option<AccountRow>> {
    let found: Option<Stored> = row!(
        conn,
        "SELECT uuid, id, kind, display_name, pfp_url, on_ring, status, profile_checked_at, lookup_checked_at, ring_deleted_at
         FROM accounts WHERE id = $1 ORDER BY lookup_checked_at DESC LIMIT 1",
        id
    )?;
    Ok(found.map(AccountRow::from))
}

pub async fn get(conn: &mut Conn, uuid: &str) -> Result<Option<Account>> {
    Ok(get_row(conn, uuid).await?.map(|r| r.account))
}

/// When the account last deleted its Ring account. Calls created before then are no longer its
/// own, even after it signs in to Ring again.
pub async fn ring_deleted_at(conn: &mut Conn, uuid: &str) -> Result<Option<i64>> {
    Ok(get_row(conn, uuid).await?.and_then(|r| r.ring_deleted_at))
}

/// Accounts for every uuid in `uuids`; unknown uuids get a placeholder so rendering never fails.
pub async fn load_many(conn: &mut Conn, uuids: &[&str]) -> Result<HashMap<String, Account>> {
    let found = load_with_deletion(conn, uuids).await?;
    Ok(found
        .into_iter()
        .map(|(uuid, (account, _))| (uuid, account))
        .collect())
}

/// `load_many`, with when each last deleted its Ring account.
pub async fn load_with_deletion(
    conn: &mut Conn,
    uuids: &[&str],
) -> Result<HashMap<String, (Account, Option<i64>)>> {
    let mut wanted = uuids.to_vec();
    wanted.sort_unstable();
    wanted.dedup();
    if wanted.is_empty() {
        return Ok(HashMap::new());
    }
    let mut out: HashMap<String, (Account, Option<i64>)> = read(conn, &wanted)
        .await?
        .into_iter()
        .map(|r| (r.account.uuid.clone(), (r.account, r.ring_deleted_at)))
        .collect();
    for uuid in wanted {
        if !out.contains_key(uuid) {
            out.insert(uuid.to_string(), (placeholder(uuid), None));
        }
    }
    Ok(out)
}

pub fn placeholder(uuid: &str) -> Account {
    Account {
        uuid: uuid.to_string(),
        id: uuid.to_string(),
        kind: AccountKind::Carbon,
        display_name: None,
        pfp_url: None,
    }
}

/// Stores the profile from a token response (sign-in): the account is now on Ring.
pub async fn upsert_from_login(conn: &mut Conn, account: &AccountForApp) -> Result<Account> {
    let display_name = non_empty(&account.display_name);
    let pfp_url = non_empty(&account.pfp_url);
    exec!(
        conn,
        "INSERT INTO accounts (uuid, id, kind, display_name, pfp_url, on_ring, status, profile_checked_at, lookup_checked_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, TRUE, 'active', $6, $6, $6)
         ON CONFLICT (uuid) DO UPDATE SET id = excluded.id, kind = excluded.kind, display_name = excluded.display_name,
           pfp_url = excluded.pfp_url, on_ring = TRUE, status = 'active', profile_checked_at = excluded.profile_checked_at,
           lookup_checked_at = excluded.lookup_checked_at, updated_at = excluded.updated_at",
        &account.uuid,
        account.id.to_ascii_lowercase(),
        account.kind.as_str(),
        display_name.as_deref(),
        pfp_url.as_deref(),
        now_ms()
    )?;
    Ok(Account {
        uuid: account.uuid.clone(),
        id: account.id.to_ascii_lowercase(),
        kind: kind_from_str(account.kind.as_str()),
        display_name,
        pfp_url,
    })
}

async fn upsert_identity(
    conn: &mut Conn,
    uuid: &str,
    id: &str,
    kind: &str,
    status: &str,
) -> Result<()> {
    exec!(
        conn,
        "INSERT INTO accounts (uuid, id, kind, status, lookup_checked_at, updated_at) VALUES ($1, $2, $3, $4, $5, $5)
         ON CONFLICT (uuid) DO UPDATE SET id = excluded.id, kind = excluded.kind, status = excluded.status,
           lookup_checked_at = excluded.lookup_checked_at, updated_at = excluded.updated_at",
        uuid,
        id.to_ascii_lowercase(),
        kind,
        status,
        now_ms()
    )?;
    Ok(())
}

// ---- resolution -------------------------------------------------------------------------------

/// Resolves an actor reference (`c:x`, `si:x`, `@c:x`, uuid) to an active account.
pub async fn resolve(app: &App, reference: &str) -> ApiResult<Account> {
    let normalized = ring_proto::normalize_actor_ref(reference).ok_or_else(|| {
        ApiError::invalid(format!("{reference:?} is not an account reference."))
            .hint("Use c:handle, si:handle, @c:handle or an account uuid.")
    })?;
    let is_id = normalized.starts_with("c:") || normalized.starts_with("si:");
    let mut conn = app.db.conn().await?;
    let local = if is_id {
        find_by_id(&mut conn, &normalized).await?
    } else {
        get_row(&mut conn, &normalized).await?
    };
    drop(conn);
    if let Some(row) = &local
        && row.status == "active"
        && now_ms() - row.lookup_checked_at < LOOKUP_FRESH_MS
    {
        return Ok(refresh_profile_if_stale(app, row).await);
    }
    let summary = match app.accounts.app().resolve(&normalized).await {
        Ok(summary) => summary,
        // Accounts refuses ids that break its handle rules (a half-typed `c:sh`) with
        // `invalid_id`; to the caller that is simply an account that does not exist.
        Err(e) if e.is_not_found() || e.code() == "invalid_id" => {
            return Err(ApiError::account_not_found(&normalized));
        }
        Err(e) => {
            // Serve a known active account through an Accounts outage rather than failing the call.
            if let Some(row) = local.filter(|r| r.status == "active") {
                tracing::warn!(
                    code = e.code(),
                    "account lookup failed; using cached identity"
                );
                return Ok(row.account);
            }
            return Err(accounts_error(&e));
        }
    };
    let kind = summary.kind.as_str();
    let mut conn = app.db.conn().await?;
    upsert_identity(&mut conn, &summary.uuid, &summary.id, kind, &summary.status).await?;
    if summary.status != "active" || summary.id.is_empty() {
        return Err(ApiError::account_not_found(&normalized));
    }
    let row = get_row(&mut conn, &summary.uuid)
        .await?
        .ok_or_else(ApiError::internal)?;
    drop(conn);
    Ok(refresh_profile_if_stale(app, &row).await)
}

async fn refresh_profile_if_stale(app: &App, row: &AccountRow) -> Account {
    if now_ms() - row.profile_checked_at < PROFILE_FRESH_MS {
        return row.account.clone();
    }
    refresh_profile(app, &row.account.uuid)
        .await
        .unwrap_or_else(|| row.account.clone())
}

/// Re-reads name and photo from Ring's user base (`GET /v1/apps/ring/users/{uuid}`). Returns the
/// updated account, or `None` when Accounts could not be reached.
pub async fn refresh_profile(app: &App, uuid: &str) -> Option<Account> {
    let result = app.accounts.app().user(uuid).await;
    let stored = async {
        let mut conn = app.db.conn().await?;
        let now = now_ms();
        match &result {
            Ok(user) => {
                // Accounts still lists someone who deleted their Ring account as a member, so
                // they are on Ring again only once they sign in again (which recreates settings).
                exec!(
                    conn,
                    "UPDATE accounts SET display_name = COALESCE($2, display_name), pfp_url = COALESCE($3, pfp_url),
                       id = COALESCE($4, id),
                       on_ring = $5 AND (ring_deleted_at IS NULL OR EXISTS (SELECT 1 FROM settings s WHERE s.account_uuid = $1)),
                       profile_checked_at = $6, updated_at = $6 WHERE uuid = $1",
                    uuid,
                    non_empty(&user.display_name),
                    user.pfp_url.as_deref().and_then(non_empty),
                    user.id.as_deref().map(str::to_ascii_lowercase),
                    user.status == "active",
                    now
                )?;
            }
            Err(e) if e.is_not_found() => {
                exec!(
                    conn,
                    "UPDATE accounts SET on_ring = FALSE, profile_checked_at = $2 WHERE uuid = $1",
                    uuid,
                    now
                )?;
            }
            Err(_) => return Ok(None),
        }
        get(&mut conn, uuid).await
    };
    stored.await.unwrap_or_else(|error: sqlx::Error| {
        tracing::error!(%error, "could not store profile");
        None
    })
}

// ---- liveness, refresh, revocation ------------------------------------------------------------

pub enum Liveness {
    Active,
    Inactive,
    /// No clear answer. Ask again.
    Unknown,
    /// Ring holds no token to ask about: an Interface's sign-in, or one that is over here.
    NotHeld,
}

/// Introspects a stored refresh token. Introspection never spends it.
pub async fn introspect(app: &App, refresh_token: &str, uuid: &str) -> Liveness {
    match app.accounts.app().introspect(refresh_token).await {
        Ok(i) if i.active => {
            let sub_ok = i.sub.as_deref().is_none_or(|s| s == uuid);
            let type_ok = i.token_type.as_deref().is_none_or(|t| t == "refresh_token");
            if sub_ok && type_ok {
                Liveness::Active
            } else {
                Liveness::Inactive
            }
        }
        Ok(_) => Liveness::Inactive,
        Err(e) => {
            tracing::warn!(code = e.code(), "introspection failed; keeping the session");
            Liveness::Unknown
        }
    }
}

/// Introspects one session's stored refresh token. Holds the session's lease, so it never reads a
/// token that a concurrent refresh is about to spend.
pub async fn session_liveness(app: &AppState, device_id: &str, uuid: &str) -> Liveness {
    match held_liveness(app, device_id, uuid).await {
        Ok(liveness) => liveness,
        Err(error) => {
            tracing::warn!(
                error = error.message,
                "could not check a session; keeping it"
            );
            Liveness::Unknown
        }
    }
}

async fn held_liveness(app: &AppState, device_id: &str, uuid: &str) -> ApiResult<Liveness> {
    let Some(lease) = leases::take(&app.db, &lease_name(device_id), REFRESH_WAIT).await? else {
        return Ok(Liveness::Unknown);
    };
    let liveness = async {
        let Some(mut held) = HeldToken::read(app, device_id).await? else {
            return Ok(Liveness::NotHeld);
        };
        if held.operation.is_some() {
            // A refresh whose answer got lost: the stored token may be spent, and Accounts would call
            // it inactive. Finish that refresh first.
            let refreshed = refresh_held(app, device_id).await;
            held = match HeldToken::read(app, device_id).await? {
                Some(held) if refreshed.is_ok() => held,
                Some(_) => return Ok(Liveness::Unknown),
                // Accounts said that the sign-in is over.
                None => return Ok(Liveness::Inactive),
            };
        }
        let liveness = introspect(app, &held.token, uuid).await;
        if matches!(liveness, Liveness::Active) {
            let mut conn = app.db.conn().await?;
            exec!(
                conn,
                "UPDATE sessions SET introspected_at = $2 WHERE device_id = $1",
                device_id,
                now_ms()
            )?;
        }
        Ok(liveness)
    }
    .await;
    lease.release().await;
    liveness
}

pub fn open_refresh(app: &App, device_id: &str, sealed: &[u8]) -> Option<String> {
    app.sealer
        .open_str(sealed, refresh_aad(device_id).as_bytes())
}

pub fn seal_refresh(app: &App, device_id: &str, refresh_token: &str) -> Vec<u8> {
    app.sealer
        .seal_str(refresh_token, refresh_aad(device_id).as_bytes())
}

fn refresh_aad(device_id: &str) -> String {
    format!("ring:refresh:{device_id}")
}

fn lease_name(device_id: &str) -> String {
    format!("refresh:{device_id}")
}

/// A device's refresh token as it is stored now. Only for whoever has the device's lease.
struct HeldToken {
    sealed: Vec<u8>,
    token: String,
    /// The key it was sent with, when no answer was stored yet.
    operation: Option<String>,
}

/// The sealed token, the hash of the one last sent, and the key it was sent with.
type StoredToken = (Option<Vec<u8>>, Option<String>, Option<String>);

impl HeldToken {
    async fn read(app: &App, device_id: &str) -> Result<Option<HeldToken>> {
        let mut conn = app.db.conn().await?;
        let found: Option<StoredToken> = row!(
            conn,
            "SELECT s.refresh_sealed, o.token_hash, o.operation_key FROM sessions s
             LEFT JOIN refresh_operations o ON o.device_id = s.device_id
             WHERE s.device_id = $1 AND s.revoked_at IS NULL AND NOT s.other_accounts",
            device_id
        )?;
        let Some((Some(sealed), sent_hash, key)) = found else {
            return Ok(None);
        };
        let Some(token) = open_refresh(app, device_id, &sealed) else {
            return Ok(None);
        };
        // A key belongs to the one token it was sent with.
        let operation = key.filter(|_| sent_hash == Some(sha256_hex(token.as_bytes())));
        Ok(Some(HeldToken {
            sealed,
            token,
            operation,
        }))
    }

    /// The key to send the token with, stored before it is sent.
    async fn operation_key(&self, app: &App, device_id: &str) -> Result<String> {
        if let Some(key) = &self.operation {
            return Ok(key.clone());
        }
        let key = uuid::Uuid::new_v4().to_string();
        let mut conn = app.db.conn().await?;
        exec!(
            conn,
            "INSERT INTO refresh_operations (device_id, token_hash, operation_key, created_at) VALUES ($1, $2, $3, ring_now())
             ON CONFLICT (device_id) DO UPDATE SET token_hash = excluded.token_hash, operation_key = excluded.operation_key,
               created_at = excluded.created_at",
            device_id,
            sha256_hex(self.token.as_bytes()),
            &key
        )?;
        Ok(key)
    }
}

/// A fresh Accounts access token for a session. The rotated refresh token is stored before the access
/// token is handed out.
pub async fn fresh_access_token(app: &AppState, device_id: &str) -> ApiResult<Secret> {
    let Some(lease) = leases::take(&app.db, &lease_name(device_id), REFRESH_WAIT).await? else {
        return Err(ApiError::dependency("Silicon Accounts"));
    };
    // On its own task: a request whose client went away must not drop this half-way.
    let app2 = app.clone();
    let device = device_id.to_string();
    let refreshed = app.tasks.spawn(async move {
        let result = refresh_held(&app2, &device).await;
        lease.release().await;
        result
    });
    refreshed
        .await
        .unwrap_or_else(|_| Err(ApiError::internal()))
}

/// Refreshes the device's sign-in. The caller has the device's lease.
async fn refresh_held(app: &AppState, device_id: &str) -> ApiResult<Secret> {
    let mut tries = 0;
    loop {
        tries += 1;
        let held = HeldToken::read(app, device_id)
            .await?
            .ok_or_else(ApiError::session_expired)?;
        let key = held.operation_key(app, device_id).await?;
        let error = match app.accounts.app().refresh_with_key(&held.token, &key).await {
            Ok(tokens) => {
                store_refreshed(app, device_id, &held, &tokens).await?;
                // A repeated answer may carry an access token that is over; the new refresh token in it
                // is as good as ever.
                if tokens.expires_in > 0 || tries >= REFRESH_TRIES {
                    return Ok(tokens.access_token);
                }
                continue;
            }
            Err(error) => error,
        };
        match error.code() {
            // The sign-in is over at Accounts.
            "invalid_grant" => {
                crate::sessions::revoke_session(app, device_id, "signed_out", false).await?;
                return Err(ApiError::session_expired());
            }
            "refresh_in_progress" if tries < REFRESH_TRIES => {
                let wait = error.retry_after().unwrap_or(Duration::from_secs(1));
                tokio::time::sleep(wait.min(Duration::from_secs(5))).await;
            }
            // Accounts has passed on the next token already. Whoever got it may have stored it by now.
            // If not, nothing can bring it back, but the sign-in itself may live on; the person decides
            // when to sign in again.
            code @ ("refresh_superseded"
            | "refresh_result_unavailable"
            | "idempotency_key_reused") => {
                let now = HeldToken::read(app, device_id).await?;
                if tries < REFRESH_TRIES && now.is_some_and(|now| now.sealed != held.sealed) {
                    continue;
                }
                tracing::error!(code, device_id, "a refreshed sign-in was never stored");
                return Err(ApiError::session_expired()
                    .hint("Ring could not confirm a token refresh. Sign in again to restore notifications."));
            }
            // The answer may be lost. The token and its key stay, so the next try repeats this one.
            code => {
                tracing::warn!(code, "refresh failed; the same one is sent again next time");
                return Err(accounts_error(&error));
            }
        }
    }
}

/// Stores the token that follows `held`, and forgets the operation that brought it.
async fn store_refreshed(
    app: &AppState,
    device_id: &str,
    held: &HeldToken,
    tokens: &TokenResponse,
) -> ApiResult<()> {
    let Some(next) = tokens.refresh_token.as_ref() else {
        return Err(ApiError::dependency("Silicon Accounts"));
    };
    let sealed = seal_refresh(app, device_id, next.expose());
    let expires = tokens
        .refresh_token_expires_at
        .map(|t| (t.unix_timestamp_nanos() / 1_000_000) as i64);
    let mut tx = app.db.begin().await?;
    let stored = exec!(
        tx,
        "UPDATE sessions SET refresh_sealed = $2, expires_at = COALESCE($3, expires_at)
         WHERE device_id = $1 AND revoked_at IS NULL AND refresh_sealed = $4",
        device_id,
        sealed,
        expires,
        &held.sealed
    )?;
    exec!(
        tx,
        "DELETE FROM refresh_operations WHERE device_id = $1",
        device_id
    )?;
    tx.commit().await?;
    if stored == 0 {
        // Signed out here meanwhile: the sign-in that was just renewed must not live on unseen.
        spawn_revoke(app, next.expose().to_string());
        return Err(ApiError::session_expired());
    }
    Ok(())
}

/// Ends an Accounts sign-in. Best effort with a few retries; revocation always answers 200.
pub fn spawn_revoke(app: &AppState, token: String) {
    let app2 = app.clone();
    app.tasks.spawn(async move {
        for attempt in 0..4u32 {
            match app2.accounts.app().revoke(&token).await {
                Ok(()) => return,
                Err(e) => {
                    tracing::warn!(
                        code = e.code(),
                        attempt,
                        "revoking an Accounts sign-in failed"
                    );
                    tokio::time::sleep(Duration::from_secs(2u64.pow(attempt + 1))).await;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    #[test]
    fn a_photo_saved_at_the_old_address_is_read_at_the_new_one() {
        let now = "https://backend.accounts.example/v1/photos/";
        assert_eq!(
            photo_url(format!("{OLD_PHOTOS}ab/cd.png"), now),
            format!("{now}ab/cd.png")
        );
        for other in [
            "https://accounts.teamofsilicons.com/v1/photo/x.png",
            "https://elsewhere.example/v1/photos/x.png",
            "http://accounts.teamofsilicons.com/v1/photos/x.png",
        ] {
            assert_eq!(photo_url(other.to_string(), now), other);
        }
    }

    /// What Accounts knows of one sign-in. Like the real one, it repeats its answer to a refresh that
    /// comes again with the same key, and ends the sign-in when a spent token comes with another key.
    #[derive(Default)]
    struct SignIn {
        current: String,
        /// key -> (the token it came with, the token that followed)
        answers: HashMap<String, (String, String)>,
        ended: bool,
        /// Rotates, but answers with an error, as if the answer got lost.
        lose_answers: bool,
        /// Repeats an answer only when its access token is over.
        repeat_late: bool,
    }

    type Shared = Arc<Mutex<SignIn>>;

    async fn token(
        axum::extract::State(sign_in): axum::extract::State<Shared>,
        headers: axum::http::HeaderMap,
        body: axum::body::Bytes,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        let form: HashMap<String, String> =
            url::form_urlencoded::parse(&body).into_owned().collect();
        let sent = form["refresh_token"].clone();
        let key = headers["idempotency-key"].to_str().unwrap().to_string();
        let over = || {
            let body = json!({"error": "invalid_grant", "error_description": "over"});
            (axum::http::StatusCode::BAD_REQUEST, axum::Json(body)).into_response()
        };
        let mut s = sign_in.lock().unwrap();
        if s.ended {
            return over();
        }
        let (next, expires_in) = match s.answers.get(&key) {
            Some((token, next)) if *token == sent => {
                (next.clone(), if s.repeat_late { 0 } else { 1800 })
            }
            _ if sent == s.current => {
                let next = format!("sar_{}", s.answers.len() + 1);
                s.answers.insert(key, (sent, next.clone()));
                s.current = next.clone();
                (next, 1800)
            }
            _ => {
                s.ended = true;
                return over();
            }
        };
        if s.lose_answers {
            let body = json!({"error": {"code": "internal", "message": "lost"}});
            return (axum::http::StatusCode::BAD_GATEWAY, axum::Json(body)).into_response();
        }
        axum::Json(json!({
            "access_token": format!("access for {next}, {expires_in} s"),
            "expires_in": expires_in,
            "refresh_token": next,
        }))
        .into_response()
    }

    /// Two copies of the server on one database, with one device signed in at a stand-in for Accounts.
    async fn two_copies(test: &crate::db::testing::TestDb) -> (Shared, AppState, AppState) {
        let sign_in: Shared = Arc::new(Mutex::new(SignIn {
            current: "sar_0".into(),
            ..Default::default()
        }));
        let router = axum::Router::new()
            .route("/v1/oauth/token", axum::routing::post(token))
            .with_state(sign_in.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        let copy = |db| crate::app::testing::with(db, |config| config.accounts_url = url.clone());
        let one = copy(test.db.clone());
        let two = copy(crate::db::Db::new(&test.url, 5).unwrap());
        let mut conn = test.db.conn().await.unwrap();
        exec!(
            conn,
            "INSERT INTO accounts (uuid, id, kind, updated_at) VALUES ('someone', 'si:someone', 'silicon', 1)"
        )
        .unwrap();
        exec!(
            conn,
            "INSERT INTO sessions (device_id, token_hash, account_uuid, created_at, last_seen_at, expires_at, refresh_sealed, signed_in_at)
             VALUES ('dev', 'hash', 'someone', 1, 1, $1, $2, 1)",
            i64::MAX,
            seal_refresh(&one, "dev", "sar_0")
        )
        .unwrap();
        (sign_in, one, two)
    }

    async fn stored(app: &AppState) -> String {
        HeldToken::read(app, "dev").await.unwrap().unwrap().token
    }

    #[tokio::test]
    async fn copies_never_spend_a_refresh_token_twice() {
        let Some(test) = crate::db::testing::database().await else {
            return;
        };
        let (sign_in, one, two) = two_copies(&test).await;
        let mut asked = tokio::task::JoinSet::new();
        for n in 0..12 {
            let app = if n % 2 == 0 { one.clone() } else { two.clone() };
            asked.spawn(async move { fresh_access_token(&app, "dev").await });
        }
        while let Some(answer) = asked.join_next().await {
            answer.unwrap().unwrap();
        }
        assert!(!sign_in.lock().unwrap().ended);
        assert_eq!(sign_in.lock().unwrap().answers.len(), 12);
        assert_eq!(stored(&one).await, "sar_12");
        two.db.close().await;
        test.remove().await;
    }

    #[tokio::test]
    async fn a_refresh_whose_answer_got_lost_is_repeated() {
        let Some(test) = crate::db::testing::database().await else {
            return;
        };
        let (sign_in, one, two) = two_copies(&test).await;
        sign_in.lock().unwrap().lose_answers = true;
        assert!(fresh_access_token(&one, "dev").await.is_err());
        // Accounts has gone on to the next token, which nobody here knows.
        assert_eq!(sign_in.lock().unwrap().current, "sar_1");
        assert_eq!(stored(&two).await, "sar_0");
        sign_in.lock().unwrap().lose_answers = false;
        let access = fresh_access_token(&two, "dev").await.unwrap();
        assert_eq!(access.expose(), "access for sar_1, 1800 s");
        assert_eq!(stored(&one).await, "sar_1");
        // The next one is a new refresh with a key of its own.
        fresh_access_token(&one, "dev").await.unwrap();
        assert_eq!(stored(&two).await, "sar_2");
        assert!(!sign_in.lock().unwrap().ended);
        two.db.close().await;
        test.remove().await;
    }

    #[tokio::test]
    async fn a_repeated_answer_that_is_over_is_stored_and_refreshed() {
        let Some(test) = crate::db::testing::database().await else {
            return;
        };
        let (sign_in, one, two) = two_copies(&test).await;
        sign_in.lock().unwrap().lose_answers = true;
        assert!(fresh_access_token(&one, "dev").await.is_err());
        {
            let mut s = sign_in.lock().unwrap();
            s.lose_answers = false;
            s.repeat_late = true;
        }
        let access = fresh_access_token(&two, "dev").await.unwrap();
        assert_eq!(access.expose(), "access for sar_2, 1800 s");
        assert_eq!(stored(&one).await, "sar_2");
        assert!(!sign_in.lock().unwrap().ended);
        two.db.close().await;
        test.remove().await;
    }
}
