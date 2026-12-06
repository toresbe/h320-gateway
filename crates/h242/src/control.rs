//! The H.242 control state machine for one call.
//!
//! [`Control`] decides every BAS code a call sends and interprets every BAS
//! code it receives. It does no I/O and keeps no clock of its own: the
//! caller (normally [`crate::Link`]) asks it for one BAS code per channel
//! per sub-multiframe, feeds it received codes and alignment status, and
//! advances its timers with [`Control::tick`].
//!
//! What it does, following ETS 300 143 (the European text of H.242):
//!
//! - Capability exchange (sequence A). From the start of the call it sends
//!   its capability set over and over: the marker (111)[24] then the
//!   capability codes. Once it holds the far end's set, has frame and
//!   multiframe alignment, and sees the far end's A bit at 0, it sends one
//!   more complete set, then a marker and the mode commands. If the far end
//!   later restarts its own exchange, it answers with one set.
//! - Mode switching (sequence B). It picks the transmit mode from both
//!   capability sets and [`Preferences`] and sends the commands. A mode
//!   takes effect at the start of the sub-multiframe after the one carrying
//!   the command. Switches wait while the far end's A bit is 1.
//! - Additional channels (1B to 2B). The calling terminal asks for a second
//!   B-channel ([`Event::RequestChannel`]) when both sets allow it. The new
//!   channel carries FAS and BAS with its channel number until both ends
//!   are aligned on it; then the transfer rate command moves the call to 2B.
//! - H.230 control and indication: sent with [`Control::send_ci`], reported
//!   as [`Event::ControlIndication`].
//! - Timers T1 (capability exchange, 10 s), T2 (additional channel, 10 s)
//!   and T3 (loss of alignment, 1 s), with recoveries R0 (redo the
//!   capability exchange) and R2 (drop the faulty additional channel).
//!
//! Not implemented: unframed mode 0U (outcome A-II only reports a fault),
//! mode 0 forcing, data channels (LSD/HSD/MLP), encryption and BONDING.

use std::collections::VecDeque;

use h221::BasCode;

use crate::caps::CapabilitySet;
use crate::codes::{self, CAP_MARK};
use crate::h230::ControlIndication;
use crate::mode::{select_mode, Mode, Preferences};
use crate::parse::{BasItem, BasParser};

/// Capability exchange timer (ETS 300 143 §6.1.1).
pub const T1_MS: u32 = 10_000;
/// Additional channel synchronisation timer (§7.1.2).
pub const T2_MS: u32 = 10_000;
/// Loss of alignment timer (§8.4).
pub const T3_MS: u32 = 1_000;
/// Times T1 is restarted before the exchange is declared failed.
/// SPEC-CHECK: the ETS only says restarts must not go on forever.
const MAX_T1_RESTARTS: u8 = 3;
/// A capability set received this long after our last one makes us answer
/// with a set of our own (the far end is redoing its exchange).
/// SPEC-CHECK: H.242 has no such window; it keeps two terminals that
/// both answer from looping.
const ANSWER_WINDOW_MS: u64 = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Placed the call; adds and numbers the additional channels.
    Caller,
    Callee,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub role: Role,
    /// What we can receive. Our transmit modes are kept within it too.
    pub caps: CapabilitySet,
    pub prefs: Preferences,
    /// B-channels the call may use (2 on BRI).
    pub max_channels: usize,
    /// Report every BAS code sent and received as [`Event::Bas`].
    pub trace_bas: bool,
}

impl Config {
    pub fn new(role: Role, caps: CapabilitySet) -> Self {
        Self {
            role,
            caps,
            prefs: Preferences::default(),
            max_channels: 2,
            trace_bas: false,
        }
    }
}

/// Receive-side state of one channel, from the H.221 receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelStatus {
    pub frame_aligned: bool,
    pub multiframe_aligned: bool,
    /// The far end's A bit: it has no alignment on what we send.
    pub remote_alarm: bool,
}

impl Default for ChannelStatus {
    fn default() -> Self {
        Self {
            frame_aligned: false,
            multiframe_aligned: false,
            remote_alarm: true,
        }
    }
}

impl ChannelStatus {
    pub fn aligned(&self) -> bool {
        self.frame_aligned && self.multiframe_aligned
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Tx,
    Rx,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// T1 ran out without frame alignment (outcome A-II).
    NoFraming,
    /// T1 ran out too many times.
    CapabilityExchangeFailed,
    /// An additional channel did not synchronise within T2.
    ChannelTimeout(usize),
    /// Alignment on a channel stayed lost for T3.
    AlignmentLost(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The far end sent a new or changed capability set.
    RemoteCapabilities(CapabilitySet),
    /// The first capability exchange finished and mode commands went out.
    CapabilityExchangeComplete,
    /// Our transmit mode changed, from the current sub-multiframe.
    TxMode(Mode),
    /// The far end's transmit mode changed, from its next sub-multiframe.
    RxMode(Mode),
    ControlIndication(ControlIndication),
    /// Please connect B-channel `n` (0 is the initial channel) to the far
    /// end, then call [`Control::channel_connected`].
    RequestChannel(usize),
    /// B-channel `n` should be cleared.
    DropChannel(usize),
    /// The far end numbered additional channel `ch`.
    ChannelNumber {
        ch: usize,
        number: u8,
    },
    Fault(Fault),
    /// A BAS code, when tracing is on.
    Bas {
        ch: usize,
        dir: Direction,
        code: BasCode,
    },
}

#[derive(Debug, Clone)]
struct CapTx {
    codes: Vec<BasCode>,
    pos: usize,
    /// Complete sets sent since the exchange became ready.
    qualifying: u32,
    /// The set being sent started after the exchange became ready.
    set_qualifies: bool,
}

#[derive(Debug, Clone, Default)]
struct TxSched {
    /// Capability sets being sent.
    cap: Option<CapTx>,
    /// The rest of a group of codes that must go out back to back.
    group: VecDeque<BasCode>,
    queue: VecDeque<Vec<BasCode>>,
    /// Codes repeated in turn when there is nothing else to send.
    idle: Vec<BasCode>,
    idle_pos: usize,
    /// Follows our own codes, so escape bytes are never taken as commands.
    parser: BasParser,
}

#[derive(Debug, Clone, Default)]
struct Chan {
    connected: bool,
    requested: bool,
    in_use: bool,
    status: ChannelStatus,
    parser: BasParser,
    tx: TxSched,
    t2: Option<u32>,
    t3: Option<u32>,
    number: Option<u8>,
}

#[derive(Debug, Clone)]
pub struct Control {
    cfg: Config,
    chans: Vec<Chan>,
    now: u64,
    remote_caps: Option<CapabilitySet>,
    collecting: Option<Vec<BasItem>>,
    tx_mode: Mode,
    pending_tx: Option<Mode>,
    /// The mode we have commanded, or are about to.
    target: Mode,
    /// A switch waiting for the far end's A bit to clear.
    held: Option<Mode>,
    rx_mode: Mode,
    exchange_done: bool,
    t1: Option<u32>,
    t1_restarts: u8,
    last_set_sent: Option<u64>,
    events: VecDeque<Event>,
}

fn expire(timer: &mut Option<u32>, ms: u32) -> bool {
    match *timer {
        Some(t) if t <= ms => {
            *timer = None;
            true
        }
        Some(t) => {
            *timer = Some(t - ms);
            false
        }
        None => false,
    }
}

impl Control {
    pub fn new(cfg: Config) -> Self {
        let n = cfg.max_channels.max(1);
        let mut c = Self {
            cfg,
            chans: vec![Chan::default(); n],
            now: 0,
            remote_caps: None,
            collecting: None,
            tx_mode: Mode::INITIAL,
            pending_tx: None,
            target: Mode::INITIAL,
            held: None,
            rx_mode: Mode::INITIAL,
            exchange_done: false,
            t1: None,
            t1_restarts: 0,
            last_set_sent: None,
            events: VecDeque::new(),
        };
        c.chans[0].connected = true;
        c.start_exchange();
        c
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Our transmit mode for the current sub-multiframe.
    pub fn tx_mode(&self) -> Mode {
        self.tx_mode
    }

    /// The far end's transmit mode, as last commanded.
    pub fn rx_mode(&self) -> Mode {
        self.rx_mode
    }

    pub fn remote_capabilities(&self) -> Option<&CapabilitySet> {
        self.remote_caps.as_ref()
    }

    pub fn is_exchange_done(&self) -> bool {
        self.exchange_done
    }

    pub fn is_connected(&self, ch: usize) -> bool {
        self.chans.get(ch).is_some_and(|c| c.connected)
    }

    /// Channels carrying traffic: the initial one plus synchronised
    /// additional ones.
    pub fn channels_up(&self) -> u8 {
        1 + self.chans[1..].iter().filter(|c| c.in_use).count() as u8
    }

    pub fn poll_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    // ---- Inputs ----

    /// Advances the timers by `ms` milliseconds.
    pub fn tick(&mut self, ms: u32) {
        self.now += u64::from(ms);
        if expire(&mut self.t1, ms) {
            self.on_t1();
        }
        for ch in 0..self.chans.len() {
            if expire(&mut self.chans[ch].t2, ms) {
                self.events
                    .push_back(Event::Fault(Fault::ChannelTimeout(ch)));
                self.drop_channel(ch);
            }
            if expire(&mut self.chans[ch].t3, ms) {
                self.events
                    .push_back(Event::Fault(Fault::AlignmentLost(ch)));
                if ch == 0 {
                    // R0: redo the capability exchange.
                    self.start_exchange();
                } else {
                    // R2: drop the faulty connection.
                    self.drop_channel(ch);
                }
            }
        }
    }

    /// Updates the receive status of channel `ch`.
    pub fn rx_status(&mut self, ch: usize, st: ChannelStatus) {
        let c = &mut self.chans[ch];
        if !c.connected {
            return;
        }
        let old = std::mem::replace(&mut c.status, st);
        if !st.frame_aligned {
            c.parser.reset();
            if ch == 0 {
                self.collecting = None;
            }
        }
        let watched = if ch == 0 {
            self.exchange_done
        } else {
            c.in_use
        };
        if st.aligned() {
            c.t3 = None;
        } else if watched && old.aligned() {
            c.t3 = Some(T3_MS);
        }
        if ch == 0 {
            if old.remote_alarm && !st.remote_alarm {
                if let Some(m) = self.held.take() {
                    self.apply_mode(m);
                }
            }
        } else if !c.in_use && st.aligned() && !st.remote_alarm {
            c.in_use = true;
            c.t2 = None;
            let m = self.select_now();
            self.apply_mode(m);
        }
    }

    /// Feeds a BAS code received on channel `ch`.
    pub fn rx_bas(&mut self, ch: usize, code: BasCode) {
        if self.cfg.trace_bas {
            self.events.push_back(Event::Bas {
                ch,
                dir: Direction::Rx,
                code,
            });
        }
        let Some(item) = self.chans[ch].parser.push(code) else {
            return;
        };
        if ch == 0 {
            self.rx_item(item);
            return;
        }
        match item {
            BasItem::Command(c) if c.0 >> 5 == 0b001 && (18..=22).contains(&c.value()) => {
                let number = c.value() - 16;
                if self.chans[ch].number != Some(number) {
                    self.chans[ch].number = Some(number);
                    self.events.push_back(Event::ChannelNumber { ch, number });
                }
            }
            BasItem::Ci(ci) => self.events.push_back(Event::ControlIndication(ci)),
            _ => {}
        }
    }

    /// B-channel `ch` is connected to the far end.
    pub fn channel_connected(&mut self, ch: usize) {
        let mut c = Chan {
            connected: true,
            t2: Some(T2_MS),
            ..Chan::default()
        };
        // H.221 Table A.5: an additional channel names itself in its BAS.
        // SPEC-CHECK: whether it should send anything else once in use.
        c.tx.idle = vec![codes::channel_number(ch as u8 + 1)];
        self.chans[ch] = c;
    }

    /// B-channel `ch` was cleared.
    pub fn channel_disconnected(&mut self, ch: usize) {
        let was_in_use = self.chans[ch].in_use;
        self.chans[ch] = Chan::default();
        if was_in_use {
            let m = self.select_now();
            self.apply_mode(m);
        }
    }

    /// Sends an H.230 control or indication signal.
    pub fn send_ci(&mut self, ci: ControlIndication) {
        self.chans[0].tx.queue.push_back(ci.to_codes());
    }

    /// Changes the mode preferences and switches mode if that changes the
    /// choice.
    pub fn set_preferences(&mut self, prefs: Preferences) {
        self.cfg.prefs = prefs;
        if self.exchange_done {
            let m = self.select_now();
            self.apply_mode(m);
        }
    }

    /// Changes what we can receive and announces it with a new set.
    pub fn set_capabilities(&mut self, caps: CapabilitySet) {
        self.cfg.caps = caps;
        if self.chans[0].tx.cap.is_none() {
            self.start_cap_tx();
        }
    }

    // ---- Output ----

    /// The BAS code for the next sub-multiframe of channel `ch`. Call it
    /// once per sub-multiframe per connected channel, channel 0 first,
    /// just before the even frame is stamped. After the call for channel
    /// 0, [`Control::tx_mode`] is the mode for this sub-multiframe.
    pub fn tx_submultiframe(&mut self, ch: usize) -> BasCode {
        if ch == 0 {
            if let Some(m) = self.pending_tx.take() {
                if m != self.tx_mode {
                    self.tx_mode = m;
                    self.events.push_back(Event::TxMode(m));
                }
            }
        }
        let code = self.next_code(ch);
        let item = self.chans[ch].tx.parser.push(code);
        if ch == 0 {
            if let Some(BasItem::Command(c)) = item {
                let mut m = self.tx_mode;
                if m.apply(c) && m != self.tx_mode {
                    self.pending_tx = Some(m);
                }
            }
        }
        if self.cfg.trace_bas {
            self.events.push_back(Event::Bas {
                ch,
                dir: Direction::Tx,
                code,
            });
        }
        code
    }

    // ---- Internals ----

    fn ready(&self) -> bool {
        let s = self.chans[0].status;
        self.remote_caps.is_some() && s.aligned() && !s.remote_alarm
    }

    fn cap_codes(&self) -> Vec<BasCode> {
        let mut v = vec![CAP_MARK];
        v.extend(self.cfg.caps.to_codes());
        v
    }

    fn start_cap_tx(&mut self) {
        let codes = self.cap_codes();
        self.chans[0].tx.cap = Some(CapTx {
            codes,
            pos: 0,
            qualifying: 0,
            set_qualifies: false,
        });
    }

    fn start_exchange(&mut self) {
        self.exchange_done = false;
        self.t1 = Some(T1_MS);
        self.start_cap_tx();
    }

    fn select_now(&self) -> Mode {
        let remote = self.remote_caps.clone().unwrap_or_default();
        select_mode(&self.cfg.caps, &remote, &self.cfg.prefs, self.channels_up())
    }

    fn next_code(&mut self, ch: usize) -> BasCode {
        let ready = ch == 0 && self.ready();
        if let Some(c) = self.chans[ch].tx.group.pop_front() {
            return c;
        }
        let fresh_codes = self.cap_codes();
        let now = self.now;
        let mut finish = false;
        if let Some(cap) = &mut self.chans[ch].tx.cap {
            if cap.pos == cap.codes.len() {
                cap.pos = 0;
                if cap.set_qualifies {
                    cap.qualifying += 1;
                }
                self.last_set_sent = Some(now);
            }
            if cap.pos == 0 {
                if cap.qualifying >= 1 && ready {
                    finish = true;
                } else {
                    cap.set_qualifies = ready;
                    cap.codes = fresh_codes;
                }
            }
            if !finish {
                let c = cap.codes[cap.pos];
                cap.pos += 1;
                return c;
            }
        }
        if finish {
            self.finish_exchange();
            return self.chans[0].tx.group.pop_front().expect("marker queued");
        }
        let tx = &mut self.chans[ch].tx;
        if let Some(group) = tx.queue.pop_front() {
            tx.group.extend(group);
            if let Some(c) = tx.group.pop_front() {
                return c;
            }
        }
        if tx.idle.is_empty() {
            return self.tx_mode.audio.command();
        }
        let c = tx.idle[tx.idle_pos % tx.idle.len()];
        tx.idle_pos = (tx.idle_pos + 1) % tx.idle.len();
        c
    }

    /// Ends capability sets with a marker and the mode commands.
    fn finish_exchange(&mut self) {
        let mode = self.select_now();
        let tx = &mut self.chans[0].tx;
        tx.cap = None;
        tx.group.push_back(CAP_MARK);
        tx.group.extend(mode.commands_from(&self.target));
        tx.idle = mode.commands();
        tx.idle_pos = 0;
        self.target = mode;
        self.held = None;
        self.t1 = None;
        self.t1_restarts = 0;
        if !self.exchange_done {
            self.exchange_done = true;
            self.events.push_back(Event::CapabilityExchangeComplete);
        }
        self.maybe_request_channels();
    }

    fn maybe_request_channels(&mut self) {
        if self.cfg.role != Role::Caller {
            return;
        }
        let Some(remote) = &self.remote_caps else {
            return;
        };
        let want = usize::from(remote.channels.min(self.cfg.caps.channels)).min(self.chans.len());
        for ch in 1..want {
            let c = &mut self.chans[ch];
            if !c.connected && !c.requested {
                c.requested = true;
                self.events.push_back(Event::RequestChannel(ch));
            }
        }
    }

    /// Commands `mode` unless it is already the target.
    fn apply_mode(&mut self, mode: Mode) {
        if self.chans[0].tx.cap.is_some() {
            // The end of the capability exchange will pick the mode.
            return;
        }
        if self.chans[0].status.remote_alarm {
            self.held = Some(mode);
            return;
        }
        if mode == self.target {
            return;
        }
        let tx = &mut self.chans[0].tx;
        tx.queue.push_back(mode.commands_from(&self.target));
        tx.idle = mode.commands();
        tx.idle_pos = 0;
        self.target = mode;
    }

    fn drop_channel(&mut self, ch: usize) {
        self.events.push_back(Event::DropChannel(ch));
        self.channel_disconnected(ch);
    }

    fn on_t1(&mut self) {
        if self.exchange_done {
            return;
        }
        if !self.chans[0].status.frame_aligned {
            self.events.push_back(Event::Fault(Fault::NoFraming));
        }
        self.t1_restarts += 1;
        if self.t1_restarts > MAX_T1_RESTARTS {
            self.events
                .push_back(Event::Fault(Fault::CapabilityExchangeFailed));
        } else {
            self.t1 = Some(T1_MS);
        }
    }

    fn rx_item(&mut self, item: BasItem) {
        match item {
            BasItem::CapMark => {
                if let Some(items) = self.collecting.take() {
                    if !items.is_empty() {
                        self.complete_set(items);
                    }
                }
                self.collecting = Some(Vec::new());
            }
            i if i.is_capability() => {
                if let Some(c) = &mut self.collecting {
                    c.push(i);
                }
            }
            BasItem::Command(code) => {
                if let Some(items) = self.collecting.take() {
                    // A set should end with a marker before the command.
                    // Accept it anyway rather than lose the capabilities.
                    if !items.is_empty() {
                        self.complete_set(items);
                    }
                }
                let mut m = self.rx_mode;
                if m.apply(code) && m != self.rx_mode {
                    self.rx_mode = m;
                    self.events.push_back(Event::RxMode(m));
                }
            }
            BasItem::Ci(ci) => self.events.push_back(Event::ControlIndication(ci)),
            _ => {}
        }
    }

    fn complete_set(&mut self, items: Vec<BasItem>) {
        let caps = CapabilitySet::from_items(&items);
        if caps.is_neutral() {
            return;
        }
        let changed = self.remote_caps.as_ref() != Some(&caps);
        if changed {
            self.remote_caps = Some(caps.clone());
            self.events.push_back(Event::RemoteCapabilities(caps));
        }
        if !self.exchange_done {
            return;
        }
        let recently_sent = self
            .last_set_sent
            .is_some_and(|t| self.now.saturating_sub(t) <= ANSWER_WINDOW_MS);
        if self.chans[0].tx.cap.is_none() && !recently_sent {
            // The far end is redoing its exchange: answer with our set.
            self.start_cap_tx();
        } else if changed {
            let m = self.select_now();
            self.apply_mode(m);
            self.maybe_request_channels();
        }
    }
}
