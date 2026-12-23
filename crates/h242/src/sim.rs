//! A simulated H.320 terminal and ISDN line, for tests without hardware.
//!
//! [`SimTerminal`] is a full H.320 terminal (H.221 framing plus H.242
//! control) that sends a known audio and video test pattern, so the far
//! end can check what it demultiplexes. [`SimCall`] wires two terminals
//! together over simulated B-channels with their own delay and bit errors,
//! and plays the part of the network: it connects the second B-channel
//! when the caller asks for it.

use std::collections::VecDeque;

use h221::bits::Frame;
use h221::{BasCode, OCTETS_PER_FRAME};

use crate::caps::{AudioCaps, CapabilitySet, H261Caps};
use crate::control::{Config, Event, Role};
use crate::link::{Link, RxMedia};

/// The Tandberg Vision 600's capabilities, as a real one sent them (see
/// `tests/vision_capture.rs`). `other` holds the low-speed data rates it can
/// receive, which this crate does not use.
pub fn vision600_caps() -> CapabilitySet {
    CapabilitySet {
        audio: AudioCaps {
            alaw: true,
            ulaw: true,
            g722_64: false,
            g722_48: true,
            g728: true,
        },
        channels: 2,
        h261: Some(H261Caps {
            qcif_mpi: 2,
            cif_mpi: Some(2),
        }),
        other: vec![
            BasCode::new(0b101, 5),
            BasCode::new(0b101, 8),
            BasCode::new(0b101, 10),
        ],
        ..CapabilitySet::default()
    }
}

/// Audio test pattern: octet `i` of every frame. The receiver sees only
/// the bits its mode carries.
pub fn test_audio() -> [u8; OCTETS_PER_FRAME] {
    std::array::from_fn(|i| (i as u8).wrapping_mul(37) ^ 0x5A)
}

/// Video test pattern: bit `i` of every frame's video.
pub fn test_video_bit(i: usize) -> bool {
    (i.wrapping_mul(2_654_435_761) >> 11) & 1 == 1
}

/// True if `m` carries exactly the test pattern for its mode.
pub fn media_matches_pattern(m: &RxMedia) -> bool {
    let bits = m.mode.audio.bits();
    let mask = if bits == 0 { 0 } else { !(0xFFu8 >> bits) };
    let audio_ok = m
        .audio
        .iter()
        .zip(test_audio().iter())
        .all(|(&got, &sent)| got == sent & mask);
    let video_ok = m.video.len() == m.mode.allocation().video_bits_per_frame()
        && m.video
            .iter()
            .enumerate()
            .all(|(i, &b)| b == test_video_bit(i));
    audio_ok && video_ok
}

/// One simulated H.320 terminal.
#[derive(Debug, Clone)]
pub struct SimTerminal {
    pub name: &'static str,
    pub link: Link,
    /// Every event so far.
    pub events: Vec<Event>,
    /// Received media, newest last (the oldest are dropped past 1000).
    pub media: VecDeque<RxMedia>,
}

impl SimTerminal {
    pub fn new(name: &'static str, cfg: Config) -> Self {
        Self {
            name,
            link: Link::new(cfg),
            events: Vec::new(),
            media: VecDeque::new(),
        }
    }

    /// A terminal with the Vision 600's capabilities.
    pub fn vision600(role: Role) -> Self {
        Self::new("vision600", Config::new(role, vision600_caps()))
    }

    /// The next 10 ms of frames, carrying the test pattern.
    pub fn step(&mut self) -> Vec<Option<Frame>> {
        let audio = test_audio();
        let mut video = (0..).map(test_video_bit);
        self.link.tx_frames(&audio, &mut video)
    }

    /// Takes new events and media from the link; returns the new events.
    pub fn collect(&mut self) -> Vec<Event> {
        let mut new = Vec::new();
        while let Some(e) = self.link.poll_event() {
            new.push(e);
        }
        while let Some(m) = self.link.poll_media() {
            self.media.push_back(m);
            if self.media.len() > 1000 {
                self.media.pop_front();
            }
        }
        self.events.extend(new.iter().cloned());
        new
    }
}

/// One direction of a simulated B-channel: a delay line with bit errors.
#[derive(Debug, Clone)]
pub struct Line {
    delay: VecDeque<u8>,
    /// Bit errors per million bits.
    pub errors_per_million: u32,
    rng: u64,
}

impl Line {
    pub fn new(delay_octets: usize, seed: u64) -> Self {
        Self {
            delay: std::iter::repeat(0xFF).take(delay_octets).collect(),
            errors_per_million: 0,
            rng: seed | 1,
        }
    }

    fn next_rand(&mut self) -> u64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng
    }

    /// Carries octets through; returns as many as went in.
    pub fn carry(&mut self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len());
        for &b in input {
            let mut b = b;
            if self.errors_per_million > 0 {
                for bit in 0..8 {
                    if self.next_rand() % 1_000_000 < u64::from(self.errors_per_million) {
                        b ^= 1 << bit;
                    }
                }
            }
            self.delay.push_back(b);
            out.push(self.delay.pop_front().expect("delay line is never empty"));
        }
        out
    }
}

/// Two terminals on a simulated ISDN call.
#[derive(Debug, Clone)]
pub struct SimCall {
    pub caller: SimTerminal,
    pub callee: SimTerminal,
    /// Per B-channel: caller-to-callee and callee-to-caller lines.
    lines: Vec<Option<(Line, Line)>>,
    /// When the caller asks for another channel, connect it with this
    /// one-way delay in octets. `None` ignores the request.
    pub auto_connect: Option<usize>,
    /// Frame times run so far.
    pub frames: u64,
}

impl SimCall {
    /// A call whose initial channel has `delay_octets` of one-way delay.
    pub fn new(caller: SimTerminal, callee: SimTerminal, delay_octets: usize) -> Self {
        let n = caller.link.control().config().max_channels.max(1);
        let mut lines = vec![None; n];
        lines[0] = Some((Line::new(delay_octets, 1), Line::new(delay_octets, 2)));
        Self {
            caller,
            callee,
            lines,
            auto_connect: Some(0),
            frames: 0,
        }
    }

    pub fn connect_channel(&mut self, ch: usize, delay_octets: usize) {
        let seed = 100 + 2 * ch as u64;
        self.lines[ch] = Some((
            Line::new(delay_octets, seed),
            Line::new(delay_octets, seed + 1),
        ));
        self.caller.link.connect_channel(ch);
        self.callee.link.connect_channel(ch);
    }

    pub fn disconnect_channel(&mut self, ch: usize) {
        self.lines[ch] = None;
        self.caller.link.disconnect_channel(ch);
        self.callee.link.disconnect_channel(ch);
    }

    /// Sets the bit error rate of channel `ch`, both directions.
    pub fn set_error_rate(&mut self, ch: usize, per_million: u32) {
        if let Some((a, b)) = self.lines[ch].as_mut() {
            a.errors_per_million = per_million;
            b.errors_per_million = per_million;
        }
    }

    /// Runs one frame time (10 ms).
    pub fn step(&mut self) {
        let fa = self.caller.step();
        let fb = self.callee.step();
        for ch in 0..self.lines.len() {
            let Some((ab, ba)) = self.lines[ch].as_mut() else {
                continue;
            };
            let to_callee = ab.carry(&fa[ch].unwrap_or([0xFF; OCTETS_PER_FRAME]));
            let to_caller = ba.carry(&fb[ch].unwrap_or([0xFF; OCTETS_PER_FRAME]));
            self.callee.link.push_rx(ch, &to_callee);
            self.caller.link.push_rx(ch, &to_caller);
        }
        let mut events = self.caller.collect();
        events.extend(self.callee.collect());
        for e in events {
            match e {
                Event::RequestChannel(ch) => {
                    if let Some(d) = self.auto_connect {
                        if self.lines[ch].is_none() {
                            self.connect_channel(ch, d);
                        }
                    }
                }
                Event::DropChannel(ch) if self.lines[ch].is_some() => {
                    self.disconnect_channel(ch);
                }
                _ => {}
            }
        }
        self.frames += 1;
    }

    pub fn run(&mut self, frames: u64) {
        for _ in 0..frames {
            self.step();
        }
    }

    /// Runs until `done` holds, for at most `max_frames`. Returns whether
    /// it held.
    pub fn run_until(&mut self, max_frames: u64, mut done: impl FnMut(&SimCall) -> bool) -> bool {
        for _ in 0..max_frames {
            if done(self) {
                return true;
            }
            self.step();
        }
        done(self)
    }
}
