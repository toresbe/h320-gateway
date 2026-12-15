//! ISDN layer for the H.320 gateway: everything between the miniVigor's
//! S0 port and the H.221 framer.
//!
//! - [`port`]: the [`port::IsdnPort`] trait. A network-side basic-rate
//!   port: layer-3 frames per terminal data link, link events, and two
//!   transparent B-channels.
//! - [`mock`]: an in-process port for tests and simulation.
//! - [`misdn`] (Linux): the real backend over mISDN `AF_ISDN` sockets in
//!   NT mode, for the `hfcsusb` driver. Needs a kernel before 7.1.
//! - [`q931`]: Q.931 message and information element coding.
//! - [`dss1`]: the network side of ETSI DSS1 basic call control as a
//!   sans-I/O state machine, including grouping two 64K calls into one
//!   2B (128K) session.
//! - [`driver`]: a Tokio task running [`dss1::Network`] over a port, with
//!   a command handle and a notice stream for the call controller.
//!
//! Points not yet confirmed against the specifications or the hardware
//! are marked `SPEC-CHECK` in the source.

pub mod chip;
pub mod driver;
pub mod dss1;
pub mod l1;
pub mod lapd;
#[cfg(target_os = "linux")]
pub mod misdn;
pub mod mock;
pub mod nt;
pub mod port;
pub mod q931;
