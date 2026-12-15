//! Prints, per received H.221 frame of a raw B-channel capture, the BAS
//! codes and the audio octets, to see where mode changes land.
//!
//! cargo run -p h242 --example rawdump -- FILE [FROM_FRAME] [TO_FRAME]

use h221::{Receiver, RxEvent};
use h242::parse::BasParser;
use h242::sim::vision600_caps;
use h242::{Config, Link, Role};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let data = std::fs::read(&args[1]).expect("read");
    let from: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
    let to: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(u64::MAX);
    let mut rx = Receiver::new();
    let mut parser = BasParser::new();
    for chunk in data.chunks(80) {
        rx.push(chunk);
        while let Some(ev) = rx.poll() {
            match ev {
                RxEvent::Bas { code, seq, .. } => {
                    if let Some(item) = parser.push(code) {
                        if (from..=to).contains(&seq) {
                            println!("{seq:6} BAS {item:?}");
                        }
                    }
                }
                RxEvent::Frame(f) if (from..=to).contains(&f.seq) => {
                    // Audio bits: the top 7 bits of each octet in mode 0;
                    // here just print the octets, FAS/BAS bit included.
                    let h: String = f.data.iter().take(32).map(|b| format!("{b:02x}")).collect();
                    println!("{:6} mf{:?}/{:?} {h}", f.seq, f.mf_number, f.index);
                }
                RxEvent::Frame(_) | RxEvent::Multiframe(_) | RxEvent::Crc { .. } => {}
                e => println!("       {e:?}"),
            }
        }
    }
    // The same capture through a link: when does its audio count as
    // settled, and in which mode?
    let mut link = Link::new(Config::new(Role::Caller, vision600_caps()));
    let mut n = 0u64;
    let mut was = false;
    for chunk in data.chunks(80) {
        link.push_rx(0, chunk);
        while let Some(m) = link.poll_media() {
            n += 1;
            if m.settled != was {
                println!(
                    "media frame {n}: settled = {} ({:?})",
                    m.settled, m.mode.audio
                );
                was = m.settled;
            }
        }
    }
}
