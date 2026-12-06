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
    /// True for a set with nothing in it, such as {cap-mark, neutral}, which
    /// H.242 §8.3 uses to restore framing without a capability exchange.
    pub fn is_neutral(&self) -> bool {
        *self == Self::default()
    }

    /// The same set without MBE and non-standard messages, which may only
    /// be sent to a terminal that declared MBE-cap (H.242 §14).
    pub fn without_mbe(&self) -> Self {
        Self {
            mbe: Vec::new(),
            non_standard: Vec::new(),
            ..self.clone()
        }
    }

    /// Whether audio in `mode` may be sent to a terminal with these
    /// capabilities.
    ///
    /// G.711 is mandatory, so both laws are assumed unless the set names
    /// just one, which asks for that law only (H.242 §5.1, Appendix VII).
    /// G.722-64 means G.722 mode 1 (unframed, so of no use here); G.722-48
    /// means modes 1 to 3 (H.221 A.5).
    pub fn supports_audio(&self, mode: AudioMode) -> bool {
        let a = &self.audio;
        match mode {
            AudioMode::Off => true,
            AudioMode::G711A => a.alaw || !a.ulaw,
            AudioMode::G711U => a.ulaw || !a.alaw,
            AudioMode::G722_56 | AudioMode::G722_48 => a.g722_48,
            AudioMode::G728 => a.g728,
        }
    }

    /// The capability codes, in sending order, without the marker.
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
        // Always sent, so a set that drops back to 1B says so (H.242
        // Table 52, note 3).
        v.push(cap_channels(self.channels.clamp(1, 6)));
        if self.restrict {
            v.push(CAP_RESTRICT);
        }
        if let Some(h) = self.h261 {
            // H.221 A.6: QCIF-only takes one MPI; CIF takes QCIF's then CIF's.
            match h.cif_mpi {
                None => v.push(CAP_QCIF),
                Some(_) => v.push(CAP_CIF),
            }
            v.push(cap_mpi(h.qcif_mpi.clamp(1, 4)));
            if let Some(m) = h.cif_mpi {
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
        v
    }

    /// Builds a set from the items received between two markers.
    pub fn from_items(items: &[BasItem]) -> Self {
        let mut s = Self::default();
        // MPI codes still expected after an H.261 format code, in order.
        let mut want_mpi: Vec<bool> = Vec::new(); // true = CIF's MPI
        let mut qcif: Option<u8> = None;
        let mut cif: Option<u8> = None;
        let mut seen_format = false;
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
                CAP_NEUTRAL | CAP_NULL => {}
                CAP_ALAW => s.audio.alaw = true,
                CAP_ULAW => s.audio.ulaw = true,
                CAP_G722_64 => s.audio.g722_64 = true,
                CAP_G722_48 => s.audio.g722_48 = true,
                CAP_AU_16K => s.audio.g728 = true,
                CAP_RESTRICT => s.restrict = true,
                CAP_QCIF => {
                    seen_format = true;
                    want_mpi = vec![false];
                }
                CAP_CIF => {
                    seen_format = true;
                    want_mpi = vec![false, true];
                }
                CAP_ENCRYP => s.encryption = true,
                CAP_MBE => s.mbe_cap = true,
                c if c.0 >> 5 == 0b100 && (16..=21).contains(&c.value()) => {
                    s.channels = s.channels.max(c.value() - 15);
                }
                c if c.0 >> 5 == 0b101 && (22..=25).contains(&c.value()) => {
                    let mpi = c.value() - 21;
                    if want_mpi.is_empty() {
                        s.other.push(c);
                    } else if want_mpi.remove(0) {
                        cif = Some(mpi);
                    } else {
                        qcif = Some(mpi);
                    }
                }
                c => s.other.push(c),
            }
        }
        if seen_format {
            // A missing MPI is taken as 4, the slowest. Not in the spec;
            // it only matters for a malformed set.
            let cif_listed = cif.is_some() || want_mpi.contains(&true);
            s.h261 = Some(H261Caps {
                qcif_mpi: qcif.unwrap_or(4),
                cif_mpi: cif_listed.then(|| cif.unwrap_or(4)),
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
    fn neutral_and_minimal_sets() {
        assert!(CapabilitySet::from_items(&parse_all(&[CAP_NEUTRAL])).is_neutral());
        // A set with nothing else still names its transfer rate.
        assert_eq!(CapabilitySet::default().to_codes(), vec![cap_channels(1)]);
    }

    #[test]
    fn one_law_means_only_that_law() {
        let mut c = CapabilitySet::default();
        assert!(c.supports_audio(AudioMode::G711A) && c.supports_audio(AudioMode::G711U));
        c.audio.alaw = true;
        assert!(c.supports_audio(AudioMode::G711A) && !c.supports_audio(AudioMode::G711U));
    }

    #[test]
    fn cif_takes_two_mpis() {
        let items = parse_all(&[CAP_CIF, cap_mpi(1), cap_mpi(3), CAP_NULL]);
        let caps = CapabilitySet::from_items(&items);
        assert_eq!(
            caps.h261,
            Some(H261Caps {
                qcif_mpi: 1,
                cif_mpi: Some(3)
            })
        );
        assert_eq!(
            caps.to_codes(),
            vec![cap_channels(1), CAP_CIF, cap_mpi(1), cap_mpi(3)]
        );
        let qcif = CapabilitySet::from_items(&parse_all(&[CAP_QCIF, cap_mpi(2)]));
        assert_eq!(
            qcif.h261,
            Some(H261Caps {
                qcif_mpi: 2,
                cif_mpi: None
            })
        );
    }

    #[test]
    fn wideband_caps_imply_g711() {
        let mut c = CapabilitySet::default();
        c.audio.g728 = true;
        assert!(c.supports_audio(AudioMode::G711A));
        assert!(!c.supports_audio(AudioMode::G722_48));
        c.audio.g722_64 = true;
        assert!(!c.supports_audio(AudioMode::G722_56));
        c.audio.g722_48 = true;
        assert!(c.supports_audio(AudioMode::G722_56));
    }
}
