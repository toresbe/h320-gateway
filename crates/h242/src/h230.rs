//! H.230 control and indication (C&I) signals.
//!
//! A few C&I signals are plain BAS commands of attribute 010 (freeze
//! picture, fast update and the loopbacks). The rest are sent as two BAS
//! codes: the escape (111)[17], then the code from Table 1/H.230 in the next
//! sub-multiframe. Values are from H.230 (05/2019) Table 4.
//!
//! Only the signals a point-to-point videophone call needs are named; the
//! rest (mostly H.243 multipoint) decode as [`ControlIndication::Other`].
//! TODO: the MBE video messages (videoFastUpdateGOB/MB, §3.1.17-18).
//!
//! H.230 §4: a terminal with video must obey fast update, freeze picture,
//! MCS/MCN and the digital and video loopbacks.

use h221::BasCode;

use crate::codes;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ControlIndication {
    /// Freeze picture request.
    Vcf,
    /// Fast update request: send an intra picture. Maps to RTCP FIR/PLI.
    Vcu,
    /// Loopback commands: audio, video, digital, and "loops off".
    Lca,
    Lcv,
    Lcd,
    Lco,
    /// Audio indicate muted / active.
    Aim,
    Aia,
    /// Video indicate suppressed (not a camera image).
    Vis,
    /// Video indicate active (video 1, 2, 3).
    Via,
    Via2,
    Via3,
    /// Video indicate ready-to-activate.
    Vir,
    /// Multipoint command conference, and its cancel.
    Mcc,
    CancelMcc,
    /// Multipoint indication zero-communication, and its cancel.
    Miz,
    CancelMiz,
    /// Multipoint indication secondary-status, and its cancel.
    Mis,
    CancelMis,
    /// Multipoint token claim, release and assign.
    Mct,
    Mcr,
    Mca,
    /// Multipoint command visualization-forcing, and its cancel.
    Mcv,
    CancelMcv,
    /// Multipoint indication visualization, and its cancel.
    Miv,
    CancelMiv,
    /// Multipoint command symmetrical data transmission, and its negation.
    Mcs,
    Mcn,
    /// Multipoint mode symmetrize: encode video as the far end does, and
    /// its cancel.
    Mms,
    CancelMms,
    /// Any other escaped C&I code.
    Other(u8),
}

use ControlIndication as Ci;

const DIRECT: [(Ci, BasCode); 6] = [
    (Ci::Vcf, codes::VCF),
    (Ci::Vcu, codes::VCU),
    (Ci::Lca, codes::LCA),
    (Ci::Lcv, codes::LCV),
    (Ci::Lcd, codes::LCD),
    (Ci::Lco, codes::LCO),
];

/// Table 1/H.230, as (signal, attribute, value).
const ESCAPED: &[(Ci, u8, u8)] = &[
    (Ci::Aim, 0b000, 2),
    (Ci::Aia, 0b000, 3),
    (Ci::Vis, 0b000, 16),
    (Ci::Via, 0b000, 17),
    (Ci::Via2, 0b000, 18),
    (Ci::Via3, 0b000, 19),
    (Ci::Vir, 0b000, 31),
    (Ci::Mcc, 0b001, 0),
    (Ci::CancelMcc, 0b001, 1),
    (Ci::Miz, 0b001, 2),
    (Ci::CancelMiz, 0b001, 3),
    (Ci::Mis, 0b001, 4),
    (Ci::CancelMis, 0b001, 5),
    (Ci::Mct, 0b001, 8),
    (Ci::Mcr, 0b001, 9),
    (Ci::Mca, 0b001, 10),
    (Ci::Mcv, 0b001, 16),
    (Ci::CancelMcv, 0b001, 17),
    (Ci::Miv, 0b001, 18),
    (Ci::CancelMiv, 0b001, 19),
    (Ci::Mcs, 0b001, 20),
    (Ci::Mcn, 0b001, 21),
    (Ci::Mms, 0b001, 28),
    (Ci::CancelMms, 0b001, 29),
];

impl ControlIndication {
    /// The signal carried by a direct attribute-010 BAS command, if any.
    pub fn from_direct(code: BasCode) -> Option<Self> {
        DIRECT.iter().find(|(_, c)| *c == code).map(|(ci, _)| *ci)
    }

    /// The signal for a code that followed the C&I escape.
    pub fn from_escaped(code: u8) -> Self {
        ESCAPED
            .iter()
            .find(|(_, a, v)| BasCode::new(*a, *v).0 == code)
            .map(|(ci, _, _)| *ci)
            .unwrap_or(Ci::Other(code))
    }

    /// The BAS codes that send this signal.
    pub fn to_codes(self) -> Vec<BasCode> {
        if let Some((_, c)) = DIRECT.iter().find(|(ci, _)| *ci == self) {
            return vec![*c];
        }
        let code = match self {
            Ci::Other(v) => BasCode(v),
            _ => {
                let (_, a, v) = ESCAPED
                    .iter()
                    .find(|(ci, _, _)| *ci == self)
                    .expect("every named signal is in a table");
                BasCode::new(*a, *v)
            }
        };
        vec![BasCode::new(0b111, codes::ESC_CI), code]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_signals_are_one_code() {
        assert_eq!(Ci::Vcu.to_codes(), vec![codes::VCU]);
        assert_eq!(Ci::from_direct(codes::VCF), Some(Ci::Vcf));
        assert_eq!(Ci::from_direct(codes::VIDEO_H261), None);
    }

    #[test]
    fn escaped_signals_roundtrip() {
        for (ci, _, _) in ESCAPED {
            let codes = ci.to_codes();
            assert_eq!(codes.len(), 2);
            assert_eq!(codes[0], BasCode::new(0b111, 17));
            assert_eq!(Ci::from_escaped(codes[1].0), *ci);
        }
        assert_eq!(Ci::from_escaped(0b000_00111), Ci::Other(0b000_00111));
    }
}
