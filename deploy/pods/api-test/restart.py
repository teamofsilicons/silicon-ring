"""The server is killed in the middle of work and starts again with nothing kept; later it is stopped and started again.
run.sh stops the server when this test prints a line STOP, and starts it only after the line START. Nothing that was
confirmed may be missing, and nothing may be there twice."""

import threading
import time
from http.client import HTTPException

from api_test import FAILED, PASSED, Person, W, check, status, until
from client import COPIES, Media, control, joins, ring

# A request that died with the server blocks its Idempotency-Key for up to two minutes.
RETRY_FOR = 150


def media_worker(calls):
    """Connects again and says which calls it has, like the real one."""
    while True:
        try:
            W.worker = Media(0, "media-1", calls)
            while not W.worker.closed:
                time.sleep(0.1)
        except (OSError, IndexError):
            pass
        time.sleep(0.5)


def attempt(*args, **more):
    """An answer, or None when the server is away."""
    try:
        return ring(*args, **more)
    except (OSError, HTTPException):
        return None


def alive():
    """How many copies are ready."""
    answers = [attempt("GET", "/readyz", copy=copy) for copy in range(len(COPIES))]
    return sum(answer is not None and answer.status == 200 for answer in answers)


class Writer(threading.Thread):
    """Sends message after message, each until the server confirms it."""

    going = True

    def __init__(self, name):
        super().__init__(daemon=True)
        self.name, self.confirmed, self.refused, self.broken = name, [], [], 0

    def run(self):
        number = 0
        while Writer.going:
            number += 1
            text = f"message {self.name}-{number}."
            ends = time.monotonic() + RETRY_FOR
            while True:
                answer = attempt("POST", "/v1/calls/{ringid}/messages", W.robin, {"kind": "commentary", "text": text},
                                 headers={"Idempotency-Key": f"restart-{self.name}-{number:05}"}, ringid=W.talk)  # fmt: skip
                if answer is not None and answer.status == 201:
                    self.confirmed.append(text)
                    break
                if answer is None:
                    self.broken += 1
                if time.monotonic() > ends:
                    self.refused.append((text, answer))
                    break
                time.sleep(1)
            time.sleep(2)


def outage(what, lasts_until=0):
    print(f"STOP {what}", flush=True)
    # A server that is away may take half a minute to be noticed, because a question to it can hang.
    check(f"{what}: the server went away", until(lambda: not alive(), 90))
    if what == "killed":
        # Ben's phone goes while nobody listens to LiveKit's webhook.
        control(8092, {"leave": [W.second, W.ben.sound]})
    time.sleep(max(0, lasts_until - time.monotonic()))
    print(f"START {what}", flush=True)
    check(f"{what}: it is back", until(lambda: alive() == len(COPIES), 120))


def everything_is_there(when):
    for person in (W.rita, W.ben, W.ella, W.finn, W.robin):
        status(f"{when}: {person.id} is still signed in", ring("GET", "/v1/me", person), 200)
    settings = ring("GET", "/v1/settings", W.robin).json
    check(f"{when}: settings are the same", settings == W.settings, settings)
    blocked = ring("GET", "/v1/blocks", W.rita).json
    check(f"{when}: blocked people are the same", blocked == W.blocks, blocked)
    talk = ring("GET", "/v1/calls/{ringid}", W.robin, ringid=W.talk)
    check(f"{when}: the running call goes on", talk.json["state"] == "active", talk)
    check(f"{when}: the media worker is back", until(lambda: W.worker.messages or not W.worker.closed, 30), W.worker.closed)
    socket = W.robin.listen(0)
    check(f"{when}: live events arrive", socket.wait("transcript.entry", timeout=30), socket.messages[-2:])
    return socket


def main():
    W.rita, W.ben, W.ella, W.finn = (Person(f"c:{name}", "phone", "ios") for name in ("rita", "ben", "ella", "finn"))
    W.robin = Person("si:robin", "server")
    W.caller = Person("c:gina", "phone", "ios")
    calls = []
    threading.Thread(target=media_worker, args=(calls,), daemon=True).start()

    text = "Robin remembers this after a crash."
    status("a setting", ring("PATCH", "/v1/settings", W.robin, {"representative": {"default_context": text}}), 200)
    W.settings = ring("GET", "/v1/settings", W.robin).json
    status("a blocked person", ring("PUT", "/v1/blocks/{reference}", W.rita, reference="c:gina"), 200, 201, 204)
    W.blocks = ring("GET", "/v1/blocks", W.rita).json

    # Robin talks with Rita for the whole test.
    ask = {"to": "c:rita", "context": "Ask about the roses."}
    preview = ring("POST", "/v1/context/preview", W.robin, {"action": "init", **ask})
    approved = ring("POST", "/v1/context/approvals", W.robin, {"preparation_id": preview.json["preparation_id"], "valid_for_seconds": 600})
    made = ring("POST", "/v1/calls", W.robin, {**ask, "approval_id": approved.json["approval_id"]})
    status("robin calls rita", made, 201)
    W.talk = made.json["call"]["ringid"]
    calls.append(W.talk)
    status("rita answers", ring("POST", "/v1/calls/{ringid}/accept", W.rita, {}, ringid=W.talk), 200)
    joins(W.talk, W.rita.sound)

    # Ella talks with Ben, whose phone will go while the server is away.
    made = ring("POST", "/v1/calls", W.ella, {"to": "c:ben"})
    status("ella calls ben", made, 201)
    W.second = made.json["call"]["ringid"]
    calls.append(W.second)
    joins(W.second, W.ella.sound)
    status("ben answers", ring("POST", "/v1/calls/{ringid}/accept", W.ben, {}, ringid=W.second), 200)
    joins(W.second, W.ben.sound)

    # Somebody calls Finn, who never answers: the minute ends while the server is away.
    made = ring("POST", "/v1/calls", W.caller, {"to": "c:finn"})
    status("gina calls finn", made, 201)
    missed, called = made.json["call"]["ringid"], time.monotonic()
    joins(missed, W.caller.sound)

    first = ring("GET", "/v1/calls/{ringid}", W.robin, ringid=W.talk)
    live = until(lambda: ring("GET", "/v1/calls/{ringid}", W.robin, ringid=W.talk).json["participants"][0]["representative"]["status"] == "live", 20)
    check("robin's representative is live", live, first)
    writers = [Writer(name) for name in "abc"]
    for writer in writers:
        writer.start()
    before = W.rita.listen(0)
    time.sleep(max(0, 45 - (time.monotonic() - called)))

    outage("killed", lasts_until=called + 70)
    check("killed: open connections end", before.wait_closed(30))
    status_of = lambda ringid, who: ring("GET", "/v1/calls/{ringid}", who, ringid=ringid).json  # noqa: E731
    check("a minute that ended meanwhile is noticed", until(lambda: status_of(missed, W.caller)["state"] in ("voicemail", "ended"), 60), status_of(missed, W.caller))
    lines = ring("GET", "/v1/calls/{ringid}/transcript", W.caller, ringid=missed).json["items"]
    check("once", [e["kind"] for e in lines].count("missed") == 1, [e["kind"] for e in lines])
    check("somebody who left meanwhile is noticed", until(lambda: status_of(W.second, W.ella)["state"] == "ended", 120), status_of(W.second, W.ella))
    socket = everything_is_there("after a crash")

    outage("stopped")
    check("stopped: open connections end", socket.wait_closed(30))
    everything_is_there("after a stop").close()

    Writer.going = False
    for writer in writers:
        writer.join(RETRY_FOR + 10)
    confirmed = [text for writer in writers for text in writer.confirmed]
    refused = [one for writer in writers for one in writer.refused]
    check("every message was confirmed in the end", not refused and confirmed, refused[:2])
    page = ring("GET", "/v1/calls/{ringid}/transcript", W.robin, query="?limit=1000", ringid=W.talk).json["items"]
    said = [entry.get("text") for entry in page]
    check("every confirmed message is there", not set(confirmed) - set(said), sorted(set(confirmed) - set(said))[:5])
    twice = sorted({text for text in confirmed if said.count(text) > 1})
    check("none is there twice", not twice, twice)
    print(f"\n{len(PASSED)} checks passed, {len(FAILED)} failed; {len(confirmed)} messages, "
          f"{sum(w.broken for w in writers)} requests met no server or lost it")  # fmt: skip
    for what in FAILED:
        print(f"  failed: {what}")
    raise SystemExit(bool(FAILED) or not PASSED)


if __name__ == "__main__":
    main()
