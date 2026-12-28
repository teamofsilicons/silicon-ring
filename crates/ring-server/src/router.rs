//! Routes, CORS, and the small public endpoints (`/healthz`, `/readyz`, `/v1/meta`, the Interface
//! guide, account lookup).

use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::{DefaultBodyLimit, MatchedPath, Path, State};
use axum::http::{
    Extensions, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Version, header,
};
use axum::middleware;
use axum::routing::{delete, get, patch, post, put};
use ring_proto::{AccountLookup, Health, Limits, Meta, RedirectUris};
use serde_json::Value;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::{Predicate, SizeAbove};
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::set_header::SetResponseHeaderLayer;

use crate::app::AppState;
use crate::calls::api as calls;
use crate::error::{ApiError, ApiResult};
use crate::extract::Auth;
use crate::{
    blocks, deletion, hooks, idempotency, media, realtime, recordings, sessions, settings, ting,
    transcript, voicemail,
};

/// Smaller answers gain nothing from being compressed.
const COMPRESS_ABOVE_BYTES: u16 = 1024;
/// Postgres answers in milliseconds, or this copy is of no use right now.
const READY_WITHIN: Duration = Duration::from_secs(2);

/// What only ring-media and LiveKit may reach, on a port of its own (`RING_INTERNAL_BIND`).
pub fn internal(app: AppState) -> Router {
    Router::new()
        .route("/health", get(health_snapshot))
        .route("/healthz", get(health))
        .route("/readyz", get(ready))
        .route("/internal/media", get(media::internal_media))
        .route("/internal/livekit/webhook", post(hooks::livekit_webhook))
        .fallback(|| async { ApiError::not_found("Route") })
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .layer(middleware::from_fn_with_state(app.clone(), count_requests))
        .with_state(app)
}

/// What everybody may reach.
pub fn build(app: AppState) -> Router {
    let idempotent = || middleware::from_fn_with_state(app.clone(), idempotency::layer);
    let api = Router::new()
        .route("/health", get(health_snapshot))
        .route("/healthz", get(health))
        .route("/readyz", get(ready))
        .route("/v1/meta", get(meta))
        .route("/v1/interface.md", get(interface_guide))
        .route("/v1/auth/silicon", post(sessions::silicon_login))
        .route("/v1/auth/carbon", post(sessions::carbon_login))
        .route("/v1/auth/web/start", get(sessions::web_start))
        .route("/v1/auth/web/callback", get(sessions::web_callback))
        .route("/v1/me", get(sessions::me).delete(deletion::delete_me))
        .route("/v1/session", delete(sessions::logout))
        .route("/v1/devices/current", put(sessions::update_current))
        .route("/v1/devices", get(sessions::list_devices))
        .route(
            "/v1/devices/{device_id}",
            patch(sessions::patch_device).delete(sessions::delete_device),
        )
        .route("/v1/accounts/{reference}", get(account_lookup))
        .route("/v1/people/recent", get(calls::recent_people))
        .route("/v1/blocks", get(blocks::list))
        .route(
            "/v1/blocks/{reference}",
            put(blocks::put).delete(blocks::delete),
        )
        .route(
            "/v1/calls",
            get(calls::list).merge(post(calls::create).route_layer(idempotent())),
        )
        .route("/v1/calls/{ringid}", get(calls::get))
        .route("/v1/calls/{ringid}/accept", post(calls::accept))
        .route("/v1/calls/{ringid}/decline", post(calls::decline))
        .route("/v1/calls/{ringid}/silence", post(calls::silence))
        .route("/v1/calls/{ringid}/leave", post(calls::leave))
        .route(
            "/v1/calls/{ringid}/invite",
            post(calls::invite).route_layer(idempotent()),
        )
        .route("/v1/calls/{ringid}/media", post(calls::media))
        .route(
            "/v1/calls/{ringid}/handoff",
            post(calls::offer_handoff).delete(calls::withdraw_handoff),
        )
        .route(
            "/v1/calls/{ringid}/transcript",
            get(transcript::get_transcript),
        )
        .route("/v1/calls/{ringid}/recording", get(recordings::get))
        .route(
            "/v1/calls/{ringid}/recording/restore",
            post(recordings::restore),
        )
        .route(
            "/v1/calls/{ringid}/messages",
            post(transcript::send_message).route_layer(idempotent()),
        )
        .route(
            "/v1/calls/{ringid}/delegations",
            get(transcript::list_delegations),
        )
        .route(
            "/v1/calls/{ringid}/voicemail",
            post(calls::leave_voicemail).route_layer(idempotent()),
        )
        .route(
            "/v1/delegations/{delegation_id}",
            get(transcript::get_delegation),
        )
        .route("/v1/voicemails", get(voicemail::list))
        .route(
            "/v1/voicemails/{id}",
            get(voicemail::get)
                .patch(voicemail::patch)
                .delete(voicemail::delete),
        )
        .route(
            "/v1/settings",
            get(settings::get_settings).patch(settings::patch_settings),
        )
        .route("/v1/voices", get(settings::voices))
        .route("/v1/context/preview", post(settings::preview))
        .route(
            "/v1/context/approvals",
            get(settings::list_approvals).post(settings::approve),
        )
        .route(
            "/v1/context/approvals/{id}",
            delete(settings::revoke_approval),
        )
        .route(
            "/v1/notifications",
            get(ting::get_notifications).post(ting::set_notifications),
        )
        .route("/v1/ws", get(realtime::ws))
        .route("/v1/accounts/webhook", post(hooks::accounts_webhook))
        .fallback(|| async { ApiError::not_found("Route") })
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .layer(
            CompressionLayer::new()
                .compress_when(SizeAbove::new(COMPRESS_ABOVE_BYTES).and(is_json)),
        )
        .layer(cors(&app))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            HeaderName::from_static("x-content-type-options"),
            HeaderValue::from_static("nosniff"),
        ));
    api.layer(middleware::from_fn_with_state(app.clone(), count_requests)).with_state(app)
}

fn is_json(_: StatusCode, _: Version, headers: &HeaderMap, _: &Extensions) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .is_some_and(|ty| ty.as_bytes().starts_with(b"application/json"))
}

fn cors(app: &AppState) -> CorsLayer {
    let origins: Vec<HeaderValue> = app
        .config
        .allowed_origins
        .iter()
        .filter_map(|o| HeaderValue::from_str(o).ok())
        .collect();
    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_credentials(true)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
        ])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            HeaderName::from_static("x-ring-client"),
            HeaderName::from_static("idempotency-key"),
            HeaderName::from_static(crate::extract::DEVICE_HEADER),
            HeaderName::from_static(ring_proto::SUPPORTS_HEADER),
        ])
        // A browser asks before most requests, because the site has another address than this server.
        .max_age(Duration::from_secs(7200))
}

/// This process runs. Asks nobody else.
async fn health() -> Json<Health> {
    status("ok")
}

async fn health_snapshot(State(app): State<AppState>) -> Json<Value> {
    Json(app.health.snapshot())
}

async fn count_requests(State(app): State<AppState>, req: axum::extract::Request, next: middleware::Next) -> axum::response::Response {
    let raw_path = req.uri().path().to_owned();
    let path = req.extensions().get::<MatchedPath>().map(|route| route.as_str().to_owned()).unwrap_or_else(|| "<unmatched>".to_owned());
    let response = next.run(req).await;
    if !matches!(raw_path.as_str(), "/health" | "/healthz" | "/readyz" | "/health/live" | "/health/ready") {
        app.health.record(&path);
    }
    response
}

/// Whether this copy should get requests: Postgres answers, and it was not told to stop.
async fn ready(State(app): State<AppState>) -> (StatusCode, Json<Health>) {
    if app.stopping.is_cancelled() {
        return (StatusCode::SERVICE_UNAVAILABLE, status("stopping"));
    }
    match tokio::time::timeout(READY_WITHIN, app.db.ready()).await {
        Ok(Ok(true)) => (StatusCode::OK, status("ok")),
        Ok(Ok(false)) => (StatusCode::SERVICE_UNAVAILABLE, status("not migrated")),
        _ => (StatusCode::SERVICE_UNAVAILABLE, status("no database")),
    }
}

fn status(status: &str) -> Json<Health> {
    Json(Health {
        status: status.into(),
        app: "ring".into(),
        version: env!("CARGO_PKG_VERSION").into(),
    })
}

/// The guide for Silicon Interfaces (`docs/interface.md`), as Silicon Apps links to it.
async fn interface_guide() -> impl axum::response::IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/markdown; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=300"),
        ],
        include_str!("../../../docs/interface.md"),
    )
}

async fn meta(State(app): State<AppState>) -> Json<Meta> {
    let silicon_video = async { media::silicon_video(&mut *app.db.conn().await?).await };
    let silicon_video = silicon_video.await.unwrap_or(false);
    Json(Meta {
        app_id: app.config.accounts_app_id.clone(),
        version: env!("CARGO_PKG_VERSION").into(),
        api_version: ring_proto::API_VERSION.into(),
        // Apps open the sign-in page on this one, so it is Accounts' pages, not its server.
        accounts_url: app.accounts.pages_url().await,
        web_url: app.config.web_url.clone(),
        redirect_uris: RedirectUris {
            native: sessions::NATIVE_REDIRECT_URI.into(),
            loopback: sessions::LOOPBACK_REDIRECT_URI.into(),
        },
        limits: Limits::default(),
        ringing_seconds: ring_proto::RINGING_SECONDS,
        voicemail_max_seconds: ring_proto::VOICEMAIL_MAX_SECONDS,
        voices: ring_proto::natural_voices(),
        default_voice: ring_proto::DEFAULT_VOICE.into(),
        webpush_public_key: app.config.vapid.as_ref().map(|v| v.public_key.clone()),
        features: ring_proto::features::ALL
            .into_iter()
            .chain(silicon_video.then_some(ring_proto::features::SILICON_VIDEO))
            .map(String::from)
            .collect(),
    })
}

async fn account_lookup(
    State(app): State<AppState>,
    _auth: Auth,
    Path(reference): Path<String>,
) -> ApiResult<Json<AccountLookup>> {
    let account = crate::accounts::resolve(&app, &reference).await?;
    let mut conn = app.db.conn().await?;
    let on_ring = crate::accounts::get_row(&mut conn, &account.uuid)
        .await?
        .is_some_and(|r| r.on_ring);
    Ok(Json(AccountLookup { account, on_ring }))
}
