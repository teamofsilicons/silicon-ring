//! The new database. What Postgres says about an error can hold a row's contents or the
//! database's address, so its own words are never passed on.

use std::cmp::Ordering;

use anyhow::{Result, anyhow, bail};
use futures_util::TryStreamExt;
use sha2::{Digest, Sha256};
use sqlx::{
    AssertSqlSafe, ConnectOptions, Connection, Executor, PgConnection, Row, Transaction,
    postgres::{PgArguments, PgConnectOptions, PgRow},
    query::Query,
};

use crate::{
    source::{self, Source},
    tables::{Kind, Table, Value},
};

/// One INSERT takes this many rows, or this many bytes, whichever comes first.
const BATCH_ROWS: usize = 5000;
const BATCH_BYTES: usize = 8 << 20;

fn options(url: &str) -> Result<PgConnectOptions> {
    url.parse()
        .map_err(|_| anyhow!("DATABASE_URL is not the address of a Postgres database"))
}

pub async fn connect(url: &str) -> Result<PgConnection> {
    options(url)?
        .application_name("ring-move-data")
        .disable_statement_logging()
        .connect()
        .await
        .map_err(|e| {
            anyhow!(
                "cannot connect to the database in DATABASE_URL: {}",
                say(&e)
            )
        })
}

/// Starts the one transaction everything happens in. Nobody else can write to the tables until
/// it ends, and nothing of it stays when it does not finish.
pub async fn begin<'c>(
    conn: &'c mut PgConnection,
    tables: &[Table],
    check_only: bool,
) -> Result<Transaction<'c, sqlx::Postgres>> {
    let mut tx = conn.begin().await.map_err(failed)?;
    if check_only {
        tx.execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .await
            .map_err(failed)?;
        return Ok(tx);
    }
    let names: Vec<&str> = tables.iter().map(|t| t.name).collect();
    tx.execute("SET LOCAL lock_timeout = '10s'")
        .await
        .map_err(failed)?;
    sqlx::query(AssertSqlSafe(format!(
        "LOCK TABLE {} IN SHARE ROW EXCLUSIVE MODE",
        names.join(", ")
    )))
    .execute(&mut *tx)
    .await
    .map_err(|e| {
        anyhow!(
            "cannot lock the tables (is ring-server or a second ring-move-data using them?): {}",
            say(&e)
        )
    })?;
    Ok(tx)
}

/// Stops unless Postgres has the tables and columns to copy into. It may have more columns, from
/// later migrations, as long as a row can do without them.
pub async fn check_layout(conn: &mut PgConnection, tables: &[Table]) -> Result<()> {
    for table in tables {
        let found = sqlx::query(
            "SELECT column_name::text, data_type::text, is_nullable = 'YES',
                    column_default IS NOT NULL OR is_identity = 'YES' OR is_generated = 'ALWAYS'
               FROM information_schema.columns
              WHERE table_schema = current_schema() AND table_name = $1",
        )
        .bind(table.name)
        .fetch_all(&mut *conn)
        .await
        .map_err(failed)?;
        if found.is_empty() {
            bail!(
                "Postgres has no table {}. Run `ring-server migrate` first",
                table.name
            );
        }
        let mut missing: Vec<&str> = table.columns.iter().map(|c| c.name).collect();
        for row in found {
            let name: String = row.try_get(0).map_err(failed)?;
            let kind: String = row.try_get(1).map_err(failed)?;
            let nullable: bool = row.try_get(2).map_err(failed)?;
            let filled: bool = row.try_get(3).map_err(failed)?;
            let Some(column) = table.columns.iter().find(|c| c.name == name) else {
                if !nullable && !filled {
                    bail!(
                        "Postgres has a column this command cannot fill: {}.{name}",
                        table.name
                    );
                }
                continue;
            };
            let expected = match column.kind {
                Kind::Text => "text",
                Kind::Int => "bigint",
                Kind::Bool => "boolean",
                Kind::Bytes => "bytea",
            };
            if kind != expected || nullable != column.nullable {
                bail!(
                    "Postgres has another type than expected for {}.{name}",
                    table.name
                );
            }
            missing.retain(|m| *m != name);
        }
        if let Some(name) = missing.first() {
            bail!("Postgres has no column {}.{name}", table.name);
        }
    }
    Ok(())
}

/// Copies the rows that are not there yet, and returns how many that were. A row that is already
/// there stays as it is; `compare` then says whether it is the same one.
pub async fn copy(conn: &mut PgConnection, source: &Source, table: &Table) -> Result<u64> {
    let mut stmt = source.db.prepare(&source::select(table))?;
    let mut rows = stmt.query([])?;
    let (mut batch, mut bytes, mut copied) = (Vec::new(), 0, 0);
    while let Some(row) = rows.next()? {
        let row = source::read(table, row).map_err(anyhow::Error::msg)?;
        bytes += row.iter().map(Value::size).sum::<usize>();
        batch.push(row);
        if batch.len() == BATCH_ROWS || bytes >= BATCH_BYTES {
            copied += insert(conn, table, &batch).await?;
            batch.clear();
            bytes = 0;
        }
    }
    if !batch.is_empty() {
        copied += insert(conn, table, &batch).await?;
    }
    Ok(copied)
}

async fn insert(conn: &mut PgConnection, table: &Table, rows: &[Vec<Value>]) -> Result<u64> {
    conn.execute("SAVEPOINT batch").await.map_err(failed)?;
    let error = match insert_batch(conn, table, rows).await {
        Ok(copied) => {
            conn.execute("RELEASE SAVEPOINT batch")
                .await
                .map_err(failed)?;
            return Ok(copied);
        }
        Err(e) => e,
    };
    // Find the row Postgres refuses, to name it.
    conn.execute("ROLLBACK TO SAVEPOINT batch")
        .await
        .map_err(|_| failed(error))?;
    for row in rows {
        insert_batch(conn, table, std::slice::from_ref(row))
            .await
            .map_err(|e| {
                anyhow!(
                    "{}: Postgres refuses this row: {}",
                    table.describe(&table.key_of(row)),
                    say(&e)
                )
            })?;
    }
    bail!("{}: Postgres refused a group of rows", table.name)
}

async fn insert_batch(
    conn: &mut PgConnection,
    table: &Table,
    rows: &[Vec<Value>],
) -> Result<u64, sqlx::Error> {
    let arrays: Vec<String> = table
        .columns
        .iter()
        .enumerate()
        .map(|(i, column)| {
            let kind = match column.kind {
                Kind::Text => "text",
                Kind::Int => "bigint",
                Kind::Bool => "boolean",
                Kind::Bytes => "bytea",
            };
            format!("${}::{kind}[]", i + 1)
        })
        .collect();
    let key: Vec<String> = table
        .key_names()
        .iter()
        .map(|name| format!("\"{name}\""))
        .collect();
    let sql = format!(
        "INSERT INTO {} ({}) SELECT * FROM UNNEST({}) ON CONFLICT ({}) DO NOTHING",
        table.name,
        table.column_list(),
        arrays.join(", "),
        key.join(", ")
    );
    let mut query = sqlx::query(AssertSqlSafe(sql));
    for (i, column) in table.columns.iter().enumerate() {
        query = bind(query, column.kind, rows.iter().map(|row| &row[i]));
    }
    Ok(query.execute(conn).await?.rows_affected())
}

type PgQuery = Query<'static, sqlx::Postgres, PgArguments>;

/// Binds one column of a batch as an array.
fn bind<'a>(query: PgQuery, kind: Kind, values: impl Iterator<Item = &'a Value>) -> PgQuery {
    match kind {
        Kind::Text => query.bind(
            values
                .map(|v| match v {
                    Value::Text(text) => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
        ),
        Kind::Int => query.bind(
            values
                .map(|v| match v {
                    Value::Int(number) => Some(*number),
                    _ => None,
                })
                .collect::<Vec<_>>(),
        ),
        Kind::Bool => query.bind(
            values
                .map(|v| match v {
                    Value::Bool(value) => Some(*value),
                    _ => None,
                })
                .collect::<Vec<_>>(),
        ),
        Kind::Bytes => query.bind(
            values
                .map(|v| match v {
                    Value::Bytes(bytes) => Some(bytes.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
        ),
    }
}

/// Reads the table from both databases side by side and stops at the first row that is not the
/// same in both. Returns the rows and their checksum.
pub async fn compare(
    conn: &mut PgConnection,
    source: &Source,
    table: &Table,
) -> Result<(u64, String)> {
    let sql = format!(
        "SELECT {} FROM {} ORDER BY {}",
        table.column_list(),
        table.name,
        table
            .key
            .iter()
            .map(|&i| match table.columns[i].kind {
                Kind::Text => format!("\"{}\" COLLATE \"C\"", table.columns[i].name),
                _ => format!("\"{}\"", table.columns[i].name),
            })
            .collect::<Vec<_>>()
            .join(", ")
    );
    let mut stmt = source.db.prepare(&source::select(table))?;
    let mut old_rows = stmt.query([])?;
    let (mut old_sum, mut new_sum) = (Sha256::new(), Sha256::new());
    let mut count = 0u64;
    {
        let mut new_rows = sqlx::query(AssertSqlSafe(sql)).fetch(&mut *conn);
        loop {
            let old = match old_rows.next()? {
                Some(row) => Some(source::read(table, row).map_err(anyhow::Error::msg)?),
                None => None,
            };
            let new = match new_rows.try_next().await.map_err(failed)? {
                Some(row) => Some(read(table, &row).map_err(failed)?),
                None => None,
            };
            let missing = |row: &[Value]| {
                anyhow!(
                    "{}: this row is not in Postgres",
                    table.describe(&table.key_of(row))
                )
            };
            let extra = |row: &[Value]| {
                anyhow!(
                    "{}: Postgres has this row and the old database does not",
                    table.describe(&table.key_of(row))
                )
            };
            match (old, new) {
                (None, None) => break,
                (Some(old), None) => return Err(missing(&old)),
                (None, Some(new)) => return Err(extra(&new)),
                (Some(old), Some(new)) => {
                    if old != new {
                        return Err(match table.key_of(&old).cmp(&table.key_of(&new)) {
                            Ordering::Less => missing(&old),
                            Ordering::Greater => extra(&new),
                            Ordering::Equal => anyhow!(
                                "{}: Postgres has this row with other contents",
                                table.describe(&table.key_of(&old))
                            ),
                        });
                    }
                    old.iter().for_each(|v| v.digest(&mut old_sum));
                    new.iter().for_each(|v| v.digest(&mut new_sum));
                    count += 1;
                }
            }
        }
    }
    let counted: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM {}",
        table.name
    )))
    .fetch_one(conn)
    .await
    .map_err(failed)?;
    let (old_sum, new_sum) = (old_sum.finalize(), new_sum.finalize());
    if counted != count as i64 || old_sum != new_sum {
        bail!("{}: the counts or checksums differ", table.name);
    }
    Ok((count, hex::encode(&new_sum[..8])))
}

fn read(table: &Table, row: &PgRow) -> Result<Vec<Value>, sqlx::Error> {
    table
        .columns
        .iter()
        .enumerate()
        .map(|(i, column)| {
            Ok(match column.kind {
                Kind::Text => row.try_get::<Option<String>, _>(i)?.map(Value::Text),
                Kind::Int => row.try_get::<Option<i64>, _>(i)?.map(Value::Int),
                Kind::Bool => row.try_get::<Option<bool>, _>(i)?.map(Value::Bool),
                Kind::Bytes => row.try_get::<Option<Vec<u8>>, _>(i)?.map(Value::Bytes),
            }
            .unwrap_or(Value::Null))
        })
        .collect()
}

/// Makes the ids Postgres gives out continue after `highest`, or only checks that they do.
pub async fn continue_ids(
    conn: &mut PgConnection,
    table: &Table,
    highest: i64,
    check_only: bool,
) -> Result<()> {
    let sequence: String = sqlx::query_scalar("SELECT pg_get_serial_sequence($1, 'id')")
        .bind(table.name)
        .fetch_one(&mut *conn)
        .await
        .map_err(failed)?;
    let next: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT last_value + CASE WHEN is_called THEN 1 ELSE 0 END FROM {sequence}"
    )))
    .fetch_one(&mut *conn)
    .await
    .map_err(failed)?;
    if next > highest {
        return Ok(());
    }
    if check_only {
        bail!(
            "{}: Postgres would give a new row an id that the old database has used",
            table.name
        );
    }
    sqlx::query("SELECT setval($1::regclass, $2)")
        .bind(sequence)
        .bind(highest)
        .execute(conn)
        .await
        .map_err(failed)?;
    Ok(())
}

pub fn failed(e: sqlx::Error) -> anyhow::Error {
    anyhow!("Postgres: {}", say(&e))
}

/// What went wrong, without Postgres' own text.
fn say(e: &sqlx::Error) -> String {
    match e {
        sqlx::Error::Database(e) => {
            let code = e.code().unwrap_or_default().into_owned();
            let what = match code.as_str() {
                "23503" => "it refers to a row that does not exist",
                "23505" => "another row already has the same unique value",
                "28000" | "28P01" => "the user or password is refused",
                "3D000" => "the database does not exist",
                "42501" => "the database user may not do this",
                "54000" => "a value is too long for one of the table's indexes",
                "55P03" => "something else holds a lock",
                _ => "it reports an error",
            };
            match e.constraint() {
                Some(constraint) => format!("{what} ({code}, {constraint})"),
                None => format!("{what} ({code})"),
            }
        }
        sqlx::Error::Io(e) => format!("the connection failed ({:?})", e.kind()),
        sqlx::Error::Tls(_) => "the encrypted connection failed".into(),
        _ => "the connection broke or gave an unexpected answer".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As the address ends in pods, where the database's certificate is checked.
    #[test]
    fn the_address_can_ask_for_a_checked_certificate() {
        let options = options(
            "postgres://ring:x@db.example:5432/ring?sslmode=verify-full&sslrootcert=/certificates/rds.pem",
        )
        .unwrap();
        assert!(matches!(
            options.get_ssl_mode(),
            sqlx::postgres::PgSslMode::VerifyFull
        ));
        assert!(options.to_url_lossy().as_str().contains("rds.pem"));
    }
}
