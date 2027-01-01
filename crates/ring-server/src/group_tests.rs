//! Calls of several: taking someone off one, coming in late, and who hears about it. As in `tests`, on
//! a real Postgres with a stand-in for LiveKit.

use std::time::Duration;

use axum::extract::Request;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::postgres::PgListener;
use tower::ServiceExt;

use crate::calls::engine;
use crate::db::{exec, maybe, value, values};
use crate::router;
use crate::tests::{Stage, jwt_claims, token};
use crate::util::{now_ms, sha256_hex};

impl Stage {
    /// Signs in one more account, `five` on `dev_five` or `si_six` on `dev_si_six`.
    async fn with(&self, uuid: &str) {
        let (kind, platform) = match uuid.strip_prefix("si_") {
            Some(_) => ("silicon", "cli"),
            None => ("carbon", "ios"),
        };
        let mut conn = self.app.db.conn().await.unwrap();
        exec!(
            conn,
            "INSERT INTO accounts (uuid, id, kind, on_ring, profile_checked_at, lookup_checked_at, updated_at)
             VALUES ($1, $2, $3, TRUE, $4, $4, 1)",
            uuid,
            id(uuid),
            kind,
            now_ms()
        )
        .unwrap();
        crate::settings::ensure_row(&mut conn, uuid).await.unwrap();
        if kind == "silicon" {
            exec!(
                conn,
                "INSERT INTO ting_subscriptions (account_uuid, enabled, updated_at) VALUES ($1, TRUE, 1)",
                uuid
            )
            .unwrap();
        }
        let device = format!("dev_{uuid}");
        exec!(
            conn,
            "INSERT INTO sessions (device_id, token_hash, account_uuid, platform, created_at, last_seen_at, expires_at, signed_in_at)
             VALUES ($1, $2, $3, $4, 1, $5, $6, 1)",
            &device,
            sha256_hex(token(&device).as_bytes()),
            uuid,
            platform,
            now_ms(),
            i64::MAX
        )
        .unwrap();
    }

    /// One request on a call, from a device.
    async fn post(
        &self,
        ringid: &str,
        what: &str,
        device: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let request = Request::post(format!("/v1/calls/{ringid}/{what}"))
            .header("authorization", format!("Bearer {}", token(device)))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let response = router::build(self.app.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    async fn ok(&self, ringid: &str, what: &str, device: &str, body: Value) -> Value {
        let (status, answer) = self.post(ringid, what, device, body).await;
        assert!(status.is_success(), "{what} from {device}: {answer}");
        answer
    }

    async fn refused(
        &self,
        ringid: &str,
        what: &str,
        device: &str,
        body: Value,
        status: u16,
        code: &str,
    ) {
        let (got, answer) = self.post(ringid, what, device, body).await;
        assert_eq!(
            (got.as_u16(), answer["error"]["code"].as_str()),
            (status, Some(code)),
            "{what} from {device}: {answer}"
        );
    }

    /// `one` called `two`, who answered on `dev_2`, and everybody in `more` was invited by `one` and
    /// answered.
    async fn group(&self, more: &[&str]) -> String {
        let ringid = self.call().await.call.ringid;
        self.ok(&ringid, "accept", "dev_2", json!({})).await;
        for uuid in more {
            self.bring(&ringid, "dev_1", uuid).await;
        }
        ringid
    }

    async fn bring(&self, ringid: &str, device: &str, uuid: &str) {
        self.ok(ringid, "invite", device, json!({"to": id(uuid)}))
            .await;
        let answer = json!({});
        self.ok(ringid, "accept", &format!("dev_{uuid}"), answer)
            .await;
    }

    async fn count(&self, sql: &'static str, ringid: &str) -> i64 {
        let mut conn = self.app.db.conn().await.unwrap();
        value!(conn, sqlx::AssertSqlSafe(sql), ringid).unwrap()
    }

    /// The identities LiveKit was asked to take out of a room.
    fn put_out(&self, identity: &str) -> bool {
        self.lk_calls.lock().unwrap().iter().any(|(path, body)| {
            path.ends_with("/RemoveParticipant")
                && body
                    .windows(identity.len())
                    .any(|w| w == identity.as_bytes())
        })
    }
}

/// How an account of these tests is called.
fn id(uuid: &str) -> String {
    let kind = if uuid.starts_with("si_") { "si" } else { "c" };
    format!("{kind}:{uuid}")
}

fn participant<'a>(call: &'a Value, uuid: &str) -> &'a Value {
    let all = call["participants"].as_array().unwrap();
    all.iter()
        .find(|p| p["account"]["uuid"] == uuid)
        .unwrap_or(&Value::Null)
}

/// Everything sent to an account from now on: the types of the events and their data.
struct Heard(PgListener);

impl Heard {
    async fn new(stage: &Stage) -> Heard {
        let mut listener = PgListener::connect(&stage.test.url).await.unwrap();
        listener.listen("ring_events").await.unwrap();
        Heard(listener)
    }

    async fn by(&mut self, stage: &Stage, uuid: &str) -> Vec<Value> {
        let mut heard = vec![];
        while let Ok(Ok(sent)) =
            tokio::time::timeout(Duration::from_millis(250), self.0.recv()).await
        {
            let mut payload = sent.payload().to_owned();
            if let Some(id) = payload.strip_prefix("stored ") {
                let mut conn = stage.app.db.conn().await.unwrap();
                let id: i64 = id.trim().parse().unwrap();
                payload =
                    value!(conn, "SELECT payload FROM event_frames WHERE id = $1", id).unwrap();
            }
            let (head, body) = payload.split_once('\n').unwrap();
            let to = head.strip_prefix("to ").unwrap_or_default();
            if to.split(',').any(|t| t == uuid) {
                heard.push(serde_json::from_str(body).unwrap());
            }
        }
        heard
    }
}

fn types(heard: &[Value]) -> Vec<&str> {
    heard.iter().map(|e| e["type"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn whoever_placed_a_call_removes_anyone_and_the_others_whom_they_invited() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    for uuid in ["five", "six", "si_three"] {
        stage.with(uuid).await;
    }
    let ringid = stage.group(&["si_three"]).await;
    stage.bring(&ringid, "dev_2", "five").await;

    // Nobody but a carbon on the call who placed it or invited them.
    let remove = async |device: &str, to: &str, status: u16, code: &str| {
        let body = json!({"to": to});
        stage
            .refused(&ringid, "remove", device, body, status, code)
            .await;
    };
    remove("dev_2", "c:one", 403, "forbidden").await;
    remove("dev_2", "si:si_three", 403, "forbidden").await;
    remove("dev_five", "c:two", 403, "forbidden").await;
    remove("dev_si_three", "c:five", 403, "forbidden").await;
    remove("dev_six", "c:five", 403, "not_participant").await;
    // Themselves, somebody who is not there, and nonsense.
    remove("dev_1", "c:one", 400, "invalid_input").await;
    remove("dev_1", "c:six", 409, "conflict").await;
    remove("dev_1", "", 400, "invalid_input").await;
    assert_eq!(stage.entries(&ringid, "left").await, 0);

    // `two` takes off whom they invited.
    stage.lk_calls.lock().unwrap().clear();
    let answer = stage
        .ok(&ringid, "remove", "dev_2", json!({"to": "@C:five"}))
        .await;
    let five = participant(&answer["call"], "five");
    assert_eq!(
        (&five["state"], &five["removed"]),
        (&json!("left"), &json!(true))
    );
    assert!(five["media_identity"].is_null() && five["left_at"].is_string());
    assert_eq!(participant(&answer["call"], "two")["removed"], json!(false));
    assert_eq!(answer["call"]["state"], "active");
    let mut conn = stage.app.db.conn().await.unwrap();
    let by: String = value!(
        conn,
        "SELECT data::JSONB #>> '{removed_by,uuid}' FROM transcript_entries WHERE kind = 'left'"
    )
    .unwrap();
    assert_eq!(by, "two");
    drop(conn);
    // Their device goes, whatever it does itself, and may not come back with the token it has.
    let device = "carbon:five:dev_five";
    let due = "SELECT count(*) FROM timers WHERE name = 'remove:' || $1 || ':carbon:five:dev_five'";
    assert_eq!(stage.count(due, &ringid).await, 1);
    engine::remove_from_room(&stage.app, &ringid, device)
        .await
        .unwrap();
    assert!(stage.put_out(device));
    let mut conn = stage.app.db.conn().await.unwrap();
    exec!(conn, "DELETE FROM timers WHERE name LIKE 'remove:%'").unwrap();
    drop(conn);
    engine::media_joined(&stage.app, &ringid, device)
        .await
        .unwrap();
    assert_eq!(stage.count(due, &ringid).await, 1);

    // And they come back only when they are called again.
    for (what, status, code) in [
        ("join", 403, "forbidden"),
        ("media", 403, "not_participant"),
        ("accept", 409, "invitation_not_ringing"),
        ("leave", 403, "not_participant"),
    ] {
        let body = json!({});
        stage
            .refused(&ringid, what, "dev_five", body, status, code)
            .await;
    }
    stage
        .refused(
            &ringid,
            "remove",
            "dev_1",
            json!({"to": "c:five"}),
            409,
            "conflict",
        )
        .await;
    stage.bring(&ringid, "dev_1", "five").await;
    let call = stage.ok(&ringid, "media", "dev_five", json!({})).await;
    let five = participant(&call["call"], "five");
    assert_eq!(
        (&five["state"], &five["removed"]),
        (&json!("joined"), &json!(false))
    );
    // Hanging up is not being removed.
    stage.ok(&ringid, "leave", "dev_five", json!({})).await;
    let call = stage.ok(&ringid, "join", "dev_five", json!({})).await;
    assert_eq!(participant(&call["call"], "five")["removed"], false);

    // Now it was `one` who invited them, so `two` may not any more. `one` may remove `two`, whom a call
    // of two would not survive, but this one does.
    let body = json!({"to": "c:five"});
    stage
        .refused(&ringid, "remove", "dev_2", body, 403, "forbidden")
        .await;
    for (to, state) in [("two", "active"), ("si_three", "active"), ("five", "ended")] {
        let answer = stage
            .ok(&ringid, "remove", "dev_1", json!({"to": id(to)}))
            .await;
        assert_eq!(answer["call"]["state"], state, "after {to}");
        assert_eq!(participant(&answer["call"], to)["removed"], true);
    }
    let body = json!({"to": "c:two"});
    stage
        .refused(&ringid, "remove", "dev_1", body, 409, "call_ended")
        .await;
    stage.end().await;
}

#[tokio::test]
async fn a_silicon_that_is_removed_stops_speaking_and_is_told() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    stage.with("si_three").await;
    stage.worker("media_1").await;
    let ringid = stage.group(&["si_three"]).await;
    let commands = stage.commands("media_1").await;
    assert!(commands.contains(&"representative.start".into()));
    let reserved = "SELECT count(*) FROM silicon_reservations WHERE ringid = $1";
    assert_eq!(stage.count(reserved, &ringid).await, 1);

    let answer = stage
        .ok(&ringid, "remove", "dev_1", json!({"to": "si:si_three"}))
        .await;
    let silicon = participant(&answer["call"], "si_three");
    assert_eq!(silicon["removed"], true);
    assert_eq!(silicon["representative"]["status"], "ended");
    assert_eq!(answer["call"]["state"], "active");
    let commands = stage.commands("media_1").await;
    assert_eq!(
        commands[commands.len() - 2..],
        ["representative.stop", "roster.changed"]
    );
    // It is free for another call at once.
    assert_eq!(stage.count(reserved, &ringid).await, 0);

    // It hears by whom, and nobody else is told that it is them.
    let mut conn = stage.app.db.conn().await.unwrap();
    let told: Vec<String> = values!(
        conn,
        "SELECT convert_from(body, 'UTF8') FROM ting_outbox WHERE type = 'ring.participantLeft'"
    )
    .unwrap();
    assert_eq!(told.len(), 1, "{told:?}");
    let told: Value = serde_json::from_str(&told[0]).unwrap();
    let text = told.to_string();
    assert!(text.contains("removed_by") && text.contains("si:si_three"));
    drop(conn);

    // What its representative still reports changes nothing, and it cannot go on speaking.
    for status in [
        ring_proto::RepresentativeStatus::Live,
        ring_proto::RepresentativeStatus::Ended,
    ] {
        engine::representative_status(&stage.app, &ringid, "si_three", status, None)
            .await
            .unwrap();
    }
    engine::representative_hangup(&stage.app, &ringid, "si_three")
        .await
        .unwrap();
    assert_eq!(stage.entries(&ringid, "left").await, 1);
    let message = json!({"kind": "commentary", "text": "Hello?", "delegation_id": null});
    let (status, _) = stage
        .post(&ringid, "messages", "dev_si_three", message)
        .await;
    assert!(status.is_client_error());
    let body = json!({});
    stage
        .refused(&ringid, "join", "dev_si_three", body, 403, "forbidden")
        .await;
    assert_eq!(stage.state(&ringid).await, "active");

    // Called again, it is back.
    stage.bring(&ringid, "dev_2", "si_three").await;
    stage.ok(&ringid, "leave", "dev_1", json!({})).await;
    assert_eq!(stage.state(&ringid).await, "active");
    // `two` did not place the call, but invited it this time. Alone, the call is over.
    let answer = stage
        .ok(&ringid, "remove", "dev_2", json!({"to": "si:si_three"}))
        .await;
    assert_eq!(answer["call"]["state"], "ended");
    assert_eq!(answer["call"]["end_reason"], "completed");
    stage.end().await;
}

#[tokio::test]
async fn removing_someone_who_is_being_rung_stops_the_ring() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    stage.with("five").await;
    let ringid = stage.group(&[]).await;
    let to = json!({"to": "c:five"});
    stage.ok(&ringid, "invite", "dev_1", to.clone()).await;
    let body = to.clone();
    stage
        .refused(&ringid, "remove", "dev_2", body, 403, "forbidden")
        .await;
    *stage.in_room.lock().unwrap() = Some(vec!["carbon:five:dev_five".into()]);
    stage.lk_calls.lock().unwrap().clear();
    let mut heard = Heard::new(&stage).await;
    let answer = stage.ok(&ringid, "remove", "dev_1", to.clone()).await;
    assert_eq!(answer["call"]["state"], "active");
    let invitations = answer["call"]["invitations"].as_array().unwrap();
    assert_eq!(invitations.last().unwrap()["state"], "cancelled");
    assert!(participant(&answer["call"], "five").is_null());
    let heard = heard.by(&stage, "five").await;
    assert_eq!(types(&heard), ["call.updated", "call.ringing_stopped"]);
    assert_eq!(heard[1]["data"]["reason"], "cancelled");
    let expiry =
        "SELECT count(*) FROM timers t JOIN invitations i ON t.name = 'expiry:' || i.invitation_id
                  WHERE i.ringid = $1 AND i.to_uuid = 'five'";
    assert_eq!(stage.count(expiry, &ringid).await, 0);
    // The device that waited for the answer goes too.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(stage.put_out("carbon:five:dev_five"));
    for (what, status, code) in [
        ("join", 403, "forbidden"),
        ("accept", 409, "invitation_not_ringing"),
    ] {
        let body = json!({});
        stage
            .refused(&ringid, what, "dev_five", body, status, code)
            .await;
    }

    // Called once more, they may miss that ring and still come in.
    stage.ok(&ringid, "invite", "dev_2", to.clone()).await;
    stage.ok(&ringid, "decline", "dev_five", json!({})).await;
    stage.ok(&ringid, "join", "dev_five", json!({})).await;

    // Before anyone answered there is nobody else: the call is over, without a voicemail.
    let ringid = stage.call().await.call.ringid;
    let answer = stage
        .ok(&ringid, "remove", "dev_1", json!({"to": "c:two"}))
        .await;
    assert_eq!(answer["call"]["state"], "ended");
    assert_eq!(answer["call"]["end_reason"], "cancelled");
    assert!(answer["call"]["voicemail_id"].is_null());

    // With somebody else still ringing, it goes on ringing.
    let ringid = stage.call().await.call.ringid;
    stage.ok(&ringid, "invite", "dev_1", to).await;
    let answer = stage
        .ok(&ringid, "remove", "dev_1", json!({"to": "c:two"}))
        .await;
    assert_eq!(answer["call"]["state"], "ringing");
    stage.ok(&ringid, "accept", "dev_five", json!({})).await;
    stage.end().await;
}

#[tokio::test]
async fn whoever_answers_while_they_are_removed_is_off_the_call_either_way() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    stage.with("five").await;
    let ringid = stage.group(&[]).await;
    for _ in 0..6 {
        let to = json!({"to": "c:five"});
        stage.ok(&ringid, "invite", "dev_1", to.clone()).await;
        let ((removed, _), (answered, _)) = tokio::join!(
            stage.post(&ringid, "remove", "dev_1", to),
            stage.post(&ringid, "accept", "dev_five", json!({}))
        );
        assert_eq!(removed, StatusCode::OK);
        assert!(answered == StatusCode::OK || answered == StatusCode::CONFLICT);
        let on_it = "SELECT (SELECT count(*) FROM participants WHERE ringid = $1 AND account_uuid = 'five' AND state = 'joined')
                     + (SELECT count(*) FROM invitations WHERE ringid = $1 AND to_uuid = 'five' AND state = 'ringing')";
        assert_eq!(stage.count(on_it, &ringid).await, 0);
        let body = json!({});
        stage
            .refused(&ringid, "join", "dev_five", body, 403, "forbidden")
            .await;
    }
    stage.end().await;
}

#[tokio::test]
async fn whoever_missed_or_left_a_call_comes_in_late() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    for uuid in ["five", "six", "si_three"] {
        stage.with(uuid).await;
    }
    stage.worker("media_1").await;
    let ringid = stage.call().await.call.ringid;
    let to = json!({"to": "c:five"});
    stage.ok(&ringid, "invite", "dev_1", to).await;
    // Somebody who is not invited sees nothing, and one who is on it is on it.
    let refused = async |device: &str, status: u16, code: &str| {
        let body = json!({});
        stage
            .refused(&ringid, "join", device, body, status, code)
            .await;
    };
    refused("dev_six", 403, "not_participant").await;
    refused("dev_1", 409, "conflict").await;

    // They decline, the call is still ringing for somebody, and they change their mind: answered.
    stage.ok(&ringid, "decline", "dev_five", json!({})).await;
    let answer = stage.ok(&ringid, "join", "dev_five", json!({})).await;
    assert_eq!(answer["call"]["state"], "active");
    assert_eq!(answer["media"]["identity"], "carbon:five:dev_five");
    assert_eq!(answer["media"]["preroll_to"], "ring:recorder");
    let claims = jwt_claims(answer["media"]["token"].as_str().unwrap());
    assert_eq!(claims["video"]["canPublish"], true);
    let five = participant(&answer["call"], "five");
    assert_eq!(five["invited_by"]["uuid"], "one");
    // Nobody's call log says that they declined.
    let ringing = &answer["call"]["invitations"];
    let theirs = ringing.as_array().unwrap().iter();
    let theirs: Vec<_> = theirs.filter(|i| i["to"]["uuid"] == "five").collect();
    assert_eq!(theirs.len(), 1);
    assert_eq!(theirs[0]["state"], "accepted");
    assert!(theirs[0]["answered_at"].is_string());
    assert_eq!(stage.entries(&ringid, "answered").await, 1);

    // The ring of `two` runs out, and they come in after that.
    let invitation = async |uuid: &str| -> String {
        let mut conn = stage.app.db.conn().await.unwrap();
        value!(
            conn,
            "SELECT invitation_id FROM invitations WHERE ringid = $1 AND to_uuid = $2 ORDER BY created_at DESC LIMIT 1",
            &ringid,
            uuid
        )
        .unwrap()
    };
    let missed = invitation("two").await;
    engine::expire_invitation(&stage.app, &ringid, &missed)
        .await
        .unwrap();
    let answer = stage.ok(&ringid, "join", "dev_3", json!({})).await;
    let two = participant(&answer["call"], "two");
    assert_eq!(
        (&two["state"], &two["device"]["device_id"]),
        (&json!("joined"), &json!("dev_3"))
    );
    assert_eq!(stage.entries(&ringid, "joined").await, 1);
    refused("dev_2", 409, "conflict").await;
    let commands = stage.commands("media_1").await;
    assert_eq!(commands.last().unwrap(), "roster.changed");
    // If their device never shows up in the room, they are off the call again.
    let grace = "SELECT count(*) FROM timers WHERE name = 'grace:' || $1 || ':two'";
    assert_eq!(stage.count(grace, &ringid).await, 1);

    // Whoever leaves may come back, also the one who placed the call.
    for device in ["dev_3", "dev_1"] {
        stage.ok(&ringid, "leave", device, json!({})).await;
        stage.ok(&ringid, "join", device, json!({})).await;
    }

    // While it rings for them, joining is answering: on all their devices.
    stage.ok(&ringid, "leave", "dev_3", json!({})).await;
    stage
        .ok(&ringid, "invite", "dev_five", json!({"to": "c:two"}))
        .await;
    let mut heard = Heard::new(&stage).await;
    let answer = stage.ok(&ringid, "join", "dev_2", json!({})).await;
    let invitations = answer["call"]["invitations"].as_array().unwrap();
    assert!(invitations.iter().all(|i| i["state"] != "ringing"));
    assert_eq!(
        participant(&answer["call"], "two")["invited_by"]["uuid"],
        "five"
    );
    let heard = heard.by(&stage, "two").await;
    let stopped = heard.iter().find(|e| e["type"] == "call.ringing_stopped");
    assert_eq!(stopped.unwrap()["data"]["reason"], "accepted_elsewhere");

    // Also in the moment between the end of the ring and it being marked as missed.
    stage.ok(&ringid, "leave", "dev_2", json!({})).await;
    stage
        .ok(&ringid, "invite", "dev_five", json!({"to": "c:two"}))
        .await;
    let mut conn = stage.app.db.conn().await.unwrap();
    exec!(
        conn,
        "UPDATE invitations SET expires_at = 1 WHERE state = 'ringing'"
    )
    .unwrap();
    drop(conn);
    let body = json!({});
    stage
        .refused(&ringid, "accept", "dev_2", body, 410, "invitation_expired")
        .await;
    stage.ok(&ringid, "join", "dev_2", json!({})).await;

    for device in ["dev_1", "dev_2"] {
        stage.ok(&ringid, "leave", device, json!({})).await;
    }
    assert_eq!(stage.state(&ringid).await, "ended");
    refused("dev_1", 409, "call_ended").await;

    // A voicemail is not a call to come into.
    let ringid = stage.call().await.call.ringid;
    stage.ok(&ringid, "decline", "dev_2", json!({})).await;
    assert_eq!(stage.state(&ringid).await, "voicemail");
    let body = json!({});
    stage
        .refused(&ringid, "join", "dev_2", body, 409, "conflict")
        .await;
    stage.end().await;
}

#[tokio::test]
async fn an_invitation_from_someone_blocked_lets_nobody_in() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    stage.with("five").await;
    let ringid = stage.group(&[]).await;
    let mut conn = stage.app.db.conn().await.unwrap();
    exec!(
        conn,
        "INSERT INTO blocks (blocker_uuid, blocked_uuid, created_at) VALUES ('five', 'two', 1)"
    )
    .unwrap();
    drop(conn);
    let to = json!({"to": "c:five"});
    let mut heard = Heard::new(&stage).await;
    stage.ok(&ringid, "invite", "dev_2", to.clone()).await;
    let body = json!({});
    stage
        .refused(&ringid, "join", "dev_five", body, 403, "not_participant")
        .await;
    // To the one who is blocked, taking it back looks like with anybody else.
    let answer = stage.ok(&ringid, "remove", "dev_2", to.clone()).await;
    let invitations = answer["call"]["invitations"].as_array().unwrap();
    assert_eq!(invitations.last().unwrap()["state"], "cancelled");
    assert!(heard.by(&stage, "five").await.is_empty());

    // They come in through somebody else's ring, and the silent one has nobody to ring any more.
    stage.ok(&ringid, "invite", "dev_1", to.clone()).await;
    stage.ok(&ringid, "decline", "dev_five", json!({})).await;
    stage.ok(&ringid, "invite", "dev_2", to).await;
    let answer = stage.ok(&ringid, "join", "dev_five", json!({})).await;
    assert_eq!(
        participant(&answer["call"], "five")["invited_by"]["uuid"],
        "one"
    );
    let ringing = "SELECT count(*) FROM invitations WHERE ringid = $1 AND state = 'ringing'";
    assert_eq!(stage.count(ringing, &ringid).await, 0);
    stage.end().await;
}

/// An app's "a call is going on" depends on this: whoever was rung hears about the call until it ends,
/// whatever became of their ring.
#[tokio::test]
async fn who_was_rung_and_is_not_on_the_call_hears_how_it_goes_on() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    for uuid in ["five", "six", "seven"] {
        stage.with(uuid).await;
    }
    let ringid = stage.group(&[]).await;
    for uuid in ["five", "six"] {
        stage
            .ok(&ringid, "invite", "dev_1", json!({"to": id(uuid)}))
            .await;
    }
    stage.ok(&ringid, "decline", "dev_five", json!({})).await;
    let mut conn = stage.app.db.conn().await.unwrap();
    let missed: String = value!(
        conn,
        "SELECT invitation_id FROM invitations WHERE to_uuid = 'six'"
    )
    .unwrap();
    drop(conn);
    engine::expire_invitation(&stage.app, &ringid, &missed)
        .await
        .unwrap();

    for uuid in ["five", "six"] {
        let mut heard = Heard::new(&stage).await;
        stage.bring(&ringid, "dev_1", "seven").await;
        let coming = heard.by(&stage, uuid).await;
        assert!(!coming.is_empty());
        assert!(coming.iter().all(|e| e["type"] == "call.updated"));
        let call = &coming.last().unwrap()["data"]["call"];
        assert_eq!(call["state"], "active");
        assert_eq!(participant(call, "seven")["state"], "joined");
        // So does somebody who left, and somebody who was taken off.
        stage
            .ok(&ringid, "remove", "dev_1", json!({"to": "c:seven"}))
            .await;
        let going = heard.by(&stage, uuid).await;
        assert_eq!(types(&going), ["call.updated"]);
        let call = &going[0]["data"]["call"];
        assert_eq!(participant(call, "seven")["removed"], true);
    }
    let listed = {
        let request = Request::get("/v1/calls?state=ringing,active")
            .header("authorization", format!("Bearer {}", token("dev_six")))
            .body(axum::body::Body::empty())
            .unwrap();
        let response = router::build(stage.app.clone())
            .oneshot(request)
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()
    };
    assert_eq!(listed["items"][0]["ringid"], ringid);

    for uuid in ["five", "six", "seven"] {
        let mut conn = stage.app.db.conn().await.unwrap();
        let on: Option<i32> = maybe!(
            conn,
            "SELECT 1 FROM participants WHERE ringid = $1 AND account_uuid = $2 AND state = 'joined'",
            &ringid,
            uuid
        )
        .unwrap();
        assert!(on.is_none());
    }
    let mut heard = [
        ("five", Heard::new(&stage).await),
        ("six", Heard::new(&stage).await),
        ("seven", Heard::new(&stage).await),
    ];
    stage.ok(&ringid, "leave", "dev_2", json!({})).await;
    for (uuid, heard) in &mut heard {
        let heard = heard.by(&stage, uuid).await;
        let ended = heard.iter().find(|e| e["type"] == "call.ended");
        assert_eq!(ended.unwrap()["data"]["call"]["ringid"], ringid);
    }
    stage.end().await;
}

#[tokio::test]
async fn a_carbon_may_share_a_screen_without_its_sound() {
    let Some(stage) = Stage::new().await else {
        return;
    };
    let made = stage.call().await;
    let ringid = made.call.ringid;
    let may = |token: &str| jwt_claims(token)["video"]["canPublishSources"].clone();
    let all = json!(["microphone", "camera", "screen_share"]);
    assert_eq!(may(&made.media.unwrap().token), all);
    // Waiting while it rings, a device may publish nothing. The answer lets it do the same as any other.
    let waiting = stage.ok(&ringid, "standby", "dev_2", json!({})).await;
    let waiting = jwt_claims(waiting["media"]["token"].as_str().unwrap());
    assert_eq!(waiting["video"]["canPublish"], false);
    *stage.in_room.lock().unwrap() = Some(vec!["carbon:two:dev_2".into()]);
    stage.lk_calls.lock().unwrap().clear();
    let answer = stage.ok(&ringid, "accept", "dev_2", json!({})).await;
    assert_eq!(may(answer["media"]["token"].as_str().unwrap()), all);
    // Field 9 of LiveKit's permission: microphone (2), camera (1) and screen (3), no sound of it (4).
    let sources = [0x4a, 3, 2, 1, 3];
    let unlocked = stage.lk_calls.lock().unwrap().iter().any(|(path, body)| {
        path.ends_with("/UpdateParticipant") && body.windows(5).any(|w| w == sources)
    });
    assert!(unlocked);
    // Showing a screen does not make it a video call, which would ring as one.
    let call = stage.ok(&ringid, "media", "dev_2", json!({})).await;
    assert_eq!(call["call"]["video"], false);
    stage.end().await;
}
