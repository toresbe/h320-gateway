//! The SIP user agent on a Tokio UDP socket.
//!
//! [`Endpoint::start`] spawns a task that owns the socket and the
//! [`UserAgent`]. Commands go in through the [`Endpoint`] handle; UA events
//! come out of the returned channel.

use std::io;
use std::net::SocketAddr;
use std::time::Instant;

use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};

use crate::ua::{CallHandle, Event, UaConfig, UserAgent};

pub type EndpointEvent = Event;

enum Command {
    Register,
    Unregister,
    Call {
        target: String,
        sdp: Option<String>,
        reply: oneshot::Sender<CallHandle>,
    },
    Ringing(CallHandle),
    Answer(CallHandle, String),
    Reject(CallHandle, u16),
    Hangup(CallHandle),
    VideoUpdate(CallHandle),
    Reinvite(CallHandle, String),
    AnswerReinvite(CallHandle, Option<String>),
    RejectReinvite(CallHandle, u16),
}

/// Handle to a running SIP endpoint. Cheap to clone.
#[derive(Clone)]
pub struct Endpoint {
    cmd: mpsc::UnboundedSender<Command>,
    local: SocketAddr,
}

impl Endpoint {
    /// Bind `bind` and start the UA. `cfg.local` is what goes in Via and
    /// Contact; if its port is 0 the bound port is used.
    pub async fn start(
        mut cfg: UaConfig,
        bind: SocketAddr,
    ) -> io::Result<(Endpoint, mpsc::UnboundedReceiver<Event>)> {
        let sock = UdpSocket::bind(bind).await?;
        let bound = sock.local_addr()?;
        if cfg.local.port() == 0 {
            cfg.local.set_port(bound.port());
        }
        if cfg.local.ip().is_unspecified() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "UaConfig::local must be a reachable address, not 0.0.0.0",
            ));
        }
        let local = cfg.local;
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        tokio::spawn(run(UserAgent::new(cfg), sock, cmd_rx, ev_tx));
        Ok((Endpoint { cmd: cmd_tx, local }, ev_rx))
    }

    /// The address advertised in Contact.
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    fn send(&self, c: Command) {
        let _ = self.cmd.send(c);
    }

    pub fn register(&self) {
        self.send(Command::Register)
    }

    pub fn unregister(&self) {
        self.send(Command::Unregister)
    }

    pub async fn call(&self, target: &str, sdp: Option<String>) -> Option<CallHandle> {
        let (reply, rx) = oneshot::channel();
        self.send(Command::Call {
            target: target.to_string(),
            sdp,
            reply,
        });
        rx.await.ok()
    }

    pub fn ringing(&self, call: CallHandle) {
        self.send(Command::Ringing(call))
    }

    pub fn answer(&self, call: CallHandle, sdp: String) {
        self.send(Command::Answer(call, sdp))
    }

    pub fn reject(&self, call: CallHandle, code: u16) {
        self.send(Command::Reject(call, code))
    }

    pub fn hangup(&self, call: CallHandle) {
        self.send(Command::Hangup(call))
    }

    /// Ask the far end for a full picture over SIP INFO.
    pub fn request_video_update(&self, call: CallHandle) {
        self.send(Command::VideoUpdate(call))
    }

    /// Offer new SDP during a call; see [`UserAgent::reinvite`].
    pub fn reinvite(&self, call: CallHandle, sdp: String) {
        self.send(Command::Reinvite(call, sdp))
    }

    /// Accept a re-INVITE ([`Event::ReInvite`]) with new SDP, or with the
    /// SDP the call already has when `sdp` is `None`.
    pub fn answer_reinvite(&self, call: CallHandle, sdp: Option<String>) {
        self.send(Command::AnswerReinvite(call, sdp))
    }

    /// Refuse a re-INVITE. The call goes on as it was.
    pub fn reject_reinvite(&self, call: CallHandle, code: u16) {
        self.send(Command::RejectReinvite(call, code))
    }
}

async fn run(
    mut ua: UserAgent,
    sock: UdpSocket,
    mut cmds: mpsc::UnboundedReceiver<Command>,
    events: mpsc::UnboundedSender<Event>,
) {
    let mut buf = vec![0u8; 65536];
    loop {
        let deadline = ua.poll_timeout();
        let sleep = async {
            match deadline {
                Some(d) => tokio::time::sleep_until(d.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            r = sock.recv_from(&mut buf) => match r {
                Ok((n, from)) => {
                    tracing::trace!("SIP from {from}:\n{}", String::from_utf8_lossy(&buf[..n]));
                    ua.handle_datagram(Instant::now(), from, &buf[..n]);
                }
                // ICMP port unreachable shows up as an error on Linux.
                Err(e) => tracing::debug!("SIP recv error: {e}"),
            },
            c = cmds.recv() => {
                let now = Instant::now();
                match c {
                    None => {
                        // Every handle dropped: unregister and stop.
                        if ua.is_registered() {
                            ua.unregister(now);
                            flush(&mut ua, &sock, &events).await;
                        }
                        return;
                    }
                    Some(Command::Register) => ua.register(now),
                    Some(Command::Unregister) => ua.unregister(now),
                    Some(Command::Call { target, sdp, reply }) => {
                        let _ = reply.send(ua.call(now, &target, sdp));
                    }
                    Some(Command::Ringing(c)) => ua.ringing(c),
                    Some(Command::Answer(c, sdp)) => ua.answer(now, c, sdp),
                    Some(Command::Reject(c, code)) => ua.reject(c, code),
                    Some(Command::Hangup(c)) => ua.hangup(now, c),
                    Some(Command::VideoUpdate(c)) => ua.request_video_update(now, c),
                    Some(Command::Reinvite(c, sdp)) => ua.reinvite(now, c, sdp),
                    Some(Command::AnswerReinvite(c, sdp)) => ua.answer_reinvite(now, c, sdp),
                    Some(Command::RejectReinvite(c, code)) => ua.reject_reinvite(c, code),
                }
            }
            _ = sleep => ua.handle_timeout(Instant::now()),
        }
        flush(&mut ua, &sock, &events).await;
    }
}

async fn flush(ua: &mut UserAgent, sock: &UdpSocket, events: &mpsc::UnboundedSender<Event>) {
    while let Some(t) = ua.poll_transmit() {
        tracing::trace!("SIP to {}:\n{}", t.dest, String::from_utf8_lossy(&t.data));
        if let Err(e) = sock.send_to(&t.data, t.dest).await {
            tracing::warn!("SIP send to {} failed: {e}", t.dest);
        }
    }
    while let Some(e) = ua.poll_event() {
        tracing::debug!("UA event: {e:?}");
        let _ = events.send(e);
    }
}
