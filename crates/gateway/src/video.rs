//! Video between the H.221 video channel and RTP.
//!
//! The gateway splits video handling in two:
//!
//! - [`VideoBridge`] owns what is fixed by H.320: the H.261 BCH framing
//!   (H.261 clause 5.4) on the ISDN side, the synchronous line that always
//!   needs bits, and detecting pauses.
//! - A [`VideoPipeline`] turns the raw H.261 bitstream into RTP payloads
//!   and back. [`H261Passthrough`] repacks H.261 per RFC 4587 without
//!   decoding it.
//!
//! Asterisk never transcodes video, so a SIP far end without H.261 gets no
//! picture through the passthrough. A transcoder (for example H.261 to
//! H.264 and back) slots in as another [`VideoPipeline`]: it offers its
//! own codecs in SDP, and decides itself whether a fast update request
//! from one side needs to reach the other or can be served by its own
//! encoder.

use h261::rtp::{Depacketizer, DepacketizerEvent, Packetizer, TICKS_PER_TR};
use h261::{BitBuf, FecDecoder, FecEncoder, FecEvent};
use sip::rtp::RtpPacket;

/// One RTP video packet for the IP side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoPacket {
    /// 90 kHz RTP timestamp.
    pub timestamp: u32,
    /// Last packet of a picture.
    pub marker: bool,
    pub payload: Vec<u8>,
}

/// What a [`VideoPipeline`] has to say between packets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Poll {
    /// The H.261 bits handed over end on a picture boundary.
    pub boundary: bool,
    /// The pipeline needs a full picture from the IP side.
    pub keyframe_from_ip: bool,
}

/// Converts between the Vision's H.261 bitstream and RTP video.
pub trait VideoPipeline: Send {
    /// Video codecs to offer and accept in SDP, best first.
    fn ip_codecs(&self) -> Vec<sip::Codec>;

    /// The SIP side settled on `codec` with the far end's `fmtp`.
    fn negotiated(&mut self, _codec: sip::Codec, _fmtp: Option<&str>) {}

    /// The H.221 video channel towards the Vision now carries this many
    /// bit/s (it changes with the mode). An encoder aims at it.
    fn isdn_video_rate(&mut self, _bits_per_second: usize) {}

    /// H.261 bits from the Vision, with the BCH framing already removed.
    /// Take what you need from `bits`; append packets to `out`.
    fn isdn_to_ip(&mut self, bits: &mut BitBuf, out: &mut Vec<VideoPacket>);

    /// The Vision's encoder has paused (only fill frames arrive). Push out
    /// anything held back waiting for the next start code.
    fn flush_isdn(&mut self, out: &mut Vec<VideoPacket>);

    /// One RTP video packet from the IP side. Append H.261 bits for the
    /// Vision to `out`. Return true when `out` now ends on a picture
    /// boundary, so the line can be padded and the picture sent at once.
    fn ip_to_isdn(&mut self, pkt: &RtpPacket, out: &mut BitBuf) -> bool;

    /// Called every 10 ms. A pipeline that works in the background hands
    /// over what is ready: packets for the IP side in `to_ip`, H.261 bits
    /// for the Vision in `to_isdn`.
    fn poll(&mut self, _to_ip: &mut Vec<VideoPacket>, _to_isdn: &mut BitBuf) -> Poll {
        Poll::default()
    }

    /// The IP far end asked for a full picture. Return true if the request
    /// should go on to the Vision as an H.230 fast update (VCU); a
    /// transcoder answers it with its own encoder and returns false.
    fn ip_wants_keyframe(&mut self) -> bool {
        true
    }

    /// The Vision asked for a full picture (VCU). Return true if the
    /// request should go on to the IP far end (RTCP FIR/PLI or SIP INFO).
    fn isdn_wants_keyframe(&mut self) -> bool {
        true
    }
}

/// RFC 4587 packets carry at most this much, header included.
pub const MAX_RTP_PAYLOAD: usize = 1200;

/// H.261 straight through, repacked between H.221 and RFC 4587.
pub struct H261Passthrough {
    packetizer: Packetizer,
    depacketizer: Depacketizer,
    /// The RTP source `depacketizer` follows.
    ssrc: Option<u32>,
    /// TR of the last picture and its unwrapped timestamp.
    last_tr: Option<u8>,
    timestamp: u32,
}

impl Default for H261Passthrough {
    fn default() -> Self {
        Self::new()
    }
}

impl H261Passthrough {
    pub fn new() -> Self {
        H261Passthrough {
            packetizer: Packetizer::new(MAX_RTP_PAYLOAD),
            depacketizer: Depacketizer::new(),
            ssrc: None,
            last_tr: None,
            timestamp: 0,
        }
    }

    fn drain(&mut self, out: &mut Vec<VideoPacket>) {
        while let Some(p) = self.packetizer.pop() {
            if let Some(tr) = p.temporal_reference {
                if let Some(last) = self.last_tr {
                    // TR counts 29.97 Hz periods modulo 32.
                    let steps = u32::from(tr.wrapping_sub(last) & 31);
                    self.timestamp = self.timestamp.wrapping_add(steps * TICKS_PER_TR);
                }
                self.last_tr = Some(tr);
            }
            out.push(VideoPacket {
                timestamp: self.timestamp,
                marker: p.marker,
                payload: p.payload(),
            });
        }
    }
}

impl VideoPipeline for H261Passthrough {
    fn ip_codecs(&self) -> Vec<sip::Codec> {
        vec![sip::Codec::H261]
    }

    fn isdn_to_ip(&mut self, bits: &mut BitBuf, out: &mut Vec<VideoPacket>) {
        self.packetizer.push(bits);
        self.drain(out);
    }

    fn flush_isdn(&mut self, out: &mut Vec<VideoPacket>) {
        self.packetizer.flush();
        self.drain(out);
    }

    fn ip_to_isdn(&mut self, pkt: &RtpPacket, out: &mut BitBuf) -> bool {
        if self.ssrc.replace(pkt.ssrc).is_some_and(|s| s != pkt.ssrc) {
            // Another sender, after a transfer or a re-INVITE. Its
            // sequence numbers start afresh, and a depacketizer still
            // following the old ones could take them all for stale.
            self.depacketizer = Depacketizer::new();
        }
        self.depacketizer.push(pkt.sequence, &pkt.payload);
        for e in self.depacketizer.take_events() {
            match e {
                DepacketizerEvent::Loss(n) => tracing::debug!("video RTP: {n} packets lost"),
                DepacketizerEvent::Skipped => {}
                DepacketizerEvent::Malformed => tracing::debug!("video RTP: malformed payload"),
            }
        }
        out.append(self.depacketizer.output());
        pkt.marker
    }
}

/// Frame times with no new video before the pipeline is flushed. One
/// BCH frame is 512 line bits, which is more than one 10 ms H.221 frame
/// carries at 1B, so a single empty frame time is normal.
const IDLE_FLUSH_FRAMES: u32 = 3;

/// Statistics, for logs and tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoStats {
    pub isdn_bits_in: u64,
    pub h261_bits_from_isdn: u64,
    pub rtp_packets_out: u64,
    pub rtp_packets_in: u64,
    pub h261_bits_to_isdn: u64,
    pub fec_locks: u64,
    pub fec_lock_losses: u64,
    pub fec_corrected: u64,
    pub fec_uncorrectable: u64,
    pub overflows: u64,
    /// BCH frames sent to the Vision, and how many of them carried video.
    pub fec_frames_to_isdn: u64,
    pub fec_video_frames_to_isdn: u64,
}

/// Both directions of video for one call.
pub struct VideoBridge {
    pipeline: Box<dyn VideoPipeline>,
    fec_rx: FecDecoder,
    fec_tx: FecEncoder,
    /// Line bits built but not yet taken by the multiplexer.
    line: BitBuf,
    idle_frames: u32,
    flushed: bool,
    /// Drop queued IP video above this many bits.
    max_pending: usize,
    pub stats: VideoStats,
}

impl VideoBridge {
    pub fn new(pipeline: Box<dyn VideoPipeline>) -> Self {
        VideoBridge {
            pipeline,
            fec_rx: FecDecoder::default(),
            fec_tx: FecEncoder::new(),
            line: BitBuf::new(),
            idle_frames: 0,
            flushed: true,
            max_pending: 128_000,
            stats: VideoStats::default(),
        }
    }

    pub fn pipeline(&mut self) -> &mut dyn VideoPipeline {
        self.pipeline.as_mut()
    }

    /// Video bits from one received H.221 frame time. Returns packets for
    /// the IP side.
    pub fn isdn_rx(&mut self, line_bits: &[bool]) -> Vec<VideoPacket> {
        self.stats.isdn_bits_in += line_bits.len() as u64;
        let mut bits: BitBuf = line_bits.iter().copied().collect();
        self.fec_rx.push(&mut bits);
        for e in self.fec_rx.take_events() {
            match e {
                FecEvent::Locked => {
                    tracing::info!("H.261 BCH framing locked");
                    self.stats.fec_locks += 1;
                }
                FecEvent::LostLock => {
                    tracing::warn!("H.261 BCH framing lost");
                    self.stats.fec_lock_losses += 1;
                }
                FecEvent::Corrected(n) => self.stats.fec_corrected += n as u64,
                FecEvent::Uncorrectable => self.stats.fec_uncorrectable += 1,
            }
        }
        let mut out = Vec::new();
        let video = self.fec_rx.output();
        if video.is_empty() {
            self.idle_frames += 1;
            if self.idle_frames >= IDLE_FLUSH_FRAMES && !self.flushed {
                self.pipeline.flush_isdn(&mut out);
                self.flushed = true;
            }
        } else {
            self.stats.h261_bits_from_isdn += video.len() as u64;
            self.idle_frames = 0;
            self.flushed = false;
            self.pipeline.isdn_to_ip(video, &mut out);
        }
        self.stats.rtp_packets_out += out.len() as u64;
        out
    }

    /// The Vision stopped sending video: push out what is held.
    pub fn isdn_video_stopped(&mut self) -> Vec<VideoPacket> {
        let mut out = Vec::new();
        if !self.flushed {
            self.pipeline.flush_isdn(&mut out);
            self.flushed = true;
        }
        self.stats.rtp_packets_out += out.len() as u64;
        out
    }

    /// One RTP video packet from the IP side. Returns true when the queue
    /// overflowed and was dropped, so a fast update should be requested.
    pub fn ip_rx(&mut self, pkt: &RtpPacket) -> bool {
        self.stats.rtp_packets_in += 1;
        let mut bits = BitBuf::new();
        let boundary = self.pipeline.ip_to_isdn(pkt, &mut bits);
        self.queue_for_isdn(&mut bits, boundary)
    }

    /// Fetches what the pipeline made in the background. Call it every
    /// frame time. Returns packets for the IP side, and whether to ask
    /// there for a full picture.
    pub fn poll(&mut self) -> (Vec<VideoPacket>, bool) {
        let (mut to_ip, mut bits) = (Vec::new(), BitBuf::new());
        let p = self.pipeline.poll(&mut to_ip, &mut bits);
        self.stats.rtp_packets_out += to_ip.len() as u64;
        let mut keyframe = p.keyframe_from_ip;
        if !bits.is_empty() && self.queue_for_isdn(&mut bits, p.boundary) {
            keyframe |= self.pipeline.isdn_wants_keyframe();
        }
        (to_ip, keyframe)
    }

    /// Queues H.261 for the line. Returns true if the queue overflowed.
    fn queue_for_isdn(&mut self, bits: &mut BitBuf, boundary: bool) -> bool {
        self.stats.h261_bits_to_isdn += bits.len() as u64;
        self.fec_tx.push_data(bits);
        if boundary {
            // Push the picture out now only if that is cheap: about one
            // frame's worth of stuffing, which happens for roughly one
            // picture in eleven. Otherwise its last frame waits for the
            // next picture. (A tenth of the channel per picture still
            // overflowed the 64K video channel on hardware.)
            self.fec_tx.pad_with_stuffing_up_to(h261::fec::DATA_BITS);
        }
        if self.fec_tx.pending() > self.max_pending {
            self.stats.overflows += 1;
            tracing::warn!(
                "video for the ISDN side is {} bits behind; dropping it \
                 ({} RTP packets, {} H.261 bits in; {} BCH frames out, {} with video)",
                self.fec_tx.pending(),
                self.stats.rtp_packets_in,
                self.stats.h261_bits_to_isdn,
                self.stats.fec_frames_to_isdn,
                self.stats.fec_video_frames_to_isdn,
            );
            self.fec_tx.discard_pending();
            return true;
        }
        false
    }

    /// Sets how much IP video may queue for the ISDN side, from the video
    /// rate: one second's worth.
    pub fn set_isdn_video_rate(&mut self, bits_per_second: usize) {
        self.max_pending = bits_per_second.max(32_000);
        self.pipeline.isdn_video_rate(bits_per_second);
    }

    /// Line bits for the multiplexer: BCH frames of queued video, or fill.
    /// Take as many as the current mode carries.
    pub fn line_bits(&mut self) -> impl Iterator<Item = bool> + '_ {
        std::iter::from_fn(move || {
            if self.line.is_empty() {
                self.stats.fec_frames_to_isdn += 1;
                if self.fec_tx.pending() >= h261::fec::DATA_BITS {
                    self.stats.fec_video_frames_to_isdn += 1;
                }
                let mut f = self.fec_tx.next_frame();
                self.line.append(&mut f);
            }
            self.line.pop_bit()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny H.261-shaped stream: PSC, TR, PTYPE, then GOBs of filler
    /// that never holds 15 zeros in a row.
    fn picture(tr: u8, gob_bits: usize) -> BitBuf {
        let mut s = BitBuf::new();
        s.push_bits(0x0001, 16);
        s.push_bits(0, 4);
        s.push_bits(u32::from(tr), 5);
        s.push_bits(0b000100, 6);
        s.push_bit(false);
        for gn in [1u32, 3, 5] {
            s.push_bits(0x0001, 16);
            s.push_bits(gn, 4);
            s.push_bits(0b10101, 5);
            s.push_bit(false);
            for i in 0..gob_bits {
                s.push_bit(!(i * 7 + tr as usize).is_multiple_of(3));
            }
        }
        s
    }

    #[test]
    fn ip_to_isdn_to_ip_round_trip() {
        // Pictures go IP -> bridge A's line -> bridge B -> IP.
        let mut a = VideoBridge::new(Box::new(H261Passthrough::new()));
        let mut b = VideoBridge::new(Box::new(H261Passthrough::new()));
        let mut src = H261Passthrough::new();
        let mut sent = BitBuf::new();
        let mut seq = 0u16;
        let mut got = Vec::new();
        for frame in 0..400 {
            if frame % 10 == 0 && frame < 300 {
                let tr = ((frame / 10) * 3 % 32) as u8;
                let mut p = picture(tr, 1500);
                sent.append(&mut p.clone());
                let mut pkts = Vec::new();
                src.isdn_to_ip(&mut p, &mut pkts);
                src.flush_isdn(&mut pkts);
                for vp in pkts {
                    let rtp = RtpPacket {
                        marker: vp.marker,
                        payload_type: 31,
                        sequence: seq,
                        timestamp: vp.timestamp,
                        ssrc: 1,
                        csrc: vec![],
                        extension: None,
                        payload: vp.payload,
                    };
                    seq += 1;
                    assert!(!a.ip_rx(&rtp));
                }
            }
            // 2B, G.728: 1088 video bits per frame time.
            let line: Vec<bool> = a.line_bits().take(1088).collect();
            got.extend(b.isdn_rx(&line));
        }
        assert!(b.stats.fec_locks == 1 && b.stats.fec_lock_losses == 0);
        // Reassemble what came out and compare with what went in,
        // ignoring the MBA stuffing the bridge added after each picture.
        let mut d = Depacketizer::new();
        for (i, p) in got.iter().enumerate() {
            d.push(i as u16, &p.payload);
        }
        let out: Vec<bool> = d.output().iter().collect();
        let sent: Vec<bool> = sent.iter().collect();
        // The first picture may be partly lost while the decoder locks.
        let start = out
            .windows(20)
            .position(|w| w.iter().take(15).all(|b| !b) && w[15] && w[16..].iter().all(|b| !b))
            .unwrap();
        let out = &out[start..];
        let mut stripped = Vec::new();
        let mut i = 0;
        let stuffing: Vec<bool> = (0..11)
            .map(|k| (0b000_0000_1111u32 >> (10 - k)) & 1 == 1)
            .collect();
        while i < out.len() {
            if out[i..].starts_with(&stuffing) {
                i += 11;
            } else {
                stripped.push(out[i]);
                i += 1;
            }
        }
        let pos = sent
            .windows(64)
            .position(|w| w == &stripped[..64])
            .expect("output found in input");
        assert!(stripped.len() > 20_000);
        assert_eq!(&stripped[..], &sent[pos..pos + stripped.len()]);
        // Markers on picture ends, timestamps stepping by 3 TR.
        // Bridge A pads a picture out only when that is cheap; otherwise
        // its last frame waits for the next picture, bridge B flushes the
        // rest when fill arrives and sends the tail later under the same
        // timestamp. Count each picture once.
        let mut markers: Vec<_> = got
            .iter()
            .filter(|p| p.marker)
            .map(|p| p.timestamp)
            .collect();
        markers.dedup();
        assert!(markers.len() >= 25);
        for w in markers.windows(2) {
            assert_eq!(w[1].wrapping_sub(w[0]), 3 * TICKS_PER_TR);
        }
    }
}
