//! Settings, voices, greetings, and the representative context with its explicit approvals.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ring_proto::internal::ToMedia;
use ring_proto::{
    Account, AccountKind, ApproveContext, ContextAction, ContextApproval, ContextMode,
    ContextPreview, ContextPreviewRequest, Greetings, Items, RepresentativeSettings, Settings,
    SettingsPatch, VoiceList, VoicemailReason, VoicemailSettings, limits, merge_context,
};
use serde_json::json;
use sqlx::FromRow;

use crate::app::AppState;
use crate::calls::{enum_from, enum_str};
use crate::db::{Conn, Result, exec, maybe, row, rows, share_accounts};
use crate::error::{ApiError, ApiResult};
use crate::extract::{ApiJson, Auth, authenticate_any, session_token};
use crate::media;
use crate::util::{check_len, new_id, now_ms, time};

const PREPARATION_TTL_MS: i64 = 15 * 60 * 1000;
const DEFAULT_APPROVAL_SECONDS: u64 = 3600;
const MAX_APPROVAL_SECONDS: u64 = 86_400;

pub struct StoredSettings {
    pub settings: Settings,
    pub context_revision: u64,
}

#[derive(FromRow)]
struct Row {
    voice: String,
    default_context: String,
    context_mode: String,
    context_required: bool,
    voicemail_enabled: bool,
    greeting_busy: Option<String>,
    greeting_declined: Option<String>,
    greeting_missed: Option<String>,
    revision: i64,
    context_revision: i64,
}

async fn default_voice_for(conn: &mut Conn, uuid: &str) -> Result<&'static str> {
    let kind: Option<String> = maybe!(conn, "SELECT kind FROM accounts WHERE uuid = $1", uuid)?;
    let kind = kind
        .as_deref()
        .and_then(enum_from)
        .unwrap_or(AccountKind::Carbon);
    Ok(ring_proto::default_voice(kind))
}

pub async fn ensure_row(conn: &mut Conn, uuid: &str) -> Result<()> {
    let voice = default_voice_for(conn, uuid).await?;
    exec!(
        conn,
        "INSERT INTO settings (account_uuid, voice, updated_at) VALUES ($1, $2, $3) ON CONFLICT (account_uuid) DO NOTHING",
        uuid,
        voice,
        now_ms()
    )?;
    Ok(())
}

/// Moves silicons that never saved settings from `DEFAULT_VOICE` to `DEFAULT_SILICON_VOICE`.
/// Only untouched accounts (revision 1, `settings.updated_at` within a second of a sign-in)
/// change; carbons, accounts that saved settings (even keeping Gleam), unclear rows, and running
/// calls stay as they are. Part of `ring-server migrate`.
pub async fn migrate_silicon_default_voice(conn: &mut Conn) -> Result<u64> {
    if ring_proto::DEFAULT_SILICON_VOICE == ring_proto::DEFAULT_VOICE {
        return Ok(0);
    }
    exec!(
        conn,
        "UPDATE settings s
         SET voice = $1
         FROM accounts a
         WHERE s.account_uuid = a.uuid
           AND a.kind = 'silicon'
           AND s.voice = $2
           AND s.revision = 1
           AND EXISTS (
               SELECT 1 FROM sessions sess
               WHERE sess.account_uuid = s.account_uuid
                 AND ABS(s.updated_at - sess.created_at) <= 1000
           )",
        ring_proto::DEFAULT_SILICON_VOICE,
        ring_proto::DEFAULT_VOICE
    )
}

pub async fn load(conn: &mut Conn, uuid: &str) -> Result<StoredSettings> {
    let found: Option<Row> = row!(
        conn,
        "SELECT voice, default_context, context_mode, context_required, voicemail_enabled, greeting_busy, greeting_declined,
           greeting_missed, revision, context_revision FROM settings WHERE account_uuid = $1",
        uuid
    )?;
    let Some(r) = found else {
        let voice = default_voice_for(conn, uuid).await?;
        return Ok(StoredSettings {
            settings: Settings {
                voice: voice.into(),
                representative: RepresentativeSettings::default(),
                voicemail: VoicemailSettings::default(),
                revision: 1,
            },
            context_revision: 1,
        });
    };
    Ok(StoredSettings {
        settings: Settings {
            voice: r.voice,
            representative: RepresentativeSettings {
                default_context: r.default_context,
                context_mode: enum_from(&r.context_mode).unwrap_or(ContextMode::Append),
                context_required: r.context_required,
            },
            voicemail: VoicemailSettings {
                enabled: r.voicemail_enabled,
                greetings: Greetings {
                    busy: r.greeting_busy,
                    declined: r.greeting_declined,
                    missed: r.greeting_missed,
                },
            },
            revision: r.revision as u64,
        },
        context_revision: r.context_revision as u64,
    })
}

/// The same, kept as it is until the transaction ends. For what is decided from the settings.
async fn load_locked(conn: &mut Conn, uuid: &str) -> Result<StoredSettings> {
    exec!(
        conn,
        "SELECT 1 FROM settings WHERE account_uuid = $1 FOR UPDATE",
        uuid
    )?;
    load(conn, uuid).await
}

/// What the caller hears before the beep, in the callee's voice.
pub fn greeting_text(settings: &Settings, callee: &Account, reason: VoicemailReason) -> String {
    if let Some(custom) = settings
        .voicemail
        .greetings
        .get(reason)
        .filter(|g| !g.trim().is_empty())
    {
        return custom.to_string();
    }
    let name = callee
        .display_name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| {
            callee
                .id
                .split_once(':')
                .map(|(_, h)| h.to_string())
                .unwrap_or_else(|| callee.id.clone())
        });
    match reason {
        VoicemailReason::Busy if callee.kind == AccountKind::Silicon => {
            "The silicon you're trying to reach is currently talking to someone else. Please try again later, or leave a message after the beep.".into()
        }
        VoicemailReason::Busy => format!("{name} is on another call. Leave a message after the beep."),
        VoicemailReason::Declined => format!("{name} can't take your call right now. Leave a message after the beep."),
        VoicemailReason::Missed => format!("{name} isn't available right now. Leave a message after the beep."),
    }
}

/// Has ring-media prepare the account's three effective greetings in its voice, so a caller who
/// reaches voicemail hears the greeting at once instead of waiting for it to be synthesized.
/// `ringid`: the call that may need them, so the worker that has it prepares them.
pub async fn prepare_greetings(
    conn: &mut Conn,
    ringid: Option<&str>,
    settings: &Settings,
    account: &Account,
) -> Result<()> {
    if !settings.voicemail.enabled {
        return Ok(());
    }
    let commands = [
        VoicemailReason::Busy,
        VoicemailReason::Declined,
        VoicemailReason::Missed,
    ]
    .map(|reason| ToMedia::GreetingPrepare {
        voice: settings.voice.clone(),
        text: greeting_text(settings, account, reason),
    });
    match ringid {
        Some(ringid) => media::send_for(conn, ringid, &commands).await,
        None => media::send(conn, &commands).await,
    }
}

pub async fn get_settings(State(app): State<AppState>, auth: Auth) -> ApiResult<Json<Settings>> {
    let mut conn = app.db.conn().await?;
    Ok(Json(load(&mut conn, auth.uuid()).await?.settings))
}

pub async fn patch_settings(
    State(app): State<AppState>,
    auth: Auth,
    ApiJson(patch): ApiJson<SettingsPatch>,
) -> ApiResult<Json<Settings>> {
    if let Some(voice) = &patch.voice
        && !ring_proto::natural_voices().iter().any(|v| &v.id == voice)
    {
        return Err(ApiError::invalid(format!("{voice:?} is not a Ring voice."))
            .hint("List voices with GET /v1/voices."));
    }
    if let Some(rep) = &patch.representative {
        if !auth.is_silicon() {
            return Err(ApiError::invalid(
                "Representative settings apply to silicons only.",
            ));
        }
        if let Some(text) = &rep.default_context {
            check_len(
                "representative.default_context",
                text.trim(),
                limits::CONTEXT,
            )?;
        }
    }
    if let Some(greetings) = patch.voicemail.as_ref().and_then(|v| v.greetings.as_ref()) {
        for (field, value) in [
            ("busy", &greetings.busy),
            ("declined", &greetings.declined),
            ("missed", &greetings.missed),
        ] {
            if let Some(Some(text)) = value {
                check_len(
                    &format!("voicemail.greetings.{field}"),
                    text.trim(),
                    limits::GREETING,
                )?;
            }
        }
    }
    let uuid = auth.uuid();
    let mut tx = app.db.begin().await?;
    // A request still in flight when its Ring account was deleted must not bring its settings
    // back: they are what marks an account as using Ring again.
    share_accounts(&mut tx, &[uuid]).await?;
    if crate::deletion::gone(&mut tx, uuid).await? {
        return Err(ApiError::session_expired());
    }
    ensure_row(&mut tx, uuid).await?;
    let before = load_locked(&mut tx, uuid).await?;
    let mut s = before.settings.clone();
    if let Some(voice) = &patch.voice {
        s.voice = voice.clone();
    }
    let mut context_changed = false;
    if let Some(rep) = &patch.representative {
        if let Some(text) = &rep.default_context {
            let text = text.trim().to_string();
            context_changed |= text != s.representative.default_context;
            s.representative.default_context = text;
        }
        if let Some(mode) = rep.context_mode {
            context_changed |= mode != s.representative.context_mode;
            s.representative.context_mode = mode;
        }
        if let Some(required) = rep.context_required {
            s.representative.context_required = required;
        }
    }
    if let Some(vm) = &patch.voicemail {
        if let Some(enabled) = vm.enabled {
            s.voicemail.enabled = enabled;
        }
        if let Some(g) = &vm.greetings {
            let set = |slot: &mut Option<String>, value: &Option<Option<String>>| {
                if let Some(v) = value {
                    *slot = v
                        .as_ref()
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty());
                }
            };
            set(&mut s.voicemail.greetings.busy, &g.busy);
            set(&mut s.voicemail.greetings.declined, &g.declined);
            set(&mut s.voicemail.greetings.missed, &g.missed);
        }
    }
    let greetings_changed =
        s.voice != before.settings.voice || s.voicemail != before.settings.voicemail;
    if s != before.settings {
        s.revision = before.settings.revision + 1;
    }
    let context_revision = before.context_revision + context_changed as u64;
    let now = now_ms();
    exec!(
        tx,
        "UPDATE settings SET voice = $2, default_context = $3, context_mode = $4, context_required = $5, voicemail_enabled = $6,
           greeting_busy = $7, greeting_declined = $8, greeting_missed = $9, revision = $10, context_revision = $11, updated_at = $12
         WHERE account_uuid = $1",
        uuid,
        &s.voice,
        &s.representative.default_context,
        s.representative.context_mode.as_str(),
        s.representative.context_required,
        s.voicemail.enabled,
        &s.voicemail.greetings.busy,
        &s.voicemail.greetings.declined,
        &s.voicemail.greetings.missed,
        s.revision as i64,
        context_revision as i64,
        now
    )?;
    if context_changed {
        exec!(
            tx,
            "UPDATE context_approvals SET revoked_at = $2 WHERE account_uuid = $1 AND revoked_at IS NULL",
            uuid,
            now
        )?;
    }
    if greetings_changed {
        prepare_greetings(&mut tx, None, &s, &auth.account).await?;
    }
    tx.commit().await?;
    Ok(Json(s))
}

pub async fn voices(
    State(app): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Json<VoiceList> {
    let default = match session_token(&headers) {
        Some((token, via_cookie)) => {
            match authenticate_any(&app, &headers, &token, via_cookie).await {
                Ok(auth) => ring_proto::default_voice(auth.account.kind),
                Err(_) => ring_proto::DEFAULT_VOICE,
            }
        }
        None => ring_proto::DEFAULT_VOICE,
    };
    Json(VoiceList {
        items: ring_proto::natural_voices(),
        default: default.into(),
    })
}

// ---- context ----------------------------------------------------------------------------------

#[derive(FromRow)]
struct ApprovalRow {
    approval_id: String,
    default_revision: i64,
    mode: String,
    created_at: i64,
    expires_at: i64,
}

impl From<ApprovalRow> for ContextApproval {
    fn from(r: ApprovalRow) -> ContextApproval {
        ContextApproval {
            approval_id: r.approval_id,
            default_revision: r.default_revision as u64,
            mode: enum_from(&r.mode).unwrap_or(ContextMode::Append),
            created_at: time(r.created_at),
            expires_at: time(r.expires_at),
        }
    }
}

/// A live approval covering this account, default revision and mode (a specific one if given).
async fn valid_approval(
    conn: &mut Conn,
    uuid: &str,
    revision: u64,
    mode: ContextMode,
    approval_id: Option<&str>,
) -> Result<Option<ContextApproval>> {
    let found: Option<ApprovalRow> = row!(
        conn,
        "SELECT approval_id, default_revision, mode, created_at, expires_at FROM context_approvals
         WHERE account_uuid = $1 AND default_revision = $2 AND mode = $3 AND revoked_at IS NULL AND expires_at > $4
           AND ($5::TEXT IS NULL OR approval_id = $5)
         ORDER BY expires_at DESC LIMIT 1",
        uuid,
        revision as i64,
        mode.as_str(),
        now_ms(),
        approval_id
    )?;
    Ok(found.map(ContextApproval::from))
}

/// The context a call would get, and whether its stored part still needs approval (`store` keeps the
/// preview for that).
async fn prepare(
    conn: &mut Conn,
    uuid: &str,
    action: ContextAction,
    supplied: Option<String>,
    mode: Option<ContextMode>,
    approval_id: Option<&str>,
) -> ApiResult<ContextPreview> {
    let supplied = supplied
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(text) = &supplied {
        check_len("context", text, limits::CONTEXT)?;
    }
    let stored = load(conn, uuid).await?;
    let rep = &stored.settings.representative;
    let mode = mode.unwrap_or(rep.context_mode);
    let (effective, uses_default) = merge_context(&rep.default_context, supplied.as_deref(), mode);
    check_len("context", &effective, limits::CONTEXT)?;
    let approval = if uses_default {
        valid_approval(conn, uuid, stored.context_revision, mode, approval_id).await?
    } else {
        None
    };
    Ok(ContextPreview {
        preparation_id: new_id(ring_proto::prefix::PREPARATION),
        action,
        default_context: rep.default_context.clone(),
        default_revision: stored.context_revision,
        supplied_context: supplied,
        mode,
        effective_context: effective,
        uses_default,
        approval_required: uses_default && approval.is_none(),
        approval,
        expires_at: time(now_ms() + PREPARATION_TTL_MS),
    })
}

async fn store(conn: &mut Conn, uuid: &str, target: &str, preview: &ContextPreview) -> Result<()> {
    exec!(
        conn,
        "INSERT INTO context_preparations (preparation_id, account_uuid, action, target, default_context, default_revision, supplied_context,
           mode, effective_context, uses_default, created_at, expires_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        &preview.preparation_id,
        uuid,
        enum_str(&preview.action),
        target,
        &preview.default_context,
        preview.default_revision as i64,
        &preview.supplied_context,
        preview.mode.as_str(),
        &preview.effective_context,
        preview.uses_default,
        now_ms(),
        preview.expires_at.millis()
    )?;
    Ok(())
}

pub struct ResolvedContext {
    pub text: String,
}

/// The effective context for `init`/`accept`. Fails with `context_required` or
/// `context_approval_required` (whose details are the preview to approve).
pub async fn resolve_context(
    app: &AppState,
    uuid: &str,
    action: ContextAction,
    target: &str,
    supplied: Option<String>,
    mode: Option<ContextMode>,
    approval_id: Option<String>,
) -> ApiResult<ResolvedContext> {
    let mut conn = app.db.conn().await?;
    let required = load(&mut conn, uuid)
        .await?
        .settings
        .representative
        .context_required;
    if required && supplied.as_ref().is_none_or(|s| s.trim().is_empty()) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            ring_proto::codes::CONTEXT_REQUIRED,
            "Your settings require context for every call.",
        )
        .hint("Pass --context with what the representative should know."));
    }
    let preview = prepare(
        &mut conn,
        uuid,
        action,
        supplied,
        mode,
        approval_id.as_deref(),
    )
    .await?;
    if !preview.approval_required {
        return Ok(ResolvedContext {
            text: preview.effective_context,
        });
    }
    // A preview is stored only when approval is needed, so plain calls leave no rows behind.
    store(&mut conn, uuid, target, &preview).await?;
    let approve = format!("ring context approve {} --for 1h", preview.preparation_id);
    Err(ApiError::new(
        StatusCode::CONFLICT,
        ring_proto::codes::CONTEXT_APPROVAL_REQUIRED,
        "Approve your stored default context first.",
    )
    .hint(format!(
        "Review the effective context, run `{approve}`, then repeat the command."
    ))
    .details(serde_json::to_value(&preview).unwrap_or_else(|_| json!({}))))
}

pub async fn preview(
    State(app): State<AppState>,
    auth: Auth,
    ApiJson(req): ApiJson<ContextPreviewRequest>,
) -> ApiResult<Json<ContextPreview>> {
    if !auth.is_silicon() {
        return Err(ApiError::forbidden(
            "Representative context is for silicons.",
        ));
    }
    let target = match req.action {
        ContextAction::Init => {
            let to = req
                .to
                .as_deref()
                .ok_or_else(|| ApiError::invalid("`to` is required for action init."))?;
            crate::accounts::resolve(&app, to).await?.id
        }
        ContextAction::Accept => req
            .ringid
            .clone()
            .ok_or_else(|| ApiError::invalid("`ringid` is required for action accept."))?,
    };
    let uuid = auth.uuid();
    let mut conn = app.db.conn().await?;
    if matches!(req.action, ContextAction::Accept) {
        let data = crate::calls::load(&mut conn, &target)
            .await?
            .ok_or_else(|| ApiError::not_found("Call"))?;
        if !data.can_view(uuid) {
            return Err(ApiError::not_participant());
        }
    }
    let preview = prepare(
        &mut conn,
        uuid,
        req.action,
        req.context,
        req.context_mode,
        None,
    )
    .await?;
    store(&mut conn, uuid, &target, &preview).await?;
    Ok(Json(preview))
}

pub async fn approve(
    State(app): State<AppState>,
    auth: Auth,
    ApiJson(req): ApiJson<ApproveContext>,
) -> ApiResult<(StatusCode, Json<ContextApproval>)> {
    if !auth.is_silicon() {
        return Err(ApiError::forbidden(
            "Representative context is for silicons.",
        ));
    }
    let seconds = req.valid_for_seconds.unwrap_or(DEFAULT_APPROVAL_SECONDS);
    if seconds == 0 || seconds > MAX_APPROVAL_SECONDS {
        return Err(ApiError::invalid(
            "valid_for_seconds must be between 1 and 86400.",
        ));
    }
    let uuid = auth.uuid();
    let mut tx = app.db.begin().await?;
    let prep: Option<(i64, String, i64)> = row!(
        tx,
        "SELECT default_revision, mode, expires_at FROM context_preparations WHERE preparation_id = $1 AND account_uuid = $2",
        &req.preparation_id,
        uuid
    )?;
    let (revision, mode, expires_at) = prep.ok_or_else(|| ApiError::not_found("Preparation"))?;
    if expires_at <= now_ms() {
        return Err(ApiError::conflict("This preview expired.").hint("Run the preview again."));
    }
    // Locked, so a change of the default context comes after this approval and revokes it.
    let current = load_locked(&mut tx, uuid).await?.context_revision as i64;
    if current != revision {
        return Err(
            ApiError::conflict("Your default context changed after this preview.")
                .hint("Preview again and approve the new text."),
        );
    }
    let now = now_ms();
    let approval = ContextApproval {
        approval_id: new_id(ring_proto::prefix::APPROVAL),
        default_revision: revision as u64,
        mode: enum_from(&mode).unwrap_or(ContextMode::Append),
        created_at: time(now),
        expires_at: time(now + seconds as i64 * 1000),
    };
    exec!(
        tx,
        "INSERT INTO context_approvals (approval_id, account_uuid, default_revision, mode, created_at, expires_at) VALUES ($1, $2, $3, $4, $5, $6)",
        &approval.approval_id,
        uuid,
        revision,
        mode,
        now,
        approval.expires_at.millis()
    )?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(approval)))
}

pub async fn list_approvals(
    State(app): State<AppState>,
    auth: Auth,
) -> ApiResult<Json<Items<ContextApproval>>> {
    let mut conn = app.db.conn().await?;
    let found: Vec<ApprovalRow> = rows!(
        conn,
        "SELECT approval_id, default_revision, mode, created_at, expires_at FROM context_approvals
         WHERE account_uuid = $1 AND revoked_at IS NULL AND expires_at > $2 ORDER BY created_at DESC",
        auth.uuid(),
        now_ms()
    )?;
    let items = found.into_iter().map(ContextApproval::from).collect();
    Ok(Json(Items { items }))
}

pub async fn revoke_approval(
    State(app): State<AppState>,
    auth: Auth,
    Path(approval_id): Path<String>,
) -> ApiResult<StatusCode> {
    let mut conn = app.db.conn().await?;
    let changed = exec!(
        conn,
        "UPDATE context_approvals SET revoked_at = $3 WHERE approval_id = $1 AND account_uuid = $2 AND revoked_at IS NULL",
        &approval_id,
        auth.uuid(),
        now_ms()
    )?;
    if changed == 0 {
        return Err(ApiError::not_found("Approval"));
    }
    Ok(StatusCode::NO_CONTENT)
}
