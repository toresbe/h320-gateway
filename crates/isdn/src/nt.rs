//! [`NtPort`]: an [`IsdnPort`] built from any [`Chip`] plus the
//! chip-independent layer 1 activation ([`crate::l1`]) and LAPD
//! ([`crate::lapd`]).
//!
//! ```text
//!   dss1 / driver           (Q.931, unchanged)
//!        │ IsdnPort
//!   NtPort ── L1 (G1..G4, T1) ── Lapd (TEI, links, broadcast)
//!        │ Chip
//!   hfcsusb::HfcsUsb, or another chip
//! ```

use std::collections::VecDeque;
use std::io;
use std::time::Instant;

use tokio::time::Instant as TokioInstant;

use crate::chip::{Chip, ChipEvent};
use crate::l1::{L1Config, L1Output, L1};
use crate::lapd::frame::Side;
use crate::lapd::{Lapd, LapdConfig, Outputs};
use crate::port::{BChannelId, DEvent, IsdnPort, L2Dest};

#[derive(Debug, Clone, Default)]
pub struct NtConfig {
    pub l1: L1Config,
    pub lapd: LapdConfig,
}

/// D-channel frames kept while layer 1 comes up, at most.
const MAX_HELD: usize = 32;

/// A network-side basic rate port on a [`Chip`].
pub struct NtPort<C: Chip> {
    chip: C,
    l1: L1,
    lapd: Lapd,
    events: VecDeque<DEvent>,
    /// Frames waiting for layer 1 to come up.
    held: VecDeque<Vec<u8>>,
}

fn now() -> Instant {
    // Through Tokio's clock so paused-time tests work.
    TokioInstant::now().into_std()
}

impl<C: Chip> NtPort<C> {
    pub fn new(chip: C, cfg: NtConfig) -> io::Result<Self> {
        let mut port = NtPort {
            chip,
            l1: L1::new(cfg.l1),
            lapd: Lapd::new(cfg.lapd),
            events: VecDeque::new(),
            held: VecDeque::new(),
        };
        let out = port.l1.start(now());
        port.apply_l1(out)?;
        Ok(port)
    }

    /// The chip, for chip-specific controls.
    pub fn chip(&mut self) -> &mut C {
        &mut self.chip
    }

    /// TEIs currently assigned.
    pub fn teis(&self) -> Vec<u8> {
        self.lapd.teis()
    }

    fn apply_l1(&mut self, outs: Vec<L1Output>) -> io::Result<()> {
        for o in outs {
            match o {
                L1Output::Command(c) => {
                    tracing::debug!("L1 command {c:?}");
                    self.chip.l1_command(c)?;
                }
                L1Output::Up => {
                    tracing::info!("ISDN layer 1 active");
                    self.events.push_back(DEvent::PhysicalUp);
                    while let Some(f) = self.held.pop_front() {
                        self.chip.send_d(&f)?;
                    }
                }
                L1Output::Down => {
                    tracing::info!("ISDN layer 1 deactivated");
                    self.held.clear();
                    let out = self.lapd.physical_down();
                    self.events.push_back(DEvent::PhysicalDown);
                    self.apply_lapd(out)?;
                }
            }
        }
        Ok(())
    }

    fn apply_lapd(&mut self, out: Outputs) -> io::Result<()> {
        for f in &out.frames {
            tracing::trace!("LAPD tx: {f:?}");
            let raw = f.encode(Side::Network);
            if self.l1.is_up() {
                self.chip.send_d(&raw)?;
            } else {
                if self.held.len() >= MAX_HELD {
                    self.held.pop_front();
                }
                self.held.push_back(raw);
                let o = self.l1.activate(now());
                self.apply_l1(o)?;
            }
        }
        self.events.extend(out.events);
        Ok(())
    }

    fn deadline(&self) -> Option<Instant> {
        match (self.l1.next_deadline(), self.lapd.next_deadline()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn tick(&mut self) -> io::Result<()> {
        let t = now();
        let o = self.l1.on_tick(t);
        self.apply_l1(o)?;
        let o = self.lapd.on_tick(t);
        self.apply_lapd(o)
    }

    fn on_chip_event(&mut self, ev: ChipEvent) -> io::Result<()> {
        match ev {
            ChipEvent::State(s) => {
                let o = self.l1.on_state(s, now());
                self.apply_l1(o)
            }
            ChipEvent::DFrame(f) => {
                let o = self.lapd.on_frame(&f, now());
                self.apply_lapd(o)
            }
        }
    }
}

impl<C: Chip> IsdnPort for NtPort<C> {
    type BRx = C::BRx;
    type BTx = C::BTx;

    async fn send_l3(&mut self, dest: L2Dest, frame: &[u8]) -> io::Result<()> {
        let out = match dest {
            L2Dest::Link(ces) => match self.lapd.dl_data(ces, frame, now()) {
                Some(o) => o,
                None => {
                    // The TEI went away; layer 3's timers deal with it.
                    tracing::warn!(ces, "LAPD: no data link for this terminal, message dropped");
                    return Ok(());
                }
            },
            L2Dest::Broadcast => self.lapd.dl_unitdata(frame),
        };
        self.apply_lapd(out)
    }

    async fn recv_event(&mut self) -> io::Result<DEvent> {
        loop {
            if let Some(e) = self.events.pop_front() {
                return Ok(e);
            }
            let deadline = self.deadline().map(TokioInstant::from_std);
            tokio::select! {
                ev = self.chip.next_event() => {
                    let ev = ev?;
                    self.on_chip_event(ev)?;
                }
                _ = tokio::time::sleep_until(deadline.unwrap_or_else(TokioInstant::now)), if deadline.is_some() => {
                    self.tick()?;
                }
            }
        }
    }

    async fn open_b(&mut self, ch: BChannelId) -> io::Result<(C::BRx, C::BTx)> {
        self.chip.open_b(ch)
    }
}
