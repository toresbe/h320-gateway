//! Frame alignment signal (FAS), SC bits 1-8 (ETS 300 144 §6).
//!
//! Even frames: bit 1 = multiframe bit, bits 2-8 = FAW `0011011`.
//! Odd frames: bit 1 = multiframe bit, bit 2 = 1, bit 3 = A, bit 4 = E,
//! bits 5-8 = C1..C4.
//!
//! The multiframe bits (bit 1 of the FAS in frames 0..15 of a multiframe):
//!
//! | Frames | Content |
//! | --- | --- |
//! | 1, 3, 5, 7, 9, 11 | multiframe alignment word `001011` |
//! | 0, 2, 4, 6 | N1..N4, modulo-16 multiframe number counting down, N1 = LSB |
//! | 8 | N5, multiframe numbering active |
//! | 10, 12, 13 | L1..L3, channel number, L1 = LSB |
//! | 14 | TEA, terminal equipment alarm |
//! | 15 | R, reserved, 0 |

use crate::bits::{sc_bit, set_sc_bit, Frame};

/// Frame alignment word, FAS bits 2-8 of even frames.
pub const FAW: [bool; 7] = [false, false, true, true, false, true, true];

/// Multiframe alignment word, bit 1 of frames 1, 3, 5, 7, 9, 11.
pub const MAW: [bool; 6] = [false, false, true, false, true, true];

/// Content of the multiframe bits for one multiframe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MultiframeInfo {
    /// N1..N4, 0..=15.
    pub number: u8,
    /// N5: 1 = numbering active (H.221 figure 4; the Vision 600 sends 1).
    pub numbering_active: bool,
    /// L1..L3, 0..=7. The initial channel is 1.
    pub channel: u8,
    /// Terminal equipment alarm.
    pub tea: bool,
}

/// The multiframe bit (FAS bit 1) for frame `index` (0..=15).
pub fn multiframe_bit(index: u8, info: &MultiframeInfo) -> bool {
    match index {
        1 | 3 | 5 | 7 | 9 | 11 => MAW[usize::from(index / 2)],
        0 | 2 | 4 | 6 => (info.number >> (index / 2)) & 1 == 1,
        8 => info.numbering_active,
        10 => info.channel & 1 == 1,
        12 => (info.channel >> 1) & 1 == 1,
        13 => (info.channel >> 2) & 1 == 1,
        14 => info.tea,
        _ => false,
    }
}

/// Collects multiframe bits frame by frame and decodes them at frame 15.
#[derive(Debug, Clone, Default)]
pub struct MultiframeCollector {
    bits: [bool; 16],
}

impl MultiframeCollector {
    pub fn set(&mut self, index: u8, bit: bool) {
        self.bits[usize::from(index)] = bit;
    }

    /// N1..N4, available once frame 6 has been seen.
    pub fn number(&self) -> u8 {
        (0..4).fold(0, |n, i| n | (u8::from(self.bits[i * 2]) << i))
    }

    pub fn info(&self) -> MultiframeInfo {
        MultiframeInfo {
            number: self.number(),
            numbering_active: self.bits[8],
            channel: u8::from(self.bits[10])
                | (u8::from(self.bits[12]) << 1)
                | (u8::from(self.bits[13]) << 2),
            tea: self.bits[14],
        }
    }
}

/// Writes the even-frame FAS.
pub fn write_even(frame: &mut Frame, mf_bit: bool) {
    set_sc_bit(frame, 1, mf_bit);
    for (i, &b) in FAW.iter().enumerate() {
        set_sc_bit(frame, i + 2, b);
    }
}

/// Writes the odd-frame FAS. `crc` holds C1 in bit 3 and C4 in bit 0.
pub fn write_odd(frame: &mut Frame, mf_bit: bool, a: bool, e: bool, crc: u8) {
    set_sc_bit(frame, 1, mf_bit);
    set_sc_bit(frame, 2, true);
    set_sc_bit(frame, 3, a);
    set_sc_bit(frame, 4, e);
    for i in 0..4 {
        set_sc_bit(frame, 5 + i, (crc >> (3 - i)) & 1 == 1);
    }
}

/// Number of bits in error in the FAW of `frame`, read as an even frame.
pub fn faw_errors(frame: &Frame) -> u32 {
    FAW.iter()
        .enumerate()
        .filter(|&(i, &b)| sc_bit(frame, i + 2) != b)
        .count() as u32
}

/// The fields of an odd-frame FAS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OddFas {
    pub mf_bit: bool,
    pub bit2: bool,
    pub a: bool,
    pub e: bool,
    pub crc: u8,
}

pub fn read_odd(frame: &Frame) -> OddFas {
    OddFas {
        mf_bit: sc_bit(frame, 1),
        bit2: sc_bit(frame, 2),
        a: sc_bit(frame, 3),
        e: sc_bit(frame, 4),
        crc: (0..4).fold(0, |c, i| c | (u8::from(sc_bit(frame, 5 + i)) << (3 - i))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiframe_bits_roundtrip() {
        let info = MultiframeInfo {
            number: 11,
            numbering_active: true,
            channel: 5,
            tea: false,
        };
        let mut c = MultiframeCollector::default();
        for i in 0..16 {
            c.set(i, multiframe_bit(i, &info));
        }
        assert_eq!(c.info(), info);
    }

    #[test]
    fn even_and_odd_fas() {
        let mut f = [0u8; 80];
        write_even(&mut f, true);
        assert_eq!(faw_errors(&f), 0);
        write_odd(&mut f, false, true, false, 0b1010);
        let o = read_odd(&f);
        assert!(o.bit2 && o.a && !o.e && !o.mf_bit);
        assert_eq!(o.crc, 0b1010);
    }
}
