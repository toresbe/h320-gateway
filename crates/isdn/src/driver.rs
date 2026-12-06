//! Tokio task that runs [`Network`] over an [`IsdnPort`].
//!
//! ```no_run
//! # async fn demo() -> std::io::Result<()> {
//! use isdn::{driver, dss1, mock};
//! let (port, _line) = mock::line();
//! let (drv, handle, mut notices) = driver::Driver::new(port, dss1::Config::default());
//! tokio::spawn(drv.run());
//! while let Some(n) = notices.recv().await {
//!     if let driver::Notice::Call(dss1::Event::IncomingCall { call, bchannel, .. }) = n {
//!         let (_rx, _tx) = handle.open_b(bchannel).await.unwrap();
//!         handle.connect(call).await.unwrap();
//!     }
//! }
//! # Ok(()) }
//! ```

use std::fmt;
use std::io;

use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant as TokioInstant;

use crate::dss1::{Action, CallId, CommandError, Config, Event, Network, SessionId, SetupParams};
use crate::port::{BChannelId, Ces, DEvent, IsdnPort};
use crate::q931::Cause;

/// What the driver reports to the call controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    Call(Event),
    PhysicalUp,
    PhysicalDown,
    LinkUp { ces: Ces, tei: Option<u8> },
    LinkDown { ces: Ces },
}

/// Why a [`Handle`] call failed.
#[derive(Debug)]
pub enum DriverError {
    Command(CommandError),
    Io(io::Error),
    /// The driver task has stopped.
    Stopped,
}

impl fmt::Display for DriverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DriverError::Command(e) => e.fmt(f),
            DriverError::Io(e) => e.fmt(f),
            DriverError::Stopped => write!(f, "ISDN driver stopped"),
        }
    }
}

impl std::error::Error for DriverError {}

impl From<CommandError> for DriverError {
    fn from(e: CommandError) -> Self {
        DriverError::Command(e)
    }
}

type Reply<T> = oneshot::Sender<Result<T, CommandError>>;
type BPair<P> = (<P as IsdnPort>::BRx, <P as IsdnPort>::BTx);

enum Command<P: IsdnPort> {
    Setup(SetupParams, Reply<(CallId, SessionId)>),
    SetupAdditional(SessionId, Reply<CallId>),
    Alerting(CallId, Reply<()>),
    Connect(CallId, Reply<()>),
    Disconnect(CallId, Cause, Reply<()>),
    DisconnectSession(SessionId, Cause, Reply<()>),
    OpenB(BChannelId, oneshot::Sender<io::Result<BPair<P>>>),
}

/// Owns the port and the DSS1 state machine. Run it with
/// [`Driver::run`], usually in its own task.
pub struct Driver<P: IsdnPort> {
    port: P,
    net: Network,
    cmds: mpsc::UnboundedReceiver<Command<P>>,
    notices: mpsc::UnboundedSender<Notice>,
}

/// Cloneable handle for issuing call-control commands.
pub struct Handle<P: IsdnPort> {
    tx: mpsc::UnboundedSender<Command<P>>,
}

impl<P: IsdnPort> Clone for Handle<P> {
    fn clone(&self) -> Self {
        Handle {
            tx: self.tx.clone(),
        }
    }
}

fn now() -> std::time::Instant {
    // Through Tokio's clock so paused-time tests work.
    TokioInstant::now().into_std()
}

impl<P: IsdnPort> Driver<P> {
    pub fn new(port: P, cfg: Config) -> (Self, Handle<P>, mpsc::UnboundedReceiver<Notice>) {
        let (tx, cmds) = mpsc::unbounded_channel();
        let (ntx, nrx) = mpsc::unbounded_channel();
        (
            Driver {
                port,
                net: Network::new(cfg),
                cmds,
                notices: ntx,
            },
            Handle { tx },
            nrx,
        )
    }

    /// Run until every [`Handle`] is dropped or the port fails.
    pub async fn run(mut self) -> io::Result<()> {
        loop {
            self.flush().await?;
            let deadline = self.net.next_timeout().map(TokioInstant::from_std);
            let Driver {
                port, net, cmds, ..
            } = &mut self;
            tokio::select! {
                ev = port.recv_event() => {
                    let ev = ev?;
                    self.on_port_event(ev);
                }
                cmd = cmds.recv() => match cmd {
                    Some(cmd) => self.on_command(cmd).await,
                    None => return Ok(()),
                },
                _ = tokio::time::sleep_until(deadline.unwrap_or_else(TokioInstant::now)), if deadline.is_some() => {
                    net.handle_timeout(now());
                }
            }
        }
    }

    async fn flush(&mut self) -> io::Result<()> {
        while let Some(a) = self.net.poll_action() {
            match a {
                Action::Send { dest, msg } => self.port.send_l3(dest, &msg.encode()).await?,
                Action::Event(e) => self.notify(Notice::Call(e)),
            }
        }
        Ok(())
    }

    fn notify(&self, n: Notice) {
        // A controller that stopped listening is not our problem.
        let _ = self.notices.send(n);
    }

    fn on_port_event(&mut self, ev: DEvent) {
        let t = now();
        match ev {
            DEvent::Data { ces, data } | DEvent::UnitData { ces, data } => {
                self.net.handle_frame(t, ces, &data)
            }
            DEvent::LinkUp { ces, tei } => {
                self.net.link_up(ces);
                self.notify(Notice::LinkUp { ces, tei });
            }
            DEvent::LinkDown { ces } => {
                self.net.link_down(t, ces);
                self.notify(Notice::LinkDown { ces });
            }
            DEvent::PhysicalUp => self.notify(Notice::PhysicalUp),
            DEvent::PhysicalDown => {
                self.net.physical_down(t);
                self.notify(Notice::PhysicalDown);
            }
        }
    }

    async fn on_command(&mut self, cmd: Command<P>) {
        let t = now();
        let net = &mut self.net;
        match cmd {
            Command::Setup(p, r) => drop(r.send(net.setup(t, p))),
            Command::SetupAdditional(s, r) => drop(r.send(net.setup_additional(t, s))),
            Command::Alerting(c, r) => drop(r.send(net.alerting(c))),
            Command::Connect(c, r) => drop(r.send(net.connect(c))),
            Command::Disconnect(c, cause, r) => drop(r.send(net.disconnect(t, c, cause))),
            Command::DisconnectSession(s, cause, r) => {
                drop(r.send(net.disconnect_session(t, s, cause)))
            }
            Command::OpenB(b, r) => drop(r.send(self.port.open_b(b).await)),
        }
    }
}

impl<P: IsdnPort> Handle<P> {
    async fn call<T>(&self, make: impl FnOnce(Reply<T>) -> Command<P>) -> Result<T, DriverError> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(make(tx)).map_err(|_| DriverError::Stopped)?;
        Ok(rx.await.map_err(|_| DriverError::Stopped)??)
    }

    /// Call the terminal. Starts a new session.
    pub async fn setup(&self, p: SetupParams) -> Result<(CallId, SessionId), DriverError> {
        self.call(|r| Command::Setup(p, r)).await
    }

    /// Add the second channel to a session.
    pub async fn setup_additional(&self, s: SessionId) -> Result<CallId, DriverError> {
        self.call(|r| Command::SetupAdditional(s, r)).await
    }

    pub async fn alerting(&self, c: CallId) -> Result<(), DriverError> {
        self.call(|r| Command::Alerting(c, r)).await
    }

    /// Answer a call from the terminal.
    pub async fn connect(&self, c: CallId) -> Result<(), DriverError> {
        self.call(|r| Command::Connect(c, r)).await
    }

    pub async fn disconnect(&self, c: CallId, cause: Cause) -> Result<(), DriverError> {
        self.call(|r| Command::Disconnect(c, cause, r)).await
    }

    pub async fn disconnect_session(&self, s: SessionId, cause: Cause) -> Result<(), DriverError> {
        self.call(|r| Command::DisconnectSession(s, cause, r)).await
    }

    /// Open a B-channel's data path. Open it before answering or as soon
    /// as [`Event::Connected`] arrives, so no H.221 frames are missed.
    pub async fn open_b(&self, b: BChannelId) -> Result<BPair<P>, DriverError> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Command::OpenB(b, tx))
            .map_err(|_| DriverError::Stopped)?;
        rx.await
            .map_err(|_| DriverError::Stopped)?
            .map_err(DriverError::Io)
    }
}
