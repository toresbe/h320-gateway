//! The chip abstraction: what an S/T interface controller must do for the
//! chip-independent layers above it ([`crate::l1`], [`crate::lapd`] and
//! [`crate::nt::NtPort`]).
//!
//! A [`Chip`] is one basic rate interface in NT mode. It:
//!
//! - reports its layer-1 activation state (the I.430 NT states G1 to G4);
//! - carries out layer-1 commands from the activation state machine;
//! - sends and receives whole D-channel frames: it adds and strips the
//!   HDLC flags, bit stuffing and FCS, in hardware or in software, and
//!   drops frames with a bad FCS;
//! - opens the two B-channels as transparent byte pipes with the first
//!   bit on the line in the most significant bit of each octet.
//!
//! To support another chip, implement this trait for it and hand it to
//! [`crate::nt::NtPort::new`]. Nothing above needs to change.

use std::future::Future;
use std::io;

use crate::port::{BChannelId, BChannelRx, BChannelTx};

/// Layer-1 activation states of the network side (I.430 §6.2.1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NtState {
    /// G0: the chip is in reset (not an I.430 state).
    Reset,
    /// G1 deactivated: sending INFO 0.
    Deactivated,
    /// G2 pending activation: sending INFO 2, waiting for INFO 3.
    PendingActivation,
    /// G3 active: sending INFO 4, receiving INFO 3.
    Active,
    /// G4 pending deactivation: sending INFO 0, waiting for timer T2.
    PendingDeactivation,
}

impl NtState {
    /// From the G number the HFC family reports (0 to 4).
    pub fn from_g(g: u8) -> Option<NtState> {
        Some(match g {
            0 => NtState::Reset,
            1 => NtState::Deactivated,
            2 => NtState::PendingActivation,
            3 => NtState::Active,
            4 => NtState::PendingDeactivation,
            _ => return None,
        })
    }
}

/// Commands from the activation state machine to the chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum L1Command {
    /// Start activation: go to G2 and send INFO 2.
    Activate,
    /// Deactivate: go to G4 and then G1.
    Deactivate,
    /// The chip reported G2: let it go on to G3 when INFO 3 arrives.
    /// Chips that make this transition on their own ignore it.
    AllowActivation,
}

/// Something the chip reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChipEvent {
    /// The layer-1 state changed.
    State(NtState),
    /// A D-channel frame with a good FCS, without flags and FCS.
    DFrame(Vec<u8>),
}

/// One S/T interface controller in NT mode.
pub trait Chip: Send + 'static {
    type BRx: BChannelRx;
    type BTx: BChannelTx;

    /// Carry out a layer-1 command.
    fn l1_command(&mut self, cmd: L1Command) -> io::Result<()>;

    /// Queue a D-channel frame (without flags and FCS) for sending.
    fn send_d(&mut self, frame: &[u8]) -> io::Result<()>;

    /// Wait for the next event. Must be cancel safe: the port drops the
    /// future in a `select!` whenever a timer comes first.
    fn next_event(&mut self) -> impl Future<Output = io::Result<ChipEvent>> + Send;

    /// Switch a B-channel to transparent mode and return its halves. The
    /// channel is switched off again when both halves are dropped.
    fn open_b(&mut self, ch: BChannelId) -> io::Result<(Self::BRx, Self::BTx)>;
}

pub mod sim;
