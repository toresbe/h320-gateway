use super::{ie::id, DecodeError};

/// Cause values (Q.850).
pub mod cause_value {
    pub const UNALLOCATED_NUMBER: u8 = 1;
    pub const CHANNEL_UNACCEPTABLE: u8 = 6;
    pub const NORMAL_CLEARING: u8 = 16;
    pub const USER_BUSY: u8 = 17;
    pub const NO_USER_RESPONDING: u8 = 18;
    pub const NO_ANSWER: u8 = 19;
    pub const CALL_REJECTED: u8 = 21;
    pub const NON_SELECTED_USER_CLEARING: u8 = 26;
    pub const DESTINATION_OUT_OF_ORDER: u8 = 27;
    pub const INVALID_NUMBER_FORMAT: u8 = 28;
    pub const RESPONSE_TO_STATUS_ENQUIRY: u8 = 30;
    pub const NORMAL_UNSPECIFIED: u8 = 31;
    pub const NO_CIRCUIT_AVAILABLE: u8 = 34;
    pub const TEMPORARY_FAILURE: u8 = 41;
    pub const CHANNEL_NOT_AVAILABLE: u8 = 44;
    pub const RESOURCE_UNAVAILABLE: u8 = 47;
    pub const BEARER_NOT_IMPLEMENTED: u8 = 65;
    pub const INVALID_CALL_REFERENCE: u8 = 81;
    pub const INCOMPATIBLE_DESTINATION: u8 = 88;
    pub const MANDATORY_IE_MISSING: u8 = 96;
    pub const MESSAGE_TYPE_NONEXISTENT: u8 = 97;
    pub const INVALID_IE_CONTENTS: u8 = 100;
    pub const WRONG_MESSAGE_FOR_STATE: u8 = 101;
    pub const RECOVERY_ON_TIMER_EXPIRY: u8 = 102;
    pub const PROTOCOL_ERROR: u8 = 111;
    pub const INTERWORKING: u8 = 127;
}

/// Cause locations (Q.850 2.2.3).
pub mod location {
    pub const USER: u8 = 0;
    /// Private network serving the local user: what the gateway is.
    pub const PRIVATE_LOCAL: u8 = 1;
    pub const PUBLIC_LOCAL: u8 = 2;
    pub const BEYOND_INTERWORKING: u8 = 10;
}

/// Cause information element (Q.931 4.5.12, Q.850).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cause {
    pub coding: u8,
    pub location: u8,
    pub value: u8,
    pub diagnostics: Vec<u8>,
}

impl Cause {
    /// A cause from the gateway (location: private network, local user).
    pub fn new(value: u8) -> Self {
        Cause {
            coding: 0,
            location: location::PRIVATE_LOCAL,
            value,
            diagnostics: Vec::new(),
        }
    }

    pub fn with_diagnostics(mut self, d: &[u8]) -> Self {
        self.diagnostics = d.to_vec();
        self
    }

    pub(crate) fn decode(d: &[u8]) -> Result<Self, DecodeError> {
        let o3 = *d.first().ok_or(DecodeError::BadIe(id::CAUSE))?;
        let mut i = 1;
        if o3 & 0x80 == 0 {
            i += 1; // octet 3a: recommendation
        }
        let o4 = *d.get(i).ok_or(DecodeError::BadIe(id::CAUSE))?;
        Ok(Cause {
            coding: (o3 >> 5) & 0x03,
            location: o3 & 0x0F,
            value: o4 & 0x7F,
            diagnostics: d[i + 1..].to_vec(),
        })
    }

    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        out.push(0x80 | (self.coding & 0x03) << 5 | (self.location & 0x0F));
        out.push(0x80 | self.value);
        out.extend_from_slice(&self.diagnostics);
    }
}
