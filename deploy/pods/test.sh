#!/bin/bash
# Every required backend test of a finished image. Ends with 0 only if all of them ran and passed. Needs Docker and nothing else.
#
#   deploy/pods/test.sh IMAGE
#   CLIENT=ring-pod-call deploy/pods/test.sh IMAGE     with a test client that is built already
set -uo pipefail

image=${1:?"say which image to test"}
cd "$(dirname "$0")" || exit 1

result=0
for test in api-test/run.sh move-test.sh two-copies.sh; do
  echo "=== $test"
  if [ ! -f "$test" ]; then
    echo "$test is missing, so this image is not tested"
    result=1
  elif ! bash "$test" "$image" ${CLIENT:+"$CLIENT"}; then
    echo "=== $test failed"
    result=1
  fi
done
if [ "$result" -eq 0 ]; then echo "=== all backend tests passed"; fi
exit "$result"
