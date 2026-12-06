//! The BCH(511,493) code of H.261 clause 5.4.
//!
//! Generator polynomial (H.261 5.4.2):
//!
//! g(x) = (x^9 + x^4 + 1)(x^9 + x^6 + x^4 + x^3 + 1)
//!      = x^18 + x^15 + x^12 + x^10 + x^8 + x^7 + x^6 + x^3 + 1
//!
//! A codeword is 493 information bits (the fill indicator and 492 data bits)
//! followed by 18 parity bits. The first bit sent is the coefficient of
//! x^510. The code corrects any two bit errors in the 511 bits.
//!
//! Decoding uses the textbook double-error-correcting BCH decoder over
//! GF(2^9), with alpha a root of x^9 + x^4 + 1. The tests check that alpha
//! and alpha^3 are roots of g(x), which is what the decoder relies on.

/// Information bits per codeword.
pub const K: usize = 493;
/// Parity bits per codeword.
pub const PARITY_BITS: usize = 18;
/// Bits per codeword.
pub const N: usize = K + PARITY_BITS;

/// g(x) without its x^18 term.
const G_LOW: u32 =
    (1 << 15) | (1 << 12) | (1 << 10) | (1 << 8) | (1 << 7) | (1 << 6) | (1 << 3) | 1;
const PARITY_MASK: u32 = (1 << PARITY_BITS) - 1;

/// Computes the 18 parity bits for 493 information bits. Bit 17 of the
/// result is sent first.
pub fn parity(info: &[bool]) -> u32 {
    assert_eq!(info.len(), K);
    let mut reg = 0u32;
    for &d in info {
        let feedback = d ^ ((reg >> (PARITY_BITS - 1)) & 1 == 1);
        reg = (reg << 1) & PARITY_MASK;
        if feedback {
            reg ^= G_LOW;
        }
    }
    reg
}

/// Writes the parity of `cw[..K]` into `cw[K..]`.
pub fn encode(cw: &mut [bool; N]) {
    let p = parity(&cw[..K]);
    for (i, bit) in cw[K..].iter_mut().enumerate() {
        *bit = (p >> (PARITY_BITS - 1 - i)) & 1 == 1;
    }
}

/// True if `cw` is a valid codeword.
pub fn is_valid(cw: &[bool; N]) -> bool {
    received_parity(cw) == parity(&cw[..K])
}

fn received_parity(cw: &[bool; N]) -> u32 {
    cw[K..].iter().fold(0, |acc, &b| (acc << 1) | u32::from(b))
}

/// The codeword had more errors than the code can correct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Uncorrectable;

/// Corrects up to two bit errors in place. Returns how many bits were
/// flipped (0, 1 or 2).
pub fn correct(cw: &mut [bool; N]) -> Result<usize, Uncorrectable> {
    if is_valid(cw) {
        return Ok(0);
    }
    let gf = Gf::get();
    // Syndromes S1 = r(alpha), S3 = r(alpha^3). Index i holds x^(N-1-i).
    let (mut s1, mut s3) = (0u16, 0u16);
    for (i, &bit) in cw.iter().enumerate() {
        if bit {
            let deg = N - 1 - i;
            s1 ^= gf.alpha_pow(deg);
            s3 ^= gf.alpha_pow(3 * deg);
        }
    }
    if s1 == 0 {
        // A single or double error always gives S1 != 0.
        return Err(Uncorrectable);
    }
    let s1_cubed = gf.mul(gf.mul(s1, s1), s1);
    if s3 == s1_cubed {
        let deg = gf.log(s1);
        cw[N - 1 - deg] ^= true;
        return Ok(1);
    }
    // Error locator 1 + s1 x + sigma2 x^2, roots at x = alpha^-deg.
    let sigma2 = gf.div(s3 ^ s1_cubed, s1);
    let mut roots = [0usize; 2];
    let mut found = 0;
    for deg in 0..N {
        let x = gf.alpha_pow((N - deg) % N); // alpha^-deg; the group order is N
        let v = 1 ^ gf.mul(s1, x) ^ gf.mul(sigma2, gf.mul(x, x));
        if v == 0 {
            if found == 2 {
                return Err(Uncorrectable);
            }
            roots[found] = deg;
            found += 1;
        }
    }
    if found != 2 {
        return Err(Uncorrectable);
    }
    for deg in roots {
        cw[N - 1 - deg] ^= true;
    }
    if is_valid(cw) {
        Ok(2)
    } else {
        // Unreachable for a correct decoder; undo rather than make it worse.
        for deg in roots {
            cw[N - 1 - deg] ^= true;
        }
        Err(Uncorrectable)
    }
}

/// GF(2^9) arithmetic with the primitive polynomial x^9 + x^4 + 1.
struct Gf {
    exp: [u16; N],
    log: [u16; N + 1],
}

impl Gf {
    fn get() -> &'static Gf {
        static GF: std::sync::OnceLock<Gf> = std::sync::OnceLock::new();
        GF.get_or_init(|| {
            let mut exp = [0u16; N];
            let mut log = [0u16; N + 1];
            let mut v: u16 = 1;
            for (i, e) in exp.iter_mut().enumerate() {
                *e = v;
                log[v as usize] = i as u16;
                v <<= 1;
                if v & 0x200 != 0 {
                    v ^= 0x211;
                }
            }
            Gf { exp, log }
        })
    }

    fn alpha_pow(&self, k: usize) -> u16 {
        self.exp[k % N]
    }

    fn log(&self, v: u16) -> usize {
        debug_assert!(v != 0);
        self.log[v as usize] as usize
    }

    fn mul(&self, a: u16, b: u16) -> u16 {
        if a == 0 || b == 0 {
            0
        } else {
            self.alpha_pow(self.log(a) + self.log(b))
        }
    }

    fn div(&self, a: u16, b: u16) -> u16 {
        debug_assert!(b != 0);
        if a == 0 {
            0
        } else {
            self.alpha_pow(self.log(a) + N - self.log(b))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Small deterministic PRNG so tests need no dependencies.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }

    fn random_codeword(rng: &mut Lcg) -> [bool; N] {
        let mut cw = [false; N];
        for b in cw[..K].iter_mut() {
            *b = rng.next() & 1 == 1;
        }
        encode(&mut cw);
        cw
    }

    #[test]
    fn generator_has_roots_alpha_and_alpha3() {
        let gf = Gf::get();
        let g = (1u32 << 18) | G_LOW;
        for root_pow in [1usize, 3] {
            let mut acc = 0u16;
            for deg in 0..=18 {
                if (g >> deg) & 1 == 1 {
                    acc ^= gf.alpha_pow(root_pow * deg);
                }
            }
            assert_eq!(acc, 0, "alpha^{root_pow} is not a root of g(x)");
        }
    }

    #[test]
    fn generator_is_product_of_the_two_factors() {
        let a: u32 = (1 << 9) | (1 << 4) | 1;
        let b: u32 = (1 << 9) | (1 << 6) | (1 << 4) | (1 << 3) | 1;
        let mut prod = 0u32;
        for i in 0..10 {
            if (a >> i) & 1 == 1 {
                prod ^= b << i;
            }
        }
        assert_eq!(prod, (1 << 18) | G_LOW);
    }

    /// Test vector from H.261 5.4.3.
    #[test]
    fn h261_test_vector() {
        let mut info = [true; K];
        info[0] = false;
        assert_eq!(parity(&info), 0b011011010100011011);
    }

    #[test]
    fn all_zero_and_all_ones_info() {
        let mut cw = [false; N];
        encode(&mut cw);
        assert!(cw[K..].iter().all(|&b| !b));
        let mut cw = [true; N];
        encode(&mut cw);
        assert!(is_valid(&cw));
    }

    #[test]
    fn corrects_every_single_error() {
        let mut rng = Lcg(1);
        let good = random_codeword(&mut rng);
        for pos in 0..N {
            let mut cw = good;
            cw[pos] ^= true;
            assert_eq!(correct(&mut cw), Ok(1), "position {pos}");
            assert_eq!(cw, good);
        }
    }

    #[test]
    fn corrects_random_double_errors() {
        let mut rng = Lcg(2);
        for _ in 0..2000 {
            let good = random_codeword(&mut rng);
            let a = rng.next() as usize % N;
            let mut b = rng.next() as usize % N;
            while b == a {
                b = rng.next() as usize % N;
            }
            let mut cw = good;
            cw[a] ^= true;
            cw[b] ^= true;
            assert_eq!(correct(&mut cw), Ok(2), "positions {a} {b}");
            assert_eq!(cw, good);
        }
    }

    #[test]
    fn triple_errors_never_panic() {
        let mut rng = Lcg(3);
        for _ in 0..500 {
            let mut cw = random_codeword(&mut rng);
            for _ in 0..3 {
                let p = rng.next() as usize % N;
                cw[p] ^= true;
            }
            if correct(&mut cw).is_ok() {
                assert!(is_valid(&cw));
            }
        }
    }
}
