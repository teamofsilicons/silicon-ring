//! Ring's records in Postgres, shared by every copy of this server.
//!
//! What all code here follows, because several copies and many requests change the same rows:
//! - **One connection per request.** A copy has few of them. Take one with `Db::conn` or `Db::begin`,
//!   pass it down as `&mut Conn`, and drop it before anything that takes its own (`accounts::resolve`,
//!   `fx.commit`) or that waits for the network.
//! - **Look again under the lock.** What was read before a lock may have changed. A change to a call
//!   starts its transaction with `calls::lock`, which returns the call as it is now; other
//!   read-then-write work needs `FOR UPDATE`, `ON CONFLICT` or `lock_account`.
//! - **Tell the others in the same transaction.** Events, timers, media commands and tings are written
//!   with the change they belong to, so they happen exactly when it commits. Only pushes go out
//!   after the commit.

use std::time::Duration;

use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};

pub type Conn = PgConnection;
pub type Tx = Transaction<'static, Postgres>;
pub type Result<T> = std::result::Result<T, sqlx::Error>;

static MIGRATIONS: Migrator = sqlx::migrate!();

/// How long a request waits for a free connection before it gives up.
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);
/// Postgres ends what takes longer than these. A copy that froze or lost its network in the middle of
/// a change must not keep a call locked for the others.
const LIMITS: [(&str, &str); 3] = [
    ("statement_timeout", "30s"),
    ("lock_timeout", "10s"),
    ("idle_in_transaction_session_timeout", "30s"),
];

/// Lets the macros below take a connection and a transaction alike.
pub fn on(conn: &mut Conn) -> &mut Conn {
    conn
}

/// `exec!(conn, "UPDATE … WHERE id = $1", id).await`-style statements, awaited inside. Returns how
/// many rows changed.
macro_rules! exec {
    ($conn:expr, $sql:expr $(, $value:expr)* $(,)?) => {
        sqlx::query($sql)$(.bind($value))*
            .execute($crate::db::on(&mut *$conn))
            .await
            .map(|done| done.rows_affected())
    };
}

/// The one row of a query, if there is one, as a tuple or a `FromRow` type.
macro_rules! row {
    ($conn:expr, $sql:expr $(, $value:expr)* $(,)?) => {
        sqlx::query_as($sql)$(.bind($value))*.fetch_optional($crate::db::on(&mut *$conn)).await
    };
}

/// Every row of a query.
macro_rules! rows {
    ($conn:expr, $sql:expr $(, $value:expr)* $(,)?) => {
        sqlx::query_as($sql)$(.bind($value))*.fetch_all($crate::db::on(&mut *$conn)).await
    };
}

/// The one value of a query that always has a row.
macro_rules! value {
    ($conn:expr, $sql:expr $(, $value:expr)* $(,)?) => {
        sqlx::query_scalar($sql)$(.bind($value))*.fetch_one($crate::db::on(&mut *$conn)).await
    };
}

/// The one value of a query, if it has a row.
macro_rules! maybe {
    ($conn:expr, $sql:expr $(, $value:expr)* $(,)?) => {
        sqlx::query_scalar($sql)$(.bind($value))*.fetch_optional($crate::db::on(&mut *$conn)).await
    };
}

/// One value of every row.
macro_rules! values {
    ($conn:expr, $sql:expr $(, $value:expr)* $(,)?) => {
        sqlx::query_scalar($sql)$(.bind($value))*.fetch_all($crate::db::on(&mut *$conn)).await
    };
}

pub(crate) use {exec, maybe, row, rows, value, values};

#[derive(Clone)]
pub struct Db {
    pool: PgPool,
    options: PgConnectOptions,
}

impl Db {
    /// Uses at most `connections`, one of which is for listening (`events::listen`). Connects when
    /// first asked, so the server starts, and says it is not ready, while Postgres is away.
    pub fn new(url: &str, connections: u32) -> Result<Db> {
        let options = url
            .parse::<PgConnectOptions>()?
            .application_name("ring-server")
            .options(LIMITS);
        let pool = PgPoolOptions::new()
            .max_connections(connections.saturating_sub(1).max(1))
            .acquire_timeout(ACQUIRE_TIMEOUT)
            .idle_timeout(Duration::from_secs(5 * 60))
            .connect_lazy_with(options.clone());
        Ok(Db { pool, options })
    }

    /// A connection for reading, or for one statement on its own.
    pub async fn conn(&self) -> Result<sqlx::pool::PoolConnection<Postgres>> {
        self.pool.acquire().await
    }

    /// A transaction. It is undone unless `commit` is called.
    pub async fn begin(&self) -> Result<Tx> {
        self.pool.begin().await
    }

    /// A pool of one, for the listening connection.
    pub async fn listening(&self) -> Result<PgPool> {
        PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(ACQUIRE_TIMEOUT)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(self.options.clone())
            .await
    }

    /// Brings the database up to this version (`ring-server migrate`). Copies doing it at the same
    /// time take turns.
    pub async fn migrate(&self) -> std::result::Result<(), sqlx::migrate::MigrateError> {
        // A step may take longer than a request may.
        let options = self.options.clone().options([
            ("statement_timeout", "0"),
            ("lock_timeout", "0"),
            ("idle_in_transaction_session_timeout", "0"),
        ]);
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        MIGRATIONS.run(&pool).await?;
        let mut conn = pool
            .acquire()
            .await
            .map_err(sqlx::migrate::MigrateError::Execute)?;
        let changed = crate::settings::migrate_silicon_default_voice(&mut conn)
            .await
            .map_err(sqlx::migrate::MigrateError::Execute)?;
        if changed > 0 {
            tracing::info!(
                accounts = changed,
                voice = ring_proto::DEFAULT_SILICON_VOICE,
                "updated untouched silicon default voices"
            );
        }
        drop(conn);
        pool.close().await;
        Ok(())
    }

    /// Whether Postgres answers and `migrate` of this version (or a later one) has run.
    pub async fn ready(&self) -> Result<bool> {
        let mut conn = self.conn().await?;
        let applied: Option<i64> = value!(
            conn,
            "SELECT max(version) FROM _sqlx_migrations WHERE success"
        )?;
        let newest = MIGRATIONS.iter().map(|m| m.version).max();
        Ok(applied >= newest)
    }

    #[cfg(test)]
    pub async fn close(&self) {
        self.pool.close().await;
    }
}

/// Keeps these accounts' deletions from starting until the transaction ends (`lock_account`). Whatever
/// gives an account something new (a call, a session, settings) checks `deletion::pending` after this.
pub async fn share_accounts(conn: &mut Conn, uuids: &[&str]) -> Result<()> {
    let mut uuids = uuids.to_vec();
    // Always in the same order, so two transactions never wait for each other.
    uuids.sort_unstable();
    uuids.dedup();
    for uuid in uuids {
        exec!(
            conn,
            "SELECT pg_advisory_xact_lock_shared(hashtextextended('account:' || $1, 0))",
            uuid
        )?;
    }
    Ok(())
}

/// One transaction at a time for this account, until it ends.
pub async fn lock_account(conn: &mut Conn, uuid: &str) -> Result<()> {
    exec!(
        conn,
        "SELECT pg_advisory_xact_lock(hashtextextended('account:' || $1, 0))",
        uuid
    )?;
    Ok(())
}

#[cfg(test)]
pub mod testing {
    //! A database of its own for one test, on the server `RING_TEST_DATABASE_URL` names.

    use super::*;

    pub struct TestDb {
        pub db: Db,
        pub url: String,
        name: String,
        admin: String,
    }

    /// `None`, with a message, when no database server is given.
    pub async fn database() -> Option<TestDb> {
        let Ok(admin) = std::env::var("RING_TEST_DATABASE_URL") else {
            eprintln!("skipped: RING_TEST_DATABASE_URL names no Postgres to test against");
            return None;
        };
        let name = format!("ring_test_{}", uuid::Uuid::new_v4().simple());
        let pool = PgPool::connect(&admin).await.expect("the test Postgres");
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&pool)
            .await
            .expect("a database for the test");
        pool.close().await;
        let mut url = url::Url::parse(&admin).expect("RING_TEST_DATABASE_URL is a URL");
        url.set_path(&name);
        let url = url.to_string();
        let db = Db::new(&url, 5).expect("a database address");
        db.migrate().await.expect("migrations");
        Some(TestDb {
            db,
            url,
            name,
            admin,
        })
    }

    impl TestDb {
        /// Removes the database. A failed test leaves it to the container's end.
        pub async fn remove(self) {
            self.db.close().await;
            let pool = PgPool::connect(&self.admin)
                .await
                .expect("the test Postgres");
            let drop = format!("DROP DATABASE {} WITH (FORCE)", self.name);
            let _ = sqlx::query(sqlx::AssertSqlSafe(drop)).execute(&pool).await;
            pool.close().await;
        }
    }
}
