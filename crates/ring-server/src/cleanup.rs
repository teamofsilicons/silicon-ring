//! Hourly housekeeping (`timers::Job::Cleanup`): what is only of use for a while.

use std::time::Duration;

use crate::app::AppState;
use crate::calls::engine;
use crate::db::{exec, values};
use crate::error::ApiResult;
use crate::util::now_ms;

const EVERY: Duration = Duration::from_secs(3600);
const HOUR: i64 = 3600 * 1000;
const DAY: i64 = 24 * HOUR;

/// Returns when to run again.
pub async fn run(app: &AppState) -> ApiResult<Duration> {
    let now = now_ms();
    // Expired idempotency records, sign-in claims, previews, old outbox rows and the record of which
    // devices old invitations rang; then what the copies share for a moment.
    let old: [(&'static str, i64); 13] = [
        ("DELETE FROM idempotency WHERE created_at < $1", DAY),
        ("DELETE FROM auth_claims WHERE created_at < $1", DAY),
        (
            "DELETE FROM context_preparations WHERE expires_at < $1",
            DAY,
        ),
        (
            "DELETE FROM context_approvals WHERE expires_at < $1",
            30 * DAY,
        ),
        ("DELETE FROM webhook_events WHERE received_at < $1", 7 * DAY),
        ("DELETE FROM invitation_pushes WHERE created_at < $1", DAY),
        (
            "DELETE FROM ting_outbox WHERE status IN ('delivered', 'failed') AND updated_at < $1",
            14 * DAY,
        ),
        ("DELETE FROM event_frames WHERE created_at < $1", HOUR),
        ("DELETE FROM rate_limits WHERE at < $1", DAY),
        ("DELETE FROM leases WHERE until < $1", DAY),
        ("DELETE FROM handoff_offers WHERE expires_at < $1", HOUR),
        // Accounts repeats the answer to a refresh for a day.
        (
            "DELETE FROM refresh_operations WHERE created_at < $1",
            30 * DAY,
        ),
        (
            "DELETE FROM media_calls m WHERE closed_at < $1 AND NOT EXISTS (SELECT 1 FROM calls c
               WHERE c.ringid = m.ringid AND c.recording_status IN ('recording', 'processing'))",
            DAY,
        ),
    ];
    let mut conn = app.db.conn().await?;
    for (sql, age) in old {
        exec!(conn, sql, now - age)?;
    }
    exec!(
        conn,
        "DELETE FROM media_commands m WHERE created_at < $1
           AND NOT EXISTS (SELECT 1 FROM media_workers w WHERE w.worker_id = m.worker_id)
           AND NOT EXISTS (SELECT 1 FROM calls c WHERE c.ringid = m.ringid AND c.state != 'ended')",
        now - DAY
    )?;
    // The audio of a voicemail whose worker died before it was stored. One spoken from text can still
    // be made.
    exec!(
        conn,
        "UPDATE voicemails SET audio_status = 'failed',
           transcript_status = CASE transcript_status WHEN 'pending' THEN 'failed' ELSE transcript_status END
         WHERE audio_status IN ('recording', 'processing') AND text IS NULL AND created_at < $1",
        now - DAY
    )?;
    // A recording is never given up: its pieces are stored, and ring-media can still join them.
    let unfinished: Vec<String> = values!(
        conn,
        "SELECT ringid FROM calls c WHERE state = 'ended' AND recording_status IN ('recording', 'processing') AND recording_key IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM timers t WHERE t.name = 'recording:' || c.ringid)"
    )?;
    for ringid in unfinished {
        engine::recording_due(&mut conn, &ringid, Duration::ZERO).await?;
    }
    Ok(EVERY)
}
