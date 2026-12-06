//! RTP packets and per-stream sender/receiver state (RFC 3550).
//!
//! Payloads are opaque here. H.261 payload headers (RFC 4587) belong to the
//! `h261` crate; this module only moves packets and keeps the statistics
//! that RTCP reports need.

/// A parsed RTP packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtpPacket {
    pub marker: bool,
    pub payload_type: u8,
    pub sequence: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub csrc: Vec<u32>,
    /// Header extension as (profile, data), kept but not interpreted.
    pub extension: Option<(u16, Vec<u8>)>,
    pub payload: Vec<u8>,
}

impl RtpPacket {
    pub fn parse(data: &[u8]) -> Option<Self> {
        if data.len() < 12 || data[0] >> 6 != 2 {
            return None;
        }
        let padding = data[0] & 0x20 != 0;
        let has_ext = data[0] & 0x10 != 0;
        let cc = (data[0] & 0x0f) as usize;
        let mut pos = 12 + cc * 4;
        if data.len() < pos {
            return None;
        }
        let csrc = (0..cc)
            .map(|i| u32::from_be_bytes(data[12 + i * 4..16 + i * 4].try_into().unwrap()))
            .collect();
        let extension = if has_ext {
            if data.len() < pos + 4 {
                return None;
            }
            let profile = u16::from_be_bytes([data[pos], data[pos + 1]]);
            let words = u16::from_be_bytes([data[pos + 2], data[pos + 3]]) as usize;
            let end = pos + 4 + words * 4;
            if data.len() < end {
                return None;
            }
            let ext = data[pos + 4..end].to_vec();
            pos = end;
            Some((profile, ext))
        } else {
            None
        };
        let mut end = data.len();
        if padding {
            let pad = *data.last()? as usize;
            if pad == 0 || pos + pad > end {
                return None;
            }
            end -= pad;
        }
        Some(RtpPacket {
            marker: data[1] & 0x80 != 0,
            payload_type: data[1] & 0x7f,
            sequence: u16::from_be_bytes([data[2], data[3]]),
            timestamp: u32::from_be_bytes(data[4..8].try_into().unwrap()),
            ssrc: u32::from_be_bytes(data[8..12].try_into().unwrap()),
            csrc,
            extension,
            payload: data[pos..end].to_vec(),
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + self.payload.len());
        let ext = if self.extension.is_some() { 0x10 } else { 0 };
        out.push(0x80 | ext | (self.csrc.len() as u8 & 0x0f));
        out.push(((self.marker as u8) << 7) | (self.payload_type & 0x7f));
        out.extend_from_slice(&self.sequence.to_be_bytes());
        out.extend_from_slice(&self.timestamp.to_be_bytes());
        out.extend_from_slice(&self.ssrc.to_be_bytes());
        for c in &self.csrc {
            out.extend_from_slice(&c.to_be_bytes());
        }
        if let Some((profile, data)) = &self.extension {
            out.extend_from_slice(&profile.to_be_bytes());
            out.extend_from_slice(&((data.len().div_ceil(4)) as u16).to_be_bytes());
            out.extend_from_slice(data);
            out.resize(out.len() + (4 - data.len() % 4) % 4, 0);
        }
        out.extend_from_slice(&self.payload);
        out
    }
}

/// True if the first bytes look like RTCP rather than RTP, for sockets that
/// carry both (RFC 5761 section 4).
pub fn is_rtcp(data: &[u8]) -> bool {
    data.len() >= 2 && data[0] >> 6 == 2 && (192..=223).contains(&data[1])
}

/// Outgoing stream state: SSRC, sequence numbers and counters for SR.
#[derive(Debug, Clone)]
pub struct RtpSender {
    pub ssrc: u32,
    pub payload_type: u8,
    next_seq: u16,
    pub packets_sent: u32,
    pub octets_sent: u32,
    pub last_timestamp: u32,
}

impl RtpSender {
    pub fn new(ssrc: u32, payload_type: u8, first_seq: u16) -> Self {
        RtpSender {
            ssrc,
            payload_type,
            next_seq: first_seq,
            packets_sent: 0,
            octets_sent: 0,
            last_timestamp: 0,
        }
    }

    pub fn packet(&mut self, timestamp: u32, marker: bool, payload: Vec<u8>) -> RtpPacket {
        let seq = self.next_seq;
        self.next_seq = seq.wrapping_add(1);
        self.packets_sent = self.packets_sent.wrapping_add(1);
        self.octets_sent = self.octets_sent.wrapping_add(payload.len() as u32);
        self.last_timestamp = timestamp;
        RtpPacket {
            marker,
            payload_type: self.payload_type,
            sequence: seq,
            timestamp,
            ssrc: self.ssrc,
            csrc: Vec::new(),
            extension: None,
            payload,
        }
    }
}

/// Incoming stream statistics, following RFC 3550 appendix A.1, A.3 and A.8.
#[derive(Debug, Clone)]
pub struct RtpReceiver {
    pub ssrc: Option<u32>,
    clock_rate: u32,
    base_seq: u32,
    max_seq: u16,
    cycles: u32,
    received: u32,
    expected_prior: u32,
    received_prior: u32,
    transit: Option<i64>,
    /// Interarrival jitter in timestamp units, scaled by 16 as in A.8.
    jitter_x16: u64,
    /// Middle 32 bits of the NTP time of the last SR, and when it came.
    pub last_sr: Option<(u32, std::time::Instant)>,
}

impl RtpReceiver {
    pub fn new(clock_rate: u32) -> Self {
        RtpReceiver {
            ssrc: None,
            clock_rate,
            base_seq: 0,
            max_seq: 0,
            cycles: 0,
            received: 0,
            expected_prior: 0,
            received_prior: 0,
            transit: None,
            jitter_x16: 0,
            last_sr: None,
        }
    }

    /// Account for one packet. `arrival` is a monotonic clock in seconds.
    pub fn on_packet(&mut self, pkt: &RtpPacket, arrival: f64) {
        if self.ssrc != Some(pkt.ssrc) {
            // New source (or SSRC change after a re-INVITE): restart.
            *self = RtpReceiver::new(self.clock_rate);
            self.ssrc = Some(pkt.ssrc);
            self.base_seq = pkt.sequence as u32;
            self.max_seq = pkt.sequence;
        } else {
            let delta = pkt.sequence.wrapping_sub(self.max_seq);
            if delta != 0 && delta < 0x8000 {
                if pkt.sequence < self.max_seq {
                    self.cycles += 1 << 16;
                }
                self.max_seq = pkt.sequence;
            }
        }
        self.received += 1;
        let arrival_ts = (arrival * self.clock_rate as f64) as i64;
        let transit = arrival_ts - pkt.timestamp as i64;
        if let Some(prev) = self.transit {
            let d = (transit - prev).unsigned_abs();
            // J += (|D| - J) / 16, kept scaled by 16.
            self.jitter_x16 = self.jitter_x16 + d - ((self.jitter_x16 + 8) >> 4);
        }
        self.transit = Some(transit);
    }

    pub fn extended_max(&self) -> u32 {
        self.cycles + self.max_seq as u32
    }

    pub fn packets_received(&self) -> u32 {
        self.received
    }

    /// Build a report block and reset the interval counters.
    pub fn report_block(&mut self, now: std::time::Instant) -> Option<crate::rtcp::ReportBlock> {
        let ssrc = self.ssrc?;
        let expected = self.extended_max() - self.base_seq + 1;
        let lost_total = expected as i64 - self.received as i64;
        let expected_interval = expected - self.expected_prior;
        let received_interval = self.received - self.received_prior;
        self.expected_prior = expected;
        self.received_prior = self.received;
        let lost_interval = expected_interval as i64 - received_interval as i64;
        let fraction = if expected_interval == 0 || lost_interval <= 0 {
            0
        } else {
            ((lost_interval << 8) / expected_interval as i64) as u8
        };
        let (lsr, dlsr) = match self.last_sr {
            Some((lsr, at)) => (lsr, (now.duration_since(at).as_secs_f64() * 65536.0) as u32),
            None => (0, 0),
        };
        Some(crate::rtcp::ReportBlock {
            ssrc,
            fraction_lost: fraction,
            cumulative_lost: lost_total.clamp(-0x80_0000, 0x7f_ffff) as i32,
            extended_highest_seq: self.extended_max(),
            jitter: (self.jitter_x16 >> 4) as u32,
            last_sr: lsr,
            delay_since_last_sr: dlsr,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_with_csrc_and_extension() {
        let p = RtpPacket {
            marker: true,
            payload_type: 31,
            sequence: 65535,
            timestamp: 0xdead_beef,
            ssrc: 0x1234_5678,
            csrc: vec![7, 8],
            extension: Some((0xbede, vec![1, 2, 3, 4])),
            payload: vec![9; 10],
        };
        assert_eq!(RtpPacket::parse(&p.to_bytes()), Some(p));
    }

    #[test]
    fn strips_padding() {
        let mut b = RtpPacket {
            marker: false,
            payload_type: 8,
            sequence: 1,
            timestamp: 160,
            ssrc: 1,
            csrc: vec![],
            extension: None,
            payload: vec![1, 2, 3],
        }
        .to_bytes();
        b[0] |= 0x20;
        b.extend_from_slice(&[0, 0, 3]);
        assert_eq!(RtpPacket::parse(&b).unwrap().payload, vec![1, 2, 3]);
        assert!(!is_rtcp(&b));
    }

    #[test]
    fn counts_loss_and_wrap() {
        let mut tx = RtpSender::new(5, 8, 65530);
        let mut rx = RtpReceiver::new(8000);
        for i in 0..20u32 {
            let p = tx.packet(i * 160, false, vec![0; 160]);
            if i != 7 {
                rx.on_packet(&p, i as f64 * 0.02);
            }
        }
        let rb = rx.report_block(std::time::Instant::now()).unwrap();
        assert_eq!(rb.cumulative_lost, 1);
        assert_eq!(rb.extended_highest_seq, 65536 + 13);
        assert_eq!(rb.fraction_lost, (256 / 20) as u8);
        assert_eq!(rb.jitter, 0);
    }
}
