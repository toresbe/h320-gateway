//! Q.931 message coding (ITU-T Q.931 clause 4, ETSI EN 300 403 for DSS1).
//!
//! Only the general message format is implemented here: protocol
//! discriminator, call reference, message type and information elements.
//! What each message must contain is the call-control layer's business
//! ([`crate::dss1`]).

mod cause;
pub mod ie;

pub use cause::{cause_value, location, Cause};
pub use ie::{BearerCapability, ChannelId, ChannelSelection, Hlc, Ie, PartyNumber, Progress};

use std::fmt;

/// Protocol discriminator for Q.931 user-network call control.
pub const PROTOCOL_DISCRIMINATOR: u8 = 0x08;

/// Q.931 message types (4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MessageType {
    Alerting,
    CallProceeding,
    Connect,
    ConnectAck,
    Progress,
    Setup,
    SetupAck,
    Resume,
    ResumeAck,
    ResumeReject,
    Suspend,
    SuspendAck,
    SuspendReject,
    Disconnect,
    Release,
    ReleaseComplete,
    Restart,
    RestartAck,
    Facility,
    Information,
    Notify,
    Status,
    StatusEnquiry,
    Other(u8),
}

impl MessageType {
    pub fn code(self) -> u8 {
        use MessageType::*;
        match self {
            Alerting => 0x01,
            CallProceeding => 0x02,
            Connect => 0x07,
            ConnectAck => 0x0F,
            Progress => 0x03,
            Setup => 0x05,
            SetupAck => 0x0D,
            Resume => 0x26,
            ResumeAck => 0x2E,
            ResumeReject => 0x22,
            Suspend => 0x25,
            SuspendAck => 0x2D,
            SuspendReject => 0x21,
            Disconnect => 0x45,
            Release => 0x4D,
            ReleaseComplete => 0x5A,
            Restart => 0x46,
            RestartAck => 0x4E,
            Facility => 0x62,
            Information => 0x7B,
            Notify => 0x6E,
            Status => 0x7D,
            StatusEnquiry => 0x75,
            Other(c) => c,
        }
    }

    pub fn from_code(c: u8) -> Self {
        use MessageType::*;
        [
            Alerting,
            CallProceeding,
            Connect,
            ConnectAck,
            Progress,
            Setup,
            SetupAck,
            Resume,
            ResumeAck,
            ResumeReject,
            Suspend,
            SuspendAck,
            SuspendReject,
            Disconnect,
            Release,
            ReleaseComplete,
            Restart,
            RestartAck,
            Facility,
            Information,
            Notify,
            Status,
            StatusEnquiry,
        ]
        .into_iter()
        .find(|m| m.code() == c)
        .unwrap_or(Other(c))
    }
}

/// A call reference (4.3). Basic-rate interfaces use a one-octet call
/// reference with a 7-bit value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CallRef {
    /// The call reference value, without the flag.
    pub value: u16,
    /// Length of the value in octets: 0 (dummy), 1 (basic rate) or 2.
    pub len: u8,
    /// The flag bit. False: the message is sent by the side that chose the
    /// call reference. True: it is sent to that side.
    pub flag: bool,
}

impl CallRef {
    /// A one-octet call reference.
    pub fn bri(value: u8, flag: bool) -> Self {
        CallRef {
            value: (value & 0x7F) as u16,
            len: 1,
            flag,
        }
    }

    /// The global call reference (value 0), for RESTART and similar.
    pub fn global(flag: bool) -> Self {
        CallRef {
            value: 0,
            len: 1,
            flag,
        }
    }

    pub fn dummy() -> Self {
        CallRef {
            value: 0,
            len: 0,
            flag: false,
        }
    }

    pub fn is_global(&self) -> bool {
        self.len > 0 && self.value == 0
    }
}

/// A decoded Q.931 message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub call_ref: CallRef,
    pub msg_type: MessageType,
    pub ies: Vec<Ie>,
}

/// Why a frame could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    TooShort,
    /// Not a Q.931 call control message.
    WrongProtocol(u8),
    BadCallRef,
    /// An element's length runs past the end of the message.
    Truncated(u8),
    /// An element's contents are malformed.
    BadIe(u8),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::TooShort => write!(f, "message too short"),
            DecodeError::WrongProtocol(p) => write!(f, "protocol discriminator {p:#04x}"),
            DecodeError::BadCallRef => write!(f, "invalid call reference"),
            DecodeError::Truncated(i) => write!(f, "element {i:#04x} truncated"),
            DecodeError::BadIe(i) => write!(f, "element {i:#04x} malformed"),
        }
    }
}

impl std::error::Error for DecodeError {}

impl Message {
    pub fn new(call_ref: CallRef, msg_type: MessageType) -> Self {
        Message {
            call_ref,
            msg_type,
            ies: Vec::new(),
        }
    }

    pub fn with(mut self, ie: Ie) -> Self {
        self.ies.push(ie);
        self
    }

    pub fn with_opt(mut self, ie: Option<Ie>) -> Self {
        self.ies.extend(ie);
        self
    }

    /// Decode a frame. Elements with malformed contents are kept as
    /// [`Ie::Raw`] rather than failing the whole message, so the call
    /// layer can answer with cause 100 if it needs the element.
    pub fn decode(frame: &[u8]) -> Result<Message, DecodeError> {
        if frame.len() < 3 {
            return Err(DecodeError::TooShort);
        }
        if frame[0] != PROTOCOL_DISCRIMINATOR {
            return Err(DecodeError::WrongProtocol(frame[0]));
        }
        let crlen = (frame[1] & 0x0F) as usize;
        if crlen > 2 || frame[1] & 0xF0 != 0 {
            return Err(DecodeError::BadCallRef);
        }
        if frame.len() < 3 + crlen {
            return Err(DecodeError::TooShort);
        }
        let call_ref = match crlen {
            0 => CallRef::dummy(),
            1 => CallRef {
                value: (frame[2] & 0x7F) as u16,
                len: 1,
                flag: frame[2] & 0x80 != 0,
            },
            _ => CallRef {
                value: ((frame[2] & 0x7F) as u16) << 8 | frame[3] as u16,
                len: 2,
                flag: frame[2] & 0x80 != 0,
            },
        };
        let mut i = 2 + crlen;
        let msg_type = MessageType::from_code(frame[i] & 0x7F);
        i += 1;

        let mut ies = Vec::new();
        let mut locked = 0u8; // locking-shift codeset
        let mut once: Option<u8> = None; // non-locking shift for next element
        while i < frame.len() {
            let ie = frame[i];
            let codeset = once.take().unwrap_or(locked);
            if ie & 0x80 != 0 {
                i += 1;
                if ie & 0xF0 == ie::id::SHIFT {
                    if ie & 0x08 != 0 {
                        once = Some(ie & 0x07);
                    } else {
                        locked = ie & 0x07;
                    }
                } else if codeset == 0 && ie == ie::id::SENDING_COMPLETE {
                    ies.push(Ie::SendingComplete);
                } else {
                    ies.push(Ie::Raw {
                        codeset,
                        id: ie,
                        data: Vec::new(),
                    });
                }
                continue;
            }
            let len = *frame.get(i + 1).ok_or(DecodeError::Truncated(ie))? as usize;
            let data = frame
                .get(i + 2..i + 2 + len)
                .ok_or(DecodeError::Truncated(ie))?;
            ies.push(Ie::decode_variable(codeset, ie, data).unwrap_or(Ie::Raw {
                codeset,
                id: ie,
                data: data.to_vec(),
            }));
            i += 2 + len;
        }
        Ok(Message {
            call_ref,
            msg_type,
            ies,
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(32);
        out.push(PROTOCOL_DISCRIMINATOR);
        let cr = self.call_ref;
        out.push(cr.len);
        let flag = if cr.flag { 0x80 } else { 0 };
        match cr.len {
            0 => {}
            1 => out.push(flag | (cr.value as u8 & 0x7F)),
            _ => {
                out.push(flag | ((cr.value >> 8) as u8 & 0x7F));
                out.push(cr.value as u8);
            }
        }
        out.push(self.msg_type.code());
        for ie in &self.ies {
            ie.encode(&mut out);
        }
        out
    }

    pub fn bearer(&self) -> Option<&BearerCapability> {
        self.ies.iter().find_map(|ie| match ie {
            Ie::BearerCapability(b) => Some(b),
            _ => None,
        })
    }

    pub fn channel_id(&self) -> Option<&ChannelId> {
        self.ies.iter().find_map(|ie| match ie {
            Ie::ChannelId(c) => Some(c),
            _ => None,
        })
    }

    pub fn cause(&self) -> Option<&Cause> {
        self.ies.iter().find_map(|ie| match ie {
            Ie::Cause(c) => Some(c),
            _ => None,
        })
    }

    pub fn called(&self) -> Option<&PartyNumber> {
        self.ies.iter().find_map(|ie| match ie {
            Ie::CalledNumber(n) => Some(n),
            _ => None,
        })
    }

    pub fn calling(&self) -> Option<&PartyNumber> {
        self.ies.iter().find_map(|ie| match ie {
            Ie::CallingNumber(n) => Some(n),
            _ => None,
        })
    }

    /// The first ITU-T coded High layer compatibility element.
    pub fn hlc(&self) -> Option<Hlc> {
        self.ies.iter().find_map(|ie| match ie {
            Ie::Raw {
                codeset: 0,
                id,
                data,
            } if *id == ie::id::HLC => Hlc::decode(data),
            _ => None,
        })
    }

    pub fn keypad(&self) -> Option<&str> {
        self.ies.iter().find_map(|ie| match ie {
            Ie::Keypad(k) => Some(k.as_str()),
            _ => None,
        })
    }

    pub fn sending_complete(&self) -> bool {
        self.ies.iter().any(|ie| matches!(ie, Ie::SendingComplete))
    }

    /// The first codeset 0 element with this identifier, raw or typed.
    pub fn find(&self, id: u8) -> Option<&Ie> {
        self.ies
            .iter()
            .find(|ie| ie.id() == id && !matches!(ie, Ie::Raw { codeset, .. } if *codeset != 0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::port::BChannelId;

    #[test]
    fn decode_typical_bri_setup() {
        // SETUP from a terminal: CR 0x01, BC unrestricted 64k, channel any,
        // called number "1234", sending complete.
        let frame = [
            0x08, 0x01, 0x01, 0x05, //
            0x04, 0x02, 0x88, 0x90, //
            0x18, 0x01, 0x83, //
            0x70, 0x05, 0x81, b'1', b'2', b'3', b'4', //
            0xA1,
        ];
        let m = Message::decode(&frame).unwrap();
        assert_eq!(m.call_ref, CallRef::bri(1, false));
        assert_eq!(m.msg_type, MessageType::Setup);
        assert_eq!(m.bearer(), Some(&BearerCapability::unrestricted_64k()));
        assert_eq!(m.channel_id(), Some(&ChannelId::any()));
        assert_eq!(m.called().unwrap().digits, "1234");
        assert!(m.sending_complete());
        assert_eq!(m.encode(), frame);
    }

    #[test]
    fn roundtrip_all_typed_elements() {
        let m = Message::new(CallRef::bri(0x45, true), MessageType::Disconnect)
            .with(Ie::BearerCapability(BearerCapability::speech_alaw()))
            .with(Ie::ChannelId(ChannelId::exclusive(BChannelId::B2)))
            .with(Ie::Cause(Cause::new(cause_value::NORMAL_CLEARING)))
            .with(Ie::CallState(12))
            .with(Ie::Progress(Progress {
                location: 1,
                description: 8,
            }))
            .with(Ie::Display("hello".into()))
            .with(Ie::Keypad("*1#".into()))
            .with(Ie::Signal(0x3F))
            .with(Ie::CallingNumber(PartyNumber {
                ton: 2,
                npi: 1,
                presentation: Some((0, 3)),
                digits: "2212345".into(),
            }))
            .with(Ie::CalledNumber(PartyNumber::unknown("99")))
            .with(ie::high_layer_compat(ie::hlc::VIDEOTELEPHONY))
            .with(Ie::Raw {
                codeset: 6,
                id: 0x01,
                data: vec![1, 2, 3],
            });
        let bytes = m.encode();
        assert_eq!(Message::decode(&bytes).unwrap(), m);
    }

    #[test]
    fn hlc_with_extended_audiovisual_octet() {
        for h in [
            ie::Hlc::new(ie::hlc::TELEPHONY),
            ie::Hlc::h221_videotelephony(false),
            ie::Hlc::h221_videotelephony(true),
        ] {
            let m = Message::new(CallRef::bri(1, false), MessageType::Setup).with(h.to_ie());
            assert_eq!(Message::decode(&m.encode()).unwrap().hlc(), Some(h));
        }
        let ie = ie::Hlc::h221_videotelephony(true).to_ie();
        assert_eq!(
            ie,
            Ie::Raw {
                codeset: 0,
                id: ie::id::HLC,
                data: vec![0x91, 0x60, 0x82]
            }
        );
    }

    #[test]
    fn multirate_bearer_and_layer1_extension() {
        let bc = BearerCapability {
            coding: 0,
            itc: ie::itc::UNRESTRICTED_DIGITAL,
            mode: 0,
            rate: BearerCapability::RATE_MULTI,
            multiplier: Some(2),
            layer1: Some(BearerCapability::L1_H221),
            layer1_ext: vec![0x01, 0x82],
            rest: vec![0xC2],
        };
        let m = Message::new(CallRef::bri(3, false), MessageType::Setup)
            .with(Ie::BearerCapability(bc.clone()));
        assert_eq!(Message::decode(&m.encode()).unwrap().bearer(), Some(&bc));
    }

    #[test]
    fn shifts() {
        // Locking shift to codeset 5, one element, then a non-locking
        // shift back to 0 would not be allowed; just check codeset 5 sticks.
        let frame = [0x08, 0x01, 0x81, 0x7B, 0x95, 0x01, 0x01, 0xAA, 0x02, 0x00];
        let m = Message::decode(&frame).unwrap();
        assert_eq!(
            m.ies,
            vec![
                Ie::Raw {
                    codeset: 5,
                    id: 0x01,
                    data: vec![0xAA]
                },
                Ie::Raw {
                    codeset: 5,
                    id: 0x02,
                    data: vec![]
                },
            ]
        );
        // Non-locking shift applies to one element only.
        let frame = [0x08, 0x01, 0x81, 0x7B, 0x9E, 0x01, 0x00, 0x2C, 0x01, b'5'];
        let m = Message::decode(&frame).unwrap();
        assert_eq!(m.keypad(), Some("5"));
    }

    #[test]
    fn errors() {
        assert_eq!(Message::decode(&[0x08, 0x01]), Err(DecodeError::TooShort));
        assert_eq!(
            Message::decode(&[0x09, 0x01, 0x01, 0x05]),
            Err(DecodeError::WrongProtocol(0x09))
        );
        assert_eq!(
            Message::decode(&[0x08, 0x01, 0x01, 0x05, 0x70, 0x05, 0x81]),
            Err(DecodeError::Truncated(0x70))
        );
        // Malformed contents stay raw.
        let m = Message::decode(&[0x08, 0x01, 0x01, 0x05, 0x04, 0x01, 0x88]).unwrap();
        assert!(m.bearer().is_none());
        assert!(m.find(ie::id::BEARER_CAPABILITY).is_some());
    }

    #[test]
    fn two_octet_and_dummy_call_refs() {
        let m = Message::new(
            CallRef {
                value: 0x1234,
                len: 2,
                flag: true,
            },
            MessageType::Status,
        );
        assert_eq!(Message::decode(&m.encode()).unwrap(), m);
        let m = Message::new(CallRef::dummy(), MessageType::Facility);
        assert_eq!(m.encode(), vec![0x08, 0x00, 0x62]);
        assert_eq!(Message::decode(&m.encode()).unwrap(), m);
    }
}
