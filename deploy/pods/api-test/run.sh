#!/bin/bash
# Calls every address of Ring's API against two copies of the finished image, with a read-only disk, an empty Postgres,
# an S3 stand-in, and stand-ins for Accounts, Ting and LiveKit. Nothing leaves the test's own network, and everything is
# removed at the end, also after a failure.
#
#   deploy/pods/api-test/run.sh IMAGE
set -euo pipefail

image=${1:?"say which image to test"}
here=$(cd "$(dirname "$0")" && pwd)
router=$here/../../../crates/ring-server/src/router.rs
name=ring-api-test-$$
containers=()

clean_up() {
  local result=$?
  if [ "$result" -ne 0 ]; then
    for copy in 1 2; do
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
start stand-ins "${python[@]}" -v "$name:/test:ro" python:3.13-alpine python stand_ins.py

settings=(
  -e TRUSTED_PROXY_NETWORKS="${proxies%,}"
  -e DATABASE_URL="postgres://postgres:test@postgres:5432/ring"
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
docker run --rm --name "$name-migrate" --network "$name" --read-only "${settings[@]}" "$image" migrate
for copy in 1 2; do
  start "ring-$copy" --read-only --tmpfs /tmp --memory 256m --cpus 0.5 "${settings[@]}" "$image" serve
done

ask() { docker exec "$name-stand-ins" python -c "import urllib.request as u; u.urlopen('$1', timeout=2)"; }
wait_for "copy 1" ask http://ring-1:8080/readyz
wait_for "copy 2" ask http://ring-2:8080/readyz
wait_for "the S3 stand-in" ask http://s3:9090/

echo "memory when idle: $(docker stats --no-stream --format '{{.MemUsage}}' "$name-ring-1" "$name-ring-2" | tr '\n' ' ')"
docker run --rm --name "$name-tester" --network "$name" "${python[@]}" -v "$name:/test:ro" \
  -e RING_MEDIA_SECRET=test-media-secret-test -e RING_LIVEKIT_API_KEY=test-key \
  -e RING_LIVEKIT_API_SECRET=test-secret-test-secret-test-secret \
  -e RING_ACCOUNTS_WEBHOOK_SECRET=test-webhook-secret \
  python:3.13-alpine python api_test.py router.rs
