//! G.728 (LD-CELP, 16 kbit/s) and its place in the H.221 frame.
//!
//! The codec itself comes from the `oxideav-g728` crate (MIT, pure Rust),
//! using its Annex G fixed-point coder. Upstream reports it bit-exact
//! against the ITU-T G.728 Appendix I test vectors; those vectors are not
//! public, so this crate checks only round-trip behaviour.
//! SPEC-CHECK: run the ITU vectors through [`Encoder`] and [`Decoder`]
//! (see `tests/itu_vectors.rs`).
//!
//! G.728 codes 5 samples (0.625 ms at 8 kHz) into one 10-bit codeword.
//! In H.320 it takes 2 bits of every octet (bit positions 1 and 2, H.221
//! audio "G.728 at 16 kbit/s"), so one 80-octet H.221 frame carries
//! exactly 16 codewords, i.e. 80 samples or 10 ms. [`H221Unpacker`] and
//! [`H221Packer`] convert between those 2-bit slices and codewords, and
//! [`decode_frame`] / [`encode_frame`] do a whole frame at a time.
//!
//! SPEC-CHECK: three framing details are assumed, not yet confirmed:
//! - codeword bits are sent MSB first, bit 1 of an octet before bit 2;
//! - the 10-bit codeword is the 7-bit shape index followed by the 3-bit
//!   gain index (G.728 section 5.11 and the test-vector layout);
//! - codewords start at the first octet of each H.221 frame. If the
//!   Vision puts them elsewhere, set the offset with
//!   [`H221Unpacker::with_offset`].

pub use oxideav_g728;
use oxideav_g728::{DecoderFixed, EncoderFixed};

/// Samples per G.728 vector.
pub const VECTOR_LEN: usize = 5;
/// Bits per G.728 codeword.
pub const CODEWORD_BITS: u32 = 10;
/// G.728 bits carried in each H.221 audio octet.
pub const BITS_PER_OCTET: u8 = 2;
/// Octets of H.221 audio per codeword.
pub const OCTETS_PER_CODEWORD: usize = (CODEWORD_BITS / BITS_PER_OCTET as u32) as usize;
/// Codewords per H.221 frame (80 octets).
pub const CODEWORDS_PER_FRAME: usize = 80 / OCTETS_PER_CODEWORD;
/// Samples per H.221 frame time (10 ms at 8 kHz).
pub const SAMPLES_PER_FRAME: usize = CODEWORDS_PER_FRAME * VECTOR_LEN;

/// G.728 encoder for 16-bit linear samples at 8 kHz.
#[derive(Clone)]
pub struct Encoder {
    inner: EncoderFixed,
}

impl Default for Encoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Encoder {
    pub fn new() -> Self {
        Self {
            inner: EncoderFixed::new(),
        }
    }

    /// Encodes one vector of 5 samples into a 10-bit codeword.
    pub fn encode_vector(&mut self, samples: &[i16; VECTOR_LEN]) -> u16 {
        // Annex G takes Q2 input in [-16384, 16383]: 16-bit linear >> 1
        // (G.728 section G.3.1).
        let s = samples.map(|x| x >> 1);
        self.inner.encode_vector(&s)
    }

    /// Encodes whole vectors. `samples.len()` must be a multiple of 5.
    pub fn encode(&mut self, samples: &[i16], codewords: &mut Vec<u16>) {
        assert!(
            samples.len().is_multiple_of(VECTOR_LEN),
            "partial G.728 vector"
        );
        for v in samples.as_chunks::<VECTOR_LEN>().0 {
            codewords.push(self.encode_vector(v));
        }
    }
}

/// G.728 decoder producing 16-bit linear samples at 8 kHz.
#[derive(Clone)]
pub struct Decoder {
    inner: DecoderFixed,
    postfilter: bool,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    /// A decoder with the adaptive postfilter on, as G.728 recommends for
    /// listening.
    pub fn new() -> Self {
        Self {
            inner: DecoderFixed::new(),
            postfilter: true,
        }
    }

    /// A decoder that outputs the unfiltered quantized speech. Use this
    /// when the output is coded again (tandem), where the postfilter's
    /// colouring would add up.
    pub fn without_postfilter() -> Self {
        Self {
            inner: DecoderFixed::new(),
            postfilter: false,
        }
    }

    /// Decodes one 10-bit codeword into 5 samples.
    pub fn decode_vector(&mut self, codeword: u16) -> [i16; VECTOR_LEN] {
        let spf = self.inner.decode_vector(codeword & 0x3FF);
        if self.postfilter {
            // Postfiltered output is Q2; 16-bit linear is twice that.
            spf.map(|v| (v * 2).clamp(i16::MIN as i32, i16::MAX as i32) as i16)
        } else {
            let (st, nls) = self.inner.last_st();
            st.map(|v| st_to_pcm16(v, nls))
        }
    }

    /// Decodes codewords, appending 5 samples per codeword.
    pub fn decode(&mut self, codewords: &[u16], samples: &mut Vec<i16>) {
        for &c in codewords {
            samples.extend_from_slice(&self.decode_vector(c));
        }
    }
}

/// Block-floating quantized speech to 16-bit linear (sample = st *
/// 2^(3 - nls), rounded by adding half, G.728 section G.1.3.1).
fn st_to_pcm16(st: i16, nls: i32) -> i16 {
    let v = i64::from(st);
    let sh = nls - 3;
    let w = if sh <= 0 {
        v << (-sh)
    } else {
        (v + (1 << (sh - 1))) >> sh
    };
    w.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16
}

/// Collects codewords from H.221 audio octets (G.728 in bits 1 and 2,
/// MSB-aligned as `h221::Allocation::demux` delivers them).
#[derive(Debug, Clone, Default)]
pub struct H221Unpacker {
    acc: u16,
    bits: u32,
    skip: usize,
}

impl H221Unpacker {
    pub fn new() -> Self {
        Self::default()
    }

    /// The first `offset` octets fed are the tail of a codeword already
    /// in flight, and are dropped.
    pub fn with_offset(offset: usize) -> Self {
        Self {
            skip: offset % OCTETS_PER_CODEWORD,
            ..Self::default()
        }
    }

    /// Feeds one audio octet; returns a codeword when one completes.
    pub fn push(&mut self, octet: u8) -> Option<u16> {
        if self.skip > 0 {
            self.skip -= 1;
            return None;
        }
        self.acc = (self.acc << 2) | u16::from(octet >> 6);
        self.bits += 2;
        if self.bits == CODEWORD_BITS {
            let c = self.acc & 0x3FF;
            self.acc = 0;
            self.bits = 0;
            Some(c)
        } else {
            None
        }
    }

    /// Feeds a run of octets, appending completed codewords.
    pub fn push_all(&mut self, octets: &[u8], out: &mut Vec<u16>) {
        out.extend(octets.iter().filter_map(|&o| self.push(o)));
    }
}

/// Spreads codewords over H.221 audio octets, 2 bits per octet in bit
/// positions 1 and 2. The other bits of each octet are 0, ready for
/// `h221::Allocation::mux`.
#[derive(Debug, Clone, Copy, Default)]
pub struct H221Packer;

impl H221Packer {
    /// The 5 audio octets of one codeword.
    pub fn pack(codeword: u16) -> [u8; OCTETS_PER_CODEWORD] {
        std::array::from_fn(|i| {
            let shift = CODEWORD_BITS - 2 * (i as u32 + 1);
            (((codeword >> shift) & 0x3) as u8) << 6
        })
    }
}

/// Decodes the G.728 audio of one H.221 frame (80 audio octets) into
/// 10 ms of samples, assuming codewords are aligned to the frame.
pub fn decode_frame(dec: &mut Decoder, audio: &[u8; 80]) -> [i16; SAMPLES_PER_FRAME] {
    let mut out = [0i16; SAMPLES_PER_FRAME];
    for (i, chunk) in audio
        .as_chunks::<OCTETS_PER_CODEWORD>()
        .0
        .iter()
        .enumerate()
    {
        let c = chunk
            .iter()
            .fold(0u16, |acc, &o| (acc << 2) | u16::from(o >> 6));
        out[i * VECTOR_LEN..][..VECTOR_LEN].copy_from_slice(&dec.decode_vector(c));
    }
    out
}

/// Encodes 10 ms of samples into the audio octets of one H.221 frame.
pub fn encode_frame(enc: &mut Encoder, samples: &[i16; SAMPLES_PER_FRAME]) -> [u8; 80] {
    let mut out = [0u8; 80];
    for (i, v) in samples.as_chunks::<VECTOR_LEN>().0.iter().enumerate() {
        let c = enc.encode_vector(v);
        out[i * OCTETS_PER_CODEWORD..][..OCTETS_PER_CODEWORD].copy_from_slice(&H221Packer::pack(c));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_arithmetic() {
        assert_eq!(OCTETS_PER_CODEWORD, 5);
        assert_eq!(CODEWORDS_PER_FRAME, 16);
        assert_eq!(SAMPLES_PER_FRAME, 80);
    }

    #[test]
    fn pack_unpack_roundtrip() {
        let words: Vec<u16> = (0..200u16)
            .map(|i| (i.wrapping_mul(389) + 17) & 0x3FF)
            .collect();
        let octets: Vec<u8> = words.iter().flat_map(|&w| H221Packer::pack(w)).collect();
        assert!(octets.iter().all(|o| o & 0x3F == 0));
        let mut u = H221Unpacker::new();
        let mut got = vec![];
        // Other audio-position bits must be ignored.
        let noisy: Vec<u8> = octets.iter().map(|o| o | 0x2A).collect();
        u.push_all(&noisy, &mut got);
        assert_eq!(got, words);
    }

    #[test]
    fn pack_is_msb_first() {
        assert_eq!(
            H221Packer::pack(0b10_01_11_00_10),
            [0x80, 0x40, 0xC0, 0x00, 0x80]
        );
    }

    #[test]
    fn unpacker_offset_skips_partial_codeword() {
        let words = [0x155u16, 0x2AA, 0x3FF, 0x001];
        let octets: Vec<u8> = words.iter().flat_map(|&w| H221Packer::pack(w)).collect();
        for off in 1..5 {
            let mut u = H221Unpacker::with_offset(off);
            let mut got = vec![];
            u.push_all(&octets[5 - off..], &mut got);
            assert_eq!(got, &words[1..], "offset {off}");
        }
    }

    /// A synthetic vowel at 8 kHz: a 120 Hz pulse train through three
    /// formant resonators.
    fn vowel(n: usize) -> Vec<i16> {
        let fs = 8000.0f64;
        let mut x: Vec<f64> = (0..n)
            .map(|i| if i % 67 == 0 { 1.0 } else { 0.0 })
            .collect();
        for (f, bw) in [(700.0, 130.0), (1220.0, 70.0), (2600.0, 160.0)] {
            let r = (-std::f64::consts::PI * bw / fs).exp();
            let th = 2.0 * std::f64::consts::PI * f / fs;
            let (a1, a2) = (2.0 * r * th.cos(), -r * r);
            let (mut y1, mut y2) = (0.0, 0.0);
            for v in x.iter_mut() {
                let y = *v + a1 * y1 + a2 * y2;
                y2 = y1;
                y1 = y;
                *v = y;
            }
        }
        let m = x.iter().fold(0.0f64, |a, &b| a.max(b.abs()));
        x.iter().map(|v| (v / m * 12000.0) as i16).collect()
    }

    fn snr_db(a: &[i16], b: &[i16]) -> f64 {
        let (mut s, mut n) = (0.0f64, 0.0f64);
        for (&x, &y) in a.iter().zip(b) {
            s += f64::from(x).powi(2);
            n += (f64::from(x) - f64::from(y)).powi(2);
        }
        10.0 * (s / n).log10()
    }

    #[test]
    fn roundtrip_through_h221_frames() {
        let pcm = vowel(8000);
        let mut enc = Encoder::new();
        let mut dec = Decoder::without_postfilter();
        let mut out = vec![];
        for f in pcm.as_chunks::<SAMPLES_PER_FRAME>().0 {
            let audio = encode_frame(&mut enc, f);
            out.extend_from_slice(&decode_frame(&mut dec, &audio));
        }
        // Skip the first 250 ms while the backward adaptation settles.
        let snr = snr_db(&pcm[2000..], &out[2000..]);
        eprintln!("G.728 round trip, no postfilter: {snr:.1} dB");
        assert!(snr > 10.0, "{snr:.1} dB");
    }

    #[test]
    fn postfiltered_decoder_tracks_input() {
        let pcm = vowel(8000);
        let mut enc = Encoder::new();
        let mut codewords = vec![];
        enc.encode(&pcm, &mut codewords);
        let mut out = vec![];
        Decoder::new().decode(&codewords, &mut out);
        let snr = snr_db(&pcm[2000..], &out[2000..]);
        eprintln!("G.728 round trip, postfilter: {snr:.1} dB");
        assert!(snr > 8.0, "{snr:.1} dB");
    }

    #[test]
    fn silence_stays_quiet() {
        let mut enc = Encoder::new();
        let mut dec = Decoder::new();
        for _ in 0..400 {
            let c = enc.encode_vector(&[0; 5]);
            let y = dec.decode_vector(c);
            assert!(y.iter().all(|&s| s.abs() < 64), "{y:?}");
        }
    }
}
