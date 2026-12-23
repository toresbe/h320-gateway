//! Gateway configuration.

use std::net::IpAddr;
use std::ops::Range;

use h242::caps::{AudioCaps, CapabilitySet, H261Caps};
use h242::Preferences;
use sip::sdp::{MediaConfig, Negotiated};
use sip::{Codec, UaConfig};

use crate::video::{H261Passthrough, VideoPipeline};

/// How a fast update request from the Vision (H.230 VCU) reaches the SIP
/// far end.
///
/// Asterisk 22 does not relay RTCP FIR/PLI for H.261. It turns a FIR or
/// PLI it receives into a SIP INFO `picture_fast_update` towards the other
/// leg, and accepts an INFO directly too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FastUpdateVia {
    Rtcp,
    Info,
    Both,
}

pub type PipelineFactory = fn() -> Box<dyn VideoPipeline>;

pub fn passthrough() -> Box<dyn VideoPipeline> {
    Box::new(H261Passthrough::new())
}

/// Transcodes to H.264 (preferred) or VP8 for the SIP side.
#[cfg(feature = "transcode")]
pub fn transcode_h264_vp8() -> Box<dyn VideoPipeline> {
    use crate::transcode::{IpVideo, Transcoder};
    Box::new(Transcoder::new(vec![IpVideo::H264, IpVideo::Vp8]))
}

/// Transcodes to VP8 (preferred) or H.264 for the SIP side.
#[cfg(feature = "transcode")]
pub fn transcode_vp8_h264() -> Box<dyn VideoPipeline> {
    use crate::transcode::{IpVideo, Transcoder};
    Box::new(Transcoder::new(vec![IpVideo::Vp8, IpVideo::H264]))
}

pub struct GatewayConfig {
    pub sip: UaConfig,
    /// Register with the proxy. Off when the far end is a plain UA that
    /// takes calls directly (as in tests).
    pub register: bool,
    /// Where RTP sockets bind, and the address written into SDP.
    pub rtp_bind: IpAddr,
    pub rtp_advertise: IpAddr,
    pub rtp_ports: Range<u16>,
    /// Audio codecs for SDP, best first. PCMA and G.722 are supported.
    pub audio_codecs: Vec<Codec>,
    /// SIP target for calls from the Vision. `None` dials the number the
    /// Vision dialled.
    pub dial_target: Option<String>,
    /// Called number (MSN) in SETUPs towards the Vision, for calls from
    /// SIP. Terminals often ignore calls to numbers they do not own.
    pub terminal_number: Option<String>,
    /// Send the H.221 videotelephony HLC in SETUPs towards the Vision. Off
    /// by default: the Vision 600 silently ignores a SETUP that has it.
    pub setup_hlc: bool,
    /// When the gateway placed the call, wait this long after the
    /// capability exchange before adding the second B-channel. The Vision
    /// 600 answers a second call that comes sooner but never starts H.221
    /// on it; 4 s after the exchange it syncs at once.
    pub add_channel_delay_ms: u64,
    /// B-channels a call may use: 1 (64K) or 2 (128K).
    pub max_channels: u8,
    pub fast_update_to_ip: FastUpdateVia,
    /// Picture sizes (as RFC 4587 fmtp) a far end that takes H.261 is
    /// assumed to decode when its SDP names none. Asterisk 22 never names
    /// any, whatever the phone behind it can do. The default is RFC 4587's
    /// own: QCIF.
    pub h261_assume: String,
    /// Builds the video pipeline for each call.
    pub video_pipeline: PipelineFactory,
    /// H.242 mode preferences towards the Vision.
    pub prefs: Preferences,
    /// Log every BAS code.
    pub trace_bas: bool,
}

impl GatewayConfig {
    pub fn new(sip: UaConfig, rtp_ip: IpAddr) -> Self {
        GatewayConfig {
            sip,
            register: true,
            rtp_bind: IpAddr::from([0, 0, 0, 0]),
            rtp_advertise: rtp_ip,
            rtp_ports: 20000..20100,
            audio_codecs: vec![Codec::Pcma, Codec::G722],
            dial_target: None,
            terminal_number: None,
            setup_hlc: false,
            add_channel_delay_ms: 4000,
            max_channels: 2,
            fast_update_to_ip: FastUpdateVia::Rtcp,
            h261_assume: "QCIF=1".into(),
            video_pipeline: passthrough,
            prefs: Preferences::default(),
            trace_bas: false,
        }
    }

    /// What SDP offers and answers may contain, with the video codecs of
    /// the call's pipeline.
    pub(crate) fn media(&self, video: Vec<Codec>) -> MediaConfig {
        MediaConfig {
            audio: self.audio_codecs.clone(),
            video,
            telephone_event: false,
            ..MediaConfig::default()
        }
    }

    /// The H.261 the gateway can receive from the Vision, given what the
    /// SIP side agreed on.
    pub(crate) fn video_caps(&self, neg: &Negotiated) -> Option<H261Caps> {
        let v = neg.video.as_ref()?;
        if v.codec != Codec::H261 {
            // A transcoder takes any H.261 the Vision sends.
            return Some(h261_caps_from_fmtp(Some("CIF=1;QCIF=1")));
        }
        let named = v
            .fmtp
            .as_deref()
            .filter(|f| f.to_ascii_uppercase().contains("CIF="));
        Some(h261_caps_from_fmtp(Some(
            named.unwrap_or(&self.h261_assume),
        )))
    }
}

/// Reads RFC 4587 H.261 fmtp (`CIF=2;QCIF=1`) as H.242 capabilities.
/// Without picture sizes, QCIF at full rate is assumed (RFC 4587 4).
pub fn h261_caps_from_fmtp(fmtp: Option<&str>) -> H261Caps {
    let mut caps = H261Caps {
        qcif_mpi: 0,
        cif_mpi: None,
    };
    for kv in fmtp.unwrap_or("").split(';') {
        let Some((k, v)) = kv.trim().split_once('=') else {
            continue;
        };
        let Ok(mpi) = v.trim().parse::<u8>() else {
            continue;
        };
        let mpi = mpi.clamp(1, 4);
        match k.trim().to_ascii_uppercase().as_str() {
            "QCIF" => caps.qcif_mpi = mpi,
            "CIF" => caps.cif_mpi = Some(mpi),
            _ => {}
        }
    }
    if caps.qcif_mpi == 0 {
        // A CIF decoder decodes QCIF too (H.261 annex D).
        caps.qcif_mpi = caps.cif_mpi.unwrap_or(1);
    }
    caps
}

/// What the gateway tells the Vision it can receive, given what the SIP
/// side agreed on. G.711 mu-law is left out so the Vision never sends it;
/// G.722-64 means unframed mode 1, which the gateway does not do.
pub fn local_caps(video: Option<H261Caps>, max_channels: u8) -> CapabilitySet {
    CapabilitySet {
        audio: AudioCaps {
            alaw: true,
            ulaw: false,
            g722_64: false,
            g722_48: true,
            g728: true,
        },
        channels: max_channels.clamp(1, 2),
        h261: video,
        ..CapabilitySet::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmtp_to_caps() {
        let c = h261_caps_from_fmtp(Some("CIF=2;QCIF=1"));
        assert_eq!((c.qcif_mpi, c.cif_mpi), (1, Some(2)));
        let c = h261_caps_from_fmtp(Some("CIF=3"));
        assert_eq!((c.qcif_mpi, c.cif_mpi), (3, Some(3)));
        let c = h261_caps_from_fmtp(None);
        assert_eq!((c.qcif_mpi, c.cif_mpi), (1, None));
    }
}
