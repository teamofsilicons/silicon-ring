"""What only shows with several copies of ring-server: events that cross from one to the other, a copy that hears nothing
any more, one that is killed, a media worker whose connection is on another copy, and an update during which the old and
the new version run side by side.

This test says what should happen to a copy, as lines like `DO 3 kill 2`, and run.sh does it. Copies 1 and 2 run the old
version, 3 and 4 the new one. client.py knows them as 0 to 3."""

import threading
import time
from http.client import HTTPException

import client
from api_test import FAILED, PASSED, Person, W, check, status, until
from client import COPIES, Media, joins, livekit_event, ring

OLD, NEW = (0, 1), (2, 3)
LARGE = "The roses are fine, thank you for asking. " * 250  # above the 8000 bytes Postgres passes on at once
_steps = 0


def in_turn(*copies):
    client.IN_TURN[:] = copies


def do(what, *copies):
    global _steps
    _steps += 1
    print(f"DO {_steps} {what} {' '.join(str(copy + 1) for copy in copies)}".rstrip(), flush=True)


def ready(copy):
    try:
        return ring("GET", "/readyz", copy=copy).status == 200
    except (OSError, HTTPException):
        return False


def socket_status(who, copy):
    socket = client.Socket(COPIES[copy].replace("http", "ws") + "/v1/ws", who.token)
    socket.close()
    return socket.status


def away(copy):
    try:
        ring("GET", "/healthz", copy=copy)
        return False
    except (OSError, HTTPException):
        return True


def read(who, ringid, copy=None):
    return ring("GET", "/v1/calls/{ringid}", who, copy=copy, ringid=ringid).json


def device(who, of, copy):
    """The device `of` as `who`, who has the same account, sees it on a copy."""
    items = ring("GET", "/v1/devices", who, copy=copy).json["items"]
    return next(one for one in items if one["device_id"] == of.device)


def say(who, ringid, text, copy, **more):
    return ring("POST", "/v1/calls/{ringid}/messages", who, {"kind": "commentary", "text": text}, copy=copy, ringid=ringid, **more)


def speak(who, ringid, text):
    """`who` says something. The worker reports it, wherever it is connected."""
    W.worker.send({
        "type": "speech.final", "ringid": ringid, "account_uuid": who.uuid, "segment_id": f"seg_{time.time_ns()}",
        "text": text, "offset_ms": None,
    })  # fmt: skip
    stored = lambda: text in [e.get("text") for e in transcript(who, ringid)]  # noqa: E731
    return check(f"{len(text.encode())} spoken bytes are stored", until(stored))


def transcript(who, ringid, copy=None):
    return ring("GET", "/v1/calls/{ringid}/transcript", who, query="?limit=1000", copy=copy, ringid=ringid).json["items"]


def heard(socket, text):
    return socket.count("transcript.entry", lambda m: m["data"]["entry"]["text"] == text)


def order(socket, words):
    said = [m["data"]["entry"]["text"] for m in socket.messages if m["type"] == "transcript.entry"]
    return [text for text in said if text in words]


# ---- the same two copies -------------------------------------------------------------------------


def a_silicon_calls():
    """Robin talks with Rita for the whole test. The worker is connected to copy 1 only, so every command from copy 2
    has to cross."""
    W.rita, W.rita2 = Person("c:rita", "phone", "ios"), Person("c:rita", "laptop", "macos")
    W.robin = Person("si:robin", "server")
    W.worker = Media(0, "media-1")
    W.phone, W.laptop = W.rita.listen(0), W.rita2.listen(1)
    ask = {"to": "c:rita", "context": "Ask about the roses."}
    preview = ring("POST", "/v1/context/preview", W.robin, {"action": "init", **ask}, copy=1)
    approved = ring("POST", "/v1/context/approvals", W.robin, {"preparation_id": preview.json["preparation_id"], "valid_for_seconds": 3600}, copy=1)
    made = ring("POST", "/v1/calls", W.robin, {**ask, "approval_id": approved.json["approval_id"]}, copy=1)
    status("robin calls rita on copy 2", made, 201)
    W.talk = made.json["call"]["ringid"]
    for name, socket in (("phone, on copy 1", W.phone), ("laptop, on copy 2", W.laptop)):
        check(f"it rings on her {name}", socket.wait("call.incoming", lambda m: W.talk in str(m)))
    status("she answers on copy 2", ring("POST", "/v1/calls/{ringid}/accept", W.rita, {}, copy=1, ringid=W.talk), 200)
    joins(W.talk, W.rita.sound)
    started = lambda: W.worker.count("representative.start", lambda m: m["ringid"] == W.talk)  # noqa: E731
    check("the worker on copy 1 gets the command of copy 2, once", until(started) == 1 and not time.sleep(1) and started() == 1, started())
    live = lambda: read(W.robin, W.talk, copy=1)["participants"][0]["representative"]["status"] == "live"  # noqa: E731
    check("and copy 2 knows that the representative is live", until(live), read(W.robin, W.talk, copy=1))


def events_cross():
    # What a silicon tells its representative goes to the silicon only, so this looks at its sockets.
    sockets = ("copy 1", W.robin.listen(0)), ("copy 2", W.robin.listen(1))
    words = [f"{i}. {LARGE if i % 3 == 1 else 'A message.'}".strip() for i in range(12)]
    for i, text in enumerate(words):
        if len(text) > 8000:
            speak(W.rita, W.talk, text)
        else:
            status(f"message {i} through copy {i % 2 + 1}", say(W.robin, W.talk, text, i % 2), 201)
    for name, socket in sockets:
        until(lambda socket=socket: len(order(socket, words)) >= len(words))
        got = order(socket, words)
        check(f"a socket on {name} hears all of them once and in their order", got == words, [text[:12] for text in got])
        socket.close()
    delivered = lambda: [m["text"] for m in W.worker.messages if m["type"] == "representative.message" and m["text"] in words]  # noqa: E731
    check("and the worker hears the silicon's", until(lambda: delivered() == [w for w in words if len(w) < 8000]), [text[:12] for text in delivered()])


def a_deaf_copy():
    """Copy 2 loses the connection it listens on, and nothing else."""
    do("deafen", 1)
    check("its sockets close with 1013", W.laptop.wait_closed(20) == 1013, W.laptop.closed)
    check("those of the other copy don't", not W.phone.closed, W.phone.closed)
    lost = time.monotonic()
    again = until(lambda: socket_status(W.rita2, 1) == 101, 20)
    check("it takes connections again by itself", again)
    print(f"  after {time.monotonic() - lost:.1f} s")
    W.laptop = W.rita2.listen(1)
    speak(W.rita, W.talk, "Can you hear me again?")
    check("arrives there", until(lambda: heard(W.laptop, "Can you hear me again?") == 1), W.laptop.messages[-2:])


def nobody_answers():
    """Its minute ends after one of the copies was killed."""
    W.gina, W.finn = Person("c:gina", "phone", "ios"), Person("c:finn", "phone", "ios")
    made = ring("POST", "/v1/calls", W.gina, {"to": "c:finn"}, copy=1)
    status("a call nobody answers starts", made, 201)
    W.missed, W.missed_at = made.json["call"]["ringid"], time.monotonic()
    joins(W.missed, W.gina.sound)


def a_killed_copy():
    """Copy 2 dies without a word, with Rita's laptop on it."""
    check("the laptop is online for both copies", all(device(W.rita, W.rita2, copy)["online"] for copy in OLD))
    W.phone.messages.clear()
    in_turn(0)
    died = time.monotonic()
    do("kill", 1)
    check("its sockets are gone", W.laptop.wait_closed(20), W.laptop.closed)
    offline = until(lambda: not device(W.rita, W.rita2, 0)["online"], 40)
    took = time.monotonic() - died
    check("the laptop is offline after 25 seconds at most", offline and took < 25, f"{took:.0f} s")
    print(f"  offline after {took:.0f} s")
    told = W.phone.wait("device.updated", lambda m: m["data"]["device"]["device_id"] == W.rita2.device and not m["data"]["device"]["online"], timeout=10)
    check("the phone on the other copy is told", told, W.phone.messages[-2:])
    check("the phone stays online", device(W.rita2, W.rita, 0)["online"])
    laptop = W.rita2.listen(0)
    check("on the other copy the laptop is online again", device(W.rita, W.rita2, 0)["online"])
    speak(W.rita, W.talk, "One copy is enough.")
    check("which hears what is said, like the phone", until(lambda: heard(laptop, "One copy is enough.") == heard(W.phone, "One copy is enough.") == 1))
    laptop.close()


def nobody_answered():
    """The copy the call started on is gone, and so is the other one of that time."""
    check("its minute ends all the same", until(lambda: read(W.gina, W.missed, 0)["state"] == "voicemail", 75 - (time.monotonic() - W.missed_at)), read(W.gina, W.missed, 0))
    lines = transcript(W.gina, W.missed, copy=0)
    check("once", [e["kind"] for e in lines].count("missed") == 1, [e["kind"] for e in lines])
    ring("POST", "/v1/calls/{ringid}/leave", W.gina, {}, copy=0, ringid=W.missed)


def a_worker_that_moves():
    """Now the copy dies that holds the worker's connection. The worker connects to the other one, and what was meant for
    it in between has waited."""
    do("start", 1)
    check("a new copy 2 is ready", until(lambda: ready(1), 60))
    in_turn(1)
    do("kill", 0)
    check("the worker lost its connection", W.worker.wait_closed(20), W.worker.closed)
    status("a message while the worker is away", say(W.robin, W.talk, "Are you still there?", 1), 201)
    W.worker = Media(1, "media-1", [W.talk])
    spoken = lambda: W.worker.count("representative.message", lambda m: m["text"] == "Are you still there?")  # noqa: E731
    check("reaches it on its new connection to copy 2, once", until(spoken) == 1 and not time.sleep(6) and spoken() == 1, spoken())
    do("start", 0)
    check("a new copy 1 is ready", until(lambda: ready(0), 60))
    in_turn(*OLD)


# ---- an update -----------------------------------------------------------------------------------


class Phone(threading.Thread):
    """An app: keeps one live connection and opens it again when it closes."""

    def __init__(self, who):
        super().__init__(daemon=True)
        self.who, self.going, self.sockets, self.closed = who, True, [], []
        self.start()

    def run(self):
        turn = 0
        while self.going:
            turn += 1
            try:
                socket = client.Socket(COPIES[client.IN_TURN[turn % len(client.IN_TURN)]].replace("http", "ws") + "/v1/ws", self.who.token)
            except OSError:
                time.sleep(0.2)
                continue
            if socket.status == 101 and socket.wait("ready"):
                self.sockets.append(socket)
                while self.going and not socket.closed:
                    time.sleep(0.05)
                self.closed.append(socket.closed)
            time.sleep(0.2)

    @property
    def now(self):
        return bool(self.sockets) and not self.sockets[-1].closed


class Writer(threading.Thread):
    """Asks the copies in turn for the call, and sends a message every third time: Ring takes 120 a minute from an account,
    and an update may take longer than that lasts at full speed."""

    going = True

    def __init__(self, name):
        super().__init__(daemon=True)
        self.name, self.confirmed, self.failed = name, [], []
        self.start()

    def run(self):
        number = 0
        while Writer.going:
            number += 1
            text = f"update {self.name}-{number}."
            try:
                seen = ring("GET", "/v1/calls/{ringid}", W.rita, ringid=W.talk)
                if seen.status != 200:
                    self.failed.append((number, seen))
                if number % 3 == 1:
                    answer = say(W.robin, W.talk, text, None, headers={"Idempotency-Key": f"update-{self.name}-{number:05}"})
                    if answer.status == 201:
                        self.confirmed.append(text)
                    else:
                        self.failed.append((text, answer))
            except (OSError, HTTPException) as error:
                self.failed.append((text, repr(error)))
                continue
            time.sleep(0.3)


def media_worker():
    """Connects again and says which calls it has, like the real one."""
    while W.worker_goes_on:
        if W.worker.closed:
            W.worker_closed.append(W.worker.closed)
            try:
                before = W.worker
                W.worker = Media(client.IN_TURN[0], "media-1", [W.talk])
                W.worker_messages += before.messages
            except (OSError, IndexError):
                pass
        time.sleep(0.2)


def side_by_side():
    """The new version prepares the database while the old one runs, and starts beside it."""
    W.worker_goes_on, W.worker_closed, W.worker_messages = True, [], []
    threading.Thread(target=media_worker, daemon=True).start()
    W.phones = [Phone(who) for who in (W.rita, W.rita2, W.gina, W.finn)]
    W.writers = [Writer(name) for name in "ab"]
    check("four apps are connected to the old copies", until(lambda: all(phone.now for phone in W.phones)))
    do("migrate")
    do("new", *NEW)
    check("the new copies are ready", until(lambda: all(ready(copy) for copy in NEW), 90))
    check("the old ones still are", all(ready(copy) for copy in OLD))
    in_turn(*OLD, *NEW)

    old, new = W.robin.listen(0), W.robin.listen(2)
    words = [f"{i}. side by side {LARGE if i % 5 == 0 else ''}".strip() for i in range(12)]
    for i, text in enumerate(words):
        if len(text) > 8000:
            speak(W.rita, W.talk, text)
        else:
            status(f"message {i} through copy {i % 4 + 1}", say(W.robin, W.talk, text, i % 4), 201)
    for name, socket in (("an old", old), ("a new", new)):
        until(lambda socket=socket: len(order(socket, words)) >= len(words))
        check(f"{name} copy passes on what all four take in", order(socket, words) == words, [text[:12] for text in order(socket, words)])
    for name, copy, answer in (("an old", 0, 3), ("a new", 3, 0)):
        made = ring("POST", "/v1/calls", W.gina, {"to": "c:finn"}, copy=copy)
        status(f"a call starts on {name} copy", made, 201)
        call = made.json["call"]["ringid"]
        joins(call, W.gina.sound)
        status("and is answered on the other version", ring("POST", "/v1/calls/{ringid}/accept", W.finn, {}, copy=answer, ringid=call), 200)
        joins(call, W.finn.sound)
        states = {tuple(sorted(p["state"] for p in read(W.gina, call, c)["participants"])) for c in (*OLD, *NEW)}
        check("all four copies say the same about it", states == {("joined", "joined")}, states)
        livekit_event("participant_left", call, W.finn.sound, copy=answer)
        ring("POST", "/v1/calls/{ringid}/leave", W.gina, {}, copy=answer, ringid=call)
        check("it ends for both", until(lambda c=call, copy=copy: read(W.finn, c, copy)["state"] == "ended"), read(W.finn, call, copy))
    old.close()
    new.close()


def the_old_ones_stop():
    first = [len(phone.sockets) for phone in W.phones]
    in_turn(*NEW)
    time.sleep(2)  # the time a load balancer gets before a copy is told to stop
    do("stop", *OLD)
    check("the old copies end", until(lambda: all(away(copy) for copy in OLD), 60))
    check("every app is connected to a new one", until(lambda: all(phone.now for phone in W.phones), 20))
    moved = [code for phone in W.phones for code in phone.closed]
    check("whoever had to move was told so with 1013", moved and set(moved) <= {1013}, moved)
    print(f"  {sum(len(phone.sockets) - n for phone, n in zip(W.phones, first))} connections moved, the worker's {len(W.worker_closed)} times")
    check("the worker too", set(W.worker_closed) <= {1013} and until(lambda: not W.worker.closed), W.worker_closed)
    check("everybody is online", all(until(lambda who=who, of=of: device(who, of, 2)["online"]) for who, of in ((W.rita, W.rita2), (W.rita2, W.rita))))
    time.sleep(3)
    Writer.going = False
    for writer in W.writers:
        writer.join(40)
    failed = [one for writer in W.writers for one in writer.failed]
    confirmed = [text for writer in W.writers for text in writer.confirmed]
    check("no request failed during the whole update", not failed and len(confirmed) > 10, failed[:3])
    said = [entry.get("text") for entry in transcript(W.robin, W.talk, copy=2)]
    wrong = [text for text in confirmed if said.count(text) != 1]
    check("every message is there once", not wrong, wrong[:5])
    W.worker_goes_on = False
    given = [m["text"] for m in [*W.worker_messages, *W.worker.messages] if m["type"] == "representative.message"]
    check("and reached the worker", until(lambda: not set(confirmed) - set(given) - {m.get("text") for m in W.worker.messages}), len(set(confirmed) - set(given)))
    print(f"  {len(confirmed)} messages during the update")
    for phone in W.phones:
        phone.going = False


def main():
    in_turn(*OLD)
    for part in (
        a_silicon_calls, events_cross, a_deaf_copy, nobody_answers, a_killed_copy, a_worker_that_moves, nobody_answered,
        side_by_side, the_old_ones_stop,
    ):  # fmt: skip
        print(f"- {part.__name__.replace('_', ' ')}", flush=True)
        try:
            part()
        except Exception:  # noqa: BLE001 - go on with the next part and show this one
            import traceback

            check(f"{part.__name__} runs to its end", False, traceback.format_exc()[-700:])
    print(f"\n{len(PASSED)} checks passed, {len(FAILED)} failed")
    for what in FAILED:
        print(f"  failed: {what}")
    raise SystemExit(bool(FAILED) or not PASSED)


if __name__ == "__main__":
    main()
