#!/bin/sh
# Extension 270 on pbx: a live input for the Vision. sipua registers as 270
# and answers; whatever vision-play.sh (ffmpeg) sends to 127.0.0.1:41600
# (H.264) and :41601 (A-law) goes to the caller.
#
#   streamin.sh PASSWORD
set -u
here=$(dirname "$0")
while true; do
  "$here/../../target/release/sipua" --user 270 --password "$1" \
    --proxy "${PBX:-192.168.2.31:5060}" --local-ip "${LOCAL_IP:-192.168.2.220}" \
    --sip-port 5083 --rtp-ports 41500-41599 --answer --duration 14400 \
    --video-codec h264 --video-in 41600 --audio-in 41601
  sleep 1
done
