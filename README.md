# h320-gateway

A gateway that lets an H.320 ISDN videophone (a Tandberg Vision 600) act as
an ordinary SIP videophone in Asterisk. The ISDN side is a DrayTek
miniVigor 128 USB in NT mode, with the Vision plugged straight into it,
driven by the gateway's own userspace driver (no kernel ISDN support
needed).
The SIP side registers with Asterisk as one extension and can transcode the
Vision's H.261 to H.264 or VP8, since Asterisk does not transcode video.

Design and research notes: [H.320 videophone gateway: research and spec](https://claude.ai/artifact/6W7dBkqsSUfrXw2oeCzMLV).

## Status

Full 128K (2B) video calls work end to end with the real Vision 600, in
both directions, through a real Asterisk. With `--video h264` the Vision
sees and sends live video to H.264 endpoints: CIF at about 10 fps towards
the Vision, using about 75% of the H.221 video channel. Calls fall back to
64K (1B) cleanly when the second channel does not come up.

| Crate | What it does | State |
| --- | --- | --- |
| `h221` | H.221 framing: FAS, BAS with (16,8) error correction, CRC-4, multiframes, frame and multiframe alignment, 2B channel alignment, audio/video multiplexing | Working with the real Vision at 64K and 128K |
| `audio` | G.728 codec (wraps `oxideav-g728`) with H.221 2-bit framing, G.722 codec and 56/48 to 64 kbit/s conversion, G.711 A-law and its 56 kbit/s form | Working. G.728 and G.722 bit-exact on their ITU test vectors |
| `h242` | H.242 capability exchange, mode switching, 1B to 2B, H.230 control and indication; simulated H.320 terminal and ISDN line | Working with the real Vision; regression test on a captured call (`tests/vision_capture.rs`) |
| `h261` | H.261 BCH(511,493) error-correction framing (lock, correct, strip, add with fill) and RTP payloads per RFC 4587, cut at GOB or macroblock boundaries | Working with the real Vision |
| `av` | The parts of FFmpeg's libavcodec and libswscale the transcoder needs, through a small C shim | Tested without hardware |
| `isdn` | `IsdnPort` trait; userspace HFC-S USB driver over usbfs behind a `Chip` trait; network-side layer-1 activation and LAPD (Q.921: TEI assignment, data links, broadcast); mock backend; network-side DSS1 (Q.931) call control with 2B session association; Tokio driver | DSS1 worked with the real Vision through mISDN. The userspace driver that replaced mISDN is tested end to end on a simulated chip, not yet on the miniVigor |
| `sip` | SIP user agent, SDP and RTP/RTCP (FIR/PLI) towards Asterisk; `sipua` test endpoint; `sipleg`, one SIP leg driven over stdin/stdout for bridges to other call systems | Working against Asterisk 22 in the Docker rig and on a real Asterisk |
| `gateway` | The `h320-gateway` program: call controller, audio bridge, video bridge or libav transcoder, fast update in both directions, a simulated Vision 600 and a SIP echo peer | Working with the real Vision; also `cargo test` and the Docker rig without hardware |

Everything above the ISDN backend works without hardware and is tested
against a simulated terminal. All of it is Rust except the shim in `av`.

Newer than those calls, and so not yet tried with the real Vision: the
userspace ISDN driver, the in-process transcoder (it replaced ffmpeg
subprocesses, with the same picture sizes, rates and bitrates), following
re-INVITEs, mode 0 forcing, and splitting RTP packets between macroblocks.

### The ISDN backend: a userspace HFC-S USB driver

Linux 7.1 removed the ISDN subsystem, including mISDN, so the gateway
drives the miniVigor itself from userspace through usbfs
(`/dev/bus/usb`). Any current Linux kernel works and no modules are
needed. The process needs read-write access to the device node: the
systemd unit runs as root, and
[`rig/udev/60-hfcsusb.rules`](rig/udev/60-hfcsusb.rules) opens it to a
group for running tools as a normal user. If the old out-of-tree
`hfcsusb` module is loaded it is detached from the device (not reset).

The 128K calls above were made through mISDN, which this driver has
replaced with no fallback. The driver has not yet carried a call on the
miniVigor.

```text
  driver / dss1 / q931      call control (layer 3)
         | IsdnPort
  nt::NtPort -- l1 (activation, T1) -- lapd (Q.921 network side)
         | Chip
  hfcsusb::HfcsUsb (usbfs)  |  chip::sim (tests)
```

To support another S/T chipset, implement `isdn::chip::Chip` for it
(layer-1 commands and states, D-channel frames without FCS, transparent
B-channels) and hand it to `NtPort::new`; nothing above changes.

## Running the gateway

The transcoder needs the FFmpeg libraries and their headers: on Debian or
Ubuntu `apt install libavcodec-dev libswscale-dev libavutil-dev pkg-config`,
with libx264 and libvpx support as distributions build them, and a C
compiler. To do without, build with `--no-default-features`; `--video h261`
then is the only choice.

```sh
cargo build --release -p gateway -p sip
target/release/h320-gateway --isdn hfcsusb --user 27 --password SECRET \
    --proxy ASTERISK_IP:5060 --local-ip THIS_HOST_IP \
    --sip-port 5070 --rtp-ports 40000-40099 --video h264
```

Calls from the Vision go to the number it dials (or `--dial-target`).
Calls to the gateway's SIP user ring the Vision (`--terminal-number` sets
the called number in the SETUP). SIGINT makes the gateway send BYE before
it exits.

Options:

| Option | Effect |
| --- | --- |
| `--isdn hfcsusb[:PORT]` | The first HFC-S USB adapter, or the one on a USB port such as `hfcsusb:3-2` |
| `--video h261\|h264\|vp8` | `h261` (default) passes H.261 through untouched. `h264` and `vp8` transcode (`gateway::transcode`) and offer that codec first, the other second |
| `--h261-cif` | With `--video h261`: take CIF from the Vision even if the far end's SDP does not say it decodes CIF, see below |
| `--channels 1\|2` | Limit calls to 64K, or allow 128K (default) |
| `--add-channel-delay MS` | On calls to the Vision, wait this long after the capability exchange before adding the second B-channel (default 4000) |
| `--overlap` | Wait for overlap digits (T302) after a SETUP with no Sending Complete. Off by default, see below |
| `--setup-hlc` | Send the H.221 videotelephony HLC in SETUPs to the Vision. Off by default, see below |
| `--fast-update rtcp\|info\|both` | How a fast update request from the Vision reaches SIP: RTCP FIR/PLI (default) or SIP INFO `picture_fast_update` |
| `--no-bit-reverse` | Do not bit-reverse B-channel octets (the Vision needs them reversed) |
| `--trace-bas` | Log every BAS code |
| `--isdn sim` | Replace the ISDN port with a simulated Vision 600 that places one call and checks what comes back; see `rig/run-gateway-test.sh` |

### How it fits together

- The ISDN side is clocked by the line: one H.221 frame goes out for
  every 80 octets received on the initial B-channel. In NT mode the
  miniVigor generates the S0 clock, so this never drifts against the
  hardware. An 80 ms cushion of idle goes out just before the first frame.
- Audio passes through untouched where the codecs line up (A-law 56k to
  PCMA, G.722 at 48/56k to G.722) and is transcoded through linear PCM
  otherwise (always for G.728).
- Video goes through a `gateway::video::VideoPipeline`. The default moves
  H.261 between the BCH-framed H.221 video channel and RFC 4587 RTP
  without decoding it. The transcoder decodes and encodes with libav in
  one thread per direction. The bitrate of its H.261 follows the current
  H.221 mode.
- Fast update: an H.230 VCU from the Vision goes out as RTCP FIR/PLI or
  SIP INFO. RTCP FIR/PLI and SIP INFO `picture_fast_update` from SIP
  become a VCU to the Vision. When transcoding, each request goes to the
  gateway's own encoder instead, which makes its next picture an intra
  picture, and the gateway asks the SIP side for a keyframe when RTP
  packets are lost.
- A re-INVITE may move the SIP side's media, change codecs, put the call on
  hold, and drop or bring back video. H.242 tells the Vision when what the
  gateway can receive changes.
- Asterisk answers H.261 without fmtp, which RFC 4587 reads as QCIF only,
  so in H.261 passthrough the Vision is asked for QCIF. If the phone behind
  Asterisk decodes CIF, `--h261-cif` says so.
- If H.242's timer T3 runs out, both ends are forced back to mode 0 before
  a new capability exchange (H.242 §9.3, §10.1.1).

## What the real Vision 600 does

Learned from calls with the real terminal, and built into the defaults:

- It needs the network side to activate layer 1 (with a T1 of about
  1.6 s; hfcsusb's 80 ms was too short), and takes TEI 64.
- Its SETUP has bearer "unrestricted digital 64k", **no HLC**, no calling
  number, and the called number as keyed, **without Sending Complete**.
  Waiting for overlap digits held every call for 15 s, so a number in
  SETUP is taken as complete unless `--overlap` is given.
- It stays on one B-channel until H.221 and H.242 are answered, then dials
  its **second channel to the same number**, with no HLC either. The
  gateway pairs the two calls by number.
- Its capabilities: G.711, G.722 at 48k, G.728, H.261 QCIF and CIF at MPI 2.
- B-channel octets are bit-reversed relative to the HFC's transparent
  mode (H.221 FAS lines up with `HfcConfig::reverse_b_bits` on).
- H.221 multiframe numbering counts down (H.221 §2.2).
- On calls **to** the Vision:
  - it silently ignores a SETUP that carries the H.320 HLC, so the gateway
    leaves it out unless `--setup-hlc` is given;
  - the SETUP for the second B-channel must be broadcast, or the Vision
    answers cause 81;
  - it answers a second-channel call that comes too soon after the
    capability exchange but never starts H.221 on it. About 4 s after the
    exchange it syncs at once (`--add-channel-delay`).
- It bursts video when it drops audio, so H.261 passthrough to an echo
  test looks choppy.

## Deployment

The gateway runs on the host with the miniVigor ("python") as systemd
services, against a separate Asterisk host ("pbx"). Copies of the units
are in [`rig/systemd`](rig/systemd); passwords come from
`/etc/h320-gateway/secrets.env`.

| Unit | Extension | What it is |
| --- | --- | --- |
| `h320-gateway` | 27 | The gateway, with `--video h264`. The Vision's own extension |
| `h320-in270` | 270 | A live input: whoever dials 270 sees what [`rig/pbx/vision-play.sh FILE`](rig/pbx/vision-play.sh) streams |
| `h320-src271` | 271 | A looping test video ([`rig/pbx/videosrc.sh`](rig/pbx/videosrc.sh)) |
| `h320-src272` | 272 | Another looping test video |

The test extensions are `sipua` instances fed by ffmpeg with H.264 and
A-law RTP. On pbx, the Vision's PJSIP endpoint and dialplan live in
`pjsip_vision.conf` and `extensions-vision.conf`. Qualify is still off for
extension 27. The gateway answers SIP OPTIONS, and the Docker rig checks
that Asterisk's qualify then finds it reachable, so it can be turned on.

```sh
sudo systemctl restart h320-gateway
journalctl -u h320-gateway -f
```

## Known gaps

- The userspace ISDN driver has not carried a call on the miniVigor yet.
- That driver is a port of Linux's `hfcsusb`, which is GPL-2.0, while the
  workspace says MIT or Apache-2.0. The licence needs settling before the
  code is distributed.
- Re-INVITEs are tested against the gateway's own SIP peer. The rig's
  Asterisk did not send any, not even with `direct_media=yes`.

By design:

- One call at a time. A 128K call takes both B-channels, and there is one
  Vision; further calls get busy.
- The parts of H.221 and H.242 that the Vision does not use are left out:
  unframed mode 0U, data channels, encryption, H.263/H.264 capability
  messages and the H.230 MBE video messages.

## Spec provenance

The H.221 code has been checked against ITU-T H.221 (03/2009), including
the BAS codes in Table A.1. The H.242 code has been checked against H.221
(03/2009) Annex A, H.242 (03/2009) and H.230 (05/2019). The H.261 code has
been checked against H.261 (03/93) and RFC 4587, including the BCH test
vector in 5.4.3; its macroblock parser finds the same motion vectors as
libav's decoder. The DSS1 call control has been checked against Q.931
(05/1998), EN 300 403-1 V1.3.2 and Q.850.

A recorded call from the real Vision settled the mapping of BAS bits onto
the code polynomial. The Vision does not use CRC-4, so how the gateway
computes it (over the frame with only the C bits zeroed, H.221 §2.6) rests
on the text alone.

One detail is still marked `SPEC-CHECK` in the source: whether SIP far ends
other than Asterisk mind RTCP picture requests they did not announce.

## Development

```sh
cargo test --all       # includes seven full simulated calls (tests/e2e.rs)
cargo clippy --all-targets -- -D warnings
rig/run-test.sh            # SIP call through Asterisk in Docker; see rig/README.md
rig/run-gateway-test.sh    # the gateway with a simulated Vision calling Asterisk's echo test
```

Tracing tools:

```sh
cargo run -p h242 --example trace       # a simulated Vision: 1B to 2B, video on
cargo run -p h242 --example rawdump -- CAPTURE.raw [FROM] [TO]   # BAS and audio per frame of a raw B-channel capture
RUST_LOG=isdn=trace cargo run -p isdn --example isdn_probe -- run # list adapters, log L1/LAPD/call events, answer calls (ISDN_ECHO=1 loops B-channels back)
```
