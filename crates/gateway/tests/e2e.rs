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
