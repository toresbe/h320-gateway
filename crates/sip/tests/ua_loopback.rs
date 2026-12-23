//! Drive two sans-I/O user agents against each other, and one against a
//! scripted registrar, with a simulated clock and a lossy network.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use sip::auth::Challenge;
use sip::message::Message;
use sip::ua::{Event, UaConfig, UserAgent};

fn cfg(user: &str, local: &str, proxy: &str) -> UaConfig {
    UaConfig {
        username: user.into(),
        auth_username: None,
        password: "secret".into(),
        domain: "pbx.test".into(),
        proxy: proxy.parse().unwrap(),
        local: local.parse().unwrap(),
        display_name: None,
        register_expires: 300,
        user_agent: "test".into(),
    }
}

struct Net {
    a: UserAgent,
    b: UserAgent,
    now: Instant,
    /// Drop the n-th datagram (counting from 0), to exercise retransmits.
    drop: Vec<usize>,
    sent: usize,
    log: Vec<String>,
}

impl Net {
    fn new() -> Self {
        Net {
            a: UserAgent::new(cfg("100", "10.0.0.1:5060", "10.0.0.2:5060")),
            b: UserAgent::new(cfg("200", "10.0.0.2:5060", "10.0.0.1:5060")),
            now: Instant::now(),
            drop: vec![],
            sent: 0,
            log: vec![],
        }
    }

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    /// Deliver everything in flight, then advance time to the next timer,
    /// until `until` is reached. Returns events from (a, b).
    fn run(&mut self, until: Duration) -> (Vec<Event>, Vec<Event>) {
        let end = self.now + until;
        let (mut ea, mut eb) = (vec![], vec![]);
        loop {
            let mut moved = false;
            while let Some(t) = self.a.poll_transmit() {
                moved = true;
                self.deliver(true, t.dest, t.data);
            }
            while let Some(t) = self.b.poll_transmit() {
                moved = true;
                self.deliver(false, t.dest, t.data);
            }
            while let Some(e) = self.a.poll_event() {
                ea.push(e);
            }
            while let Some(e) = self.b.poll_event() {
                eb.push(e);
            }
            if moved {
                continue;
            }
            let next = [self.a.poll_timeout(), self.b.poll_timeout()]
                .into_iter()
                .flatten()
                .min();
            match next {
                Some(t) if t <= end => {
                    self.now = self.now.max(t);
                    self.a.handle_timeout(self.now);
                    self.b.handle_timeout(self.now);
                }
                _ => {
                    self.now = end;
                    return (ea, eb);
                }
            }
        }
    }

    fn deliver(&mut self, from_a: bool, dest: SocketAddr, data: Vec<u8>) {
        let n = self.sent;
        self.sent += 1;
        let first = String::from_utf8_lossy(&data)
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        if self.drop.contains(&n) {
            self.log.push(format!("#{n} DROPPED {first}"));
            return;
        }
        self.log.push(format!(
            "#{n} {} {first}",
            if from_a { "a->b" } else { "b->a" }
        ));
        if from_a {
            assert_eq!(dest, Self::addr("10.0.0.2:5060"));
            self.b
                .handle_datagram(self.now, Self::addr("10.0.0.1:5060"), &data);
        } else {
            assert_eq!(dest, Self::addr("10.0.0.1:5060"));
            self.a
                .handle_datagram(self.now, Self::addr("10.0.0.2:5060"), &data);
        }
    }
}

fn incoming(events: &[Event]) -> sip::CallHandle {
    events
        .iter()
        .find_map(|e| match e {
            Event::IncomingCall { call, .. } => Some(*call),
            _ => None,
        })
        .expect("no incoming call")
}

#[test]
fn call_answer_info_and_hangup() {
    let mut net = Net::new();
    let now = net.now;
    let ca = net.a.call(now, "200", Some("v=0\r\nOFFER\r\n".into()));
    let (_, eb) = net.run(Duration::from_millis(10));
    let cb = incoming(&eb);
    assert!(
        matches!(&eb[0], Event::IncomingCall { to_user: Some(u), offer: Some(o), .. }
        if u == "200" && o.contains("OFFER"))
    );

    net.b.ringing(cb);
    let (ea, _) = net.run(Duration::from_millis(10));
    assert!(matches!(ea[..], [Event::Ringing { call, .. }] if call == ca));

    let now = net.now;
    net.b.answer(now, cb, "v=0\r\nANSWER\r\n".into());
    let (ea, eb) = net.run(Duration::from_secs(40));
    assert!(
        matches!(&ea[..], [Event::Answered { call, sdp: Some(s) }] if *call == ca && s.contains("ANSWER"))
    );
    assert!(eb.is_empty(), "ACK must stop 2xx retransmission: {eb:?}");

    // Asterisk's way of asking for a fast picture update.
    let now = net.now;
    net.a.request_video_update(now, ca);
    let (ea, eb) = net.run(Duration::from_millis(10));
    assert!(ea.is_empty());
    assert_eq!(eb, vec![Event::VideoUpdateRequested { call: cb }]);

    let now = net.now;
    net.b.hangup(now, cb);
    let (ea, eb) = net.run(Duration::from_secs(40));
    assert_eq!(
        ea,
        vec![Event::Hangup {
            call: ca,
            by_remote: true
        }]
    );
    assert_eq!(
        eb,
        vec![Event::Hangup {
            call: cb,
            by_remote: false
        }]
    );
}

#[test]
fn survives_lost_invite_200_and_ack() {
    let mut net = Net::new();
    // 0: INVITE (lost), 1: INVITE retransmit, 2: 100 Trying.
    net.drop = vec![0];
    let now = net.now;
    let ca = net.a.call(now, "200", Some("v=0\r\n".into()));
    let (_, eb) = net.run(Duration::from_secs(2));
    let cb = incoming(&eb);
    let base = net.sent;
    // Lose the first 200 and the first ACK.
    net.drop = vec![base, base + 2];
    let now = net.now;
    net.b.answer(now, cb, "v=0\r\n".into());
    let (ea, eb) = net.run(Duration::from_secs(40));
    assert_eq!(ea.len(), 1, "{:?}\n{}", ea, net.log.join("\n"));
    assert!(matches!(ea[0], Event::Answered { call, .. } if call == ca));
    assert!(eb.is_empty(), "{eb:?}\n{}", net.log.join("\n"));
}

#[test]
fn cancel_before_answer() {
    let mut net = Net::new();
    let now = net.now;
    let ca = net.a.call(now, "200", None);
    let (_, eb) = net.run(Duration::from_millis(10));
    let cb = incoming(&eb);
    net.b.ringing(cb);
    net.run(Duration::from_millis(10));
    let now = net.now;
    net.a.hangup(now, ca);
    let (ea, eb) = net.run(Duration::from_secs(40));
    assert_eq!(
        ea,
        vec![Event::Hangup {
            call: ca,
            by_remote: false
        }],
        "{}",
        net.log.join("\n")
    );
    assert_eq!(
        eb,
        vec![Event::Hangup {
            call: cb,
            by_remote: true
        }]
    );
    assert!(net.log.iter().any(|l| l.contains("SIP/2.0 487")));
}

#[test]
fn rejected_call_fails() {
    let mut net = Net::new();
    let now = net.now;
    let ca = net.a.call(now, "200", None);
    let (_, eb) = net.run(Duration::from_millis(10));
    net.b.reject(incoming(&eb), 486);
    let (ea, _) = net.run(Duration::from_secs(40));
    assert_eq!(
        ea,
        vec![Event::CallFailed {
            call: ca,
            status: 486
        }]
    );
    assert!(
        net.log.iter().any(|l| l.contains("a->b ACK")),
        "{}",
        net.log.join("\n")
    );
}

/// A registrar that challenges, like Asterisk's PJSIP, then accepts.
#[test]
fn register_with_digest_challenge() {
    let mut ua = UserAgent::new(cfg("gateway", "10.0.0.1:5060", "10.0.0.9:5060"));
    let t0 = Instant::now();
    ua.register(t0);
    let first = Message::parse(&ua.poll_transmit().unwrap().data).unwrap();
    assert_eq!(first.uri(), Some("sip:pbx.test"));
    assert!(first.header("Authorization").is_none());

    let mut challenge = Message::response_to(&first, 401, "Unauthorized");
    challenge.add_header(
        "WWW-Authenticate",
        r#"Digest realm="asterisk",nonce="abc123",opaque="o1",algorithm=MD5,qop="auth""#,
    );
    let from: SocketAddr = "10.0.0.9:5060".parse().unwrap();
    ua.handle_datagram(t0, from, &challenge.to_bytes());
    let second = Message::parse(&ua.poll_transmit().unwrap().data).unwrap();
    let auth = second.header("Authorization").expect("no Authorization");
    assert_ne!(first.top_branch(), second.top_branch());
    assert_eq!(second.cseq().unwrap().0, first.cseq().unwrap().0 + 1);
    assert_eq!(second.call_id(), first.call_id());

    // Check the digest the way a server would.
    let cnonce = sip::message::param(&format!(";{}", auth.replace(", ", ";")), "cnonce").unwrap();
    let ch = Challenge::parse(challenge.header("WWW-Authenticate").unwrap()).unwrap();
    let expect = ch.authorize("REGISTER", "sip:pbx.test", "gateway", "secret", 1, &cnonce);
    assert_eq!(auth, expect);

    let mut ok = Message::response_to(&second, 200, "OK");
    ok.add_header("Contact", "<sip:gateway@10.0.0.1:5060>;expires=120");
    ua.handle_datagram(t0, from, &ok.to_bytes());
    assert_eq!(ua.poll_event(), Some(Event::Registered { expires: 120 }));
    assert!(ua.is_registered());

    // Refresh 30 s before expiry.
    let refresh = ua.poll_timeout().unwrap();
    assert_eq!(refresh - t0, Duration::from_secs(90));
    ua.handle_timeout(refresh);
    let third = Message::parse(&ua.poll_transmit().unwrap().data).unwrap();
    assert_eq!(third.method(), Some("REGISTER"));
    assert_eq!(third.call_id(), first.call_id());
}

#[test]
fn register_times_out_without_registrar() {
    let mut ua = UserAgent::new(cfg("gateway", "10.0.0.1:5060", "10.0.0.9:5060"));
    let t0 = Instant::now();
    ua.register(t0);
    let mut sends = 0;
    while let Some(t) = ua.poll_timeout() {
        if t - t0 > Duration::from_secs(33) {
            break;
        }
        ua.handle_timeout(t);
        while ua.poll_transmit().is_some() {
            sends += 1;
        }
    }
    // Initial send plus timer E retransmits at 0.5, 1.5, 3.5, 7.5, ... s.
    assert!((10..=12).contains(&sends), "{sends}");
    assert_eq!(
        ua.poll_event(),
        Some(Event::RegistrationFailed { status: 408 })
    );
}

/// Set up a call from `a` to `b` and return both handles.
fn connected(net: &mut Net) -> (sip::CallHandle, sip::CallHandle) {
    let now = net.now;
    let ca = net.a.call(now, "200", Some("v=0\r\nOFFER\r\n".into()));
    let (_, eb) = net.run(Duration::from_millis(10));
    let cb = incoming(&eb);
    let now = net.now;
    net.b.answer(now, cb, "v=0\r\nANSWER\r\n".into());
    net.run(Duration::from_millis(10));
    (ca, cb)
}

#[test]
fn reinvite_is_answered_by_the_application() {
    let mut net = Net::new();
    let (ca, cb) = connected(&mut net);
    let step = Duration::from_millis(10);

    // Accepted with new SDP. The first INVITE and the 200 get lost.
    net.drop = vec![net.sent, net.sent + 2];
    let now = net.now;
    net.b.reinvite(now, cb, "v=0\r\nMOVED\r\n".into());
    let (ea, _) = net.run(Duration::from_secs(1));
    assert_eq!(
        ea,
        vec![Event::ReInvite {
            call: ca,
            offer: Some("v=0\r\nMOVED\r\n".into())
        }]
    );
    let now = net.now;
    net.a
        .answer_reinvite(now, ca, Some("v=0\r\nNEW\r\n".into()));
    let (ea, eb) = net.run(Duration::from_secs(40));
    assert!(ea.is_empty(), "{ea:?}\n{}", net.log.join("\n"));
    assert_eq!(
        eb,
        vec![Event::RemoteSdp {
            call: cb,
            sdp: "v=0\r\nNEW\r\n".into()
        }]
    );

    // Refused: the call stays up.
    let now = net.now;
    net.b.reinvite(now, cb, "v=0\r\nODD\r\n".into());
    net.run(step);
    net.a.reject_reinvite(ca, 488);
    let (_, eb) = net.run(Duration::from_secs(40));
    assert_eq!(
        eb,
        vec![Event::ReInviteRefused {
            call: cb,
            status: 488
        }]
    );

    // Without an offer: ours goes out in the 200.
    let now = net.now;
    net.b.reinvite(now, cb, String::new());
    let (ea, _) = net.run(step);
    assert_eq!(
        ea,
        vec![Event::ReInvite {
            call: ca,
            offer: None
        }]
    );
    let now = net.now;
    net.a.answer_reinvite(now, ca, None);
    let (_, eb) = net.run(step);
    assert!(
        matches!(&eb[..], [Event::RemoteSdp { sdp, .. }] if sdp.contains("NEW")),
        "{eb:?}"
    );

    // Hung up before the answer: the INVITE gets 487.
    let now = net.now;
    net.b.reinvite(now, cb, "v=0\r\nLATE\r\n".into());
    net.run(step);
    let now = net.now;
    net.b.hangup(now, cb);
    let (ea, _) = net.run(Duration::from_secs(40));
    assert_eq!(
        ea,
        vec![Event::Hangup {
            call: ca,
            by_remote: true
        }]
    );
    assert!(net.log.iter().any(|l| l.contains("SIP/2.0 487")));
}

/// Asterisk's `qualify` marks a contact unreachable without this.
#[test]
fn answers_options() {
    let mut ua = UserAgent::new(cfg("100", "10.0.0.1:5060", "10.0.0.9:5060"));
    let mut m = Message::request("OPTIONS", "sip:100@10.0.0.1:5060");
    m.add_header("Via", "SIP/2.0/UDP 10.0.0.9:5060;rport;branch=z9hG4bKq1");
    m.add_header("From", "<sip:pbx.test>;tag=1");
    m.add_header("To", "<sip:100@10.0.0.1>");
    m.add_header("Call-ID", "qualify-1");
    m.add_header("CSeq", "1 OPTIONS");
    let from: SocketAddr = "10.0.0.9:5060".parse().unwrap();
    ua.handle_datagram(Instant::now(), from, &m.to_bytes());
    let t = ua.poll_transmit().unwrap();
    let r = Message::parse(&t.data).unwrap();
    assert_eq!((t.dest, r.status()), (from, Some(200)));
    assert_eq!(r.top_branch().as_deref(), Some("z9hG4bKq1"));
    assert!(r.header("Allow").unwrap().contains("INVITE"));
}
