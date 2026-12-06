//! RTCP packets (RFC 3550) and the payload-specific feedback messages the
//! gateway uses to ask for a fresh picture: PLI (RFC 4585 section 6.3.1)
//! and FIR (RFC 5104 section 4.3.1).
//!
//! On the ISDN side the matching request is H.230's fast update command
//! (VCU), so a FIR or PLI from Asterisk becomes a VCU towards the Vision
//! and a VCU from the Vision becomes a FIR towards Asterisk.

const SR: u8 = 200;
const RR: u8 = 201;
const SDES: u8 = 202;
const BYE: u8 = 203;
const RTPFB: u8 = 205;
const PSFB: u8 = 206;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportBlock {
    pub ssrc: u32,
    pub fraction_lost: u8,
    /// 24-bit signed.
    pub cumulative_lost: i32,
    pub extended_highest_seq: u32,
    pub jitter: u32,
    pub last_sr: u32,
    pub delay_since_last_sr: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtcpPacket {
    SenderReport {
        ssrc: u32,
        ntp: u64,
        rtp_timestamp: u32,
        packet_count: u32,
        octet_count: u32,
        reports: Vec<ReportBlock>,
    },
    ReceiverReport {
        ssrc: u32,
        reports: Vec<ReportBlock>,
    },
    /// Only the CNAME item of each chunk is kept.
    SourceDescription {
        chunks: Vec<(u32, String)>,
    },
    Bye {
        ssrcs: Vec<u32>,
    },
    /// Picture Loss Indication.
    Pli {
        sender_ssrc: u32,
        media_ssrc: u32,
    },
    /// Full Intra Request, as (target SSRC, command sequence number) pairs.
    Fir {
        sender_ssrc: u32,
        entries: Vec<(u32, u8)>,
    },
    /// Generic NACK, as (PID, BLP) pairs. Parsed so it can be logged.
    Nack {
        sender_ssrc: u32,
        media_ssrc: u32,
        lost: Vec<(u16, u16)>,
    },
    Other {
        packet_type: u8,
        count: u8,
    },
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

fn parse_blocks(b: &[u8], count: usize) -> Option<Vec<ReportBlock>> {
    (0..count)
        .map(|i| {
            let o = i * 24;
            let r = b.get(o..o + 24)?;
            let lost = (be32(r, 4) & 0x00ff_ffff) as i32;
            Some(ReportBlock {
                ssrc: be32(r, 0),
                fraction_lost: r[4],
                cumulative_lost: (lost << 8) >> 8,
                extended_highest_seq: be32(r, 8),
                jitter: be32(r, 12),
                last_sr: be32(r, 16),
                delay_since_last_sr: be32(r, 20),
            })
        })
        .collect()
}

fn write_blocks(out: &mut Vec<u8>, blocks: &[ReportBlock]) {
    for r in blocks {
        out.extend_from_slice(&r.ssrc.to_be_bytes());
        let lost = (r.cumulative_lost as u32) & 0x00ff_ffff;
        out.extend_from_slice(&(((r.fraction_lost as u32) << 24) | lost).to_be_bytes());
        out.extend_from_slice(&r.extended_highest_seq.to_be_bytes());
        out.extend_from_slice(&r.jitter.to_be_bytes());
        out.extend_from_slice(&r.last_sr.to_be_bytes());
        out.extend_from_slice(&r.delay_since_last_sr.to_be_bytes());
    }
}

impl RtcpPacket {
    /// Parse a compound RTCP packet. Unknown types become `Other`;
    /// a malformed packet ends the parse.
    pub fn parse_compound(data: &[u8]) -> Vec<RtcpPacket> {
        let mut out = Vec::new();
        let mut rest = data;
        while rest.len() >= 4 {
            if rest[0] >> 6 != 2 {
                break;
            }
            let count = rest[0] & 0x1f;
            let pt = rest[1];
            let len = (u16::from_be_bytes([rest[2], rest[3]]) as usize + 1) * 4;
            if len > rest.len() {
                break;
            }
            let mut body = &rest[4..len];
            if rest[0] & 0x20 != 0 {
                let pad = *body.last().unwrap_or(&0) as usize;
                body = &body[..body.len().saturating_sub(pad)];
            }
            match Self::parse_one(pt, count, body) {
                Some(p) => out.push(p),
                None => break,
            }
            rest = &rest[len..];
        }
        out
    }

    fn parse_one(pt: u8, count: u8, b: &[u8]) -> Option<RtcpPacket> {
        Some(match pt {
            SR => {
                if b.len() < 24 {
                    return None;
                }
                RtcpPacket::SenderReport {
                    ssrc: be32(b, 0),
                    ntp: ((be32(b, 4) as u64) << 32) | be32(b, 8) as u64,
                    rtp_timestamp: be32(b, 12),
                    packet_count: be32(b, 16),
                    octet_count: be32(b, 20),
                    reports: parse_blocks(&b[24..], count as usize)?,
                }
            }
            RR => RtcpPacket::ReceiverReport {
                ssrc: be32(b.get(..4)?, 0),
                reports: parse_blocks(&b[4..], count as usize)?,
            },
            SDES => {
                let mut chunks = Vec::new();
                let mut pos = 0;
                for _ in 0..count {
                    let ssrc = be32(b.get(pos..pos + 4)?, 0);
                    pos += 4;
                    let mut cname = String::new();
                    while let Some(&t) = b.get(pos) {
                        if t == 0 {
                            break;
                        }
                        let l = *b.get(pos + 1)? as usize;
                        let v = b.get(pos + 2..pos + 2 + l)?;
                        if t == 1 {
                            cname = String::from_utf8_lossy(v).into_owned();
                        }
                        pos += 2 + l;
                    }
                    // Skip the null terminator and pad to a word boundary.
                    pos = (pos + 4) & !3;
                    chunks.push((ssrc, cname));
                }
                RtcpPacket::SourceDescription { chunks }
            }
            BYE => RtcpPacket::Bye {
                ssrcs: (0..count as usize)
                    .map(|i| b.get(i * 4..i * 4 + 4).map(|s| be32(s, 0)))
                    .collect::<Option<_>>()?,
            },
            PSFB | RTPFB => {
                if b.len() < 8 {
                    return None;
                }
                let (sender_ssrc, media_ssrc) = (be32(b, 0), be32(b, 4));
                let fci = &b[8..];
                match (pt, count) {
                    (PSFB, 1) => RtcpPacket::Pli {
                        sender_ssrc,
                        media_ssrc,
                    },
                    (PSFB, 4) => RtcpPacket::Fir {
                        sender_ssrc,
                        entries: fci.chunks_exact(8).map(|e| (be32(e, 0), e[4])).collect(),
                    },
                    (RTPFB, 1) => RtcpPacket::Nack {
                        sender_ssrc,
                        media_ssrc,
                        lost: fci
                            .chunks_exact(4)
                            .map(|e| {
                                (
                                    u16::from_be_bytes([e[0], e[1]]),
                                    u16::from_be_bytes([e[2], e[3]]),
                                )
                            })
                            .collect(),
                    },
                    _ => RtcpPacket::Other {
                        packet_type: pt,
                        count,
                    },
                }
            }
            _ => RtcpPacket::Other {
                packet_type: pt,
                count,
            },
        })
    }

    /// Serialise one packet. Several can be concatenated into a compound.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut body = Vec::new();
        let (pt, count) = match self {
            RtcpPacket::SenderReport {
                ssrc,
                ntp,
                rtp_timestamp,
                packet_count,
                octet_count,
                reports,
            } => {
                body.extend_from_slice(&ssrc.to_be_bytes());
                body.extend_from_slice(&ntp.to_be_bytes());
                body.extend_from_slice(&rtp_timestamp.to_be_bytes());
                body.extend_from_slice(&packet_count.to_be_bytes());
                body.extend_from_slice(&octet_count.to_be_bytes());
                write_blocks(&mut body, reports);
                (SR, reports.len() as u8)
            }
            RtcpPacket::ReceiverReport { ssrc, reports } => {
                body.extend_from_slice(&ssrc.to_be_bytes());
                write_blocks(&mut body, reports);
                (RR, reports.len() as u8)
            }
            RtcpPacket::SourceDescription { chunks } => {
                for (ssrc, cname) in chunks {
                    body.extend_from_slice(&ssrc.to_be_bytes());
                    let c = &cname.as_bytes()[..cname.len().min(255)];
                    body.push(1);
                    body.push(c.len() as u8);
                    body.extend_from_slice(c);
                    // At least one null octet, then pad to 32 bits.
                    body.push(0);
                    while body.len() % 4 != 0 {
                        body.push(0);
                    }
                }
                (SDES, chunks.len() as u8)
            }
            RtcpPacket::Bye { ssrcs } => {
                for s in ssrcs {
                    body.extend_from_slice(&s.to_be_bytes());
                }
                (BYE, ssrcs.len() as u8)
            }
            RtcpPacket::Pli {
                sender_ssrc,
                media_ssrc,
            } => {
                body.extend_from_slice(&sender_ssrc.to_be_bytes());
                body.extend_from_slice(&media_ssrc.to_be_bytes());
                (PSFB, 1)
            }
            RtcpPacket::Fir {
                sender_ssrc,
                entries,
            } => {
                body.extend_from_slice(&sender_ssrc.to_be_bytes());
                // Media source SSRC is unused for FIR and must be 0.
                body.extend_from_slice(&0u32.to_be_bytes());
                for (ssrc, seq) in entries {
                    body.extend_from_slice(&ssrc.to_be_bytes());
                    body.extend_from_slice(&[*seq, 0, 0, 0]);
                }
                (PSFB, 4)
            }
            RtcpPacket::Nack {
                sender_ssrc,
                media_ssrc,
                lost,
            } => {
                body.extend_from_slice(&sender_ssrc.to_be_bytes());
                body.extend_from_slice(&media_ssrc.to_be_bytes());
                for (pid, blp) in lost {
                    body.extend_from_slice(&pid.to_be_bytes());
                    body.extend_from_slice(&blp.to_be_bytes());
                }
                (RTPFB, 1)
            }
            RtcpPacket::Other { .. } => return Vec::new(),
        };
        let mut out = vec![0x80 | (count & 0x1f), pt];
        out.extend_from_slice(&((body.len() / 4) as u16).to_be_bytes());
        out.extend_from_slice(&body);
        out
    }

    pub fn compound(packets: &[RtcpPacket]) -> Vec<u8> {
        packets.iter().flat_map(|p| p.to_bytes()).collect()
    }

    /// True for the requests that mean "send a full picture now".
    pub fn is_keyframe_request(&self) -> bool {
        matches!(self, RtcpPacket::Pli { .. } | RtcpPacket::Fir { .. })
    }
}

/// The current wall clock as a 64-bit NTP timestamp.
pub fn ntp_now() -> u64 {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = d.as_secs() + 2_208_988_800;
    let frac = ((d.subsec_nanos() as u64) << 32) / 1_000_000_000;
    (secs << 32) | frac
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compound_round_trip() {
        let block = ReportBlock {
            ssrc: 9,
            fraction_lost: 3,
            cumulative_lost: -2,
            extended_highest_seq: 70000,
            jitter: 12,
            last_sr: 0x1234_5678,
            delay_since_last_sr: 65536,
        };
        let pkts = vec![
            RtcpPacket::SenderReport {
                ssrc: 1,
                ntp: ntp_now(),
                rtp_timestamp: 160,
                packet_count: 10,
                octet_count: 1600,
                reports: vec![block],
            },
            RtcpPacket::SourceDescription {
                chunks: vec![(1, "h320gw@10.0.0.2".into())],
            },
            RtcpPacket::Fir {
                sender_ssrc: 1,
                entries: vec![(9, 4)],
            },
            RtcpPacket::Pli {
                sender_ssrc: 1,
                media_ssrc: 9,
            },
            RtcpPacket::Nack {
                sender_ssrc: 1,
                media_ssrc: 9,
                lost: vec![(100, 0b101)],
            },
            RtcpPacket::Bye { ssrcs: vec![1] },
        ];
        let bytes = RtcpPacket::compound(&pkts);
        assert!(crate::rtp::is_rtcp(&bytes));
        assert_eq!(RtcpPacket::parse_compound(&bytes), pkts);
    }

    /// A PLI as sent by Chrome: V=2, FMT=1, PT=206, length 2.
    #[test]
    fn parses_wire_pli() {
        let b = [0x81, 206, 0, 2, 0, 0, 0, 1, 0xaa, 0xbb, 0xcc, 0xdd];
        let p = RtcpPacket::parse_compound(&b);
        assert_eq!(
            p,
            vec![RtcpPacket::Pli {
                sender_ssrc: 1,
                media_ssrc: 0xaabb_ccdd
            }]
        );
        assert!(p[0].is_keyframe_request());
    }
}
