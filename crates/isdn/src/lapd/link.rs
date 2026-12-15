//! One point-to-point data link (SAPI 0, one TEI), network side: the
//! Q.921 §5 procedures for multiple-frame operation.
//!
//! States follow the Q.921 SDL numbering:
//!
//! - 4 TEI assigned: no data link, unacknowledged frames only.
//! - 5 awaiting establishment: SABME sent.
//! - 6 awaiting release: DISC sent.
//! - 7 multiple frame established.
//! - 8 timer recovery: T200 ran out, polling the peer.
//!
//! The network rarely starts a link itself: terminals send SABME before
//! their first I-frame. It does when layer 3 has a message for a terminal
//! whose link is down, as Q.921 §5.5.1 (DL-ESTABLISH on DL-DATA) allows.

use std::collections::VecDeque;
use std::time::Instant;

use super::frame::{seq_add, seq_diff, Control, Cr, Frame, SKind, UKind, SAPI_CALL_CONTROL};
use super::{LapdConfig, Outputs};
use crate::port::DEvent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    TeiAssigned,
    AwaitingEstablishment,
    AwaitingRelease,
    Established,
    TimerRecovery,
}

pub struct Link {
    pub tei: u8,
    pub state: State,
    vs: u8,
    va: u8,
    vr: u8,
    /// Retransmission count (RC).
    rc: u8,
    peer_busy: bool,
    /// A REJ has been sent and not yet answered by the expected frame.
    reject_sent: bool,
    t200: Option<Instant>,
    t203: Option<Instant>,
    /// Layer-3 messages waiting to be sent for the first time.
    queue: VecDeque<Vec<u8>>,
    /// Sent but unacknowledged I-frame payloads, oldest (V(A)) first.
    unacked: VecDeque<Vec<u8>>,
}

impl Link {
    pub fn new(tei: u8) -> Self {
        Link {
            tei,
            state: State::TeiAssigned,
            vs: 0,
            va: 0,
            vr: 0,
            rc: 0,
            peer_busy: false,
            reject_sent: false,
            t200: None,
            t203: None,
            queue: VecDeque::new(),
            unacked: VecDeque::new(),
        }
    }

    pub fn is_up(&self) -> bool {
        matches!(self.state, State::Established | State::TimerRecovery)
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        match (self.t200, self.t203) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn ces(&self) -> u16 {
        self.tei as u16
    }

    fn frame(&self, cr: Cr, control: Control) -> Frame {
        Frame::new(SAPI_CALL_CONTROL, self.tei, cr, control)
    }

    fn send_u(&self, out: &mut Outputs, cr: Cr, kind: UKind, pf: bool) {
        out.frames.push(self.frame(cr, Control::U { kind, pf }));
    }

    fn send_s(&self, out: &mut Outputs, cr: Cr, kind: SKind, pf: bool) {
        out.frames.push(self.frame(
            cr,
            Control::S {
                kind,
                nr: self.vr,
                pf,
            },
        ));
    }

    fn reset_vars(&mut self) {
        self.vs = 0;
        self.va = 0;
        self.vr = 0;
        self.peer_busy = false;
        self.reject_sent = false;
    }

    fn start_t200(&mut self, now: Instant, cfg: &LapdConfig) {
        self.t200 = Some(now + cfg.t200);
    }

    fn start_t203(&mut self, now: Instant, cfg: &LapdConfig) {
        self.t203 = Some(now + cfg.t203);
    }

    /// Start establishing the link (network-initiated).
    fn establish(&mut self, now: Instant, cfg: &LapdConfig, out: &mut Outputs) {
        self.unacked.clear();
        self.rc = 0;
        self.t203 = None;
        self.send_u(out, Cr::Command, UKind::Sabme, true);
        self.start_t200(now, cfg);
        self.state = State::AwaitingEstablishment;
    }

    /// The link went down: report it and drop what was in flight.
    fn released(&mut self, out: &mut Outputs) {
        let was_up = self.is_up() || self.state == State::AwaitingRelease;
        self.state = State::TeiAssigned;
        self.t200 = None;
        self.t203 = None;
        self.queue.clear();
        self.unacked.clear();
        self.reset_vars();
        if was_up {
            out.events.push(DEvent::LinkDown { ces: self.ces() });
        }
    }

    /// The link is up (after SABME/UA either way).
    fn established(&mut self, now: Instant, cfg: &LapdConfig, out: &mut Outputs) {
        self.reset_vars();
        self.unacked.clear();
        self.t200 = None;
        self.start_t203(now, cfg);
        self.state = State::Established;
        out.events.push(DEvent::LinkUp {
            ces: self.ces(),
            tei: Some(self.tei),
        });
        self.push_i(now, cfg, out);
    }

    /// Layer 3 wants to send a message on this link (DL-DATA request).
    pub fn dl_data(&mut self, msg: Vec<u8>, now: Instant, cfg: &LapdConfig, out: &mut Outputs) {
        self.queue.push_back(msg);
        match self.state {
            State::TeiAssigned => self.establish(now, cfg, out),
            State::Established => self.push_i(now, cfg, out),
            // Sent once the link comes up (or dropped if it does not).
            _ => {}
        }
    }

    /// Layer 1 went down: links go back to TEI assigned (Q.921 §5.?:
    /// PH-DEACTIVATE indication releases the data links).
    pub fn physical_down(&mut self, out: &mut Outputs) {
        self.released(out);
    }

    /// The TEI was removed.
    pub fn removed(&mut self, out: &mut Outputs) {
        self.released(out);
    }

    /// Send queued I-frames while the window allows.
    fn push_i(&mut self, now: Instant, cfg: &LapdConfig, out: &mut Outputs) {
        if self.state != State::Established || self.peer_busy {
            return;
        }
        while seq_diff(self.vs, self.va) < cfg.k {
            let Some(msg) = self.queue.pop_front() else {
                break;
            };
            out.frames.push(
                self.frame(
                    Cr::Command,
                    Control::I {
                        ns: self.vs,
                        nr: self.vr,
                        p: false,
                    },
                )
                .with_info(&msg),
            );
            self.unacked.push_back(msg);
            self.vs = seq_add(self.vs, 1);
            if self.t200.is_none() {
                self.start_t200(now, cfg);
            }
            self.t203 = None;
        }
    }

    /// Retransmit every unacknowledged frame from V(A) (go back N).
    fn retransmit_from_va(&mut self, now: Instant, cfg: &LapdConfig, out: &mut Outputs) {
        self.vs = self.va;
        let frames: Vec<Vec<u8>> = self.unacked.drain(..).collect();
        // Put them back in front of the new ones and send in order.
        for m in frames.into_iter().rev() {
            self.queue.push_front(m);
        }
        self.push_i(now, cfg, out);
    }

    /// Is N(R) within V(A)..=V(S)?
    fn nr_valid(&self, nr: u8) -> bool {
        seq_diff(nr, self.va) <= seq_diff(self.vs, self.va)
    }

    /// Acknowledge frames up to N(R).
    fn ack_to(&mut self, nr: u8) {
        while self.va != nr {
            self.unacked.pop_front();
            self.va = seq_add(self.va, 1);
        }
    }

    /// N(R) out of range: Q.921 calls this an N(R) sequence error (MDL
    /// error J) and re-establishes the link.
    fn nr_error(&mut self, now: Instant, cfg: &LapdConfig, out: &mut Outputs) {
        tracing::warn!(tei = self.tei, "LAPD: N(R) sequence error, re-establishing");
        self.reestablish(now, cfg, out);
    }

    fn reestablish(&mut self, now: Instant, cfg: &LapdConfig, out: &mut Outputs) {
        // Unsent and unacknowledged messages are lost, as for mISDN; layer 3
        // recovers with its own timers.
        let was_up = self.is_up();
        self.queue.clear();
        self.establish(now, cfg, out);
        if was_up {
            out.events.push(DEvent::LinkDown { ces: self.ces() });
        }
    }

    /// After a valid N(R) in multiple frame established state: update
    /// V(A) and the timers (Q.921 §5.6.3.2 / SDL "N(R) = V(S)" branches).
    fn ack_established(&mut self, nr: u8, now: Instant, cfg: &LapdConfig) {
        if self.peer_busy {
            self.ack_to(nr);
            return;
        }
        if nr == self.vs {
            self.ack_to(nr);
            self.t200 = None;
            self.start_t203(now, cfg);
        } else if nr != self.va {
            self.ack_to(nr);
            self.start_t200(now, cfg);
        }
    }

    /// Handle a frame received from the terminal on this TEI.
    pub fn on_frame(&mut self, f: Frame, now: Instant, cfg: &LapdConfig, out: &mut Outputs) {
        match f.control {
            Control::U { kind, pf } => self.on_u(kind, pf, f.cr, f.info, now, cfg, out),
            Control::S { kind, nr, pf } => self.on_s(kind, nr, pf, f.cr, now, cfg, out),
            Control::I { ns, nr, p } => {
                if f.cr != Cr::Command {
                    return;
                }
                self.on_i(ns, nr, p, f.info, now, cfg, out)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_u(
        &mut self,
        kind: UKind,
        pf: bool,
        cr: Cr,
        info: Vec<u8>,
        now: Instant,
        cfg: &LapdConfig,
        out: &mut Outputs,
    ) {
        match (kind, cr) {
            (UKind::Sabme, Cr::Command) => match self.state {
                State::TeiAssigned | State::Established | State::TimerRecovery => {
                    self.send_u(out, Cr::Response, UKind::Ua, pf);
                    if self.is_up() {
                        // Re-establishment by the peer (MDL error F).
                        // Q.921 discards the I queue here.
                        self.queue.clear();
                        out.events.push(DEvent::LinkDown { ces: self.ces() });
                    }
                    self.established(now, cfg, out);
                }
                // Collision: answer and carry on waiting for our UA.
                State::AwaitingEstablishment => self.send_u(out, Cr::Response, UKind::Ua, pf),
                State::AwaitingRelease => self.send_u(out, Cr::Response, UKind::Dm, pf),
            },
            (UKind::Disc, Cr::Command) => match self.state {
                State::Established | State::TimerRecovery => {
                    self.send_u(out, Cr::Response, UKind::Ua, pf);
                    self.released(out);
                }
                State::AwaitingRelease => self.send_u(out, Cr::Response, UKind::Ua, pf),
                State::TeiAssigned | State::AwaitingEstablishment => {
                    self.send_u(out, Cr::Response, UKind::Dm, pf)
                }
            },
            (UKind::Ua, Cr::Response) => match self.state {
                State::AwaitingEstablishment if pf => {
                    // Keep what layer 3 queued while waiting.
                    let queued = std::mem::take(&mut self.queue);
                    self.established(now, cfg, out);
                    self.queue = queued;
                    self.push_i(now, cfg, out);
                }
                State::AwaitingRelease if pf => self.released(out),
                // Unsolicited UA: MDL error C/D, ignored.
                _ => tracing::debug!(tei = self.tei, "LAPD: unsolicited UA"),
            },
            (UKind::Dm, Cr::Response) => match self.state {
                State::AwaitingEstablishment if pf => {
                    self.state = State::TeiAssigned;
                    self.t200 = None;
                    self.queue.clear();
                    tracing::info!(tei = self.tei, "LAPD: terminal refused the link (DM)");
                }
                State::AwaitingRelease if pf => self.released(out),
                State::Established | State::TimerRecovery if !pf => {
                    // The peer is in TEI-assigned state: re-establish.
                    self.reestablish(now, cfg, out);
                }
                _ => {}
            },
            (UKind::Ui, Cr::Command) => out.events.push(DEvent::UnitData {
                ces: self.ces(),
                data: info,
            }),
            (UKind::Frmr, Cr::Response) => {
                tracing::warn!(tei = self.tei, "LAPD: FRMR received, re-establishing");
                if self.is_up() {
                    self.reestablish(now, cfg, out);
                }
            }
            _ => tracing::debug!(tei = self.tei, ?kind, ?cr, "LAPD: ignored U frame"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_s(
        &mut self,
        kind: SKind,
        nr: u8,
        pf: bool,
        cr: Cr,
        now: Instant,
        cfg: &LapdConfig,
        out: &mut Outputs,
    ) {
        if !self.is_up() {
            // A poll outside multiple-frame mode is answered with DM.
            if cr == Cr::Command && pf && self.state == State::TeiAssigned {
                self.send_u(out, Cr::Response, UKind::Dm, true);
            }
            return;
        }
        self.peer_busy = kind == SKind::Rnr;
        if cr == Cr::Command && pf {
            // Enquiry: answer with our receive state.
            self.send_s(out, Cr::Response, SKind::Rr, true);
        }
        if !self.nr_valid(nr) {
            self.nr_error(now, cfg, out);
            return;
        }
        match self.state {
            State::Established => {
                if kind == SKind::Rej {
                    self.ack_to(nr);
                    self.t200 = None;
                    self.start_t203(now, cfg);
                    self.retransmit_from_va(now, cfg, out);
                } else if self.peer_busy {
                    self.ack_to(nr);
                    // Keep polling the busy peer.
                    self.start_t200(now, cfg);
                } else {
                    self.ack_established(nr, now, cfg);
                    self.push_i(now, cfg, out);
                }
            }
            State::TimerRecovery => {
                if cr == Cr::Response && pf {
                    // The answer to our poll: resume.
                    self.ack_to(nr);
                    self.t200 = None;
                    self.start_t203(now, cfg);
                    self.state = State::Established;
                    if self.peer_busy {
                        self.start_t200(now, cfg);
                    } else {
                        self.retransmit_from_va(now, cfg, out);
                    }
                } else {
                    self.ack_to(nr);
                    if kind == SKind::Rej {
                        // Retransmit once the poll is answered.
                    }
                }
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_i(
        &mut self,
        ns: u8,
        nr: u8,
        p: bool,
        info: Vec<u8>,
        now: Instant,
        cfg: &LapdConfig,
        out: &mut Outputs,
    ) {
        if !self.is_up() {
            if self.state == State::TeiAssigned {
                // Q.921: an I-frame in TEI-assigned state gets DM.
                self.send_u(out, Cr::Response, UKind::Dm, p);
            }
            return;
        }
        if ns == self.vr {
            self.vr = seq_add(self.vr, 1);
            self.reject_sent = false;
            out.events.push(DEvent::Data {
                ces: self.ces(),
                data: info,
            });
            // Acknowledge at once. Piggybacking on our own next I-frame
            // would save a frame but delay the ack for a quiet layer 3.
            self.send_s(out, Cr::Response, SKind::Rr, p);
        } else if !self.reject_sent {
            self.reject_sent = true;
            self.send_s(out, Cr::Response, SKind::Rej, p);
        } else if p {
            self.send_s(out, Cr::Response, SKind::Rr, true);
        }
        if !self.nr_valid(nr) {
            self.nr_error(now, cfg, out);
            return;
        }
        match self.state {
            State::Established => {
                self.ack_established(nr, now, cfg);
                self.push_i(now, cfg, out);
            }
            State::TimerRecovery => self.ack_to(nr),
            _ => {}
        }
    }

    /// Run expired timers.
    pub fn on_tick(&mut self, now: Instant, cfg: &LapdConfig, out: &mut Outputs) {
        if self.t200.is_some_and(|t| t <= now) {
            self.t200 = None;
            self.t200_expired(now, cfg, out);
        }
        if self.t203.is_some_and(|t| t <= now) {
            self.t203 = None;
            if self.state == State::Established {
                self.rc = 0;
                self.enter_timer_recovery(now, cfg, out);
            }
        }
    }

    fn enter_timer_recovery(&mut self, now: Instant, cfg: &LapdConfig, out: &mut Outputs) {
        self.state = State::TimerRecovery;
        self.send_s(out, Cr::Command, SKind::Rr, true);
        self.rc += 1;
        self.start_t200(now, cfg);
    }

    fn t200_expired(&mut self, now: Instant, cfg: &LapdConfig, out: &mut Outputs) {
        match self.state {
            State::AwaitingEstablishment => {
                if self.rc < cfg.n200 {
                    self.rc += 1;
                    self.send_u(out, Cr::Command, UKind::Sabme, true);
                    self.start_t200(now, cfg);
                } else {
                    tracing::info!(tei = self.tei, "LAPD: no answer to SABME");
                    self.state = State::TeiAssigned;
                    self.queue.clear();
                }
            }
            State::AwaitingRelease => {
                if self.rc < cfg.n200 {
                    self.rc += 1;
                    self.send_u(out, Cr::Command, UKind::Disc, true);
                    self.start_t200(now, cfg);
                } else {
                    self.released(out);
                }
            }
            State::Established => {
                self.rc = 0;
                self.enter_timer_recovery(now, cfg, out);
            }
            State::TimerRecovery => {
                if self.rc < cfg.n200 {
                    self.send_s(out, Cr::Command, SKind::Rr, true);
                    self.rc += 1;
                    self.start_t200(now, cfg);
                } else {
                    tracing::warn!(
                        tei = self.tei,
                        "LAPD: peer stopped answering, re-establishing"
                    );
                    self.reestablish(now, cfg, out);
                }
            }
            State::TeiAssigned => {}
        }
    }
}
