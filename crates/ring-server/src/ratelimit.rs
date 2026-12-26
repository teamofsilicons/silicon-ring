//! A token bucket per key (per address for sign-in, per account for calls), shared by every copy.

use std::time::Duration;

use crate::app::App;
use crate::db::value;
use crate::error::{ApiError, ApiResult};
use crate::util::sha256_hex;

/// Allows `limit` requests per `window` for `key`, refilling continuously.
pub async fn check(app: &App, key: &str, limit: u32, window: Duration) -> ApiResult<()> {
    let limit = f64::from(limit);
    let per_ms = limit / window.as_millis() as f64;
    let mut conn = app.db.conn().await?;
    let allowed: bool = value!(
        conn,
        "INSERT INTO rate_limits AS r (key, tokens, allowed, at) VALUES ($1, $2 - 1, TRUE, ring_now())
         ON CONFLICT (key) DO UPDATE SET (tokens, allowed, at) = (
             SELECT CASE WHEN filled >= 1 THEN filled - 1 ELSE filled END, filled >= 1, now
             FROM (SELECT LEAST($2, r.tokens + GREATEST(now - r.at, 0) * $3) AS filled, now FROM (SELECT ring_now() AS now) AS clock) AS bucket
         ) RETURNING allowed",
        sha256_hex(key.as_bytes()),
        limit,
        per_ms,
    )?;
    if allowed {
        Ok(())
    } else {
        Err(ApiError::rate_limited())
    }
}
