use super::*;
use crate::q931::cause_value as cv;
use std::time::Duration;

const TE: Ces = 3;

struct Harness {
    net: Network,
    now: Instant,
}

impl Harness {
    fn new() -> Self {
        Self::with(Config::default())
    }

    fn with(cfg: Config) -> Self {
        Harness {
            net: Network::new(cfg),
            now: Instant::now(),
        }
    }

    /// Deliver a message from the terminal on link `ces`.
    fn rx(&mut self, ces: Ces, msg: Message) {
        self.net.handle_frame(self.now, ces, &msg.encode());
    }

    fn advance(&mut self, d: Duration) {
        self.now += d;
        self.net.handle_timeout(self.now);
    }

    fn drain(&mut self) -> Vec<Action> {
        std::iter::from_fn(|| self.net.poll_action())
            .filter(|a| !matches!(a, Action::Event(Event::Diagnostic(_))))
            .collect()
    }

    fn sent(&mut self) -> Vec<(L2Dest, Message)> {
        self.drain()
            .into_iter()
            .filter_map(|a| match a {
                Action::Send { dest, msg } => Some((dest, msg)),
                _ => None,
            })
            .collect()
    }
}

fn user(cr: u8, mt: MT) -> Message {
    Message::new(CallRef::bri(cr, false), mt)
}

fn answer(cr: u8, mt: MT) -> Message {
    Message::new(CallRef::bri(cr, true), mt)
}

fn setup(cr: u8, called: &str, complete: bool) -> Message {
    let m = user(cr, MT::Setup)
        .with(Ie::BearerCapability(BearerCapability::unrestricted_64k()))
        .with(Ie::ChannelId(ChannelId::any()))
        .with(Ie::CalledNumber(PartyNumber::unknown(called)));
    if complete {
        m.with(Ie::SendingComplete)
    } else {
        m
    }
}

fn incoming(actions: &[Action]) -> Option<(CallId, SessionId, bool, String, BChannelId)> {
    actions.iter().find_map(|a| match a {
        Action::Event(Event::IncomingCall {
            call,
            session,
            additional,
            called,
            bchannel,
            ..
        }) => Some((*call, *session, *additional, called.clone(), *bchannel)),
        _ => None,
    })
}

fn has_event(actions: &[Action], ev: &Event) -> bool {
    actions
        .iter()
        .any(|a| matches!(a, Action::Event(e) if e == ev))
}

fn single(sent: Vec<(L2Dest, Message)>) -> (L2Dest, Message) {
    assert_eq!(sent.len(), 1, "expected one message, got {sent:#?}");
    sent.into_iter().next().unwrap()
}

#[test]
fn incoming_call_en_bloc_answered_and_cleared_by_terminal() {
    let mut h = Harness::new();
    h.rx(TE, setup(5, "1000", true));
    let a = h.drain();
    let (dest, msg) = match &a[0] {
        Action::Send { dest, msg } => (*dest, msg.clone()),
        other => panic!("{other:?}"),
    };
    assert_eq!(dest, L2Dest::Link(TE));
    assert_eq!(msg.msg_type, MT::CallProceeding);
    assert_eq!(msg.call_ref, CallRef::bri(5, true));
    assert_eq!(
        msg.channel_id(),
        Some(&ChannelId::exclusive(BChannelId::B1))
    );
    let (call, session, additional, called, b) = incoming(&a).unwrap();
    assert!(!additional);
    assert_eq!(called, "1000");
    assert_eq!(b, BChannelId::B1);

    h.net.alerting(call).unwrap();
    assert_eq!(single(h.sent()).1.msg_type, MT::Alerting);
    h.net.connect(call).unwrap();
    let a = h.drain();
    assert!(matches!(&a[0], Action::Send { msg, .. } if msg.msg_type == MT::Connect));
    assert!(has_event(
        &a,
        &Event::Connected {
            call,
            bchannel: BChannelId::B1
        }
    ));
    assert_eq!(h.net.call_state(call), Some(State::Active));

    // Terminal's CONNECT ACK is fine in the active state.
    h.rx(TE, user(5, MT::ConnectAck));
    assert!(h.sent().is_empty());

    h.rx(
        TE,
        user(5, MT::Disconnect).with(Ie::Cause(Cause::new(cv::NORMAL_CLEARING))),
    );
    let (_, rel) = single(h.sent());
    assert_eq!(rel.msg_type, MT::Release);
    assert_eq!(h.net.call_state(call), Some(State::ReleaseRequest));

    h.rx(TE, user(5, MT::ReleaseComplete));
    let a = h.drain();
    assert!(a.iter().any(|x| matches!(x,
        Action::Event(Event::Released { call: c, cause, .. }) if *c == call && cause.value == cv::NORMAL_CLEARING)));
    assert!(has_event(&a, &Event::SessionEnded { session }));
    assert_eq!(h.net.bchannels(), [None, None]);
}

#[test]
fn overlap_dialling_with_number_plan() {
    let cfg = Config {
        number_complete: Some(Box::new(|d: &str| d.len() >= 4)),
        ..Config::default()
    };
    let mut h = Harness::with(cfg);
    h.rx(TE, setup(1, "", false));
    let (_, ack) = single(h.sent());
    assert_eq!(ack.msg_type, MT::SetupAck);
    assert_eq!(
        ack.channel_id(),
        Some(&ChannelId::exclusive(BChannelId::B1))
    );

    h.rx(
        TE,
        user(1, MT::Information).with(Ie::CalledNumber(PartyNumber::unknown("12"))),
    );
    assert!(h.sent().is_empty());
    h.rx(TE, user(1, MT::Information).with(Ie::Keypad("34".into())));
    let a = h.drain();
    let proc_ = a.iter().find_map(|x| match x {
        Action::Send { msg, .. } => Some(msg.clone()),
        _ => None,
    });
    let proc_ = proc_.unwrap();
    assert_eq!(proc_.msg_type, MT::CallProceeding);
    assert_eq!(
        proc_.channel_id(),
        None,
        "channel already given in SETUP ACK"
    );
    assert_eq!(incoming(&a).unwrap().3, "1234");
}

#[test]
fn t302_completes_number_or_rejects_empty() {
    let mut h = Harness::new();
    h.rx(TE, setup(1, "55", false));
    h.sent();
    h.advance(Duration::from_secs(14));
    assert!(h.drain().is_empty());
    h.advance(Duration::from_secs(2));
    let a = h.drain();
    assert_eq!(incoming(&a).unwrap().3, "55");

    h.rx(TE, setup(2, "", false));
    h.sent();
    h.advance(Duration::from_secs(16));
    let (_, d) = single(h.sent());
    assert_eq!(d.msg_type, MT::Disconnect);
    assert_eq!(d.cause().unwrap().value, cv::INVALID_NUMBER_FORMAT);
    // The terminal releases; nothing reaches the controller.
    h.rx(TE, user(2, MT::Release));
    let a = h.drain();
    assert!(matches!(&a[..], [Action::Send { msg, .. }] if msg.msg_type == MT::ReleaseComplete));
}

#[test]
fn second_call_to_same_number_joins_session_as_2b() {
    let mut h = Harness::new();
    h.rx(TE, setup(1, "777", true));
    let (c1, s1, add1, _, b1) = incoming(&h.drain()).unwrap();
    h.net.connect(c1).unwrap();
    h.drain();

    h.rx(TE, setup(2, "777", true));
    let (c2, s2, add2, _, b2) = incoming(&h.drain()).unwrap();
    assert!(!add1);
    assert!(add2);
    assert_eq!(s1, s2);
    assert_eq!((b1, b2), (BChannelId::B1, BChannelId::B2));
    assert_eq!(h.net.session_calls(s1), vec![c1, c2]);

    // A third call finds no channel.
    h.rx(TE, setup(3, "777", true));
    let (_, rc) = single(h.sent());
    assert_eq!(rc.msg_type, MT::ReleaseComplete);
    assert_eq!(rc.cause().unwrap().value, cv::NO_CIRCUIT_AVAILABLE);

    // Releasing one channel keeps the session; releasing both ends it.
    h.rx(TE, user(2, MT::Release));
    let a = h.drain();
    assert!(!a
        .iter()
        .any(|x| matches!(x, Action::Event(Event::SessionEnded { .. }))));
    h.rx(TE, user(1, MT::Release));
    assert!(has_event(&h.drain(), &Event::SessionEnded { session: s1 }));
}

#[test]
fn different_number_starts_new_session() {
    let mut h = Harness::new();
    h.rx(TE, setup(1, "777", true));
    let (_, s1, ..) = incoming(&h.drain()).unwrap();
    h.rx(TE, setup(2, "888", true));
    let (_, s2, add, ..) = incoming(&h.drain()).unwrap();
    assert_ne!(s1, s2);
    assert!(!add);
}

#[test]
fn exclusive_busy_channel_and_missing_bearer() {
    let mut h = Harness::new();
    h.rx(TE, setup(1, "1", true));
    h.drain();
    let m = user(2, MT::Setup)
        .with(Ie::BearerCapability(BearerCapability::unrestricted_64k()))
        .with(Ie::ChannelId(ChannelId::exclusive(BChannelId::B1)))
        .with(Ie::SendingComplete);
    h.rx(TE, m);
    let (_, rc) = single(h.sent());
    assert_eq!(rc.cause().unwrap().value, cv::CHANNEL_NOT_AVAILABLE);

    h.rx(TE, user(3, MT::Setup).with(Ie::SendingComplete));
    let (_, rc) = single(h.sent());
    assert_eq!(rc.call_ref, CallRef::bri(3, true));
    assert_eq!(rc.cause().unwrap().value, cv::MANDATORY_IE_MISSING);
}

#[test]
fn outgoing_call_and_additional_channel() {
    let mut h = Harness::new();
    let (call, session) = h
        .net
        .setup(h.now, SetupParams::h320(Some("5551"), Some("100")))
        .unwrap();
    let (dest, s) = single(h.sent());
    assert_eq!(dest, L2Dest::Broadcast);
    assert_eq!(s.msg_type, MT::Setup);
    assert!(!s.call_ref.flag);
    assert_eq!(s.channel_id(), Some(&ChannelId::exclusive(BChannelId::B1)));
    assert_eq!(s.called().unwrap().digits, "5551");
    assert!(s.sending_complete());
    let cr = s.call_ref.value as u8;

    h.rx(TE, answer(cr, MT::Alerting));
    assert!(has_event(&h.drain(), &Event::Alerting { call }));
    h.rx(TE, answer(cr, MT::Connect));
    let a = h.drain();
    assert!(
        matches!(&a[0], Action::Send { dest: L2Dest::Link(TE), msg } if msg.msg_type == MT::ConnectAck)
    );
    assert!(has_event(
        &a,
        &Event::Connected {
            call,
            bchannel: BChannelId::B1
        }
    ));

    let call2 = h.net.setup_additional(h.now, session).unwrap();
    let (dest, s2) = single(h.sent());
    assert_eq!(
        dest,
        L2Dest::Broadcast,
        "second call is broadcast too (the Vision 600 rejects it otherwise)"
    );
    assert_eq!(s2.channel_id(), Some(&ChannelId::exclusive(BChannelId::B2)));
    assert_eq!(s2.called().unwrap().digits, "5551");
    let cr2 = s2.call_ref.value as u8;
    assert_ne!(cr, cr2);
    h.rx(TE, answer(cr2, MT::Connect));
    assert!(has_event(
        &h.drain(),
        &Event::Connected {
            call: call2,
            bchannel: BChannelId::B2
        }
    ));
    assert_eq!(h.net.session_calls(session), vec![call, call2]);
    assert_eq!(
        h.net.setup(h.now, SetupParams::h320(None, None)),
        Err(CommandError::NoChannel)
    );
}

#[test]
fn additional_call_for_terminal_started_session() {
    let mut h = Harness::new();
    h.rx(
        TE,
        setup(9, "42", true).with(Ie::CallingNumber(PartyNumber {
            presentation: Some((0, 0)),
            ..PartyNumber::unknown("6001")
        })),
    );
    let (c1, s, ..) = incoming(&h.drain()).unwrap();
    h.net.connect(c1).unwrap();
    h.drain();
    h.net.setup_additional(h.now, s).unwrap();
    let (dest, m) = single(h.sent());
    assert_eq!(dest, L2Dest::Broadcast);
    assert!(m.bearer().unwrap().is_unrestricted_digital());
    assert_eq!(m.called().unwrap().digits, "6001");
    assert_eq!(m.called().unwrap().presentation, None);
}

#[test]
fn t303_retransmits_once_then_gives_up() {
    let mut h = Harness::new();
    let (call, session) = h
        .net
        .setup(h.now, SetupParams::h320(Some("1"), None))
        .unwrap();
    let (_, first) = single(h.sent());
    h.advance(Duration::from_secs(4));
    let (dest, again) = single(h.sent());
    assert_eq!(dest, L2Dest::Broadcast);
    assert_eq!(again, first);
    h.advance(Duration::from_secs(4));
    let a = h.drain();
    assert!(a.iter().any(|x| matches!(x,
        Action::Event(Event::Released { call: c, cause, .. }) if *c == call && cause.value == cv::NO_USER_RESPONDING)));
    assert!(has_event(&a, &Event::SessionEnded { session }));

    // Call Abort until T312 (T303 + 2 s after the last SETUP): a late
    // answer is cleared with cause 102.
    let cr = first.call_ref.value as u8;
    h.advance(Duration::from_secs(1));
    h.rx(TE, answer(cr, MT::Alerting));
    let (dest, rel) = single(h.sent());
    assert_eq!(dest, L2Dest::Link(TE));
    assert_eq!(rel.msg_type, MT::Release);
    assert_eq!(rel.call_ref, CallRef::bri(cr, false));
    assert_eq!(rel.cause().unwrap().value, cv::RECOVERY_ON_TIMER_EXPIRY);
    h.advance(Duration::from_secs(1));
    assert_eq!(h.net.next_timeout(), None);
    // After T312 the call reference is simply unknown.
    h.rx(TE, answer(cr, MT::Alerting));
    let (_, rc) = single(h.sent());
    assert_eq!(rc.msg_type, MT::ReleaseComplete);
    assert_eq!(rc.cause().unwrap().value, cv::INVALID_CALL_REFERENCE);
}

#[test]
fn network_clearing_with_t305_and_t308() {
    let mut h = Harness::new();
    h.rx(TE, setup(1, "1", true));
    let (call, ..) = incoming(&h.drain()).unwrap();
    h.net.connect(call).unwrap();
    h.drain();

    h.net
        .disconnect(h.now, call, Cause::new(cv::NORMAL_CLEARING))
        .unwrap();
    let (_, d) = single(h.sent());
    assert_eq!(d.msg_type, MT::Disconnect);
    assert_eq!(d.call_ref, CallRef::bri(1, true));
    h.advance(Duration::from_secs(30));
    let (_, r) = single(h.sent());
    assert_eq!(r.msg_type, MT::Release);
    h.advance(Duration::from_secs(4));
    assert_eq!(single(h.sent()).1.msg_type, MT::Release);
    h.advance(Duration::from_secs(4));
    let a = h.drain();
    assert!(a
        .iter()
        .any(|x| matches!(x, Action::Event(Event::Released { call: c, .. }) if *c == call)));
}

#[test]
fn network_clearing_normal() {
    let mut h = Harness::new();
    h.rx(TE, setup(1, "1", true));
    let (call, ..) = incoming(&h.drain()).unwrap();
    h.net
        .disconnect(h.now, call, Cause::new(cv::USER_BUSY))
        .unwrap();
    h.sent();
    h.rx(TE, user(1, MT::Release));
    let a = h.drain();
    assert!(matches!(&a[0], Action::Send { msg, .. } if msg.msg_type == MT::ReleaseComplete));
    assert!(a.iter().any(|x| matches!(x,
        Action::Event(Event::Released { cause, .. }) if cause.value == cv::USER_BUSY)));
}

#[test]
fn clear_collision_sends_no_release_complete() {
    let mut h = Harness::new();
    h.rx(TE, setup(1, "1", true));
    let (call, ..) = incoming(&h.drain()).unwrap();
    h.rx(TE, user(1, MT::Disconnect).with(Ie::Cause(Cause::new(16))));
    h.sent();
    h.rx(TE, user(1, MT::Release));
    let a = h.drain();
    assert!(a.iter().all(|x| !matches!(x, Action::Send { .. })));
    assert!(a
        .iter()
        .any(|x| matches!(x, Action::Event(Event::Released { call: c, .. }) if *c == call)));
}

#[test]
fn unknown_call_reference() {
    let mut h = Harness::new();
    h.rx(TE, user(17, MT::Connect));
    let (_, rc) = single(h.sent());
    assert_eq!(rc.msg_type, MT::ReleaseComplete);
    assert_eq!(rc.call_ref, CallRef::bri(17, true));
    assert_eq!(rc.cause().unwrap().value, cv::INVALID_CALL_REFERENCE);
    h.rx(TE, user(17, MT::ReleaseComplete));
    assert!(h.sent().is_empty());
}

#[test]
fn status_enquiry_and_null_status() {
    let mut h = Harness::new();
    h.rx(TE, setup(1, "1", true));
    let (call, ..) = incoming(&h.drain()).unwrap();
    h.rx(TE, user(1, MT::StatusEnquiry));
    let (_, st) = single(h.sent());
    assert_eq!(st.msg_type, MT::Status);
    assert_eq!(st.cause().unwrap().value, cv::RESPONSE_TO_STATUS_ENQUIRY);
    assert!(st.ies.contains(&Ie::CallState(3)));

    h.rx(
        TE,
        user(1, MT::Status)
            .with(Ie::Cause(Cause::new(30)))
            .with(Ie::CallState(0)),
    );
    let a = h.drain();
    assert!(a
        .iter()
        .any(|x| matches!(x, Action::Event(Event::Released { call: c, .. }) if *c == call)));
}

#[test]
fn link_loss() {
    let mut h = Harness::new();
    h.rx(TE, setup(1, "1", true));
    let (active, ..) = incoming(&h.drain()).unwrap();
    h.net.connect(active).unwrap();
    h.rx(TE, setup(2, "2", true));
    let (pending, ..) = incoming(&h.drain()).unwrap();

    h.net.link_down(h.now, TE);
    let a = h.drain();
    assert!(a
        .iter()
        .any(|x| matches!(x, Action::Event(Event::Released { call, .. }) if *call == pending)));
    assert_eq!(h.net.call_state(active), Some(State::Active));

    // Link returns within T309: call survives.
    h.advance(Duration::from_secs(3));
    h.net.link_up(TE);
    h.advance(Duration::from_secs(100));
    assert_eq!(h.net.call_state(active), Some(State::Active));

    // Link lost for good.
    h.net.link_down(h.now, TE);
    h.advance(Duration::from_secs(6));
    assert!(h.net.call_state(active).is_none());
}

#[test]
fn second_terminal_answering_broadcast_is_cleared() {
    let mut h = Harness::new();
    let (call, _) = h
        .net
        .setup(h.now, SetupParams::h320(Some("1"), None))
        .unwrap();
    let cr = single(h.sent()).1.call_ref.value as u8;
    h.rx(TE, answer(cr, MT::Connect));
    h.drain();
    h.rx(9, answer(cr, MT::Connect));
    let (dest, rel) = single(h.sent());
    assert_eq!(dest, L2Dest::Link(9));
    assert_eq!(rel.msg_type, MT::Release);
    assert_eq!(rel.cause().unwrap().value, cv::NON_SELECTED_USER_CLEARING);
    assert_eq!(h.net.call_state(call), Some(State::Active));
}

#[test]
fn rejection_of_outgoing_call() {
    let mut h = Harness::new();
    let (call, _) = h
        .net
        .setup(h.now, SetupParams::h320(Some("1"), None))
        .unwrap();
    let cr = single(h.sent()).1.call_ref.value as u8;
    h.rx(
        TE,
        answer(cr, MT::ReleaseComplete).with(Ie::Cause(Cause::new(cv::INCOMPATIBLE_DESTINATION))),
    );
    // On a broadcast SETUP another terminal could still answer, so the
    // call clears only when T303 runs out.
    assert!(h.drain().is_empty());
    assert_eq!(h.net.call_state(call), Some(State::CallPresent));
    h.advance(Duration::from_secs(4));
    let a = h.drain();
    assert!(a.iter().any(|x| matches!(x,
        Action::Event(Event::Released { call: c, cause, .. }) if *c == call && cause.value == cv::INCOMPATIBLE_DESTINATION)));
    assert_eq!(h.net.bchannels(), [None, None]);
}

#[test]
fn restart_clears_and_acknowledges() {
    let mut h = Harness::new();
    h.rx(TE, setup(1, "1", true));
    let (call, ..) = incoming(&h.drain()).unwrap();
    let restart = Message::new(CallRef::global(false), MT::Restart).with(Ie::Raw {
        codeset: 0,
        id: ie_id::RESTART_INDICATOR,
        data: vec![0x87],
    });
    h.rx(TE, restart);
    let a = h.drain();
    assert!(a
        .iter()
        .any(|x| matches!(x, Action::Event(Event::Released { call: c, .. }) if *c == call)));
    assert!(a.iter().any(|x| matches!(x, Action::Send { msg, .. }
        if msg.msg_type == MT::RestartAck && msg.find(ie_id::RESTART_INDICATOR).is_some())));
}

#[test]
fn wrong_state_messages_get_status() {
    let mut h = Harness::new();
    h.rx(TE, setup(1, "1", true));
    let (call, ..) = incoming(&h.drain()).unwrap();
    assert_eq!(
        h.net.alerting(CallId(99)),
        Err(CommandError::UnknownCall(CallId(99)))
    );
    h.net.connect(call).unwrap();
    h.drain();
    assert!(matches!(
        h.net.alerting(call),
        Err(CommandError::WrongState(_, State::Active))
    ));
    // Terminal sends ALERTING on its own call: makes no sense.
    h.rx(TE, user(1, MT::Alerting));
    let (_, st) = single(h.sent());
    assert_eq!(st.msg_type, MT::Status);
    assert_eq!(st.cause().unwrap().value, cv::WRONG_MESSAGE_FOR_STATE);
    assert!(st.ies.contains(&Ie::CallState(10)));
}

fn with_hlc(m: Message, h: Hlc) -> Message {
    m.with(h.to_ie())
}

#[test]
fn hlc_subsequent_channel_joins_session_whatever_the_number() {
    let mut h = Harness::new();
    h.rx(
        TE,
        with_hlc(setup(1, "777", true), Hlc::h221_videotelephony(false)),
    );
    let (c1, s1, ..) = incoming(&h.drain()).unwrap();
    h.net.connect(c1).unwrap();
    h.drain();
    h.rx(
        TE,
        with_hlc(setup(2, "778", true), Hlc::h221_videotelephony(true)),
    );
    let a = h.drain();
    let (_, s2, additional, ..) = incoming(&a).unwrap();
    assert!(additional);
    assert_eq!(s1, s2);
    assert!(a.iter().any(|x| matches!(x,
        Action::Event(Event::IncomingCall { hlc: Some(h), .. }) if h.is_subsequent_channel())));
}

#[test]
fn hlc_initial_channel_never_joins() {
    let mut h = Harness::new();
    h.rx(TE, setup(1, "777", true));
    let (_, s1, ..) = incoming(&h.drain()).unwrap();
    h.rx(
        TE,
        with_hlc(setup(2, "777", true), Hlc::h221_videotelephony(false)),
    );
    let (_, s2, additional, ..) = incoming(&h.drain()).unwrap();
    assert!(!additional);
    assert_ne!(s1, s2);
}

#[test]
fn additional_outgoing_call_marks_hlc_subsequent() {
    let mut h = Harness::new();
    let mut p = SetupParams::h320(Some("1"), None);
    p.hlc = Some(Hlc::h221_videotelephony(false));
    let (_, session) = h.net.setup(h.now, p).unwrap();
    let (_, s1) = single(h.sent());
    assert_eq!(s1.hlc(), Some(Hlc::h221_videotelephony(false)));
    h.rx(TE, answer(s1.call_ref.value as u8, MT::Connect));
    h.drain();
    h.net.setup_additional(h.now, session).unwrap();
    let (_, s2) = single(h.sent());
    assert_eq!(s2.hlc(), Some(Hlc::h221_videotelephony(true)));
}

#[test]
fn first_answer_naming_another_channel_is_cleared() {
    let mut h = Harness::new();
    let (call, _) = h
        .net
        .setup(h.now, SetupParams::h320(Some("1"), None))
        .unwrap();
    let cr = single(h.sent()).1.call_ref.value as u8;
    h.rx(
        TE,
        answer(cr, MT::CallProceeding).with(Ie::ChannelId(ChannelId::exclusive(BChannelId::B2))),
    );
    let (dest, rel) = single(h.sent());
    assert_eq!(dest, L2Dest::Link(TE));
    assert_eq!(rel.msg_type, MT::Release);
    assert_eq!(rel.cause().unwrap().value, cv::CHANNEL_UNACCEPTABLE);
    h.rx(TE, answer(cr, MT::ReleaseComplete));
    let a = h.drain();
    assert!(a.iter().any(|x| matches!(x,
        Action::Event(Event::Released { call: c, cause, .. }) if *c == call && cause.value == cv::CHANNEL_UNACCEPTABLE)));
}

#[test]
fn gateway_hangs_up_before_broadcast_is_answered() {
    let mut h = Harness::new();
    let (call, _) = h
        .net
        .setup(h.now, SetupParams::h320(Some("1"), None))
        .unwrap();
    let cr = single(h.sent()).1.call_ref.value as u8;
    h.net
        .disconnect(h.now, call, Cause::new(cv::USER_BUSY))
        .unwrap();
    assert!(h.drain().iter().all(|a| !matches!(a, Action::Send { .. })));
    h.rx(TE, answer(cr, MT::Connect));
    let (_, rel) = single(h.sent());
    assert_eq!(rel.msg_type, MT::Release);
    assert_eq!(rel.cause().unwrap().value, cv::USER_BUSY);
}

#[test]
fn t301_clears_terminal_with_102_and_reports_no_answer() {
    let mut h = Harness::new();
    let (call, _) = h
        .net
        .setup(h.now, SetupParams::h320(Some("1"), None))
        .unwrap();
    let cr = single(h.sent()).1.call_ref.value as u8;
    h.rx(TE, answer(cr, MT::Alerting));
    h.drain();
    h.advance(Duration::from_secs(180));
    let (_, d) = single(h.sent());
    assert_eq!(d.msg_type, MT::Disconnect);
    assert_eq!(d.cause().unwrap().value, cv::RECOVERY_ON_TIMER_EXPIRY);
    h.rx(TE, answer(cr, MT::Release));
    let a = h.drain();
    assert!(a.iter().any(|x| matches!(x,
        Action::Event(Event::Released { call: c, cause, .. }) if *c == call && cause.value == cv::NO_ANSWER)));
}

#[test]
fn rejection_causes_are_ranked() {
    let mut h = Harness::new();
    let (call, _) = h
        .net
        .setup(h.now, SetupParams::h320(Some("1"), None))
        .unwrap();
    let cr = single(h.sent()).1.call_ref.value as u8;
    let rc = |v| answer(cr, MT::ReleaseComplete).with(Ie::Cause(Cause::new(v)));
    h.rx(TE, rc(cv::INCOMPATIBLE_DESTINATION));
    h.rx(9, rc(cv::USER_BUSY));
    h.rx(10, rc(cv::CALL_REJECTED));
    h.advance(Duration::from_secs(4));
    let a = h.drain();
    assert!(a.iter().any(|x| matches!(x,
        Action::Event(Event::Released { call: c, cause, .. }) if *c == call && cause.value == cv::USER_BUSY)));
}

#[test]
fn call_reference_procedural_errors() {
    let mut h = Harness::new();
    // STATUS ENQUIRY for an unknown call: STATUS, null state.
    h.rx(TE, user(40, MT::StatusEnquiry));
    let (_, st) = single(h.sent());
    assert_eq!(st.msg_type, MT::Status);
    assert!(st.ies.contains(&Ie::CallState(0)));
    assert_eq!(st.cause().unwrap().value, cv::RESPONSE_TO_STATUS_ENQUIRY);

    // A global call reference message other than RESTART: STATUS, 81.
    h.rx(TE, Message::new(CallRef::global(false), MT::Information));
    let (_, st) = single(h.sent());
    assert_eq!(st.msg_type, MT::Status);
    assert!(st.call_ref.is_global());
    assert_eq!(st.cause().unwrap().value, cv::INVALID_CALL_REFERENCE);

    // RESTART with the flag set is ignored.
    h.rx(TE, Message::new(CallRef::global(true), MT::Restart));
    assert!(h.sent().is_empty());

    // A repeated SETUP for a call in progress is ignored.
    h.rx(TE, setup(1, "1", true));
    h.drain();
    h.rx(TE, setup(1, "1", true));
    assert!(h.drain().is_empty());
}
