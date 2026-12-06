#!/usr/bin/env bash
# Automated rig test: `sipua` as 100 calls `sipua` as 200 through Asterisk
# with PCMA audio and H.261 video, asks for picture updates over RTCP and
# SIP INFO, and checks what arrived on each side.
#
#   rig/run-test.sh            # call 200 through Asterisk
#   CALL_TARGET=600 rig/run-test.sh   # Asterisk echo test, gateway only
#   PREBUILT=1 rig/run-test.sh  # package a host build instead of building in Docker
#   KEEP=1 rig/run-test.sh      # leave the containers running afterwards
set -euo pipefail
cd "$(dirname "$0")"
compose() { docker compose -f docker-compose.yml --profile test "$@"; }

cleanup() {
  if [[ "${KEEP:-0}" != 1 ]]; then compose down -t 2 >/dev/null 2>&1 || true; fi
}
trap cleanup EXIT

if [[ "${PREBUILT:-0}" == 1 ]]; then
  # Use a host build instead of compiling inside Docker.
  (cd .. && cargo build --release -p sip --bin sipua)
  export SIPUA_DOCKERFILE=sipua-prebuilt.Dockerfile
fi
compose build gateway
compose up -d asterisk
echo "waiting for Asterisk..."
for _ in $(seq 60); do
  if compose exec -T asterisk asterisk -rx 'pjsip show endpoints' 2>/dev/null | grep -q 'Endpoint:  100'; then
    break
  fi
  sleep 1
done

status=0
if [[ "${CALL_TARGET:-200}" == 200 ]]; then
  compose up -d peer
  for _ in $(seq 60); do
    compose logs peer 2>/dev/null | grep -q 'waiting for a call' && break
    sleep 1
  done
fi

compose run --rm gateway || status=1

if [[ "${CALL_TARGET:-200}" == 200 ]]; then
  peer_id=$(compose ps -a -q peer)
  peer_status=$(docker wait "$peer_id")
  compose logs peer | grep -E 'RESULT|FAIL|picture update' || true
  [[ "$peer_status" == 0 ]] || status=1
fi

if [[ $status == 0 ]]; then echo "RIG TEST PASSED"; else echo "RIG TEST FAILED"; fi
exit $status
