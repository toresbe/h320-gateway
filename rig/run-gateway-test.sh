#!/usr/bin/env bash
# End-to-end rig test of the real gateway: a simulated Vision 600 on a
# mock ISDN line calls Asterisk's echo test (600) through the gateway,
# once at 64K and once at 128K, and checks that its own G.728 audio and
# H.261 video come back intact.
#
#   rig/run-gateway-test.sh               # 64K and 128K
#   CHANNELS=2 rig/run-gateway-test.sh    # 128K only
#   PREBUILT=1 rig/run-gateway-test.sh    # package a host build instead of building in Docker
#   KEEP=1 rig/run-gateway-test.sh        # leave Asterisk running afterwards
#   GATEWAY_ARGS=--trace-bas rig/run-gateway-test.sh   # extra gateway flags
set -euo pipefail
cd "$(dirname "$0")"
compose() { docker compose -f docker-compose.yml --profile gateway "$@"; }

cleanup() {
  if [[ "${KEEP:-0}" != 1 ]]; then compose down -t 2 >/dev/null 2>&1 || true; fi
}
trap cleanup EXIT

if [[ "${PREBUILT:-0}" == 1 ]]; then
  (cd .. && cargo build --release -p gateway --bin h320-gateway)
  export GATEWAY_DOCKERFILE=gateway-prebuilt.Dockerfile
fi
compose build h320gw
compose up -d asterisk
echo "waiting for Asterisk..."
for _ in $(seq 60); do
  if compose exec -T asterisk asterisk -rx 'pjsip show endpoints' 2>/dev/null | grep -q 'Endpoint:  100'; then
    break
  fi
  sleep 1
done

status=0
for ch in ${CHANNELS:-1 2}; do
  echo "=== $((ch * 64))K call to ${SIM_DIAL:-600} ==="
  if CHANNELS=$ch compose run --rm h320gw; then
    echo "--- $((ch * 64))K: passed"
  else
    echo "--- $((ch * 64))K: FAILED"
    status=1
  fi
done

if [[ $status == 0 ]]; then echo "GATEWAY RIG TEST PASSED"; else echo "GATEWAY RIG TEST FAILED"; fi
exit $status
