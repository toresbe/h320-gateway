//! The call controller: one H.320 call between the ISDN port and SIP.
//!
//! [`Gateway`] runs as one Tokio task. It owns the H.242 [`Link`], the
//! audio and video bridges and the call state, and reacts to:
//!
//! - ISDN call control notices from the [`isdn::driver`] task;
//! - octets read from the B-channels (one reader task per channel);
//! - SIP user agent events from the [`sip::Endpoint`] task;
//! - RTP and RTCP events from the call's [`MediaSession`];
//! - a 10 ms housekeeping tick.
//!
//! # Clock
//!
//! The ISDN side is synchronous. In NT mode the miniVigor generates the
//! S0 clock and the Vision locks to it, so the octets received on the
//! initial B-channel arrive at exactly the rate the port transmits. The
//! controller therefore sends one H.221 frame (per channel) for every 80
//! octets received on the initial channel, and never drifts against the
//! hardware. Only while nothing is received (the far end has not started,
//! or a mock line) does the 10 ms tick take over.
//!
//! # Call flows
//!
//! Vision to SIP: the Vision's SETUP becomes an INVITE (to the number it
//! dialled, or [`GatewayConfig::dial_target`]). SIP 180 becomes ALERTING;
//! the SIP answer starts RTP and CONNECTs the ISDN call, and H.242 starts.
//! The Vision, as the calling terminal, adds its second channel itself;
//! the DSS1 layer groups it into the same session.
//!
//! SIP to Vision: an INVITE becomes a SETUP to the Vision. Its CONNECT
//! answers the INVITE. The gateway is then the calling H.320 terminal, so
//! H.242 asks for the second channel and the gateway places it.
//!
//! A re-INVITE during a call may move the SIP side's media (Asterisk's
//! direct media does), change its codecs, hold it, and drop or bring back
//! video. The ISDN call goes on; if what the gateway can receive changes,
//! H.242 tells the Vision with a new capability set.
//!
//! One call at a time: a basic-rate port has two B-channels, which one
//! 128K call takes. Further calls get busy.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use h221::OCTETS_PER_FRAME;
use h242::caps::CapabilitySet;
use h242::{
    Config as H242Config, ControlIndication, Event as H242Event, Link, Mode, Role, VideoMode,
};
use isdn::driver::{Handle as IsdnHandle, Notice};
use isdn::dss1::{self, CallId, SessionId, SetupParams};
use isdn::port::{BChannelId, BChannelRx, BChannelTx, IsdnPort};
use isdn::q931::{cause_value as cv, Cause, Hlc};
use sip::media::{Kind, MediaEvent, MediaSession, MediaSockets};
use sip::sdp::{self, LocalMedia, Negotiated, SessionDescription, Stream};
use sip::ua::CallHandle;
use sip::Endpoint;
use tokio::sync::mpsc;

use crate::audio_bridge::{AudioBridge, AudioStats, IpAudio, TS_PER_PACKET};
use crate::config::{local_caps, FastUpdateVia, GatewayConfig};
use crate::video::{VideoBridge, VideoPacket, VideoStats};

/// Fast update requests closer together than this are merged.
const FAST_UPDATE_HOLDOFF: Duration = Duration::from_millis(250);
/// With no octets on the initial channel for this long, the tick clocks
/// the transmit side.
const RX_CLOCK_TIMEOUT: Duration = Duration::from_millis(40);

/// Counters for logs and tests, updated as the call runs.
#[derive(Debug, Clone, Default)]
pub struct GatewayStats {
    pub calls_started: u64,
    pub calls_ended: u64,
    pub active: bool,
    /// H.230 fast update requests from the Vision.
    pub vcu_from_isdn: u64,
    /// Fast update requests sent to the SIP side.
    pub keyframe_to_ip: u64,
    /// Fast update requests from the SIP side, by RTCP and by SIP INFO.
    pub keyframe_from_ip_rtcp: u64,
    pub keyframe_from_ip_info: u64,
    /// Times a re-INVITE changed the media.
    pub renegotiations: u64,
    /// H.230 fast update requests sent to the Vision.
    pub vcu_to_isdn: u64,
    pub frames_sent: u64,
    pub frames_timer_clocked: u64,
    pub channels: usize,
    pub tx_mode: Option<Mode>,
    pub rx_mode: Option<Mode>,
    pub remote_caps: Option<CapabilitySet>,
    pub audio: AudioStats,
    pub video: VideoStats,
}

pub type SharedStats = Arc<Mutex<GatewayStats>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    Isdn,
    Sip,
}

struct Chan<P: IsdnPort> {
    call: CallId,
    b: Option<BChannelId>,
    tx: Option<P::BTx>,
    /// The task reading the B-channel. A B-channel stays switched on until
    /// both of its halves are dropped, and the receive half just goes
    /// quiet when the call clears, so the task must be stopped or it keeps
    /// the channel open into the next call.
    reader: Option<tokio::task::AbortHandle>,
    /// The idle cushion has gone out ahead of the first frame.
    primed: bool,
}

/// Idle octets written to a B-channel before the first frame: 80 ms.
const TX_CUSHION_OCTETS: usize = 640;

impl<P: IsdnPort> Drop for Chan<P> {
    fn drop(&mut self) {
        if let Some(r) = self.reader.take() {
            r.abort();
        }
    }
}

struct Call<P: IsdnPort> {
    gen: u64,
    origin: Origin,
    session: Option<SessionId>,
    chans: [Option<Chan<P>>; 2],
    sip: Option<CallHandle>,
    sip_up: bool,
    alerted: bool,
    sockets: Option<MediaSockets>,
    neg: Option<Negotiated>,
    /// Our RTP ports, and the SDP we sent last.
    local: Option<LocalMedia>,
    our_sdp: Option<SessionDescription>,
    /// SIP to Vision: the SDP answer, sent once the Vision answers.
    answer_sdp: Option<String>,
    media: Option<MediaSession>,
    media_rx: Option<mpsc::UnboundedReceiver<MediaEvent>>,
    link: Option<Link>,
    audio: AudioBridge,
    video: VideoBridge,
    audio_ts: u32,
    audio_started: bool,
    /// Octets received on the initial channel since the link started,
    /// and frames sent: the receive clock.
    rx_octets: u64,
    /// Octets received per channel, for the debug log.
    dbg_rx: [u64; 2],
    frames_sent: u64,
    last_rx: Instant,
    rx_video_on: bool,
    tx_video_on: bool,
    last_vcu_to_isdn: Option<Instant>,
    last_kf_to_ip: Option<Instant>,
}

/// The gateway's call controller. See the module docs.
pub struct Gateway<P: IsdnPort> {
    cfg: GatewayConfig,
    isdn: IsdnHandle<P>,
    notices: mpsc::UnboundedReceiver<Notice>,
    sip: Endpoint,
    sip_events: mpsc::UnboundedReceiver<sip::Event>,
    b_data_tx: mpsc::UnboundedSender<(u64, usize, Vec<u8>)>,
    b_data_rx: mpsc::UnboundedReceiver<(u64, usize, Vec<u8>)>,
    call: Option<Call<P>>,
    next_gen: u64,
    stats: SharedStats,
}

async fn recv_media(rx: Option<&mut mpsc::UnboundedReceiver<MediaEvent>>) -> Option<MediaEvent> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

fn bump(stats: &SharedStats, f: impl FnOnce(&mut GatewayStats)) {
    f(&mut stats.lock().unwrap());
}

fn cause_for_sip_status(status: u16) -> u8 {
    match status {
        404 | 484 | 604 => cv::UNALLOCATED_NUMBER,
        486 | 600 => cv::USER_BUSY,
        408 | 480 => cv::NO_ANSWER,
        403 | 603 => cv::CALL_REJECTED,
        488 | 606 => 88, // incompatible destination
        _ => 31,         // normal, unspecified
    }
}

fn describe(neg: &Negotiated) -> String {
    let one = |s: &Option<Stream>| match s {
        None => "none".to_string(),
        Some(s) => format!(
            "{} with {} ({:?}{})",
            s.codec.encoding(),
            s.remote_rtp,
            s.direction,
            s.fmtp
                .as_ref()
                .map(|f| format!(", {f}"))
                .unwrap_or_default()
        ),
    };
    format!("audio {}, video {}", one(&neg.audio), one(&neg.video))
}

fn user_part(from: &str) -> Option<String> {
    let s = from.split("sip:").nth(1)?;
    let user = s.split(['@', '>', ';']).next()?;
    (!user.is_empty()
        && user
            .chars()
            .all(|c| c.is_ascii_digit() || c == '*' || c == '#'))
    .then(|| user.to_string())
}

impl<P: IsdnPort> Gateway<P> {
    /// A gateway over a running ISDN driver and SIP endpoint.
    pub fn new(
        cfg: GatewayConfig,
        isdn: IsdnHandle<P>,
        notices: mpsc::UnboundedReceiver<Notice>,
        sip: Endpoint,
        sip_events: mpsc::UnboundedReceiver<sip::Event>,
    ) -> Self {
        let (b_data_tx, b_data_rx) = mpsc::unbounded_channel();
        Gateway {
            cfg,
            isdn,
            notices,
            sip,
            sip_events,
            b_data_tx,
            b_data_rx,
            call: None,
            next_gen: 1,
            stats: SharedStats::default(),
        }
    }

    pub fn stats(&self) -> SharedStats {
        self.stats.clone()
    }

    /// Runs until `shutdown` completes or the ISDN driver stops.
    pub async fn run(mut self, shutdown: impl std::future::Future<Output = ()>) {
        if self.cfg.register {
            self.sip.register();
        }
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                n = self.notices.recv() => match n {
                    Some(n) => self.on_notice(n).await,
                    None => {
                        tracing::error!("ISDN driver stopped");
                        break;
                    }
                },
                e = self.sip_events.recv() => match e {
                    Some(e) => self.on_sip(e).await,
                    None => {
                        tracing::error!("SIP endpoint stopped");
                        break;
                    }
                },
                Some((gen, ch, data)) = self.b_data_rx.recv() => self.on_b_data(gen, ch, &data).await,
                Some(ev) = recv_media(self.call.as_mut().and_then(|c| c.media_rx.as_mut())) => {
                    self.on_media(ev).await
                }
                _ = tick.tick() => self.on_tick().await,
            }
        }
        self.end_call("gateway shutting down").await;
        if self.cfg.register {
            self.sip.unregister();
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    fn publish(&self) {
        let mut st = self.stats.lock().unwrap();
        match &self.call {
            Some(c) => {
                st.active = true;
                st.audio = c.audio.stats;
                st.video = c.video.stats;
                st.frames_sent = c.frames_sent;
                st.channels = c.chans.iter().filter(|c| c.is_some()).count();
                if let Some(l) = &c.link {
                    st.tx_mode = Some(l.control().tx_mode());
                    st.rx_mode = Some(l.control().rx_mode());
                }
            }
            None => st.active = false,
        }
    }

    // ----- ISDN -----------------------------------------------------------

    async fn on_notice(&mut self, n: Notice) {
        use dss1::Event as E;
        match n {
            Notice::Call(E::IncomingCall {
                call,
                session,
                additional,
                called,
                calling,
                hlc,
                bchannel,
                ..
            }) => {
                tracing::info!(
                    "ISDN: incoming {call} ({session}, {}) to {called:?} from {:?} on {bchannel:?}, HLC {hlc:?}",
                    if additional { "additional channel" } else { "new call" },
                    calling.as_ref().map(|c| c.digits.clone()),
                );
                if additional {
                    self.on_additional_incoming(call, session, bchannel).await;
                } else {
                    self.on_isdn_call(call, session, called, bchannel).await;
                }
            }
            Notice::Call(E::Proceeding { call }) => tracing::info!("ISDN: {call} proceeding"),
            Notice::Call(E::Alerting { call }) => {
                tracing::info!("ISDN: {call} alerting");
                if let Some(c) = &self.call {
                    if let (Origin::Sip, Some(h)) = (c.origin, c.sip) {
                        self.sip.ringing(h);
                    }
                }
            }
            Notice::Call(E::Connected { call, bchannel }) => {
                tracing::info!("ISDN: {call} connected on {bchannel:?}");
                self.on_isdn_connected(call, bchannel).await;
            }
            Notice::Call(E::Released {
                call,
                session,
                cause,
            }) => {
                tracing::info!("ISDN: {call} ({session}) released, cause {}", cause.value);
                self.on_isdn_released(call, cause).await;
            }
            Notice::Call(E::SessionEnded { session }) => {
                tracing::info!("ISDN: {session} ended");
                if self.call.as_ref().and_then(|c| c.session) == Some(session) {
                    self.end_call("ISDN session ended").await;
                }
            }
            Notice::Call(E::Diagnostic(d)) => tracing::debug!("DSS1: {d}"),
            other => tracing::info!("ISDN: {other:?}"),
        }
    }

    fn new_call(&mut self, origin: Origin) -> Call<P> {
        let gen = self.next_gen;
        self.next_gen += 1;
        bump(&self.stats, |s| s.calls_started += 1);
        Call {
            gen,
            origin,
            session: None,
            chans: [None, None],
            sip: None,
            sip_up: false,
            alerted: false,
            sockets: None,
            neg: None,
            local: None,
            our_sdp: None,
            answer_sdp: None,
            media: None,
            media_rx: None,
            link: None,
            audio: AudioBridge::new(IpAudio::Pcma),
            video: VideoBridge::new((self.cfg.video_pipeline)()),
            audio_ts: 0,
            audio_started: false,
            rx_octets: 0,
            dbg_rx: [0; 2],
            frames_sent: 0,
            last_rx: Instant::now(),
            rx_video_on: false,
            tx_video_on: false,
            last_vcu_to_isdn: None,
            last_kf_to_ip: None,
        }
    }

    /// Opens a B-channel and starts a reader task that forwards what it
    /// reads, tagged with the call generation and H.221 channel index.
    async fn open_b(
        &mut self,
        gen: u64,
        ch: usize,
        b: BChannelId,
    ) -> (Option<P::BTx>, Option<tokio::task::AbortHandle>) {
        match self.isdn.open_b(b).await {
            Ok((mut rx, tx)) => {
                let out = self.b_data_tx.clone();
                let task = tokio::spawn(async move {
                    let mut buf = vec![0u8; 1024];
                    loop {
                        match rx.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if out.send((gen, ch, buf[..n].to_vec())).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
                (Some(tx), Some(task.abort_handle()))
            }
            Err(e) => {
                tracing::error!("cannot open {b:?}: {e}");
                (None, None)
            }
        }
    }

    async fn reject_isdn(&mut self, call: CallId, cause: u8) {
        if let Err(e) = self.isdn.disconnect(call, Cause::new(cause)).await {
            tracing::warn!("ISDN: cannot reject {call}: {e}");
        }
    }

    async fn bind_media(&mut self) -> Option<MediaSockets> {
        match MediaSockets::bind(
            self.cfg.rtp_bind,
            self.cfg.rtp_advertise,
            self.cfg.rtp_ports.clone(),
            true,
        )
        .await
        {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::error!("cannot bind RTP ports: {e}");
                None
            }
        }
    }

    /// The Vision placed a call.
    async fn on_isdn_call(
        &mut self,
        call: CallId,
        session: SessionId,
        called: String,
        b: BChannelId,
    ) {
        if self.call.is_some() {
            tracing::warn!("busy: rejecting {call}");
            self.reject_isdn(call, cv::USER_BUSY).await;
            return;
        }
        let target = self.cfg.dial_target.clone().unwrap_or(called);
        if target.is_empty() {
            self.reject_isdn(call, cv::UNALLOCATED_NUMBER).await;
            return;
        }
        let mut c = self.new_call(Origin::Isdn);
        c.session = Some(session);
        let (tx, reader) = self.open_b(c.gen, 0, b).await;
        c.chans[0] = Some(Chan {
            call,
            b: Some(b),
            tx,
            reader,
            primed: false,
        });
        let Some(sockets) = self.bind_media().await else {
            self.reject_isdn(call, 47).await; // resource unavailable
            return;
        };
        let local = match sockets.local() {
            Ok(l) => l,
            Err(e) => {
                tracing::error!("RTP sockets: {e}");
                self.reject_isdn(call, 47).await;
                return;
            }
        };
        let mcfg = self.cfg.media(c.video.pipeline().ip_codecs());
        let offer = sdp::offer(&mcfg, &local, c.gen, 1);
        c.sockets = Some(sockets);
        c.local = Some(local);
        c.our_sdp = Some(offer.clone());
        c.sip = self.sip.call(&target, Some(offer.to_text())).await;
        tracing::info!("SIP: calling {target} for the Vision");
        if c.sip.is_none() {
            self.reject_isdn(call, 41).await; // temporary failure
            return;
        }
        self.call = Some(c);
        self.publish();
    }

    /// The second B-channel of a call joined from the Vision.
    async fn on_additional_incoming(&mut self, call: CallId, session: SessionId, b: BChannelId) {
        let ours = self
            .call
            .as_ref()
            .is_some_and(|c| c.session == Some(session) && c.chans[1].is_none());
        if !ours {
            self.reject_isdn(call, cv::USER_BUSY).await;
            return;
        }
        let gen = self.call.as_ref().unwrap().gen;
        let (tx, reader) = self.open_b(gen, 1, b).await;
        self.call.as_mut().unwrap().chans[1] = Some(Chan {
            call,
            b: Some(b),
            tx,
            reader,
            primed: false,
        });
        if let Err(e) = self.isdn.connect(call).await {
            tracing::error!("ISDN: cannot answer additional {call}: {e}");
        }
    }

    async fn on_isdn_connected(&mut self, call: CallId, b: BChannelId) {
        let Some(c) = self.call.as_ref() else {
            return;
        };
        let Some(ch) = c
            .chans
            .iter()
            .position(|x| x.as_ref().is_some_and(|x| x.call == call))
        else {
            return;
        };
        let video_caps = c.neg.as_ref().and_then(|n| self.cfg.video_caps(n));
        let gen = c.gen;
        let needs_open = c.chans[ch].as_ref().unwrap().tx.is_none();
        let (tx, reader) = if needs_open {
            self.open_b(gen, ch, b).await
        } else {
            (None, None)
        };
        let max_channels = self.cfg.max_channels;
        let prefs = self.cfg.prefs.clone();
        let trace_bas = self.cfg.trace_bas;
        let add_channel_delay_ms = self.cfg.add_channel_delay_ms;
        let c = self.call.as_mut().unwrap();
        {
            let chan = c.chans[ch].as_mut().unwrap();
            chan.b = Some(b);
            if needs_open {
                chan.tx = tx;
                chan.reader = reader;
            }
        }
        if ch == 0 {
            let role = match c.origin {
                Origin::Isdn => Role::Callee,
                Origin::Sip => Role::Caller,
            };
            let mut h = H242Config::new(role, local_caps(video_caps, max_channels));
            h.prefs = prefs;
            h.max_channels = usize::from(max_channels.clamp(1, 2));
            h.trace_bas = trace_bas;
            h.add_channel_delay_ms = add_channel_delay_ms;
            tracing::info!("H.242: starting as {role:?} with {:?}", h.caps);
            c.link = Some(Link::new(h));
            c.rx_octets = 0;
            c.frames_sent = 0;
            c.last_rx = Instant::now();
            if c.origin == Origin::Sip {
                if let (Some(h), Some(sdp)) = (c.sip, c.answer_sdp.take()) {
                    self.sip.answer(h, sdp);
                    self.start_media().await;
                }
            }
        } else if let Some(link) = c.link.as_mut() {
            link.connect_channel(ch);
        }
        self.publish();
    }

    async fn on_isdn_released(&mut self, call: CallId, cause: Cause) {
        let Some(c) = self.call.as_mut() else {
            return;
        };
        let Some(ch) = c
            .chans
            .iter()
            .position(|x| x.as_ref().is_some_and(|x| x.call == call))
        else {
            return;
        };
        c.chans[ch] = None;
        if ch == 0 {
            if c.sip.is_some() && !c.sip_up && c.origin == Origin::Sip {
                let status = match cause.value {
                    cv::USER_BUSY => 486,
                    cv::NO_ANSWER | cv::NO_USER_RESPONDING => 480,
                    cv::CALL_REJECTED => 603,
                    _ => 503,
                };
                self.sip.reject(c.sip.unwrap(), status);
                c.sip = None;
            }
            self.end_call("initial channel released").await;
        } else if let Some(link) = c.link.as_mut() {
            if link.is_connected(ch) {
                link.disconnect_channel(ch);
            }
        }
        self.publish();
    }

    // ----- SIP ------------------------------------------------------------

    async fn on_sip(&mut self, e: sip::Event) {
        use sip::Event as E;
        match e {
            E::Registered { expires } => tracing::info!("SIP: registered for {expires} s"),
            E::RegistrationFailed { status } => {
                tracing::warn!("SIP: registration failed: {status}")
            }
            E::Unregistered => tracing::info!("SIP: unregistered"),
            E::IncomingCall {
                call,
                from,
                to_user,
                offer,
            } => {
                tracing::info!("SIP: call from {from} to {to_user:?}");
                self.on_sip_call(call, &from, offer).await;
            }
            E::Ringing { call, .. } => {
                if let Some(c) = self.call.as_mut() {
                    if c.sip == Some(call) && c.origin == Origin::Isdn && !c.alerted {
                        c.alerted = true;
                        let isdn_call = c.chans[0].as_ref().map(|x| x.call);
                        if let Some(ic) = isdn_call {
                            if let Err(e) = self.isdn.alerting(ic).await {
                                tracing::warn!("ISDN: alerting: {e}");
                            }
                        }
                    }
                }
            }
            E::Answered { call, sdp } => self.on_sip_answered(call, sdp).await,
            E::CallFailed { call, status } => {
                if self.call.as_ref().and_then(|c| c.sip) == Some(call) {
                    tracing::info!("SIP: call failed with {status}");
                    let c = self.call.as_mut().unwrap();
                    c.sip = None;
                    if let Some(s) = c.session {
                        let _ = self
                            .isdn
                            .disconnect_session(s, Cause::new(cause_for_sip_status(status)))
                            .await;
                    }
                    self.end_call("SIP call failed").await;
                }
            }
            E::Hangup { call, by_remote } => {
                if self.call.as_ref().and_then(|c| c.sip) == Some(call) {
                    tracing::info!("SIP: hangup (by remote: {by_remote})");
                    self.call.as_mut().unwrap().sip = None;
                    self.end_call("SIP hangup").await;
                }
            }
            E::ReInvite { call, offer } => self.on_reinvite(call, offer).await,
            E::RemoteSdp { call, sdp } => {
                // The answer to an offer of ours in a re-INVITE's 200.
                let Some(c) = self.call.as_mut().filter(|c| c.sip == Some(call)) else {
                    return;
                };
                let mcfg = self.cfg.media(c.video.pipeline().ip_codecs());
                match SessionDescription::parse(&sdp).and_then(|a| sdp::accept_answer(&mcfg, &a)) {
                    Ok(neg) => self.renegotiated(neg).await,
                    Err(e) => tracing::warn!("SIP: unusable answer, media goes on as it was: {e}"),
                }
            }
            E::ReInviteRefused { .. } => {} // we send none
            E::VideoUpdateRequested { call } => {
                if self.call.as_ref().and_then(|c| c.sip) == Some(call) {
                    tracing::info!("SIP: picture update requested by SIP INFO");
                    bump(&self.stats, |s| s.keyframe_from_ip_info += 1);
                    self.ip_wants_keyframe();
                }
            }
        }
    }

    /// The far end wants to change the media of the call.
    async fn on_reinvite(&mut self, handle: CallHandle, offer: Option<String>) {
        let Some(c) = self.call.as_mut().filter(|c| c.sip == Some(handle)) else {
            self.sip.reject_reinvite(handle, 488);
            return;
        };
        let (Some(local), Some(last), Some(neg)) = (c.local, c.our_sdp.as_ref(), c.neg.as_ref())
        else {
            self.sip.answer_reinvite(handle, None);
            return;
        };
        let mcfg = self.cfg.media(c.video.pipeline().ip_codecs());
        let Some(offer) = offer else {
            let ours = sdp::offer_again(&mcfg, &local, last);
            self.sip.answer_reinvite(handle, Some(ours.to_text()));
            c.our_sdp = Some(ours);
            return;
        };
        let answer = SessionDescription::parse(&offer)
            .and_then(|o| sdp::answer_again(&o, &mcfg, &local, neg, last));
        match answer {
            Ok((ours, neg)) => {
                self.sip.answer_reinvite(handle, Some(ours.to_text()));
                c.our_sdp = Some(ours);
                self.renegotiated(neg).await;
            }
            Err(e) => {
                tracing::warn!("SIP: refusing a re-INVITE, media goes on as it was: {e}");
                self.sip.reject_reinvite(handle, 488);
            }
        }
    }

    /// Moves a running call's media to what was just agreed.
    async fn renegotiated(&mut self, new: Negotiated) {
        let Some(c) = self.call.as_mut() else {
            return;
        };
        let old = c.neg.replace(new.clone()).unwrap_or_default();
        if old == new {
            tracing::debug!("SIP: re-INVITE changes nothing");
            return;
        }
        tracing::info!("SIP: media changed: {}", describe(&new));
        bump(&self.stats, |s| s.renegotiations += 1);
        if let Some(m) = &c.media {
            m.reconfigure(&new);
        }
        if let Some(ip) = new
            .audio
            .as_ref()
            .and_then(|s| IpAudio::from_codec(s.codec))
        {
            if ip != c.audio.ip_codec() {
                c.audio.change_ip_codec(ip);
                // The marker bit tells the far end's jitter buffer.
                c.audio_started = false;
            }
        }
        let caps = self.cfg.video_caps(&new);
        if caps != self.cfg.video_caps(&old) {
            if let Some(link) = c.link.as_mut() {
                let caps = local_caps(caps, self.cfg.max_channels);
                tracing::info!("H.242: we can now receive {caps:?}");
                link.control_mut().set_capabilities(caps);
            }
        }
        let Some(v) = &new.video else {
            return;
        };
        let format = |s: &Stream| (s.codec, s.fmtp.clone());
        if old.video.as_ref().map(format) != Some(format(v)) {
            c.video.pipeline().negotiated(v.codec, v.fmtp.as_deref());
        }
        // Whoever watches or sends now starts in the middle of the
        // pictures: ask both ends for a full one.
        let place = |s: &Stream| (s.codec, s.remote_rtp, s.wants_media());
        if old.video.as_ref().map(place) != Some(place(v)) {
            let to_isdn = c.tx_video_on;
            self.ip_wants_keyframe();
            if to_isdn {
                self.request_keyframe_from_ip().await;
            }
        }
    }

    /// A SIP call for the Vision.
    async fn on_sip_call(&mut self, handle: CallHandle, from: &str, offer: Option<String>) {
        if self.call.is_some() {
            self.sip.reject(handle, 486);
            return;
        }
        let Some(offer) = offer.and_then(|o| SessionDescription::parse(&o).ok()) else {
            // TODO: offerless INVITE (offer in our 200, answer in ACK).
            self.sip.reject(handle, 488);
            return;
        };
        let mut c = self.new_call(Origin::Sip);
        c.sip = Some(handle);
        let Some(sockets) = self.bind_media().await else {
            self.sip.reject(handle, 503);
            return;
        };
        let Ok(local) = sockets.local() else {
            self.sip.reject(handle, 503);
            return;
        };
        let mcfg = self.cfg.media(c.video.pipeline().ip_codecs());
        let (answer, neg) = match sdp::answer(&offer, &mcfg, &local, c.gen) {
            Ok(x) => x,
            Err(e) => {
                tracing::warn!("SIP: no common codec: {e}");
                self.sip.reject(handle, 488);
                return;
            }
        };
        c.sockets = Some(sockets);
        c.neg = Some(neg);
        c.answer_sdp = Some(answer.to_text());
        c.local = Some(local);
        c.our_sdp = Some(answer);
        let mut params = SetupParams::h320(
            self.cfg.terminal_number.as_deref(),
            user_part(from).as_deref(),
        );
        if self.cfg.setup_hlc {
            params.hlc = Some(Hlc::h221_videotelephony(false));
        }
        match self.isdn.setup(params).await {
            Ok((call, session)) => {
                tracing::info!("ISDN: calling the Vision ({call}, {session})");
                c.session = Some(session);
                c.chans[0] = Some(Chan {
                    call,
                    b: None,
                    tx: None,
                    reader: None,
                    primed: false,
                });
                self.call = Some(c);
                self.publish();
            }
            Err(e) => {
                tracing::warn!("ISDN: cannot call the Vision: {e}");
                self.sip.reject(handle, 503);
            }
        }
    }

    async fn on_sip_answered(&mut self, handle: CallHandle, sdp: Option<String>) {
        let Some(c) = self.call.as_mut() else {
            return;
        };
        if c.sip != Some(handle) {
            return;
        }
        let mcfg = self.cfg.media(c.video.pipeline().ip_codecs());
        let neg = sdp
            .as_deref()
            .ok_or_else(|| sip::sdp::SdpError("answer without SDP".into()))
            .and_then(SessionDescription::parse)
            .and_then(|a| sdp::accept_answer(&mcfg, &a));
        match neg {
            Ok(n) => c.neg = Some(n),
            Err(e) => {
                tracing::warn!("SIP: unusable answer: {e}");
                self.sip.hangup(handle);
                c.sip = None;
                if let Some(s) = c.session {
                    let _ = self.isdn.disconnect_session(s, Cause::new(88)).await;
                }
                self.end_call("unusable SDP answer").await;
                return;
            }
        }
        self.start_media().await;
        let c = self.call.as_mut().unwrap();
        if let Some(ic) = c.chans[0].as_ref().map(|x| x.call) {
            if let Err(e) = self.isdn.connect(ic).await {
                tracing::error!("ISDN: cannot connect {ic}: {e}");
            }
        }
    }

    /// Starts RTP once both SDPs are known.
    async fn start_media(&mut self) {
        let Some(c) = self.call.as_mut() else {
            return;
        };
        let (Some(sockets), Some(neg)) = (c.sockets.take(), c.neg.clone()) else {
            return;
        };
        c.sip_up = true;
        tracing::info!("SIP: media up: {}", describe(&neg));
        let ip = neg
            .audio
            .as_ref()
            .and_then(|s| IpAudio::from_codec(s.codec))
            .unwrap_or(IpAudio::Pcma);
        c.audio = AudioBridge::new(ip);
        if let Some(v) = &neg.video {
            c.video.pipeline().negotiated(v.codec, v.fmtp.as_deref());
        }
        let (media, rx) = sockets.start(&neg, &format!("h320gw@{}", self.cfg.rtp_advertise));
        c.media = Some(media);
        c.media_rx = Some(rx);
    }

    // ----- Media ----------------------------------------------------------

    async fn on_media(&mut self, ev: MediaEvent) {
        let Some(c) = self.call.as_mut() else {
            return;
        };
        match ev {
            MediaEvent::Rtp(Kind::Audio, p) => {
                let pt = c.neg.as_ref().and_then(|n| n.audio.as_ref()).map(|s| s.pt);
                if Some(p.payload_type) == pt {
                    c.audio.ip_rx(&p.payload);
                }
            }
            MediaEvent::Rtp(Kind::Video, p) => {
                // Dropped video needs a fresh intra picture: from our own
                // encoder if the pipeline has one, else from the SIP side.
                if c.tx_video_on && c.video.ip_rx(&p) && c.video.pipeline().isdn_wants_keyframe() {
                    self.request_keyframe_from_ip().await;
                }
            }
            MediaEvent::KeyframeRequested { fir } => {
                tracing::info!(
                    "RTCP: picture update requested ({})",
                    if fir { "FIR" } else { "PLI" }
                );
                bump(&self.stats, |s| s.keyframe_from_ip_rtcp += 1);
                self.ip_wants_keyframe();
            }
            MediaEvent::Rtcp(..) => {}
        }
    }

    /// The SIP side wants a full picture: ask the Vision with H.230 VCU.
    fn ip_wants_keyframe(&mut self) {
        let Some(c) = self.call.as_mut() else {
            return;
        };
        if !c.video.pipeline().ip_wants_keyframe() {
            return;
        }
        let now = Instant::now();
        if c.last_vcu_to_isdn
            .is_some_and(|t| now - t < FAST_UPDATE_HOLDOFF)
        {
            return;
        }
        let Some(link) = c.link.as_mut() else {
            return;
        };
        c.last_vcu_to_isdn = Some(now);
        link.control_mut().send_ci(ControlIndication::Vcu);
        tracing::info!("H.230: fast update (VCU) sent to the Vision");
        bump(&self.stats, |s| s.vcu_to_isdn += 1);
    }

    /// Asks the SIP side for a full picture.
    async fn request_keyframe_from_ip(&mut self) {
        let via = self.cfg.fast_update_to_ip;
        let Some(c) = self.call.as_mut() else {
            return;
        };
        let now = Instant::now();
        if c.last_kf_to_ip
            .is_some_and(|t| now - t < FAST_UPDATE_HOLDOFF)
        {
            return;
        }
        let (Some(media), Some(h)) = (c.media.as_ref(), c.sip) else {
            return;
        };
        c.last_kf_to_ip = Some(now);
        if matches!(via, FastUpdateVia::Rtcp | FastUpdateVia::Both) {
            media.request_keyframe().await;
        }
        if matches!(via, FastUpdateVia::Info | FastUpdateVia::Both) {
            self.sip.request_video_update(h);
        }
        tracing::info!("picture update requested from the SIP side ({via:?})");
        bump(&self.stats, |s| s.keyframe_to_ip += 1);
    }

    // ----- H.221 ----------------------------------------------------------

    async fn on_b_data(&mut self, gen: u64, ch: usize, data: &[u8]) {
        let Some(c) = self.call.as_mut() else {
            return;
        };
        if c.gen != gen {
            return;
        }
        let Some(link) = c.link.as_mut() else {
            return;
        };
        if !link.is_connected(ch) {
            return;
        }
        if let Some(n) = c.dbg_rx.get_mut(ch) {
            let before = *n / 8000;
            *n += data.len() as u64;
            if *n / 8000 != before {
                let sample: String = data.iter().take(24).map(|b| format!("{b:02x}")).collect();
                tracing::debug!("B rx ch{ch}: {} octets so far, sample {sample}", *n);
            }
        }
        if let Some(dir) = std::env::var_os("H320_RAW_DUMP") {
            // Debug: the raw received octets of each channel, per call.
            use std::io::Write;
            let path = std::path::Path::new(&dir).join(format!("call{}-ch{ch}.raw", c.gen));
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = f.write_all(data);
            }
        }
        link.push_rx(ch, data);
        if ch == 0 {
            c.rx_octets += data.len() as u64;
            c.last_rx = Instant::now();
        }
        self.after_link_input().await;
        // Receive clock: one frame out per 80 octets in.
        loop {
            let c = self.call.as_ref().unwrap();
            if c.rx_octets < (c.frames_sent + 1) * OCTETS_PER_FRAME as u64 {
                break;
            }
            self.send_frame().await;
            if self.call.as_ref().is_none_or(|x| x.gen != gen) {
                return;
            }
        }
    }

    async fn on_tick(&mut self) {
        let run = self
            .call
            .as_ref()
            .is_some_and(|c| c.link.is_some() && c.last_rx.elapsed() > RX_CLOCK_TIMEOUT);
        if run {
            bump(&self.stats, |s| s.frames_timer_clocked += 1);
            let c = self.call.as_mut().unwrap();
            // Keep the receive clock in step so it takes over smoothly.
            c.rx_octets = (c.frames_sent + 1) * OCTETS_PER_FRAME as u64;
            self.send_frame().await;
        }
        self.publish();
    }

    /// Sends the next 10 ms of frames on every connected channel.
    async fn send_frame(&mut self) {
        let Some(c) = self.call.as_mut() else {
            return;
        };
        let (packets, keyframe) = c.video.poll();
        if let Some(media) = &c.media {
            for p in packets {
                let _ = media.send_video(p.timestamp, p.marker, p.payload).await;
            }
        }
        if keyframe && c.tx_video_on {
            self.request_keyframe_from_ip().await;
        }
        let Some(c) = self.call.as_mut() else {
            return;
        };
        let Some(link) = c.link.as_mut() else {
            return;
        };
        let mode = link.control().tx_mode();
        let audio = c.audio.isdn_tx(mode.audio);
        let frames = link.tx_frames(&audio, &mut c.video.line_bits());
        c.frames_sent += 1;
        for (ch, f) in frames.into_iter().enumerate() {
            let (Some(f), Some(Some(chan))) = (f, c.chans.get_mut(ch)) else {
                continue;
            };
            if let Some(tx) = chan.tx.as_mut() {
                // Frames go out one per frame received, so with nothing
                // queued ahead any scheduling hiccup underruns the
                // transmitter, which sends idle and shifts the Vision's
                // frame alignment (seen on hardware as its A bit flicking
                // on every few seconds). Lead the first frame with a
                // cushion of idle. Not at open: the initial B-channel is
                // opened before the call connects, and a cushion sent then
                // has drained by the time frames start.
                if !chan.primed {
                    chan.primed = true;
                    if let Err(e) = tx.write(&[0xFF; TX_CUSHION_OCTETS]).await {
                        tracing::warn!("B-channel {ch}: cannot prefill: {e}");
                    }
                }
                if let Err(e) = tx.write(&f).await {
                    tracing::warn!("B-channel {ch} write failed: {e}");
                }
            }
        }
        self.after_link_input().await;
    }

    /// Handles H.242 events and received media after the link has run.
    async fn after_link_input(&mut self) {
        loop {
            let Some(c) = self.call.as_mut() else {
                return;
            };
            let Some(link) = c.link.as_mut() else {
                return;
            };
            let Some(ev) = link.poll_event() else {
                break;
            };
            self.on_h242(ev).await;
        }
        self.pump_media().await;
    }

    async fn on_h242(&mut self, ev: H242Event) {
        let Some(c) = self.call.as_mut() else {
            return;
        };
        match ev {
            H242Event::RemoteCapabilities(caps) => {
                tracing::info!("H.242: the Vision can receive {caps:?}");
                bump(&self.stats, |s| s.remote_caps = Some(caps));
            }
            H242Event::CapabilityExchangeComplete => {
                tracing::info!("H.242: capability exchange complete")
            }
            H242Event::TxMode(m) => {
                tracing::info!("H.242: transmitting {m:?}");
                c.video.set_isdn_video_rate(m.video_rate());
                let video = m.video == VideoMode::H261;
                if video && !c.tx_video_on {
                    c.tx_video_on = true;
                    // Start the Vision's picture with an intra frame.
                    self.request_keyframe_from_ip().await;
                } else if !video {
                    c.tx_video_on = false;
                }
            }
            H242Event::RxMode(m) => tracing::info!("H.242: the Vision transmits {m:?}"),
            H242Event::ControlIndication(ci) => {
                tracing::info!("H.230: {ci:?} from the Vision");
                if ci == ControlIndication::Vcu {
                    bump(&self.stats, |s| s.vcu_from_isdn += 1);
                    if c.video.pipeline().isdn_wants_keyframe() {
                        self.request_keyframe_from_ip().await;
                    }
                }
            }
            H242Event::RequestChannel(ch) => {
                let Some(session) = c.session else {
                    return;
                };
                if c.chans.get(ch).is_some_and(|x| x.is_some()) {
                    return;
                }
                tracing::info!("H.242: adding B-channel {ch}");
                match self.isdn.setup_additional(session).await {
                    Ok(call) => {
                        self.call.as_mut().unwrap().chans[ch] = Some(Chan {
                            call,
                            b: None,
                            tx: None,
                            reader: None,
                            primed: false,
                        })
                    }
                    Err(e) => tracing::warn!("ISDN: cannot add a channel: {e}"),
                }
            }
            H242Event::DropChannel(ch) => {
                if let Some(chan) = c.chans.get_mut(ch).and_then(|x| x.take()) {
                    tracing::info!("H.242: dropping B-channel {ch}");
                    let _ = self
                        .isdn
                        .disconnect(chan.call, Cause::new(cv::NORMAL_CLEARING))
                        .await;
                }
            }
            H242Event::ChannelNumber { ch, number } => {
                tracing::info!("H.221: the Vision numbered channel {ch} as {number}")
            }
            H242Event::Fault(f) => tracing::warn!("H.242: {f:?}"),
            H242Event::Multiframe { ch, info } => tracing::debug!(
                "H.221 ch{ch} multiframe: N {} N5 {} L {} TEA {}",
                info.number,
                info.numbering_active,
                info.channel,
                info.tea
            ),
            H242Event::ChannelStatus { ch, status } => tracing::info!(
                "H.221 ch{ch}: frame {} multiframe {} remote alarm {}",
                status.frame_aligned,
                status.multiframe_aligned,
                status.remote_alarm
            ),
            H242Event::Bas { ch, dir, code } => {
                tracing::debug!(
                    "BAS {dir:?} ch{ch}: {:03b} {:2} ({:?})",
                    code.0 >> 5,
                    code.value(),
                    code.attribute()
                )
            }
        }
    }

    /// Moves demultiplexed media to the bridges and on to RTP.
    async fn pump_media(&mut self) {
        let Some(c) = self.call.as_mut() else {
            return;
        };
        let Some(link) = c.link.as_mut() else {
            return;
        };
        let mut video_out: Vec<VideoPacket> = Vec::new();
        while let Some(m) = link.poll_media() {
            if m.settled {
                c.audio.isdn_rx(m.mode.audio, &m.audio);
            } else {
                c.audio.isdn_rx_unsettled();
            }
            if m.mode.video == VideoMode::H261 {
                c.rx_video_on = true;
                video_out.extend(c.video.isdn_rx(&m.video));
            } else if c.rx_video_on {
                c.rx_video_on = false;
                video_out.extend(c.video.isdn_video_stopped());
            }
        }
        let Some(media) = c.media.as_ref() else {
            return;
        };
        while let Some(p) = c.audio.pop_rtp() {
            let marker = !c.audio_started;
            c.audio_started = true;
            let _ = media.send_audio(c.audio_ts, marker, p).await;
            c.audio_ts = c.audio_ts.wrapping_add(TS_PER_PACKET);
        }
        for p in video_out {
            let _ = media.send_video(p.timestamp, p.marker, p.payload).await;
        }
    }

    /// Hangs up whatever is left of the call on both sides.
    async fn end_call(&mut self, why: &str) {
        let Some(mut c) = self.call.take() else {
            return;
        };
        tracing::info!("call ended: {why}");
        if let Some(h) = c.sip.take() {
            if c.sip_up {
                self.sip.hangup(h);
            } else if c.origin == Origin::Isdn {
                self.sip.hangup(h); // CANCEL
            } else {
                self.sip.reject(h, 480);
            }
        }
        if let Some(m) = c.media.take() {
            m.close().await;
        }
        if let Some(s) = c.session {
            if c.chans.iter().any(|x| x.is_some()) {
                let _ = self
                    .isdn
                    .disconnect_session(s, Cause::new(cv::NORMAL_CLEARING))
                    .await;
            }
        }
        {
            let mut st = self.stats.lock().unwrap();
            st.calls_ended += 1;
            st.active = false;
            st.audio = c.audio.stats;
            st.video = c.video.stats;
            st.frames_sent = c.frames_sent;
        }
    }
}
