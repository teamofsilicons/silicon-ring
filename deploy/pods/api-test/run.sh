#!/bin/bash
# Calls every address of Ring's API against two copies of the finished image, which take turns, with a read-only disk, an
# empty Postgres, an S3 stand-in, and stand-ins for Accounts, Ting and LiveKit. Then:
#
#   restart.py   kills every copy in the middle of work, starts them again with nothing kept, and looks whether
#                everything is still there
#   several.py   single copies lose their connection, die, and are replaced by an update while people use them
#
# Nothing leaves the test's own network, and everything is removed at the end, also after a failure.
#
#   deploy/pods/api-test/run.sh IMAGE
#   COPIES=1 deploy/pods/api-test/run.sh IMAGE       the first two with one copy
#   OLD_IMAGE=… deploy/pods/api-test/run.sh IMAGE    the update starts from this image, not from the same one
#
# IMAGE may also be the program itself: a file built for Linux and this machine's processor.
set -euo pipefail

image=${1:?"say which image to test"}
here=$(cd "$(dirname "$0")" && pwd)
router=$here/../../../crates/ring-server/src/router.rs
name=ring-api-test-$$
containers=()
copies=$(seq "${COPIES:-2}")
old=("${OLD_IMAGE:-$image}")

clean_up() {
  local result=$?
  if [ "$result" -ne 0 ]; then
    for copy in 1 2 3 4; do
      docker inspect "$name-ring-$copy" >/dev/null 2>&1 || continue
      echo "--- last lines of copy $copy"
      docker logs --tail 40 "$name-ring-$copy" 2>&1 | cut -c1-400 || true
    done
  fi
  [ "${#containers[@]}" -eq 0 ] || docker rm -f -v "${containers[@]}" >/dev/null 2>&1 || true
  docker network rm "$name" >/dev/null 2>&1 || true
  docker volume rm "$name" >/dev/null 2>&1 || true
  exit "$result"
}
trap clean_up EXIT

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
# The test plays the load balancer, so the copies believe what it says about a caller's address.
proxies=$(docker network inspect -f '{{range .IPAM.Config}}{{.Subnet}},{{end}}' "$name")
start postgres -e POSTGRES_PASSWORD=test -e POSTGRES_DB=ring postgres:18-alpine
start s3 -e COM_ADOBE_TESTING_S3MOCK_STORE_INITIAL_BUCKETS=ring-test -e initialBuckets=ring-test adobe/s3mock

# Copied in, not mounted: the machine that runs Docker may not see this folder.
python=(--read-only --tmpfs /tmp -e PYTHONDONTWRITEBYTECODE=1 -w /test)
containers+=("$name-files")
docker volume create "$name" >/dev/null
docker create --name "$name-files" -v "$name:/test" python:3.13-alpine >/dev/null
docker cp -q "$here/." "$name-files:/test"
docker cp -q "$router" "$name-files:/test/router.rs"
ring=("$image")
if [ -f "$image" ]; then
  docker cp -q "$image" "$name-files:/test/ring-server"
  ring=(-v "$name:/test:ro" --entrypoint /test/ring-server gcr.io/distroless/cc-debian13:nonroot)
  [ -n "${OLD_IMAGE:-}" ] || old=("${ring[@]}")
fi
start stand-ins "${python[@]}" -v "$name:/test:ro" python:3.13-alpine python stand_ins.py

# RING_ALLOW_INSECURE_HTTP is only for the stand-ins, which have no certificates.
settings=(
  -e TRUSTED_PROXY_NETWORKS="${proxies%,}"
  -e DATABASE_URL="postgres://postgres:test@postgres:5432/ring"
  -e RING_ALLOW_INSECURE_HTTP=1
  -e SILICON_RING_BACKEND_URL=http://ring-1:8080
  -e SILICON_RING_URL=http://site:3000
  -e SILICON_ACCOUNTS_BACKEND_URL=http://stand-ins:8090
  -e SILICON_TING_BACKEND_URL=http://stand-ins:8091
  -e RING_LIVEKIT_URL=http://stand-ins:8092
  -e RING_LIVEKIT_PUBLIC_URL=ws://stand-ins:8092
  -e RING_LIVEKIT_API_KEY=test-key
  -e RING_LIVEKIT_API_SECRET=test-secret-test-secret-test-secret
  -e RING_MEDIA_SECRET=test-media-secret-test
  -e RING_ACCOUNTS_APP_SECRET=test-app-secret
  -e RING_ACCOUNTS_WEBHOOK_SECRET=test-webhook-secret
  -e RING_ENCRYPTION_KEY="$(printf '0%.0s' $(seq 63))1"
  -e RING_S3_BUCKET=ring-test
  -e AWS_ENDPOINT_URL_S3=http://s3:9090
  -e AWS_REGION=us-east-1
  -e AWS_ACCESS_KEY_ID=test
  -e AWS_SECRET_ACCESS_KEY=test
)

wait_for Postgres docker exec "$name-postgres" pg_isready -U postgres -d ring -h 127.0.0.1
docker run --rm --name "$name-migrate" --network "$name" --read-only "${settings[@]}" "${ring[@]}" migrate
start_ring() { # copy
  start "ring-$1" --read-only --tmpfs /tmp --memory 256m --cpus 0.5 "${settings[@]}" "${ring[@]}" serve
}
ask() { docker exec "$name-stand-ins" python -c "import urllib.request as u; u.urlopen('$1', timeout=2)"; }

public= internal= names=()
for copy in $copies; do
  start_ring "$copy"
  public+=",http://ring-$copy:8080"
  internal+=",http://ring-$copy:8081"
  names+=("$name-ring-$copy")
done
for copy in $copies; do
  wait_for "copy $copy" ask "http://ring-$copy:8080/readyz"
done
wait_for "the S3 stand-in" ask http://s3:9090/
echo "memory when idle: $(docker stats --no-stream --format '{{.MemUsage}}' "${names[@]}" | tr '\n' ' ')"

tester=(
  --network "$name" "${python[@]}" -v "$name:/test:ro" -e PYTHONUNBUFFERED=1
  -e RING_MEDIA_SECRET=test-media-secret-test
  -e RING_LIVEKIT_API_KEY=test-key -e RING_LIVEKIT_API_SECRET=test-secret-test-secret-test-secret
  -e RING_ACCOUNTS_WEBHOOK_SECRET=test-webhook-secret
  python:3.13-alpine python
)
result=0
addresses=(-e RING_COPIES="${public#,}" -e RING_INTERNAL_COPIES="${internal#,}")
docker run --rm --name "$name-tester" "${addresses[@]}" "${tester[@]}" api_test.py router.rs || result=1

echo "=== the server is killed and stopped in the middle of work"
containers+=("$name-restart")
docker run -d --name "$name-restart" "${addresses[@]}" "${tester[@]}" restart.py >/dev/null
asked() { # what the test asked for; false when it ended before that
  for _ in $(seq 400); do
    if docker logs "$name-restart" 2>&1 | grep -q "^$1"; then return 0; fi
    [ "$(docker inspect -f '{{.State.Running}}' "$name-restart")" = true ] || return 1
    sleep 1
  done
  return 1
}
if asked "STOP killed"; then
  docker kill "${names[@]}" >/dev/null
  asked "START killed" || true
  docker rm -v "${names[@]}" >/dev/null
  for copy in $copies; do start_ring "$copy"; done
fi
if asked "STOP stopped"; then
  docker stop --time 30 "${names[@]}" >/dev/null
  asked "START stopped" || true
  echo "exit code after SIGTERM: $(docker inspect -f '{{.State.ExitCode}}' "${names[@]}" | tr '\n' ' ')"
  docker rm -v "${names[@]}" >/dev/null
  for copy in $copies; do start_ring "$copy"; done
fi
[ "$(docker wait "$name-restart")" = 0 ] || result=1
docker logs "$name-restart" 2>&1

echo "=== single copies die, and an update replaces them all"
docker rm -f -v "${names[@]}" >/dev/null
docker restart "$name-stand-ins" >/dev/null   # it forgets the one-time codes that were used
docker exec "$name-postgres" createdb -U postgres several
settings+=(-e DATABASE_URL="postgres://postgres:test@postgres:5432/several")   # the later one counts
new=("${ring[@]}")
ring=("${old[@]}")
docker run --rm --name "$name-migrate" --network "$name" --read-only "${settings[@]}" "${ring[@]}" migrate
start_ring 1
start_ring 2
for copy in 1 2; do wait_for "copy $copy" ask "http://ring-$copy:8080/readyz"; done
containers+=("$name-several")
docker run -d --name "$name-several" -e RING_COPIES="$(printf 'http://ring-%s:8080,' 1 2 3 4 | sed 's/,$//')" \
  -e RING_INTERNAL_COPIES="$(printf 'http://ring-%s:8081,' 1 2 3 4 | sed 's/,$//')" "${tester[@]}" several.py >/dev/null

act() { # what, copy…: what several.py asks for
  local copy
  case "$1" in
    deafen) # ends the connection on which this copy listens for events
      docker exec "$name-postgres" psql -U postgres -d several -qAtc "SELECT 'connections ended: ' || count(pg_terminate_backend(pid))
        FROM pg_stat_activity WHERE query LIKE 'LISTEN%' AND client_addr = '$(address_of "$2")'" ;;
    kill) docker kill "$name-ring-$2" >/dev/null ;;
    start) docker rm -f -v "$name-ring-$2" >/dev/null && start_ring "$2" ;;
    migrate)
      ring=("${new[@]}")
      docker run --rm --name "$name-migrate" --network "$name" --read-only "${settings[@]}" "${ring[@]}" migrate ;;
    new) for copy in "${@:2}"; do start_ring "$copy"; done ;;
    stop)
      for copy in "${@:2}"; do docker stop --time 30 "$name-ring-$copy" >/dev/null & done
      wait
      for copy in "${@:2}"; do echo "exit code of copy $copy: $(docker inspect -f '{{.State.ExitCode}}' "$name-ring-$copy")"; done ;;
    *) echo "several.py asks for something unknown: $*" && return 1 ;;
  esac
}
address_of() { docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$name-ring-$1"; }
step=1
while true; do
  wanted=$(docker logs "$name-several" 2>&1 | sed -n "s/^DO $step //p")
  if [ -n "$wanted" ]; then
    # shellcheck disable=SC2086 # the words of a line
    act $wanted || result=1
    step=$((step + 1))
  elif [ "$(docker inspect -f '{{.State.Running}}' "$name-several")" = true ]; then
    sleep 0.3
  else
    break
  fi
done
docker logs "$name-several" 2>&1
[ "$(docker wait "$name-several")" = 0 ] || result=1
exit "$result"
