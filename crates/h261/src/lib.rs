//! ITU-T H.261 transport helpers for the H.320 gateway.
//!
//! The gateway never decodes video. It moves the H.261 bitstream between
//! two wrappings:
//!
//! * On the ISDN side, H.261 video travels inside the H.221 video channel
//!   wrapped in the BCH(511,493) error-correction framing of H.261 clause
//!   5.4. [`fec::Decoder`] finds the framing, corrects errors and strips it.
//!   [`fec::Encoder`] adds it, inserting fill frames when no video is ready.
//! * On the IP side, H.261 travels in RTP with the 4-byte payload header of
//!   RFC 4587. [`rtp::Packetizer`] cuts the raw bitstream into payloads at
//!   GOB start codes, and between macroblocks (found by [`mb`]) where a GOB
//!   is too big for one packet. [`rtp::Depacketizer`] joins payloads back into a
//!   bitstream and resynchronises after packet loss.
//!
//! Bit order: the first bit sent is the most significant bit of a byte,
//! as in H.221, H.261 and RFC 4587.
//!
//! Sources: ITU-T H.261 (03/93) and RFC 4587.

pub mod bch;
pub mod bits;
pub mod fec;
pub mod mb;
pub mod rtp;

pub use bits::BitBuf;
pub use fec::{Decoder as FecDecoder, Encoder as FecEncoder, FecEvent};
pub use rtp::{Depacketizer, H261Header, Packet, Packetizer};
