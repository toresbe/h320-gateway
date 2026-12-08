//! A SIP echo peer, standing in for Asterisk's echo test (extension 600)
//! in tests that run without Docker.
//!
//! It answers every INVITE, sends each RTP packet straight back, and
//! behaves like Asterisk's `Echo()` application towards picture update
//! requests: when video starts it asks for a full picture, and it answers
//! an RTCP FIR or PLI with a SIP INFO `picture_fast_update`, as Asterisk
//! does for H.261 legs. Calls go straight to the peer (no registrar), so
//! the gateway under test runs with registration off.
//!
//! [`call`] does the same from the calling side, for calls from SIP to
//! the Vision.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use sip::media::{Kind, MediaEvent, MediaSockets};
use sip::sdp::{self, MediaConfig, Negotiated, SessionDescription};
use sip::ua::{CallHandle, Event, UaConfig};
use sip::Endpoint;

#[derive(Debug, Clone, Copy, Default)]
pub struct EchoStats {
    pub calls: u64,
    pub audio_rx: u64,
    pub video_rx: u64,
    pub keyframe_rtcp_rx: u64,
    pub keyframe_info_rx: u64,
    pub info_sent: u64,
}

fn ua_config(user: &str, local: SocketAddr, gateway: SocketAddr) -> UaConfig {
    UaConfig {
        username: user.into(),
        auth_username: None,
        password: String::new(),
        domain: local.ip().to_string(),
        proxy: gateway,
        local,
        display_name: Some("echo".into()),
        register_expires: 0,
        user_agent: "h320-gateway-echo/0.1".into(),
    }
}

fn media_config() -> MediaConfig {
    MediaConfig {
        telephone_event: false,
        ..MediaConfig::default()
    }
}

/// Echoes one call's media until it is hung up. Returns false if the
/// endpoint stopped.
async fn echo_call(
    ep: &Endpoint,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<Event>,
    call: CallHandle,
    sockets: MediaSockets,
    neg: &Negotiated,
    st: &Mutex<EchoStats>,
) -> bool {
    st.lock().unwrap().calls += 1;
    let (media, mut mev) = sockets.start(neg, "echo@test");
    let mut video_seen = false;
    let alive = loop {
        tokio::select! {
            m = mev.recv() => match m {
                Some(MediaEvent::Rtp(Kind::Audio, p)) => {
                    st.lock().unwrap().audio_rx += 1;
                    let _ = media.send_audio(p.timestamp, p.marker, p.payload).await;
                }
                Some(MediaEvent::Rtp(Kind::Video, p)) => {
                    st.lock().unwrap().video_rx += 1;
                    if !video_seen {
                        video_seen = true;
                        ep.request_video_update(call);
                        st.lock().unwrap().info_sent += 1;
                    }
                    let _ = media.send_video(p.timestamp, p.marker, p.payload).await;
                }
                Some(MediaEvent::KeyframeRequested { .. }) => {
                    let mut s = st.lock().unwrap();
                    s.keyframe_rtcp_rx += 1;
                    s.info_sent += 1;
                    ep.request_video_update(call);
                }
                Some(MediaEvent::Rtcp(..)) => {}
                None => break true,
            },
            e = events.recv() => match e {
                Some(Event::Hangup { .. }) => break true,
                Some(Event::VideoUpdateRequested { .. }) => {
                    st.lock().unwrap().keyframe_info_rx += 1;
                }
                Some(_) => {}
                None => break false,
            },
        }
    };
    media.close().await;
    alive
}

/// Starts an echo peer at `local`, sending its requests to `gateway`.
pub async fn start(
    local: SocketAddr,
    gateway: SocketAddr,
) -> std::io::Result<Arc<Mutex<EchoStats>>> {
    let (ep, mut events) = Endpoint::start(ua_config("600", local, gateway), local).await?;
    let stats = Arc::new(Mutex::new(EchoStats::default()));
    let st = stats.clone();
    tokio::spawn(async move {
        while let Some(ev) = events.recv().await {
            let Event::IncomingCall { call, offer, .. } = ev else {
                continue;
            };
            let Some(Ok(offer)) = offer.as_deref().map(SessionDescription::parse) else {
                ep.reject(call, 488);
                continue;
            };
            let Ok(sockets) = MediaSockets::bind(local.ip(), local.ip(), 40000..40100, true).await
            else {
                ep.reject(call, 503);
                continue;
            };
            let Ok((answer, neg)) =
                sdp::answer(&offer, &media_config(), &sockets.local().unwrap(), 1)
            else {
                ep.reject(call, 488);
                continue;
            };
            ep.answer(call, answer.to_text());
            if !echo_call(&ep, &mut events, call, sockets, &neg, &st).await {
                return;
            }
        }
    });
    Ok(stats)
}

/// Calls `target` at the gateway from `local` and echoes the call's media
/// back until the gateway hangs up. Returns the counters.
pub async fn call(
    local: SocketAddr,
    gateway: SocketAddr,
    target: &str,
) -> std::io::Result<EchoStats> {
    let (ep, mut events) = Endpoint::start(ua_config("200", local, gateway), local).await?;
    let st = Mutex::new(EchoStats::default());
    let sockets = MediaSockets::bind(local.ip(), local.ip(), 40100..40200, true).await?;
    let offer = sdp::offer(&media_config(), &sockets.local()?, 7, 1);
    let call = ep
        .call(target, Some(offer.to_text()))
        .await
        .ok_or_else(|| std::io::Error::other("endpoint stopped"))?;
    let neg = loop {
        match events.recv().await {
            Some(Event::Answered { sdp: Some(s), .. }) => {
                break SessionDescription::parse(&s)
                    .and_then(|a| sdp::accept_answer(&media_config(), &a))
                    .map_err(|e| std::io::Error::other(e.0))?;
            }
            Some(Event::CallFailed { status, .. }) => {
                return Err(std::io::Error::other(format!("call failed: {status}")))
            }
            Some(_) => {}
            None => return Err(std::io::Error::other("endpoint stopped")),
        }
    };
    echo_call(&ep, &mut events, call, sockets, &neg, &st).await;
    let s = *st.lock().unwrap();
    Ok(s)
}
