//! Splits frames into audio and video bits, and puts them back.
//!
//! Audio occupies the first `audio_bits` bit positions (sub-channels) of
//! every octet of the initial channel: 2 for G.728 (16 kbit/s), 6 for
//! G.722 at 48 kbit/s, 7 for G.711 or G.722 at 56 kbit/s. Video takes the
//! remaining capacity: the other sub-channels of the initial channel, bit 8
//! of octets 17 (25 with ECS) to 80, and in each additional channel
//! everything but SC bits 1-16.
//!
//! SPEC-CHECK: the order in which video bits are taken from the octets and
//! channels (tables 19-21 of ETS 300 144) is not yet confirmed. This module
//! assumes octet by octet, channel by channel within each 125 µs octet time,
//! bit positions in ascending order. It also assumes the initial channel
//! carries video when audio leaves room (see `video_in_initial`).

use crate::bits::{get_bit, set_bit, BitWriter, Frame, OCTETS_PER_FRAME};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Allocation {
    /// Audio bit positions per octet of the initial channel (0..=7).
    pub audio_bits: u8,
    /// Video present.
    pub video: bool,
    /// Whether video also uses the free capacity of the initial channel.
    pub video_in_initial: bool,
    /// ECS present (SC bits 17-24 of the initial channel).
    pub ecs: bool,
    /// Number of B-channels (1 or 2 for BRI).
    pub channels: usize,
}

impl Allocation {
    /// Audio only, one B-channel.
    pub fn audio_only(audio_bits: u8) -> Self {
        Self {
            audio_bits,
            video: false,
            video_in_initial: true,
            ecs: false,
            channels: 1,
        }
    }

    /// Audio and video over `channels` B-channels.
    pub fn audio_video(audio_bits: u8, channels: usize) -> Self {
        Self {
            audio_bits,
            video: true,
            video_in_initial: true,
            ecs: false,
            channels,
        }
    }

    fn is_video_bit(&self, ch: usize, octet: usize, bit: u8) -> bool {
        if !self.video {
            return false;
        }
        if ch == 0 && !self.video_in_initial {
            return false;
        }
        if bit == 8 {
            let reserved = if ch == 0 && self.ecs { 24 } else { 16 };
            octet >= reserved
        } else if ch == 0 {
            bit > self.audio_bits
        } else {
            true
        }
    }

    fn for_each_video_bit(&self, mut f: impl FnMut(usize, usize, u8)) {
        for octet in 0..OCTETS_PER_FRAME {
            for ch in 0..self.channels {
                for bit in 1..=8 {
                    if self.is_video_bit(ch, octet, bit) {
                        f(ch, octet, bit);
                    }
                }
            }
        }
    }

    /// Video bits per frame time (10 ms) over all channels.
    pub fn video_bits_per_frame(&self) -> usize {
        let mut n = 0;
        self.for_each_video_bit(|_, _, _| n += 1);
        n
    }

    /// Video bit rate in bit/s.
    pub fn video_rate(&self) -> usize {
        self.video_bits_per_frame() * 100
    }

    /// Splits one time-aligned frame set (one frame per channel, in channel
    /// order) into audio octets and video bits. Audio octets hold the audio
    /// bits MSB-aligned, the rest zero.
    pub fn demux(
        &self,
        frames: &[Frame],
        audio: &mut [u8; OCTETS_PER_FRAME],
        video: &mut BitWriter,
    ) {
        assert_eq!(frames.len(), self.channels);
        let mask = audio_mask(self.audio_bits);
        for (a, &o) in audio.iter_mut().zip(frames[0].iter()) {
            *a = o & mask;
        }
        self.for_each_video_bit(|ch, octet, bit| video.push(get_bit(frames[ch][octet], bit)));
    }

    /// Fills one frame set with audio and video. Missing video bits are sent
    /// as 1 (H.261 fill is handled a layer up). SC bits 1-16 are left for
    /// the [`crate::Transmitter`]. Returns the number of video bits taken.
    pub fn mux(
        &self,
        audio: &[u8; OCTETS_PER_FRAME],
        video: &mut impl Iterator<Item = bool>,
        frames: &mut [Frame],
    ) -> usize {
        assert_eq!(frames.len(), self.channels);
        let mask = audio_mask(self.audio_bits);
        for (o, &a) in frames[0].iter_mut().zip(audio.iter()) {
            *o = (*o & !mask) | (a & mask);
        }
        let mut taken = 0;
        self.for_each_video_bit(|ch, octet, bit| {
            let b = match video.next() {
                Some(b) => {
                    taken += 1;
                    b
                }
                None => true,
            };
            set_bit(&mut frames[ch][octet], bit, b);
        });
        taken
    }
}

fn audio_mask(bits: u8) -> u8 {
    assert!(bits <= 7, "audio cannot use the service channel bit");
    !(0xFFu8 >> bits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_rates_match_h221_arithmetic() {
        // 1B, G.728: 64 - 16 (audio) - 1.6 (FAS + BAS) = 46.4 kbit/s.
        assert_eq!(Allocation::audio_video(2, 1).video_rate(), 46_400);
        // 2B, 56 kbit/s audio: 124.8 - 56 = 68.8 kbit/s (ETS 300 144).
        assert_eq!(Allocation::audio_video(7, 2).video_rate(), 68_800);
        // 2B, G.728: 124.8 - 16 = 108.8 kbit/s.
        assert_eq!(Allocation::audio_video(2, 2).video_rate(), 108_800);
    }

    #[test]
    fn mux_demux_roundtrip() {
        let alloc = Allocation::audio_video(2, 2);
        let audio: [u8; 80] = std::array::from_fn(|i| (i as u8).wrapping_mul(37) & 0xC0);
        let video: Vec<bool> = (0..alloc.video_bits_per_frame())
            .map(|i| (i * 7) % 3 == 0)
            .collect();
        let mut frames = [[0u8; 80]; 2];
        assert_eq!(
            alloc.mux(&audio, &mut video.iter().copied(), &mut frames),
            video.len()
        );
        let mut a2 = [0u8; 80];
        let mut v2 = BitWriter::new();
        alloc.demux(&frames, &mut a2, &mut v2);
        assert_eq!(a2, audio);
        let got: Vec<bool> = crate::bits::BitReader::with_len(v2.as_bytes(), v2.len()).collect();
        assert_eq!(got, video);
    }
}
