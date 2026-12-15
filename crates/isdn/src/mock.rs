//! In-process backend for tests: a port whose far side is a
//! [`MockLine`] that test code (or a simulated terminal) drives.
//!
//! There is no layer 2: frames pass through whole, link status changes
//! only when the test says so, and B-channels are unbounded queues with no
//! 8 kHz pacing.

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;

use crate::port::{BChannelId, BChannelRx, BChannelTx, Ces, DEvent, IsdnPort, L2Dest};

type Chunk = Vec<u8>;

/// Both ends of one B-channel, created on first use by either side.
#[derive(Default)]
pub(crate) struct BPipes {
    /// Network to terminal: (sender for the port, receiver for the line).
    to_line: Option<(
        mpsc::UnboundedSender<Chunk>,
        Option<mpsc::UnboundedReceiver<Chunk>>,
    )>,
    /// Terminal to network.
    to_port: Option<(
        mpsc::UnboundedSender<Chunk>,
        Option<mpsc::UnboundedReceiver<Chunk>>,
    )>,
}

impl BPipes {
    fn ensure(&mut self) {
        if self.to_line.is_none() {
            let (t, r) = mpsc::unbounded_channel();
            self.to_line = Some((t, Some(r)));
        }
        if self.to_port.is_none() {
            let (t, r) = mpsc::unbounded_channel();
            self.to_port = Some((t, Some(r)));
        }
    }
}

pub(crate) type SharedB = Arc<Mutex<[BPipes; 2]>>;

/// The gateway's side of a mock line.
pub struct MockPort {
    events: mpsc::UnboundedReceiver<DEvent>,
    frames: mpsc::UnboundedSender<(L2Dest, Vec<u8>)>,
    b: SharedB,
}

/// The terminal's side of a mock line.
pub struct MockLine {
    events: mpsc::UnboundedSender<DEvent>,
    frames: mpsc::UnboundedReceiver<(L2Dest, Vec<u8>)>,
    b: SharedB,
}

/// Create a connected port and line.
pub fn line() -> (MockPort, MockLine) {
    let (etx, erx) = mpsc::unbounded_channel();
    let (ftx, frx) = mpsc::unbounded_channel();
    let b: SharedB = Arc::default();
    (
        MockPort {
            events: erx,
            frames: ftx,
            b: b.clone(),
        },
        MockLine {
            events: etx,
            frames: frx,
            b,
        },
    )
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "mock line closed")
}

impl IsdnPort for MockPort {
    type BRx = MockBRx;
    type BTx = MockBTx;

    async fn send_l3(&mut self, dest: L2Dest, frame: &[u8]) -> io::Result<()> {
        self.frames
            .send((dest, frame.to_vec()))
            .map_err(|_| closed())
    }

    async fn recv_event(&mut self) -> io::Result<DEvent> {
        self.events.recv().await.ok_or_else(closed)
    }

    async fn open_b(&mut self, ch: BChannelId) -> io::Result<(MockBRx, MockBTx)> {
        Ok(port_ends(&self.b, ch))
    }
}

impl MockLine {
    /// Report a terminal's data link as established.
    pub fn link_up(&self, ces: Ces) {
        let _ = self.events.send(DEvent::LinkUp { ces, tei: None });
    }

    pub fn link_down(&self, ces: Ces) {
        let _ = self.events.send(DEvent::LinkDown { ces });
    }

    pub fn physical(&self, up: bool) {
        let _ = self.events.send(if up {
            DEvent::PhysicalUp
        } else {
            DEvent::PhysicalDown
        });
    }

    /// Send a layer-3 frame from the terminal in an I-frame.
    pub fn send(&self, ces: Ces, frame: Vec<u8>) {
        let _ = self.events.send(DEvent::Data { ces, data: frame });
    }

    /// Wait for the next frame the gateway sends.
    pub async fn recv(&mut self) -> Option<(L2Dest, Vec<u8>)> {
        self.frames.recv().await
    }

    /// A frame the gateway has already sent, if any.
    pub fn try_recv(&mut self) -> Option<(L2Dest, Vec<u8>)> {
        self.frames.try_recv().ok()
    }

    /// The terminal's ends of a B-channel. Each half can be taken once.
    pub fn b_channel(&self, ch: BChannelId) -> io::Result<(MockBRx, MockBTx)> {
        line_ends(&self.b, ch)
    }
}

/// The port's ends of a B-channel. Reopening (a new call on the same
/// channel) starts fresh pipes; the line must take its ends again.
pub(crate) fn port_ends(b: &SharedB, ch: BChannelId) -> (MockBRx, MockBTx) {
    let mut b = b.lock().unwrap();
    let p = &mut b[ch.index()];
    if p.to_port.as_ref().is_some_and(|(_, r)| r.is_none()) {
        *p = BPipes::default();
    }
    p.ensure();
    let rx = p.to_port.as_mut().unwrap().1.take().unwrap();
    let tx = p.to_line.as_ref().unwrap().0.clone();
    (MockBRx::new(rx), MockBTx(tx))
}

/// The line's ends of a B-channel. Each half can be taken once.
pub(crate) fn line_ends(b: &SharedB, ch: BChannelId) -> io::Result<(MockBRx, MockBTx)> {
    let mut b = b.lock().unwrap();
    let p = &mut b[ch.index()];
    p.ensure();
    let rx =
        p.to_line.as_mut().unwrap().1.take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::AddrInUse, format!("{ch:?} already taken"))
        })?;
    let tx = p.to_port.as_ref().unwrap().0.clone();
    Ok((MockBRx::new(rx), MockBTx(tx)))
}

/// Receive half of a mock B-channel.
pub struct MockBRx {
    rx: mpsc::UnboundedReceiver<Chunk>,
    pending: VecDeque<u8>,
}

impl MockBRx {
    fn new(rx: mpsc::UnboundedReceiver<Chunk>) -> Self {
        MockBRx {
            rx,
            pending: VecDeque::new(),
        }
    }
}

impl BChannelRx for MockBRx {
    async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pending.is_empty() {
            match self.rx.recv().await {
                Some(c) => self.pending.extend(c),
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.pending.len());
        for (d, s) in buf.iter_mut().zip(self.pending.drain(..n)) {
            *d = s;
        }
        Ok(n)
    }
}

/// Transmit half of a mock B-channel.
pub struct MockBTx(mpsc::UnboundedSender<Chunk>);

impl BChannelTx for MockBTx {
    async fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.0.send(data.to_vec()).map_err(|_| closed())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frames_and_b_channels_pass_both_ways() {
        let (mut port, mut line) = line();
        line.link_up(4);
        line.send(4, vec![8, 1, 1, 5]);
        assert_eq!(
            port.recv_event().await.unwrap(),
            DEvent::LinkUp { ces: 4, tei: None }
        );
        assert_eq!(
            port.recv_event().await.unwrap(),
            DEvent::Data {
                ces: 4,
                data: vec![8, 1, 1, 5]
            }
        );
        port.send_l3(L2Dest::Broadcast, &[1, 2]).await.unwrap();
        assert_eq!(line.recv().await, Some((L2Dest::Broadcast, vec![1, 2])));

        let (mut prx, mut ptx) = port.open_b(BChannelId::B2).await.unwrap();
        let (mut lrx, mut ltx) = line.b_channel(BChannelId::B2).unwrap();
        ptx.write(b"hello").await.unwrap();
        let mut buf = [0u8; 3];
        assert_eq!(lrx.read(&mut buf).await.unwrap(), 3);
        assert_eq!(&buf, b"hel");
        assert_eq!(lrx.read(&mut buf).await.unwrap(), 2);
        ltx.write(b"back").await.unwrap();
        let mut buf = [0u8; 8];
        assert_eq!(prx.read(&mut buf).await.unwrap(), 4);
        assert!(line.b_channel(BChannelId::B2).is_err());
        // A new call on the channel gets fresh pipes.
        drop((prx, ptx));
        let (_prx, mut ptx) = port.open_b(BChannelId::B2).await.unwrap();
        let (mut lrx, _ltx) = line.b_channel(BChannelId::B2).unwrap();
        ptx.write(b"x").await.unwrap();
        assert_eq!(lrx.read(&mut buf).await.unwrap(), 1);
    }
}
