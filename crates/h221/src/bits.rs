//! Bit helpers using H.221 numbering (bit 1 = MSB, sent first).

/// Octets in one H.221 frame (10 ms at 64 kbit/s).
pub const OCTETS_PER_FRAME: usize = 80;

/// One H.221 frame.
pub type Frame = [u8; OCTETS_PER_FRAME];

/// Returns bit `bit` (1..=8) of `octet`.
#[inline]
pub fn get_bit(octet: u8, bit: u8) -> bool {
    debug_assert!((1..=8).contains(&bit));
    (octet >> (8 - bit)) & 1 == 1
}

/// Sets bit `bit` (1..=8) of `octet`.
#[inline]
pub fn set_bit(octet: &mut u8, bit: u8, value: bool) {
    debug_assert!((1..=8).contains(&bit));
    let mask = 1u8 << (8 - bit);
    if value {
        *octet |= mask;
    } else {
        *octet &= !mask;
    }
}

/// Service channel bit `k` (1..=80), which is bit 8 of octet `k`.
#[inline]
pub fn sc_bit(frame: &Frame, k: usize) -> bool {
    get_bit(frame[k - 1], 8)
}

/// Sets service channel bit `k` (1..=80).
#[inline]
pub fn set_sc_bit(frame: &mut Frame, k: usize, value: bool) {
    set_bit(&mut frame[k - 1], 8, value);
}

/// Appends bits to a byte buffer, MSB first.
#[derive(Debug, Default, Clone)]
pub struct BitWriter {
    bytes: Vec<u8>,
    nbits: usize,
}

impl BitWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bit: bool) {
        if self.nbits % 8 == 0 {
            self.bytes.push(0);
        }
        if bit {
            let last = self.bytes.last_mut().expect("pushed above");
            *last |= 0x80 >> (self.nbits % 8);
        }
        self.nbits += 1;
    }

    /// Number of bits written.
    pub fn len(&self) -> usize {
        self.nbits
    }

    pub fn is_empty(&self) -> bool {
        self.nbits == 0
    }

    /// The bytes written so far. The last byte is zero-padded.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

/// Reads bits from a byte slice, MSB first.
#[derive(Debug, Clone)]
pub struct BitReader<'a> {
    bytes: &'a [u8],
    pos: usize,
    limit: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            limit: bytes.len() * 8,
        }
    }

    /// Reads at most `nbits` bits from `bytes`.
    pub fn with_len(bytes: &'a [u8], nbits: usize) -> Self {
        Self {
            bytes,
            pos: 0,
            limit: nbits.min(bytes.len() * 8),
        }
    }

    pub fn remaining(&self) -> usize {
        self.limit - self.pos
    }
}

impl Iterator for BitReader<'_> {
    type Item = bool;

    fn next(&mut self) -> Option<bool> {
        if self.pos >= self.limit {
            return None;
        }
        let bit = (self.bytes[self.pos / 8] >> (7 - self.pos % 8)) & 1 == 1;
        self.pos += 1;
        Some(bit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bit_numbering_is_msb_first() {
        assert!(get_bit(0x80, 1));
        assert!(get_bit(0x01, 8));
        let mut o = 0;
        set_bit(&mut o, 8, true);
        assert_eq!(o, 1);
        set_bit(&mut o, 1, true);
        assert_eq!(o, 0x81);
        set_bit(&mut o, 8, false);
        assert_eq!(o, 0x80);
    }

    #[test]
    fn bit_writer_reader_roundtrip() {
        let pattern = [
            true, false, true, true, false, false, true, false, true, true,
        ];
        let mut w = BitWriter::new();
        pattern.iter().for_each(|&b| w.push(b));
        assert_eq!(w.len(), 10);
        let r: Vec<bool> = BitReader::with_len(w.as_bytes(), w.len()).collect();
        assert_eq!(r, pattern);
    }
}
