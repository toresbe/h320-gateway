//! Finds macroblock boundaries in an H.261 bitstream (H.261 clause 4.2.3).
//!
//! RTP packets must start and end on macroblock boundaries, and a packet
//! that starts inside a GOB carries the decoder state at that point (RFC
//! 4587 3.2 and 4.1). This walks the variable-length codes far enough to
//! know both; it does not reconstruct any picture.

use crate::bits::BitBuf;

/// Macroblocks in a GOB.
const LAST_MBA: u8 = 33;

/// Decoder state between two macroblocks of a GOB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MbState {
    /// GOB number, 1-12.
    pub gobn: u8,
    /// Address of the last macroblock sent; 0 before the first.
    pub mba: u8,
    /// Quantizer in effect (GQUANT, or the last MQUANT).
    pub quant: u8,
    /// Motion vector of the last macroblock, (0, 0) if it had none.
    pub mv: (i8, i8),
}

/// A place where a packet may end: after `pos` bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Boundary {
    pub pos: usize,
    pub state: MbState,
}

/// The bits are not H.261 macroblocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Invalid;

enum Stop {
    /// Ran out of bits.
    End,
    Invalid,
}

type Step<T> = Result<T, Stop>;

// Each table lists (code, length). Values follow from the position.

/// MBA increments 1 to 33 (table 1).
const MBA: [(u16, u8); 33] = [
    (1, 1),
    (3, 3),
    (2, 3),
    (3, 4),
    (2, 4),
    (3, 5),
    (2, 5),
    (7, 7),
    (6, 7),
    (11, 8),
    (10, 8),
    (9, 8),
    (8, 8),
    (7, 8),
    (6, 8),
    (23, 10),
    (22, 10),
    (21, 10),
    (20, 10),
    (19, 10),
    (18, 10),
    (35, 11),
    (34, 11),
    (33, 11),
    (32, 11),
    (31, 11),
    (30, 11),
    (29, 11),
    (28, 11),
    (27, 11),
    (26, 11),
    (25, 11),
    (24, 11),
];
const MBA_STUFFING: (u16, u8) = (0b1111, 11);

/// MVD magnitudes 0 to 16 (table 3), without the sign bit.
const MVD: [(u16, u8); 17] = [
    (1, 1),
    (1, 2),
    (1, 3),
    (1, 4),
    (3, 6),
    (5, 7),
    (4, 7),
    (3, 7),
    (11, 9),
    (10, 9),
    (9, 9),
    (17, 10),
    (16, 10),
    (15, 10),
    (14, 10),
    (13, 10),
    (12, 10),
];

/// CBP 1 to 63 (table 4).
const CBP: [(u16, u8); 63] = [
    (11, 5),
    (9, 5),
    (13, 6),
    (13, 4),
    (23, 7),
    (19, 7),
    (31, 8),
    (12, 4),
    (22, 7),
    (18, 7),
    (30, 8),
    (19, 5),
    (27, 8),
    (23, 8),
    (19, 8),
    (11, 4),
    (21, 7),
    (17, 7),
    (29, 8),
    (17, 5),
    (25, 8),
    (21, 8),
    (17, 8),
    (15, 6),
    (15, 8),
    (13, 8),
    (3, 9),
    (15, 5),
    (11, 8),
    (7, 8),
    (7, 9),
    (10, 4),
    (20, 7),
    (16, 7),
    (28, 8),
    (14, 6),
    (14, 8),
    (12, 8),
    (2, 9),
    (16, 5),
    (24, 8),
    (20, 8),
    (16, 8),
    (14, 5),
    (10, 8),
    (6, 8),
    (6, 9),
    (18, 5),
    (26, 8),
    (22, 8),
    (18, 8),
    (13, 5),
    (9, 8),
    (5, 8),
    (5, 9),
    (12, 5),
    (8, 8),
    (4, 8),
    (4, 9),
    (7, 3),
    (10, 5),
    (8, 5),
    (12, 6),
];

/// TCOEFF (table 5), without the sign bit. Which run and level each code
/// stands for does not matter here, only where it ends. The first entry is
/// EOB, the last the escape.
const TCOEFF: [(u16, u8); 65] = [
    (0x2, 2),
    (0x3, 2),
    (0x4, 4),
    (0x5, 5),
    (0x6, 7),
    (0x26, 8),
    (0x21, 8),
    (0xa, 10),
    (0x1d, 12),
    (0x18, 12),
    (0x13, 12),
    (0x10, 12),
    (0x1a, 13),
    (0x19, 13),
    (0x18, 13),
    (0x17, 13),
    (0x3, 3),
    (0x6, 6),
    (0x25, 8),
    (0xc, 10),
    (0x1b, 12),
    (0x16, 13),
    (0x15, 13),
    (0x5, 4),
    (0x4, 7),
    (0xb, 10),
    (0x14, 12),
    (0x14, 13),
    (0x7, 5),
    (0x24, 8),
    (0x1c, 12),
    (0x13, 13),
    (0x6, 5),
    (0xf, 10),
    (0x12, 12),
    (0x7, 6),
    (0x9, 10),
    (0x12, 13),
    (0x5, 6),
    (0x1e, 12),
    (0x4, 6),
    (0x15, 12),
    (0x7, 7),
    (0x11, 12),
    (0x5, 7),
    (0x11, 13),
    (0x27, 8),
    (0x10, 13),
    (0x23, 8),
    (0x22, 8),
    (0x20, 8),
    (0xe, 10),
    (0xd, 10),
    (0x8, 10),
    (0x1f, 12),
    (0x1a, 12),
    (0x19, 12),
    (0x17, 12),
    (0x16, 12),
    (0x1f, 13),
    (0x1e, 13),
    (0x1d, 13),
    (0x1c, 13),
    (0x1b, 13),
    (0x1, 6),
];
const EOB: usize = 0;
const ESCAPE: usize = TCOEFF.len() - 1;

/// What an MTYPE (table 2) says follows it.
#[derive(Clone, Copy)]
struct MbType {
    intra: bool,
    mquant: bool,
    mvd: bool,
    cbp: bool,
}

/// MTYPE codes are a 1 after some zeros; this is indexed by the zeros.
fn mtype(zeros: usize) -> Option<MbType> {
    let t = |intra, mquant, mvd, cbp| {
        Some(MbType {
            intra,
            mquant,
            mvd,
            cbp,
        })
    };
    match zeros {
        0 => t(false, false, false, true), // Inter
        1 => t(false, false, true, true),  // Inter + MC + FIL
        2 => t(false, false, true, false), // Inter + MC + FIL, not coded
        3 => t(true, false, false, false), // Intra
        4 => t(false, true, false, true),  // Inter, MQUANT
        5 => t(false, true, true, true),   // Inter + MC + FIL, MQUANT
        6 => t(true, true, false, false),  // Intra, MQUANT
        7 => t(false, false, true, true),  // Inter + MC
        8 => t(false, false, true, false), // Inter + MC, not coded
        9 => t(false, true, true, true),   // Inter + MC, MQUANT
        _ => None,
    }
}

struct Reader<'a> {
    bits: &'a BitBuf,
    pos: usize,
}

impl Reader<'_> {
    fn read(&mut self, n: usize) -> Step<u32> {
        let v = self.bits.peek_bits(self.pos, n).ok_or(Stop::End)?;
        self.pos += n;
        Ok(v)
    }

    fn at(&self, code: (u16, u8)) -> bool {
        self.bits.peek_bits(self.pos, usize::from(code.1)) == Some(u32::from(code.0))
    }

    /// The index of the next code in `table`.
    fn vlc(&mut self, table: &[(u16, u8)]) -> Step<usize> {
        match table.iter().position(|&c| self.at(c)) {
            Some(i) => {
                self.pos += usize::from(table[i].1);
                Ok(i)
            }
            // No code is longer than 13 bits, so with that many left
            // nothing more could complete one.
            None if self.bits.len() - self.pos >= 13 => Err(Stop::Invalid),
            None => Err(Stop::End),
        }
    }

    /// PEI/PSPARE or GEI/GSPARE.
    fn skip_spare(&mut self) -> Step<()> {
        while self.read(1)? == 1 {
            self.read(8)?;
        }
        Ok(())
    }

    /// Picture header (if there is one) and GOB header.
    fn headers(&mut self) -> Step<MbState> {
        self.start_code()?;
        let mut gn = self.read(4)?;
        if gn == 0 {
            self.read(5 + 6)?; // TR, PTYPE
            self.skip_spare()?;
            self.start_code()?;
            gn = self.read(4)?;
        }
        if !(1..=12).contains(&gn) {
            return Err(Stop::Invalid);
        }
        let quant = self.read(5)? as u8;
        self.skip_spare()?;
        Ok(MbState {
            gobn: gn as u8,
            mba: 0,
            quant,
            mv: (0, 0),
        })
    }

    fn start_code(&mut self) -> Step<()> {
        if self.read(16)? == 1 {
            Ok(())
        } else {
            Err(Stop::Invalid)
        }
    }

    fn mvd(&mut self, reference: i8) -> Step<i8> {
        let mut d = self.vlc(&MVD)? as i8;
        if d != 0 && self.read(1)? == 1 {
            d = -d;
        }
        // Each code stands for two differences, 32 apart; the one that
        // keeps the vector within +-15 is meant.
        Ok(match reference + d {
            v if v <= -16 => v + 32,
            v if v >= 16 => v - 32,
            v => v,
        })
    }

    fn block(&mut self, intra: bool) -> Step<()> {
        if intra {
            self.read(8)?; // DC
        } else if self.bits.get(self.pos).ok_or(Stop::End)? {
            // First coefficient of an inter block: EOB cannot come here, so
            // run 0, level 1 has the short code 1s.
            self.read(2)?;
        }
        loop {
            match self.vlc(&TCOEFF)? {
                EOB => return Ok(()),
                ESCAPE => self.read(6 + 8)?,
                _ => self.read(1)?, // sign
            };
        }
    }

    fn macroblock(&mut self, s: &MbState) -> Step<MbState> {
        let step = self.vlc(&MBA)? as u8 + 1;
        let mba = s.mba + step;
        if mba > LAST_MBA {
            return Err(Stop::Invalid);
        }
        let mut zeros = 0;
        while self.read(1)? == 0 {
            zeros += 1;
        }
        let t = mtype(zeros).ok_or(Stop::Invalid)?;
        let quant = if t.mquant {
            self.read(5)? as u8
        } else {
            s.quant
        };
        let mv = if t.mvd {
            // H.261 4.2.3.4: the reference is zero at the left edge of the
            // GOB and after a skipped macroblock. (`s.mv` is already zero
            // after one without a vector.)
            let reference = if step != 1 || matches!(mba, 1 | 12 | 23) {
                (0, 0)
            } else {
                s.mv
            };
            (self.mvd(reference.0)?, self.mvd(reference.1)?)
        } else {
            (0, 0)
        };
        let blocks = if t.intra {
            6
        } else if t.cbp {
            (self.vlc(&CBP)? as u32 + 1).count_ones()
        } else {
            0
        };
        for _ in 0..blocks {
            self.block(t.intra)?;
        }
        Ok(MbState {
            gobn: s.gobn,
            mba,
            quant,
            mv,
        })
    }
}

/// The last macroblock boundary within the first `limit` bits of `bits`,
/// or `None` if there is none. `bits` starts with a GOB (or picture) start
/// code when `start` is `None`, else at a boundary with that state, and
/// holds nothing beyond the GOB except the beginning of a start code.
pub fn last_boundary(
    bits: &BitBuf,
    start: Option<MbState>,
    limit: usize,
) -> Result<Option<Boundary>, Invalid> {
    let mut r = Reader { bits, pos: 0 };
    let mut found = None;
    let result = (|| {
        let mut state = match start {
            Some(s) => s,
            None => r.headers()?,
        };
        loop {
            if r.at(MBA_STUFFING) {
                r.pos += usize::from(MBA_STUFFING.1);
            } else if (r.pos..bits.len())
                .take(8)
                .all(|i| bits.get(i) == Some(false))
            {
                // No MBA starts with eight zeros: this is the beginning of
                // the next start code, or padding before it.
                return Err(Stop::End);
            } else {
                state = r.macroblock(&state)?;
            }
            if r.pos > limit {
                return Ok(());
            }
            // Nothing may be cut off between a GOB header and its first
            // macroblock (RFC 4587 4.1).
            if state.mba > 0 {
                found = Some(Boundary { pos: r.pos, state });
            }
        }
    })();
    match result {
        Err(Stop::Invalid) => Err(Invalid),
        Ok(()) | Err(Stop::End) => Ok(found),
    }
}
