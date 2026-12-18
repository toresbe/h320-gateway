#!/bin/sh
# Plays a video file (or any ffmpeg input) to whoever has dialled 270 on
# pbx, such as the Vision 600: key 270 on the Vision, then run
#
#   vision-play.sh FILE [extra ffmpeg input options]
#
# Start order does not matter; packets sent while no call is up are lost.
# Add -stream_loop -1 to loop, e.g. vision-play.sh movie.mkv -stream_loop -1
set -u
file=$1; shift
exec ffmpeg -hide_banner -nostdin -re -sdp_file /dev/null "$@" -i "$file" \
  -map 0:v:0 -vf "scale=-2:480,fps=30" -c:v libx264 -preset veryfast -tune zerolatency \
  -profile:v baseline -pix_fmt yuv420p -x264-params repeat-headers=1 \
  -b:v 1M -maxrate 1M -bufsize 1M -g 30 -f rtp -pkt_size 1200 rtp://127.0.0.1:41600 \
  -map 0:a:0? -c:a pcm_alaw -ar 8000 -ac 1 -f rtp -pkt_size 172 rtp://127.0.0.1:41601
