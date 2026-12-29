//! Calls from the request to the last timer, on a real Postgres (`db::testing`). LiveKit is a
//! stand-in that says who is in the room, and ring-media is a row that says it is connected.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use ring_proto::{AcceptCall, CreateCall, CreatedCall, InviteToCall};
use tower::ServiceExt;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::app::{AppState, testing};
use crate::calls::engine;
use crate::db::testing::{TestDb, database};
use crate::db::{exec, maybe, row, value, values};
use crate::extract::{Auth, authenticate};
use crate::util::{now_ms, sha256_hex};
use crate::{events, media, router, timers};

/// Who is in every room, or `None` when LiveKit does not answer.
type InRoom = Arc<Mutex<Option<Vec<String>>>>;

/// LiveKit's answer to every request, which is protobuf: field 1 is a list of participants, whose
/// field 2 is their identity. To anything but a question for those it reads as empty.
fn livekit(in_room: &InRoom, request: &Request) -> axum::response::Response {
    let Some(identities) = in_room.lock().unwrap().clone() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut body = Vec::new();
    if request.uri().path().ends_with("/ListParticipants") {
        for identity in identities {
            let mut participant = vec![0x12, identity.len() as u8];
            participant.extend(identity.as_bytes());
            body.extend([0x0a, participant.len() as u8]);
            body.extend(participant);
        }
    }
    ([("content-type", "application/protobuf")], body).into_response()
}

/// The session token of a device.
fn token(device: &str) -> String {
    format!("rst_{}", sha256_hex(device.as_bytes()))
}

struct Stage {
    test: TestDb,
    app: AppState,
    in_room: InRoom,
}

impl Stage {
    /// A server with the carbons `one` (on `dev_1`) and `two` (on `dev_2` and `dev_3`) signed in.
    async fn new() -> Option<Stage> {
        let test = database().await?;
        let in_room: InRoom = Arc::new(Mutex::new(Some(vec![])));
        let state = in_room.clone();
        let router = axum::Router::new()
            .fallback(move |request: Request| async move { livekit(&state, &request) });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        let app = testing::with(test.db.clone(), |config| config.livekit_url = url);
        let mut conn = app.db.conn().await.unwrap();
        for (uuid, device) in [("one", "dev_1"), ("two", "dev_2"), ("two", "dev_3")] {
            exec!(
                conn,
                "INSERT INTO accounts (uuid, id, kind, on_ring, profile_checked_at, lookup_checked_at, updated_at)
                 VALUES ($1, 'c:' || $1, 'carbon', TRUE, $2, $2, 1) ON CONFLICT DO NOTHING",
                uuid,
                now_ms()
            )
            .unwrap();
            crate::settings::ensure_row(&mut conn, uuid).await.unwrap();
            exec!(
                conn,
                "INSERT INTO sessions (device_id, token_hash, account_uuid, platform, created_at, last_seen_at, expires_at, signed_in_at)
                 VALUES ($1, $2, $3, 'ios', 1, $4, $5, 1)",
                device,
                sha256_hex(token(device).as_bytes()),
                uuid,
                now_ms(),
                i64::MAX
            )
            .unwrap();
        }
        drop(conn);
        Some(Stage { test, app, in_room })
    }

    async fn on(&self, device: &str) -> Auth {
        authenticate(&self.app, &token(device), false)
            .await
            .unwrap()
    }

    async fn call(&self) -> CreatedCall {
        let request = CreateCall {
            to: "c:two".into(),
            video: false,
            start: None,
            context: None,
            context_mode: None,
            approval_id: None,
        };
        engine::create(&self.app, &self.on("dev_1").await, request)
            .await
            .unwrap()
    }

    /// The silicons `three` and `four`, signed in on `cli_3` and `cli_4`, talk with each other.
    async fn silicons_talk(&self) -> String {
        let mut conn = self.app.db.conn().await.unwrap();
        for (uuid, device) in [("three", "cli_3"), ("four", "cli_4")] {
            exec!(
                conn,
                "INSERT INTO accounts (uuid, id, kind, on_ring, profile_checked_at, lookup_checked_at, updated_at)
                 VALUES ($1, 'si:' || $1, 'silicon', TRUE, $2, $2, 1)",
                uuid,
                now_ms()
            )
            .unwrap();
            crate::settings::ensure_row(&mut conn, uuid).await.unwrap();
            exec!(
                conn,
                "INSERT INTO sessions (device_id, token_hash, account_uuid, platform, created_at, last_seen_at, expires_at, signed_in_at)
                 VALUES ($1, $2, $3, 'cli', 1, $4, $5, 1)",
                device,
                sha256_hex(token(device).as_bytes()),
                uuid,
                now_ms(),
                i64::MAX
            )
            .unwrap();
        }
        drop(conn);
        let request = CreateCall {
            to: "si:four".into(),
            video: false,
            start: None,
            context: None,
            context_mode: None,
            approval_id: None,
        };
        let made = engine::create(&self.app, &self.on("cli_3").await, request)
            .await
            .unwrap();
        let ringid = made.call.ringid;
        assert_eq!(
            engine::limit_silicons(&self.app, &ringid).await.unwrap(),
            None
        );
        self.accept(&ringid, "cli_4").await.unwrap();
        ringid
    }

    /// Moves everything that happened on a call into the past.
    async fn later(&self, ringid: &str, by: Duration) {
        let mut conn = self.app.db.conn().await.unwrap();
        for sql in [
            "UPDATE calls SET answered_at = answered_at - $2 WHERE ringid = $1",
            "UPDATE participants SET left_at = left_at - $2 WHERE ringid = $1",
            "UPDATE transcript_entries SET at = at - $2 WHERE ringid = $1",
        ] {
            let by = by.as_millis() as i64;
            exec!(conn, sqlx::AssertSqlSafe(sql), ringid, by).unwrap();
        }
    }

    async fn says(&self, ringid: &str, text: &str) {
        let mut conn = self.app.db.conn().await.unwrap();
        let kind = ring_proto::EntryKind::Speech;
        let nothing = serde_json::json!({});
        crate::transcript::append(&mut conn, ringid, kind, None, Some(text), nothing, None)
            .await
            .unwrap();
    }

    /// Whether somebody will look how long silicons talk on this call.
    async fn silicons_watched(&self, ringid: &str) -> bool {
        let mut conn = self.app.db.conn().await.unwrap();
        value!(
            conn,
            "SELECT EXISTS (SELECT 1 FROM timers WHERE name = 'silicons:' || $1)",
            ringid
        )
        .unwrap()
    }

    async fn accept(&self, ringid: &str, device: &str) -> crate::error::ApiResult<()> {
        let request = AcceptCall::default();
        engine::accept(&self.app, &self.on(device).await, ringid, request)
            .await
            .map(|_| ())
    }

    async fn state(&self, ringid: &str) -> String {
        let mut conn = self.app.db.conn().await.unwrap();
        value!(conn, "SELECT state FROM calls WHERE ringid = $1", ringid).unwrap()
    }

    async fn entries(&self, ringid: &str, kind: &str) -> i64 {
        let mut conn = self.app.db.conn().await.unwrap();
        value!(
            conn,
            "SELECT count(*) FROM transcript_entries WHERE ringid = $1 AND kind = $2",
            ringid,
            kind
        )
        .unwrap()
    }

    /// A ring-media worker that is connected.
    async fn worker(&self, worker_id: &str) {
        let mut conn = self.app.db.conn().await.unwrap();
        exec!(
            conn,
            "INSERT INTO media_workers (worker_id, copy_id, connection, version, draining, silicon_video, stores_opus, seen_at)
             VALUES ($1, 'copy', 'link', '1', FALSE, TRUE, TRUE, ring_now() + 60000)",
            worker_id
        )
        .unwrap();
    }

    /// The types of the commands that wait for a worker, in their order.
    async fn commands(&self, worker_id: &str) -> Vec<String> {
        let mut conn = self.app.db.conn().await.unwrap();
        values!(
            conn,
            "SELECT command::JSONB ->> 'type' FROM media_commands WHERE worker_id = $1 AND ringid IS NOT NULL ORDER BY id",
            worker_id
        )
        .unwrap()
    }

    async fn end(self) {
        self.app.stopping.cancel();
        self.app.tasks.close();
        self.app.tasks.wait().await;
        self.app.stopping_done.cancel();
        self.test.remove().await;
    }
}

#[tokio::test]
async fn of_two_devices_that_accept_at_once_one_gets_the_call() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    for _ in 0..5 {
        let ringid = stage.call().await.call.ringid;
        let (first, second) = tokio::join!(
            stage.accept(&ringid, "dev_2"),
            stage.accept(&ringid, "dev_3")
        );
        assert_ne!(first.is_ok(), second.is_ok());
        let refused = first.err().or(second.err()).unwrap();
        assert_eq!(refused.code, ring_proto::codes::INVITATION_NOT_RINGING);
        assert_eq!(stage.state(&ringid).await, "active");
        assert_eq!(stage.entries(&ringid, "answered").await, 1);
        let one = stage.on("dev_1").await;
        engine::leave(&stage.app, &one, &ringid).await.unwrap();
        assert_eq!(stage.state(&ringid).await, "ended");
    }
    stage.end().await;
}

#[tokio::test]
async fn an_invitation_that_ran_out_while_no_server_ran_is_missed_once() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    let ringid = stage.call().await.call.ringid;
    let mut conn = stage.app.db.conn().await.unwrap();
    let due: i64 = value!(
        conn,
        "SELECT due_at - ring_now() FROM timers WHERE name LIKE 'expiry:%'"
    )
    .unwrap();
    let rings = ring_proto::RINGING_SECONDS as i64 * 1000;
    assert!((rings - 5000..=rings).contains(&due), "{due}");
    exec!(
        conn,
        "UPDATE timers SET due_at = 1 WHERE name LIKE 'expiry:%'"
    )
    .unwrap();
    drop(conn);
    // The server starts again.
    tokio::spawn(events::listen(stage.app.clone()));
    tokio::spawn(timers::worker(stage.app.clone()));
    for _ in 0..100 {
        if stage.state(&ringid).await != "ringing" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_ne!(stage.state(&ringid).await, "ringing");
    // Running it once more changes nothing.
    let mut conn = stage.app.db.conn().await.unwrap();
    let invitation: String = value!(conn, "SELECT invitation_id FROM invitations").unwrap();
    drop(conn);
    engine::expire_invitation(&stage.app, &ringid, &invitation)
        .await
        .unwrap();
    assert_eq!(stage.entries(&ringid, "missed").await, 1);
    stage.end().await;
}

#[tokio::test]
async fn a_timer_fires_within_a_second_and_once() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    tokio::spawn(events::listen(stage.app.clone()));
    tokio::spawn(timers::worker(stage.app.clone()));
    // Time for the first look, after which the worker sleeps until something wakes it.
    tokio::time::sleep(Duration::from_millis(700)).await;
    let mut conn = stage.app.db.conn().await.unwrap();
    let ringid = stage.call().await.call.ringid;
    let job = timers::Job::Expiry {
        ringid: ringid.clone(),
        invitation_id: value!(conn, "SELECT invitation_id FROM invitations").unwrap(),
    };
    let start = std::time::Instant::now();
    timers::schedule(&mut conn, "again", Duration::from_millis(300), &job)
        .await
        .unwrap();
    while stage.state(&ringid).await == "ringing" {
        assert!(start.elapsed() < Duration::from_millis(1300));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(start.elapsed() >= Duration::from_millis(300));
    drop(conn);
    stage.end().await;
}

#[tokio::test]
async fn who_left_while_no_server_ran_is_noticed() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    let app = &stage.app;
    let ringid = stage.call().await.call.ringid;
    stage.accept(&ringid, "dev_2").await.unwrap();
    let mut conn = app.db.conn().await.unwrap();
    exec!(conn, "UPDATE participants SET joined_at = 1").unwrap();
    exec!(conn, "DELETE FROM timers WHERE name LIKE 'grace:%'").unwrap();
    let grace = async || {
        let mut conn = app.db.conn().await.unwrap();
        let names: Vec<String> = values!(
            conn,
            "SELECT name FROM timers WHERE name LIKE 'grace:%' ORDER BY name"
        )
        .unwrap();
        names
    };

    // LiveKit does not answer: nobody is taken for gone.
    *stage.in_room.lock().unwrap() = None;
    engine::check_rooms(app).await.unwrap();
    assert!(grace().await.is_empty());

    // Only the caller is still there.
    *stage.in_room.lock().unwrap() = Some(vec!["carbon:one:dev_1".into()]);
    engine::check_rooms(app).await.unwrap();
    assert_eq!(grace().await, [format!("grace:{ringid}:two")]);
    assert_eq!(stage.state(&ringid).await, "active");

    // Back in time.
    let two = "carbon:two:dev_2".to_string();
    stage
        .in_room
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .push(two.clone());
    engine::media_lost(app, &ringid, "two", &two, true)
        .await
        .unwrap();
    assert_eq!(stage.state(&ringid).await, "active");

    // Or not.
    stage.in_room.lock().unwrap().as_mut().unwrap().pop();
    engine::media_lost(app, &ringid, "two", &two, true)
        .await
        .unwrap();
    assert_eq!(stage.state(&ringid).await, "ended");
    drop(conn);
    stage.end().await;
}

#[tokio::test]
async fn a_carbon_the_recorder_misses_is_off_the_call_whatever_livekit_says() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    let app = &stage.app;
    let ringid = stage.call().await.call.ringid;
    stage.accept(&ringid, "dev_2").await.unwrap();
    let mut conn = app.db.conn().await.unwrap();
    exec!(conn, "UPDATE participants SET joined_at = 1").unwrap();
    // LiveKit crashed. The one that runs now still names who was there before.
    let two = "carbon:two:dev_2";
    *stage.in_room.lock().unwrap() = Some(vec!["carbon:one:dev_1".into(), two.into()]);
    engine::check_rooms(app).await.unwrap();
    engine::media_lost(app, &ringid, "two", two, true)
        .await
        .unwrap();
    assert_eq!(stage.state(&ringid).await, "active");

    // The call is on another device by now.
    engine::drop_carbon(app, &ringid, "two", "carbon:two:dev_3")
        .await
        .unwrap();
    assert_eq!(stage.state(&ringid).await, "active");
    engine::drop_carbon(app, &ringid, "two", two).await.unwrap();
    assert_eq!(stage.state(&ringid).await, "ended");
    // Said twice, it changes nothing.
    engine::drop_carbon(app, &ringid, "two", two).await.unwrap();
    assert_eq!(stage.entries(&ringid, "left").await, 1);
    drop(conn);
    stage.end().await;
}

const MINUTE: Duration = Duration::from_secs(60);

#[tokio::test]
async fn silicons_talk_with_each_other_for_half_an_hour() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    let app = &stage.app;
    stage.worker("first").await;
    let ringid = stage.silicons_talk().await;
    for _ in 0..7 {
        let next = engine::limit_silicons(app, &ringid).await.unwrap().unwrap();
        assert!(next > 4 * MINUTE && next <= 5 * MINUTE, "{next:?}");
        stage.later(&ringid, 4 * MINUTE).await;
        stage.says(&ringid, "And another thing.").await;
    }
    // 28 minutes: the end comes before the silence would count.
    let next = engine::limit_silicons(app, &ringid).await.unwrap().unwrap();
    assert!(next > MINUTE && next <= 2 * MINUTE, "{next:?}");
    assert_eq!(stage.state(&ringid).await, "active");
    assert!(stage.silicons_watched(&ringid).await);

    stage.later(&ringid, 2 * MINUTE).await;
    stage.says(&ringid, "And one more.").await;
    assert_eq!(engine::limit_silicons(app, &ringid).await.unwrap(), None);
    assert_eq!(stage.state(&ringid).await, "ended");
    assert_eq!(stage.entries(&ringid, "note").await, 1);
    assert!(!stage.silicons_watched(&ringid).await);
    let mut conn = app.db.conn().await.unwrap();
    let (reason, recording): (String, String) = row!(
        conn,
        "SELECT end_reason, recording_status FROM calls WHERE ringid = $1",
        &ringid
    )
    .unwrap()
    .unwrap();
    assert_eq!((&*reason, &*recording), ("completed", "processing"));
    let on_it: i64 = value!(
        conn,
        "SELECT (SELECT count(*) FROM participants WHERE state = 'joined') + (SELECT count(*) FROM silicon_reservations)"
    )
    .unwrap();
    assert_eq!(on_it, 0);
    let commands = stage.commands("first").await;
    assert!(commands.contains(&"recorder.stop".into()), "{commands:?}");
    assert!(commands.contains(&"call.closed".into()), "{commands:?}");
    drop(conn);
    stage.end().await;
}

#[tokio::test]
async fn silicons_that_say_nothing_are_off_the_call_after_five_minutes() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    let ringid = stage.silicons_talk().await;
    stage.later(&ringid, 6 * MINUTE).await;
    stage.says(&ringid, "Are you still there?").await;
    stage.later(&ringid, 4 * MINUTE).await;
    let mut conn = stage.app.db.conn().await.unwrap();
    let due = "UPDATE timers SET due_at = 1 WHERE name LIKE 'silicons:%'";
    assert_eq!(exec!(conn, due).unwrap(), 1);
    tokio::spawn(events::listen(stage.app.clone()));
    tokio::spawn(timers::worker(stage.app.clone()));
    let mut left: i64 = 0;
    for _ in 0..100 {
        left = value!(
            conn,
            "SELECT due_at - ring_now() FROM timers WHERE name LIKE 'silicons:%'"
        )
        .unwrap();
        if left > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!((50_000..=60_000).contains(&left), "{left}");
    assert_eq!(stage.state(&ringid).await, "active");

    stage.later(&ringid, MINUTE).await;
    exec!(conn, due).unwrap();
    stage.app.timers.wake(Duration::ZERO);
    for _ in 0..100 {
        if stage.state(&ringid).await == "ended" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(stage.state(&ringid).await, "ended");
    drop(conn);
    stage.end().await;
}

#[tokio::test]
async fn a_carbon_on_the_call_has_all_the_time_they_want() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    let app = &stage.app;
    let ringid = stage.silicons_talk().await;
    let three = stage.on("cli_3").await;
    let to = InviteToCall { to: "c:one".into() };
    engine::invite(app, &three, &ringid, to).await.unwrap();
    stage.accept(&ringid, "dev_1").await.unwrap();
    stage.later(&ringid, 600 * MINUTE).await;
    assert_eq!(engine::limit_silicons(app, &ringid).await.unwrap(), None);
    assert_eq!(stage.state(&ringid).await, "active");

    // Alone again, the silicons have their time from now on.
    let mut conn = app.db.conn().await.unwrap();
    exec!(conn, "DELETE FROM timers WHERE name LIKE 'silicons:%'").unwrap();
    drop(conn);
    let one = stage.on("dev_1").await;
    engine::leave(app, &one, &ringid).await.unwrap();
    assert!(stage.silicons_watched(&ringid).await);
    let next = engine::limit_silicons(app, &ringid).await.unwrap().unwrap();
    assert!(next > 4 * MINUTE, "{next:?}");
    // One of them goes: nobody is left to talk with.
    engine::leave(app, &three, &ringid).await.unwrap();
    assert_eq!(stage.state(&ringid).await, "ended");
    assert_eq!(stage.entries(&ringid, "note").await, 0);

    // Between carbons nobody looks at the time.
    let ringid = stage.call().await.call.ringid;
    stage.accept(&ringid, "dev_2").await.unwrap();
    assert!(!stage.silicons_watched(&ringid).await);
    stage.end().await;
}

#[tokio::test]
async fn a_call_goes_on_with_another_media_worker() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    let app = &stage.app;
    stage.worker("first").await;
    let ringid = stage.call().await.call.ringid;
    stage.accept(&ringid, "dev_2").await.unwrap();
    assert!(
        stage
            .commands("first")
            .await
            .contains(&"recorder.start".into())
    );

    // Nobody moves anything while the worker is there.
    stage.worker("second").await;
    media::tend(app, true).await;
    assert!(stage.commands("second").await.is_empty());

    let mut conn = app.db.conn().await.unwrap();
    exec!(
        conn,
        "UPDATE media_workers SET seen_at = 1 WHERE worker_id = 'first'"
    )
    .unwrap();
    // A server that just started does not know yet who is gone.
    media::tend(app, false).await;
    assert!(stage.commands("second").await.is_empty());
    media::tend(app, true).await;
    assert_eq!(
        stage.commands("second").await,
        [
            "recorder.start",
            "authority.changed",
            "authority.changed",
            "roster.changed"
        ]
    );
    assert!(stage.commands("first").await.is_empty());

    // The call ends, and its worker with it, before the recording is finished: another one is asked
    // to put it together, which needs no way into the room.
    let one = stage.on("dev_1").await;
    engine::leave(app, &one, &ringid).await.unwrap();
    assert_eq!(stage.state(&ringid).await, "ended");
    stage.worker("third").await;
    exec!(
        conn,
        "UPDATE media_workers SET seen_at = 1 WHERE worker_id = 'second'"
    )
    .unwrap();
    media::tend(app, true).await;
    let due: Option<i64> = maybe!(
        conn,
        "SELECT due_at - ring_now() FROM timers WHERE name = $1",
        engine::recording_timer(&ringid)
    )
    .unwrap();
    assert!(due.is_some_and(|due| due <= 0));
    let again = engine::finish_recording(app, &ringid).await.unwrap();
    assert!(again.is_some());
    let token: String = value!(
        conn,
        "SELECT command::JSONB ->> 'token' FROM media_commands WHERE worker_id = 'third' AND command LIKE '%recorder.start%'"
    )
    .unwrap();
    assert_eq!(token, "");
    drop(conn);
    stage.end().await;
}

/// Counts what sqlx sends to Postgres.
struct Queries(Arc<AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Queries {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() == "sqlx::query" {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[tokio::test]
async fn a_page_of_calls_takes_a_fixed_number_of_queries() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    let mut conn = stage.app.db.conn().await.unwrap();
    for n in 0..60 {
        let ringid = format!("ring_{n:02}");
        exec!(
            conn,
            "INSERT INTO calls (ringid, state, created_by, created_at, ended_at) VALUES ($1, 'ended', 'one', $2, $2)",
            &ringid,
            1000 + n
        )
        .unwrap();
        exec!(
            conn,
            "INSERT INTO participants (ringid, account_uuid, state, joined_at, device_id) VALUES ($1, 'one', 'left', $2, 'dev_1')",
            &ringid,
            1000 + n
        )
        .unwrap();
        exec!(
            conn,
            "INSERT INTO invitations (invitation_id, ringid, from_uuid, to_uuid, state, created_at, expires_at, call_uuid)
             VALUES ('inv_' || $1, $1, 'one', 'two', 'missed', $2, $2, 'call')",
            &ringid,
            1000 + n
        )
        .unwrap();
    }
    drop(conn);
    let page = async |limit: usize| {
        let queries = Arc::new(AtomicUsize::new(0));
        let counting = tracing_subscriber::registry()
            .with(Queries(queries.clone()))
            .set_default();
        let request = Request::get(format!("/v1/calls?limit={limit}"))
            .header("authorization", format!("Bearer {}", token("dev_1")))
            .body(axum::body::Body::empty())
            .unwrap();
        let answer = router::build(stage.app.clone())
            .oneshot(request)
            .await
            .unwrap();
        drop(counting);
        assert_eq!(answer.status(), StatusCode::OK);
        let body = axum::body::to_bytes(answer.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["items"].as_array().unwrap().len(), limit);
        assert_eq!(body["items"][0]["ringid"], "ring_59");
        queries.load(Ordering::Relaxed)
    };
    let few = page(2).await;
    let many = page(50).await;
    println!("a page of 50 calls takes {many} queries");
    assert_eq!(few, many);
    assert!((1..=12).contains(&many), "{many} queries");
    stage.end().await;
}

#[tokio::test]
async fn silicon_default_voice_and_migration() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    let mut conn = stage.app.db.conn().await.unwrap();
    let t0 = 1_700_000_000_000i64;

    // Seed accounts and settings as the old server left them (everyone defaulted to "gleam").
    let accounts = [
        ("si_untouched", "silicon"),
        ("si_multi_sess", "silicon"),
        ("si_chose_gleam", "silicon"),
        ("si_saved_other", "silicon"),
        ("si_chose_other", "silicon"),
        ("si_unclear", "silicon"),
        ("c_untouched", "carbon"),
        ("si_new", "silicon"),
        ("c_new", "carbon"),
    ];
    for (uuid, kind) in accounts {
        let prefix = if kind == "silicon" { "si:" } else { "c:" };
        exec!(
            conn,
            "INSERT INTO accounts (uuid, id, kind, on_ring, profile_checked_at, lookup_checked_at, updated_at)
             VALUES ($1, $2, $3, TRUE, $4, $4, $4)",
            uuid,
            format!("{prefix}{uuid}"),
            kind,
            now_ms()
        )
        .unwrap();
    }

    let add_session = async |conn: &mut crate::db::Conn,
                             uuid: &str,
                             device: &str,
                             created_at: i64| {
        exec!(
            conn,
            "INSERT INTO sessions (device_id, token_hash, account_uuid, platform, created_at, last_seen_at, expires_at, signed_in_at)
             VALUES ($1, $2, $3, 'cli', $4, $4, $5, $4)",
            device,
            sha256_hex(token(device).as_bytes()),
            uuid,
            created_at,
            i64::MAX
        )
        .unwrap();
    };
    let add_settings = async |conn: &mut crate::db::Conn,
                              uuid: &str,
                              voice: &str,
                              revision: i64,
                              updated_at: i64| {
        exec!(
            conn,
            "INSERT INTO settings (account_uuid, voice, revision, updated_at)
                 VALUES ($1, $2, $3, $4)",
            uuid,
            voice,
            revision,
            updated_at
        )
        .unwrap();
    };

    // Never chose: settings created right at sign-in.
    add_session(&mut conn, "si_untouched", "dev_si_untouched", t0).await;
    add_settings(&mut conn, "si_untouched", "gleam", 1, t0 + 40).await;

    // Never chose, later signed in on a second device too.
    add_session(&mut conn, "si_multi_sess", "dev_si_m1", t0).await;
    add_session(&mut conn, "si_multi_sess", "dev_si_m2", t0 + 60_000).await;
    add_settings(&mut conn, "si_multi_sess", "gleam", 1, t0 + 15).await;

    // Explicitly saved {"voice": "gleam"} later (revision stays 1, updated_at moved).
    add_session(&mut conn, "si_chose_gleam", "dev_si_gleam", t0).await;
    add_settings(&mut conn, "si_chose_gleam", "gleam", 1, t0 + 5_000).await;

    // Saved another setting within 1 s of sign-in (revision became 2).
    add_session(&mut conn, "si_saved_other", "dev_si_other_set", t0).await;
    add_settings(&mut conn, "si_saved_other", "gleam", 2, t0 + 100).await;

    // Explicitly chose another voice.
    add_session(&mut conn, "si_chose_other", "dev_si_vesper", t0).await;
    add_settings(&mut conn, "si_chose_other", "vesper", 2, t0 + 5_000).await;

    // Unclear: no session row at all.
    add_settings(&mut conn, "si_unclear", "gleam", 1, t0).await;

    // Carbon who never chose: must keep gleam.
    add_session(&mut conn, "c_untouched", "dev_c_untouched", t0).await;
    add_settings(&mut conn, "c_untouched", "gleam", 1, t0 + 40).await;

    // Running call for si_untouched: its active rep_voice must stay gleam.
    exec!(
        conn,
        "INSERT INTO calls (ringid, state, created_by, created_at, answered_at)
         VALUES ('ring_running', 'active', 'si_untouched', $1, $1)",
        t0
    )
    .unwrap();
    exec!(
        conn,
        "INSERT INTO participants (ringid, account_uuid, state, joined_at, rep_status, rep_voice)
         VALUES ('ring_running', 'si_untouched', 'joined', $1, 'live', 'gleam')",
        t0
    )
    .unwrap();
    drop(conn);

    // Run migrate on the pre-existing data.
    stage.app.db.migrate().await.unwrap();

    let mut conn = stage.app.db.conn().await.unwrap();
    let voice_of = async |conn: &mut crate::db::Conn, uuid: &str| {
        crate::settings::load(conn, uuid)
            .await
            .unwrap()
            .settings
            .voice
    };
    assert_eq!(
        voice_of(&mut conn, "si_untouched").await,
        ring_proto::DEFAULT_SILICON_VOICE
    );
    assert_eq!(
        voice_of(&mut conn, "si_multi_sess").await,
        ring_proto::DEFAULT_SILICON_VOICE
    );
    assert_eq!(voice_of(&mut conn, "si_chose_gleam").await, "gleam");
    assert_eq!(voice_of(&mut conn, "si_saved_other").await, "gleam");
    assert_eq!(voice_of(&mut conn, "si_chose_other").await, "vesper");
    assert_eq!(voice_of(&mut conn, "si_unclear").await, "gleam");
    assert_eq!(voice_of(&mut conn, "c_untouched").await, "gleam");

    let running_voice: String = value!(
        conn,
        "SELECT rep_voice FROM participants WHERE ringid = 'ring_running' AND account_uuid = 'si_untouched'"
    )
    .unwrap();
    assert_eq!(running_voice, "gleam");

    // Fallback load without a settings row, and ensure_row for new sign-ins.
    assert_eq!(
        voice_of(&mut conn, "si_new").await,
        ring_proto::DEFAULT_SILICON_VOICE
    );
    assert_eq!(voice_of(&mut conn, "c_new").await, "gleam");
    crate::settings::ensure_row(&mut conn, "si_new")
        .await
        .unwrap();
    crate::settings::ensure_row(&mut conn, "c_new")
        .await
        .unwrap();
    assert_eq!(
        voice_of(&mut conn, "si_new").await,
        ring_proto::DEFAULT_SILICON_VOICE
    );
    assert_eq!(voice_of(&mut conn, "c_new").await, "gleam");
    drop(conn);

    // GET /v1/voices reports silicon default for silicons, carbon default for carbons and anon.
    let voices_default = async |auth_device: Option<&str>| -> String {
        let mut req = Request::get("/v1/voices");
        if let Some(dev) = auth_device {
            req = req.header("authorization", format!("Bearer {}", token(dev)));
        }
        let resp = router::build(stage.app.clone())
            .oneshot(req.body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        body["default"].as_str().unwrap().to_owned()
    };
    assert_eq!(
        voices_default(Some("dev_si_untouched")).await,
        ring_proto::DEFAULT_SILICON_VOICE
    );
    assert_eq!(voices_default(Some("dev_c_untouched")).await, "gleam");
    assert_eq!(voices_default(None).await, "gleam");

    // A migrated silicon who explicitly switches back to gleam keeps gleam across later migrates.
    let patch_req = Request::patch("/v1/settings")
        .header(
            "authorization",
            format!("Bearer {}", token("dev_si_untouched")),
        )
        .header("content-type", "application/json")
        .body(axum::body::Body::from(r#"{"voice":"gleam"}"#))
        .unwrap();
    let patch_resp = router::build(stage.app.clone())
        .oneshot(patch_req)
        .await
        .unwrap();
    assert_eq!(patch_resp.status(), StatusCode::OK);
    stage.app.db.migrate().await.unwrap();
    let mut conn = stage.app.db.conn().await.unwrap();
    assert_eq!(voice_of(&mut conn, "si_untouched").await, "gleam");

    // Live (old) server compatibility: _sqlx_migrations stays valid for old ready() (>= 2)
    // and schema columns are unchanged.
    let max_ver: Option<i64> = value!(
        conn,
        "SELECT max(version) FROM _sqlx_migrations WHERE success"
    )
    .unwrap();
    assert!(max_ver.unwrap_or(0) >= 2);
    drop(conn);

    stage.end().await;
}
