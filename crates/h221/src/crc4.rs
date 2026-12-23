//! CRC-4 over a sub-multiframe (ETS 300 144 §9).
//!
//! C1..C4 are computed over a two-frame block (the even frame, then the odd
//! frame) with generator x^4 + x + 1. The first transmitted bit is the most
//! significant. The C-bit positions (SC bits 5-8 of the odd frame) count as
//! zero. The result is sent in the odd frame of the *next* block.
//!
//! Only the C bits are zeroed: H.221 (03/2009) 2.6.1.2 and 2.6.1.3 name them
//! alone, so A and E count. (The Vision 600 cannot confirm it: it does not
//! use CRC-4 and sends all C bits as 1, see [`CrcUse`].)

use crate::bits::{get_bit, Frame};

/// Computes C1..C4 for one block. C1 is bit 3 of the result, C4 is bit 0.
pub fn crc4_block(even: &Frame, odd: &Frame) -> u8 {
    let mut reg: u8 = 0;
    for (fi, frame) in [even, odd].into_iter().enumerate() {
        for (oi, &octet) in frame.iter().enumerate() {
            for bit in 1..=8u8 {
                let is_c_bit = fi == 1 && bit == 8 && (4..8).contains(&oi);
                let b = !is_c_bit && get_bit(octet, bit);
                let feedback = ((reg >> 3) & 1 == 1) ^ b;
                reg = (reg << 1) & 0x0F;
                if feedback {
                    reg ^= 0b0011;
                }
            }
        }
    }
    reg
}

/// Whether the far end uses CRC-4 (H.221 2.6). A transmitter that does not
/// sends C1..C4 as 1111. Checking stops after eight of those in a row, and
/// starts after two CRCs in a row that contain a 0.
#[derive(Debug, Clone, Copy, Default)]
pub struct CrcUse {
    in_use: bool,
    ones: u8,
    others: u8,
}

impl CrcUse {
    /// Takes the next received C1..C4. Returns whether CRC-4 is in use.
    pub fn update(&mut self, crc: u8) -> bool {
        if crc == 0b1111 {
            self.ones = self.ones.saturating_add(1);
            self.others = 0;
        } else {
            self.others = self.others.saturating_add(1);
            self.ones = 0;
        }
        if self.ones >= 8 {
            self.in_use = false;
        } else if self.others >= 2 {
            self.in_use = true;
        }
        self.in_use
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_use_follows_the_far_end() {
        let mut u = CrcUse::default();
        assert!(!u.update(0b1111));
        assert!(!u.update(0b0111));
        assert!(!u.update(0b1111));
        assert!(!u.update(0b0111));
        assert!(u.update(0));
        assert!((0..7).all(|_| u.update(0b1111)));
        assert!(!u.update(0b1111));
    }

    #[test]
    fn zero_block_has_zero_crc() {
        assert_eq!(crc4_block(&[0; 80], &[0; 80]), 0);
    }

    #[test]
    fn c_bits_do_not_affect_crc() {
        let even = [0x5A; 80];
        let mut odd = [0xA5; 80];
        let a = crc4_block(&even, &odd);
        for octet in odd.iter_mut().take(8).skip(4) {
            *octet ^= 1;
        }
        assert_eq!(crc4_block(&even, &odd), a);
    }

    #[test]
    fn single_bit_errors_are_detected() {
        let even = [0x33; 80];
        let odd = [0x0F; 80];
        let good = crc4_block(&even, &odd);
        for octet in 0..80 {
            let mut e = even;
            e[octet] ^= 0x10;
            assert_ne!(crc4_block(&e, &odd), good);
        }
    }
}
