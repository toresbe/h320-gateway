//! LAPD (Q.921) frame coding: address field, control field and the frame
//! types the network side needs.
//!
//! Frames here exclude the opening and closing flags and the FCS, which
//! the chip adds and checks (HFC chips do the D-channel HDLC in hardware).

use std::fmt;

/// SAPI for call control (Q.931).
pub const SAPI_CALL_CONTROL: u8 = 0;
/// SAPI for layer 2 management (TEI assignment).
pub const SAPI_MANAGEMENT: u8 = 63;
/// The group TEI: broadcast data links.
pub const TEI_GROUP: u8 = 127;

/// Which side sent a frame. The C/R bit means different things depending
/// on the direction (Q.921 Table 1):
///
/// | Type     | network to user | user to network |
/// |----------|-----------------|-----------------|
/// | command  | C/R = 1         | C/R = 0         |
/// | response | C/R = 0         | C/R = 1         |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Network,
    User,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cr {
    Command,
    Response,
}

impl Cr {
    fn bit(self, sender: Side) -> u8 {
        match (self, sender) {
            (Cr::Command, Side::Network) | (Cr::Response, Side::User) => 1,
            _ => 0,
        }
    }

    fn from_bit(bit: u8, sender: Side) -> Cr {
        match (bit != 0, sender) {
            (true, Side::Network) | (false, Side::User) => Cr::Command,
            _ => Cr::Response,
        }
    }
}

/// Supervisory functions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SKind {
    Rr,
    Rnr,
    Rej,
}

/// Unnumbered functions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UKind {
    Sabme,
    Dm,
    Ui,
    Disc,
    Ua,
    Frmr,
    Xid,
}

impl UKind {
    /// Control octet with the P/F bit clear.
    fn code(self) -> u8 {
        match self {
            UKind::Sabme => 0x6f,
            UKind::Dm => 0x0f,
            UKind::Ui => 0x03,
            UKind::Disc => 0x43,
            UKind::Ua => 0x63,
            UKind::Frmr => 0x87,
            UKind::Xid => 0xaf,
        }
    }

    fn from_code(c: u8) -> Option<UKind> {
        Some(match c & !0x10 {
            0x6f => UKind::Sabme,
            0x0f => UKind::Dm,
            0x03 => UKind::Ui,
            0x43 => UKind::Disc,
            0x63 => UKind::Ua,
            0x87 => UKind::Frmr,
            0xaf => UKind::Xid,
            _ => return None,
        })
    }
}

/// The control field and what follows it.
#[derive(Clone, PartialEq, Eq)]
pub enum Control {
    /// Information frame (always a command).
    I {
        ns: u8,
        nr: u8,
        p: bool,
    },
    S {
        kind: SKind,
        nr: u8,
        pf: bool,
    },
    U {
        kind: UKind,
        pf: bool,
    },
}

impl fmt::Debug for Control {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Control::I { ns, nr, p } => {
                write!(f, "I(ns={ns} nr={nr}{})", if *p { " P" } else { "" })
            }
            Control::S { kind, nr, pf } => {
                write!(f, "{kind:?}(nr={nr}{})", if *pf { " P/F" } else { "" })
            }
            Control::U { kind, pf } => write!(f, "{kind:?}{}", if *pf { "(P/F)" } else { "" }),
        }
    }
}

/// A decoded LAPD frame.
#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
    pub sapi: u8,
    pub tei: u8,
    pub cr: Cr,
    pub control: Control,
    /// Information field (I, UI, FRMR and XID frames).
    pub info: Vec<u8>,
}

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "sapi={} tei={} {:?} {:?}",
            self.sapi, self.tei, self.cr, self.control
        )?;
        if !self.info.is_empty() {
            write!(f, " [")?;
            for b in &self.info {
                write!(f, "{b:02x}")?;
            }
            write!(f, "]")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    TooShort,
    /// EA bits wrong: not a two-octet LAPD address.
    BadAddress,
    UnknownControl(u8),
    /// An S or U frame carried an information field it may not have.
    UnexpectedInfo,
}

impl Frame {
    pub fn new(sapi: u8, tei: u8, cr: Cr, control: Control) -> Self {
        Frame {
            sapi,
            tei,
            cr,
            control,
            info: Vec::new(),
        }
    }

    pub fn with_info(mut self, info: &[u8]) -> Self {
        self.info = info.to_vec();
        self
    }

    /// Encode as sent by `sender`.
    pub fn encode(&self, sender: Side) -> Vec<u8> {
        let mut v = Vec::with_capacity(4 + self.info.len());
        v.push((self.sapi << 2) | (self.cr.bit(sender) << 1));
        v.push((self.tei << 1) | 1);
        match self.control {
            Control::I { ns, nr, p } => {
                v.push(ns << 1);
                v.push((nr << 1) | p as u8);
            }
            Control::S { kind, nr, pf } => {
                v.push(match kind {
                    SKind::Rr => 0x01,
                    SKind::Rnr => 0x05,
                    SKind::Rej => 0x09,
                });
                v.push((nr << 1) | pf as u8);
            }
            Control::U { kind, pf } => v.push(kind.code() | if pf { 0x10 } else { 0 }),
        }
        v.extend_from_slice(&self.info);
        v
    }

    /// Decode a frame sent by `sender`.
    pub fn decode(b: &[u8], sender: Side) -> Result<Frame, DecodeError> {
        if b.len() < 3 {
            return Err(DecodeError::TooShort);
        }
        if b[0] & 1 != 0 || b[1] & 1 != 1 {
            return Err(DecodeError::BadAddress);
        }
        let sapi = b[0] >> 2;
        let cr = Cr::from_bit((b[0] >> 1) & 1, sender);
        let tei = b[1] >> 1;
        let c = b[2];
        let (control, rest) = if c & 1 == 0 {
            let c2 = *b.get(3).ok_or(DecodeError::TooShort)?;
            (
                Control::I {
                    ns: c >> 1,
                    nr: c2 >> 1,
                    p: c2 & 1 != 0,
                },
                &b[4..],
            )
        } else if c & 3 == 1 {
            let c2 = *b.get(3).ok_or(DecodeError::TooShort)?;
            let kind = match c {
                0x01 => SKind::Rr,
                0x05 => SKind::Rnr,
                0x09 => SKind::Rej,
                _ => return Err(DecodeError::UnknownControl(c)),
            };
            if b.len() > 4 {
                return Err(DecodeError::UnexpectedInfo);
            }
            (
                Control::S {
                    kind,
                    nr: c2 >> 1,
                    pf: c2 & 1 != 0,
                },
                &b[4..],
            )
        } else {
            let kind = UKind::from_code(c).ok_or(DecodeError::UnknownControl(c))?;
            let rest = &b[3..];
            if !rest.is_empty() && !matches!(kind, UKind::Ui | UKind::Frmr | UKind::Xid) {
                return Err(DecodeError::UnexpectedInfo);
            }
            (
                Control::U {
                    kind,
                    pf: c & 0x10 != 0,
                },
                rest,
            )
        };
        Ok(Frame {
            sapi,
            tei,
            cr,
            control,
            info: rest.to_vec(),
        })
    }
}

/// Sequence numbers count modulo 128.
pub fn seq_add(a: u8, b: u8) -> u8 {
    (a.wrapping_add(b)) & 0x7f
}

/// `(a - b) mod 128`.
pub fn seq_diff(a: u8, b: u8) -> u8 {
    a.wrapping_sub(b) & 0x7f
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tei_request_from_user_decodes() {
        // A typical TEI identity request: SAPI 63, C/R 0 (user command),
        // TEI 127, UI, then the management entity message.
        let b = [0xfc, 0xff, 0x03, 0x0f, 0x12, 0x34, 0x01, 0xff];
        let f = Frame::decode(&b, Side::User).unwrap();
        assert_eq!(f.sapi, 63);
        assert_eq!(f.tei, 127);
        assert_eq!(f.cr, Cr::Command);
        assert_eq!(
            f.control,
            Control::U {
                kind: UKind::Ui,
                pf: false
            }
        );
        assert_eq!(f.info, [0x0f, 0x12, 0x34, 0x01, 0xff]);
    }

    #[test]
    fn sabme_from_user_and_ua_from_network() {
        // SABME with P from TEI 64: 00 81 7f.
        let f = Frame::decode(&[0x00, 0x81, 0x7f], Side::User).unwrap();
        assert_eq!((f.sapi, f.tei, f.cr), (0, 64, Cr::Command));
        assert_eq!(
            f.control,
            Control::U {
                kind: UKind::Sabme,
                pf: true
            }
        );
        // The network's UA with F is a response, so C/R = 0.
        let ua = Frame::new(
            0,
            64,
            Cr::Response,
            Control::U {
                kind: UKind::Ua,
                pf: true,
            },
        );
        assert_eq!(ua.encode(Side::Network), [0x00, 0x81, 0x73]);
    }

    #[test]
    fn i_and_s_frames_round_trip() {
        for (side, cr) in [
            (Side::Network, Cr::Command),
            (Side::User, Cr::Command),
            (Side::Network, Cr::Response),
            (Side::User, Cr::Response),
        ] {
            let i = Frame::new(
                0,
                64,
                cr,
                Control::I {
                    ns: 127,
                    nr: 5,
                    p: true,
                },
            )
            .with_info(&[8, 1, 1, 5]);
            assert_eq!(Frame::decode(&i.encode(side), side).unwrap(), i);
            let rr = Frame::new(
                0,
                64,
                cr,
                Control::S {
                    kind: SKind::Rej,
                    nr: 100,
                    pf: false,
                },
            );
            assert_eq!(Frame::decode(&rr.encode(side), side).unwrap(), rr);
        }
        // Network command: C/R bit set.
        let i = Frame::new(
            0,
            64,
            Cr::Command,
            Control::I {
                ns: 0,
                nr: 0,
                p: false,
            },
        );
        assert_eq!(i.encode(Side::Network)[0], 0x02);
    }

    #[test]
    fn malformed_frames_are_rejected() {
        assert_eq!(
            Frame::decode(&[0, 1], Side::User),
            Err(DecodeError::TooShort)
        );
        assert_eq!(
            Frame::decode(&[1, 1, 3], Side::User),
            Err(DecodeError::BadAddress)
        );
        assert_eq!(
            Frame::decode(&[0, 0x81, 0x7f, 0], Side::User),
            Err(DecodeError::UnexpectedInfo)
        );
        assert_eq!(
            Frame::decode(&[0, 0x81, 0x0d, 0], Side::User),
            Err(DecodeError::UnknownControl(0x0d))
        );
    }

    #[test]
    fn sequence_arithmetic_wraps() {
        assert_eq!(seq_add(127, 1), 0);
        assert_eq!(seq_diff(1, 127), 2);
        assert_eq!(seq_diff(5, 5), 0);
    }
}
