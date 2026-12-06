# h320-gateway

A gateway that lets an H.320 ISDN videophone (a Tandberg Vision 600) act as
an ordinary SIP videophone in Asterisk. The ISDN side runs on a DrayTek
miniVigor 128 USB in NT mode, through Linux's mISDN `hfcsusb` driver.

Design and research notes: [H.320 videophone gateway: research and spec](https://claude.ai/artifact/6W7dBkqsSUfrXw2oeCzMLV).

## Status

| Crate | What it does | State |
| --- | --- | --- |
| `h221` | H.221 framing: FAS, BAS with (16,8) error correction, CRC-4, multiframes, frame and multiframe alignment, 2B channel alignment, audio/video multiplexing | Working, tested in loopback |
| `audio` | G.728 codec (wraps `oxideav-g728`) with H.221 2-bit framing, G.722 codec and 56/48 to 64 kbit/s conversion, G.711 A-law and its 56 kbit/s form | Working. G.728 and G.722 bit-exact on their ITU test vectors |
| `h242` | H.242 capability exchange, mode switching, 1B to 2B, H.230 control and indication; simulated H.320 terminal and ISDN line | Working, tested against the simulated terminal |
| `h261` | H.261 BCH(511,493) error-correction framing (lock, correct, strip, add with fill) and RTP payloads per RFC 4587 (packetise at GOB start codes, depacketise with loss resync) | Working, tested in loopback |
| `isdn` | `IsdnPort` trait, mISDN backend (NT mode), mock backend, network-side DSS1 (Q.931) call control with 2B session association, Tokio driver | Working against the mock; mISDN backend untested on hardware |
| `sip` | SIP user agent, SDP and RTP/RTCP (FIR/PLI) towards Asterisk; `sipua` test tool | Working, tested against Asterisk 22 in the Docker rig (`rig/`) |

Everything above the ISDN backend is pure Rust with no hardware
dependency, and is tested against a simulated terminal.

## Platform note

Linux 7.1 removed the ISDN subsystem, including mISDN. The host that runs
the miniVigor must stay on a kernel that still has it, such as 6.18 LTS.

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

- Whether mISDN's transparent B-channel octets need bit reversal
  (`MisdnConfig::reverse_b_bits`, default on).
- Broadcast SETUP through layer-2 channel 0 (the TEI manager) with
  `DL_UNITDATA_REQ`.
- (The DSS1 call control has been checked against Q.931 (05/1998),
  EN 300 403-1 V1.3.2 and Q.850; those are no longer open.)
- Whether the Vision sends HLC octet 4a ("initial" or "subsequent
  channel of H.221"), and otherwise whether it dials its second 64K
  channel to the same number. 2B association uses whichever it gets.

`cargo run -p isdn --example misdn_probe -- <device>` is the bring-up
tool: it logs every link and call event, answers incoming calls and
prints the first octets and rate of each B-channel.

The first call with the real Vision 600 will settle these: the receiver
logs every BAS code, CRC result and alignment event.

## Development

To watch a simulated Vision 600 call the gateway, go from 1B to 2B and
turn video on:

```sh
cargo run -p h242 --example trace
```

```sh
cargo test --all
cargo clippy --all-targets -- -D warnings
rig/run-test.sh   # SIP call through Asterisk in Docker; see rig/README.md
```
