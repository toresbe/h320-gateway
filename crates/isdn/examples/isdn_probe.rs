//! Hardware bring-up tool for the miniVigor 128 USB (or any HFC-S USB
//! adapter), through the userspace driver in NT mode.
//!
//! ```sh
//! cargo run -p isdn --example isdn_probe                # list devices
//! cargo run -p isdn --example isdn_probe -- run         # run on the first one
//! cargo run -p isdn --example isdn_probe -- 3-2         # run on USB port 3-2
//! cargo run -p isdn --example isdn_probe -- run call 1234   # also call MSN 1234
//! RUST_LOG=isdn=trace ...                               # every LAPD frame
//! ```
//!
//! On a device it logs every link event and Q.931 event, answers every
//! incoming call, and prints the first octets and the octet rate of each
//! B-channel, so the first session with the Vision 600 shows what it
//! sends (bearer, HLC, numbers, 2B behaviour, H.221 FAS in the data).
//! Set `ISDN_DUMP=<dir>` to also write each B-channel's octets to a file,
//! and `ISDN_ECHO=1` to send every received octet straight back (a loop
//! that exercises the transmit path at exactly the line rate).

#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::time::{Duration, Instant};

    use isdn::driver::{Driver, Notice};
    use isdn::dss1::{self, Event, SetupParams};
    use isdn::hfcsusb;
    use isdn::nt::{NtConfig, NtPort};
    use isdn::port::{BChannelRx, BChannelTx};

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "isdn=debug".into()),
        )
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    for (d, m) in hfcsusb::devices()? {
        println!(
            "{} (bus {} address {}): {:04x}:{:04x} {}",
            d.port, d.bus, d.address, d.vendor, d.product, m.name
        );
    }
    let Some(which) = args.first() else {
        return Ok(());
    };
    let (dev, _) = hfcsusb::find((which != "run").then_some(which.as_str()))?;
    let chip = hfcsusb::HfcsUsb::open(&dev, hfcsusb::HfcConfig::default())?;
    let name = chip.name().to_string();
    let port = NtPort::new(chip, NtConfig::default())?;
    let cfg = dss1::Config {
        number_complete: Some(Box::new(|_| true)),
        ..dss1::Config::default()
    };
    let (drv, handle, mut notices) = Driver::new(port, cfg);
    tokio::spawn(async move {
        if let Err(e) = drv.run().await {
            eprintln!("driver stopped: {e}");
        }
    });
    println!("listening on {name}");

    if args.get(1).map(String::as_str) == Some("call") {
        let msn = args.get(2).map(String::as_str);
        let r = handle.setup(SetupParams::h320(msn, Some("100"))).await;
        println!("setup: {r:?}");
    }

    let mut opened = std::collections::HashSet::new();
    while let Some(n) = notices.recv().await {
        println!("{n:?}");
        let Notice::Call(ev) = n else { continue };
        let b = match ev {
            Event::IncomingCall { call, bchannel, .. } => {
                let h = handle.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    println!("answering {call}: {:?}", h.connect(call).await);
                });
                bchannel
            }
            // Outgoing calls open their B-channel here.
            Event::Connected { bchannel, call } if !opened.contains(&call) => bchannel,
            Event::Released { call, .. } => {
                opened.remove(&call);
                continue;
            }
            _ => continue,
        };
        if let Event::IncomingCall { call, .. } | Event::Connected { call, .. } = ev {
            opened.insert(call);
        }
        let Ok((mut rx, mut tx)) = handle.open_b(b).await else {
            println!("{b:?} already open");
            continue;
        };
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            let mut total = 0usize;
            let mut shown = false;
            let start = Instant::now();
            let mut last = start;
            let echo = std::env::var_os("ISDN_ECHO").is_some();
            if echo {
                // 40 ms of idle ahead, so the transmit queue never runs dry
                // between receive bursts.
                let _ = tx.write(&[0xff; 320]).await;
            }
            // ISDN_DUMP=<dir> writes each B-channel's raw octets to a file.
            let mut dump = std::env::var_os("ISDN_DUMP").and_then(|d| {
                let secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|t| t.as_secs())
                    .unwrap_or(0);
                let path = std::path::Path::new(&d).join(format!("{b:?}-{secs}.raw"));
                println!("{b:?} dumping to {}", path.display());
                std::fs::File::create(path).ok()
            });
            loop {
                match rx.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if !shown {
                            println!("{b:?} first octets: {:02x?}", &buf[..n.min(80)]);
                            shown = true;
                        }
                        total += n;
                        if echo {
                            let _ = tx.write(&buf[..n]).await;
                        }
                        if let Some(f) = dump.as_mut() {
                            use std::io::Write;
                            let _ = f.write_all(&buf[..n]);
                        }
                    }
                }
                if last.elapsed() >= Duration::from_secs(5) {
                    last = Instant::now();
                    let rate = total as f64 / start.elapsed().as_secs_f64();
                    println!("{b:?}: {total} octets, {rate:.0} octets/s");
                }
            }
            println!("{b:?} closed after {total} octets");
        });
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("the HFC-S USB driver needs Linux (usbfs)");
}
