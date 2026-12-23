//! RTP and RTCP sockets for one call's audio and video streams.
//!
//! [`MediaSockets::bind`] reserves the ports before the SDP is written;
//! [`MediaSockets::start`] then runs the streams once offer/answer is done.
//! Received packets and picture update requests arrive as [`MediaEvent`]s.
//! [`MediaSession::reconfigure`] follows a re-INVITE on the same ports.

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

/// After new SDP moved a stream, packets still in flight from the old
/// address do not pull it back for this long. Past that they do: the far
/// end may sit behind a NAT that kept its outside address.
const MOVE_GRACE: Duration = Duration::from_secs(2);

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
        let audio = StreamIo::start(Kind::Audio, self.audio, cname, tx.clone(), &mut tasks);
        let video = self
            .video
            .map(|p| StreamIo::start(Kind::Video, p, cname, tx, &mut tasks));
        let session = MediaSession {
            audio,
            video,
            tasks,
        };
        session.reconfigure(neg);
        (session, rx)
    }
}

/// Where a stream sends.
#[derive(Debug, Clone, Copy)]
struct Remote {
    /// Updated to the source of received RTP (symmetric RTP / latching) so
    /// NAT between gateway and Asterisk still works.
    rtp: SocketAddr,
    rtcp: SocketAddr,
    /// The address we sent to before new SDP moved the stream, and when.
    left: Option<(SocketAddr, Instant)>,
}

impl Remote {
    /// RTP came from `from`. Returns true if the stream now sends there.
    fn latch(&mut self, from: SocketAddr, now: Instant) -> bool {
        if self.rtp == from {
            return false;
        }
        if let Some((old, at)) = self.left {
            if old == from && now.duration_since(at) < MOVE_GRACE {
                return false;
            }
        }
        self.rtcp = if self.rtcp == self.rtp {
            from
        } else {
            SocketAddr::new(from.ip(), from.port().wrapping_add(1))
        };
        self.rtp = from;
        true
    }

    /// New SDP. Nothing changes unless it names another address than the
    /// last SDP did, so a latched address survives a mere refresh.
    fn follow_sdp(&mut self, old: &Stream, new: &Stream, now: Instant) {
        if (old.remote_rtp, old.remote_rtcp) != (new.remote_rtp, new.remote_rtcp) {
            *self = Remote {
                rtp: new.remote_rtp,
                rtcp: new.remote_rtcp,
                left: (self.rtp != new.remote_rtp).then_some((self.rtp, now)),
            };
        }
    }
}

struct State {
    /// What was negotiated, and where to send it. `None` while the stream
    /// is not part of the call: its ports stay open for a re-INVITE.
    stream: Option<(Stream, Remote)>,
    sender: RtpSender,
    receiver: RtpReceiver,
    fir_seq: u8,
    sent_since_report: bool,
}

#[derive(Clone)]
struct StreamIo {
    kind: Kind,
    rtp: Arc<UdpSocket>,
    rtcp: Arc<UdpSocket>,
    state: Arc<Mutex<State>>,
    cname: String,
}

impl StreamIo {
    fn start(
        kind: Kind,
        pair: PortPair,
        cname: &str,
        events: mpsc::UnboundedSender<MediaEvent>,
        tasks: &mut Vec<JoinHandle<()>>,
    ) -> StreamIo {
        let clock = match kind {
            Kind::Audio => 8000,
            Kind::Video => 90000,
        };
        let io = StreamIo {
            kind,
            rtp: Arc::new(pair.rtp),
            rtcp: Arc::new(pair.rtcp),
            state: Arc::new(Mutex::new(State {
                stream: None,
                sender: RtpSender::new(rand::random(), 0, rand::random()),
                receiver: RtpReceiver::new(clock),
                fir_seq: 0,
                sent_since_report: false,
            })),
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
                    let Some((stream, remote)) = &mut st.stream else {
                        continue;
                    };
                    if remote.latch(from, Instant::now()) {
                        tracing::info!(
                            "{:?} RTP latched to {from} (SDP said {})",
                            me.kind,
                            stream.remote_rtp
                        );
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

    /// New SDP for this stream, or `None` to stop it.
    fn reconfigure(&self, new: Option<&Stream>) {
        let mut st = self.state.lock().unwrap();
        let now = Instant::now();
        let remote = match (&mut st.stream, new) {
            (_, None) => {
                st.stream = None;
                return;
            }
            (Some((old, remote)), Some(new)) => {
                remote.follow_sdp(old, new, now);
                *remote
            }
            (None, Some(new)) => Remote {
                rtp: new.remote_rtp,
                rtcp: new.remote_rtcp,
                left: None,
            },
        };
        let new = new.cloned().expect("None returned above");
        st.sender.payload_type = new.pt;
        st.stream = Some((new, remote));
    }

    async fn send_rtcp(&self, data: &[u8]) {
        let Some(remote) = self.state.lock().unwrap().stream.as_ref().map(|s| s.1) else {
            return;
        };
        let dest = remote.rtcp;
        if dest.ip().is_unspecified() {
            return;
        }
        // With rtcp-mux the far end expects RTCP on the RTP port.
        let sock = if dest == remote.rtp {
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
            let dest = match &st.stream {
                Some((s, remote)) if s.wants_media() => remote.rtp,
                // On hold, or not part of the call.
                _ => return Ok(()),
            };
            st.sent_since_report = true;
            (
                st.sender.packet(timestamp, marker, payload).to_bytes(),
                dest,
            )
        };
        self.rtp.send_to(&bytes, dest).await.map(|_| ())
    }
}

/// A running call's media. Dropping it stops the streams.
pub struct MediaSession {
    audio: StreamIo,
    video: Option<StreamIo>,
    tasks: Vec<JoinHandle<()>>,
}

impl MediaSession {
    /// Follow a new offer/answer on the same ports: send to the new
    /// addresses with the new codecs, stop what is gone or on hold. SSRC
    /// and sequence numbers go on, as RFC 3264 section 8 wants.
    pub fn reconfigure(&self, neg: &Negotiated) {
        self.audio.reconfigure(neg.audio.as_ref());
        if let Some(v) = &self.video {
            v.reconfigure(neg.video.as_ref());
        }
    }

    /// Send one audio packet. `timestamp` is in the codec's RTP clock.
    pub async fn send_audio(
        &self,
        timestamp: u32,
        marker: bool,
        payload: Vec<u8>,
    ) -> io::Result<()> {
        self.audio.send(timestamp, marker, payload).await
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
        let (fir, pli, takes_fir, takes_pli) = {
            let mut st = v.state.lock().unwrap();
            let Some((takes_fir, takes_pli)) = st.stream.as_ref().map(|(s, _)| (s.fir, s.pli))
            else {
                return;
            };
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
            (fir, pli, takes_fir, takes_pli)
        };
        let mut pkts = Vec::new();
        if takes_fir || !takes_pli {
            pkts.push(fir);
        }
        if takes_pli || !takes_fir {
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
        let count = |s: &StreamIo| s.state.lock().unwrap().receiver.packets_received();
        (count(&self.audio), self.video.as_ref().map_or(0, count))
    }

    /// Send RTCP BYE on each stream and stop.
    pub async fn close(self) {
        for s in std::iter::once(&self.audio).chain(&self.video) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdp::{Codec, Direction};

    fn stream(to: SocketAddr, codec: Codec, pt: u8, direction: Direction) -> Stream {
        Stream {
            codec,
            pt,
            fmtp: None,
            remote_rtp: to,
            remote_rtcp: SocketAddr::new(to.ip(), to.port().wrapping_add(1)),
            direction,
            telephone_event_pt: None,
            fir: false,
            pli: false,
        }
    }

    fn audio(s: Stream) -> Negotiated {
        Negotiated {
            audio: Some(s),
            video: None,
        }
    }

    async fn recv(s: &UdpSocket) -> Option<RtpPacket> {
        let mut buf = [0u8; 2048];
        let (n, _) = tokio::time::timeout(Duration::from_millis(200), s.recv_from(&mut buf))
            .await
            .ok()?
            .unwrap();
        RtpPacket::parse(&buf[..n])
    }

    #[tokio::test]
    async fn follows_a_reinvite() {
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let sockets = MediaSockets::bind(ip, ip, 45000..45100, true)
            .await
            .unwrap();
        let local = sockets.local().unwrap();
        let ours = SocketAddr::new(ip, local.audio_port);
        let old = UdpSocket::bind((ip, 0)).await.unwrap();
        let new = UdpSocket::bind((ip, 0)).await.unwrap();
        let (old_addr, new_addr) = (old.local_addr().unwrap(), new.local_addr().unwrap());
        let duplex = Direction::SendRecv;
        let (m, mut events) =
            sockets.start(&audio(stream(old_addr, Codec::Pcma, 8, duplex)), "test");

        m.send_audio(0, true, vec![1]).await.unwrap();
        let first = recv(&old).await.unwrap();
        assert_eq!(first.payload_type, 8);

        // The far end moves and changes codec. Same SSRC, next number.
        m.reconfigure(&audio(stream(new_addr, Codec::G722, 9, duplex)));
        // A late packet from the old address does not pull it back.
        old.send_to(&first.to_bytes(), ours).await.unwrap();
        assert!(matches!(
            events.recv().await,
            Some(MediaEvent::Rtp(Kind::Audio, _))
        ));
        m.send_audio(160, false, vec![2]).await.unwrap();
        let p = recv(&new).await.unwrap();
        assert_eq!((p.payload_type, p.ssrc), (9, first.ssrc));
        assert_eq!(p.sequence, first.sequence.wrapping_add(1));

        // Hold, both ways of saying it, and resume.
        m.reconfigure(&audio(stream(
            new_addr,
            Codec::G722,
            9,
            Direction::RecvOnly,
        )));
        m.send_audio(320, false, vec![3]).await.unwrap();
        assert!(recv(&new).await.is_none());
        let nowhere = SocketAddr::from(([0, 0, 0, 0], new_addr.port()));
        m.reconfigure(&audio(stream(nowhere, Codec::G722, 9, duplex)));
        m.send_audio(480, false, vec![4]).await.unwrap();
        assert!(recv(&new).await.is_none());
        m.reconfigure(&audio(stream(new_addr, Codec::G722, 9, duplex)));
        m.send_audio(640, false, vec![5]).await.unwrap();
        assert_eq!(recv(&new).await.unwrap().payload, vec![5]);
    }

    #[test]
    fn latching_and_moving() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        let t = Instant::now();
        let codec = |to| stream(to, Codec::Pcma, 8, Direction::SendRecv);
        let (inside, outside) = (a("10.0.0.1:4000"), a("192.0.2.1:5000"));
        let first = codec(inside);
        let mut r = Remote {
            rtp: first.remote_rtp,
            rtcp: first.remote_rtcp,
            left: None,
        };
        assert!(r.latch(outside, t));
        assert_eq!((r.rtp, r.rtcp), (outside, a("192.0.2.1:5001")));
        // The same SDP again (a session refresh) keeps the latched address.
        r.follow_sdp(&first, &first.clone(), t);
        assert_eq!(r.rtp, outside);
        // Another inside address behind the same outside one: held off at
        // first, then followed.
        r.follow_sdp(&first, &codec(a("10.0.0.2:4000")), t);
        assert!(!r.latch(outside, t + Duration::from_millis(100)));
        assert_eq!(r.rtp, a("10.0.0.2:4000"));
        assert!(r.latch(outside, t + MOVE_GRACE));
    }
}
