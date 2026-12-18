//! Layer-1 activation on the network side (I.430 §6.2 and Annex C), as a
//! sans-I/O state machine over a [`Chip`](crate::chip::Chip)'s G states.
//!
//! The chip does the INFO signal exchange itself; this machine decides
//! when to start activation, guards it with timer T1, and tells layer 2
//! when the line is usable:
//!
//! - In G2 (pending activation) the chip waits for INFO 3. HFC chips must
//!   be told to allow the step to G3, and T1 starts. If T1 runs out the
//!   line is deactivated.
//! - G3 (active) means layer 1 is up.
//! - Back in G1 (deactivated), layer 1 is down. With `hold` on, the NT
//!   tries again every `retry` interval: the Vision 600 never activates
//!   the line itself, it waits for the network to.
//!
//! G2 entered from G3 (lost framing) does not count as down: the chip
//! reactivates on its own and calls survive a short glitch.

use std::time::{Duration, Instant};

use crate::chip::{L1Command, NtState};

#[derive(Debug, Clone)]
pub struct L1Config {
    /// T1: how long G2 may last before giving up. hfcsusb used about 80
    /// ms, which was too short for the Vision 600 on real hardware; 1.6 s
    /// worked (2026-12-11).
    pub t1: Duration,
    /// Keep the line active even with no calls, retrying activation.
    pub hold: bool,
    /// Time between activation attempts while held and deactivated.
    pub retry: Duration,
    /// First retry after the line drops.
    pub retry_after_drop: Duration,
}

impl Default for L1Config {
    fn default() -> Self {
        L1Config {
            t1: Duration::from_millis(1600),
            hold: true,
            retry: Duration::from_secs(5),
            retry_after_drop: Duration::from_millis(500),
        }
    }
}

/// What the state machine asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum L1Output {
    Command(L1Command),
    /// Layer 1 is up (PH-ACTIVATE indication).
    Up,
    /// Layer 1 is down (PH-DEACTIVATE indication).
    Down,
}

pub struct L1 {
    cfg: L1Config,
    state: NtState,
    up: bool,
    t1: Option<Instant>,
    retry: Option<Instant>,
}

impl L1 {
    pub fn new(cfg: L1Config) -> Self {
        L1 {
            cfg,
            state: NtState::Reset,
            up: false,
            t1: None,
            retry: None,
        }
    }

    pub fn state(&self) -> NtState {
        self.state
    }

    pub fn is_up(&self) -> bool {
        self.up
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        match (self.t1, self.retry) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Start: with `hold` on, activate the line right away.
    pub fn start(&mut self, now: Instant) -> Vec<L1Output> {
        if self.cfg.hold {
            self.retry = Some(now);
        }
        Vec::new()
    }

    /// PH-ACTIVATE request from layer 2 (it has something to send).
    pub fn activate(&mut self, now: Instant) -> Vec<L1Output> {
        match self.state {
            NtState::Active | NtState::PendingActivation => Vec::new(),
            _ => self.begin(now),
        }
    }

    fn begin(&mut self, now: Instant) -> Vec<L1Output> {
        self.retry = None;
        self.t1 = Some(now + self.cfg.t1);
        vec![L1Output::Command(L1Command::Activate)]
    }

    /// The chip reported a new state.
    pub fn on_state(&mut self, s: NtState, now: Instant) -> Vec<L1Output> {
        let prev = self.state;
        self.state = s;
        if prev != s {
            tracing::debug!("L1: {prev:?} -> {s:?}");
        }
        let mut out = Vec::new();
        match s {
            NtState::PendingActivation => {
                if self.t1.is_none() {
                    self.t1 = Some(now + self.cfg.t1);
                }
                self.retry = None;
                out.push(L1Output::Command(L1Command::AllowActivation));
            }
            NtState::Active => {
                self.t1 = None;
                self.retry = None;
                if !self.up {
                    self.up = true;
                    out.push(L1Output::Up);
                }
            }
            NtState::Deactivated | NtState::Reset => {
                self.t1 = None;
                if self.up {
                    self.up = false;
                    out.push(L1Output::Down);
                    if self.cfg.hold {
                        self.retry = Some(now + self.cfg.retry_after_drop);
                    }
                } else if self.cfg.hold && self.retry.is_none() {
                    self.retry = Some(now + self.cfg.retry);
                }
            }
            NtState::PendingDeactivation => {
                self.t1 = None;
            }
        }
        out
    }

    /// Run expired timers.
    pub fn on_tick(&mut self, now: Instant) -> Vec<L1Output> {
        let mut out = Vec::new();
        if self.t1.is_some_and(|t| t <= now) {
            self.t1 = None;
            if self.state != NtState::Active {
                tracing::debug!("L1: T1 expired in {:?}, deactivating", self.state);
                out.push(L1Output::Command(L1Command::Deactivate));
                if self.cfg.hold {
                    self.retry = Some(now + self.cfg.retry);
                }
            }
        }
        if self.retry.is_some_and(|t| t <= now) {
            self.retry = None;
            match self.state {
                NtState::Active | NtState::PendingActivation => {}
                _ => out.extend(self.begin(now)),
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_line_activates_at_start_and_reports_up_in_g3() {
        let mut l1 = L1::new(L1Config::default());
        let t0 = Instant::now();
        assert!(l1.start(t0).is_empty());
        assert_eq!(l1.on_tick(t0), [L1Output::Command(L1Command::Activate)]);
        assert_eq!(
            l1.on_state(NtState::PendingActivation, t0),
            [L1Output::Command(L1Command::AllowActivation)]
        );
        assert_eq!(l1.on_state(NtState::Active, t0), [L1Output::Up]);
        assert!(l1.next_deadline().is_none());
    }

    #[test]
    fn t1_expiry_deactivates_and_retries_later() {
        let cfg = L1Config::default();
        let mut l1 = L1::new(cfg.clone());
        let t0 = Instant::now();
        l1.start(t0);
        l1.on_tick(t0);
        l1.on_state(NtState::PendingActivation, t0);
        let t1 = t0 + cfg.t1;
        assert_eq!(l1.next_deadline(), Some(t1));
        assert_eq!(l1.on_tick(t1), [L1Output::Command(L1Command::Deactivate)]);
        l1.on_state(NtState::Deactivated, t1);
        assert_eq!(l1.next_deadline(), Some(t1 + cfg.retry));
        assert_eq!(
            l1.on_tick(t1 + cfg.retry),
            [L1Output::Command(L1Command::Activate)]
        );
    }

    #[test]
    fn drop_to_g1_reports_down_and_retries_soon() {
        let cfg = L1Config::default();
        let mut l1 = L1::new(cfg.clone());
        let t0 = Instant::now();
        l1.on_state(NtState::PendingActivation, t0);
        l1.on_state(NtState::Active, t0);
        // Lost framing: G2 is not "down".
        assert_eq!(
            l1.on_state(NtState::PendingActivation, t0),
            [L1Output::Command(L1Command::AllowActivation)]
        );
        assert!(l1.is_up());
        assert_eq!(l1.on_state(NtState::Active, t0), []);
        assert_eq!(l1.on_state(NtState::Deactivated, t0), [L1Output::Down]);
        assert_eq!(l1.next_deadline(), Some(t0 + cfg.retry_after_drop));
    }

    #[test]
    fn terminal_initiated_activation_needs_no_request() {
        let mut l1 = L1::new(L1Config {
            hold: false,
            ..L1Config::default()
        });
        let t0 = Instant::now();
        l1.start(t0);
        assert!(l1.next_deadline().is_none());
        // INFO 1 from the terminal moves the chip to G2 on its own.
        assert_eq!(
            l1.on_state(NtState::PendingActivation, t0),
            [L1Output::Command(L1Command::AllowActivation)]
        );
        assert_eq!(l1.on_state(NtState::Active, t0), [L1Output::Up]);
    }
}
