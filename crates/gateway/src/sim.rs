//! A simulated Vision 600 on a mock ISDN line.
//!
//! [`run_vision`] plays the terminal end to end: the user side of DSS1 on
//! the D-channel, H.221 framing and H.242 control on the B-channels (the
//! same [`h242::Link`] the gateway uses), G.728/G.722/G.711 audio carrying
//! a 1 kHz tone, and an H.261-shaped video stream inside BCH framing.
//!
//! The video is not a real picture, but every GOB carries a picture serial
//! number and pseudo-random filler derived from it, so the receiver can
//! check each GOB bit for bit. Through an echo (Asterisk's 600, or
//! [`crate::echo`]) the simulated Vision receives its own stream back,
//! which catches bit order, framing and timing faults anywhere on the way.
//!
//! A picture sent after a fast update request (H.230 VCU) has the
//! "freeze picture release" bit set in PTYPE, standing in for an intra
//! picture, so the far end can see the request arrived.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use h242::sim::vision600_caps;
use h242::{
    Config as H242Config, ControlIndication, Event as H242Event, Link, Mode, Role, VideoMode,
};
use h261::{BitBuf, FecDecoder, FecEncoder};
use isdn::mock::{MockBTx, MockLine};
use isdn::port::{BChannelId, BChannelRx, BChannelTx, L2Dest};
use isdn::q931::{
    cause_value as cv, BearerCapability, CallRef, Cause, ChannelId, ChannelSelection, Hlc, Ie,
    Message, MessageType as MT, PartyNumber,
};
use tokio::sync::mpsc;

use crate::audio_bridge::{mode_rate, Transcode};

/// The terminal's data link on the mock line.
const CES: u16 = 1;

#[derive(Debug, Clone)]
pub struct SimConfig {
    /// Number to dial. `None` waits for a call from the gateway instead.
    pub dial: Option<String>,
    /// 1 for a 64K call, 2 for 128K.
    pub channels: u8,
    /// Call length, from the initial channel's CONNECT.
    pub duration: Duration,
    /// Send an H.230 fast update request (VCU) this long into the call.
    pub vcu_at: Option<Duration>,
    /// Pictures per second.
    pub fps: u32,
    /// Mark the second channel's SETUP as "subsequent channel of H.221"
    /// in the HLC. Without it the gateway pairs channels by number.
    pub hlc: bool,
    /// Switch to this audio mode this long into the call, like a user
    /// picking another audio quality in the Vision's menu.
    pub switch_audio: Option<(Duration, h242::AudioMode)>,
    /// Log every BAS code.
    pub trace_bas: bool,
}

impl Default for SimConfig {
    fn default() -> Self {
        SimConfig {
            dial: Some("600".into()),
            channels: 2,
            duration: Duration::from_secs(8),
            vcu_at: Some(Duration::from_secs(4)),
            fps: 10,
            hlc: true,
            switch_audio: None,
            trace_bas: false,
        }
    }
}

/// What the simulated Vision saw.
#[derive(Debug, Clone, Default)]
pub struct SimReport {
    pub connected: bool,
    /// Most B-channels connected at once.
    pub channels_used: usize,
    pub tx_mode: Option<Mode>,
    pub rx_mode: Option<Mode>,
    /// Received H.221 frame times that carried audio.
    pub audio_frames_rx: u64,
    /// Of those, frames where the 1 kHz tone was found.
    pub tone_frames_ok: u64,
    pub pictures_sent: u64,
    /// Received pictures whose GOBs all checked out.
    pub pictures_ok: u64,
    pub gobs_ok: u64,
    pub gobs_bad: u64,
    /// Received pictures that answered a fast update request.
    pub fast_update_pictures_rx: u64,
    pub vcu_sent: u64,
    pub vcu_rx: u64,
    pub faults: Vec<String>,
    /// The call was cleared cleanly at the end.
    pub cleared: bool,
}

impl SimReport {
    /// Checks the call carried audio and video both ways. `fast_update`
    /// also asks for a fast update to have reached the Vision.
    pub fn check(&self, channels: u8, fast_update: bool) -> Result<(), Vec<String>> {
        let mut bad = Vec::new();
        if !self.connected {
            bad.push("never connected".to_string());
        }
        if self.channels_used < usize::from(channels) {
            bad.push(format!(
                "{} B-channels used, wanted {channels}",
                self.channels_used
            ));
        }
        match (self.tx_mode, self.rx_mode) {
            (Some(t), Some(r)) => {
                if t.channels != channels || r.channels != channels {
                    bad.push(format!("modes {t:?} / {r:?}, wanted {channels}B"));
                }
                if t.video != VideoMode::H261 || r.video != VideoMode::H261 {
                    bad.push(format!("video off: tx {t:?}, rx {r:?}"));
                }
            }
            m => bad.push(format!("no modes: {m:?}")),
        }
        if self.audio_frames_rx < 100 || self.tone_frames_ok * 10 < self.audio_frames_rx * 8 {
            bad.push(format!(
                "audio: {} of {} frames carried the tone",
                self.tone_frames_ok, self.audio_frames_rx
            ));
        }
        if self.pictures_ok * 2 < self.pictures_sent || self.pictures_ok < 10 {
            bad.push(format!(
                "video: {} of {} pictures came back intact",
                self.pictures_ok, self.pictures_sent
            ));
        }
        if self.gobs_bad > 3 {
            bad.push(format!("video: {} damaged GOBs", self.gobs_bad));
        }
        if fast_update && self.vcu_rx == 0 {
            bad.push("no fast update request reached the Vision".to_string());
        }
        if fast_update && self.vcu_sent > 0 && self.fast_update_pictures_rx == 0 {
            bad.push("no fast-update picture came back".to_string());
        }
        if bad.is_empty() {
            Ok(())
        } else {
            Err(bad)
        }
    }
}

// ----- Synthetic H.261 ------------------------------------------------------

const QCIF_GOBS: [u8; 3] = [1, 3, 5];
const STUFFING: u32 = 0b000_0000_1111;

fn xorshift(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

/// GOB filler: pseudo-random from the serial and GOB number, never more
/// than 7 zeros in a row (so no start code or stuffing emulation).
fn filler(serial: u16, gn: u8, len: usize) -> Vec<bool> {
    let mut st = (u64::from(serial) << 8 | u64::from(gn)).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut zeros = 0;
    (0..len)
        .map(|_| {
            let b = zeros >= 7 || xorshift(&mut st) & 1 == 1;
            zeros = if b { 0 } else { zeros + 1 };
            b
        })
        .collect()
}

fn filler_len(serial: u16, budget: usize) -> usize {
    (budget / 3).saturating_sub(64) + usize::from(serial % 7) * 8
}

/// One picture: PSC, TR, PTYPE (QCIF; bit 3 marks a fast-update answer),
/// PEI, then three GOBs. Each GOB holds GQUANT, GEI, the serial number
/// (each bit followed by a 1) and filler. The filler length is sent too,
/// so the receiver can find where stuffing starts.
fn picture(serial: u16, tr: u8, fast_update: bool, budget: usize) -> BitBuf {
    let mut s = BitBuf::new();
    s.push_bits(0x0001, 16);
    s.push_bits(0, 4);
    s.push_bits(u32::from(tr & 31), 5);
    s.push_bits(if fast_update { 0b001010 } else { 0b000010 }, 6);
    s.push_bit(false);
    let len = filler_len(serial, budget);
    for gn in QCIF_GOBS {
        s.push_bits(0x0001, 16);
        s.push_bits(u32::from(gn), 4);
        s.push_bits(0b10101, 5);
        s.push_bit(false);
        for i in (0..16).rev() {
            s.push_bit((serial >> i) & 1 == 1);
            s.push_bit(true);
        }
        s.extend(filler(serial, gn, len));
    }
    s
}

/// Checks received synthetic pictures.
#[derive(Debug, Default)]
struct VideoSink {
    bits: Vec<bool>,
    synced: bool,
    /// Serial -> GOBs that checked out.
    gobs: BTreeMap<u16, u8>,
    fast_update_flag: bool,
    gobs_ok: u64,
    gobs_bad: u64,
    pictures_ok: u64,
    fast_update_pictures: u64,
}

fn start_code_at(bits: &[bool], i: usize) -> bool {
    bits.len() >= i + 16 && bits[i..i + 15].iter().all(|b| !b) && bits[i + 15]
}

fn read(bits: &[bool], pos: &mut usize, n: usize) -> Option<u32> {
    let v = bits.get(*pos..*pos + n)?;
    *pos += n;
    Some(v.iter().fold(0, |a, &b| (a << 1) | u32::from(b)))
}

impl VideoSink {
    fn push(&mut self, input: &mut BitBuf) {
        self.bits.extend(input.iter());
        input.clear();
        // Process every complete unit (start code to start code).
        let mut starts = Vec::new();
        let mut zeros = 0usize;
        for (i, &b) in self.bits.iter().enumerate() {
            if b {
                if zeros >= 15 {
                    starts.push(i - 15);
                }
                zeros = 0;
            } else {
                zeros += 1;
            }
        }
        if starts.len() < 2 {
            if !self.synced && self.bits.len() > 100_000 {
                self.bits.clear();
            }
            return;
        }
        for w in starts.windows(2) {
            let unit = self.bits[w[0]..w[1]].to_vec();
            self.unit(&unit);
        }
        let last = *starts.last().unwrap();
        self.bits.drain(..last);
        self.synced = true;
    }

    fn unit(&mut self, u: &[bool]) {
        debug_assert!(start_code_at(u, 0));
        let mut pos = 16;
        let Some(gn) = read(u, &mut pos, 4) else {
            return;
        };
        if gn == 0 {
            let _tr = read(u, &mut pos, 5);
            let ptype = read(u, &mut pos, 6).unwrap_or(0);
            self.fast_update_flag = ptype & 0b001000 != 0;
            return;
        }
        let ok = (|| {
            read(u, &mut pos, 5)?;
            read(u, &mut pos, 1)?;
            let mut serial = 0u16;
            for _ in 0..16 {
                let b = read(u, &mut pos, 1)?;
                if read(u, &mut pos, 1)? != 1 {
                    return None;
                }
                serial = (serial << 1) | b as u16;
            }
            // Filler length depends on the sender's budget, which we do
            // not know; find it by matching the filler and then stuffing.
            let rest = &u[pos..];
            let full = filler(serial, gn as u8, rest.len());
            let n = rest.iter().zip(&full).take_while(|(a, b)| a == b).count();
            // Everything after the filler must be MBA stuffing. The match
            // can run a few bits into the stuffing by chance; back off
            // until the remainder parses.
            for back in 0..=12.min(n) {
                let tail = &rest[n - back..];
                if tail.len().is_multiple_of(11)
                    && tail
                        .chunks(11)
                        .all(|c| c.iter().fold(0u32, |a, &b| (a << 1) | u32::from(b)) == STUFFING)
                {
                    return Some((serial, n - back));
                }
            }
            None
        })();
        match ok {
            Some((serial, len)) if len > 0 => {
                self.gobs_ok += 1;
                let e = self.gobs.entry(serial).or_default();
                *e += 1;
                if *e == QCIF_GOBS.len() as u8 {
                    self.pictures_ok += 1;
                    if self.fast_update_flag {
                        self.fast_update_pictures += 1;
                    }
                }
                while self.gobs.len() > 64 {
                    self.gobs.pop_first();
                }
            }
            _ => self.gobs_bad += 1,
        }
    }
}

// ----- The terminal ---------------------------------------------------------

struct SimCall {
    cr: u8,
    /// True if the network chose the call reference (call from the gateway).
    incoming: bool,
    ch: usize,
    b: Option<BChannelId>,
    tx: Option<MockBTx>,
    active: bool,
}

struct Vision<'a> {
    cfg: SimConfig,
    line: &'a mut MockLine,
    calls: Vec<SimCall>,
    next_cr: u8,
    link: Option<Link>,
    b_data_tx: mpsc::UnboundedSender<(usize, Vec<u8>)>,
    connected_at: Option<Instant>,
    hangup_sent: bool,
    // Audio.
    tx_audio: Option<Transcode>,
    rx_audio: Option<Transcode>,
    phase: f64,
    // Video.
    fec_tx: FecEncoder,
    line_bits: BitBuf,
    fec_rx: FecDecoder,
    sink: VideoSink,
    serial: u16,
    tr: u8,
    next_picture: Option<Instant>,
    fast_update_pending: bool,
    vcu_done: bool,
    report: SimReport,
}

fn tone_ratio(pcm: &[i16], rate: u32) -> f64 {
    let (mut s, mut c, mut e) = (0f64, 0f64, 0f64);
    for (i, &x) in pcm.iter().enumerate() {
        let x = f64::from(x);
        let w = 2.0 * std::f64::consts::PI * 1000.0 * i as f64 / f64::from(rate);
        s += x * w.sin();
        c += x * w.cos();
        e += x * x;
    }
    if e < 1e3 {
        return 0.0;
    }
    (s * s + c * c) * 2.0 / pcm.len() as f64 / e
}

impl Vision<'_> {
    fn send(&mut self, cr: u8, incoming: bool, mt: MT, ies: Vec<Ie>) {
        let mut m = Message::new(CallRef::bri(cr, incoming), mt);
        for ie in ies {
            m = m.with(ie);
        }
        self.line.send(CES, m.encode());
    }

    fn dial(&mut self, number: &str, ch: usize) {
        let cr = self.next_cr;
        self.next_cr += 1;
        let mut ies = vec![
            Ie::BearerCapability(BearerCapability::unrestricted_64k()),
            Ie::ChannelId(ChannelId::any()),
            Ie::CalledNumber(PartyNumber::unknown(number)),
            Ie::SendingComplete,
        ];
        if self.cfg.hlc {
            ies.push(Hlc::h221_videotelephony(ch > 0).to_ie());
        }
        tracing::info!("sim: dialling {number} for channel {ch} (cr {cr})");
        self.send(cr, false, MT::Setup, ies);
        self.calls.push(SimCall {
            cr,
            incoming: false,
            ch,
            b: None,
            tx: None,
            active: false,
        });
    }

    fn open_b(&mut self, idx: usize) {
        let (ch, b) = (
            self.calls[idx].ch,
            self.calls[idx].b.expect("B-channel known"),
        );
        match self.line.b_channel(b) {
            Ok((mut rx, tx)) => {
                self.calls[idx].tx = Some(tx);
                let out = self.b_data_tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    while let Ok(n) = rx.read(&mut buf).await {
                        if n == 0 || out.send((ch, buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                });
            }
            Err(e) => self.report.faults.push(format!("B-channel {b:?}: {e}")),
        }
    }

    /// A call reached the active state on our side.
    fn activated(&mut self, idx: usize) {
        self.calls[idx].active = true;
        if self.calls[idx].tx.is_none() {
            self.open_b(idx);
        }
        let ch = self.calls[idx].ch;
        if ch == 0 {
            let role = if self.calls[idx].incoming {
                Role::Callee
            } else {
                Role::Caller
            };
            let mut caps = vision600_caps();
            caps.channels = self.cfg.channels;
            let mut h = H242Config::new(role, caps);
            h.max_channels = usize::from(self.cfg.channels.max(1));
            h.trace_bas = self.cfg.trace_bas;
            self.link = Some(Link::new(h));
            self.connected_at = Some(Instant::now());
            self.report.connected = true;
        } else if let Some(l) = self.link.as_mut() {
            l.connect_channel(ch);
        }
        let up = self.calls.iter().filter(|c| c.active).count();
        self.report.channels_used = self.report.channels_used.max(up);
    }

    fn on_frame(&mut self, dest: L2Dest, frame: &[u8]) {
        let Ok(m) = Message::decode(frame) else {
            self.report.faults.push("undecodable frame".into());
            return;
        };
        let cr = m.call_ref.value as u8;
        let from_network_side = m.call_ref.flag; // true: answer to our call
        let idx = self
            .calls
            .iter()
            .position(|c| c.cr == cr && c.incoming != from_network_side);
        let chan_of = |m: &Message| match m.channel_id().map(|c| c.selection) {
            Some(ChannelSelection::B(b)) => Some(b),
            _ => None,
        };
        tracing::debug!("sim: got {:?} cr {cr} via {dest:?}", m.msg_type);
        match (m.msg_type, idx) {
            (MT::CallProceeding | MT::Alerting | MT::SetupAck, Some(i)) => {
                if let Some(b) = chan_of(&m) {
                    self.calls[i].b = Some(b);
                }
            }
            (MT::Connect, Some(i)) => {
                if let Some(b) = chan_of(&m) {
                    self.calls[i].b = Some(b);
                }
                self.activated(i);
            }
            (MT::Setup, None) => {
                let Some(b) = chan_of(&m) else {
                    self.report.faults.push("SETUP without a B-channel".into());
                    return;
                };
                let additional = self.calls.iter().any(|c| c.active)
                    || m.hlc().is_some_and(|h| h.is_subsequent_channel());
                let ch = usize::from(additional);
                tracing::info!("sim: incoming call on {b:?} (channel {ch})");
                self.calls.push(SimCall {
                    cr,
                    incoming: true,
                    ch,
                    b: Some(b),
                    tx: None,
                    active: false,
                });
                let i = self.calls.len() - 1;
                self.open_b(i);
                self.send(
                    cr,
                    true,
                    MT::Connect,
                    vec![Ie::ChannelId(ChannelId::exclusive(b))],
                );
            }
            (MT::ConnectAck, Some(i)) => self.activated(i),
            (MT::Disconnect, Some(_)) => {
                self.send(cr, !from_network_side, MT::Release, vec![]);
            }
            (MT::Release, Some(i)) => {
                self.send(cr, !from_network_side, MT::ReleaseComplete, vec![]);
                self.cleared(i);
            }
            (MT::ReleaseComplete, Some(i)) => self.cleared(i),
            (MT::Status | MT::StatusEnquiry, _) => {}
            (t, _) => tracing::debug!("sim: ignoring {t:?} for cr {cr}"),
        }
    }

    fn cleared(&mut self, i: usize) {
        let c = self.calls.remove(i);
        if let Some(l) = self.link.as_mut() {
            if c.ch > 0 && l.is_connected(c.ch) {
                l.disconnect_channel(c.ch);
            }
        }
        if c.ch == 0 {
            self.link = None;
        }
        if self.calls.is_empty() {
            self.report.cleared = true;
        }
    }

    fn hang_up(&mut self) {
        self.hangup_sent = true;
        let ours: Vec<(u8, bool)> = self.calls.iter().map(|c| (c.cr, c.incoming)).collect();
        for (cr, incoming) in ours {
            self.send(
                cr,
                incoming,
                MT::Disconnect,
                vec![Ie::Cause(Cause::new(cv::NORMAL_CLEARING))],
            );
        }
    }

    fn tick(&mut self) {
        let Some(link) = self.link.as_mut() else {
            return;
        };
        let mode = link.control().tx_mode();
        // Audio: a 1 kHz tone in the current mode.
        if self.tx_audio.as_ref().map(|t| t.mode_is(mode.audio)) != Some(true) {
            self.tx_audio = Some(Transcode::new(mode.audio));
        }
        let rate = mode_rate(mode.audio);
        let n = 80 * rate as usize / 8000;
        let pcm: Vec<i16> = (0..n)
            .map(|_| {
                self.phase += 2.0 * std::f64::consts::PI * 1000.0 / f64::from(rate);
                (self.phase.sin() * 8000.0) as i16
            })
            .collect();
        let audio = self.tx_audio.as_mut().unwrap().linear_to_isdn(&pcm);
        // Video: a picture every 1/fps while video is on.
        if mode.video == VideoMode::H261 {
            let now = Instant::now();
            let due = self.next_picture.is_none_or(|t| now >= t);
            if due {
                self.next_picture = Some(now + Duration::from_secs(1) / self.cfg.fps.max(1));
                let budget = mode.video_rate() / self.cfg.fps.max(1) as usize * 6 / 10;
                let mut p = picture(self.serial, self.tr, self.fast_update_pending, budget);
                self.fast_update_pending = false;
                self.serial = self.serial.wrapping_add(1);
                self.tr = (self.tr + 3) % 32;
                self.fec_tx.push_data(&mut p);
                self.fec_tx.pad_with_stuffing();
                self.report.pictures_sent += 1;
            }
        }
        let (fec_tx, line_bits) = (&mut self.fec_tx, &mut self.line_bits);
        let mut video = std::iter::from_fn(|| {
            if line_bits.is_empty() {
                line_bits.append(&mut fec_tx.next_frame());
            }
            line_bits.pop_bit()
        });
        let frames = link.tx_frames(&audio, &mut video);
        for (ch, f) in frames.into_iter().enumerate() {
            let Some(f) = f else { continue };
            if let Some(tx) = self
                .calls
                .iter_mut()
                .find(|c| c.ch == ch && c.active)
                .and_then(|c| c.tx.as_mut())
            {
                // The mock's write never blocks.
                let fut = tx.write(&f);
                drop(futures_now(fut));
            }
        }
        // Timed actions.
        if let (Some(at), Some(t0), false) = (self.cfg.vcu_at, self.connected_at, self.vcu_done) {
            if t0.elapsed() >= at {
                self.vcu_done = true;
                link.control_mut().send_ci(ControlIndication::Vcu);
                self.report.vcu_sent += 1;
                tracing::info!("sim: sent fast update request (VCU)");
            }
        }
        if let (Some((at, audio)), Some(t0)) = (self.cfg.switch_audio, self.connected_at) {
            if t0.elapsed() >= at {
                self.cfg.switch_audio = None;
                tracing::info!("sim: the user picks {audio:?}");
                link.control_mut().set_preferences(h242::Preferences {
                    audio: vec![audio],
                    follow_remote_audio: false,
                    ..h242::Preferences::default()
                });
            }
        }
        self.poll_link();
    }

    fn poll_link(&mut self) {
        loop {
            let Some(link) = self.link.as_mut() else {
                return;
            };
            let Some(ev) = link.poll_event() else {
                break;
            };
            match ev {
                H242Event::RequestChannel(ch) => {
                    if usize::from(self.cfg.channels) > ch && !self.calls.iter().any(|c| c.ch == ch)
                    {
                        if let Some(n) = self.cfg.dial.clone() {
                            self.dial(&n, ch);
                        }
                    }
                }
                H242Event::DropChannel(ch) => {
                    tracing::warn!("sim: H.242 dropped channel {ch}");
                    self.report.faults.push(format!("channel {ch} dropped"));
                }
                H242Event::ControlIndication(ControlIndication::Vcu) => {
                    tracing::info!("sim: fast update request (VCU) received");
                    self.report.vcu_rx += 1;
                    self.fast_update_pending = true;
                }
                H242Event::TxMode(m) => {
                    tracing::info!("sim: transmitting {m:?}");
                    self.report.tx_mode = Some(m);
                }
                H242Event::RxMode(m) => {
                    tracing::info!("sim: receiving {m:?}");
                    self.report.rx_mode = Some(m);
                }
                H242Event::Fault(f) => {
                    tracing::warn!("sim: H.242 fault {f:?}");
                    self.report.faults.push(format!("{f:?}"));
                }
                H242Event::Bas { ch, dir, code } => {
                    tracing::debug!(
                        "sim BAS {dir:?} ch{ch}: {:03b} {}",
                        code.0 >> 5,
                        code.value()
                    )
                }
                other => tracing::debug!("sim: {other:?}"),
            }
        }
        let Some(link) = self.link.as_mut() else {
            return;
        };
        while let Some(m) = link.poll_media() {
            if m.mode.audio.bits() > 0 {
                if self.rx_audio.as_ref().map(|t| t.mode_is(m.mode.audio)) != Some(true) {
                    self.rx_audio = Some(Transcode::new(m.mode.audio));
                }
                let pcm = self.rx_audio.as_mut().unwrap().isdn_to_linear(&m.audio);
                // Count only once the call has settled (codec start-up,
                // echo delay): from the first frame with the tone.
                let ok = tone_ratio(&pcm, mode_rate(m.mode.audio)) > 0.6;
                if ok || self.report.tone_frames_ok > 0 {
                    self.report.audio_frames_rx += 1;
                    self.report.tone_frames_ok += u64::from(ok);
                }
            }
            if m.mode.video == VideoMode::H261 {
                let mut bits: BitBuf = m.video.iter().copied().collect();
                self.fec_rx.push(&mut bits);
                let out = self.fec_rx.output();
                self.sink.push(out);
                self.report.gobs_ok = self.sink.gobs_ok;
                self.report.gobs_bad = self.sink.gobs_bad;
                self.report.pictures_ok = self.sink.pictures_ok;
                self.report.fast_update_pictures_rx = self.sink.fast_update_pictures;
            }
        }
    }
}

/// Polls a future that is known to be ready (the mock B-channel's write).
fn futures_now<F: std::future::Future>(f: F) -> Option<F::Output> {
    use std::task::{Context, Poll, Waker};
    let mut f = std::pin::pin!(f);
    match f.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(v) => Some(v),
        Poll::Pending => None,
    }
}

/// Runs the simulated Vision on the terminal side of a mock line until
/// its call is over, and reports what it saw.
pub async fn run_vision(line: &mut MockLine, cfg: SimConfig) -> SimReport {
    let (b_data_tx, mut b_data_rx) = mpsc::unbounded_channel();
    let mut v = Vision {
        cfg: cfg.clone(),
        line,
        calls: Vec::new(),
        next_cr: 1,
        link: None,
        b_data_tx,
        connected_at: None,
        hangup_sent: false,
        tx_audio: None,
        rx_audio: None,
        phase: 0.0,
        fec_tx: FecEncoder::new(),
        line_bits: BitBuf::new(),
        fec_rx: FecDecoder::default(),
        sink: VideoSink::default(),
        serial: 0,
        tr: 0,
        next_picture: None,
        fast_update_pending: false,
        vcu_done: false,
        report: SimReport::default(),
    };
    v.line.physical(true);
    v.line.link_up(CES);
    if let Some(n) = cfg.dial.clone() {
        v.dial(&n, 0);
    }
    let mut tick = tokio::time::interval(Duration::from_millis(10));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
    let start = Instant::now();
    // Give up if the call never connects, or never clears.
    let setup_limit = Duration::from_secs(40);
    loop {
        tokio::select! {
            f = v.line.recv() => match f {
                Some((dest, frame)) => v.on_frame(dest, &frame),
                None => break,
            },
            Some((ch, data)) = b_data_rx.recv() => {
                if let Some(l) = v.link.as_mut() {
                    if l.is_connected(ch) {
                        l.push_rx(ch, &data);
                    }
                }
                v.poll_link();
            }
            _ = tick.tick() => {
                v.tick();
                match v.connected_at {
                    Some(t0) if !v.hangup_sent && t0.elapsed() >= cfg.duration => {
                        if cfg.dial.is_some() || !v.calls.is_empty() {
                            tracing::info!("sim: hanging up");
                            v.hang_up();
                        }
                    }
                    Some(t0) if v.hangup_sent && t0.elapsed() >= cfg.duration + Duration::from_secs(5) => {
                        v.report.faults.push("call did not clear".into());
                        break;
                    }
                    None if start.elapsed() > setup_limit => {
                        v.report.faults.push("call never connected".into());
                        break;
                    }
                    _ => {}
                }
                if v.report.connected && v.calls.is_empty() {
                    break;
                }
            }
        }
    }
    v.report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sink_accepts_pictures_with_stuffing() {
        let mut sink = VideoSink::default();
        let mut s = BitBuf::new();
        for serial in 0..5u16 {
            s.append(&mut picture(serial, (serial * 3) as u8, serial == 2, 3000));
            for _ in 0..(serial as usize * 5) {
                s.push_bits(STUFFING, 11);
            }
        }
        s.append(&mut picture(5, 15, false, 3000));
        sink.push(&mut s);
        assert_eq!(sink.gobs_bad, 0);
        assert_eq!(sink.pictures_ok, 5);
        assert_eq!(sink.fast_update_pictures, 1);
    }

    #[test]
    fn sink_rejects_damage() {
        let mut sink = VideoSink::default();
        let mut s = BitBuf::new();
        for serial in 0..3u16 {
            let mut p: Vec<bool> = picture(serial, 0, false, 3000).iter().collect();
            if serial == 1 {
                let k = p.len() - 100;
                p[k] = !p[k];
            }
            s.extend(p);
        }
        s.append(&mut picture(3, 0, false, 3000));
        sink.push(&mut s);
        assert_eq!(sink.gobs_bad, 1);
        assert_eq!(sink.pictures_ok, 2);
    }
}
