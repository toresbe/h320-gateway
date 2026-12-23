//! RTP payload format for H.261 (RFC 4587).
//!
//! Each RTP payload starts with a 4-byte header:
//!
//! ```text
//!  0                   1                   2                   3
//!  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |SBIT |EBIT |I|V| GOBN  |   MBAP  |  QUANT  |  HMVD   |  VMVD   |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! ```
//!
//! SBIT and EBIT count the bits to ignore in the first and last byte, so
//! packets need not be byte aligned. This module only builds and parses
//! payloads; the RTP fixed header (sequence number, timestamp, marker) is
//! the caller's job. The marker bit is set on the last packet of a picture.
//!
//! The packetizer cuts at start codes, so most packets begin with a GOB or
//! picture header and carry zeros in GOBN, MBAP, QUANT, HMVD and VMVD. A GOB
//! too large for one packet is cut between macroblocks, and the fields then
//! give a decoder what it needs to start there (RFC 4587 3.2 and 4.1). If
//! the bits do not parse as macroblocks (a damaged GOB, say) they are cut
//! at the size limit instead, with only GOBN set.

use std::collections::VecDeque;

use crate::bits::BitBuf;
use crate::mb::{self, MbState};

/// Static RTP payload type for H.261 (RFC 3551).
pub const PAYLOAD_TYPE: u8 = 31;
/// RTP clock rate for H.261.
pub const CLOCK_RATE: u32 = 90_000;
/// Length of the H.261 payload header.
pub const HEADER_LEN: usize = 4;
/// RTP ticks per H.261 temporal-reference step (1001/30000 s at 90 kHz).
pub const TICKS_PER_TR: u32 = 3003;

/// The RFC 4587 payload header.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct H261Header {
    /// Bits to ignore at the start of the first data byte (0-7).
    pub sbit: u8,
    /// Bits to ignore at the end of the last data byte (0-7).
    pub ebit: u8,
    /// The stream contains only intra-coded blocks.
    pub intra: bool,
    /// Motion vectors may be used.
    pub motion_vectors: bool,
    /// GOB number in effect at the start of the packet (0-15).
    pub gobn: u8,
    /// Macroblock address predictor, minus one (0-31).
    pub mbap: u8,
    /// Quantizer in effect at the start of the packet (0-31).
    pub quant: u8,
    /// Horizontal motion vector predictor (-16..=15).
    pub hmvd: i8,
    /// Vertical motion vector predictor (-16..=15).
    pub vmvd: i8,
}

impl H261Header {
    pub fn to_bytes(self) -> [u8; HEADER_LEN] {
        let v = (u32::from(self.sbit & 7) << 29)
            | (u32::from(self.ebit & 7) << 26)
            | (u32::from(self.intra) << 25)
            | (u32::from(self.motion_vectors) << 24)
            | (u32::from(self.gobn & 0xF) << 20)
            | (u32::from(self.mbap & 0x1F) << 15)
            | (u32::from(self.quant & 0x1F) << 10)
            | ((self.hmvd as u32 & 0x1F) << 5)
            | (self.vmvd as u32 & 0x1F);
        v.to_be_bytes()
    }

    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let v = u32::from_be_bytes(bytes.get(..HEADER_LEN)?.try_into().ok()?);
        let signed5 = |x: u32| (((x & 0x1F) as i8) << 3) >> 3;
        Some(Self {
            sbit: (v >> 29) as u8 & 7,
            ebit: (v >> 26) as u8 & 7,
            intra: (v >> 25) & 1 == 1,
            motion_vectors: (v >> 24) & 1 == 1,
            gobn: (v >> 20) as u8 & 0xF,
            mbap: (v >> 15) as u8 & 0x1F,
            quant: (v >> 10) as u8 & 0x1F,
            hmvd: signed5(v >> 5),
            vmvd: signed5(v),
        })
    }
}

/// One RTP payload with what the caller needs for the RTP header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub header: H261Header,
    /// Set the RTP marker bit: this is the last packet of a picture.
    pub marker: bool,
    /// Temporal reference (TR, 0-31) of the picture this packet belongs
    /// to, if a picture header has been seen. Steps are 1001/30000 s; see
    /// [`TICKS_PER_TR`].
    pub temporal_reference: Option<u8>,
    /// Video bytes, padded as SBIT and EBIT say.
    pub data: Vec<u8>,
}

impl Packet {
    /// The RTP payload: header followed by data.
    pub fn payload(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + self.data.len());
        out.extend_from_slice(&self.header.to_bytes());
        out.extend_from_slice(&self.data);
        out
    }
}

/// GBSC is 0000 0000 0000 0001; with GN = 0 it is the PSC.
const START_CODE: u32 = 0x0001;
const START_CODE_BITS: usize = 16;
/// Start code plus the 4-bit GN that follows it.
const HEADER_PREFIX_BITS: usize = START_CODE_BITS + 4;

/// Cuts a raw H.261 bitstream into RFC 4587 payloads.
#[derive(Debug)]
pub struct Packetizer {
    max_payload: usize,
    motion_vectors: bool,
    /// Bits since the start of the current unit.
    unit: BitBuf,
    /// Stream position (in bits) of the first bit of `unit`.
    unit_pos: u64,
    unit_gn: u8,
    /// The current unit begins with a start code.
    unit_has_header: bool,
    /// Decoder state at the start of the current unit, if it starts at a
    /// macroblock boundary inside a GOB.
    unit_state: Option<MbState>,
    synced: bool,
    shift: u32,
    tr: Option<u8>,
    out: VecDeque<Packet>,
}

impl Packetizer {
    /// `max_payload` is the largest RTP payload in bytes, header included.
    /// 1400 is a safe choice.
    pub fn new(max_payload: usize) -> Self {
        assert!(max_payload > HEADER_LEN + 4, "max_payload too small");
        Self {
            max_payload,
            motion_vectors: true,
            unit: BitBuf::new(),
            unit_pos: 0,
            unit_gn: 0,
            unit_has_header: false,
            unit_state: None,
            synced: false,
            shift: 0,
            tr: None,
            out: VecDeque::new(),
        }
    }

    /// Sets the V flag on outgoing packets. Defaults to true, which is
    /// always safe.
    pub fn set_motion_vectors(&mut self, v: bool) {
        self.motion_vectors = v;
    }

    /// Feeds bits of the H.261 bitstream. Bits before the first start code
    /// are dropped.
    pub fn push(&mut self, bits: &mut BitBuf) {
        while let Some(bit) = bits.pop_bit() {
            self.push_bit(bit);
        }
    }

    fn push_bit(&mut self, bit: bool) {
        self.unit.push_bit(bit);
        self.shift = ((self.shift << 1) | u32::from(bit)) & 0xF_FFFF;
        if self.unit.len() >= HEADER_PREFIX_BITS && self.shift >> 4 == START_CODE {
            let gn = (self.shift & 0xF) as u8;
            let before = self.unit.len() - HEADER_PREFIX_BITS;
            if self.synced && gn != 0 && self.unit_has_header && self.unit_gn == 0 {
                // GOB 1 right after a picture header: keep them in one
                // packet, as RFC 4587 treats the picture header as part of
                // the first GOB.
                self.tr = self.unit.peek_bits(HEADER_PREFIX_BITS, 5).map(|v| v as u8);
                self.unit_gn = gn;
                return;
            }
            if self.synced {
                self.emit(before, gn == 0);
            } else {
                self.unit.discard(before);
                self.unit_pos += before as u64;
                self.synced = true;
            }
            self.unit_gn = gn;
            self.unit_has_header = true;
            self.unit_state = None;
            if gn == 0 {
                self.tr = None;
            }
            return;
        }
        if self.synced {
            let limit = self.chunk_bits();
            // Keep enough bits back that a start code is never split.
            if self.unit.len() >= limit + HEADER_PREFIX_BITS {
                let (n, state) = self.cut(limit);
                self.emit_one(n, false, state);
            }
        }
    }

    /// Bits that fill a packet starting at the current unit position.
    fn chunk_bits(&self) -> usize {
        (self.max_payload - HEADER_LEN) * 8 - (self.unit_pos % 8) as usize
    }

    /// Where to cut a unit with more than `limit` bits, and the state
    /// there: at the last macroblock boundary, if the unit parses.
    fn cut(&self, limit: usize) -> (usize, Option<MbState>) {
        if !self.unit_has_header && self.unit_state.is_none() {
            return (limit, None); // already lost track in this GOB
        }
        match mb::last_boundary(&self.unit, self.unit_state, limit) {
            Ok(Some(b)) => (b.pos, Some(b.state)),
            _ => (limit, None),
        }
    }

    /// Sends the first `n` bits of the unit as one or more packets.
    fn emit(&mut self, mut n: usize, marker: bool) {
        while n > 0 {
            let limit = self.chunk_bits();
            if n <= limit {
                return self.emit_one(n, marker, None);
            }
            let (chunk, state) = self.cut(limit);
            self.emit_one(chunk, false, state);
            n -= chunk;
        }
    }

    /// Sends the first `n` bits of the unit. `next` is the decoder state
    /// after them, if known.
    fn emit_one(&mut self, n: usize, marker: bool, next: Option<MbState>) {
        let starts_with_code = self.unit_has_header;
        if starts_with_code && self.unit_gn == 0 {
            // Picture header: PSC (20 bits) then TR (5 bits).
            self.tr = self.unit.peek_bits(HEADER_PREFIX_BITS, 5).map(|v| v as u8);
        }
        let sbit = (self.unit_pos % 8) as u8;
        let mut bits = BitBuf::new();
        bits.push_bits(0, u32::from(sbit));
        bits.append(&mut self.unit.take(n));
        let (data, ebit) = bits.to_bytes();
        let mut header = H261Header {
            sbit,
            ebit,
            intra: false,
            motion_vectors: self.motion_vectors,
            ..Default::default()
        };
        // RFC 4587 4.1: GOBN, MBAP, QUANT, HMVD and VMVD are 0 when the
        // packet begins with a GOB header (a PSC counts, since GOB 1's
        // header follows it in the same packet).
        if !starts_with_code {
            header.gobn = self.unit_gn;
            if let Some(s) = self.unit_state {
                // After macroblock 33 only stuffing can follow, so the
                // address no longer matters; it just has to fit.
                header.mbap = s.mba.saturating_sub(1).min(31);
                header.quant = s.quant;
                if self.motion_vectors {
                    (header.hmvd, header.vmvd) = s.mv;
                }
            }
        }
        self.out.push_back(Packet {
            header,
            marker,
            temporal_reference: self.tr,
            data,
        });
        self.unit_pos += n as u64;
        self.unit_has_header = false;
        self.unit_state = next;
    }

    /// Sends everything buffered up to the last whole macroblock, with the marker bit set on the last
    /// packet. Call it when the bitstream pauses (for example when the
    /// ISDN side has sent only fill for a while), since otherwise the end
    /// of a picture is only known when the next picture header arrives.
    pub fn flush(&mut self) {
        if !self.synced || self.unit.is_empty() {
            return;
        }
        // A macroblock cut short by the pause stays until the rest of it
        // comes: a decoder could do nothing with its first half.
        let n = self.unit.len();
        let known = self.unit_has_header || self.unit_state.is_some();
        let end = if known {
            mb::last_boundary(&self.unit, self.unit_state, n)
        } else {
            Err(mb::Invalid)
        };
        match end {
            Ok(Some(b)) => {
                // Split first, so that what is left fits one packet and
                // ends in `b.state`.
                let mut left = b.pos;
                while left > self.chunk_bits() {
                    let (chunk, state) = self.cut(self.chunk_bits());
                    self.emit_one(chunk, false, state);
                    left -= chunk;
                }
                self.emit_one(left, true, Some(b.state));
            }
            // Not even one macroblock yet.
            Ok(None) => {}
            // Up to 19 trailing zero bits could be the start of a start
            // code; a paused encoder has already sent them all, so send
            // them.
            Err(mb::Invalid) => {
                self.emit(n, true);
                self.shift = 0;
            }
        }
    }

    /// Returns the next finished packet.
    pub fn pop(&mut self) -> Option<Packet> {
        self.out.pop_front()
    }
}

/// Something the depacketizer noticed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepacketizerEvent {
    /// Sequence numbers jumped; this many packets are missing.
    Loss(u16),
    /// A packet was dropped while waiting for a start code after loss.
    Skipped,
    /// A payload was too short or its SBIT/EBIT did not fit.
    Malformed,
}

/// Joins RFC 4587 payloads back into a raw H.261 bitstream.
///
/// Every complete packet ends on a macroblock boundary, so after a packet
/// with the marker bit the caller can call
/// [`crate::fec::Encoder::pad_with_stuffing`] to push the picture out at
/// once.
///
/// After packet loss it drops packets until one starts with a GOB or
/// picture start code, so the H.261 decoder downstream sees a clean
/// resynchronisation point.
///
/// Packets must arrive in order; reordering is the jitter buffer's job.
#[derive(Debug, Default)]
pub struct Depacketizer {
    expected_seq: Option<u16>,
    resyncing: bool,
    output: BitBuf,
    events: Vec<DepacketizerEvent>,
}

impl Depacketizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds one RTP payload (H.261 header plus data) and its RTP
    /// sequence number.
    pub fn push(&mut self, seq: u16, payload: &[u8]) {
        if let Some(exp) = self.expected_seq {
            let gap = seq.wrapping_sub(exp);
            if gap != 0 {
                if gap >= 0x8000 {
                    // Old or duplicate packet.
                    return;
                }
                self.events.push(DepacketizerEvent::Loss(gap));
                self.resyncing = true;
            }
        } else {
            self.resyncing = true;
        }
        self.expected_seq = Some(seq.wrapping_add(1));

        let Some(header) = H261Header::parse(payload) else {
            self.events.push(DepacketizerEvent::Malformed);
            return;
        };
        let data = &payload[HEADER_LEN..];
        let total = data.len() * 8;
        let (sbit, ebit) = (usize::from(header.sbit), usize::from(header.ebit));
        if sbit + ebit > total {
            self.events.push(DepacketizerEvent::Malformed);
            return;
        }
        let mut bits = BitBuf::from_bytes(data);
        bits.discard(sbit);
        let mut bits = bits.take(total - sbit - ebit);

        if self.resyncing {
            // A packet that starts mid-GOB could be resumed using
            // GOBN/MBAP/QUANT/MVD; we wait for a start code instead.
            if bits.peek_bits(0, START_CODE_BITS) == Some(START_CODE) {
                self.resyncing = false;
            } else {
                self.events.push(DepacketizerEvent::Skipped);
                return;
            }
        }
        self.output.append(&mut bits);
    }

    /// The recovered bitstream. Take bits from it as they arrive.
    pub fn output(&mut self) -> &mut BitBuf {
        &mut self.output
    }

    /// Returns and clears the events since the last call.
    pub fn take_events(&mut self) -> Vec<DepacketizerEvent> {
        std::mem::take(&mut self.events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_round_trip() {
        let h = H261Header {
            sbit: 3,
            ebit: 5,
            intra: true,
            motion_vectors: false,
            gobn: 12,
            mbap: 31,
            quant: 17,
            hmvd: -16,
            vmvd: 15,
        };
        assert_eq!(H261Header::parse(&h.to_bytes()), Some(h));
    }

    #[test]
    fn header_bit_layout() {
        let h = H261Header {
            sbit: 7,
            ebit: 0,
            gobn: 1,
            ..Default::default()
        };
        assert_eq!(h.to_bytes(), [0xE0, 0x10, 0x00, 0x00]);
        let h = H261Header {
            vmvd: -1,
            ..Default::default()
        };
        assert_eq!(h.to_bytes(), [0x00, 0x00, 0x00, 0x1F]);
    }
}
