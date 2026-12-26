//! Calls from the request to the last timer, on a real Postgres (`db::testing`). LiveKit is a
//! stand-in that says who is in the room, and ring-media is a row that says it is connected.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use ring_proto::{AcceptCall, CreateCall, CreatedCall};
use tower::ServiceExt;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::app::{AppState, testing};
use crate::calls::engine;
use crate::db::testing::{TestDb, database};
use crate::db::{exec, maybe, value, values};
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
