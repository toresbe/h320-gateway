//! G.711 A-law, and the 56 kbit/s form it takes inside H.221.
//!
//! In a framed H.320 call, G.711 audio occupies bits 1 to 7 of every octet
//! and bit 8 belongs to the H.221 service channel, so the receiver gets
//! only the top seven bits of each A-law codeword (H.221 audio mode
//! "G.711 at 56 kbit/s"). Before frame alignment, and in audio-only calls
//! that never frame, the full 64 kbit/s codeword is sent ("unframed").
//!
//! The IP side (RTP payload PCMA) always wants eight bits, so the lost
//! bit is filled in by [`from_h221_56k`]. The other direction needs no
//! conversion: the H.221 multiplexer keeps bits 1 to 7 and overwrites
//! bit 8.
//!
//! Bit numbering follows the `h221` crate: bit 1 is the most significant
//! bit of a `u8` and is sent first. The A-law codeword's sign bit is bit 1,
//! so an octet goes into the H.221 audio positions unchanged.

/// A-law even-bit inversion mask (G.711 table 1a, "the even bits are
/// inverted").
const XOR_MASK: u8 = 0x55;

/// Encodes a 16-bit linear sample to A-law.
///
/// G.711 A-law works on 13-bit linear samples, so the bottom three bits
/// are discarded.
pub fn encode(sample: i16) -> u8 {
    // Work in the 13-bit domain, magnitude with sign split off.
    let (sign, mag) = if sample >= 0 {
        (0x80u8, (sample as i32) >> 3)
    } else {
        // -1 - x avoids overflow at i16::MIN and gives the usual
        // one's-complement-style rounding of A-law encoders.
        (0x00u8, (-1 - sample as i32) >> 3)
    };
    let mag = mag.min(0x0FFF);
    let code = if mag < 32 {
        (mag >> 1) as u8
    } else {
        // Segment = position of the leading one, minus 4.
        let seg = (31 - (mag as u32).leading_zeros()) as i32 - 4;
        ((seg as u8) << 4) | ((mag >> seg) & 0x0F) as u8
    };
    (sign | code) ^ XOR_MASK
}

/// Decodes an A-law codeword to a 16-bit linear sample.
pub fn decode(code: u8) -> i16 {
    DECODE_TABLE[code as usize]
}

const fn decode_one(code: u8) -> i16 {
    let c = code ^ XOR_MASK;
    let seg = ((c >> 4) & 0x07) as i32;
    let mant = (c & 0x0F) as i32;
    // Reconstruction in the 13-bit domain at the middle of the interval,
    // then scaled by 8 to 16 bits.
    let mag13 = if seg == 0 {
        (mant << 1) | 1
    } else {
        ((mant << 1) | 0x21) << (seg - 1)
    };
    let mag = (mag13 << 3) as i16;
    if c & 0x80 != 0 {
        mag
    } else {
        -mag
    }
}

static DECODE_TABLE: [i16; 256] = {
    let mut t = [0i16; 256];
    let mut i = 0;
    while i < 256 {
        t[i] = decode_one(i as u8);
        i += 1;
    }
    t
};

/// Value given to the missing bit 8 when 56 kbit/s A-law is widened to 64.
///
/// Bit 8 is the least significant mantissa bit (inverted on the line by
/// the even-bit rule). Either value is half a quantizer step off the
/// middle of the 7-bit interval. A line value of 1 means a mantissa bit
/// of 0, the level nearer zero, which keeps the idle-channel codewords
/// `0xD5` / `0x55` unchanged.
pub const H221_FILL_BIT: u8 = 0x01;

/// Widens one 56 kbit/s A-law octet (bits 1 to 7 valid, MSB-aligned, as
/// `h221::Allocation::demux` delivers them) to a full PCMA codeword.
pub fn from_h221_56k(octet: u8) -> u8 {
    (octet & 0xFE) | H221_FILL_BIT
}

/// Widens a buffer of 56 kbit/s A-law octets in place.
pub fn from_h221_56k_in_place(octets: &mut [u8]) {
    for o in octets {
        *o = from_h221_56k(*o);
    }
}

/// Decodes a buffer of A-law octets to linear samples.
pub fn decode_into(codes: &[u8], out: &mut [i16]) {
    assert!(out.len() >= codes.len());
    for (o, &c) in out.iter_mut().zip(codes) {
        *o = decode(c);
    }
}

/// Encodes a buffer of linear samples to A-law octets.
pub fn encode_into(samples: &[i16], out: &mut [u8]) {
    assert!(out.len() >= samples.len());
    for (o, &s) in out.iter_mut().zip(samples) {
        *o = encode(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_codewords() {
        // G.711: the positive zero codeword is 0xD5 after even-bit inversion.
        assert_eq!(encode(0), 0xD5);
        assert_eq!(encode(-1), 0x55);
        assert_eq!(decode(0xD5), 8);
        assert_eq!(decode(0x55), -8);
    }

    #[test]
    fn extremes() {
        assert_eq!(encode(i16::MAX), 0xAA);
        assert_eq!(encode(i16::MIN), 0x2A);
        assert_eq!(decode(0xAA), 32256);
        assert_eq!(decode(0x2A), -32256);
    }

    #[test]
    fn decode_encode_is_identity_on_codewords() {
        for c in 0..=255u8 {
            assert_eq!(encode(decode(c)), c, "codeword {c:#04x}");
        }
    }

    #[test]
    fn encode_is_monotonic() {
        let mut prev = decode(encode(i16::MIN));
        for s in (i16::MIN as i32..=i16::MAX as i32).step_by(7) {
            let d = decode(encode(s as i16));
            assert!(d >= prev, "non-monotonic at {s}");
            prev = d;
        }
    }

    #[test]
    fn quantization_error_is_bounded() {
        for s in (i16::MIN as i32 + 8..=i16::MAX as i32 - 512).step_by(3) {
            let d = decode(encode(s as i16)) as i32;
            // Largest step is 1024 in 16-bit units (segment 7).
            assert!((d - s).abs() <= 512 + 8, "sample {s} -> {d}");
        }
    }

    /// The compressor of the ITU-T G.191 software tools (`alaw_compress`),
    /// written out independently as a reference.
    fn g191_compress(x: i16) -> u8 {
        let x = x as i32;
        let mut ix = if x < 0 { (!x) >> 4 } else { x >> 4 };
        if ix > 15 {
            let mut iexp = 1;
            while ix > 16 + 15 {
                ix >>= 1;
                iexp += 1;
            }
            ix -= 16;
            ix += iexp << 4;
        }
        if x >= 0 {
            ix |= 0x80;
        }
        (ix as u8) ^ XOR_MASK
    }

    #[test]
    fn encode_matches_g191_for_every_sample() {
        for s in i16::MIN..=i16::MAX {
            assert_eq!(encode(s), g191_compress(s), "sample {s}");
        }
    }

    /// Spot values of ffmpeg's `pcm_alaw` decoder (all 256 agree).
    #[test]
    fn decode_spot_values() {
        assert_eq!(decode(0x00), -5504);
        assert_eq!(decode(0x80), 5504);
        assert_eq!(decode(0x7F), -848);
        assert_eq!(decode(0xFF), 848);
    }

    #[test]
    fn widened_56k_differs_only_in_bit_8() {
        for c in 0..=255u8 {
            let w = from_h221_56k(c & 0xFE);
            assert_eq!(w & 0xFE, c & 0xFE);
            let err = (decode(w) as i32 - decode(c) as i32).abs();
            // At most one quantizer step of the segment.
            let seg = ((c ^ XOR_MASK) >> 4) & 7;
            let step = if seg <= 1 { 16 } else { 16 << (seg - 1) };
            assert!(err <= step, "{c:#04x}");
        }
    }
}
