//! A video transcoder between the Vision's H.261 and H.264 or VP8 on the
//! SIP side, using ffmpeg subprocesses.
//!
//! Three processes per call, wired through loopback UDP and pipes:
//!
//! - IP to ISDN, decoder: RTP H.264/VP8 in (described by an SDP file),
//!   raw CIF 4:2:0 frames at [`TO_ISDN_FPS`] out on stdout.
//! - IP to ISDN, encoder: those frames in on stdin, RTP H.261 out. Its
//!   bitrate follows the H.221 video rate of the current mode
//!   ([`VideoPipeline::isdn_video_rate`]), so it is restarted when the mode
//!   changes, and also to answer the Vision's fast update request: a fresh
//!   encoder starts with an intra picture. The decoder keeps running, so
//!   no keyframe is needed from the IP side for either.
//! - ISDN to IP: RTP H.261 in, RTP H.264/VP8 out.
//!
//! The H.261 RTP on the ISDN side goes through [`H261Passthrough`], which
//! already moves RFC 4587 packets to and from the H.221 video channel.
//!
//! This is the first, simplest transcoder: in-process libav would avoid the
//! loopback hops and let a fast update request reach the encoders directly.

use std::io::{Read, Write};
use std::net::UdpSocket;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use h261::BitBuf;
use sip::rtp::RtpPacket;

use crate::video::{H261Passthrough, VideoPacket, VideoPipeline, MAX_RTP_PAYLOAD};

/// Picture rate towards the Vision. Its decoder takes CIF at MPI 2 (one
/// picture every 2/29.97 s), so 15 is the most it can show.
pub const TO_ISDN_FPS: u32 = 15;

/// Size of the frames between the IP-to-ISDN decoder and encoder.
const CIF: (u32, u32) = (352, 288);
const FRAME_BYTES: usize = (CIF.0 * CIF.1 * 3 / 2) as usize;

/// Below this video rate the Vision gets QCIF, which looks better than
/// starved CIF.
const CIF_MIN_RATE: usize = 64_000;

/// Share of the H.221 video rate the H.261 encoder aims at. ffmpeg's rate
/// control overshoots on intra pictures; the bridge drops video more than
/// a second behind.
const RATE_SHARE: f64 = 0.75;

/// Picture rate of the H.261 encoder for CIF: ffmpeg's H.261 rate control
/// cannot hold 15 CIF pictures a second of busy video inside ~100 kbit/s.
const CIF_FPS: u32 = 10;

/// A restart for a fast update request waits this long after the last.
const MIN_RESTART_GAP: Duration = Duration::from_millis(1000);

/// Bitrate towards the IP side.
const TO_IP_BITRATE: &str = "384k";

/// Payload type the IP side's packets are renumbered to for ffmpeg.
const IP_PT: u8 = 96;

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

    fn rtpmap(self) -> &'static str {
        match self {
            IpVideo::H264 => "H264/90000",
            IpVideo::Vp8 => "VP8/90000",
        }
    }

    fn encoder_args(self) -> Vec<String> {
        let a: &[&str] = match self {
            IpVideo::H264 => &[
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-profile:v",
                "baseline",
                "-x264-params",
                "repeat-headers=1",
                "-g",
                "30",
            ],
            IpVideo::Vp8 => &[
                "-c:v",
                "libvpx",
                "-deadline",
                "realtime",
                "-cpu-used",
                "8",
                "-error-resilient",
                "1",
                "-lag-in-frames",
                "0",
                "-auto-alt-ref",
                "0",
                "-g",
                "30",
            ],
        };
        let mut v: Vec<String> = a.iter().map(|s| s.to_string()).collect();
        v.extend(
            [
                "-b:v",
                TO_IP_BITRATE,
                "-maxrate",
                TO_IP_BITRATE,
                "-bufsize",
                TO_IP_BITRATE,
            ]
            .map(String::from),
        );
        v
    }
}

/// The common start of every ffmpeg command line.
fn ffmpeg() -> Command {
    let mut c = Command::new("ffmpeg");
    c.args(["-hide_banner", "-loglevel", "warning", "-nostdin"]);
    c.stdout(Stdio::null());
    c
}

/// Input options for RTP described by an SDP file, with as little
/// buffering as ffmpeg allows.
fn sdp_input(c: &mut Command, sdp: &PathBuf) {
    c.args([
        "-protocol_whitelist",
        "file,udp,rtp",
        "-fflags",
        "nobuffer+discardcorrupt",
        "-flags",
        "low_delay",
        "-reorder_queue_size",
        "0",
        "-probesize",
        "100000",
        "-analyzeduration",
        "500000",
        "-i",
    ]);
    c.arg(sdp);
}

fn rtp_output(c: &mut Command, port: u16) {
    c.args(["-f", "rtp", "-pkt_size", &MAX_RTP_PAYLOAD.to_string()]);
    c.arg(format!("rtp://127.0.0.1:{port}"));
}

/// A loopback UDP port that is free together with the one above it (for
/// RTCP), for ffmpeg to listen on.
fn free_port_pair() -> std::io::Result<u16> {
    for _ in 0..50 {
        let a = UdpSocket::bind("127.0.0.1:0")?;
        let p = a.local_addr()?.port();
        if p % 2 == 0 && p < u16::MAX && UdpSocket::bind(("127.0.0.1", p + 1)).is_ok() {
            return Ok(p);
        }
    }
    Err(std::io::Error::other("no free UDP port pair"))
}

/// An SDP file telling ffmpeg what arrives on `port`.
struct SdpFile(PathBuf);

impl SdpFile {
    fn new(
        name: &str,
        port: u16,
        pt: u8,
        rtpmap: &str,
        fmtp: Option<&str>,
    ) -> std::io::Result<Self> {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("h320gw-{}-{name}-{n}.sdp", std::process::id()));
        let mut s = format!(
            "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=h320gw\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
             m=video {port} RTP/AVP {pt}\r\na=rtpmap:{pt} {rtpmap}\r\n"
        );
        if let Some(f) = fmtp {
            s.push_str(&format!("a=fmtp:{pt} {f}\r\n"));
        }
        std::fs::write(&path, s)?;
        Ok(SdpFile(path))
    }
}

impl Drop for SdpFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A child process killed when dropped.
struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Sends RTP to an ffmpeg input port, renumbering it as one stream.
struct RtpOut {
    sock: UdpSocket,
    pt: u8,
    seq: u16,
}

impl RtpOut {
    fn new(port: u16, pt: u8) -> std::io::Result<Self> {
        let sock = UdpSocket::bind("127.0.0.1:0")?;
        sock.connect(("127.0.0.1", port))?;
        Ok(RtpOut { sock, pt, seq: 0 })
    }

    fn send(&mut self, timestamp: u32, marker: bool, payload: Vec<u8>) {
        let p = RtpPacket {
            marker,
            payload_type: self.pt,
            sequence: self.seq,
            timestamp,
            ssrc: 0x4832_3631,
            csrc: vec![],
            extension: None,
            payload,
        };
        self.seq = self.seq.wrapping_add(1);
        // ffmpeg may not be listening yet; it then misses the start.
        let _ = self.sock.send(&p.to_bytes());
    }
}

/// Where an ffmpeg process sends its RTP.
struct RtpIn(UdpSocket);

impl RtpIn {
    fn new() -> std::io::Result<Self> {
        let s = UdpSocket::bind("127.0.0.1:0")?;
        s.set_nonblocking(true)?;
        Ok(RtpIn(s))
    }

    fn port(&self) -> u16 {
        self.0.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    fn drain(&self) -> Vec<RtpPacket> {
        let mut out = Vec::new();
        let mut buf = [0u8; 2048];
        while let Ok(n) = self.0.recv(&mut buf) {
            if let Some(p) = RtpPacket::parse(&buf[..n]) {
                out.push(p);
            }
        }
        out
    }
}

/// IP to ISDN: the decoder, and the encoder it feeds.
struct ToIsdn {
    _sdp: SdpFile,
    _decoder: Proc,
    input: RtpOut,
    /// The current encoder's stdin, written by the frame pump thread.
    encoder_in: Arc<Mutex<Option<ChildStdin>>>,
    encoder: Option<Proc>,
    output: RtpIn,
}

impl ToIsdn {
    fn start(ip: IpVideo, fmtp: Option<&str>) -> std::io::Result<Self> {
        let port = free_port_pair()?;
        let sdp = SdpFile::new("to-isdn", port, IP_PT, ip.rtpmap(), fmtp)?;
        let mut c = ffmpeg();
        sdp_input(&mut c, &sdp.0);
        c.args(["-an", "-vf"]);
        c.arg(format!(
            "scale={w}:{h}:force_original_aspect_ratio=decrease,\
             pad={w}:{h}:(ow-iw)/2:(oh-ih)/2",
            w = CIF.0,
            h = CIF.1
        ));
        // Every decoded frame once: an fps filter here fills gaps in the
        // IP side's timestamps with copies, and a far end whose clock
        // jumps then floods the encoder with hundreds of frames at once.
        c.args([
            "-fps_mode",
            "passthrough",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "rawvideo",
            "-",
        ]);
        c.stdout(Stdio::piped());
        let mut child = c.spawn()?;
        let mut stdout = child.stdout.take().expect("piped");
        let encoder_in: Arc<Mutex<Option<ChildStdin>>> = Arc::new(Mutex::new(None));
        let pump = encoder_in.clone();
        std::thread::spawn(move || {
            let mut frame = vec![0u8; FRAME_BYTES];
            while stdout.read_exact(&mut frame).is_ok() {
                let mut e = pump.lock().unwrap();
                if let Some(w) = e.as_mut() {
                    if w.write_all(&frame).is_err() {
                        *e = None;
                    }
                }
            }
        });
        Ok(ToIsdn {
            input: RtpOut::new(port, IP_PT)?,
            _sdp: sdp,
            _decoder: Proc(child),
            encoder_in,
            encoder: None,
            output: RtpIn::new()?,
        })
    }

    /// (Re)starts the H.261 encoder for `rate` bit/s of H.221 video.
    fn start_encoder(&mut self, rate: usize) -> std::io::Result<()> {
        *self.encoder_in.lock().unwrap() = None;
        self.encoder = None;
        // Whatever the old encoder had in flight is half a picture now.
        self.output.drain();
        let bitrate = ((rate as f64 * RATE_SHARE) as usize).max(8_000);
        let (w, h) = if rate >= CIF_MIN_RATE {
            CIF
        } else {
            (176, 144)
        };
        let mut c = ffmpeg();
        c.args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-s"]);
        c.arg(format!("{}x{}", CIF.0, CIF.1));
        // Frames are stamped as they arrive, and the output rate is
        // fixed: frames arriving faster are dropped, gaps repeat the last
        // picture (which costs a few bits in H.261).
        c.args([
            "-use_wallclock_as_timestamps",
            "1",
            "-i",
            "-",
            "-fps_mode",
            "cfr",
            "-vf",
        ]);
        let fps = if (w, h) == CIF { CIF_FPS } else { TO_ISDN_FPS };
        c.arg(format!("fps={fps},scale={w}:{h}"));
        let b = bitrate.to_string();
        c.args(["-c:v", "h261", "-b:v", &b, "-maxrate", &b, "-bufsize", &b]);
        // An intra picture every 10 s, besides those for fast updates.
        c.args(["-g", &(fps * 10).to_string(), "-strict", "experimental"]);
        rtp_output(&mut c, self.output.port());
        c.stdin(Stdio::piped());
        let mut child = c.spawn()?;
        *self.encoder_in.lock().unwrap() = child.stdin.take();
        self.encoder = Some(Proc(child));
        tracing::info!(
            "video transcoder: H.261 {w}x{h} {fps} fps at {bitrate} bit/s for {rate} bit/s of H.221 video"
        );
        Ok(())
    }
}

/// ISDN to IP: one process, fed the Vision's raw H.261 bitstream on
/// stdin. (Not RFC 4587: the packetizer cuts pictures wherever the line
/// pauses, and ffmpeg cannot decode a packet that does not start at a GOB.)
struct ToIp {
    _proc: Proc,
    input: ChildStdin,
    /// Bits not yet making up a whole byte.
    carry: BitBuf,
    output: RtpIn,
}

impl ToIp {
    fn start(ip: IpVideo) -> std::io::Result<Self> {
        let output = RtpIn::new()?;
        let mut c = ffmpeg();
        c.args([
            "-fflags",
            "nobuffer",
            "-flags",
            "low_delay",
            "-probesize",
            "4096",
            "-f",
            "h261",
            "-i",
            "-",
            "-an",
            "-pix_fmt",
            "yuv420p",
        ]);
        c.args(ip.encoder_args());
        rtp_output(&mut c, output.port());
        c.stdin(Stdio::piped());
        let mut child = c.spawn()?;
        let input = child.stdin.take().expect("piped");
        Ok(ToIp {
            _proc: Proc(child),
            input,
            carry: BitBuf::new(),
            output,
        })
    }

    fn write(&mut self, bits: &mut BitBuf) {
        self.carry.append(bits);
        let whole = self.carry.len() / 8 * 8;
        if whole == 0 {
            return;
        }
        let (bytes, _) = self.carry.take(whole).to_bytes();
        // A full pipe means ffmpeg has stalled; losing video beats
        // stalling the line.
        let _ = self.input.write_all(&bytes);
    }
}

/// H.264 or VP8 towards SIP, H.261 towards the Vision.
pub struct FfmpegTranscoder {
    offer: Vec<IpVideo>,
    ip: Option<IpVideo>,
    ip_fmtp: Option<String>,
    /// Unpacks the H.261 encoder's RTP. Replaced with each new encoder:
    /// its sequence numbers start afresh, and a depacketizer still
    /// following the old one would take them all for stale packets.
    h261_in: H261Passthrough,
    to_isdn: Option<ToIsdn>,
    to_ip: Option<ToIp>,
    /// H.221 video rate, and the rate the running encoder was made for.
    rate: usize,
    encoder_rate: usize,
    /// A fast update was asked for; restart once allowed.
    restart: bool,
    last_restart: Option<Instant>,
    failed: bool,
    /// Counts since `stats_since`, logged every [`STATS_EVERY`].
    stats: [u64; 4],
    stats_since: Instant,
}

const STATS_EVERY: Duration = Duration::from_secs(5);

impl FfmpegTranscoder {
    fn log_stats(&mut self) {
        if self.stats_since.elapsed() < STATS_EVERY {
            return;
        }
        let [ip_in, h261_pkts, h261_bits, ip_out] = self.stats;
        tracing::info!(
            "video transcoder, last {:?}: {ip_in} RTP in from IP -> {h261_pkts} H.261 packets \
             ({} bit/s) to the Vision; {ip_out} RTP out to IP",
            STATS_EVERY,
            h261_bits / STATS_EVERY.as_secs()
        );
        self.stats = [0; 4];
        self.stats_since = Instant::now();
    }

    /// Offers `offer` in SDP, best first.
    pub fn new(offer: Vec<IpVideo>) -> Self {
        FfmpegTranscoder {
            offer,
            ip: None,
            ip_fmtp: None,
            h261_in: H261Passthrough::new(),
            to_isdn: None,
            to_ip: None,
            rate: 0,
            encoder_rate: 0,
            restart: false,
            last_restart: None,
            failed: false,
            stats: [0; 4],
            stats_since: Instant::now(),
        }
    }

    fn fail(&mut self, what: &str, e: std::io::Error) {
        if !self.failed {
            tracing::error!("video transcoder: cannot start {what}: {e}");
            self.failed = true;
        }
    }

    fn ensure_to_isdn(&mut self) {
        let Some(ip) = self.ip else { return };
        if self.to_isdn.is_none() && !self.failed {
            match ToIsdn::start(ip, self.ip_fmtp.as_deref()) {
                Ok(t) => self.to_isdn = Some(t),
                Err(e) => return self.fail("the decoder", e),
            }
        }
        let Some(t) = self.to_isdn.as_mut() else {
            return;
        };
        if self.rate == 0 {
            return;
        }
        let rate_changed = self.encoder_rate != self.rate;
        let restart_ok = self
            .last_restart
            .is_none_or(|t| t.elapsed() >= MIN_RESTART_GAP);
        if t.encoder.is_none() || rate_changed || (self.restart && restart_ok) {
            self.restart = false;
            self.last_restart = Some(Instant::now());
            self.encoder_rate = self.rate;
            self.h261_in = H261Passthrough::new();
            if let Err(e) = t.start_encoder(self.rate) {
                self.fail("the H.261 encoder", e);
            }
        }
    }

    fn ensure_to_ip(&mut self) {
        let Some(ip) = self.ip else { return };
        if self.to_ip.is_none() && !self.failed {
            match ToIp::start(ip) {
                Ok(t) => self.to_ip = Some(t),
                Err(e) => self.fail("the H.261 decoder", e),
            }
        }
    }

    /// Hands the Vision's H.261 to the ISDN-to-IP process and collects
    /// what it encoded.
    fn pump_to_ip(&mut self, bits: &mut BitBuf, out: &mut Vec<VideoPacket>) {
        self.ensure_to_ip();
        let Some(t) = self.to_ip.as_mut() else { return };
        t.write(bits);
        let before = out.len();
        out.extend(t.output.drain().into_iter().map(|p| VideoPacket {
            timestamp: p.timestamp,
            marker: p.marker,
            payload: p.payload,
        }));
        self.stats[3] += (out.len() - before) as u64;
    }
}

impl VideoPipeline for FfmpegTranscoder {
    fn ip_codecs(&self) -> Vec<sip::Codec> {
        self.offer.iter().map(|v| v.codec()).collect()
    }

    fn negotiated(&mut self, codec: sip::Codec, fmtp: Option<&str>) {
        self.ip = IpVideo::from_codec(codec);
        self.ip_fmtp = fmtp.map(String::from);
        if self.ip.is_none() {
            tracing::warn!("video transcoder: {codec:?} is not transcoded");
        }
    }

    fn isdn_video_rate(&mut self, bits_per_second: usize) {
        if bits_per_second > 0 {
            self.rate = bits_per_second;
        }
    }

    fn isdn_to_ip(&mut self, bits: &mut BitBuf, out: &mut Vec<VideoPacket>) {
        self.pump_to_ip(bits, out);
    }

    fn flush_isdn(&mut self, out: &mut Vec<VideoPacket>) {
        self.pump_to_ip(&mut BitBuf::new(), out);
    }

    fn ip_to_isdn(&mut self, pkt: &RtpPacket, out: &mut BitBuf) -> bool {
        self.ensure_to_isdn();
        let Some(t) = self.to_isdn.as_mut() else {
            return false;
        };
        t.input.send(pkt.timestamp, pkt.marker, pkt.payload.clone());
        self.stats[0] += 1;
        let mut boundary = false;
        let before = out.len();
        for p in t.output.drain() {
            self.stats[1] += 1;
            boundary = self.h261_in.ip_to_isdn(&p, out);
        }
        self.stats[2] += (out.len() - before) as u64;
        self.log_stats();
        boundary
    }

    fn ip_wants_keyframe(&mut self) -> bool {
        // The H.264/VP8 encoder makes a keyframe every 30 pictures; a
        // fresh intra picture from the Vision does not make one sooner.
        false
    }

    fn isdn_wants_keyframe(&mut self) -> bool {
        self.restart = true;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs ffmpeg with libx264: `cargo test -p gateway -- --ignored`.
    #[test]
    #[ignore]
    fn h264_to_h261_and_back() {
        let src = UdpSocket::bind("127.0.0.1:0").unwrap();
        src.set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let port = src.local_addr().unwrap().port();
        let _gen = Proc(
            Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-nostdin",
                    "-re",
                    "-f",
                    "lavfi",
                ])
                .args(["-i", "testsrc=size=640x480:rate=30", "-t", "6"])
                .args(IpVideo::H264.encoder_args())
                .args(["-pix_fmt", "yuv420p", "-f", "rtp", "-pkt_size", "1200"])
                .arg(format!("rtp://127.0.0.1:{port}"))
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let mut a = FfmpegTranscoder::new(vec![IpVideo::H264]);
        a.negotiated(sip::Codec::H264, Some("packetization-mode=1"));
        a.isdn_video_rate(108_800);
        let mut b = FfmpegTranscoder::new(vec![IpVideo::H264]);
        b.negotiated(sip::Codec::H264, None);
        let mut h261 = BitBuf::new();
        let mut h261_bits = 0;
        let mut back = Vec::new();
        let start = Instant::now();
        let mut buf = [0u8; 2048];
        let mut after_restart = 0;
        let mut restarted = false;
        while start.elapsed() < Duration::from_secs(5) {
            if !restarted && start.elapsed() > Duration::from_millis(2500) {
                // A mode change: the encoder restarts with new sequence
                // numbers, and video must keep flowing.
                a.isdn_video_rate(46_400);
                restarted = true;
            }
            if let Ok(n) = src.recv(&mut buf) {
                if let Some(p) = RtpPacket::parse(&buf[..n]) {
                    a.ip_to_isdn(&p, &mut h261);
                }
            }
            h261_bits += h261.len();
            if restarted {
                after_restart += h261.len();
            }
            b.isdn_to_ip(&mut h261, &mut back);
            h261 = BitBuf::new();
        }
        let secs = start.elapsed().as_secs_f64();
        eprintln!(
            "H.261 {h261_bits} bits in {secs:.1} s; {} H.264 packets back",
            back.len()
        );
        assert!(h261_bits > 50_000, "too little H.261: {h261_bits}");
        // Within the rate, allowing for the start-up and an intra picture.
        assert!((h261_bits as f64) < 108_800.0 * secs * 1.3);
        assert!(back.len() > 10, "no H.264 came back");
        assert!(
            after_restart > 20_000,
            "video stopped after the restart: {after_restart}"
        );
    }
}
