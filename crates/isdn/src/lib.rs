//! ISDN layer for the H.320 gateway: everything between the miniVigor's
//! S0 port and the H.221 framer, in userspace, with no kernel ISDN
//! support.
//!
//! ```text
//!   driver / dss1 / q931     call control (layer 3)
//!          │ IsdnPort
//!   nt::NtPort ── l1 (activation) ── lapd (layer 2)
//!          │ Chip
//!   hfcsusb::HfcsUsb (usbfs)  ·  chip::sim (tests)
//! ```
//!
//! - [`port`]: the [`port::IsdnPort`] trait. A network-side basic-rate
//!   port: layer-3 frames per terminal data link, link events, and two
//!   transparent B-channels.
//! - [`chip`]: the [`chip::Chip`] trait, what an S/T controller must do.
//!   Add a chipset by implementing it; everything above is shared.
//! - [`hfcsusb`] (Linux): Cologne Chip HFC-S USB adapters such as the
//!   miniVigor 128 USB, driven through usbfs.
//! - [`l1`]: network-side layer-1 activation (G1 to G4, timer T1).
//! - [`lapd`]: Q.921 network side: TEI assignment, data links, broadcast.
//! - [`nt`]: [`nt::NtPort`], an `IsdnPort` from a chip plus l1 and lapd.
//! - [`mock`]: an in-process port with no layer 2, for gateway tests.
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
#[cfg(target_os = "linux")]
pub mod hfcsusb;
pub mod l1;
pub mod lapd;
pub mod mock;
pub mod nt;
pub mod port;
pub mod q931;
