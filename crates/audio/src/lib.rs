//! Audio for the H.320 gateway.
//!
//! The Vision 600 sends audio inside the H.221 frame in one of these modes,
//! chosen through H.242. The IP side (Asterisk) gets PCMA or G.722.
//!
//! | H.221 audio mode | Bits per octet | Towards Asterisk | Module |
//! | --- | --- | --- | --- |
//! | G.711 A-law, unframed | 8 | PCMA, unchanged | [`alaw`] |
//! | G.711 A-law, 56 kbit/s | 7 | PCMA, bit 8 filled in | [`alaw`] |
//! | G.722, 64 kbit/s (unframed) | 8 | G.722, unchanged | [`g722`] |
//! | G.722, 56 or 48 kbit/s | 7 or 6 | G.722 at 64, low bits filled in | [`g722`] |
//! | G.728, 16 kbit/s | 2 | decoded, then PCMA | [`g728`] |
//!
//! The G.728 and G.722 codecs are checked against their ITU test vectors
//! by `tests/itu_vectors.rs` and `tests/itu_g722.rs` (vectors not included).
//!
//! Audio octets are taken as `h221::Allocation::demux` delivers them:
//! audio bits MSB-aligned (H.221 bit 1 is the MSB of a `u8`), other bits
//! ignored. Nothing here depends on the `h221` crate, so it can be tested
//! alone.
//!
//! Bit placement follows H.221 (03/2009) figures 5d and 5e, checked
//! against the recommendation text.

pub mod alaw;
pub mod g722;
pub mod g728;
