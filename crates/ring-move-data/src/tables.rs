//! The 26 tables, in the order their foreign keys need: every table comes after the ones it
//! refers to.
//!
//! The list is written out, and both databases are compared with it before anything is copied, so
//! a column this command does not know stops it instead of staying behind.

use std::fmt;

/// `name (key columns): column type, …`; `?` after a type: the column may be empty (NULL).
const TABLES: &str = "
accounts (uuid): uuid text, id text, kind text, display_name text?, pfp_url text?, on_ring bool, \
    status text, profile_checked_at int, lookup_checked_at int, updated_at int, ring_deleted_at int?
sessions (device_id): device_id text, token_hash text, account_uuid text, name text?, \
    platform text?, app_version text?, ring_enabled bool, created_at int, last_seen_at int?, \
    expires_at int, refresh_sealed bytes?, signed_in_at int, introspected_at int?, \
    revoked_at int?, revoke_reason text?, interface bool, app text?, webhook_until int?, \
    accounts_backend text?, other_accounts bool
push_tokens (device_id kind): device_id text, kind text, token text, environment text?, \
    created_at int
auth_claims (hash): hash text, kind text, created_at int
calls (ringid): ringid text, state text, created_by text, created_at int, answered_at int?, \
    ended_at int?, end_reason text?, voicemail_id text?, voicemail_reason text?, \
    decline_reason text?, recording_status text, recording_duration_ms int?, \
    recording_key text?, next_seq int, video bool
participants (ringid account_uuid): ringid text, account_uuid text, state text, joined_at int, \
    left_at int?, invited_by text?, device_id text?, media_identity text?, rep_status text?, \
    rep_voice text?, rep_context text?, rep_start text?, ting_seq int
invitations (invitation_id): invitation_id text, ringid text, from_uuid text, to_uuid text, \
    state text, reason text?, created_at int, expires_at int, answered_at int?, silenced bool, \
    call_uuid text, acted_device_id text?, hidden bool
silicon_reservations (account_uuid): account_uuid text, ringid text, created_at int
transcript_entries (ringid seq): ringid text, seq int, at int, offset_ms int?, kind text, \
    actor_uuid text?, text text?, data text, owner_uuid text?
delegations (delegation_id): delegation_id text, ringid text, silicon_uuid text, created_at int, \
    status text, request text?, context text
delegation_replies (id): id int, delegation_id text, message_id text, kind text, text text, at int
messages (message_id): message_id text, ringid text, silicon_uuid text, kind text, text text, \
    delegation_id text?, seq int, status text, created_at int, delivered_at int?
voicemails (voicemail_id): voicemail_id text, ringid text, from_uuid text, to_uuid text, \
    reason text, decline_reason text?, created_at int, duration_ms int?, audio_status text, \
    audio_key text?, transcript text?, transcript_status text, text text?, read bool, \
    delivered bool, deleted_at int?
settings (account_uuid): account_uuid text, voice text, default_context text, context_mode text, \
    context_required bool, voicemail_enabled bool, greeting_busy text?, greeting_declined text?, \
    greeting_missed text?, revision int, context_revision int, updated_at int
context_preparations (preparation_id): preparation_id text, account_uuid text, action text, \
    target text?, default_context text, default_revision int, supplied_context text?, mode text, \
    effective_context text, uses_default bool, created_at int, expires_at int
context_approvals (approval_id): approval_id text, account_uuid text, default_revision int, \
    mode text, created_at int, expires_at int, revoked_at int?
ting_subscriptions (account_uuid): account_uuid text, enabled bool, subscription_id text?, \
    last_error text?, updated_at int
ting_outbox (id): id int, key text, recipient_uuid text, type text, body bytes, priority int, \
    status text, attempts int, next_attempt_at int, last_error text?, created_at int, \
    updated_at int
idempotency (scope): scope text, request_hash text, status int?, body bytes?, created_at int
webhook_events (event_id): event_id text, source text, received_at int
pending_deletions (account_uuid): account_uuid text, initiator text, requested_at int, \
    attempts int, next_attempt_at int, last_error text?
pending_files (key): key text, created_at int, attempts int, next_attempt_at int, last_error text?
blocks (blocker_uuid blocked_uuid): blocker_uuid text, blocked_uuid text, created_at int
invitation_pushes (invitation_id device_id kind): invitation_id text, device_id text, kind text, \
    created_at int
recording_restores (ringid): ringid text, requested_at int, next_check_at int
recording_requests (ringid account_uuid): ringid text, account_uuid text
";

/// Tables whose `id` the database itself counts up.
const COUNTED: [&str; 2] = ["delegation_replies", "ting_outbox"];

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Text,
    Int,
    /// 0 or 1 in SQLite.
    Bool,
    Bytes,
}

#[derive(Debug)]
pub struct Column {
    pub name: &'static str,
    pub kind: Kind,
    pub nullable: bool,
}

#[derive(Debug)]
pub struct Table {
    pub name: &'static str,
    pub columns: Vec<Column>,
    /// Where the primary key's columns are in `columns`.
    pub key: Vec<usize>,
    /// Its `id` is counted up by the database.
    pub counted: bool,
}

pub fn all() -> Vec<Table> {
    TABLES.trim().lines().map(parse).collect()
}

fn parse(line: &'static str) -> Table {
    let (head, columns) = line.split_once("): ").expect("a table has columns");
    let (name, key) = head.split_once(" (").expect("a table has a key");
    let columns: Vec<Column> = columns
        .split(',')
        .map(|column| {
            let (name, kind) = column.trim().split_once(' ').expect("a column has a type");
            Column {
                name,
                kind: match kind.trim_end_matches('?') {
                    "text" => Kind::Text,
                    "int" => Kind::Int,
                    "bool" => Kind::Bool,
                    "bytes" => Kind::Bytes,
                    other => panic!("{name} has the unknown type {other}"),
                },
                nullable: kind.ends_with('?'),
            }
        })
        .collect();
    let key = key
        .split(' ')
        .map(|k| columns.iter().position(|c| c.name == k).expect("a key"))
        .collect();
    Table {
        name,
        columns,
        key,
        counted: COUNTED.contains(&name),
    }
}

impl Table {
    /// Every column's name, quoted, for a SELECT or an INSERT.
    pub fn column_list(&self) -> String {
        self.columns
            .iter()
            .map(|c| format!("\"{}\"", c.name))
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn key_names(&self) -> Vec<&'static str> {
        self.key.iter().map(|&i| self.columns[i].name).collect()
    }

    pub fn key_of(&self, row: &[Value]) -> Vec<Value> {
        self.key.iter().map(|&i| row[i].clone()).collect()
    }

    /// The row's table and key, which is all that is ever said about a row.
    pub fn describe(&self, key: &[Value]) -> String {
        let key: Vec<String> = self
            .key_names()
            .iter()
            .zip(key)
            .map(|(name, value)| format!("{name} {value}"))
            .collect();
        format!("{}, {}", self.name, key.join(", "))
    }
}

/// One value of a row. The order is the order both databases sort keys in: numbers by size, text
/// by its bytes.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Text(String),
    Bytes(Vec<u8>),
}

impl Value {
    /// About how much memory it takes, for the size of a batch.
    pub fn size(&self) -> usize {
        8 + match self {
            Value::Text(text) => text.len(),
            Value::Bytes(bytes) => bytes.len(),
            _ => 0,
        }
    }

    /// Adds the value to a checksum, so that no two different rows add the same bytes.
    pub fn digest(&self, into: &mut impl sha2::Digest) {
        let (tag, bytes): (u8, &[u8]) = match self {
            Value::Null => (0, &[]),
            Value::Bool(value) => (1, if *value { &[1] } else { &[0] }),
            Value::Int(value) => (2, &value.to_be_bytes()),
            Value::Text(value) => (3, value.as_bytes()),
            Value::Bytes(value) => (4, value),
        };
        into.update([tag]);
        into.update((bytes.len() as u64).to_be_bytes());
        into.update(bytes);
    }
}

/// Only for keys: a row's other values are never written anywhere.
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => write!(f, "(empty)"),
            Value::Bool(value) => write!(f, "{value}"),
            Value::Int(value) => write!(f, "{value}"),
            Value::Text(value) if value.chars().count() > 200 => {
                let start: String = value.chars().take(200).collect();
                write!(f, "{start:?}… ({} bytes)", value.len())
            }
            Value::Text(value) => write!(f, "{value:?}"),
            Value::Bytes(value) => write!(f, "({} bytes)", value.len()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_has_every_table_after_the_ones_it_refers_to() {
        let tables = all();
        assert_eq!(tables.len(), 26);
        let place = |name| tables.iter().position(|t| t.name == name).unwrap();
        for (table, needs) in [
            ("sessions", "accounts"),
            ("push_tokens", "sessions"),
            ("participants", "calls"),
            ("invitations", "calls"),
            ("transcript_entries", "calls"),
            ("delegations", "calls"),
            ("delegation_replies", "delegations"),
            ("messages", "calls"),
            ("voicemails", "calls"),
        ] {
            assert!(place(table) > place(needs), "{table} needs {needs}");
        }
    }

    #[test]
    fn different_values_never_share_a_checksum() {
        use sha2::{Digest, Sha256};
        let sum = |values: &[Value]| {
            let mut sum = Sha256::new();
            values.iter().for_each(|v| v.digest(&mut sum));
            sum.finalize().to_vec()
        };
        let text = |t: &str| Value::Text(t.into());
        assert_ne!(sum(&[text("ab"), text("c")]), sum(&[text("a"), text("bc")]));
        assert_ne!(sum(&[Value::Null]), sum(&[text("")]));
        assert_ne!(sum(&[Value::Bool(true)]), sum(&[Value::Int(1)]));
        assert_ne!(sum(&[text("a")]), sum(&[Value::Bytes(b"a".to_vec())]));
    }
}
