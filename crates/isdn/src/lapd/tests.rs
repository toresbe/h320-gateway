use std::time::{Duration, Instant};

use super::frame::{Control, Cr, Frame, SKind, Side, UKind};
use super::*;

fn user(tei: u8, cr: Cr, control: Control) -> Vec<u8> {
    Frame::new(0, tei, cr, control).encode(Side::User)
}

fn u(kind: UKind, pf: bool) -> Control {
    Control::U { kind, pf }
}

fn s(kind: SKind, nr: u8, pf: bool) -> Control {
    Control::S { kind, nr, pf }
}

fn i(ns: u8, nr: u8, p: bool) -> Control {
    Control::I { ns, nr, p }
}

fn tei_request(ri: u16) -> Vec<u8> {
    Frame::new(63, 127, Cr::Command, u(UKind::Ui, false))
        .with_info(&[0x0f, (ri >> 8) as u8, ri as u8, 1, 0xff])
        .encode(Side::User)
}

/// Assign a TEI and bring its link up; returns the TEI.
fn up(l: &mut Lapd, now: Instant) -> u8 {
    let out = l.on_frame(&tei_request(0x1234), now);
    let tei = out.frames[0].info[4] >> 1;
    let out = l.on_frame(&user(tei, Cr::Command, u(UKind::Sabme, true)), now);
    assert_eq!(
        out.events,
        [DEvent::LinkUp {
            ces: tei as u16,
            tei: Some(tei)
        }]
    );
    tei
}

#[test]
fn identity_request_gets_the_first_automatic_tei() {
    let mut l = Lapd::new(LapdConfig::default());
    let now = Instant::now();
    let out = l.on_frame(&tei_request(0xbeef), now);
    assert_eq!(
        out.encoded_frames(),
        // SAPI 63, C/R 1 (network command), TEI 127, UI, MEI, Ri, type 2, Ai 64.
        [vec![0xfe, 0xff, 0x03, 0x0f, 0xbe, 0xef, 0x02, 0x81]]
    );
    // The next terminal gets 65.
    let out = l.on_frame(&tei_request(0x0001), now);
    assert_eq!(out.frames[0].info[4] >> 1, 65);
    assert_eq!(l.teis(), [64, 65]);
}

#[test]
fn sabme_brings_the_link_up_and_i_frames_are_acknowledged() {
    let mut l = Lapd::new(LapdConfig::default());
    let now = Instant::now();
    let out = l.on_frame(&tei_request(1), now);
    assert_eq!(out.frames.len(), 1);
    let out = l.on_frame(&user(64, Cr::Command, u(UKind::Sabme, true)), now);
    assert_eq!(out.encoded_frames(), [vec![0x00, 0x81, 0x73]]); // UA F
    assert_eq!(
        out.events,
        [DEvent::LinkUp {
            ces: 64,
            tei: Some(64)
        }]
    );

    let setup = [8, 1, 1, 5, 0xa1];
    let mut f = Frame::new(0, 64, Cr::Command, i(0, 0, false));
    f.info = setup.to_vec();
    let out = l.on_frame(&f.encode(Side::User), now);
    assert_eq!(
        out.events,
        [DEvent::Data {
            ces: 64,
            data: setup.to_vec()
        }]
    );
    assert_eq!(
        out.frames,
        [Frame::new(0, 64, Cr::Response, s(SKind::Rr, 1, false))]
    );
}

#[test]
fn network_sends_one_frame_at_a_time_and_waits_for_the_ack() {
    let mut l = Lapd::new(LapdConfig::default());
    let now = Instant::now();
    let tei = up(&mut l, now);
    let out = l.dl_data(tei as u16, &[1, 2, 3], now).unwrap();
    assert_eq!(out.frames.len(), 1);
    assert_eq!(out.frames[0].control, i(0, 0, false));
    assert_eq!(out.frames[0].cr, Cr::Command);
    assert_eq!(
        out.frames[0].encode(Side::Network)[..4],
        [0x02, 0x81, 0x00, 0x00]
    );
    // k = 1: the second waits.
    let out = l.dl_data(tei as u16, &[4, 5, 6], now).unwrap();
    assert!(out.frames.is_empty());
    let out = l.on_frame(&user(tei, Cr::Response, s(SKind::Rr, 1, false)), now);
    assert_eq!(out.frames.len(), 1);
    assert_eq!(out.frames[0].control, i(1, 0, false));
    assert_eq!(out.frames[0].info, [4, 5, 6]);
}

#[test]
fn t200_polls_then_retransmits_after_the_answer() {
    let cfg = LapdConfig::default();
    let mut l = Lapd::new(cfg.clone());
    let t0 = Instant::now();
    let tei = up(&mut l, t0);
    l.dl_data(tei as u16, &[9], t0).unwrap();
    let t1 = t0 + cfg.t200;
    assert_eq!(l.next_deadline(), Some(t1));
    let out = l.on_tick(t1);
    assert_eq!(
        out.frames,
        [Frame::new(0, tei, Cr::Command, s(SKind::Rr, 0, true))]
    );
    assert_eq!(l.link_state(tei), Some(LinkState::TimerRecovery));
    // The terminal never got the I-frame: it answers N(R) = 0.
    let out = l.on_frame(&user(tei, Cr::Response, s(SKind::Rr, 0, true)), t1);
    assert_eq!(l.link_state(tei), Some(LinkState::Established));
    assert_eq!(out.frames.len(), 1);
    assert_eq!(out.frames[0].control, i(0, 0, false));
    assert_eq!(out.frames[0].info, [9]);
}

#[test]
fn a_silent_peer_gets_the_link_reestablished() {
    let cfg = LapdConfig::default();
    let mut l = Lapd::new(cfg.clone());
    let mut t = Instant::now();
    let tei = up(&mut l, t);
    l.dl_data(tei as u16, &[9], t).unwrap();
    let mut polls = 0;
    let mut events = Vec::new();
    let mut sabme = false;
    for _ in 0..10 {
        t = l.next_deadline().unwrap();
        let out = l.on_tick(t);
        events.extend(out.events);
        for f in out.frames {
            match f.control {
                Control::S {
                    kind: SKind::Rr,
                    pf: true,
                    ..
                } => polls += 1,
                Control::U {
                    kind: UKind::Sabme, ..
                } => sabme = true,
                _ => {}
            }
        }
        if sabme {
            break;
        }
    }
    assert_eq!(polls, cfg.n200);
    assert!(sabme);
    assert_eq!(events, [DEvent::LinkDown { ces: tei as u16 }]);
    assert_eq!(l.link_state(tei), Some(LinkState::AwaitingEstablishment));
}

#[test]
fn idle_link_is_polled_after_t203() {
    let cfg = LapdConfig::default();
    let mut l = Lapd::new(cfg.clone());
    let t0 = Instant::now();
    let tei = up(&mut l, t0);
    assert_eq!(l.next_deadline(), Some(t0 + cfg.t203));
    let out = l.on_tick(t0 + cfg.t203);
    assert_eq!(
        out.frames,
        [Frame::new(0, tei, Cr::Command, s(SKind::Rr, 0, true))]
    );
    let out = l.on_frame(
        &user(tei, Cr::Response, s(SKind::Rr, 0, true)),
        t0 + cfg.t203,
    );
    assert!(out.frames.is_empty());
    assert_eq!(l.link_state(tei), Some(LinkState::Established));
}

#[test]
fn disc_releases_the_link() {
    let mut l = Lapd::new(LapdConfig::default());
    let now = Instant::now();
    let tei = up(&mut l, now);
    let out = l.on_frame(&user(tei, Cr::Command, u(UKind::Disc, true)), now);
    assert_eq!(
        out.frames,
        [Frame::new(0, tei, Cr::Response, u(UKind::Ua, true))]
    );
    assert_eq!(out.events, [DEvent::LinkDown { ces: tei as u16 }]);
    // TEI stays; the link is back in TEI-assigned state.
    assert_eq!(l.link_state(tei), Some(LinkState::TeiAssigned));
    assert!(l.next_deadline().is_none());
}

#[test]
fn data_on_a_down_link_establishes_it_first() {
    let mut l = Lapd::new(LapdConfig::default());
    let now = Instant::now();
    l.on_frame(&tei_request(7), now);
    let out = l.dl_data(64, &[1], now).unwrap();
    assert_eq!(
        out.frames,
        [Frame::new(0, 64, Cr::Command, u(UKind::Sabme, true))]
    );
    let out = l.on_frame(&user(64, Cr::Response, u(UKind::Ua, true)), now);
    assert_eq!(
        out.events,
        [DEvent::LinkUp {
            ces: 64,
            tei: Some(64)
        }]
    );
    assert_eq!(out.frames.len(), 1);
    assert_eq!(out.frames[0].control, i(0, 0, false));
    assert_eq!(out.frames[0].info, [1]);
    // Unknown TEI: no link.
    assert!(l.dl_data(99, &[1], now).is_none());
}

#[test]
fn out_of_sequence_i_frame_is_rejected_once() {
    let mut l = Lapd::new(LapdConfig::default());
    let now = Instant::now();
    let tei = up(&mut l, now);
    let out = l.on_frame(&user(tei, Cr::Command, i(1, 0, false)), now);
    assert!(out.events.is_empty());
    assert_eq!(
        out.frames,
        [Frame::new(0, tei, Cr::Response, s(SKind::Rej, 0, false))]
    );
    let out = l.on_frame(&user(tei, Cr::Command, i(2, 0, false)), now);
    assert!(out.frames.is_empty());
    let out = l.on_frame(&user(tei, Cr::Command, i(0, 0, false)), now);
    assert_eq!(out.events.len(), 1);
}

#[test]
fn unknown_tei_is_adopted_or_removed() {
    let now = Instant::now();
    let mut l = Lapd::new(LapdConfig::default());
    let out = l.on_frame(&user(64, Cr::Command, u(UKind::Sabme, true)), now);
    assert_eq!(
        out.events,
        [DEvent::LinkUp {
            ces: 64,
            tei: Some(64)
        }]
    );
    // The next request does not get 64.
    let out = l.on_frame(&tei_request(1), now);
    assert_eq!(out.frames[0].info[4] >> 1, 65);

    let mut l = Lapd::new(LapdConfig {
        adopt_unknown_tei: false,
        ..LapdConfig::default()
    });
    let out = l.on_frame(&user(64, Cr::Command, u(UKind::Sabme, true)), now);
    assert!(out.events.is_empty());
    assert_eq!(out.frames, [tei_management(TeiMessage::Remove, 0, 64)]);
}

#[test]
fn broadcast_is_a_ui_frame_to_the_group_tei() {
    let mut l = Lapd::new(LapdConfig::default());
    let out = l.dl_unitdata(&[8, 1, 2, 5]);
    assert_eq!(out.encoded_frames(), [vec![0x02, 0xff, 0x03, 8, 1, 2, 5]]);
}

#[test]
fn ui_from_a_terminal_is_unit_data() {
    let mut l = Lapd::new(LapdConfig::default());
    let now = Instant::now();
    let tei = up(&mut l, now);
    let f = Frame::new(0, tei, Cr::Command, u(UKind::Ui, false)).with_info(&[8, 0, 0x7b]);
    let out = l.on_frame(&f.encode(Side::User), now);
    assert_eq!(
        out.events,
        [DEvent::UnitData {
            ces: tei as u16,
            data: vec![8, 0, 0x7b]
        }]
    );
}

#[test]
fn verify_starts_a_check_and_silence_removes_the_tei() {
    let cfg = LapdConfig::default();
    let mut l = Lapd::new(cfg.clone());
    let t0 = Instant::now();
    let tei = up(&mut l, t0);
    let verify = Frame::new(63, 127, Cr::Command, u(UKind::Ui, false))
        .with_info(&[0x0f, 0, 0, 7, (tei << 1) | 1])
        .encode(Side::User);
    let out = l.on_frame(&verify, t0);
    assert_eq!(
        out.frames,
        [tei_management(TeiMessage::CheckRequest, 0, tei)]
    );
    let out = l.on_tick(t0 + cfg.t201);
    assert_eq!(
        out.frames,
        [tei_management(TeiMessage::CheckRequest, 0, tei)]
    );
    let out = l.on_tick(t0 + cfg.t201 * 2);
    assert_eq!(out.events, [DEvent::LinkDown { ces: tei as u16 }]);
    assert_eq!(out.frames.len(), 2);
    assert!(l.teis().is_empty());
}

#[test]
fn answered_check_keeps_the_tei() {
    let cfg = LapdConfig::default();
    let mut l = Lapd::new(cfg.clone());
    let t0 = Instant::now();
    let tei = up(&mut l, t0);
    let verify = Frame::new(63, 127, Cr::Command, u(UKind::Ui, false))
        .with_info(&[0x0f, 0, 0, 7, (tei << 1) | 1])
        .encode(Side::User);
    l.on_frame(&verify, t0);
    let resp = Frame::new(63, 127, Cr::Command, u(UKind::Ui, false))
        .with_info(&[0x0f, 0x55, 0x55, 5, (tei << 1) | 1])
        .encode(Side::User);
    l.on_frame(&resp, t0);
    let out = l.on_tick(t0 + cfg.t201);
    assert!(out.frames.is_empty());
    assert_eq!(l.teis(), [tei]);
}

#[test]
fn physical_down_releases_links_but_keeps_teis() {
    let mut l = Lapd::new(LapdConfig::default());
    let now = Instant::now();
    let tei = up(&mut l, now);
    let out = l.physical_down();
    assert_eq!(out.events, [DEvent::LinkDown { ces: tei as u16 }]);
    assert!(out.frames.is_empty());
    assert_eq!(l.teis(), [tei]);
    let _ = Duration::ZERO;
}
