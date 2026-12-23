//! ITU-T H.242 call control for H.320 terminals, over [`h221`] framing.
//!
//! H.242 runs inside the BAS (bit-rate allocation signal) of H.221. Both
//! terminals send their capability sets, then each commands the mode it
//! transmits in: audio coding, video on or off, and how many 64 kbit/s
//! channels the call uses. H.230 control and indication signals (fast
//! update, freeze picture, mute indications) share the same channel.
//!
//! - [`parse`] turns BAS codes into items, handling escapes.
//! - [`caps`] and [`mode`] model capability sets and modes.
//! - [`Control`] is the sans-I/O state machine.
//! - [`Link`] runs a [`Control`] over H.221 receivers and transmitters.
//! - [`sim`] is a simulated H.320 terminal and ISDN line for tests.
//! - [`check`] validates BAS sequences against the H.242 rules.
//!
//! Sources: ITU-T H.221 (03/2009), H.242 (03/2009) and H.230 (05/2019).
//! `tests/vision_capture.rs` checks them against a recorded call from a
//! real Vision 600.

pub mod caps;
pub mod check;
pub mod codes;
pub mod control;
pub mod h230;
pub mod link;
pub mod mode;
pub mod parse;
pub mod sim;

pub use caps::{AudioCaps, CapabilitySet, H261Caps};
pub use control::{ChannelStatus, Config, Control, Direction, Event, Fault, Role};
pub use h230::ControlIndication;
pub use link::{Link, RxMedia};
pub use mode::{select_mode, AudioMode, Mode, Preferences, VideoMode};
pub use parse::{BasItem, BasParser};
