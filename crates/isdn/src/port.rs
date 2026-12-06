//! The hardware abstraction: an ISDN basic-rate port seen from the
//! network side.
//!
//! An [`IsdnPort`] gives the gateway three things:
//!
//! - layer-3 frames on the D-channel, sent and received through the
//!   port's own LAPD (layer 2), one data link per terminal endpoint;
//! - link status events (layer 1 and layer 2);
//! - the two B-channels as transparent 64 kbit/s byte pipes.
//!
//! Layer 2 (LAPD and TEI assignment) belongs to the backend. With mISDN it
//! runs in the kernel; the mock backend has no layer 2 at all.

use std::future::Future;
use std::io;

/// Connection endpoint suffix: identifies one layer-2 data link (one
/// terminal TEI) on the port. Assigned by the backend; for mISDN it is the
/// kernel's layer-2 channel number, not the TEI itself.
pub type Ces = u16;

/// Where a layer-3 frame goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum L2Dest {
    /// Acknowledged I-frame on one terminal's data link.
    Link(Ces),
    /// Unacknowledged UI frame to the group TEI (127). The network sends
    /// a SETUP this way when it does not yet know which terminal will
    /// answer.
    Broadcast,
}

/// One of the two B-channels of a basic-rate interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BChannelId {
    B1,
    B2,
}

impl BChannelId {
    pub const ALL: [BChannelId; 2] = [BChannelId::B1, BChannelId::B2];

    /// 1 or 2: the channel number used in Q.931 channel identification
    /// and in mISDN socket addresses.
    pub fn number(self) -> u8 {
        match self {
            BChannelId::B1 => 1,
            BChannelId::B2 => 2,
        }
    }

    pub fn from_number(n: u8) -> Option<Self> {
        match n {
            1 => Some(BChannelId::B1),
            2 => Some(BChannelId::B2),
            _ => None,
        }
    }

    pub fn index(self) -> usize {
        self.number() as usize - 1
    }

    pub fn other(self) -> Self {
        match self {
            BChannelId::B1 => BChannelId::B2,
            BChannelId::B2 => BChannelId::B1,
        }
    }
}

/// Something that happened on the D-channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DEvent {
    /// Layer 1 is active (INFO 3/INFO 4 exchanged with the terminal).
    PhysicalUp,
    /// Layer 1 went down.
    PhysicalDown,
    /// A terminal's data link was established (multiple-frame mode).
    LinkUp { ces: Ces, tei: Option<u8> },
    /// A terminal's data link was released or its TEI removed.
    LinkDown { ces: Ces },
    /// A layer-3 frame arrived in an I-frame.
    Data { ces: Ces, data: Vec<u8> },
    /// A layer-3 frame arrived in a UI frame.
    UnitData { ces: Ces, data: Vec<u8> },
}

/// A network-side basic-rate ISDN port.
///
/// The futures returned by [`IsdnPort::recv_event`] must be cancel safe:
/// the driver drops them in a `select!` when a command or a timer comes
/// first, and no event may be lost when that happens.
pub trait IsdnPort: Send + 'static {
    /// Receive half of a B-channel.
    type BRx: BChannelRx;
    /// Transmit half of a B-channel.
    type BTx: BChannelTx;

    /// Send one layer-3 message (a complete Q.931 frame).
    fn send_l3(
        &mut self,
        dest: L2Dest,
        frame: &[u8],
    ) -> impl Future<Output = io::Result<()>> + Send;

    /// Wait for the next D-channel event. Must be cancel safe.
    fn recv_event(&mut self) -> impl Future<Output = io::Result<DEvent>> + Send;

    /// Open a B-channel as a transparent byte pipe. The channel stays open
    /// until both halves are dropped.
    fn open_b(
        &mut self,
        ch: BChannelId,
    ) -> impl Future<Output = io::Result<(Self::BRx, Self::BTx)>> + Send;
}

/// Receive half of a transparent B-channel.
pub trait BChannelRx: Send + 'static {
    /// Read received octets, in line order, into `buf`. Returns the number
    /// of octets read; 0 means the channel was closed.
    fn read(&mut self, buf: &mut [u8]) -> impl Future<Output = io::Result<usize>> + Send;
}

/// Transmit half of a transparent B-channel.
pub trait BChannelTx: Send + 'static {
    /// Queue octets for transmission, in line order.
    fn write(&mut self, data: &[u8]) -> impl Future<Output = io::Result<()>> + Send;
}

/// Reverse the bit order of each octet.
///
/// HFC-S chips put the first bit on the line in the least significant bit
/// of each octet, while ITU-T recommendations number the first bit on the
/// line as bit 1, the most significant. SPEC-CHECK: confirm on the real
/// miniVigor whether mISDN's transparent B-channel data needs this.
pub fn reverse_bits_in_place(data: &mut [u8]) {
    for b in data {
        *b = b.reverse_bits();
    }
}
