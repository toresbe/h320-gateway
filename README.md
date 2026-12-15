# h320-gateway

A gateway that lets an H.320 ISDN videophone (a Tandberg Vision 600) act as
an ordinary SIP videophone in Asterisk. The ISDN side runs on a DrayTek
miniVigor 128 USB in NT mode, through the gateway's own userspace driver
(no kernel ISDN support needed).

Design and research notes: [H.320 videophone gateway: research and spec](https://claude.ai/artifact/6W7dBkqsSUfrXw2oeCzMLV).

## Status

| Crate | What it does | State |
| --- | --- | --- |
| `h221` | H.221 framing: FAS, BAS with (16,8) error correction, CRC-4, multiframes, frame and multiframe alignment, 2B channel alignment, audio/video multiplexing | Working, tested in loopback |
| `audio` | G.728 codec (wraps `oxideav-g728`) with H.221 2-bit framing, G.722 codec and 56/48 to 64 kbit/s conversion, G.711 A-law and its 56 kbit/s form | Working. G.728 and G.722 bit-exact on their ITU test vectors |
| `h242` | H.242 capability exchange, mode switching, 1B to 2B, H.230 control and indication; simulated H.320 terminal and ISDN line | Working, tested against the simulated terminal |
| `h261` | H.261 BCH(511,493) error-correction framing (lock, correct, strip, add with fill) and RTP payloads per RFC 4587 (packetise at GOB start codes, depacketise with loss resync) | Working, tested in loopback |
| `isdn` | `IsdnPort` trait; userspace HFC-S USB driver over usbfs behind a `Chip` trait; network-side layer-1 activation and LAPD (Q.921: TEI assignment, data links, broadcast); mock backend; network-side DSS1 (Q.931) call control with 2B session association; Tokio driver | DSS1 worked on hardware through mISDN; the userspace driver replaces mISDN and is tested end to end on a simulated chip, not yet on the miniVigor |
| `sip` | SIP user agent, SDP and RTP/RTCP (FIR/PLI) towards Asterisk; `sipua` test tool | Working, tested against Asterisk 22 in the Docker rig (`rig/`) |
| `gateway` | The `h320-gateway` program: call controller, audio bridge (H.221 audio modes to PCMA/G.722), video bridge (H.261 BCH framing to RFC 4587), fast update between H.230 and RTCP/SIP INFO, a simulated Vision 600 and a SIP echo peer | Full calls work end to end without hardware, at 64K and 128K, both directions, in `cargo test` and through Asterisk's echo test |

Everything above the ISDN backend is pure Rust with no hardware
dependency, and is tested against a simulated terminal.

## Running the gateway

```sh
cargo build --release -p gateway
# On the miniVigor (first HFC-S USB adapter, or hfcsusb:PORT such as
# hfcsusb:3-2), registering as 100:
target/release/h320-gateway --isdn hfcsusb --user 100 --password gw100 \
    --proxy ASTERISK_IP:5060 --local-ip THIS_HOST_IP
```

Calls from the Vision go to the number it dials (or `--dial-target`).
Calls to the gateway's SIP user ring the Vision (`--terminal-number` sets
the called number in the SETUP). `--channels 1` limits calls to 64K.
`--isdn sim` replaces the ISDN port with a simulated Vision 600 that
places one call and checks what comes back; see `rig/run-gateway-test.sh`.

How it fits together (`crates/gateway`):

- The ISDN side is clocked by the line: one H.221 frame goes out for
  every 80 octets received on the initial B-channel. In NT mode the
  miniVigor generates the S0 clock, so this never drifts against the
  hardware.
- Audio passes through untouched where the codecs line up (A-law 56k to
  PCMA, G.722 at 48/56k to G.722) and is transcoded through linear PCM
  otherwise (always for G.728).
- Video is never decoded: H.261 is moved between the BCH-framed H.221
  video channel and RFC 4587 RTP. A video transcoder for SIP far ends
  without H.261 (Asterisk does not transcode video) fits in as another
  `gateway::video::VideoPipeline`, which also decides whether fast update
  requests are passed on or answered by its own encoder.
- Fast update: an H.230 VCU from the Vision goes out as RTCP FIR/PLI
  (`--fast-update info|both` for SIP INFO). RTCP FIR/PLI and SIP INFO
  `picture_fast_update` from SIP become a VCU to the Vision.

## Platform note

Linux 7.1 removed the ISDN subsystem, including mISDN, so the gateway
drives the miniVigor itself from userspace through usbfs
(`/dev/bus/usb`). Any current Linux kernel works and no modules are
needed. The process needs read-write access to the device node: the
systemd unit runs as root, and `rig/udev/60-hfcsusb.rules` opens it to
a group for running tools as a normal user. If the old out-of-tree
`hfcsusb` module is loaded it is detached from the device (not reset).

The ISDN stack (`crates/isdn`):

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

## Spec provenance

The H.221 code follows ETSI ETS 300 144, the European text of ITU-T H.221.
Details that could not yet be checked against the full tables are marked
`SPEC-CHECK` in the source:

- The order of video bits across octets and channels (tables 19-21).
- The mapping of BAS bits onto the code polynomial (`bas::check_bits`).
- Whether N5 = 1 means multiframe numbering is active.
- Whether the A and E bits are zeroed in the CRC-4 computation.
- The BAS code values in `bas::codes`.

The H.242 code has been checked against ITU-T H.221 (03/2009) Annex A,
H.242 (03/2009) and H.230 (05/2019). Its remaining `SPEC-CHECK` items and
gaps:

- The Vision 600's capability set in `h242::sim::vision600_caps` is a guess.
- After T3 runs out on the initial channel, H.242 §10.1.1 asks for mode 0
  forcing before reinitialising; the crate only redoes the capability
  exchange.
- Not implemented: unframed mode 0U, sending mode 0 forcing, data
  channels, encryption, H.263/H.264 capability messages and the H.230 MBE
  video messages (fast update of single GOBs or macroblocks).

The H.261 code has been checked against H.261 (03/93) clause 5.4 and RFC
4587, including the BCH test vector in 5.4.3. One known departure: GOBs
too large for one RTP packet are split at byte boundaries, while RFC 4587
3.2 requires macroblock boundaries. Fixing that needs a macroblock parser.

The `isdn` crate's open points, also marked `SPEC-CHECK`:

- B-channel octets need bit reversal on the HFC (`HfcConfig::reverse_b_bits`,
  default on; confirmed on hardware).
- Broadcast SETUP goes out as a UI frame on SAPI 0, TEI 127.
- (The DSS1 call control has been checked against Q.931 (05/1998),
  EN 300 403-1 V1.3.2 and Q.850; those are no longer open.)
- Whether the Vision sends HLC octet 4a ("initial" or "subsequent
  channel of H.221"), and otherwise whether it dials its second 64K
  channel to the same number. 2B association uses whichever it gets.

`cargo run -p isdn --example isdn_probe -- run` is the bring-up tool:
it lists HFC-S USB adapters, logs every layer-1, LAPD and call event
(`RUST_LOG=isdn=trace` for every frame), answers incoming calls and
prints the first octets and rate of each B-channel. `ISDN_ECHO=1` loops
each B-channel back to the caller.

The first call with the real Vision 600 will settle these: the receiver
logs every BAS code, CRC result and alignment event.

The `gateway` crate's known gaps:

- `oxideav-g728` 0.0.8 shifts an `i16` by 16 or more in its postfilter
  (`annex_g_pitch.rs`, `ptap >> nrs`) when the pitch correlation is tiny.
  Debug builds panic, release builds compute a wrong pitch tap for that
  vector. The workspace turns off overflow checks for that crate in debug
  builds until upstream fixes it (should become `0` for `nrs >= 16`).
- Asterisk answers H.261 without fmtp, which RFC 4587 reads as QCIF only,
  so the gateway offers the Vision QCIF only on calls through Asterisk.
- One call at a time (a 128K call takes both B-channels).
- Resampling between 8 and 16 kHz (for G.722 against PCMA, or G.728
  against G.722) is linear interpolation and pair averaging.
- Re-INVITEs that move media or change codecs are logged, not followed.

## Development

To watch a simulated Vision 600 call the gateway, go from 1B to 2B and
turn video on:

```sh
cargo run -p h242 --example trace
```

```sh
cargo test --all       # includes four full simulated calls (tests/e2e.rs)
cargo clippy --all-targets -- -D warnings
rig/run-test.sh            # SIP call through Asterisk in Docker; see rig/README.md
rig/run-gateway-test.sh    # the gateway with a simulated Vision calling Asterisk's echo test
```
