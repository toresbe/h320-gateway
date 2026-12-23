//! SIP user agent, SDP and RTP/RTCP for the H.320 gateway's IP side.
//!
//! The gateway registers with Asterisk's PJSIP as an ordinary videophone,
//! places and receives calls with an audio stream (PCMA, G.722 or PCMU) and
//! an H.261 video stream, and relays picture update requests between RTCP
//! FIR/PLI (or SIP INFO) and the ISDN side.
//!
//! Layers, bottom up:
//!
//! * [`message`], [`auth`], [`sdp`], [`rtp`], [`rtcp`]: pure wire formats.
//! * [`ua`]: a sans-I/O SIP user agent (registration, calls, transactions).
//! * [`endpoint`] and [`media`]: Tokio sockets around the above.
//!
//! One detail is not checked against a far end other than Asterisk; it is
//! marked `SPEC-CHECK` in [`media`].

pub mod alaw;
pub mod auth;
pub mod endpoint;
pub mod media;
pub mod message;
pub mod rtcp;
pub mod rtp;
pub mod sdp;
pub mod ua;

pub use endpoint::{Endpoint, EndpointEvent};
pub use media::{MediaEvent, MediaSession, MediaSockets};
pub use sdp::{Codec, MediaConfig};
pub use ua::{CallHandle, Event, UaConfig, UserAgent};
