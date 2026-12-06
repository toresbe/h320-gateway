//! G.722 SB-ADPCM encoder and decoder.
//!
//! A Rust rendering of the spandsp G.722 codec by Steve Underwood (placed
//! in the public domain), itself based on the CMU G.722 codec by
//! Chengxiang Lu and Alex Hauptmann ("Use of this program, for any
//! research or commercial purpose, is completely unrestricted"). Block
//! names in comments are those of G.722 section 6.
//!
//! The algorithm is bit-exact against the G.722 (09/2012) Appendix II
//! test sequences in all three modes. Note the start-up scale factors:
//! the lower band's `DET` starts at 32 and the higher band's at 8
//! (G.722 section 6.2.1.3 / 6.2.2.3); starting them at 0, as the
//! `ezk-g722` 0.1.2 translation does, breaks conformance.
//!
//! Octets use the G.722 layout `IH1 IH2 IL1 .. IL6`, IH1 as the MSB. For
//! reduced-rate decoding the octet is MSB-aligned as in the rest of this
//! crate; the dropped bits are ignored.

use super::{Rate, QM4, QM5, QM6};

const WL: [i32; 8] = [-60, -30, 58, 172, 334, 538, 1198, 3042];
const RL42: [i32; 16] = [0, 7, 6, 5, 4, 3, 2, 1, 7, 6, 5, 4, 3, 2, 1, 0];
const ILB: [i32; 32] = [
    2048, 2093, 2139, 2186, 2233, 2282, 2332, 2383, 2435, 2489, 2543, 2599, 2656, 2714, 2774, 2834,
    2896, 2960, 3025, 3091, 3158, 3228, 3298, 3371, 3444, 3520, 3597, 3676, 3756, 3838, 3922, 4008,
];
const WH: [i32; 3] = [0, -214, 798];
const RH2: [i32; 4] = [2, 1, 2, 1];
const QM2: [i32; 4] = [-7408, -1616, 7408, 1616];
const Q6: [i32; 32] = [
    0, 35, 72, 110, 150, 190, 233, 276, 323, 370, 422, 473, 530, 587, 650, 714, 786, 858, 940,
    1023, 1121, 1219, 1339, 1458, 1612, 1765, 1980, 2195, 2557, 2919, 0, 0,
];
const ILN: [u8; 32] = [
    0, 63, 62, 31, 30, 29, 28, 27, 26, 25, 24, 23, 22, 21, 20, 19, 18, 17, 16, 15, 14, 13, 12, 11,
    10, 9, 8, 7, 6, 5, 4, 0,
];
const ILP: [u8; 32] = [
    0, 61, 60, 59, 58, 57, 56, 55, 54, 53, 52, 51, 50, 49, 48, 47, 46, 45, 44, 43, 42, 41, 40, 39,
    38, 37, 36, 35, 34, 33, 32, 0,
];
const IHN: [u8; 3] = [0, 1, 0];
const IHP: [u8; 3] = [0, 3, 2];
const QMF: [i32; 12] = [3, -11, 12, 32, -210, 951, 3876, -805, 362, -156, 53, -11];

fn sat16(x: i32) -> i32 {
    x.clamp(i16::MIN as i32, i16::MAX as i32)
}

/// Adaptive predictor and scale factor of one sub-band.
#[derive(Debug, Clone)]
struct Band {
    s: i32,
    sp: i32,
    sz: i32,
    r: [i32; 3],
    a: [i32; 3],
    ap: [i32; 3],
    p: [i32; 3],
    d: [i32; 7],
    b: [i32; 7],
    bp: [i32; 7],
    sg: [i32; 7],
    nb: i32,
    det: i32,
}

impl Band {
    fn new(det: i32) -> Self {
        Self {
            s: 0,
            sp: 0,
            sz: 0,
            r: [0; 3],
            a: [0; 3],
            ap: [0; 3],
            p: [0; 3],
            d: [0; 7],
            b: [0; 7],
            bp: [0; 7],
            sg: [0; 7],
            nb: 0,
            det,
        }
    }

    fn lower() -> Self {
        Self::new(32)
    }

    fn higher() -> Self {
        Self::new(8)
    }

    /// Blocks 3L/3H LOGSCL/LOGSCH and SCALEL/SCALEH.
    fn scale(&mut self, w: i32, nb_max: i32, shift: i32) {
        self.nb = (((self.nb * 127) >> 7) + w).clamp(0, nb_max);
        let i = ((self.nb >> 6) & 31) as usize;
        let sh = shift - (self.nb >> 11);
        let wd3 = if sh < 0 { ILB[i] << -sh } else { ILB[i] >> sh };
        self.det = wd3 << 2;
    }

    /// Block 4: reconstruction, pole and zero adaptation, prediction.
    fn update(&mut self, d: i32) {
        // RECONS, PARREC
        self.d[0] = d;
        self.r[0] = sat16(self.s + d);
        self.p[0] = sat16(self.sz + d);

        // UPPOL2
        for i in 0..3 {
            self.sg[i] = self.p[i] >> 15;
        }
        let wd1 = sat16(self.a[1] << 2);
        let wd2 = if self.sg[0] == self.sg[1] { -wd1 } else { wd1 }.min(32767);
        let mut wd3 = (wd2 >> 7) + if self.sg[0] == self.sg[2] { 128 } else { -128 };
        wd3 += (self.a[2] * 32512) >> 15;
        self.ap[2] = wd3.clamp(-12288, 12288);

        // UPPOL1
        self.sg[0] = self.p[0] >> 15;
        self.sg[1] = self.p[1] >> 15;
        let wd1 = if self.sg[0] == self.sg[1] { 192 } else { -192 };
        let wd2 = (self.a[1] * 32640) >> 15;
        self.ap[1] = sat16(wd1 + wd2);
        let lim = sat16(15360 - self.ap[2]);
        self.ap[1] = self.ap[1].clamp(-lim, lim);

        // UPZERO
        let wd1 = if d == 0 { 0 } else { 128 };
        self.sg[0] = d >> 15;
        for i in 1..7 {
            self.sg[i] = self.d[i] >> 15;
            let wd2 = if self.sg[i] == self.sg[0] { wd1 } else { -wd1 };
            let wd3 = (self.b[i] * 32640) >> 15;
            self.bp[i] = sat16(wd2 + wd3);
        }

        // DELAYA
        for i in (1..7).rev() {
            self.d[i] = self.d[i - 1];
            self.b[i] = self.bp[i];
        }
        for i in (1..3).rev() {
            self.r[i] = self.r[i - 1];
            self.p[i] = self.p[i - 1];
            self.a[i] = self.ap[i];
        }

        // FILTEP
        let wd1 = (self.a[1] * sat16(self.r[1] + self.r[1])) >> 15;
        let wd2 = (self.a[2] * sat16(self.r[2] + self.r[2])) >> 15;
        self.sp = sat16(wd1 + wd2);

        // FILTEZ
        let mut sz = 0;
        for i in (1..7).rev() {
            sz += (self.b[i] * sat16(self.d[i] + self.d[i])) >> 15;
        }
        self.sz = sat16(sz);

        // PREDIC
        self.s = sat16(self.sp + self.sz);
    }
}

/// G.722 encoder. The encoder is the same at every rate; reduce the
/// output with [`super::from_64k`] for 56 or 48 kbit/s.
#[derive(Debug, Clone)]
pub struct Encoder {
    low: Band,
    high: Band,
    x: [i32; 24],
}

impl Default for Encoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Encoder {
    pub fn new() -> Self {
        Self {
            low: Band::lower(),
            high: Band::higher(),
            x: [0; 24],
        }
    }

    /// Encodes one pair of sub-band samples (`XL`, `XH`, 15-bit) without
    /// the QMF. This is G.722 Appendix II configuration 1.
    pub fn encode_subbands(&mut self, xlow: i32, xhigh: i32) -> u8 {
        // 1L SUBTRA, QUANTL
        let el = sat16(xlow - self.low.s);
        let wd = if el >= 0 { el } else { -(el + 1) };
        let mut i = 1;
        while i < 30 && wd >= (Q6[i] * self.low.det) >> 12 {
            i += 1;
        }
        let ilow = if el < 0 { ILN[i] } else { ILP[i] };

        // 2L INVQAL, 3L, 4L
        let ril = (ilow >> 2) as usize;
        let dlow = (self.low.det * QM4[ril]) >> 15;
        self.low.scale(WL[RL42[ril] as usize], 18432, 8);
        self.low.update(dlow);

        // 1H SUBTRA, QUANTH
        let eh = sat16(xhigh - self.high.s);
        let wd = if eh >= 0 { eh } else { -(eh + 1) };
        let mih = if wd >= (564 * self.high.det) >> 12 {
            2
        } else {
            1
        };
        let ihigh = if eh < 0 { IHN[mih] } else { IHP[mih] };

        // 2H INVQAH, 3H, 4H
        let dhigh = (self.high.det * QM2[ihigh as usize]) >> 15;
        self.high.scale(WH[RH2[ihigh as usize] as usize], 22528, 10);
        self.high.update(dhigh);

        (ihigh << 6) | ilow
    }

    /// Encodes two 16 kHz samples (16-bit linear) into one octet,
    /// through the transmit QMF.
    pub fn encode_pair(&mut self, first: i16, second: i16) -> u8 {
        self.x.copy_within(2.., 0);
        self.x[22] = first as i32;
        self.x[23] = second as i32;
        let (mut sumodd, mut sumeven) = (0, 0);
        for i in 0..12 {
            sumodd += self.x[2 * i] * QMF[i];
            sumeven += self.x[2 * i + 1] * QMF[11 - i];
        }
        self.encode_subbands((sumeven + sumodd) >> 14, (sumeven - sumodd) >> 14)
    }

    /// Encodes 16 kHz samples (even count), appending one octet per pair.
    pub fn encode(&mut self, samples: &[i16], out: &mut Vec<u8>) {
        assert!(samples.len().is_multiple_of(2), "odd sample count");
        for [a, b] in samples.as_chunks::<2>().0 {
            out.push(self.encode_pair(*a, *b));
        }
    }
}

/// G.722 decoder for one of the three modes.
#[derive(Debug, Clone)]
pub struct Decoder {
    rate: Rate,
    low: Band,
    high: Band,
    x: [i32; 24],
}

impl Decoder {
    pub fn new(rate: Rate) -> Self {
        Self {
            rate,
            low: Band::lower(),
            high: Band::higher(),
            x: [0; 24],
        }
    }

    pub fn rate(&self) -> Rate {
        self.rate
    }

    /// Changes mode; G.722 allows this at any octet.
    pub fn set_rate(&mut self, rate: Rate) {
        self.rate = rate;
    }

    /// Decodes one octet to the sub-band outputs (`RL`, `RH`) without the
    /// QMF. This is G.722 Appendix II configuration 2.
    pub fn decode_subbands(&mut self, octet: u8) -> (i32, i32) {
        let il = (octet & 0x3F) as usize;
        let ihigh = (octet >> 6) as usize;

        // 5L INVQBL, RECONS, 6L LIMIT
        let qm = match self.rate {
            Rate::K64 => QM6[il],
            Rate::K56 => QM5[il >> 1],
            Rate::K48 => QM4[il >> 2],
        };
        let rlow = (self.low.s + ((self.low.det * qm) >> 15)).clamp(-16384, 16383);

        // 2L INVQAL, 3L, 4L: adaptation from the top four bits only.
        let ril = il >> 2;
        let dlow = (self.low.det * QM4[ril]) >> 15;
        self.low.scale(WL[RL42[ril] as usize], 18432, 8);
        self.low.update(dlow);

        // 2H INVQAH, 5H RECONS, 6H LIMIT, 3H, 4H
        let dhigh = (self.high.det * QM2[ihigh]) >> 15;
        let rhigh = (dhigh + self.high.s).clamp(-16384, 16383);
        self.high.scale(WH[RH2[ihigh] as usize], 22528, 10);
        self.high.update(dhigh);

        (rlow, rhigh)
    }

    /// Decodes one octet into two 16 kHz samples (16-bit linear) through
    /// the receive QMF.
    pub fn decode_octet(&mut self, octet: u8) -> [i16; 2] {
        let (rlow, rhigh) = self.decode_subbands(octet);
        self.x.copy_within(2.., 0);
        self.x[22] = rlow + rhigh;
        self.x[23] = rlow - rhigh;
        let (mut xout1, mut xout2) = (0, 0);
        for i in 0..12 {
            xout2 += self.x[2 * i] * QMF[i];
            xout1 += self.x[2 * i + 1] * QMF[11 - i];
        }
        [sat16(xout1 >> 11) as i16, sat16(xout2 >> 11) as i16]
    }

    /// Decodes octets, appending two samples per octet.
    pub fn decode(&mut self, octets: &[u8], out: &mut Vec<i16>) {
        for &o in octets {
            out.extend_from_slice(&self.decode_octet(o));
        }
    }
}
