//! ITU-T H.221 frame structure for 64 kbit/s audiovisual channels.
//!
//! H.221 is the framing layer of H.320. Each 64 kbit/s B-channel is cut into
//! 80-octet frames (10 ms). Bit 8 of every octet forms the *service channel*
//! (SC), which carries the frame alignment signal (FAS, SC bits 1-8) and the
//! bit-rate allocation signal (BAS, SC bits 9-16). Frames are grouped in
//! sub-multiframes of 2 and multiframes of 16.
//!
//! This crate is pure and I/O-free. Feed received octets to a [`Receiver`],
//! stamp outgoing frames with a [`Transmitter`], line up the channels of a
//! 2B call with a [`Aligner`], and split frames into audio and video with a
//! [`Allocation`].
//!
//! Bit numbering follows H.221: bits 1 to 8 of an octet, bit 1 sent first.
//! In this crate bit 1 is the most significant bit of a `u8`. If the ISDN
//! hardware delivers bytes in the other order, reverse them with
//! [`u8::reverse_bits`] before they reach this crate.
//!
//! Sources: ETSI ETS 300 144 (the European text of H.221). Facts that could
//! not yet be checked against the full tables are marked `SPEC-CHECK`.

pub mod bas;
pub mod bits;
pub mod crc4;
pub mod fas;
pub mod multichannel;
pub mod mux;
pub mod rx;
pub mod tx;

pub use bas::{Attribute, BasCode};
pub use bits::{Frame, OCTETS_PER_FRAME};
pub use multichannel::Aligner;
pub use mux::Allocation;
pub use rx::{Receiver, RxEvent, RxFrame};
pub use tx::Transmitter;
