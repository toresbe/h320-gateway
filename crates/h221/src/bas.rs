//! Bit-rate allocation signal (BAS) codes and their error protection.
//!
//! A BAS code is 8 bits, b0..b7. Bits b0-b2 are the attribute and b3-b7 the
//! value. Here a code is a `u8` with b0 as the most significant bit, so
//! G.728 (attribute 000, value 29) is `0b000_11101`.
//!
//! Each code is protected by a (16,8) double-error-correcting code, made by
//! shortening the (17,9) cyclic code with generator
//! g(x) = x^8 + x^7 + x^6 + x^4 + x^2 + x + 1 (ETS 300 144 §8.1). The code
//! goes in the even frame of a sub-multiframe and its 8 check bits in the odd
//! frame, in the bit order of Table 6.

use std::sync::OnceLock;

/// The generator polynomial, bit 8 = x^8.
const GENERATOR: u16 = 0b1_1101_0111;

/// The 3-bit attribute of a BAS code (ETS 300 144 §10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Attribute {
    /// 000: audio coding command.
    AudioCommand,
    /// 001: transfer rate command.
    TransferRateCommand,
    /// 010: video, encryption, loopback and other commands.
    VideoOtherCommand,
    /// 011: LSD/MLP commands.
    DataCommand,
    /// 100: audio and transfer rate capabilities.
    AudioRateCapability,
    /// 101: video, MBE, encryption and LSD/MLP capabilities.
    VideoDataCapability,
    /// 110: reserved.
    Reserved,
    /// 111: escape codes (single byte extension and others).
    Escape,
}

/// One 8-bit BAS code.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct BasCode(pub u8);

impl BasCode {
    pub const fn new(attribute: u8, value: u8) -> Self {
        Self(((attribute & 0b111) << 5) | (value & 0b1_1111))
    }

    pub fn attribute(self) -> Attribute {
        match self.0 >> 5 {
            0 => Attribute::AudioCommand,
            1 => Attribute::TransferRateCommand,
            2 => Attribute::VideoOtherCommand,
            3 => Attribute::DataCommand,
            4 => Attribute::AudioRateCapability,
            5 => Attribute::VideoDataCapability,
            6 => Attribute::Reserved,
            _ => Attribute::Escape,
        }
    }

    /// The 5-bit value field, b3 most significant.
    pub fn value(self) -> u8 {
        self.0 & 0b1_1111
    }

    /// Bit b`i` (0..=7) of the code.
    pub fn b(self, i: u8) -> bool {
        (self.0 >> (7 - i)) & 1 == 1
    }
}

impl std::fmt::Debug for BasCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "BasCode({:03b}_{:05b} {:?})",
            self.0 >> 5,
            self.value(),
            self.attribute()
        )
    }
}

/// The codes this crate acts on itself. Values checked against Table A.1
/// of H.221 (03/2009).
pub mod codes {
    use super::BasCode;

    /// Audio off ("neutral").
    pub const AUDIO_NEUTRAL: BasCode = BasCode::new(0b000, 0);
    /// G.711 A-law, 64 kbit/s unframed.
    pub const AUDIO_ALAW_0U: BasCode = BasCode::new(0b000, 4);
    /// G.711 mu-law, 64 kbit/s unframed.
    pub const AUDIO_ULAW_0U: BasCode = BasCode::new(0b000, 5);
    /// G.722 at 56 kbit/s (mode 2).
    pub const AUDIO_G722_56: BasCode = BasCode::new(0b000, 24);
    /// G.722 at 48 kbit/s (mode 3).
    pub const AUDIO_G722_48: BasCode = BasCode::new(0b000, 25);
    /// G.728 at 16 kbit/s.
    pub const AUDIO_G728: BasCode = BasCode::new(0b000, 29);

    /// Transfer rate 64 kbit/s (1B).
    pub const RATE_64: BasCode = BasCode::new(0b001, 0);
    /// Transfer rate 2x64 kbit/s (2B).
    pub const RATE_2X64: BasCode = BasCode::new(0b001, 1);

    /// Encryption control signal on.
    pub const ENCRYP_ON: BasCode = BasCode::new(0b010, 6);
    /// Encryption control signal off.
    pub const ENCRYP_OFF: BasCode = BasCode::new(0b010, 7);
}

/// Remainder of `poly` (degree < 16) divided by the generator.
fn poly_mod(mut poly: u16) -> u8 {
    for deg in (8..16).rev() {
        if poly & (1 << deg) != 0 {
            poly ^= GENERATOR << (deg - 8);
        }
    }
    poly as u8
}

/// The 8 check bits for `code`, p0 most significant.
///
/// b0..b7 are x^15..x^8 and p0..p7 are x^7..x^0. The code's distance does
/// not depend on that, but interworking does: every BAS code in a capture
/// from a real Vision 600 checks out without a single corrected bit
/// (`h242/tests/vision_capture.rs`).
pub fn check_bits(code: BasCode) -> u8 {
    poly_mod(u16::from(code.0) << 8)
}

fn syndrome_table() -> &'static [Option<u16>; 256] {
    static TABLE: OnceLock<[Option<u16>; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [None; 256];
        table[0] = Some(0);
        for i in 0..16 {
            let e = 1u16 << i;
            table[poly_mod(e) as usize] = Some(e);
        }
        for i in 0..16 {
            for j in (i + 1)..16 {
                let e = (1u16 << i) | (1u16 << j);
                table[poly_mod(e) as usize] = Some(e);
            }
        }
        table
    })
}

/// Result of decoding a received BAS code word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BasDecode {
    /// Decoded, with the number of bit errors corrected (0..=2).
    Ok { code: BasCode, corrected: u8 },
    /// More errors than the code can correct.
    Uncorrectable,
}

/// Decodes a received code and its check bits.
pub fn decode(code: u8, check: u8) -> BasDecode {
    let word = (u16::from(code) << 8) | u16::from(check);
    let syndrome = poly_mod(word);
    match syndrome_table()[syndrome as usize] {
        Some(error) => {
            let fixed = word ^ error;
            BasDecode::Ok {
                code: BasCode((fixed >> 8) as u8),
                corrected: error.count_ones() as u8,
            }
        }
        None => BasDecode::Uncorrectable,
    }
}

/// SC bit positions 9..=16 in the even frame, as indexes b0..b7 (Table 6).
pub(crate) const EVEN_ORDER: [u8; 8] = [0, 3, 2, 1, 5, 4, 6, 7];
/// SC bit positions 9..=16 in the odd frame, as indexes p0..p7 (Table 6).
pub(crate) const ODD_ORDER: [u8; 8] = [2, 1, 0, 4, 3, 5, 6, 7];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weight_two_errors_have_distinct_syndromes() {
        // If the generator from the spec is right, all 1 + 16 + 120 error
        // patterns of weight <= 2 have distinct syndromes.
        let mut seen = std::collections::HashSet::new();
        assert!(seen.insert(poly_mod(0)));
        for i in 0..16 {
            assert!(seen.insert(poly_mod(1 << i)), "single error {i}");
        }
        for i in 0..16 {
            for j in (i + 1)..16 {
                assert!(seen.insert(poly_mod((1 << i) | (1 << j))), "errors {i},{j}");
            }
        }
        assert_eq!(seen.len(), 137);
    }

    #[test]
    fn corrects_up_to_two_errors_for_every_code() {
        for c in 0..=255u8 {
            let p = check_bits(BasCode(c));
            assert_eq!(
                decode(c, p),
                BasDecode::Ok {
                    code: BasCode(c),
                    corrected: 0
                }
            );
            for i in 0..16 {
                for j in i..16 {
                    let e: u16 = (1 << i) | (1 << j);
                    let w = ((u16::from(c) << 8) | u16::from(p)) ^ e;
                    match decode((w >> 8) as u8, w as u8) {
                        BasDecode::Ok { code, .. } => assert_eq!(code, BasCode(c)),
                        BasDecode::Uncorrectable => panic!("code {c} errors {i},{j}"),
                    }
                }
            }
        }
    }

    #[test]
    fn three_errors_are_never_silently_accepted_as_the_same_code() {
        let c = codes::AUDIO_G728.0;
        let p = check_bits(BasCode(c));
        let w = ((u16::from(c) << 8) | u16::from(p)) ^ 0b111;
        assert_ne!(
            decode((w >> 8) as u8, w as u8),
            BasDecode::Ok {
                code: BasCode(c),
                corrected: 0
            }
        );
    }

    #[test]
    fn attribute_and_value_split() {
        let c = codes::AUDIO_G728;
        assert_eq!(c.attribute(), Attribute::AudioCommand);
        assert_eq!(c.value(), 29);
        assert_eq!(codes::RATE_2X64.attribute(), Attribute::TransferRateCommand);
        assert!(codes::RATE_2X64.b(7));
    }
}
