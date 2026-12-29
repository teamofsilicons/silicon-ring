#!/bin/bash
# Every required backend test of a finished image. Ends with 0 only if all of them ran and passed. Needs Docker and nothing else.
#
#   deploy/pods/test.sh IMAGE
#   CLIENT=ring-pod-call deploy/pods/test.sh IMAGE     with a test client that is built already
#   PARTS="hear update" deploy/pods/test.sh IMAGE      of the calls only these parts
set -uo pipefail

image=${1:?"say which image to test"}
cd "$(dirname "$0")" || exit 1

result=0
for test in api-test/run.sh move-test.sh; do
  echo "=== $test"
  if [ ! -f "$test" ]; then
    echo "$test is missing, so this image is not tested"
    result=1
  elif ! bash "$test" "$image"; then
    echo "=== $test failed"
    result=1
  fi
done

# The real calls take almost half an hour, most of it waiting. So they run in two lanes, each with networks,
# copies and callers of its own. Every part of two-copies.sh belongs to one lane.
client=${CLIENT:-ring-pod-call}
if [ -z "${CLIENT:-}" ] && ! docker build -q -t "$client" --target pod-call ../..; then
  echo "=== the test client could not be built"
  exit 1
fi
calls() { # lane, parts
  echo "=== two-copies.sh, lane $1: $2"
  UDP_PORT=$((7782 + 100 * $1)) TURN_PORT=$((3378 + 100 * $1)) PARTS=$2 bash two-copies.sh "$image" "$client" 2>&1 | sed "s/^/[$1] /"
}
lanes=()
if [ -n "${PARTS:-}" ]; then
  calls 1 "$PARTS" &
  lanes+=($!)
else
  calls 1 "hear recording orphaned limit server_away balancer alone update emptied" &
  lanes+=($!)
  calls 2 "killed restarted server crashed" &
  lanes+=($!)
fi
for lane in "${lanes[@]}"; do
  if ! wait "$lane"; then
    echo "=== two-copies.sh failed"
    result=1
  fi
done
if [ "$result" -eq 0 ]; then echo "=== all backend tests passed"; fi
exit "$result"
