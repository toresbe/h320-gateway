//! CRC-4 over a sub-multiframe (ETS 300 144 §9).
//!
//! C1..C4 are computed over a two-frame block (the even frame, then the odd
//! frame) with generator x^4 + x + 1. The first transmitted bit is the most
//! significant. The C-bit positions (SC bits 5-8 of the odd frame) count as
//! zero. The result is sent in the odd frame of the *next* block.
//!
//! SPEC-CHECK: the text does not say whether the A and E bits are zeroed too.
//! Here only the C bits are.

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

#[cfg(test)]
mod tests {
    use super::*;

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
