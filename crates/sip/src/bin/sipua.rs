//! `sipua`: a test user agent for the Asterisk rig.
//!
//! It registers, then either calls a number or waits for a call, sends a
//! 1 kHz PCMA tone and synthetic H.261-sized video packets, asks for a
//! picture update over RTCP and over SIP INFO, and prints what it got back.
//!
//! ```text
//! sipua --user 100 --password pw --proxy 172.30.0.10:5060 --local-ip 172.30.0.20 --call 200
//! sipua --user 200 --password pw --proxy 172.30.0.10:5060 --local-ip 172.30.0.21 --answer
//! ```
//!
//! With `--expect-media` it exits non-zero unless audio and video arrived
//! and the far end's picture update request reached it.

use std::net::{IpAddr, SocketAddr};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use sip::media::{Kind, MediaEvent, MediaSockets};
use sip::sdp::{self, MediaConfig, SessionDescription};
use sip::ua::{Event, UaConfig};
use sip::{alaw, Endpoint};
use tokio::time::{interval, sleep, timeout};

struct Args {
    user: String,
    password: String,
    domain: Option<String>,
    proxy: SocketAddr,
    local_ip: IpAddr,
    sip_port: u16,
    rtp_ports: (u16, u16),
    call: Option<String>,
    duration: Duration,
    expect_media: bool,
    /// Local UDP port to take real video from: RTP packets sent there (for
    /// example by ffmpeg's RTP muxer) are relayed as this call's video.
    video_in: Option<u16>,
    /// Local UDP port to take real audio from: RTP PCMA (20 ms packets)
    /// sent there is relayed instead of the test tone.
    audio_in: Option<u16>,
    /// Video codec to offer and accept.
    video_codec: sip::Codec,
}

fn usage() -> ! {
    eprintln!(
        "usage: sipua --user U --password P --proxy HOST:PORT --local-ip IP \
         [--domain D] [--sip-port 5060] [--rtp-ports 20000-20099] \
         (--call NUMBER | --answer) [--duration SECS] [--expect-media] [--video-in PORT] \
         [--audio-in PORT] [--video-codec h261|h264|vp8]"
    );
    std::process::exit(2)
}

fn parse_args() -> Args {
    let mut it = std::env::args().skip(1);
    let mut a = Args {
        user: String::new(),
        password: String::new(),
        domain: None,
        proxy: "127.0.0.1:5060".parse().unwrap(),
        local_ip: "127.0.0.1".parse().unwrap(),
        sip_port: 5060,
        rtp_ports: (20000, 20099),
        call: None,
        duration: Duration::from_secs(10),
        expect_media: false,
        video_in: None,
        audio_in: None,
        video_codec: sip::Codec::H261,
    };
    let mut answer = false;
    while let Some(flag) = it.next() {
        let mut val = || it.next().unwrap_or_else(|| usage());
        match flag.as_str() {
            "--user" => a.user = val(),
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
            "--call" => a.call = Some(val()),
            "--answer" => answer = true,
            "--duration" => {
                a.duration = Duration::from_secs(val().parse().unwrap_or_else(|_| usage()))
            }
            "--expect-media" => a.expect_media = true,
            "--video-in" => a.video_in = Some(val().parse().unwrap_or_else(|_| usage())),
            "--audio-in" => a.audio_in = Some(val().parse().unwrap_or_else(|_| usage())),
            "--video-codec" => {
                a.video_codec = match val().as_str() {
                    "h261" => sip::Codec::H261,
                    "h264" => sip::Codec::H264,
                    "vp8" => sip::Codec::Vp8,
                    _ => usage(),
                }
            }
            _ => usage(),
        }
    }
    if a.user.is_empty() || (a.call.is_some() == answer) {
        usage();
    }
    a
}

#[derive(Default, Debug)]
struct Tally {
    audio_rx: u32,
    video_rx: u32,
    tone_ok: u32,
    rtcp_rx: u32,
    keyframe_rtcp: u32,
    keyframe_info: u32,
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args = parse_args();
    let cfg = UaConfig {
        username: args.user.clone(),
        auth_username: None,
        password: args.password.clone(),
        domain: args
            .domain
            .clone()
            .unwrap_or_else(|| args.proxy.ip().to_string()),
        proxy: args.proxy,
        local: SocketAddr::new(args.local_ip, args.sip_port),
        display_name: Some(format!("sipua {}", args.user)),
        register_expires: 300,
        user_agent: "h320-gateway-sipua/0.1".into(),
    };
    let (ep, mut events) = match Endpoint::start(
        cfg,
        SocketAddr::new("0.0.0.0".parse().unwrap(), args.sip_port),
    )
    .await
    {
        Ok(x) => x,
        Err(e) => {
            eprintln!("cannot start SIP endpoint: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Register, retrying while Asterisk starts up.
    let registered = timeout(Duration::from_secs(60), async {
        loop {
            ep.register();
            match events.recv().await {
                Some(Event::Registered { expires }) => return Some(expires),
                Some(Event::RegistrationFailed { status }) => {
                    tracing::warn!("registration failed ({status}), retrying");
                    sleep(Duration::from_secs(2)).await;
                }
                Some(_) => {}
                None => return None,
            }
        }
    })
    .await;
    match registered {
        Ok(Some(e)) => tracing::info!("registered as {} for {e} s", args.user),
        _ => {
            eprintln!("registration failed");
            return ExitCode::FAILURE;
        }
    }

    let media_cfg = MediaConfig {
        video: vec![args.video_codec],
        // Relayed audio is A-law as it comes.
        audio: if args.audio_in.is_some() {
            vec![sip::Codec::Pcma]
        } else {
            MediaConfig::default().audio
        },
        ..MediaConfig::default()
    };
    let sockets = match MediaSockets::bind(
        "0.0.0.0".parse().unwrap(),
        args.local_ip,
        args.rtp_ports.0..args.rtp_ports.1,
        true,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cannot bind RTP ports: {e}");
            return ExitCode::FAILURE;
        }
    };
    let local = sockets.local().unwrap();
    let session_id = rand_id();

    // Set up the call.
    let (call, negotiated) = if let Some(target) = &args.call {
        let offer = sdp::offer(&media_cfg, &local, session_id, 1);
        let call = ep.call(target, Some(offer.to_text())).await.unwrap();
        tracing::info!("calling {target}");
        loop {
            match timeout(Duration::from_secs(30), events.recv()).await {
                Ok(Some(Event::Answered { sdp: Some(s), .. })) => {
                    let neg = SessionDescription::parse(&s)
                        .and_then(|a| sdp::accept_answer(&media_cfg, &a));
                    match neg {
                        Ok(n) => break (call, n),
                        Err(e) => {
                            eprintln!("bad answer: {e}");
                            ep.hangup(call);
                            return ExitCode::FAILURE;
                        }
                    }
                }
                Ok(Some(Event::CallFailed { status, .. })) => {
                    eprintln!("call failed: {status}");
                    return ExitCode::FAILURE;
                }
                Ok(Some(e)) => tracing::info!("{e:?}"),
                _ => {
                    eprintln!("no answer");
                    return ExitCode::FAILURE;
                }
            }
        }
    } else {
        tracing::info!("waiting for a call");
        loop {
            match events.recv().await {
                Some(Event::IncomingCall {
                    call, from, offer, ..
                }) => {
                    tracing::info!("call from {from}");
                    let offer = offer.as_deref().map(SessionDescription::parse);
                    let Some(Ok(offer)) = offer else {
                        ep.reject(call, 488);
                        continue;
                    };
                    match sdp::answer(&offer, &media_cfg, &local, session_id) {
                        Ok((ans, neg)) => {
                            ep.ringing(call);
                            sleep(Duration::from_millis(300)).await;
                            ep.answer(call, ans.to_text());
                            break (call, neg);
                        }
                        Err(e) => {
                            tracing::warn!("rejecting: {e}");
                            ep.reject(call, 488);
                        }
                    }
                }
                Some(_) => {}
                None => return ExitCode::FAILURE,
            }
        }
    };
    tracing::info!(
        "media: audio {:?}, video {:?}",
        negotiated.audio.as_ref().map(|s| (s.codec, s.remote_rtp)),
        negotiated
            .video
            .as_ref()
            .map(|s| (s.codec, s.remote_rtp, s.fir, s.pli))
    );

    let (media, mut media_events) =
        sockets.start(&negotiated, &format!("{}@{}", args.user, args.local_ip));
    let caller = args.call.is_some();
    let mut tally = Tally::default();
    let mut audio_tick = interval(Duration::from_millis(20));
    let mut video_tick = interval(Duration::from_millis(100));
    let started = Instant::now();
    // A call whose far end is gone (no BYE came) sends no more RTP.
    let mut last_rx = Instant::now();
    const RTP_TIMEOUT: Duration = Duration::from_secs(10);
    let (mut audio_ts, mut video_ts, mut phase) = (0u32, 0u32, 0f64);
    let (mut sent_fir, mut sent_info) = (false, false);
    let mut ended_by_remote = false;
    let video_in = match args.video_in {
        Some(port) => match tokio::net::UdpSocket::bind(("127.0.0.1", port)).await {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("cannot bind video input port {port}: {e}");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };
    let mut vbuf = vec![0u8; 2048];
    let audio_in = match args.audio_in {
        Some(port) => match tokio::net::UdpSocket::bind(("127.0.0.1", port)).await {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("cannot bind audio input port {port}: {e}");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };
    let mut abuf = vec![0u8; 2048];

    loop {
        tokio::select! {
            r = async { audio_in.as_ref().unwrap().recv(&mut abuf).await }, if audio_in.is_some() => {
                if let Ok(n) = r {
                    if let Some((_, _, payload)) = rtp_payload(&abuf[..n]) {
                        let _ = media.send_audio(audio_ts, false, payload.to_vec()).await;
                        audio_ts = audio_ts.wrapping_add(payload.len() as u32);
                    }
                }
            }
            _ = audio_tick.tick(), if audio_in.is_none() => {
                let payload: Vec<u8> = (0..160).map(|_| {
                    phase += 2.0 * std::f64::consts::PI * 1000.0 / 8000.0;
                    alaw::encode((phase.sin() * 8000.0) as i16)
                }).collect();
                let _ = media.send_audio(audio_ts, audio_ts == 0, payload).await;
                audio_ts = audio_ts.wrapping_add(160);
            }
            r = async { video_in.as_ref().unwrap().recv(&mut vbuf).await }, if video_in.is_some() => {
                if let Ok(n) = r {
                    if let Some((ts, marker, payload)) = rtp_payload(&vbuf[..n]) {
                        let _ = media.send_video(ts, marker, payload.to_vec()).await;
                    }
                }
            }
            _ = video_tick.tick(), if video_in.is_none() => {
                // Three packets per picture at 10 fps. The payload is not
                // real H.261: Asterisk relays video without looking at it.
                for i in 0..3u8 {
                    let mut p = vec![0u8; 400];
                    p[4] = i;
                    let _ = media.send_video(video_ts, i == 2, p).await;
                }
                video_ts = video_ts.wrapping_add(9000);
            }
            ev = media_events.recv() => match ev.inspect(|_| last_rx = Instant::now()) {
                Some(MediaEvent::Rtp(Kind::Audio, p)) => {
                    tally.audio_rx += 1;
                    if tone_present(&p.payload) {
                        tally.tone_ok += 1;
                    }
                }
                Some(MediaEvent::Rtp(Kind::Video, _)) => tally.video_rx += 1,
                Some(MediaEvent::KeyframeRequested { fir }) => {
                    tracing::info!("picture update request over RTCP ({})", if fir { "FIR" } else { "PLI" });
                    tally.keyframe_rtcp += 1;
                }
                Some(MediaEvent::Rtcp(..)) => tally.rtcp_rx += 1,
                None => break,
            },
            ev = events.recv() => match ev {
                Some(Event::VideoUpdateRequested { .. }) => {
                    tracing::info!("picture update request over SIP INFO");
                    tally.keyframe_info += 1;
                }
                Some(Event::Hangup { by_remote: true, .. }) => {
                    ended_by_remote = true;
                    break;
                }
                Some(Event::IncomingCall { call, .. }) => {
                    tracing::info!("busy: rejecting a second call");
                    ep.reject(call, 486);
                }
                Some(Event::ReInvite { call, .. }) => ep.answer_reinvite(call, None),
                Some(e) => tracing::info!("{e:?}"),
                None => break,
            },
        }
        if last_rx.elapsed() > RTP_TIMEOUT {
            tracing::warn!("no RTP for {RTP_TIMEOUT:?}: ending the call");
            break;
        }
        let t = started.elapsed();
        if caller && !sent_fir && t > Duration::from_secs(2) {
            sent_fir = true;
            tracing::info!("sending RTCP picture update request");
            media.request_keyframe().await;
        }
        if caller && !sent_info && t > Duration::from_secs(4) {
            sent_info = true;
            tracing::info!("sending SIP INFO picture update request");
            ep.request_video_update(call);
        }
        if caller && t > args.duration {
            break;
        }
        if !caller && t > args.duration + Duration::from_secs(20) {
            break;
        }
    }
    let secs = started.elapsed().as_secs_f64();
    media.close().await;
    if !ended_by_remote {
        ep.hangup(call);
        sleep(Duration::from_millis(500)).await;
    }
    ep.unregister();
    sleep(Duration::from_millis(300)).await;

    println!(
        "RESULT user={} secs={secs:.1} audio_rx={} tone_ok={} video_rx={} rtcp_rx={} keyframe_rtcp={} keyframe_info={}",
        args.user, tally.audio_rx, tally.tone_ok, tally.video_rx, tally.rtcp_rx, tally.keyframe_rtcp, tally.keyframe_info
    );
    if args.expect_media {
        let expected_audio = (secs * 50.0 * 0.5) as u32;
        let mut ok = true;
        if tally.audio_rx < expected_audio || tally.tone_ok * 10 < tally.audio_rx * 9 {
            eprintln!(
                "FAIL: audio ({} packets, {} with tone, wanted {expected_audio})",
                tally.audio_rx, tally.tone_ok
            );
            ok = false;
        }
        if tally.video_rx == 0 {
            eprintln!("FAIL: no video");
            ok = false;
        }
        // Only the answering side is asked for pictures.
        if !caller && tally.keyframe_rtcp + tally.keyframe_info == 0 {
            eprintln!("FAIL: picture update request never arrived");
            ok = false;
        }
        if !ok {
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

fn rand_id() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(1)
}

/// True if a 20 ms A-law packet holds a 1 kHz tone: correlate with 1 kHz
/// sine and cosine and compare against total energy.
fn tone_present(payload: &[u8]) -> bool {
    let (mut s, mut c, mut e) = (0f64, 0f64, 0f64);
    for (i, &b) in payload.iter().enumerate() {
        let x = alaw::decode(b) as f64;
        let w = 2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 8000.0;
        s += x * w.sin();
        c += x * w.cos();
        e += x * x;
    }
    let n = payload.len().max(1) as f64;
    let tone = (s * s + c * c) * 2.0 / n;
    e > 0.0 && tone / e > 0.8
}

/// Timestamp, marker and payload of one RTP packet (RFC 3550 5.1), or
/// None if it is malformed.
fn rtp_payload(p: &[u8]) -> Option<(u32, bool, &[u8])> {
    if p.len() < 12 || p[0] >> 6 != 2 {
        return None;
    }
    let marker = p[1] & 0x80 != 0;
    let ts = u32::from_be_bytes([p[4], p[5], p[6], p[7]]);
    let mut off = 12 + 4 * (p[0] & 0x0f) as usize;
    if p[0] & 0x10 != 0 {
        let ext = p.get(off + 2..off + 4)?;
        off += 4 + 4 * u16::from_be_bytes([ext[0], ext[1]]) as usize;
    }
    let mut end = p.len();
    if p[0] & 0x20 != 0 {
        end = end.checked_sub(*p.last()? as usize)?;
    }
    p.get(off..end).map(|pl| (ts, marker, pl))
}
