-- Ring's records, table for table and column for column what the SQLite database held at its
-- schema version 6, so `ring-move-data` can copy every row unchanged.
--
-- Times are Unix milliseconds. Every whole number is BIGINT; what SQLite kept as 0 or 1 is BOOLEAN.
-- Text that is compared or sorted uses the C collation, which orders bytes as SQLite did.

CREATE TABLE accounts (
    uuid TEXT COLLATE "C" PRIMARY KEY,
    id TEXT COLLATE "C" NOT NULL,
    kind TEXT NOT NULL,
    display_name TEXT,
    pfp_url TEXT,
    on_ring BOOLEAN NOT NULL DEFAULT FALSE,
    status TEXT NOT NULL DEFAULT 'active',
    profile_checked_at BIGINT NOT NULL DEFAULT 0,
    lookup_checked_at BIGINT NOT NULL DEFAULT 0,
    updated_at BIGINT NOT NULL,
    -- Calls created before this no longer belong to the account, even after it signs in again.
    ring_deleted_at BIGINT
);
CREATE INDEX accounts_by_id ON accounts(id);

CREATE TABLE sessions (
    device_id TEXT COLLATE "C" PRIMARY KEY,
    token_hash TEXT COLLATE "C" NOT NULL UNIQUE,
    account_uuid TEXT COLLATE "C" NOT NULL REFERENCES accounts(uuid),
    name TEXT,
    platform TEXT,
    app_version TEXT,
    ring_enabled BOOLEAN NOT NULL DEFAULT TRUE,
    created_at BIGINT NOT NULL,
    last_seen_at BIGINT,
    expires_at BIGINT NOT NULL,
    refresh_sealed BYTEA,
    signed_in_at BIGINT NOT NULL,
    introspected_at BIGINT,
    revoked_at BIGINT,
    revoke_reason TEXT,
    -- A Silicon Interface's device: no Ring session token exists for it.
    interface BOOLEAN NOT NULL DEFAULT FALSE,
    -- The name the Interface gave itself.
    app TEXT,
    -- Until when the Interface's webhook may still be told about calls, past its last token.
    webhook_until BIGINT,
    -- The Accounts server that issued this sign-in. NULL is from before this column, when it was
    -- always Team of Silicons' own.
    accounts_backend TEXT,
    -- True while this server uses another Accounts than that one: the sign-in does not count, and
    -- its refresh token is sent nowhere.
    other_accounts BOOLEAN NOT NULL DEFAULT FALSE
);
CREATE INDEX sessions_by_account ON sessions(account_uuid);

CREATE TABLE push_tokens (
    device_id TEXT COLLATE "C" NOT NULL REFERENCES sessions(device_id) ON DELETE CASCADE,
    kind TEXT COLLATE "C" NOT NULL,
    token TEXT COLLATE "C" NOT NULL,
    environment TEXT,
    created_at BIGINT NOT NULL,
    PRIMARY KEY (device_id, kind)
);
-- By hash: a push token may be 4096 bytes long, and a normal index takes at most about 2700.
CREATE INDEX push_tokens_by_token ON push_tokens USING hash (token);

CREATE TABLE auth_claims (
    hash TEXT COLLATE "C" PRIMARY KEY,
    kind TEXT NOT NULL,
    created_at BIGINT NOT NULL
);

CREATE TABLE calls (
    ringid TEXT COLLATE "C" PRIMARY KEY,
    state TEXT COLLATE "C" NOT NULL,
    created_by TEXT COLLATE "C" NOT NULL,
    created_at BIGINT NOT NULL,
    answered_at BIGINT,
    ended_at BIGINT,
    end_reason TEXT,
    voicemail_id TEXT COLLATE "C",
    voicemail_reason TEXT,
    decline_reason TEXT,
    recording_status TEXT NOT NULL DEFAULT 'none',
    recording_duration_ms BIGINT,
    recording_key TEXT,
    next_seq BIGINT NOT NULL DEFAULT 1,
    -- True when the call started as a video call or someone turned a camera on during it.
    video BOOLEAN NOT NULL DEFAULT FALSE
);
CREATE INDEX calls_by_state ON calls(state);
CREATE INDEX calls_by_created ON calls(created_at);

CREATE TABLE participants (
    ringid TEXT COLLATE "C" NOT NULL REFERENCES calls(ringid),
    account_uuid TEXT COLLATE "C" NOT NULL,
    state TEXT NOT NULL,
    joined_at BIGINT NOT NULL,
    left_at BIGINT,
    invited_by TEXT,
    device_id TEXT COLLATE "C",
    media_identity TEXT,
    rep_status TEXT,
    rep_voice TEXT,
    rep_context TEXT,
    rep_start TEXT,
    ting_seq BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (ringid, account_uuid)
);
CREATE INDEX participants_by_account ON participants(account_uuid);

CREATE TABLE invitations (
    invitation_id TEXT COLLATE "C" PRIMARY KEY,
    ringid TEXT COLLATE "C" NOT NULL REFERENCES calls(ringid),
    from_uuid TEXT COLLATE "C" NOT NULL,
    to_uuid TEXT COLLATE "C" NOT NULL,
    state TEXT NOT NULL,
    reason TEXT,
    created_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    answered_at BIGINT,
    silenced BOOLEAN NOT NULL DEFAULT FALSE,
    call_uuid TEXT NOT NULL,
    acted_device_id TEXT,
    -- From someone the invitee blocked: it rings nothing and the invitee never sees it.
    hidden BOOLEAN NOT NULL DEFAULT FALSE
);
CREATE INDEX invitations_by_ring ON invitations(ringid);
CREATE INDEX invitations_by_to ON invitations(to_uuid);

CREATE TABLE silicon_reservations (
    account_uuid TEXT COLLATE "C" PRIMARY KEY,
    ringid TEXT COLLATE "C" NOT NULL,
    created_at BIGINT NOT NULL
);

CREATE TABLE transcript_entries (
    ringid TEXT COLLATE "C" NOT NULL REFERENCES calls(ringid),
    seq BIGINT NOT NULL,
    at BIGINT NOT NULL,
    offset_ms BIGINT,
    kind TEXT NOT NULL,
    actor_uuid TEXT,
    text TEXT,
    data TEXT NOT NULL DEFAULT '{}',
    owner_uuid TEXT,
    PRIMARY KEY (ringid, seq)
);

CREATE TABLE delegations (
    delegation_id TEXT COLLATE "C" PRIMARY KEY,
    ringid TEXT COLLATE "C" NOT NULL REFERENCES calls(ringid),
    silicon_uuid TEXT COLLATE "C" NOT NULL,
    created_at BIGINT NOT NULL,
    status TEXT NOT NULL,
    request TEXT,
    context TEXT NOT NULL DEFAULT '[]'
);
CREATE INDEX delegations_by_ring ON delegations(ringid, silicon_uuid);

CREATE TABLE delegation_replies (
    id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    delegation_id TEXT COLLATE "C" NOT NULL REFERENCES delegations(delegation_id),
    message_id TEXT COLLATE "C" NOT NULL,
    kind TEXT NOT NULL,
    text TEXT NOT NULL,
    at BIGINT NOT NULL
);
CREATE INDEX delegation_replies_by_delegation ON delegation_replies(delegation_id);

CREATE TABLE messages (
    message_id TEXT COLLATE "C" PRIMARY KEY,
    ringid TEXT COLLATE "C" NOT NULL REFERENCES calls(ringid),
    silicon_uuid TEXT COLLATE "C" NOT NULL,
    kind TEXT NOT NULL,
    text TEXT NOT NULL,
    delegation_id TEXT COLLATE "C",
    seq BIGINT NOT NULL,
    status TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    delivered_at BIGINT
);

CREATE TABLE voicemails (
    voicemail_id TEXT COLLATE "C" PRIMARY KEY,
    ringid TEXT COLLATE "C" NOT NULL REFERENCES calls(ringid),
    from_uuid TEXT COLLATE "C" NOT NULL,
    to_uuid TEXT COLLATE "C" NOT NULL,
    reason TEXT NOT NULL,
    decline_reason TEXT,
    created_at BIGINT NOT NULL,
    duration_ms BIGINT,
    audio_status TEXT NOT NULL,
    audio_key TEXT,
    transcript TEXT,
    transcript_status TEXT NOT NULL,
    text TEXT,
    read BOOLEAN NOT NULL DEFAULT FALSE,
    delivered BOOLEAN NOT NULL DEFAULT FALSE,
    deleted_at BIGINT
);
CREATE INDEX voicemails_by_to ON voicemails(to_uuid, created_at);

CREATE TABLE settings (
    account_uuid TEXT COLLATE "C" PRIMARY KEY,
    voice TEXT NOT NULL,
    default_context TEXT NOT NULL DEFAULT '',
    context_mode TEXT NOT NULL DEFAULT 'append',
    context_required BOOLEAN NOT NULL DEFAULT FALSE,
    voicemail_enabled BOOLEAN NOT NULL DEFAULT TRUE,
    greeting_busy TEXT,
    greeting_declined TEXT,
    greeting_missed TEXT,
    revision BIGINT NOT NULL DEFAULT 1,
    context_revision BIGINT NOT NULL DEFAULT 1,
    updated_at BIGINT NOT NULL
);

CREATE TABLE context_preparations (
    preparation_id TEXT COLLATE "C" PRIMARY KEY,
    account_uuid TEXT COLLATE "C" NOT NULL,
    action TEXT NOT NULL,
    target TEXT,
    default_context TEXT NOT NULL,
    default_revision BIGINT NOT NULL,
    supplied_context TEXT,
    mode TEXT NOT NULL,
    effective_context TEXT NOT NULL,
    uses_default BOOLEAN NOT NULL,
    created_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL
);

CREATE TABLE context_approvals (
    approval_id TEXT COLLATE "C" PRIMARY KEY,
    account_uuid TEXT COLLATE "C" NOT NULL,
    default_revision BIGINT NOT NULL,
    mode TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    revoked_at BIGINT
);
CREATE INDEX context_approvals_by_account ON context_approvals(account_uuid);

CREATE TABLE ting_subscriptions (
    account_uuid TEXT COLLATE "C" PRIMARY KEY,
    enabled BOOLEAN NOT NULL,
    subscription_id TEXT,
    last_error TEXT,
    updated_at BIGINT NOT NULL
);

CREATE TABLE ting_outbox (
    id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    key TEXT COLLATE "C" NOT NULL UNIQUE,
    recipient_uuid TEXT COLLATE "C" NOT NULL,
    type TEXT NOT NULL,
    body BYTEA NOT NULL,
    priority BIGINT NOT NULL,
    status TEXT NOT NULL,
    attempts BIGINT NOT NULL DEFAULT 0,
    next_attempt_at BIGINT NOT NULL,
    last_error TEXT,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);
CREATE INDEX ting_outbox_due ON ting_outbox(status, next_attempt_at);

CREATE TABLE idempotency (
    scope TEXT COLLATE "C" PRIMARY KEY,
    request_hash TEXT NOT NULL,
    status BIGINT,
    body BYTEA,
    created_at BIGINT NOT NULL
);

CREATE TABLE webhook_events (
    event_id TEXT COLLATE "C" PRIMARY KEY,
    source TEXT NOT NULL,
    received_at BIGINT NOT NULL
);

-- Ring accounts being deleted; the row goes when the deletion commits, and is retried until then.
CREATE TABLE pending_deletions (
    account_uuid TEXT COLLATE "C" PRIMARY KEY,
    initiator TEXT NOT NULL,
    requested_at BIGINT NOT NULL,
    attempts BIGINT NOT NULL DEFAULT 0,
    next_attempt_at BIGINT NOT NULL,
    last_error TEXT
);

-- Stored audio (S3 keys) to delete; a row goes once S3 confirms.
CREATE TABLE pending_files (
    key TEXT COLLATE "C" PRIMARY KEY,
    created_at BIGINT NOT NULL,
    attempts BIGINT NOT NULL DEFAULT 0,
    next_attempt_at BIGINT NOT NULL,
    last_error TEXT
);
CREATE INDEX pending_files_due ON pending_files(next_attempt_at);

CREATE TABLE blocks (
    blocker_uuid TEXT COLLATE "C" NOT NULL,
    blocked_uuid TEXT COLLATE "C" NOT NULL,
    created_at BIGINT NOT NULL,
    PRIMARY KEY (blocker_uuid, blocked_uuid)
);

-- The devices an invitation's incoming push went to, so only they get the cancel push.
CREATE TABLE invitation_pushes (
    invitation_id TEXT COLLATE "C" NOT NULL,
    device_id TEXT COLLATE "C" NOT NULL,
    kind TEXT COLLATE "C" NOT NULL,
    created_at BIGINT NOT NULL,
    PRIMARY KEY (invitation_id, device_id, kind)
);

-- Recordings asked for back from the archive, and by whom.
CREATE TABLE recording_restores (
    ringid TEXT COLLATE "C" PRIMARY KEY,
    requested_at BIGINT NOT NULL,
    next_check_at BIGINT NOT NULL
);
CREATE TABLE recording_requests (
    ringid TEXT COLLATE "C" NOT NULL,
    account_uuid TEXT COLLATE "C" NOT NULL,
    PRIMARY KEY (ringid, account_uuid)
);
