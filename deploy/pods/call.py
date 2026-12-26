"""One step of a real call through ring-server's API, for two-copies.sh. It uses the client and the stand-ins of
api-test/, and prints what the script needs next.

  call.py start                    Ada calls Bob, and Eve joins them: the call, and everybody's sign-in, identity and token
  call.py people RING SIGN-IN      the call's state, and who is joined and who left
  call.py recording RING SIGN-IN   waits until the recording is ready, prints its address
  call.py leave RING SIGN-IN…      these people hang up
"""

import sys
import time

sys.stdout, told = sys.stderr, sys.stdout  # What api_test prints is not for the script.
from api_test import Person  # noqa: E402
from client import ring  # noqa: E402


def tell(line):
    print(line, file=told)


def start():
    Person.number = time.time_ns()  # a sign-in code works once, and a run starts several calls
    ada, bob, eve = (Person(f"c:{name}", "phone", "ios") for name in ("ada", "bob", "eve"))
    made = ring("POST", "/v1/calls", ada, {"to": "c:bob"})
    ringid = made.json["call"]["ringid"]
    answers = {"ada": made, "bob": ring("POST", "/v1/calls/{ringid}/accept", bob, {}, ringid=ringid)}
    ring("POST", "/v1/calls/{ringid}/invite", ada, {"to": "c:eve"}, ringid=ringid)
    answers["eve"] = ring("POST", "/v1/calls/{ringid}/accept", eve, {}, ringid=ringid)
    tell(f"ringid={ringid}")
    for person, name in ((ada, "ada"), (bob, "bob"), (eve, "eve")):
        media = answers[name].json["media"]
        tell(f"{name}={person.token} {name}_identity={media['identity']} {name}_token={media['token']}")


def people(ringid, sign_in):
    call = ring("GET", "/v1/calls/{ringid}", sign_in, ringid=ringid).json
    tell(" ".join([call["state"], *(f"{p['account']['id']}={p['state']}" for p in call["participants"])]))


def recording(ringid, sign_in):
    ends = time.monotonic() + 90
    while time.monotonic() < ends:
        answer = ring("GET", "/v1/calls/{ringid}/recording", sign_in, ringid=ringid)
        if (answer.json or {}).get("status") == "ready" and answer.json.get("url"):
            return tell(answer.json["url"])
        time.sleep(2)
    raise SystemExit(f"the recording is not ready: {answer}")


def leave(ringid, *sign_ins):
    for sign_in in sign_ins:
        ring("POST", "/v1/calls/{ringid}/leave", sign_in, {}, ringid=ringid)


{"start": start, "people": people, "recording": recording, "leave": leave}[sys.argv[1]](*sys.argv[2:])
