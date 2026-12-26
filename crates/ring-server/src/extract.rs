//! Request extractors: JSON and query bodies with contract-shaped errors, and the signed-in
//! session (Bearer token or `ring_session` cookie with the CSRF header). The Bearer token is a
//! Ring session token, or the access token Silicon Accounts issued for Ring to a Silicon
//! Interface (see `interface`).

use std::net::{IpAddr, SocketAddr};

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{ConnectInfo, FromRequest, FromRequestParts, Query, Request};
use axum::http::{HeaderMap, Method, request::Parts};
use ring_proto::Account;
use serde::de::DeserializeOwned;

use crate::app::AppState;
use crate::db::exec;
use crate::error::ApiError;
use crate::sessions::{self, SessionRow};
use crate::util::{looks_like_session_token, now_ms, sha256_hex};

pub const SESSION_COOKIE: &str = "ring_session";
pub const LOGIN_COOKIE: &str = "ring_login";
pub const CLIENT_HEADER: &str = "x-ring-client";
/// Which of an Interface's installs is asking, with an Accounts access token.
pub const DEVICE_HEADER: &str = "x-ring-device";

/// `Json<T>` whose rejection is the contract's `400 invalid_input`.
pub struct ApiJson<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for ApiJson<T> {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match axum::Json::<T>::from_request(req, state).await {
            Ok(axum::Json(value)) => Ok(ApiJson(value)),
            Err(rejection) => Err(json_rejection(rejection)),
        }
    }
}

/// A JSON body that may also be empty (then `T::default()`), for requests whose fields are all
/// optional.
pub struct JsonOrEmpty<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned + Default> FromRequest<S> for JsonOrEmpty<T> {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = axum::body::Bytes::from_request(req, state)
            .await
            .map_err(|_| ApiError::invalid("The request body could not be read."))?;
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(JsonOrEmpty(T::default()));
        }
        serde_json::from_slice(&bytes)
            .map(JsonOrEmpty)
            .map_err(|e| {
                ApiError::invalid(format!(
                    "The request body does not match the expected shape: {e}"
                ))
            })
    }
}

fn json_rejection(rejection: JsonRejection) -> ApiError {
    let message = match &rejection {
        JsonRejection::JsonDataError(e) => format!(
            "The request body does not match the expected shape: {}",
            e.body_text()
        ),
        JsonRejection::JsonSyntaxError(_) => "The request body is not valid JSON.".to_string(),
        JsonRejection::MissingJsonContentType(_) => {
            "Send the body as JSON with Content-Type: application/json.".to_string()
        }
        _ => "The request body could not be read.".to_string(),
    };
    ApiError::invalid(message)
}

/// `Query<T>` whose rejection is the contract's `400 invalid_input`.
pub struct ApiQuery<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequestParts<S> for ApiQuery<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(value)) => Ok(ApiQuery(value)),
            Err(rejection) => Err(query_rejection(rejection)),
        }
    }
}

fn query_rejection(rejection: QueryRejection) -> ApiError {
    ApiError::invalid(format!(
        "Invalid query parameters: {}",
        rejection.body_text()
    ))
}

pub fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(axum::http::header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.trim())
}

/// Where a session token came from.
pub fn session_token(headers: &HeaderMap) -> Option<(String, bool)> {
    if let Some(value) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let token = value
            .strip_prefix("Bearer ")
            .or_else(|| value.strip_prefix("bearer "))
            .unwrap_or("")
            .trim();
        return Some((token.to_string(), false));
    }
    cookie(headers, SESSION_COOKIE).map(|t| (t.to_string(), true))
}

/// The signed-in device making the request.
pub struct Auth {
    pub session: SessionRow,
    pub account: Account,
    pub via_cookie: bool,
    /// The app making this request tells its user that silicons on a call see their video
    /// (`X-Ring-Supports`).
    pub silicon_video: bool,
    /// It plays audio as Ring stores it.
    pub opus_audio: bool,
}

impl Auth {
    pub fn uuid(&self) -> &str {
        &self.account.uuid
    }

    pub fn device_id(&self) -> &str {
        &self.session.device_id
    }

    pub fn is_silicon(&self) -> bool {
        self.account.kind == ring_proto::AccountKind::Silicon
    }
}

impl FromRequestParts<AppState> for Auth {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        app: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let (token, via_cookie) =
            session_token(&parts.headers).ok_or_else(ApiError::unauthenticated)?;
        if via_cookie && is_mutation(&parts.method) && !parts.headers.contains_key(CLIENT_HEADER) {
            return Err(ApiError::csrf());
        }
        let mut auth = authenticate_any(app, &parts.headers, &token, via_cookie).await?;
        auth.silicon_video = supports(&parts.headers, ring_proto::features::SILICON_VIDEO);
        auth.opus_audio = supports(&parts.headers, ring_proto::features::OPUS_AUDIO);
        Ok(auth)
    }
}

/// Whether the app making the request says it supports `feature`.
fn supports(headers: &HeaderMap, feature: &str) -> bool {
    headers
        .get_all(ring_proto::SUPPORTS_HEADER)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|v| v.trim().eq_ignore_ascii_case(feature))
}

pub fn is_mutation(method: &Method) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
}

/// The caller behind a Ring session token, or behind an Accounts access token for Ring sent as a
/// Bearer token.
pub async fn authenticate_any(
    app: &AppState,
    headers: &HeaderMap,
    token: &str,
    via_cookie: bool,
) -> Result<Auth, ApiError> {
    if !via_cookie && crate::interface::looks_like_access_token(token) {
        let install = crate::interface::install(headers)?;
        return crate::interface::authenticate(app, token, install).await;
    }
    authenticate(app, token, via_cookie).await
}

/// The caller behind a Ring session token.
pub async fn authenticate(app: &AppState, token: &str, via_cookie: bool) -> Result<Auth, ApiError> {
    if !looks_like_session_token(token) {
        return Err(ApiError::unauthenticated());
    }
    let hash = sha256_hex(token.as_bytes());
    let mut conn = app.db.conn().await?;
    let found = sessions::by_token_hash(&mut conn, &hash).await?;
    let (session, account) = found.ok_or_else(ApiError::unauthenticated)?;
    let now = now_ms();
    if session.revoked_at.is_some() || session.expires_at <= now {
        return Err(ApiError::session_expired());
    }
    if session.last_seen_at.is_none_or(|t| now - t > 60_000) {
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
        via_cookie,
        silicon_video: false,
        opus_audio: false,
    })
}

/// A range of addresses. IPv4 is kept in its IPv6 form, so both ways to write one address are equal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Network {
    base: u128,
    mask: u128,
}

fn bits(ip: IpAddr) -> u128 {
    match ip {
        IpAddr::V4(ip) => ip.to_ipv6_mapped().to_bits(),
        IpAddr::V6(ip) => ip.to_bits(),
    }
}

impl Network {
    /// `10.0.0.0/16`, `2001:db8::/32`, or one address.
    pub fn parse(text: &str) -> Option<Network> {
        let (address, length) = match text.split_once('/') {
            Some((address, length)) => (address, Some(length)),
            None => (text, None),
        };
        let ip: IpAddr = address.trim().parse().ok()?;
        let longest = if ip.is_ipv4() { 32 } else { 128 };
        let length: u32 = match length {
            Some(length) => length.trim().parse().ok().filter(|l| *l <= longest)?,
            None => longest,
        };
        let mask = u128::MAX.checked_shl(longest - length).unwrap_or(0);
        Some(Network {
            base: bits(ip) & mask,
            mask,
        })
    }

    fn contains(&self, ip: IpAddr) -> bool {
        bits(ip) & self.mask == self.base
    }
}

/// The caller's address. Anyone can send `X-Forwarded-For`, so it counts only from our own proxies
/// (`TRUSTED_PROXY_NETWORKS`), which add the address they heard from at its end: the last one that is
/// not a proxy of ours is the caller, whatever was written before it. `None` when only proxies of ours
/// are known: nobody may be counted by those, because everybody comes through them.
pub fn client_ip(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    proxies: &[Network],
) -> Option<IpAddr> {
    let ours = |ip: IpAddr| proxies.iter().any(|network| network.contains(ip));
    let mut caller = peer?.ip().to_canonical();
    let forwarded: Vec<&[u8]> = headers
        .get_all("x-forwarded-for")
        .iter()
        .flat_map(|line| line.as_bytes().split(|b| *b == b','))
        .collect();
    for entry in forwarded.into_iter().rev() {
        if !ours(caller) {
            break;
        }
        // Nobody vouches for what is written before something unreadable.
        match forwarded_address(entry) {
            Some(ip) => caller = ip,
            None => break,
        }
    }
    (!ours(caller)).then_some(caller)
}

/// One address in the header, which may come with a port.
fn forwarded_address(entry: &[u8]) -> Option<IpAddr> {
    let entry = std::str::from_utf8(entry).ok()?.trim();
    let ip = match entry.parse::<IpAddr>() {
        Ok(ip) => ip,
        Err(_) => entry.parse::<SocketAddr>().ok()?.ip(),
    };
    Some(ip.to_canonical())
}

/// The peer address, when the server was started with connect info.
pub struct Peer(pub Option<SocketAddr>);

impl<S: Send + Sync> FromRequestParts<S> for Peer {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Peer(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|c| c.0),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(peer: &str, lines: &[&str], proxies: &str) -> String {
        let mut headers = HeaderMap::new();
        for line in lines {
            headers.append("x-forwarded-for", line.parse().unwrap());
        }
        let proxies: Vec<Network> = proxies
            .split(',')
            .filter(|n| !n.is_empty())
            .map(|n| Network::parse(n.trim()).unwrap())
            .collect();
        let peer = SocketAddr::new(peer.parse().unwrap(), 4000);
        client_ip(&headers, Some(peer), &proxies).map_or("nobody".into(), |ip| ip.to_string())
    }

    #[test]
    fn the_caller_is_the_last_address_that_is_not_our_proxy() {
        let ours = "10.0.0.0/16, 2001:db8:1::/48";
        // What the caller wrote itself stands before what the load balancer added.
        assert_eq!(
            caller("10.0.3.4", &["1.1.1.1, 203.0.113.9"], ours),
            "203.0.113.9"
        );
        assert_eq!(
            caller("10.0.3.4", &["1.1.1.1", "203.0.113.9, 10.0.7.7"], ours),
            "203.0.113.9"
        );
        assert_eq!(
            caller("2001:db8:1::5", &["2001:db8:2::9"], ours),
            "2001:db8:2::9"
        );
        assert_eq!(
            caller("10.0.3.4", &["203.0.113.9:5123"], ours),
            "203.0.113.9"
        );
        // IPv4 in its IPv6 form is the same address, as the peer and in the header.
        assert_eq!(
            caller("::ffff:10.0.3.4", &["::ffff:203.0.113.9"], ours),
            "203.0.113.9"
        );
        assert_eq!(
            caller("10.0.3.4", &["203.0.113.9, ::ffff:10.0.7.7"], ours),
            "203.0.113.9"
        );
        // Nothing before an unreadable entry counts.
        assert_eq!(
            caller("10.0.3.4", &["203.0.113.9, unknown"], ours),
            "nobody"
        );
        // Everybody shares the load balancer's own address, so it is never the caller.
        assert_eq!(caller("10.0.3.4", &[], ours), "nobody");
        assert_eq!(caller("10.0.3.4", &["10.0.7.7"], ours), "nobody");
    }

    #[test]
    fn nobody_else_can_name_an_address() {
        assert_eq!(
            caller("203.0.113.9", &["1.1.1.1"], "10.0.0.0/16"),
            "203.0.113.9"
        );
        assert_eq!(caller("10.0.3.4", &["1.1.1.1"], ""), "10.0.3.4");
        assert_eq!(caller("127.0.0.1", &["1.1.1.1"], ""), "127.0.0.1");
    }

    #[test]
    fn networks_are_read_strictly() {
        let one = Network::parse("192.0.2.7").unwrap();
        assert!(one.contains("192.0.2.7".parse().unwrap()));
        assert!(!one.contains("192.0.2.8".parse().unwrap()));
        let all = Network::parse("0.0.0.0/0").unwrap();
        assert!(all.contains("203.0.113.9".parse().unwrap()));
        assert!(!all.contains("2001:db8::1".parse().unwrap()));
        assert!(
            Network::parse("::/0")
                .unwrap()
                .contains("2001:db8::1".parse().unwrap())
        );
        for wrong in [
            "",
            "10.0.0.0/33",
            "10.0.0/8",
            "::/129",
            "10.0.0.0/",
            "vpc",
            "10.0.0.0/-1",
        ] {
            assert_eq!(Network::parse(wrong), None, "{wrong}");
        }
    }
}
