//! Stored audio. A call is recorded once, for everyone who was on it, as Opus in MP4 under
//! `calls/`. The bucket's lifecycle rules (`deploy/stack.yaml`) move it to the archive after a day,
//! where it stays; someone who was on the call can ask for it back, which takes hours, and is told
//! when it plays again. Voicemail is as small but stays at hand: it is a few seconds of audio, less
//! than archiving would cost.
//!
//! Apps that do not say they play Opus get a WAV made for them under `playback/`, which the bucket
//! deletes after a day. Recordings from before Ring compressed them are WAVs under `recordings/`;
//! they are compressed one at a time while nobody is on a call.
//!
//! While a call runs, ring-media keeps its recording in pieces under `pieces/<ringid>/`. Only
//! ring-media deletes those, once the finished file is stored, unless the call itself is deleted.
//!
//! S3 not answering, or refusing this server, says nothing about a file: the work is tried again
//! later. Only a file that S3 says is not there counts as gone.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ring_proto::internal::ToMedia;
use ring_proto::{AccountKind, Event, Recording, RecordingStatus, RecordingStorage, Time};
use tokio::sync::watch;

use crate::app::AppState;
use crate::calls::{self, CallData};
use crate::db::{Conn, Result, exec, maybe, rows, value, values};
use crate::error::{ApiError, ApiResult};
use crate::events::{self, Wake};
use crate::extract::Auth;
use crate::media;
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
const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(60 * 60);

// ---- keys -------------------------------------------------------------------------------------

/// Where the recording of a new call goes. A ring-media of 1.2.0 or older (not `opus`) stores WAVs.
pub fn recording_key(app: &AppState, opus: bool, ringid: &str) -> String {
    if opus {
        app.config.s3_key("calls", ringid, "m4a")
    } else {
        app.config.s3_key("recordings", ringid, "wav")
    }
}

pub fn voicemail_key(app: &AppState, opus: bool, voicemail_id: &str) -> String {
    let extension = if opus { "m4a" } else { "wav" };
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
    let folder = match folder {
        "recordings" => "calls",
        "playback" => return None,
        other => other,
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

/// Where ring-media keeps the pieces of a call's recording until the file at `key` is finished. It
/// ends in `/`: everything under it belongs to that one call.
fn pieces_key(key: &str) -> Option<String> {
    let (prefix, folder, id) = parts(key, ".m4a").or_else(|| parts(key, ".wav"))?;
    let recording = matches!(folder, "calls" | "recordings") && is_ringid(id);
    recording.then(|| format!("{prefix}pieces/{id}/"))
}

/// The call whose pieces are under `key`. Nothing but `…/pieces/<ringid>/` is accepted, because
/// deleting such a key deletes everything under it.
pub fn call_of_pieces(key: &str) -> Option<&str> {
    let (folder, id) = key.strip_suffix('/')?.rsplit_once('/')?;
    let name = folder.rsplit_once('/').map_or(folder, |(_, name)| name);
    (name == "pieces" && is_ringid(id)).then_some(id)
}

/// Exactly what `util::new_id` makes for a call: 26 digits and letters, without i, l, o and u.
fn is_ringid(id: &str) -> bool {
    id.strip_prefix(ring_proto::prefix::CALL).is_some_and(|id| {
        id.len() == 26
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b.is_ascii_lowercase() && !b"ilou".contains(&b)))
    })
}

/// Everything that may be stored for `key`: deleting it deletes these too.
pub fn copies(key: &str) -> Vec<String> {
    [
        Some(key.to_string()),
        playback_key(key),
        original_key(key),
        compressed_key(key),
        pieces_key(key),
    ]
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
    let data = own_call(&app, &auth, &ringid).await?;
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
    let data = own_call(&app, &auth, &ringid).await?;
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
        let mut tx = app.db.begin().await?;
        if !asked(&mut tx, &ringid, auth.uuid()).await? {
            return Err(ApiError::not_found("Call"));
        }
        tx.commit().await?;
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

async fn own_call(app: &AppState, auth: &Auth, ringid: &str) -> ApiResult<CallData> {
    let mut conn = app.db.conn().await?;
    let data = calls::load(&mut conn, ringid)
        .await?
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
            let mut conn = app.db.conn().await?;
            let asked: Option<i64> = maybe!(
                conn,
                "SELECT requested_at FROM recording_restores WHERE ringid = $1",
                ringid
            )?;
            recording.ready_by = asked.map(|at| time(at + RESTORE_MS));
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
    match convert(app, key, &copy, PLAYBACK_WAIT).await? {
        Some(true) => Ok(Some(copy)),
        Some(false) => Err(ApiError::dependency("Recording storage")),
        None => Ok(None),
    }
}

// ---- converting -------------------------------------------------------------------------------

/// The files that requests here wait for ring-media to make. Which copy of this server hears of one
/// is up to ring-media, so `Wake::Converted` tells them all.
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

    pub fn finish(&self, to_key: &str, made: bool) {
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
/// not known within `wait`. Asking again for a file that is being made changes nothing.
async fn convert(
    app: &AppState,
    from_key: &str,
    to_key: &str,
    wait: Duration,
) -> ApiResult<Option<bool>> {
    let mut result = {
        let mut conn = app.db.conn().await?;
        if !media::is_connected(&mut conn).await? || !media::stores_opus(&mut conn).await? {
            return Ok(None);
        }
        // Before asking, so the answer cannot come first.
        let result = app.conversions.join(to_key);
        let command = ToMedia::AudioConvert {
            from_key: from_key.to_string(),
            to_key: to_key.to_string(),
        };
        media::send(&mut conn, &[command]).await?;
        result
    };
    let made = tokio::time::timeout(wait, result.wait_for(Option::is_some)).await;
    Ok(made.ok().and_then(|made| made.ok().and_then(|made| *made)))
}

/// ring-media made a file, or could not. It may say so twice.
pub async fn converted(app: &AppState, to_key: &str, error: Option<String>) -> ApiResult<()> {
    let mut tx = app.db.begin().await?;
    let wanted = match &error {
        None => settle(&mut tx, to_key, now_ms()).await?,
        Some(error) => {
            tracing::warn!(to_key, error, "stored audio was not converted");
            source_exists(&mut tx, to_key).await?
        }
    };
    if !wanted {
        crate::deletion::delete_stored(&mut tx, vec![to_key.to_string()]).await?;
    }
    let made = Wake::Converted {
        to_key: to_key.to_string(),
        made: error.is_none(),
    };
    events::wake(&mut tx, &made).await?;
    tx.commit().await?;
    Ok(())
}

/// Whether the call or voicemail is still there whose audio `key` is.
async fn source_exists(conn: &mut Conn, key: &str) -> Result<bool> {
    let id = parts(key, ".wav")
        .or_else(|| parts(key, ".m4a"))
        .map_or("", |(_, _, id)| id);
    value!(
        conn,
        "SELECT EXISTS (SELECT 1 FROM calls WHERE ringid = $1)
             OR EXISTS (SELECT 1 FROM voicemails WHERE voicemail_id = $1 AND audio_key IS NOT NULL)",
        id
    )
}

/// Puts a compressed file in the place of the WAV it was made from, which is deleted some days
/// later. Returns false when nothing needs the new file: its call or voicemail was deleted
/// meanwhile.
async fn settle(conn: &mut Conn, to_key: &str, now: i64) -> Result<bool> {
    let Some(original) = original_key(to_key) else {
        // A WAV to play, for as long as what it was made from exists.
        return source_exists(conn, to_key).await;
    };
    let moved = exec!(
        conn,
        "UPDATE calls SET recording_key = $2 WHERE recording_key = $1",
        &original,
        to_key
    )? + exec!(
        conn,
        "UPDATE voicemails SET audio_key = $2 WHERE audio_key = $1",
        &original,
        to_key
    )?;
    if moved > 0 {
        exec!(
            conn,
            "INSERT INTO pending_files (key, created_at, next_attempt_at) VALUES ($1, $2, $3)
             ON CONFLICT (key) DO UPDATE SET next_attempt_at = GREATEST(pending_files.next_attempt_at, excluded.next_attempt_at)",
            original,
            now,
            now + KEEP_ORIGINAL_MS
        )?;
        return Ok(true);
    }
    value!(
        conn,
        "SELECT EXISTS (SELECT 1 FROM calls WHERE recording_key = $1)
             OR EXISTS (SELECT 1 FROM voicemails WHERE audio_key = $1)",
        to_key
    )
}

/// Compresses one of the WAVs stored before Ring did, unless somebody is on a call. Returns when to
/// come back.
pub async fn compress_next(app: &AppState) -> ApiResult<Duration> {
    if app.s3.is_none() {
        return Ok(HOUR);
    }
    let from: Option<String> = {
        let mut conn = app.db.conn().await?;
        // Any of them, so one that cannot be compressed does not keep the others waiting.
        maybe!(
            conn,
            "SELECT key FROM (
               SELECT recording_key FROM calls WHERE recording_status = 'ready' AND recording_key LIKE '%.wav'
               UNION ALL
               SELECT audio_key FROM voicemails WHERE audio_status = 'ready' AND audio_key LIKE '%.wav'
             ) AS originals(key) ORDER BY random() LIMIT 1"
        )?
    };
    let Some((from, to)) = from.and_then(|from| compressed_key(&from).map(|to| (from, to))) else {
        return Ok(HOUR);
    };
    let ready = {
        let mut conn = app.db.conn().await?;
        let on_a_call: bool = value!(
            conn,
            "SELECT EXISTS (SELECT 1 FROM calls WHERE state IN ('ringing', 'active', 'voicemail'))"
        )?;
        !on_a_call && media::is_connected(&mut conn).await? && media::stores_opus(&mut conn).await?
    };
    if !ready {
        return Ok(MINUTE);
    }
    let made = tokio::select! {
        made = convert(app, &from, &to, COMPRESS_WAIT) => made?,
        // ring-media goes on, and tells whoever runs by then.
        _ = app.stopping.cancelled() => return Ok(MINUTE),
    };
    if made != Some(true) {
        return Ok(HOUR);
    }
    tracing::info!(from, to, "stored audio compressed");
    Ok(Duration::from_secs(2))
}

// ---- restoring --------------------------------------------------------------------------------

/// Records that `uuid` wants the recording back. The first request sets the clock. Returns false
/// when the call is not there any more.
async fn asked(conn: &mut Conn, ringid: &str, uuid: &str) -> Result<bool> {
    let call: Option<i32> = maybe!(
        conn,
        "SELECT 1 FROM calls WHERE ringid = $1 FOR KEY SHARE",
        ringid
    )?;
    if call.is_none() {
        return Ok(false);
    }
    let now = now_ms();
    // The update that changes nothing locks the row, so `forget` finds this request or comes first.
    exec!(
        conn,
        "INSERT INTO recording_restores (ringid, requested_at, next_check_at) VALUES ($1, $2, $3)
         ON CONFLICT (ringid) DO UPDATE SET ringid = excluded.ringid",
        ringid,
        now,
        now + RESTORE_CHECK_MS
    )?;
    exec!(
        conn,
        "INSERT INTO recording_requests (ringid, account_uuid) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        ringid,
        uuid
    )?;
    Ok(true)
}

/// Looks for the recordings that were asked for, and tells those who asked when one is back.
/// Returns when to look again.
pub async fn check_restores(app: &AppState) -> ApiResult<Duration> {
    let Some(s3) = &app.s3 else {
        return Ok(HOUR);
    };
    let due: Vec<(String, Option<String>)> = {
        let mut conn = app.db.conn().await?;
        rows!(
            conn,
            "SELECT r.ringid, c.recording_key FROM recording_restores r JOIN calls c ON c.ringid = r.ringid
             WHERE r.next_check_at <= $1 ORDER BY r.next_check_at",
            now_ms()
        )?
    };
    for (ringid, key) in due {
        if app.stopping.is_cancelled() {
            break;
        }
        let kept = match &key {
            Some(key) => s3.kept(key).await,
            None => Ok(Kept::Missing),
        };
        let later = match kept {
            Ok(Kept::Available { .. }) => {
                restored(app, &ringid).await?;
                continue;
            }
            Ok(Kept::Missing) => {
                tracing::error!(ringid, "a recording that was asked for is gone");
                let mut tx = app.db.begin().await?;
                forget(&mut tx, &ringid).await?;
                tx.commit().await?;
                continue;
            }
            // It was back and gone again before this looked, or S3 dropped the request.
            Ok(Kept::Archived) => s3.restore(key.as_deref().unwrap_or_default()).await.err(),
            Ok(Kept::Restoring) => None,
            Err(error) => Some(error),
        };
        if let Some(error) = later {
            tracing::warn!(%error, ringid, "could not check on a recording; trying again");
        }
        let mut conn = app.db.conn().await?;
        exec!(
            conn,
            "UPDATE recording_restores SET next_check_at = $2 WHERE ringid = $1",
            ringid,
            now_ms() + RESTORE_CHECK_MS
        )?;
    }
    Ok(MINUTE)
}

/// Forgets a restore and returns who asked for it. Only one caller gets them.
async fn forget(conn: &mut Conn, ringid: &str) -> Result<Vec<String>> {
    exec!(
        conn,
        "DELETE FROM recording_restores WHERE ringid = $1",
        ringid
    )?;
    values!(
        conn,
        "DELETE FROM recording_requests WHERE ringid = $1 RETURNING account_uuid",
        ringid
    )
}

/// Tells everyone who asked that the recording plays.
async fn restored(app: &AppState, ringid: &str) -> ApiResult<()> {
    let mut tx = app.db.begin().await?;
    let asked = forget(&mut tx, ringid).await?;
    let Some(data) = calls::load(&mut tx, ringid).await? else {
        return Ok(());
    };
    let now = now_ms();
    for uuid in asked.iter().filter(|u| data.is_silicon(u)) {
        crate::ting::enqueue(
            &mut tx,
            &data.account(uuid),
            crate::ting::types::RECORDING_UPDATED,
            &format!("restored:{ringid}:{uuid}:{now}"),
            serde_json::json!({"ringid": ringid, "status": "ready"}),
            crate::ting::PRIORITY_NORMAL,
        )
        .await?;
    }
    let listeners: Vec<&String> = asked.iter().filter(|u| data.joined_ever(u)).collect();
    for uuid in &listeners {
        let event = Event::RecordingRestored {
            ringid: ringid.to_string(),
        };
        events::send(&mut tx, uuid, &event).await?;
    }
    tx.commit().await?;
    tracing::info!(
        ringid,
        asked = asked.len(),
        "recording back from the archive"
    );
    for uuid in listeners {
        if data.account(uuid).kind == AccountKind::Carbon {
            crate::push::recording_restored(app, &data, uuid);
        }
    }
    Ok(())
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

    const ID: &str = "ring_01jz8k2m4n6p8q0r2s4t6v8w0x";

    #[test]
    fn a_file_and_its_copies_keep_their_names() {
        let stored = format!("production/calls/{ID}.m4a");
        let original = format!("production/recordings/{ID}.wav");
        let pieces = format!("production/pieces/{ID}/");
        assert_eq!(
            copies(&stored),
            [
                stored.clone(),
                format!("production/playback/{ID}.wav"),
                original.clone(),
                pieces.clone()
            ]
        );
        assert_eq!(copies(&original), [original.clone(), stored, pieces]);
        assert_eq!(
            copies("voicemail/vm_1.wav"),
            ["voicemail/vm_1.wav", "voicemail/vm_1.m4a"]
        );
        assert_eq!(
            original_key("voicemail/vm_1.m4a").as_deref(),
            Some("voicemail/vm_1.wav")
        );
        assert_eq!(copies("playback/ring_1.wav"), ["playback/ring_1.wav"]);
        assert_eq!(
            pieces_key(&format!("calls/{ID}.m4a")).unwrap(),
            format!("pieces/{ID}/")
        );
        assert_eq!(pieces_key(&format!("voicemail/{ID}.m4a")), None);
        assert_eq!(pieces_key("calls/ring_1.m4a"), None);
    }

    #[test]
    fn only_the_pieces_of_one_call_can_be_deleted_together() {
        for prefix in ["", "production/", "a/b/"] {
            let key = format!("{prefix}pieces/{ID}/");
            assert_eq!(call_of_pieces(&key), Some(ID), "{key}");
        }
        for wrong in [
            String::new(),
            "/".into(),
            "pieces/".into(),
            "production/pieces/".into(),
            "production/pieces//".into(),
            "production/".into(),
            "production/calls/".into(),
            ID.into(),
            format!("{ID}/"),
            format!("pieces/{ID}"),
            format!("production/pieces/{ID}//"),
            format!("production/pieces/{ID}/run/"),
            format!("production/calls/{ID}/"),
            format!("production/mypieces/{ID}/"),
            format!("production/pieces/{}/", &ID[..ID.len() - 1]),
            format!("production/pieces/{ID}0/"),
            format!("production/pieces/{}/", ID.to_uppercase()),
            "production/pieces/ring_/".into(),
            "production/pieces/ring_01jz8k2m4n6p8q0r2s4t6v8w0*/".into(),
            "production/pieces/ring_01jz8k2m4n6p8q0r2s4t6v8wil/".into(),
            "production/pieces/vm_01jz8k2m4n6p8q0r2s4t6v8w0x/".into(),
        ] {
            assert_eq!(call_of_pieces(&wrong), None, "{wrong}");
        }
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

    use crate::db::testing::{TestDb, database};

    async fn recorded(test: &TestDb) {
        let mut conn = test.db.conn().await.unwrap();
        exec!(
            conn,
            "INSERT INTO calls (ringid, state, created_by, created_at, recording_status, recording_key)
             VALUES ('ring_1', 'ended', 'a', 1, 'ready', 'p/recordings/ring_1.wav')"
        )
        .unwrap();
    }

    async fn waiting(conn: &mut Conn) -> i64 {
        value!(conn, "SELECT COUNT(*) FROM pending_files").unwrap()
    }

    #[tokio::test]
    async fn a_compressed_copy_replaces_the_original_which_goes_later() {
        let Some(test) = database().await else { return };
        recorded(&test).await;
        let mut c = test.db.conn().await.unwrap();
        assert!(settle(&mut c, "p/calls/ring_1.m4a", 1_000).await.unwrap());
        let key: String = value!(c, "SELECT recording_key FROM calls").unwrap();
        assert_eq!(key, "p/calls/ring_1.m4a");
        // Reported twice: still wanted, and the date stands.
        assert!(settle(&mut c, "p/calls/ring_1.m4a", 9_000).await.unwrap());
        let due: Vec<(String, i64)> =
            rows!(c, "SELECT key, next_attempt_at FROM pending_files").unwrap();
        assert_eq!(
            due,
            [(
                "p/recordings/ring_1.wav".to_string(),
                1_000 + KEEP_ORIGINAL_MS
            )]
        );
        drop(c);
        test.remove().await;
    }

    #[tokio::test]
    async fn an_original_put_back_by_hand_is_not_deleted() {
        use crate::deletion::next_file;
        let Some(test) = database().await else { return };
        recorded(&test).await;
        let mut c = test.db.conn().await.unwrap();
        settle(&mut c, "p/calls/ring_1.m4a", 0).await.unwrap();
        let due = KEEP_ORIGINAL_MS;
        assert!(next_file(&mut c, due - 1).await.unwrap().is_none());
        // The call plays the compressed copy: the original goes.
        let original = next_file(&mut c, due).await.unwrap().unwrap();
        assert_eq!(original.key, "p/recordings/ring_1.wav");
        exec!(
            c,
            "UPDATE calls SET recording_key = 'p/recordings/ring_1.wav'"
        )
        .unwrap();
        assert!(next_file(&mut c, original.next).await.unwrap().is_none());
        assert_eq!(waiting(&mut c).await, 0);
        drop(c);
        test.remove().await;
    }

    #[tokio::test]
    async fn a_copy_of_something_deleted_is_not_wanted() {
        let Some(test) = database().await else { return };
        recorded(&test).await;
        let mut c = test.db.conn().await.unwrap();
        assert!(settle(&mut c, "p/playback/ring_1.wav", 0).await.unwrap());
        assert!(!settle(&mut c, "p/playback/ring_2.wav", 0).await.unwrap());
        assert!(!settle(&mut c, "p/calls/ring_2.m4a", 0).await.unwrap());
        drop(c);
        test.remove().await;
    }

    #[tokio::test]
    async fn deleting_a_recording_does_not_wait_for_the_original() {
        let Some(test) = database().await else { return };
        recorded(&test).await;
        let mut c = test.db.conn().await.unwrap();
        settle(&mut c, "p/calls/ring_1.m4a", now_ms())
            .await
            .unwrap();
        crate::deletion::queue_files(&mut c, &["p/calls/ring_1.m4a".to_string()])
            .await
            .unwrap();
        let later: i64 = value!(
            c,
            "SELECT COUNT(*) FROM pending_files WHERE next_attempt_at > $1",
            now_ms()
        )
        .unwrap();
        assert_eq!(later, 0);
        assert_eq!(waiting(&mut c).await, 3);
        drop(c);
        test.remove().await;
    }

    #[tokio::test]
    async fn everyone_who_asked_is_told_once() {
        let Some(test) = database().await else { return };
        recorded(&test).await;
        let mut c = test.db.conn().await.unwrap();
        for uuid in ["a", "b", "a"] {
            assert!(asked(&mut c, "ring_1", uuid).await.unwrap());
        }
        assert!(!asked(&mut c, "ring_2", "a").await.unwrap());
        let mut told = forget(&mut c, "ring_1").await.unwrap();
        told.sort();
        assert_eq!(told, ["a", "b"]);
        assert!(forget(&mut c, "ring_1").await.unwrap().is_empty());
        drop(c);
        test.remove().await;
    }

    #[tokio::test]
    async fn a_request_made_while_the_others_are_told_is_not_lost() {
        let Some(test) = database().await else { return };
        recorded(&test).await;
        let mut telling = test.db.begin().await.unwrap();
        assert!(asked(&mut telling, "ring_1", "a").await.unwrap());
        telling.commit().await.unwrap();
        let mut asking = test.db.begin().await.unwrap();
        assert!(asked(&mut asking, "ring_1", "b").await.unwrap());
        let db = test.db.clone();
        let telling = tokio::spawn(async move {
            let mut conn = db.conn().await.unwrap();
            forget(&mut conn, "ring_1").await.unwrap()
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!telling.is_finished());
        asking.commit().await.unwrap();
        let mut told = telling.await.unwrap();
        told.sort();
        assert_eq!(told, ["a", "b"]);
        test.remove().await;
    }
}
