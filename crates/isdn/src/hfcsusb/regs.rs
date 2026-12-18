//! HFC-S USB registers and constants, from Linux `hfcsusb.h` (GPL-2.0,
//! Peter Sprenger and Martin Bachem). Only the values are taken.

pub const CHIP_ID: u8 = 0x16;
pub const CIRM: u8 = 0x00;
pub const USB_SIZE: u8 = 0x07;
pub const USB_SIZE_I: u8 = 0x06;
pub const CLKDEL: u8 = 0x37;
pub const CON_HDLC: u8 = 0xfa;
pub const HDLC_PAR: u8 = 0xfb;
pub const SCTRL: u8 = 0x31;
pub const SCTRL_E: u8 = 0x32;
pub const SCTRL_R: u8 = 0x33;
pub const F_THRES: u8 = 0x0c;
pub const FIFO: u8 = 0x0f;
pub const MST_MODE0: u8 = 0x14;
pub const MST_MODE1: u8 = 0x15;
pub const P_DATA: u8 = 0x1f;
pub const INC_RES_F: u8 = 0x0e;
pub const STATES: u8 = 0x30;

/// What `CHIP_ID` reads on an HFC-S USB.
pub const CHIP_ID_HFCSUSB: u8 = 0x40;

/// CLKDEL in NT mode.
pub const CLKDEL_NT: u8 = 0x6c;

/// `STATES` bits.
pub const STATES_LOAD_STATE: u8 = 0x10;
pub const STATES_ACTIVATE: u8 = 0x20;
pub const STATES_DO_ACTION: u8 = 0x40;
pub const STATES_NT_G2_G3: u8 = 0x80;

/// FIFO fill thresholds that set the report bits in the receive status.
pub const TX_THRESHOLD: u8 = 96;
pub const RX_THRESHOLD: u8 = 64;

/// FIFO numbers.
pub const B1_TX: usize = 0;
pub const B1_RX: usize = 1;
pub const B2_TX: usize = 2;
pub const B2_RX: usize = 3;
pub const D_TX: usize = 4;
pub const D_RX: usize = 5;
pub const PCM_RX: usize = 7;
pub const NUM_FIFOS: usize = 8;

/// Vendor request numbers for register access over endpoint 0.
pub const REQ_WRITE: u8 = 0;
pub const REQ_READ: u8 = 1;

/// A device the driver knows, with its LED wiring (`P_DATA` bits for
/// power, S0, B1 and B2; negative means active low).
#[derive(Debug, Clone, Copy)]
pub struct Model {
    pub vendor: u16,
    pub product: u16,
    pub name: &'static str,
    pub leds: Option<[i16; 4]>,
}

pub const MODELS: &[Model] = &[
    Model {
        vendor: 0x0959,
        product: 0x2bd0,
        name: "ISDN USB TA (Cologne Chip HFC-S USB based)",
        leds: None,
    },
    Model {
        vendor: 0x0675,
        product: 0x1688,
        name: "DrayTek miniVigor 128 USB ISDN TA",
        leds: Some([1, 2, 0, 0]),
    },
    Model {
        vendor: 0x07b0,
        product: 0x0007,
        name: "Billion tiny USB ISDN TA 128",
        leds: Some([0x80, -64, -32, -16]),
    },
    Model {
        vendor: 0x0742,
        product: 0x2008,
        name: "Stollmann USB TA",
        leds: Some([4, 0, 2, 1]),
    },
    Model {
        vendor: 0x0742,
        product: 0x2009,
        name: "Aceex USB ISDN TA",
        leds: Some([4, 0, 2, 1]),
    },
    Model {
        vendor: 0x0742,
        product: 0x200a,
        name: "OEM USB ISDN TA",
        leds: Some([4, 0, 2, 1]),
    },
    Model {
        vendor: 0x08e3,
        product: 0x0301,
        name: "Olitec USB RNIS",
        leds: Some([2, 0, 1, 4]),
    },
    Model {
        vendor: 0x07fa,
        product: 0x0846,
        name: "Bewan Modem RNIS USB",
        leds: Some([0x80, -64, -32, -16]),
    },
    Model {
        vendor: 0x07fa,
        product: 0x0847,
        name: "Djinn Numeris USB",
        leds: Some([0x80, -64, -32, -16]),
    },
    Model {
        vendor: 0x07b0,
        product: 0x0006,
        name: "Twister ISDN TA",
        leds: Some([0x80, -64, -32, -16]),
    },
    Model {
        vendor: 0x071d,
        product: 0x1005,
        name: "Eicon DIVA USB 4.0",
        leds: Some([0x02, 0, 0x01, 0x04]),
    },
    Model {
        vendor: 0x0586,
        product: 0x0102,
        name: "ZyXEL OMNI.NET USB II",
        leds: Some([0x88, -64, -32, -16]),
    },
    Model {
        vendor: 0x1ae7,
        product: 0x0525,
        name: "X-Tensions USB ISDN TA XC-525",
        leds: Some([0x88, -64, -32, -16]),
    },
];

pub fn model(vendor: u16, product: u16) -> Option<&'static Model> {
    MODELS
        .iter()
        .find(|m| m.vendor == vendor && m.product == product)
}

/// LED state machine over `P_DATA`.
#[derive(Debug, Clone, Copy)]
pub struct Leds {
    bits: [i16; 4],
    state: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Led {
    Power = 0,
    S0 = 1,
    B1 = 2,
    B2 = 3,
}

impl Leds {
    pub fn new(bits: [i16; 4]) -> Self {
        Leds { bits, state: 0 }
    }

    /// Set one LED; returns the new `P_DATA` value if it changed.
    pub fn set(&mut self, led: Led, on: bool) -> Option<u8> {
        let b = self.bits[led as usize];
        let old = self.state;
        let mask = b.unsigned_abs() as u8;
        if (b < 0) == on {
            self.state &= !mask;
        } else {
            self.state |= mask;
        }
        (self.state != old).then_some(self.state)
    }

    /// Power on, everything else off.
    pub fn power_on(&mut self) -> u8 {
        self.set(Led::Power, true);
        self.set(Led::S0, false);
        self.set(Led::B1, false);
        self.set(Led::B2, false);
        self.state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minivigor_leds() {
        let mut l = Leds::new(model(0x0675, 0x1688).unwrap().leds.unwrap());
        assert_eq!(l.power_on(), 1);
        assert_eq!(l.set(Led::S0, true), Some(3));
        assert_eq!(l.set(Led::S0, true), None);
        assert_eq!(l.set(Led::S0, false), Some(1));
    }

    #[test]
    fn active_low_leds() {
        let mut l = Leds::new([0x80, -64, -32, -16]);
        // Power on; S0, B1, B2 off means their (active-low) bits set.
        assert_eq!(l.power_on(), 0x80 | 64 | 32 | 16);
        assert_eq!(l.set(Led::S0, true), Some(0x80 | 32 | 16));
    }
}
