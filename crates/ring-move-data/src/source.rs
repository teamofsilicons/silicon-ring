//! The old SQLite database. Its files are only ever read: they are copied into a private scratch
//! folder, and SQLite opens that copy. Opening the original, even read-only, can create files next
//! to it, and fails in a folder that cannot be written.

use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags, Row, types::ValueRef};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::tables::{Kind, Table, Value};

const VERSION_6: &str = include_str!("version_6.sql");
/// Problems with single rows that are listed before giving up.
const MAX_PROBLEMS: usize = 20;

pub struct Source {
    pub db: Connection,
    /// The version the original is at; the copy is always at 6.
    pub version: i64,
    /// Removed when the command ends.
    _scratch: TempDir,
}

impl Source {
    pub fn open(path: &Path) -> Result<Source> {
        // SQLite keeps the write-ahead log next to the real file, also when it is opened by a link.
        let path = path
            .canonicalize()
            .with_context(|| format!("cannot open {}", path.display()))?;
        let mut scratch = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            scratch.permissions(fs::Permissions::from_mode(0o700));
        }
        let scratch = scratch
            .prefix("ring-move-data-")
            .tempdir()
            .context("cannot make a scratch folder (TMPDIR says where)")?;
        let copy = scratch.path().join("ring.sqlite3");
        copy_files(&path, &copy)?;

        let db = Connection::open_with_flags(
            &copy,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let version: i64 = db
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .context("this is not a SQLite database")?;
        if !(5..=6).contains(&version) {
            bail!("the old database is at version {version}; only 5 and 6 can be moved");
        }
        if version == 5 {
            db.execute_batch(&format!("BEGIN; {VERSION_6} COMMIT;"))
                .context("cannot bring the scratch copy to version 6")?;
        }
        Ok(Source {
            db,
            version,
            _scratch: scratch,
        })
    }

    /// Stops unless the database has exactly the tables and columns this command copies.
    pub fn check_layout(&self, tables: &[Table]) -> Result<()> {
        let found: BTreeSet<String> = self
            .db
            .prepare(
                "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'",
            )?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let known: BTreeSet<String> = tables.iter().map(|t| t.name.to_owned()).collect();
        if let Some(name) = found.difference(&known).next() {
            bail!("the old database has a table this command does not copy: {name}");
        }
        if let Some(name) = known.difference(&found).next() {
            bail!("the old database has no table {name}");
        }
        for table in tables {
            let found: BTreeSet<String> = self
                .db
                .prepare("SELECT name FROM pragma_table_info(?1)")?
                .query_map([table.name], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            let known = table.columns.iter().map(|c| c.name.to_owned()).collect();
            if let Some(name) = found.symmetric_difference(&known).next() {
                bail!(
                    "the old database's table {} does not have the expected columns: {name}",
                    table.name
                );
            }
        }
        Ok(())
    }

    /// Reads every row once, before anything is written, and stops when one cannot be kept
    /// exactly as it is. Returns how many rows each table has.
    pub fn check_rows(&self, tables: &[Table]) -> Result<Vec<u64>> {
        let mut problems = Vec::new();
        let mut counts = Vec::new();
        for table in tables {
            let mut count = 0;
            self.each(table, |row| {
                count += 1;
                match row {
                    Ok(_) => {}
                    Err(problem) if problems.len() < MAX_PROBLEMS => problems.push(problem),
                    Err(_) => {}
                }
            })?;
            let counted: i64 =
                self.db
                    .query_row(&format!("SELECT COUNT(*) FROM {}", table.name), [], |r| {
                        r.get(0)
                    })?;
            if counted != count as i64 {
                bail!(
                    "the old database is damaged: {} does not list every row",
                    table.name
                );
            }
            counts.push(count);
        }
        self.check_references(tables, &mut problems)?;
        if !problems.is_empty() {
            let more = if problems.len() >= MAX_PROBLEMS {
                "\n(there may be more)"
            } else {
                ""
            };
            bail!(
                "these rows cannot be moved as they are, so nothing was copied:\n{}{more}",
                problems.join("\n")
            );
        }
        let sound: String = self
            .db
            .query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))?;
        if sound != "ok" {
            bail!("the old database is damaged (PRAGMA integrity_check finds errors)");
        }
        Ok(counts)
    }

    /// Rows that refer to a row that does not exist, which Postgres would refuse.
    fn check_references(&self, tables: &[Table], problems: &mut Vec<String>) -> Result<()> {
        let mut stmt = self.db.prepare("PRAGMA foreign_key_check")?;
        let broken: Vec<(String, i64, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        for (name, rowid, parent) in broken {
            if problems.len() >= MAX_PROBLEMS {
                break;
            }
            let Some(table) = tables.iter().find(|t| t.name == name) else {
                continue;
            };
            let sql = format!(
                "SELECT {} FROM {name} WHERE rowid = ?1",
                table.column_list()
            );
            let key = self
                .db
                .query_row(&sql, [rowid], |row| Ok(describe_row(table, row)))?;
            problems.push(format!(
                "{key}: refers to a row that {parent} does not have"
            ));
        }
        Ok(())
    }

    /// Calls that are not over.
    pub fn running_calls(&self) -> Result<u64> {
        let count: i64 = self.db.query_row(
            "SELECT COUNT(*) FROM calls WHERE state != 'ended'",
            [],
            |r| r.get(0),
        )?;
        Ok(count as u64)
    }

    /// Recordings and voicemails whose audio ring-media has not stored yet.
    pub fn unfinished_audio(&self) -> Result<u64> {
        let count: i64 = self.db.query_row(
            "SELECT (SELECT COUNT(*) FROM calls WHERE recording_status IN ('recording', 'processing'))
                  + (SELECT COUNT(*) FROM voicemails
                      WHERE audio_status IN ('recording', 'processing') AND deleted_at IS NULL)",
            [],
            |r| r.get(0),
        )?;
        Ok(count as u64)
    }

    /// The highest id a counted table ever gave out, also when that row is gone again.
    pub fn highest_id(&self, table: &Table) -> Result<i64> {
        Ok(self.db.query_row(
            &format!(
                "SELECT MAX(COALESCE((SELECT MAX(id) FROM {0}), 0),
                            COALESCE((SELECT seq FROM sqlite_sequence WHERE name = '{0}'), 0))",
                table.name
            ),
            [],
            |r| r.get(0),
        )?)
    }

    /// Calls `each` with every row in the order of its key, or with what is wrong with the row.
    fn each(&self, table: &Table, mut each: impl FnMut(Result<Vec<Value>, String>)) -> Result<()> {
        let mut stmt = self.db.prepare(&select(table))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            each(read(table, row));
        }
        Ok(())
    }
}

/// Every row in the order of its key, which is the order Postgres gives them in.
pub fn select(table: &Table) -> String {
    let key: Vec<String> = table
        .key_names()
        .iter()
        .map(|name| format!("\"{name}\""))
        .collect();
    format!(
        "SELECT {} FROM {} ORDER BY {}",
        table.column_list(),
        table.name,
        key.join(", ")
    )
}

/// One row, or why it cannot be kept exactly as it is. SQLite does not enforce a column's type.
pub fn read(table: &Table, row: &Row<'_>) -> Result<Vec<Value>, String> {
    let mut values = Vec::with_capacity(table.columns.len());
    for (i, column) in table.columns.iter().enumerate() {
        let wrong = |what: &str| {
            Err(format!(
                "{}: {} {what}",
                describe_row(table, row),
                column.name
            ))
        };
        let value = match row.get_ref(i) {
            Ok(value) => value,
            Err(_) => return wrong("cannot be read"),
        };
        values.push(match (column.kind, value) {
            (_, ValueRef::Null) if column.nullable => Value::Null,
            (_, ValueRef::Null) => return wrong("is empty (NULL) and must not be"),
            (Kind::Text, ValueRef::Text(text)) => match std::str::from_utf8(text) {
                Ok(text) if text.contains('\0') => {
                    return wrong("holds a NUL character, which Postgres cannot keep in a text");
                }
                Ok(text) => Value::Text(text.to_owned()),
                Err(_) => return wrong("is not valid UTF-8 text"),
            },
            (Kind::Int, ValueRef::Integer(number)) => Value::Int(number),
            (Kind::Bool, ValueRef::Integer(0)) => Value::Bool(false),
            (Kind::Bool, ValueRef::Integer(1)) => Value::Bool(true),
            (Kind::Bool, ValueRef::Integer(_)) => return wrong("must be 0 or 1 and is not"),
            (Kind::Bytes, ValueRef::Blob(bytes)) => Value::Bytes(bytes.to_owned()),
            (kind, value) => {
                let expected = match kind {
                    Kind::Text => "a text",
                    Kind::Int => "a whole number",
                    Kind::Bool => "0 or 1",
                    Kind::Bytes => "bytes",
                };
                let found = match value {
                    ValueRef::Integer(_) => "a whole number",
                    ValueRef::Real(_) => "a number with a fraction",
                    ValueRef::Text(_) => "a text",
                    ValueRef::Blob(_) => "bytes",
                    ValueRef::Null => "empty",
                };
                return wrong(&format!("must be {expected} and is {found}"));
            }
        });
    }
    Ok(values)
}

/// The row's table and key, however odd the key's values are.
fn describe_row(table: &Table, row: &Row<'_>) -> String {
    let key: Vec<Value> = table
        .key
        .iter()
        .map(|&i| match row.get_ref(i) {
            Ok(ValueRef::Integer(number)) => Value::Int(number),
            Ok(ValueRef::Real(number)) => Value::Text(number.to_string()),
            Ok(ValueRef::Text(text)) => Value::Text(String::from_utf8_lossy(text).into_owned()),
            Ok(ValueRef::Blob(bytes)) => Value::Bytes(bytes.to_owned()),
            Ok(ValueRef::Null) | Err(_) => Value::Null,
        })
        .collect();
    table.describe(&key)
}

/// Copies the database and what SQLite may have next to it: the write-ahead log holds the newest
/// rows until they are written back. (`-shm` is only an index of it, which SQLite makes again.)
/// Stops when a file changed meanwhile, because the copy may then be half old and half new.
fn copy_files(from: &Path, to: &Path) -> Result<()> {
    let files: Vec<(PathBuf, PathBuf)> = ["", "-wal", "-journal"]
        .iter()
        .map(|end| (with_end(from, end), with_end(to, end)))
        .collect();
    let before = states(&files)?;
    for (from, to) in &files {
        if from.exists() {
            fs::copy(from, to)
                .with_context(|| format!("cannot copy {} to the scratch folder", from.display()))?;
            #[cfg(unix)]
            {
                // The original may be read-only, and SQLite writes to the copy.
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(to, fs::Permissions::from_mode(0o600))?;
            }
        }
    }
    let same = files
        .iter()
        .map(|(from, to)| Ok(!from.exists() || digest(from)? == digest(to)?))
        .collect::<Result<Vec<bool>>>()?;
    if states(&files)? != before || same.contains(&false) {
        bail!(
            "{} changed while it was read. Stop the old ring-server first",
            from.display()
        );
    }
    Ok(())
}

fn with_end(path: &Path, end: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(end);
    name.into()
}

type State = Option<(u64, std::time::SystemTime)>;

fn states(files: &[(PathBuf, PathBuf)]) -> Result<Vec<State>> {
    files
        .iter()
        .map(|(from, _)| match fs::metadata(from) {
            Ok(meta) => Ok(Some((meta.len(), meta.modified()?))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", from.display())),
        })
        .collect()
}

pub fn digest(path: &Path) -> Result<[u8; 32]> {
    let mut file = File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut sum = Sha256::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        let n = file
            .read(&mut buffer)
            .with_context(|| format!("cannot read {}", path.display()))?;
        if n == 0 {
            return Ok(sum.finalize().into());
        }
        sum.update(&buffer[..n]);
    }
}
