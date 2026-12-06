//! BAS code values used by H.242, on top of the ones in [`h221::bas::codes`].
//!
//! Values come from ETS 300 144 §10 (Table 8) and H.230 (1990).
//! SPEC-CHECK: every value here was read from a text extraction of the
//! tables, not the printed tables, and needs confirming against ITU-T H.221
//! Annex A before it is relied on with a real terminal.

use h221::BasCode;

pub use h221::bas::codes::*;

// Attribute 000: audio commands (framed modes).
/// G.711 A-law, framed (mode 0F): audio in bits 1-7.
pub const AUDIO_ALAW_0F: BasCode = BasCode::new(0b000, 18);
/// G.711 mu-law, framed (mode 0F): audio in bits 1-7.
pub const AUDIO_ULAW_0F: BasCode = BasCode::new(0b000, 19);
/// Audio off, unframed.
pub const AUDIO_OFF_U: BasCode = BasCode::new(0b000, 7);
/// Audio off, framed.
pub const AUDIO_OFF_F: BasCode = BasCode::new(0b000, 31);

// Attribute 001: transfer rate commands.
/// Transfer rate `n` x 64 kbit/s, for n = 1..=6.
pub const fn rate(channels: u8) -> BasCode {
    BasCode::new(0b001, channels - 1)
}
/// Loss of the initial channel.
pub const LOSS_IC: BasCode = BasCode::new(0b001, 17);
/// Sent on an additional channel to give its number, n = 2..=6.
pub const fn channel_number(n: u8) -> BasCode {
    BasCode::new(0b001, 16 + n)
}

// Attribute 010: video and other commands.
pub const VIDEO_OFF: BasCode = BasCode::new(0b010, 0);
pub const VIDEO_H261: BasCode = BasCode::new(0b010, 1);
/// Freeze picture request (H.230 VCF).
pub const VCF: BasCode = BasCode::new(0b010, 16);
/// Fast update request (H.230 VCU).
pub const VCU: BasCode = BasCode::new(0b010, 17);
/// Loopback commands (H.230 LCA, LCV, LCD, LCO).
pub const LCA: BasCode = BasCode::new(0b010, 18);
pub const LCV: BasCode = BasCode::new(0b010, 19);
pub const LCD: BasCode = BasCode::new(0b010, 20);
pub const LCO: BasCode = BasCode::new(0b010, 21);

// Attribute 100: audio and transfer rate capabilities.
pub const CAP_NEUTRAL: BasCode = BasCode::new(0b100, 0);
pub const CAP_ALAW: BasCode = BasCode::new(0b100, 1);
pub const CAP_ULAW: BasCode = BasCode::new(0b100, 2);
pub const CAP_G722_64: BasCode = BasCode::new(0b100, 3);
pub const CAP_G722_48: BasCode = BasCode::new(0b100, 4);
/// 16 kbit/s audio, which is G.728 ("Au-16k").
pub const CAP_AU_16K: BasCode = BasCode::new(0b100, 5);
/// Transfer rate capability `n` x 64 kbit/s ("1B" .. "6B"), n = 1..=6.
pub const fn cap_channels(n: u8) -> BasCode {
    BasCode::new(0b100, 15 + n)
}
pub const CAP_RESTRICT: BasCode = BasCode::new(0b100, 22);

// Attribute 101: video, MBE and encryption capabilities.
pub const CAP_QCIF: BasCode = BasCode::new(0b101, 20);
pub const CAP_CIF: BasCode = BasCode::new(0b101, 21);
/// Minimum picture interval `n`/29.97 s, n = 1..=4.
pub const fn cap_mpi(n: u8) -> BasCode {
    BasCode::new(0b101, 21 + n)
}
pub const CAP_ENCRYP: BasCode = BasCode::new(0b101, 30);
pub const CAP_MBE: BasCode = BasCode::new(0b101, 31);

// Attribute 111: escape codes.
/// High speed data table (single byte extension).
pub const ESC_HSD: u8 = 16;
/// H.230 control and indication table (single byte extension).
/// SPEC-CHECK: H.230 (1990) gives (111)[17]; one ETS 300 144 table
/// extraction labels [19] as C&I instead.
pub const ESC_CI: u8 = 17;
/// Capability marker: starts a capability set.
pub const CAP_MARK: BasCode = BasCode::new(0b111, 24);
/// Start of a multiple byte extension.
pub const START_MBE: BasCode = BasCode::new(0b111, 25);
/// Non-standard capability and command.
pub const NS_CAP: BasCode = BasCode::new(0b111, 30);
pub const NS_COMM: BasCode = BasCode::new(0b111, 31);
