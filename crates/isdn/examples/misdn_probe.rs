//! Hardware bring-up tool for the miniVigor (or any mISDN NT-capable
//! device).
//!
//! ```sh
//! cargo run -p isdn --example misdn_probe            # list devices
//! cargo run -p isdn --example misdn_probe -- 0       # run on device 0
//! cargo run -p isdn --example misdn_probe -- 0 call 1234   # also call MSN 1234
//! ```
//!
//! On a device it logs every link event and Q.931 event, answers every
//! incoming call, and prints the first octets and the octet rate of each
//! B-channel, so the first session with the Vision 600 shows what it
//! sends (bearer, HLC, numbers, 2B behaviour, H.221 FAS in the data).

#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::time::{Duration, Instant};

    use isdn::driver::{Driver, Notice};
    use isdn::dss1::{self, Event, SetupParams};
    use isdn::misdn;
    use isdn::port::BChannelRx;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let devs = misdn::devices()?;
    for d in &devs {
        println!(
            "device {} {:?}: NT {} B-channels {} D-protocols {:#x} B-protocols {:#x}",
            d.id,
            d.name,
            d.supports_nt(),
            d.nr_bchannels,
            d.d_protocols,
            d.b_protocols
        );
    }
    let Some(dev) = args.first() else {
        return Ok(());
    };
    let dev = misdn::find_device(dev)?;
    let port = misdn::MisdnPort::open(dev.id, misdn::MisdnConfig::default())?;
    if let Err(e) = port.hold_layer1(true) {
        eprintln!("hold layer 1: {e}");
    }
    let (drv, handle, mut notices) = Driver::new(port, dss1::Config::default());
    tokio::spawn(async move {
        if let Err(e) = drv.run().await {
            eprintln!("driver stopped: {e}");
        }
    });
    println!("listening on {:?}", dev.name);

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
        let Ok((mut rx, _tx)) = handle.open_b(b).await else {
            println!("{b:?} already open");
            continue;
        };
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            let mut total = 0usize;
            let mut shown = false;
            let start = Instant::now();
            let mut last = start;
            loop {
                match rx.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if !shown {
                            println!("{b:?} first octets: {:02x?}", &buf[..n.min(80)]);
                            shown = true;
                        }
                        total += n;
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
    eprintln!("mISDN needs Linux (6.x; removed in 7.1)");
}
