//! The H.242 control state machine for one call.
//!
//! [`Control`] decides every BAS code a call sends and interprets every BAS
//! code it receives. It does no I/O and keeps no clock of its own: the
//! caller (normally [`crate::Link`]) asks it for one BAS code per channel
//! per sub-multiframe, feeds it received codes and alignment status, and
//! advances its timers with [`Control::tick`].
//!
//! What it does, following ITU-T H.242 (03/2009):
//!
//! - Initialisation (§9.1.1): the call starts in mode 0F, repeating the
//!   commands [1B][A-law] for 440 ms, then starts sequence A.
//! - Capability exchange (sequence A, §8.1). It sends its capability set
//!   over and over: the marker (111)[24] then the capability codes. Once it
//!   holds the far end's complete set, has frame and multiframe alignment,
//!   and sees the far end's A bit at 0, it finishes one more complete set,
//!   then sends a marker and the mode commands. When the far end starts a
//!   new sequence A later in the call, it answers with its own set. If T1
//!   runs out, it ends the sequence with a command and starts again.
//! - Mode switching (sequence B). It picks the transmit mode from both
//!   capability sets and [`Preferences`] and sends the commands. A mode
//!   takes effect at the start of the sub-multiframe after the one carrying
//!   the command. Switches wait while the far end's A bit is 1.
//! - Additional channels (1B to 2B, §9.1.2). The calling terminal asks for
//!   a second B-channel ([`Event::RequestChannel`]) when both sets allow
//!   it. The new channel carries only FAS and BAS, its BAS giving the
//!   channel number (H.221 Table A.5). Once the far end's A bit on it is 0,
//!   the transfer rate command moves the call to 2B.
//! - H.230 control and indication: sent with [`Control::send_ci`], reported
//!   as [`Event::ControlIndication`].
//! - Timers T1 (capability exchange, 10 s), Ta (additional channel, 10 s)
//!   and T3 (loss of alignment, 1 s). When T3 runs out it forces mode 0 and
//!   then starts over (initial channel) or drops the channel (additional
//!   channel).
//! - Mode 0 forcing (§9.3), as recovery after T3 (§10.1.1): it switches to
//!   mode 0F, sends a capability set with nothing but A-law on one channel,
//!   and once the far end is in mode 0F too, redoes the capability exchange
//!   with its real set. Additional channels stay connected, idle (§9.3.2 b).
//! - Mode 0 forcing by the far end needs no special code: its reduced
//!   capability set makes [`select_mode`] pick framed G.711 on one channel.
//!
//! Not implemented: unframed mode 0U (outcome A-II only reports a fault),
//! data channels (LSD/HSD/MLP), encryption, H.263 and BONDING.

use std::collections::VecDeque;

use h221::BasCode;

use crate::caps::CapabilitySet;
use crate::codes::{self, CAP_MARK};
use crate::h230::ControlIndication;
use crate::mode::{select_mode_following, AudioMode, Mode, Preferences, VideoMode};
use crate::parse::{BasItem, BasParser};

/// Capability exchange timer (H.242 §8.1, at least 10 s).
pub const T1_MS: u32 = 10_000;
/// Additional channel synchronisation timer (§9.1.2, at least 10 s).
pub const TA_MS: u32 = 10_000;
/// Loss of alignment timer (at least 1 s).
pub const T3_MS: u32 = 1_000;
/// How long the initial [1B][A-law] commands are repeated (450 ± 50 ms).
pub const INIT_COMMANDS_MS: u32 = 440;
/// Times T1 is restarted before the exchange is declared failed.
/// H.242 lets outcome III restart forever; this crate reports a fault after
/// this many restarts but keeps trying.
const MAX_T1_RESTARTS: u8 = 3;

/// A far-end audio change within this long of our own mode change is not
/// followed (see [`Preferences::follow_remote_audio`]).
const FOLLOW_HOLDOFF_MS: u64 = 1000;

/// The far end's audio mode is followed once it has held this long, so the
/// single steps of a multi-command mode switch are not.
const FOLLOW_STABLE_MS: u64 = 300;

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
    /// As the caller, wait this long after the capability exchange
    /// before asking for the additional channel.
    pub add_channel_delay_ms: u64,
}

impl Config {
    pub fn new(role: Role, caps: CapabilitySet) -> Self {
        Self {
            role,
            caps,
            prefs: Preferences::default(),
            max_channels: 2,
            trace_bas: false,
            add_channel_delay_ms: 0,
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
    /// An additional channel did not synchronise within Ta.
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
    /// Channel `ch`'s receive status changed (frame and multiframe
    /// alignment, the far end's A bit).
    ChannelStatus {
        ch: usize,
        status: ChannelStatus,
    },
    /// The multiframe bits of a multiframe received on channel `ch`,
    /// when tracing is on.
    Multiframe {
        ch: usize,
        info: h221::fas::MultiframeInfo,
    },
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
    /// T1 ran out: end with a command at the next set boundary, then
    /// start again.
    restart: bool,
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
    ta: Option<u32>,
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
    /// When `target` last changed, in ms of [`Control::tick`] time.
    target_since: u64,
    /// The audio mode the far end switched to on its own, which we follow.
    followed_audio: Option<AudioMode>,
    /// The far end went down to this many channels: transmit no more
    /// until another channel connects.
    remote_channels_limit: Option<u8>,
    /// The far end has sent audio since the exchange finished.
    remote_audio_seen: bool,
    /// The far end's audio mode and since when (ms), for following it.
    rx_audio: (AudioMode, u64),
    forcing: Option<Forcing>,
    exchange_done: bool,
    exchange_done_at: u64,
    t1: Option<u32>,
    t1_restarts: u8,
    /// Time left of the initial [1B][A-law] repetition.
    init: Option<u32>,
    /// The far end has sent capabilities since its last command.
    remote_in_sequence: bool,
    /// We started sequence A and have not yet seen the far end's command
    /// that ends it.
    awaiting_remote_command: bool,
    events: VecDeque<Event>,
}

/// Progress of mode 0 forcing (§9.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Forcing {
    /// The reduced capability set is going out.
    Exchange,
    /// It has; the far end is not in mode 0F yet.
    AwaitMode0,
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
            target_since: 0,
            followed_audio: None,
            remote_audio_seen: false,
            remote_channels_limit: None,
            rx_audio: (AudioMode::G711A, 0),
            forcing: None,
            exchange_done: false,
            exchange_done_at: 0,
            t1: None,
            t1_restarts: 0,
            init: Some(INIT_COMMANDS_MS),
            remote_in_sequence: false,
            awaiting_remote_command: false,
            events: VecDeque::new(),
        };
        c.chans[0].connected = true;
        c.chans[0].tx.idle = vec![codes::rate(1), Mode::INITIAL.audio.command()];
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
        self.follow_remote_audio();
        if self.exchange_done {
            self.maybe_request_channels();
        }
        if self.forcing == Some(Forcing::AwaitMode0) && self.remote_in_mode_0() {
            self.forcing = None;
            self.start_exchange();
        }
        if expire(&mut self.init, ms) {
            self.start_exchange();
        }
        if expire(&mut self.t1, ms) {
            self.on_t1();
        }
        for ch in 0..self.chans.len() {
            if expire(&mut self.chans[ch].ta, ms) {
                self.events
                    .push_back(Event::Fault(Fault::ChannelTimeout(ch)));
                self.drop_channel(ch);
            }
            if expire(&mut self.chans[ch].t3, ms) {
                self.events
                    .push_back(Event::Fault(Fault::AlignmentLost(ch)));
                if ch == 0 {
                    // §10.1.1: mode 0 forcing, then a new initialisation.
                    self.force_mode_0();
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
        self.events
            .push_back(Event::ChannelStatus { ch, status: st });
        let c = &mut self.chans[ch];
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
            c.ta = None;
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
        self.remote_channels_limit = None;
        let mut c = Chan {
            connected: true,
            ta: Some(TA_MS),
            ..Chan::default()
        };
        // H.221 §2.7.1: an additional channel's BAS carries only its channel
        // number (Table A.5), before and after it is in use. (TIX is for
        // MCUs.)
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
        match &mut self.chans[0].tx.cap {
            None => self.start_cap_tx(),
            Some(cap) => {
                // Sets already sent announced the old capabilities: do not
                // let them end the exchange.
                cap.qualifying = 0;
                cap.set_qualifies = false;
            }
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
        if self.forcing.is_some() {
            v.extend(self.reduced_caps().to_codes());
            return v;
        }
        let mbe_ok = self.remote_caps.as_ref().is_some_and(|c| c.mbe_cap);
        if mbe_ok {
            v.extend(self.cfg.caps.to_codes());
        } else {
            v.extend(self.cfg.caps.without_mbe().to_codes());
        }
        v
    }

    fn start_cap_tx(&mut self) {
        let codes = self.cap_codes();
        self.chans[0].tx.cap = Some(CapTx {
            codes,
            pos: 0,
            qualifying: 0,
            set_qualifies: false,
            restart: false,
        });
        self.awaiting_remote_command = true;
    }

    fn start_exchange(&mut self) {
        self.exchange_done = false;
        self.followed_audio = None;
        self.remote_audio_seen = false;
        self.remote_channels_limit = None;
        self.t1 = Some(T1_MS);
        self.start_cap_tx();
    }

    /// Forces both ends back to mode 0F (§9.3), then starts over.
    fn force_mode_0(&mut self) {
        self.forcing = Some(Forcing::Exchange);
        // Sequence B first, ahead of the capability set. The far end's A
        // bit does not hold it up: we may have lost the far end's framing
        // while it still has ours.
        let mode = Mode::INITIAL;
        let tx = &mut self.chans[0].tx;
        tx.group.extend(mode.commands_from(&self.target));
        tx.queue.clear();
        tx.idle = mode.commands();
        tx.idle_pos = 0;
        self.target = mode;
        self.target_since = self.now;
        self.held = None;
        self.start_exchange();
    }

    /// The capability set that forces mode 0 (§9.3.1): A-law, 1B.
    fn reduced_caps(&self) -> CapabilitySet {
        CapabilitySet {
            audio: crate::caps::AudioCaps {
                alaw: true,
                ..Default::default()
            },
            ..CapabilitySet::default()
        }
    }

    fn remote_in_mode_0(&self) -> bool {
        self.chans[0].status.aligned()
            && matches!(self.rx_mode.audio, AudioMode::G711A | AudioMode::G711U)
            && self.rx_mode.video == VideoMode::Off
            && self.rx_mode.channels == 1
    }

    fn select_now(&self) -> Mode {
        if self.forcing.is_some() {
            return Mode::INITIAL;
        }
        let remote = self.remote_caps.clone().unwrap_or_default();
        select_mode_following(
            &self.cfg.caps,
            &remote,
            &self.cfg.prefs,
            self.channels_up()
                .min(self.remote_channels_limit.unwrap_or(u8::MAX)),
            self.followed_audio,
        )
    }

    fn next_code(&mut self, ch: usize) -> BasCode {
        let ready = ch == 0 && self.ready();
        if let Some(c) = self.chans[ch].tx.group.pop_front() {
            return c;
        }
        let fresh_codes = self.cap_codes();
        let restart_cmd = self.tx_mode.audio.command();
        let mut finish = false;
        if let Some(cap) = &mut self.chans[ch].tx.cap {
            if cap.pos == cap.codes.len() {
                cap.pos = 0;
                if cap.set_qualifies {
                    cap.qualifying += 1;
                }
            }
            if cap.pos == 0 {
                if cap.restart {
                    // §8.1.3.1: end the timed-out sequence with a command,
                    // then start a new one.
                    cap.restart = false;
                    cap.qualifying = 0;
                    cap.set_qualifies = false;
                    let tx = &mut self.chans[ch].tx;
                    tx.group.extend([CAP_MARK, restart_cmd]);
                    return tx.group.pop_front().expect("just queued");
                }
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
            tx.idle = self.target.commands();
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
        self.target_since = self.now;
        self.target = mode;
        self.held = None;
        if self.forcing.is_some() {
            // T1 keeps running, in case the far end never gets there.
            self.forcing = Some(Forcing::AwaitMode0);
            return;
        }
        self.t1 = None;
        self.t1_restarts = 0;
        if !self.exchange_done {
            self.exchange_done = true;
            self.exchange_done_at = self.now;
            self.events.push_back(Event::CapabilityExchangeComplete);
        }
        self.maybe_request_channels();
    }

    fn maybe_request_channels(&mut self) {
        if self.cfg.role != Role::Caller {
            return;
        }
        if self.now < self.exchange_done_at + self.cfg.add_channel_delay_ms {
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
    /// Takes up the far end's audio mode once it has held for
    /// [`FOLLOW_STABLE_MS`]; see [`Preferences::follow_remote_audio`].
    fn follow_remote_audio(&mut self) {
        let (audio, since) = self.rx_audio;
        if !self.exchange_done
            || !self.cfg.prefs.follow_remote_audio
            || self.now < since + FOLLOW_STABLE_MS
        {
            return;
        }
        if audio != AudioMode::Off {
            self.remote_audio_seen = true;
        }
        // Follow only a change the far end made on its own: one that began
        // right after our own switch may be the far end following us, and
        // answering it would ping-pong. Terminals also open with audio off
        // while their encoder starts; only an Off after real audio is a
        // choice.
        if self.followed_audio == Some(audio)
            || since < self.target_since + FOLLOW_HOLDOFF_MS
            || (audio == AudioMode::Off && !self.remote_audio_seen)
        {
            return;
        }
        self.followed_audio = Some(audio);
        let m = self.select_now();
        self.apply_mode(m);
    }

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
        self.target_since = self.now;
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
        if self.forcing == Some(Forcing::AwaitMode0) {
            // The far end took no notice. A fresh exchange is all that is
            // left to try.
            self.forcing = None;
            self.start_exchange();
            return;
        }
        self.t1_restarts += 1;
        if self.t1_restarts > MAX_T1_RESTARTS {
            self.events
                .push_back(Event::Fault(Fault::CapabilityExchangeFailed));
        }
        if let Some(cap) = &mut self.chans[0].tx.cap {
            cap.restart = true;
        }
        self.t1 = Some(T1_MS);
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
            i if i.is_capability() && !self.remote_in_sequence => {
                // The far end starts a sequence A.
                self.remote_in_sequence = true;
                if self.exchange_done
                    && !self.awaiting_remote_command
                    && self.chans[0].tx.cap.is_none()
                {
                    // §8.1.3.1: after the end of sequence A, answer a
                    // capability set with our own.
                    self.start_cap_tx();
                }
                if let Some(c) = &mut self.collecting {
                    c.push(i);
                }
            }
            i if i.is_capability() => {
                if let Some(c) = &mut self.collecting {
                    c.push(i);
                }
            }
            BasItem::Command(code) => {
                if self.remote_in_sequence {
                    // The far end's sequence A is over.
                    self.remote_in_sequence = false;
                    self.awaiting_remote_command = false;
                }
                if let Some(items) = self.collecting.take() {
                    // A set should end with a marker before the command.
                    // Accept it anyway rather than lose the capabilities.
                    if !items.is_empty() {
                        self.complete_set(items);
                    }
                }
                let mut m = self.rx_mode;
                let old_channels = m.channels;
                if m.apply(code) && m != self.rx_mode {
                    self.rx_mode = m;
                    self.events.push_back(Event::RxMode(m));
                    if m.audio != self.rx_audio.0 {
                        self.rx_audio = (m.audio, self.now);
                    }
                    // The far end stepping down (say from 2B to 1B, before
                    // it clears B2) is followed at once: staying at 2B
                    // would put our video on a channel about to go.
                    if self.exchange_done && m.channels < old_channels {
                        self.remote_channels_limit = Some(m.channels);
                        let m = self.select_now();
                        self.apply_mode(m);
                    }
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
        if self.exchange_done && changed {
            let m = self.select_now();
            self.apply_mode(m);
            self.maybe_request_channels();
        }
    }
}
