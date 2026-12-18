//! Audio between the H.221 audio channel and RTP.
//!
//! The ISDN side moves 80 audio octets every 10 ms (one H.221 frame), in
//! whatever mode H.242 chose for each direction. The IP side moves PCMA or
//! G.722 in 20 ms RTP packets. Both IP codecs run at 8000 octets a second
//! (G.722's RTP clock is 8000 too, RFC 3551 4.5.2), so the two sides
//! exchange the same number of octets per second whatever the codecs.
//!
//! Where the codecs line up the octets pass through untouched apart from
//! the missing low bits, which is free of tandem loss and delay:
//!
//! | H.221 mode | IP codec | Conversion |
//! | --- | --- | --- |
//! | G.711 A-law (56k) | PCMA | fill bit 8 / drop bit 8 |
//! | G.722 at 56k or 48k | G.722 | fill / drop the low bits |
//!
//! Every other pair is transcoded through 16-bit linear PCM, resampling
//! between 8 and 16 kHz where needed. G.728 always is.
//!
//! IP to ISDN needs a small playout buffer: RTP arrives in bursts while
//! the ISDN side takes exactly 80 octets per frame. It starts once 40 ms
//! are queued, plays silence on underrun and trims itself to 40 ms when
//! more than 200 ms pile up.

use std::collections::VecDeque;

use audio::{alaw, g722, g728};
use h242::AudioMode;

/// Octets per H.221 frame time (10 ms), on both sides.
pub const OCTETS_PER_FRAME: usize = 80;
/// Octets per 20 ms RTP packet.
pub const OCTETS_PER_PACKET: usize = 160;
/// RTP timestamp step per packet (8 kHz clock for PCMA and G.722 alike).
pub const TS_PER_PACKET: u32 = 160;

const PLAYOUT_START: usize = 2 * OCTETS_PER_PACKET;
const PLAYOUT_MAX: usize = 10 * OCTETS_PER_PACKET;

/// The audio codec negotiated on the SIP side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpAudio {
    Pcma,
    G722,
}

impl IpAudio {
    pub fn from_codec(c: sip::Codec) -> Option<Self> {
        match c {
            sip::Codec::Pcma => Some(IpAudio::Pcma),
            sip::Codec::G722 => Some(IpAudio::G722),
            _ => None,
        }
    }

    fn sample_rate(self) -> u32 {
        match self {
            IpAudio::Pcma => 8000,
            IpAudio::G722 => 16000,
        }
    }

    fn silence_octet(self) -> Option<u8> {
        match self {
            IpAudio::Pcma => Some(0xD5),
            IpAudio::G722 => None,
        }
    }
}

fn g722_rate(m: AudioMode) -> Option<g722::Rate> {
    match m {
        AudioMode::G722_56 => Some(g722::Rate::K56),
        AudioMode::G722_48 => Some(g722::Rate::K48),
        _ => None,
    }
}

pub(crate) fn mode_rate(m: AudioMode) -> u32 {
    if g722_rate(m).is_some() {
        16000
    } else {
        8000
    }
}

fn is_direct(mode: AudioMode, ip: IpAudio) -> bool {
    matches!(
        (mode, ip),
        (AudioMode::G711A, IpAudio::Pcma)
            | (AudioMode::G722_56 | AudioMode::G722_48, IpAudio::G722)
    )
}

/// 8 to 16 kHz by linear interpolation.
///
/// TODO: a proper half-band filter. Linear interpolation leaves images
/// above 4 kHz at about -10 dB; fine for a first version, audible on
/// wideband far ends.
#[derive(Debug, Clone, Default)]
struct Up2 {
    last: i16,
}

impl Up2 {
    fn run(&mut self, input: &[i16], out: &mut Vec<i16>) {
        for &x in input {
            out.push(((i32::from(self.last) + i32::from(x)) / 2) as i16);
            out.push(x);
            self.last = x;
        }
    }
}

/// 16 to 8 kHz by averaging pairs (a crude low-pass; see [`Up2`]).
fn down2(input: &[i16], out: &mut Vec<i16>) {
    for p in input.as_chunks::<2>().0 {
        out.push(((i32::from(p[0]) + i32::from(p[1])) / 2) as i16);
    }
}

/// A frame of G.728 that only repeats a 4-octet pattern: the Vision's
/// filler while its encoder starts, never real speech.
fn is_g728_filler(audio: &[u8; OCTETS_PER_FRAME]) -> bool {
    audio.iter().enumerate().all(|(i, &o)| o == audio[i % 4])
}

fn resample(input: Vec<i16>, from: u32, to: u32, up: &mut Up2) -> Vec<i16> {
    if from == to {
        return input;
    }
    let mut out = Vec::with_capacity(input.len() * 2);
    if from < to {
        up.run(&input, &mut out);
    } else {
        down2(&input, &mut out);
    }
    out
}

/// Codec state for one direction of transcoding. Rebuilt whenever the
/// mode changes, so no codec carries history across a switch.
pub(crate) struct Transcode {
    mode: AudioMode,
    g728_dec: g728::Decoder,
    g728_enc: g728::Encoder,
    g722_dec: Option<g722::Decoder>,
    g722_enc: g722::Encoder,
    ip_g722_dec: g722::Decoder,
    ip_g722_enc: g722::Encoder,
    up: Up2,
}

impl Transcode {
    pub(crate) fn new(mode: AudioMode) -> Self {
        Transcode {
            mode,
            g728_dec: g728::Decoder::new(),
            g728_enc: g728::Encoder::new(),
            g722_dec: g722_rate(mode).map(g722::Decoder::new),
            g722_enc: g722::Encoder::new(),
            ip_g722_dec: g722::Decoder::new(g722::Rate::K64),
            ip_g722_enc: g722::Encoder::new(),
            up: Up2::default(),
        }
    }

    pub(crate) fn mode_is(&self, m: AudioMode) -> bool {
        self.mode == m
    }

    /// One frame of H.221 audio octets to linear PCM at the mode's rate.
    pub(crate) fn isdn_to_linear(&mut self, audio: &[u8; OCTETS_PER_FRAME]) -> Vec<i16> {
        match self.mode {
            AudioMode::G711A => audio
                .iter()
                .map(|&o| alaw::decode(alaw::from_h221_56k(o)))
                .collect(),
            AudioMode::G728 => g728::decode_frame(&mut self.g728_dec, audio).to_vec(),
            AudioMode::G722_56 | AudioMode::G722_48 => {
                let mut out = Vec::with_capacity(2 * OCTETS_PER_FRAME);
                self.g722_dec
                    .as_mut()
                    .expect("G.722 decoder exists in G.722 modes")
                    .decode(audio, &mut out);
                out
            }
            // G.711 mu-law is not in the gateway's capabilities, so the
            // Vision never sends it.
            AudioMode::Off | AudioMode::G711U => vec![0; OCTETS_PER_FRAME],
        }
    }

    /// Linear PCM at the mode's rate (10 ms) to H.221 audio octets.
    pub(crate) fn linear_to_isdn(&mut self, pcm: &[i16]) -> [u8; OCTETS_PER_FRAME] {
        let mut out = [0u8; OCTETS_PER_FRAME];
        match self.mode {
            AudioMode::G711A => alaw::encode_into(pcm, &mut out),
            AudioMode::G728 => {
                let s: &[i16; g728::SAMPLES_PER_FRAME] =
                    pcm.try_into().expect("80 samples per frame");
                out = g728::encode_frame(&mut self.g728_enc, s);
            }
            AudioMode::G722_56 | AudioMode::G722_48 => {
                let mut v = Vec::with_capacity(OCTETS_PER_FRAME);
                self.g722_enc.encode(pcm, &mut v);
                out.copy_from_slice(&v);
            }
            AudioMode::Off | AudioMode::G711U => {}
        }
        out
    }

    fn ip_to_linear(&mut self, ip: IpAudio, octets: &[u8]) -> Vec<i16> {
        match ip {
            IpAudio::Pcma => octets.iter().map(|&o| alaw::decode(o)).collect(),
            IpAudio::G722 => {
                let mut out = Vec::with_capacity(2 * octets.len());
                self.ip_g722_dec.decode(octets, &mut out);
                out
            }
        }
    }

    fn linear_to_ip(&mut self, ip: IpAudio, pcm: &[i16], out: &mut VecDeque<u8>) {
        match ip {
            IpAudio::Pcma => out.extend(pcm.iter().map(|&s| alaw::encode(s))),
            IpAudio::G722 => {
                let mut v = Vec::with_capacity(pcm.len() / 2);
                self.ip_g722_enc.encode(pcm, &mut v);
                out.extend(v);
            }
        }
    }
}

/// Statistics, for logs and tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioStats {
    pub isdn_frames_in: u64,
    /// G.728 filler frames played as silence.
    pub isdn_filler_frames: u64,
    /// Frames before the far end finished mode initialization, played as
    /// silence.
    pub isdn_unsettled_frames: u64,
    pub rtp_packets_out: u64,
    pub rtp_packets_in: u64,
    pub isdn_frames_out: u64,
    pub underruns: u64,
    pub overflows: u64,
}

/// Both directions of audio for one call.
pub struct AudioBridge {
    ip: IpAudio,
    rx: Option<Transcode>,
    to_ip: VecDeque<u8>,
    tx: Option<Transcode>,
    playout: VecDeque<u8>,
    playing: bool,
    pub stats: AudioStats,
}

impl AudioBridge {
    pub fn new(ip: IpAudio) -> Self {
        AudioBridge {
            ip,
            rx: None,
            to_ip: VecDeque::new(),
            tx: None,
            playout: VecDeque::new(),
            playing: false,
            stats: AudioStats::default(),
        }
    }

    pub fn ip_codec(&self) -> IpAudio {
        self.ip
    }

    /// One received H.221 frame's audio, in the Vision's current mode.
    pub fn isdn_rx(&mut self, mode: AudioMode, audio: &[u8; OCTETS_PER_FRAME]) {
        self.stats.isdn_frames_in += 1;
        if self.rx.as_ref().map(|t| t.mode) != Some(mode) {
            self.rx = Some(Transcode::new(mode));
        }
        if mode == AudioMode::G728 && is_g728_filler(audio) {
            // After switching to G.728 the Vision sends a fixed 8-bit
            // pattern for about 2.5 s instead of codewords (10 bits each,
            // so this can't be an encoder's output); decoded, it is a
            // loud buzz. Play silence and keep the decoder fresh.
            self.stats.isdn_filler_frames += 1;
            self.rx = Some(Transcode::new(mode));
            self.push_silence(mode);
            return;
        }
        let t = self.rx.as_mut().unwrap();
        if is_direct(mode, self.ip) {
            match self.ip {
                IpAudio::Pcma => self
                    .to_ip
                    .extend(audio.iter().map(|&o| alaw::from_h221_56k(o))),
                IpAudio::G722 => {
                    let r = g722_rate(mode).unwrap();
                    self.to_ip.extend(audio.iter().map(|&o| g722::to_64k(o, r)));
                }
            }
            return;
        }
        let pcm = t.isdn_to_linear(audio);
        let pcm = resample(pcm, mode_rate(mode), self.ip.sample_rate(), &mut t.up);
        t.linear_to_ip(self.ip, &pcm, &mut self.to_ip);
    }

    /// One received frame time whose audio is not to be trusted (the far
    /// end is still in mode initialization): silence towards IP.
    pub fn isdn_rx_unsettled(&mut self) {
        self.stats.isdn_frames_in += 1;
        self.stats.isdn_unsettled_frames += 1;
        self.rx = None;
        self.push_silence(AudioMode::G711A);
    }

    /// 10 ms of silence towards IP.
    fn push_silence(&mut self, mode: AudioMode) {
        let ip = self.ip;
        let t = self.rx.get_or_insert_with(|| Transcode::new(mode));
        let pcm = vec![0i16; (ip.sample_rate() / 100) as usize];
        t.linear_to_ip(ip, &pcm, &mut self.to_ip);
    }

    /// The next 20 ms RTP payload for the IP side, once one is ready.
    pub fn pop_rtp(&mut self) -> Option<Vec<u8>> {
        if self.to_ip.len() < OCTETS_PER_PACKET {
            return None;
        }
        self.stats.rtp_packets_out += 1;
        Some(self.to_ip.drain(..OCTETS_PER_PACKET).collect())
    }

    /// One received RTP audio payload.
    pub fn ip_rx(&mut self, payload: &[u8]) {
        self.stats.rtp_packets_in += 1;
        self.playout.extend(payload);
        if self.playout.len() > PLAYOUT_MAX {
            self.stats.overflows += 1;
            let excess = self.playout.len() - PLAYOUT_START;
            self.playout.drain(..excess);
        }
    }

    /// Octets queued for the ISDN side.
    pub fn playout_depth(&self) -> usize {
        self.playout.len()
    }

    /// The audio octets (MSB-aligned) for the next transmitted H.221
    /// frame, in our current transmit mode.
    pub fn isdn_tx(&mut self, mode: AudioMode) -> [u8; OCTETS_PER_FRAME] {
        self.stats.isdn_frames_out += 1;
        if self.tx.as_ref().map(|t| t.mode) != Some(mode) {
            self.tx = Some(Transcode::new(mode));
        }
        if !self.playing && self.playout.len() >= PLAYOUT_START {
            self.playing = true;
        }
        let ip_octets: Option<Vec<u8>> = if self.playing && self.playout.len() >= OCTETS_PER_FRAME {
            Some(self.playout.drain(..OCTETS_PER_FRAME).collect())
        } else {
            if self.playing {
                self.stats.underruns += 1;
                self.playing = false;
            }
            None
        };
        let t = self.tx.as_mut().unwrap();
        if is_direct(mode, self.ip) {
            if let Some(o) = &ip_octets {
                let mut out = [0u8; OCTETS_PER_FRAME];
                out.copy_from_slice(o);
                return out;
            }
            if let Some(s) = self.ip.silence_octet() {
                return [s; OCTETS_PER_FRAME];
            }
        }
        let pcm = match &ip_octets {
            Some(o) => t.ip_to_linear(self.ip, o),
            None => vec![0; OCTETS_PER_FRAME * self.ip.sample_rate() as usize / 8000],
        };
        let pcm = resample(pcm, self.ip.sample_rate(), mode_rate(mode), &mut t.up);
        t.linear_to_isdn(&pcm)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(n: usize, rate: u32, phase: &mut f64) -> Vec<i16> {
        (0..n)
            .map(|_| {
                *phase += 2.0 * std::f64::consts::PI * 1000.0 / f64::from(rate);
                (phase.sin() * 8000.0) as i16
            })
            .collect()
    }

    /// Share of a block's energy at 1 kHz.
    fn tone_ratio(pcm: &[i16], rate: u32) -> f64 {
        let (mut s, mut c, mut e) = (0f64, 0f64, 0f64);
        for (i, &x) in pcm.iter().enumerate() {
            let x = f64::from(x);
            let w = 2.0 * std::f64::consts::PI * 1000.0 * i as f64 / f64::from(rate);
            s += x * w.sin();
            c += x * w.cos();
            e += x * x;
        }
        if e == 0.0 {
            return 0.0;
        }
        (s * s + c * c) * 2.0 / pcm.len() as f64 / e
    }

    /// Encodes a tone as the Vision would in `mode`, runs it through the
    /// bridge to the IP side, and checks the tone survives.
    fn isdn_to_ip_carries_tone(mode: AudioMode, ip: IpAudio) {
        let mut t = Transcode::new(mode);
        let mut b = AudioBridge::new(ip);
        let mut phase = 0.0;
        let mut got = Vec::new();
        for _ in 0..50 {
            let pcm = tone(
                80 * mode_rate(mode) as usize / 8000,
                mode_rate(mode),
                &mut phase,
            );
            let octets = t.linear_to_isdn(&pcm);
            // What the far end's multiplexer keeps.
            let mask = !(0xFFu8 >> mode.bits());
            let octets = octets.map(|o| o & mask);
            b.isdn_rx(mode, &octets);
            while let Some(p) = b.pop_rtp() {
                got.push(p);
            }
        }
        assert_eq!(got.len(), 25, "{mode:?} -> {ip:?}");
        let mut dec = Transcode::new(AudioMode::Off);
        // Decode from the start: an ADPCM decoder needs the history.
        let all: Vec<i16> = got.iter().flat_map(|p| dec.ip_to_linear(ip, p)).collect();
        let last = &all[all.len() * 4 / 5..];
        let r = tone_ratio(last, ip.sample_rate());
        assert!(r > 0.8, "{mode:?} -> {ip:?}: tone ratio {r}");
    }

    fn ip_to_isdn_carries_tone(mode: AudioMode, ip: IpAudio) {
        let mut b = AudioBridge::new(ip);
        let mut enc = Transcode::new(AudioMode::Off);
        let mut phase = 0.0;
        let mut dec = Transcode::new(mode);
        let mut last = Vec::new();
        for i in 0..100 {
            if i % 2 == 0 {
                let pcm = tone(
                    160 * ip.sample_rate() as usize / 8000,
                    ip.sample_rate(),
                    &mut phase,
                );
                let mut q = VecDeque::new();
                enc.linear_to_ip(ip, &pcm, &mut q);
                b.ip_rx(&Vec::from(q));
            }
            let mask = !(0xFFu8 >> mode.bits());
            let octets = b.isdn_tx(mode).map(|o| o & mask);
            let pcm = dec.isdn_to_linear(&octets);
            if i >= 90 {
                last.extend(pcm);
            }
        }
        assert_eq!(b.stats.underruns, 0);
        let r = tone_ratio(&last, mode_rate(mode));
        assert!(r > 0.8, "{ip:?} -> {mode:?}: tone ratio {r}");
    }

    const MODES: [AudioMode; 4] = [
        AudioMode::G711A,
        AudioMode::G728,
        AudioMode::G722_56,
        AudioMode::G722_48,
    ];

    #[test]
    fn every_mode_reaches_both_ip_codecs() {
        for mode in MODES {
            for ip in [IpAudio::Pcma, IpAudio::G722] {
                isdn_to_ip_carries_tone(mode, ip);
                ip_to_isdn_carries_tone(mode, ip);
            }
        }
    }

    #[test]
    fn direct_paths_are_bit_transparent() {
        let mut b = AudioBridge::new(IpAudio::Pcma);
        let audio: [u8; 80] = std::array::from_fn(|i| (i as u8).wrapping_mul(29));
        b.isdn_rx(AudioMode::G711A, &audio.map(|o| o & 0xFE));
        b.isdn_rx(AudioMode::G711A, &audio.map(|o| o & 0xFE));
        let p = b.pop_rtp().unwrap();
        assert!(p
            .iter()
            .zip(audio.iter().chain(audio.iter()))
            .all(|(&a, &b)| a == (b & 0xFE) | alaw::H221_FILL_BIT));

        let mut b = AudioBridge::new(IpAudio::G722);
        let ip: Vec<u8> = (0..320).map(|i| (i * 7) as u8).collect();
        b.ip_rx(&ip);
        let out = b.isdn_tx(AudioMode::G722_48);
        assert_eq!(&out[..], &ip[..80]);
    }

    #[test]
    fn playout_waits_then_recovers_from_underrun() {
        let mut b = AudioBridge::new(IpAudio::Pcma);
        b.ip_rx(&[0x55; 160]);
        // Not yet 40 ms queued: silence.
        assert_eq!(b.isdn_tx(AudioMode::G711A), [0xD5; 80]);
        b.ip_rx(&[0x55; 160]);
        for _ in 0..4 {
            assert_eq!(b.isdn_tx(AudioMode::G711A), [0x55; 80]);
        }
        assert_eq!(b.isdn_tx(AudioMode::G711A), [0xD5; 80]);
        assert_eq!(b.stats.underruns, 1);
        // A burst beyond 200 ms is trimmed.
        b.ip_rx(&[0x55; 3000]);
        assert_eq!(b.playout_depth(), PLAYOUT_START);
        assert_eq!(b.stats.overflows, 1);
    }
}

#[cfg(test)]
mod filler_tests {
    use super::*;

    #[test]
    fn vision_g728_filler_is_silence() {
        let mut b = AudioBridge::new(IpAudio::Pcma);
        let mut f = [0u8; OCTETS_PER_FRAME];
        for (i, o) in f.iter_mut().enumerate() {
            *o = [0xc0, 0x40, 0x40, 0x00][i % 4];
        }
        assert!(is_g728_filler(&f));
        for _ in 0..4 {
            b.isdn_rx(AudioMode::G728, &f);
        }
        let p = b.pop_rtp().unwrap();
        assert!(p.iter().all(|&o| o == 0xD5), "{p:02x?}");
        assert_eq!(b.stats.isdn_filler_frames, 4);
    }
}
