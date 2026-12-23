//! End-to-end H.242 tests: two simulated terminals over simulated B-channels.

use h221::BasCode;
use h242::check::check_bas_sequence;
use h242::sim::{media_matches_pattern, vision600_caps, SimCall, SimTerminal};
use h242::{
    AudioMode, Config, ControlIndication, Direction, Event, Fault, Mode, Preferences, Role,
    VideoMode,
};

/// The gateway as planned for now: no G.728 codec yet.
fn gateway_caps() -> h242::CapabilitySet {
    let mut c = vision600_caps();
    c.audio.g728 = false;
    c
}

fn terminal(name: &'static str, role: Role, caps: h242::CapabilitySet) -> SimTerminal {
    let mut cfg = Config::new(role, caps);
    cfg.trace_bas = true;
    SimTerminal::new(name, cfg)
}

/// Vision calls the gateway.
fn vision_calls_gateway(delay: usize) -> SimCall {
    let vision = terminal("vision", Role::Caller, vision600_caps());
    let gw = terminal("gateway", Role::Callee, gateway_caps());
    SimCall::new(vision, gw, delay)
}

fn sent_bas(t: &SimTerminal, ch: usize) -> Vec<BasCode> {
    t.events
        .iter()
        .filter_map(|e| match e {
            Event::Bas {
                ch: c,
                dir: Direction::Tx,
                code,
            } if *c == ch => Some(*code),
            _ => None,
        })
        .collect()
}

fn settled(call: &SimCall) -> bool {
    let a = call.caller.link.control();
    let b = call.callee.link.control();
    a.is_exchange_done()
        && b.is_exchange_done()
        && a.tx_mode() == b.rx_mode()
        && b.tx_mode() == a.rx_mode()
}

fn modes_are(call: &SimCall, mode: Mode) -> bool {
    settled(call)
        && call.caller.link.control().tx_mode() == mode
        && call.callee.link.control().tx_mode() == mode
}

/// The last `n` received frame times carry the test pattern in `mode`.
fn media_ok(t: &SimTerminal, mode: Mode, n: usize) -> bool {
    t.media.len() >= n
        && t.media
            .iter()
            .rev()
            .take(n)
            .all(|m| m.mode == mode && media_matches_pattern(m))
}

const TWO_B_VIDEO: Mode = Mode {
    audio: AudioMode::G722_48,
    video: VideoMode::H261,
    channels: 2,
};

#[test]
fn capability_exchange_on_one_channel() {
    let mut call = vision_calls_gateway(17);
    call.auto_connect = None;
    assert!(
        call.run_until(300, settled),
        "exchange did not finish in 3 s"
    );

    let vision = call.caller.link.control();
    let gw = call.callee.link.control();
    assert_eq!(gw.remote_capabilities(), Some(&vision600_caps()));
    assert_eq!(vision.remote_capabilities(), Some(&gateway_caps()));

    // Without G.728 at the gateway, one channel is audio only.
    let one_b = Mode {
        audio: AudioMode::G722_48,
        video: VideoMode::Off,
        channels: 1,
    };
    assert!(call.run_until(50, |c| modes_are(c, one_b)));

    // Both sides followed the capability set rules.
    for t in [&call.caller, &call.callee] {
        check_bas_sequence(&sent_bas(t, 0)).unwrap_or_else(|e| panic!("{}: {e}", t.name));
        assert_eq!(
            t.events
                .iter()
                .filter(|e| **e == Event::CapabilityExchangeComplete)
                .count(),
            1
        );
    }
    call.run(20);
    assert!(media_ok(&call.caller, one_b, 10));
    assert!(media_ok(&call.callee, one_b, 10));
}

#[test]
fn g728_gives_video_on_one_channel() {
    let a = terminal("a", Role::Caller, vision600_caps());
    let b = terminal("b", Role::Callee, vision600_caps());
    let mut call = SimCall::new(a, b, 5);
    call.auto_connect = None;
    let mode = Mode {
        audio: AudioMode::G728,
        video: VideoMode::H261,
        channels: 1,
    };
    assert!(call.run_until(400, |c| modes_are(c, mode)));
    call.run(20);
    assert!(media_ok(&call.caller, mode, 10));
    assert!(media_ok(&call.callee, mode, 10));
}

#[test]
fn caller_adds_second_channel_with_differential_delay() {
    let mut call = vision_calls_gateway(17);
    // The second B-channel has 37 ms more delay than the first.
    call.auto_connect = Some(17 + 296);
    assert!(
        call.run_until(800, |c| modes_are(c, TWO_B_VIDEO)),
        "did not reach 2B: vision tx {:?}, gateway tx {:?}",
        call.caller.link.control().tx_mode(),
        call.callee.link.control().tx_mode()
    );
    assert!(call.caller.events.contains(&Event::RequestChannel(1)));
    assert!(!call
        .callee
        .events
        .iter()
        .any(|e| matches!(e, Event::RequestChannel(_))));
    assert!(call
        .callee
        .events
        .contains(&Event::ChannelNumber { ch: 1, number: 2 }));

    call.run(60);
    assert!(media_ok(&call.caller, TWO_B_VIDEO, 20));
    assert!(media_ok(&call.callee, TWO_B_VIDEO, 20));
    for t in [&call.caller, &call.callee] {
        check_bas_sequence(&sent_bas(t, 0)).unwrap_or_else(|e| panic!("{}: {e}", t.name));
        assert!(!t.events.iter().any(|e| matches!(e, Event::Fault(_))));
    }
}

#[test]
fn fast_update_and_escaped_indications() {
    let mut call = vision_calls_gateway(3);
    assert!(call.run_until(800, |c| modes_are(c, TWO_B_VIDEO)));
    // The gateway asks the Vision for an intra picture (RTCP FIR from SIP).
    call.callee
        .link
        .control_mut()
        .send_ci(ControlIndication::Vcu);
    call.caller
        .link
        .control_mut()
        .send_ci(ControlIndication::Vis);
    call.run(20);
    assert!(call
        .caller
        .events
        .contains(&Event::ControlIndication(ControlIndication::Vcu)));
    assert!(call
        .callee
        .events
        .contains(&Event::ControlIndication(ControlIndication::Vis)));
    // C&I does not disturb the mode.
    assert!(modes_are(&call, TWO_B_VIDEO));
}

#[test]
fn mode_switch_on_preference_change() {
    let mut call = vision_calls_gateway(3);
    assert!(call.run_until(800, |c| modes_are(c, TWO_B_VIDEO)));
    // The gateway turns its video off and prefers G.711.
    let prefs = Preferences {
        audio: vec![AudioMode::G711A],
        video: false,
        ..Preferences::default()
    };
    call.callee.link.control_mut().set_preferences(prefs);
    let gw_mode = Mode {
        audio: AudioMode::G711A,
        video: VideoMode::Off,
        channels: 2,
    };
    assert!(call.run_until(50, |c| {
        settled(c) && c.callee.link.control().tx_mode() == gw_mode
    }));
    // The Vision's own transmit mode is unchanged.
    assert_eq!(call.caller.link.control().tx_mode(), TWO_B_VIDEO);
    call.run(30);
    assert!(media_ok(&call.caller, gw_mode, 10));
}

#[test]
fn gateway_never_receives_a_mode_it_did_not_offer() {
    let mut call = vision_calls_gateway(3);
    call.run(1000);
    for e in &call.callee.events {
        if let Event::RxMode(m) = e {
            assert_ne!(m.audio, AudioMode::G728, "Vision sent G.728 to the gateway");
        }
    }
}

#[test]
fn survives_bit_errors() {
    let mut call = vision_calls_gateway(9);
    // 1 in 10^4: about 13 bit errors per second per direction.
    call.set_error_rate(0, 100);
    assert!(call.run_until(1500, |c| modes_are(c, TWO_B_VIDEO)));
    call.set_error_rate(1, 100);
    call.run(300);
    assert!(settled(&call));
}

#[test]
fn losing_the_second_channel_falls_back_to_one() {
    let mut call = vision_calls_gateway(3);
    assert!(call.run_until(800, |c| modes_are(c, TWO_B_VIDEO)));
    call.disconnect_channel(1);
    let one_b = Mode {
        audio: AudioMode::G722_48,
        video: VideoMode::Off,
        channels: 1,
    };
    assert!(call.run_until(50, |c| modes_are(c, one_b)));
    call.run(30);
    assert!(media_ok(&call.callee, one_b, 10));
}

#[test]
fn silent_second_channel_times_out() {
    let mut call = vision_calls_gateway(3);
    call.auto_connect = None;
    assert!(call.run_until(300, settled));
    // Only the Vision's side of channel 2 comes up; nothing arrives on it.
    call.caller.link.connect_channel(1);
    call.run(1100);
    assert!(call
        .caller
        .events
        .contains(&Event::Fault(Fault::ChannelTimeout(1))));
    assert!(call.caller.events.contains(&Event::DropChannel(1)));
    assert!(!call.caller.link.is_connected(1));
}

#[test]
fn redoes_exchange_after_losing_framing() {
    let mut call = vision_calls_gateway(3);
    assert!(call.run_until(800, |c| modes_are(c, TWO_B_VIDEO)));
    // Two seconds of garbage on channel 1 towards the gateway.
    call.set_error_rate(0, 500_000);
    call.run(200);
    call.set_error_rate(0, 0);
    assert!(call
        .callee
        .events
        .contains(&Event::Fault(Fault::AlignmentLost(0))));
    assert!(call.run_until(1500, |c| modes_are(c, TWO_B_VIDEO)));
}

/// H.242 §10.1.1: after T3 the gateway forces mode 0 (§9.3) before it
/// starts over, and both ends get back to 2B with video.
#[test]
fn forces_mode_0_after_losing_framing() {
    for delay in [3, 160] {
        let mut call = vision_calls_gateway(delay);
        assert!(call.run_until(800, |c| modes_are(c, TWO_B_VIDEO)));
        let before = sent_bas(&call.callee, 0).len();
        call.set_error_rate(0, 500_000);
        call.run(130);
        call.set_error_rate(0, 0);
        // The Vision is driven down to mode 0F on one channel...
        assert!(
            call.run_until(400, |c| modes_are(c, Mode::INITIAL)),
            "vision {:?}, gateway {:?}",
            call.caller.link.control().tx_mode(),
            call.callee.link.control().tx_mode()
        );
        // ... and comes back, over the same two channels.
        assert!(call.run_until(800, |c| modes_are(c, TWO_B_VIDEO)));
        call.run(60);
        assert!(media_ok(&call.callee, TWO_B_VIDEO, 20));
        assert!(!call.callee.events.contains(&Event::DropChannel(1)));

        // Sequence B, then the reduced set between two markers.
        let sent = &sent_bas(&call.callee, 0)[before..];
        let mark = sent
            .iter()
            .position(|&c| c == h242::codes::CAP_MARK)
            .unwrap();
        assert!(sent[..mark].contains(&h242::codes::AUDIO_ALAW_0F));
        assert!(sent[..mark].contains(&h242::codes::VIDEO_OFF));
        assert_eq!(
            sent[mark..mark + 4],
            [
                h242::codes::CAP_MARK,
                h242::codes::CAP_ALAW,
                h242::codes::cap_channels(1),
                h242::codes::CAP_MARK,
            ]
        );
    }
}

#[test]
fn capability_change_mid_call_is_answered_once() {
    let mut call = vision_calls_gateway(3);
    assert!(call.run_until(800, |c| modes_are(c, TWO_B_VIDEO)));
    let marks_before = |t: &SimTerminal| {
        sent_bas(t, 0)
            .iter()
            .filter(|&&c| c == h242::codes::CAP_MARK)
            .count()
    };
    let (v0, g0) = (marks_before(&call.caller), marks_before(&call.callee));
    // The gateway gains G.728 mid-call and announces it.
    call.callee
        .link
        .control_mut()
        .set_capabilities(vision600_caps());
    call.run(300);
    assert_eq!(
        call.caller.link.control().remote_capabilities(),
        Some(&vision600_caps())
    );
    // Each side sent a handful of sets, then stopped: no ping-pong.
    let (v1, g1) = (marks_before(&call.caller), marks_before(&call.callee));
    assert!(v1 > v0 && v1 - v0 < 6, "vision sent {} markers", v1 - v0);
    assert!(g1 > g0 && g1 - g0 < 6, "gateway sent {} markers", g1 - g0);
    call.run(300);
    assert_eq!(marks_before(&call.caller), v1);
    assert_eq!(marks_before(&call.callee), g1);
    for t in [&call.caller, &call.callee] {
        check_bas_sequence(&sent_bas(t, 0)).unwrap_or_else(|e| panic!("{}: {e}", t.name));
    }
}

#[test]
fn call_starts_with_initial_commands() {
    let mut call = vision_calls_gateway(3);
    call.run(60);
    let sent = sent_bas(&call.callee, 0);
    // About 450 ms of [1B][A-law] before the first capability marker.
    let first_mark = sent
        .iter()
        .position(|&c| c == h242::codes::CAP_MARK)
        .expect("sequence A started within 500 ms");
    assert!(
        (20..=25).contains(&first_mark),
        "first marker at {first_mark}"
    );
    assert!(sent[..first_mark]
        .iter()
        .all(|&c| c == h242::codes::rate(1) || c == h242::codes::AUDIO_ALAW_0F));
}

/// Every frame time is demultiplexed with the mode it was sent in, through
/// every mode change from mode 0F to 2B with video, including frames the
/// H.221 receiver holds back for multiframe numbering. (A mode command
/// applies from the next sub-multiframe, H.242.)
#[test]
fn mode_changes_apply_at_the_exact_frame() {
    for delay in [0, 37, 333] {
        let mut call = vision_calls_gateway(delay);
        assert!(call.run_until(3000, |c| modes_are(c, TWO_B_VIDEO)
            && media_ok(&c.callee, TWO_B_VIDEO, 50)));
        call.run(50);
        for t in [&call.caller, &call.callee] {
            let modes: std::collections::HashSet<_> = t.media.iter().map(|m| m.mode).collect();
            assert!(modes.len() >= 3, "{}: saw only {modes:?}", t.name);
            let bad = t.media.iter().filter(|m| !media_matches_pattern(m)).count();
            assert_eq!(
                bad, 0,
                "{}: {bad} frames demultiplexed in the wrong mode (delay {delay})",
                t.name
            );
        }
    }
}
