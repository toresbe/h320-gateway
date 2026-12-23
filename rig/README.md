# Asterisk test rig

Asterisk 22 (LTS) in Docker, with `sipua` test endpoints, for checking the
gateway's SIP side without the Vision 600 or the miniVigor.

| Address | Role | SIP login |
| --- | --- | --- |
| 172.30.0.10 | Asterisk (`andrius/asterisk:22.8-cert5_debian-trixie`) | |
| 172.30.0.20 | `gateway`: `sipua` standing in for the gateway | 100 / gw100 |
| 172.30.0.21 | `peer`: `sipua` that answers | 200 / peer200 |
| host | your own softphone | 300 / soft300 |

Dialplan: 100, 200 and 300 call each other; 600 is Asterisk's echo test,
which sends audio and video straight back.

## Automated test

```sh
rig/run-test.sh                  # 100 calls 200 through Asterisk
CALL_TARGET=600 rig/run-test.sh  # 100 calls the echo test
PREBUILT=1 rig/run-test.sh       # use a host `cargo build` instead of building in Docker
KEEP=1 rig/run-test.sh           # leave Asterisk running afterwards
```

The caller registers, places a call with a PCMA + H.261 offer, sends a
1 kHz tone and 10 pictures a second of three video packets each, asks for a
picture update over RTCP FIR/PLI at 2 s and over SIP INFO at 4 s, and hangs
up after 10 s. Both sides print a `RESULT` line and fail unless audio (with
the tone intact) and video arrived, and the answering side got the picture
update request. A passing run looks like this:

```text
RESULT user=100 secs=10.0 audio_rx=501 tone_ok=501 video_rx=303 rtcp_rx=3 keyframe_rtcp=0 keyframe_info=0
RESULT user=200 secs=10.0 audio_rx=500 tone_ok=500 video_rx=300 rtcp_rx=4 keyframe_rtcp=0 keyframe_info=2
```

`keyframe_info=2` on the answering side shows how Asterisk handles picture
update requests for H.261: it does not relay RTCP FIR or PLI, but turns
them into a SIP INFO `picture_fast_update` towards the other leg. The
gateway therefore has to accept both and map each to an H.230 fast update
(VCU) towards the Vision.

## Gateway test

```sh
rig/run-gateway-test.sh              # 64K, then 128K
CHANNELS=2 rig/run-gateway-test.sh   # 128K only
PREBUILT=1 rig/run-gateway-test.sh   # package a host build
```

This runs the real `h320-gateway` (at 172.30.0.22, registering as 100)
with `--isdn sim`: a simulated Vision 600 on a mock ISDN line in the same
process dials 600, Asterisk's echo test. The Vision sends a 1 kHz tone
in G.728 and an H.261-shaped video stream whose every GOB carries a
checkable pattern, goes from 1B to 2B, and sends a fast update request.
It passes when the tone and intact pictures come back in both modes,
Asterisk's qualify (SIP OPTIONS) finds the gateway reachable, and
the picture update request that Asterisk's `Echo()` sends when video
starts reaches the Vision as an H.230 VCU. A passing run ends with:

```text
RESULT channels=2 tx=G728+H261@2B rx=G728+H261@2B audio_rx=996 tone_ok=990 pictures_sent=86 pictures_ok=84 gobs_bad=0 vcu_sent=1 vcu_rx=1 fast_update_pictures=1 gw_keyframe_to_ip=2 gw_keyframe_from_ip=0/1 cleared=true
PASS
```

`Echo()` does not send the Vision's own fast update request back (it went
to Asterisk as RTCP FIR); `rig/run-test.sh` shows Asterisk turning a FIR
into SIP INFO towards the other leg of a normal call.

## Your own softphone

SIP (5060/udp) and Asterisk's RTP range (30000-30200/udp) are published on
the host. Register any softphone to the host's address as 300 / soft300 and
dial 600 for the echo test, or start `sipua` as 100 or 200 and call it.
Most softphones have no H.261, so expect audio only: that is the case the
gateway's optional transcoder is for. This works on a Linux host; Docker
Desktop on macOS or Windows may need RTP settings changed.

Watch SIP traffic with
`docker compose -f rig/docker-compose.yml exec asterisk asterisk -rx 'pjsip set logger on'`
and then `docker compose -f rig/docker-compose.yml logs -f asterisk`.
