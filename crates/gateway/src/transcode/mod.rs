//! A video transcoder between the Vision's H.261 and H.264 or VP8 on the
//! SIP side, using libav in the gateway's own process (the `av` crate).
//!
//! Each direction has a thread that decodes and encodes, so that a big
//! picture never holds up the task that clocks the ISDN line:
//!
//! - IP to ISDN: RTP packets in, H.261 pictures out. The encoder runs at a
//!   fixed picture rate on whatever was decoded last. Its bitrate follows
//!   the H.221 video rate of the current mode
//!   ([`VideoPipeline::isdn_video_rate`]).
//! - ISDN to IP: H.261 pictures in, RTP payloads out.
//!
//! Fast update requests go straight to the encoder concerned, which makes
//! its next picture an intra picture. When packets from the IP side are
//! lost, the pipeline asks for a keyframe there itself.

pub mod payload;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use av::{Codec, Decoder, Encoder, EncoderConfig};
use h261::BitBuf;
use sip::rtp::RtpPacket;

use crate::video::{Poll, VideoPacket, VideoPipeline, MAX_RTP_PAYLOAD};
use payload::{pack, parameter_sets, Unpacker};

/// Picture rate towards the Vision for QCIF.
pub const TO_ISDN_FPS: u32 = 15;

/// Picture rate for CIF: libav's H.261 rate control cannot hold 15 CIF
/// pictures a second of busy video inside ~100 kbit/s.
const CIF_FPS: u32 = 10;

const CIF: (u32, u32) = (352, 288);
const QCIF: (u32, u32) = (176, 144);

/// Below this video rate the Vision gets QCIF, which looks better than
/// starved CIF.
const CIF_MIN_RATE: usize = 64_000;

/// Share of the H.221 video rate the H.261 encoder aims at. Its rate
/// control overshoots on intra pictures; the bridge drops video more than
/// a second behind.
const RATE_SHARE: f64 = 0.75;

/// Intra pictures towards the Vision on request are at least this far
/// apart: each takes a good part of a second to send.
const MIN_INTRA_GAP: Duration = Duration::from_secs(1);

/// The same towards the IP side, where they are cheap.
const MIN_KEYFRAME_GAP: Duration = Duration::from_millis(250);

/// Keyframe requests of our own to the IP side are at least this far apart.
const MIN_REQUEST_GAP: Duration = Duration::from_secs(1);

/// Bitrate towards the IP side, and pictures between keyframes.
const TO_IP_BITRATE: u32 = 384_000;
const TO_IP_GOP: u32 = 30;

/// Work queued for a thread that has fallen behind. Beyond this it is lost.
const QUEUE: usize = 1024;

/// Bits without a picture start code before they are given up.
const MAX_PICTURE_BITS: usize = 1 << 20;

/// Which video codec faces the SIP side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpVideo {
    H264,
    Vp8,
}

impl IpVideo {
    fn codec(self) -> sip::Codec {
        match self {
            IpVideo::H264 => sip::Codec::H264,
            IpVideo::Vp8 => sip::Codec::Vp8,
        }
    }

    fn from_codec(c: sip::Codec) -> Option<Self> {
        match c {
            sip::Codec::H264 => Some(IpVideo::H264),
            sip::Codec::Vp8 => Some(IpVideo::Vp8),
            _ => None,
        }
    }

    fn av(self) -> Codec {
        match self {
            IpVideo::H264 => Codec::H264,
            IpVideo::Vp8 => Codec::Vp8,
        }
    }
}

/// Counters since the last log line.
#[derive(Default)]
struct Counters {
    rtp_in: AtomicU64,
    h261_out: AtomicU64,
    h261_bits_out: AtomicU64,
    h261_in: AtomicU64,
    h261_damaged: AtomicU64,
    rtp_out: AtomicU64,
}

impl Counters {
    fn add(c: &AtomicU64, n: usize) {
        c.fetch_add(n as u64, Relaxed);
    }
}

/// Input for the IP-to-ISDN thread.
enum ToIsdnIn {
    Rtp(RtpPacket),
    /// H.221 video rate in bit/s. 0 stops the encoder.
    Rate(usize),
    /// The Vision wants an intra picture.
    Intra,
}

/// The IP-to-ISDN thread. It ends when the pipeline drops its queue.
struct ToIsdn {
    unpacker: Unpacker,
    decoder: Decoder,
    encoder: Option<Encoder>,
    rate: usize,
    pts: i64,
    next_picture: Instant,
    want_intra: bool,
    last_intra: Option<Instant>,
    out: mpsc::Sender<Vec<u8>>,
    want_keyframe: Arc<AtomicBool>,
    counters: Arc<Counters>,
}

impl ToIsdn {
    fn run(mut self, input: Receiver<ToIsdnIn>) {
        loop {
            let encoding = self.rate > 0 && self.decoder.size().is_some();
            let msg = if encoding {
                let wait = self.next_picture.saturating_duration_since(Instant::now());
                input.recv_timeout(wait)
            } else {
                input.recv().map_err(|_| RecvTimeoutError::Disconnected)
            };
            match msg {
                Ok(ToIsdnIn::Rtp(p)) => self.rtp(&p),
                Ok(ToIsdnIn::Rate(r)) => {
                    if r != self.rate {
                        self.rate = r;
                        self.encoder = None;
                    }
                }
                Ok(ToIsdnIn::Intra) => self.want_intra = true,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            // Checked after every message, so that a full queue does not
            // hold the encoder up.
            if self.rate > 0
                && self.decoder.size().is_some()
                && Instant::now() >= self.next_picture
                && !self.encode()
            {
                return;
            }
        }
    }

    fn rtp(&mut self, p: &RtpPacket) {
        let u = self.unpacker.push(p);
        let mut trouble = u.lost;
        for picture in u.pictures {
            match self.decoder.decode(&picture) {
                Ok(d) => trouble |= d.damaged,
                Err(e) => {
                    tracing::debug!("video transcoder: picture from IP: {e}");
                    trouble = true;
                }
            }
        }
        if trouble {
            self.want_keyframe.store(true, Relaxed);
        }
    }

    fn size_and_fps(&self) -> ((u32, u32), u32) {
        if self.rate >= CIF_MIN_RATE {
            (CIF, CIF_FPS)
        } else {
            (QCIF, TO_ISDN_FPS)
        }
    }

    /// Encodes the last decoded picture. Returns false if that cannot work.
    fn encode(&mut self) -> bool {
        let ((w, h), fps) = self.size_and_fps();
        let now = Instant::now();
        // Keep the pace, but do not catch up after a pause.
        let period = Duration::from_secs(1) / fps;
        self.next_picture += period;
        if self.next_picture < now {
            self.next_picture = now + period;
        }
        if self.encoder.is_none() {
            let bitrate = ((self.rate as f64 * RATE_SHARE) as u32).max(8_000);
            match Encoder::new(EncoderConfig {
                codec: Codec::H261,
                width: w,
                height: h,
                fps,
                bitrate,
                // Every 10 s, besides those for fast updates.
                gop: fps * 10,
                max_nal: 0,
            }) {
                Ok(e) => self.encoder = Some(e),
                Err(e) => {
                    tracing::error!("video transcoder: no H.261 encoder: {e}");
                    return false;
                }
            }
            self.pts = 0;
            tracing::info!(
                "video transcoder: H.261 {w}x{h} {fps} fps at {bitrate} bit/s for {} bit/s of H.221 video",
                self.rate
            );
        }
        let intra = self.want_intra && self.last_intra.is_none_or(|t| now - t >= MIN_INTRA_GAP);
        let encoder = self.encoder.as_mut().expect("made above");
        let coded = self
            .decoder
            .picture(w, h)
            .and_then(|p| encoder.encode(&p, self.pts, intra));
        self.pts += 1;
        match coded {
            Ok(coded) => {
                for c in coded {
                    if c.intra {
                        self.want_intra = false;
                        self.last_intra = Some(now);
                    }
                    Counters::add(&self.counters.h261_out, 1);
                    Counters::add(&self.counters.h261_bits_out, c.data.len() * 8);
                    if self.out.send(c.data).is_err() {
                        return false;
                    }
                }
            }
            Err(e) => tracing::warn!("video transcoder: H.261 encoder: {e}"),
        }
        true
    }
}

/// Input for the ISDN-to-IP thread.
enum ToIpIn {
    /// One H.261 picture, starting with its start code.
    Picture(Vec<u8>),
    /// The IP side wants a keyframe.
    Keyframe,
}

/// The ISDN-to-IP thread. It ends when the pipeline drops its queue.
struct ToIp {
    ip: IpVideo,
    /// Longest H.264 NAL unit the far end takes (0: any, in fragments).
    max_nal: u32,
    decoder: Decoder,
    encoder: Option<Encoder>,
    want_keyframe: bool,
    last_keyframe: Option<Instant>,
    epoch: Instant,
    last_pts: i64,
    out: mpsc::Sender<VideoPacket>,
    counters: Arc<Counters>,
}

impl ToIp {
    fn run(mut self, input: Receiver<ToIpIn>) {
        while let Ok(msg) = input.recv() {
            let picture = match msg {
                ToIpIn::Picture(p) => p,
                ToIpIn::Keyframe => {
                    self.want_keyframe = true;
                    continue;
                }
            };
            Counters::add(&self.counters.h261_in, 1);
            match self.decoder.decode(&picture) {
                Ok(d) => {
                    if d.damaged {
                        Counters::add(&self.counters.h261_damaged, 1);
                    }
                    if d.pictures > 0 && !self.encode() {
                        return;
                    }
                }
                Err(e) => {
                    Counters::add(&self.counters.h261_damaged, 1);
                    tracing::debug!("video transcoder: H.261 picture: {e}");
                }
            }
        }
    }

    /// Encodes the picture just decoded. Returns false if that cannot work.
    fn encode(&mut self) -> bool {
        let Some((w, h)) = self.decoder.size() else {
            return true;
        };
        let size = self.encoder.as_ref().map(|e| e.config());
        if size.map(|c| (c.width, c.height)) != Some((w, h)) {
            match Encoder::new(EncoderConfig {
                codec: self.ip.av(),
                width: w,
                height: h,
                fps: TO_ISDN_FPS,
                bitrate: TO_IP_BITRATE,
                gop: TO_IP_GOP,
                max_nal: self.max_nal,
            }) {
                Ok(e) => self.encoder = Some(e),
                Err(e) => {
                    tracing::error!(
                        "video transcoder: no {} encoder (libav needs libx264 or libvpx): {e}",
                        self.ip.codec().encoding()
                    );
                    return false;
                }
            }
            tracing::info!("video transcoder: {:?} {w}x{h} towards IP", self.ip);
        }
        // The RTP clock: when the picture was complete.
        let now = Instant::now();
        let pts = (now - self.epoch).as_micros() as i64 * 9 / 100;
        let pts = pts.max(self.last_pts + 1);
        self.last_pts = pts;
        let intra = self.want_keyframe
            && self
                .last_keyframe
                .is_none_or(|t| now - t >= MIN_KEYFRAME_GAP);
        let encoder = self.encoder.as_mut().expect("made above");
        let coded = self
            .decoder
            .picture(w, h)
            .and_then(|p| encoder.encode(&p, pts, intra));
        match coded {
            Ok(coded) => {
                for c in coded {
                    if c.intra {
                        self.want_keyframe = false;
                        self.last_keyframe = Some(now);
                    }
                    let payloads = pack(self.ip, &c.data, MAX_RTP_PAYLOAD);
                    let n = payloads.len();
                    Counters::add(&self.counters.rtp_out, n);
                    for (i, payload) in payloads.into_iter().enumerate() {
                        let p = VideoPacket {
                            timestamp: pts as u32,
                            marker: i + 1 == n,
                            payload,
                        };
                        if self.out.send(p).is_err() {
                            return false;
                        }
                    }
                }
            }
            Err(e) => tracing::warn!("video transcoder: {:?} encoder: {e}", self.ip),
        }
        true
    }
}

/// Cuts the Vision's H.261 bitstream into pictures.
#[derive(Default)]
struct PictureSplitter {
    bits: BitBuf,
    /// Bits already searched for a start code.
    searched: usize,
    zeros: usize,
}

impl PictureSplitter {
    /// Picture start code: 15 or more zeros, a one, and GOB number 0.
    fn push(&mut self, bits: &mut BitBuf) -> Vec<Vec<u8>> {
        self.bits.append(bits);
        let mut out = Vec::new();
        while self.searched + 5 <= self.bits.len() {
            let one = self.bits.get(self.searched) == Some(true);
            if one && self.zeros >= 15 && self.bits.peek_bits(self.searched + 1, 4) == Some(0) {
                // Cut 15 zeros before the one.
                let start = self.searched - 15;
                if start > 0 {
                    let picture = self.bits.take(start);
                    // Whatever came before the first start code is no use.
                    if is_picture(&picture) {
                        out.push(picture.to_bytes().0);
                    }
                    self.searched = 15;
                }
            }
            self.zeros = if one { 0 } else { self.zeros + 1 };
            self.searched += 1;
        }
        if self.bits.len() > MAX_PICTURE_BITS {
            *self = PictureSplitter::default();
        }
        out
    }
}

fn is_picture(bits: &BitBuf) -> bool {
    bits.peek_bits(0, 20) == Some(0x10)
}

/// Both directions for one far end.
struct Running {
    to_isdn: SyncSender<ToIsdnIn>,
    from_ip: Receiver<Vec<u8>>,
    want_keyframe: Arc<AtomicBool>,
    to_ip: SyncSender<ToIpIn>,
    from_isdn: Receiver<VideoPacket>,
    counters: Arc<Counters>,
}

impl Running {
    fn start(ip: IpVideo, fmtp: Option<&str>) -> Result<Self, Box<dyn std::error::Error>> {
        let counters = Arc::new(Counters::default());
        let want_keyframe = Arc::new(AtomicBool::new(false));
        let extra = match ip {
            IpVideo::H264 => parameter_sets(fmtp),
            IpVideo::Vp8 => Vec::new(),
        };
        // RFC 6184: without packetization-mode=1 the far end takes no
        // fragments, so each slice must fit a packet.
        let fragments = fmtp.is_some_and(|f| f.replace(' ', "").contains("packetization-mode=1"));
        let now = Instant::now();

        let (to_isdn, isdn_in) = mpsc::sync_channel(QUEUE);
        let (out, from_ip) = mpsc::channel();
        let worker = ToIsdn {
            unpacker: Unpacker::new(ip),
            decoder: Decoder::new(ip.av(), &extra)?,
            encoder: None,
            rate: 0,
            pts: 0,
            next_picture: now,
            want_intra: false,
            last_intra: None,
            out,
            want_keyframe: want_keyframe.clone(),
            counters: counters.clone(),
        };
        std::thread::Builder::new()
            .name("video-to-isdn".into())
            .spawn(move || worker.run(isdn_in))?;

        let (to_ip, ip_in) = mpsc::sync_channel(QUEUE);
        let (out, from_isdn) = mpsc::channel();
        let worker = ToIp {
            ip,
            max_nal: if fragments { 0 } else { MAX_RTP_PAYLOAD as u32 },
            decoder: Decoder::new(Codec::H261, &[])?,
            encoder: None,
            want_keyframe: false,
            last_keyframe: None,
            epoch: now,
            last_pts: -1,
            out,
            counters: counters.clone(),
        };
        std::thread::Builder::new()
            .name("video-to-ip".into())
            .spawn(move || worker.run(ip_in))?;
        Ok(Running {
            to_isdn,
            from_ip,
            want_keyframe,
            to_ip,
            from_isdn,
            counters,
        })
    }
}

/// H.264 or VP8 towards SIP, H.261 towards the Vision.
pub struct Transcoder {
    offer: Vec<IpVideo>,
    running: Option<Running>,
    splitter: PictureSplitter,
    /// H.221 video rate in bit/s.
    rate: usize,
    last_request: Option<Instant>,
    stats_since: Instant,
}

const STATS_EVERY: Duration = Duration::from_secs(5);

impl Transcoder {
    /// Offers `offer` in SDP, best first.
    pub fn new(offer: Vec<IpVideo>) -> Self {
        Transcoder {
            offer,
            running: None,
            splitter: PictureSplitter::default(),
            rate: 0,
            last_request: None,
            stats_since: Instant::now(),
        }
    }

    fn log_stats(&mut self) {
        let t = self.stats_since.elapsed();
        let Some(r) = self.running.as_ref().filter(|_| t >= STATS_EVERY) else {
            return;
        };
        self.stats_since = Instant::now();
        let take = |c: &AtomicU64| c.swap(0, Relaxed);
        let c = &r.counters;
        tracing::info!(
            "video transcoder, last {:.0} s: {} RTP from IP -> {} pictures ({:.0} bit/s) to the \
             Vision; {} pictures ({} damaged) from the Vision -> {} RTP to IP",
            t.as_secs_f64(),
            take(&c.rtp_in),
            take(&c.h261_out),
            take(&c.h261_bits_out) as f64 / t.as_secs_f64(),
            take(&c.h261_in),
            take(&c.h261_damaged),
            take(&c.rtp_out),
        );
    }
}

impl VideoPipeline for Transcoder {
    fn ip_codecs(&self) -> Vec<sip::Codec> {
        self.offer.iter().map(|v| v.codec()).collect()
    }

    fn negotiated(&mut self, codec: sip::Codec, fmtp: Option<&str>) {
        self.running = None;
        let Some(ip) = IpVideo::from_codec(codec) else {
            tracing::warn!("video transcoder: {codec:?} is not transcoded");
            return;
        };
        match Running::start(ip, fmtp) {
            Ok(r) => {
                let _ = r.to_isdn.try_send(ToIsdnIn::Rate(self.rate));
                self.running = Some(r);
            }
            Err(e) => tracing::error!("video transcoder: cannot start: {e}"),
        }
    }

    fn isdn_video_rate(&mut self, bits_per_second: usize) {
        self.rate = bits_per_second;
        if let Some(r) = &self.running {
            let _ = r.to_isdn.try_send(ToIsdnIn::Rate(bits_per_second));
        }
    }

    fn isdn_to_ip(&mut self, bits: &mut BitBuf, _out: &mut Vec<VideoPacket>) {
        let pictures = self.splitter.push(bits);
        if let Some(r) = &self.running {
            for p in pictures {
                let _ = r.to_ip.try_send(ToIpIn::Picture(p));
            }
        }
    }

    /// The last picture waits for the start of the next: a pause may as
    /// well fall inside a picture.
    fn flush_isdn(&mut self, _out: &mut Vec<VideoPacket>) {}

    fn ip_to_isdn(&mut self, pkt: &RtpPacket, _out: &mut BitBuf) -> bool {
        if let Some(r) = &self.running {
            Counters::add(&r.counters.rtp_in, 1);
            // If the thread is this far behind, the gap in the numbers
            // tells it.
            let _ = r.to_isdn.try_send(ToIsdnIn::Rtp(pkt.clone()));
        }
        false
    }

    fn poll(&mut self, to_ip: &mut Vec<VideoPacket>, to_isdn: &mut BitBuf) -> Poll {
        let mut poll = Poll::default();
        self.log_stats();
        let Some(r) = &self.running else {
            return poll;
        };
        to_ip.extend(r.from_isdn.try_iter());
        for picture in r.from_ip.try_iter() {
            to_isdn.push_bytes(&picture);
            poll.boundary = true;
        }
        if self
            .last_request
            .is_none_or(|t| t.elapsed() >= MIN_REQUEST_GAP)
            && r.want_keyframe.swap(false, Relaxed)
        {
            self.last_request = Some(Instant::now());
            poll.keyframe_from_ip = true;
        }
        poll
    }

    fn ip_wants_keyframe(&mut self) -> bool {
        if let Some(r) = &self.running {
            let _ = r.to_ip.try_send(ToIpIn::Keyframe);
        }
        false
    }

    fn isdn_wants_keyframe(&mut self) -> bool {
        if let Some(r) = &self.running {
            let _ = r.to_isdn.try_send(ToIsdnIn::Intra);
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A camera: a block moving over a gradient, encoded as `ip`.
    struct Camera {
        ip: IpVideo,
        encoder: Encoder,
        n: i64,
        seq: u16,
    }

    impl Camera {
        fn new(ip: IpVideo) -> Self {
            let encoder = Encoder::new(EncoderConfig {
                codec: ip.av(),
                width: 640,
                height: 480,
                fps: 30,
                bitrate: 1_000_000,
                gop: 1000,
                max_nal: 0,
            })
            .unwrap();
            Camera {
                ip,
                encoder,
                n: 0,
                seq: 65500,
            }
        }

        fn picture(&mut self, keyframe: bool) -> Vec<RtpPacket> {
            let (w, h) = (640usize, 480usize);
            let mut p = vec![128u8; w * h * 3 / 2];
            for y in 0..h {
                for x in 0..w {
                    let at = (self.n as usize * 6) % w;
                    let block = x.abs_diff(at) < 50 && y.abs_diff(h / 2) < 50;
                    p[y * w + x] = if block {
                        220
                    } else {
                        (40 + x / 8 + y / 8) as u8
                    };
                }
            }
            let coded = self.encoder.encode(&p, self.n * 3000, keyframe).unwrap();
            let mut out = Vec::new();
            for c in coded {
                let parts = pack(self.ip, &c.data, 1200);
                let last = parts.len() - 1;
                for (i, payload) in parts.into_iter().enumerate() {
                    out.push(RtpPacket {
                        marker: i == last,
                        payload_type: 96,
                        sequence: self.seq,
                        timestamp: (self.n * 3000) as u32,
                        ssrc: 7,
                        csrc: vec![],
                        extension: None,
                        payload,
                    });
                    self.seq = self.seq.wrapping_add(1);
                }
            }
            self.n += 1;
            out
        }
    }

    /// 640x480 video into one transcoder, its H.261 into a second, and
    /// that one's output decoded again, in real time.
    fn through_two(ip: IpVideo) {
        let mut camera = Camera::new(ip);
        let mut a = Transcoder::new(vec![ip]);
        a.negotiated(ip.codec(), Some("packetization-mode=1"));
        a.isdn_video_rate(108_800);
        let mut b = Transcoder::new(vec![ip]);
        b.negotiated(ip.codec(), None);
        let mut unpacker = Unpacker::new(ip);
        let mut viewer = Decoder::new(ip.av(), &[]).unwrap();
        let mut sizes = Vec::new();
        let (mut bits_2b, mut bits_1b) = (0, 0);
        let mut biggest_after_vcu = 0;
        let mut requests = 0;
        let mut keyframe = false;
        let mut seq = 0;
        let start = Instant::now();
        let mut vcu = false;
        for step in 0..180u64 {
            // 30 pictures a second for 6 s.
            let due = Duration::from_millis(step * 1000 / 30);
            std::thread::sleep(due.saturating_sub(start.elapsed()));
            if step == 90 {
                // The call falls back to one B-channel.
                a.isdn_video_rate(46_400);
            }
            if step == 60 {
                a.isdn_wants_keyframe();
                vcu = true;
            }
            for (i, p) in camera.picture(keyframe).iter().enumerate() {
                // Lose one packet.
                if (step, i) != (30, 0) {
                    a.ip_to_isdn(p, &mut BitBuf::new());
                }
            }
            keyframe = false;
            let mut h261 = BitBuf::new();
            let poll = a.poll(&mut Vec::new(), &mut h261);
            if poll.keyframe_from_ip {
                requests += 1;
                keyframe = true;
            }
            if step < 90 {
                bits_2b += h261.len();
            } else {
                bits_1b += h261.len();
            }
            if vcu && step < 75 {
                biggest_after_vcu = biggest_after_vcu.max(h261.len());
            }
            let mut back = Vec::new();
            b.isdn_to_ip(&mut h261, &mut back);
            b.poll(&mut back, &mut BitBuf::new());
            for v in back {
                let r = unpacker.push(&RtpPacket {
                    marker: v.marker,
                    payload_type: 96,
                    sequence: seq,
                    timestamp: v.timestamp,
                    ssrc: 1,
                    csrc: vec![],
                    extension: None,
                    payload: v.payload,
                });
                seq += 1;
                assert!(!r.lost);
                for p in r.pictures {
                    let d = viewer.decode(&p).unwrap();
                    assert_eq!((d.pictures, d.damaged), (1, false));
                    sizes.push(viewer.size().unwrap());
                }
            }
        }
        eprintln!(
            "{ip:?}: 2B {} bit/s, 1B {} bit/s, {} pictures back, {requests} keyframe requests, \
             biggest picture after the VCU {biggest_after_vcu} bits",
            bits_2b / 3,
            bits_1b / 3,
            sizes.len()
        );
        // Inside the H.221 video channel, and most of it used.
        assert!((40_000..108_800).contains(&(bits_2b / 3)));
        assert!((15_000..46_400).contains(&(bits_1b / 3)));
        // 10 CIF pictures a second, then 15 of QCIF.
        assert!(sizes.len() > 55, "{} pictures", sizes.len());
        assert_eq!((sizes[0], *sizes.last().unwrap()), (CIF, QCIF));
        assert_eq!(requests, 1, "one packet was lost");
        assert_eq!(b.running.unwrap().counters.h261_damaged.load(Relaxed), 0);
    }

    #[test]
    fn h264_to_h261_and_back() {
        through_two(IpVideo::H264);
    }

    #[test]
    fn vp8_to_h261_and_back() {
        through_two(IpVideo::Vp8);
    }

    #[test]
    fn splits_pictures_at_any_bit() {
        let mut enc = Encoder::new(EncoderConfig {
            codec: Codec::H261,
            width: 176,
            height: 144,
            fps: 15,
            bitrate: 64_000,
            gop: 10,
            max_nal: 0,
        })
        .unwrap();
        let mut sent = Vec::new();
        let mut line = BitBuf::new();
        // Junk first, then pictures not aligned to octets.
        line.push_bits(0b101, 3);
        for n in 0..5 {
            let p = vec![60 + n * 20; 176 * 144 * 3 / 2];
            let c = enc.encode(&p, i64::from(n), false).unwrap().remove(0);
            line.push_bytes(&c.data);
            line.push_bits(0, 1 + u32::from(n)); // zero stuffing
            sent.push(c.data);
        }
        let mut s = PictureSplitter::default();
        let mut got = Vec::new();
        while !line.is_empty() {
            let n = line.len().min(333);
            got.extend(s.push(&mut line.take(n)));
        }
        // The last one waits for the next start code.
        assert_eq!(got.len(), 4);
        for (g, s) in got.iter().zip(&sent) {
            assert!(g.starts_with(s), "picture changed");
            assert!(g[s.len()..].iter().all(|&b| b == 0));
        }
    }
}
