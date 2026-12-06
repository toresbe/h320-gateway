//! Q.931 information elements (codeset 0, as used by ETSI DSS1 on a
//! basic-rate interface), with typed forms for the ones the gateway reads
//! or writes and a raw form for everything else.

use super::{Cause, DecodeError};
use crate::port::BChannelId;

/// Information element identifiers (codeset 0).
pub mod id {
    pub const SHIFT: u8 = 0x90;
    pub const MORE_DATA: u8 = 0xA0;
    pub const SENDING_COMPLETE: u8 = 0xA1;
    pub const BEARER_CAPABILITY: u8 = 0x04;
    pub const CAUSE: u8 = 0x08;
    pub const CALL_STATE: u8 = 0x14;
    pub const CHANNEL_ID: u8 = 0x18;
    pub const PROGRESS: u8 = 0x1E;
    pub const NOTIFICATION: u8 = 0x27;
    pub const DISPLAY: u8 = 0x28;
    pub const DATE_TIME: u8 = 0x29;
    pub const KEYPAD: u8 = 0x2C;
    pub const SIGNAL: u8 = 0x34;
    pub const CALLING_NUMBER: u8 = 0x6C;
    pub const CALLING_SUBADDRESS: u8 = 0x6D;
    pub const CALLED_NUMBER: u8 = 0x70;
    pub const CALLED_SUBADDRESS: u8 = 0x71;
    pub const RESTART_INDICATOR: u8 = 0x79;
    pub const LLC: u8 = 0x7C;
    pub const HLC: u8 = 0x7D;
}

/// Information transfer capability (bearer capability octet 3).
pub mod itc {
    pub const SPEECH: u8 = 0x00;
    pub const UNRESTRICTED_DIGITAL: u8 = 0x08;
    pub const RESTRICTED_DIGITAL: u8 = 0x09;
    pub const AUDIO_3K1: u8 = 0x10;
    /// "Unrestricted digital information with tones/announcements"
    /// (formerly 7 kHz audio).
    pub const UNRESTRICTED_DIGITAL_TONES: u8 = 0x11;
    pub const VIDEO: u8 = 0x18;
}

/// High layer characteristics identification (HLC octet 4) and the
/// extended audiovisual characteristics (octet 4a), as EN 300 403-1
/// V1.3.2 modifies table 4-15/Q.931.
pub mod hlc {
    pub const TELEPHONY: u8 = 0x01;
    pub const FAX_G23: u8 = 0x04;
    pub const FAX_G4: u8 = 0x21;
    /// Audio visual videotelephony (F.720, F.721).
    pub const VIDEOTELEPHONY: u8 = 0x60;
    /// Videoconferencing (F.730).
    pub const VIDEOCONFERENCING: u8 = 0x61;
    /// Audiographic conferencing (F.710, F.711).
    pub const AUDIOGRAPHIC: u8 = 0x62;
    /// Octet 4a: capability set of the initial channel of H.221.
    pub const EXT_H221_INITIAL: u8 = 0x01;
    /// Octet 4a: capability set of a subsequent channel of H.221. A
    /// terminal that sends this is adding a channel to a call in progress.
    pub const EXT_H221_SUBSEQUENT: u8 = 0x02;
    /// Octet 4a: initial channel associated with an active 3.1 kHz audio
    /// or speech call.
    pub const EXT_H221_INITIAL_WITH_AUDIO: u8 = 0x21;
}

/// High layer compatibility (Q.931 4.5.17), ITU-T coding with a high
/// layer protocol profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hlc {
    /// See [`hlc`].
    pub characteristics: u8,
    /// Octet 4a, sent with the audiovisual characteristics.
    pub extended: Option<u8>,
}

impl Hlc {
    pub fn new(characteristics: u8) -> Self {
        Hlc {
            characteristics,
            extended: None,
        }
    }

    /// Videotelephony for one H.221 channel: the initial channel or a
    /// subsequent one.
    pub fn h221_videotelephony(subsequent: bool) -> Self {
        Hlc {
            characteristics: hlc::VIDEOTELEPHONY,
            extended: Some(if subsequent {
                hlc::EXT_H221_SUBSEQUENT
            } else {
                hlc::EXT_H221_INITIAL
            }),
        }
    }

    /// Parse the contents of a codeset 0 HLC element. Only ITU-T coding
    /// is typed.
    pub fn decode(d: &[u8]) -> Option<Self> {
        let o3 = *d.first()?;
        if (o3 >> 5) & 0x03 != 0 {
            return None;
        }
        let o4 = *d.get(1)?;
        let extended = if o4 & 0x80 == 0 {
            d.get(2).map(|o| o & 0x7F)
        } else {
            None
        };
        Some(Hlc {
            characteristics: o4 & 0x7F,
            extended,
        })
    }

    /// Whether octet 4a says this is a subsequent H.221 channel.
    pub fn is_subsequent_channel(&self) -> bool {
        self.extended == Some(hlc::EXT_H221_SUBSEQUENT)
    }

    pub fn to_ie(self) -> Ie {
        let mut data = vec![0x91];
        match self.extended {
            Some(e) => {
                data.push(self.characteristics & 0x7F);
                data.push(0x80 | e);
            }
            None => data.push(0x80 | self.characteristics),
        }
        Ie::Raw {
            codeset: 0,
            id: id::HLC,
            data,
        }
    }
}

/// Bearer capability (Q.931 4.5.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BearerCapability {
    /// Coding standard (octet 3 bits 7-6); 0 = ITU-T.
    pub coding: u8,
    /// Information transfer capability, see [`itc`].
    pub itc: u8,
    /// Transfer mode (octet 4 bits 7-6); 0 = circuit.
    pub mode: u8,
    /// Information transfer rate (octet 4 bits 5-1); 0x10 = 64 kbit/s,
    /// 0x18 = multirate.
    pub rate: u8,
    /// Rate multiplier (octet 4.1), present only when `rate` is multirate.
    pub multiplier: Option<u8>,
    /// User information layer 1 protocol (octet 5 bits 5-1), e.g. 0x02
    /// for G.711 µ-law, 0x03 for A-law, 0x05 for H.221/H.242.
    pub layer1: Option<u8>,
    /// Octets 5a-5d (rate adaption details), kept verbatim.
    pub layer1_ext: Vec<u8>,
    /// Octets 6 and 7 (layer 2 and 3 protocols), kept verbatim.
    pub rest: Vec<u8>,
}

impl BearerCapability {
    pub const RATE_64K: u8 = 0x10;
    pub const RATE_MULTI: u8 = 0x18;
    /// User information layer 1: Recommendations H.221 and H.242.
    pub const L1_H221: u8 = 0x05;
    pub const L1_ALAW: u8 = 0x03;

    /// 64 kbit/s unrestricted digital information, circuit mode: the
    /// bearer for one channel of an H.320 call.
    pub fn unrestricted_64k() -> Self {
        BearerCapability {
            coding: 0,
            itc: itc::UNRESTRICTED_DIGITAL,
            mode: 0,
            rate: Self::RATE_64K,
            multiplier: None,
            layer1: None,
            layer1_ext: Vec::new(),
            rest: Vec::new(),
        }
    }

    /// Speech, 64 kbit/s, A-law.
    pub fn speech_alaw() -> Self {
        BearerCapability {
            coding: 0,
            itc: itc::SPEECH,
            mode: 0,
            rate: Self::RATE_64K,
            multiplier: None,
            layer1: Some(Self::L1_ALAW),
            layer1_ext: Vec::new(),
            rest: Vec::new(),
        }
    }

    pub fn is_unrestricted_digital(&self) -> bool {
        self.itc == itc::UNRESTRICTED_DIGITAL || self.itc == itc::UNRESTRICTED_DIGITAL_TONES
    }

    fn decode(d: &[u8]) -> Result<Self, DecodeError> {
        if d.len() < 2 {
            return Err(DecodeError::BadIe(id::BEARER_CAPABILITY));
        }
        let mut bc = BearerCapability {
            coding: (d[0] >> 5) & 0x03,
            itc: d[0] & 0x1F,
            mode: (d[1] >> 5) & 0x03,
            rate: d[1] & 0x1F,
            multiplier: None,
            layer1: None,
            layer1_ext: Vec::new(),
            rest: Vec::new(),
        };
        let mut i = 2;
        if bc.rate == Self::RATE_MULTI {
            bc.multiplier = Some(d.get(i).ok_or(DecodeError::BadIe(id::BEARER_CAPABILITY))? & 0x7F);
            i += 1;
        }
        // Octet 5 is identified by layer identification 01 in bits 7-6.
        if let Some(&o5) = d.get(i) {
            if (o5 >> 5) & 0x03 == 0x01 {
                bc.layer1 = Some(o5 & 0x1F);
                // Octets 5a.. follow while octet 5 has its extension bit clear.
                let mut ext = o5 & 0x80 == 0;
                i += 1;
                while ext && i < d.len() {
                    bc.layer1_ext.push(d[i]);
                    ext = d[i] & 0x80 == 0;
                    i += 1;
                }
            }
        }
        bc.rest.extend_from_slice(&d[i.min(d.len())..]);
        Ok(bc)
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.push(0x80 | (self.coding & 0x03) << 5 | (self.itc & 0x1F));
        match self.multiplier {
            Some(m) => {
                out.push((self.mode & 0x03) << 5 | (self.rate & 0x1F));
                out.push(0x80 | m);
            }
            None => out.push(0x80 | (self.mode & 0x03) << 5 | (self.rate & 0x1F)),
        }
        if let Some(l1) = self.layer1 {
            // Extension bit clear when octets 5a.. follow.
            let ext = if self.layer1_ext.is_empty() { 0x80 } else { 0 };
            out.push(ext | 0x20 | (l1 & 0x1F));
            out.extend_from_slice(&self.layer1_ext);
        }
        out.extend_from_slice(&self.rest);
    }
}

/// Channel selection in a basic-rate channel identification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelSelection {
    NoChannel,
    B(BChannelId),
    Any,
}

/// Channel identification (Q.931 4.5.13), basic-rate form only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelId {
    /// True: only the indicated channel is acceptable. False: preferred.
    pub exclusive: bool,
    /// The D-channel itself is indicated (packet mode); unused here.
    pub d_channel: bool,
    pub selection: ChannelSelection,
}

impl ChannelId {
    pub fn exclusive(ch: BChannelId) -> Self {
        ChannelId {
            exclusive: true,
            d_channel: false,
            selection: ChannelSelection::B(ch),
        }
    }

    pub fn any() -> Self {
        ChannelId {
            exclusive: false,
            d_channel: false,
            selection: ChannelSelection::Any,
        }
    }

    fn decode(d: &[u8]) -> Result<Option<Self>, DecodeError> {
        let o3 = *d.first().ok_or(DecodeError::BadIe(id::CHANNEL_ID))?;
        // Bit 7: interface identifier present; bit 6: interface type
        // (1 = primary rate). Only the plain basic-rate form is typed.
        if o3 & 0x60 != 0 {
            return Ok(None);
        }
        let selection = match o3 & 0x03 {
            0 => ChannelSelection::NoChannel,
            1 => ChannelSelection::B(BChannelId::B1),
            2 => ChannelSelection::B(BChannelId::B2),
            _ => ChannelSelection::Any,
        };
        Ok(Some(ChannelId {
            exclusive: o3 & 0x08 != 0,
            d_channel: o3 & 0x04 != 0,
            selection,
        }))
    }

    fn encode(&self, out: &mut Vec<u8>) {
        let sel = match self.selection {
            ChannelSelection::NoChannel => 0,
            ChannelSelection::B(b) => b.number(),
            ChannelSelection::Any => 3,
        };
        out.push(0x80 | (self.exclusive as u8) << 3 | (self.d_channel as u8) << 2 | sel);
    }
}

/// Calling or called party number (Q.931 4.5.8 and 4.5.10).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PartyNumber {
    /// Type of number (octet 3 bits 7-5); 0 = unknown.
    pub ton: u8,
    /// Numbering plan (octet 3 bits 4-1); 1 = E.164, 0 = unknown.
    pub npi: u8,
    /// Octet 3a for calling numbers: (presentation, screening).
    pub presentation: Option<(u8, u8)>,
    /// IA5 digits.
    pub digits: String,
}

impl PartyNumber {
    pub fn unknown(digits: &str) -> Self {
        PartyNumber {
            ton: 0,
            npi: 1,
            presentation: None,
            digits: digits.to_string(),
        }
    }

    fn decode(ie: u8, d: &[u8]) -> Result<Self, DecodeError> {
        let o3 = *d.first().ok_or(DecodeError::BadIe(ie))?;
        let mut n = PartyNumber {
            ton: (o3 >> 4) & 0x07,
            npi: o3 & 0x0F,
            presentation: None,
            digits: String::new(),
        };
        let mut i = 1;
        if o3 & 0x80 == 0 {
            let o3a = *d.get(1).ok_or(DecodeError::BadIe(ie))?;
            n.presentation = Some(((o3a >> 5) & 0x03, o3a & 0x03));
            i = 2;
        }
        n.digits = d[i..].iter().map(|&c| (c & 0x7F) as char).collect();
        Ok(n)
    }

    fn encode(&self, out: &mut Vec<u8>) {
        let o3 = (self.ton & 0x07) << 4 | (self.npi & 0x0F);
        match self.presentation {
            Some((p, s)) => {
                out.push(o3);
                out.push(0x80 | (p & 0x03) << 5 | (s & 0x03));
            }
            None => out.push(0x80 | o3),
        }
        out.extend(self.digits.bytes().map(|c| c & 0x7F));
    }
}

/// Progress indicator (Q.931 4.5.23).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub location: u8,
    /// 1 = not end-to-end ISDN, 2 = destination non-ISDN, 3 = origin
    /// non-ISDN, 8 = in-band information available.
    pub description: u8,
}

/// One information element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ie {
    SendingComplete,
    BearerCapability(BearerCapability),
    Cause(Cause),
    CallState(u8),
    ChannelId(ChannelId),
    Progress(Progress),
    Display(String),
    Keypad(String),
    Signal(u8),
    CallingNumber(PartyNumber),
    CalledNumber(PartyNumber),
    /// Anything else, including all elements outside codeset 0. `id` is
    /// the identifier octet; single-octet elements have empty `data`.
    Raw {
        codeset: u8,
        id: u8,
        data: Vec<u8>,
    },
}

impl Ie {
    pub fn id(&self) -> u8 {
        match self {
            Ie::SendingComplete => id::SENDING_COMPLETE,
            Ie::BearerCapability(_) => id::BEARER_CAPABILITY,
            Ie::Cause(_) => id::CAUSE,
            Ie::CallState(_) => id::CALL_STATE,
            Ie::ChannelId(_) => id::CHANNEL_ID,
            Ie::Progress(_) => id::PROGRESS,
            Ie::Display(_) => id::DISPLAY,
            Ie::Keypad(_) => id::KEYPAD,
            Ie::Signal(_) => id::SIGNAL,
            Ie::CallingNumber(_) => id::CALLING_NUMBER,
            Ie::CalledNumber(_) => id::CALLED_NUMBER,
            Ie::Raw { id, .. } => *id,
        }
    }

    fn codeset(&self) -> u8 {
        match self {
            Ie::Raw { codeset, .. } => *codeset,
            _ => 0,
        }
    }

    /// Decode a variable-length codeset 0 element from its contents.
    pub(crate) fn decode_variable(codeset: u8, ie: u8, d: &[u8]) -> Result<Ie, DecodeError> {
        if codeset != 0 {
            return Ok(Ie::Raw {
                codeset,
                id: ie,
                data: d.to_vec(),
            });
        }
        let text = |d: &[u8]| d.iter().map(|&c| (c & 0x7F) as char).collect::<String>();
        Ok(match ie {
            id::BEARER_CAPABILITY => Ie::BearerCapability(BearerCapability::decode(d)?),
            id::CAUSE => Ie::Cause(Cause::decode(d)?),
            id::CALL_STATE => Ie::CallState(*d.first().ok_or(DecodeError::BadIe(ie))? & 0x3F),
            id::CHANNEL_ID => match ChannelId::decode(d)? {
                Some(c) => Ie::ChannelId(c),
                None => Ie::Raw {
                    codeset,
                    id: ie,
                    data: d.to_vec(),
                },
            },
            id::PROGRESS => {
                if d.len() < 2 {
                    return Err(DecodeError::BadIe(ie));
                }
                Ie::Progress(Progress {
                    location: d[0] & 0x0F,
                    description: d[1] & 0x7F,
                })
            }
            id::DISPLAY => Ie::Display(text(d)),
            id::KEYPAD => Ie::Keypad(text(d)),
            id::SIGNAL => Ie::Signal(*d.first().ok_or(DecodeError::BadIe(ie))?),
            id::CALLING_NUMBER => Ie::CallingNumber(PartyNumber::decode(ie, d)?),
            id::CALLED_NUMBER => Ie::CalledNumber(PartyNumber::decode(ie, d)?),
            _ => Ie::Raw {
                codeset,
                id: ie,
                data: d.to_vec(),
            },
        })
    }

    /// Append the element, with a non-locking shift first if it belongs
    /// to another codeset.
    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        let cs = self.codeset();
        if cs != 0 {
            out.push(id::SHIFT | 0x08 | (cs & 0x07));
        }
        let ie = self.id();
        out.push(ie);
        if ie & 0x80 != 0 {
            return; // single-octet element
        }
        let len_at = out.len();
        out.push(0);
        match self {
            Ie::SendingComplete => unreachable!(),
            Ie::BearerCapability(bc) => bc.encode(out),
            Ie::Cause(c) => c.encode(out),
            Ie::CallState(s) => out.push(s & 0x3F),
            Ie::ChannelId(c) => c.encode(out),
            Ie::Progress(p) => {
                out.push(0x80 | (p.location & 0x0F));
                out.push(0x80 | p.description);
            }
            Ie::Display(s) | Ie::Keypad(s) => out.extend(s.bytes().map(|c| c & 0x7F)),
            Ie::Signal(s) => out.push(*s),
            Ie::CallingNumber(n) | Ie::CalledNumber(n) => n.encode(out),
            Ie::Raw { data, .. } => out.extend_from_slice(data),
        }
        out[len_at] = (out.len() - len_at - 1) as u8;
    }
}

/// A HLC element for the given characteristics (ITU-T coding, high layer
/// protocol profile interpretation).
pub fn high_layer_compat(characteristics: u8) -> Ie {
    Hlc::new(characteristics).to_ie()
}
