"""Moves a made-up database from Ring 1.3.0 to Postgres and reads it back through the API. move-test.sh runs both halves:

  python move_test.py make    writes made/ring.sqlite3 with every kind of record, and the sound that belongs to it
  python move_test.py read    after ring-move-data, with ring-server running on the copy

Nobody in it is real. The sign-ins come from the Accounts stand-in, so ring-server can go on using them."""

import ctypes
import hashlib
import json
import os
import secrets
import sqlite3
import sys
import time
import traceback
from urllib.parse import urlencode

from api_test import FAILED, PASSED, check, status, until
from client import S3_BUCKET_URL, accounts_event, control, fetch, ring, send, store

FOLDER = "made"
PREFIX = os.environ["RING_S3_PREFIX"]
KEY = bytes.fromhex(os.environ["RING_ENCRYPTION_KEY"])
ACCOUNTS = "http://stand-ins:8090"
NOW = int(time.time() * 1000)
MINUTE, HOUR, DAY = 60_000, 3_600_000, 86_400_000
OPUS = {"X-Ring-Supports": "opus_audio"}

CONTEXT = "Scout looks after the garden. 🌱\nIt never promises a date."
HELLO = "Hi everybody, नमस्ते, 你好, שלום 👋🏽"
QUOTED = 'She said "tomorrow"\nand hung up \\ really'
UNCHANGED = (
    ("accounts", "pfp_url"), ("calls", "recording_key"), ("voicemails", "audio_key"), ("pending_files", "key"),
    ("sessions", "token_hash"), ("push_tokens", "token"), ("ting_subscriptions", "subscription_id"),
)  # fmt: skip
OUTBOX = {"to": "si:scout", "note": "queued before the move"}
CHANGE = {"voice": "vesper"}
CHANGED = {"answered": "before the move"}


def new_id(prefix, at=NOW):
    """Like ring-server's: the time, then chance, in letters and digits that can't be mixed up."""
    value = at << 80 | secrets.randbits(80)
    return prefix + "".join("0123456789abcdefghjkmnpqrstvwxyz"[value >> 5 * i & 31] for i in reversed(range(26)))


def digest(text):
    return hashlib.sha256(text if isinstance(text, bytes) else text.encode()).hexdigest()


def stamp(ms):
    return time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(ms // 1000)) + f".{ms % 1000:03}Z"


def seal(secret, purpose):
    """AES-256-GCM as ring-server stores a refresh token: nonce, text, tag. Python has none, but OpenSSL is here."""
    ssl = ctypes.CDLL("libcrypto.so.3")
    ssl.EVP_CIPHER_CTX_new.restype = ssl.EVP_aes_256_gcm.restype = ctypes.c_void_p
    context, cipher = ctypes.c_void_p(ssl.EVP_CIPHER_CTX_new()), ctypes.c_void_p(ssl.EVP_aes_256_gcm())
    text, purpose, nonce, size = secret.encode(), purpose.encode(), os.urandom(12), ctypes.c_int()
    out, tag, rest = (ctypes.create_string_buffer(n) for n in (len(text) + 16, 16, 16))
    done = [
        ssl.EVP_EncryptInit_ex(context, cipher, None, KEY, nonce),
        ssl.EVP_EncryptUpdate(context, None, ctypes.byref(size), purpose, len(purpose)),
        ssl.EVP_EncryptUpdate(context, out, ctypes.byref(size), text, len(text)),
        ssl.EVP_EncryptFinal_ex(context, rest, ctypes.byref(size)),
        ssl.EVP_CIPHER_CTX_ctrl(context, 0x10, 16, tag),
    ]
    assert done == [1] * 5, done
    return nonce + out.raw[: len(text)] + tag.raw


# ---- making it ----------------------------------------------------------------------------------


class Old:
    """The database of Ring 1.3.0, written the way that version writes it."""

    def __init__(self, path):
        self.db = sqlite3.connect(path)
        self.db.executescript(open("version_5.sql").read())
        self.accounts, self.made = {}, {"uuid": {}, "token": {}, "device": {}}

    def add(self, table, **row):
        marks = ", ".join("?" * len(row))
        self.db.execute(f"INSERT INTO {table} ({', '.join(row)}) VALUES ({marks})", list(row.values()))

    def person(self, account_id, name, **more):
        """Somebody who signed in to Ring once. Returns their uuid."""
        form = urlencode({"grant_type": "authorization_code", "code": f"ok/{account_id}/before-the-move"}).encode()
        kind = {"Content-Type": "application/x-www-form-urlencoded"}
        answer = send("POST", f"{ACCOUNTS}/v1/oauth/token", form, kind).json
        uuid = answer["account"]["uuid"]
        self.made["uuid"][account_id] = uuid
        self.accounts[uuid] = {
            "uuid": uuid, "id": account_id, "kind": answer["account"]["kind"], "display_name": name, "pfp_url": None,
        }  # fmt: skip
        row = {"on_ring": 1, "status": "active", "profile_checked_at": NOW, "lookup_checked_at": NOW, "updated_at": NOW}
        self.add("accounts", **{**self.accounts[uuid], **row, **more})
        self.made["token"][uuid] = answer["refresh_token"]
        return uuid

    def device(self, uuid, name, platform, **more):
        """A sign-in on one device. The first one of a person gets their refresh token."""
        device, token = new_id("dev_"), "rst_" + secrets.token_hex(32)
        refresh = self.made["token"].pop(uuid, None)
        row = {
            "token_hash": digest(token), "ring_enabled": 1, "created_at": NOW - 50 * DAY, "last_seen_at": NOW - HOUR,
            "expires_at": NOW + 800 * DAY, "signed_in_at": NOW - 50 * DAY, "introspected_at": NOW - HOUR,
            "refresh_sealed": refresh and seal(refresh, f"ring:refresh:{device}"),
        }  # fmt: skip
        self.add("sessions", device_id=device, account_uuid=uuid, name=name, platform=platform, **{**row, **more})
        self.made["device"][name] = {"id": device, "token": token}
        return device

    def settings(self, uuid, **more):
        self.add("settings", **{"account_uuid": uuid, "voice": "gleam", "updated_at": NOW - DAY, **more})

    def call(self, name, by, ago, people, end="completed", **more):
        """A call that is over. `people` has a row for everybody who joined."""
        ringid, at = new_id("ring_", NOW - ago), NOW - ago
        answered = at + 4000 if end == "completed" else None
        self.add("calls", **{
            "ringid": ringid, "state": "ended", "created_by": by, "created_at": at, "answered_at": answered,
            "ended_at": at + 65_000, "end_reason": end, "recording_status": "none", "next_seq": 1, **more,
        })  # fmt: skip
        for i, (uuid, row) in enumerate(people.items()):
            self.add("participants", **{
                "ringid": ringid, "account_uuid": uuid, "state": "left", "joined_at": at + i * 4000,
                "left_at": at + 65_000, "invited_by": None if uuid == by else by, **row,
            })  # fmt: skip
        self.made[name] = ringid
        return ringid, at

    def invite(self, ringid, at, by, to, state, **more):
        invitation = new_id("inv_", at)
        self.add("invitations", **{
            "invitation_id": invitation, "ringid": ringid, "from_uuid": by, "to_uuid": to, "state": state,
            "created_at": at, "expires_at": at + 60_000, "answered_at": at + 4000 if state == "accepted" else None,
            "call_uuid": f"{secrets.token_hex(4)}-0000-4000-8000-{secrets.token_hex(6)}", **more,
        })  # fmt: skip
        return invitation

    def says(self, ringid, at, *lines):
        """The transcript: (kind, who, text, data, whose private line it is)."""
        for seq, (kind, who, text, data, owner) in enumerate(lines, 1):
            self.add(
                "transcript_entries", ringid=ringid, seq=seq, at=at + seq * 1000, offset_ms=seq * 1000, kind=kind,
                actor_uuid=who, text=text, data=json.dumps(data), owner_uuid=owner,
            )  # fmt: skip
        self.db.execute("UPDATE calls SET next_seq = ? WHERE ringid = ?", (len(lines) + 1, ringid))

    def recorded(self, name, folder="calls", extension="m4a"):
        """Stores the sound of a call and points the call at it."""
        key = f"{PREFIX}{folder}/{self.made[name]}.{extension}"
        store(key, f"the sound of {name}".encode())
        self.db.execute(
            "UPDATE calls SET recording_status = 'ready', recording_key = ?, recording_duration_ms = 61000 WHERE ringid = ?",
            (key, self.made[name]),
        )

    def voicemail(self, name, ringid, by, to, ago, **more):
        voicemail = new_id("vm_", NOW - ago)
        key = f"{PREFIX}voicemail/{voicemail}.m4a"
        store(key, f"the sound of {name}".encode())
        self.add("voicemails", **{
            "voicemail_id": voicemail, "ringid": ringid, "from_uuid": by, "to_uuid": to, "reason": "missed",
            "created_at": NOW - ago, "duration_ms": 12_000, "audio_status": "ready", "audio_key": key,
            "transcript": "Call me back.", "transcript_status": "ready", "read": 0, "delivered": 1, **more,
        })  # fmt: skip
        self.db.execute("UPDATE calls SET voicemail_id = ? WHERE ringid = ?", (voicemail, ringid))
        self.made[name] = voicemail
        return voicemail


def make():
    os.makedirs(f"{FOLDER}/media/recordings", exist_ok=True)
    old = Old(f"{FOLDER}/ring.sqlite3")
    old_photo = "https://accounts.teamofsilicons.com/v1/photos/ada.png?v=2"
    ada = old.person("c:ada", "Ada Ö. 🌸", pfp_url=old_photo)
    bob, cara, eve = (old.person(f"c:{name}", name.title()) for name in ("bob", "cara", "eve"))
    scout, idle = old.person("si:scout", "Scout"), old.person("si:idle", None)
    liam = old.person("c:liam", "Liam")
    # Gone deleted their Ring account a month ago.
    gone = old.person("c:gone", "Gone", on_ring=0, ring_deleted_at=NOW - 30 * DAY)

    phone = old.device(ada, "Ada's phone", "ios", app_version="1.3.0")
    old.device(ada, "Ada's laptop", "macos", refresh_sealed=b"", last_seen_at=None)
    old.device(ada, "Ada's old tablet", "ipados", revoked_at=NOW - 9 * DAY, revoke_reason="signed_out")
    old.device(ada, "Ada's oldest phone", "ios", expires_at=NOW - DAY)
    old.device(ada, "Desk", None, interface=1, app='A "desk"', webhook_until=NOW + DAY, expires_at=NOW + HOUR)
    for uuid, name, platform in (
        (bob, "Bob's phone", "android"), (cara, "Cara's laptop", "windows"), (eve, "Eve's browser", "web"),
        (scout, "Scout's server", "cli"), (liam, "Liam's phone", "ios"),
    ):  # fmt: skip
        old.device(uuid, name, platform)
    old.device(gone, "Gone's phone", "ios", revoked_at=NOW - 30 * DAY, revoke_reason="account_deleted", refresh_sealed=None)
    old.add("push_tokens", device_id=phone, kind="apns_voip", token="ab" * 32, environment="production", created_at=NOW)
    old.add("push_tokens", device_id=phone, kind="apns", token="cd" * 32, environment="production", created_at=NOW)

    greetings = {"greeting_busy": "Busy 🌸", "greeting_missed": "Leave a word."}
    old.settings(ada, voice="willow", context_mode="overwrite", revision=7, **greetings)
    for uuid in (bob, eve, idle, liam):
        old.settings(uuid)
    old.settings(cara, voicemail_enabled=0)
    old.settings(scout, voice="stone", default_context=CONTEXT, context_required=1, revision=4, context_revision=3)
    old.add("blocks", blocker_uuid=bob, blocked_uuid=eve, created_at=NOW - 8 * DAY)

    # A call of four, with a silicon, the camera on, and a question that was answered.
    spoken = {"rep_status": "ended", "rep_voice": "stone", "rep_context": CONTEXT, "rep_start": "Say hello", "ting_seq": 12}
    people = {ada: {"device_id": phone, "media_identity": f"carbon:{ada}:{phone}"}, bob: {}, scout: spoken, cara: {"invited_by": bob}}
    group, at = old.call("group", ada, 2 * DAY, people, video=1)
    old.recorded("group")
    for by, to in ((ada, bob), (ada, scout), (bob, cara)):
        old.invite(group, at, by, to, "accepted", reason="The garden" if to == scout else None)
    question, message = new_id("dlg_", at), new_id("msg_", at)
    old.says(
        group, at,
        ("call_started", ada, None, {}, None),
        ("answered", bob, None, {"after_ms": 4000}, None),
        ("joined", bob, None, {}, None),
        ("invited", bob, None, {"invitation_id": "inv_x"}, None),
        ("joined", cara, None, {}, None),
        ("speech", ada, HELLO, {"segment_id": "s1"}, None),
        ("speech", cara, QUOTED, {"segment_id": "s2"}, None),
        ("delegation", scout, "When do the roses bloom?", {"delegation_id": question}, scout),
        ("commentary", scout, "In June.", {"message_id": message}, scout),
        ("speech", scout, "They bloom in June.", {"segment_id": "s3"}, None),
        ("left", cara, None, {}, None),
        ("call_ended", None, None, {"reason": "completed"}, None),
    )  # fmt: skip
    heard = [{
        "seq": 6, "at": stamp(at + 6000), "offset_ms": 6000, "kind": "speech", "actor": old.accounts[ada], "text": HELLO,
        "data": {"segment_id": "s1"},
    }]  # fmt: skip
    old.add(
        "delegations", delegation_id=question, ringid=group, silicon_uuid=scout, created_at=at + 8000, status="closed",
        request="When do the roses bloom?", context=json.dumps(heard),
    )  # fmt: skip
    old.add("delegation_replies", delegation_id=question, message_id=message, kind="commentary", text="In June.", at=at + 9000)
    old.add(
        "messages", message_id=message, ringid=group, silicon_uuid=scout, kind="commentary", text="In June.",
        delegation_id=question, seq=9, status="delivered", created_at=at + 9000, delivered_at=at + 9100,
    )  # fmt: skip
    old.made["question"] = question

    # One from before recordings were compressed, one that failed, and one asked for from the archive.
    old.call("early", bob, 20 * DAY, {bob: {}, ada: {}})
    old.recorded("early", "recordings", "wav")
    failed, _ = old.call("failed", cara, 6 * HOUR, {cara: {}, bob: {}}, recording_status="failed")
    old.db.execute("UPDATE calls SET recording_key = ? WHERE ringid = ?", (f"{PREFIX}calls/{failed}.m4a", failed))
    restored, _ = old.call("restored", ada, 10 * DAY, {ada: {}, scout: {**spoken, "ting_seq": 0}})
    old.recorded("restored")
    old.add("recording_restores", ringid=restored, requested_at=NOW - 11 * HOUR, next_check_at=NOW)
    for uuid in (ada, scout):
        old.add("recording_requests", ringid=restored, account_uuid=uuid)

    # Missed, with a voicemail; declined, with a spoken one; and a voicemail that was thrown away.
    missed, at = old.call("missed", bob, 3 * HOUR, {bob: {}}, "missed", voicemail_reason="missed")
    invitation = old.invite(missed, at, bob, ada, "missed")
    old.add("invitation_pushes", invitation_id=invitation, device_id=phone, kind="apns_voip", created_at=at)
    old.voicemail("message", missed, bob, ada, 3 * HOUR)
    declined, at = old.call("declined", scout, 5 * HOUR, {scout: spoken}, "declined", voicemail_reason="declined", decline_reason="In the garden 🙏")
    old.invite(declined, at, scout, ada, "declined", silenced=1, acted_device_id=phone)
    text = "The roses bloom."
    old.voicemail("spoken", declined, scout, ada, 5 * HOUR, reason="declined", decline_reason="In the garden 🙏", text=text, transcript=text, read=1)
    thrown, at = old.call("thrown", cara, 7 * HOUR, {cara: {}}, "missed")
    old.invite(thrown, at, cara, ada, "missed")
    old.voicemail("thrown away", thrown, cara, ada, 7 * HOUR, deleted_at=NOW - HOUR)

    # Eve is blocked: Bob must not see this one.
    hidden, at = old.call("hidden", eve, 4 * HOUR, {eve: {}}, "missed")
    old.invite(hidden, at, eve, bob, "missed", hidden=1)

    # A call with somebody who is gone, and an account whose deletion was not finished: Liam's own call and voicemail
    # go with him, and Cara keeps hers.
    old.call("with gone", gone, 40 * DAY, {gone: {}, ada: {}})
    old.add("pending_deletions", account_uuid=liam, initiator="user", requested_at=NOW - HOUR, attempts=3, next_attempt_at=NOW, last_error="timeout")
    alone, at = old.call("liam alone", liam, 2 * HOUR, {liam: {}}, "missed")
    old.invite(alone, at, liam, gone, "missed")
    old.recorded("liam alone")
    old.call("liam and cara", liam, 26 * HOUR, {liam: {}, cara: {}})
    old.recorded("liam and cara")
    call, at = old.call("for liam", cara, HOUR, {cara: {}}, "missed")
    old.invite(call, at, cara, liam, "missed")
    old.voicemail("message for liam", call, cara, liam, HOUR)
    for name, due in (("unneeded", NOW), ("kept a week", NOW + 5 * DAY)):
        key = f"{PREFIX}recordings/{new_id('ring_')}.wav"
        store(key, name.encode())
        old.add("pending_files", key=key, created_at=NOW - DAY, next_attempt_at=due)
        old.made[name] = key

    # A silicon's approvals and notifications, a reservation that was left behind, and what happened just now.
    old.made["approval"] = new_id("apr_")
    approval = {"account_uuid": scout, "default_revision": 3, "mode": "append", "created_at": NOW - HOUR}
    old.add("context_approvals", approval_id=old.made["approval"], expires_at=NOW + 10 * DAY, **approval)
    old.add("context_approvals", approval_id=new_id("apr_"), expires_at=NOW + 10 * DAY, revoked_at=NOW, **approval)
    old.add(
        "context_preparations", preparation_id=new_id("prep_"), account_uuid=scout, action="init", target="c:ada",
        default_context=CONTEXT, default_revision=3, supplied_context="Ask about June.", mode="append",
        effective_context=f"{CONTEXT}\n\nAsk about June.", uses_default=1, created_at=NOW - HOUR, expires_at=NOW + HOUR,
    )  # fmt: skip
    old.add("silicon_reservations", account_uuid=idle, ringid=group, created_at=NOW - 2 * DAY)
    old.add("ting_subscriptions", account_uuid=scout, enabled=1, subscription_id="sub_old", updated_at=NOW - DAY)
    for key, state in (("moved:delivered", "delivered"), ("moved:pending", "pending")):
        ting = {"type": "ring.callEnded", "for": scout, "key": key, "data": OUTBOX, "metadata": {}}
        old.add(
            "ting_outbox", key=key, recipient_uuid=scout, type=ting["type"], body=json.dumps(ting).encode(), priority=2,
            status=state, attempts=1, next_attempt_at=NOW, created_at=NOW - HOUR, updated_at=NOW - HOUR,
        )  # fmt: skip
    old.add(
        "idempotency", scope=f"{ada}:PATCH:/v1/settings:moved-key-0001",
        request_hash=digest(b"PATCH /v1/settings\n" + json.dumps(CHANGE).encode()), status=200,
        body=json.dumps(CHANGED).encode(), created_at=NOW - HOUR,
    )  # fmt: skip
    old.add("auth_claims", hash=digest("slt:ok/si:scout/used"), kind="slt", created_at=NOW - HOUR)
    old.add("webhook_events", event_id="accounts:evt_moved", source="accounts", received_at=NOW - HOUR)

    # A recording that was never stored, on the old ring-media's disk.
    with open(f"{FOLDER}/media/recordings/{failed}.wav", "wb") as file:
        file.write(b"RIFF, a sound that was never stored")

    # One question for both databases, asked without ring-move-data: how many rows, and which links and file names.
    tables = [name for (name,) in old.db.execute("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")]
    question = " UNION ALL ".join([
        *(f"SELECT '{table}: ' || count(*) FROM {table}" for table in tables),
        *(f"SELECT '{table}.{column}: ' || {column} FROM {table} WHERE {column} IS NOT NULL" for table, column in UNCHANGED),
    ])  # fmt: skip
    answer = sorted(line for (line,) in old.db.execute(question))
    empty = [line for line in answer if line.endswith(": 0")]
    assert len(tables) == 26 and not empty, f"nothing in the made-up database for {empty}"
    old.db.commit()
    old.db.close()
    with open(f"{FOLDER}/same.sql", "w") as file:
        file.write(question + ";\n")
    with open(f"{FOLDER}/same.txt", "w") as file:
        file.writelines(line + "\n" for line in answer)
    with open(f"{FOLDER}/made.json", "w") as file:
        json.dump({**old.made, "now": NOW}, file)
    print("made a database with every kind of record")


# ---- reading it through the API -----------------------------------------------------------------

M = {}


def token(name):
    return M["device"][name]["token"]


def everybody(call):
    return sorted(p["account"]["id"] for p in call["participants"])


def ids(answer, field="ringid"):
    return [one[field] for one in answer.json["items"]]


def named(*names):
    return [M[name] for name in names]


def stored(key):
    return fetch(f"{S3_BUCKET_URL}/{key}")


def sign_ins():
    me = ring("GET", "/v1/me", token("Ada's phone"))
    status("a sign-in from before the move works", me, 200)
    account = me.json["account"]
    check("with its name", (account["id"], account["display_name"]) == ("c:ada", "Ada Ö. 🌸"), account)
    check("and its photo, at Accounts' address now", account["pfp_url"] == f"{ACCOUNTS}/v1/photos/ada.png?v=2", account)
    for name in ("Ada's laptop", "Bob's phone", "Cara's laptop", "Eve's browser", "Scout's server"):
        status(f"{name} too", ring("GET", "/v1/me", token(name)), 200)
    for name in ("Ada's old tablet", "Ada's oldest phone", "Gone's phone"):
        status(f"{name} stays signed out", ring("GET", "/v1/me", token(name)), 401)
    devices = ring("GET", "/v1/devices", token("Ada's phone")).json["items"]
    seen = {(d["name"], d["app"], d["platform"]) for d in devices}
    wanted = {("Ada's phone", "Ring", "ios"), ("Ada's laptop", "Ring", "macos"), ("Desk", 'A "desk"', None)}
    check("Ada's devices", seen == wanted, seen)
    phone = next((d for d in devices if d["name"] == "Ada's phone"), {})
    check("her phone still gets pushes", sorted(p["kind"] for p in phone.get("push", [])) == ["apns", "apns_voip"], phone)
    used = ring("POST", "/v1/auth/silicon", body={"slt": "ok/si:scout/used"})
    status("a sign-in token used before the move stays used", used, 409)


def calls():
    ada = ring("GET", "/v1/calls", token("Ada's phone"))
    status("Ada's calls", ada, 200)
    wanted = named("missed", "declined", "thrown", "group", "restored", "early", "with gone")
    check("all of them, newest first", ids(ada) == wanted, ids(ada))
    first = ring("GET", "/v1/calls", token("Ada's phone"), query="?limit=2")
    second = ring("GET", "/v1/calls", token("Ada's phone"), query=f"?limit=2&cursor={first.json['next_cursor']}")
    check("in pages too", ids(first) + ids(second) == ids(ada)[:4], ids(first) + ids(second))
    group = ring("GET", "/v1/calls/{ringid}", token("Bob's phone"), ringid=M["group"])
    status("a call of four", group, 200)
    call = group.json
    check("everybody is on it", everybody(call) == ["c:ada", "c:bob", "c:cara", "si:scout"], everybody(call))
    facts = (call["state"], call["end_reason"], call["direction"], call["video"], call["recording"])
    check("it is as it was", facts == ("ended", "completed", "incoming", True, {"status": "ready", "duration_ms": 61000}), facts)
    began = M["now"] - 2 * DAY
    times = (call["created_at"], call["answered_at"], call["ended_at"])
    check("at the same times", times == (stamp(began), stamp(began + 4000), stamp(began + 65_000)), times)
    scout = next(p for p in call["participants"] if p["account"]["id"] == "si:scout")
    check("the silicon had its voice", scout["representative"] == {"status": "ended", "voice": "stone"}, scout)
    invited = sorted((i["from"]["id"], i["to"]["id"], i["reason"]) for i in call["invitations"])
    wanted = [("c:ada", "c:bob", None), ("c:ada", "si:scout", "The garden"), ("c:bob", "c:cara", None)]
    check("who invited whom", invited == wanted, invited)
    status("a stranger can't see it", ring("GET", "/v1/calls/{ringid}", token("Eve's browser"), ringid=M["group"]), 403, 404)
    recent = ring("GET", "/v1/people/recent", token("Cara's laptop"))
    check("recent people", {"c:ada", "c:bob", "si:scout"} <= {p["account"]["id"] for p in recent.json["items"]}, recent)


def words():
    def lines(who):
        page = ring("GET", "/v1/calls/{ringid}/transcript", token(who), ringid=M["group"])
        status(f"the transcript for {who}", page, 200)
        return page.json["items"]

    bob, scout = lines("Bob's phone"), lines("Scout's server")
    said = [(e["actor"]["id"], e["text"]) for e in bob if e["kind"] == "speech"]
    check("every word is there", said == [("c:ada", HELLO), ("c:cara", QUOTED), ("si:scout", "They bloom in June.")], said)
    check("in order", [e["seq"] for e in bob] == [1, 2, 3, 4, 5, 6, 7, 10, 11, 12], bob)
    check("with what belongs to a line", bob[1]["data"] == {"after_ms": 4000} and bob[5]["data"] == {"segment_id": "s1"}, bob)
    check("a silicon's thoughts are only its own", [e["seq"] for e in scout] == list(range(1, 13)), scout)
    asked = ring("GET", "/v1/calls/{ringid}/delegations", token("Scout's server"), ringid=M["group"])
    one = asked.json["items"][0] if ids(asked, "delegation_id") == [M["question"]] else None
    if check("the question that was asked", one, asked):
        check("is answered", (one["status"], [r["text"] for r in one["replies"]]) == ("closed", ["In June."]), one)
        check("with what was said before it", [e["text"] for e in one["context"]] == [HELLO], one)


def sound():
    for name, who in (("group", "Ada's phone"), ("early", "Bob's phone"), ("restored", "Scout's server"), ("liam and cara", "Cara's laptop")):
        recording = ring("GET", "/v1/calls/{ringid}/recording", token(who), headers=OPUS, ringid=M[name])
        url = (recording.json or {}).get("url")
        if check(f"the recording of '{name}' is ready", url and recording.json["status"] == "ready", recording):
            check("and plays", fetch(url) == (200, f"the sound of {name}".encode()), url.split("?")[0])
    failed = ring("GET", "/v1/calls/{ringid}/recording", token("Cara's laptop"), headers=OPUS, ringid=M["failed"])
    check("a recording that failed stays failed", failed.json.get("status") == "failed", failed)
    kept = stored(f"{PREFIX}kept/recordings/{M['failed']}.wav")
    check("its sound from the old disk is kept", kept == (200, b"RIFF, a sound that was never stored"), kept)


def voicemails():
    inbox = ring("GET", "/v1/voicemails", token("Ada's phone"))
    status("Ada's voicemails", inbox, 200)
    check("without the one she threw away", ids(inbox, "voicemail_id") == named("message", "spoken"), inbox)
    unread = ring("GET", "/v1/voicemails", token("Ada's phone"), query="?unread=true")
    check("one is new", ids(unread, "voicemail_id") == named("message"), unread)
    for name, words in (("message", "Call me back."), ("spoken", "The roses bloom.")):
        one = ring("GET", "/v1/voicemails/{id}", token("Ada's phone"), headers=OPUS, id=M[name])
        status(f"open the {name} one", one, 200)
        check("its words", one.json.get("transcript") == words, one)
        url = one.json.get("audio_url")
        check("its sound plays", url and fetch(url) == (200, f"the sound of {name}".encode()), one)
    gone = ring("GET", "/v1/voicemails/{id}", token("Ada's phone"), id=M["thrown away"])
    status("the one she threw away", gone, 404)


def preferences():
    ada = ring("GET", "/v1/settings", token("Ada's laptop")).json
    check("Ada's settings", ada == {
        "voice": "willow", "representative": {"default_context": "", "context_mode": "overwrite", "context_required": False},
        "voicemail": {"enabled": True, "greetings": {"busy": "Busy 🌸", "declined": None, "missed": "Leave a word."}}, "revision": 7,
    }, ada)  # fmt: skip
    scout = ring("GET", "/v1/settings", token("Scout's server")).json
    wanted = {"default_context": CONTEXT, "context_mode": "append", "context_required": True}
    check("the silicon's context", (scout["representative"], scout["voice"], scout["revision"]) == (wanted, "stone", 4), scout)
    cara = ring("GET", "/v1/settings", token("Cara's laptop")).json
    check("Cara's voicemail stays off", cara["voicemail"]["enabled"] is False, cara)
    blocked = ring("GET", "/v1/blocks", token("Bob's phone"))
    check("Eve is still blocked", ids(blocked, "id") == ["c:eve"], blocked)
    check("and Bob does not see her call", M["hidden"] not in ids(ring("GET", "/v1/calls", token("Bob's phone"))))
    check("but she does", ids(ring("GET", "/v1/calls", token("Eve's browser"))) == named("hidden"))
    same = ring("PATCH", "/v1/settings", token("Ada's phone"), CHANGE, headers={"Idempotency-Key": "moved-key-0001"})
    check("a request from before the move gets its old answer", (same.status, same.json) == (200, CHANGED), same)
    again = accounts_event(
        "account.id_changed", event_id="evt_moved",
        data={"uuid": M["uuid"]["c:cara"], "membership_id": "ring:x", "kind": "carbon", "old_id": "c:cara", "new_id": "c:carla"},
    )  # fmt: skip
    status("an event Accounts sent before the move", again, 200, 204)
    time.sleep(1)
    check("does not happen again", ring("GET", "/v1/me", token("Cara's laptop")).json["account"]["id"] == "c:cara")


def deletions():
    gone = ring("GET", "/v1/calls/{ringid}", token("Ada's phone"), ringid=M["with gone"])
    check("a call with somebody who left Ring", everybody(gone.json) == ["c:ada", "c:gone"], gone)
    out = until(lambda: ring("GET", "/v1/me", token("Liam's phone")).status == 401, 90)
    check("a deletion that was waiting goes on: Liam is signed out", out)
    own = f"{PREFIX}calls/{M['liam alone']}.m4a", f"{PREFIX}voicemail/{M['message for liam']}.m4a", M["unneeded"]
    for key in own:
        check(f"{key.removeprefix(PREFIX).split('/')[0]}: a file nobody needs is deleted", until(lambda: stored(key)[0] == 404, 90), key)
    both = ring("GET", "/v1/calls/{ringid}", token("Cara's laptop"), ringid=M["liam and cara"])
    check("Cara keeps her call with him", everybody(both.json) == ["c:cara", "c:liam"], both)
    check("a file that is to stay for a week stays", stored(M["kept a week"])[0] == 200)


def silicon():
    notifications = ring("GET", "/v1/notifications", token("Scout's server"))
    check("the silicon is told through Ting", notifications.json["ting"]["enabled"] is True, notifications)
    tings = lambda: control(8091)["tings"]  # noqa: E731
    sent = lambda key: [t for t in tings() if t.get("key") == key]  # noqa: E731
    check("a ting that was waiting is sent", until(lambda: sent("moved:pending"), 30), tings())
    check("and what it says", (sent("moved:pending") or [{}])[0].get("data") == OUTBOX, sent("moved:pending"))
    back = lambda: [t for t in tings() if t["type"] == "ring.recordingUpdated" and M["restored"] in str(t)]  # noqa: E731
    check("a recording asked for before the move is reported", until(back, 90), tings())
    on = ring("POST", "/v1/notifications", token("Scout's server"), {"enabled": True})
    status("its saved sign-in still opens and is renewed", on, 200)
    accounts = control(8090)
    check("at Accounts, once", accounts["refreshes"] == 1 and accounts["refresh_reuse"] == 0, accounts)
    listed = ring("GET", "/v1/context/approvals", token("Scout's server"))
    check("its approval", ids(listed, "approval_id") == named("approval"), listed)
    ask = {"to": "c:eve", "context": "Ask about June.", "approval_id": M["approval"]}
    made = ring("POST", "/v1/calls", token("Scout's server"), ask)
    status("which it can use for a new call", made, 201)
    if made.status == 201:
        left = ring("POST", "/v1/calls/{ringid}/leave", token("Scout's server"), {}, ringid=made.json["call"]["ringid"])
        status("the new call ends", left, 200)
    made = ring("POST", "/v1/calls", token("Ada's phone"), {"to": "si:idle"})
    status("a silicon whose old call was never given back can be called", made, 201)
    made = ring("POST", "/v1/calls", token("Bob's phone"), {"to": "si:scout"})
    status("somebody calls the silicon", made, 201)
    rings = lambda: [t for t in tings() if t["type"] == "ring.callIncoming" and made.json["call"]["ringid"] in str(t)]  # noqa: E731
    check("it hears of it", made.status == 201 and until(rings, 30), tings()[-2:])
    check("nothing old was sent twice", len(sent("moved:pending")) == 1 and not sent("moved:delivered") and len(back()) == 1, tings())


def read():
    with open(f"{FOLDER}/made.json") as file:
        M.update(json.load(file))
    for part in (sign_ins, calls, words, sound, voicemails, preferences, deletions, silicon):
        print(f"- {part.__name__.replace('_', ' ')}", flush=True)
        try:
            part()
        except Exception:  # noqa: BLE001 - go on with the next part and show this one
            check(f"{part.__name__} runs to its end", False, traceback.format_exc()[-700:])
    print(f"\n{len(PASSED)} checks passed, {len(FAILED)} failed")
    for what in FAILED:
        print(f"  failed: {what}")
    sys.exit(bool(FAILED) or not PASSED)


if __name__ == "__main__":
    {"make": make, "read": read}[sys.argv[1]]()
