#!/bin/sh
# A looping test video for the Vision, as a SIP endpoint on pbx.
#
#   videosrc.sh USER PASSWORD FILE SIP_PORT RTP_BASE
#
# sipua registers as USER and answers calls; ffmpeg loops FILE into it as
# H.264 video (RTP to 127.0.0.1:RTP_BASE+100) and A-law audio (+101). The
# ports are only open during a call, so ffmpeg restarts until one comes.
set -u
user=$1 pass=$2 file=$3 sip_port=$4 base=$5
here=$(dirname "$0")
bin=$here/../../target/release/sipua
proxy=${PBX:-192.168.2.31:5060}
local_ip=${LOCAL_IP:-192.168.2.220}
vport=$((base + 100)) aport=$((base + 101))

(
  while true; do
    if [ -f "$file" ]; then
      ffmpeg -hide_banner -loglevel error -nostdin -sdp_file /dev/null -re -stream_loop -1 -i "$file" \
        -map 0:v:0 -vf "scale=-2:480,fps=30" -c:v libx264 -preset veryfast -tune zerolatency \
        -profile:v baseline -pix_fmt yuv420p -x264-params repeat-headers=1 \
        -b:v 1M -maxrate 1M -bufsize 1M -g 30 -f rtp -pkt_size 1200 "rtp://127.0.0.1:$vport" \
        -map 0:a:0? -c:a pcm_alaw -ar 8000 -ac 1 -f rtp -pkt_size 172 "rtp://127.0.0.1:$aport"
    fi
    sleep 1
  done
) &
feeder=$!
trap 'kill $feeder 2>/dev/null' EXIT INT TERM

while true; do
  "$bin" --user "$user" --password "$pass" --proxy "$proxy" --local-ip "$local_ip" \
    --sip-port "$sip_port" --rtp-ports "$base-$((base + 99))" --answer --duration 3600 \
    --video-codec h264 --video-in "$vport" --audio-in "$aport"
  sleep 1
done
