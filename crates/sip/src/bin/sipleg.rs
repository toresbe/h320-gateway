//! `sipleg`: one SIP call leg, driven over stdin/stdout, with its media
//! relayed to and from local UDP ports.
//!
//! It is the SIP half of a bridge to some other call system (the Telegram
//! bridge, for one). The other half runs ffmpeg against the relay ports and
//! steers the call with one-line text commands.
//!
//! ```text
//! sipleg --user 28 --password pw --proxy 192.168.2.31:5060 --local-ip 192.168.2.220 \
//!        --sip-port 5084 --rtp-ports 41700-41799 --relay-base 41800
//! ```
//!
//! Relay ports on 127.0.0.1, from `--relay-base` B:
//!
//! * B: audio to send, as raw codec bytes (A-law, µ-law or G.722) in any
//!   datagram size. They go out in 20 ms RTP packets.
//! * B+2: video to send, as RTP packets (for example from ffmpeg's RTP
//!   muxer). Header fields are rewritten; payload, timestamp and marker kept.
//! * B+4: received audio goes here as raw codec bytes, one datagram per packet.
//! * B+6: received video goes here as whole RTP packets, payload type kept.
//!
//! Commands on stdin, one per line:
//!
//! * `dial TARGET`, `answer`, `reject [CODE]`, `hangup`
//! * `keyframe`: ask the SIP far end for a full picture
//!
//! Events on stdout, one per line:
//!
//! * `registered`, `regfailed STATUS`
//! * `incoming FROM_USER TO_USER`: a call came in and is ringing
//! * `ringing`: the dialled party is alerting
//! * `media audio=CODEC video=CODEC vpt=PT fmtp=FMTP`: media is up (`-` for none)
//! * `ended REASON`: `remote`, `local`, `failed CODE`, `timeout` or `error`
//! * `keyframe`: the SIP far end asked for a full picture
//! * `busy`: a command came while it could not be carried out

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use sip::media::{Kind, MediaEvent, MediaSession, MediaSockets};
use sip::sdp::{self, MediaConfig, Negotiated, SessionDescription};
use sip::ua::{CallHandle, Event, UaConfig};
use sip::Endpoint;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::{interval, sleep, MissedTickBehavior};

struct Args {
    user: String,
    password: String,
    domain: Option<String>,
    proxy: SocketAddr,
    local_ip: IpAddr,
    sip_port: u16,
    rtp_ports: (u16, u16),
    relay_base: u16,
    video_codecs: Vec<sip::Codec>,
    audio_codecs: Vec<sip::Codec>,
    display_name: String,
}

fn usage() -> ! {
    eprintln!(
        "usage: sipleg --user U --password P --proxy HOST:PORT --local-ip IP \
         [--domain D] [--sip-port 5060] [--rtp-ports 20000-20099] [--relay-base 41800] \
         [--video h264,vp8] [--audio g722,pcma,pcmu] [--display-name NAME]\n\
         The password may also come from the SIPLEG_PASSWORD environment variable."
    );
    std::process::exit(2)
}

fn codec(name: &str) -> sip::Codec {
    match name {
        "h261" => sip::Codec::H261,
        "h264" => sip::Codec::H264,
        "vp8" => sip::Codec::Vp8,
        "pcma" => sip::Codec::Pcma,
        "pcmu" => sip::Codec::Pcmu,
        "g722" => sip::Codec::G722,
        _ => usage(),
    }
}

fn parse_args() -> Args {
    let mut it = std::env::args().skip(1);
    let mut a = Args {
        user: String::new(),
        password: std::env::var("SIPLEG_PASSWORD").unwrap_or_default(),
        domain: None,
        proxy: "127.0.0.1:5060".parse().unwrap(),
        local_ip: "127.0.0.1".parse().unwrap(),
        sip_port: 5060,
        rtp_ports: (20000, 20099),
        relay_base: 41800,
        video_codecs: vec![sip::Codec::H264],
        audio_codecs: vec![sip::Codec::G722, sip::Codec::Pcma, sip::Codec::Pcmu],
        display_name: String::new(),
    };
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
            "--relay-base" => a.relay_base = val().parse().unwrap_or_else(|_| usage()),
            "--video" => a.video_codecs = val().split(',').map(codec).collect(),
            "--audio" => a.audio_codecs = val().split(',').map(codec).collect(),
            "--display-name" => a.display_name = val(),
            _ => usage(),
        }
    }
    if a.user.is_empty() || a.video_codecs.iter().any(|c| !c.is_video()) {
        usage();
    }
    if a.display_name.is_empty() {
        a.display_name = format!("sipleg {}", a.user);
    }
    a
}

/// Print one event line for the controlling process.
fn emit(line: &str) {
    println!("{line}");
}

/// User part of a From header value or URI: `"Bob" <sip:27@pbx>;tag=x` gives `27`.
fn user_part(from: &str) -> String {
    let s = from.split_once("sip:").map(|(_, r)| r).unwrap_or(from);
    let end = s.find(['@', '>', ';']).unwrap_or(s.len());
    let u: String = s[..end]
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "+*#-_.".contains(*c))
        .collect();
    if u.is_empty() {
        "-".into()
    } else {
        u
    }
}

enum Call {
    Idle,
    /// We sent an INVITE and wait for the answer.
    Dialling {
        call: CallHandle,
        sockets: MediaSockets,
    },
    /// An INVITE came in and is ringing until `answer` or `reject`.
    Offered {
        call: CallHandle,
        offer: SessionDescription,
    },
    Up {
        call: CallHandle,
        media: MediaSession,
    },
}

struct Relay {
    audio_in: UdpSocket,
    video_in: UdpSocket,
    out: UdpSocket,
    audio_out: SocketAddr,
    video_out: SocketAddr,
}

/// Outgoing audio waiting to go out in 20 ms packets.
struct AudioQueue {
    bytes: VecDeque<u8>,
    timestamp: u32,
    started: bool,
}

/// 20 ms of A-law, µ-law or G.722 (all 64 kbit/s).
const AUDIO_PACKET: usize = 160;
/// Drop queued audio beyond this, so latency cannot build up.
const AUDIO_MAX_QUEUE: usize = AUDIO_PACKET * 10;
/// A call whose far end is gone (no BYE came) sends no more RTP.
const RTP_TIMEOUT: Duration = Duration::from_secs(20);

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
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
        display_name: Some(args.display_name.clone()),
        register_expires: 300,
        user_agent: "h320-gateway-sipleg/0.1".into(),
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

    let lo: IpAddr = "127.0.0.1".parse().unwrap();
    let bind = |p: u16| UdpSocket::bind((lo, p));
    let relay = match (
        bind(args.relay_base).await,
        bind(args.relay_base + 2).await,
        bind(0).await,
    ) {
        (Ok(audio_in), Ok(video_in), Ok(out)) => Relay {
            audio_in,
            video_in,
            out,
            audio_out: SocketAddr::new(lo, args.relay_base + 4),
            video_out: SocketAddr::new(lo, args.relay_base + 6),
        },
        _ => {
            eprintln!(
                "cannot bind relay ports {} and {}",
                args.relay_base,
                args.relay_base + 2
            );
            return ExitCode::FAILURE;
        }
    };

    let media_cfg = MediaConfig {
        audio: args.audio_codecs.clone(),
        video: args.video_codecs.clone(),
        ..MediaConfig::default()
    };

    // Commands from stdin. EOF ends the program.
    let (cmd_tx, mut cmds) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            if cmd_tx.send(l).is_err() {
                break;
            }
        }
    });

    ep.register();
    let mut state = Call::Idle;
    let mut media_events: Option<mpsc::UnboundedReceiver<MediaEvent>> = None;
    let mut audio = AudioQueue {
        bytes: VecDeque::new(),
        timestamp: rand::random(),
        started: false,
    };
    let mut tick = interval(Duration::from_millis(20));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_rx = Instant::now();
    let mut abuf = vec![0u8; 4096];
    let mut vbuf = vec![0u8; 4096];
    let mut session_version = 1u64;
    let session_id = rand::random::<u32>() as u64;
    let mut retry_register: Option<Instant> = None;

    loop {
        tokio::select! {
            cmd = cmds.recv() => {
                let Some(cmd) = cmd else { break };
                let mut words = cmd.split_whitespace();
                match (words.next(), &state) {
                    (Some("dial"), Call::Idle) => {
                        let Some(target) = words.next() else { emit("busy"); continue };
                        let sockets = match MediaSockets::bind(
                            "0.0.0.0".parse().unwrap(),
                            args.local_ip,
                            args.rtp_ports.0..args.rtp_ports.1,
                            true,
                        ).await {
                            Ok(s) => s,
                            Err(e) => {
                                tracing::error!("cannot bind RTP ports: {e}");
                                emit("ended error");
                                continue;
                            }
                        };
                        let local = sockets.local().unwrap();
                        session_version += 1;
                        let offer = sdp::offer(&media_cfg, &local, session_id, session_version);
                        match ep.call(target, Some(offer.to_text())).await {
                            Some(call) => {
                                tracing::info!("calling {target}");
                                state = Call::Dialling { call, sockets };
                            }
                            None => emit("ended error"),
                        }
                    }
                    (Some("answer"), Call::Offered { call, offer }) => {
                        let call = *call;
                        let sockets = match MediaSockets::bind(
                            "0.0.0.0".parse().unwrap(),
                            args.local_ip,
                            args.rtp_ports.0..args.rtp_ports.1,
                            true,
                        ).await {
                            Ok(s) => s,
                            Err(e) => {
                                tracing::error!("cannot bind RTP ports: {e}");
                                ep.reject(call, 500);
                                state = Call::Idle;
                                emit("ended error");
                                continue;
                            }
                        };
                        let local = sockets.local().unwrap();
                        match sdp::answer(offer, &media_cfg, &local, session_id) {
                            Ok((ans, neg)) => {
                                ep.answer(call, ans.to_text());
                                let (media, ev) = start_media(sockets, &neg, &args);
                                media_events = Some(ev);
                                last_rx = Instant::now();
                                audio.bytes.clear();
                                state = Call::Up { call, media };
                            }
                            Err(e) => {
                                tracing::warn!("rejecting: {e}");
                                ep.reject(call, 488);
                                state = Call::Idle;
                                emit("ended failed 488");
                            }
                        }
                    }
                    (Some("reject"), Call::Offered { call, .. }) => {
                        let code = words.next().and_then(|c| c.parse().ok()).unwrap_or(486);
                        ep.reject(*call, code);
                        state = Call::Idle;
                        emit("ended local");
                    }
                    (Some("hangup"), Call::Offered { call, .. }) => {
                        ep.reject(*call, 480);
                        state = Call::Idle;
                        emit("ended local");
                    }
                    (Some("hangup"), Call::Dialling { call, .. }) => {
                        ep.hangup(*call);
                        state = Call::Idle;
                        emit("ended local");
                    }
                    (Some("hangup"), Call::Up { .. }) => {
                        if let Call::Up { call, media } = std::mem::replace(&mut state, Call::Idle) {
                            media.close().await;
                            ep.hangup(call);
                        }
                        media_events = None;
                        emit("ended local");
                    }
                    (Some("hangup"), Call::Idle) => emit("ended local"),
                    (Some("keyframe"), Call::Up { call, media }) => {
                        media.request_keyframe().await;
                        ep.request_video_update(*call);
                    }
                    (Some("keyframe"), _) => {}
                    (Some(c), _) => {
                        tracing::warn!("command {c:?} not possible now");
                        emit("busy");
                    }
                    (None, _) => {}
                }
            }

            ev = events.recv() => {
                let Some(ev) = ev else { break };
                match ev {
                    Event::Registered { expires } => {
                        tracing::info!("registered as {} for {expires} s", args.user);
                        emit("registered");
                    }
                    Event::RegistrationFailed { status } => {
                        emit(&format!("regfailed {status}"));
                        retry_register = Some(Instant::now() + Duration::from_secs(10));
                    }
                    Event::IncomingCall { call, from, to_user, offer } => {
                        if !matches!(state, Call::Idle) {
                            tracing::info!("busy: rejecting a second call");
                            ep.reject(call, 486);
                            continue;
                        }
                        let parsed = offer.as_deref().map(SessionDescription::parse);
                        let Some(Ok(offer)) = parsed else {
                            ep.reject(call, 488);
                            continue;
                        };
                        ep.ringing(call);
                        state = Call::Offered { call, offer };
                        emit(&format!(
                            "incoming {} {}",
                            user_part(&from),
                            user_part(to_user.as_deref().unwrap_or("-")),
                        ));
                    }
                    Event::Ringing { call, .. } => {
                        if matches!(state, Call::Dialling { call: c, .. } if c == call) {
                            emit("ringing");
                        }
                    }
                    Event::Answered { call, sdp } => {
                        let is_ours = matches!(state, Call::Dialling { call: c, .. } if c == call);
                        if !is_ours {
                            continue;
                        }
                        let Call::Dialling { sockets, .. } = std::mem::replace(&mut state, Call::Idle) else {
                            unreachable!()
                        };
                        let neg = sdp
                            .as_deref()
                            .ok_or_else(|| sdp::SdpError("answer without SDP".into()))
                            .and_then(SessionDescription::parse)
                            .and_then(|a| sdp::accept_answer(&media_cfg, &a));
                        match neg {
                            Ok(neg) => {
                                let (media, ev) = start_media(sockets, &neg, &args);
                                media_events = Some(ev);
                                last_rx = Instant::now();
                                audio.bytes.clear();
                                state = Call::Up { call, media };
                            }
                            Err(e) => {
                                tracing::warn!("bad answer: {e}");
                                ep.hangup(call);
                                emit("ended error");
                            }
                        }
                    }
                    Event::CallFailed { call, status } => {
                        if matches!(state, Call::Dialling { call: c, .. } if c == call) {
                            state = Call::Idle;
                            emit(&format!("ended failed {status}"));
                        }
                    }
                    Event::Hangup { call, .. } => {
                        let ours = match &state {
                            Call::Up { call: c, .. } | Call::Offered { call: c, .. } | Call::Dialling { call: c, .. } => *c == call,
                            Call::Idle => false,
                        };
                        if ours {
                            if let Call::Up { media, .. } = std::mem::replace(&mut state, Call::Idle) {
                                media.close().await;
                            }
                            media_events = None;
                            emit("ended remote");
                        }
                    }
                    Event::VideoUpdateRequested { .. } => emit("keyframe"),
                    // The media goes on as it is: latching follows a far
                    // end that moves.
                    Event::ReInvite { call, .. } => ep.answer_reinvite(call, None),
                    Event::Unregistered
                    | Event::RemoteSdp { .. }
                    | Event::ReInviteRefused { .. } => {}
                }
            }

            ev = async { media_events.as_mut().unwrap().recv().await }, if media_events.is_some() => {
                match ev {
                    Some(MediaEvent::Rtp(Kind::Audio, p)) => {
                        last_rx = Instant::now();
                        let _ = relay.out.send_to(&p.payload, relay.audio_out).await;
                    }
                    Some(MediaEvent::Rtp(Kind::Video, p)) => {
                        last_rx = Instant::now();
                        let _ = relay.out.send_to(&p.to_bytes(), relay.video_out).await;
                    }
                    Some(MediaEvent::KeyframeRequested { .. }) => emit("keyframe"),
                    Some(MediaEvent::Rtcp(..)) => last_rx = Instant::now(),
                    None => media_events = None,
                }
            }

            r = relay.audio_in.recv(&mut abuf) => {
                if let (Ok(n), Call::Up { .. }) = (r, &state) {
                    audio.bytes.extend(&abuf[..n]);
                    let excess = audio.bytes.len().saturating_sub(AUDIO_MAX_QUEUE);
                    audio.bytes.drain(..excess);
                }
            }

            r = relay.video_in.recv(&mut vbuf) => {
                if let (Ok(n), Call::Up { media, .. }) = (r, &state) {
                    if let Some((ts, marker, payload)) = rtp_payload(&vbuf[..n]) {
                        let _ = media.send_video(ts, marker, payload.to_vec()).await;
                    }
                }
            }

            _ = tick.tick() => {
                if retry_register.is_some_and(|t| t <= Instant::now()) {
                    retry_register = None;
                    ep.register();
                }
                if let Call::Up { media, call } = &state {
                    if audio.bytes.len() >= AUDIO_PACKET {
                        let payload: Vec<u8> = audio.bytes.drain(..AUDIO_PACKET).collect();
                        let _ = media.send_audio(audio.timestamp, !audio.started, payload).await;
                        audio.started = true;
                    }
                    // The clock runs on through gaps, as RFC 3550 wants.
                    audio.timestamp = audio.timestamp.wrapping_add(AUDIO_PACKET as u32);
                    if last_rx.elapsed() > RTP_TIMEOUT {
                        tracing::warn!("no RTP for {RTP_TIMEOUT:?}: ending the call");
                        let call = *call;
                        if let Call::Up { media, .. } = std::mem::replace(&mut state, Call::Idle) {
                            media.close().await;
                        }
                        ep.hangup(call);
                        media_events = None;
                        emit("ended timeout");
                    }
                }
            }
        }
    }

    // stdin closed: leave cleanly.
    match std::mem::replace(&mut state, Call::Idle) {
        Call::Up { call, media } => {
            media.close().await;
            ep.hangup(call);
        }
        Call::Dialling { call, .. } => ep.hangup(call),
        Call::Offered { call, .. } => ep.reject(call, 480),
        Call::Idle => {}
    }
    sleep(Duration::from_millis(300)).await;
    ep.unregister();
    sleep(Duration::from_millis(300)).await;
    ExitCode::SUCCESS
}

fn start_media(
    sockets: MediaSockets,
    neg: &Negotiated,
    args: &Args,
) -> (MediaSession, mpsc::UnboundedReceiver<MediaEvent>) {
    let (media, ev) = sockets.start(neg, &format!("{}@{}", args.user, args.local_ip));
    let name = |c: Option<sip::Codec>| c.map(|c| c.encoding()).unwrap_or("-");
    let v = neg.video.as_ref();
    emit(&format!(
        "media audio={} video={} vpt={} fmtp={}",
        name(neg.audio.as_ref().map(|s| s.codec)),
        name(v.map(|s| s.codec)),
        v.map(|s| s.pt.to_string()).unwrap_or("-".into()),
        v.and_then(|s| s.fmtp.clone())
            .filter(|f| !f.is_empty())
            .unwrap_or("-".into()),
    ));
    (media, ev)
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
