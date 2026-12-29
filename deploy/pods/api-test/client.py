"""What the test needs to talk to Ring: requests that go to the copies in turn, a WebSocket, a pretend media worker,
and signed webhooks. Standard library only."""

import base64
import hashlib
import hmac
import http.client
import json
import os
import socket
import struct
import threading
import time
import urllib.error
import urllib.request
from urllib.parse import urlsplit

COPIES = os.environ.get("RING_COPIES", "http://ring-1:8080").split(",")
INTERNAL = os.environ.get("RING_INTERNAL_COPIES", "http://ring-1:8081").split(",")
IN_TURN = list(range(len(COPIES)))  # the copies that get requests when a test does not name one
STAND_INS = os.environ.get("STAND_INS_HOST", "stand-ins")
MEDIA_SECRET = os.environ["RING_MEDIA_SECRET"]
LIVEKIT_KEY = os.environ["RING_LIVEKIT_API_KEY"]
LIVEKIT_SECRET = os.environ["RING_LIVEKIT_API_SECRET"]
ACCOUNTS_WEBHOOK_SECRET = os.environ["RING_ACCOUNTS_WEBHOOK_SECRET"]
S3_BUCKET_URL = os.environ.get("S3_BUCKET_URL", "http://s3:9090/ring-test")

HITS = {}  # (method, route) -> set of status codes seen
_turn = 0
_lock = threading.Lock()


class Answer:
    def __init__(self, status, headers, data):
        self.status, self.headers, self.data = status, headers, data
        try:
            self.json = json.loads(data) if data else None
        except ValueError:
            self.json = None

    @property
    def code(self):
        error = (self.json or {}).get("error") if isinstance(self.json, dict) else None
        return error.get("code") if isinstance(error, dict) else None

    def __repr__(self):
        return f"{self.status} {self.data[:300]!r}"


def send(method, url, body=None, headers=None, timeout=30):
    parts = urlsplit(url)
    data = body if isinstance(body, (bytes, type(None))) else json.dumps(body).encode()
    headers = dict(headers or {})
    if data is not None:
        headers.setdefault("Content-Type", "application/json")
    connection = http.client.HTTPConnection(parts.hostname, parts.port or 80, timeout=timeout)
    try:
        connection.request(method, parts.path + (f"?{parts.query}" if parts.query else ""), data, headers)
        response = connection.getresponse()
        return Answer(response.status, response.headers, response.read())
    finally:
        connection.close()


def ring(method, route, who=None, body=None, query="", copy=None, headers=None, **ids):
    """One API request. Without `copy`, the copies take turns, so nothing may depend on which one answers."""
    global _turn
    with _lock:
        _turn += 1
        base = COPIES[IN_TURN[_turn % len(IN_TURN)] if copy is None else copy % len(COPIES)]
    path = route
    for name, value in ids.items():
        path = path.replace("{" + name + "}", str(value))
    headers = dict(headers or {})
    if who is not None:
        headers["Authorization"] = f"Bearer {who.token if hasattr(who, 'token') else who}"
    answer = send(method, base + path + query, body, headers)
    with _lock:
        HITS.setdefault((method, route), set()).add(answer.status)
    return answer


def control(port, change=None):
    return send("GET" if change is None else "POST", f"http://{STAND_INS}:{port}/control", change).json


def at_once(*jobs):
    """Runs the jobs at the same moment and returns their results in order."""
    results = [None] * len(jobs)
    gate = threading.Barrier(len(jobs))

    def run(i, job):
        gate.wait()
        try:
            results[i] = job()
        except Exception as error:  # noqa: BLE001 - the test shows it
            results[i] = error

    threads = [threading.Thread(target=run, args=(i, job)) for i, job in enumerate(jobs)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    return results


class Socket:
    """A small WebSocket client that keeps every message it receives."""

    def __init__(self, url, token, headers=None):
        parts = urlsplit(url)
        self.raw = socket.create_connection((parts.hostname, parts.port), timeout=10)
        key = base64.b64encode(os.urandom(16)).decode()
        lines = [
            f"GET {parts.path} HTTP/1.1", f"Host: {parts.netloc}", "Upgrade: websocket", "Connection: Upgrade",
            f"Sec-WebSocket-Key: {key}", "Sec-WebSocket-Version: 13",
            *([f"Authorization: Bearer {token}"] if token else []), *(f"{k}: {v}" for k, v in (headers or {}).items()), "", "",
        ]  # fmt: skip
        self.raw.sendall("\r\n".join(lines).encode())
        self.file = self.raw.makefile("rb")
        self.status = int(self.file.readline().split()[1])
        while self.file.readline().strip():
            pass
        self.messages, self.closed = [], None
        self.changed = threading.Condition()
        self.writing = threading.Lock()
        if self.status == 101:
            self.raw.settimeout(None)
            threading.Thread(target=self._read, daemon=True).start()

    def _frame(self, opcode, data):
        mask = os.urandom(4)
        size = len(data)
        head = bytes([0x80 | opcode])
        if size < 126:
            head += bytes([0x80 | size])
        elif size < 65536:
            head += bytes([0x80 | 126]) + struct.pack(">H", size)
        else:
            head += bytes([0x80 | 127]) + struct.pack(">Q", size)
        with self.writing:
            self.raw.sendall(head + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(data)))

    def send(self, message):
        self._frame(1, json.dumps(message).encode())

    def _read(self):
        try:
            while True:
                first, second = self.file.read(2)
                size = second & 127
                if size == 126:
                    size = struct.unpack(">H", self.file.read(2))[0]
                elif size == 127:
                    size = struct.unpack(">Q", self.file.read(8))[0]
                data = self.file.read(size)
                if first & 15 == 9:
                    self._frame(10, data)
                elif first & 15 == 8:
                    self._end(struct.unpack(">H", data[:2])[0] if len(data) >= 2 else 1005)
                    return
                elif first & 15 == 1:
                    message = json.loads(data)
                    with self.changed:
                        self.messages.append(message)
                        self.changed.notify_all()
                    self.received(message)
        except (OSError, ValueError, struct.error):
            self._end(1006)

    def _end(self, code):
        with self.changed:
            self.closed = self.closed or code
            self.changed.notify_all()

    def received(self, message):
        pass

    def wait(self, kind, where=lambda m: True, timeout=5):
        """The first message of this kind that fits, or None when none comes in time."""
        until = time.monotonic() + timeout
        with self.changed:
            while True:
                for message in self.messages:
                    if message.get("type") == kind and where(message):
                        return message
                left = until - time.monotonic()
                if left <= 0 or self.closed:
                    return None
                self.changed.wait(left)

    def wait_closed(self, timeout=5):
        until = time.monotonic() + timeout
        with self.changed:
            while not self.closed and time.monotonic() < until:
                self.changed.wait(0.1)
        return self.closed

    def count(self, kind, where=lambda m: True):
        with self.changed:
            return sum(m.get("type") == kind and where(m) for m in self.messages)

    def close(self):
        try:
            self._frame(8, struct.pack(">H", 1000))
            self.raw.close()
        except OSError:
            pass


class Media(Socket):
    """Pretends to be one ring-media worker: it says what a real one would say, without any sound."""

    def __init__(self, copy, name, calls=()):
        self.name = name
        super().__init__(INTERNAL[copy % len(INTERNAL)] + "/internal/media", MEDIA_SECRET)
        self.send({
            "type": "hello", "version": "test", "worker_id": name, "draining": False, "active_rings": list(calls),
            "silicon_video": True, "stores_opus": True,
        })  # fmt: skip

    def received(self, message):
        kind = message["type"]
        if kind == "representative.start":
            self.send({
                "type": "representative.status", "ringid": message["ringid"],
                "silicon_uuid": message["silicon"]["uuid"], "status": "live", "error": None,
            })  # fmt: skip
        elif kind == "representative.message":
            self.send({"type": "message.delivered", "ringid": message["ringid"], "message_id": message["message_id"]})
        elif kind == "recorder.stop":
            start = next((m for m in self.messages if m["type"] == "recorder.start" and m["ringid"] == message["ringid"]), None)
            if start:
                store(start["s3_key"], b"recorded sound")
                self.send({
                    "type": "recording.finished", "ringid": message["ringid"], "s3_key": start["s3_key"],
                    "duration_ms": 4200, "error": None,
                })  # fmt: skip
        elif kind == "audio.convert":
            store(message["to_key"], b"the same as WAV", "audio/wav")
            self.send({"type": "audio.converted", "to_key": message["to_key"], "error": None})
        elif kind == "voicemail.synthesize":
            store(message["s3_key"], b"spoken voicemail")
            self.finish_voicemail(message, None)

    def finish_voicemail(self, message, transcript):
        self.send({
            "type": "voicemail.finished", "voicemail_id": message["voicemail_id"], "s3_key": message["s3_key"],
            "duration_ms": 2100, "transcript": transcript, "error": None,
        })  # fmt: skip


def store(key, data, kind="audio/mp4"):
    request = urllib.request.Request(f"{S3_BUCKET_URL}/{key}", data, {"Content-Type": kind}, method="PUT")
    urllib.request.urlopen(request, timeout=10).read()


def fetch(url):
    try:
        with urllib.request.urlopen(url, timeout=10) as answer:
            return answer.status, answer.read()
    except urllib.error.HTTPError as error:
        return error.code, error.read()


def b64(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def livekit_event(kind, room, identity, copy=0, event_id=None, secret=LIVEKIT_SECRET, base=None):
    """LiveKit's webhook, signed like the real one."""
    body = json.dumps({
        "event": kind, "id": event_id or f"EV_{time.time_ns()}", "createdAt": str(int(time.time())),
        "room": {"name": room, "sid": f"RM_{room}"}, "participant": {"identity": identity, "sid": f"PA_{identity}"},
    }).encode()  # fmt: skip
    now = int(time.time())
    claims = {
        "iss": LIVEKIT_KEY, "nbf": now - 5, "exp": now + 300,
        "sha256": base64.b64encode(hashlib.sha256(body).digest()).decode(),
    }  # fmt: skip
    head = b64(b'{"alg":"HS256","typ":"JWT"}') + "." + b64(json.dumps(claims).encode())
    token = head + "." + b64(hmac.new(secret.encode(), head.encode(), hashlib.sha256).digest())
    url = (base or INTERNAL[copy % len(INTERNAL)]) + "/internal/livekit/webhook"
    return send("POST", url, body, {"Authorization": token, "Content-Type": "application/webhook+json"})


def joins(room, identity):
    """A device's sound arrives in the room."""
    control(8092, {"join": [room, identity]})
    return livekit_event("participant_joined", room, identity)


def accounts_event(kind, data, event_id=None, secret=ACCOUNTS_WEBHOOK_SECRET, copy=None):
    moment = time.time()  # to the millisecond: whoever signed in after it stays signed in
    body = json.dumps({
        "event_id": event_id or f"evt_{time.time_ns()}", "type": kind, "app_id": "ring", "silicon": None,
        "occurred_at": time.strftime("%Y-%m-%dT%H:%M:%S.", time.gmtime(moment)) + f"{int(moment * 1000) % 1000:03}Z", "data": data,
    }).encode()  # fmt: skip
    now = str(int(time.time()))
    signature = hmac.new(secret.encode(), now.encode() + b"." + body, hashlib.sha256).hexdigest()
    headers = {"X-Accounts-Timestamp": now, "X-Accounts-Signature": f"v1={signature}"}
    return ring("POST", "/v1/accounts/webhook", body=body, headers=headers, copy=copy)
