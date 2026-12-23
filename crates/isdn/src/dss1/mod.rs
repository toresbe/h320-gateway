//! Network-side DSS1 (ETSI EN 300 403, the European profile of Q.931)
//! basic call control for one basic-rate port.
//!
//! The gateway plays the network: the Vision 600 is the user. [`Network`]
//! is a sans-I/O state machine. Feed it layer-2 events and frames, call
//! [`Network::handle_timeout`] at [`Network::next_timeout`], issue
//! commands, and drain [`Network::poll_action`] for frames to send and
//! events for the call controller.
//!
//! Supported: circuit-mode calls in both directions, en-bloc and overlap
//! receiving, B-channel selection, normal and abnormal clearing, the
//! timers T301 T302 T303 T305 T308 T309 T310, STATUS ENQUIRY, RESTART, and
//! association of two calls into one 2B (128 kbit/s) session.
//!
//! Not supported: supplementary services, suspend/resume, packet mode,
//! and the full multi-terminal award of a broadcast SETUP. Q.931 5.2.8
//! gives the call to the first CONNECT; here the first terminal to answer
//! at all is bound, and any other terminal is cleared with RELEASE, cause
//! 26 (5.3.2 b). With one terminal on the bus the two are the same.
//!
//! Checked against Q.931 (05/1998), EN 300 403-1 V1.3.2 and Q.850
//! (10/2018).
//!
//! # 2B sessions
//!
//! An H.320 terminal makes a 128K call as two 64K calls: the first call is
//! set up, H.242 runs on it, and then a second call joins it (H.221
//! multi-connection). Every call belongs to a [`SessionId`].
//!
//! An incoming call joins a session that still has exactly one live call
//! and the same bearer when either
//!
//! - its High layer compatibility octet 4a says "capability set of a
//!   subsequent channel of H.221" (EN 300 403-1 table 4-15), whatever
//!   number it dialled; or
//! - it carries no such octet and dialled the same number.
//!
//! An octet 4a saying "initial channel" always starts a new session.
//! Outgoing additional calls are placed with [`Network::setup_additional`].
//! The Vision 600 sends no octet 4a and dials the same number for the
//! second channel, so the second rule is the one that groups its calls.

mod timers;

pub use timers::Timers;

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::time::Instant;

use crate::port::{BChannelId, Ces, L2Dest};
use crate::q931::ie::{self, id as ie_id};
use crate::q931::{
    cause_value as cv, BearerCapability, CallRef, Cause, ChannelId, ChannelSelection, Hlc, Ie,
    Message, MessageType as MT, PartyNumber,
};

/// Identifies one call (one B-channel) for the life of the call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CallId(pub u32);

/// Identifies one H.320 session: one or two associated calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionId(pub u32);

impl fmt::Display for CallId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "call#{}", self.0)
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "session#{}", self.0)
    }
}

/// Decides when dialled digits form a complete number.
pub type NumberComplete = Box<dyn Fn(&str) -> bool + Send>;

/// How incoming calls are grouped into 2B sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Associate {
    /// Every call is its own session.
    Never,
    /// A call joins a one-call session with the same called number and
    /// information transfer capability.
    SameNumber,
}

pub struct Config {
    pub timers: Timers,
    /// Called for overlap dialling after each digit. When it returns true
    /// the number is treated as complete. Without it, only Sending
    /// Complete or T302 expiry complete a number.
    pub number_complete: Option<NumberComplete>,
    pub associate: Associate,
    /// HLC for an additional call whose session's first call had none.
    pub additional_hlc: Option<Hlc>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            timers: Timers::default(),
            number_complete: None,
            associate: Associate::SameNumber,
            additional_hlc: None,
        }
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("timers", &self.timers)
            .field("number_complete", &self.number_complete.is_some())
            .field("associate", &self.associate)
            .finish()
    }
}

/// Network-side call states (Q.931 2.2). User-originated calls go through
/// N1-N4, network-originated calls through N6-N9.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// N1: SETUP received, not yet answered (transient here).
    CallInitiated,
    /// N2: SETUP ACK sent, collecting digits.
    OverlapSending,
    /// N3: CALL PROCEEDING sent.
    OutgoingProceeding,
    /// N4: ALERTING sent.
    CallDelivered,
    /// N6: SETUP sent.
    CallPresent,
    /// N7: ALERTING received.
    CallReceived,
    /// N9: CALL PROCEEDING received.
    IncomingProceeding,
    /// N10.
    Active,
    /// N12: DISCONNECT sent.
    DisconnectIndication,
    /// N19: RELEASE sent.
    ReleaseRequest,
    /// N25: SETUP ACK received from the user.
    OverlapReceiving,
}

impl State {
    /// The call state value for the Call state element.
    pub fn number(self) -> u8 {
        match self {
            State::CallInitiated => 1,
            State::OverlapSending => 2,
            State::OutgoingProceeding => 3,
            State::CallDelivered => 4,
            State::CallPresent => 6,
            State::CallReceived => 7,
            State::IncomingProceeding => 9,
            State::Active => 10,
            State::DisconnectIndication => 12,
            State::ReleaseRequest => 19,
            State::OverlapReceiving => 25,
        }
    }

    fn clearing(self) -> bool {
        matches!(self, State::DisconnectIndication | State::ReleaseRequest)
    }
}

/// Who chose the call reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// The terminal placed the call.
    User,
    /// The gateway placed the call towards the terminal.
    Network,
}

/// A call-control event for the gateway's call controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The terminal placed a call and the number is complete. Answer with
    /// [`Network::alerting`] and [`Network::connect`], or reject with
    /// [`Network::disconnect`].
    IncomingCall {
        call: CallId,
        session: SessionId,
        /// True when this call joins a session that already has a call:
        /// the second channel of a 2B call.
        additional: bool,
        called: String,
        calling: Option<PartyNumber>,
        bearer: BearerCapability,
        /// High layer compatibility, if sent.
        hlc: Option<Hlc>,
        bchannel: BChannelId,
    },
    /// The terminal acknowledged an outgoing SETUP.
    Proceeding { call: CallId },
    /// The terminal is ringing.
    Alerting { call: CallId },
    /// The B-channel is through-connected: start H.221 on it.
    Connected { call: CallId, bchannel: BChannelId },
    /// The call is gone and its B-channel is free.
    Released {
        call: CallId,
        session: SessionId,
        cause: Cause,
    },
    /// The last call of a session was released.
    SessionEnded { session: SessionId },
    /// Something worth logging: a frame that would not decode, a message
    /// that did not fit the call state.
    Diagnostic(String),
}

/// Output of the state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Send { dest: L2Dest, msg: Message },
    Event(Event),
}

/// Parameters for a call from the gateway to the terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupParams {
    pub bearer: BearerCapability,
    /// The terminal's own number (MSN). Terminals usually ignore calls
    /// to numbers they are not configured for.
    pub called: Option<PartyNumber>,
    pub calling: Option<PartyNumber>,
    /// High layer compatibility. For an H.320 terminal this is usually
    /// [`Hlc::h221_videotelephony`]; [`Network::setup_additional`] turns
    /// an "initial channel" octet 4a into "subsequent channel".
    pub hlc: Option<Hlc>,
    pub display: Option<String>,
    /// Preferred B-channel; the other one is used if it is busy.
    pub bchannel: Option<BChannelId>,
}

impl SetupParams {
    /// A 64K unrestricted digital call (one H.320 channel).
    pub fn h320(called: Option<&str>, calling: Option<&str>) -> Self {
        SetupParams {
            bearer: BearerCapability::unrestricted_64k(),
            called: called.map(PartyNumber::unknown),
            calling: calling.map(PartyNumber::unknown),
            hlc: None,
            display: None,
            bchannel: None,
        }
    }
}

/// Why a command was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandError {
    UnknownCall(CallId),
    UnknownSession(SessionId),
    /// Both B-channels are in use.
    NoChannel,
    /// All network call reference values are in use.
    NoCallReference,
    /// The command does not fit the call's state.
    WrongState(CallId, State),
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommandError::UnknownCall(c) => write!(f, "no such call {c}"),
            CommandError::UnknownSession(s) => write!(f, "no such session {s}"),
            CommandError::NoChannel => write!(f, "no free B-channel"),
            CommandError::NoCallReference => write!(f, "no free call reference"),
            CommandError::WrongState(c, s) => write!(f, "{c} is in state {s:?}"),
        }
    }
}

impl std::error::Error for CommandError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimerKind {
    T301,
    T302,
    T303,
    T305,
    T308,
    T310,
}

#[derive(Debug, Clone, Copy)]
struct Timer {
    kind: TimerKind,
    deadline: Instant,
    /// Expiries so far (T303 and T308 fire twice).
    expired: u8,
}

#[derive(Debug)]
struct Call {
    session: SessionId,
    origin: Origin,
    cr: u8,
    /// The terminal's data link; None while a broadcast SETUP is
    /// unanswered.
    ces: Option<Ces>,
    state: State,
    bchannel: BChannelId,
    timer: Option<Timer>,
    /// T309 runs alongside the state timer while the link is down.
    t309: Option<Instant>,
    digits: String,
    calling: Option<PartyNumber>,
    bearer: BearerCapability,
    hlc: Option<Hlc>,
    /// The SETUP we sent, for T303 retransmission.
    setup: Option<Message>,
    /// The cause to report and to put in RELEASE after T305.
    cause: Option<Cause>,
    /// When set, reported to the controller instead of the clearing
    /// cause the terminal sees (for example 19 "no answer" when the
    /// terminal is cleared with 102 "recovery on timer expiry").
    report: Option<Cause>,
    /// When the SETUP was last sent, for T312.
    setup_at: Option<Instant>,
    announced: bool,
}

impl Call {
    fn call_ref(&self) -> CallRef {
        // The flag is set on messages sent to the side that chose the
        // call reference.
        CallRef::bri(self.cr, self.origin == Origin::User)
    }

    fn dest(&self) -> L2Dest {
        self.ces.map(L2Dest::Link).unwrap_or(L2Dest::Broadcast)
    }
}

#[derive(Debug)]
struct Session {
    calls: Vec<CallId>,
    called: String,
    params: Option<SetupParams>,
    itc: u8,
    ces: Option<Ces>,
}

/// The network side of DSS1 on one basic-rate port.
pub struct Network {
    cfg: Config,
    calls: BTreeMap<CallId, Call>,
    sessions: BTreeMap<SessionId, Session>,
    bchannels: [Option<CallId>; 2],
    next_call: u32,
    next_session: u32,
    next_cr: u8,
    actions: VecDeque<Action>,
    /// Broadcast SETUPs in the Call Abort state: call reference, the cause
    /// to clear late responders with, and the end of T312.
    aborted: Vec<(u8, Cause, Instant)>,
}

impl Network {
    pub fn new(cfg: Config) -> Self {
        Network {
            cfg,
            calls: BTreeMap::new(),
            sessions: BTreeMap::new(),
            bchannels: [None; 2],
            next_call: 1,
            next_session: 1,
            next_cr: 1,
            actions: VecDeque::new(),
            aborted: Vec::new(),
        }
    }

    /// Next frame to send or event to report.
    pub fn poll_action(&mut self) -> Option<Action> {
        self.actions.pop_front()
    }

    /// The earliest timer deadline, if any timer runs.
    pub fn next_timeout(&self) -> Option<Instant> {
        self.calls
            .values()
            .flat_map(|c| c.timer.map(|t| t.deadline).into_iter().chain(c.t309))
            .chain(self.aborted.iter().map(|a| a.2))
            .min()
    }

    pub fn call_state(&self, call: CallId) -> Option<State> {
        self.calls.get(&call).map(|c| c.state)
    }

    pub fn call_bchannel(&self, call: CallId) -> Option<BChannelId> {
        self.calls.get(&call).map(|c| c.bchannel)
    }

    pub fn session_calls(&self, session: SessionId) -> Vec<CallId> {
        self.sessions
            .get(&session)
            .map(|s| s.calls.clone())
            .unwrap_or_default()
    }

    /// Which call holds each B-channel.
    pub fn bchannels(&self) -> [Option<CallId>; 2] {
        self.bchannels
    }

    // ----- layer 2 input -------------------------------------------------

    /// A layer-3 frame from the terminal on data link `ces`.
    pub fn handle_frame(&mut self, now: Instant, ces: Ces, frame: &[u8]) {
        let msg = match Message::decode(frame) {
            Ok(m) => m,
            Err(e) => {
                self.diag(format!("ces {ces}: undecodable frame ({e}): {frame:02x?}"));
                return;
            }
        };
        self.handle_message(now, ces, msg);
    }

    /// A terminal's data link came up.
    pub fn link_up(&mut self, ces: Ces) {
        for c in self.calls.values_mut() {
            if c.ces == Some(ces) {
                c.t309 = None;
            }
        }
    }

    /// A terminal's data link went down. Active calls survive for T309;
    /// calls in other states are cleared at once.
    pub fn link_down(&mut self, now: Instant, ces: Ces) {
        let t309 = self.cfg.timers.t309;
        let ids: Vec<CallId> = self
            .calls
            .iter()
            .filter(|(_, c)| c.ces == Some(ces))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            let c = self.calls.get_mut(&id).unwrap();
            if c.state == State::Active {
                c.t309 = Some(now + t309);
            } else {
                self.clear(id, Cause::new(cv::DESTINATION_OUT_OF_ORDER));
            }
        }
    }

    /// Layer 1 went down: every data link is gone.
    pub fn physical_down(&mut self, now: Instant) {
        let links: Vec<Ces> = self.calls.values().filter_map(|c| c.ces).collect();
        for ces in links {
            self.link_down(now, ces);
        }
        // Unanswered broadcast SETUPs cannot be answered either.
        let unbound: Vec<CallId> = self
            .calls
            .iter()
            .filter(|(_, c)| c.ces.is_none())
            .map(|(id, _)| *id)
            .collect();
        for id in unbound {
            self.clear(id, Cause::new(cv::DESTINATION_OUT_OF_ORDER));
        }
    }

    // ----- commands --------------------------------------------------------

    /// Place a call to the terminal (broadcast SETUP). Starts a new
    /// session.
    pub fn setup(
        &mut self,
        now: Instant,
        params: SetupParams,
    ) -> Result<(CallId, SessionId), CommandError> {
        let session = self.new_session(
            params
                .called
                .as_ref()
                .map(|n| n.digits.clone())
                .unwrap_or_default(),
            params.bearer.itc,
            None,
        );
        self.sessions.get_mut(&session).unwrap().params = Some(params.clone());
        match self.place(now, session, params) {
            Ok(call) => Ok((call, session)),
            Err(e) => {
                self.sessions.remove(&session);
                Err(e)
            }
        }
    }

    /// Place the second call of a 2B session to the terminal, with the
    /// same parameters as the session's first outgoing call (and on the
    /// other B-channel). For a session the terminal started, the call goes
    /// to the calling number the terminal presented. In H.320 the side
    /// that placed the first call normally adds the second, so that case
    /// is unusual.
    pub fn setup_additional(
        &mut self,
        now: Instant,
        session: SessionId,
    ) -> Result<CallId, CommandError> {
        let s = self
            .sessions
            .get(&session)
            .ok_or(CommandError::UnknownSession(session))?;
        let mut params = match &s.params {
            Some(p) => p.clone(),
            None => {
                // The terminal started the session: call it back on the
                // number it presented, with the bearer it used.
                let first = s.calls.first().and_then(|c| self.calls.get(c));
                SetupParams {
                    bearer: first
                        .map(|c| c.bearer.clone())
                        .unwrap_or_else(BearerCapability::unrestricted_64k),
                    called: first.and_then(|c| c.calling.clone()).map(|mut n| {
                        n.presentation = None;
                        n
                    }),
                    calling: None,
                    hlc: first.and_then(|c| c.hlc),
                    display: None,
                    bchannel: None,
                }
            }
        };
        params.bchannel = None;
        if params.hlc.is_none() {
            params.hlc = self.cfg.additional_hlc;
        }
        if let Some(h) = params.hlc.as_mut() {
            if h.extended == Some(ie::hlc::EXT_H221_INITIAL) {
                h.extended = Some(ie::hlc::EXT_H221_SUBSEQUENT);
            }
        }
        self.place(now, session, params)
    }

    /// Tell the terminal its call is ringing at the far end.
    pub fn alerting(&mut self, call: CallId) -> Result<(), CommandError> {
        let c = self.get(call)?;
        match (c.origin, c.state) {
            (Origin::User, State::OutgoingProceeding) => {
                let msg = Message::new(c.call_ref(), MT::Alerting);
                self.send_on(call, msg);
                self.calls.get_mut(&call).unwrap().state = State::CallDelivered;
                Ok(())
            }
            (_, s) => Err(CommandError::WrongState(call, s)),
        }
    }

    /// Answer a call the terminal placed. The B-channel is usable as soon
    /// as this returns.
    pub fn connect(&mut self, call: CallId) -> Result<(), CommandError> {
        let c = self.get(call)?;
        match (c.origin, c.state) {
            (Origin::User, State::OutgoingProceeding | State::CallDelivered) => {
                let b = c.bchannel;
                let msg = Message::new(c.call_ref(), MT::Connect);
                self.send_on(call, msg);
                let c = self.calls.get_mut(&call).unwrap();
                c.state = State::Active;
                c.timer = None;
                self.event(Event::Connected { call, bchannel: b });
                Ok(())
            }
            (_, s) => Err(CommandError::WrongState(call, s)),
        }
    }

    /// Clear a call. Released is reported when the terminal confirms.
    pub fn disconnect(
        &mut self,
        now: Instant,
        call: CallId,
        cause: Cause,
    ) -> Result<(), CommandError> {
        let c = self.get(call)?;
        if c.state.clearing() {
            return Ok(());
        }
        if c.ces.is_none() {
            // Broadcast SETUP not answered yet: nobody to send DISCONNECT
            // to. Call Abort (Q.931 5.3.2 e1): anyone answering before T312
            // runs out gets RELEASE with this cause.
            self.abort(call, cause.clone());
            self.clear(call, cause);
            return Ok(());
        }
        let msg = Message::new(c.call_ref(), MT::Disconnect).with(Ie::Cause(cause.clone()));
        self.send_on(call, msg);
        let t305 = self.cfg.timers.t305;
        let c = self.calls.get_mut(&call).unwrap();
        c.state = State::DisconnectIndication;
        c.cause = Some(cause);
        c.timer = Some(Timer {
            kind: TimerKind::T305,
            deadline: now + t305,
            expired: 0,
        });
        Ok(())
    }

    /// Clear every call of a session.
    pub fn disconnect_session(
        &mut self,
        now: Instant,
        session: SessionId,
        cause: Cause,
    ) -> Result<(), CommandError> {
        let calls = self
            .sessions
            .get(&session)
            .ok_or(CommandError::UnknownSession(session))?
            .calls
            .clone();
        for call in calls {
            self.disconnect(now, call, cause.clone())?;
        }
        Ok(())
    }

    // ----- timers ------------------------------------------------------------

    /// Fire every timer whose deadline is at or before `now`.
    pub fn handle_timeout(&mut self, now: Instant) {
        // T312: the call references of aborted broadcast calls are free.
        self.aborted.retain(|a| a.2 > now);
        let due: Vec<CallId> = self
            .calls
            .iter()
            .filter(|(_, c)| {
                c.timer.is_some_and(|t| t.deadline <= now) || c.t309.is_some_and(|t| t <= now)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in due {
            let Some(c) = self.calls.get_mut(&id) else {
                continue;
            };
            if c.t309.is_some_and(|t| t <= now) {
                self.diag(format!("{id}: T309 expired, data link did not return"));
                self.clear(id, Cause::new(cv::DESTINATION_OUT_OF_ORDER));
                continue;
            }
            let t = c.timer.take().unwrap();
            self.on_timer(now, id, t);
        }
    }

    fn on_timer(&mut self, now: Instant, id: CallId, t: Timer) {
        let timers = self.cfg.timers;
        match t.kind {
            TimerKind::T302 => {
                let c = &self.calls[&id];
                if c.digits.is_empty() {
                    self.disconnect(now, id, Cause::new(cv::INVALID_NUMBER_FORMAT))
                        .ok();
                } else {
                    self.number_complete(now, id);
                }
            }
            TimerKind::T303 => {
                // A terminal rejected the broadcast SETUP and nobody else
                // answered: clear with its cause instead of retrying.
                if let Some(cause) = self.calls[&id].cause.clone() {
                    // Q.931 5.2.5.3: report the retained cause.
                    self.abort(id, Cause::new(cv::RECOVERY_ON_TIMER_EXPIRY));
                    self.clear(id, cause);
                    return;
                }
                if t.expired == 0 {
                    let c = self.calls.get_mut(&id).unwrap();
                    let msg = c.setup.clone().unwrap();
                    let dest = c.dest();
                    c.setup_at = Some(now);
                    c.timer = Some(Timer {
                        kind: TimerKind::T303,
                        deadline: now + timers.t303,
                        expired: 1,
                    });
                    self.send(dest, msg);
                } else if self.calls[&id].ces.is_some() {
                    // Point-to-point SETUP (Q.931 5.2.5.4 b): clear the
                    // terminal with 102, report "no user responding".
                    self.timer_clear(now, id, cv::NO_USER_RESPONDING);
                } else {
                    // Broadcast: Call Abort (5.2.5.4 a).
                    self.abort(id, Cause::new(cv::RECOVERY_ON_TIMER_EXPIRY));
                    self.clear(id, Cause::new(cv::NO_USER_RESPONDING));
                }
            }
            TimerKind::T301 => self.timer_clear(now, id, cv::NO_ANSWER),
            TimerKind::T310 => self.timer_clear(now, id, cv::NO_USER_RESPONDING),
            TimerKind::T305 => {
                let c = &self.calls[&id];
                let cause = c.cause.clone().unwrap_or(Cause::new(cv::NORMAL_CLEARING));
                let msg = Message::new(c.call_ref(), MT::Release).with(Ie::Cause(cause));
                self.send_on(id, msg);
                self.enter_release_request(now, id);
            }
            TimerKind::T308 => {
                if t.expired == 0 {
                    let c = self.calls.get_mut(&id).unwrap();
                    let cause = c.cause.clone().unwrap_or(Cause::new(cv::NORMAL_CLEARING));
                    let msg = Message::new(c.call_ref(), MT::Release).with(Ie::Cause(cause));
                    c.timer = Some(Timer {
                        kind: TimerKind::T308,
                        deadline: now + timers.t308,
                        expired: 1,
                    });
                    self.send_on(id, msg);
                } else {
                    let cause = self.calls[&id]
                        .cause
                        .clone()
                        .unwrap_or(Cause::new(cv::RECOVERY_ON_TIMER_EXPIRY));
                    self.clear(id, cause);
                }
            }
        }
    }

    // ----- message handling ----------------------------------------------------

    fn handle_message(&mut self, now: Instant, ces: Ces, msg: Message) {
        let cr = msg.call_ref;
        if cr.len == 0 {
            self.diag(format!(
                "ces {ces}: dummy call reference {:?} ignored",
                msg.msg_type
            ));
            return;
        }
        if cr.len != 1 {
            self.diag(format!(
                "ces {ces}: {}-octet call reference on a BRI",
                cr.len
            ));
            return;
        }
        if cr.is_global() {
            self.handle_global(ces, msg);
            return;
        }
        let value = cr.value as u8;
        // Flag clear: sent by the side that chose the call reference, so a
        // call the terminal placed.
        let found = self
            .calls
            .iter()
            .find(|(_, c)| {
                c.cr == value
                    && if cr.flag {
                        c.origin == Origin::Network
                    } else {
                        c.origin == Origin::User && c.ces == Some(ces)
                    }
            })
            .map(|(id, _)| *id);
        let Some(id) = found else {
            self.unknown_call_ref(now, ces, msg);
            return;
        };

        // A response to our broadcast SETUP from a second terminal.
        let c = &self.calls[&id];
        if c.origin == Origin::Network && c.ces.is_some_and(|b| b != ces) {
            self.non_selected(ces, msg);
            return;
        }
        if c.ces.is_none() && msg.msg_type == MT::ReleaseComplete {
            // Q.931 table 9-1, T303: a RELEASE COMPLETE to a broadcast
            // SETUP does not clear the call at once, since another
            // terminal may still answer. Keep the cause for T303 expiry.
            // With several rejections, 17 beats 21 beats anything else,
            // and 88 counts only if nothing else came (5.2.5.3).
            let cause = msg
                .cause()
                .cloned()
                .unwrap_or(Cause::new(cv::NORMAL_UNSPECIFIED));
            let rank = |c: &Cause| match c.value {
                cv::USER_BUSY => 3,
                cv::CALL_REJECTED => 2,
                cv::INCOMPATIBLE_DESTINATION => 0,
                _ => 1,
            };
            let call = self.calls.get_mut(&id).unwrap();
            if call
                .cause
                .as_ref()
                .is_none_or(|old| rank(&cause) > rank(old))
            {
                call.cause = Some(cause);
            }
            return;
        }
        if c.ces.is_none() {
            // First answer: the B-channel it names must be the one offered
            // (EN 300 403-1 5.2.3.2), otherwise clear with cause 6.
            let offered = c.bchannel;
            if let Some(ChannelSelection::B(b)) = msg.channel_id().map(|ch| ch.selection) {
                if b != offered && msg.msg_type != MT::Release {
                    let call = self.calls.get_mut(&id).unwrap();
                    call.ces = Some(ces);
                    call.cause = Some(Cause::new(cv::CHANNEL_UNACCEPTABLE));
                    let rel = Message::new(call.call_ref(), MT::Release)
                        .with(Ie::Cause(Cause::new(cv::CHANNEL_UNACCEPTABLE)));
                    self.send_on(id, rel);
                    self.enter_release_request(now, id);
                    return;
                }
            }
            self.calls.get_mut(&id).unwrap().ces = Some(ces);
            if let Some(s) = self.sessions.get_mut(&c_session(&self.calls, id)) {
                s.ces.get_or_insert(ces);
            }
        }

        match msg.msg_type {
            MT::Release => self.on_release(id, &msg),
            // Q.931 5.8.3.2 e): SETUP for a call in progress is ignored.
            MT::Setup => {}
            MT::ReleaseComplete => {
                let cause = self.calls[&id].cause.clone();
                // Q.931 5.8.4: 111 when an unexpected RELEASE COMPLETE
                // carries no cause.
                self.clear(
                    id,
                    msg.cause()
                        .cloned()
                        .or(cause)
                        .unwrap_or(Cause::new(cv::PROTOCOL_ERROR)),
                );
            }
            MT::Disconnect => self.on_disconnect(now, id, &msg),
            MT::StatusEnquiry => self.send_status(id, cv::RESPONSE_TO_STATUS_ENQUIRY),
            MT::Status => self.on_status(id, &msg),
            MT::Information => self.on_information(now, id, &msg),
            MT::CallProceeding | MT::SetupAck | MT::Alerting | MT::Connect => {
                self.on_progress(now, id, &msg)
            }
            MT::ConnectAck => {
                if self.calls[&id].state != State::Active {
                    self.send_status(id, cv::WRONG_MESSAGE_FOR_STATE);
                }
            }
            MT::Progress | MT::Notify | MT::Facility => {}
            MT::Other(code) => {
                self.diag(format!("{id}: unknown message type {code:#04x}"));
                self.send_status(id, cv::MESSAGE_TYPE_NONEXISTENT);
            }
            other => {
                self.diag(format!(
                    "{id}: {other:?} in state {:?}",
                    self.calls[&id].state
                ));
                self.send_status(id, cv::WRONG_MESSAGE_FOR_STATE);
            }
        }
    }

    fn unknown_call_ref(&mut self, now: Instant, ces: Ces, msg: Message) {
        let reply_cr = CallRef {
            flag: !msg.call_ref.flag,
            ..msg.call_ref
        };
        let rc = |v| Message::new(reply_cr, MT::ReleaseComplete).with(Ie::Cause(Cause::new(v)));
        // A late answer to a broadcast SETUP in the Call Abort state.
        if msg.call_ref.flag {
            let aborted = self
                .aborted
                .iter()
                .find(|a| a.0 as u16 == msg.call_ref.value && a.2 > now)
                .map(|a| a.1.clone());
            if let Some(cause) = aborted {
                match msg.msg_type {
                    MT::ReleaseComplete => {}
                    MT::Release => self.send(
                        L2Dest::Link(ces),
                        Message::new(reply_cr, MT::ReleaseComplete),
                    ),
                    _ => self.send(
                        L2Dest::Link(ces),
                        Message::new(reply_cr, MT::Release).with(Ie::Cause(cause)),
                    ),
                }
                return;
            }
        }
        match msg.msg_type {
            MT::Setup if !msg.call_ref.flag => self.on_setup(now, ces, msg),
            MT::Setup | MT::ReleaseComplete => {}
            // 5.8.10: answer with the null state.
            MT::StatusEnquiry => self.send(
                L2Dest::Link(ces),
                Message::new(reply_cr, MT::Status)
                    .with(Ie::Cause(Cause::new(cv::RESPONSE_TO_STATUS_ENQUIRY)))
                    .with(Ie::CallState(0)),
            ),
            MT::Status => {
                let state = msg.ies.iter().find_map(|ie| match ie {
                    Ie::CallState(s) => Some(*s),
                    _ => None,
                });
                if state.is_some_and(|s| s != 0) {
                    self.send(L2Dest::Link(ces), rc(cv::WRONG_MESSAGE_FOR_STATE));
                }
            }
            _ => self.send(L2Dest::Link(ces), rc(cv::INVALID_CALL_REFERENCE)),
        }
    }

    fn non_selected(&mut self, ces: Ces, msg: Message) {
        let cr = CallRef {
            flag: false,
            ..msg.call_ref
        };
        match msg.msg_type {
            MT::Release => self.send(L2Dest::Link(ces), Message::new(cr, MT::ReleaseComplete)),
            MT::ReleaseComplete => {}
            _ => self.send(
                L2Dest::Link(ces),
                Message::new(cr, MT::Release)
                    .with(Ie::Cause(Cause::new(cv::NON_SELECTED_USER_CLEARING))),
            ),
        }
    }

    fn handle_global(&mut self, ces: Ces, msg: Message) {
        match msg.msg_type {
            // Q.931 5.8.3.2 i): RESTART with the flag set is ignored.
            MT::Restart if !msg.call_ref.flag => {}
            MT::Restart | MT::RestartAck | MT::Status => return,
            _ => {
                // 5.8.3.2 f): STATUS, global call reference, null state,
                // cause 81.
                let st = Message::new(CallRef::global(!msg.call_ref.flag), MT::Status)
                    .with(Ie::Cause(Cause::new(cv::INVALID_CALL_REFERENCE)))
                    .with(Ie::CallState(0));
                self.send(L2Dest::Link(ces), st);
                return;
            }
        }
        // Echo the restart indicator and channel identification.
        let mut ack = Message::new(CallRef::global(true), MT::RestartAck);
        let chan = msg.channel_id().copied();
        ack.ies.extend(
            msg.ies
                .iter()
                .filter(|ie| matches!(ie.id(), ie_id::CHANNEL_ID | ie_id::RESTART_INDICATOR))
                .cloned(),
        );
        let affected: Vec<CallId> = self
            .calls
            .iter()
            .filter(|(_, c)| match chan.map(|c| c.selection) {
                Some(ChannelSelection::B(b)) => c.bchannel == b,
                _ => c.ces == Some(ces) || c.ces.is_none(),
            })
            .map(|(id, _)| *id)
            .collect();
        for id in affected {
            self.clear(id, Cause::new(cv::TEMPORARY_FAILURE));
        }
        self.send(L2Dest::Link(ces), ack);
    }

    fn on_setup(&mut self, now: Instant, ces: Ces, msg: Message) {
        let reply_cr = CallRef::bri(msg.call_ref.value as u8, true);
        let reject = |net: &mut Network, v: u8| {
            net.send(
                L2Dest::Link(ces),
                Message::new(reply_cr, MT::ReleaseComplete).with(Ie::Cause(Cause::new(v))),
            );
        };
        let Some(bearer) = msg.bearer().cloned() else {
            let v = if msg.find(ie_id::BEARER_CAPABILITY).is_some() {
                cv::INVALID_IE_CONTENTS
            } else {
                cv::MANDATORY_IE_MISSING
            };
            reject(self, v);
            return;
        };
        if bearer.mode != 0 {
            reject(self, cv::BEARER_NOT_IMPLEMENTED);
            return;
        }
        // Channel selection (Q.931 5.1.2).
        let requested = msg.channel_id().copied().unwrap_or(ChannelId::any());
        let b = match requested.selection {
            ChannelSelection::B(b) if self.bchannels[b.index()].is_none() => Some(b),
            ChannelSelection::B(_) if requested.exclusive => {
                reject(self, cv::CHANNEL_NOT_AVAILABLE);
                return;
            }
            ChannelSelection::NoChannel => {
                // Call waiting is not offered.
                reject(self, cv::USER_BUSY);
                return;
            }
            _ => self.free_bchannel(None),
        };
        let Some(b) = b else {
            reject(self, cv::NO_CIRCUIT_AVAILABLE);
            return;
        };

        let id = self.alloc_call_id();
        // The session is decided when the number is complete.
        let mut digits = msg.called().map(|n| n.digits.clone()).unwrap_or_default();
        if let Some(k) = msg.keypad() {
            digits.push_str(k);
        }
        self.bchannels[b.index()] = Some(id);
        self.calls.insert(
            id,
            Call {
                session: SessionId(0),
                origin: Origin::User,
                cr: msg.call_ref.value as u8,
                ces: Some(ces),
                state: State::CallInitiated,
                bchannel: b,
                timer: None,
                t309: None,
                digits,
                calling: msg.calling().cloned(),
                bearer,
                hlc: msg.hlc(),
                setup: None,
                cause: None,
                report: None,
                setup_at: None,
                announced: false,
            },
        );
        let complete = msg.sending_complete() || self.digits_complete(id);
        if complete {
            self.number_complete(now, id);
        } else {
            let m =
                Message::new(reply_cr, MT::SetupAck).with(Ie::ChannelId(ChannelId::exclusive(b)));
            self.send(L2Dest::Link(ces), m);
            let t302 = self.cfg.timers.t302;
            let c = self.calls.get_mut(&id).unwrap();
            c.state = State::OverlapSending;
            c.timer = Some(Timer {
                kind: TimerKind::T302,
                deadline: now + t302,
                expired: 0,
            });
        }
    }

    fn on_information(&mut self, now: Instant, id: CallId, msg: &Message) {
        if self.calls[&id].state != State::OverlapSending {
            return;
        }
        let c = self.calls.get_mut(&id).unwrap();
        if let Some(n) = msg.called() {
            c.digits.push_str(&n.digits);
        }
        if let Some(k) = msg.keypad() {
            c.digits.push_str(k);
        }
        if msg.sending_complete() || self.digits_complete(id) {
            self.number_complete(now, id);
        } else {
            let t302 = self.cfg.timers.t302;
            self.calls.get_mut(&id).unwrap().timer = Some(Timer {
                kind: TimerKind::T302,
                deadline: now + t302,
                expired: 0,
            });
        }
    }

    fn digits_complete(&self, id: CallId) -> bool {
        let digits = &self.calls[&id].digits;
        self.cfg
            .number_complete
            .as_ref()
            .is_some_and(|f| !digits.is_empty() && f(digits))
    }

    /// The terminal's dialled number is complete: send CALL PROCEEDING and
    /// hand the call to the controller.
    fn number_complete(&mut self, _now: Instant, id: CallId) {
        let c = &self.calls[&id];
        let mut m = Message::new(c.call_ref(), MT::CallProceeding);
        if c.state == State::CallInitiated {
            m = m.with(Ie::ChannelId(ChannelId::exclusive(c.bchannel)));
        }
        self.send_on(id, m);

        let c = &self.calls[&id];
        let (called, itc, ces, hlc) = (c.digits.clone(), c.bearer.itc, c.ces, c.hlc);
        // HLC octet 4a, when the terminal sends it, says outright whether
        // this is the initial or a subsequent H.221 channel.
        let existing = match (&self.cfg.associate, hlc.and_then(|h| h.extended)) {
            (Associate::Never, _) => None,
            (_, Some(ie::hlc::EXT_H221_SUBSEQUENT)) => self.find_session_for(None, itc, ces),
            (_, Some(ie::hlc::EXT_H221_INITIAL | ie::hlc::EXT_H221_INITIAL_WITH_AUDIO)) => None,
            (Associate::SameNumber, _) => self.find_session_for(Some(&called), itc, ces),
        };
        let (session, additional) = match existing {
            Some(s) => (s, true),
            None => (self.new_session(called.clone(), itc, ces), false),
        };
        self.sessions.get_mut(&session).unwrap().calls.push(id);

        let c = self.calls.get_mut(&id).unwrap();
        c.session = session;
        c.state = State::OutgoingProceeding;
        c.timer = None;
        c.announced = true;
        let ev = Event::IncomingCall {
            call: id,
            session,
            additional,
            called,
            calling: c.calling.clone(),
            bearer: c.bearer.clone(),
            hlc: c.hlc,
            bchannel: c.bchannel,
        };
        self.event(ev);
    }

    fn find_session_for(
        &self,
        called: Option<&str>,
        itc: u8,
        ces: Option<Ces>,
    ) -> Option<SessionId> {
        let candidates = self.sessions.iter().filter(|(_, s)| {
            called.is_none_or(|n| s.called == n)
                && s.itc == itc
                && s.calls.len() == 1
                && s.calls
                    .iter()
                    .all(|c| self.calls.get(c).is_some_and(|c| !c.state.clearing()))
        });
        // Prefer a session on the same terminal.
        let mut best = None;
        for (id, s) in candidates {
            if s.ces == ces {
                return Some(*id);
            }
            best.get_or_insert(*id);
        }
        best
    }

    /// CALL PROCEEDING, SETUP ACK, ALERTING or CONNECT from the terminal.
    fn on_progress(&mut self, now: Instant, id: CallId, msg: &Message) {
        let timers = self.cfg.timers;
        let c = self.calls.get_mut(&id).unwrap();
        if c.origin != Origin::Network {
            self.send_status(id, cv::WRONG_MESSAGE_FOR_STATE);
            return;
        }
        let early = matches!(
            c.state,
            State::CallPresent | State::IncomingProceeding | State::OverlapReceiving
        );
        let st = c.state;
        match msg.msg_type {
            MT::CallProceeding | MT::SetupAck if st == State::CallPresent => {
                c.state = if msg.msg_type == MT::SetupAck {
                    State::OverlapReceiving
                } else {
                    State::IncomingProceeding
                };
                c.timer = Some(Timer {
                    kind: TimerKind::T310,
                    deadline: now + timers.t310,
                    expired: 0,
                });
                c.setup = None;
                self.event(Event::Proceeding { call: id });
            }
            MT::Alerting if early => {
                c.state = State::CallReceived;
                c.timer = Some(Timer {
                    kind: TimerKind::T301,
                    deadline: now + timers.t301,
                    expired: 0,
                });
                c.setup = None;
                self.event(Event::Alerting { call: id });
            }
            MT::Connect if early || st == State::CallReceived => {
                c.state = State::Active;
                c.timer = None;
                c.setup = None;
                let b = c.bchannel;
                let ack = Message::new(c.call_ref(), MT::ConnectAck);
                self.send_on(id, ack);
                self.event(Event::Connected {
                    call: id,
                    bchannel: b,
                });
            }
            _ => {
                self.diag(format!("{id}: {:?} in state {st:?}", msg.msg_type));
                self.send_status(id, cv::WRONG_MESSAGE_FOR_STATE);
            }
        }
    }

    fn on_disconnect(&mut self, now: Instant, id: CallId, msg: &Message) {
        let c = self.calls.get_mut(&id).unwrap();
        if c.state == State::ReleaseRequest {
            return;
        }
        c.cause = Some(
            msg.cause()
                .cloned()
                .unwrap_or(Cause::new(cv::NORMAL_UNSPECIFIED)),
        );
        let rel = Message::new(c.call_ref(), MT::Release);
        let rel = if msg.cause().is_none() {
            rel.with(Ie::Cause(Cause::new(cv::MANDATORY_IE_MISSING)))
        } else {
            rel
        };
        self.send_on(id, rel);
        self.enter_release_request(now, id);
    }

    fn on_release(&mut self, id: CallId, msg: &Message) {
        let c = &self.calls[&id];
        let cause = msg
            .cause()
            .cloned()
            .or(c.cause.clone())
            .unwrap_or(Cause::new(cv::NORMAL_UNSPECIFIED));
        // Clear collision (5.3.5): both sides sent RELEASE, neither answers.
        if c.state != State::ReleaseRequest {
            let rc = Message::new(c.call_ref(), MT::ReleaseComplete);
            self.send_on(id, rc);
        }
        self.clear(id, cause);
    }

    fn on_status(&mut self, id: CallId, msg: &Message) {
        let state = msg.ies.iter().find_map(|ie| match ie {
            Ie::CallState(s) => Some(*s),
            _ => None,
        });
        if state == Some(0) {
            // The terminal has forgotten the call: EN 300 403-1 5.8.11 c)
            // says clear with cause 41.
            self.clear(id, Cause::new(cv::TEMPORARY_FAILURE));
        } else if let Some(s) = state {
            let ours = self.calls[&id].state;
            self.diag(format!(
                "{id}: STATUS reports user state {s}, network state {ours:?}"
            ));
        }
    }

    // ----- helpers ---------------------------------------------------------------

    fn place(
        &mut self,
        now: Instant,
        session: SessionId,
        params: SetupParams,
    ) -> Result<CallId, CommandError> {
        let b = self
            .free_bchannel(params.bchannel)
            .ok_or(CommandError::NoChannel)?;
        let cr = self.alloc_cr().ok_or(CommandError::NoCallReference)?;
        let id = self.alloc_call_id();
        let msg = Message::new(CallRef::bri(cr, false), MT::Setup)
            .with(Ie::BearerCapability(params.bearer.clone()))
            .with(Ie::ChannelId(ChannelId::exclusive(b)))
            .with_opt(params.display.clone().map(Ie::Display))
            .with_opt(params.calling.clone().map(Ie::CallingNumber))
            .with_opt(params.called.clone().map(Ie::CalledNumber))
            .with_opt(params.hlc.map(Hlc::to_ie))
            .with(Ie::SendingComplete);
        let s = self.sessions.get_mut(&session).unwrap();
        s.calls.push(id);
        // Every SETUP is broadcast, the second call of a session too: the
        // Tandberg Vision 600 answers a point-to-point SETUP with RELEASE
        // COMPLETE, cause 81 (invalid call reference). The terminal that
        // answered the first call answers this one too.
        let ces = None;
        self.bchannels[b.index()] = Some(id);
        let call = Call {
            session,
            origin: Origin::Network,
            cr,
            ces,
            state: State::CallPresent,
            bchannel: b,
            timer: Some(Timer {
                kind: TimerKind::T303,
                deadline: now + self.cfg.timers.t303,
                expired: 0,
            }),
            t309: None,
            digits: params.called.map(|n| n.digits).unwrap_or_default(),
            calling: params.calling,
            bearer: params.bearer,
            hlc: params.hlc,
            setup: Some(msg.clone()),
            cause: None,
            report: None,
            setup_at: Some(now),
            announced: true,
        };
        let dest = call.dest();
        self.calls.insert(id, call);
        self.send(dest, msg);
        Ok(id)
    }

    /// Clear the terminal with cause 102 after a timer, reporting
    /// `report` to the controller (Q.931 5.2.5.3, 5.2.5.4).
    fn timer_clear(&mut self, now: Instant, id: CallId, report: u8) {
        self.calls.get_mut(&id).unwrap().report = Some(Cause::new(report));
        self.disconnect(now, id, Cause::new(cv::RECOVERY_ON_TIMER_EXPIRY))
            .ok();
    }

    /// Remember an unanswered broadcast SETUP until T312 (T303 + 2 s
    /// after it was sent) so late answers are cleared with `cause`.
    fn abort(&mut self, id: CallId, cause: Cause) {
        let c = &self.calls[&id];
        if let (Origin::Network, None, Some(at)) = (c.origin, c.ces, c.setup_at) {
            let until = at + self.cfg.timers.t303 + std::time::Duration::from_secs(2);
            self.aborted.push((c.cr, cause, until));
        }
    }

    fn enter_release_request(&mut self, now: Instant, id: CallId) {
        let t308 = self.cfg.timers.t308;
        let c = self.calls.get_mut(&id).unwrap();
        c.state = State::ReleaseRequest;
        c.timer = Some(Timer {
            kind: TimerKind::T308,
            deadline: now + t308,
            expired: 0,
        });
    }

    fn send_status(&mut self, id: CallId, cause: u8) {
        let c = &self.calls[&id];
        let m = Message::new(c.call_ref(), MT::Status)
            .with(Ie::Cause(Cause::new(cause)))
            .with(Ie::CallState(c.state.number()));
        self.send_on(id, m);
    }

    /// Forget a call, free its B-channel and report it.
    fn clear(&mut self, id: CallId, cause: Cause) {
        let Some(mut c) = self.calls.remove(&id) else {
            return;
        };
        let cause = c.report.take().unwrap_or(cause);
        if self.bchannels[c.bchannel.index()] == Some(id) {
            self.bchannels[c.bchannel.index()] = None;
        }
        if !c.announced {
            // Never handed to the controller (still collecting digits).
            return;
        }
        self.event(Event::Released {
            call: id,
            session: c.session,
            cause,
        });
        if let Some(s) = self.sessions.get_mut(&c.session) {
            s.calls.retain(|x| *x != id);
            if s.calls.is_empty() {
                self.sessions.remove(&c.session);
                self.event(Event::SessionEnded { session: c.session });
            }
        }
    }

    fn free_bchannel(&self, preferred: Option<BChannelId>) -> Option<BChannelId> {
        let order = match preferred {
            Some(b) => [b, b.other()],
            None => BChannelId::ALL,
        };
        order
            .into_iter()
            .find(|b| self.bchannels[b.index()].is_none())
    }

    fn alloc_cr(&mut self) -> Option<u8> {
        for _ in 0..127 {
            let cr = self.next_cr;
            self.next_cr = if cr >= 127 { 1 } else { cr + 1 };
            let used = self
                .calls
                .values()
                .any(|c| c.origin == Origin::Network && c.cr == cr);
            if !used {
                return Some(cr);
            }
        }
        None
    }

    fn alloc_call_id(&mut self) -> CallId {
        let id = CallId(self.next_call);
        self.next_call += 1;
        id
    }

    fn new_session(&mut self, called: String, itc: u8, ces: Option<Ces>) -> SessionId {
        let id = SessionId(self.next_session);
        self.next_session += 1;
        self.sessions.insert(
            id,
            Session {
                calls: Vec::new(),
                called,
                params: None,
                itc,
                ces,
            },
        );
        id
    }

    fn get(&self, call: CallId) -> Result<&Call, CommandError> {
        self.calls.get(&call).ok_or(CommandError::UnknownCall(call))
    }

    fn send_on(&mut self, id: CallId, msg: Message) {
        let dest = self.calls[&id].dest();
        self.send(dest, msg);
    }

    fn send(&mut self, dest: L2Dest, msg: Message) {
        self.actions.push_back(Action::Send { dest, msg });
    }

    fn event(&mut self, ev: Event) {
        self.actions.push_back(Action::Event(ev));
    }

    fn diag(&mut self, s: String) {
        self.event(Event::Diagnostic(s));
    }
}

fn c_session(calls: &BTreeMap<CallId, Call>, id: CallId) -> SessionId {
    calls[&id].session
}

#[cfg(test)]
mod tests;
