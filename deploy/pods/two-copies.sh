#!/bin/bash
# Runs two copies of each of Ring's programs from the finished image, on a read-only disk, and holds
# real calls on them: people who play a tone and say whom they hear. Copies get SIGTERM, are killed
# or replaced during a call, and Valkey loses everything. Needs Docker only.
#
#   deploy/pods/two-copies.sh IMAGE [CLIENT]
#   PARTS="hear update" deploy/pods/two-copies.sh IMAGE    only these parts (see the end of this file)
#
#   UDP_PORT=7982 TURN_PORT=3578 deploy/pods/two-copies.sh IMAGE     beside another run on the same machine
#
# When a container starts or ends, Docker forgets every UDP connection of the machine to the ports it
# publishes, whatever their address. So of two runs at the same time each needs ports of its own, or
# people in one stop hearing each other when the other starts a LiveKit copy.
#
# CLIENT is the image of the test client (pod-call). Without it, it is built from this folder first,
# which takes some minutes the first time. It never becomes part of IMAGE.
#
# There are two networks, as there will be: "outside", where people's devices are, and "inside" for
# everything else. All programs are only inside. A LiveKit copy's ports are ports of a public address
# of its own, which belongs to the machine that runs Docker, as on the real servers. So if ring-media
# reaches a call, it does so over LiveKit's private address. (With a second network card for the
# public address LiveKit would mix the two up at some starts, and nobody would hear anything.)
# Callers connect to a load balancer, which gives them one copy after the other. Sound and video then
# go straight to the copy that has the call.
# In the part "alone" no other LiveKit copy can help, and one finds out its public address itself.
#
# `pod-call ring-server` stands in for ring-server's inner port, so that this test can tell the
# workers what to do. Only the parts "server" and "crashed" use the real one. Its API is tested by
# api-test/run.sh.
set -eu
cd "$(dirname "$0")/../.."

run=ring-pods-$$
image=${1:?"say which image to test"}
client=${2:-}
parts=${PARTS:-hear recording orphaned limit server_away balancer alone update killed emptied restarted server crashed}
udp=${UDP_PORT:-7882}         # the first of LiveKit's eleven ports for sound and video
turn=${TURN_PORT:-3478}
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
  docker volume rm "$run-files" >/dev/null 2>&1 || true
  rm -rf "$scratch"
  exit "$result"
}
scratch=$(mktemp -d)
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
# Ranges that are kept for examples: public addresses to LiveKit, and nobody has them. Whoever gets no
# address of its own here gets one from the upper half.
for range in 203.0.113 198.51.100 192.0.2; do
  if docker network create --subnet "$range.0/24" --ip-range "$range.128/25" --gateway "$range.1" \
    -o "com.docker.network.bridge.name=ring-$$" "$run-outside" >/dev/null 2>&1; then
    net=$range
    break
  fi
done
[ -n "$net" ] || { echo "no free address range"; exit 1; }
# The public addresses of LiveKit's copies: 10 + the copy's number. They go away with the network.
docker run --rm --network host --cap-add NET_ADMIN --user 0 --entrypoint sh valkey/valkey:9-alpine \
  -c "for n in 1 2 3 4 5 6 7 8 9; do ip addr add $net.1\$n/32 dev ring-$$ || exit 1; done"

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
  valkey/valkey:9-alpine >/dev/null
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

# Outside, "livekit" is this load balancer. Inside, it is every copy, as in the cluster.
pod balancer --network "$run-inside" -p 127.0.0.1::7000 "$client" balancer
docker network connect --alias livekit "$run-outside" "$run-balancer"
start balancer
balanced=                    # the LiveKit copies that get new connections
balance() {
  # shellcheck disable=SC2086 # one word for each copy
  curl -fs --retry 5 --retry-all-errors -X POST \
    "http://127.0.0.1:$(port balancer 7000)/hosts/$(printf ',livekit-%s' $balanced | cut -c2-)"
}
unbalance() {                # number: this copy gets no new ones from now on
  balanced=$(echo " $balanced " | sed "s/ $1 / /")
  balance
}

# The image's own settings, with other ports if this run has others.
livekit_file=$scratch/livekit.yaml
docker create --name "$run-settings" "$image" >/dev/null
docker cp -q "$run-settings:/etc/livekit.yaml" "$scratch/image.yaml"
docker rm "$run-settings" >/dev/null
sed -e "s/^  udp_port: 7882-7892$/  udp_port: $udp-$((udp + 10))/" -e "s/^  udp_port: 3478$/  udp_port: $turn/" \
  "$scratch/image.yaml" >"$livekit_file"
if ! grep -q "^  udp_port: $udp-$((udp + 10))$" "$livekit_file" || ! grep -q "^  udp_port: $turn$" "$livekit_file"; then
  echo "LiveKit's settings name other ports than 7882-7892 and 3478"
  exit 1
fi
chmod -R a+rX "$scratch"

livekit_pod() { # number, docker-run-options…
  pod "livekit-$1" --network "$run-inside" --network-alias "livekit-$1" \
    -v "$livekit_file:/etc/livekit.yaml:ro" \
    -e LIVEKIT_KEYS="$key: $secret" -e LIVEKIT_WEBHOOK_API_KEY=$key \
    -e LIVEKIT_REDIS_ADDRESS=valkey:6379 "${@:2}" \
    --entrypoint /livekit-server "$image" --config /etc/livekit.yaml
}
livekit() { # number, docker-run-options…: starts a LiveKit copy with a public address of its own
  local at=$net.1$1
  livekit_pod "$1" --network-alias livekit -p 127.0.0.1::7880 -e NODE_IP="$at" \
    -e LIVEKIT_RTC_USE_EXTERNAL_IP=false -p "$at:7880:7880" -p "$at:7881:7881" \
    -p "$at:$udp-$((udp + 10)):$udp-$((udp + 10))/udp" -p "$at:$turn:$turn/udp" "${@:2}"
  start "livekit-$1"
  wait_for 30 "LiveKit $1 starts" curl -fs "http://127.0.0.1:$(port "livekit-$1" 7880)/"
  balanced="$balanced $1"
  balance
}
url() { # [LiveKit copy]: where a caller connects. Without a copy, the load balancer chooses it.
  if [ -n "${1:-}" ]; then echo "ws://$net.1$1:7880"; else echo ws://livekit:7880; fi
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

caller() { # ring, name, hz, seconds, URL, docker-run-options…
  docker run -d --name "$run-$1-$2" --network "$run-outside" "${keys[@]}" "${@:6}" "$client" \
    join "$5" "$1" "$2" "$3" "$4" >/dev/null
}
person() { # ring, name, hz, seconds, [LiveKit copy]
  caller "$1" "$2" "$3" "$4" "$(url "${5:-}")"
}
log() { docker logs "$run-$1" 2>&1; }  # ring-name
hears() { log "$1" | grep -q "hears $2 "; }
hosted() { # ring, [URL]: "node turn-addresses", asked by somebody outside
  docker run --rm --network "$run-outside" "${keys[@]}" "$client" \
    node "${2:-$(url)}" "$1" 2>/dev/null
}
turn_at() { # address, answer of hosted
  case "$2" in
    *" turn:$1:$turn"*) ok "TURN is at that copy's own public address, $1" ;;
    *) bad "TURN is not at $1: $2" ;;
  esac
}
copies() { docker ps --filter "name=^$run-livekit-" --format '{{.Names}}' | sed 's/.*-//' | sort; }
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
recording() { # copy, ring, least seconds, hz…: what is in the finished recording
  curl -fs -X POST "$ring/test/convert/$(worker_of "$1")/$2"
  wait_for 60 "the recording of $2 becomes a WAV" converted "$2" || return 1
  listen "http://s3:9090/ring-test/test/converted/$2.wav" "${@:3}"
}
listen() { # URL, least seconds, hz…: which tones are in a WAV. With 0 seconds it only shows them.
  local result heard hole
  result=$(docker run --rm --network "$run-inside" "$client" listen "$1" "${@:3}" 2>&1)
  echo "  in the recording:"
  echo "$result" | grep -v '^second ' | sed 's/^/    /'
  [ "$2" -gt 0 ] || return 0
  local before=$failures
  for hz in "${@:3}"; do
    heard=$(echo "$result" | sed -n "s/^$hz Hz: \([0-9]*\)\..*/\1/p")
    hole=$(echo "$result" | sed -n "s/^$hz Hz: .* longest gap \([0-9]*\)\..*/\1/p")
    # Another worker's part begins with the moment it needs to hear everybody.
    if [ "${heard:-0}" -ge "$2" ] && [ "${hole:-9999}" -lt 3 ]; then
      ok "$hz Hz is in it for at least $2 s, without a gap of 3 s"
    else
      bad "$hz Hz should be in it for at least $2 s, without a gap of 3 s"
    fi
  done
  [ "$failures" -gt "$before" ] || return 0
  # What it takes to find out why.
  echo "$result" | grep '^second ' | sed 's/^/    /'
  for name in $(docker ps -a --filter "name=^$run-media-" --format '{{.Names}}' | sort); do
    echo "  the log of ${name#"$run-"}"
    docker logs "$name" 2>&1 | grep -v 'no live transcription' | tail -60 | cut -c1-600 | sed 's/^/    /'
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
  local host
  host=$(host_of hear)
  echo "  the call is on LiveKit $host"
  turn_at "$net.1$host" "$(hosted hear)"
  caller hear c 1300 12 "$(url)" -e RELAY_ONLY=1
  wait_for 10 "a hears c, who can use only TURN" hears hear-a c && ok "a hears c, who can use only TURN"
  wait_for 10 "c hears a" hears hear-c a && ok "c hears a"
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
  recording 2 rec 45 500 900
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
  recording 2 orphaned 8 500 900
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
  recording 2 limit 45 500 900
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
  recording 1 away 45 500
}

# ── The same with the real ring-server ────────────────────────────────────────────────────────────
real_server() { # starts it with nothing kept but Postgres and S3
  pod ring --network "$run-inside" --network-alias ring -p 127.0.0.1::8080 "${settings[@]}" "$image" serve
  start ring
  wait_for 60 "ring-server starts" curl -fs "http://127.0.0.1:$(port ring 8080)/readyz"
}
call() { # step, …: a step of call.py
  docker run --rm --network "$run-inside" -v "$run-files:/test:ro" -w /test -e RING_COPIES=http://ring:8080 \
    -e RING_MEDIA_SECRET=test-media-secret-test "${keys[@]}" -e RING_ACCOUNTS_WEBHOOK_SECRET=test-webhook-secret \
    -e PYTHONDONTWRITEBYTECODE=1 python:3.13-alpine python call.py "$@"
}
guest() { # name, hz, seconds, token: a person whose token comes from ring-server
  docker rm -f "$run-real-$1" >/dev/null 2>&1
  docker run -d --name "$run-real-$1" --network "$run-outside" -e LIVEKIT_TOKEN="$4" "$client" \
    join "$(url)" "$ringid" "$1" "$2" "$3" >/dev/null
}
whole_ring() { # the real ring-server with all it needs, in place of the stand-in
  docker rm -f "$run-ring" >/dev/null
  if [ -n "${settings:-}" ]; then
    real_server && wait_for 60 "ring-media connects" media_copy
    return
  fi
  settings=(
    -e DATABASE_URL="postgres://postgres:test@postgres:5432/ring" "${keys[@]}"
    -e SILICON_RING_BACKEND_URL=http://ring:8080 -e SILICON_RING_URL=http://ring:8080
    -e SILICON_ACCOUNTS_BACKEND_URL=http://stand-ins:8090 -e SILICON_TING_BACKEND_URL=http://stand-ins:8091
    -e RING_ALLOW_INSECURE_HTTP=1 -e RING_LIVEKIT_URL=http://livekit:7880
    -e RING_LIVEKIT_PUBLIC_URL=ws://livekit:7880 -e RING_MEDIA_SECRET=test-media-secret-test
    -e RING_ACCOUNTS_APP_SECRET=test-app-secret -e RING_ACCOUNTS_WEBHOOK_SECRET=test-webhook-secret
    -e RING_ENCRYPTION_KEY="$(printf '0%.0s' $(seq 63))1"
    -e RING_S3_BUCKET=ring-test -e RING_S3_PREFIX=test/ -e AWS_ENDPOINT_URL_S3=http://s3:9090
    -e AWS_REGION=us-east-1 -e AWS_ACCESS_KEY_ID=test -e AWS_SECRET_ACCESS_KEY=test
  )
  docker run -d --name "$run-postgres" --network "$run-inside" --network-alias postgres \
    -e POSTGRES_PASSWORD=test -e POSTGRES_DB=ring postgres:18-alpine >/dev/null
  # Copied in, not mounted: the machine that runs Docker may not see this folder.
  docker volume create "$run-files" >/dev/null
  docker create --name "$run-files" -v "$run-files:/test" python:3.13-alpine >/dev/null
  docker cp -q deploy/pods/api-test/. "$run-files:/test"
  docker cp -q deploy/pods/call.py "$run-files:/test"
  docker run -d --name "$run-stand-ins" --network "$run-inside" --network-alias stand-ins \
    -v "$run-files:/test:ro" -w /test -e PYTHONDONTWRITEBYTECODE=1 python:3.13-alpine python stand_ins.py >/dev/null
  wait_for 60 "Postgres starts" docker exec "$run-postgres" pg_isready -U postgres -d ring -h 127.0.0.1
  docker run --rm --network "$run-inside" --read-only "${settings[@]}" "$image" migrate ||
    { bad "ring-server migrate"; return 1; }
  real_server && wait_for 60 "ring-media connects" media_copy
}
server() {
  say "server: the real ring-server is killed during a call and starts again after 30 s"
  whole_ring || return 1
  local ringid ada bob eve ada_identity bob_identity ada_token bob_token eve_token
  eval "$(call start)"
  [ -n "$ringid" ] || { bad "a call starts"; return 1; }
  guest ada 500 110 "$ada_token"
  guest bob 900 110 "$bob_token"
  guest eve 1300 35 "$eve_token"
  wait_for 20 "Ada hears Bob" hears real-ada "$bob_identity" && ok "Ada hears Bob"
  sleep 10
  docker kill "$run-ring" >/dev/null
  docker rm -f "$run-ring" >/dev/null
  echo "  $(date -u +%H:%M:%S) ring-server is gone"
  sleep 30
  check "Eve hung up meanwhile" stopped real-eve
  real_server
  echo "  $(date -u +%H:%M:%S) ring-server is back"
  wait_for 30 "ring-media connects again" media_copy && ok "ring-media connected again"
  eve_left() { call people "$ringid" "$ada" 2>/dev/null | grep -q 'c:eve=left'; }
  wait_for 60 "ring-server notices that Eve left" eve_left && ok "ring-server noticed that Eve left"
  echo "  now: $(call people "$ringid" "$ada" 2>&1)"
  wait_for 90 "the call ends" stopped real-ada
  wait_for 90 "the call ends" stopped real-bob
  people real
  no_gap real ada "$bob_identity"
  no_gap real bob "$ada_identity"
  call leave "$ringid" "$ada" "$bob" 2>/dev/null
  local url
  if url=$(call recording "$ringid" "$ada" 2>/dev/null); then
    ok "the recording is ready"
    listen "$url" 85 500 900
  else
    bad "the recording is not ready"
  fi
  docker rm -f "$run-ring" >/dev/null
  ring_server
}

# ── Every call server is lost ─────────────────────────────────────────────────────────────────────
crashed() {
  lost "the people come back, but later than the recorder" true
  # Two things end a call to which nobody comes back, and each has to do it without the other.
  lost "nobody comes back, and ring-server sees that in LiveKit's rooms" true 120
  # By default LiveKit reads who is there from Valkey, so it names the dead.
  lost "nobody comes back, and the recorder misses them" false 260
  docker rm -f "$run-ring" "$run-livekit-3" "$run-media-3" >/dev/null
  balanced=
  ring_server
  livekit 1
  livekit 2
  media 1
  media 2
}
lost() { # what happens, whether LiveKit asks its rooms, in how many seconds the call has to end by itself
  say "crashed: every call server is lost during a call, and $1"
  whole_ring || return 1
  local ringid ada bob eve ada_identity bob_identity ada_token bob_token began url result heard least=30
  eval "$(call start)"
  [ -n "$ringid" ] || { bad "a call starts"; return 1; }
  call leave "$ringid" "$eve" 2>/dev/null
  guest ada 500 200 "$ada_token"
  guest bob 900 200 "$bob_token"
  wait_for 20 "Ada hears Bob" hears real-ada "$bob_identity" && ok "Ada hears Bob"
  sleep 60
  # All at once and without a word: LiveKit, ring-media, and the phones, which never say that they left.
  docker ps -q --filter "name=^$run-(livekit|media|real)-" | xargs docker kill >/dev/null
  docker ps -aq --filter "name=^$run-(livekit|media)-" | xargs docker rm -f >/dev/null
  balanced=
  echo "  $(date -u +%H:%M:%S) all call servers are gone"
  sleep 30
  livekit 3 -e LIVEKIT_API_ENABLE_PSRPC_FOR_GET_LIST_PARTICIPANTS="$2"
  media 3
  began=$SECONDS
  echo "  $(date -u +%H:%M:%S) a new one runs, with another address"
  sleep 15
  if [ "$2" = true ]; then docker restart "$run-ring" >/dev/null; fi
  if [ -z "${3:-}" ]; then
    guest ada 500 100 "$ada_token"
    guest bob 900 100 "$bob_token"
    wait_for 20 "Ada hears Bob again" hears real-ada "$bob_identity" && ok "Ada hears Bob again"
    sleep 60
    check "the call goes on" on_call "$ringid" "$ada"
    call leave "$ringid" "$ada" 2>/dev/null
    wait_for 60 "the call is over" over "$ringid" "$ada"
    # 34 s from before and 60 s after. A steady tone loses a few of these in the recording's codec.
    least=85
  else
    sleep 15
    check "a new call server alone does not end the call" on_call "$ringid" "$ada"
    if wait_for "$3" "the call ends by itself" over "$ringid" "$ada"; then
      ok "the call ended by itself $((SECONDS - began)) s after the new server was there"
    fi
  fi
  echo "  now: $(call people "$ringid" "$ada" 2>&1)"
  if url=$(call recording "$ringid" "$ada" 2>/dev/null); then
    ok "the recording is ready"
    result=$(docker run --rm --network "$run-inside" "$client" listen "$url" 500 900 2>&1)
    echo "$result" | sed 's/^/    /'
    for hz in 500 900; do
      heard=$(echo "$result" | sed -n "s/^$hz Hz: \([0-9]*\)\..*/\1/p")
      if [ "${heard:-0}" -ge "$least" ]; then ok "$hz Hz is in it for $heard s"; else bad "$hz Hz is in it for only ${heard:-0} s"; fi
    done
    # How the people's sound reached the last recorder, to tell a bad connection from a bad recording.
    log media-3 | grep -o '"seconds":.*' | tail -2 | sed 's/^/    it received: {/' || true
  else
    bad "the recording is not ready"
  fi
}
on_call() { [ "$(call people "$1" "$2" 2>/dev/null | grep -o '=joined' | wc -l)" -eq 2 ]; }
over() { call people "$1" "$2" 2>/dev/null | grep -q '^ended '; }

# ── The load balancer does not wait five hours ────────────────────────────────────────────────────
balancer() {
  say "balancer: it cuts the connections to a stopping copy that still has a call"
  person cut a 500 80
  joined() { log cut-a | grep -q 'joined in'; }
  wait_for 15 "a arrives" joined
  local host other
  host=$(host_of cut)
  other=$(copies | grep -v "^$host\$" | head -1)
  unbalance "$other"
  person cut b 900 70
  wait_for 15 "a hears b" hears cut-a b
  wait_for 15 "b hears a" hears cut-b a
  echo "  the call is on LiveKit $host, and b's connection too"
  docker kill -s TERM "$run-livekit-$host" >/dev/null
  balanced=$other
  balance
  sleep 5
  echo "  $(date -u +%H:%M:%S) cutting the connections to LiveKit $host"
  curl -fs -X POST "http://127.0.0.1:$(port balancer 7000)/cut/livekit-$host"
  wait_for 90 "the call ends" stopped cut-a
  people cut
  after_cut() { log balancer | sed "1,/cut a connection to livekit-$host/d"; }
  after_cut | sed 's/^/    balancer: /'
  if log cut-b | grep -q Reconnecting; then ok "b lost the connection"; else bad "b did not lose the connection"; fi
  if after_cut | grep -q "a connection to livekit-$other"; then
    ok "b connected again through LiveKit $other"
  else
    bad "b did not connect again through LiveKit $other"
  fi
  no_gap cut a b
  no_gap cut b a
  wait_for 60 "LiveKit $host ends after its call" stopped "livekit-$host" &&
    ok "LiveKit $host ended after its call"
  docker rm -f "$run-livekit-$host" >/dev/null
  livekit "$host"
}

# ── One LiveKit copy that knows nothing of others ─────────────────────────────────────────────────
alone() {
  say "alone: one LiveKit copy, a caller who can use only TURN, and a recording"
  # Its own database in Valkey, so that only this copy can get the call.
  livekit 9 -e LIVEKIT_REDIS_DB=1
  unbalance 9
  media 5 -e RING_LIVEKIT_URL=ws://livekit-9:7880
  person ports a 500 45 9
  person ports b 900 45 9
  caller ports c 1300 45 "$(url 9)" -e RELAY_ONLY=1
  record 5 ports
  wait_for 20 "a hears b" hears ports-a b && ok "a hears b"
  wait_for 20 "b hears a" hears ports-b a && ok "b hears a"
  wait_for 20 "a hears c, who can use only TURN" hears ports-a c && ok "a hears c, who can use only TURN"
  wait_for 20 "c hears a" hears ports-c a && ok "c hears a"
  turn_at "$net.19" "$(hosted ports "$(url 9)")"
  wait_for 90 "the call ends" stopped ports-a
  wait_for 90 "the call ends" stopped ports-c
  people ports
  no_gap ports a b
  no_gap ports a c
  no_gap ports c a
  stop_recording 5 ports
  wait_for 60 "the recording is finished" finished ports &&
    ok "ring-media reached the call over the private address"
  recording 5 ports 25 500 900 1300
  docker rm -f "$run-media-5" "$run-livekit-9" >/dev/null

  # As on the real servers, where nobody tells it the address: it asks servers on the internet.
  livekit_pod 8 -e LIVEKIT_REDIS_DB=2 -p 127.0.0.1::7880
  start livekit-8
  wait_for 15 "LiveKit starts and finds its public address" curl -fs "http://127.0.0.1:$(port livekit-8 7880)/" &&
    ok "LiveKit started and asked for its public address"
  log livekit-8 | grep -E 'found external IP|using external IPs|no external IPs' | cut -c1-240 | sed 's/^/    /'
  docker rm -f "$run-livekit-8" >/dev/null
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
  unbalance 1
  unbalance 2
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
  recording 3 old 80 500 900
  wait_for 60 "ring-media 1 ends after its call" stopped media-1 && ok "ring-media 1 ended after its call"
  wait_for 60 "LiveKit $host ends after its call" stopped "livekit-$host" &&
    ok "LiveKit $host ended after its call"
  stop_recording 3 new
  docker rm -f "$run-livekit-1" "$run-livekit-2" "$run-media-1" "$run-media-2" >/dev/null
}

# ── What nobody had tested: these three only write down what happens ──────────────────────────────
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
  unbalance "$host"
  docker rm -f "$run-livekit-$host" >/dev/null
  wait_for 120 "the call ends" stopped killed-a
  wait_for 120 "the call ends" stopped killed-b
  people killed
  stop_recording "$worker" killed
  wait_for 60 "the recording is finished" finished killed
  recording "$worker" killed 0 500 900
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
  recording "$worker" "$1" 0 500 900 1300
}
media_copy() { # a ring-media copy that is ready
  for n in 1 2 3; do
    if docker inspect "$run-media-$n" >/dev/null 2>&1 && ready "media-$n" >/dev/null 2>&1; then echo $n; return; fi
  done
  return 1
}

# From here on a failure is counted, and the rest is still tested.
set +e
for part in $parts; do
  case "$part" in
    recording) recording_part ;;
    hear | orphaned | limit | server_away | server | crashed | balancer | alone | update | killed | emptied | restarted) "$part" ;;
    *) echo "no part is called $part" && exit 2 ;;
  esac
done

say "done: $checked checks passed, $failures failed"
[ "$failures" -eq 0 ] && [ "$checked" -gt 0 ]
