//! Stamps outgoing frames with FAS, BAS and CRC-4.

use std::collections::VecDeque;

use crate::bas::{self, BasCode, EVEN_ORDER, ODD_ORDER};
use crate::bits::{set_sc_bit, Frame};
use crate::crc4::crc4_block;
use crate::fas::{self, MultiframeInfo};

/// The transmitting side of one H.221 channel.
///
/// The caller fills each frame's payload (everything except SC bits 1-16,
/// see [`crate::Allocation`]) and passes it to [`Transmitter::stamp`], which
/// writes the service channel. Frames must be stamped in order.
#[derive(Debug, Clone)]
pub struct Transmitter {
    index: u8,
    mf: MultiframeInfo,
    a_bit: bool,
    e_bit: bool,
    prev_crc: u8,
    even: Option<Frame>,
    current_bas: BasCode,
    queue: VecDeque<BasCode>,
    idle: Vec<BasCode>,
    idle_pos: usize,
}

impl Transmitter {
    /// A transmitter for channel number `channel` (1 = the initial channel).
    pub fn new(channel: u8) -> Self {
        Self {
            index: 0,
            mf: MultiframeInfo {
                number: 0,
                numbering_active: true,
                channel,
                tea: false,
            },
            a_bit: true,
            e_bit: false,
            prev_crc: 0,
            even: None,
            current_bas: bas::codes::AUDIO_NEUTRAL,
            queue: VecDeque::new(),
            idle: Vec::new(),
            idle_pos: 0,
        }
    }

    /// Sends `code` in the next free BAS slot (one per sub-multiframe).
    pub fn send_bas(&mut self, code: BasCode) {
        self.queue.push_back(code);
    }

    /// Codes repeated in turn when nothing is queued, such as the current
    /// mode. With an empty list the last code sent is repeated.
    pub fn set_idle_bas(&mut self, codes: Vec<BasCode>) {
        self.idle = codes;
        self.idle_pos = 0;
    }

    /// Number of queued BAS codes not yet sent.
    pub fn bas_pending(&self) -> usize {
        self.queue.len()
    }

    /// The A bit: 1 while we have no frame (or multiframe) alignment on the
    /// receive side, or an additional channel is not yet synchronised.
    pub fn set_a_bit(&mut self, a: bool) {
        self.a_bit = a;
    }

    /// The E bit: set when the far end's CRC-4 failed.
    pub fn set_e_bit(&mut self, e: bool) {
        self.e_bit = e;
    }

    pub fn set_tea(&mut self, tea: bool) {
        self.mf.tea = tea;
    }

    pub fn set_numbering_active(&mut self, active: bool) {
        self.mf.numbering_active = active;
    }

    /// Index (0..=15) of the next frame within its multiframe.
    pub fn frame_index(&self) -> u8 {
        self.index
    }

    /// Writes SC bits 1-16 of `frame` and advances by one frame.
    pub fn stamp(&mut self, frame: &mut Frame) {
        let mf_bit = fas::multiframe_bit(self.index, &self.mf);
        if self.index % 2 == 0 {
            if let Some(code) = self.queue.pop_front() {
                self.current_bas = code;
            } else if !self.idle.is_empty() {
                self.current_bas = self.idle[self.idle_pos % self.idle.len()];
                self.idle_pos += 1;
            }
            fas::write_even(frame, mf_bit);
            for (k, &bi) in EVEN_ORDER.iter().enumerate() {
                set_sc_bit(frame, 9 + k, self.current_bas.b(bi));
            }
            self.even = Some(*frame);
        } else {
            fas::write_odd(frame, mf_bit, self.a_bit, self.e_bit, self.prev_crc);
            let check = bas::check_bits(self.current_bas);
            for (k, &pi) in ODD_ORDER.iter().enumerate() {
                set_sc_bit(frame, 9 + k, (check >> (7 - pi)) & 1 == 1);
            }
            let even = self.even.take().expect("odd frame follows an even frame");
            self.prev_crc = crc4_block(&even, frame);
        }
        self.index = (self.index + 1) % 16;
        if self.index == 0 {
            // H.221 §2.2: multiframes are numbered in descending order.
            // (Counting up still lines up our own receiver, but the Vision
            // 600 never synchronised an additional channel numbered so.)
            self.mf.number = (self.mf.number + 15) % 16;
        }
    }
}
