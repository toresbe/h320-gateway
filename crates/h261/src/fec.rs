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
//! All of the above is checked against H.261 (03/93) 5.4.3 and figure 13.
//! RFC 4587 4.1 requires the RTP stream to carry H.261 without this framing,
//! so the gateway strips it on the way to RTP and adds it on the way back.

use crate::bch::{self, K, N};
use crate::bits::BitBuf;

/// Bits in one error-correction frame.
pub const FRAME_BITS: usize = 512;
/// Video data bits in one frame.
pub const DATA_BITS: usize = 492;
/// Frames in one multiframe.
pub const MULTIFRAME: usize = 8;
/// Frames whose framing bits must match before lock (three multiframes).
pub const LOCK_FRAMES: usize = 3 * MULTIFRAME;
/// Framing bits S1..S8, S1 in bit 7.
pub const FRAMING_PATTERN: u8 = 0b0001_1011;

/// MBA stuffing codeword, H.261 table 1.
pub const MBA_STUFFING: u32 = 0b000_0000_1111;
/// Length of [`MBA_STUFFING`].
pub const MBA_STUFFING_BITS: usize = 11;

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

    /// Drops queued video that has not been framed yet, keeping the
    /// framing phase so the far end's decoder stays locked. For when the
    /// queue has fallen too far behind; ask for a fast update after it.
    pub fn discard_pending(&mut self) {
        self.data.clear();
    }

    /// Appends MBA stuffing (`0000 0001 111`, H.261 4.2.3) so the queued
    /// video fills whole frames and goes out now instead of waiting for
    /// the next picture. Returns how many stuffing codes were added.
    ///
    /// Only call this when the queued video ends on a macroblock boundary,
    /// such as after a complete RFC 4587 packet. It can add up to about
    /// 5400 bits (about 2700 on average); H.261 annex D asks for stuffing
    /// plus fill under 10%, so use it once per picture at most, or use
    /// [`Encoder::pad_with_stuffing_up_to`].
    pub fn pad_with_stuffing(&mut self) -> usize {
        self.pad_with_stuffing_up_to(usize::MAX).unwrap_or(0)
    }

    /// Like [`Encoder::pad_with_stuffing`], but only if it costs at most
    /// `max_bits`; otherwise adds nothing and returns None, and the end of
    /// the queued video waits for the next picture to fill its frame.
    ///
    /// Stuffing codes are 11 bits and a frame holds 492, so filling to an
    /// exact frame boundary costs anywhere from 0 to 5401 bits. Padding
    /// every picture at 10 pictures/s averages about 27 kbit/s, more than
    /// half a 64K call's video channel; the first hardware call with the
    /// Vision 600 overflowed on exactly that.
    pub fn pad_with_stuffing_up_to(&mut self, max_bits: usize) -> Option<usize> {
        let mut k = 0;
        while (self.data.len() + MBA_STUFFING_BITS * k) % DATA_BITS != 0 {
            k += 1;
        }
        if k * MBA_STUFFING_BITS > max_bits {
            return None;
        }
        for _ in 0..k {
            self.data.push_bits(MBA_STUFFING, MBA_STUFFING_BITS as u32);
        }
        Some(k)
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
    /// H.261 gives no rule for losing lock, so this is our choice.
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
/// To lock, the decoder needs three consecutive framing sequences (24
/// framing bits, 12288 line bits) in the right phase, as H.261 5.4.4 asks.
/// Parity is not required for lock, so lock is found on a noisy line too.
/// H.261 asks for relock within 34000 bits of a phase change; with the
/// default loss threshold this decoder needs at most about 14400.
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
                    if self.input.len() < FRAME_BITS * LOCK_FRAMES {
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
        let first = (0..MULTIFRAME).try_fold(0u8, |acc, f| {
            Some((acc << 1) | u8::from(self.input.get(f * FRAME_BITS)?))
        })?;
        let phase = (0..MULTIFRAME).find(|&p| first == FRAMING_PATTERN.rotate_left(p as u32))?;
        (0..LOCK_FRAMES)
            .all(|f| self.input.get(f * FRAME_BITS) == Some(framing_bit(phase + f)))
            .then_some(phase)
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
    fn capped_stuffing_adds_nothing_when_too_costly() {
        let mut enc = Encoder::new();
        enc.push_data(&mut pattern_bits(1000, 4));
        let need = {
            let mut probe = Encoder::new();
            probe.push_data(&mut pattern_bits(1000, 4));
            probe.pad_with_stuffing() * MBA_STUFFING_BITS
        };
        assert_eq!(enc.pad_with_stuffing_up_to(need - 1), None);
        assert_eq!(enc.pending(), 1000);
        assert_eq!(
            enc.pad_with_stuffing_up_to(need),
            Some(need / MBA_STUFFING_BITS)
        );
        assert_eq!(enc.pending() % DATA_BITS, 0);
    }

    #[test]
    fn stuffing_fills_whole_frames() {
        let mut enc = Encoder::new();
        enc.push_data(&mut pattern_bits(1000, 4));
        let k = enc.pad_with_stuffing();
        assert!(k > 0);
        assert_eq!(enc.pending() % DATA_BITS, 0);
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
        let mut line = enc.pull(FRAME_BITS * 30);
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
        // H.261 5.4.4: relock within 34000 bits; this test gave it 20480.
    }
}
