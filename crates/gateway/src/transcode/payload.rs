//! RTP payload formats for H.264 (RFC 6184) and VP8 (RFC 7741).
//!
//! Coded pictures go in and out whole: H.264 as NAL units with Annex B
//! start codes, VP8 as frames, which is what libav wants and gives.

use sip::rtp::RtpPacket;

use super::IpVideo;

const START_CODE: [u8; 4] = [0, 0, 0, 1];
const STAP_A: u8 = 24;
const FU_A: u8 = 28;

/// A packet this many numbers behind is late; further back, the sender has
/// started over (RFC 3550 appendix A.1, MAX_MISORDER).
const MAX_LATE: u16 = 100;

/// Collects RTP packets into coded pictures.
pub struct Unpacker {
    ip: IpVideo,
    /// The source, and the sequence number expected next.
    next: Option<(u32, u16)>,
    timestamp: u32,
    picture: Vec<u8>,
    /// Part of the current VP8 frame is missing.
    broken: bool,
    /// Where an unfinished H.264 fragmented NAL unit starts in `picture`.
    fragment: Option<usize>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Unpacked {
    pub pictures: Vec<Vec<u8>>,
    /// Packets are missing: the decoder needs a keyframe to recover.
    pub lost: bool,
}

impl Unpacker {
    pub fn new(ip: IpVideo) -> Self {
        Unpacker {
            ip,
            next: None,
            timestamp: 0,
            picture: Vec::new(),
            broken: false,
            fragment: None,
        }
    }

    pub fn push(&mut self, p: &RtpPacket) -> Unpacked {
        let mut out = Unpacked::default();
        if let Some((ssrc, next)) = self.next {
            let ahead = p.sequence.wrapping_sub(next);
            if ssrc == p.ssrc && ahead >= MAX_LATE.wrapping_neg() {
                return out; // late or repeated
            }
            if ssrc != p.ssrc || ahead != 0 {
                out.lost = true;
                self.broken = true;
                self.drop_fragment();
            }
        }
        self.next = Some((p.ssrc, p.sequence.wrapping_add(1)));
        if p.timestamp != self.timestamp {
            // The packet with the marker went missing.
            self.finish(&mut out);
            // A loss between two pictures may have hit either.
            self.broken = out.lost && self.ip == IpVideo::H264;
            self.timestamp = p.timestamp;
        }
        match self.ip {
            IpVideo::H264 => self.h264(&p.payload),
            IpVideo::Vp8 => self.vp8(&p.payload),
        }
        if p.marker {
            self.finish(&mut out);
        }
        out
    }

    fn finish(&mut self, out: &mut Unpacked) {
        self.drop_fragment();
        let picture = std::mem::take(&mut self.picture);
        // H.264 decoders make do with the slices that arrived. Half a VP8
        // frame is of no use.
        let usable = self.ip == IpVideo::H264 || !self.broken;
        if usable && !picture.is_empty() {
            out.pictures.push(picture);
        }
        self.broken = false;
    }

    fn drop_fragment(&mut self) {
        if let Some(at) = self.fragment.take() {
            self.picture.truncate(at);
        }
    }

    fn nal(&mut self, nal: &[u8]) {
        self.picture.extend(START_CODE);
        self.picture.extend(nal);
    }

    fn h264(&mut self, payload: &[u8]) {
        let Some(&first) = payload.first() else {
            return;
        };
        if first & 31 != FU_A {
            self.drop_fragment();
        }
        match first & 31 {
            1..=23 => self.nal(payload),
            STAP_A => {
                let mut rest = &payload[1..];
                while let Some((len, more)) = rest.split_first_chunk::<2>() {
                    let len = usize::from(u16::from_be_bytes(*len));
                    if len == 0 || len > more.len() {
                        break;
                    }
                    self.nal(&more[..len]);
                    rest = &more[len..];
                }
            }
            FU_A if payload.len() > 2 => {
                let header = payload[1];
                if header & 0x80 != 0 {
                    self.drop_fragment();
                    self.fragment = Some(self.picture.len());
                    self.nal(&[first & 0xE0 | header & 31]);
                }
                if self.fragment.is_some() {
                    self.picture.extend(&payload[2..]);
                    if header & 0x40 != 0 {
                        self.fragment = None;
                    }
                }
            }
            t => tracing::debug!("H.264 RTP: packet type {t} not supported"),
        }
    }

    fn vp8(&mut self, payload: &[u8]) {
        let Some((start, data)) = vp8_data(payload) else {
            self.broken = true;
            return;
        };
        if start {
            // The whole frame is still to come, whatever was lost before.
            self.picture.clear();
            self.broken = false;
        } else if self.picture.is_empty() {
            self.broken = true;
        }
        self.picture.extend(data);
    }
}

/// Splits a VP8 payload from its descriptor (RFC 7741 section 4.2). Also
/// tells whether a frame starts here.
fn vp8_data(p: &[u8]) -> Option<(bool, &[u8])> {
    let first = *p.first()?;
    let start = first & 0x10 != 0 && first & 0x07 == 0;
    let mut at = 1;
    if first & 0x80 != 0 {
        let ext = *p.get(at)?;
        at += 1;
        if ext & 0x80 != 0 {
            // PictureID, 7 or 15 bits.
            at += if p.get(at)? & 0x80 != 0 { 2 } else { 1 };
        }
        if ext & 0x40 != 0 {
            at += 1; // TL0PICIDX
        }
        if ext & 0x30 != 0 {
            at += 1; // TID, Y, KEYIDX
        }
    }
    let data = p.get(at..)?;
    (!data.is_empty()).then_some((start, data))
}

/// Cuts a coded picture into RTP payloads of at most `max` octets.
pub fn pack(ip: IpVideo, picture: &[u8], max: usize) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    match ip {
        IpVideo::Vp8 => {
            for (i, part) in picture.chunks(max - 1).enumerate() {
                // S marks the start of the (only) partition.
                let descriptor = if i == 0 { 0x10 } else { 0 };
                out.push([&[descriptor], part].concat());
            }
        }
        IpVideo::H264 => {
            for nal in nal_units(picture) {
                if nal.len() <= max {
                    out.push(nal.to_vec());
                    continue;
                }
                let indicator = nal[0] & 0xE0 | FU_A;
                let kind = nal[0] & 31;
                let parts = nal[1..].chunks(max - 2);
                let last = parts.len() - 1;
                for (i, part) in parts.enumerate() {
                    let start = if i == 0 { 0x80 } else { 0 };
                    let end = if i == last { 0x40 } else { 0 };
                    out.push([&[indicator, start | end | kind], part].concat());
                }
            }
        }
    }
    out
}

/// The NAL units between Annex B start codes.
fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let starts: Vec<usize> = data
        .windows(3)
        .enumerate()
        .filter(|(_, w)| *w == [0, 0, 1])
        .map(|(i, _)| i)
        .collect();
    starts
        .iter()
        .enumerate()
        .filter_map(|(k, &s)| {
            let end = starts.get(k + 1).copied().unwrap_or(data.len());
            let nal = &data[s + 3..end];
            // Zeros here belong to the next, longer start code: a NAL
            // unit never ends in one.
            let len = nal.iter().rposition(|&b| b != 0)? + 1;
            Some(&nal[..len])
        })
        .collect()
}

/// H.264 parameter sets from SDP (`sprop-parameter-sets`), with start
/// codes.
pub fn parameter_sets(fmtp: Option<&str>) -> Vec<u8> {
    let sets = fmtp
        .unwrap_or_default()
        .split(';')
        .find_map(|kv| kv.trim().strip_prefix("sprop-parameter-sets="));
    let mut out = Vec::new();
    for set in sets.unwrap_or_default().split(',') {
        if let Some(nal) = base64(set).filter(|n| !n.is_empty()) {
            out.extend(START_CODE);
            out.extend(nal);
        }
    }
    out
}

fn base64(s: &str) -> Option<Vec<u8>> {
    let (mut bits, mut n) = (0u32, 0);
    let mut out = Vec::new();
    for c in s.trim().trim_end_matches('=').bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = bits << 6 | u32::from(v);
        n += 6;
        if n >= 8 {
            n -= 8;
            out.push((bits >> n) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packets(payloads: Vec<Vec<u8>>, seq: u16, timestamp: u32) -> Vec<RtpPacket> {
        let last = payloads.len() - 1;
        payloads
            .into_iter()
            .enumerate()
            .map(|(i, payload)| RtpPacket {
                marker: i == last,
                payload_type: 96,
                sequence: seq.wrapping_add(i as u16),
                timestamp,
                ssrc: 1,
                csrc: vec![],
                extension: None,
                payload,
            })
            .collect()
    }

    /// Two NAL units: a small one and one that needs fragments.
    fn h264_picture() -> Vec<u8> {
        let mut p = vec![0, 0, 0, 1, 0x67, 1, 2, 3, 0, 0, 1, 0x65];
        p.extend((0..3000u32).map(|i| (i % 250 + 1) as u8));
        p
    }

    fn with_long_start_codes(p: &[u8]) -> Vec<u8> {
        nal_units(p)
            .iter()
            .flat_map(|n| [&START_CODE[..], n].concat())
            .collect()
    }

    #[test]
    fn h264_round_trip() {
        let picture = h264_picture();
        let payloads = pack(IpVideo::H264, &picture, 1200);
        assert_eq!(payloads.len(), 4);
        assert!(payloads.iter().all(|p| p.len() <= 1200));
        assert_eq!(payloads[0], [0x67, 1, 2, 3]);
        let mut u = Unpacker::new(IpVideo::H264);
        let mut got = Vec::new();
        for (k, seq) in [65534u16, 2].into_iter().enumerate() {
            for p in packets(payloads.clone(), seq, k as u32 * 3000) {
                let r = u.push(&p);
                assert!(!r.lost);
                got.extend(r.pictures);
            }
        }
        assert_eq!(got, vec![with_long_start_codes(&picture); 2]);
    }

    #[test]
    fn h264_aggregates_and_loss() {
        let mut u = Unpacker::new(IpVideo::H264);
        let stap = vec![0x78, 0, 2, 0x67, 9, 0, 3, 0x68, 8, 8];
        let r = u.push(&packets(vec![stap], 10, 0)[0]);
        assert_eq!(r.pictures, [[0, 0, 0, 1, 0x67, 9, 0, 0, 0, 1, 0x68, 8, 8]]);
        // Without a middle fragment only the small NAL unit is left.
        let mut p = packets(pack(IpVideo::H264, &h264_picture(), 1200), 11, 3000);
        let missing = p.remove(2);
        let r: Vec<_> = p.iter().map(|p| u.push(p)).collect();
        assert!(r[2].lost && !r[1].lost);
        assert_eq!(r[2].pictures, [[0, 0, 0, 1, 0x67, 1, 2, 3]]);
        // It turns up late, and is ignored.
        assert_eq!(u.push(&missing), Unpacked::default());
        // A new sender is not late, whatever its numbers.
        let mut other = packets(vec![vec![0x41, 5]], 3, 6000).remove(0);
        other.ssrc = 2;
        let r = u.push(&other);
        assert!(r.lost);
        assert_eq!(r.pictures, [[0, 0, 0, 1, 0x41, 5]]);
    }

    #[test]
    fn a_missing_marker_ends_the_picture_at_the_next_timestamp() {
        let mut u = Unpacker::new(IpVideo::H264);
        let first = packets(vec![vec![0x41, 1], vec![0x41, 2]], 0, 0);
        assert_eq!(u.push(&first[0]), Unpacked::default());
        let next = packets(vec![vec![0x41, 3]], 2, 3000);
        let r = u.push(&next[0]);
        assert!(r.lost);
        assert_eq!(
            r.pictures,
            [vec![0, 0, 0, 1, 0x41, 1], vec![0, 0, 0, 1, 0x41, 3]]
        );
    }

    #[test]
    fn vp8_round_trip_and_loss() {
        let frame: Vec<u8> = (0..3000u32).map(|i| i as u8).collect();
        let payloads = pack(IpVideo::Vp8, &frame, 1200);
        assert_eq!(payloads.len(), 3);
        let mut u = Unpacker::new(IpVideo::Vp8);
        let mut feed = |p: &[RtpPacket]| {
            let mut all = Unpacked::default();
            for p in p {
                let r = u.push(p);
                all.lost |= r.lost;
                all.pictures.extend(r.pictures);
            }
            all
        };
        let whole = |lost| Unpacked {
            pictures: vec![frame.clone()],
            lost,
        };
        assert_eq!(feed(&packets(payloads.clone(), 0, 0)), whole(false));
        // The second packet of a frame is lost: no frame.
        let mut p = packets(payloads.clone(), 3, 3000);
        p.remove(1);
        let r = feed(&p);
        assert!(r.lost && r.pictures.is_empty());
        // The first is lost: no frame either.
        let r = feed(&packets(payloads.clone(), 6, 6000)[1..]);
        assert!(r.lost && r.pictures.is_empty());
        // The end is lost: the frame after is whole.
        feed(&packets(payloads.clone(), 9, 9000)[..2]);
        assert_eq!(feed(&packets(payloads.clone(), 12, 12000)), whole(true));
    }

    #[test]
    fn vp8_descriptors() {
        // X, S; I, L, T, K; 15-bit PictureID; TL0PICIDX; TID/KEYIDX.
        let long = [0x90, 0xF0, 0x81, 0x02, 7, 0x20, 0xAA];
        assert_eq!(vp8_data(&long), Some((true, &[0xAA][..])));
        let short = [0x80, 0x80, 0x01, 0xBB];
        assert_eq!(vp8_data(&short), Some((false, &[0xBB][..])));
        assert_eq!(vp8_data(&[0x90, 0x80]), None);
        assert_eq!(vp8_data(&[]), None);
    }

    #[test]
    fn sdp_parameter_sets() {
        let fmtp = "packetization-mode=1; sprop-parameter-sets=Z0IAHg==,aM4G4g==";
        assert_eq!(
            parameter_sets(Some(fmtp)),
            [0, 0, 0, 1, 0x67, 0x42, 0, 0x1E, 0, 0, 0, 1, 0x68, 0xCE, 6, 0xE2]
        );
        assert!(parameter_sets(Some("packetization-mode=1")).is_empty());
        assert!(parameter_sets(None).is_empty());
    }
}
