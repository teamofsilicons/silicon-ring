-- The SQLite database as it was at version 5: Ring's migrations 1 to 5.

-- 1: initial schema
CREATE TABLE accounts (
    uuid TEXT PRIMARY KEY,
    id TEXT NOT NULL,
    kind TEXT NOT NULL,
    display_name TEXT,
    pfp_url TEXT,
    on_ring INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL DEFAULT 'active',
    profile_checked_at INTEGER NOT NULL DEFAULT 0,
    lookup_checked_at INTEGER NOT NULL DEFAULT 0,
    updated_at INTEGER NOT NULL
);
CREATE INDEX accounts_by_id ON accounts(id);

CREATE TABLE sessions (
    device_id TEXT PRIMARY KEY,
    token_hash TEXT NOT NULL UNIQUE,
    account_uuid TEXT NOT NULL REFERENCES accounts(uuid),
    name TEXT,
    platform TEXT,
    app_version TEXT,
    ring_enabled INTEGER NOT NULL DEFAULT 1,
    created_at INTEGER NOT NULL,
    last_seen_at INTEGER,
    expires_at INTEGER NOT NULL,
    refresh_sealed BLOB,
    signed_in_at INTEGER NOT NULL,
    introspected_at INTEGER,
    revoked_at INTEGER,
    revoke_reason TEXT
);
CREATE INDEX sessions_by_account ON sessions(account_uuid);

CREATE TABLE push_tokens (
    device_id TEXT NOT NULL REFERENCES sessions(device_id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    token TEXT NOT NULL,
    environment TEXT,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (device_id, kind)
);
CREATE INDEX push_tokens_by_token ON push_tokens(token);

CREATE TABLE auth_claims (
    hash TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE calls (
    ringid TEXT PRIMARY KEY,
    state TEXT NOT NULL,
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    answered_at INTEGER,
    ended_at INTEGER,
    end_reason TEXT,
    voicemail_id TEXT,
    voicemail_reason TEXT,
    decline_reason TEXT,
    recording_status TEXT NOT NULL DEFAULT 'none',
    recording_duration_ms INTEGER,
    recording_key TEXT,
    next_seq INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX calls_by_state ON calls(state);
CREATE INDEX calls_by_created ON calls(created_at);

CREATE TABLE participants (
    ringid TEXT NOT NULL REFERENCES calls(ringid),
    account_uuid TEXT NOT NULL,
    state TEXT NOT NULL,
    joined_at INTEGER NOT NULL,
    left_at INTEGER,
    invited_by TEXT,
    device_id TEXT,
    media_identity TEXT,
    rep_status TEXT,
    rep_voice TEXT,
    rep_context TEXT,
    rep_start TEXT,
    ting_seq INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (ringid, account_uuid)
);
CREATE INDEX participants_by_account ON participants(account_uuid);

CREATE TABLE invitations (
    invitation_id TEXT PRIMARY KEY,
    ringid TEXT NOT NULL REFERENCES calls(ringid),
    from_uuid TEXT NOT NULL,
    to_uuid TEXT NOT NULL,
    state TEXT NOT NULL,
    reason TEXT,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    answered_at INTEGER,
    silenced INTEGER NOT NULL DEFAULT 0,
    call_uuid TEXT NOT NULL,
    acted_device_id TEXT
);
CREATE INDEX invitations_by_ring ON invitations(ringid);
CREATE INDEX invitations_by_to ON invitations(to_uuid);

CREATE TABLE silicon_reservations (
    account_uuid TEXT PRIMARY KEY,
    ringid TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE transcript_entries (
    ringid TEXT NOT NULL REFERENCES calls(ringid),
    seq INTEGER NOT NULL,
    at INTEGER NOT NULL,
    offset_ms INTEGER,
    kind TEXT NOT NULL,
    actor_uuid TEXT,
    text TEXT,
    data TEXT NOT NULL DEFAULT '{}',
    owner_uuid TEXT,
    PRIMARY KEY (ringid, seq)
);

CREATE TABLE delegations (
    delegation_id TEXT PRIMARY KEY,
    ringid TEXT NOT NULL REFERENCES calls(ringid),
    silicon_uuid TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    status TEXT NOT NULL,
    request TEXT,
    context TEXT NOT NULL DEFAULT '[]'
);
CREATE INDEX delegations_by_ring ON delegations(ringid, silicon_uuid);

CREATE TABLE delegation_replies (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    delegation_id TEXT NOT NULL REFERENCES delegations(delegation_id),
    message_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    text TEXT NOT NULL,
    at INTEGER NOT NULL
);
CREATE INDEX delegation_replies_by_delegation ON delegation_replies(delegation_id);

CREATE TABLE messages (
    message_id TEXT PRIMARY KEY,
    ringid TEXT NOT NULL REFERENCES calls(ringid),
    silicon_uuid TEXT NOT NULL,
    kind TEXT NOT NULL,
    text TEXT NOT NULL,
    delegation_id TEXT,
    seq INTEGER NOT NULL,
    status TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    delivered_at INTEGER
);

CREATE TABLE voicemails (
    voicemail_id TEXT PRIMARY KEY,
    ringid TEXT NOT NULL REFERENCES calls(ringid),
    from_uuid TEXT NOT NULL,
    to_uuid TEXT NOT NULL,
    reason TEXT NOT NULL,
    decline_reason TEXT,
    created_at INTEGER NOT NULL,
    duration_ms INTEGER,
    audio_status TEXT NOT NULL,
    audio_key TEXT,
    transcript TEXT,
    transcript_status TEXT NOT NULL,
    text TEXT,
    read INTEGER NOT NULL DEFAULT 0,
    delivered INTEGER NOT NULL DEFAULT 0,
    deleted_at INTEGER
);
CREATE INDEX voicemails_by_to ON voicemails(to_uuid, created_at);

CREATE TABLE settings (
    account_uuid TEXT PRIMARY KEY,
    voice TEXT NOT NULL,
    default_context TEXT NOT NULL DEFAULT '',
    context_mode TEXT NOT NULL DEFAULT 'append',
    context_required INTEGER NOT NULL DEFAULT 0,
    voicemail_enabled INTEGER NOT NULL DEFAULT 1,
    greeting_busy TEXT,
    greeting_declined TEXT,
    greeting_missed TEXT,
    revision INTEGER NOT NULL DEFAULT 1,
    context_revision INTEGER NOT NULL DEFAULT 1,
    updated_at INTEGER NOT NULL
);

CREATE TABLE context_preparations (
    preparation_id TEXT PRIMARY KEY,
    account_uuid TEXT NOT NULL,
    action TEXT NOT NULL,
    target TEXT,
    default_context TEXT NOT NULL,
    default_revision INTEGER NOT NULL,
    supplied_context TEXT,
    mode TEXT NOT NULL,
    effective_context TEXT NOT NULL,
    uses_default INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);

CREATE TABLE context_approvals (
    approval_id TEXT PRIMARY KEY,
    account_uuid TEXT NOT NULL,
    default_revision INTEGER NOT NULL,
    mode TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    revoked_at INTEGER
);
CREATE INDEX context_approvals_by_account ON context_approvals(account_uuid);

CREATE TABLE ting_subscriptions (
    account_uuid TEXT PRIMARY KEY,
    enabled INTEGER NOT NULL,
    subscription_id TEXT,
    last_error TEXT,
    updated_at INTEGER NOT NULL
);

CREATE TABLE ting_outbox (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    key TEXT NOT NULL UNIQUE,
    recipient_uuid TEXT NOT NULL,
    type TEXT NOT NULL,
    body BLOB NOT NULL,
    priority INTEGER NOT NULL,
    status TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_at INTEGER NOT NULL,
    last_error TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX ting_outbox_due ON ting_outbox(status, next_attempt_at);

CREATE TABLE idempotency (
    scope TEXT PRIMARY KEY,
    request_hash TEXT NOT NULL,
    status INTEGER,
    body BLOB,
    created_at INTEGER NOT NULL
);

CREATE TABLE webhook_events (
    event_id TEXT PRIMARY KEY,
    source TEXT NOT NULL,
    received_at INTEGER NOT NULL
);

-- 2: account deletion. Calls created before `ring_deleted_at` no longer belong to that account, even
-- after it signs in to Ring again.
ALTER TABLE accounts ADD COLUMN ring_deleted_at INTEGER;

-- 3: durable deletion, blocking, and the devices each invitation rang.
-- Ring accounts being deleted; the row goes when the deletion commits, and is retried until then.
CREATE TABLE pending_deletions (
    account_uuid TEXT PRIMARY KEY,
    initiator TEXT NOT NULL,
    requested_at INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_at INTEGER NOT NULL,
    last_error TEXT
);

-- Stored audio (S3 keys) to delete; a row goes once S3 confirms.
CREATE TABLE pending_files (
    key TEXT PRIMARY KEY,
    created_at INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_at INTEGER NOT NULL,
    last_error TEXT
);
CREATE INDEX pending_files_due ON pending_files(next_attempt_at);

CREATE TABLE blocks (
    blocker_uuid TEXT NOT NULL,
    blocked_uuid TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (blocker_uuid, blocked_uuid)
);

-- An invitation from someone the invitee blocked: it never rings any of the invitee's devices
-- and the invitee never sees it.
ALTER TABLE invitations ADD COLUMN hidden INTEGER NOT NULL DEFAULT 0;

-- The devices an invitation's incoming push went to, so only they get the cancel push.
CREATE TABLE invitation_pushes (
    invitation_id TEXT NOT NULL,
    device_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (invitation_id, device_id, kind)
);

-- 4: video calls, and one device per Interface install.
-- 1 when the call started as a video call or someone turned a camera on during it.
ALTER TABLE calls ADD COLUMN video INTEGER NOT NULL DEFAULT 0;

-- 1 for a Silicon Interface's device: no Ring session token exists for it.
ALTER TABLE sessions ADD COLUMN interface INTEGER NOT NULL DEFAULT 0;
-- The name the Interface gave itself.
ALTER TABLE sessions ADD COLUMN app TEXT;
-- Until when the Interface's webhook may still be told about calls, past its last token.
ALTER TABLE sessions ADD COLUMN webhook_until INTEGER;

-- 5: recordings asked for back from the archive, and by whom.
CREATE TABLE recording_restores (
    ringid TEXT PRIMARY KEY,
    requested_at INTEGER NOT NULL,
    next_check_at INTEGER NOT NULL
);
CREATE TABLE recording_requests (
    ringid TEXT NOT NULL,
    account_uuid TEXT NOT NULL,
    PRIMARY KEY (ringid, account_uuid)
);

PRAGMA user_version = 5;
