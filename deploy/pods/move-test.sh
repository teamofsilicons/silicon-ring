#!/bin/bash
# The move from Ring 1.3.0 to pods, with a made-up database that has every kind of record: `ring-server migrate`, then
# ring-move-data with its own comparison, a second run, and the server on the copy, read through its API (move_test.py).
# Nothing leaves the test's own network, and everything is removed at the end, also after a failure. Needs Docker only.
#
#   deploy/pods/move-test.sh IMAGE
#   RING_SERVER=… RING_MOVE_DATA=… deploy/pods/move-test.sh     the programs from two places
#
# RING_SERVER and RING_MOVE_DATA each name an image that has the program in its top folder, or the program itself, a
# file built for Linux and this machine's processor. IMAGE is what they are when they are not set.
set -euo pipefail

server=${RING_SERVER:-${1:?"say which image to test"}}
mover=${RING_MOVE_DATA:-${1:?"say which image has ring-move-data"}}
here=$(cd "$(dirname "$0")" && pwd)
name=ring-move-test-$$
containers=()
failed=0
answer=$(mktemp)

clean_up() {
  local result=$?
  rm -f "$answer"
  if [ "$result" -ne 0 ]; then
    echo "--- last lines of the server"
    docker logs --tail 40 "$name-ring-1" 2>&1 | cut -c1-400 || true
  fi
  [ "${#containers[@]}" -eq 0 ] || docker rm -f -v "${containers[@]}" >/dev/null 2>&1 || true
  docker network rm "$name" >/dev/null 2>&1 || true
  docker volume rm "$name" >/dev/null 2>&1 || true
  exit "$result"
}
trap clean_up EXIT

ok() { echo "  ok: $*"; }
bad() {
  echo "  FAILED: $*"
  failed=$((failed + 1))
}

# start NAME-ON-THE-NETWORK docker-run-options…
start() {
  containers+=("$name-$1")
  docker run -d --name "$name-$1" --network "$name" --network-alias "$1" "${@:2}" >/dev/null
}

wait_for() { # what, command…
  for _ in $(seq 60); do
    if "${@:2}" >/dev/null 2>&1; then return 0; fi
    sleep 1
  done
  echo "$1 did not start"
  return 1
}

docker network create "$name" >/dev/null
start postgres -e POSTGRES_PASSWORD=test -e POSTGRES_DB=ring postgres:18-alpine
start s3 -e COM_ADOBE_TESTING_S3MOCK_STORE_INITIAL_BUCKETS=ring-test -e initialBuckets=ring-test adobe/s3mock

# Copied in, not mounted: the machine that runs Docker may not see this folder.
docker volume create "$name" >/dev/null
containers+=("$name-files")
docker create --name "$name-files" -v "$name:/test" python:3.13-alpine >/dev/null
docker cp -q "$here/api-test/." "$name-files:/test"
docker cp -q "$here/move_test.py" "$name-files:/test/move_test.py"
docker cp -q "$here/../../crates/ring-move-data/tests/version_5.sql" "$name-files:/test/version_5.sql"

# program NAME IMAGE-OR-FILE: puts the end of a `docker run` line, up to the program's own arguments, into `run`.
program() {
  run=(--entrypoint "/$1" "$2")
  if [ -f "$2" ]; then
    docker cp -q "$2" "$name-files:/test/$1"
    run=(-v "$name:/test:ro" --entrypoint "/test/$1" gcr.io/distroless/cc-debian13:nonroot)
  fi
}
program ring-server "$server"
serve=("${run[@]}")
program ring-move-data "$mover"
move=("${run[@]}")

python=(--read-only --tmpfs /tmp -e PYTHONDONTWRITEBYTECODE=1 -e PYTHONUNBUFFERED=1 -w /test)
start stand-ins "${python[@]}" -v "$name:/test:ro" python:3.13-alpine python stand_ins.py

# What the server and ring-move-data both need. The prefix is the one the old server has: it is part of every file name
# in the records.
storage=(
  -e DATABASE_URL="postgres://postgres:test@postgres:5432/ring"
  -e RING_S3_BUCKET=ring-test -e RING_S3_PREFIX=production/ -e AWS_ENDPOINT_URL_S3=http://s3:9090
  -e AWS_REGION=us-east-1 -e AWS_ACCESS_KEY_ID=test -e AWS_SECRET_ACCESS_KEY=test
)
secrets=(
  -e RING_ENCRYPTION_KEY="$(printf '0%.0s' $(seq 63))1" -e RING_MEDIA_SECRET=test-media-secret-test
  -e RING_LIVEKIT_API_KEY=test-key -e RING_LIVEKIT_API_SECRET=test-secret-test-secret-test-secret
  -e RING_ACCOUNTS_WEBHOOK_SECRET=test-webhook-secret
)
# RING_ALLOW_INSECURE_HTTP is only for the stand-ins, which have no certificates.
settings=(
  "${storage[@]}" "${secrets[@]}"
  -e RING_ALLOW_INSECURE_HTTP=1 -e RING_ACCOUNTS_APP_SECRET=test-app-secret
  -e TRUSTED_PROXY_NETWORKS="$(docker network inspect -f '{{(index .IPAM.Config 0).Subnet}}' "$name")"
  -e SILICON_RING_BACKEND_URL=http://ring-1:8080 -e SILICON_RING_URL=http://site:3000
  -e SILICON_ACCOUNTS_BACKEND_URL=http://stand-ins:8090 -e SILICON_TING_BACKEND_URL=http://stand-ins:8091
  -e RING_LIVEKIT_URL=http://stand-ins:8092 -e RING_LIVEKIT_PUBLIC_URL=ws://stand-ins:8092
)

ask() { docker exec "$name-stand-ins" python -c "import urllib.request as u; u.urlopen('$1', timeout=2)"; }
test_it() { # make | read
  docker run --rm --name "$name-$1" --network "$name" "${python[@]}" -v "$name:/test" "${secrets[@]}" \
    -e RING_S3_PREFIX=production/ python:3.13-alpine python move_test.py "$1"
}
move_data() { # its arguments; what it says also goes to $said
  local result=0
  said=$(docker run --rm --name "$name-move" --network "$name" --read-only --tmpfs /tmp -v "$name:/old:ro" \
    "${storage[@]}" "${move[@]}" "$@" 2>&1) || result=$?
  printf '%s\n' "$said" | sed 's/^/  /'
  return "$result"
}
made() { docker exec "$name-stand-ins" cat "/test/made/$1"; }
# Everything Postgres holds. A dump has a line with a random word at each end.
everything() { docker exec "$name-postgres" pg_dump -U postgres --data-only ring | grep -v restrict | cksum; }
# Counts every table and lists every link and file name, with the same question the old database answered. Nothing of
# ring-move-data is part of this.
same() { # what
  made same.sql | docker exec -i "$name-postgres" psql -U postgres -d ring -At | LC_ALL=C sort >"$answer"
  if [ -s "$answer" ] && made same.txt | diff - "$answer"; then
    ok "$1: every table has as many rows, and links and file names are unchanged"
  else
    bad "$1: Postgres (>) is not the same as the old database (<)"
  fi
}

wait_for Postgres docker exec "$name-postgres" pg_isready -U postgres -d ring -h 127.0.0.1
wait_for "the stand-ins" ask http://stand-ins:8090/control
wait_for "the S3 stand-in" ask "http://s3:9090/ring-test?list-type=2"

echo "=== a made-up database of Ring 1.3.0"
test_it make
before=$(docker exec "$name-stand-ins" sha256sum /test/made/ring.sqlite3)

echo "=== ring-server migrate, then ring-move-data"
docker run --rm --name "$name-migrate" --network "$name" --read-only "${settings[@]}" "${serve[@]}" migrate
old=(--from /old/made/ring.sqlite3 --media-dir /old/made/media)
move_data "${old[@]}"
same "after the move"
first=$(everything)

echo "=== a second run, and one that only compares"
move_data "${old[@]}"
if grep -q ' rows as the old database, 0 of them new' <<<"$said" && grep -q ' bytes, 0 of them new' <<<"$said"; then
  ok "the second run found everything there"
else
  bad "the second run copied something"
fi
move_data "${old[@]}" --check-only
if [ "$(everything)" = "$first" ]; then ok "nothing changed"; else bad "Postgres changed"; fi
same "after the second run"
if [ "$(docker exec "$name-stand-ins" sha256sum /test/made/ring.sqlite3)" = "$before" ]; then
  ok "the old database is as it was"
else
  bad "the old database changed"
fi

echo "=== the server on the copy"
start ring-1 --read-only --tmpfs /tmp --memory 256m --cpus 0.5 "${settings[@]}" "${serve[@]}" serve
wait_for "the server" ask http://ring-1:8080/readyz
test_it read || failed=$((failed + 1))
docker stop --time 30 "$name-ring-1" >/dev/null
echo "warnings and errors in its log:"
docker logs "$name-ring-1" 2>&1 | grep -E '"level":"(WARN|ERROR)"' | cut -c1-300 | sort | uniq -c | head -20 || true

echo "=== ring-move-data by mistake, after the server has been used"
used=$(everything)
if move_data "${old[@]}"; then bad "it did not notice"; else ok "it refuses"; fi
if [ "$(everything)" = "$used" ]; then ok "and what people did since then is still there"; else bad "and changed Postgres"; fi

if [ "$failed" -ne 0 ]; then
  echo "=== the move test failed"
  exit 1
fi
echo "=== the move test passed"
