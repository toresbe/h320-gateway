//! End-to-end tests: the driver over the mock port, with the test playing
//! the terminal at the Q.931 level.

use std::time::Duration;

use isdn::driver::{Driver, Notice};
use isdn::dss1::{self, Event, SetupParams};
use isdn::mock::{self, MockLine};
use isdn::port::{BChannelId, BChannelRx, BChannelTx, L2Dest};
use isdn::q931::{
    cause_value as cv, BearerCapability, CallRef, Cause, ChannelId, Ie, Message, MessageType as MT,
    PartyNumber,
};
use tokio::sync::mpsc::UnboundedReceiver;

const TE: u16 = 1;

async fn next_call_event(n: &mut UnboundedReceiver<Notice>) -> Event {
    loop {
        match n.recv().await.expect("driver stopped") {
            Notice::Call(Event::Diagnostic(_)) => {}
            Notice::Call(e) => return e,
            _ => {}
        }
    }
}

async fn next_frame(line: &mut MockLine) -> (L2Dest, Message) {
    let (d, f) = line.recv().await.expect("driver stopped");
    (d, Message::decode(&f).unwrap())
}

fn te_setup(cr: u8, called: &str) -> Vec<u8> {
    Message::new(CallRef::bri(cr, false), MT::Setup)
        .with(Ie::BearerCapability(BearerCapability::unrestricted_64k()))
        .with(Ie::ChannelId(ChannelId::any()))
        .with(Ie::CalledNumber(PartyNumber::unknown(called)))
        .with(Ie::SendingComplete)
        .encode()
}

/// The terminal dials a 128K call: two SETUPs to the same number. The
/// gateway answers both and data flows on both B-channels.
#[tokio::test]
async fn terminal_places_2b_call() {
    let (port, mut line) = mock::line();
    let (drv, handle, mut notices) = Driver::new(port, dss1::Config::default());
    let task = tokio::spawn(drv.run());

    line.link_up(TE);
    line.send(TE, te_setup(1, "200"));
    let (call1, session, b1) = match next_call_event(&mut notices).await {
        Event::IncomingCall {
            call,
            session,
            additional: false,
            called,
            bchannel,
            ..
        } => {
            assert_eq!(called, "200");
            (call, session, bchannel)
        }
        e => panic!("{e:?}"),
    };
    assert_eq!(next_frame(&mut line).await.1.msg_type, MT::CallProceeding);

    let (mut rx1, mut tx1) = handle.open_b(b1).await.unwrap();
    handle.connect(call1).await.unwrap();
    assert_eq!(next_frame(&mut line).await.1.msg_type, MT::Connect);
    assert_eq!(
        next_call_event(&mut notices).await,
        Event::Connected {
            call: call1,
            bchannel: BChannelId::B1
        }
    );

    // Second channel.
    line.send(TE, te_setup(2, "200"));
    let (call2, b2) = match next_call_event(&mut notices).await {
        Event::IncomingCall {
            call,
            session: s,
            additional: true,
            bchannel,
            ..
        } => {
            assert_eq!(s, session);
            (call, bchannel)
        }
        e => panic!("{e:?}"),
    };
    assert_eq!(b2, BChannelId::B2);
    let (mut rx2, mut tx2) = handle.open_b(b2).await.unwrap();
    handle.connect(call2).await.unwrap();

    // B-channel data both ways on both channels.
    let (mut l_rx1, mut l_tx1) = line.b_channel(BChannelId::B1).unwrap();
    let (mut l_rx2, mut l_tx2) = line.b_channel(BChannelId::B2).unwrap();
    tx1.write(&[0x11; 80]).await.unwrap();
    tx2.write(&[0x22; 80]).await.unwrap();
    l_tx1.write(&[0xA1; 80]).await.unwrap();
    l_tx2.write(&[0xA2; 80]).await.unwrap();
    let mut buf = [0u8; 80];
    assert_eq!(l_rx1.read(&mut buf).await.unwrap(), 80);
    assert_eq!(buf, [0x11; 80]);
    assert_eq!(l_rx2.read(&mut buf).await.unwrap(), 80);
    assert_eq!(buf, [0x22; 80]);
    assert_eq!(rx1.read(&mut buf).await.unwrap(), 80);
    assert_eq!(buf, [0xA1; 80]);
    assert_eq!(rx2.read(&mut buf).await.unwrap(), 80);
    assert_eq!(buf, [0xA2; 80]);

    // The gateway hangs up the whole session.
    handle
        .disconnect_session(session, Cause::new(cv::NORMAL_CLEARING))
        .await
        .unwrap();
    let mut crs = Vec::new();
    while crs.len() < 2 {
        let (_, m) = next_frame(&mut line).await;
        if m.msg_type == MT::Disconnect {
            crs.push(m.call_ref.value as u8);
        }
    }
    for cr in crs {
        line.send(
            TE,
            Message::new(CallRef::bri(cr, false), MT::Release).encode(),
        );
    }
    let mut ended = false;
    let mut released = 0;
    while !ended {
        match next_call_event(&mut notices).await {
            Event::Released { .. } => released += 1,
            Event::SessionEnded { session: s } => {
                assert_eq!(s, session);
                ended = true;
            }
            _ => {}
        }
    }
    assert_eq!(released, 2);

    drop(handle);
    task.await.unwrap().unwrap();
}

/// The gateway calls the terminal; nobody answers, so T303 fires twice.
#[tokio::test(start_paused = true)]
async fn unanswered_call_times_out() {
    let (port, mut line) = mock::line();
    let (drv, handle, mut notices) = Driver::new(port, dss1::Config::default());
    tokio::spawn(drv.run());

    let start = tokio::time::Instant::now();
    let (call, _) = handle
        .setup(SetupParams::h320(Some("300"), Some("100")))
        .await
        .unwrap();
    let (dest, first) = next_frame(&mut line).await;
    assert_eq!(dest, L2Dest::Broadcast);
    let (_, second) = next_frame(&mut line).await;
    assert_eq!(first, second);
    match next_call_event(&mut notices).await {
        Event::Released { call: c, cause, .. } => {
            assert_eq!(c, call);
            assert_eq!(cause.value, cv::NO_USER_RESPONDING);
        }
        e => panic!("{e:?}"),
    }
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_secs(8) && elapsed < Duration::from_secs(9),
        "{elapsed:?}"
    );
}

/// The gateway calls the terminal, which answers on its data link.
#[tokio::test]
async fn gateway_calls_terminal() {
    let (port, mut line) = mock::line();
    let (drv, handle, mut notices) = Driver::new(port, dss1::Config::default());
    tokio::spawn(drv.run());

    let (call, _) = handle
        .setup(SetupParams::h320(Some("300"), None))
        .await
        .unwrap();
    let (_, setup) = next_frame(&mut line).await;
    let cr = setup.call_ref.value as u8;
    line.link_up(TE);
    line.send(
        TE,
        Message::new(CallRef::bri(cr, true), MT::Alerting).encode(),
    );
    assert_eq!(
        next_call_event(&mut notices).await,
        Event::Alerting { call }
    );
    line.send(
        TE,
        Message::new(CallRef::bri(cr, true), MT::Connect).encode(),
    );
    let (dest, ack) = next_frame(&mut line).await;
    assert_eq!(dest, L2Dest::Link(TE));
    assert_eq!(ack.msg_type, MT::ConnectAck);
    assert_eq!(
        next_call_event(&mut notices).await,
        Event::Connected {
            call,
            bchannel: BChannelId::B1
        }
    );
}
