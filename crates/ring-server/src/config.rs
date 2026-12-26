//! Configuration from the environment. Missing required values stop the process with a clear
//! message; nothing secret is ever printed.

use std::net::SocketAddr;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring_proto::endpoints::{self, Endpoint};

use crate::extract::Network;

pub struct Config {
    /// Where everybody reaches this server.
    pub bind: SocketAddr,
    /// Where only ring-media and LiveKit reach it.
    pub internal_bind: SocketAddr,
    pub database_url: String,
    /// The most database connections of this copy, one of which is for listening.
    pub database_connections: u32,
    /// The networks of our own proxies, whose `X-Forwarded-For` is believed.
    pub trusted_proxies: Vec<Network>,
    /// Tests only: other services may be asked over plain http.
    pub allow_insecure_http: bool,
    pub public_url: String,
    /// Whether browsers reach this server over https, so its cookies may be marked `Secure`.
    pub secure: bool,
    /// The site people open. Its pages call this server from the browser.
    pub web_url: String,
    pub allowed_origins: Vec<String>,
    pub encryption_key: [u8; 32],
    /// The Accounts server this one signs people in with.
    pub accounts_url: String,
    /// Its sign-in page, when the environment names one; else Accounts itself says where it is.
    pub accounts_pages_url: Option<String>,
    pub accounts_app_id: String,
    pub accounts_app_secret: String,
    pub accounts_webhook_secret: Option<String>,
    pub ting_url: String,
    pub livekit_url: String,
    pub livekit_public_url: String,
    pub livekit_api_key: String,
    pub livekit_api_secret: String,
    pub media_secret: String,
    pub apns: Option<ApnsConfig>,
    /// In place of Apple's servers for both environments.
    pub apns_url: Option<String>,
    pub fcm_service_account: Option<Vec<u8>>,
    pub fcm_url: String,
    pub google_token_url: String,
    pub vapid: Option<VapidConfig>,
    pub s3_bucket: Option<String>,
    pub s3_prefix: String,
    pub aws_region: String,
    /// Development only: Interface webhooks may go to private addresses and over http.
    pub webhook_allow_private: bool,
}

pub struct ApnsConfig {
    pub key_id: String,
    pub team_id: String,
    pub bundle_id: String,
    pub key_pem: Vec<u8>,
}

pub struct VapidConfig {
    pub private_key: [u8; 32],
    pub public_key: String,
    pub subject: String,
}

#[derive(Debug)]
pub struct ConfigError(pub String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn var(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn required(name: &str, what: &str) -> Result<String, ConfigError> {
    var(name).ok_or_else(|| ConfigError(format!("missing required configuration {name} ({what})")))
}

fn origin_of(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let origin = parsed.origin();
    origin.is_tuple().then(|| origin.ascii_serialization())
}

fn http_url(name: &str, value: String) -> Result<String, ConfigError> {
    let parsed =
        url::Url::parse(&value).map_err(|_| ConfigError(format!("{name} is not a valid URL")))?;
    if !matches!(parsed.scheme(), "http" | "https" | "ws" | "wss") {
        return Err(ConfigError(format!(
            "{name} must be an http(s) or ws(s) URL"
        )));
    }
    Ok(value.trim_end_matches('/').to_string())
}

/// An address from the environment, else its default.
fn endpoint(endpoint: &Endpoint) -> Result<String, ConfigError> {
    safe_url(endpoint.env, endpoint.choose(None, None))
}

/// An address this server cannot guess: a copy running somewhere else must be told its own.
fn required_endpoint(endpoint: &Endpoint, what: &str) -> Result<String, ConfigError> {
    let value = endpoint.in_env().ok_or_else(|| {
        ConfigError(format!(
            "missing required configuration {} ({what})",
            endpoint.env
        ))
    })?;
    safe_url(endpoint.env, value)
}

/// Whether plain http to another computer is fine: to stand-ins in a test, or in a debug build, to
/// test phones against a server on another machine.
fn allow_insecure_http() -> bool {
    cfg!(debug_assertions) || var("RING_ALLOW_INSECURE_HTTP").as_deref() == Some("1")
}

/// Sign-ins travel to these addresses, so they are https, or http to this computer.
fn safe_url(name: &str, value: String) -> Result<String, ConfigError> {
    let value = http_url(name, value)?;
    let parsed = url::Url::parse(&value).map_err(|_| ConfigError(name.into()))?;
    let host = parsed.host_str().unwrap_or_default();
    if allow_insecure_http() || endpoints::is_safe(parsed.scheme(), host) {
        Ok(value)
    } else {
        Err(ConfigError(format!("{name} must start with https://")))
    }
}

/// Another service's address, else where it really is.
fn service_url(name: &str, default: &str) -> Result<String, ConfigError> {
    safe_url(name, var(name).unwrap_or_else(|| default.into()))
}

fn number<T: std::str::FromStr + PartialOrd>(
    name: &str,
    default: T,
    least: T,
) -> Result<T, ConfigError> {
    match var(name) {
        None => Ok(default),
        Some(value) => value
            .parse()
            .ok()
            .filter(|n| *n >= least)
            .ok_or_else(|| ConfigError(format!("{name} is not a number this server can use"))),
    }
}

fn address(name: &str, default: &str) -> Result<SocketAddr, ConfigError> {
    var(name)
        .unwrap_or_else(|| default.into())
        .parse()
        .map_err(|_| ConfigError(format!("{name} must be address:port, e.g. {default}")))
}

pub fn database_url() -> Result<String, ConfigError> {
    required("DATABASE_URL", "postgres://user:password@host/database")
}

/// The Accounts server this one signs people in with.
pub fn accounts_url() -> Result<String, ConfigError> {
    // Read under this name until 0.10 of Accounts' client. Going on with the default would sign
    // people in with another Accounts than the one somebody meant.
    let name = endpoints::ACCOUNTS_BACKEND.env;
    if endpoints::ACCOUNTS_BACKEND.in_env().is_none() && var("ACCOUNTS_URL").is_some() {
        return Err(ConfigError(format!(
            "ACCOUNTS_URL is set, but it is no longer read: set {name} to the address of Accounts' backend"
        )));
    }
    endpoint(&endpoints::ACCOUNTS_BACKEND)
}

/// How many threads run this server. Tokio would take one per processor of the whole machine, of
/// which a container has only a share.
pub fn worker_threads() -> Result<usize, ConfigError> {
    number("RING_WORKER_THREADS", 2, 1)
}

/// Whether logs are for a person (`RING_LOG_FORMAT=text`) and not lines of JSON.
pub fn readable_logs() -> Result<bool, ConfigError> {
    match var("RING_LOG_FORMAT").as_deref() {
        None | Some("json") => Ok(false),
        Some("text") => Ok(true),
        Some(_) => Err(ConfigError("RING_LOG_FORMAT must be json or text".into())),
    }
}

fn trusted_proxies() -> Result<Vec<Network>, ConfigError> {
    let networks = var("TRUSTED_PROXY_NETWORKS").unwrap_or_default();
    networks
        .split(',')
        .map(str::trim)
        .filter(|network| !network.is_empty())
        .map(|network| {
            Network::parse(network).ok_or_else(|| {
                ConfigError(format!(
                    "TRUSTED_PROXY_NETWORKS has {network:?}, which is not a network like 10.0.0.0/16"
                ))
            })
        })
        .collect()
}

/// The WebSocket form of an http address.
fn socket_url(url: &str) -> String {
    match url.strip_prefix("http") {
        Some(rest) => format!("ws{rest}"),
        None => url.to_string(),
    }
}

impl Config {
    pub fn from_env() -> Result<Config, ConfigError> {
        let public_url =
            required_endpoint(&endpoints::RING_BACKEND, "this server's public origin")?;
        let secure = public_url.starts_with("https://");
        let web_url = required_endpoint(&endpoints::RING_PAGES, "the web app origin")?;
        let mut allowed_origins: Vec<String> = var("RING_ALLOWED_ORIGINS")
            .map(|v| v.split(',').filter_map(|o| origin_of(o.trim())).collect())
            .unwrap_or_default();
        if let Some(web_origin) = origin_of(&web_url)
            && !allowed_origins.contains(&web_origin)
        {
            allowed_origins.push(web_origin);
        }

        let key_hex = required(
            "RING_ENCRYPTION_KEY",
            "64 hex characters, the AES-256 key that seals refresh tokens",
        )?;
        let key_bytes = hex::decode(&key_hex)
            .map_err(|_| ConfigError("RING_ENCRYPTION_KEY must be 64 hex characters".into()))?;
        let encryption_key: [u8; 32] = key_bytes.try_into().map_err(|_| {
            ConfigError("RING_ENCRYPTION_KEY must be exactly 32 bytes (64 hex characters)".into())
        })?;

        let accounts_url = accounts_url()?;
        let accounts_pages_url = endpoints::ACCOUNTS_PAGES
            .in_env()
            .map(|url| safe_url(endpoints::ACCOUNTS_PAGES.env, url))
            .transpose()?;
        let accounts_app_id = var("RING_ACCOUNTS_APP_ID").unwrap_or_else(|| "ring".into());
        let accounts_app_secret = required(
            "RING_ACCOUNTS_APP_SECRET",
            "the Silicon Accounts app secret for ring",
        )?;
        let accounts_webhook_secret = var("RING_ACCOUNTS_WEBHOOK_SECRET");
        let ting_url = endpoint(&endpoints::TING_BACKEND)?;

        let livekit_url = http_url(
            "RING_LIVEKIT_URL",
            var("RING_LIVEKIT_URL").unwrap_or_else(|| "http://127.0.0.1:7880".into()),
        )?;
        let livekit_public_url = http_url(
            "RING_LIVEKIT_PUBLIC_URL",
            // Calls go to this server's own address, unless LiveKit runs somewhere else.
            var("RING_LIVEKIT_PUBLIC_URL").unwrap_or_else(|| socket_url(&public_url)),
        )?;
        let livekit_api_key = required("RING_LIVEKIT_API_KEY", "the LiveKit API key")?;
        let livekit_api_secret = required("RING_LIVEKIT_API_SECRET", "the LiveKit API secret")?;
        let media_secret = required(
            "RING_MEDIA_SECRET",
            "the shared secret ring-media uses on /internal/media",
        )?;
        if media_secret.len() < 16 {
            return Err(ConfigError(
                "RING_MEDIA_SECRET must be at least 16 characters".into(),
            ));
        }

        let apns = Self::apns()?;
        let fcm_service_account =
            if let Some(path) = var("RING_FCM_SERVICE_ACCOUNT_FILE") {
                Some(std::fs::read(&path).map_err(|_| {
                    ConfigError("could not read RING_FCM_SERVICE_ACCOUNT_FILE".into())
                })?)
            } else if let Some(b64) = var("RING_FCM_SERVICE_ACCOUNT_BASE64") {
                Some(STANDARD.decode(b64).map_err(|_| {
                    ConfigError("RING_FCM_SERVICE_ACCOUNT_BASE64 is not valid base64".into())
                })?)
            } else {
                None
            };
        let vapid = Self::vapid(&web_url)?;

        Ok(Config {
            bind: address("RING_BIND", "0.0.0.0:8080")?,
            internal_bind: address("RING_INTERNAL_BIND", "0.0.0.0:8081")?,
            database_url: database_url()?,
            database_connections: number("RING_DATABASE_CONNECTIONS", 5, 2)?,
            trusted_proxies: trusted_proxies()?,
            allow_insecure_http: allow_insecure_http(),
            public_url,
            secure,
            web_url,
            allowed_origins,
            encryption_key,
            accounts_url,
            accounts_pages_url,
            accounts_app_id,
            accounts_app_secret,
            accounts_webhook_secret,
            ting_url,
            livekit_url,
            livekit_public_url,
            livekit_api_key,
            livekit_api_secret,
            media_secret,
            apns,
            apns_url: var("RING_APNS_URL")
                .map(|url| safe_url("RING_APNS_URL", url))
                .transpose()?,
            fcm_service_account,
            fcm_url: service_url("RING_FCM_URL", "https://fcm.googleapis.com")?,
            google_token_url: service_url(
                "RING_GOOGLE_TOKEN_URL",
                "https://oauth2.googleapis.com/token",
            )?,
            vapid,
            s3_bucket: var("RING_S3_BUCKET"),
            s3_prefix: var("RING_S3_PREFIX").unwrap_or_default(),
            aws_region: var("AWS_REGION").unwrap_or_else(|| "us-west-1".into()),
            webhook_allow_private: var("RING_WEBHOOK_ALLOW_PRIVATE").as_deref() == Some("1"),
        })
    }

    fn apns() -> Result<Option<ApnsConfig>, ConfigError> {
        let key_pem = if let Some(path) = var("RING_APNS_KEY_FILE") {
            std::fs::read(&path)
                .map_err(|_| ConfigError("could not read RING_APNS_KEY_FILE".into()))?
        } else if let Some(b64) = var("RING_APNS_KEY_BASE64") {
            STANDARD
                .decode(b64)
                .map_err(|_| ConfigError("RING_APNS_KEY_BASE64 is not valid base64".into()))?
        } else {
            return Ok(None);
        };
        Ok(Some(ApnsConfig {
            key_id: required("RING_APNS_KEY_ID", "the APNs signing key id")?,
            team_id: required("RING_APNS_TEAM_ID", "the Apple team id")?,
            bundle_id: var("RING_APNS_BUNDLE_ID")
                .unwrap_or_else(|| "com.teamofsilicons.ring".into()),
            key_pem,
        }))
    }

    fn vapid(web_url: &str) -> Result<Option<VapidConfig>, ConfigError> {
        let (Some(private), Some(public)) =
            (var("RING_VAPID_PRIVATE_KEY"), var("RING_VAPID_PUBLIC_KEY"))
        else {
            return Ok(None);
        };
        let private_key: [u8; 32] = crate::util::b64url_decode(&private)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| {
                ConfigError(
                    "RING_VAPID_PRIVATE_KEY must be the raw 32-byte P-256 scalar, base64url".into(),
                )
            })?;
        let public_bytes = crate::util::b64url_decode(&public)
            .filter(|b| b.len() == 65 && b[0] == 4)
            .ok_or_else(|| {
                ConfigError(
                    "RING_VAPID_PUBLIC_KEY must be the 65-byte uncompressed P-256 point, base64url"
                        .into(),
                )
            })?;
        let subject = var("RING_VAPID_SUBJECT").unwrap_or_else(|| {
            // Push services want an https or mailto contact, which a development site is not.
            if web_url.starts_with("https://") {
                web_url.to_string()
            } else {
                endpoints::RING_PAGES.default.to_string()
            }
        });
        if !(subject.starts_with("mailto:") || subject.starts_with("https://")) {
            return Err(ConfigError(
                "RING_VAPID_SUBJECT must be a mailto: or https: URL".into(),
            ));
        }
        Ok(Some(VapidConfig {
            private_key,
            public_key: crate::util::b64url(&public_bytes),
            subject,
        }))
    }

    /// Made-up settings that reach nobody: every address is a closed port of this computer.
    #[cfg(test)]
    pub fn for_tests() -> Config {
        let nobody = || String::from("http://127.0.0.1:9");
        let here: SocketAddr = ([127, 0, 0, 1], 0).into();
        Config {
            bind: here,
            internal_bind: here,
            database_url: String::new(),
            database_connections: 5,
            trusted_proxies: vec![],
            allow_insecure_http: true,
            public_url: nobody(),
            secure: false,
            web_url: nobody(),
            allowed_origins: vec![],
            encryption_key: [7; 32],
            accounts_url: nobody(),
            accounts_pages_url: Some(nobody()),
            accounts_app_id: "ring".into(),
            accounts_app_secret: "test-app-secret".into(),
            accounts_webhook_secret: Some("whsec_test".into()),
            ting_url: nobody(),
            livekit_url: nobody(),
            livekit_public_url: nobody(),
            livekit_api_key: "test-key".into(),
            livekit_api_secret: "test-secret-of-at-least-32-characters".into(),
            media_secret: "test-media-secret".into(),
            apns: None,
            apns_url: Some(nobody()),
            fcm_service_account: None,
            fcm_url: nobody(),
            google_token_url: nobody(),
            vapid: None,
            s3_bucket: None,
            s3_prefix: "test/".into(),
            aws_region: "us-west-1".into(),
            webhook_allow_private: true,
        }
    }

    /// The web sign-in callback, on this server: the sign-in and session cookies belong to it.
    pub fn web_callback_uri(&self) -> String {
        format!("{}/v1/auth/web/callback", self.public_url)
    }

    pub fn s3_key(&self, kind: &str, id: &str, ext: &str) -> String {
        format!("{}{kind}/{id}.{ext}", self.s3_prefix)
    }
}
