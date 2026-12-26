-- Made-up records that look like the real ones, odd ones included. Every table has rows, and
-- every column that may be empty is empty in one row and filled in another. The tests look for
-- "a private sentence" in what the command prints.

INSERT INTO accounts (uuid, id, kind, display_name, pfp_url, on_ring, status, profile_checked_at, lookup_checked_at, updated_at, ring_deleted_at) VALUES
 ('0190a0b0-0000-7000-8000-000000000001', 'maya', 'carbon', 'Maya Ö. 🌸', 'https://accounts.teamofsilicons.com/v1/photos/maya.png?v=2', 1, 'active', 1764000000000, 1764000000001, 1764000000002, NULL),
 ('0190a0b0-0000-7000-8000-000000000002', 'theo', 'carbon', '', 'https://photos.example.com/theo.png', 1, 'active', 0, 0, 1764000000003, NULL),
 ('0190a0b0-0000-7000-8000-000000000003', 'si:nova', 'silicon', 'Nova', 'https://backend.accounts.teamofsilicons.com/v1/photos/nova.png', 1, 'active', 1, 2, 3, NULL),
 ('0190a0b0-0000-7000-8000-000000000004', 'gone', 'carbon', NULL, NULL, 0, 'deleted', 0, 0, 1764000000004, 1764000000005),
 -- Ids that a language's sorting rules would order differently than their bytes.
 ('Zed', 'Zed', 'carbon', 'Zed', NULL, 0, 'active', 0, 0, 1, NULL),
 ('apple', 'apple', 'carbon', 'apple', NULL, 0, 'active', 0, 0, 1, NULL),
 ('ähre', 'ähre', 'carbon', 'ähre', NULL, 0, 'active', 0, 0, 1, NULL),
 ('a-b', 'a-b', 'carbon', 'a-b', NULL, 0, 'active', 0, 0, 1, NULL),
 ('ab', 'ab', 'carbon', 'ab', NULL, 0, 'active', 0, 0, 1, NULL),
 ('😀', '😀', 'carbon', '😀 👩‍👩‍👧‍👦', NULL, 0, 'active', 0, 0, 1, NULL),
 ('', '', 'carbon', ' ', '', 0, '', -1, 9223372036854775807, -9223372036854775808, NULL);
-- SQLite makes a text of a number in a text column.
INSERT INTO accounts (uuid, id, kind, display_name, updated_at) VALUES ('0190a0b0-0000-7000-8000-000000000005', 12345, 'carbon', 6.5, '1764000000006');

INSERT INTO sessions (device_id, token_hash, account_uuid, name, platform, app_version, ring_enabled, created_at, last_seen_at, expires_at, refresh_sealed, signed_in_at, introspected_at, revoked_at, revoke_reason, interface, app, webhook_until) VALUES
 ('dev_1', 'hash-1', '0190a0b0-0000-7000-8000-000000000001', 'Maya''s iPhone 📱', 'ios', '1.1.0', 1, 1764000000100, 1764000000200, 1795000000000, x'0001FF00AB', 1764000000100, 1764000000150, NULL, NULL, 0, NULL, NULL),
 ('dev_2', 'hash-2', '0190a0b0-0000-7000-8000-000000000001', NULL, NULL, NULL, 0, 1764000000100, NULL, 1764000000300, NULL, 1764000000100, NULL, 1764000000250, 'signed_out', 0, NULL, NULL),
 ('dev_3', 'hash-3', '0190a0b0-0000-7000-8000-000000000003', 'nova', 'cli', '1.3.0', 1, 1, 2, 3, x'', 4, 5, NULL, NULL, 1, 'Interface "Desk"', 1795000000001);

INSERT INTO push_tokens VALUES
 ('dev_1', 'voip', 'aabbccdd', 'production', 1764000000100),
 ('dev_1', 'alert', 'eeff0011', NULL, 1764000000101),
 ('dev_3', 'web', '{"endpoint":"https://push.example.com/x","keys":{"p256dh":"B","auth":"a"}}', NULL, 3);

INSERT INTO auth_claims VALUES ('c1', 'slt', 1764000000100), ('c2', 'code', 1764000000101);

INSERT INTO calls (ringid, state, created_by, created_at, answered_at, ended_at, end_reason, voicemail_id, voicemail_reason, decline_reason, recording_status, recording_duration_ms, recording_key, next_seq, video) VALUES
 ('ring_a', 'ended', '0190a0b0-0000-7000-8000-000000000001', 1764000001000, 1764000002000, 1764000900000, 'left', NULL, NULL, NULL, 'ready', 898000, 'calls/ring_a.m4a', 5, 1),
 ('ring_b', 'ended', '0190a0b0-0000-7000-8000-000000000002', 1764000001000, NULL, 1764000003000, 'declined', 'vm_1', 'declined', 'In a meeting, sorry 🙏', 'none', NULL, NULL, 1, 0),
 ('ring_c', 'ended', '0190a0b0-0000-7000-8000-000000000003', 1, NULL, NULL, NULL, NULL, NULL, NULL, 'failed', NULL, 'recordings/ring_c.wav', 1, 0);

INSERT INTO participants VALUES
 ('ring_a', '0190a0b0-0000-7000-8000-000000000001', 'left', 1764000001000, 1764000900000, NULL, 'dev_1', 'c:1:dev_1', NULL, NULL, NULL, NULL, 0),
 ('ring_a', '0190a0b0-0000-7000-8000-000000000003', 'left', 1764000002000, NULL, '0190a0b0-0000-7000-8000-000000000001', NULL, 'rep:3', 'ended', 'marin', 'Line one' || char(10) || 'Line two' || char(9) || '— “quoted” \ back\slash', 'Hello', 4),
 ('ring_b', '0190a0b0-0000-7000-8000-000000000002', 'left', 1, 2, NULL, NULL, NULL, NULL, NULL, '', '', 0);

INSERT INTO invitations (invitation_id, ringid, from_uuid, to_uuid, state, reason, created_at, expires_at, answered_at, silenced, call_uuid, acted_device_id, hidden) VALUES
 ('inv_1', 'ring_a', '0190a0b0-0000-7000-8000-000000000001', '0190a0b0-0000-7000-8000-000000000003', 'accepted', 'a private sentence', 1, 2, 3, 0, 'u-1', 'dev_3', 0),
 ('inv_2', 'ring_b', '0190a0b0-0000-7000-8000-000000000002', '0190a0b0-0000-7000-8000-000000000001', 'declined', NULL, 1, 2, NULL, 1, 'u-2', NULL, 1);

INSERT INTO silicon_reservations VALUES ('0190a0b0-0000-7000-8000-000000000003', 'ring_gone', 1);

INSERT INTO transcript_entries VALUES
 ('ring_a', 1, 1764000002000, 0, 'joined', '0190a0b0-0000-7000-8000-000000000001', NULL, '{}', NULL),
 ('ring_a', 2, 1764000003000, 1000, 'speech', '0190a0b0-0000-7000-8000-000000000001', 'Hi Nova, नमस्ते, 你好, שלום 👋🏽', '{"segment_id":"s1"}', NULL),
 ('ring_a', 3, 1764000004000, NULL, 'note', NULL, '', '{"private":true}', '0190a0b0-0000-7000-8000-000000000003'),
 -- Sorted as numbers, not as text.
 ('ring_a', 10, 1, 1, 'speech', NULL, 'ten', '', NULL),
 ('ring_a', 9, 1, 1, 'speech', NULL, 'nine', '{}', NULL);

INSERT INTO delegations VALUES
 ('del_1', 'ring_a', '0190a0b0-0000-7000-8000-000000000003', 1, 'answered', 'a private sentence', '[{"role":"user"}]'),
 ('del_2', 'ring_a', '0190a0b0-0000-7000-8000-000000000003', 2, 'open', NULL, '[]');
INSERT INTO delegation_replies (delegation_id, message_id, kind, text, at) VALUES ('del_1', 'msg_1', 'reply', 'Nothing until noon', 1), ('del_1', 'msg_2', 'reply', '', 2);

INSERT INTO messages VALUES
 ('msg_1', 'ring_a', '0190a0b0-0000-7000-8000-000000000003', 'say', 'a private sentence', 'del_1', 3, 'delivered', 1, 2),
 ('msg_2', 'ring_a', '0190a0b0-0000-7000-8000-000000000003', 'say', '', NULL, 4, 'failed', 1, NULL);

INSERT INTO voicemails VALUES
 ('vm_1', 'ring_b', '0190a0b0-0000-7000-8000-000000000002', '0190a0b0-0000-7000-8000-000000000001', 'declined', 'In a meeting', 1, 12000, 'ready', 'voicemail/vm_1.m4a', 'a private sentence', 'ready', NULL, 1, 1, NULL),
 ('vm_2', 'ring_c', '0190a0b0-0000-7000-8000-000000000003', '0190a0b0-0000-7000-8000-000000000001', 'missed', NULL, 2, NULL, 'failed', NULL, NULL, 'none', 'The build is green ✅', 0, 0, 5);

INSERT INTO settings VALUES
 ('0190a0b0-0000-7000-8000-000000000001', 'marin', '', 'append', 0, 1, NULL, NULL, NULL, 1, 1, 1),
 ('0190a0b0-0000-7000-8000-000000000003', 'cedar', 'a private sentence', 'replace', 1, 0, 'Busy', 'No', 'Missed 🤷', 7, 3, 2);

INSERT INTO context_preparations VALUES
 ('prep_1', 'a', 'call', NULL, '', 1, NULL, 'append', '', 1, 1, 2),
 ('prep_2', 'a', 'join', 'ring_a', 'd', 1, 's', 'replace', 's', 0, 1, 2);
INSERT INTO context_approvals VALUES ('app_1', 'a', 1, 'append', 1, 2, NULL), ('app_2', 'a', 1, 'append', 1, 2, 3);
INSERT INTO ting_subscriptions VALUES ('a', 1, 'sub_1', NULL, 1), ('b', 0, NULL, 'HTTP 500', 2);
INSERT INTO ting_outbox (key, recipient_uuid, type, body, priority, status, attempts, next_attempt_at, last_error, created_at, updated_at) VALUES
 ('k1', 'a', 'ring.incoming', x'7B00FF7D', 10, 'delivered', 1, 1, NULL, 1, 1),
 ('k2', 'a', 'ring.updated', x'', 1, 'pending', 0, 2, 'timeout', 1, 1),
 ('k3', 'a', 'ring.updated', x'00', 1, 'failed', 9, 2, NULL, 1, 1);
-- A cleaned-up row: its id must not be given out again.
DELETE FROM ting_outbox WHERE key = 'k3';
INSERT INTO idempotency VALUES ('a|POST /calls|k-1', 'h', 201, x'7B7D', 1), ('a|POST /calls|k-2', 'h', NULL, NULL, 2);
INSERT INTO webhook_events VALUES ('evt_1', 'accounts', 1), ('evt_2', 'livekit', 2);
INSERT INTO pending_deletions VALUES ('0190a0b0-0000-7000-8000-000000000004', 'account', 1, 0, 2, NULL), ('x', 'accounts', 1, 3, 2, 'HTTP 503');
INSERT INTO pending_files VALUES ('voicemail/old.m4a', 1, 0, 2, NULL), ('voicemail/older.wav', 1, 2, 2, 'timeout');
INSERT INTO blocks VALUES ('a', 'b', 1), ('a', 'c', 2);
INSERT INTO invitation_pushes VALUES ('inv_1', 'dev_1', 'voip', 1), ('inv_1', 'dev_1', 'alert', 1);
INSERT INTO recording_restores VALUES ('ring_a', 1, 2);
INSERT INTO recording_requests VALUES ('ring_a', 'a'), ('ring_a', 'b');
