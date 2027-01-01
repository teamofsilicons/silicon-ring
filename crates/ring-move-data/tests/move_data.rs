//! Runs the real command on made-up databases. What needs Postgres is skipped without
//! `RING_TEST_DATABASE_URL` (a user that may create databases); each test makes its own database
//! there and removes it again. What needs S3 is skipped without `RING_TEST_S3_ENDPOINT`.

use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicU32, Ordering},
};

use rusqlite::Connection as Sqlite;
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, Connection, Executor, PgConnection, Row};

const VERSION_5: &str = include_str!("version_5.sql");
const VERSION_6: &str = include_str!("../src/version_6.sql");
const PEOPLE: &str = include_str!("people.sql");
/// Everything `ring-server migrate` runs, so that a later migration is tested too.
const MIGRATIONS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../ring-server/migrations");
/// Nothing the command prints may hold this.
const PRIVATE: &str = "a private sentence";

struct Old {
    dir: tempfile::TempDir,
    db: Option<Sqlite>,
}

impl Old {
    /// A database at version 5 or 6 with everybody in `people.sql`.
    fn new(version: u8) -> Old {
        let old = Old::empty(version);
        old.run(PEOPLE);
        old
    }

    fn empty(version: u8) -> Old {
        let dir = tempfile::tempdir().unwrap();
        let db = Sqlite::open(dir.path().join("ring.sqlite3")).unwrap();
        db.pragma_update(None, "journal_mode", "WAL").unwrap();
        db.execute_batch(VERSION_5).unwrap();
        if version == 6 {
            db.execute_batch(VERSION_6).unwrap();
        }
        Old { dir, db: Some(db) }
    }

    fn run(&self, sql: &str) -> &Old {
        self.db.as_ref().unwrap().execute_batch(sql).unwrap();
        self
    }

    fn close(&mut self) -> &mut Old {
        self.db = None;
        self
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("ring.sqlite3")
    }
}

struct New {
    url: String,
    name: String,
    conn: PgConnection,
}

impl New {
    /// A new Postgres database with Ring's tables, or None without `RING_TEST_DATABASE_URL`.
    async fn open() -> Option<New> {
        let Ok(server) = std::env::var("RING_TEST_DATABASE_URL") else {
            eprintln!("skipped: RING_TEST_DATABASE_URL is not set, and this test needs Postgres");
            return None;
        };
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "ring_move_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let mut admin = PgConnection::connect(&server).await.unwrap();
        // A database whose own sorting rules are not SQLite's.
        admin
            .execute(AssertSqlSafe(format!(
                "CREATE DATABASE {name} TEMPLATE template0 ENCODING 'UTF8' LOCALE_PROVIDER icu ICU_LOCALE 'en-US' LOCALE 'C.UTF-8'"
            )))
            .await
            .unwrap();
        let (server, query) = match server.split_once('?') {
            Some((server, query)) => (server.to_owned(), format!("?{query}")),
            None => (server, String::new()),
        };
        let url = format!("{}/{name}{query}", server.rsplit_once('/').unwrap().0);
        let mut conn = PgConnection::connect(&url).await.unwrap();
        let mut migrations: Vec<PathBuf> = fs::read_dir(MIGRATIONS)
            .unwrap()
            .map(|file| file.unwrap().path())
            .collect();
        migrations.sort();
        assert!(migrations.len() >= 2);
        for file in migrations {
            let sql = fs::read_to_string(file).unwrap();
            sqlx::raw_sql(AssertSqlSafe(sql))
                .execute(&mut conn)
                .await
                .unwrap();
        }
        Some(New { url, name, conn })
    }

    async fn run(&mut self, sql: &str) {
        sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
            .execute(&mut self.conn)
            .await
            .unwrap();
    }

    async fn count(&mut self, what: &str) -> i64 {
        sqlx::query_scalar(AssertSqlSafe(format!("SELECT COUNT(*) FROM {what}")))
            .fetch_one(&mut self.conn)
            .await
            .unwrap()
    }

    async fn text(&mut self, sql: &str) -> Option<String> {
        sqlx::query_scalar(AssertSqlSafe(sql.to_owned()))
            .fetch_one(&mut self.conn)
            .await
            .unwrap()
    }

    /// Every moved table's contents, so that a test can say "nothing changed".
    async fn everything(&mut self) -> BTreeMap<&'static str, String> {
        let mut all = BTreeMap::new();
        for table in tables() {
            let sql = format!(
                "SELECT COALESCE(md5(string_agg(t::text, '|' ORDER BY t::text COLLATE \"C\")), '') FROM {table} t"
            );
            all.insert(table, self.text(&sql).await.unwrap());
        }
        all
    }

    async fn close(self) {
        self.conn.close().await.unwrap();
        let server = std::env::var("RING_TEST_DATABASE_URL").unwrap();
        let mut admin = PgConnection::connect(&server).await.unwrap();
        admin
            .execute(AssertSqlSafe(format!(
                "DROP DATABASE {} WITH (FORCE)",
                self.name
            )))
            .await
            .unwrap();
    }
}

/// The old database's tables. Postgres has more: what ring-server's copies share.
fn tables() -> Vec<&'static str> {
    let names = VERSION_5.lines().filter_map(|line| {
        line.strip_prefix("CREATE TABLE ")?
            .split_once(' ')
            .map(|(name, _)| name)
    });
    names.collect()
}

fn command(from: &Path, url: &str, flags: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ring-move-data"));
    command
        .arg("--from")
        .arg(from)
        .args(flags)
        .env("DATABASE_URL", url);
    command
}

fn said(output: &Output) -> String {
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!said.contains(PRIVATE), "a row's contents were printed");
    if let Ok(server) = std::env::var("RING_TEST_DATABASE_URL") {
        assert!(!said.contains(&server), "the database address was printed");
    }
    said
}

/// Runs the command and expects it to succeed.
fn moves(from: &Path, url: &str, flags: &[&str]) -> String {
    let output = command(from, url, flags).output().unwrap();
    let said = said(&output);
    assert!(output.status.success(), "{said}");
    said
}

/// Runs the command and expects it to stop with exit code 1.
fn refuses(from: &Path, url: &str, flags: &[&str]) -> String {
    let output = command(from, url, flags).output().unwrap();
    let said = said(&output);
    assert_eq!(output.status.code(), Some(1), "{said}");
    said
}

/// A text that Postgres cannot make smaller to fit it into an index.
fn incompressible(length: usize) -> String {
    let mut text = String::new();
    let mut block = Sha256::digest(b"start");
    while text.len() < length {
        text.extend(block.iter().map(|b| char::from(b'!' + b % 94)));
        block = Sha256::digest(block);
    }
    text.truncate(length);
    text
}

/// The name and SHA-256 of every file in a folder.
fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().into_string().unwrap(),
                Sha256::digest(fs::read(entry.path()).unwrap()).to_vec(),
            )
        })
        .collect()
}

#[cfg(unix)]
fn writable(dir: &Path, writable: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if writable { 0o700 } else { 0o500 };
    fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
}

#[tokio::test]
async fn everything_is_copied_and_a_second_run_changes_nothing() {
    let Some(mut new) = New::open().await else {
        return;
    };
    let mut old = Old::new(5);
    // Long texts, and bytes of every value.
    let long = "Grüße 🌍 ".repeat(300_000);
    old.db
        .as_ref()
        .unwrap()
        .execute(
            "INSERT INTO transcript_entries (ringid, seq, at, kind, text) VALUES ('ring_a', 11, 1, 'speech', ?1)",
            [&long],
        )
        .unwrap();
    let bytes: Vec<u8> = (0..=255).cycle().take(3_000_000).collect();
    // The longest push token ring-server takes.
    let token = incompressible(4096);
    old.db
        .as_ref()
        .unwrap()
        .execute(
            "INSERT INTO push_tokens VALUES ('dev_2', 'web', ?1, NULL, 1)",
            [&token],
        )
        .unwrap();
    old.db
        .as_ref()
        .unwrap()
        .execute(
            "INSERT INTO idempotency VALUES ('long', 'h', 200, ?1, 3)",
            [&bytes],
        )
        .unwrap();
    // Leave the newest rows in the write-ahead log, as a server that was killed does.
    let copy = tempfile::tempdir().unwrap();
    for end in ["", "-wal"] {
        let name = format!("ring.sqlite3{end}");
        fs::copy(old.dir.path().join(&name), copy.path().join(&name)).unwrap();
    }
    let without_log = tempfile::tempdir().unwrap();
    fs::copy(old.path(), without_log.path().join("ring.sqlite3")).unwrap();
    old.close();
    let before = files(copy.path());
    let from = copy.path().join("ring.sqlite3");
    #[cfg(unix)]
    writable(copy.path(), false);

    let first = moves(&from, &new.url, &[]);
    assert!(first.contains("version 5"), "{first}");
    assert!(first.contains("accounts: 12 of 12 rows copied"), "{first}");
    assert!(
        first.contains("transcript_entries: 6 of 6 rows copied"),
        "{first}"
    );
    let everything = new.everything().await;
    assert_eq!(everything.len(), 26);
    assert!(
        everything.values().all(|sum| !sum.is_empty()),
        "every table has rows: {everything:?}"
    );

    assert_eq!(
        new.text("SELECT pfp_url FROM accounts WHERE id = 'maya'")
            .await
            .unwrap(),
        "https://accounts.teamofsilicons.com/v1/photos/maya.png?v=2",
        "a saved link moves as it is"
    );
    assert_eq!(
        new.text("SELECT pfp_url FROM accounts WHERE id = 'theo'")
            .await
            .unwrap(),
        "https://photos.example.com/theo.png"
    );
    assert_eq!(
        new.text("SELECT id || display_name || updated_at FROM accounts WHERE uuid LIKE '%5'")
            .await
            .unwrap(),
        "123456.51764000000006"
    );
    assert_eq!(
        new.count("sessions WHERE accounts_backend IS NULL AND NOT other_accounts")
            .await,
        3
    );
    assert_eq!(
        new.count("sessions WHERE refresh_sealed = '\\x0001FF00AB'::bytea")
            .await,
        1
    );
    assert_eq!(new.count("calls WHERE video").await, 1);
    assert_eq!(
        new.text("SELECT text FROM transcript_entries WHERE seq = 11")
            .await
            .unwrap(),
        long
    );
    let stored: Vec<u8> = sqlx::query_scalar("SELECT body FROM idempotency WHERE scope = 'long'")
        .fetch_one(&mut new.conn)
        .await
        .unwrap();
    assert!(stored == bytes);

    assert!(
        new.text("SELECT token FROM push_tokens WHERE device_id = 'dev_2'")
            .await
            .unwrap()
            == token
    );

    // A second run, and a check, find everything there and change nothing.
    let second = moves(&from, &new.url, &[]);
    assert!(second.contains("0 of them new"), "{second}");
    let check = moves(&from, &new.url, &["--check-only"]);
    assert!(check.contains("Both databases hold the same"), "{check}");
    assert_eq!(new.everything().await, everything);

    #[cfg(unix)]
    writable(copy.path(), true);
    assert_eq!(files(copy.path()), before, "the old files changed");
    assert!(!before.contains_key("ring.sqlite3-shm"));
    // The log really held rows: without it the old database looks different.
    let alone = command(
        &without_log.path().join("ring.sqlite3"),
        &new.url,
        &["--check-only"],
    )
    .output()
    .unwrap();
    assert_eq!(alone.status.code(), Some(1), "{}", said(&alone));

    // New rows get ids after the highest one the old database ever gave out, 3 and 2.
    new.run("INSERT INTO ting_outbox (key, recipient_uuid, type, body, priority, status, next_attempt_at, created_at, updated_at) VALUES ('new', 'a', 't', '', 1, 'pending', 1, 1, 1);
             INSERT INTO delegation_replies (delegation_id, message_id, kind, text, at) VALUES ('del_1', 'm', 'reply', '', 1)").await;
    assert_eq!(
        new.count("ting_outbox WHERE id = 4 AND key = 'new'").await,
        1
    );
    assert_eq!(
        new.count("delegation_replies WHERE id = 3 AND message_id = 'm'")
            .await,
        1
    );
    new.close().await;
}

#[tokio::test]
async fn a_clean_backup_of_version_6_is_copied() {
    let Some(mut new) = New::open().await else {
        return;
    };
    let mut old = Old::new(6);
    old.run(
        "UPDATE sessions SET accounts_backend = 'https://accounts.example.com', other_accounts = 1 WHERE device_id = 'dev_3';
         UPDATE accounts SET pfp_url = 'https://accounts.teamofsilicons.com/v1/photos/late.png' WHERE id = 'theo';",
    );
    let backup = old.dir.path().join("backup.sqlite3");
    old.db
        .as_ref()
        .unwrap()
        .execute("VACUUM INTO ?1", [backup.to_str().unwrap()])
        .unwrap();
    old.close();
    moves(&backup, &new.url, &[]);
    assert_eq!(new.count("sessions WHERE other_accounts").await, 1);
    assert_eq!(
        new.text("SELECT pfp_url FROM accounts WHERE id = 'theo'")
            .await
            .unwrap(),
        "https://accounts.teamofsilicons.com/v1/photos/late.png"
    );
    new.close().await;
}

#[tokio::test]
async fn a_row_that_is_already_there_with_other_contents_stops_everything() {
    let Some(mut new) = New::open().await else {
        return;
    };
    let old = Old::new(5);
    new.run("INSERT INTO settings (account_uuid, voice, updated_at) VALUES ('0190a0b0-0000-7000-8000-000000000001', 'another', 9)").await;
    let before = new.everything().await;
    let said = refuses(&old.path(), &new.url, &[]);
    assert!(
        said.contains("settings, account_uuid \"0190a0b0-0000-7000-8000-000000000001\": Postgres has this row with other contents"),
        "{said}"
    );
    assert_eq!(new.everything().await, before, "something was written");

    // The same after a complete run, when a row changed on either side.
    new.run("DELETE FROM settings").await;
    moves(&old.path(), &new.url, &[]);
    new.run("UPDATE calls SET end_reason = 'changed' WHERE ringid = 'ring_b'")
        .await;
    let changed = new.everything().await;
    let said = refuses(&old.path(), &new.url, &[]);
    assert!(said.contains("calls, ringid \"ring_b\""), "{said}");
    assert_eq!(
        new.everything().await,
        changed,
        "the changed row was overwritten"
    );
    new.close().await;
}

#[tokio::test]
async fn rows_that_are_missing_are_added() {
    let Some(mut new) = New::open().await else {
        return;
    };
    let old = Old::new(5);
    moves(&old.path(), &new.url, &[]);
    let everything = new.everything().await;
    new.run("DELETE FROM transcript_entries WHERE seq > 2; DELETE FROM blocks; DELETE FROM accounts WHERE id = 'apple'").await;
    let said = refuses(&old.path(), &new.url, &["--check-only"]);
    assert!(
        said.contains("accounts, uuid \"apple\": this row is not in Postgres"),
        "{said}"
    );
    let said = moves(&old.path(), &new.url, &[]);
    assert!(said.contains("accounts: 1 of 12 rows copied"), "{said}");
    assert_eq!(new.everything().await, everything);
    new.close().await;
}

#[tokio::test]
async fn a_killed_run_leaves_nothing_and_can_start_again() {
    let Some(mut new) = New::open().await else {
        return;
    };
    let old = Old::new(5);
    old.run(
        "WITH RECURSIVE n(i) AS (SELECT 100 UNION ALL SELECT i + 1 FROM n WHERE i < 300000)
         INSERT INTO transcript_entries (ringid, seq, at, offset_ms, kind, actor_uuid, text)
         SELECT 'ring_a', i, 1764000000000 + i, i, 'speech', '0190a0b0-0000-7000-8000-000000000001',
                'Something somebody said, number ' || i || ' 🙂' FROM n",
    );
    let mut running = command(&old.path(), &new.url, &[])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // It is in the middle of the big table once the one before it is reported.
    for line in BufReader::new(running.stdout.take().unwrap()).lines() {
        if line.unwrap().contains("silicon_reservations:") {
            break;
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(
        running.try_wait().unwrap().is_none(),
        "it was already finished"
    );
    running.kill().unwrap();
    running.wait().unwrap();
    assert_eq!(new.count("accounts").await, 0);

    let said = moves(&old.path(), &new.url, &[]);
    println!("{said}");
    assert!(
        said.contains("transcript_entries: 299906 of 299906 rows copied"),
        "{said}"
    );
    assert_eq!(new.count("transcript_entries").await, 299_906);
    new.close().await;
}

#[tokio::test]
async fn the_check_finds_a_difference_in_every_column() {
    let Some(mut new) = New::open().await else {
        return;
    };
    let old = Old::new(5);
    moves(&old.path(), &new.url, &[]);
    // Without the columns of migrations after the move, which the old database has nothing for.
    let columns = sqlx::query(
        "SELECT table_name::text, column_name::text, data_type::text FROM information_schema.columns
          WHERE table_schema = 'public' AND table_name = ANY($1)
            AND (table_name, column_name) NOT IN (('participants', 'removed'))
          ORDER BY table_name, ordinal_position",
    )
    .bind(tables())
    .fetch_all(&mut new.conn)
    .await
    .unwrap();
    assert_eq!(columns.len(), 210);
    // Lets a test break a reference between tables, which Postgres otherwise prevents.
    new.run("SET session_replication_role = replica").await;
    for row in columns {
        let (table, column): (String, String) = (row.get(0), row.get(1));
        let changed = match row.get::<String, _>(2).as_str() {
            "text" => format!("COALESCE(\"{column}\", '') || '~'"),
            "bigint" => format!("COALESCE(\"{column}\" + 1000, 77)"),
            "boolean" => format!("NOT \"{column}\""),
            "bytea" => format!("COALESCE(\"{column}\", '') || '\\x00'::bytea"),
            other => panic!("{other}"),
        };
        new.run(&format!(
            "DROP TABLE IF EXISTS kept; CREATE TEMP TABLE kept AS TABLE {table};
             UPDATE {table} SET \"{column}\" = {changed} WHERE ctid = (SELECT max(ctid) FROM {table})"
        ))
        .await;
        let said = refuses(&old.path(), &new.url, &["--check-only"]);
        assert!(
            said.contains(&format!("ring-move-data: {table}, ")),
            "{table}.{column}: {said}"
        );
        new.run(&format!(
            "DELETE FROM {table}; INSERT INTO {table} TABLE kept"
        ))
        .await;
    }
    moves(&old.path(), &new.url, &["--check-only"]);

    // A row too many, and an id that would be given out twice.
    new.run("INSERT INTO blocks VALUES ('a', 'bb', 1)").await;
    let said = refuses(&old.path(), &new.url, &["--check-only"]);
    assert!(said.contains("blocks, blocker_uuid \"a\", blocked_uuid \"bb\": Postgres has this row and the old database does not"), "{said}");
    new.run("DELETE FROM blocks WHERE blocked_uuid = 'bb'; SELECT setval('ting_outbox_id_seq', 1)")
        .await;
    let said = refuses(&old.path(), &new.url, &["--check-only"]);
    assert!(
        said.contains("ting_outbox: Postgres would give a new row an id"),
        "{said}"
    );
    new.close().await;
}

/// Rows that cannot be kept exactly stop the command before it connects to Postgres.
#[test]
fn rows_that_cannot_be_kept_exactly_are_named() {
    let nowhere = "postgres://nobody:hidden-password@127.0.0.1:1/none";
    for (sql, problem) in [
        (
            "UPDATE transcript_entries SET text = 'a private sentence' || char(0) || 'x' WHERE seq = 2",
            "transcript_entries, ringid \"ring_a\", seq 2: text holds a NUL character",
        ),
        (
            "UPDATE accounts SET uuid = 'x' || char(0) WHERE uuid = 'ab'",
            "accounts, uuid \"x\\0\": uuid holds a NUL character",
        ),
        (
            "UPDATE accounts SET display_name = CAST(x'61FF62' AS TEXT) WHERE uuid = 'ab'",
            "accounts, uuid \"ab\": display_name is not valid UTF-8",
        ),
        (
            "UPDATE calls SET video = 2 WHERE ringid = 'ring_b'",
            "calls, ringid \"ring_b\": video must be 0 or 1 and is not",
        ),
        (
            "UPDATE calls SET video = 'yes' WHERE ringid = 'ring_b'",
            "calls, ringid \"ring_b\": video must be 0 or 1 and is a text",
        ),
        (
            "UPDATE calls SET created_at = 'yesterday' WHERE ringid = 'ring_b'",
            "calls, ringid \"ring_b\": created_at must be a whole number and is a text",
        ),
        (
            "UPDATE calls SET created_at = 1.5 WHERE ringid = 'ring_b'",
            "calls, ringid \"ring_b\": created_at must be a whole number and is a number with a fraction",
        ),
        (
            "UPDATE messages SET text = x'6162' WHERE message_id = 'msg_1'",
            "messages, message_id \"msg_1\": text must be a text and is bytes",
        ),
        (
            "UPDATE idempotency SET body = '{}' WHERE scope LIKE '%k-1'",
            "idempotency, scope \"a|POST /calls|k-1\": body must be bytes and is a text",
        ),
        (
            "INSERT INTO webhook_events VALUES (NULL, 'accounts', 1)",
            "webhook_events, event_id (empty): event_id is empty (NULL)",
        ),
        (
            "PRAGMA foreign_keys = OFF; INSERT INTO delegation_replies (delegation_id, message_id, kind, text, at) VALUES ('none', 'm', 'reply', '', 1)",
            "delegation_replies, id 3: refers to a row that delegations does not have",
        ),
        (
            "CREATE TABLE notes (id INTEGER)",
            "a table this command does not copy: notes",
        ),
        (
            "ALTER TABLE blocks ADD COLUMN why TEXT",
            "table blocks does not have the expected columns: why",
        ),
        ("DROP TABLE blocks", "has no table blocks"),
        ("PRAGMA user_version = 4", "at version 4"),
        ("PRAGMA user_version = 7", "at version 7"),
        (
            "UPDATE calls SET state = 'active' WHERE ringid = 'ring_b'",
            "1 calls are not over",
        ),
    ] {
        let old = Old::new(5);
        old.run(sql);
        let said = refuses(&old.path(), nowhere, &[]);
        assert!(said.contains(problem), "{sql}\n{said}");
        assert!(!said.contains("cannot connect"), "{said}");
    }
}

#[test]
fn a_database_that_does_not_answer_is_not_named() {
    let old = Old::new(5);
    for url in [
        "postgres://somebody:hidden-password@127.0.0.1:1/hidden-name",
        "hidden-password",
    ] {
        let said = refuses(&old.path(), url, &[]);
        assert!(
            !said.contains("hidden") && !said.contains("127.0.0.1"),
            "{said}"
        );
    }
    let nothing = old.dir.path().join("nothing");
    assert!(refuses(&nothing, "postgres://x", &[]).contains("cannot open"));
    fs::write(
        &nothing,
        "this is not a database, only some text that is long enough",
    )
    .unwrap();
    refuses(&nothing, "postgres://x", &[]);
}

#[tokio::test]
async fn running_calls_move_only_when_told() {
    let Some(mut new) = New::open().await else {
        return;
    };
    let old = Old::new(5);
    old.run("UPDATE calls SET state = 'active', recording_status = 'recording', ended_at = NULL WHERE ringid = 'ring_a'");
    let said = refuses(&old.path(), &new.url, &[]);
    assert!(said.contains("a running call cannot move"), "{said}");
    assert_eq!(new.count("accounts").await, 0);
    let said = moves(&old.path(), &new.url, &["--with-running-calls"]);
    assert!(
        said.contains("1 calls are not over. They are copied as they are"),
        "{said}"
    );
    assert_eq!(new.count("calls WHERE state = 'active'").await, 1);
    new.close().await;
}

#[tokio::test]
async fn a_row_postgres_refuses_is_named() {
    let Some(mut new) = New::open().await else {
        return;
    };
    let old = Old::new(5);
    // Longer than an entry of a primary key's index may be.
    let scope = incompressible(4000);
    old.db
        .as_ref()
        .unwrap()
        .execute(
            "INSERT INTO idempotency VALUES (?1, 'h', 200, NULL, 1)",
            [&scope],
        )
        .unwrap();
    let said = refuses(&old.path(), &new.url, &[]);
    assert!(
        said.contains("idempotency, scope ")
            && said.contains("Postgres refuses this row: a value is too long"),
        "{said}"
    );
    assert_eq!(new.count("accounts").await, 0);

    // And a database without Ring's tables.
    new.run("ALTER TABLE push_tokens RENAME TO other").await;
    let said = refuses(&old.path(), &new.url, &[]);
    assert!(said.contains("no table push_tokens"), "{said}");
    new.close().await;
}

#[test]
fn kept_files_go_to_s3_and_stay_where_they_are() {
    let Ok(endpoint) = std::env::var("RING_TEST_S3_ENDPOINT") else {
        eprintln!("skipped: RING_TEST_S3_ENDPOINT is not set, and this test needs an S3 server");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, bytes: Vec<u8>| {
        let path = dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    };
    write(
        "recordings/ring_a.wav",
        (0..=255).cycle().take(9_000_000).collect(),
    );
    write("recordings/ring_a.earlier.wav", b"RIFF".to_vec());
    write("voicemails/vm_1.wav", Vec::new());
    write("greetings/abc.wav", b"made again".to_vec());
    let before = files(&dir.path().join("recordings"));
    let prefix = format!("test-{}/", std::process::id());
    let run = |flags: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_ring-move-data"))
            .arg("--media-dir")
            .arg(dir.path())
            .args(flags)
            .envs([
                ("AWS_ENDPOINT_URL_S3", endpoint.as_str()),
                ("AWS_ACCESS_KEY_ID", "test"),
                ("AWS_SECRET_ACCESS_KEY", "test"),
                ("AWS_REGION", "us-east-1"),
                ("RING_S3_BUCKET", "ring-test"),
                ("RING_S3_PREFIX", prefix.as_str()),
            ])
            .env_remove("DATABASE_URL")
            .output()
            .unwrap();
        (output.status.code(), said(&output))
    };
    let (code, said) = run(&["--check-only"]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("this file is not in S3"), "{said}");
    let (code, said) = run(&[]);
    assert_eq!(code, Some(0), "{said}");
    assert!(
        said.contains("3 files, 9000004 bytes, 3 of them new"),
        "{said}"
    );
    assert!(!said.contains("abc.wav"), "{said}");
    let (code, said) = run(&[]);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains("0 of them new"), "{said}");
    assert_eq!(run(&["--check-only"]).0, Some(0));
    assert_eq!(files(&dir.path().join("recordings")), before);

    // The same name with other contents is never replaced.
    write("recordings/ring_a.earlier.wav", b"RIFX".to_vec());
    let (code, said) = run(&[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(
        said.contains("ring_a.earlier.wav: S3 has this file with other contents"),
        "{said}"
    );
}
