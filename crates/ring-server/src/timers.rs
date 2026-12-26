//! What has to happen later (invitation expiry, a device that did not come back, housekeeping) is a
//! row with a due time. Any copy runs a due row and only one does; when that copy stops half-way,
//! another one runs the row again, so every job must cope with running twice.
//!
//! Copies sleep until the next due time. A notification tells them about an earlier one, and they
//! look on their own now and then in case they missed it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, Semaphore};
use tokio::time::Instant;

use crate::app::AppState;
use crate::db::{Conn, Db, Result, exec, maybe, row};
use crate::error::{ApiError, ApiResult};
use crate::util::new_id;

/// The longest a copy sleeps without looking.
const LOOK_EVERY: Duration = Duration::from_secs(30);
/// A run that has not said it is alive for this long is taken over.
const CLAIM_MS: i64 = 60_000;
const AT_ONCE: usize = 8;
const MAX_RETRY_MS: i64 = 60_000;

/// How long after its start a server compares the running calls with their rooms. Devices and ring-media
/// have connected again by then.
const AFTER_START: Duration = Duration::from_secs(20);

/// One kind of later work, with what it needs.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Job {
    /// An invitation nobody answered.
    Expiry {
        ringid: String,
        invitation_id: String,
    },
    /// A voicemail that must be over by now.
    Voicemail {
        ringid: String,
    },
    /// A carbon whose device left the call, or never came.
    MediaLost {
        ringid: String,
        uuid: String,
        identity: String,
        only_if_absent: bool,
    },
    /// The device a call was moved away from.
    RemoveFromRoom {
        ringid: String,
        identity: String,
    },
    DeleteRoom {
        ringid: String,
    },
    /// The transcript since a silicon's last batch.
    TranscriptBatch {
        ringid: String,
    },
    /// A recording that ring-media has not finished.
    Recording {
        ringid: String,
    },
    /// Ring accounts being deleted.
    Deletions,
    /// Stored audio to delete.
    Files,
    /// Recordings asked for back from the archive.
    Restores,
    /// WAVs from before Ring compressed what it stores.
    Compress,
    /// Silicons that talk with each other, without a carbon.
    Silicons {
        ringid: String,
    },
    /// Running calls, compared with who is in their rooms.
    Rooms,
    /// Sign-ins that Accounts has not confirmed for a while.
    SignIns,
    Cleanup,
}

/// The kinds this version can run, as `Job` names them. During an update an older copy leaves a newer
/// one's kinds to the newer copies.
const KINDS: [&str; 15] = [
    "expiry",
    "voicemail",
    "media_lost",
    "remove_from_room",
    "delete_room",
    "transcript_batch",
    "recording",
    "deletions",
    "files",
    "restores",
    "compress",
    "silicons",
    "rooms",
    "sign_ins",
    "cleanup",
];

/// Jobs that run again and again. The first start of a server on a database creates them.
const RECURRING: [(&str, Job); 7] = [
    ("deletions", Job::Deletions),
    ("files", Job::Files),
    ("restores", Job::Restores),
    ("compress", Job::Compress),
    ("rooms", Job::Rooms),
    ("sign_ins", Job::SignIns),
    ("cleanup", Job::Cleanup),
];

/// Runs `job` after `after`, in place of what was scheduled under this name.
pub async fn schedule(conn: &mut Conn, name: &str, after: Duration, job: &Job) -> Result<()> {
    let data = serde_json::to_value(job).unwrap_or_default();
    let ms = after.as_millis() as i64;
    exec!(
        conn,
        "WITH saved AS (
             INSERT INTO timers (name, kind, data, due_at) VALUES ($1, $2, $3, ring_now() + $4)
             ON CONFLICT (name) DO UPDATE SET kind = excluded.kind, data = excluded.data, due_at = excluded.due_at,
               claim = NULL, claimed_until = NULL, attempts = 0
             RETURNING name
         ) SELECT pg_notify('ring_wake', $5) FROM saved",
        name,
        data["kind"].as_str(),
        data.to_string(),
        ms,
        crate::events::Wake::Timers { in_ms: ms }.to_string(),
    )?;
    Ok(())
}

/// Runs `job` after `after`, unless it waits under this name already. One that is running now runs once
/// more, because it may have looked before the caller's change.
pub async fn schedule_once(conn: &mut Conn, name: &str, after: Duration, job: &Job) -> Result<()> {
    let data = serde_json::to_value(job).unwrap_or_default();
    let ms = after.as_millis() as i64;
    exec!(
        conn,
        "WITH saved AS (
             INSERT INTO timers (name, kind, data, due_at) VALUES ($1, $2, $3, ring_now() + $4)
             ON CONFLICT (name) DO UPDATE SET due_at = excluded.due_at, claim = NULL, claimed_until = NULL, attempts = 0
               WHERE timers.claim IS NOT NULL
             RETURNING name
         ) SELECT pg_notify('ring_wake', $5) FROM saved",
        name,
        data["kind"].as_str(),
        data.to_string(),
        ms,
        crate::events::Wake::Timers { in_ms: ms }.to_string(),
    )?;
    Ok(())
}

/// Forgets a timer. One that is running already runs to its end.
pub async fn cancel(conn: &mut Conn, name: &str) -> Result<()> {
    exec!(conn, "DELETE FROM timers WHERE name = $1", name)?;
    Ok(())
}

pub async fn cancel_prefix(conn: &mut Conn, prefix: &str) -> Result<()> {
    exec!(
        conn,
        "DELETE FROM timers WHERE starts_with(name, $1)",
        prefix
    )?;
    Ok(())
}

/// Wakes this copy's runner.
pub struct Timers {
    next: Mutex<Instant>,
    woken: Notify,
}

impl Default for Timers {
    fn default() -> Self {
        Timers {
            next: Mutex::new(Instant::now()),
            woken: Notify::new(),
        }
    }
}

impl Timers {
    fn next(&self) -> std::sync::MutexGuard<'_, Instant> {
        self.next.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Something is due in `after`.
    pub fn wake(&self, after: Duration) {
        let at = Instant::now() + after;
        let mut next = self.next();
        if at < *next {
            *next = at;
            self.woken.notify_one();
        }
    }
}

struct Claimed {
    name: String,
    data: String,
    attempts: i64,
    claim: String,
}

/// Runs due timers until the server stops.
pub async fn worker(app: AppState) {
    let slots = Arc::new(Semaphore::new(AT_ONCE));
    while let Err(error) = seed(&app.db).await {
        tracing::warn!(%error, "could not prepare the recurring work; trying again");
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            _ = app.stopping.cancelled() => return,
        }
    }
    loop {
        // Anything asked for from here on moves this earlier.
        *app.timers.next() = Instant::now() + LOOK_EVERY;
        loop {
            let slot = tokio::select! {
                biased;
                _ = app.stopping.cancelled() => return,
                slot = slots.clone().acquire_owned() => slot,
            };
            match claim(&app.db).await {
                Ok(Some(claimed)) => {
                    let app2 = app.clone();
                    app.tasks.spawn(async move {
                        run(&app2, claimed).await;
                        drop(slot);
                    });
                }
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(%error, "could not read the timers");
                    app.timers.wake(Duration::from_secs(2));
                    break;
                }
            }
        }
        if let Ok(Some(ms)) = due_in(&app.db).await {
            app.timers.wake(Duration::from_millis(ms.max(5) as u64));
        }
        loop {
            let at = *app.timers.next();
            tokio::select! {
                _ = app.stopping.cancelled() => return,
                _ = tokio::time::sleep_until(at) => break,
                _ = app.timers.woken.notified() => {}
            }
        }
    }
}

async fn seed(db: &Db) -> Result<()> {
    let mut conn = db.conn().await?;
    for (name, job) in RECURRING {
        let data = serde_json::to_value(&job).unwrap_or_default();
        exec!(
            conn,
            "INSERT INTO timers (name, kind, data, due_at) VALUES ($1, $2, $3, ring_now()) ON CONFLICT (name) DO NOTHING",
            every(name),
            data["kind"].as_str(),
            data.to_string(),
        )?;
    }
    // Who left a call while no server was there to hear of it is not in its room any more.
    sooner(&mut conn, &every("rooms"), AFTER_START).await
}

fn every(name: &str) -> String {
    format!("every:{name}")
}

/// Moves a waiting timer to `after` from now, unless it is due before that.
async fn sooner(conn: &mut Conn, name: &str, after: Duration) -> Result<()> {
    exec!(
        conn,
        "UPDATE timers SET due_at = LEAST(due_at, ring_now() + $2) WHERE name = $1 AND claim IS NULL",
        name,
        after.as_millis() as i64
    )?;
    Ok(())
}

async fn claim(db: &Db) -> Result<Option<Claimed>> {
    let claim = new_id("run_");
    let mut conn = db.conn().await?;
    let found: Option<(String, String, i64)> = row!(
        conn,
        "UPDATE timers SET claim = $1, claimed_until = ring_now() + $2, attempts = attempts + 1
         WHERE name = (SELECT name FROM timers WHERE due_at <= ring_now() AND (claimed_until IS NULL OR claimed_until <= ring_now())
                         AND kind = ANY($3) ORDER BY due_at LIMIT 1 FOR UPDATE SKIP LOCKED)
         RETURNING name, data, attempts",
        &claim,
        CLAIM_MS,
        &KINDS[..],
    )?;
    Ok(found.map(|(name, data, attempts)| Claimed {
        name,
        data,
        attempts,
        claim,
    }))
}

async fn due_in(db: &Db) -> Result<Option<i64>> {
    let mut conn = db.conn().await?;
    Ok(maybe!(
        conn,
        "SELECT min(GREATEST(due_at, COALESCE(claimed_until, 0))) - ring_now() FROM timers WHERE kind = ANY($1)",
        &KINDS[..]
    )?
    .flatten())
}

async fn run(app: &AppState, claimed: Claimed) {
    let result = match serde_json::from_str::<Job>(&claimed.data) {
        Ok(job) => {
            tokio::select! {
                result = perform(app, job, claimed.attempts) => result,
                _ = keep(&app.db, &claimed) => return,
            }
        }
        // Another version wrote it, so one of its copies can do it.
        Err(error) => {
            tracing::warn!(%error, name = claimed.name, "a timer this version cannot read");
            Err(ApiError::internal())
        }
    };
    let finished = async {
        let mut conn = app.db.conn().await?;
        match result {
            Ok(None) => exec!(
                conn,
                "DELETE FROM timers WHERE name = $1 AND claim = $2",
                &claimed.name,
                &claimed.claim
            ),
            Ok(Some(after)) => exec!(
                conn,
                "UPDATE timers SET due_at = ring_now() + $3, claim = NULL, claimed_until = NULL, attempts = 0
                 WHERE name = $1 AND claim = $2",
                &claimed.name,
                &claimed.claim,
                after.as_millis() as i64
            ),
            Err(error) => {
                let after = (1000i64 << claimed.attempts.clamp(0, 10)).min(MAX_RETRY_MS);
                tracing::warn!(
                    name = claimed.name,
                    error = error.message,
                    attempts = claimed.attempts,
                    "timed work failed; trying again"
                );
                exec!(
                    conn,
                    "UPDATE timers SET due_at = ring_now() + $3, claim = NULL, claimed_until = NULL WHERE name = $1 AND claim = $2",
                    &claimed.name,
                    &claimed.claim,
                    after
                )
            }
        }
    };
    // Not stored: another run takes it once the claim is over.
    if let Err(error) = finished.await {
        tracing::warn!(%error, name = claimed.name, "could not finish a timer");
    }
    app.timers.wake(Duration::ZERO);
}

/// Says that the run is alive for as long as it is.
async fn keep(db: &Db, claimed: &Claimed) {
    loop {
        tokio::time::sleep(Duration::from_millis(CLAIM_MS as u64 / 3)).await;
        let kept = async {
            let mut conn = db.conn().await?;
            exec!(
                conn,
                "UPDATE timers SET claimed_until = ring_now() + $3 WHERE name = $1 AND claim = $2",
                &claimed.name,
                &claimed.claim,
                CLAIM_MS
            )
        };
        if let Err(error) = kept.await {
            tracing::warn!(%error, "could not keep a timer");
        }
    }
}

/// Does the work. `Some(after)` runs it again then; an error tries it again soon.
async fn perform(app: &AppState, job: Job, attempts: i64) -> ApiResult<Option<Duration>> {
    use crate::calls::engine;
    match job {
        Job::Expiry {
            ringid,
            invitation_id,
        } => engine::expire_invitation(app, &ringid, &invitation_id).await?,
        Job::Voicemail { ringid } => engine::finish_voicemail(app, &ringid).await?,
        Job::MediaLost {
            ringid,
            uuid,
            identity,
            only_if_absent,
        } => engine::media_lost(app, &ringid, &uuid, &identity, only_if_absent).await?,
        Job::RemoveFromRoom { ringid, identity } => {
            engine::remove_from_room(app, &ringid, &identity).await?;
        }
        Job::DeleteRoom { ringid } => return engine::delete_room(app, &ringid, attempts).await,
        Job::TranscriptBatch { ringid } => crate::transcript::send_batch(app, &ringid).await?,
        Job::Recording { ringid } => return engine::finish_recording(app, &ringid).await,
        Job::Deletions => return crate::deletion::run_due(app).await.map(Some),
        Job::Files => return crate::deletion::delete_files(app).await.map(Some),
        Job::Restores => return crate::recordings::check_restores(app).await.map(Some),
        Job::Compress => return crate::recordings::compress_next(app).await.map(Some),
        Job::Silicons { ringid } => return engine::limit_silicons(app, &ringid).await,
        Job::Rooms => return engine::check_rooms(app).await.map(Some),
        Job::SignIns => return crate::sessions::check_sign_ins(app).await.map(Some),
        Job::Cleanup => return crate::cleanup::run(app).await.map(Some),
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_job_is_a_kind_this_version_claims() {
        let ringid = || String::from("ring_1");
        let jobs = [
            Job::Expiry {
                ringid: ringid(),
                invitation_id: "inv_1".into(),
            },
            Job::Voicemail { ringid: ringid() },
            Job::MediaLost {
                ringid: ringid(),
                uuid: "u".into(),
                identity: "i".into(),
                only_if_absent: true,
            },
            Job::RemoveFromRoom {
                ringid: ringid(),
                identity: "i".into(),
            },
            Job::DeleteRoom { ringid: ringid() },
            Job::TranscriptBatch { ringid: ringid() },
            Job::Recording { ringid: ringid() },
            Job::Deletions,
            Job::Files,
            Job::Restores,
            Job::Compress,
            Job::Silicons { ringid: ringid() },
            Job::Rooms,
            Job::SignIns,
            Job::Cleanup,
        ];
        let kinds: Vec<String> = jobs
            .iter()
            .map(|job| {
                serde_json::to_value(job).unwrap()["kind"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(kinds, KINDS);
    }
}
