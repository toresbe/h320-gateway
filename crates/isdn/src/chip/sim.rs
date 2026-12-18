//! A simulated chip for tests: an S/T bus whose far end ([`SimTerminal`])
//! is played by test code at the LAPD level.
//!
//! Layer 1 behaves like an HFC in NT mode with a terminal plugged in:
//! `Activate` moves to G2, `AllowActivation` then to G3 if the terminal is
//! present, `Deactivate` to G1. B-channels are unbounded queues with no
//! 8 kHz pacing, as in [`crate::mock`].

use std::io;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;

use super::{Chip, ChipEvent, L1Command, NtState};
use crate::mock::{line_ends, port_ends, MockBRx, MockBTx, SharedB};
use crate::port::BChannelId;

struct Shared {
    terminal_present: bool,
    state: NtState,
    commands: Vec<L1Command>,
}

/// The network side: implements [`Chip`].
pub struct SimChip {
    events: mpsc::UnboundedReceiver<ChipEvent>,
    inject: mpsc::UnboundedSender<ChipEvent>,
    d_out: mpsc::UnboundedSender<Vec<u8>>,
    shared: Arc<Mutex<Shared>>,
    b: SharedB,
}

/// The terminal side of the simulated bus.
pub struct SimTerminal {
    inject: mpsc::UnboundedSender<ChipEvent>,
    d_in: mpsc::UnboundedReceiver<Vec<u8>>,
    shared: Arc<Mutex<Shared>>,
    b: SharedB,
}

/// A chip and the terminal plugged into it.
pub fn bus() -> (SimChip, SimTerminal) {
    let (etx, erx) = mpsc::unbounded_channel();
    let (dtx, drx) = mpsc::unbounded_channel();
    let shared = Arc::new(Mutex::new(Shared {
        terminal_present: true,
        state: NtState::Deactivated,
        commands: Vec::new(),
    }));
    let b = SharedB::default();
    (
        SimChip {
            events: erx,
            inject: etx.clone(),
            d_out: dtx,
            shared: shared.clone(),
            b: b.clone(),
        },
        SimTerminal {
            inject: etx,
            d_in: drx,
            shared,
            b,
        },
    )
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "simulated bus closed")
}

impl SimChip {
    fn set_state(&self, sh: &mut Shared, s: NtState) {
        if sh.state != s {
            sh.state = s;
            let _ = self.inject.send(ChipEvent::State(s));
        }
    }
}

impl Chip for SimChip {
    type BRx = MockBRx;
    type BTx = MockBTx;

    fn l1_command(&mut self, cmd: L1Command) -> io::Result<()> {
        let mut sh = self.shared.lock().unwrap();
        sh.commands.push(cmd);
        match cmd {
            L1Command::Activate if sh.state != NtState::Active => {
                self.set_state(&mut sh, NtState::PendingActivation)
            }
            L1Command::AllowActivation if sh.terminal_present => {
                self.set_state(&mut sh, NtState::Active)
            }
            L1Command::Deactivate => self.set_state(&mut sh, NtState::Deactivated),
            _ => {}
        }
        Ok(())
    }

    fn send_d(&mut self, frame: &[u8]) -> io::Result<()> {
        self.d_out.send(frame.to_vec()).map_err(|_| closed())
    }

    async fn next_event(&mut self) -> io::Result<ChipEvent> {
        self.events.recv().await.ok_or_else(closed)
    }

    fn open_b(&mut self, ch: BChannelId) -> io::Result<(MockBRx, MockBTx)> {
        Ok(port_ends(&self.b, ch))
    }
}

impl SimTerminal {
    /// Send a D-channel frame (as encoded by the user side).
    pub fn send_d(&self, frame: Vec<u8>) {
        let _ = self.inject.send(ChipEvent::DFrame(frame));
    }

    /// The next D-channel frame the network sent.
    pub async fn recv_d(&mut self) -> Option<Vec<u8>> {
        self.d_in.recv().await
    }

    /// A frame the network already sent, if any.
    pub fn try_recv_d(&mut self) -> Option<Vec<u8>> {
        self.d_in.try_recv().ok()
    }

    /// Plug the terminal in or pull it out. Pulling it out drops layer 1.
    pub fn set_present(&self, present: bool) {
        let mut sh = self.shared.lock().unwrap();
        sh.terminal_present = present;
        if !present && sh.state != NtState::Deactivated {
            sh.state = NtState::Deactivated;
            let _ = self.inject.send(ChipEvent::State(NtState::Deactivated));
        }
    }

    /// The terminal starts activation itself (sends INFO 1).
    pub fn activate(&self) {
        let mut sh = self.shared.lock().unwrap();
        if sh.state == NtState::Deactivated {
            sh.state = NtState::PendingActivation;
            let _ = self
                .inject
                .send(ChipEvent::State(NtState::PendingActivation));
        }
    }

    pub fn state(&self) -> NtState {
        self.shared.lock().unwrap().state
    }

    /// Layer-1 commands the chip has been given so far.
    pub fn commands(&self) -> Vec<L1Command> {
        self.shared.lock().unwrap().commands.clone()
    }

    /// The terminal's ends of a B-channel.
    pub fn b_channel(&self, ch: BChannelId) -> io::Result<(MockBRx, MockBTx)> {
        line_ends(&self.b, ch)
    }
}
