"""Calls every address of Ring's API at least once, against two copies in turn: the normal case, without a sign-in, with
somebody else's sign-in, and with wrong input. Then what only shows with several copies: live events, two devices
answering at once, timers, and saved sign-ins that may be used only once.

Everything Ring talks to is a stand-in (stand_ins.py), so nothing leaves the test's network. See run.sh."""

import base64
import json
import re
import sys
import time
import traceback
from urllib.parse import parse_qs, urlsplit

from client import (
    COPIES, HITS, INTERNAL, Media, Socket, accounts_event, at_once, control, fetch, joins, livekit_event, ring, send,
    store,
)  # fmt: skip

PASSED, FAILED = [], []
PUBLIC = {"/healthz", "/health", "/readyz", "/v1/meta", "/v1/interface.md", "/v1/voices"}
OWN_CHECK = {"/v1/accounts/webhook"}  # signed by Accounts instead of a sign-in
OPUS = {"X-Ring-Supports": "opus_audio"}


def check(what, ok, seen=""):
    (PASSED if ok else FAILED).append(what)
    if not ok:
        print(f"  FAILED: {what}   {str(seen)[:400]}", flush=True)
    return bool(ok)


def status(what, answer, *wanted, code=None):
    fits = answer.status in wanted and (code is None or answer.code == code)
    return check(f"{what} ({'/'.join(map(str, wanted))}{' ' + code if code else ''})", fits, answer)


def until(condition, timeout=5):
    """Waits until the condition is true; returns its last value."""
    end = time.monotonic() + timeout
    while True:
        value = condition()
        if value or time.monotonic() > end:
            return value
        time.sleep(0.1)


class Person:
    number = 0

    def __init__(self, account_id, label="test", platform=None):
        self.id = account_id
        Person.number += 1
        one_time = f"ok/{account_id}/{Person.number}"
        if account_id.startswith("si:"):
            self.sign_in = ring("POST", "/v1/auth/silicon", body={"slt": one_time, "label": label})
        else:
            self.sign_in = ring("POST", "/v1/auth/carbon", body={
                "code": one_time, "code_verifier": "v" * 50, "label": label,
                "redirect_uri": "com.teamofsilicons.ring:/auth/callback",
            })  # fmt: skip
        status(f"{account_id} signs in", self.sign_in, 200)
        self.token = self.sign_in.json["session_token"]
        self.device = self.sign_in.json["device_id"]
        self.uuid = self.sign_in.json["account"]["uuid"]
        if platform:
            ring("PUT", "/v1/devices/current", self, {"platform": platform, "app_version": "1.3.0"})

    @property
    def sound(self):
        return f"carbon:{self.uuid}:{self.device}"

    def listen(self, copy):
        socket = Socket(COPIES[copy % len(COPIES)].replace("http", "ws") + "/v1/ws", self.token)
        HITS.setdefault(("GET", "/v1/ws"), set()).add(socket.status)
        check(f"{self.id} connects to copy {copy + 1}", socket.status == 101 and socket.wait("ready"), socket.status)
        return socket


class World:
    pass


W = World()


def health():
    for copy in range(len(COPIES)):
        for path in ("/healthz", "/health", "/readyz"):
            answer = ring("GET", path, copy=copy)
            status(f"copy {copy + 1} {path}", answer, 200)
            check(f"copy {copy + 1} {path} answers plain ok without version", answer.json == {"status": "ok"}, answer.json)
        for path in ("/internal/media", "/internal/livekit/webhook"):
            answer = send("POST" if "webhook" in path else "GET", COPIES[copy] + path)
            status(f"{path} is not on the public port of copy {copy + 1}", answer, 404)
    meta = ring("GET", "/v1/meta")
    status("meta", meta, 200)
    check("meta names the app", meta.json.get("app_id") == "ring", meta)
    status("the Interface guide", ring("GET", "/v1/interface.md"), 200)
    status("an unknown address", send("GET", COPIES[0] + "/v1/nothing"), 404, code="not_found")


def sign_in():
    W.ada, W.ada2 = Person("c:ada", "Ada's phone", "ios"), Person("c:ada", "Ada's laptop", "macos")
    W.bob, W.bob2 = Person("c:bob", "Bob's phone", "android"), Person("c:bob", "Bob's laptop", "windows")
    W.eve = Person("c:eve", "Eve's phone", "ios")
    W.scout, W.helper = Person("si:scout", "server"), Person("si:helper", "server")
    status("a wrong code", ring("POST", "/v1/auth/carbon", body={
        "code": "wrong", "code_verifier": "v" * 50, "redirect_uri": "com.teamofsilicons.ring:/auth/callback",
    }), 400, 401)  # fmt: skip
    status("a sign-in that may not come back here", ring("POST", "/v1/auth/carbon", body={
        "code": "ok/c:ada/9001", "code_verifier": "v" * 50, "redirect_uri": "https://example.com/",
    }), 400)  # fmt: skip
    status("a wrong short-lived token", ring("POST", "/v1/auth/silicon", body={"slt": "wrong"}), 400, 401)
    status("an empty short-lived token", ring("POST", "/v1/auth/silicon", body={"slt": ""}), 400)
    answers = at_once(*[
        lambda copy=copy: ring("POST", "/v1/auth/silicon", copy=copy, body={"slt": "ok/si:helper/9002"})
        for copy in (0, 1)
    ])  # fmt: skip
    check("a short-lived token works once, on whichever copy", sorted(a.status == 200 for a in answers) == [False, True], answers)
    status("a carbon in the silicon door", ring("POST", "/v1/auth/silicon", body={"slt": "ok/c:mallory/9003"}), 403)


def website_sign_in():
    start = ring("GET", "/v1/auth/web/start", query="?next=/calls", copy=0)
    status("the website's sign-in starts", start, 302, 303, 307)
    cookie = (start.headers.get("Set-Cookie") or "").split(";")[0]
    state = parse_qs(urlsplit(start.headers.get("Location") or "").query).get("state", [""])[0]
    back = ring("GET", "/v1/auth/web/callback", query=f"?code=ok/c:ada/9010&state={state}", copy=1, headers={"Cookie": cookie})
    cookies = [v.split(";")[0] for k, v in back.headers.items() if k.lower() == "set-cookie"]
    session = next((c for c in cookies if c.startswith("ring_session=") and len(c) > 20), None)
    status("it comes back to the other copy", back, 302, 303, 307)
    if not check("and signs the browser in", session, back.headers):
        return
    web = {"Cookie": session}
    status("the cookie works", ring("GET", "/v1/me", headers=web), 200)
    status("a change without the website's header", ring("PATCH", "/v1/settings", body={}, headers=web), 403, code="csrf")
    status("a change with it", ring("PATCH", "/v1/settings", body={}, headers={**web, "X-Ring-Client": "web"}), 200)
    answer = ring("GET", "/v1/auth/web/callback", query="?code=ok/c:ada/9011&state=wrong", headers={"Cookie": cookie})
    signed_in = any(k.lower() == "set-cookie" and re.match(r"ring_session=\w+", v) for k, v in answer.headers.items())
    check("a wrong state signs nobody in", not signed_in, answer.headers)
    status("the website signs out", ring("DELETE", "/v1/session", headers={**web, "X-Ring-Client": "web"}, copy=0), 200, 204)
    status("and is out on the other copy", ring("GET", "/v1/me", headers=web, copy=1), 401)


def me_and_devices():
    me = ring("GET", "/v1/me", W.ada)
    status("me", me, 200)
    check("me is me", me.json["account"]["uuid"] == W.ada.uuid and me.json["device"]["device_id"] == W.ada.device, me)
    status("me with a made-up sign-in", ring("GET", "/v1/me", "rst_" + "x" * 43), 401)
    put = ring("PUT", "/v1/devices/current", W.ada, {"name": "Ada's new phone", "push": [{"kind": "fcm", "token": "t" * 40}]})
    status("a device registers", put, 200)
    seen = ring("GET", "/v1/devices", W.ada2)
    status("devices", seen, 200)
    names = {d["device_id"]: d["name"] for d in seen.json["items"]}
    check("a new name is on the other copy at once", names.get(W.ada.device) == "Ada's new phone", names)
    check("only my own devices", W.bob.device not in names, names)
    status("an unknown platform", ring("PUT", "/v1/devices/current", W.ada, {"platform": "toaster"}), 400, 422)
    status("rename a device", ring("PATCH", "/v1/devices/{device_id}", W.ada, {"name": "Laptop"}, device_id=W.ada2.device), 200)
    status("somebody else's device", ring("PATCH", "/v1/devices/{device_id}", W.eve, {"name": "x"}, device_id=W.ada2.device), 403, 404)
    status("remove somebody else's device", ring("DELETE", "/v1/devices/{device_id}", W.eve, device_id=W.ada2.device), 403, 404)
    gone = Person("c:ada", "Ada's old tablet", "ipados")
    socket = gone.listen(1)
    status("remove a device", ring("DELETE", "/v1/devices/{device_id}", W.ada, device_id=gone.device, copy=0), 204)
    check("its live connection on the other copy closes", socket.wait_closed() == 4401, socket.closed)
    status("and it is signed out there", ring("GET", "/v1/me", gone, copy=1), 401)


def people():
    for reference in ("c:bob", W.bob.uuid):
        found = ring("GET", "/v1/accounts/{reference}", W.ada, reference=reference)
        status(f"look up by {'id' if ':' in reference else 'uuid'}", found, 200)
    status("look up nobody", ring("GET", "/v1/accounts/{reference}", W.ada, reference="c:nobody"), 404)
    status("block", ring("PUT", "/v1/blocks/{reference}", W.bob, reference="c:eve"), 200, 204)
    listed = ring("GET", "/v1/blocks", W.bob)
    status("blocks", listed, 200)
    check("the block is there on the other copy", [a["id"] for a in listed.json["items"]] == ["c:eve"], listed)
    check("others don't see it", ring("GET", "/v1/blocks", W.ada).json["items"] == [])
    status("block nobody", ring("PUT", "/v1/blocks/{reference}", W.bob, reference="c:nobody"), 404)
    status("unblock", ring("DELETE", "/v1/blocks/{reference}", W.bob, reference="c:eve"), 200, 204)
    check("it is gone", ring("GET", "/v1/blocks", W.bob).json["items"] == [])


def preferences():
    status("settings", ring("GET", "/v1/settings", W.scout), 200)
    text = "Scout looks after the garden. 🌱"
    changed = ring("PATCH", "/v1/settings", W.scout, {"representative": {"default_context": text}})
    status("change settings", changed, 200)
    check("the change is on the other copy", ring("GET", "/v1/settings", W.scout).json["representative"]["default_context"] == text)
    status("a voice that does not exist", ring("PATCH", "/v1/settings", W.scout, {"voice": "kazoo"}), 400, 422)
    status("voices", ring("GET", "/v1/voices", W.scout), 200)


def two_people_call():
    a, b, a2 = W.ada.listen(0), W.bob.listen(1), W.ada2.listen(1)
    a.send({"type": "ping"})
    check("ping and pong", a.wait("pong"))
    refused = Socket(COPIES[0].replace("http", "ws") + "/v1/ws", "rst_" + "x" * 43)
    check("a live connection needs a sign-in", refused.status == 401, refused.status)

    made = ring("POST", "/v1/calls", W.ada, {"to": "c:bob"}, copy=0)
    status("a call starts", made, 201)
    call = made.json["call"]["ringid"]
    W.call = call
    check("it comes with a way to join", made.json.get("media", {}).get("token"), made)
    incoming = b.wait("call.incoming")
    check("it rings on the other copy", incoming and call in str(incoming), b.messages)
    joins(call, W.ada.sound)
    for who, name in ((W.ada, "the caller"), (W.bob, "the called")):
        seen = ring("GET", "/v1/calls/{ringid}", who, ringid=call)
        status(f"{name} sees the call", seen, 200)
    for method, route, body in (
        ("GET", "/v1/calls/{ringid}", None),
        ("POST", "/v1/calls/{ringid}/accept", {}),
        ("POST", "/v1/calls/{ringid}/decline", {}),
        ("POST", "/v1/calls/{ringid}/silence", {}),
        ("POST", "/v1/calls/{ringid}/leave", {}),
        ("POST", "/v1/calls/{ringid}/invite", {"to": "c:eve"}),
        ("POST", "/v1/calls/{ringid}/remove", {"to": "c:eve"}),
        ("POST", "/v1/calls/{ringid}/join", None),
        ("POST", "/v1/calls/{ringid}/media", {}),
        ("POST", "/v1/calls/{ringid}/standby", {}),
        ("POST", "/v1/calls/{ringid}/handoff", {"device_id": W.eve.device}),
        ("DELETE", "/v1/calls/{ringid}/handoff", None),
        ("GET", "/v1/calls/{ringid}/transcript", None),
        ("GET", "/v1/calls/{ringid}/recording", None),
        ("POST", "/v1/calls/{ringid}/recording/restore", None),
        ("GET", "/v1/calls/{ringid}/delegations", None),
    ):
        stranger_body = {"to": "c:ada"} if route.endswith(("/invite", "/remove")) else body
        stranger = ring(method, route, W.eve, stranger_body, ringid=call)
        status(f"a stranger: {method} {route}", stranger, 200 if route.endswith("/delegations") else 403, 404)
        if route.endswith("/delegations"):
            check("a stranger sees no delegations", stranger.json.get("items") == [], stranger)
        status(f"no such call: {method} {route}", ring(method, route, W.ada, body, ringid="ring_nothing"), 403, 404)
    for route, body in (("/v1/calls/{ringid}/messages", {"kind": "thinking", "text": "x"}), ("/v1/calls/{ringid}/voicemail", {"text": "x"})):
        status(f"another silicon: {route}", ring("POST", route, W.helper, body, ringid=call), 403, 404)
        status(f"a carbon: {route}", ring("POST", route, W.ada, body, ringid=call), 403)
    status("call nobody", ring("POST", "/v1/calls", W.ada, {"to": "c:nobody"}), 404)
    status("call yourself", ring("POST", "/v1/calls", W.ada, {"to": "c:ada"}), 400)
    status("a call to nothing", ring("POST", "/v1/calls", W.ada, {}), 400, 422)
    status("silence it", ring("POST", "/v1/calls/{ringid}/silence", W.bob, {}, ringid=call), 200)
    standby = ring("POST", "/v1/calls/{ringid}/standby", W.bob, {}, ringid=call)
    status("standby while ringing", standby, 200)
    sb_tok = standby.json["media"]["token"].split(".")[1]
    sb_claims = json.loads(base64.urlsafe_b64decode(sb_tok + "=="))["video"]
    check("standby token cannot hear or speak and is hidden", sb_claims.get("canSubscribe") is False and sb_claims.get("canPublish") is False and sb_claims.get("hidden") is True, sb_claims)

    answers = at_once(
        lambda: ring("POST", "/v1/calls/{ringid}/accept", W.bob, {}, copy=0, ringid=call),
        lambda: ring("POST", "/v1/calls/{ringid}/accept", W.bob2, {}, copy=1, ringid=call),
    )
    check("two devices answer at once: exactly one gets the call", sorted(x.status == 200 for x in answers) == [False, True], answers)
    bob = W.bob if answers[0].status == 200 else W.bob2
    joins(call, bob.sound)
    active = lambda m: m["data"]["call"]["ringid"] == call and m["data"]["call"]["state"] == "active"  # noqa: E731
    check("the caller hears of it", a.wait("call.updated", active), a.messages[-2:])
    recorders = until(lambda: [m for m in W.media for x in m.messages if x["type"] == "recorder.start" and x["ringid"] == call])
    check("exactly one media worker records it", len(recorders or []) == 1, recorders)
    if recorders:
        worker = recorders[0]
        worker.send({"type": "speech.final", "ringid": call, "account_uuid": W.ada.uuid, "segment_id": "s1", "text": "Hello Bob", "offset_ms": 900})
        check("spoken words arrive on the other copy", b.wait("transcript.entry", lambda m: "Hello Bob" in str(m)) or bob is W.bob2, b.messages[-2:])
        worker.send({"type": "speech.final", "ringid": call, "account_uuid": W.ada.uuid, "segment_id": "s1", "text": "Hello Bob", "offset_ms": 900})
        time.sleep(0.5)
    page = ring("GET", "/v1/calls/{ringid}/transcript", W.ada, ringid=call)
    status("transcript", page, 200)
    lines = [e for e in page.json["items"] if e["kind"] == "speech"]
    check("each sentence is in it once", [e["text"] for e in lines] == ["Hello Bob"], lines)
    numbers = [e["seq"] for e in page.json["items"]]
    check("its lines are numbered without gaps", numbers == list(range(numbers[0], numbers[0] + len(numbers))), numbers)
    status("a wrong transcript page", ring("GET", "/v1/calls/{ringid}/transcript", W.ada, query="?after_seq=x", ringid=call), 400)

    invited = ring("POST", "/v1/calls/{ringid}/invite", W.ada, {"to": "c:eve"}, ringid=call)
    status("invite a third person", invited, 200, 201)
    status("invite the same person again", ring("POST", "/v1/calls/{ringid}/invite", W.ada, {"to": "c:eve"}, ringid=call), 409)
    status("the third person declines", ring("POST", "/v1/calls/{ringid}/decline", W.eve, {"reason": "Busy today"}, ringid=call), 200)
    status("declining twice", ring("POST", "/v1/calls/{ringid}/decline", W.eve, {}, ringid=call), 403, 404, 409, 410)

    offer = ring("POST", "/v1/calls/{ringid}/handoff", W.ada, {"device_id": W.ada2.device}, copy=0, ringid=call)
    status("offer the call to another device", offer, 200)
    check("the other device is asked, on the other copy", a2.wait("call.handoff_offered"), a2.messages[-2:])
    status("take the offer back", ring("DELETE", "/v1/calls/{ringid}/handoff", W.ada2, copy=1, ringid=call), 200)
    check("the first device hears of it", a.wait("call.handoff_withdrawn"), a.messages[-2:])
    status("a device that does not exist", ring("POST", "/v1/calls/{ringid}/handoff", W.ada, {"device_id": "dev_x"}, ringid=call), 404)
    ring("POST", "/v1/calls/{ringid}/handoff", W.ada, {"device_id": W.ada2.device}, copy=0, ringid=call)
    status("the other device takes it", ring("POST", "/v1/calls/{ringid}/media", W.ada2, {}, copy=1, ringid=call), 200)
    joins(call, W.ada2.sound)
    check("the first device hears that the call moved", a.wait("call.handoff"), a.messages[-2:])
    check("its sound leaves the room", until(lambda: [call, W.ada.sound] in control(8092)["removed"]), control(8092)["removed"])

    for who, wanted in ((bob, (200,)), (W.ada2, (409,))):
        status(f"leave {who.id}", ring("POST", "/v1/calls/{ringid}/leave", who, {}, ringid=call), *wanted)
    check("the call ends for the caller", a.wait("call.ended") or a2.wait("call.ended"), a.messages[-2:])
    status("leaving twice", ring("POST", "/v1/calls/{ringid}/leave", bob, {}, ringid=call), 200, 403, 409, 410)
    status("answering a call that is over", ring("POST", "/v1/calls/{ringid}/accept", W.bob, {}, ringid=call), 409, 410, 404)
    ready = until(lambda: (lambda r: r if (r.json or {}).get("status") == "ready" else None)(ring("GET", "/v1/calls/{ringid}/recording", W.ada, headers=OPUS, ringid=call)), 10)
    if check(
        "the recording is ready", ready,
        ready or [[m["type"] for m in worker.messages[-8:]] for worker in W.media],
    ):
        check("and can be played from storage", fetch(ready.json["url"]) == (200, b"recorded sound"), ready.json["url"].split("?")[0])
        plays_as_wav("the recording", "/v1/calls/{ringid}/recording", "url", W.ada, ringid=call)
        status("a recording that is not archived", ring("POST", "/v1/calls/{ringid}/recording/restore", W.ada, ringid=call), 200)
    listed = ring("GET", "/v1/calls", W.bob, query="?limit=1&direction=incoming")
    status("list calls", listed, 200)
    check("the call is in the list", [c["ringid"] for c in listed.json["items"]] == [call], listed)
    check("a stranger's list has only the invitation", all(c["ringid"] == call for c in ring("GET", "/v1/calls", W.eve).json["items"]))
    status("a wrong list filter", ring("GET", "/v1/calls", W.bob, query="?state=dancing"), 400)
    status("a wrong list position", ring("GET", "/v1/calls", W.bob, query="?cursor=%21"), 400)
    recent = ring("GET", "/v1/people/recent", W.ada)
    status("recent people", recent, 200)
    check("the other person is one of them", "c:bob" in [p["account"]["id"] for p in recent.json["items"]], recent)
    status("the call's sound arrives twice", livekit_event("participant_left", call, bob.sound), 200)
    for socket in (a, b, a2):
        socket.close()


def one_key_one_call():
    before = len(ring("GET", "/v1/calls", W.eve).json["items"])
    key = {"Idempotency-Key": "the-same-key-0001"}
    make = lambda copy: ring("POST", "/v1/calls", W.eve, {"to": "c:bob"}, headers=key, copy=copy)  # noqa: E731
    first = at_once(lambda: make(0), lambda: make(1), lambda: make(0), lambda: make(1))
    again = make(1)
    calls = ring("GET", "/v1/calls", W.eve).json["items"]
    check("one key makes one call, also on two copies at once", len(calls) == before + 1, first)
    status("a repeat gets the same answer", again, 201)
    status("the same key for something else", ring("POST", "/v1/calls", W.eve, {"to": "c:ada"}, headers=key), 409, code="idempotency_conflict")
    status("the caller hangs up while it rings", ring("POST", "/v1/calls/{ringid}/leave", W.eve, {}, ringid=calls[0]["ringid"]), 200)
    check("then nobody can answer", ring("POST", "/v1/calls/{ringid}/accept", W.bob, {}, ringid=calls[0]["ringid"]).status in (404, 409, 410))


def joined_late_and_removed():
    b = W.bob.listen(1)
    made = ring("POST", "/v1/calls", W.ada, {"to": "c:bob"}, copy=0)
    status("a call for more than two", made, 201)
    call = made.json["call"]["ringid"]
    act = lambda what, who, body=None, **more: ring("POST", "/v1/calls/{ringid}/" + what, who, body, ringid=call, **more)  # noqa: E731
    joins(call, W.ada.sound)
    status("Bob answers", act("accept", W.bob, {}), 200)
    joins(call, W.bob.sound)
    status("Ada adds Eve", act("invite", W.ada, {"to": "c:eve"}), 200, 201)
    status("Eve declines", act("decline", W.eve, {}), 200)

    active = ring("GET", "/v1/calls", W.eve, query="?state=active")
    check("Eve still sees that the call goes on", call in [c["ringid"] for c in active.json["items"]], active)
    late = act("join", W.eve)
    status("she joins without being added again", late, 200)
    grant = json.loads(base64.urlsafe_b64decode(late.json["media"]["token"].split(".")[1] + "=="))["video"]
    check("she may show her camera or her screen", {"camera", "screen_share"} <= set(grant.get("canPublishSources") or ()), grant)
    joins(call, W.eve.sound)
    status("joining twice", act("join", W.eve), 409, code="conflict")
    status("Eve may not remove Bob, whom Ada called", act("remove", W.eve, {"to": "c:bob"}), 403, code="forbidden")
    status("nobody removes themselves", act("remove", W.ada, {"to": "c:ada"}), 400)
    status("remove nobody", act("remove", W.ada, {}), 400, 422)

    answers = at_once(*[lambda copy=copy: act("remove", W.ada, {"to": "c:bob"}, copy=copy) for copy in (0, 1)])
    check("removing him on two copies at once does it once", sorted(x.status for x in answers) == [200, 409], answers)
    gone = lambda m: any(p["account"]["id"] == "c:bob" and p["removed"] for p in m["data"]["call"]["participants"])  # noqa: E731
    check("he hears of it, on the other copy", b.wait("call.updated", lambda m: m["data"]["call"]["ringid"] == call and gone(m)), b.messages[-2:])
    check("his sound leaves the room", until(lambda: [call, W.bob.sound] in control(8092)["removed"]), control(8092)["removed"])
    status("he can't join by himself", act("join", W.bob), 403, code="forbidden")
    status("nor get back with another grant", act("media", W.bob, {}), 403)
    status("Ada adds him again", act("invite", W.ada, {"to": "c:bob"}), 200, 201)
    status("and then he can", act("join", W.bob), 200)
    joins(call, W.bob.sound)

    status("Ada adds a silicon", act("invite", W.ada, {"to": W.helper.id}), 200, 201)
    stopped = act("remove", W.ada, {"to": W.helper.id})
    status("and takes that back while it rings", stopped, 200)
    rings = [i["state"] for i in stopped.json["call"]["invitations"] if i["to"]["id"] == W.helper.id]
    check("it stops ringing", rings == ["cancelled"], stopped)
    status("the silicon can't answer any more", act("accept", W.helper, {"start": "Hello."}), 403, 404, 409, 410)
    lines = [e for e in ring("GET", "/v1/calls/{ringid}/transcript", W.ada, ringid=call).json["items"] if e["kind"] == "left"]
    check("the call's story says who removed him", [e["data"]["removed_by"]["id"] for e in lines] == ["c:ada"], lines)
    for who in (W.eve, W.bob, W.ada):
        act("leave", who, {})
    check("the call is over", until(lambda: ring("GET", "/v1/calls/{ringid}", W.ada, ringid=call).json["state"] == "ended"))
    status("nobody joins it then", act("join", W.eve), 409, code="call_ended")
    b.close()


def left_alone():
    """LiveKit died during a call and Ada with it. Nobody says that she left, and the next LiveKit, like this stand-in, still names her."""
    made = ring("POST", "/v1/calls", W.ada, {"to": W.helper.id})
    status("a carbon calls a silicon", made, 201)
    call = made.json["call"]["ringid"]
    status("the silicon answers", ring("POST", "/v1/calls/{ringid}/accept", W.helper, {"start": "Hello."}, ringid=call), 200)
    joins(call, W.ada.sound)

    def answered_with():
        """How it goes for Bob, who calls the silicon now."""
        asked = ring("POST", "/v1/calls", W.bob, {"to": W.helper.id}).json["call"]
        ring("POST", "/v1/calls/{ringid}/leave", W.bob, {}, ringid=asked["ringid"])
        return asked["invitations"][0]["state"]

    check("the silicon is busy for others", answered_with() == "busy")
    recorders = until(lambda: [m for m in W.media if m.count("recorder.start", lambda x: x["ringid"] == call)])
    if not check("one worker records the call", len(recorders or []) == 1, recorders):
        return
    here, there = recorders[0], next(m for m in W.media if m is not recorders[0])
    state = lambda: ring("GET", "/v1/calls/{ringid}", W.helper, ringid=call).json["state"]  # noqa: E731
    absent = {"type": "carbon.absent", "ringid": call, "account_uuid": W.ada.uuid, "identity": W.ada.sound}
    there.send(absent)
    here.send({**absent, "identity": W.ada.sound + "x"})
    time.sleep(1)
    check("a worker without this call, or one that means another device, changes nothing", state() == "active", state())
    here.send(absent)
    check("the call ends when its recorder misses her", until(lambda: state() == "ended"), state())
    check("its worker stops the silicon's voice", here.wait("call.closed", lambda m: m["ringid"] == call))
    check("the silicon is free for others", answered_with() == "ringing")
    recording = until(lambda: ring("GET", "/v1/calls/{ringid}/recording", W.ada, headers=OPUS, ringid=call).json.get("url"))
    check("the recording is there", recording)


def silicon_calls():
    a = W.ada.listen(1)
    refused = ring("POST", "/v1/calls", W.scout, {"to": "c:ada", "context": "Ask about the roses."})
    status("a silicon must approve its stored context", refused, 409, code="context_approval_required")
    preview = ring("POST", "/v1/context/preview", W.scout, {"action": "init", "to": "c:ada", "context": "Ask about the roses."})
    status("preview", preview, 200)
    status("a preview without a person", ring("POST", "/v1/context/preview", W.scout, {"action": "init"}), 400)
    status("a carbon's preview", ring("POST", "/v1/context/preview", W.ada, {"action": "init", "to": "c:bob"}), 403)
    wanted = {"preparation_id": preview.json["preparation_id"], "valid_for_seconds": 600}
    status("somebody else's preview", ring("POST", "/v1/context/approvals", W.helper, wanted), 404)
    status("a carbon approves", ring("POST", "/v1/context/approvals", W.ada, wanted), 403)
    status("approve for too long", ring("POST", "/v1/context/approvals", W.scout, {**wanted, "valid_for_seconds": 10**7}), 400)
    approved = ring("POST", "/v1/context/approvals", W.scout, wanted)
    status("approve", approved, 201)
    listed = ring("GET", "/v1/context/approvals", W.scout)
    status("approvals", listed, 200)
    approval = approved.json["approval_id"]
    check("the approval is on the other copy", approval in str(listed.json), listed)
    check("others don't see it", approval not in str(ring("GET", "/v1/context/approvals", W.helper).json))
    ask = {"to": "c:ada", "context": "Ask about the roses.", "approval_id": approval}
    status("somebody else's approval", ring("POST", "/v1/calls", W.helper, ask), 201, 400, 404, 409)

    busy = at_once(*[lambda copy=copy: ring("POST", "/v1/calls", W.scout, ask, copy=copy) for copy in (0, 1)])
    made = [x for x in busy if x.status == 201]
    check("a silicon is in one call at a time, on every copy", len(made) == 1, busy)
    if not made:
        return
    call = made[0].json["call"]["ringid"]
    check("it rings", a.wait("call.incoming", lambda m: call in str(m)))
    status("answer the silicon", ring("POST", "/v1/calls/{ringid}/accept", W.ada, {}, ringid=call), 200)
    joins(call, W.ada.sound)
    speakers = until(lambda: [m for m in W.media for x in m.messages if x["type"] == "representative.start" and x["ringid"] == call])
    check("exactly one media worker speaks for it", len(speakers or []) == 1, speakers)
    live = until(lambda: ring("GET", "/v1/calls/{ringid}", W.scout, ringid=call).json["participants"][0]["representative"]["status"] == "live")
    check("its representative is live", live, ring("GET", "/v1/calls/{ringid}", W.scout, ringid=call))
    said = {"kind": "commentary", "text": "The roses are fine."}
    for copy in (0, 1):
        status(f"a message through copy {copy + 1}", ring("POST", "/v1/calls/{ringid}/messages", W.scout, said, copy=copy, ringid=call), 201)
    status("an empty message", ring("POST", "/v1/calls/{ringid}/messages", W.scout, {"kind": "thinking", "text": " "}, ringid=call), 400)
    if speakers:
        spoken = lambda: speakers[0].count("representative.message", lambda m: m["ringid"] == call)  # noqa: E731
        check("both reach the worker that has the call, once", until(lambda: spoken() == 2) and not time.sleep(0.5) and spoken() == 2, spoken())
        speakers[0].send({"type": "delegation.created", "ringid": call, "silicon_uuid": W.scout.uuid, "delegation_id": "dlg_test1", "request": "Which roses?"})
    question = until(lambda: (ring("GET", "/v1/calls/{ringid}/delegations", W.scout, ringid=call).json or {}).get("items"))
    if check("a question comes back to the silicon", question):
        one = question[0]["delegation_id"]
        status("read it", ring("GET", "/v1/delegations/{delegation_id}", W.scout, delegation_id=one), 200)
        status("somebody else reads it", ring("GET", "/v1/delegations/{delegation_id}", W.helper, delegation_id=one), 403, 404)
        status("answer it", ring("POST", "/v1/calls/{ringid}/messages", W.scout, {**said, "delegation_id": one}, ringid=call), 201)
    status("a question that does not exist", ring("GET", "/v1/delegations/{delegation_id}", W.scout, delegation_id="dlg_x"), 404)
    status("the silicon leaves", ring("POST", "/v1/calls/{ringid}/leave", W.scout, {}, ringid=call), 200)
    check("the call is over", until(lambda: ring("GET", "/v1/calls/{ringid}", W.ada, ringid=call).json["state"] == "ended"))

    made = ring("POST", "/v1/calls", W.scout, ask)
    status("free again for the next call", made, 201)
    call = made.json["call"]["ringid"]
    status("voicemail before it is time", ring("POST", "/v1/calls/{ringid}/voicemail", W.scout, {"text": "Hi"}, ringid=call), 409)
    status("decline", ring("POST", "/v1/calls/{ringid}/decline", W.ada, {"reason": "In the garden"}, ringid=call), 200)
    status("an empty voicemail", ring("POST", "/v1/calls/{ringid}/voicemail", W.scout, {"text": ""}, ringid=call), 400)
    left = at_once(*[lambda copy=copy: ring("POST", "/v1/calls/{ringid}/voicemail", W.scout, {"text": "The roses bloom."}, copy=copy, ringid=call) for copy in (0, 1)])
    check("a voicemail is left once", [x.status for x in left].count(201) == 1, left)
    status("revoke the approval as somebody else", ring("DELETE", "/v1/context/approvals/{id}", W.helper, id=approval), 204, 403, 404)
    check("it is still there", approval in str(ring("GET", "/v1/context/approvals", W.scout).json))
    status("revoke it", ring("DELETE", "/v1/context/approvals/{id}", W.scout, id=approval), 200, 204)
    check("it is gone", approval not in str(ring("GET", "/v1/context/approvals", W.scout).json))
    a.close()


def no_livekit():
    """While LiveKit is away, nobody can call. They read why, nothing rings, and nothing stays open."""
    caller, called, silicon = Person("c:nolivekit", "phone", "ios"), Person("c:wouldring", "phone", "ios"), Person("si:nolivekit")
    hears = called.listen(1)
    control(8092, {"down": True})
    for what, who, body in (("a call", caller, {}), ("a video call", caller, {"video": True}), ("a silicon's call", silicon, {"start": "Hello"}), ("its next one", silicon, {"start": "Hello"})):
        answer = ring("POST", "/v1/calls", who, {"to": "c:wouldring", **body})
        status(f"{what} without LiveKit", answer, 503, code="dependency_unavailable")
        check("and the reason, in words for people", answer.json["error"]["message"].startswith("Calls aren't working right now."), answer)
    check("no such call is stored", all(not ring("GET", "/v1/calls", who).json["items"] for who in (caller, called, silicon)))
    check("and nothing rang", not any(m["type"].startswith("call.") for m in hears.messages), hears.messages)
    control(8092, {"down": False})
    answer = ring("POST", "/v1/calls", caller, {"to": "c:wouldring"})
    status("with LiveKit back, a call works", answer, 200, 201)
    check("and rings", hears.wait("call.incoming"), hears.messages)
    ring("POST", "/v1/calls/{ringid}/leave", caller, ringid=answer.json["call"]["ringid"])


def voicemail():
    ready = until(lambda: [v for v in ring("GET", "/v1/voicemails", W.ada).json["items"] if v["audio_status"] == "ready"], 10)
    listed = ring("GET", "/v1/voicemails", W.ada, query="?unread=true&limit=10")
    status("voicemails", listed, 200)
    if not check("the voicemail has sound", ready, listed):
        return
    vm = ready[0]["voicemail_id"]
    one = ring("GET", "/v1/voicemails/{id}", W.ada, headers=OPUS, id=vm)
    status("open it", one, 200)
    url = one.json.get("audio_url") or one.json.get("url")
    check("it plays from storage", url and fetch(url) == (200, b"spoken voicemail"), one)
    plays_as_wav("the voicemail", "/v1/voicemails/{id}", "audio_url", W.ada, id=vm)
    for method, body in (("GET", None), ("PATCH", {"read": True}), ("DELETE", None)):
        status(f"somebody else: {method} voicemail", ring(method, "/v1/voicemails/{id}", W.eve, body, id=vm), 403, 404)
    status("mark it read", ring("PATCH", "/v1/voicemails/{id}", W.ada, {"read": True}, id=vm), 200)
    check("it is read on the other copy", ring("GET", "/v1/voicemails", W.ada, query="?unread=true").json["items"] == [])
    status("a wrong change", ring("PATCH", "/v1/voicemails/{id}", W.ada, {"read": "yes"}, id=vm), 400, 422)
    status("a wrong time filter", ring("GET", "/v1/voicemails", W.ada, query="?since=yesterday"), 400)
    status("delete it", ring("DELETE", "/v1/voicemails/{id}", W.ada, id=vm), 200, 204)
    status("it is gone", ring("GET", "/v1/voicemails/{id}", W.ada, id=vm), 404)


def notifications():
    status("notifications", ring("GET", "/v1/notifications", W.scout), 200)
    status("a carbon has none", ring("POST", "/v1/notifications", W.ada, {"enabled": True}), 403)
    status("off", ring("POST", "/v1/notifications", W.scout, {"enabled": False}), 200)
    status("wrong input", ring("POST", "/v1/notifications", W.scout, {"enabled": "maybe"}), 400, 422)
    on = [lambda copy=copy: ring("POST", "/v1/notifications", W.scout, {"enabled": True}, copy=copy) for copy in (0, 1, 0, 1, 0, 1)]
    answers = at_once(*on)
    seen = control(8090)
    check("a saved sign-in is renewed by one copy at a time", seen["refresh_reuse"] == 0, seen["refresh_reuse"])
    check("nobody is signed out by it", all(x.status == 200 for x in answers), answers)
    status("the silicon is still signed in", ring("GET", "/v1/me", W.scout), 200)
    control(8090, {"lose_answers": 1})
    ring("POST", "/v1/notifications", W.scout, {"enabled": True}, copy=0)
    after = until(lambda: ring("POST", "/v1/notifications", W.scout, {"enabled": True}, copy=1).status == 200, 60)
    check("a lost answer from Accounts signs nobody out", after and control(8090)["refresh_reuse"] == 0, control(8090)["refresh_reuse"])
    helper = ring("POST", "/v1/calls", W.ada, {"to": "si:helper"})
    status("call a silicon", helper, 201)
    call = helper.json["call"]["ringid"]
    about = lambda: [t for t in control(8091)["tings"] if call in str(t)]  # noqa: E731
    check("it is told through Ting", until(about, 10), control(8091)["tings"][-2:])
    time.sleep(2)
    check("once", len(about()) == 1, about())
    ring("POST", "/v1/calls/{ringid}/leave", W.ada, {}, ringid=call)


def nobody_answers():
    """Started early, looked at a minute later: the timer may run on any copy, but only once."""
    made = ring("POST", "/v1/calls", W.bob, {"to": "c:ada"})
    status("a call nobody answers starts", made, 201)
    W.missed, W.missed_at = made.json["call"]["ringid"], time.monotonic()
    joins(W.missed, W.bob.sound)


def nobody_answered():
    time.sleep(max(0, 63 - (time.monotonic() - W.missed_at)))
    call = ring("GET", "/v1/calls/{ringid}", W.bob, ringid=W.missed)
    check("after a minute it goes to voicemail", call.json["state"] == "voicemail", call)
    check("the invitation is missed", call.json["invitations"][0]["state"] == "missed", call)
    starts = [(m, x) for m in W.media for x in m.messages if x["type"] == "voicemail.start" and x["ringid"] == W.missed]
    if check("one media worker takes the voicemail", len(starts) == 1, starts):
        worker, message = starts[0]
        store(message["s3_key"], b"spoken voicemail")
        worker.finish_voicemail(message, "Call me back.")
        kept = until(lambda: [v for v in ring("GET", "/v1/voicemails", W.ada).json["items"] if v["ringid"] == W.missed])
        check("it is in the inbox with its words", kept and kept[0]["transcript"] == "Call me back.", kept)
    lines = ring("GET", "/v1/calls/{ringid}/transcript", W.bob, ringid=W.missed).json["items"]
    check("the timer ran once", [e["kind"] for e in lines].count("missed") == 1, [e["kind"] for e in lines])


def webhooks():
    renamed = {"uuid": W.eve.uuid, "membership_id": f"ring:{W.eve.uuid}", "kind": "carbon", "old_id": "c:eve", "new_id": "c:eva"}
    status("Accounts with a wrong signature", accounts_event("account.id_changed", renamed, secret="wrong"), 401)
    status("Accounts says somebody changed their id", accounts_event("account.id_changed", renamed), 200, 204)
    found = until(lambda: ring("GET", "/v1/me", W.eve).json["account"]["id"] in ("c:eva", "c:eve"))
    check("Ring still knows the person", found)
    status("LiveKit with a wrong signature", livekit_event("participant_left", "ring_x", "carbon:x:y", secret="wrong" * 8), 401)
    status("LiveKit on the other copy", livekit_event("participant_joined", "ring_x", "carbon:x:y", copy=1), 200)
    refused = Socket(INTERNAL[0].replace("http", "ws") + "/internal/media", "wrong")
    check("a media worker needs the secret", refused.status == 401, refused.status)


def plays_as_wav(what, route, field, who, **ids):
    """Apps from before Ring stored compressed sound don't say that they play it, and get a WAV made for them."""
    made = lambda: sum(m.count("audio.convert") for m in W.media)  # noqa: E731
    before = made()
    url = until(lambda: (ring("GET", route, who, **ids).json or {}).get(field), 10)
    check(f"{what} plays in an older app, as WAV", url and ".wav" in url and fetch(url) == (200, b"the same as WAV"), url)
    url = (ring("GET", route, who, **ids).json or {}).get(field)
    check(f"{what} is there at once the next time, made once", url and made() == before + 1, (url, made() - before))


def everywhere(who, headers=None):
    """What every copy answers this sign-in."""
    return {ring("GET", "/v1/me", who, copy=copy, headers=headers).status for copy in range(len(COPIES))}


def ended_at_accounts():
    """Accounts tells Ring that a sign-in, an access or a whole account is over."""
    about = lambda who, **more: {"uuid": who.uuid, "membership_id": f"ring:{who.uuid}", **more}  # noqa: E731
    keyed, other = Person("si:rekeyed", "server"), Person("si:rekeyed", "laptop")
    live = keyed.listen(1)
    message = ("membership.signed_out", about(keyed, reason="stk_rotated"), "evt_new_key")
    status("a sign-out that was somewhere else", accounts_event(*message[:2]), 204)
    check("ends nothing here", everywhere(keyed) == {200})
    control(8090, {"end": keyed.uuid})
    control(8090, {"down": True})
    status("a new key, while Accounts does not answer: the message has to come again", accounts_event(*message, copy=0), 503)
    control(8090, {"down": False})
    status("it comes again, to the other copy", accounts_event(*message, copy=1), 204)
    check("every old sign-in is over at every copy", everywhere(keyed) | everywhere(other) == {401})
    check("and so is the live connection", live.wait_closed() == 4401, live.closed)
    status("the message comes twice", accounts_event(*message, copy=0), 204)
    check("a sign-in with the new key works", everywhere(Person("si:rekeyed", "server")) == {200})

    caller, removed, closed = Person("c:caller", "phone", "ios"), Person("c:removed", "phone", "ios"), Person("c:closed", "phone", "ios")
    hears = {who: who.listen(copy) for copy, who in enumerate((caller, removed, closed))}
    call = ring("POST", "/v1/calls", caller, {"to": "c:removed"}).json["call"]["ringid"]
    joins(call, caller.sound)
    ring("POST", "/v1/calls/{ringid}/accept", removed, {}, ringid=call)
    ring("POST", "/v1/calls/{ringid}/invite", caller, {"to": "c:closed"}, ringid=call)
    ring("POST", "/v1/calls/{ringid}/accept", closed, {}, ringid=call)
    for who in (removed, closed):
        joins(call, who.sound)
    now = lambda: ring("GET", "/v1/calls/{ringid}", caller, ringid=call).json  # noqa: E731
    on_it = lambda: sorted(p["account"]["id"] for p in now()["participants"] if p["state"] == "joined")  # noqa: E731
    out = lambda who: control(8092)["removed"].count([call, who.sound])  # noqa: E731
    check("three people are on a call", on_it() == ["c:caller", "c:closed", "c:removed"], now())
    status("one of them loses access", accounts_event("membership.access_removed", about(removed)), 204)
    check("signed out at every copy", everywhere(removed) == {401})
    check("no live connection either", hears[removed].wait_closed() == 4401, hears[removed].closed)
    check("off the call, which goes on", on_it() == ["c:caller", "c:closed"] and now()["state"] == "active", now())
    check("and out of the room", until(lambda: out(removed)) == 1, control(8092)["removed"])
    joins(call, removed.sound)
    check("coming back with the token from before does not help", until(lambda: out(removed) == 2), control(8092)["removed"])
    status("another one closes the account", accounts_event("account.deleted", about(closed)), 204)
    # The deletion is stored before Ring says 204, and carried out right after.
    check("signed out at every copy too", until(lambda: everywhere(closed) == {401}), everywhere(closed))
    check("its live connection closes", hears[closed].wait_closed() == 4401, hears[closed].closed)
    check("its sound leaves the room", until(lambda: out(closed)), control(8092)["removed"])
    check("the call ends, because nobody else is left", hears[caller].wait("call.ended") and now()["state"] == "ended", now())
    check("the one who called stays signed in", everywhere(caller) == {200})

    web, phone = control(8090, {"interface": "c:reader"}), control(8090, {"interface": "c:reader"})
    shown = {"X-Ring-Device": "reader-web-1"}, {"X-Ring-Device": "reader-phone-1"}
    check("an app that shows Ring signs in twice", everywhere(web["token"], shown[0]) | everywhere(phone["token"], shown[1]) == {200})
    address = COPIES[0].replace("http", "ws") + "/v1/ws"
    sockets = [Socket(address, web["token"], shown[0]), Socket(address, phone["token"], shown[1])]
    check("with a live connection each", all(s.wait("ready") for s in sockets), [s.status for s in sockets])
    control(8090, {"end": web["sign_in"]})
    ended = {"uuid": web["uuid"], "membership_id": f"ring:{web['uuid']}", "reason": "app_revoked"}
    status("one of the two is signed out", accounts_event("membership.signed_out", ended), 204)
    check("it is over at once at every copy", everywhere(web["token"], shown[0]) == {401})
    check("both connect again", [s.wait_closed() for s in sockets] == [4401, 4401], [s.closed for s in sockets])
    check("the ended one can't", Socket(address, web["token"], shown[0]).status == 401)
    check("the other one can", Socket(address, phone["token"], shown[1]).wait("ready") and everywhere(phone["token"], shown[1]) == {200})


def signing_out():
    guest = Person("c:guest", "Guest's phone", "ios")
    status("sign out", ring("DELETE", "/v1/session", guest, copy=0), 200, 204)
    status("signed out on the other copy", ring("GET", "/v1/me", guest, copy=1), 401)
    leaver = Person("c:leaver", "Leaver's phone", "ios")
    call = ring("POST", "/v1/calls", leaver, {"to": "c:ada"}).json["call"]["ringid"]
    ring("POST", "/v1/calls/{ringid}/leave", leaver, {}, ringid=call)
    status("delete without saying so", ring("DELETE", "/v1/me", leaver, {"confirm": "yes"}), 400)
    status("delete my Ring account", ring("DELETE", "/v1/me", leaver, {"confirm": "delete"}, copy=0), 204)
    status("gone on the other copy", ring("GET", "/v1/me", leaver, copy=1), 401)
    status("others keep theirs", ring("GET", "/v1/me", W.ada), 200)


def without_sign_in(routes):
    for method, route in routes:
        if route == "/v1/ws":
            refused = Socket(COPIES[0].replace("http", "ws") + route, None)
            check("without a sign-in: GET /v1/ws (401)", refused.status == 401, refused.status)
        if route in PUBLIC | OWN_CHECK or route == "/v1/ws" or route.startswith("/v1/auth/") or route.startswith("/internal/"):
            continue
        path = re.sub(r"\{\w+\}", "x", route)
        answer = ring(method, route, body=None if method == "GET" else {}, **{name: "x" for name in re.findall(r"\{(\w+)\}", route)})
        check(f"without a sign-in: {method} {path} (401)", answer.status == 401, answer)


def too_many():
    """Last, because it uses up the limit of sign-ins for this address."""
    seen = [ring("POST", "/v1/auth/silicon", body={"slt": "wrong"}, headers={"X-Forwarded-For": f"10.9.8.{i}, 10.0.0.7"}).status for i in range(70)]
    check("the limit counts on all copies together and can't be tricked", 429 in seen[:35], seen)


def every_route(router):
    """(method, address) for everything router.rs serves."""
    text = re.sub(r"\s+", " ", open(router).read())
    found = []
    for part in text.split(".route(")[1:]:
        address = re.match(r'\s*"([^"]+)"', part)
        if address:
            part = part.split(".fallback(")[0]
            for method in re.findall(r"\b(get|post|put|patch|delete)\(", part):
                found.append((method.upper(), address[1]))
    return found


def main():
    routes = every_route(sys.argv[1])
    W.media = [Media(0, "media-1"), Media(1, "media-2")]
    check("two media workers connect", all(m.status == 101 for m in W.media))
    for part in (
        health, sign_in, website_sign_in, me_and_devices, people, preferences, two_people_call, one_key_one_call, joined_late_and_removed,
        nobody_answers, left_alone, silicon_calls, no_livekit, voicemail, notifications, webhooks, ended_at_accounts, signing_out, lambda: without_sign_in(routes),
        nobody_answered, too_many,
    ):  # fmt: skip
        print(f"- {part.__name__.replace('_', ' ').replace('<lambda>', 'without sign in')}", flush=True)
        try:
            part()
        except Exception:  # noqa: BLE001 - go on with the next part and show this one
            check(f"{part.__name__} runs to its end", False, traceback.format_exc()[-700:])
    for method, route in routes:
        if not route.startswith("/internal/"):
            worked = any(code < 400 for code in HITS.get((method, route), ()))
            check(f"{method} {route} worked at least once", worked, HITS.get((method, route)))
    print(f"\n{len(PASSED)} checks passed, {len(FAILED)} failed, {len(routes)} addresses in the API")
    for what in FAILED:
        print(f"  failed: {what}")
    sys.exit(bool(FAILED) or not PASSED)


if __name__ == "__main__":
    main()
