//! RTP and RTCP sockets for one call's audio and video streams.
//!
//! [`MediaSockets::bind`] reserves the ports before the SDP is written;
//! [`MediaSockets::start`] then runs the streams once offer/answer is done.
//! Received packets and picture update requests arrive as [`MediaEvent`]s.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::rtcp::{ntp_now, RtcpPacket};
use crate::rtp::{is_rtcp, RtpPacket, RtpReceiver, RtpSender};
use crate::sdp::{LocalMedia, Negotiated, Stream};

/// RTCP report interval. RFC 3550 suggests 5 s for low-rate sessions.
const RTCP_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Audio,
    Video,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaEvent {
    Rtp(Kind, RtpPacket),
    /// The far end asked for a full picture with RTCP FIR or PLI.
    KeyframeRequested {
        fir: bool,
    },
    /// Any RTCP received, for logging and statistics.
    Rtcp(Kind, Vec<RtcpPacket>),
}

struct PortPair {
    rtp: UdpSocket,
    rtcp: UdpSocket,
}

async fn bind_pair(ip: IpAddr, ports: &mut Range<u16>) -> io::Result<PortPair> {
    while let Some(p) = ports.next() {
        if p % 2 != 0 {
            continue;
        }
        let Ok(rtp) = UdpSocket::bind((ip, p)).await else {
            continue;
        };
        if let Ok(rtcp) = UdpSocket::bind((ip, p + 1)).await {
            ports.next();
            return Ok(PortPair { rtp, rtcp });
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrInUse,
        "no free RTP port pair in range",
    ))
}

/// Sockets reserved for a call, before negotiation.
pub struct MediaSockets {
    audio: PortPair,
    video: Option<PortPair>,
    /// The address written into SDP (may differ from the bind address,
    /// e.g. 0.0.0.0 inside a container).
    advertised: IpAddr,
}

impl MediaSockets {
    /// Bind an even/odd RTP/RTCP port pair for audio and, if `video`, one
    /// for video, from `ports`.
    pub async fn bind(
        bind_ip: IpAddr,
        advertised: IpAddr,
        ports: Range<u16>,
        video: bool,
    ) -> io::Result<Self> {
        let mut ports = ports;
        let audio = bind_pair(bind_ip, &mut ports).await?;
        let video = if video {
            Some(bind_pair(bind_ip, &mut ports).await?)
        } else {
            None
        };
        Ok(MediaSockets {
            audio,
            video,
            advertised,
        })
    }

    pub fn local(&self) -> io::Result<LocalMedia> {
        Ok(LocalMedia {
            address: self.advertised,
            audio_port: self.audio.rtp.local_addr()?.port(),
            video_port: match &self.video {
                Some(v) => Some(v.rtp.local_addr()?.port()),
                None => None,
            },
        })
    }

    /// Start sending and receiving with the negotiated streams.
    pub fn start(
        self,
        neg: &Negotiated,
        cname: &str,
    ) -> (MediaSession, mpsc::UnboundedReceiver<MediaEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut tasks = Vec::new();
        let audio = neg
            .audio
            .clone()
            .map(|s| StreamIo::start(Kind::Audio, self.audio, s, cname, tx.clone(), &mut tasks));
        let video = match (neg.video.clone(), self.video) {
            (Some(s), Some(p)) => Some(StreamIo::start(
                Kind::Video,
                p,
                s,
                cname,
                tx.clone(),
                &mut tasks,
            )),
            _ => None,
        };
        (
            MediaSession {
                audio,
                video,
                tasks,
            },
            rx,
        )
    }
}

struct State {
    sender: RtpSender,
    receiver: RtpReceiver,
    /// Where to send, updated to the source of received RTP (symmetric
    /// RTP / latching) so NAT between gateway and Asterisk still works.
    remote_rtp: SocketAddr,
    remote_rtcp: SocketAddr,
    fir_seq: u8,
    sent_since_report: bool,
}

#[derive(Clone)]
struct StreamIo {
    kind: Kind,
    rtp: Arc<UdpSocket>,
    rtcp: Arc<UdpSocket>,
    stream: Stream,
    state: Arc<Mutex<State>>,
    cname: String,
}

impl StreamIo {
    fn start(
        kind: Kind,
        pair: PortPair,
        stream: Stream,
        cname: &str,
        events: mpsc::UnboundedSender<MediaEvent>,
        tasks: &mut Vec<JoinHandle<()>>,
    ) -> StreamIo {
        let clock = stream.codec.clock_rate();
        let io = StreamIo {
            kind,
            rtp: Arc::new(pair.rtp),
            rtcp: Arc::new(pair.rtcp),
            state: Arc::new(Mutex::new(State {
                sender: RtpSender::new(rand::random(), stream.pt, rand::random()),
                receiver: RtpReceiver::new(clock),
                remote_rtp: stream.remote_rtp,
                remote_rtcp: stream.remote_rtcp,
                fir_seq: 0,
                sent_since_report: false,
            })),
            stream,
            cname: cname.to_string(),
        };
        let epoch = Instant::now();

        // RTP socket (also carries RTCP when rtcp-mux is in use).
        let me = io.clone();
        let ev = events.clone();
        tasks.push(tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            while let Ok((n, from)) = me.rtp.recv_from(&mut buf).await {
                let data = &buf[..n];
                if is_rtcp(data) {
                    me.on_rtcp(data, &ev);
                    continue;
                }
                let Some(pkt) = RtpPacket::parse(data) else {
                    continue;
                };
                {
                    let mut st = me.state.lock().unwrap();
                    if st.remote_rtp != from {
                        tracing::info!(
                            "{:?} RTP latched to {from} (SDP said {})",
                            me.kind,
                            st.remote_rtp
                        );
                        if st.remote_rtcp == st.remote_rtp {
                            st.remote_rtcp = from;
                        } else {
                            st.remote_rtcp =
                                SocketAddr::new(from.ip(), from.port().wrapping_add(1));
                        }
                        st.remote_rtp = from;
                    }
                    st.receiver.on_packet(&pkt, epoch.elapsed().as_secs_f64());
                }
                if ev.send(MediaEvent::Rtp(me.kind, pkt)).is_err() {
                    break;
                }
            }
        }));

        let me = io.clone();
        let ev = events.clone();
        tasks.push(tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            while let Ok((n, _)) = me.rtcp.recv_from(&mut buf).await {
                me.on_rtcp(&buf[..n], &ev);
            }
        }));

        let me = io.clone();
        tasks.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(RTCP_INTERVAL);
            tick.tick().await;
            loop {
                tick.tick().await;
                let report = me.report();
                me.send_rtcp(&report).await;
            }
        }));
        io
    }

    fn on_rtcp(&self, data: &[u8], ev: &mpsc::UnboundedSender<MediaEvent>) {
        let pkts = RtcpPacket::parse_compound(data);
        for p in &pkts {
            match p {
                RtcpPacket::SenderReport { ntp, .. } => {
                    let mid = (*ntp >> 16) as u32;
                    self.state.lock().unwrap().receiver.last_sr = Some((mid, Instant::now()));
                }
                RtcpPacket::Fir { .. } | RtcpPacket::Pli { .. } if self.kind == Kind::Video => {
                    let _ = ev.send(MediaEvent::KeyframeRequested {
                        fir: matches!(p, RtcpPacket::Fir { .. }),
                    });
                }
                _ => {}
            }
        }
        let _ = ev.send(MediaEvent::Rtcp(self.kind, pkts));
    }

    /// SR (or RR if we have sent nothing) plus SDES CNAME.
    fn report(&self) -> Vec<u8> {
        let mut st = self.state.lock().unwrap();
        let blocks: Vec<_> = st
            .receiver
            .report_block(Instant::now())
            .into_iter()
            .collect();
        let ssrc = st.sender.ssrc;
        let first = if st.sent_since_report {
            RtcpPacket::SenderReport {
                ssrc,
                ntp: ntp_now(),
                rtp_timestamp: st.sender.last_timestamp,
                packet_count: st.sender.packets_sent,
                octet_count: st.sender.octets_sent,
                reports: blocks,
            }
        } else {
            RtcpPacket::ReceiverReport {
                ssrc,
                reports: blocks,
            }
        };
        st.sent_since_report = false;
        RtcpPacket::compound(&[
            first,
            RtcpPacket::SourceDescription {
                chunks: vec![(ssrc, self.cname.clone())],
            },
        ])
    }

    async fn send_rtcp(&self, data: &[u8]) {
        let dest = self.state.lock().unwrap().remote_rtcp;
        // With rtcp-mux the far end expects RTCP on the RTP port.
        let sock = if dest == self.state.lock().unwrap().remote_rtp {
            &self.rtp
        } else {
            &self.rtcp
        };
        if let Err(e) = sock.send_to(data, dest).await {
            tracing::debug!("RTCP send to {dest} failed: {e}");
        }
    }

    async fn send(&self, timestamp: u32, marker: bool, payload: Vec<u8>) -> io::Result<()> {
        let (bytes, dest) = {
            let mut st = self.state.lock().unwrap();
            st.sent_since_report = true;
            (
                st.sender.packet(timestamp, marker, payload).to_bytes(),
                st.remote_rtp,
            )
        };
        self.rtp.send_to(&bytes, dest).await.map(|_| ())
    }
}

/// A running call's media. Dropping it stops the streams.
pub struct MediaSession {
    audio: Option<StreamIo>,
    video: Option<StreamIo>,
    tasks: Vec<JoinHandle<()>>,
}

impl MediaSession {
    pub fn audio_stream(&self) -> Option<&Stream> {
        self.audio.as_ref().map(|s| &s.stream)
    }

    pub fn video_stream(&self) -> Option<&Stream> {
        self.video.as_ref().map(|s| &s.stream)
    }

    /// Send one audio packet. `timestamp` is in the codec's RTP clock.
    pub async fn send_audio(
        &self,
        timestamp: u32,
        marker: bool,
        payload: Vec<u8>,
    ) -> io::Result<()> {
        match &self.audio {
            Some(s) => s.send(timestamp, marker, payload).await,
            None => Ok(()),
        }
    }

    /// Send one video packet. Set `marker` on the last packet of a picture.
    pub async fn send_video(
        &self,
        timestamp: u32,
        marker: bool,
        payload: Vec<u8>,
    ) -> io::Result<()> {
        match &self.video {
            Some(s) => s.send(timestamp, marker, payload).await,
            None => Ok(()),
        }
    }

    /// Ask the far end for a full picture. Sends a FIR if the far end
    /// announced support for it, a PLI if it announced only that, and both
    /// if it announced neither.
    ///
    /// Asterisk 22 accepts either without `a=rtcp-fb` in its SDP and
    /// passes the request on (as SIP INFO for H.261, seen in the rig).
    /// SPEC-CHECK: other far ends may dislike unannounced feedback.
    pub async fn request_keyframe(&self) {
        let Some(v) = &self.video else {
            return;
        };
        let (fir, pli) = {
            let mut st = v.state.lock().unwrap();
            st.fir_seq = st.fir_seq.wrapping_add(1);
            let media = st.receiver.ssrc.unwrap_or(0);
            let sender = st.sender.ssrc;
            let fir = RtcpPacket::Fir {
                sender_ssrc: sender,
                entries: vec![(media, st.fir_seq)],
            };
            let pli = RtcpPacket::Pli {
                sender_ssrc: sender,
                media_ssrc: media,
            };
            (fir, pli)
        };
        let s = &v.stream;
        let mut pkts = Vec::new();
        if s.fir || !s.pli {
            pkts.push(fir);
        }
        if s.pli || !s.fir {
            pkts.push(pli);
        }
        // Feedback goes in a compound packet that starts with a report
        // (RFC 4585 section 3.1).
        let mut data = v.report();
        data.extend(RtcpPacket::compound(&pkts));
        v.send_rtcp(&data).await;
    }

    /// Statistics: packets received on (audio, video).
    pub fn packets_received(&self) -> (u32, u32) {
        let count = |s: &Option<StreamIo>| {
            s.as_ref()
                .map(|s| s.state.lock().unwrap().receiver.packets_received())
                .unwrap_or(0)
        };
        (count(&self.audio), count(&self.video))
    }

    /// Send RTCP BYE on each stream and stop.
    pub async fn close(self) {
        for s in [&self.audio, &self.video].into_iter().flatten() {
            let ssrc = s.state.lock().unwrap().sender.ssrc;
            let mut data = s.report();
            data.extend(RtcpPacket::Bye { ssrcs: vec![ssrc] }.to_bytes());
            s.send_rtcp(&data).await;
        }
    }
}

impl Drop for MediaSession {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}
