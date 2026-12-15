//! The HFC-S USB data path as pure logic, so it can be tested without a
//! device: endpoint configuration choice, the transmit flow estimator,
//! and the receive packet parser. Ported from Linux `hfcsusb.c`
//! (`hfcsusb_probe`, `tx_iso_complete`, `rx_iso_complete`,
//! `rx_int_complete`, `hfcsusb_rx_frame`).

use std::collections::VecDeque;

use super::regs::NUM_FIFOS;
use super::usbfs::{AltSetting, TransferType};

// --- endpoint configuration --------------------------------------------------

/// How the chip's receive FIFOs reach the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RxMode {
    /// Interrupt IN endpoints, one transfer per poll.
    Interrupt,
    /// Isochronous IN endpoints, one packet per millisecond.
    Isochronous,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    FourIntThreeIso,
    ThreeIntThreeIso,
    FourIsoThreeIso,
    ThreeIsoThreeIso,
}

impl Layout {
    pub fn rx_mode(self) -> RxMode {
        match self {
            Layout::FourIntThreeIso | Layout::ThreeIntThreeIso => RxMode::Interrupt,
            _ => RxMode::Isochronous,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ep {
    /// Endpoint not allowed here.
    Nul,
    /// Anything goes.
    Nop,
    Iso,
    Int,
}

use Ep::*;

/// `validconf` from hfcsusb.h: positions are (endpoint number - 1) * 2,
/// plus one for IN; then the layout and the minimum interrupt interval.
const VALID: [([Ep; 16], Layout, u8); 4] = [
    (
        [
            Nul, Int, Nul, Int, Nul, Int, Nop, Int, Iso, Nul, Iso, Nul, Iso, Nul, Nul, Nul,
        ],
        Layout::FourIntThreeIso,
        2,
    ),
    (
        [
            Nul, Int, Nul, Int, Nul, Int, Nul, Nul, Iso, Nul, Iso, Nul, Iso, Nul, Nul, Nul,
        ],
        Layout::ThreeIntThreeIso,
        2,
    ),
    (
        [
            Nop, Nop, Nop, Nop, Nop, Nop, Nop, Nop, Iso, Iso, Iso, Iso, Iso, Iso, Nop, Iso,
        ],
        Layout::FourIsoThreeIso,
        2,
    ),
    (
        [
            Nul, Nul, Nul, Nul, Nul, Nul, Nul, Nul, Iso, Iso, Iso, Iso, Iso, Iso, Nul, Nul,
        ],
        Layout::ThreeIsoThreeIso,
        2,
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FifoEndpoint {
    pub address: u8,
    pub ty: TransferType,
    pub max_packet: u16,
    pub interval: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointConfig {
    pub interface: u8,
    pub alt: u8,
    pub layout: Layout,
    /// Endpoint for each FIFO number (see [`super::regs`]).
    pub fifos: [Option<FifoEndpoint>; NUM_FIFOS],
    /// wMaxPacketSize of the interrupt endpoints, for `USB_SIZE`.
    pub packet_size: u16,
    /// wMaxPacketSize of the isochronous endpoints, for `USB_SIZE_I`.
    pub iso_packet_size: u16,
}

fn position(address: u8) -> Option<usize> {
    let n = (address & 0x7f) as usize;
    if n == 0 {
        return None;
    }
    let idx = (n - 1) * 2 + (address >> 7) as usize;
    (idx < 16).then_some(idx)
}

/// Choose an alternate setting and map its endpoints to FIFOs, as
/// `hfcsusb_probe` does (the last matching layout in the table wins).
pub fn select(alts: &[AltSetting]) -> Option<EndpointConfig> {
    let mut best: Option<(usize, &AltSetting)> = None;
    for alt in alts {
        'layouts: for (li, (table, _, min_interval)) in VALID.iter().enumerate() {
            let mut cmp = *table;
            for ep in &alt.endpoints {
                let Some(idx) = position(ep.address) else {
                    continue 'layouts;
                };
                if cmp[idx] == Nop {
                    continue;
                }
                if cmp[idx] == Nul {
                    continue 'layouts;
                }
                let ok = matches!(
                    (cmp[idx], ep.ty),
                    (Int, TransferType::Interrupt) | (Iso, TransferType::Isochronous)
                );
                if !ok {
                    continue 'layouts;
                }
                if ep.ty == TransferType::Interrupt && ep.interval < *min_interval {
                    continue 'layouts;
                }
                cmp[idx] = Nul;
            }
            if cmp.iter().any(|e| !matches!(e, Nop | Nul)) {
                continue;
            }
            if best.is_none_or(|(b, _)| b < li) {
                best = Some((li, alt));
            }
        }
    }
    let (li, alt) = best?;
    let (table, layout, _) = VALID[li];
    let mut cfg = EndpointConfig {
        interface: alt.interface,
        alt: alt.alt,
        layout,
        fifos: [None; NUM_FIFOS],
        packet_size: 64,
        iso_packet_size: 16,
    };
    for ep in &alt.endpoints {
        let idx = position(ep.address)?;
        if matches!(table[idx], Nop | Nul) {
            continue;
        }
        match ep.ty {
            TransferType::Interrupt | TransferType::Bulk => cfg.packet_size = ep.max_packet,
            TransferType::Isochronous => cfg.iso_packet_size = ep.max_packet,
            TransferType::Control => continue,
        }
        cfg.fifos[idx & 7] = Some(FifoEndpoint {
            address: ep.address,
            ty: ep.ty,
            max_packet: ep.max_packet,
            interval: ep.interval,
        });
    }
    Some(cfg)
}

// --- transmit ----------------------------------------------------------------

/// Packets per isochronous URB.
pub const ISO_PACKETS: usize = 8;
/// Data octets per transmit packet, at most (plus one header octet).
const MAX_TX_DATA: i32 = 14;
/// Estimated line drain per millisecond in bits: B-channels (64 bit/ms
/// nominal) and the D-channel (16 bit/ms), lower when the chip says its
/// FIFO is above the threshold.
const SINK_MAX: i32 = 68;
const SINK_MIN: i32 = 48;
const SINK_DMIN: i32 = 12;
const SINK_DMAX: i32 = 18;
const BITLINE_INF: i32 = -96 * 8;

/// The transmit flow estimator: how many bits the chip still has queued
/// for the line (negative is room). Every packet stands for one
/// millisecond of line time.
#[derive(Debug, Clone)]
pub struct TxFlow {
    bit_line: i32,
    d: bool,
}

impl TxFlow {
    pub fn new(d_channel: bool) -> Self {
        TxFlow {
            bit_line: BITLINE_INF,
            d: d_channel,
        }
    }

    fn sink(&self, threshold: bool) -> i32 {
        match (self.d, threshold) {
            (true, true) => SINK_DMIN,
            (true, false) => SINK_DMAX,
            (false, true) => SINK_MIN,
            (false, false) => SINK_MAX,
        }
    }

    /// Octets to put in the next packet when `remain` are waiting.
    fn take(&mut self, threshold: bool, remain: usize) -> usize {
        let sink = self.sink(threshold);
        if remain > 0 {
            self.bit_line -= sink;
            let n = ((-self.bit_line) / 8)
                .clamp(0, MAX_TX_DATA)
                .min(remain as i32);
            self.bit_line += n * 8;
            n as usize
        } else {
            self.bit_line = (self.bit_line - sink).max(BITLINE_INF);
            0
        }
    }

    /// One B-channel packet: header octet 0, then transparent data from
    /// `queue`. Returns the packet length.
    pub fn b_packet(
        &mut self,
        threshold: bool,
        queue: &mut VecDeque<u8>,
        out: &mut Vec<u8>,
    ) -> usize {
        let n = self.take(threshold, queue.len());
        out.push(0);
        out.extend(queue.drain(..n));
        n + 1
    }

    /// One D-channel packet from the frame being sent (`cur`, with its
    /// send index), taking the next frame from `frames` when it is done.
    /// The header octet is 1 on the packet that ends a frame: the chip
    /// then adds the FCS and closing flag.
    pub fn d_packet(
        &mut self,
        threshold: bool,
        cur: &mut Option<(Vec<u8>, usize)>,
        frames: &mut VecDeque<Vec<u8>>,
        out: &mut Vec<u8>,
    ) -> usize {
        if cur.is_none() {
            *cur = frames.pop_front().map(|f| (f, 0));
        }
        let remain = cur.as_ref().map_or(0, |(f, i)| f.len() - i);
        let n = self.take(threshold, remain);
        if remain == 0 {
            out.push(0);
            return 1;
        }
        let (f, i) = cur.as_mut().unwrap();
        let end = n == remain;
        out.push(end as u8);
        out.extend_from_slice(&f[*i..*i + n]);
        *i += n;
        if end {
            // Two flag octets and the 16-bit FCS go on the line too.
            self.bit_line += 32;
            *cur = None;
        }
        n + 1
    }
}

// --- receive -----------------------------------------------------------------

/// Status octets at the start of a receive transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RxStatus {
    /// Layer-1 state (G or F number).
    pub s0_state: u8,
    /// FIFO threshold report bits, one per FIFO number.
    pub threshold: u8,
}

/// The longest D-channel frame kept (Q.921 N201 is 260 plus header).
const MAX_D_FRAME: usize = 300;

/// One receive FIFO: undoes the chip's USB packetisation. A transfer
/// shorter than the endpoint's maximum starts with two status octets;
/// a full-length one continues the previous transfer and has none.
#[derive(Debug, Clone)]
pub struct RxFifo {
    max_len: usize,
    last_len: usize,
    eof: bool,
    hdlc: bool,
    frame: Vec<u8>,
}

impl RxFifo {
    pub fn new(max_len: usize, hdlc: bool) -> Self {
        RxFifo {
            max_len,
            last_len: 0,
            eof: false,
            hdlc,
            frame: Vec::new(),
        }
    }

    /// Process one received packet. Transparent data goes to `data`;
    /// whole HDLC frames with a good FCS go to `frames`, without the FCS.
    pub fn packet(
        &mut self,
        buf: &[u8],
        data: &mut Vec<u8>,
        frames: &mut Vec<Vec<u8>>,
    ) -> Option<RxStatus> {
        let len = buf.len();
        let mut status = None;
        let payload = if self.last_len != self.max_len {
            if len < 2 {
                self.last_len = len;
                return None;
            }
            status = Some(RxStatus {
                s0_state: buf[0] >> 4,
                threshold: buf[1],
            });
            self.eof = buf[0] & 1 != 0;
            &buf[2..]
        } else {
            buf
        };
        let finish = len < self.max_len && self.eof;
        self.last_len = len;
        if self.hdlc {
            if self.frame.len() + payload.len() >= MAX_D_FRAME {
                self.frame.clear();
                return status;
            }
            self.frame.extend_from_slice(payload);
            if finish {
                // The chip appends the two FCS octets and a status octet
                // that is 0 when the FCS was good.
                if self.frame.len() > 3 && self.frame.last() == Some(&0) {
                    self.frame.truncate(self.frame.len() - 3);
                    frames.push(std::mem::take(&mut self.frame));
                } else {
                    tracing::debug!("HFC: D-channel frame with bad FCS dropped");
                    self.frame.clear();
                }
            }
        } else {
            data.extend_from_slice(payload);
        }
        status
    }
}

#[cfg(test)]
mod tests {
    use super::super::usbfs::Endpoint;
    use super::*;

    fn ep(address: u8, ty: TransferType, max_packet: u16) -> Endpoint {
        Endpoint {
            address,
            ty,
            max_packet,
            interval: 4,
        }
    }

    #[test]
    fn interrupt_in_layout_maps_fifos() {
        use TransferType::*;
        let alt = AltSetting {
            interface: 0,
            alt: 1,
            endpoints: vec![
                ep(0x81, Interrupt, 16),
                ep(0x82, Interrupt, 16),
                ep(0x83, Interrupt, 16),
                ep(0x84, Interrupt, 16),
                ep(0x05, Isochronous, 16),
                ep(0x06, Isochronous, 16),
                ep(0x07, Isochronous, 16),
            ],
        };
        let empty = AltSetting {
            interface: 0,
            alt: 0,
            endpoints: vec![],
        };
        let c = select(&[empty, alt]).unwrap();
        assert_eq!(c.layout, Layout::FourIntThreeIso);
        assert_eq!(c.alt, 1);
        assert_eq!(c.fifos[0].unwrap().address, 0x05); // B1 TX
        assert_eq!(c.fifos[1].unwrap().address, 0x81); // B1 RX
        assert_eq!(c.fifos[4].unwrap().address, 0x07); // D TX
        assert_eq!(c.fifos[5].unwrap().address, 0x83); // D RX
        assert_eq!(c.fifos[7].unwrap().address, 0x84); // E (echo) RX
        assert_eq!(c.packet_size, 16);
    }

    #[test]
    fn iso_in_layout_is_preferred() {
        use TransferType::*;
        let int = AltSetting {
            interface: 0,
            alt: 1,
            endpoints: vec![
                ep(0x81, Interrupt, 16),
                ep(0x82, Interrupt, 16),
                ep(0x83, Interrupt, 16),
                ep(0x05, Isochronous, 16),
                ep(0x06, Isochronous, 16),
                ep(0x07, Isochronous, 16),
            ],
        };
        let iso = AltSetting {
            interface: 0,
            alt: 2,
            endpoints: vec![
                ep(0x05, Isochronous, 16),
                ep(0x85, Isochronous, 16),
                ep(0x06, Isochronous, 16),
                ep(0x86, Isochronous, 16),
                ep(0x07, Isochronous, 16),
                ep(0x87, Isochronous, 16),
            ],
        };
        let c = select(&[int.clone(), iso]).unwrap();
        assert_eq!(c.layout, Layout::ThreeIsoThreeIso);
        assert_eq!(c.fifos[5].unwrap().address, 0x87);
        assert_eq!(select(&[int]).unwrap().layout, Layout::ThreeIntThreeIso);
        assert!(select(&[]).is_none());
    }

    /// Simulate the chip: packets are built a whole URB (8 ms) at a
    /// time, `urbs` URBs ahead of the line, from the threshold bit seen
    /// when building. The chip's FIFO fills with each packet and drains 8
    /// octets per millisecond. It must never run dry once started, nor
    /// grow without bound.
    fn simulate(urbs: usize) -> (usize, usize, f64) {
        let mut f = TxFlow::new(false);
        let mut q: VecDeque<u8> = (0..40000).map(|i| i as u8).collect();
        let mut in_flight: VecDeque<usize> = VecDeque::new();
        let mut level = 0usize;
        let (mut min, mut max) = (usize::MAX, 0);
        let mut sent = 0usize;
        let ms_total = 3000;
        for ms in 0..ms_total {
            if ms % ISO_PACKETS == 0 {
                while in_flight.len() < urbs * ISO_PACKETS {
                    let mut out = Vec::new();
                    let threshold = level >= TX_THRESHOLD_OCTETS;
                    for _ in 0..ISO_PACKETS {
                        out.clear();
                        in_flight.push_back(f.b_packet(threshold, &mut q, &mut out) - 1);
                    }
                }
            }
            let n = in_flight.pop_front().unwrap();
            level += n;
            if ms >= 200 {
                sent += n;
            }
            level = level.saturating_sub(8);
            if ms >= 200 {
                min = min.min(level);
                max = max.max(level);
            }
        }
        (min, max, sent as f64 / (ms_total - 200) as f64)
    }

    const TX_THRESHOLD_OCTETS: usize = 96;

    #[test]
    fn b_channel_flow_settles_at_line_rate() {
        for urbs in [2, 3, 4] {
            let (min, max, avg) = simulate(urbs);
            assert!(min > 0, "{urbs} URBs: FIFO ran dry ({min}..{max})");
            assert!(max < 250, "{urbs} URBs: FIFO grew to {max}");
            assert!((7.9..=8.1).contains(&avg), "{urbs} URBs: {avg} octets/ms");
        }
    }

    #[test]
    fn b_channel_prefill_is_bounded() {
        // From empty, the first packets fill the chip's FIFO to about the
        // threshold (96 octets), 14 at a time.
        let mut f = TxFlow::new(false);
        let mut q: VecDeque<u8> = vec![0; 1000].into();
        let mut out = Vec::new();
        let first: Vec<usize> = (0..10)
            .map(|_| {
                out.clear();
                f.b_packet(false, &mut q, &mut out) - 1
            })
            .collect();
        assert_eq!(first[0], 14);
        let total: usize = first.iter().sum();
        assert!(total < 96 + 10 * 9, "{total}");
    }

    #[test]
    fn empty_queue_sends_header_only() {
        let mut f = TxFlow::new(false);
        let mut q = VecDeque::new();
        let mut out = Vec::new();
        assert_eq!(f.b_packet(false, &mut q, &mut out), 1);
        assert_eq!(out, [0]);
    }

    #[test]
    fn d_frames_are_split_and_marked_at_the_end() {
        let mut f = TxFlow::new(true);
        let mut frames: VecDeque<Vec<u8>> =
            vec![(0..20).collect::<Vec<u8>>(), vec![0xaa, 0xbb]].into();
        let mut cur = None;
        let mut packets = Vec::new();
        for _ in 0..40 {
            let mut out = Vec::new();
            f.d_packet(false, &mut cur, &mut frames, &mut out);
            packets.push(out);
        }
        let data: Vec<u8> = packets.iter().flat_map(|p| p[1..].to_vec()).collect();
        let mut want: Vec<u8> = (0..20).collect();
        want.extend([0xaa, 0xbb]);
        assert_eq!(data, want);
        let ends: Vec<usize> = packets
            .iter()
            .enumerate()
            .filter(|(_, p)| p[0] == 1)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(ends.len(), 2);
        // The first packet carries at most 14 octets, so frame 1 ends in
        // packet 1 or later.
        assert!(ends[0] >= 1);
        assert!(packets.iter().all(|p| p.len() <= 15));
    }

    #[test]
    fn rx_parses_status_continuation_and_frames() {
        let mut r = RxFifo::new(16, true);
        let mut data = Vec::new();
        let mut frames = Vec::new();
        // A 20-octet frame (17 + FCS 2 + status 0) in two transfers: a
        // full one with status, then a short continuation without.
        let mut body: Vec<u8> = (1..=17).collect();
        body.extend([0x12, 0x34, 0x00]);
        let mut p1 = vec![0x31, 0x00];
        p1.extend(&body[..14]);
        assert_eq!(p1.len(), 16);
        let st = r.packet(&p1, &mut data, &mut frames).unwrap();
        assert_eq!(st.s0_state, 3);
        assert!(frames.is_empty());
        // After a full-length transfer the next has no status octets, and
        // the frame ends because this one is short and EOF was set.
        assert_eq!(r.packet(&body[14..], &mut data, &mut frames), None);
        assert_eq!(frames, [(1..=17).collect::<Vec<u8>>()]);

        // Bad FCS: status octet non-zero.
        let p = [0x31, 0x00, 1, 2, 3, 4, 0xff];
        r.packet(&p, &mut data, &mut frames);
        assert_eq!(frames.len(), 1);
        assert!(data.is_empty());
    }

    #[test]
    fn rx_transparent_data_passes_through() {
        let mut r = RxFifo::new(16, false);
        let mut data = Vec::new();
        let mut frames = Vec::new();
        r.packet(&[0x30, 0x04, 9, 8, 7], &mut data, &mut frames);
        let mut full = vec![0x30, 0x04];
        full.extend([1u8; 14]);
        r.packet(&full, &mut data, &mut frames);
        r.packet(&[5u8; 16], &mut data, &mut frames);
        r.packet(&[6u8; 3], &mut data, &mut frames);
        // Status again after a short one.
        let st = r.packet(&[0x20, 0x00, 4], &mut data, &mut frames).unwrap();
        assert_eq!(st.s0_state, 2);
        let mut want = vec![9, 8, 7];
        want.extend([1u8; 14]);
        want.extend([5u8; 16]);
        want.extend([6u8; 3]);
        want.push(4);
        assert_eq!(data, want);
    }
}
