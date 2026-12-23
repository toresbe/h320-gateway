//! A real capture: the first 8 s of the Vision 600's initial channel when
//! the gateway called it (raw B-channel octets, as received).

use h242::sim::vision600_caps;
use h242::{AudioMode, Config, Link, Role};

const CAPTURE: &[u8] = include_bytes!("data/vision600-call-start-b1.raw");

#[test]
fn audio_is_unsettled_until_the_mode_command_after_the_capabilities() {
    let mut link = Link::new(Config::new(Role::Caller, vision600_caps()));
    let mut media = Vec::new();
    for chunk in CAPTURE.chunks(80) {
        link.push_rx(0, chunk);
        while let Some(m) = link.poll_media() {
            media.push(m);
        }
    }
    // Frames 117-140 already carry G.728 while the last audio command
    // still says G.711 (the Vision's BAS was busy with its capability
    // set). They must not count as settled audio.
    let first = media.iter().position(|m| m.settled).expect("settles");
    assert!(first >= 130, "settled from media frame {first}");
    assert_eq!(media[first].mode.audio, AudioMode::G728);
    assert!(media[first..].iter().all(|m| m.settled));
}

/// The capture settles what the text of H.221 leaves to interpretation.
#[test]
fn real_framing_and_capabilities() {
    use h221::{Receiver, RxEvent};
    let mut rx = Receiver::new();
    rx.push(CAPTURE);
    let mut bas = 0;
    for e in rx.drain() {
        match e {
            RxEvent::Bas { corrected, .. } => {
                assert_eq!(corrected, 0);
                bas += 1;
            }
            // The Vision does not use CRC-4 (all C bits are 1), so there
            // is nothing to check.
            RxEvent::Crc { .. } => panic!("CRC-4 checked"),
            _ => {}
        }
    }
    assert!(bas > 390, "only {bas} BAS codes");

    let mut link = Link::new(Config::new(Role::Caller, vision600_caps()));
    link.push_rx(0, CAPTURE);
    assert_eq!(
        link.control().remote_capabilities(),
        Some(&vision600_caps())
    );
}

#[test]
fn a_later_capability_set_unsettles_audio_until_the_next_audio_command() {
    // Two links back to back: "far" stands in for the Vision.
    let mut far = Link::new(Config::new(Role::Caller, vision600_caps()));
    let mut us = Link::new(Config::new(Role::Callee, vision600_caps()));
    let audio = [0xD5u8; 80];
    let mut log = Vec::new();
    let step = |far: &mut Link, us: &mut Link, log: &mut Vec<bool>| {
        let f = far.tx_frames(&audio, &mut std::iter::repeat(true));
        let u = us.tx_frames(&audio, &mut std::iter::repeat(true));
        if let Some(f) = &f[0] {
            us.push_rx(0, f);
        }
        if let Some(u) = &u[0] {
            far.push_rx(0, u);
        }
        while let Some(m) = us.poll_media() {
            log.push(m.settled);
        }
        while far.poll_media().is_some() {}
    };
    for _ in 0..600 {
        step(&mut far, &mut us, &mut log);
    }
    assert_eq!(log.last(), Some(&true), "settles after mode initialization");
    let before = log.len();
    far.control_mut().set_capabilities(vision600_caps());
    for _ in 0..600 {
        step(&mut far, &mut us, &mut log);
    }
    let after = &log[before..];
    let first_off = after
        .iter()
        .position(|s| !s)
        .expect("unsettled during the new set");
    assert!(after[first_off..].contains(&true), "settles again");
    assert_eq!(log.last(), Some(&true));
}
