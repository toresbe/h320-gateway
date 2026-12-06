//! A FIFO of bits, first bit = MSB of a byte.
//!
//! Video rates on this gateway are at most 128 kbit/s, so a simple queue of
//! one `bool` per bit is fast enough and keeps the framing code obvious.

use std::collections::VecDeque;

/// A first-in, first-out queue of bits.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BitBuf {
    bits: VecDeque<bool>,
}

impl BitBuf {
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a buffer from whole bytes, MSB first.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut b = Self::new();
        b.push_bytes(bytes);
        b
    }

    pub fn len(&self) -> usize {
        self.bits.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bits.is_empty()
    }

    pub fn clear(&mut self) {
        self.bits.clear();
    }

    pub fn push_bit(&mut self, bit: bool) {
        self.bits.push_back(bit);
    }

    /// Appends the low `n` bits of `value`, most significant first.
    pub fn push_bits(&mut self, value: u32, n: u32) {
        debug_assert!(n <= 32);
        for i in (0..n).rev() {
            self.push_bit((value >> i) & 1 == 1);
        }
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.push_bits(u32::from(b), 8);
        }
    }

    /// Moves every bit of `other` to the end of `self`.
    pub fn append(&mut self, other: &mut BitBuf) {
        self.bits.append(&mut other.bits);
    }

    pub fn pop_bit(&mut self) -> Option<bool> {
        self.bits.pop_front()
    }

    /// Removes up to `n` bits from the front and returns them.
    pub fn take(&mut self, n: usize) -> BitBuf {
        let n = n.min(self.len());
        let rest = self.bits.split_off(n);
        BitBuf {
            bits: std::mem::replace(&mut self.bits, rest),
        }
    }

    /// Drops `n` bits from the front.
    pub fn discard(&mut self, n: usize) {
        let n = n.min(self.len());
        self.bits.drain(..n);
    }

    /// Returns bit `i` counted from the front.
    pub fn get(&self, i: usize) -> Option<bool> {
        self.bits.get(i).copied()
    }

    /// Reads `n` (at most 32) bits starting at `start` as an integer.
    pub fn peek_bits(&self, start: usize, n: usize) -> Option<u32> {
        debug_assert!(n <= 32);
        if start + n > self.len() {
            return None;
        }
        Some((start..start + n).fold(0u32, |acc, i| (acc << 1) | u32::from(self.bits[i])))
    }

    pub fn iter(&self) -> impl Iterator<Item = bool> + '_ {
        self.bits.iter().copied()
    }

    /// Packs the bits into bytes, MSB first. The last byte is padded with
    /// zeros. Returns the bytes and the number of padding bits.
    pub fn to_bytes(&self) -> (Vec<u8>, u8) {
        let mut out = vec![0u8; self.len().div_ceil(8)];
        for (i, bit) in self.iter().enumerate() {
            if bit {
                out[i / 8] |= 0x80 >> (i % 8);
            }
        }
        let pad = ((8 - self.len() % 8) % 8) as u8;
        (out, pad)
    }
}

impl FromIterator<bool> for BitBuf {
    fn from_iter<I: IntoIterator<Item = bool>>(iter: I) -> Self {
        BitBuf {
            bits: iter.into_iter().collect(),
        }
    }
}

impl Extend<bool> for BitBuf {
    fn extend<I: IntoIterator<Item = bool>>(&mut self, iter: I) {
        self.bits.extend(iter);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_round_trip() {
        let b = BitBuf::from_bytes(&[0xA5, 0x0F]);
        assert_eq!(b.len(), 16);
        assert_eq!(b.peek_bits(0, 4), Some(0xA));
        assert_eq!(b.peek_bits(4, 8), Some(0x50));
        assert_eq!(b.to_bytes(), (vec![0xA5, 0x0F], 0));
    }

    #[test]
    fn partial_byte_is_padded() {
        let mut b = BitBuf::new();
        b.push_bits(0b101, 3);
        assert_eq!(b.to_bytes(), (vec![0b1010_0000], 5));
    }

    #[test]
    fn take_splits_front() {
        let mut b = BitBuf::from_bytes(&[0xF0]);
        let front = b.take(4);
        assert_eq!(front.peek_bits(0, 4), Some(0xF));
        assert_eq!(b.peek_bits(0, 4), Some(0x0));
    }
}
