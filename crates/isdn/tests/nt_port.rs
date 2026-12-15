//! Full-stack tests without hardware: DSS1 call control over the driver,
//! over [`NtPort`] (layer 1 activation and LAPD), over a simulated chip.
//! The test plays the terminal at the LAPD level, frame by frame, the way
//! a Vision 600 does on the S bus.

use std::time::Duration;

use isdn::chip::sim::{self, SimTerminal};
use isdn::chip::{L1Command, NtState};
use isdn::driver::{Driver, Notice};
use isdn::dss1::{self, Event, SetupParams};
use isdn::lapd::frame::{Control, Cr, Frame, SKind, Side, UKind};
use isdn::nt::{NtConfig, NtPort};
use isdn::port::{BChannelRx, BChannelTx};
use isdn::q931::{
    BearerCapability, CallRef, ChannelId, Ie, Message, MessageType as MT, PartyNumber,
};
use tokio::sync::mpsc::UnboundedReceiver;

/// A terminal's layer 2, just enough to place and answer calls.
struct Te {
    bus: SimTerminal,
    tei: u8,
    vs: u8,
    vr: u8,
}

enum L3 {
    Link(Message),
    Broadcast(Message),
}

impl Te {
    async fn frame(&mut self) -> Frame {
        let raw = tokio::time::timeout(Duration::from_secs(60), self.bus.recv_d())
            .await
            .expect("no frame from the network")
            .expect("bus closed");
        Frame::decode(&raw, Side::Network).unwrap()
    }

    fn send(&self, f: Frame) {
        self.bus.send_d(f.encode(Side::User));
    }

    async fn get_tei(&mut self) {
        self.send(
            Frame::new(
                63,
                127,
                Cr::Command,
                Control::U {
                    kind: UKind::Ui,
                    pf: false,
                },
            )
            .with_info(&[0x0f, 0x42, 0x42, 1, 0xff]),
        );
        let f = self.frame().await;
        assert_eq!((f.sapi, f.tei), (63, 127));
        assert_eq!(&f.info[..4], [0x0f, 0x42, 0x42, 2]);
        self.tei = f.info[4] >> 1;
    }

    async fn establish(&mut self) {
        self.send(Frame::new(
            0,
            self.tei,
            Cr::Command,
            Control::U {
                kind: UKind::Sabme,
                pf: true,
            },
        ));
        let f = self.frame().await;
        assert_eq!(
            f.control,
            Control::U {
                kind: UKind::Ua,
                pf: true
            }
        );
        assert_eq!(f.cr, Cr::Response);
        self.vs = 0;
        self.vr = 0;
    }

    fn send_l3(&mut self, msg: &Message) {
        self.send(
            Frame::new(
                0,
                self.tei,
                Cr::Command,
                Control::I {
                    ns: self.vs,
                    nr: self.vr,
                    p: false,
                },
            )
            .with_info(&msg.encode()),
        );
        self.vs = (self.vs + 1) & 0x7f;
    }

    /// The next layer-3 message, acknowledging I-frames and answering
    /// polls on the way.
    async fn recv_l3(&mut self) -> L3 {
        loop {
            let f = self.frame().await;
            match f.control {
                Control::I { ns, .. } if f.tei == self.tei => {
                    assert_eq!(ns, self.vr, "I-frame out of sequence");
                    self.vr = (self.vr + 1) & 0x7f;
                    self.send(Frame::new(
                        0,
                        self.tei,
                        Cr::Response,
                        Control::S {
                            kind: SKind::Rr,
                            nr: self.vr,
                            pf: false,
                        },
                    ));
                    return L3::Link(Message::decode(&f.info).unwrap());
                }
                Control::U {
                    kind: UKind::Ui, ..
                } if f.sapi == 0 && f.tei == 127 => {
                    return L3::Broadcast(Message::decode(&f.info).unwrap());
                }
                Control::S { pf: true, .. } if f.cr == Cr::Command => {
                    self.send(Frame::new(
                        0,
                        self.tei,
                        Cr::Response,
                        Control::S {
                            kind: SKind::Rr,
                            nr: self.vr,
                            pf: true,
                        },
                    ));
                }
                _ => {}
            }
        }
    }

    async fn recv_link(&mut self) -> Message {
        match self.recv_l3().await {
            L3::Link(m) => m,
            L3::Broadcast(m) => panic!("expected an I-frame, got broadcast {m:?}"),
        }
    }
}

async fn next_call_event(n: &mut UnboundedReceiver<Notice>) -> Event {
    loop {
        match tokio::time::timeout(Duration::from_secs(60), n.recv())
            .await
            .expect("no call event")
            .expect("driver stopped")
        {
            Notice::Call(Event::Diagnostic(_)) => {}
            Notice::Call(e) => return e,
            _ => {}
        }
    }
}

async fn wait_physical_up(n: &mut UnboundedReceiver<Notice>) {
    loop {
        if let Notice::PhysicalUp = n.recv().await.expect("driver stopped") {
            return;
        }
    }
}

fn start() -> (
    Te,
    isdn::driver::Handle<NtPort<sim::SimChip>>,
    UnboundedReceiver<Notice>,
) {
    let (chip, bus) = sim::bus();
    let port = NtPort::new(chip, NtConfig::default()).unwrap();
    let cfg = dss1::Config {
        number_complete: Some(Box::new(|_| true)),
        ..dss1::Config::default()
    };
    let (drv, handle, notices) = Driver::new(port, cfg);
    tokio::spawn(drv.run());
    (
        Te {
            bus,
            tei: 0,
            vs: 0,
            vr: 0,
        },
        handle,
        notices,
    )
}

/// What the Vision 600 does: wait for the network to activate the line,
/// ask for a TEI, establish its link and send SETUP.
#[tokio::test(start_paused = true)]
async fn terminal_places_a_call_through_lapd() {
    let (mut te, handle, mut notices) = start();
    wait_physical_up(&mut notices).await;
    assert_eq!(te.bus.state(), NtState::Active);
    assert_eq!(
        te.bus.commands(),
        [L1Command::Activate, L1Command::AllowActivation]
    );

    te.get_tei().await;
    assert_eq!(te.tei, 64);
    te.establish().await;
    te.send_l3(
        &Message::new(CallRef::bri(1, false), MT::Setup)
            .with(Ie::BearerCapability(BearerCapability::unrestricted_64k()))
            .with(Ie::ChannelId(ChannelId::any()))
            .with(Ie::CalledNumber(PartyNumber::unknown("27"))),
    );
    let (call, b) = match next_call_event(&mut notices).await {
        Event::IncomingCall {
            call,
            called,
            bchannel,
            ..
        } => {
            assert_eq!(called, "27");
            (call, bchannel)
        }
        e => panic!("{e:?}"),
    };
    assert_eq!(te.recv_link().await.msg_type, MT::CallProceeding);

    let (mut rx, mut tx) = handle.open_b(b).await.unwrap();
    handle.connect(call).await.unwrap();
    assert_eq!(te.recv_link().await.msg_type, MT::Connect);
    te.send_l3(&Message::new(CallRef::bri(1, false), MT::ConnectAck));
    assert_eq!(
        next_call_event(&mut notices).await,
        Event::Connected { call, bchannel: b }
    );

    let (mut lrx, mut ltx) = te.bus.b_channel(b).unwrap();
    tx.write(&[0x55; 40]).await.unwrap();
    ltx.write(&[0xaa; 40]).await.unwrap();
    let mut buf = [0u8; 40];
    assert_eq!(lrx.read(&mut buf).await.unwrap(), 40);
    assert_eq!(buf, [0x55; 40]);
    assert_eq!(rx.read(&mut buf).await.unwrap(), 40);
    assert_eq!(buf, [0xaa; 40]);

    te.send_l3(
        &Message::new(CallRef::bri(1, false), MT::Disconnect).with(Ie::Cause(
            isdn::q931::Cause::new(isdn::q931::cause_value::NORMAL_CLEARING),
        )),
    );
    assert_eq!(te.recv_link().await.msg_type, MT::Release);
}

/// A call to the terminal goes out as a broadcast UI frame; the terminal
/// answers on its own data link.
#[tokio::test(start_paused = true)]
async fn network_offers_a_call_by_broadcast() {
    let (mut te, handle, mut notices) = start();
    wait_physical_up(&mut notices).await;
    te.get_tei().await;

    let (call, _) = handle
        .setup(SetupParams::h320(Some("27"), Some("100")))
        .await
        .unwrap();
    let setup = match te.recv_l3().await {
        L3::Broadcast(m) => m,
        L3::Link(m) => panic!("SETUP should be broadcast, got {m:?}"),
    };
    assert_eq!(setup.msg_type, MT::Setup);
    let cr = setup.call_ref.value as u8;

    te.establish().await;
    te.send_l3(&Message::new(CallRef::bri(cr, true), MT::Connect));
    assert_eq!(te.recv_link().await.msg_type, MT::ConnectAck);
    assert!(matches!(
        next_call_event(&mut notices).await,
        Event::Connected { call: c, .. } if c == call
    ));
}

/// Unplugging the terminal releases layer 1 and the links; the held line
/// is reactivated once it comes back.
#[tokio::test(start_paused = true)]
async fn line_comes_back_after_the_terminal_is_unplugged() {
    let (mut te, _handle, mut notices) = start();
    wait_physical_up(&mut notices).await;
    te.get_tei().await;
    te.establish().await;
    te.bus.set_present(false);
    loop {
        match notices.recv().await.unwrap() {
            Notice::LinkDown { ces } => assert_eq!(ces, 64),
            Notice::PhysicalDown => break,
            _ => {}
        }
    }
    // Retries go unanswered while unplugged (T1 runs out each time).
    tokio::time::sleep(Duration::from_secs(12)).await;
    let tries = te
        .bus
        .commands()
        .iter()
        .filter(|c| **c == L1Command::Activate)
        .count();
    assert!(tries >= 3, "{tries} activation attempts");
    te.bus.set_present(true);
    wait_physical_up(&mut notices).await;
    // The terminal kept its TEI and links straight back up.
    te.establish().await;
}

/// The terminal activates the line itself, with the line not held.
#[tokio::test(start_paused = true)]
async fn terminal_can_activate_the_line() {
    let (chip, bus) = sim::bus();
    let mut cfg = NtConfig::default();
    cfg.l1.hold = false;
    let port = NtPort::new(chip, cfg).unwrap();
    let (drv, _handle, mut notices) = Driver::new(port, dss1::Config::default());
    tokio::spawn(drv.run());
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert!(bus.commands().is_empty());
    bus.activate();
    wait_physical_up(&mut notices).await;
    assert_eq!(bus.commands(), [L1Command::AllowActivation]);
}
