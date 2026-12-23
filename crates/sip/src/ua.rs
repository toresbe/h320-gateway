//! A small SIP user agent core with no I/O (RFC 3261).
//!
//! The gateway talks to exactly one peer, Asterisk, over UDP. That allows a
//! much smaller UA than a general one: every request goes to the configured
//! proxy address, every response goes back to where its request came from,
//! and there is no DNS, TCP or TLS.
//!
//! Drive a [`UserAgent`] like any sans-I/O state machine: feed it datagrams
//! with [`UserAgent::handle_datagram`], call [`UserAgent::handle_timeout`]
//! when [`UserAgent::poll_timeout`] says so, and drain
//! [`UserAgent::poll_transmit`] and [`UserAgent::poll_event`] after each step.
//! [`crate::endpoint`] does this on a Tokio UDP socket.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use crate::auth::Challenge;
use crate::message::{addr_uri, param, uri_user, Message};

/// RFC 3261 timer T1 (RTT estimate).
pub const T1: Duration = Duration::from_millis(500);
/// RFC 3261 timer T2 (maximum non-INVITE retransmit interval).
pub const T2: Duration = Duration::from_secs(4);
/// 64*T1: transaction timeout (timers B, F, H, J).
pub const TIMEOUT: Duration = Duration::from_secs(32);

const ALLOW: &str = "INVITE, ACK, CANCEL, BYE, OPTIONS, INFO, NOTIFY";

/// Body type Asterisk uses for video fast update requests over SIP INFO.
pub const MEDIA_CONTROL: &str = "application/media_control+xml";
const PICTURE_FAST_UPDATE: &str = "<?xml version=\"1.0\" encoding=\"utf-8\" ?>\r\n\
<media_control><vc_primitive><to_encoder><picture_fast_update/></to_encoder></vc_primitive></media_control>\r\n";

#[derive(Debug, Clone)]
pub struct UaConfig {
    /// User part of the gateway's address of record, e.g. `gateway`.
    pub username: String,
    /// Digest username, if it differs from `username`.
    pub auth_username: Option<String>,
    pub password: String,
    /// SIP domain, used in the AOR and request URIs (`sip:user@domain`).
    pub domain: String,
    /// Where every request is sent: Asterisk's SIP address.
    pub proxy: SocketAddr,
    /// The address advertised in Via and Contact.
    pub local: SocketAddr,
    pub display_name: Option<String>,
    /// Requested registration lifetime in seconds.
    pub register_expires: u32,
    pub user_agent: String,
}

/// The UA's handle for one call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CallHandle(pub u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Registered {
        expires: u32,
    },
    RegistrationFailed {
        status: u16,
    },
    Unregistered,
    IncomingCall {
        call: CallHandle,
        /// The caller's From header value.
        from: String,
        /// The dialled user part of the request URI.
        to_user: Option<String>,
        /// SDP offer, if the INVITE had one.
        offer: Option<String>,
    },
    /// The far end is alerting (180 or 183).
    Ringing {
        call: CallHandle,
        early_sdp: Option<String>,
    },
    /// The far end answered an outgoing call.
    Answered {
        call: CallHandle,
        sdp: Option<String>,
    },
    /// An outgoing call ended before it was answered.
    CallFailed {
        call: CallHandle,
        status: u16,
    },
    Hangup {
        call: CallHandle,
        by_remote: bool,
    },
    /// The far end sent a re-INVITE. The application must answer with
    /// [`UserAgent::answer_reinvite`] or [`UserAgent::reject_reinvite`].
    /// Without an offer the SDP in our answer is one, and the far end's
    /// answer comes in the ACK, as [`Event::RemoteSdp`].
    ReInvite {
        call: CallHandle,
        offer: Option<String>,
    },
    /// The far end answered SDP we offered during the call: with
    /// [`UserAgent::reinvite`], or in the 200 to a re-INVITE that had no
    /// offer (the answer then came in the ACK).
    RemoteSdp {
        call: CallHandle,
        sdp: String,
    },
    /// The far end refused our re-INVITE. The call goes on as it was.
    ReInviteRefused {
        call: CallHandle,
        status: u16,
    },
    /// The far end asked for a full picture over SIP INFO.
    VideoUpdateRequested {
        call: CallHandle,
    },
}

/// A datagram to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transmit {
    pub dest: SocketAddr,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Register { expires: u32 },
    Invite(CallHandle),
    ReInvite(CallHandle),
    InDialog(CallHandle),
    Cancel,
}

#[derive(Debug)]
struct ClientTxn {
    request: Message,
    bytes: Vec<u8>,
    invite: bool,
    purpose: Purpose,
    next_retx: Option<Instant>,
    interval: Duration,
    /// Timeout while waiting for a final response; afterwards the time the
    /// completed transaction is forgotten.
    deadline: Option<Instant>,
    completed: bool,
    ack: Option<Vec<u8>>,
    auth_attempts: u8,
}

#[derive(Debug)]
struct ServerTxn {
    dest: SocketAddr,
    last_response: Option<Vec<u8>>,
    expires: Instant,
}

#[derive(Debug, PartialEq, Eq)]
enum CallState {
    /// We sent an INVITE and have no final response.
    Calling {
        branch: String,
        provisional: bool,
        cancel_requested: bool,
    },
    /// We received an INVITE and have not answered.
    Offered {
        invite: Box<Message>,
        from: SocketAddr,
    },
    Confirmed,
    /// Hung up locally; waiting for transactions to finish.
    Ending,
}

#[derive(Debug)]
struct Pending2xx {
    bytes: Vec<u8>,
    dest: SocketAddr,
    cseq: u32,
    next: Instant,
    interval: Duration,
    deadline: Instant,
}

#[derive(Debug)]
struct Call {
    call_id: String,
    /// Our side as written in From (outgoing requests), with our tag.
    local_party: String,
    /// The far side as written in To (outgoing requests), with its tag
    /// once known.
    remote_party: String,
    remote_target: String,
    route_set: Vec<String>,
    local_cseq: u32,
    /// CSeq of the INVITE that set up (or last refreshed) the dialog.
    invite_cseq: u32,
    state: CallState,
    local_sdp: Option<String>,
    ack: Option<Vec<u8>>,
    pending_2xx: Option<Pending2xx>,
    /// A re-INVITE the application has not answered yet, and its source.
    pending_reinvite: Option<(Box<Message>, SocketAddr)>,
}

pub struct UserAgent {
    cfg: UaConfig,
    transmits: VecDeque<Transmit>,
    events: VecDeque<Event>,
    client: HashMap<(String, String), ClientTxn>,
    server: HashMap<(String, String), ServerTxn>,
    calls: HashMap<CallHandle, Call>,
    next_call: u64,
    reg_call_id: String,
    reg_from_tag: String,
    reg_cseq: u32,
    reg_refresh: Option<Instant>,
    registered: bool,
    nc: u32,
}

fn random_token() -> String {
    format!("{:016x}", rand::random::<u64>())
}

fn branch() -> String {
    format!("z9hG4bK{}", random_token())
}

fn reason(code: u16) -> &'static str {
    match code {
        100 => "Trying",
        180 => "Ringing",
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        481 => "Call/Transaction Does Not Exist",
        486 => "Busy Here",
        487 => "Request Terminated",
        488 => "Not Acceptable Here",
        491 => "Request Pending",
        500 => "Server Internal Error",
        603 => "Decline",
        _ => "Unknown",
    }
}

fn with_tag(party: &str, tag: &str) -> String {
    format!("{party};tag={tag}")
}

impl UserAgent {
    pub fn new(cfg: UaConfig) -> Self {
        let reg_call_id = format!("{}@{}", random_token(), cfg.local.ip());
        UserAgent {
            cfg,
            transmits: VecDeque::new(),
            events: VecDeque::new(),
            client: HashMap::new(),
            server: HashMap::new(),
            calls: HashMap::new(),
            next_call: 1,
            reg_call_id,
            reg_from_tag: random_token(),
            reg_cseq: 0,
            reg_refresh: None,
            registered: false,
            nc: 0,
        }
    }

    pub fn config(&self) -> &UaConfig {
        &self.cfg
    }

    pub fn is_registered(&self) -> bool {
        self.registered
    }

    pub fn poll_transmit(&mut self) -> Option<Transmit> {
        self.transmits.pop_front()
    }

    pub fn poll_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    /// The earliest time [`UserAgent::handle_timeout`] needs to run.
    pub fn poll_timeout(&self) -> Option<Instant> {
        let client = self
            .client
            .values()
            .flat_map(|t| [t.next_retx, t.deadline])
            .flatten();
        let server = self.server.values().map(|t| t.expires);
        let calls = self
            .calls
            .values()
            .filter_map(|c| c.pending_2xx.as_ref())
            .map(|p| p.next.min(p.deadline));
        client
            .chain(server)
            .chain(calls)
            .chain(self.reg_refresh)
            .min()
    }

    fn aor(&self) -> String {
        format!("sip:{}@{}", self.cfg.username, self.cfg.domain)
    }

    fn local_party(&self) -> String {
        match &self.cfg.display_name {
            Some(n) => format!("\"{n}\" <{}>", self.aor()),
            None => format!("<{}>", self.aor()),
        }
    }

    fn contact(&self) -> String {
        format!("<sip:{}@{}>", self.cfg.username, self.cfg.local)
    }

    fn new_request(&self, method: &str, uri: &str) -> Message {
        let mut m = Message::request(method, uri);
        m.add_header(
            "Via",
            format!("SIP/2.0/UDP {};rport;branch={}", self.cfg.local, branch()),
        );
        m.add_header("Max-Forwards", "70");
        m
    }

    fn finish_request(&self, m: &mut Message) {
        m.add_header("User-Agent", self.cfg.user_agent.clone());
    }

    /// Start a client transaction for `req` and send it.
    fn send_request(&mut self, now: Instant, req: Message, purpose: Purpose) {
        let invite = req.method() == Some("INVITE");
        let key = (
            req.top_branch().unwrap_or_default(),
            req.method().unwrap_or_default().to_string(),
        );
        let bytes = req.to_bytes();
        self.transmits.push_back(Transmit {
            dest: self.cfg.proxy,
            data: bytes.clone(),
        });
        self.client.insert(
            key,
            ClientTxn {
                request: req,
                bytes,
                invite,
                purpose,
                next_retx: Some(now + T1),
                interval: T1,
                deadline: Some(now + TIMEOUT),
                completed: false,
                ack: None,
                auth_attempts: 0,
            },
        );
    }

    // ----- Registration -------------------------------------------------

    /// Register (or refresh) the gateway's contact with Asterisk.
    pub fn register(&mut self, now: Instant) {
        self.send_register(now, self.cfg.register_expires);
    }

    /// Remove the registration (REGISTER with Expires: 0).
    pub fn unregister(&mut self, now: Instant) {
        self.reg_refresh = None;
        self.send_register(now, 0);
    }

    fn send_register(&mut self, now: Instant, expires: u32) {
        self.reg_cseq += 1;
        let uri = format!("sip:{}", self.cfg.domain);
        let mut m = self.new_request("REGISTER", &uri);
        m.add_header("From", with_tag(&self.local_party(), &self.reg_from_tag));
        m.add_header("To", self.local_party());
        m.add_header("Call-ID", self.reg_call_id.clone());
        m.add_header("CSeq", format!("{} REGISTER", self.reg_cseq));
        m.add_header("Contact", self.contact());
        m.add_header("Expires", expires.to_string());
        m.add_header("Allow", ALLOW);
        self.finish_request(&mut m);
        self.send_request(now, m, Purpose::Register { expires });
    }

    fn on_register_response(&mut self, now: Instant, resp: &Message, requested: u32) {
        let code = resp.status().unwrap_or(0);
        if (200..300).contains(&code) {
            if requested == 0 {
                self.registered = false;
                self.events.push_back(Event::Unregistered);
                return;
            }
            // Prefer the expires parameter on our own Contact.
            let ours = format!("@{}", self.cfg.local);
            let granted = resp
                .headers_named("Contact")
                .find(|c| addr_uri(c).contains(&ours))
                .and_then(|c| param(c, "expires"))
                .or_else(|| resp.header("Expires").map(str::to_string))
                .and_then(|e| e.parse::<u32>().ok())
                .unwrap_or(requested);
            let refresh = if granted > 60 {
                granted - 30
            } else {
                granted.max(2) / 2
            };
            self.reg_refresh = Some(now + Duration::from_secs(refresh as u64));
            self.registered = true;
            self.events
                .push_back(Event::Registered { expires: granted });
        } else if code == 423 {
            // Interval Too Brief: retry with the server's minimum.
            if let Some(min) = resp.header("Min-Expires").and_then(|v| v.parse().ok()) {
                self.cfg.register_expires = min;
                self.send_register(now, min);
            }
        } else {
            self.registered = false;
            self.events
                .push_back(Event::RegistrationFailed { status: code });
            // Try again later; Asterisk may simply not be up yet.
            self.reg_refresh = Some(now + Duration::from_secs(30));
        }
    }

    // ----- Outgoing calls -----------------------------------------------

    /// Place a call to `target` (a user part such as `200`, or a full SIP
    /// URI) with an SDP offer.
    pub fn call(&mut self, now: Instant, target: &str, sdp: Option<String>) -> CallHandle {
        let handle = CallHandle(self.next_call);
        self.next_call += 1;
        let uri = if target.starts_with("sip:") {
            target.to_string()
        } else {
            format!("sip:{target}@{}", self.cfg.domain)
        };
        let call = Call {
            call_id: format!("{}@{}", random_token(), self.cfg.local.ip()),
            local_party: with_tag(&self.local_party(), &random_token()),
            remote_party: format!("<{uri}>"),
            remote_target: uri,
            route_set: Vec::new(),
            local_cseq: 1,
            invite_cseq: 1,
            state: CallState::Calling {
                branch: String::new(),
                provisional: false,
                cancel_requested: false,
            },
            local_sdp: sdp,
            ack: None,
            pending_2xx: None,
            pending_reinvite: None,
        };
        self.calls.insert(handle, call);
        self.send_invite(now, handle, None);
        handle
    }

    fn in_dialog_request(&self, call: &Call, method: &str, cseq: u32) -> Message {
        let mut m = self.new_request(method, &call.remote_target);
        for r in &call.route_set {
            m.add_header("Route", r.clone());
        }
        m.add_header("From", call.local_party.clone());
        m.add_header("To", call.remote_party.clone());
        m.add_header("Call-ID", call.call_id.clone());
        m.add_header("CSeq", format!("{cseq} {method}"));
        m
    }

    fn send_invite(
        &mut self,
        now: Instant,
        handle: CallHandle,
        auth: Option<(String, String, u8)>,
    ) {
        let Some(call) = self.calls.get(&handle) else {
            return;
        };
        let mut m = self.in_dialog_request(call, "INVITE", call.local_cseq);
        m.add_header("Contact", self.contact());
        m.add_header("Allow", ALLOW);
        let attempts = match auth {
            Some((name, value, n)) => {
                m.add_header(&name, value);
                n
            }
            None => 0,
        };
        self.finish_request(&mut m);
        if let Some(sdp) = &call.local_sdp {
            m.set_body("application/sdp", sdp.clone().into_bytes());
        }
        let b = m.top_branch().unwrap_or_default();
        let call = self.calls.get_mut(&handle).unwrap();
        call.invite_cseq = call.local_cseq;
        if let CallState::Calling { branch, .. } = &mut call.state {
            *branch = b.clone();
        }
        self.send_request(now, m, Purpose::Invite(handle));
        if let Some(t) = self.client.get_mut(&(b, "INVITE".into())) {
            t.auth_attempts = attempts;
        }
    }

    fn ack_for_2xx(&self, call: &Call) -> Vec<u8> {
        let mut ack = self.in_dialog_request(call, "ACK", call.invite_cseq);
        self.finish_request(&mut ack);
        ack.to_bytes()
    }

    fn on_invite_response(&mut self, now: Instant, handle: CallHandle, resp: &Message) {
        let code = resp.status().unwrap_or(0);
        let Some(call) = self.calls.get_mut(&handle) else {
            return;
        };
        let body =
            (!resp.body.is_empty()).then(|| String::from_utf8_lossy(&resp.body).into_owned());
        match code {
            100 => {}
            101..=199 => {
                let mut send_cancel = false;
                if let CallState::Calling {
                    provisional,
                    cancel_requested,
                    ..
                } = &mut call.state
                {
                    *provisional = true;
                    send_cancel = *cancel_requested;
                }
                if send_cancel {
                    self.send_cancel(now, handle);
                } else if code == 180 || code == 183 {
                    self.events.push_back(Event::Ringing {
                        call: handle,
                        early_sdp: body,
                    });
                }
            }
            200..=299 => {
                let cancelled = matches!(
                    call.state,
                    CallState::Calling {
                        cancel_requested: true,
                        ..
                    } | CallState::Ending
                );
                if let Some(to) = resp.header("To") {
                    call.remote_party = to.to_string();
                }
                if let Some(c) = resp.header("Contact") {
                    call.remote_target = addr_uri(c).to_string();
                }
                call.route_set = resp
                    .headers_named("Record-Route")
                    .map(str::to_string)
                    .collect();
                call.route_set.reverse();
                call.state = CallState::Confirmed;
                let call = self.calls.get(&handle).unwrap();
                let ack = self.ack_for_2xx(call);
                self.transmits.push_back(Transmit {
                    dest: self.cfg.proxy,
                    data: ack.clone(),
                });
                self.calls.get_mut(&handle).unwrap().ack = Some(ack);
                if cancelled {
                    // The 200 crossed our CANCEL: end the call properly.
                    self.send_bye(now, handle);
                } else {
                    self.events.push_back(Event::Answered {
                        call: handle,
                        sdp: body,
                    });
                }
            }
            _ => {
                let was_ending = matches!(
                    call.state,
                    CallState::Ending
                        | CallState::Calling {
                            cancel_requested: true,
                            ..
                        }
                );
                self.calls.remove(&handle);
                if !was_ending {
                    self.events.push_back(Event::CallFailed {
                        call: handle,
                        status: code,
                    });
                }
            }
        }
    }

    fn send_cancel(&mut self, now: Instant, handle: CallHandle) {
        let Some(call) = self.calls.get(&handle) else {
            return;
        };
        let CallState::Calling { branch, .. } = &call.state else {
            return;
        };
        let Some(txn) = self.client.get(&(branch.clone(), "INVITE".into())) else {
            return;
        };
        let inv = &txn.request;
        let mut m = Message::request("CANCEL", inv.uri().unwrap_or_default());
        for name in ["Via", "Route", "From", "To", "Call-ID"] {
            for v in inv
                .headers_named(name)
                .take(if name == "Via" { 1 } else { usize::MAX })
            {
                m.add_header(name, v.to_string());
            }
        }
        m.add_header("Max-Forwards", "70");
        m.add_header("CSeq", format!("{} CANCEL", call.invite_cseq));
        self.finish_request(&mut m);
        self.send_request(now, m, Purpose::Cancel);
    }

    fn send_bye(&mut self, now: Instant, handle: CallHandle) {
        let Some(call) = self.calls.get_mut(&handle) else {
            return;
        };
        call.local_cseq += 1;
        call.state = CallState::Ending;
        call.pending_2xx = None;
        let call = self.calls.get(&handle).unwrap();
        let mut m = self.in_dialog_request(call, "BYE", call.local_cseq);
        self.finish_request(&mut m);
        self.send_request(now, m, Purpose::InDialog(handle));
    }

    // ----- Incoming calls -----------------------------------------------

    /// Send 180 Ringing for an incoming call.
    pub fn ringing(&mut self, call: CallHandle) {
        self.respond_to_offer(call, 180, None);
    }

    /// Answer an incoming call with the gateway's SDP.
    pub fn answer(&mut self, now: Instant, handle: CallHandle, sdp: String) {
        let Some(call) = self.calls.get_mut(&handle) else {
            return;
        };
        call.local_sdp = Some(sdp.clone());
        let Some(resp) = self.respond_to_offer(handle, 200, Some(sdp)) else {
            return;
        };
        let call = self.calls.get_mut(&handle).unwrap();
        call.pending_2xx = Some(Pending2xx {
            bytes: resp.data,
            dest: resp.dest,
            cseq: call.invite_cseq,
            next: now + T1,
            interval: T1,
            deadline: now + TIMEOUT,
        });
        call.state = CallState::Confirmed;
    }

    /// Refuse an incoming call, e.g. with 486 Busy Here.
    pub fn reject(&mut self, handle: CallHandle, code: u16) {
        self.respond_to_offer(handle, code, None);
        self.calls.remove(&handle);
    }

    fn respond_to_offer(
        &mut self,
        handle: CallHandle,
        code: u16,
        sdp: Option<String>,
    ) -> Option<Transmit> {
        let call = self.calls.get(&handle)?;
        let CallState::Offered { invite, from } = &call.state else {
            return None;
        };
        let mut resp = Message::response_to(invite, code, reason(code));
        resp.set_header("To", call.local_party.clone());
        if code < 300 {
            resp.add_header("Contact", self.contact());
            resp.add_header("Allow", ALLOW);
        }
        resp.add_header("User-Agent", self.cfg.user_agent.clone());
        if let Some(sdp) = sdp {
            resp.set_body("application/sdp", sdp.into_bytes());
        }
        let t = Transmit {
            dest: *from,
            data: resp.to_bytes(),
        };
        let key = (
            invite.top_branch().unwrap_or_default(),
            "INVITE".to_string(),
        );
        if let Some(s) = self.server.get_mut(&key) {
            s.last_response = Some(t.data.clone());
        }
        self.transmits.push_back(t.clone());
        Some(t)
    }

    /// End a call in whatever state it is in. Emits [`Event::Hangup`].
    pub fn hangup(&mut self, now: Instant, handle: CallHandle) {
        let Some(call) = self.calls.get_mut(&handle) else {
            return;
        };
        match &mut call.state {
            CallState::Calling {
                provisional,
                cancel_requested,
                ..
            } => {
                *cancel_requested = true;
                if *provisional {
                    self.send_cancel(now, handle);
                }
            }
            CallState::Offered { .. } => {
                self.respond_to_offer(handle, 603, None);
                self.calls.remove(&handle);
            }
            CallState::Confirmed => self.send_bye(now, handle),
            CallState::Ending => return,
        }
        self.events.push_back(Event::Hangup {
            call: handle,
            by_remote: false,
        });
    }

    /// Ask the far end for a full picture with SIP INFO, the method
    /// Asterisk itself uses for H.261 and H.263.
    pub fn request_video_update(&mut self, now: Instant, handle: CallHandle) {
        let Some(call) = self.calls.get_mut(&handle) else {
            return;
        };
        if call.state != CallState::Confirmed {
            return;
        }
        call.local_cseq += 1;
        let call = self.calls.get(&handle).unwrap();
        let mut m = self.in_dialog_request(call, "INFO", call.local_cseq);
        self.finish_request(&mut m);
        m.set_body(MEDIA_CONTROL, PICTURE_FAST_UPDATE.as_bytes().to_vec());
        self.send_request(now, m, Purpose::InDialog(handle));
    }

    /// Offer new SDP during a call. The answer arrives as
    /// [`Event::RemoteSdp`].
    pub fn reinvite(&mut self, now: Instant, handle: CallHandle, sdp: String) {
        let busy = self
            .client
            .values()
            .any(|t| t.purpose == Purpose::ReInvite(handle) && !t.completed);
        let Some(call) = self.calls.get_mut(&handle) else {
            return;
        };
        if busy || call.state != CallState::Confirmed || call.pending_reinvite.is_some() {
            // RFC 3261 section 14.1: not while another one is under way.
            self.events.push_back(Event::ReInviteRefused {
                call: handle,
                status: 491,
            });
            return;
        }
        call.local_cseq += 1;
        let call = self.calls.get(&handle).unwrap();
        let mut m = self.in_dialog_request(call, "INVITE", call.local_cseq);
        m.add_header("Contact", self.contact());
        m.add_header("Allow", ALLOW);
        self.finish_request(&mut m);
        m.set_body("application/sdp", sdp.into_bytes());
        self.send_request(now, m, Purpose::ReInvite(handle));
    }

    fn on_reinvite_response(&mut self, handle: CallHandle, request: &Message, resp: &Message) {
        let code = resp.status().unwrap_or(0);
        let Some(call) = self.calls.get_mut(&handle) else {
            return;
        };
        match code {
            0..=199 => {}
            200..=299 => {
                if let Some(c) = resp.header("Contact") {
                    call.remote_target = addr_uri(c).to_string();
                }
                call.local_sdp = Some(String::from_utf8_lossy(&request.body).into_owned());
                call.invite_cseq = request.cseq().map(|c| c.0).unwrap_or(0);
                let call = self.calls.get(&handle).unwrap();
                let ack = self.ack_for_2xx(call);
                self.transmits.push_back(Transmit {
                    dest: self.cfg.proxy,
                    data: ack.clone(),
                });
                self.calls.get_mut(&handle).unwrap().ack = Some(ack);
                self.events.push_back(Event::RemoteSdp {
                    call: handle,
                    sdp: String::from_utf8_lossy(&resp.body).into_owned(),
                });
            }
            408 | 481 => {
                self.calls.remove(&handle);
                self.events.push_back(Event::Hangup {
                    call: handle,
                    by_remote: true,
                });
            }
            _ => self.events.push_back(Event::ReInviteRefused {
                call: handle,
                status: code,
            }),
        }
    }

    // ----- Input --------------------------------------------------------

    pub fn handle_datagram(&mut self, now: Instant, from: SocketAddr, data: &[u8]) {
        // Keep-alive CRLFs (RFC 5626) carry no message.
        if data.iter().all(|b| b.is_ascii_whitespace()) {
            return;
        }
        let msg = match Message::parse(data) {
            Ok(m) => m,
            Err(e) => {
                tracing::debug!("dropping datagram from {from}: {e}");
                return;
            }
        };
        if msg.status().is_some() {
            self.on_response(now, msg);
        } else {
            self.on_request(now, from, msg);
        }
    }

    fn on_response(&mut self, now: Instant, resp: Message) {
        let code = resp.status().unwrap_or(0);
        let Some((_, method)) = resp.cseq() else {
            return;
        };
        let key = (resp.top_branch().unwrap_or_default(), method.clone());
        let Some(txn) = self.client.get_mut(&key) else {
            // A retransmitted 2xx to an INVITE whose transaction is gone:
            // repeat the ACK (RFC 3261 section 13.2.2.4).
            if method == "INVITE" && (200..300).contains(&code) {
                if let Some(call) = self
                    .calls
                    .values()
                    .find(|c| Some(c.call_id.as_str()) == resp.call_id())
                {
                    if let Some(ack) = &call.ack {
                        self.transmits.push_back(Transmit {
                            dest: self.cfg.proxy,
                            data: ack.clone(),
                        });
                    }
                }
            }
            return;
        };
        if txn.completed {
            if let Some(ack) = &txn.ack {
                self.transmits.push_back(Transmit {
                    dest: self.cfg.proxy,
                    data: ack.clone(),
                });
            }
            return;
        }
        if code < 200 {
            // Provisional: INVITE stops retransmitting; non-INVITE slows to T2.
            if txn.invite {
                txn.next_retx = None;
                txn.deadline = None;
            } else {
                txn.interval = T2;
            }
            let purpose = txn.purpose;
            if let Purpose::Invite(h) = purpose {
                self.on_invite_response(now, h, &resp);
            }
            return;
        }

        // Final response.
        let purpose = txn.purpose;
        let attempts = txn.auth_attempts;
        let request = txn.request.clone();
        if txn.invite && code >= 300 {
            let ack = non_2xx_ack(&txn.request, &resp);
            self.transmits.push_back(Transmit {
                dest: self.cfg.proxy,
                data: ack.clone(),
            });
            txn.ack = Some(ack);
            txn.completed = true;
            txn.next_retx = None;
            txn.deadline = Some(now + TIMEOUT);
        } else {
            self.client.remove(&key);
        }

        if (code == 401 || code == 407) && attempts < 2 {
            let hdr = if code == 401 {
                "WWW-Authenticate"
            } else {
                "Proxy-Authenticate"
            };
            if let Some(ch) = resp.header(hdr).and_then(Challenge::parse) {
                self.nc += 1;
                let user = self
                    .cfg
                    .auth_username
                    .clone()
                    .unwrap_or_else(|| self.cfg.username.clone());
                let value = ch.authorize(
                    request.method().unwrap_or_default(),
                    request.uri().unwrap_or_default(),
                    &user,
                    &self.cfg.password,
                    1,
                    &format!("{:08x}", rand::random::<u32>()),
                );
                let name = if code == 401 {
                    "Authorization"
                } else {
                    "Proxy-Authorization"
                };
                match purpose {
                    Purpose::Register { expires } => {
                        self.reg_cseq += 1;
                        let mut m = request.clone();
                        m.set_header(
                            "Via",
                            format!("SIP/2.0/UDP {};rport;branch={}", self.cfg.local, branch()),
                        );
                        m.set_header("CSeq", format!("{} REGISTER", self.reg_cseq));
                        m.remove_header("Authorization");
                        m.remove_header("Proxy-Authorization");
                        m.add_header(name, value);
                        self.send_request(now, m, Purpose::Register { expires });
                        if let Some(t) = self.client.values_mut().find(|t| {
                            t.request.cseq().map(|c| c.0) == Some(self.reg_cseq)
                                && matches!(t.purpose, Purpose::Register { .. })
                        }) {
                            t.auth_attempts = attempts + 1;
                        }
                        return;
                    }
                    Purpose::Invite(h) => {
                        if let Some(call) = self.calls.get_mut(&h) {
                            if !matches!(
                                call.state,
                                CallState::Calling {
                                    cancel_requested: false,
                                    ..
                                }
                            ) {
                                self.calls.remove(&h);
                                return;
                            }
                            call.local_cseq += 1;
                            self.send_invite(now, h, Some((name.to_string(), value, attempts + 1)));
                        }
                        return;
                    }
                    _ => {}
                }
            }
        }

        match purpose {
            Purpose::Register { expires } => self.on_register_response(now, &resp, expires),
            Purpose::Invite(h) => self.on_invite_response(now, h, &resp),
            Purpose::ReInvite(h) => self.on_reinvite_response(h, &request, &resp),
            Purpose::InDialog(h) => {
                let is_bye = method == "BYE";
                if is_bye {
                    self.calls.remove(&h);
                } else if code == 481 || code == 408 {
                    // The dialog is gone on the far side.
                    if self.calls.remove(&h).is_some() {
                        self.events.push_back(Event::Hangup {
                            call: h,
                            by_remote: true,
                        });
                    }
                }
            }
            Purpose::Cancel => {}
        }
    }

    fn respond(&mut self, req: &Message, from: SocketAddr, code: u16, extra: &[(&str, String)]) {
        let mut resp = Message::response_to(req, code, reason(code));
        if code > 100 && req.to_tag().is_none() {
            let to = resp.header("To").unwrap_or_default().to_string();
            resp.set_header("To", with_tag(&to, &random_token()));
        }
        for (n, v) in extra {
            resp.add_header(n, v.clone());
        }
        resp.add_header("User-Agent", self.cfg.user_agent.clone());
        let data = resp.to_bytes();
        let key = (
            req.top_branch().unwrap_or_default(),
            req.method().unwrap_or_default().to_string(),
        );
        if let Some(s) = self.server.get_mut(&key) {
            s.last_response = Some(data.clone());
        }
        self.transmits.push_back(Transmit { dest: from, data });
    }

    fn find_call(&self, req: &Message) -> Option<CallHandle> {
        let cid = req.call_id()?;
        self.calls
            .iter()
            .find(|(_, c)| c.call_id == cid)
            .map(|(h, _)| *h)
    }

    fn on_request(&mut self, now: Instant, from: SocketAddr, req: Message) {
        let method = req.method().unwrap_or_default().to_string();

        if method == "ACK" {
            self.on_ack(&req);
            return;
        }

        // Retransmission of a request we already have a transaction for.
        let key = (req.top_branch().unwrap_or_default(), method.clone());
        if let Some(s) = self.server.get(&key) {
            if let Some(r) = &s.last_response {
                self.transmits.push_back(Transmit {
                    dest: s.dest,
                    data: r.clone(),
                });
            }
            return;
        }
        self.server.insert(
            key,
            ServerTxn {
                dest: from,
                last_response: None,
                expires: now + TIMEOUT,
            },
        );

        let call = self.find_call(&req);
        match method.as_str() {
            "INVITE" if req.to_tag().is_none() => self.on_new_invite(from, req),
            "INVITE" => match call {
                Some(h) => self.on_reinvite(h, from, req),
                None => self.respond(&req, from, 481, &[]),
            },
            "BYE" => {
                self.respond(&req, from, if call.is_some() { 200 } else { 481 }, &[]);
                if let Some(h) = call {
                    self.reject_reinvite(h, 487);
                    let c = self.calls.remove(&h).unwrap();
                    if c.state != CallState::Ending {
                        self.events.push_back(Event::Hangup {
                            call: h,
                            by_remote: true,
                        });
                    }
                }
            }
            "CANCEL" => self.on_cancel(from, req, call),
            "OPTIONS" => self.respond(
                &req,
                from,
                200,
                &[
                    ("Allow", ALLOW.into()),
                    ("Accept", "application/sdp".into()),
                    ("Contact", self.contact()),
                ],
            ),
            "INFO" => {
                self.respond(&req, from, if call.is_some() { 200 } else { 481 }, &[]);
                let body = String::from_utf8_lossy(&req.body);
                if let (Some(h), true) = (call, body.contains("picture_fast_update")) {
                    self.events
                        .push_back(Event::VideoUpdateRequested { call: h });
                }
            }
            // Unsolicited MWI and the like: accept and ignore.
            "NOTIFY" => self.respond(&req, from, 200, &[]),
            _ => self.respond(&req, from, 405, &[("Allow", ALLOW.into())]),
        }
    }

    fn on_new_invite(&mut self, from: SocketAddr, req: Message) {
        let handle = CallHandle(self.next_call);
        self.next_call += 1;
        let remote_target = req
            .header("Contact")
            .map(|c| addr_uri(c).to_string())
            .unwrap_or_else(|| addr_uri(req.header("From").unwrap_or_default()).to_string());
        let cseq = req.cseq().map(|c| c.0).unwrap_or(1);
        let call = Call {
            call_id: req.call_id().unwrap_or_default().to_string(),
            local_party: with_tag(req.header("To").unwrap_or_default(), &random_token()),
            remote_party: req.header("From").unwrap_or_default().to_string(),
            remote_target,
            route_set: req
                .headers_named("Record-Route")
                .map(str::to_string)
                .collect(),
            local_cseq: rand::random::<u16>() as u32,
            invite_cseq: cseq,
            state: CallState::Offered {
                invite: Box::new(req.clone()),
                from,
            },
            local_sdp: None,
            ack: None,
            pending_2xx: None,
            pending_reinvite: None,
        };
        self.calls.insert(handle, call);
        self.respond_to_offer(handle, 100, None);
        self.events.push_back(Event::IncomingCall {
            call: handle,
            from: req.header("From").unwrap_or_default().to_string(),
            to_user: req.uri().and_then(uri_user).map(str::to_string),
            offer: (!req.body.is_empty()).then(|| String::from_utf8_lossy(&req.body).into_owned()),
        });
    }

    fn on_reinvite(&mut self, h: CallHandle, from: SocketAddr, req: Message) {
        let call = self.calls.get_mut(&h).unwrap();
        if call.state != CallState::Confirmed {
            self.respond(&req, from, 491, &[]);
            return;
        }
        if call.pending_reinvite.is_some() {
            // RFC 3261 section 14.2: one at a time.
            self.respond(&req, from, 500, &[("Retry-After", "1".into())]);
            return;
        }
        if let Some(c) = req.header("Contact") {
            call.remote_target = addr_uri(c).to_string();
        }
        let offer = (!req.body.is_empty()).then(|| String::from_utf8_lossy(&req.body).into_owned());
        call.pending_reinvite = Some((Box::new(req), from));
        self.events.push_back(Event::ReInvite { call: h, offer });
    }

    /// Accept a re-INVITE with new SDP, or with the SDP we already have.
    pub fn answer_reinvite(&mut self, now: Instant, handle: CallHandle, sdp: Option<String>) {
        let contact = self.contact();
        let Some(call) = self.calls.get_mut(&handle) else {
            return;
        };
        let Some((req, from)) = call.pending_reinvite.take() else {
            return;
        };
        if sdp.is_some() {
            call.local_sdp = sdp;
        }
        let mut resp = Message::response_to(&req, 200, "OK");
        resp.add_header("Contact", contact);
        resp.add_header("Allow", ALLOW);
        resp.add_header("User-Agent", self.cfg.user_agent.clone());
        if let Some(sdp) = &call.local_sdp {
            resp.set_body("application/sdp", sdp.clone().into_bytes());
        }
        let data = resp.to_bytes();
        call.pending_2xx = Some(Pending2xx {
            bytes: data.clone(),
            dest: from,
            cseq: req.cseq().map(|c| c.0).unwrap_or(0),
            next: now + T1,
            interval: T1,
            deadline: now + TIMEOUT,
        });
        let key = (req.top_branch().unwrap_or_default(), "INVITE".to_string());
        if let Some(s) = self.server.get_mut(&key) {
            s.last_response = Some(data.clone());
        }
        self.transmits.push_back(Transmit { dest: from, data });
    }

    /// Refuse a re-INVITE, e.g. with 488. The call goes on as it was.
    pub fn reject_reinvite(&mut self, handle: CallHandle, code: u16) {
        let Some(call) = self.calls.get_mut(&handle) else {
            return;
        };
        if let Some((req, from)) = call.pending_reinvite.take() {
            self.respond(&req, from, code, &[]);
        }
    }

    fn on_ack(&mut self, req: &Message) {
        let Some(h) = self.find_call(req) else {
            return;
        };
        let call = self.calls.get_mut(&h).unwrap();
        let cseq = req.cseq().map(|c| c.0);
        if call.pending_2xx.as_ref().map(|p| p.cseq) == cseq {
            call.pending_2xx = None;
            if !req.body.is_empty() {
                self.events.push_back(Event::RemoteSdp {
                    call: h,
                    sdp: String::from_utf8_lossy(&req.body).into_owned(),
                });
            }
        }
    }

    fn on_cancel(&mut self, from: SocketAddr, req: Message, call: Option<CallHandle>) {
        if let Some(h) = call.filter(|h| self.calls[h].pending_reinvite.is_some()) {
            // Only the re-INVITE is cancelled; the call stays up.
            self.respond(&req, from, 200, &[]);
            self.reject_reinvite(h, 487);
            return;
        }
        let offered = call.filter(|h| matches!(self.calls[h].state, CallState::Offered { .. }));
        self.respond(&req, from, if offered.is_some() { 200 } else { 481 }, &[]);
        if let Some(h) = offered {
            self.respond_to_offer(h, 487, None);
            self.calls.remove(&h);
            self.events.push_back(Event::Hangup {
                call: h,
                by_remote: true,
            });
        }
    }

    // ----- Timers -------------------------------------------------------

    pub fn handle_timeout(&mut self, now: Instant) {
        let mut timed_out = Vec::new();
        for (key, t) in self.client.iter_mut() {
            if t.deadline.is_some_and(|d| d <= now) {
                timed_out.push(key.clone());
                continue;
            }
            if let Some(next) = t.next_retx.filter(|n| *n <= now) {
                self.transmits.push_back(Transmit {
                    dest: self.cfg.proxy,
                    data: t.bytes.clone(),
                });
                t.interval = if t.invite {
                    t.interval * 2
                } else {
                    (t.interval * 2).min(T2)
                };
                t.next_retx = Some(next + t.interval);
            }
        }
        for key in timed_out {
            let t = self.client.remove(&key).unwrap();
            if t.completed {
                continue;
            }
            match t.purpose {
                Purpose::Register { .. } => {
                    self.registered = false;
                    self.events
                        .push_back(Event::RegistrationFailed { status: 408 });
                    self.reg_refresh = Some(now + Duration::from_secs(30));
                }
                Purpose::Invite(h) => {
                    if let Some(c) = self.calls.remove(&h) {
                        if !matches!(
                            c.state,
                            CallState::Ending
                                | CallState::Calling {
                                    cancel_requested: true,
                                    ..
                                }
                        ) {
                            self.events.push_back(Event::CallFailed {
                                call: h,
                                status: 408,
                            });
                        }
                    }
                }
                Purpose::InDialog(h) | Purpose::ReInvite(h) => {
                    if let Some(c) = self.calls.remove(&h) {
                        if c.state != CallState::Ending {
                            self.events.push_back(Event::Hangup {
                                call: h,
                                by_remote: true,
                            });
                        }
                    }
                }
                Purpose::Cancel => {}
            }
        }

        self.server.retain(|_, s| s.expires > now);

        let mut no_ack = Vec::new();
        for (h, c) in self.calls.iter_mut() {
            if let Some(p) = &mut c.pending_2xx {
                if p.deadline <= now {
                    no_ack.push(*h);
                } else if p.next <= now {
                    self.transmits.push_back(Transmit {
                        dest: p.dest,
                        data: p.bytes.clone(),
                    });
                    p.interval = (p.interval * 2).min(T2);
                    p.next = now + p.interval;
                }
            }
        }
        for h in no_ack {
            // No ACK for our 2xx (RFC 3261 13.3.1.4): end the dialog.
            self.send_bye(now, h);
            self.events.push_back(Event::Hangup {
                call: h,
                by_remote: true,
            });
        }

        if self.reg_refresh.is_some_and(|r| r <= now) {
            self.reg_refresh = None;
            self.register(now);
        }
    }
}

/// The ACK for a non-2xx final response (RFC 3261 section 17.1.1.3).
fn non_2xx_ack(invite: &Message, resp: &Message) -> Vec<u8> {
    let mut ack = Message::request("ACK", invite.uri().unwrap_or_default());
    if let Some(v) = invite.header("Via") {
        ack.add_header("Via", v.to_string());
    }
    for r in invite.headers_named("Route") {
        ack.add_header("Route", r.to_string());
    }
    ack.add_header("Max-Forwards", "70");
    for name in ["From", "Call-ID"] {
        if let Some(v) = invite.header(name) {
            ack.add_header(name, v.to_string());
        }
    }
    if let Some(v) = resp.header("To") {
        ack.add_header("To", v.to_string());
    }
    let n = invite.cseq().map(|c| c.0).unwrap_or(1);
    ack.add_header("CSeq", format!("{n} ACK"));
    ack.to_bytes()
}
