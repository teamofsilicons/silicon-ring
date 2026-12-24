//! Webhooks to a Silicon Interface's backend: the push of a client that has no APNs, FCM or Web
//! Push of its own on Ring. An Interface registers a URL and a secret on its device
//! (`PushKind::Webhook`), and Ring sends it the same payloads its own apps get, signed.
//!
//! The URL comes from a caller, so Ring only ever connects to public addresses over https: a name
//! is resolved here and every private, loopback or otherwise special address is left out before
//! connecting, on every delivery. Redirects are not followed.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, Mac};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::app::App;
use crate::error::{ApiError, ApiResult};

pub const TIMESTAMP_HEADER: &str = "X-Ring-Timestamp";
pub const SIGNATURE_HEADER: &str = "X-Ring-Signature";
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_URL: usize = 1024;
const SECRET_LEN: std::ops::RangeInclusive<usize> = 32..=256;
const SEAL_AAD: &[u8] = b"ring:interface-webhook";

/// What an Interface sends as the push `token`, as JSON.
#[derive(Deserialize)]
struct Registration {
    url: String,
    secret: String,
}

/// What Ring keeps. The secret is sealed like every other secret in the database.
#[derive(Serialize, Deserialize)]
struct Stored {
    url: String,
    sealed: String,
}

/// Where to send, and what to sign with.
pub struct Target {
    pub url: url::Url,
    secret: String,
}

impl Target {
    /// `v1=` and the hex HMAC-SHA256 of `<timestamp>.<body>`.
    pub fn sign(&self, timestamp: i64, body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(self.secret.as_bytes())
            .expect("HMAC takes a key of any length");
        mac.update(timestamp.to_string().as_bytes());
        mac.update(b".");
        mac.update(body);
        format!("v1={}", hex::encode(mac.finalize().into_bytes()))
    }
}

/// True for an address on the public internet.
fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_multicast()
                || ip.is_broadcast()
                || ip.is_documentation()
                || a == 0
                || a >= 240
                // Shared (carrier) space, IETF protocol assignments, 6to4 relays, benchmarking.
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 192 && b == 88 && c == 99)
                || (a == 198 && (18..20).contains(&b)))
        }
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return public(IpAddr::V4(v4));
            }
            let s = ip.segments();
            // Only global unicast (2000::/3), without the parts of it that lead elsewhere:
            // Teredo and other IETF assignments, documentation, and 6to4.
            (s[0] & 0xe000) == 0x2000
                && !(s[0] == 0x2001 && s[1] < 0x0200)
                && !(s[0] == 0x2001 && s[1] == 0x0db8)
                && s[0] != 0x2002
                && s[0] != 0x3fff
        }
    }
}

/// Resolves names to public addresses only.
struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|a| public(a.ip()))
                .collect();
            if found.is_empty() {
                return Err("the webhook host has no public address".into());
            }
            Ok(Box::new(found.into_iter()) as Addrs)
        })
    }
}

/// The client webhooks go out with. `allow_private` (a development server only) drops the address
/// checks and https.
pub fn client(allow_private: bool) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .user_agent(concat!("ring-server/", env!("CARGO_PKG_VERSION")));
    if !allow_private {
        builder = builder.https_only(true).dns_resolver(Arc::new(PublicOnly));
    }
    builder.build().map_err(|e| e.to_string())
}

fn check_url(url: &str, allow_private: bool) -> Result<url::Url, &'static str> {
    if url.len() > MAX_URL {
        return Err("The webhook url is too long.");
    }
    let parsed = url::Url::parse(url).map_err(|_| "The webhook url is not a URL.")?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("The webhook url must not carry a user name or password.");
    }
    if allow_private && parsed.scheme() == "http" {
        return Ok(parsed);
    }
    if parsed.scheme() != "https" {
        return Err("The webhook url must be https.");
    }
    // A literal address never reaches the resolver, so it is checked here.
    let reachable = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => public(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => public(IpAddr::V6(ip)),
        Some(url::Host::Domain(name)) => name.contains('.') && !name.ends_with(".localhost"),
        None => false,
    };
    if !reachable {
        return Err("The webhook url must be on the public internet.");
    }
    Ok(parsed)
}

/// Checks an Interface's registration and returns what to store for it.
pub fn store(app: &App, token: &str) -> ApiResult<String> {
    let reg: Registration = serde_json::from_str(token).map_err(|_| {
        ApiError::invalid("A webhook token is JSON: {\"url\":\"https://…\",\"secret\":\"…\"}.")
    })?;
    let url = check_url(&reg.url, app.config.webhook_allow_private).map_err(ApiError::invalid)?;
    if !SECRET_LEN.contains(&reg.secret.len()) {
        return Err(ApiError::invalid(
            "The webhook secret must be 32–256 characters.",
        ));
    }
    let sealed = STANDARD.encode(app.sealer.seal_str(&reg.secret, SEAL_AAD));
    serde_json::to_string(&Stored {
        url: url.into(),
        sealed,
    })
    .map_err(|_| ApiError::internal())
}

pub fn open(app: &App, stored: &str) -> Option<Target> {
    let stored: Stored = serde_json::from_str(stored).ok()?;
    let sealed = STANDARD.decode(stored.sealed).ok()?;
    Some(Target {
        url: check_url(&stored.url, app.config.webhook_allow_private).ok()?,
        secret: app.sealer.open_str(&sealed, SEAL_AAD)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "198.18.0.1",
            "::1",
            "::",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "fe80::1",
            "fd00:ec2::254",
            "64:ff9b::7f00:1",
            "2001:db8::1",
            "2002:7f00:1::",
        ] {
            assert!(!public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "1.1.1.1",
            "13.57.4.48",
            "2606:4700:4700::1111",
            "::ffff:1.1.1.1",
        ] {
            assert!(public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn urls() {
        assert!(check_url("https://beetle.example.com/ring?x=1", false).is_ok());
        assert!(check_url("https://1.1.1.1/ring", false).is_ok());
        for url in [
            "http://beetle.example.com/ring",
            "https://user:pass@beetle.example.com/",
            "https://localhost/ring",
            "https://a.localhost/ring",
            "https://127.0.0.1/ring",
            "https://2130706433/ring",
            "https://0x7f.1/ring",
            "https://[::1]/ring",
            "https://[::ffff:10.0.0.1]/ring",
            "file:///etc/passwd",
            "nonsense",
        ] {
            assert!(check_url(url, false).is_err(), "{url}");
        }
        assert!(check_url("http://127.0.0.1:9/ring", true).is_ok());
    }

    #[test]
    fn signs_timestamp_and_body() {
        let target = Target {
            url: "https://beetle.example.com/".parse().unwrap(),
            secret: "0123456789abcdef0123456789abcdef".into(),
        };
        // printf '1700000000.{"type":"call.missed"}' | openssl dgst -sha256 -hmac <secret>
        assert_eq!(
            target.sign(1_700_000_000, br#"{"type":"call.missed"}"#),
            "v1=3ad76cb8b2442d25c687d17557c4e68b9f246066dd3c15c844664ed613890641"
        );
    }

    #[tokio::test]
    async fn never_resolves_to_this_host() {
        let name: Name = "localhost".parse().unwrap();
        assert!(PublicOnly.resolve(name).await.is_err());
    }
}
