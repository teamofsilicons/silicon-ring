#!/bin/bash
# Runs two copies of each of Ring's programs from the finished image, on a read-only disk, and holds
# real calls on them: people who play a tone and say whom they hear. Copies get SIGTERM, are killed
# or replaced during a call, and Valkey loses everything. Needs Docker only.
#
#   deploy/pods/two-copies.sh IMAGE [CLIENT]
#   PARTS="hear update" deploy/pods/two-copies.sh IMAGE    only these parts (see the end of this file)
#
# CLIENT is the image of the test client (pod-call). Without it, it is built from this folder first,
# which takes some minutes the first time. It never becomes part of IMAGE.
#
# There are two networks, as there will be: "outside", where people's devices are and where LiveKit
# has its public addresses, and "inside" for everything else. ring-media is only inside, so if it
# reaches a call, it does so over LiveKit's private address.
#
# `pod-call ring-server` stands in for ring-server's inner port, so that this test can tell the
# workers what to do. Two copies of ring-server itself are tested by api-test/run.sh.
set -eu
cd "$(dirname "$0")/../.."

run=ring-pods-$$
image=${1:?"say which image to test"}
client=${2:-}
parts=${PARTS:-hear recording orphaned limit server_away update killed emptied restarted}
key=test-key
secret=test-secret-test-secret-test-secret
checked=0
failures=0

clean_up() {
  local result=$?
  if [ "$result" -ne 0 ]; then
    for name in $(docker ps -a --filter "name=^$run-" --format '{{.Names}}' | grep -E 'livekit|media|/ring$'); do
      echo "--- last lines of $name"
      docker logs --tail 15 "$name" 2>&1 | cut -c1-400 || true
    done
  fi
  docker ps -aq --filter "name=^$run-" | xargs docker rm -fv >/dev/null 2>&1 || true
  docker network rm "$run-inside" "$run-outside" >/dev/null 2>&1 || true
  exit "$result"
}
trap clean_up EXIT

say() { printf '\n%s == %s\n' "$(date -u +%H:%M:%S)" "$*"; }
ok() {
  echo "  ok: $*"
  checked=$((checked + 1))
}
bad() {
  echo "  FAILED: $*"
  failures=$((failures + 1))
}
check() { # what, command…
  if "${@:2}" >/dev/null 2>&1; then ok "$1"; else bad "$1"; fi
}
wait_for() { # seconds, what, command…
  for _ in $(seq "$1"); do
    if "${@:3}" >/dev/null 2>&1; then return 0; fi
    sleep 1
  done
  bad "$2 (waited $1 s)"
  return 1
}

if [ -z "$client" ]; then
  client=ring-pod-call
  docker build -q -t "$client" --target pod-call .
fi
echo "image: $(docker image inspect --format '{{.Size}}' "$image" | awk '{printf "%.0f MB", $1 / 1e6}')"

# ── The two networks ──────────────────────────────────────────────────────────────────────────────
docker network create "$run-inside" >/dev/null
net=
for n in $(seq 20 90); do # the first range nobody uses here
  if docker network create --subnet "10.$n.77.0/24" "$run-outside" >/dev/null 2>&1; then
    net=10.$n.77
    break
  fi
done
[ -n "$net" ] || { echo "no free address range"; exit 1; }

pod() { # name, docker-run-options… : a container that can write to /tmp only
  docker create --name "$run-$1" --read-only --tmpfs /tmp --cap-drop ALL \
    --security-opt no-new-privileges "${@:2}" >/dev/null
}
start() { docker start "$run-$1" >/dev/null; }
port() { docker port "$run-$1" "$2/tcp" | head -1 | sed 's/.*://'; }
running() { [ "$(docker inspect -f '{{.State.Running}}' "$run-$1")" = true ]; }
stopped() { ! running "$1"; }

# ── What the programs need ────────────────────────────────────────────────────────────────────────
docker run -d --name "$run-valkey" --network "$run-inside" --network-alias valkey \
  valkey/valkey:8-alpine >/dev/null
docker run -d --name "$run-s3" --network "$run-inside" --network-alias s3 -p 127.0.0.1::9090 \
  -e COM_ADOBE_TESTING_S3MOCK_STORE_INITIAL_BUCKETS=ring-test adobe/s3mock >/dev/null
wait_for 60 "S3 starts" curl -fs "http://127.0.0.1:$(port s3 9090)/ring-test?list-type=2"
keys=(-e "RING_LIVEKIT_API_KEY=$key" -e "RING_LIVEKIT_API_SECRET=$secret")
said() { curl -fs "$ring/test/said"; }
ring_server() {
  pod ring --network "$run-inside" --network-alias ring -p 127.0.0.1::8081 "${keys[@]}" \
    -e RING_MEDIA_SECRET=test-media-secret-test "$client" ring-server
  start ring
  ring=http://127.0.0.1:$(port ring 8081)
  wait_for 20 "the stand-in for ring-server starts" said
}
ring_server

livekit() { # number: starts a LiveKit copy. Its public address ends in 10 + number.
  pod "livekit-$1" --network "$run-inside" --network-alias livekit --network-alias "livekit-$1" \
    -p 127.0.0.1::7880 -e NODE_IP="$net.1$1" -e LIVEKIT_RTC_USE_EXTERNAL_IP=false \
    -e LIVEKIT_KEYS="$key: $secret" -e LIVEKIT_WEBHOOK_API_KEY=$key \
    -e LIVEKIT_REDIS_ADDRESS=valkey:6379 \
    --entrypoint /livekit-server "$image" --config /etc/livekit.yaml
  docker network connect --ip "$net.1$1" --alias livekit --alias "livekit-$1" "$run-outside" \
    "$run-livekit-$1"
  start "livekit-$1"
  wait_for 30 "LiveKit $1 starts" curl -fs "http://127.0.0.1:$(port "livekit-$1" 7880)/"
}
node_of() { # number: the name LiveKit gave this copy
  docker logs "$run-livekit-$1" 2>&1 | grep 'starting LiveKit server' | tail -1 |
    sed 's/.*"nodeID":"\([^"]*\)".*/\1/'
}
media() { # number, more docker-run-options…: starts a ring-media copy
  pod "media-$1" --network "$run-inside" -p 127.0.0.1::8080 \
    -e RING_MEDIA_SERVER_URL=ws://ring:8081/internal/media \
    -e RING_MEDIA_SECRET=test-media-secret-test -e RING_LIVEKIT_URL=ws://livekit:7880 \
    -e RING_S3_BUCKET=ring-test -e RING_S3_PREFIX=test/ -e AWS_ENDPOINT_URL=http://s3:9090 \
    -e AWS_REGION=us-east-1 -e AWS_ACCESS_KEY_ID=test -e AWS_SECRET_ACCESS_KEY=test \
    "${@:2}" --entrypoint /ring-media "$image"
  start "media-$1"
  wait_for 30 "ring-media $1 is ready" ready "media-$1"
}
ready() { curl -fs "http://127.0.0.1:$(port "$1" 8080)/readyz"; }
worker_of() { # number: the worker_id of a ring-media copy
  docker logs "$run-media-$1" 2>&1 | grep '"this worker"' | sed 's/.*"worker_id":"\([^"]*\)".*/\1/'
}
record() { curl -fs -X POST "$ring/test/start/$(worker_of "$1")/$2"; }  # copy, ring
stop_recording() { curl -fs -X POST "$ring/test/stop/$(worker_of "$1")/$2"; }

person() { # ring, name, hz, seconds, [LiveKit copy]
  docker run -d --name "$run-$1-$2" --network "$run-outside" "${keys[@]}" "$client" \
    join "ws://livekit${5:+-$5}:7880" "$1" "$2" "$3" "$4" >/dev/null
}
log() { docker logs "$run-$1" 2>&1; }  # ring-name
hears() { log "$1" | grep -q "hears $2 "; }
hosted() { # ring: "node turn-addresses", asked by somebody outside
  docker run --rm --network "$run-outside" "${keys[@]}" "$client" node ws://livekit:7880 "$1" \
    2>/dev/null
}
host_of() { # ring: which of our LiveKit copies has the call
  local node
  node=$(hosted "$1" | cut -d' ' -f1)
  [ -n "$node" ] || return 1
  for n in 1 2 3 4 5 6 7 8 9; do
    docker inspect "$run-livekit-$n" >/dev/null 2>&1 || continue
    if [ "$(node_of $n)" = "$node" ]; then echo $n; return 0; fi
  done
  return 1
}
people() { # ring: everything these people saw
  for name in $(docker ps -a --filter "name=^$run-$1-" --format '{{.Names}}' | sort); do
    docker logs "$name" 2>&1 | sed "s/^/    ${name##*-}: /"
  done
}
gap() { # ring-name, other: the longest time the other one was not heard, in tenths of a second
  log "$1" | sed -n "s/.*total: heard $2 for .* longest gap \([0-9]*\)\.\([0-9]\) s.*/\1\2/p" |
    sed 's/^0*\(.\)/\1/'
}
no_gap() { # ring, name, other
  local longest
  longest=$(gap "$1-$2" "$3")
  if [ -n "$longest" ] && [ "$longest" -le 5 ]; then
    ok "$2 heard $3 all the time (longest gap $longest tenths of a second)"
  else
    bad "$2 did not hear $3 for ${longest:-?} tenths of a second"
  fi
}
usage() {
  docker stats --no-stream --format '    {{.Name}} {{.MemUsage}} {{.CPUPerc}}' |
    grep -E 'livekit|media' | sed "s/$run-//"
}
recording() { # copy, ring, least seconds, longest gap, hz…: what is in the finished recording
  curl -fs -X POST "$ring/test/convert/$(worker_of "$1")/$2"
  wait_for 60 "the recording of $2 becomes a WAV" converted "$2" || return 1
  local result heard hole
  result=$(docker run --rm --network "$run-inside" "$client" listen \
    "http://s3:9090/ring-test/test/converted/$2.wav" "${@:5}" 2>&1)
  echo "  in the recording:"
  echo "$result" | sed 's/^/    /'
  for hz in "${@:5}"; do
    heard=$(echo "$result" | sed -n "s/^$hz Hz: \([0-9]*\)\..*/\1/p")
    hole=$(echo "$result" | sed -n "s/^$hz Hz: .* longest gap \([0-9]*\)\..*/\1/p")
    [ "$3" -gt 0 ] || continue # only to see what is there
    if [ "${heard:-0}" -ge "$3" ] && [ "${hole:-9999}" -le "$4" ]; then
      ok "$hz Hz is in it for at least $3 s, without a gap of more than $4 s"
    else
      bad "$hz Hz should be in it for at least $3 s, without a gap of more than $4 s"
    fi
  done
}
converted() { said | grep -q "converted/$1.wav"; }
finished() { said | grep -q "\"recording.finished\",\"ringid\":\"$1\""; }

livekit 1
livekit 2
media 1
media 2
say "Two copies of LiveKit and of ring-media run. Idle for 10 s:"
sleep 10
usage

# ── Two people who arrive at different LiveKit copies ─────────────────────────────────────────────
hear() {
  say "hear: a arrives at LiveKit 1 and b at LiveKit 2"
  person hear a 500 25 1
  person hear b 900 25 2
  wait_for 15 "a hears b" hears hear-a b && ok "a hears b"
  wait_for 15 "b hears a" hears hear-b a && ok "b hears a"
  local at answer host
  answer=$(hosted hear)
  host=$(host_of hear)
  echo "  the call is on LiveKit $host; its answer: $answer"
  at="turn:$net.1$host:3478"
  case "$answer" in
    *" $at"*) ok "TURN is at that copy's own public address, $at" ;;
    *) bad "TURN is not at $at" ;;
  esac
  sleep 20
  people hear
}

# ── A recording whose worker is killed ────────────────────────────────────────────────────────────
recording_part() {
  say "recording: ring-media 1 records and is killed after 50 s; ring-media 2 goes on"
  person rec a 500 90
  person rec b 900 90
  wait_for 15 "a hears b" hears rec-a b
  record 1 rec
  sleep 20
  echo "  with one call:"
  usage
  sleep 30
  docker kill "$run-media-1" >/dev/null
  record 2 rec
  sleep 25
  stop_recording 2 rec
  wait_for 60 "the recording is finished" finished rec
  said | grep 'recording.finished' | grep '"rec"' | sed 's/^/    /'
  recording 2 rec 45 0 500 900
  local left
  left=$(curl -fs "http://127.0.0.1:$(port s3 9090)/ring-test?list-type=2&prefix=test/pieces/" | grep -c '<Key>' || true)
  if [ "$left" = 0 ]; then ok "no pieces are left"; else bad "pieces are left"; fi
  docker rm -f "$run-media-1" >/dev/null
  media 1
}

# ── A call that ends while no worker runs ─────────────────────────────────────────────────────────
orphaned() {
  say "orphaned: every ring-media copy is killed, then the call ends, then a new copy starts"
  person orphaned a 500 45
  person orphaned b 900 45
  wait_for 15 "a hears b" hears orphaned-a b
  record 1 orphaned
  sleep 38
  docker rm -f "$run-media-1" "$run-media-2" >/dev/null
  wait_for 60 "the call ends" stopped orphaned-a
  wait_for 60 "the call ends" stopped orphaned-b
  media 1
  media 2
  curl -fs -X POST "$ring/test/finish/$(worker_of 2)/orphaned"
  wait_for 60 "the recording is finished" finished orphaned && ok "the recording is finished"
  recording 2 orphaned 8 0 500 900
}

# ── A call that lasts longer than a stopping worker may wait ──────────────────────────────────────
limit() {
  say "limit: ring-media 4 may wait 10 s after SIGTERM, and its call lasts longer"
  media 4 -e RING_MEDIA_DRAIN_SECONDS=10
  person limit a 500 60
  person limit b 900 60
  wait_for 15 "a hears b" hears limit-a b
  record 4 limit
  sleep 20
  docker kill -s TERM "$run-media-4" >/dev/null
  sleep 5
  check "it still runs after 5 s" running media-4
  wait_for 25 "it leaves its call" stopped media-4 && ok "it left its call"
  record 2 limit
  wait_for 60 "the call ends" stopped limit-a
  stop_recording 2 limit
  wait_for 60 "the recording is finished" finished limit && ok "the recording is finished"
  recording 2 limit 45 0 500 900
  docker rm -f "$run-media-4" >/dev/null
}

# ── ring-server is away for half a minute ─────────────────────────────────────────────────────────
server_away() {
  say "server_away: ring-server is killed during a call and comes back after 30 s with nothing kept"
  person away a 500 75
  person away b 900 60
  wait_for 15 "a hears b" hears away-a b
  record 1 away
  sleep 5
  docker rm -f "$run-ring" >/dev/null
  sleep 5
  if ready media-1; then bad "ring-media is still ready"; else ok "ring-media is not ready without it"; fi
  sleep 25
  ring_server
  wait_for 30 "ring-media connects again" ready media-1 && ok "ring-media 1 connected again"
  wait_for 30 "ring-media connects again" ready media-2 && ok "ring-media 2 connected again"
  # Its hello names the call it still records.
  if said | grep "$(worker_of 1)" | grep -q '"active_rings":\["away"\]'; then
    ok "ring-server hears which call it has"
  else
    bad "ring-server does not hear which call it has"
  fi
  wait_for 60 "the call ends" stopped away-a
  no_gap away a b
  no_gap away b a
  people away
  stop_recording 1 away
  wait_for 60 "the recording is finished" finished away && ok "the recording is finished"
  recording 1 away 45 0 500
}

# ── An update during a call ───────────────────────────────────────────────────────────────────────
update() {
  say "update: new copies start beside the old ones, the old ones get SIGTERM"
  person old a 500 100
  person old b 900 100
  wait_for 15 "a hears b" hears old-a b
  record 1 old
  local host
  host=$(host_of old)
  echo "  the call is on LiveKit $host"
  livekit 3
  livekit 4
  media 3
  for old in livekit-1 livekit-2 media-1 media-2; do docker kill -s TERM "$run-$old" >/dev/null; done
  sleep 5
  if ready media-1; then bad "ring-media 1 is still ready"; else ok "ring-media 1 is not ready any more"; fi
  check "ring-media 1 still runs, because it has a call" running media-1
  check "ring-media 2 ended, because it had none" stopped media-2
  check "LiveKit $host still runs, because it has the call" running "livekit-$host"
  person new c 500 40
  person new d 900 40
  wait_for 15 "c hears d" hears new-c d && ok "a second call works"
  local second
  second=$(host_of new)
  echo "  the second call is on LiveKit $second"
  if [ "$second" -ge 3 ]; then ok "it is on a new copy"; else bad "it is on an old copy"; fi
  record 3 new
  person old late 1300 40
  wait_for 15 "somebody who joins the first call now is heard" hears old-a late &&
    ok "somebody who joins the first call now is heard"
  wait_for 90 "the first call ends" stopped old-a
  wait_for 90 "the first call ends" stopped old-b
  no_gap old a b
  no_gap old b a
  people old
  stop_recording 1 old
  wait_for 60 "the recording of the first call is finished" finished old
  recording 3 old 80 0 500 900
  wait_for 60 "ring-media 1 ends after its call" stopped media-1 && ok "ring-media 1 ended after its call"
  wait_for 60 "LiveKit $host ends after its call" stopped "livekit-$host" &&
    ok "LiveKit $host ended after its call"
  stop_recording 3 new
  docker rm -f "$run-livekit-1" "$run-livekit-2" "$run-media-1" "$run-media-2" >/dev/null
}

# ── What nobody had tested: these three only write down what happens ──────────────────────────────
copies() { docker ps --filter "name=^$run-livekit-" --format '{{.Names}}' | sed 's/.*-//' | sort; }

killed() {
  say "killed: the LiveKit copy that has a call is killed"
  person killed a 500 90
  person killed b 900 90
  wait_for 15 "a hears b" hears killed-a b
  local worker host
  worker=$(media_copy)
  record "$worker" killed
  sleep 10
  host=$(host_of killed)
  echo "  $(date -u +%H:%M:%S) killing LiveKit $host"
  docker kill "$run-livekit-$host" >/dev/null
  docker rm -f "$run-livekit-$host" >/dev/null
  wait_for 120 "the call ends" stopped killed-a
  wait_for 120 "the call ends" stopped killed-b
  people killed
  stop_recording "$worker" killed
  wait_for 60 "the recording is finished" finished killed
  recording "$worker" killed 0 9998 500 900
  livekit "$host"
}

emptied() {
  say "emptied: Valkey loses everything during a call, and somebody joins it afterwards"
  valkey_part emptied docker exec "$run-valkey" valkey-cli flushall
}
restarted() {
  say "restarted: Valkey is restarted during a call and starts empty, and somebody joins it afterwards"
  valkey_part restarted sh -c "docker kill $run-valkey && sleep 5 && docker start $run-valkey"
}
valkey_part() { # ring, command…
  person "$1" a 500 75
  person "$1" b 900 75
  wait_for 15 "a hears b" hears "$1-a" b
  local worker
  worker=$(media_copy)
  record "$worker" "$1"
  sleep 5
  echo "  the call is on LiveKit $(host_of "$1")"
  echo "  $(date -u +%H:%M:%S) now"
  "${@:2}" >/dev/null
  sleep 10
  echo "  $(date -u +%H:%M:%S) c joins the same call"
  person "$1" c 1300 40
  person "$1-other" d 500 20
  person "$1-other" e 900 20
  sleep 15
  echo "  asked now, the call is on LiveKit $(host_of "$1" || echo '?')"
  if hears "$1-other-d" e; then echo "  a new call works"; else echo "  a new call does NOT work"; fi
  wait_for 90 "the call ends" stopped "$1-a"
  wait_for 90 "the call ends" stopped "$1-c"
  people "$1"
  stop_recording "$worker" "$1"
  wait_for 60 "the recording is finished" finished "$1"
  recording "$worker" "$1" 0 9998 500 900 1300
}
media_copy() { # a ring-media copy that is ready
  for n in 1 2 3; do
    if docker inspect "$run-media-$n" >/dev/null 2>&1 && ready "media-$n" >/dev/null 2>&1; then echo $n; return; fi
  done
}

# From here on a failure is counted, and the rest is still tested.
set +e
for part in $parts; do
  case "$part" in
    recording) recording_part ;;
    hear | orphaned | limit | server_away | update | killed | emptied | restarted) "$part" ;;
    *) echo "no part is called $part" && exit 2 ;;
  esac
done

say "done: $checked checks passed, $failures failed"
[ "$failures" -eq 0 ] && [ "$checked" -gt 0 ]
