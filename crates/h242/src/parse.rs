//! Turns the stream of received BAS codes into H.242 items.
//!
//! Most BAS codes stand alone, but escapes span several sub-multiframes: a
//! single byte extension (SBE) takes the next code as its value, and a
//! multiple byte extension (MBE) or non-standard message takes a length and
//! that many raw bytes. One parser runs per channel.

use h221::bas::Attribute;
use h221::BasCode;

use crate::codes::{self, CAP_MARK, NS_CAP, NS_COMM, START_MBE};
use crate::h230::ControlIndication;

/// One H.242 item, made of one or more BAS codes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BasItem {
    /// Capability marker (111)[24].
    CapMark,
    /// An audio, rate, video or data capability (attributes 100 and 101).
    Capability(BasCode),
    /// A command (attributes 000 to 011) that is not a C&I signal.
    Command(BasCode),
    /// An H.230 control or indication signal.
    Ci(ControlIndication),
    /// A single byte extension other than C&I: the escape value (0..=23)
    /// and the byte that followed.
    Sbe { table: u8, value: u8 },
    /// A multiple byte extension: the bytes after the length.
    Mbe(Vec<u8>),
    /// A non-standard capability or command message.
    NonStandard { capability: bool, data: Vec<u8> },
    /// Reserved attribute 110 or an unassigned escape.
    Reserved(BasCode),
}

impl BasItem {
    /// True for items that belong in a capability set.
    pub fn is_capability(&self) -> bool {
        matches!(
            self,
            BasItem::Capability(_)
                | BasItem::Mbe(_)
                | BasItem::NonStandard {
                    capability: true,
                    ..
                }
        )
    }

    /// The BAS codes that send this item.
    pub fn to_codes(&self) -> Vec<BasCode> {
        match self {
            BasItem::CapMark => vec![CAP_MARK],
            BasItem::Capability(c) | BasItem::Command(c) | BasItem::Reserved(c) => vec![*c],
            BasItem::Ci(ci) => ci.to_codes(),
            BasItem::Sbe { table, value } => vec![BasCode::new(0b111, *table), BasCode(*value)],
            BasItem::Mbe(data) => with_length(START_MBE, data),
            BasItem::NonStandard { capability, data } => {
                with_length(if *capability { NS_CAP } else { NS_COMM }, data)
            }
        }
    }
}

/// H.221 A.9: start-MBE, NS-cap and NS-comm are followed by a byte N and
/// then N bytes. MBE contents are defined in H.230; NS messages start with
/// a 2-byte T.35 country code and a 2-byte manufacturer code.
fn with_length(start: BasCode, data: &[u8]) -> Vec<BasCode> {
    let len = u8::try_from(data.len()).expect("extension longer than 255 bytes");
    let mut v = vec![start, BasCode(len)];
    v.extend(data.iter().map(|&b| BasCode(b)));
    v
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Long {
    Mbe,
    NsCap,
    NsComm,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum State {
    #[default]
    Normal,
    Sbe(u8),
    Length(Long),
    Body(Long, usize, Vec<u8>),
}

#[derive(Debug, Clone, Default)]
pub struct BasParser {
    state: State,
}

impl BasParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Forgets a partly received escape, for example after loss of framing.
    pub fn reset(&mut self) {
        self.state = State::Normal;
    }

    /// True while in the middle of an escape sequence.
    pub fn in_escape(&self) -> bool {
        self.state != State::Normal
    }

    /// Feeds one received BAS code; returns an item when one is complete.
    pub fn push(&mut self, code: BasCode) -> Option<BasItem> {
        match std::mem::take(&mut self.state) {
            State::Normal => self.normal(code),
            State::Sbe(table) => Some(if table == codes::ESC_CI {
                BasItem::Ci(ControlIndication::from_escaped(code.0))
            } else {
                BasItem::Sbe {
                    table,
                    value: code.0,
                }
            }),
            State::Length(kind) => {
                let n = usize::from(code.0);
                if n == 0 {
                    Some(finish(kind, Vec::new()))
                } else {
                    self.state = State::Body(kind, n, Vec::with_capacity(n));
                    None
                }
            }
            State::Body(kind, n, mut data) => {
                data.push(code.0);
                if data.len() == n {
                    Some(finish(kind, data))
                } else {
                    self.state = State::Body(kind, n, data);
                    None
                }
            }
        }
    }

    fn normal(&mut self, code: BasCode) -> Option<BasItem> {
        Some(match code.attribute() {
            Attribute::AudioCommand | Attribute::TransferRateCommand | Attribute::DataCommand => {
                BasItem::Command(code)
            }
            Attribute::VideoOtherCommand => match ControlIndication::from_direct(code) {
                Some(ci) => BasItem::Ci(ci),
                None => BasItem::Command(code),
            },
            Attribute::AudioRateCapability | Attribute::VideoDataCapability => {
                BasItem::Capability(code)
            }
            Attribute::Reserved => BasItem::Reserved(code),
            Attribute::Escape => match code {
                CAP_MARK => BasItem::CapMark,
                START_MBE => {
                    self.state = State::Length(Long::Mbe);
                    return None;
                }
                NS_CAP => {
                    self.state = State::Length(Long::NsCap);
                    return None;
                }
                NS_COMM => {
                    self.state = State::Length(Long::NsComm);
                    return None;
                }
                _ if code.value() <= 23 => {
                    self.state = State::Sbe(code.value());
                    return None;
                }
                _ => BasItem::Reserved(code),
            },
        })
    }
}

fn finish(kind: Long, data: Vec<u8>) -> BasItem {
    match kind {
        Long::Mbe => BasItem::Mbe(data),
        Long::NsCap => BasItem::NonStandard {
            capability: true,
            data,
        },
        Long::NsComm => BasItem::NonStandard {
            capability: false,
            data,
        },
    }
}

/// Parses a whole sequence of codes.
pub fn parse_all(codes: &[BasCode]) -> Vec<BasItem> {
    let mut p = BasParser::new();
    codes.iter().filter_map(|&c| p.push(c)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codes::*;

    #[test]
    fn items_roundtrip_through_codes() {
        let items = vec![
            BasItem::CapMark,
            BasItem::Capability(CAP_ALAW),
            BasItem::Mbe(vec![1, 2, 3]),
            BasItem::NonStandard {
                capability: true,
                data: vec![0x82, 0, 0x11],
            },
            BasItem::CapMark,
            BasItem::Command(AUDIO_G728),
            BasItem::Ci(ControlIndication::Vcu),
            BasItem::Ci(ControlIndication::Vis),
            BasItem::Sbe {
                table: ESC_HSD,
                value: 7,
            },
            BasItem::Mbe(vec![]),
        ];
        let codes: Vec<BasCode> = items.iter().flat_map(|i| i.to_codes()).collect();
        assert_eq!(parse_all(&codes), items);
    }

    #[test]
    fn mbe_body_bytes_are_not_interpreted() {
        // A capability marker inside an MBE body is data.
        let codes = [START_MBE, BasCode(2), CAP_MARK, VCU, AUDIO_G728];
        assert_eq!(
            parse_all(&codes),
            vec![
                BasItem::Mbe(vec![CAP_MARK.0, VCU.0]),
                BasItem::Command(AUDIO_G728)
            ]
        );
    }
}
