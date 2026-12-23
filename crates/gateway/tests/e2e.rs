//! End to end without hardware or Docker: a simulated Vision 600 on a
//! mock ISDN line calls through the gateway (H.221, H.242, G.728, H.261
//! BCH framing, RFC 4587, SIP and RTP over loopback UDP) to an echo peer,
//! and checks its own audio and video come back intact, and that fast
//! update requests cross between H.230 and SIP in both directions.
//!
//! Each test is a real-time call of several seconds.

use std::net::{SocketAddr, UdpSocket};
use std::time::Duration;

use gateway::sim::SimConfig;
use gateway::{echo, GatewayConfig};
use h242::AudioMode;
use sip::UaConfig;

fn free_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn log() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_test_writer()
        .try_init();
}

fn addr() -> SocketAddr {
    format!("127.0.0.1:{}", free_port()).parse().unwrap()
}

fn config(gw_addr: SocketAddr, echo_addr: SocketAddr, channels: u8) -> GatewayConfig {
    let ua = UaConfig {
        username: "100".into(),
        auth_username: None,
        password: String::new(),
        domain: "127.0.0.1".into(),
        proxy: echo_addr,
        local: gw_addr,
        display_name: Some("H.320 gateway".into()),
        register_expires: 300,
        user_agent: "h320-gateway-test".into(),
    };
    let mut cfg = GatewayConfig::new(ua, "127.0.0.1".parse().unwrap());
    cfg.register = false;
    cfg.rtp_bind = "127.0.0.1".parse().unwrap();
    cfg.max_channels = channels;
    cfg
}

/// The Vision dials the echo peer.
async fn call(channels: u8) {
    log();
    let gw_addr = addr();
    let echo_addr = addr();
    let echo_stats = echo::start(echo_addr, gw_addr).await.unwrap();
    let cfg = config(gw_addr, echo_addr, channels);
    let sim = SimConfig {
        dial: Some("600".into()),
        channels,
        duration: Duration::from_secs(8),
        vcu_at: Some(Duration::from_secs(5)),
        ..SimConfig::default()
    };
    let (report, stats) = gateway::run_sim_call(cfg, gw_addr, sim).await.unwrap();
    let echo = *echo_stats.lock().unwrap();
    println!("sim: {report:#?}");
    println!("gateway: {stats:#?}");
    println!("echo: {echo:#?}");
    if let Err(e) = report.check(channels, true) {
        panic!("{channels}B call failed: {e:#?}");
    }
    assert!(report.cleared, "call did not clear");
    assert_eq!(stats.calls_ended, 1);
    // The Vision's VCU reached the echo peer as RTCP.
    assert!(stats.vcu_from_isdn >= 1 && stats.keyframe_to_ip >= 1);
    assert!(
        echo.keyframe_rtcp_rx >= 1,
        "echo never saw the Vision's VCU"
    );
    // The echo's SIP INFO reached the Vision as VCU.
    assert!(stats.keyframe_from_ip_info >= 1 && stats.vcu_to_isdn >= 1);
    assert_eq!(stats.video.fec_lock_losses, 0);
    assert_eq!(stats.video.fec_uncorrectable, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn call_64k_through_echo() {
    call(1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn call_128k_through_echo() {
    call(2).await;
}

/// A SIP call to the Vision: the gateway places the ISDN call and, as the
/// calling H.320 terminal, adds the second B-channel itself.
async fn call_from_sip(channels: u8) {
    log();
    let gw_addr = addr();
    let caller_addr = addr();
    let cfg = config(gw_addr, caller_addr, channels);
    let sim = SimConfig {
        dial: None,
        channels,
        duration: Duration::from_secs(8),
        vcu_at: Some(Duration::from_secs(5)),
        ..SimConfig::default()
    };
    let gw = tokio::spawn(gateway::run_sim_call(cfg, gw_addr, sim));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let echo = echo::call(caller_addr, gw_addr, "100").await.unwrap();
    let (report, stats) = gw.await.unwrap().unwrap();
    println!("sim: {report:#?}");
    println!("gateway: {stats:#?}");
    println!("caller: {echo:#?}");
    if let Err(e) = report.check(channels, true) {
        panic!("{channels}B call from SIP failed: {e:#?}");
    }
    assert!(report.cleared, "call did not clear");
    assert!(
        echo.keyframe_rtcp_rx >= 1,
        "the Vision's VCU never reached SIP"
    );
    assert!(stats.vcu_to_isdn >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sip_calls_vision_64k() {
    call_from_sip(1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sip_calls_vision_128k() {
    call_from_sip(2).await;
}

/// A user picks high-quality audio in the Vision's menu during a 128K
/// call: the gateway follows, and video goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn call_128k_with_g722() {
    log();
    let gw_addr = addr();
    let echo_addr = addr();
    echo::start(echo_addr, gw_addr).await.unwrap();
    let sim = SimConfig {
        switch_audio: Some((Duration::from_secs(3), AudioMode::G722_48)),
        ..SimConfig::default()
    };
    let cfg = config(gw_addr, echo_addr, 2);
    let (report, stats) = gateway::run_sim_call(cfg, gw_addr, sim).await.unwrap();
    println!("sim: {report:#?}\ngateway: {stats:#?}");
    if let Err(e) = report.check(2, true) {
        panic!("128K call with G.722 failed: {e:#?}");
    }
    for m in [report.tx_mode, report.rx_mode] {
        let m = m.unwrap();
        assert_eq!((m.audio, m.channels), (AudioMode::G722_48, 2));
    }
}

/// The SIP side moves its media to other ports and from A-law to G.722
/// mid-call. The Vision's call goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn follows_a_reinvite() {
    log();
    let gw_addr = addr();
    let echo_addr = addr();
    let moves = echo::Move {
        at: Duration::from_secs(4),
        audio: sip::Codec::G722,
    };
    let echo_stats = echo::start_moving(echo_addr, gw_addr, Some(moves))
        .await
        .unwrap();
    let cfg = config(gw_addr, echo_addr, 2);
    let (report, stats) = gateway::run_sim_call(cfg, gw_addr, SimConfig::default())
        .await
        .unwrap();
    let echo = *echo_stats.lock().unwrap();
    println!("sim: {report:#?}\ngateway: {stats:#?}\necho: {echo:#?}");
    if let Err(e) = report.check(2, true) {
        panic!("call failed after the re-INVITE: {e:#?}");
    }
    assert_eq!(stats.renegotiations, 1);
    // About 4 s of 50 audio packets a second, and video.
    assert!(echo.audio_rx_moved > 100 && echo.video_rx_moved > 30);
}

/// An H.264 phone calls the Vision through the transcoder. The gateway asks
/// it for a keyframe when video starts, but answers the Vision's fast
/// update request with its own encoder.
///
/// (The simulated Vision's pictures are not real H.261, so nothing comes
/// back; `transcode::tests` covers that way.)
#[cfg(feature = "transcode")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h264_phone_calls_vision() {
    use gateway::transcode::payload::pack;
    use gateway::transcode::IpVideo;
    use sip::media::{MediaEvent, MediaSockets};
    use sip::sdp::{accept_answer, offer, MediaConfig, SessionDescription};
    use sip::Codec;

    log();
    let gw_addr = addr();
    let phone_addr = addr();
    let mut cfg = config(gw_addr, phone_addr, 2);
    cfg.video_pipeline = gateway::config::transcode_h264_vp8;
    // The second channel comes at 4 s.
    let sim = SimConfig {
        dial: None,
        duration: Duration::from_secs(9),
        vcu_at: Some(Duration::from_secs(5)),
        ..SimConfig::default()
    };
    let gw = tokio::spawn(gateway::run_sim_call(cfg, gw_addr, sim));
    tokio::time::sleep(Duration::from_millis(500)).await;

    let ua = config(phone_addr, gw_addr, 2).sip;
    let (ep, mut events) = sip::Endpoint::start(ua, phone_addr).await.unwrap();
    let mcfg = MediaConfig {
        video: vec![Codec::H264],
        ..MediaConfig::default()
    };
    let ip = phone_addr.ip();
    let sockets = MediaSockets::bind(ip, ip, 42000..42100, true)
        .await
        .unwrap();
    let sdp = offer(&mcfg, &sockets.local().unwrap(), 1, 1);
    ep.call("100", Some(sdp.to_text())).await.unwrap();
    let neg = loop {
        if let sip::Event::Answered { sdp: Some(s), .. } = events.recv().await.unwrap() {
            let s = SessionDescription::parse(&s).unwrap();
            break accept_answer(&mcfg, &s).unwrap();
        }
    };
    assert_eq!(neg.video.as_ref().unwrap().codec, Codec::H264);
    let (media, mut media_events) = sockets.start(&neg, "phone@test");

    let (w, h) = (320usize, 240usize);
    let mut enc = av::Encoder::new(av::EncoderConfig {
        codec: av::Codec::H264,
        width: w as u32,
        height: h as u32,
        fps: 15,
        bitrate: 400_000,
        gop: 1000,
        max_nal: 0,
    })
    .unwrap();
    let mut tick = tokio::time::interval(Duration::from_millis(66));
    let mut n = 0usize;
    // When the gateway asked for a keyframe, in pictures sent.
    let mut asked = Vec::new();
    let mut keyframe = false;
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let mut p = vec![128u8; w * h * 3 / 2];
                for (i, l) in p[..w * h].iter_mut().enumerate() {
                    *l = ((i % w + n * 5) % 200 + 20) as u8;
                }
                let ts = n as u32 * 6000;
                let coded = enc.encode(&p, i64::from(ts), keyframe).unwrap();
                keyframe = false;
                for c in coded {
                    let parts = pack(IpVideo::H264, &c.data, 1000);
                    let last = parts.len() - 1;
                    for (i, part) in parts.into_iter().enumerate() {
                        media.send_video(ts, i == last, part).await.unwrap();
                    }
                }
                n += 1;
            }
            Some(e) = media_events.recv() => {
                if matches!(e, MediaEvent::KeyframeRequested { .. }) {
                    asked.push(n);
                    keyframe = true;
                }
            }
            e = events.recv() => {
                if matches!(e, Some(sip::Event::Hangup { .. }) | None) {
                    break;
                }
            }
        }
    }
    let (report, stats) = gw.await.unwrap().unwrap();
    println!("sim: {report:#?}\ngateway: {stats:#?}\nasked after {asked:?} of {n} pictures");
    assert_eq!(report.channels_used, 2);
    assert_eq!(stats.vcu_from_isdn, 1);
    // Once when video started, not for the VCU.
    assert!(
        !asked.is_empty() && asked.iter().all(|&at| at < 30),
        "{asked:?}"
    );
    assert_eq!(stats.vcu_to_isdn, 0);
    let v = stats.video;
    assert_eq!(v.overflows, 0);
    // Over 5 s of video at 1B and 2B.
    assert!(v.h261_bits_to_isdn > 150_000, "{}", v.h261_bits_to_isdn);
}
