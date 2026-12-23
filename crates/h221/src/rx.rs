//! Receives octets from one B-channel and recovers H.221 frames.
//!
//! Octet timing comes from the ISDN B-channel, so only the frame position
//! (one of 80 octet offsets) has to be found. Frame alignment is declared
//! when the FAW is present, bit 2 of the next frame's FAS is 1, and the FAW
//! is present again in the frame after that. It is lost after three
//! consecutive FAWs with errors.
//!
//! Multiframe alignment is declared when the multiframe alignment word is
//! seen in two consecutive multiframes, and lost after three consecutive
//! multiframes without it.

use std::collections::VecDeque;

use crate::bas::{self, BasCode, BasDecode, EVEN_ORDER, ODD_ORDER};
use crate::bits::{sc_bit, Frame, OCTETS_PER_FRAME};
use crate::crc4::{crc4_block, CrcUse};
use crate::fas::{self, MultiframeCollector, MultiframeInfo, MAW};

const FAW_LOSS_COUNT: u8 = 3;
const MAW_LOSS_COUNT: u8 = 3;
/// A BAS is only accepted when its sub-multiframe's FAW had at most this
/// many errors (ETS 300 144 §8.1).
const BAS_MAX_FAW_ERRORS: u32 = 2;

/// A received frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RxFrame {
    pub data: Frame,
    /// Position in line order: frames since the receiver started,
    /// counting every frame processed while frame aligned. Frames held
    /// back for multiframe numbering keep their own position, so this
    /// orders frames against [`RxEvent::Bas`] codes.
    pub seq: u64,
    /// Position within the multiframe, once multiframe aligned.
    pub index: Option<u8>,
    /// Multiframe number N1..N4, once multiframe aligned.
    pub mf_number: Option<u8>,
}

/// Something the receiver noticed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RxEvent {
    FrameAligned,
    FrameAlignmentLost,
    MultiframeAligned,
    MultiframeAlignmentLost,
    /// The multiframe bits of a completed multiframe.
    Multiframe(MultiframeInfo),
    Frame(RxFrame),
    /// A BAS code, after error correction. `seq` is the [`RxFrame::seq`]
    /// of the odd frame that completed it: a mode command takes effect
    /// from frame `seq + 1`, the start of the next sub-multiframe.
    Bas {
        code: BasCode,
        corrected: u8,
        seq: u64,
    },
    /// A BAS code with more errors than can be corrected.
    BasUncorrectable,
    /// Result of checking the CRC-4 of one sub-multiframe.
    Crc {
        ok: bool,
    },
    /// The far end's A bit (it has lost alignment) changed.
    RemoteAlarm(bool),
    /// The far end's E bit (it saw a CRC error) changed.
    RemoteCrcError(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Searching,
    Aligned { next_even: bool, faw_misses: u8 },
}

/// The receiving side of one H.221 channel.
#[derive(Debug, Clone)]
pub struct Receiver {
    buf: VecDeque<u8>,
    state: State,
    last_even: Option<(Frame, u32)>,
    expected_crc: Option<u8>,
    crc_use: CrcUse,
    remote_a: Option<bool>,
    remote_e: Option<bool>,
    // Multiframe tracking.
    mf_history: VecDeque<bool>,
    mf_index: Option<u8>,
    mf_candidate_seen: u8,
    mf_since_candidate: u8,
    maw_misses: u8,
    collector: MultiframeCollector,
    pending: Vec<(u64, Frame)>,
    /// Sequence number of the frame being processed.
    seq: u64,
    events: VecDeque<RxEvent>,
}

impl Default for Receiver {
    fn default() -> Self {
        Self::new()
    }
}

impl Receiver {
    pub fn new() -> Self {
        Self {
            buf: VecDeque::with_capacity(4 * OCTETS_PER_FRAME),
            state: State::Searching,
            last_even: None,
            expected_crc: None,
            crc_use: CrcUse::default(),
            remote_a: None,
            remote_e: None,
            mf_history: VecDeque::with_capacity(17),
            mf_index: None,
            mf_candidate_seen: 0,
            mf_since_candidate: 0,
            maw_misses: 0,
            collector: MultiframeCollector::default(),
            pending: Vec::new(),
            seq: 0,
            events: VecDeque::new(),
        }
    }

    pub fn is_frame_aligned(&self) -> bool {
        matches!(self.state, State::Aligned { .. })
    }

    pub fn is_multiframe_aligned(&self) -> bool {
        self.mf_index.is_some()
    }

    /// Feeds received octets.
    pub fn push(&mut self, octets: &[u8]) {
        self.buf.extend(octets);
        self.process();
    }

    /// Takes the next event, if any.
    pub fn poll(&mut self) -> Option<RxEvent> {
        self.events.pop_front()
    }

    /// Takes all pending events.
    pub fn drain(&mut self) -> impl Iterator<Item = RxEvent> + '_ {
        self.events.drain(..)
    }

    fn process(&mut self) {
        loop {
            match self.state {
                State::Searching => {
                    if !self.search() {
                        return;
                    }
                }
                State::Aligned { .. } => {
                    if self.buf.len() < OCTETS_PER_FRAME {
                        return;
                    }
                    let mut frame = [0u8; OCTETS_PER_FRAME];
                    for (dst, src) in frame.iter_mut().zip(self.buf.drain(..OCTETS_PER_FRAME)) {
                        *dst = src;
                    }
                    self.on_frame(frame);
                }
            }
        }
    }

    /// Returns true when alignment was found.
    fn search(&mut self) -> bool {
        const NEED: usize = 2 * OCTETS_PER_FRAME + 8;
        while self.buf.len() >= NEED {
            let sc = |k: usize| self.buf[k - 1] & 1 == 1;
            let faw_at = |base: usize| {
                fas::FAW
                    .iter()
                    .enumerate()
                    .all(|(i, &b)| sc(base + i + 2) == b)
            };
            if faw_at(0) && sc(OCTETS_PER_FRAME + 2) && faw_at(2 * OCTETS_PER_FRAME) {
                self.state = State::Aligned {
                    next_even: true,
                    faw_misses: 0,
                };
                self.events.push_back(RxEvent::FrameAligned);
                return true;
            }
            self.buf.pop_front();
        }
        false
    }

    fn lose_frame_alignment(&mut self) {
        self.state = State::Searching;
        self.last_even = None;
        self.expected_crc = None;
        self.crc_use = CrcUse::default();
        self.flush_pending(None);
        self.lose_multiframe_alignment();
        self.mf_history.clear();
        self.events.push_back(RxEvent::FrameAlignmentLost);
    }

    fn lose_multiframe_alignment(&mut self) {
        if self.mf_index.take().is_some() {
            self.events.push_back(RxEvent::MultiframeAlignmentLost);
        }
        self.mf_candidate_seen = 0;
        self.maw_misses = 0;
    }

    fn on_frame(&mut self, frame: Frame) {
        self.seq += 1;
        let State::Aligned {
            next_even,
            faw_misses,
        } = self.state
        else {
            unreachable!()
        };
        if next_even {
            let errors = fas::faw_errors(&frame);
            let misses = if errors == 0 { 0 } else { faw_misses + 1 };
            if misses >= FAW_LOSS_COUNT {
                self.lose_frame_alignment();
                return;
            }
            self.state = State::Aligned {
                next_even: false,
                faw_misses: misses,
            };
            self.last_even = Some((frame, errors));
        } else {
            self.state = State::Aligned {
                next_even: true,
                faw_misses,
            };
            self.on_odd(&frame);
        }
        self.track_multiframe(&frame, next_even);
    }

    fn on_odd(&mut self, frame: &Frame) {
        let odd = fas::read_odd(frame);
        if self.remote_a != Some(odd.a) {
            self.remote_a = Some(odd.a);
            self.events.push_back(RxEvent::RemoteAlarm(odd.a));
        }
        if self.remote_e != Some(odd.e) {
            self.remote_e = Some(odd.e);
            self.events.push_back(RxEvent::RemoteCrcError(odd.e));
        }
        let crc_in_use = self.crc_use.update(odd.crc);
        if let (true, Some(expected)) = (crc_in_use, self.expected_crc) {
            self.events.push_back(RxEvent::Crc {
                ok: expected == odd.crc,
            });
        }
        if let Some((even, faw_errors)) = self.last_even.take() {
            self.expected_crc = Some(crc4_block(&even, frame));
            if faw_errors <= BAS_MAX_FAW_ERRORS {
                let mut code = 0u8;
                for (k, &bi) in EVEN_ORDER.iter().enumerate() {
                    code |= u8::from(sc_bit(&even, 9 + k)) << (7 - bi);
                }
                let mut check = 0u8;
                for (k, &pi) in ODD_ORDER.iter().enumerate() {
                    check |= u8::from(sc_bit(frame, 9 + k)) << (7 - pi);
                }
                self.events.push_back(match bas::decode(code, check) {
                    BasDecode::Ok { code, corrected } => RxEvent::Bas {
                        code,
                        corrected,
                        seq: self.seq,
                    },
                    BasDecode::Uncorrectable => RxEvent::BasUncorrectable,
                });
            }
        } else {
            self.expected_crc = None;
        }
    }

    /// True if the history (oldest first) ends with frame 11 of a multiframe.
    fn history_ends_at_frame_11(&self) -> bool {
        let n = self.mf_history.len();
        if n < 11 {
            return false;
        }
        (0..6).all(|i| self.mf_history[n - 11 + 2 * i] == MAW[i])
    }

    fn track_multiframe(&mut self, frame: &Frame, was_even: bool) {
        let bit = sc_bit(frame, 1);
        self.mf_history.push_back(bit);
        if self.mf_history.len() > 16 {
            self.mf_history.pop_front();
        }

        match self.mf_index {
            None => {
                self.events.push_back(RxEvent::Frame(RxFrame {
                    data: *frame,
                    seq: self.seq,
                    index: None,
                    mf_number: None,
                }));
                if was_even {
                    return;
                }
                if self.mf_candidate_seen > 0 {
                    self.mf_since_candidate += 1;
                }
                if self.history_ends_at_frame_11() {
                    if self.mf_candidate_seen > 0 && self.mf_since_candidate == 8 {
                        // Seen in two consecutive multiframes (8 odd frames apart).
                        self.mf_index = Some(11);
                        self.maw_misses = 0;
                        self.collector = MultiframeCollector::default();
                        let n = self.mf_history.len();
                        for i in 0..12 {
                            self.collector.set(i as u8, self.mf_history[n - 12 + i]);
                        }
                        self.events.push_back(RxEvent::MultiframeAligned);
                    } else {
                        self.mf_candidate_seen = 1;
                        self.mf_since_candidate = 0;
                    }
                } else if self.mf_since_candidate >= 8 {
                    self.mf_candidate_seen = 0;
                }
            }
            Some(prev) => {
                let index = (prev + 1) % 16;
                self.mf_index = Some(index);
                self.collector.set(index, bit);
                if index == 11 {
                    if self.history_ends_at_frame_11() {
                        self.maw_misses = 0;
                    } else {
                        self.maw_misses += 1;
                        if self.maw_misses >= MAW_LOSS_COUNT {
                            self.flush_pending(None);
                            self.lose_multiframe_alignment();
                            self.events.push_back(RxEvent::Frame(RxFrame {
                                data: *frame,
                                seq: self.seq,
                                index: None,
                                mf_number: None,
                            }));
                            return;
                        }
                    }
                }
                match index {
                    0..=5 => self.pending.push((self.seq, *frame)),
                    6 => {
                        self.pending.push((self.seq, *frame));
                        let number = self.collector.number();
                        self.flush_pending(Some(number));
                    }
                    _ => {
                        let number = self.collector.number();
                        self.events.push_back(RxEvent::Frame(RxFrame {
                            data: *frame,
                            seq: self.seq,
                            index: Some(index),
                            mf_number: Some(number),
                        }));
                    }
                }
                if index == 15 {
                    self.events
                        .push_back(RxEvent::Multiframe(self.collector.info()));
                }
            }
        }
    }

    /// Emits frames held back until their multiframe number was known.
    fn flush_pending(&mut self, number: Option<u8>) {
        for (i, (seq, data)) in self.pending.drain(..).enumerate() {
            self.events.push_back(RxEvent::Frame(RxFrame {
                data,
                seq,
                index: number.map(|_| i as u8),
                mf_number: number,
            }));
        }
    }
}
