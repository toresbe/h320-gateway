//! G.711 A-law, used by the test tool to send and check a tone.
//!
//! The ISDN side carries A-law natively, so the audio crate will own the
//! real conversion paths; this is the plain ITU-T G.711 table logic.

/// Encode one 16-bit linear PCM sample to A-law.
pub fn encode(sample: i16) -> u8 {
    let mut pcm = sample as i32 >> 3; // 13-bit magnitude
    let mask = if pcm >= 0 {
        0xd5
    } else {
        pcm = -pcm - 1;
        0x55
    };
    let pcm = pcm.min(0x0fff);
    let seg: i32 = (0..8).find(|s| pcm < (0x20 << s)).unwrap_or(7);
    let aval = if seg < 2 { pcm >> 1 } else { pcm >> seg } & 0x0f;
    ((seg << 4) as u8 | aval as u8) ^ mask
}

/// Decode one A-law octet to 16-bit linear PCM.
pub fn decode(a: u8) -> i16 {
    let a = a ^ 0x55;
    let seg = ((a & 0x70) >> 4) as i32;
    let mut t = ((a & 0x0f) as i32) << 4;
    t = match seg {
        0 => t + 8,
        1 => t + 0x108,
        _ => (t + 0x108) << (seg - 1),
    };
    (if a & 0x80 != 0 { t } else { -t }) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_values() {
        // Silence encodes to 0xd5 (positive zero) in G.711 A-law.
        assert_eq!(encode(0), 0xd5);
        assert_eq!(decode(0xd5), 8);
        assert_eq!(encode(i16::MAX), 0xaa);
        assert_eq!(encode(i16::MIN), 0x2a);
    }

    #[test]
    fn round_trip_is_close() {
        for s in (-32768i32..32767).step_by(97) {
            let d = decode(encode(s as i16)) as i32;
            let tol = (s.abs() / 16).max(16);
            assert!((d - s).abs() <= tol, "{s} -> {d}");
        }
    }
}
