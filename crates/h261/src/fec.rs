//! The H.261 error-correction framing (H.261 clause 5.4).
//!
//! The video bitstream is carried in frames of 512 bits:
//!
//! | bits | content |
//! | --- | --- |
//! | 1 | framing bit S_k |
//! | 1 | fill indicator Fi (1 = video data, 0 = fill) |
//! | 492 | video data, or all ones in a fill frame |
//! | 18 | BCH(511,493) parity over Fi and the 492 data bits |
//!
//! Eight frames make a multiframe. Their framing bits S1..S8 spell the
//! alignment pattern `00011011`.
//!
//! SPEC-CHECK: the framing pattern `00011011`, the bit order above, and fill
//! frames carrying 492 ones are from memory of H.261 (03/93) 5.4 and match
//! common open-source decoders, but have not been checked against the text.

use crate::bch::{self, K, N};
use crate::bits::BitBuf;

/// Bits in one error-correction frame.
pub const FRAME_BITS: usize = 512;
/// Video data bits in one frame.
pub const DATA_BITS: usize = 492;
/// Frames in one multiframe.
pub const MULTIFRAME: usize = 8;
/// Framing bits S1..S8, S1 in bit 7.
pub const FRAMING_PATTERN: u8 = 0b0001_1011;

fn framing_bit(k: usize) -> bool {
    (FRAMING_PATTERN >> (MULTIFRAME - 1 - k % MULTIFRAME)) & 1 == 1
}

/// Adds error-correction framing to an H.261 bitstream.
///
/// The ISDN side is synchronous: it needs video bits whether or not the
/// encoder has any. Push video with [`Encoder::push_data`] and pull line
/// bits with [`Encoder::pull`]. When fewer than 492 video bits are queued
/// a fill frame is sent and the video waits for the next frame.
#[derive(Debug, Default)]
pub struct Encoder {
    data: BitBuf,
    out: BitBuf,
    frame_index: usize,
}

impl Encoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues H.261 video bits for sending.
    pub fn push_data(&mut self, bits: &mut BitBuf) {
        self.data.append(bits);
    }

    /// Video bits queued but not yet framed.
    pub fn pending(&self) -> usize {
        self.data.len()
    }

    /// Builds the next 512-bit frame: video if 492 bits are queued,
    /// otherwise fill.
    pub fn next_frame(&mut self) -> BitBuf {
        let mut cw = [true; N];
        if self.data.len() >= DATA_BITS {
            for (dst, src) in cw[1..K].iter_mut().zip(self.data.take(DATA_BITS).iter()) {
                *dst = src;
            }
        } else {
            cw[0] = false; // Fi = 0; data bits stay all ones
        }
        bch::encode(&mut cw);
        let mut frame = BitBuf::new();
        frame.push_bit(framing_bit(self.frame_index));
        frame.extend(cw);
        self.frame_index = (self.frame_index + 1) % MULTIFRAME;
        frame
    }

    /// Returns exactly `n` line bits, building frames as needed.
    pub fn pull(&mut self, n: usize) -> BitBuf {
        while self.out.len() < n {
            let mut f = self.next_frame();
            self.out.append(&mut f);
        }
        self.out.take(n)
    }
}

/// Something the decoder noticed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FecEvent {
    /// Framing found.
    Locked,
    /// Framing lost; the decoder is hunting again.
    LostLock,
    /// A frame had this many bit errors, which were corrected.
    Corrected(usize),
    /// A frame had more errors than the code can fix. Its data was passed on
    /// unchanged; the H.261 decoder will conceal the damage.
    Uncorrectable,
}

/// Decoder settings.
#[derive(Debug, Clone, Copy)]
pub struct DecoderConfig {
    /// Correct bit errors. H.261 makes correction optional at the decoder.
    pub correct_errors: bool,
    /// Consecutive bad frames (wrong framing bit, or uncorrectable) before
    /// lock is dropped.
    ///
    /// SPEC-CHECK: H.261 does not seem to fix this number; 4 is a guess.
    pub loss_threshold: usize,
}

impl Default for DecoderConfig {
    fn default() -> Self {
        Self {
            correct_errors: true,
            loss_threshold: 4,
        }
    }
}

/// Finds error-correction framing in line bits and strips it.
///
/// Feed line bits with [`Decoder::push`] and read the video bitstream from
/// [`Decoder::output`]. Fill frames are dropped.
///
/// To lock, the decoder needs one multiframe (4096 bits) whose eight framing
/// bits form a rotation of the alignment pattern and whose eight codewords
/// all check without errors. A random false lock is around 1 in 2^149.
#[derive(Debug)]
pub struct Decoder {
    config: DecoderConfig,
    input: BitBuf,
    output: BitBuf,
    events: Vec<FecEvent>,
    /// Multiframe position of the next frame, when locked.
    locked: Option<usize>,
    bad_run: usize,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new(DecoderConfig::default())
    }
}

impl Decoder {
    pub fn new(config: DecoderConfig) -> Self {
        Self {
            config,
            input: BitBuf::new(),
            output: BitBuf::new(),
            events: Vec::new(),
            locked: None,
            bad_run: 0,
        }
    }

    pub fn is_locked(&self) -> bool {
        self.locked.is_some()
    }

    /// Feeds received line bits.
    pub fn push(&mut self, bits: &mut BitBuf) {
        self.input.append(bits);
        self.run();
    }

    /// Feeds received line bytes, MSB first.
    pub fn push_bytes(&mut self, bytes: &[u8]) {
        self.push(&mut BitBuf::from_bytes(bytes));
    }

    /// The recovered H.261 bitstream. Take bits from it as they arrive.
    pub fn output(&mut self) -> &mut BitBuf {
        &mut self.output
    }

    /// Returns and clears the events since the last call.
    pub fn take_events(&mut self) -> Vec<FecEvent> {
        std::mem::take(&mut self.events)
    }

    fn run(&mut self) {
        loop {
            match self.locked {
                None => {
                    if self.input.len() < FRAME_BITS * MULTIFRAME {
                        return;
                    }
                    if let Some(phase) = self.check_alignment() {
                        self.locked = Some(phase);
                        self.bad_run = 0;
                        self.events.push(FecEvent::Locked);
                    } else {
                        self.input.discard(1);
                    }
                }
                Some(k) => {
                    if self.input.len() < FRAME_BITS {
                        return;
                    }
                    self.decode_frame(k);
                }
            }
        }
    }

    /// If the input starts on a frame boundary, returns the multiframe
    /// position of the first frame.
    fn check_alignment(&self) -> Option<usize> {
        let mut seen = 0u8;
        for f in 0..MULTIFRAME {
            seen = (seen << 1) | u8::from(self.input.get(f * FRAME_BITS)?);
        }
        let phase = (0..MULTIFRAME).find(|&p| seen == FRAMING_PATTERN.rotate_left(p as u32))?;
        for f in 0..MULTIFRAME {
            if !bch::is_valid(&self.codeword_at(f * FRAME_BITS + 1)) {
                return None;
            }
        }
        Some(phase)
    }

    fn codeword_at(&self, start: usize) -> [bool; N] {
        let mut cw = [false; N];
        for (i, b) in cw.iter_mut().enumerate() {
            *b = self.input.get(start + i).unwrap_or(false);
        }
        cw
    }

    fn decode_frame(&mut self, k: usize) {
        let framing_ok = self.input.get(0) == Some(framing_bit(k));
        let mut cw = self.codeword_at(1);
        let mut parity_ok = true;
        if self.config.correct_errors {
            match bch::correct(&mut cw) {
                Ok(0) => {}
                Ok(n) => self.events.push(FecEvent::Corrected(n)),
                Err(bch::Uncorrectable) => {
                    parity_ok = false;
                    self.events.push(FecEvent::Uncorrectable);
                }
            }
        }

        if framing_ok && parity_ok {
            self.bad_run = 0;
        } else {
            self.bad_run += 1;
            if self.bad_run >= self.config.loss_threshold {
                // Keep the bits: hunting restarts one bit further on.
                self.locked = None;
                self.events.push(FecEvent::LostLock);
                self.input.discard(1);
                return;
            }
        }

        if cw[0] {
            self.output.extend(cw[1..K].iter().copied());
        }
        self.input.discard(FRAME_BITS);
        self.locked = Some((k + 1) % MULTIFRAME);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern_bits(n: usize, seed: u32) -> BitBuf {
        let mut s = seed;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                s & 1 == 1
            })
            .collect()
    }

    #[test]
    fn framing_bits_spell_pattern() {
        let mut enc = Encoder::new();
        let bits: Vec<bool> = (0..8).map(|_| enc.next_frame().get(0).unwrap()).collect();
        assert_eq!(bits, [false, false, false, true, true, false, true, true]);
    }

    #[test]
    fn fill_frame_layout() {
        let mut enc = Encoder::new();
        let f = enc.next_frame();
        assert_eq!(f.len(), FRAME_BITS);
        assert_eq!(f.get(1), Some(false));
        assert!((2..2 + DATA_BITS).all(|i| f.get(i) == Some(true)));
    }

    #[test]
    fn round_trip_with_offset_and_errors() {
        let video = pattern_bits(DATA_BITS * 40, 7);
        let mut enc = Encoder::new();
        // Start with some fill, then video, then more fill.
        let mut line = enc.pull(FRAME_BITS * 3);
        enc.push_data(&mut video.clone());
        line.append(&mut enc.pull(FRAME_BITS * 45));

        // Arbitrary bit offset and junk in front.
        let mut rx_in = pattern_bits(333, 99);
        rx_in.append(&mut line);
        // Two errors in one frame, well after lock.
        let base = 333 + FRAME_BITS * 20 + 7;
        let mut flipped: Vec<bool> = rx_in.iter().collect();
        flipped[base] ^= true;
        flipped[base + 100] ^= true;
        let mut rx_in: BitBuf = flipped.into_iter().collect();

        let mut dec = Decoder::default();
        dec.push(&mut rx_in);
        let ev = dec.take_events();
        assert_eq!(ev, vec![FecEvent::Locked, FecEvent::Corrected(2)]);
        assert_eq!(*dec.output(), video);
    }

    #[test]
    fn relocks_after_slip() {
        let mut enc = Encoder::new();
        enc.push_data(&mut pattern_bits(DATA_BITS * 100, 3));
        let mut line = enc.pull(FRAME_BITS * 20);
        let mut dec = Decoder::default();
        dec.push(&mut line);
        assert!(dec.is_locked());
        // Lose 5 bits, as if the line slipped.
        let mut rest = enc.pull(FRAME_BITS * 40);
        rest.discard(5);
        dec.push(&mut rest);
        let ev = dec.take_events();
        assert!(ev.contains(&FecEvent::LostLock));
        assert_eq!(ev.last(), Some(&FecEvent::Locked));
    }
}
