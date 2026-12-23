# sip

The gateway's IP side: a SIP user agent that registers with Asterisk's
PJSIP as an ordinary videophone, SDP offer/answer for one audio stream and
one H.261 video stream, and RTP/RTCP including FIR and PLI.

| Module | What it does |
| --- | --- |
| `message` | SIP message parser and serialiser (compact headers, folding, lists) |
| `auth` | Digest authentication, MD5 and SHA-256, `qop=auth` |
| `sdp` | SDP parse/build, offer and answer. H.261 first, then any transcoded codecs; PCMA, G.722, PCMU audio |
| `ua` | Sans-I/O user agent: REGISTER with refresh, INVITE/ACK/BYE/CANCEL both ways, re-INVITE, OPTIONS, INFO picture_fast_update, UDP retransmission timers |
| `rtp`, `rtcp` | RTP packets and receiver statistics; SR, RR, SDES, BYE, PLI, FIR, NACK |
| `endpoint`, `media` | Tokio sockets around the UA and the RTP streams |
| `alaw` | G.711 A-law, used by the test tool |

The `sipua` binary is a test endpoint for the [Asterisk rig](../../rig/README.md).

## Scope and limits

The UA talks to exactly one peer, Asterisk, over UDP. Every request goes to
the configured proxy address and responses go back to where requests came
from. There is no DNS, TCP, TLS, SRTP or ICE. A re-INVITE
from the far end may move media, change codec, hold the call and add or drop
video; the UA hands it to the application to answer. The gateway itself
sends none. NAT between the gateway and Asterisk is handled
by `rport` and RTP latching, but the advertised address must be set by hand.

## Verified against Asterisk 22

`rig/run-test.sh` passes against Asterisk 22.8-cert5: registration with
digest auth, a call between two `sipua` instances with PCMA and H.261
passed through unchanged, the echo test (600), and picture update requests.
Asterisk turns RTCP FIR/PLI for H.261 into SIP INFO `picture_fast_update`
towards the other leg, so the gateway handles both forms.
