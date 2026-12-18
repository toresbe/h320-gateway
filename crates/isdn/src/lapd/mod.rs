//! LAPD (ITU-T Q.921 / ETSI EN 300 125) for the network side of a basic
//! rate interface, as a sans-I/O state machine.
//!
//! [`Lapd`] takes raw D-channel frames (without flags and FCS) and the
//! current time, and returns frames to send plus [`DEvent`]s for layer 3.
//! It does:
//!
//! - TEI management as the assignment source (Q.921 §5.3): identity
//!   request, assigned, denied, check, verify and remove, with automatic
//!   TEIs 64 to 126;
//! - one data link per TEI on SAPI 0, with the multiple-frame procedures
//!   in [`link`];
//! - broadcast UI frames on the group TEI (127), which is how the network
//!   offers a call to every terminal on the bus.
//!
//! The connection endpoint suffix ([`Ces`]) given to layer 3 is the TEI
//! itself, so it is stable for as long as the terminal keeps its TEI.

pub mod frame;
mod link;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use frame::{Control, Cr, Frame, Side, UKind, SAPI_CALL_CONTROL, SAPI_MANAGEMENT, TEI_GROUP};
use link::Link;

use crate::port::{Ces, DEvent};

pub use link::State as LinkState;

/// Q.921 system parameters (§5.9).
#[derive(Debug, Clone)]
pub struct LapdConfig {
    /// T200, retransmission timer. Default 1 s.
    pub t200: Duration,
    /// T203, idle-link supervision. Default 10 s.
    pub t203: Duration,
    /// N200, retransmissions. Default 3.
    pub n200: u8,
    /// k, the window: outstanding I-frames. 1 for SAPI 0 on a basic rate
    /// interface (Q.921 §5.9.5).
    pub k: u8,
    /// T201, the TEI check timer. Default 1 s.
    pub t201: Duration,
    /// Accept frames from a TEI this side never assigned, as if it had
    /// been (instead of removing it). Terminals keep their TEI across a
    /// gateway restart, and fixed-TEI terminals never ask for one.
    pub adopt_unknown_tei: bool,
}

impl Default for LapdConfig {
    fn default() -> Self {
        LapdConfig {
            t200: Duration::from_secs(1),
            t203: Duration::from_secs(10),
            n200: 3,
            k: 1,
            t201: Duration::from_secs(1),
            adopt_unknown_tei: true,
        }
    }
}

/// What one input produced.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outputs {
    /// Frames to send, in order.
    pub frames: Vec<Frame>,
    /// Events for layer 3, in order.
    pub events: Vec<DEvent>,
}

impl Outputs {
    /// The frames encoded as the network sends them.
    pub fn encoded_frames(&self) -> Vec<Vec<u8>> {
        self.frames
            .iter()
            .map(|f| f.encode(Side::Network))
            .collect()
    }
}

/// Layer-2 management entity identifier (Q.921 §5.3.2).
const MEI: u8 = 0x0f;

/// TEI management message types (Q.921 Table 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeiMessage {
    IdentityRequest = 1,
    IdentityAssigned = 2,
    IdentityDenied = 3,
    CheckRequest = 4,
    CheckResponse = 5,
    Remove = 6,
    Verify = 7,
}

impl TeiMessage {
    fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => TeiMessage::IdentityRequest,
            2 => TeiMessage::IdentityAssigned,
            3 => TeiMessage::IdentityDenied,
            4 => TeiMessage::CheckRequest,
            5 => TeiMessage::CheckResponse,
            6 => TeiMessage::Remove,
            7 => TeiMessage::Verify,
            _ => return None,
        })
    }
}

/// Encode a TEI management UI frame from the network: `ri` reference
/// number, `ai` action indicator (a TEI, or 127 for all).
pub fn tei_management(msg: TeiMessage, ri: u16, ai: u8) -> Frame {
    Frame::new(
        SAPI_MANAGEMENT,
        TEI_GROUP,
        Cr::Command,
        Control::U {
            kind: UKind::Ui,
            pf: false,
        },
    )
    .with_info(&[MEI, (ri >> 8) as u8, ri as u8, msg as u8, (ai << 1) | 1])
}

/// A running TEI check procedure (Q.921 §5.3.5).
struct Check {
    tei: u8,
    deadline: Instant,
    sent: u8,
    answered: bool,
}

/// The network side of LAPD on one basic rate interface.
pub struct Lapd {
    cfg: LapdConfig,
    links: BTreeMap<u8, Link>,
    checks: Vec<Check>,
}

impl Lapd {
    pub fn new(cfg: LapdConfig) -> Self {
        Lapd {
            cfg,
            links: BTreeMap::new(),
            checks: Vec::new(),
        }
    }

    pub fn config(&self) -> &LapdConfig {
        &self.cfg
    }

    /// TEIs currently assigned.
    pub fn teis(&self) -> Vec<u8> {
        self.links.keys().copied().collect()
    }

    /// State of the data link of `tei`, if the TEI is assigned.
    pub fn link_state(&self, tei: u8) -> Option<LinkState> {
        self.links.get(&tei).map(|l| l.state)
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.links
            .values()
            .filter_map(Link::next_deadline)
            .chain(self.checks.iter().map(|c| c.deadline))
            .min()
    }

    /// Run expired timers.
    pub fn on_tick(&mut self, now: Instant) -> Outputs {
        let mut out = Outputs::default();
        for l in self.links.values_mut() {
            l.on_tick(now, &self.cfg, &mut out);
        }
        let mut i = 0;
        while i < self.checks.len() {
            if self.checks[i].deadline > now {
                i += 1;
                continue;
            }
            let c = &mut self.checks[i];
            if c.answered {
                self.checks.remove(i);
            } else if c.sent < 2 {
                c.sent += 1;
                c.deadline = now + self.cfg.t201;
                out.frames
                    .push(tei_management(TeiMessage::CheckRequest, 0, c.tei));
                i += 1;
            } else {
                let tei = c.tei;
                self.checks.remove(i);
                tracing::info!(tei, "LAPD: TEI check unanswered, removing");
                self.remove_tei(tei, &mut out);
            }
        }
        out
    }

    /// DL-DATA request: send a layer-3 message on a terminal's link,
    /// establishing the link first if it is down. Returns `None` if the
    /// TEI is not assigned.
    pub fn dl_data(&mut self, ces: Ces, msg: &[u8], now: Instant) -> Option<Outputs> {
        let tei = u8::try_from(ces).ok()?;
        let link = self.links.get_mut(&tei)?;
        let mut out = Outputs::default();
        link.dl_data(msg.to_vec(), now, &self.cfg, &mut out);
        Some(out)
    }

    /// DL-UNIT DATA request on the broadcast data link: a UI frame on
    /// SAPI 0 to the group TEI.
    pub fn dl_unitdata(&mut self, msg: &[u8]) -> Outputs {
        Outputs {
            frames: vec![Frame::new(
                SAPI_CALL_CONTROL,
                TEI_GROUP,
                Cr::Command,
                Control::U {
                    kind: UKind::Ui,
                    pf: false,
                },
            )
            .with_info(msg)],
            events: Vec::new(),
        }
    }

    /// Layer 1 deactivated: every data link is released. TEIs stay
    /// assigned, as terminals keep them.
    pub fn physical_down(&mut self) -> Outputs {
        let mut out = Outputs::default();
        for l in self.links.values_mut() {
            l.physical_down(&mut out);
        }
        out
    }

    /// Handle one received D-channel frame (flags and FCS removed).
    pub fn on_frame(&mut self, raw: &[u8], now: Instant) -> Outputs {
        let mut out = Outputs::default();
        let f = match Frame::decode(raw, Side::User) {
            Ok(f) => f,
            Err(e) => {
                tracing::debug!("LAPD: undecodable frame {raw:02x?}: {e:?}");
                return out;
            }
        };
        tracing::trace!("LAPD rx: {f:?}");
        match f.sapi {
            SAPI_MANAGEMENT if f.tei == TEI_GROUP => self.on_management(&f, now, &mut out),
            SAPI_CALL_CONTROL if f.tei != TEI_GROUP => {
                if !self.links.contains_key(&f.tei) {
                    if self.cfg.adopt_unknown_tei {
                        tracing::info!(tei = f.tei, "LAPD: adopting a TEI assigned before");
                        self.links.insert(f.tei, Link::new(f.tei));
                    } else {
                        // Make the terminal ask again (Q.921 §5.3.4.1).
                        out.frames
                            .push(tei_management(TeiMessage::Remove, 0, f.tei));
                        return out;
                    }
                }
                let link = self.links.get_mut(&f.tei).expect("inserted above");
                link.on_frame(f, now, &self.cfg, &mut out);
            }
            _ => tracing::debug!("LAPD: ignored frame {f:?}"),
        }
        out
    }

    fn on_management(&mut self, f: &Frame, now: Instant, out: &mut Outputs) {
        if !matches!(
            f.control,
            Control::U {
                kind: UKind::Ui,
                ..
            }
        ) || f.info.len() < 5
        {
            return;
        }
        if f.info[0] != MEI {
            return;
        }
        let ri = u16::from_be_bytes([f.info[1], f.info[2]]);
        let ai = f.info[4] >> 1;
        let Some(msg) = TeiMessage::from_u8(f.info[3]) else {
            return;
        };
        match msg {
            TeiMessage::IdentityRequest => {
                let wanted = (64..=126).contains(&ai) && !self.links.contains_key(&ai);
                let tei = if wanted { Some(ai) } else { self.free_tei() };
                let tei = match tei {
                    Some(t) => Some(t),
                    None => {
                        // Pool exhausted: reclaim TEIs whose links are down.
                        self.reclaim_idle(out);
                        self.free_tei()
                    }
                };
                match tei {
                    Some(tei) => {
                        tracing::info!(tei, ri, "LAPD: assigning TEI");
                        self.links.insert(tei, Link::new(tei));
                        out.frames
                            .push(tei_management(TeiMessage::IdentityAssigned, ri, tei));
                    }
                    None => {
                        out.frames
                            .push(tei_management(TeiMessage::IdentityDenied, ri, TEI_GROUP))
                    }
                }
            }
            TeiMessage::Verify => {
                if self.links.contains_key(&ai) {
                    self.start_check(ai, now, out);
                } else if ai < TEI_GROUP {
                    out.frames.push(tei_management(TeiMessage::Remove, 0, ai));
                }
            }
            TeiMessage::CheckResponse => {
                // Ai lists one or more TEIs in use by the responder.
                for &a in &f.info[4..] {
                    let t = a >> 1;
                    for c in self.checks.iter_mut().filter(|c| c.tei == t) {
                        c.answered = true;
                    }
                    if !self.links.contains_key(&t) && t < TEI_GROUP && self.cfg.adopt_unknown_tei {
                        self.links.insert(t, Link::new(t));
                    }
                }
            }
            // Network-to-user messages; a user should not send these.
            _ => tracing::debug!(?msg, "LAPD: unexpected TEI management message"),
        }
    }

    fn free_tei(&self) -> Option<u8> {
        (64..=126u8).find(|t| !self.links.contains_key(t))
    }

    fn start_check(&mut self, tei: u8, now: Instant, out: &mut Outputs) {
        if self.checks.iter().any(|c| c.tei == tei) {
            return;
        }
        out.frames
            .push(tei_management(TeiMessage::CheckRequest, 0, tei));
        self.checks.push(Check {
            tei,
            deadline: now + self.cfg.t201,
            sent: 1,
            answered: false,
        });
    }

    fn reclaim_idle(&mut self, out: &mut Outputs) {
        let idle: Vec<u8> = self
            .links
            .iter()
            .filter(|(_, l)| l.state == LinkState::TeiAssigned)
            .map(|(&t, _)| t)
            .collect();
        for t in idle {
            self.remove_tei(t, out);
        }
    }

    fn remove_tei(&mut self, tei: u8, out: &mut Outputs) {
        if let Some(mut l) = self.links.remove(&tei) {
            l.removed(out);
        }
        // Q.921 §5.3.4.1: the remove message is sent twice.
        out.frames.push(tei_management(TeiMessage::Remove, 0, tei));
        out.frames.push(tei_management(TeiMessage::Remove, 0, tei));
    }
}

#[cfg(test)]
mod tests;
