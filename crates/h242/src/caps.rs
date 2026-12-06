//! Capability sets: what a terminal can receive.

use h221::BasCode;

use crate::codes::*;
use crate::mode::AudioMode;
use crate::parse::BasItem;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioCaps {
    pub alaw: bool,
    pub ulaw: bool,
    pub g722_64: bool,
    pub g722_48: bool,
    /// G.728 (16 kbit/s).
    pub g728: bool,
}

/// H.261 capability: picture formats and their minimum picture interval,
/// in units of 1/29.97 s (1..=4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct H261Caps {
    pub qcif_mpi: u8,
    pub cif_mpi: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilitySet {
    pub audio: AudioCaps,
    /// Highest number of 64 kbit/s channels (1B .. 6B).
    pub channels: u8,
    /// Restricted (56 kbit/s) network.
    pub restrict: bool,
    pub h261: Option<H261Caps>,
    pub encryption: bool,
    /// MBE capability: the terminal understands multiple byte extensions.
    pub mbe_cap: bool,
    /// MBE capability messages (for example H.263), kept raw.
    pub mbe: Vec<Vec<u8>>,
    /// Non-standard capability messages, kept raw.
    pub non_standard: Vec<Vec<u8>>,
    /// Capability codes this crate does not interpret.
    pub other: Vec<BasCode>,
}

impl Default for CapabilitySet {
    fn default() -> Self {
        Self {
            audio: AudioCaps::default(),
            channels: 1,
            restrict: false,
            h261: None,
            encryption: false,
            mbe_cap: false,
            mbe: Vec::new(),
            non_standard: Vec::new(),
            other: Vec::new(),
        }
    }
}

impl CapabilitySet {
    /// True for the neutral set (nothing beyond G.711 on one channel).
    pub fn is_neutral(&self) -> bool {
        *self == Self::default()
    }

    /// Whether audio in `mode` may be sent to a terminal with these
    /// capabilities.
    ///
    /// SPEC-CHECK: ETS 300 144 §10.1.5 says the G.722 and 16 kbit/s
    /// capabilities include G.711 decoding; this assumes both laws. It also
    /// assumes G.722-48 covers G.722 at 56 kbit/s (mode 2), since it is the
    /// same decoder.
    pub fn supports_audio(&self, mode: AudioMode) -> bool {
        let a = &self.audio;
        let any_wide = a.g722_64 || a.g722_48 || a.g728;
        match mode {
            AudioMode::Off => true,
            AudioMode::G711A => a.alaw || any_wide,
            AudioMode::G711U => a.ulaw || any_wide,
            AudioMode::G722_56 | AudioMode::G722_48 => a.g722_64 || a.g722_48,
            AudioMode::G728 => a.g728,
        }
    }

    /// The capability codes, in sending order, without the marker.
    ///
    /// SPEC-CHECK: each picture format code is followed by its MPI code.
    pub fn to_codes(&self) -> Vec<BasCode> {
        let mut v = Vec::new();
        let a = &self.audio;
        for (on, code) in [
            (a.alaw, CAP_ALAW),
            (a.ulaw, CAP_ULAW),
            (a.g722_64, CAP_G722_64),
            (a.g722_48, CAP_G722_48),
            (a.g728, CAP_AU_16K),
        ] {
            if on {
                v.push(code);
            }
        }
        // 1B is implied by any higher rate and by a set without one.
        if self.channels >= 2 {
            v.push(cap_channels(self.channels.min(6)));
        }
        if self.restrict {
            v.push(CAP_RESTRICT);
        }
        if let Some(h) = self.h261 {
            v.push(CAP_QCIF);
            v.push(cap_mpi(h.qcif_mpi.clamp(1, 4)));
            if let Some(m) = h.cif_mpi {
                v.push(CAP_CIF);
                v.push(cap_mpi(m.clamp(1, 4)));
            }
        }
        if self.encryption {
            v.push(CAP_ENCRYP);
        }
        if self.mbe_cap {
            v.push(CAP_MBE);
        }
        v.extend(self.other.iter().copied());
        for m in &self.mbe {
            v.extend(BasItem::Mbe(m.clone()).to_codes());
        }
        for d in &self.non_standard {
            v.extend(
                BasItem::NonStandard {
                    capability: true,
                    data: d.clone(),
                }
                .to_codes(),
            );
        }
        if v.is_empty() {
            v.push(CAP_NEUTRAL);
        }
        v
    }

    /// Builds a set from the items received between two markers.
    pub fn from_items(items: &[BasItem]) -> Self {
        #[derive(PartialEq)]
        enum Fmt {
            None,
            Qcif,
            Cif,
        }
        let mut s = Self::default();
        let mut qcif: Option<Option<u8>> = None;
        let mut cif: Option<Option<u8>> = None;
        let mut last = Fmt::None;
        for item in items {
            let code = match item {
                BasItem::Capability(c) => *c,
                BasItem::Mbe(d) => {
                    s.mbe.push(d.clone());
                    continue;
                }
                BasItem::NonStandard {
                    capability: true,
                    data,
                } => {
                    s.non_standard.push(data.clone());
                    continue;
                }
                _ => continue,
            };
            match code {
                CAP_NEUTRAL => {}
                CAP_ALAW => s.audio.alaw = true,
                CAP_ULAW => s.audio.ulaw = true,
                CAP_G722_64 => s.audio.g722_64 = true,
                CAP_G722_48 => s.audio.g722_48 = true,
                CAP_AU_16K => s.audio.g728 = true,
                CAP_RESTRICT => s.restrict = true,
                CAP_QCIF => {
                    qcif = Some(None);
                    last = Fmt::Qcif;
                }
                CAP_CIF => {
                    cif = Some(None);
                    last = Fmt::Cif;
                }
                CAP_ENCRYP => s.encryption = true,
                CAP_MBE => s.mbe_cap = true,
                c if c.0 >> 5 == 0b100 && (16..=21).contains(&c.value()) => {
                    s.channels = s.channels.max(c.value() - 15);
                }
                c if c.0 >> 5 == 0b101 && (22..=25).contains(&c.value()) => {
                    let mpi = Some(c.value() - 21);
                    match last {
                        Fmt::Qcif => qcif = Some(mpi),
                        Fmt::Cif => cif = Some(mpi),
                        Fmt::None => s.other.push(c),
                    }
                }
                c => s.other.push(c),
            }
        }
        // SPEC-CHECK: a format without an MPI code is taken as MPI 4 (the
        // slowest), and CIF implies QCIF at the same MPI.
        let cif = cif.map(|m| m.unwrap_or(4));
        let qcif = qcif.map(|m| m.unwrap_or(4)).or(cif);
        if let Some(q) = qcif {
            s.h261 = Some(H261Caps {
                qcif_mpi: q,
                cif_mpi: cif,
            });
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::parse_all;

    fn full() -> CapabilitySet {
        CapabilitySet {
            audio: AudioCaps {
                alaw: true,
                ulaw: true,
                g722_64: false,
                g722_48: true,
                g728: true,
            },
            channels: 2,
            restrict: false,
            h261: Some(H261Caps {
                qcif_mpi: 1,
                cif_mpi: Some(2),
            }),
            encryption: false,
            mbe_cap: true,
            mbe: vec![vec![0x20, 1, 2]],
            non_standard: vec![vec![0x82, 0x00, 0x01, 0x42]],
            other: vec![],
        }
    }

    #[test]
    fn roundtrip() {
        let caps = full();
        let items = parse_all(&caps.to_codes());
        assert_eq!(CapabilitySet::from_items(&items), caps);
    }

    #[test]
    fn empty_set_is_sent_as_neutral() {
        let caps = CapabilitySet::default();
        assert_eq!(caps.to_codes(), vec![CAP_NEUTRAL]);
        assert!(CapabilitySet::from_items(&parse_all(&caps.to_codes())).is_neutral());
    }

    #[test]
    fn cif_implies_qcif() {
        let items = parse_all(&[CAP_CIF, cap_mpi(2)]);
        assert_eq!(
            CapabilitySet::from_items(&items).h261,
            Some(H261Caps {
                qcif_mpi: 2,
                cif_mpi: Some(2)
            })
        );
    }

    #[test]
    fn wideband_caps_imply_g711() {
        let mut c = CapabilitySet::default();
        assert!(!c.supports_audio(AudioMode::G711A));
        c.audio.g728 = true;
        assert!(c.supports_audio(AudioMode::G711A));
        assert!(!c.supports_audio(AudioMode::G722_48));
    }
}
