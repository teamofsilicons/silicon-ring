//! Stored audio. A call is recorded once, for everyone who was on it, as Opus in MP4 under
//! `calls/`. The bucket's lifecycle rules (`deploy/stack.yaml`) move it to the archive after a day,
//! where it stays; someone who was on the call can ask for it back, which takes hours, and is told
//! when it plays again. Voicemail is as small but stays at hand: it is a few seconds of audio, less
//! than archiving would cost.
//!
//! Apps that do not say they play Opus get a WAV made for them under `playback/`, which the bucket
//! deletes after a day. Recordings from before Ring compressed them are WAVs under `recordings/`;
//! they are compressed one at a time while nobody is on a call.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ring_proto::internal::ToMedia;
use ring_proto::{AccountKind, Event, Recording, RecordingStatus, RecordingStorage, Time};
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::watch;

use crate::app::AppState;
use crate::calls::{self, CallData};
use crate::error::{ApiError, ApiResult};
use crate::extract::Auth;
use crate::s3::{Kept, S3};
use crate::util::{now_ms, time};

const MINUTE_MS: i64 = 60 * 1000;
const DAY_MS: i64 = 24 * 60 * MINUTE_MS;
/// S3 brings an object back from the deep archive within this ("Standard" retrieval).
const RESTORE_MS: i64 = 12 * 60 * MINUTE_MS;
/// How often a recording that was asked for is looked for.
const RESTORE_CHECK_MS: i64 = 10 * MINUTE_MS;
/// How long a request waits for a WAV to be made. Most calls are done well within it.
const PLAYBACK_WAIT: Duration = Duration::from_secs(12);
/// An original is kept this long after its compressed copy took its place.
const KEEP_ORIGINAL_MS: i64 = 7 * DAY_MS;
/// The longest a recording may take to compress before the next one gets its turn.
const COMPRESS_WAIT: Duration = Duration::from_secs(30 * 60);

// ---- keys -------------------------------------------------------------------------------------

/// Where the recording of a new call goes. A ring-media of 1.2.0 or older stores WAVs.
pub fn recording_key(app: &AppState, ringid: &str) -> String {
    if app.media.stores_opus() {
        app.config.s3_key("calls", ringid, "m4a")
    } else {
        app.config.s3_key("recordings", ringid, "wav")
    }
}

pub fn voicemail_key(app: &AppState, voicemail_id: &str) -> String {
    let extension = if app.media.stores_opus() {
        "m4a"
    } else {
        "wav"
    };
    app.config.s3_key("voicemail", voicemail_id, extension)
}

/// A key's folder (with everything before it), the folder's own name, and the file name without
/// its extension.
fn parts<'a>(key: &'a str, extension: &str) -> Option<(&'a str, &'a str, &'a str)> {
    let (folder, file) = key.rsplit_once('/')?;
    let id = file.strip_suffix(extension)?;
    let start = folder.rfind('/').map_or(0, |at| at + 1);
    Some((&folder[..start], &folder[start..], id))
}

/// Where the WAV made of a compressed file goes.
fn playback_key(key: &str) -> Option<String> {
    let (prefix, _, id) = parts(key, ".m4a")?;
    Some(format!("{prefix}playback/{id}.wav"))
}

/// Where the compressed copy of a WAV goes.
fn compressed_key(key: &str) -> Option<String> {
    let (prefix, folder, id) = parts(key, ".wav")?;
    let folder = if folder == "recordings" {
        "calls"
    } else {
        folder
    };
    Some(format!("{prefix}{folder}/{id}.m4a"))
}

/// The WAV a compressed file may have been made from.
fn original_key(key: &str) -> Option<String> {
    let (prefix, folder, id) = parts(key, ".m4a")?;
    let folder = if folder == "calls" {
        "recordings"
    } else {
        folder
    };
    Some(format!("{prefix}{folder}/{id}.wav"))
}

/// Everything that may be stored for `key`: deleting it deletes these too.
pub fn copies(key: &str) -> Vec<String> {
    [Some(key.to_string()), playback_key(key), original_key(key)]
        .into_iter()
        .flatten()
        .collect()
}

fn mime(key: &str) -> &'static str {
    if key.ends_with(".m4a") {
        "audio/mp4"
    } else {
        "audio/wav"
    }
}

/// Whether the bucket's rules archive `key`, and when that is the earliest.
fn may_be_archived(key: &str, ended_at: Option<i64>) -> bool {
    parts(key, ".m4a").is_some_and(|(_, folder, _)| folder == "calls")
        && ended_at.is_some_and(|at| now_ms() - at >= DAY_MS)
}

// ---- HTTP -------------------------------------------------------------------------------------

pub async fn get(
    State(app): State<AppState>,
    auth: Auth,
    Path(ringid): Path<String>,
) -> ApiResult<Json<Recording>> {
    let data = own_call(&app, &auth, &ringid)?;
    let Some(key) = ready_key(&data) else {
        return Ok(Json(summary(&data)));
    };
    let kept = kept(storage(&app)?, &data, key).await?;
    Ok(Json(describe(&app, &auth, &data, key, kept).await?))
}

/// Asks for an archived recording back. Repeating it is safe: everyone who asks is told when the
/// one copy is there.
pub async fn restore(
    State(app): State<AppState>,
    auth: Auth,
    Path(ringid): Path<String>,
) -> ApiResult<(StatusCode, Json<Recording>)> {
    let data = own_call(&app, &auth, &ringid)?;
    let Some(key) = ready_key(&data) else {
        return Err(ApiError::conflict("This call has no recording to restore."));
    };
    let s3 = storage(&app)?;
    let mut now_kept = kept(s3, &data, key).await?;
    if now_kept == Kept::Archived {
        s3.restore(key).await.map_err(unavailable)?;
        now_kept = Kept::Restoring;
    }
    if now_kept == Kept::Restoring {
        app.db.tx(|tx| asked(tx, &ringid, auth.uuid()))?;
        tracing::info!(ringid, "recording asked for from the archive");
    }
    let recording = describe(&app, &auth, &data, key, now_kept).await?;
    let status = if recording.storage == Some(RecordingStorage::Restoring) {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(recording)))
}

fn own_call(app: &AppState, auth: &Auth, ringid: &str) -> ApiResult<CallData> {
    let data = app
        .db
        .with(|c| calls::load(c, ringid))?
        .ok_or_else(|| ApiError::not_found("Call"))?;
    if !data.joined_ever(auth.uuid()) {
        return Err(ApiError::not_participant());
    }
    Ok(data)
}

fn ready_key(data: &CallData) -> Option<&str> {
    data.call
        .recording_key
        .as_deref()
        .filter(|_| data.call.recording_status == RecordingStatus::Ready)
}

fn storage(app: &AppState) -> ApiResult<&S3> {
    app.s3
        .as_ref()
        .ok_or_else(|| ApiError::dependency("Recording storage"))
}

fn unavailable(error: String) -> ApiError {
    tracing::error!(%error, "recording storage failed");
    ApiError::dependency("Recording storage")
}

async fn kept(s3: &S3, data: &CallData, key: &str) -> ApiResult<Kept> {
    if !may_be_archived(key, data.call.ended_at) {
        return Ok(Kept::Available { until: None });
    }
    s3.kept(key).await.map_err(unavailable)
}

/// What the call's row alone says.
fn summary(data: &CallData) -> Recording {
    Recording {
        status: data.call.recording_status,
        duration_ms: data.call.recording_duration_ms.map(|d| d.max(0) as u64),
        url: None,
        expires_at: None,
        mime_type: None,
        storage: None,
        ready_by: None,
        available_until: None,
    }
}

async fn describe(
    app: &AppState,
    auth: &Auth,
    data: &CallData,
    key: &str,
    kept: Kept,
) -> ApiResult<Recording> {
    let ringid = &data.call.ringid;
    let mut recording = summary(data);
    match kept {
        Kept::Available { until } => {
            recording.storage = Some(RecordingStorage::Available);
            recording.available_until = until;
            let Some(key) = playable(app, auth, key).await? else {
                recording.status = RecordingStatus::Processing;
                return Ok(recording);
            };
            let (url, expires_at) = storage(app)?.presign_get(&key).await.map_err(unavailable)?;
            recording.mime_type = Some(mime(&key).into());
            recording.url = Some(url);
            recording.expires_at = Some(expires_at);
        }
        Kept::Archived => recording.storage = Some(RecordingStorage::Archived),
        Kept::Restoring => {
            recording.storage = Some(RecordingStorage::Restoring);
            recording.ready_by = app
                .db
                .with(|c| {
                    c.query_row(
                        "SELECT requested_at FROM recording_restores WHERE ringid = ?1",
                        [ringid],
                        |r| r.get(0),
                    )
                    .optional()
                })?
                .map(|at: i64| time(at + RESTORE_MS));
        }
        Kept::Missing => {
            tracing::error!(ringid, "a stored recording is gone");
            recording.status = RecordingStatus::Failed;
        }
    }
    Ok(recording)
}

/// The key of a copy the asking app plays: `key` itself, or a WAV made of it now. `None` when that
/// takes longer than a request should; asking again later finds it.
pub async fn playable(app: &AppState, auth: &Auth, key: &str) -> ApiResult<Option<String>> {
    let Some(copy) = playback_key(key).filter(|_| !auth.opus_audio) else {
        return Ok(Some(key.to_string()));
    };
    if storage(app)?.kept(&copy).await.map_err(unavailable)? != Kept::Missing {
        return Ok(Some(copy));
    }
    match convert(app, key, &copy, PLAYBACK_WAIT).await {
        Some(true) => Ok(Some(copy)),
        Some(false) => Err(ApiError::dependency("Recording storage")),
        None => Ok(None),
    }
}

// ---- converting -------------------------------------------------------------------------------

/// The files ring-media is making, and who waits for each.
#[derive(Default)]
pub struct Conversions(Mutex<HashMap<String, watch::Sender<Option<bool>>>>);

impl Conversions {
    fn join(&self, to_key: &str) -> watch::Receiver<Option<bool>> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(to_key.to_string())
            .or_insert_with(|| watch::Sender::new(None))
            .subscribe()
    }

    fn finish(&self, to_key: &str, made: bool) {
        let waiting = self
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(to_key);
        if let Some(waiting) = waiting {
            waiting.send_replace(Some(made));
        }
    }
}

/// Has ring-media make `to_key` from `from_key` and says whether it did, or `None` when that is
/// not known within `wait`. ring-media ignores a request for a file it is already making.
async fn convert(app: &AppState, from_key: &str, to_key: &str, wait: Duration) -> Option<bool> {
    if !app.media.stores_opus() || !app.media.is_connected() {
        return None;
    }
    let mut result = app.conversions.join(to_key);
    app.media.send(ToMedia::AudioConvert {
        from_key: from_key.to_string(),
        to_key: to_key.to_string(),
    });
    let made = tokio::time::timeout(wait, result.wait_for(Option::is_some)).await;
    made.ok()?.ok().and_then(|made| *made)
}

/// ring-media made a file, or could not.
pub fn converted(app: &AppState, to_key: &str, error: Option<String>) {
    if let Some(error) = &error {
        tracing::warn!(to_key, error, "stored audio was not converted");
    } else if let Err(error) = take_over(app, to_key) {
        tracing::error!(%error, to_key, "could not store converted audio");
        app.conversions.finish(to_key, false);
        return;
    }
    app.conversions.finish(to_key, error.is_none());
}

fn take_over(app: &AppState, to_key: &str) -> rusqlite::Result<()> {
    let wanted = app.db.tx(|tx| settle(tx, to_key, now_ms()))?;
    if !wanted {
        crate::deletion::delete_stored(app, vec![to_key.to_string()]);
    }
    Ok(())
}

/// Puts a compressed file in the place of the WAV it was made from, which is deleted some days
/// later. Returns false when nothing needs the new file: its call or voicemail was deleted
/// meanwhile.
fn settle(tx: &Connection, to_key: &str, now: i64) -> rusqlite::Result<bool> {
    let Some(original) = original_key(to_key) else {
        // A WAV to play, for as long as what it was made from exists.
        let id = parts(to_key, ".wav").map_or("", |(_, _, id)| id);
        return tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM calls WHERE ringid = ?1)
                 OR EXISTS (SELECT 1 FROM voicemails WHERE voicemail_id = ?1 AND audio_key IS NOT NULL)",
            [id],
            |r| r.get(0),
        );
    };
    let moved = tx.execute(
        "UPDATE calls SET recording_key = ?2 WHERE recording_key = ?1",
        [&original, to_key],
    )? + tx.execute(
        "UPDATE voicemails SET audio_key = ?2 WHERE audio_key = ?1",
        [&original, to_key],
    )?;
    if moved > 0 {
        tx.execute(
            "INSERT OR IGNORE INTO pending_files (key, created_at, next_attempt_at) VALUES (?1, ?2, ?3)",
            params![original, now, now + KEEP_ORIGINAL_MS],
        )?;
        return Ok(true);
    }
    tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM calls WHERE recording_key = ?1)
             OR EXISTS (SELECT 1 FROM voicemails WHERE audio_key = ?1)",
        [to_key],
        |r| r.get(0),
    )
}

/// Compresses the WAVs stored before Ring did, one at a time, while nobody is on a call.
pub async fn compress_originals(app: AppState) {
    if app.s3.is_none() {
        return;
    }
    // Not tried again until the next start.
    let mut failed: HashSet<String> = HashSet::new();
    loop {
        let next = originals(&app)
            .into_iter()
            .filter(|from| !failed.contains(from))
            .find_map(|from| Some((compressed_key(&from)?, from)));
        let Some((to, from)) = next else {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            continue;
        };
        if !app.media.stores_opus() || !app.media.is_connected() || on_a_call(&app) {
            tokio::time::sleep(Duration::from_secs(60)).await;
            continue;
        }
        if convert(&app, &from, &to, COMPRESS_WAIT).await == Some(true) {
            tracing::info!(from, to, "stored audio compressed");
        } else {
            failed.insert(from);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

fn originals(app: &AppState) -> Vec<String> {
    app.db
        .with(|c| {
            let mut stmt = c.prepare(
                "SELECT recording_key FROM calls WHERE recording_status = 'ready' AND recording_key LIKE '%.wav'
                 UNION ALL
                 SELECT audio_key FROM voicemails WHERE audio_status = 'ready' AND audio_key LIKE '%.wav'",
            )?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            rows.collect()
        })
        .unwrap_or_else(|error| {
            tracing::error!(%error, "could not read stored audio to compress");
            vec![]
        })
}

fn on_a_call(app: &AppState) -> bool {
    app.db
        .with(|c| {
            c.query_row(
                "SELECT EXISTS (SELECT 1 FROM calls WHERE state IN ('ringing', 'active', 'voicemail'))",
                [],
                |r| r.get(0),
            )
        })
        .unwrap_or(true)
}

// ---- restoring --------------------------------------------------------------------------------

/// Records that `uuid` wants the recording back. The first request sets the clock.
fn asked(tx: &Connection, ringid: &str, uuid: &str) -> rusqlite::Result<()> {
    let now = now_ms();
    tx.execute(
        "INSERT OR IGNORE INTO recording_restores (ringid, requested_at, next_check_at) VALUES (?1, ?2, ?3)",
        params![ringid, now, now + RESTORE_CHECK_MS],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO recording_requests (ringid, account_uuid) VALUES (?1, ?2)",
        [ringid, uuid],
    )?;
    Ok(())
}

/// Looks for the recordings that were asked for, and tells those who asked when one is back.
pub async fn restore_worker(app: AppState) {
    let Some(s3) = app.s3.clone() else {
        return;
    };
    let mut tick = tokio::time::interval(Duration::from_secs(60));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let due: Vec<(String, Option<String>)> = app
            .db
            .with(|c| {
                let mut stmt = c.prepare(
                    "SELECT r.ringid, c.recording_key FROM recording_restores r JOIN calls c ON c.ringid = r.ringid
                     WHERE r.next_check_at <= ?1",
                )?;
                let rows = stmt.query_map([now_ms()], |r| Ok((r.get(0)?, r.get(1)?)))?;
                rows.collect()
            })
            .unwrap_or_else(|error| {
                tracing::error!(%error, "could not read the recordings asked for");
                vec![]
            });
        for (ringid, key) in due {
            let kept = match &key {
                Some(key) => s3.kept(key).await,
                None => Ok(Kept::Missing),
            };
            let later = match kept {
                Ok(Kept::Available { .. }) => {
                    restored(&app, &ringid);
                    continue;
                }
                Ok(Kept::Missing) => {
                    tracing::error!(ringid, "a recording that was asked for is gone");
                    let forgotten = app.db.tx(|tx| forget(tx, &ringid));
                    forgotten.err().map(|e| e.to_string())
                }
                // It was back and gone again before this looked, or S3 dropped the request.
                Ok(Kept::Archived) => s3.restore(key.as_deref().unwrap_or_default()).await.err(),
                Ok(Kept::Restoring) => None,
                Err(error) => Some(error),
            };
            if let Some(error) = later {
                tracing::warn!(%error, ringid, "could not check on a recording; trying again");
            }
            let _ = app.db.with(|c| {
                c.execute(
                    "UPDATE recording_restores SET next_check_at = ?2 WHERE ringid = ?1",
                    params![ringid, now_ms() + RESTORE_CHECK_MS],
                )
            });
        }
    }
}

/// Forgets a restore and returns who asked for it.
fn forget(tx: &Connection, ringid: &str) -> rusqlite::Result<Vec<String>> {
    let asked = {
        let mut stmt =
            tx.prepare("SELECT account_uuid FROM recording_requests WHERE ringid = ?1")?;
        let rows = stmt.query_map([ringid], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    tx.execute("DELETE FROM recording_requests WHERE ringid = ?1", [ringid])?;
    tx.execute("DELETE FROM recording_restores WHERE ringid = ?1", [ringid])?;
    Ok(asked)
}

/// Tells everyone who asked that the recording plays.
fn restored(app: &AppState, ringid: &str) {
    let result = app.db.tx(|tx| -> rusqlite::Result<_> {
        let asked = forget(tx, ringid)?;
        let Some(data) = calls::load(tx, ringid)? else {
            return Ok(None);
        };
        let now = now_ms();
        for uuid in asked.iter().filter(|u| data.is_silicon(u)) {
            crate::ting::enqueue(
                tx,
                &data.account(uuid),
                crate::ting::types::RECORDING_UPDATED,
                &format!("restored:{ringid}:{uuid}:{now}"),
                serde_json::json!({"ringid": ringid, "status": "ready"}),
                crate::ting::PRIORITY_NORMAL,
            )?;
        }
        Ok(Some((data, asked)))
    });
    match result {
        Ok(Some((data, asked))) => {
            tracing::info!(
                ringid,
                asked = asked.len(),
                "recording back from the archive"
            );
            app.ting.wake();
            for uuid in asked.iter().filter(|u| data.joined_ever(u)) {
                let event = Event::RecordingRestored {
                    ringid: ringid.to_string(),
                };
                app.hub.send_account(uuid, &event);
                if data.account(uuid).kind == AccountKind::Carbon {
                    crate::push::recording_restored(app, &data, uuid);
                }
            }
        }
        Ok(None) => {}
        Err(error) => tracing::error!(%error, ringid, "could not finish a restore"),
    }
}

/// The moment in an `x-amz-restore` header (`…, expiry-date="Fri, 21 Dec 2012 00:00:00 GMT"`).
pub fn restored_until(header: &str) -> Option<Time> {
    let date = header.split_once("expiry-date=\"")?.1.split_once('"')?.0;
    let at = chrono::DateTime::parse_from_rfc2822(date).ok()?;
    Some(Time(at.with_timezone(&chrono::Utc)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_and_its_copies_keep_their_names() {
        let stored = "production/calls/ring_1.m4a";
        assert_eq!(
            copies(stored),
            [
                stored,
                "production/playback/ring_1.wav",
                "production/recordings/ring_1.wav"
            ]
        );
        assert_eq!(
            compressed_key("production/recordings/ring_1.wav").as_deref(),
            Some(stored)
        );
        assert_eq!(
            compressed_key("voicemail/vm_1.wav").as_deref(),
            Some("voicemail/vm_1.m4a")
        );
        assert_eq!(
            original_key("voicemail/vm_1.m4a").as_deref(),
            Some("voicemail/vm_1.wav")
        );
        assert_eq!(copies("recordings/ring_1.wav"), ["recordings/ring_1.wav"]);
    }

    #[test]
    fn only_old_compressed_recordings_may_be_archived() {
        let old = Some(now_ms() - 2 * DAY_MS);
        assert!(may_be_archived("production/calls/ring_1.m4a", old));
        assert!(!may_be_archived(
            "production/calls/ring_1.m4a",
            Some(now_ms() - 1000)
        ));
        assert!(!may_be_archived("production/recordings/ring_1.wav", old));
        assert!(!may_be_archived("production/voicemail/vm_1.m4a", old));
    }

    #[test]
    fn the_restore_header_says_until_when() {
        let until = restored_until(
            r#"ongoing-request="false", expiry-date="Fri, 21 Dec 2012 00:00:00 GMT""#,
        );
        assert_eq!(until.unwrap().millis(), 1_356_048_000_000);
        assert_eq!(restored_until(r#"ongoing-request="true""#), None);
    }

    fn database() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        crate::db::migrate(&c).unwrap();
        c.execute_batch(
            "INSERT INTO calls (ringid, state, created_by, created_at, recording_status, recording_key)
             VALUES ('ring_1', 'ended', 'a', 1, 'ready', 'p/recordings/ring_1.wav');",
        )
        .unwrap();
        c
    }

    fn one<T: rusqlite::types::FromSql>(c: &Connection, sql: &str) -> T {
        c.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn a_compressed_copy_replaces_the_original_which_goes_later() {
        let c = database();
        assert!(settle(&c, "p/calls/ring_1.m4a", 1_000).unwrap());
        let key: String = one(&c, "SELECT recording_key FROM calls");
        assert_eq!(key, "p/calls/ring_1.m4a");
        let due: i64 = one(
            &c,
            "SELECT next_attempt_at FROM pending_files WHERE key = 'p/recordings/ring_1.wav'",
        );
        assert_eq!(due, 1_000 + KEEP_ORIGINAL_MS);
        // Reported twice: still wanted, and the date stands.
        assert!(settle(&c, "p/calls/ring_1.m4a", 9_000).unwrap());
        assert_eq!(one::<i64>(&c, "SELECT COUNT(*) FROM pending_files"), 1);
    }

    #[test]
    fn an_original_put_back_by_hand_is_not_deleted() {
        let c = database();
        settle(&c, "p/calls/ring_1.m4a", 0).unwrap();
        let due = KEEP_ORIGINAL_MS;
        // The call plays the compressed copy: the original goes.
        assert_eq!(crate::deletion::keep_files_in_use(&c, due).unwrap(), 0);
        c.execute_batch("UPDATE calls SET recording_key = 'p/recordings/ring_1.wav'")
            .unwrap();
        assert_eq!(crate::deletion::keep_files_in_use(&c, due - 1).unwrap(), 0);
        assert_eq!(crate::deletion::keep_files_in_use(&c, due).unwrap(), 1);
        assert_eq!(one::<i64>(&c, "SELECT COUNT(*) FROM pending_files"), 0);
    }

    #[test]
    fn a_copy_of_something_deleted_is_not_wanted() {
        let c = database();
        assert!(settle(&c, "p/playback/ring_1.wav", 0).unwrap());
        assert!(!settle(&c, "p/playback/ring_2.wav", 0).unwrap());
        assert!(!settle(&c, "p/calls/ring_2.m4a", 0).unwrap());
    }

    #[test]
    fn deleting_a_recording_does_not_wait_for_the_original() {
        let c = database();
        settle(&c, "p/calls/ring_1.m4a", now_ms()).unwrap();
        crate::deletion::queue_files(&c, [&"p/calls/ring_1.m4a".to_string()]).unwrap();
        let later: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM pending_files WHERE next_attempt_at > ?1",
                [now_ms()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(later, 0);
        assert_eq!(one::<i64>(&c, "SELECT COUNT(*) FROM pending_files"), 3);
    }

    #[test]
    fn everyone_who_asked_is_told_once() {
        let c = database();
        asked(&c, "ring_1", "a").unwrap();
        asked(&c, "ring_1", "b").unwrap();
        asked(&c, "ring_1", "a").unwrap();
        let mut told = forget(&c, "ring_1").unwrap();
        told.sort();
        assert_eq!(told, ["a", "b"]);
        assert!(forget(&c, "ring_1").unwrap().is_empty());
    }
}
