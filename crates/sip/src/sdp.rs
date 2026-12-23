//! SDP (RFC 8866) parsing, building and offer/answer (RFC 3264) for one
//! audio and one video stream.
//!
//! The gateway offers H.261 first, so that a far end that speaks H.261 gets
//! passthrough video, and lists any transcoded codecs after it. Audio is
//! PCMA, G.722 and PCMU by default. See [`MediaConfig`].

use std::fmt;
use std::net::{IpAddr, SocketAddr};

/// Codecs the gateway knows how to describe in SDP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    Pcma,
    Pcmu,
    G722,
    TelephoneEvent,
    H261,
    H263,
    H264,
    Vp8,
}

impl Codec {
    pub fn encoding(self) -> &'static str {
        match self {
            Codec::Pcma => "PCMA",
            Codec::Pcmu => "PCMU",
            Codec::G722 => "G722",
            Codec::TelephoneEvent => "telephone-event",
            Codec::H261 => "H261",
            Codec::H263 => "H263",
            Codec::H264 => "H264",
            Codec::Vp8 => "VP8",
        }
    }

    /// RTP clock rate as written in SDP. G.722 says 8000 for historical
    /// reasons although it samples at 16 kHz (RFC 3551 section 4.5.2).
    pub fn clock_rate(self) -> u32 {
        match self {
            Codec::Pcma | Codec::Pcmu | Codec::G722 | Codec::TelephoneEvent => 8000,
            Codec::H261 | Codec::H263 | Codec::H264 | Codec::Vp8 => 90000,
        }
    }

    /// Static payload type from RFC 3551, if there is one.
    pub fn static_pt(self) -> Option<u8> {
        match self {
            Codec::Pcmu => Some(0),
            Codec::Pcma => Some(8),
            Codec::G722 => Some(9),
            Codec::H261 => Some(31),
            Codec::H263 => Some(34),
            _ => None,
        }
    }

    /// Payload type the gateway uses in its own offers.
    pub fn offer_pt(self) -> u8 {
        self.static_pt().unwrap_or(match self {
            Codec::H264 => 96,
            Codec::Vp8 => 97,
            _ => 101, // telephone-event
        })
    }

    pub fn is_video(self) -> bool {
        self.clock_rate() == 90000
    }

    fn from_rtpmap(map: &RtpMap) -> Option<Codec> {
        let all = [
            Codec::Pcma,
            Codec::Pcmu,
            Codec::G722,
            Codec::TelephoneEvent,
            Codec::H261,
            Codec::H263,
            Codec::H264,
            Codec::Vp8,
        ];
        all.into_iter().find(|c| {
            c.encoding().eq_ignore_ascii_case(&map.encoding) && c.clock_rate() == map.clock_rate
        })
    }

    fn from_static_pt(pt: u8) -> Option<Codec> {
        match pt {
            0 => Some(Codec::Pcmu),
            8 => Some(Codec::Pcma),
            9 => Some(Codec::G722),
            31 => Some(Codec::H261),
            34 => Some(Codec::H263),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdpError(pub String);

impl fmt::Display for SdpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SDP: {}", self.0)
    }
}

impl std::error::Error for SdpError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    pub username: String,
    pub session_id: u64,
    pub version: u64,
    pub address: IpAddr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtpMap {
    pub pt: u8,
    pub encoding: String,
    pub clock_rate: u32,
}

/// One `m=` section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Media {
    /// `audio`, `video`, or anything else.
    pub kind: String,
    pub port: u16,
    pub proto: String,
    pub formats: Vec<String>,
    pub connection: Option<IpAddr>,
    /// `a=` lines in order, as (name, value).
    pub attributes: Vec<(String, Option<String>)>,
}

impl Media {
    fn attrs<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.attributes
            .iter()
            .filter(move |(n, _)| n == name)
            .filter_map(|(_, v)| v.as_deref())
    }

    fn has_attr(&self, name: &str) -> bool {
        self.attributes.iter().any(|(n, _)| n == name)
    }

    pub fn rtpmap(&self, pt: u8) -> Option<RtpMap> {
        self.attrs("rtpmap").find_map(|v| {
            let (p, rest) = v.split_once(' ')?;
            if p.parse::<u8>().ok()? != pt {
                return None;
            }
            let mut parts = rest.split('/');
            Some(RtpMap {
                pt,
                encoding: parts.next()?.to_string(),
                clock_rate: parts.next()?.parse().ok()?,
            })
        })
    }

    pub fn fmtp(&self, pt: u8) -> Option<&str> {
        self.attrs("fmtp").find_map(|v| {
            let (p, rest) = v.split_once(' ')?;
            (p.parse::<u8>().ok()? == pt).then_some(rest)
        })
    }

    /// `a=rtcp-fb` values that apply to `pt`, including `*` wildcards.
    pub fn rtcp_fb(&self, pt: u8) -> Vec<&str> {
        self.attrs("rtcp-fb")
            .filter_map(|v| {
                let (p, rest) = v.split_once(' ')?;
                (p == "*" || p.parse::<u8>().ok() == Some(pt)).then_some(rest.trim())
            })
            .collect()
    }

    pub fn direction(&self) -> Direction {
        for (n, _) in &self.attributes {
            match n.as_str() {
                "sendonly" => return Direction::SendOnly,
                "recvonly" => return Direction::RecvOnly,
                "inactive" => return Direction::Inactive,
                "sendrecv" => return Direction::SendRecv,
                _ => {}
            }
        }
        Direction::SendRecv
    }

    /// Codecs in this section, in the section's preference order.
    pub fn codecs(&self) -> Vec<(u8, Codec)> {
        self.formats
            .iter()
            .filter_map(|f| f.parse::<u8>().ok())
            .filter_map(|pt| {
                let codec = match self.rtpmap(pt) {
                    Some(map) => Codec::from_rtpmap(&map),
                    None => Codec::from_static_pt(pt),
                }?;
                Some((pt, codec))
            })
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    SendRecv,
    SendOnly,
    RecvOnly,
    Inactive,
}

impl Direction {
    fn attr(self) -> &'static str {
        match self {
            Direction::SendRecv => "sendrecv",
            Direction::SendOnly => "sendonly",
            Direction::RecvOnly => "recvonly",
            Direction::Inactive => "inactive",
        }
    }

    /// We may send media.
    pub fn sends(self) -> bool {
        matches!(self, Direction::SendRecv | Direction::SendOnly)
    }

    /// The direction an answer uses for an offered direction.
    fn reverse(self) -> Direction {
        match self {
            Direction::SendOnly => Direction::RecvOnly,
            Direction::RecvOnly => Direction::SendOnly,
            d => d,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDescription {
    pub origin: Origin,
    pub session_name: String,
    pub connection: Option<IpAddr>,
    pub media: Vec<Media>,
}

fn parse_conn(v: &str) -> Result<IpAddr, SdpError> {
    // c=IN IP4 10.0.0.1  (a multicast /ttl suffix is ignored)
    let addr = v
        .split_whitespace()
        .nth(2)
        .ok_or_else(|| SdpError(format!("bad c= line {v:?}")))?;
    let addr = addr.split('/').next().unwrap_or(addr);
    addr.parse()
        .map_err(|_| SdpError(format!("bad address {addr:?}")))
}

impl SessionDescription {
    pub fn parse(text: &str) -> Result<Self, SdpError> {
        let mut origin = None;
        let mut session_name = String::new();
        let mut connection = None;
        let mut media: Vec<Media> = Vec::new();
        for line in text.lines() {
            let line = line.trim_end_matches('\r');
            let Some((kind, value)) = line.split_once('=') else {
                continue;
            };
            match (kind, media.last_mut()) {
                ("o", _) => {
                    let f: Vec<&str> = value.split_whitespace().collect();
                    if f.len() < 6 {
                        return Err(SdpError("bad o= line".into()));
                    }
                    origin = Some(Origin {
                        username: f[0].to_string(),
                        session_id: f[1].parse().unwrap_or(0),
                        version: f[2].parse().unwrap_or(0),
                        address: f[5].parse().unwrap_or(IpAddr::from([0, 0, 0, 0])),
                    });
                }
                ("s", _) => session_name = value.to_string(),
                ("c", None) => connection = Some(parse_conn(value)?),
                ("c", Some(m)) => m.connection = Some(parse_conn(value)?),
                ("m", _) => {
                    let f: Vec<&str> = value.split_whitespace().collect();
                    if f.len() < 3 {
                        return Err(SdpError("bad m= line".into()));
                    }
                    let port = f[1].split('/').next().unwrap_or("0");
                    media.push(Media {
                        kind: f[0].to_string(),
                        port: port.parse().map_err(|_| SdpError("bad m= port".into()))?,
                        proto: f[2].to_string(),
                        formats: f[3..].iter().map(|s| s.to_string()).collect(),
                        connection: None,
                        attributes: Vec::new(),
                    });
                }
                ("a", Some(m)) => {
                    let (n, v) = match value.split_once(':') {
                        Some((n, v)) => (n.to_string(), Some(v.to_string())),
                        None => (value.to_string(), None),
                    };
                    m.attributes.push((n, v));
                }
                _ => {}
            }
        }
        Ok(SessionDescription {
            origin: origin.ok_or_else(|| SdpError("no o= line".into()))?,
            session_name,
            connection,
            media,
        })
    }

    pub fn to_text(&self) -> String {
        let ip = |a: &IpAddr| match a {
            IpAddr::V4(_) => format!("IN IP4 {a}"),
            IpAddr::V6(_) => format!("IN IP6 {a}"),
        };
        let o = &self.origin;
        let mut s = format!(
            "v=0\r\no={} {} {} {}\r\ns={}\r\n",
            o.username,
            o.session_id,
            o.version,
            ip(&o.address),
            if self.session_name.is_empty() {
                "-"
            } else {
                &self.session_name
            }
        );
        if let Some(c) = &self.connection {
            s.push_str(&format!("c={}\r\n", ip(c)));
        }
        s.push_str("t=0 0\r\n");
        for m in &self.media {
            s.push_str(&format!("m={} {} {}", m.kind, m.port, m.proto));
            for f in &m.formats {
                s.push(' ');
                s.push_str(f);
            }
            s.push_str("\r\n");
            if let Some(c) = &m.connection {
                s.push_str(&format!("c={}\r\n", ip(c)));
            }
            for (n, v) in &m.attributes {
                match v {
                    Some(v) => s.push_str(&format!("a={n}:{v}\r\n")),
                    None => s.push_str(&format!("a={n}\r\n")),
                }
            }
        }
        s
    }

    fn media_addr(&self, m: &Media) -> Option<IpAddr> {
        m.connection.or(self.connection)
    }
}

/// What the gateway is willing to send and receive.
#[derive(Debug, Clone)]
pub struct MediaConfig {
    /// Audio codecs in preference order.
    pub audio: Vec<Codec>,
    /// Video codecs in preference order. Empty means audio only.
    pub video: Vec<Codec>,
    /// Offer RFC 4733 telephone-event for DTMF.
    pub telephone_event: bool,
    /// fmtp for H.261 (RFC 4587): picture sizes and minimum picture
    /// intervals, 1 meaning 29.97 frames per second.
    pub h261_fmtp: String,
}

impl Default for MediaConfig {
    fn default() -> Self {
        MediaConfig {
            audio: vec![Codec::Pcma, Codec::G722, Codec::Pcmu],
            video: vec![Codec::H261],
            telephone_event: true,
            h261_fmtp: "CIF=1;QCIF=1".into(),
        }
    }
}

/// Local RTP ports. RTCP goes to the next port up.
#[derive(Debug, Clone, Copy)]
pub struct LocalMedia {
    pub address: IpAddr,
    pub audio_port: u16,
    pub video_port: Option<u16>,
}

/// One stream that both sides agreed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stream {
    pub codec: Codec,
    /// Payload type the far end expects us to send (and that it will
    /// most likely send back).
    pub pt: u8,
    pub fmtp: Option<String>,
    pub remote_rtp: SocketAddr,
    pub remote_rtcp: SocketAddr,
    pub direction: Direction,
    /// Payload type for RFC 4733 DTMF, if agreed.
    pub telephone_event_pt: Option<u8>,
    /// Far end announced `a=rtcp-fb ... ccm fir`.
    pub fir: bool,
    /// Far end announced `a=rtcp-fb ... nack pli`.
    pub pli: bool,
}

impl Stream {
    /// The far end wants media from us: it is not on hold, neither by
    /// direction nor the old way, by an address of 0.0.0.0.
    pub fn wants_media(&self) -> bool {
        self.direction.sends() && !self.remote_rtp.ip().is_unspecified()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Negotiated {
    pub audio: Option<Stream>,
    pub video: Option<Stream>,
}

fn codec_fmtp(cfg: &MediaConfig, codec: Codec) -> Option<String> {
    match codec {
        Codec::H261 => Some(cfg.h261_fmtp.clone()),
        Codec::TelephoneEvent => Some("0-16".into()),
        Codec::H264 => Some("profile-level-id=42e01f;packetization-mode=1".into()),
        _ => None,
    }
}

fn push_codec(m: &mut Media, cfg: &MediaConfig, codec: Codec, pt: u8) {
    m.formats.push(pt.to_string());
    m.attributes.push((
        "rtpmap".into(),
        Some(format!("{pt} {}/{}", codec.encoding(), codec.clock_rate())),
    ));
    if let Some(f) = codec_fmtp(cfg, codec) {
        m.attributes
            .push(("fmtp".into(), Some(format!("{pt} {f}"))));
    }
    if codec.is_video() {
        // Asterisk 22 does not relay RTCP feedback for H.261: it turns an
        // incoming FIR/PLI into a SIP INFO picture_fast_update towards the
        // other leg (seen in the rig). The UA handles both; see `ua` and
        // `media`. The lines stay so H.264/VP8 far ends know we take FIR.
        m.attributes
            .push(("rtcp-fb".into(), Some(format!("{pt} ccm fir"))));
        m.attributes
            .push(("rtcp-fb".into(), Some(format!("{pt} nack pli"))));
    }
}

fn empty_media(kind: &str, port: u16, proto: &str) -> Media {
    Media {
        kind: kind.into(),
        port,
        proto: proto.into(),
        formats: Vec::new(),
        connection: None,
        attributes: Vec::new(),
    }
}

fn session(
    local: &LocalMedia,
    session_id: u64,
    version: u64,
    media: Vec<Media>,
) -> SessionDescription {
    SessionDescription {
        origin: Origin {
            username: "h320gw".into(),
            session_id,
            version,
            address: local.address,
        },
        session_name: "H.320 gateway".into(),
        connection: Some(local.address),
        media,
    }
}

/// Build the gateway's SDP offer.
pub fn offer(
    cfg: &MediaConfig,
    local: &LocalMedia,
    session_id: u64,
    version: u64,
) -> SessionDescription {
    let mut media = Vec::new();
    let mut audio = empty_media("audio", local.audio_port, "RTP/AVP");
    for &c in &cfg.audio {
        push_codec(&mut audio, cfg, c, c.offer_pt());
    }
    if cfg.telephone_event {
        push_codec(
            &mut audio,
            cfg,
            Codec::TelephoneEvent,
            Codec::TelephoneEvent.offer_pt(),
        );
    }
    audio.attributes.push(("ptime".into(), Some("20".into())));
    audio.attributes.push(("sendrecv".into(), None));
    media.push(audio);
    if let (Some(port), false) = (local.video_port, cfg.video.is_empty()) {
        let mut video = empty_media("video", port, "RTP/AVP");
        for &c in &cfg.video {
            push_codec(&mut video, cfg, c, c.offer_pt());
        }
        video.attributes.push(("sendrecv".into(), None));
        media.push(video);
    }
    session(local, session_id, version, media)
}

fn rtcp_addr(sdp: &SessionDescription, m: &Media, rtp: SocketAddr) -> SocketAddr {
    if m.has_attr("rtcp-mux") {
        return rtp;
    }
    // a=rtcp:port [IN IP4 addr]  (RFC 3605)
    if let Some(v) = m.attrs("rtcp").next() {
        let mut parts = v.split_whitespace();
        if let Some(port) = parts.next().and_then(|p| p.parse().ok()) {
            let ip = parts
                .nth(2)
                .and_then(|a| a.parse().ok())
                .unwrap_or(rtp.ip());
            return SocketAddr::new(ip, port);
        }
    }
    let _ = sdp;
    SocketAddr::new(rtp.ip(), rtp.port().wrapping_add(1))
}

/// Pick the stream for one remote m= section, given our preference order.
fn select(
    sdp: &SessionDescription,
    m: &Media,
    prefs: &[Codec],
    direction: Direction,
) -> Option<Stream> {
    if m.port == 0 {
        return None;
    }
    let remote = m.codecs();
    let (pt, codec) = prefs
        .iter()
        .find_map(|want| remote.iter().find(|(_, c)| c == want).copied())?;
    let ip = sdp.media_addr(m)?;
    let rtp = SocketAddr::new(ip, m.port);
    let fb = m.rtcp_fb(pt);
    Some(Stream {
        codec,
        pt,
        fmtp: m.fmtp(pt).map(str::to_string),
        remote_rtp: rtp,
        remote_rtcp: rtcp_addr(sdp, m, rtp),
        direction,
        telephone_event_pt: remote
            .iter()
            .find(|(_, c)| *c == Codec::TelephoneEvent)
            .map(|(p, _)| *p),
        fir: fb.contains(&"ccm fir"),
        pli: fb.contains(&"nack pli"),
    })
}

/// Answer a remote offer. The answer carries one codec per stream (plus
/// telephone-event), chosen by the gateway's preference order, and the
/// remote's payload type numbers.
pub fn answer(
    remote: &SessionDescription,
    cfg: &MediaConfig,
    local: &LocalMedia,
    session_id: u64,
) -> Result<(SessionDescription, Negotiated), SdpError> {
    answer_version(remote, cfg, local, session_id, 1)
}

/// Our offer in the answer to a re-INVITE that had none, after `last`. It
/// must keep the order of the `m=` sections (RFC 3264 section 8), so if the
/// far end once set another order than ours, `last` goes out again.
pub fn offer_again(
    cfg: &MediaConfig,
    local: &LocalMedia,
    last: &SessionDescription,
) -> SessionDescription {
    let new = offer(cfg, local, last.origin.session_id, last.origin.version);
    let kinds = |s: &SessionDescription| -> Vec<String> {
        s.media.iter().map(|m| m.kind.clone()).collect()
    };
    if new == *last || !kinds(&new).starts_with(&kinds(last)) {
        return last.clone();
    }
    let mut new = new;
    new.origin.version += 1;
    new
}

/// Answer a re-INVITE's offer, given what is in use now and the SDP we sent
/// last. The codecs in use stay if the far end still lists them. The `o=`
/// version goes up only if the answer differs from `last` (RFC 3264
/// section 8).
pub fn answer_again(
    remote: &SessionDescription,
    cfg: &MediaConfig,
    local: &LocalMedia,
    current: &Negotiated,
    last: &SessionDescription,
) -> Result<(SessionDescription, Negotiated), SdpError> {
    let mut cfg = cfg.clone();
    for (prefs, now) in [
        (&mut cfg.audio, &current.audio),
        (&mut cfg.video, &current.video),
    ] {
        if let Some(now) = now {
            prefs.sort_by_key(|c| *c != now.codec);
        }
    }
    let o = &last.origin;
    let (mut sdp, neg) = answer_version(remote, &cfg, local, o.session_id, o.version)?;
    if sdp != *last {
        sdp.origin.version += 1;
    }
    Ok((sdp, neg))
}

fn answer_version(
    remote: &SessionDescription,
    cfg: &MediaConfig,
    local: &LocalMedia,
    session_id: u64,
    version: u64,
) -> Result<(SessionDescription, Negotiated), SdpError> {
    let mut neg = Negotiated::default();
    let mut media = Vec::new();
    for m in &remote.media {
        let dir = m.direction().reverse();
        let (prefs, port, slot) = match m.kind.as_str() {
            "audio" if neg.audio.is_none() => {
                (&cfg.audio[..], Some(local.audio_port), &mut neg.audio)
            }
            "video" if neg.video.is_none() => (&cfg.video[..], local.video_port, &mut neg.video),
            _ => (&[][..], None, &mut None),
        };
        let chosen = port.and_then(|_| select(remote, m, prefs, dir));
        let mut out = empty_media(&m.kind, 0, &m.proto);
        match (&chosen, port) {
            (Some(s), Some(port)) => {
                out.port = port;
                push_codec(&mut out, cfg, s.codec, s.pt);
                // Our fmtp says what we receive; the far end's (kept in
                // `Stream::fmtp`) says what we may send.
                if let (true, Some(pt)) = (cfg.telephone_event, s.telephone_event_pt) {
                    push_codec(&mut out, cfg, Codec::TelephoneEvent, pt);
                }
                if m.kind == "audio" {
                    out.attributes.push(("ptime".into(), Some("20".into())));
                }
                out.attributes.push((dir.attr().into(), None));
            }
            _ => {
                // Rejected stream: port 0, echo one format (RFC 3264 6).
                out.formats = m.formats.iter().take(1).cloned().collect();
            }
        }
        *slot = chosen;
        media.push(out);
    }
    if neg.audio.is_none() && neg.video.is_none() {
        return Err(SdpError("no common codec".into()));
    }
    Ok((session(local, session_id, version, media), neg))
}

/// Read the far end's answer to an offer the gateway made.
pub fn accept_answer(
    cfg: &MediaConfig,
    answer: &SessionDescription,
) -> Result<Negotiated, SdpError> {
    let mut neg = Negotiated::default();
    for m in &answer.media {
        let dir = m.direction().reverse();
        match m.kind.as_str() {
            "audio" if neg.audio.is_none() => neg.audio = select(answer, m, &cfg.audio, dir),
            "video" if neg.video.is_none() => neg.video = select(answer, m, &cfg.video, dir),
            _ => {}
        }
    }
    if neg.audio.is_none() && neg.video.is_none() {
        return Err(SdpError("answer has no usable stream".into()));
    }
    Ok(neg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local() -> LocalMedia {
        LocalMedia {
            address: "10.0.0.2".parse().unwrap(),
            audio_port: 20000,
            video_port: Some(20002),
        }
    }

    /// Roughly what Asterisk 22 sends when bridging a softphone that
    /// offers H.264 and H.261.
    const ASTERISK_OFFER: &str = "v=0\r\n\
o=- 1234 1234 IN IP4 10.0.0.1\r\n\
s=Asterisk\r\n\
c=IN IP4 10.0.0.1\r\n\
t=0 0\r\n\
m=audio 10000 RTP/AVP 0 8 9 101\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:8 PCMA/8000\r\n\
a=rtpmap:9 G722/8000\r\n\
a=rtpmap:101 telephone-event/8000\r\n\
a=fmtp:101 0-16\r\n\
a=ptime:20\r\n\
a=sendrecv\r\n\
m=video 10002 RTP/AVP 99 31\r\n\
a=rtpmap:99 H264/90000\r\n\
a=rtpmap:31 H261/90000\r\n\
a=fmtp:31 QCIF=1\r\n\
a=rtcp-fb:* ccm fir\r\n\
a=sendrecv\r\n";

    #[test]
    fn offer_lists_h261_first() {
        let o = offer(&MediaConfig::default(), &local(), 7, 1);
        let text = o.to_text();
        assert!(
            text.contains("m=audio 20000 RTP/AVP 8 9 0 101\r\n"),
            "{text}"
        );
        assert!(text.contains("m=video 20002 RTP/AVP 31\r\n"));
        assert!(text.contains("a=fmtp:31 CIF=1;QCIF=1\r\n"));
        assert!(text.contains("a=rtcp-fb:31 ccm fir\r\n"));
        assert_eq!(SessionDescription::parse(&text).unwrap(), o);
    }

    #[test]
    fn answers_asterisk_offer() {
        let remote = SessionDescription::parse(ASTERISK_OFFER).unwrap();
        let (ans, neg) = answer(&remote, &MediaConfig::default(), &local(), 9).unwrap();
        let a = neg.audio.unwrap();
        assert_eq!(
            (a.codec, a.pt, a.telephone_event_pt),
            (Codec::Pcma, 8, Some(101))
        );
        assert_eq!(a.remote_rtp, "10.0.0.1:10000".parse().unwrap());
        assert_eq!(a.remote_rtcp, "10.0.0.1:10001".parse().unwrap());
        let v = neg.video.unwrap();
        assert_eq!(
            (v.codec, v.pt, v.fir, v.pli),
            (Codec::H261, 31, true, false)
        );
        assert_eq!(v.fmtp.as_deref(), Some("QCIF=1"));
        let text = ans.to_text();
        assert!(text.contains("m=audio 20000 RTP/AVP 8 101\r\n"), "{text}");
        assert!(text.contains("m=video 20002 RTP/AVP 31\r\n"));
    }

    #[test]
    fn answers_a_new_offer() {
        let cfg = MediaConfig {
            audio: vec![Codec::Pcma, Codec::G722],
            ..MediaConfig::default()
        };
        // The call runs on G.722, chosen when nothing else was offered.
        let only_g722 = ASTERISK_OFFER.replace("RTP/AVP 0 8 9 101", "RTP/AVP 9 101");
        let first = SessionDescription::parse(&only_g722).unwrap();
        let (sdp1, neg1) = answer(&first, &cfg, &local(), 9).unwrap();
        let (same, _) = answer_again(&first, &cfg, &local(), &neg1, &sdp1).unwrap();
        assert_eq!(same, sdp1);

        // It stays when A-law becomes possible too, so nothing changes in
        // our SDP although the far end moved.
        let moved = ASTERISK_OFFER.replace("10.0.0.1", "10.0.0.5");
        let moved = SessionDescription::parse(&moved).unwrap();
        let (sdp2, neg2) = answer_again(&moved, &cfg, &local(), &neg1, &sdp1).unwrap();
        let a = neg2.audio.as_ref().unwrap();
        assert_eq!(a.codec, Codec::G722);
        assert_eq!(a.remote_rtp, "10.0.0.5:10000".parse().unwrap());
        assert_eq!(sdp2, sdp1);

        // Hold, and video gone: a new version.
        let hold = ASTERISK_OFFER
            .replace("a=ptime:20\r\na=sendrecv", "a=ptime:20\r\na=sendonly")
            .replace("m=video 10002", "m=video 0");
        let hold = SessionDescription::parse(&hold).unwrap();
        let (sdp3, neg3) = answer_again(&hold, &cfg, &local(), &neg2, &sdp2).unwrap();
        assert!(!neg3.audio.as_ref().unwrap().wants_media());
        assert!(neg3.video.is_none());
        assert_eq!(sdp3.origin.version, 2);
        assert_eq!(sdp3.origin.session_id, 9);
        assert!(sdp3.to_text().contains("m=video 0 "));

        // Asked to offer, we offer everything again, off hold.
        let again = offer_again(&cfg, &local(), &sdp3);
        assert_eq!(again.origin.version, 3);
        assert!(again.to_text().contains("m=video 20002 "));
        assert!(!again.to_text().contains("a=recvonly"));

        // Nothing usable is an error, and the call goes on as it was.
        let none = ASTERISK_OFFER.replace("m=audio 10000", "m=audio 0");
        let none = none.replace("m=video 10002", "m=video 0");
        let none = SessionDescription::parse(&none).unwrap();
        assert!(answer_again(&none, &cfg, &local(), &neg3, &sdp3).is_err());
    }

    #[test]
    fn rejects_video_it_cannot_do() {
        let remote =
            SessionDescription::parse(&ASTERISK_OFFER.replace(" 99 31\r\n", " 99\r\n")).unwrap();
        let (ans, neg) = answer(&remote, &MediaConfig::default(), &local(), 9).unwrap();
        assert!(neg.video.is_none());
        assert!(ans.to_text().contains("m=video 0 RTP/AVP 99\r\n"));
    }

    #[test]
    fn reads_answer_with_rtcp_attr_and_mux() {
        let text = "v=0\r\no=- 1 1 IN IP4 10.0.0.1\r\ns=-\r\nc=IN IP4 10.0.0.1\r\nt=0 0\r\n\
m=audio 4000 RTP/AVP 8\r\na=rtcp:4005\r\n\
m=video 4002 RTP/AVP 31\r\nc=IN IP4 10.0.0.7\r\na=rtcp-mux\r\na=rtcp-fb:31 nack pli\r\na=recvonly\r\n";
        let neg = accept_answer(
            &MediaConfig::default(),
            &SessionDescription::parse(text).unwrap(),
        )
        .unwrap();
        assert_eq!(
            neg.audio.unwrap().remote_rtcp,
            "10.0.0.1:4005".parse().unwrap()
        );
        let v = neg.video.unwrap();
        assert_eq!(v.remote_rtcp, "10.0.0.7:4002".parse().unwrap());
        assert!(v.pli);
        assert_eq!(v.direction, Direction::SendOnly);
    }
}
