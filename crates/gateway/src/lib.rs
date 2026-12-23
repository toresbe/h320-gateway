//! The H.320 gateway: makes an H.320 ISDN videophone (a Tandberg Vision
//! 600) act as an ordinary SIP videophone in Asterisk.
//!
//! - [`controller::Gateway`]: the call controller tying the ISDN driver,
//!   H.221/H.242, the audio and video bridges and the SIP user agent
//!   together.
//! - [`audio_bridge`]: H.221 audio modes to and from PCMA or G.722 RTP.
//! - [`video`]: H.261 BCH framing on the ISDN side, and the
//!   [`video::VideoPipeline`] seam where a video transcoder fits.
//! - `transcode` (feature of that name, on by default): such a transcoder,
//!   to and from H.264 or VP8 with libav.
//! - [`sim`]: a simulated Vision 600 on a mock ISDN line, for tests
//!   and demos without hardware.
//! - [`echo`]: a SIP echo peer like Asterisk's echo test, for tests
//!   without Asterisk.

pub mod audio_bridge;
pub mod config;
pub mod controller;
pub mod echo;
mod resample;
pub mod sim;
#[cfg(feature = "transcode")]
pub mod transcode;
pub mod video;

pub use config::{FastUpdateVia, GatewayConfig};
pub use controller::{Gateway, GatewayStats, SharedStats};

use std::net::SocketAddr;

use isdn::port::IsdnPort;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// A gateway running in its own task.
pub struct Running {
    pub stats: SharedStats,
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl Running {
    /// Stops the gateway (hanging up any call) and waits for it.
    pub async fn stop(mut self) -> GatewayStats {
        if let Some(s) = self.shutdown.take() {
            let _ = s.send(());
        }
        let _ = self.task.await;
        self.stats.lock().unwrap().clone()
    }
}

/// Starts the ISDN driver on `port`, the SIP endpoint on `sip_bind`, and
/// the gateway between them.
pub async fn start<P: IsdnPort>(
    cfg: GatewayConfig,
    port: P,
    dss1_cfg: isdn::dss1::Config,
    sip_bind: SocketAddr,
) -> std::io::Result<Running> {
    let (drv, handle, notices) = isdn::driver::Driver::new(port, dss1_cfg);
    tokio::spawn(async move {
        if let Err(e) = drv.run().await {
            tracing::error!("ISDN driver failed: {e}");
        }
    });
    let (ep, sip_events) = sip::Endpoint::start(cfg.sip.clone(), sip_bind).await?;
    let gw = Gateway::new(cfg, handle, notices, ep, sip_events);
    let stats = gw.stats();
    let (tx, rx) = oneshot::channel();
    let task = tokio::spawn(gw.run(async move {
        let _ = rx.await;
    }));
    Ok(Running {
        stats,
        shutdown: Some(tx),
        task,
    })
}

/// Runs one call from a simulated Vision on a mock line through a gateway
/// with `cfg`, and returns what the Vision saw and the gateway's counters.
pub async fn run_sim_call(
    cfg: GatewayConfig,
    sip_bind: SocketAddr,
    sim_cfg: sim::SimConfig,
) -> std::io::Result<(sim::SimReport, GatewayStats)> {
    let (port, mut line) = isdn::mock::line();
    let gw = start(cfg, port, isdn::dss1::Config::default(), sip_bind).await?;
    // Let registration finish before the Vision dials.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let report = sim::run_vision(&mut line, sim_cfg).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let stats = gw.stop().await;
    drop(line);
    Ok((report, stats))
}
