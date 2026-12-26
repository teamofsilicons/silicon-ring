"""Stand-ins for the services Ring talks to: Accounts (8090), Ting (8091) and LiveKit's room API (8092).

They answer like the real ones, but everything stays on the test's own network. The test looks at them, and changes
them, through /control on each port:

  GET  /control            what was received (sign-ins, repeated refresh tokens, tings, rooms)
  POST /control            {"join": [room, identity]}, {"leave": [room, identity]}, {"down": true} (answer 503),
                           {"slow": seconds}, {"lose_answers": 1} (renew a sign-in, but never answer),
                           {"end": uuid or sign-in number}, {"interface": account id} (answers with its token)

A refresh token used twice ends the sign-in and is counted, exactly like the real Accounts."""

import base64
import hashlib
import json
import os
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, unquote, urlsplit

import ed25519

ISSUER = os.environ.get("STAND_IN_ISSUER", "http://stand-ins:8090")
APP = "ring"
SEED = hashlib.sha256(b"ring api test").digest()
LOCK = threading.RLock()


def uuid_of(account_id):
    """The same id always has the same uuid; it does not say what kind of account it is."""
    digest = hashlib.sha256(account_id.encode()).hexdigest()[:32]
    return f"{digest[:8]}-{digest[8:12]}-{digest[12:16]}-{digest[16:20]}-{digest[20:]}"


def b64(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def stamp(seconds):
    return time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime(seconds))


class State:
    def __init__(self):
        self.accounts = {}  # uuid -> id
        self.families = {}  # sign-in number -> {"uuid", "live", "refresh", "used"}
        self.used_codes = set()
        self.refresh_reuse = 0
        self.refreshes = 0
        self.refresh_repeats = 0
        self.lose_answers = 0
        self.introspections = 0
        self.tings = []
        self.subscriptions = {}
        self.rooms = {}
        self.removed = []
        self.down = {8090: False, 8091: False, 8092: False}
        self.slow = {8090: 0, 8091: 0, 8092: 0}

    def account(self, account_id):
        uuid = uuid_of(account_id)
        self.accounts[uuid] = account_id
        return uuid


S = State()


def account_json(uuid):
    account_id = S.accounts[uuid]
    kind = "silicon" if account_id.startswith("si:") else "carbon"
    return {
        "uuid": uuid,
        "membership_id": f"{APP}:{uuid}",
        "kind": kind,
        "id": account_id,
        "display_name": account_id.split(":", 1)[1].title(),
        "pfp_url": f"{ISSUER}/pfp/{uuid}",
        "status": "active",
        "version": 1,
    }


def access_token(uuid, family):
    now = int(time.time())
    header = {"alg": "EdDSA", "typ": "JWT", "kid": "test-key"}
    claims = {
        "iss": ISSUER, "aud": APP, "sub": uuid, "iat": now, "nbf": now, "exp": now + 900,
        "jti": f"{family}-{time.time_ns()}", "client_id": APP, "token_type": "access_token",
        "kind": account_json(uuid)["kind"], "id": S.accounts[uuid], "scope": "profile",
        "mid": f"{APP}:{uuid}", "fid": family,
    }  # fmt: skip
    head = b64(json.dumps(header).encode()) + "." + b64(json.dumps(claims).encode())
    return head + "." + b64(ed25519.sign(SEED, head.encode()))


def tokens(family):
    f = S.families[family]
    f["refresh"] = f"srt_{family}_{f['count']}"
    f["count"] += 1
    return {
        "access_token": access_token(f["uuid"], family),
        "token_type": "Bearer",
        "expires_in": 900,
        "access_token_expires_at": stamp(time.time() + 900),
        "refresh_token": f["refresh"],
        "refresh_token_expires_at": stamp(time.time() + 30 * 86400),
        "scope": "profile",
        "membership_id": f"{APP}:{f['uuid']}",
        "account": account_json(f["uuid"]),
    }


def new_family(uuid):
    family = str(len(S.families) + 1)
    S.families[family] = {"uuid": uuid, "live": True, "refresh": None, "count": 1}
    return family


def family_of(token):
    if token.startswith("srt_"):
        return token.split("_")[1] if token.count("_") == 2 else None
    try:
        body = token.split(".")[1]
        return json.loads(base64.urlsafe_b64decode(body + "=" * (-len(body) % 4)))["fid"]
    except (IndexError, ValueError, KeyError):
        return None


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def answer(self, status, body=None, kind="application/json"):
        data = body if isinstance(body, bytes) else b"" if body is None else json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def refuse(self, status, code):
        self.answer(status, {"error": {"code": code, "message": f"Stand-in: {code}.", "hint": None}})

    def do_GET(self):
        self.handle_request(b"")

    def do_POST(self):
        self.handle_request(self.rfile.read(int(self.headers.get("Content-Length") or 0)))

    do_PUT = do_PATCH = do_DELETE = do_POST

    def handle_request(self, body):
        port = self.server.server_address[1]
        path = unquote(urlsplit(self.path).path)
        if path == "/control":
            return self.control(port, body)
        if S.slow[port]:
            time.sleep(S.slow[port])
        if S.down[port]:
            return self.refuse(503, "unavailable")
        with LOCK:
            {8090: self.accounts, 8091: self.ting, 8092: self.livekit}[port](path, body)

    def control(self, port, body):
        with LOCK:
            if self.command == "POST":
                change = json.loads(body)
                if "join" in change:
                    room, identity = change["join"]
                    S.rooms.setdefault(room, {})[identity] = int(time.time())
                if "leave" in change:
                    room, identity = change["leave"]
                    S.rooms.get(room, {}).pop(identity, None)
                if "interface" in change:  # somebody signs in to an app that shows Ring
                    uuid = S.account(change["interface"])
                    family = new_family(uuid)
                    return self.answer(200, {"token": access_token(uuid, family), "sign_in": family, "uuid": uuid})
                if "end" in change:  # one sign-in by its number, or all of an account by its uuid
                    for number, family in S.families.items():
                        if change["end"] in (number, family["uuid"]):
                            family["live"] = False
                S.down[port] = change.get("down", S.down[port])
                S.slow[port] = change.get("slow", S.slow[port])
                S.lose_answers = change.get("lose_answers", S.lose_answers)
            self.answer(200, {
                "refresh_reuse": S.refresh_reuse, "refreshes": S.refreshes, "refresh_repeats": S.refresh_repeats,
                "introspections": S.introspections,
                "tings": S.tings, "subscriptions": S.subscriptions, "rooms": S.rooms, "removed": S.removed,
                "live_sign_ins": sum(f["live"] for f in S.families.values()),
            })  # fmt: skip

    # ---- Accounts ---------------------------------------------------------------------------

    def accounts(self, path, body):
        if path == "/.well-known/openid-configuration":
            return self.answer(200, {
                "issuer": ISSUER, "authorization_endpoint": f"{ISSUER}/authorize",
                "token_endpoint": f"{ISSUER}/v1/oauth/token", "jwks_uri": f"{ISSUER}/.well-known/jwks.json",
                "userinfo_endpoint": f"{ISSUER}/v1/userinfo", "response_types_supported": ["code"],
                "subject_types_supported": ["public"], "id_token_signing_alg_values_supported": ["EdDSA"],
            })  # fmt: skip
        if path.endswith("jwks.json") or path.endswith("/jwks"):
            key = b64(ed25519.public_key(SEED))
            return self.answer(200, {"keys": [{
                "kty": "OKP", "crv": "Ed25519", "use": "sig", "alg": "EdDSA", "kid": "test-key", "x": key,
            }]})  # fmt: skip
        if path == "/v1/oauth/token":
            return self.token({k: v[0] for k, v in parse_qs(body.decode()).items()})
        if path in ("/v1/oauth/introspect", "/v1/oauth/revoke"):
            token = parse_qs(body.decode()).get("token", [""])[0]
            family = S.families.get(family_of(token) or "")
            if path.endswith("revoke"):
                if family:
                    family["live"] = False
                return self.answer(200, {})
            S.introspections += 1
            refresh = token.startswith("srt_")
            if not family or not family["live"] or (refresh and token != family["refresh"]):
                return self.answer(200, {"active": False})
            now = int(time.time())
            return self.answer(200, {
                "active": True, "sub": family["uuid"], "client_id": APP, "aud": APP, "iss": ISSUER,
                "token_type": "refresh_token" if refresh else "access_token", "iat": now, "exp": now + 900,
                "id": S.accounts[family["uuid"]], "kind": account_json(family["uuid"])["kind"],
            })  # fmt: skip
        if path.startswith("/v1/accounts/by-id/"):
            wanted = path.rsplit("/", 1)[1].lower()
            found = uuid_of(wanted)
            known = found in S.accounts and S.accounts[found] == wanted
            return self.answer(200, account_json(found)) if known else self.refuse(404, "account_not_found")
        if path.startswith("/v1/accounts/") or path.startswith(f"/v1/apps/{APP}/users/"):
            found = path.rsplit("/", 1)[1]
            if found not in S.accounts:
                return self.refuse(404, "account_not_found")
            return self.answer(200, {**account_json(found), "source": "test", "granted_scopes": []})
        if path.startswith("/v1/proofs/"):
            return self.answer(200, {
                "proof_id": f"prf_{time.time_ns()}", "proof_token": f"proof-{time.time_ns()}",
                "expires_at": stamp(time.time() + 300), "scopes": [],
            })  # fmt: skip
        self.refuse(404, "not_found")

    def token(self, form):
        grant = form.get("grant_type")
        if grant == "refresh_token":
            presented = form.get("refresh_token", "")
            family = family_of(presented)
            if family not in S.families or not S.families[family]["live"]:
                return self.refuse(400, "invalid_grant")
            # The same token with the same key is a repeat after a lost answer: Accounts repeats its answer.
            key = self.headers.get("Idempotency-Key")
            if key and S.families[family].get("last") == (presented, key):
                S.refresh_repeats += 1
                return self.answer(200, S.families[family]["answer"])
            if presented != S.families[family]["refresh"]:
                S.refresh_reuse += 1
                S.families[family]["live"] = False
                return self.refuse(400, "invalid_grant")
            S.refreshes += 1
            answer = tokens(family)
            S.families[family].update(last=(presented, key), answer=answer)
            if S.lose_answers:
                S.lose_answers -= 1
                self.close_connection = True
                return self.connection.close()
            return self.answer(200, answer)
        # Codes and short-lived tokens look like "ok/c:ada/1": good for that account, once.
        presented = form.get("code") or form.get("slt") or ""
        parts = presented.split("/")
        if len(parts) != 3 or parts[0] != "ok" or presented in S.used_codes:
            return self.refuse(400, "invalid_grant")
        S.used_codes.add(presented)
        self.answer(200, tokens(new_family(S.account(parts[1]))))

    # ---- Ting -------------------------------------------------------------------------------

    def ting(self, path, body):
        if not (self.headers.get("Authorization") or "").startswith("Bearer proof-"):
            return self.refuse(401, "unauthenticated")
        data = json.loads(body or b"{}")
        if path == "/v1/tings":
            S.tings.append(data)
            return self.answer(201, {"id": f"ting_{len(S.tings)}"})
        if path == "/v1/subscriptions":
            number = f"sub_{len(S.subscriptions) + 1}"
            S.subscriptions[number] = data.get("for")
            return self.answer(201, {"id": number})
        if path == "/v1/subscriptions/revoke":
            S.subscriptions.pop(data.get("id"), None)
            return self.answer(200, {})
        self.refuse(404, "not_found")

    # ---- LiveKit's room API (Twirp with protobuf) -------------------------------------------

    def livekit(self, path, body):
        if not (self.headers.get("Authorization") or "").startswith("Bearer "):
            return self.answer(401, {"code": "unauthenticated", "msg": "no token"})
        call = path.rsplit("/", 1)[-1]
        fields = read_strings(body)
        room = fields.get(1, "")
        out = b""
        if call == "CreateRoom":
            S.rooms.setdefault(room, {})
            out = text_field(1, f"RM_{room}") + text_field(2, room)
        elif call == "DeleteRoom":
            S.rooms.pop(room, None)
        elif call == "ListParticipants":
            for identity, joined in S.rooms.get(room, {}).items():
                person = text_field(1, f"PA_{identity}") + text_field(2, identity) + number_field(3, 2)
                out += bytes_field(1, person + number_field(6, joined))
        elif call == "RemoveParticipant":
            S.rooms.get(room, {}).pop(fields.get(2, ""), None)
            S.removed.append([room, fields.get(2, "")])
        self.answer(200, out, "application/protobuf")


def varint(n):
    out = bytearray()
    while n > 127:
        out.append(n & 127 | 128)
        n >>= 7
    return bytes(out + bytes([n]))


def bytes_field(number, data):
    return varint(number << 3 | 2) + varint(len(data)) + data


def text_field(number, text):
    return bytes_field(number, text.encode())


def number_field(number, value):
    return varint(number << 3) + varint(value)


def read_strings(data):
    """The text fields of a protobuf message; other kinds of field are skipped."""
    out, at = {}, 0

    def number():
        nonlocal at
        value = shift = 0
        while True:
            byte = data[at]
            at += 1
            value |= (byte & 127) << shift
            shift += 7
            if byte < 128:
                return value

    while at < len(data):
        tag = number()
        if tag & 7 == 0:
            number()
        elif tag & 7 == 2:
            size = number()
            out[tag >> 3] = data[at : at + size].decode(errors="replace")
            at += size
        else:
            at += 8 if tag & 7 == 1 else 4
    return out


if __name__ == "__main__":
    servers = [ThreadingHTTPServer(("0.0.0.0", port), Handler) for port in (8090, 8091, 8092)]
    for server in servers[1:]:
        threading.Thread(target=server.serve_forever, daemon=True).start()
    print("stand-ins are ready", flush=True)
    servers[0].serve_forever()
