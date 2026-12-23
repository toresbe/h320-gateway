//! `h320-gateway`: the H.320 to SIP gateway.
//!
//! ```text
//! # On the miniVigor (the first HFC-S USB adapter found; or name one with
//! # hfcsusb:PORT, such as hfcsusb:3-2, see `isdn_probe`):
//! h320-gateway --isdn hfcsusb --user 100 --password gw100 \
//!     --proxy 192.0.2.10:5060 --local-ip 192.0.2.20
//!
//! # Without hardware: a simulated Vision 600 dials 600 through Asterisk.
//! h320-gateway --isdn sim --user 100 --password gw100 \
//!     --proxy 172.30.0.10:5060 --local-ip 172.30.0.22 --sim-dial 600 --channels 2
//! ```
//!
//! With `--isdn sim` the program runs one simulated call, prints a
//! `RESULT` line and exits non-zero unless audio and video made the round
//! trip (see `gateway::sim`). Use `--sim-incoming` to have the simulated
//! Vision wait for a call from SIP instead.

use std::net::{IpAddr, SocketAddr};
use std::process::ExitCode;
use std::time::Duration;

use gateway::sim::SimConfig;
use gateway::{FastUpdateVia, GatewayConfig};
use sip::UaConfig;

struct Args {
    isdn: String,
    user: String,
    auth_user: Option<String>,
    password: String,
    domain: Option<String>,
    proxy: SocketAddr,
    local_ip: IpAddr,
    sip_port: u16,
    rtp_ports: (u16, u16),
    register: bool,
    dial_target: Option<String>,
    terminal_number: Option<String>,
    channels: u8,
    fast_update: FastUpdateVia,
    no_bit_reverse: bool,
    trace_bas: bool,
    overlap: bool,
    setup_hlc: bool,
    add_channel_delay_ms: Option<u64>,
    h261_cif: bool,
    video: gateway::config::PipelineFactory,
    sim_dial: Option<String>,
    sim_secs: u64,
    sim_vcu_at: Option<u64>,
    sim_no_hlc: bool,
    expect_fast_update: bool,
}

fn usage() -> ! {
    eprintln!(
        "usage: h320-gateway --isdn (hfcsusb[:PORT] | sim) --user U --password P \
         --proxy HOST:PORT --local-ip IP\n\
         \x20   [--auth-user U] [--domain D] [--sip-port 5060] [--rtp-ports 20000-20099]\n\
         \x20   [--no-register] [--dial-target N] [--terminal-number MSN] [--channels 1|2]\n\
         \x20   [--fast-update rtcp|info|both] [--no-bit-reverse] [--trace-bas] [--overlap] [--setup-hlc]\n\
         \x20   [--add-channel-delay MS]\n\
         \x20   [--video h261|h264|vp8]  (h264/vp8: transcode)\n\
         \x20   [--h261-cif]  (with --video h261: the far end decodes CIF even if its SDP does not say so)\n\
         \x20 simulation (--isdn sim):\n\
         \x20   [--sim-dial N | --sim-incoming] [--sim-secs 10] [--sim-vcu-at SECS]\n\
         \x20   [--sim-no-hlc] [--expect-fast-update]"
    );
    std::process::exit(2)
}

fn parse_args() -> Args {
    let mut it = std::env::args().skip(1);
    let mut a = Args {
        isdn: String::new(),
        user: String::new(),
        auth_user: None,
        password: String::new(),
        domain: None,
        proxy: "127.0.0.1:5060".parse().unwrap(),
        local_ip: "127.0.0.1".parse().unwrap(),
        sip_port: 5060,
        rtp_ports: (20000, 20099),
        register: true,
        dial_target: None,
        terminal_number: None,
        channels: 2,
        fast_update: FastUpdateVia::Rtcp,
        no_bit_reverse: false,
        trace_bas: false,
        overlap: false,
        setup_hlc: false,
        add_channel_delay_ms: None,
        h261_cif: false,
        video: gateway::config::passthrough,
        sim_dial: Some("600".into()),
        sim_secs: 10,
        sim_vcu_at: Some(5),
        sim_no_hlc: false,
        expect_fast_update: false,
    };
    while let Some(flag) = it.next() {
        let mut val = || it.next().unwrap_or_else(|| usage());
        match flag.as_str() {
            "--isdn" => a.isdn = val(),
            "--user" => a.user = val(),
            "--auth-user" => a.auth_user = Some(val()),
            "--password" => a.password = val(),
            "--domain" => a.domain = Some(val()),
            "--proxy" => a.proxy = val().parse().unwrap_or_else(|_| usage()),
            "--local-ip" => a.local_ip = val().parse().unwrap_or_else(|_| usage()),
            "--sip-port" => a.sip_port = val().parse().unwrap_or_else(|_| usage()),
            "--rtp-ports" => {
                let v = val();
                let (lo, hi) = v.split_once('-').unwrap_or_else(|| usage());
                a.rtp_ports = (
                    lo.parse().unwrap_or_else(|_| usage()),
                    hi.parse().unwrap_or_else(|_| usage()),
                );
            }
            "--no-register" => a.register = false,
            "--dial-target" => a.dial_target = Some(val()),
            "--terminal-number" => a.terminal_number = Some(val()),
            "--channels" => a.channels = val().parse().unwrap_or_else(|_| usage()),
            "--fast-update" => {
                a.fast_update = match val().as_str() {
                    "rtcp" => FastUpdateVia::Rtcp,
                    "info" => FastUpdateVia::Info,
                    "both" => FastUpdateVia::Both,
                    _ => usage(),
                }
            }
            "--no-bit-reverse" => a.no_bit_reverse = true,
            "--trace-bas" => a.trace_bas = true,
            "--overlap" => a.overlap = true,
            "--setup-hlc" => a.setup_hlc = true,
            "--add-channel-delay" => {
                a.add_channel_delay_ms = Some(val().parse().unwrap_or_else(|_| usage()))
            }
            "--video" => {
                a.video = match val().as_str() {
                    "h261" => gateway::config::passthrough,
                    #[cfg(feature = "transcode")]
                    "h264" => gateway::config::transcode_h264_vp8,
                    #[cfg(feature = "transcode")]
                    "vp8" => gateway::config::transcode_vp8_h264,
                    #[cfg(not(feature = "transcode"))]
                    "h264" | "vp8" => {
                        eprintln!("this build has no transcoder (feature \"transcode\")");
                        std::process::exit(2)
                    }
                    _ => usage(),
                }
            }
            "--h261-cif" => a.h261_cif = true,
            "--sim-dial" => a.sim_dial = Some(val()),
            "--sim-incoming" => a.sim_dial = None,
            "--sim-secs" => a.sim_secs = val().parse().unwrap_or_else(|_| usage()),
            "--sim-vcu-at" => a.sim_vcu_at = Some(val().parse().unwrap_or_else(|_| usage())),
            "--sim-no-hlc" => a.sim_no_hlc = true,
            "--expect-fast-update" => a.expect_fast_update = true,
            _ => usage(),
        }
    }
    if a.user.is_empty() || a.isdn.is_empty() || !(1..=2).contains(&a.channels) {
        usage();
    }
    a
}

fn gateway_config(a: &Args) -> GatewayConfig {
    let ua = UaConfig {
        username: a.user.clone(),
        auth_username: a.auth_user.clone(),
        password: a.password.clone(),
        domain: a.domain.clone().unwrap_or_else(|| a.proxy.ip().to_string()),
        proxy: a.proxy,
        local: SocketAddr::new(a.local_ip, a.sip_port),
        display_name: Some("H.320 gateway".into()),
        register_expires: 300,
        user_agent: concat!("h320-gateway/", env!("CARGO_PKG_VERSION")).into(),
    };
    let mut cfg = GatewayConfig::new(ua, a.local_ip);
    cfg.register = a.register;
    cfg.rtp_ports = a.rtp_ports.0..a.rtp_ports.1;
    cfg.dial_target = a.dial_target.clone();
    cfg.terminal_number = a.terminal_number.clone();
    cfg.max_channels = a.channels;
    cfg.fast_update_to_ip = a.fast_update;
    cfg.trace_bas = a.trace_bas;
    cfg.video_pipeline = a.video;
    cfg.setup_hlc = a.setup_hlc;
    if a.h261_cif {
        // MPI 2, 15 pictures a second, is also what the Vision sends.
        cfg.h261_assume = "CIF=2;QCIF=1".into();
    }
    if let Some(ms) = a.add_channel_delay_ms {
        cfg.add_channel_delay_ms = ms;
    }
    cfg
}

async fn shutdown_signal() {
    // SIGTERM too (kill, systemd), so calls are cleared with BYE rather
    // than left hanging at the far end.
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let a = parse_args();
    let cfg = gateway_config(&a);
    let sip_bind = SocketAddr::new(IpAddr::from([0, 0, 0, 0]), a.sip_port);

    if a.isdn == "sim" {
        let sim = SimConfig {
            dial: a.sim_dial.clone(),
            channels: a.channels,
            duration: Duration::from_secs(a.sim_secs),
            vcu_at: a.sim_vcu_at.map(Duration::from_secs),
            hlc: !a.sim_no_hlc,
            trace_bas: a.trace_bas,
            ..SimConfig::default()
        };
        let (report, stats) = match gateway::run_sim_call(cfg, sip_bind, sim).await {
            Ok(x) => x,
            Err(e) => {
                eprintln!("cannot start: {e}");
                return ExitCode::FAILURE;
            }
        };
        tracing::info!("simulated Vision: {report:#?}");
        tracing::info!("gateway: {stats:#?}");
        let mode = |m: Option<h242::Mode>| {
            m.map(|m| format!("{:?}+{:?}@{}B", m.audio, m.video, m.channels))
                .unwrap_or_else(|| "-".into())
        };
        println!(
            "RESULT channels={} tx={} rx={} audio_rx={} tone_ok={} pictures_sent={} pictures_ok={} \
             gobs_bad={} vcu_sent={} vcu_rx={} fast_update_pictures={} gw_keyframe_to_ip={} \
             gw_keyframe_from_ip={}/{} cleared={}",
            report.channels_used,
            mode(report.tx_mode),
            mode(report.rx_mode),
            report.audio_frames_rx,
            report.tone_frames_ok,
            report.pictures_sent,
            report.pictures_ok,
            report.gobs_bad,
            report.vcu_sent,
            report.vcu_rx,
            report.fast_update_pictures_rx,
            stats.keyframe_to_ip,
            stats.keyframe_from_ip_rtcp,
            stats.keyframe_from_ip_info,
            report.cleared,
        );
        return match report.check(a.channels, a.expect_fast_update) {
            Ok(()) => {
                println!("PASS");
                ExitCode::SUCCESS
            }
            Err(problems) => {
                for p in problems {
                    eprintln!("FAIL: {p}");
                }
                ExitCode::FAILURE
            }
        };
    }

    #[cfg(target_os = "linux")]
    if a.isdn == "hfcsusb" || a.isdn.starts_with("hfcsusb:") {
        use isdn::hfcsusb;
        use isdn::nt::{NtConfig, NtPort};
        let which = a.isdn.strip_prefix("hfcsusb:");
        let (dev, model) = match hfcsusb::find(which) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        };
        let chip = match hfcsusb::HfcsUsb::open(
            &dev,
            hfcsusb::HfcConfig {
                reverse_b_bits: !a.no_bit_reverse,
                ..hfcsusb::HfcConfig::default()
            },
        ) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("cannot open {} at USB {}: {e}", model.name, dev.port);
                return ExitCode::FAILURE;
            }
        };
        // NtConfig holds layer 1 active (the Vision 600 waits for the
        // network to activate it) with T1 = 1.6 s.
        let port = match NtPort::new(chip, NtConfig::default()) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("cannot start the ISDN port: {e}");
                return ExitCode::FAILURE;
            }
        };
        tracing::info!("ISDN: {} at USB {} in NT mode", model.name, dev.port);
        // Terminals such as the Vision 600 send the whole number in SETUP
        // without Sending Complete. Waiting for more digits would hold
        // every call (and every added channel) for T302, 15 s, so a number
        // in SETUP is taken as complete. --overlap waits instead.
        let mut dss1 = isdn::dss1::Config::default();
        if !a.overlap {
            dss1.number_complete = Some(Box::new(|_| true));
        }
        let gw = match gateway::start(cfg, port, dss1, sip_bind).await {
            Ok(g) => g,
            Err(e) => {
                eprintln!("cannot start: {e}");
                return ExitCode::FAILURE;
            }
        };
        shutdown_signal().await;
        tracing::info!("shutting down");
        gw.stop().await;
        return ExitCode::SUCCESS;
    }
    usage()
}
