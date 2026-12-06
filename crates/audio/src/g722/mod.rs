//! G.722 rate conversion between the H.320 audio modes and 64 kbit/s.
//!
//! G.722 has three modes (G.722 table 1). The encoder always produces
//! 8-bit codewords `IH1 IH2 IL1 IL2 IL3 IL4 IL5 IL6` (IH1 sent first). In
//! mode 2 (56 kbit/s) the last lower-band bit is dropped, in mode 3
//! (48 kbit/s) the last two. Inside H.221 the remaining audio bits sit in
//! bit positions 1 to 7 or 1 to 6 of each octet, so with the `h221`
//! crate's MSB-first numbering an audio octet is simply the G.722 codeword
//! with its low bits missing.
//!
//! Both decoders, at every rate, adapt their predictors and scale factors
//! from the top four lower-band bits only (the `IL >> 2` that feeds the
//! 4-bit inverse quantizer in G.722 section 3.6). So a 56 or 48 kbit/s
//! stream becomes a valid 64 kbit/s stream just by filling in the missing
//! bits: the far-end decoder stays in step with the Vision's encoder, and
//! only the reconstructed value differs. No decoding or re-encoding is
//! needed, so there is no tandem loss and no added delay.
//!
//! [`Encoder`] and [`Decoder`] (in [`codec`]) are a full G.722 codec,
//! bit-exact on the ITU Appendix II sequences, for when PCM is needed.
//! The rate conversion itself does not use them.
//!
//! The fill bits are chosen per codeword so that the 64 kbit/s decoder's
//! output level is as close as possible to what a mode 2 or mode 3
//! decoder would output (see [`fill_bits`]).
//!
//! The other direction, 64 kbit/s from the IP side towards the Vision, is
//! what G.722's own data insertion does: drop the low bits. The H.221
//! multiplexer already masks the octet to the audio positions, so
//! [`from_64k`] exists mainly for clarity and tests.
//!
//! The layout is confirmed by H.221 (03/2009) figure 5d (bits 1 to 8 are
//! H H L L L L L L, with the last one or two L positions not audio at 56 and
//! 48 kbit/s) and G.722 (1988) section 1.4.4 (IH1 is sent first).

pub mod codec;

pub use codec::{Decoder, Encoder};

/// G.722 mode, by the bit rate given to audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Rate {
    /// Mode 1, 64 kbit/s: all eight bits are audio.
    K64,
    /// Mode 2, 56 kbit/s: seven audio bits per octet.
    K56,
    /// Mode 3, 48 kbit/s: six audio bits per octet.
    K48,
}

impl Rate {
    /// Audio bits per octet (the `audio_bits` of an H.221 allocation).
    pub const fn audio_bits(self) -> u8 {
        match self {
            Rate::K64 => 8,
            Rate::K56 => 7,
            Rate::K48 => 6,
        }
    }

    /// Lower-band bits dropped by this mode.
    pub const fn dropped_bits(self) -> u8 {
        8 - self.audio_bits()
    }

    /// Mask of the audio bits in an octet.
    pub const fn mask(self) -> u8 {
        0xFFu8 << self.dropped_bits()
    }
}

// Inverse quantizer outputs for the lower band, indexed by the 4-, 5- and
// 6-bit lower-band codeword. These are G.722 tables 14, 17 and 18 scaled
// by 8 and signed, in the layout spandsp uses (public domain, from the
// CMU G.722 codec). Entries for unused codewords repeat a neighbour.
pub(crate) const QM4: [i32; 16] = [
    0, -20456, -12896, -8968, -6288, -4240, -2584, -1200, 20456, 12896, 8968, 6288, 4240, 2584,
    1200, 0,
];
pub(crate) const QM5: [i32; 32] = [
    -280, -280, -23352, -17560, -14120, -11664, -9752, -8184, -6864, -5712, -4696, -3784, -2960,
    -2208, -1520, -880, 23352, 17560, 14120, 11664, 9752, 8184, 6864, 5712, 4696, 3784, 2960, 2208,
    1520, 880, 280, -280,
];
pub(crate) const QM6: [i32; 64] = [
    -136, -136, -136, -136, -24808, -21904, -19008, -16704, -14984, -13512, -12280, -11192, -10232,
    -9360, -8576, -7856, -7192, -6576, -6000, -5456, -4944, -4464, -4008, -3576, -3168, -2776,
    -2400, -2032, -1688, -1360, -1040, -728, 24808, 21904, 19008, 16704, 14984, 13512, 12280,
    11192, 10232, 9360, 8576, 7856, 7192, 6576, 6000, 5456, 4944, 4464, 4008, 3576, 3168, 2776,
    2400, 2032, 1688, 1360, 1040, 728, 432, 136, -432, -136,
];

/// Picks, for every reduced lower-band codeword, the fill bits whose
/// 6-bit reconstruction is nearest the reduced-rate reconstruction. Ties
/// go to the smaller magnitude.
const fn build_fill(dropped: u8) -> [u8; 32] {
    let mut t = [0u8; 32];
    let n = 64usize >> dropped;
    let mut c = 0;
    while c < n {
        let target = if dropped == 1 { QM5[c] } else { QM4[c] };
        let mut best = 0u8;
        let mut best_err = i32::MAX;
        let mut best_mag = i32::MAX;
        let mut p = 0usize;
        while p < (1 << dropped) {
            let v = QM6[(c << dropped) | p];
            let err = (v - target).abs();
            let mag = v.abs();
            if err < best_err || (err == best_err && mag < best_mag) {
                best = p as u8;
                best_err = err;
                best_mag = mag;
            }
            p += 1;
        }
        t[c] = best;
        c += 1;
    }
    t
}

static FILL_K56: [u8; 32] = build_fill(1);
static FILL_K48: [u8; 32] = build_fill(2);

/// Fill bits for one reduced-rate octet, already shifted into place.
///
/// For 56 kbit/s the answer is always 1, the inner of the two candidate
/// levels. For 48 kbit/s the 4-bit level lies exactly between two of the
/// four candidates, and the inner one is used.
pub fn fill_bits(octet: u8, rate: Rate) -> u8 {
    let il = (octet & 0x3F) as usize;
    match rate {
        Rate::K64 => 0,
        Rate::K56 => FILL_K56[il >> 1],
        Rate::K48 => FILL_K48[il >> 2],
    }
}

/// Converts one octet at `rate` (audio bits MSB-aligned, the rest
/// ignored) to a 64 kbit/s G.722 codeword.
pub fn to_64k(octet: u8, rate: Rate) -> u8 {
    let audio = octet & rate.mask();
    audio | fill_bits(audio, rate)
}

/// Converts a buffer of reduced-rate octets to 64 kbit/s in place.
pub fn to_64k_in_place(octets: &mut [u8], rate: Rate) {
    for o in octets {
        *o = to_64k(*o, rate);
    }
}

/// Reduces a 64 kbit/s codeword to `rate` by dropping the low lower-band
/// bits, as G.722 data insertion does. The dropped bits come out as 0.
pub fn from_64k(octet: u8, rate: Rate) -> u8 {
    octet & rate.mask()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks() {
        assert_eq!(Rate::K64.mask(), 0xFF);
        assert_eq!(Rate::K56.mask(), 0xFE);
        assert_eq!(Rate::K48.mask(), 0xFC);
    }

    #[test]
    fn fill_tables() {
        // Every used 5-bit codeword picks the inner level.
        assert!(FILL_K56[2..30].iter().all(|&b| b == 1));
        // Codeword 1 of the 4-bit quantizer (the largest negative level):
        // QM4 = -20456 lies midway between QM6[5] = -21904 and
        // QM6[6] = -19008, and the inner one wins.
        assert_eq!(FILL_K48[1], 2);
        for c in 0..64u8 {
            assert_eq!(to_64k(c << 2, Rate::K64), c << 2);
        }
    }

    #[test]
    fn conversion_keeps_audio_bits() {
        for rate in [Rate::K56, Rate::K48] {
            for o in 0..=255u8 {
                let w = to_64k(o, rate);
                assert_eq!(from_64k(w, rate), o & rate.mask());
            }
        }
    }

    /// A test signal at 16 kHz: two tones and a sweep, speech-like level.
    fn test_signal(n: usize) -> Vec<i16> {
        (0..n)
            .map(|i| {
                let t = i as f64 / 16000.0;
                let s = 0.3 * (2.0 * std::f64::consts::PI * 300.0 * t).sin()
                    + 0.2 * (2.0 * std::f64::consts::PI * 1900.0 * t).sin()
                    + 0.1 * (2.0 * std::f64::consts::PI * (500.0 + 2000.0 * t) * t).sin();
                (s * 16000.0) as i16
            })
            .collect()
    }

    fn snr_db(reference: &[i16], test: &[i16]) -> f64 {
        let (mut s, mut n) = (0.0f64, 0.0f64);
        for (&a, &b) in reference.iter().zip(test) {
            let (a, b) = (a as f64, b as f64);
            s += a * a;
            n += (a - b) * (a - b);
        }
        10.0 * (s / n.max(1e-9)).log10()
    }

    /// Decoding the converted stream at 64 kbit/s must sound like decoding
    /// the original at the reduced rate. If the predictors fell out of
    /// step the two would diverge completely.
    #[test]
    fn converted_stream_tracks_reduced_rate_decoder() {
        let pcm = test_signal(32000);
        let mut full = vec![];
        Encoder::new().encode(&pcm, &mut full);
        let decode = |rate: Rate, octets: &[u8]| {
            let mut out = vec![];
            Decoder::new(rate).decode(octets, &mut out);
            out
        };
        let own = decode(Rate::K64, &full);
        eprintln!(
            "K64 round trip: {:.1} dB",
            snr_db(&pcm[..pcm.len() - 22], &own[22..])
        );
        for rate in [Rate::K56, Rate::K48] {
            let reduced: Vec<u8> = full.iter().map(|&o| from_64k(o, rate)).collect();
            let reference = decode(rate, &reduced);
            let converted: Vec<u8> = reduced.iter().map(|&o| to_64k(o, rate)).collect();
            let ours = decode(Rate::K64, &converted);
            let zero_fill = decode(Rate::K64, &reduced);

            let snr = snr_db(&reference, &ours);
            let snr_zero = snr_db(&reference, &zero_fill);
            let snr_input = snr_db(&pcm[..pcm.len() - 22], &ours[22..]);
            eprintln!(
                "{rate:?}: vs reduced-rate decoder {snr:.1} dB (zero fill {snr_zero:.1} dB), vs input {snr_input:.1} dB"
            );
            assert!(snr > 25.0, "{rate:?}: {snr:.1} dB");
            assert!(snr >= snr_zero, "{rate:?}: chosen fill worse than zeros");
        }
    }

    #[test]
    fn round_trip_at_64k() {
        let pcm = test_signal(16000);
        let mut octets = vec![];
        Encoder::new().encode(&pcm, &mut octets);
        let mut out = vec![];
        Decoder::new(Rate::K64).decode(&octets, &mut out);
        // The two QMFs together delay the signal by 22 samples.
        let snr = snr_db(&pcm[..pcm.len() - 22], &out[22..]);
        assert!(snr > 20.0, "{snr:.1} dB");
    }

    #[test]
    fn first_codeword_after_reset() {
        // G.722 Appendix II: the first code after reset for zero input in
        // T2R1 is IH = 3, IL = 58.
        assert_eq!(Encoder::new().encode_subbands(0, 0), 0xFA);
        assert_eq!(Encoder::new().encode_pair(0, 0), 0xFA);
    }
}
