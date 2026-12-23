//! Resampling between 8 and 16 kHz with a half-band filter.
//!
//! The filter is a 47-tap windowed sinc with its -6 dB point at 4 kHz: flat
//! to 3.4 kHz (the telephone band) and at least 55 dB down from 4.6 kHz.
//! Every other tap of a half-band filter is zero apart from the centre one,
//! so it costs 12 multiplications per 8 kHz sample. It delays audio by 23
//! samples at 16 kHz, 1.4 ms.

use std::sync::OnceLock;

/// Nonzero taps on one side of the centre, at distances 1, 3, 5...
const SIDE: usize = 12;
/// Longest distance from the centre tap.
const REACH: usize = 2 * SIDE - 1;

/// Zeroth-order modified Bessel function, for the Kaiser window.
fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term) = (1.0, 1.0);
    for k in 1..30 {
        term *= (x / 2.0 / f64::from(k)).powi(2);
        sum += term;
    }
    sum
}

/// The side taps. The centre tap is 0.5; all of them add up to 1.
fn taps() -> &'static [f32; SIDE] {
    static TAPS: OnceLock<[f32; SIDE]> = OnceLock::new();
    TAPS.get_or_init(|| {
        const BETA: f64 = 5.65;
        let mut h = [0f64; SIDE];
        for (j, h) in h.iter_mut().enumerate() {
            let k = (2 * j + 1) as f64;
            let sinc = (std::f64::consts::FRAC_PI_2 * k).sin() / (std::f64::consts::PI * k);
            let edge = k / (REACH + 1) as f64;
            *h = sinc * bessel_i0(BETA * (1.0 - edge * edge).sqrt()) / bessel_i0(BETA);
        }
        let scale = 0.25 / h.iter().sum::<f64>();
        h.map(|h| (h * scale) as f32)
    })
}

fn to_i16(x: f32) -> i16 {
    x.round() as i16 // saturates
}

/// 8 to 16 kHz.
#[derive(Debug, Clone)]
pub(crate) struct Up2 {
    /// The last input samples, oldest first.
    hist: [f32; 2 * SIDE],
}

impl Default for Up2 {
    fn default() -> Self {
        Up2 {
            hist: [0.0; 2 * SIDE],
        }
    }
}

impl Up2 {
    pub(crate) fn run(&mut self, input: &[i16]) -> Vec<i16> {
        let h = taps();
        let mut out = Vec::with_capacity(input.len() * 2);
        for &x in input {
            self.hist.copy_within(1.., 0);
            self.hist[2 * SIDE - 1] = f32::from(x);
            // An input sample passes unchanged; the one between it and the
            // next is interpolated.
            out.push(self.hist[SIDE - 1] as i16);
            let between: f32 = (0..SIDE)
                .map(|j| h[j] * (self.hist[SIDE - 1 - j] + self.hist[SIDE + j]))
                .sum();
            out.push(to_i16(2.0 * between));
        }
        out
    }
}

/// 16 to 8 kHz.
#[derive(Debug, Clone)]
pub(crate) struct Down2 {
    hist: [f32; 2 * REACH + 1],
}

impl Default for Down2 {
    fn default() -> Self {
        Down2 {
            hist: [0.0; 2 * REACH + 1],
        }
    }
}

impl Down2 {
    /// Takes an even number of samples.
    pub(crate) fn run(&mut self, input: &[i16]) -> Vec<i16> {
        let h = taps();
        input
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                self.hist.copy_within(2.., 0);
                self.hist[2 * REACH - 1] = f32::from(pair[0]);
                self.hist[2 * REACH] = f32::from(pair[1]);
                let sides: f32 = (0..SIDE)
                    .map(|j| {
                        let k = 2 * j + 1;
                        h[j] * (self.hist[REACH - k] + self.hist[REACH + k])
                    })
                    .sum();
                to_i16(0.5 * self.hist[REACH] + sides)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AMPLITUDE: f64 = 10_000.0;

    fn tone(freq: f64, rate: f64) -> Vec<i16> {
        (0..(rate / 5.0) as usize)
            .map(|i| (AMPLITUDE * (std::f64::consts::TAU * freq * i as f64 / rate).sin()) as i16)
            .collect()
    }

    /// Level of `freq` in `pcm`, in dB relative to [`AMPLITUDE`], leaving
    /// out the start.
    fn level(pcm: &[i16], freq: f64, rate: f64) -> f64 {
        let pcm = &pcm[pcm.len() / 2..];
        let (mut s, mut c) = (0.0, 0.0);
        for (i, &x) in pcm.iter().enumerate() {
            let w = std::f64::consts::TAU * freq * i as f64 / rate;
            s += f64::from(x) * w.sin();
            c += f64::from(x) * w.cos();
        }
        let a = 2.0 * (s * s + c * c).sqrt() / pcm.len() as f64;
        20.0 * (a / AMPLITUDE).max(1e-9).log10()
    }

    #[test]
    fn speech_band_is_flat_and_images_are_gone() {
        for f in [100.0, 300.0, 1000.0, 2000.0, 3000.0, 3400.0] {
            let up = Up2::default().run(&tone(f, 8000.0));
            assert!(level(&up, f, 16000.0).abs() < 0.1, "up {f}");
            assert!(level(&up, 8000.0 - f, 16000.0) < -55.0, "image of {f}");
            let down = Down2::default().run(&tone(f, 16000.0));
            assert!(level(&down, f, 8000.0).abs() < 0.1, "down {f}");
        }
    }

    #[test]
    fn nothing_above_4_khz_aliases_down() {
        for f in [4600.0, 5000.0, 6000.0, 7000.0] {
            let down = Down2::default().run(&tone(f, 16000.0));
            let alias = level(&down, 8000.0 - f, 8000.0);
            assert!(alias < -55.0, "{f} Hz aliases at {alias} dB");
        }
    }

    #[test]
    fn blocks_join_seamlessly() {
        let x = tone(1234.0, 16000.0);
        let whole = Down2::default().run(&x);
        let mut d = Down2::default();
        let parts: Vec<i16> = x.chunks(160).flat_map(|c| d.run(c)).collect();
        assert_eq!(whole, parts);
        let up = Up2::default().run(&whole);
        let mut u = Up2::default();
        let parts: Vec<i16> = whole.chunks(80).flat_map(|c| u.run(c)).collect();
        assert_eq!(up, parts);
    }
}
