#!/bin/bash
# Tests ring-move-data against a real Postgres and an S3 server, both in containers that are gone
# again afterwards. Needs Docker and Rust.
set -euo pipefail
cd "$(dirname "$0")/../.."

run="ring-pods-move-$$"
trap 'docker rm -fv "$run-postgres" "$run-s3" >/dev/null 2>&1 || true' EXIT

docker run -d --name "$run-postgres" -e POSTGRES_PASSWORD=test -p 127.0.0.1::5432 \
  postgres:18-alpine -c fsync=off >/dev/null
docker run -d --name "$run-s3" -e COM_ADOBE_TESTING_S3MOCK_STORE_INITIAL_BUCKETS=ring-test \
  -p 127.0.0.1::9090 adobe/s3mock >/dev/null

port() { docker port "$run-$1" "$2/tcp" | head -1 | sed 's/.*://'; }
for _ in $(seq 60); do
  docker exec "$run-postgres" pg_isready -q -h 127.0.0.1 -U postgres && break
  sleep 1
done
s3="http://127.0.0.1:$(port s3 9090)"
for _ in $(seq 60); do
  curl -fs -o /dev/null "$s3/ring-test?list-type=2" && break
  sleep 1
done

RING_TEST_DATABASE_URL="postgres://postgres:test@127.0.0.1:$(port postgres 5432)/postgres" \
  RING_TEST_S3_ENDPOINT="$s3" \
  cargo test -p silicon-ring-move-data --locked -- "$@"
