//! A sign-in that ends at Accounts ends here: when its message comes late, twice or never, and on a
//! call. On a real Postgres (`db::testing`), with stand-ins for Accounts and LiveKit.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use ring_proto::{AcceptCall, CreateCall, InviteToCall};
use serde_json::json;
use tower::ServiceExt;

use crate::accounts::seal_refresh;
use crate::app::{AppState, testing};
use crate::calls::engine;
use crate::db::testing::{TestDb, database};
use crate::db::{exec, value, values};
use crate::extract::{Auth, authenticate};
use crate::util::{now_ms, sha256_hex};
use crate::{events, sessions, timers};

/// What the stand-ins are told, and what they were asked.
#[derive(Default)]
struct Outside {
    /// Accounts answers nothing but 503.
    silent: AtomicBool,
    /// Accounts says that every sign-in is over.
    over: AtomicBool,
    /// Base URL of this stand-in (used as OIDC issuer).
    issuer: Mutex<String>,
    asked: Mutex<Vec<String>>,
}

const TEST_ED25519_PUB_X: &str = "IVL40Zt5HSRFMkLhXy6rbLfP-ntqXtMAl5YOBpiB2xI";

fn test_access_token(issuer: &str, uuid: &str, jti: &str) -> String {
    let mut der = vec![
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    der.extend_from_slice(&[0x42u8; 32]);
    let now = now_ms() / 1000;
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::EdDSA);
    header.kid = Some("test-key".into());
    let claims = json!({
        "iss": issuer,
        "aud": "ring",
        "sub": uuid,
        "iat": now,
        "nbf": now,
        "exp": now + 900,
        "jti": jti,
        "client_id": "ring",
        "token_type": "access_token",
        "kind": "carbon",
        "id": format!("c:{uuid}"),
        "scope": "profile",
        "mid": format!("ring:{uuid}"),
        "fid": format!("fam_{uuid}"),
    });
    jsonwebtoken::encode(
        &header,
        &claims,
        &jsonwebtoken::EncodingKey::from_ed_der(&der),
    )
    .unwrap()
}

async fn outside(told: Arc<Outside>, request: Request) -> Response {
    let path = request.uri().path().to_string();
    let body = axum::body::to_bytes(request.into_body(), 1 << 16)
        .await
        .unwrap();
    told.asked
        .lock()
        .unwrap()
        .push(format!("{path} {}", String::from_utf8_lossy(&body)));
    let issuer = told.issuer.lock().unwrap().clone();
    if path == "/.well-known/openid-configuration" {
        if told.silent.load(Ordering::Relaxed) {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        return Json(json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/authorize"),
            "token_endpoint": format!("{issuer}/v1/oauth/token"),
            "jwks_uri": format!("{issuer}/.well-known/jwks.json"),
        }))
        .into_response();
    }
    if path.ends_with("jwks.json") || path.ends_with("/jwks") {
        if told.silent.load(Ordering::Relaxed) {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        return Json(json!({
            "issuer": issuer,
            "keys": [{
                "kty": "OKP",
                "crv": "Ed25519",
                "use": "sig",
                "alg": "EdDSA",
                "kid": "test-key",
                "x": TEST_ED25519_PUB_X,
            }]
        }))
        .into_response();
    }
    if path.starts_with("/v1/accounts/") {
        let uuid = path.rsplit('/').next().unwrap_or("two");
        return Json(json!({
            "uuid": uuid,
            "id": format!("c:{uuid}"),
            "kind": "carbon",
            "display_name": uuid,
            "status": "active",
            "version": 1,
        }))
        .into_response();
    }
    if path != "/v1/oauth/introspect" {
        // LiveKit's empty answer.
        return ([("content-type", "application/protobuf")], Vec::new()).into_response();
    }
    if told.silent.load(Ordering::Relaxed) {
        let error = json!({"error": {"code": "unavailable", "message": "not now"}});
        return (StatusCode::SERVICE_UNAVAILABLE, Json(error)).into_response();
    }
    let now = now_ms() / 1000;
    if told.over.load(Ordering::Relaxed) {
        return Json(json!({"active": false})).into_response();
    }
    let body_str = String::from_utf8_lossy(&body);
    let is_refresh = body_str.contains("token=sar_");
    if is_refresh {
        return Json(json!({"active": true, "token_type": "refresh_token"})).into_response();
    }
    let sub = if body_str.contains("token=eyJ") {
        // Extract sub from the JWT payload so any test account uuid works.
        use base64::Engine as _;
        body_str
            .split("token=")
            .nth(1)
            .and_then(|t| t.split('&').next())
            .and_then(|jwt| jwt.split('.').nth(1))
            .and_then(|p| {
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(p)
                    .ok()
            })
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v["sub"].as_str().map(str::to_owned))
            .unwrap_or_else(|| "two".into())
    } else {
        "two".into()
    };
    Json(json!({
        "active": true,
        "sub": sub,
        "client_id": "ring",
        "aud": "ring",
        "iss": issuer,
        "token_type": "access_token",
        "iat": now,
        "exp": now + 900,
        "id": format!("c:{sub}"),
        "kind": "carbon",
    }))
    .into_response()
}

fn token(device: &str) -> String {
    format!("rst_{}", sha256_hex(device.as_bytes()))
}

struct Stage {
    test: TestDb,
    told: Arc<Outside>,
    /// Two copies of the server on one database.
    copies: [AppState; 2],
}

impl Stage {
    /// The carbons `one`, `two` and `three`, signed in on `dev_one`, `dev_two` and `dev_three`.
    async fn new() -> Option<Stage> {
        let test = database().await?;
        let told = Arc::new(Outside::default());
        let state = told.clone();
        let router =
            axum::Router::new().fallback(move |request: Request| outside(state.clone(), request));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        *told.issuer.lock().unwrap() = url.clone();
        tokio::spawn(async move { axum::serve(listener, router).await });
        let copy = |db| {
            testing::with(db, |config| {
                config.accounts_url = url.clone();
                config.livekit_url = url.clone();
            })
        };
        let copies = [
            copy(test.db.clone()),
            copy(crate::db::Db::new(&test.url, 5).unwrap()),
        ];
        let mut conn = test.db.conn().await.unwrap();
        for uuid in ["one", "two", "three"] {
            let device = format!("dev_{uuid}");
            exec!(
                conn,
                "INSERT INTO accounts (uuid, id, kind, on_ring, profile_checked_at, lookup_checked_at, updated_at)
                 VALUES ($1, 'c:' || $1, 'carbon', TRUE, $2, $2, 1)",
                uuid,
                now_ms()
            )
            .unwrap();
            crate::settings::ensure_row(&mut conn, uuid).await.unwrap();
            exec!(
                conn,
                "INSERT INTO sessions (device_id, token_hash, account_uuid, platform, created_at, last_seen_at, expires_at,
                   refresh_sealed, signed_in_at, introspected_at) VALUES ($1, $2, $3, 'ios', 1, $4, $5, $6, 1, $4)",
                &device,
                sha256_hex(token(&device).as_bytes()),
                uuid,
                now_ms(),
                i64::MAX,
                seal_refresh(&copies[0], &device, &format!("sar_{uuid}"))
            )
            .unwrap();
        }
        drop(conn);
        Some(Stage { test, told, copies })
    }

    /// A signed message of Accounts about the account `two`.
    async fn message(&self, id: &str, kind: &str) -> StatusCode {
        let at = now_ms() / 1000;
        let body = json!({
            "event_id": id, "type": kind, "app_id": "ring", "silicon": null,
            "occurred_at": crate::util::time(now_ms()),
            "data": {"uuid": "two", "membership_id": "m", "reason": "stk_rotated"},
        })
        .to_string();
        let signature = silicon_accounts_client::sign_webhook("whsec_test", at, body.as_bytes());
        let request = Request::post("/v1/accounts/webhook")
            .header(silicon_accounts_client::TIMESTAMP_HEADER, at)
            .header(silicon_accounts_client::SIGNATURE_HEADER, signature)
            .body(axum::body::Body::from(body))
            .unwrap();
        let router = crate::router::build(self.copies[0].clone());
        router.oneshot(request).await.unwrap().status()
    }

    /// What each copy answers a device.
    async fn me(&self, device: &str) -> [u16; 2] {
        let mut seen = [0; 2];
        for (copy, seen) in self.copies.iter().zip(&mut seen) {
            let request = Request::get("/v1/me")
                .header(header::AUTHORIZATION, format!("Bearer {}", token(device)))
                .body(axum::body::Body::empty())
                .unwrap();
            let router = crate::router::build(copy.clone());
            *seen = router.oneshot(request).await.unwrap().status().as_u16();
        }
        seen
    }

    async fn on(&self, device: &str) -> Auth {
        authenticate(&self.copies[0], &token(device), false)
            .await
            .unwrap()
    }

    /// A call of all three that runs, and the work due on it gets done.
    async fn call_of_three(&self) -> String {
        let app = &self.copies[0];
        tokio::spawn(events::listen(app.clone()));
        tokio::spawn(timers::worker(app.clone()));
        let one = self.on("dev_one").await;
        let made: CreateCall = serde_json::from_value(json!({"to": "c:two"})).unwrap();
        let ringid = engine::create(app, &one, made).await.unwrap().call.ringid;
        let invited: InviteToCall = serde_json::from_value(json!({"to": "c:three"})).unwrap();
        for device in ["dev_two", "dev_three"] {
            if device == "dev_three" {
                engine::invite(app, &one, &ringid, invited.clone())
                    .await
                    .unwrap();
            }
            let answer = AcceptCall::default();
            engine::accept(app, &self.on(device).await, &ringid, answer)
                .await
                .unwrap();
        }
        assert_eq!(self.on_call(&ringid).await, ["one", "three", "two"]);
        ringid
    }

    async fn on_call(&self, ringid: &str) -> Vec<String> {
        let mut conn = self.test.db.conn().await.unwrap();
        values!(
            conn,
            "SELECT account_uuid FROM participants WHERE ringid = $1 AND state = 'joined' ORDER BY account_uuid",
            ringid
        )
        .unwrap()
    }

    /// How often LiveKit was asked to take this device out of the room, once that has happened `times`.
    async fn taken_out(&self, device: &str, times: usize) -> usize {
        let mut count = 0;
        for _ in 0..50 {
            count = {
                let asked = self.told.asked.lock().unwrap();
                asked
                    .iter()
                    .filter(|a| a.contains("/RemoveParticipant") && a.contains(device))
                    .count()
            };
            if count >= times {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        count
    }

    async fn end(self) {
        for copy in &self.copies {
            copy.stopping.cancel();
            copy.tasks.close();
            copy.tasks.wait().await;
            copy.stopping_done.cancel();
        }
        self.copies[1].db.close().await;
        self.test.remove().await;
    }
}

#[tokio::test]
async fn a_sign_out_that_accounts_could_not_confirm_is_not_forgotten() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    stage.told.over.store(true, Ordering::Relaxed);
    stage.told.silent.store(true, Ordering::Relaxed);
    // Accounts sends again what was answered with an error.
    let first = stage.message("evt_1", "membership.signed_out").await;
    assert!(first.is_server_error(), "{first}");
    stage.told.silent.store(false, Ordering::Relaxed);
    let again = stage.message("evt_1", "membership.signed_out").await;
    assert!(again.is_success(), "{again}");
    assert_eq!(stage.me("dev_two").await, [401, 401]);
    assert_eq!(stage.me("dev_one").await, [200, 200]);
    // Twice does no harm.
    let twice = stage.message("evt_1", "membership.signed_out").await;
    assert!(twice.is_success(), "{twice}");
    stage.end().await;
}

#[tokio::test]
async fn a_sign_out_of_another_sign_in_ends_nothing_here() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    let answer = stage.message("evt_1", "membership.signed_out").await;
    assert!(answer.is_success(), "{answer}");
    assert_eq!(stage.me("dev_two").await, [200, 200]);
    stage.end().await;
}

#[tokio::test]
async fn removed_access_ends_the_sign_in_at_every_copy() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    let answer = stage.message("evt_1", "membership.access_removed").await;
    assert!(answer.is_success(), "{answer}");
    assert_eq!(stage.me("dev_two").await, [401, 401]);
    assert_eq!(stage.me("dev_one").await, [200, 200]);
    let mut conn = stage.test.db.conn().await.unwrap();
    let on_ring: bool = value!(conn, "SELECT on_ring FROM accounts WHERE uuid = 'two'").unwrap();
    assert!(!on_ring);
    drop(conn);
    stage.end().await;
}

/// No message at all: Accounts gave up, or one crossed with the sign-in.
#[tokio::test]
async fn a_sign_out_nobody_told_us_about_is_found() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    let app = &stage.copies[0];
    stage.told.over.store(true, Ordering::Relaxed);
    // Confirmed a moment ago, so nobody is asked about.
    sessions::check_sign_ins(app).await.unwrap();
    assert_eq!(stage.me("dev_two").await, [200, 200]);
    let mut conn = stage.test.db.conn().await.unwrap();
    exec!(
        conn,
        "UPDATE sessions SET introspected_at = $1 WHERE device_id = 'dev_two'",
        now_ms() - 3_700_000
    )
    .unwrap();
    // Accounts is away, which ends nothing.
    stage.told.silent.store(true, Ordering::Relaxed);
    sessions::check_sign_ins(app).await.unwrap();
    assert_eq!(stage.me("dev_two").await, [200, 200]);
    stage.told.silent.store(false, Ordering::Relaxed);
    sessions::check_sign_ins(app).await.unwrap();
    assert_eq!(stage.me("dev_two").await, [401, 401]);
    assert_eq!(stage.me("dev_one").await, [200, 200]);
    assert!(sessions::over(app, "dev_two").await);
    assert!(!sessions::over(app, "dev_one").await);
    drop(conn);
    stage.end().await;
}

/// Ring cannot tell which of a person's Interfaces was signed out, so each has to show its token again.
#[tokio::test]
async fn after_a_sign_out_an_interface_shows_its_token_again() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    let mut conn = stage.test.db.conn().await.unwrap();
    let later = now_ms() + 1_800_000;
    exec!(
        conn,
        "UPDATE sessions SET interface = TRUE, refresh_sealed = NULL, expires_at = $1, webhook_until = $1 + 1 WHERE device_id = 'dev_two'",
        later
    )
    .unwrap();
    assert!(!sessions::over(&stage.copies[1], "dev_two").await);
    let answer = stage.message("evt_1", "membership.signed_out").await;
    assert!(answer.is_success(), "{answer}");
    assert!(sessions::over(&stage.copies[1], "dev_two").await);
    let webhook_until: i64 = value!(
        conn,
        "SELECT webhook_until FROM sessions WHERE device_id = 'dev_two'"
    )
    .unwrap();
    assert_eq!(webhook_until, later);
    drop(conn);
    stage.end().await;
}

#[tokio::test]
async fn whoever_loses_access_is_off_the_call_and_the_others_go_on() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    let ringid = stage.call_of_three().await;
    let answer = stage.message("evt_1", "membership.access_removed").await;
    assert!(answer.is_success(), "{answer}");
    assert_eq!(stage.on_call(&ringid).await, ["one", "three"]);
    assert_eq!(stage.taken_out("dev_two", 1).await, 1);
    // LiveKit still takes the token from before for a while.
    let identity = crate::livekit::carbon_identity("two", "dev_two");
    let app = &stage.copies[0];
    engine::media_joined(app, &ringid, &identity).await.unwrap();
    assert_eq!(stage.taken_out("dev_two", 2).await, 2);
    let identity = crate::livekit::carbon_identity("three", "dev_three");
    engine::media_joined(app, &ringid, &identity).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    // Not somebody who is on the call, even when that was planned before they answered again.
    engine::remove_from_room(app, &ringid, &identity)
        .await
        .unwrap();
    assert_eq!(stage.taken_out("dev_three", 0).await, 0);
    assert_eq!(stage.taken_out("dev_one", 0).await, 0);
    stage.end().await;
}

#[tokio::test]
async fn only_the_device_that_is_signed_out_leaves_the_call() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    let ringid = stage.call_of_three().await;
    let app = &stage.copies[0];
    let mut conn = stage.test.db.conn().await.unwrap();
    // Another device of `two`, which carries nothing.
    exec!(
        conn,
        "INSERT INTO sessions (device_id, token_hash, account_uuid, created_at, last_seen_at, expires_at, signed_in_at)
         VALUES ('dev_other', 'other', 'two', 1, 1, $1, 1)",
        i64::MAX
    )
    .unwrap();
    drop(conn);
    sessions::revoke_session(app, "dev_other", "revoked_by_user", false)
        .await
        .unwrap();
    assert_eq!(stage.on_call(&ringid).await, ["one", "three", "two"]);
    sessions::revoke_session(app, "dev_two", "revoked_by_user", false)
        .await
        .unwrap();
    assert_eq!(stage.on_call(&ringid).await, ["one", "three"]);
    assert_eq!(stage.taken_out("dev_two", 1).await, 1);
    stage.end().await;
}

#[tokio::test]
async fn health_and_ready_answer_plain_ok_without_version() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    let app = &stage.copies[0];
    for path in ["/healthz", "/health", "/readyz"] {
        let resp = crate::router::build(app.clone())
            .oneshot(Request::get(path).body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body, json!({"status": "ok"}), "{path}: {body}");
    }
    stage.end().await;
}

#[tokio::test]
async fn interface_tokens_cached_with_503_when_accounts_away_and_sign_out_reaches_interface() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    let app = &stage.copies[0];
    let iface_uuid = "00000000-0000-4000-8000-000000000002";
    {
        let mut conn = stage.test.db.conn().await.unwrap();
        exec!(
            conn,
            "INSERT INTO accounts (uuid, id, kind, on_ring, profile_checked_at, lookup_checked_at, updated_at)
             VALUES ($1, 'c:iface', 'carbon', TRUE, $2, $2, $2)",
            iface_uuid,
            now_ms()
        )
        .unwrap();
        crate::settings::ensure_row(&mut conn, iface_uuid)
            .await
            .unwrap();
    }
    let issuer = stage.told.issuer.lock().unwrap().clone();
    let jwt1 = test_access_token(&issuer, iface_uuid, "jti-1");
    let jwt2 = test_access_token(&issuer, iface_uuid, "jti-2");

    let call_me = async |tok: &str| {
        let req = Request::get("/v1/me")
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .header(crate::extract::DEVICE_HEADER, "install-checker-1")
            .body(axum::body::Body::empty())
            .unwrap();
        crate::router::build(app.clone())
            .oneshot(req)
            .await
            .unwrap()
            .status()
    };

    // 10 requests with the same Interface access token should ask Accounts /introspect only once.
    stage.told.asked.lock().unwrap().clear();
    for _ in 0..10 {
        assert_eq!(call_me(&jwt1).await, StatusCode::OK);
    }
    let introspects = stage
        .told
        .asked
        .lock()
        .unwrap()
        .iter()
        .filter(|a| a.starts_with("/v1/oauth/introspect"))
        .count();
    assert_eq!(
        introspects, 1,
        "10 requests with one Interface token should introspect once, got {introspects}"
    );

    // Accounts away -> an unknown Interface token gets 503 (never 200 or 401).
    stage.told.silent.store(true, Ordering::Relaxed);
    assert_eq!(call_me(&jwt2).await, StatusCode::SERVICE_UNAVAILABLE);
    stage.told.silent.store(false, Ordering::Relaxed);

    // Sign-out reaches Interface and open WebSocket: Accounts marks token inactive and sends
    // webhook -> Interface gets 401 immediately and an open socket for dev_two gets session.revoked.
    tokio::spawn(events::listen(app.clone()));
    let mut sock_rx = app.hub.test_watch("two", "dev_two");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while !app.hub.is_listening() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    stage.told.over.store(true, Ordering::Relaxed);
    let wh = stage.message("evt_iface_1", "membership.signed_out").await;
    assert!(wh.is_success(), "{wh}");
    let (frame, close) = tokio::time::timeout(std::time::Duration::from_secs(3), sock_rx.recv())
        .await
        .expect("socket should receive sign-out promptly")
        .unwrap();
    assert!(close, "socket must be closed on sign-out");
    assert!(frame.contains("session.revoked"), "{frame}");

    // Now send membership.signed_out specifically for iface_uuid -> Interface token returns 401!
    let at = now_ms() / 1000;
    let wh_body = json!({
        "event_id": "evt_iface_2",
        "type": "membership.signed_out",
        "app_id": "ring",
        "silicon": null,
        "occurred_at": crate::util::time(now_ms()),
        "data": {"uuid": iface_uuid, "membership_id": "m", "reason": "stk_rotated"},
    })
    .to_string();
    let sig = silicon_accounts_client::sign_webhook("whsec_test", at, wh_body.as_bytes());
    let wh_req = Request::post("/v1/accounts/webhook")
        .header(silicon_accounts_client::TIMESTAMP_HEADER, at)
        .header(silicon_accounts_client::SIGNATURE_HEADER, sig)
        .body(axum::body::Body::from(wh_body))
        .unwrap();
    let wh_resp = crate::router::build(app.clone())
        .oneshot(wh_req)
        .await
        .unwrap();
    assert!(wh_resp.status().is_success(), "{}", wh_resp.status());
    assert_eq!(call_me(&jwt1).await, StatusCode::UNAUTHORIZED);

    stage.end().await;
}
