//! Prints the H.242 events of a simulated Vision 600 calling the gateway.
//!
//! cargo run -p h242 --example trace

use h242::parse::BasParser;
use h242::sim::{vision600_caps, SimCall, SimTerminal};
use h242::{Config, Direction, Event, Role};

fn main() {
    let mut cfg = Config::new(Role::Caller, vision600_caps());
    cfg.trace_bas = true;
    let vision = SimTerminal::new("vision", cfg);
    let mut gw_caps = vision600_caps();
    gw_caps.audio.g728 = false;
    let mut cfg = Config::new(Role::Callee, gw_caps);
    cfg.trace_bas = true;
    let gateway = SimTerminal::new("gateway", cfg);
    let mut call = SimCall::new(vision, gateway, 17);
    call.auto_connect = Some(300);

    let mut parsers = [
        [BasParser::new(), BasParser::new()],
        [BasParser::new(), BasParser::new()],
    ];
    let mut seen = [0usize; 2];
    // Idle repetitions of the current mode are left out.
    let mut recent: [[Vec<h242::BasItem>; 2]; 2] = Default::default();
    for _ in 0..200 {
        call.step();
        for (k, t) in [&call.caller, &call.callee].into_iter().enumerate() {
            for e in &t.events[seen[k]..] {
                let ms = call.frames * 10;
                match e {
                    Event::Bas {
                        ch,
                        dir: Direction::Tx,
                        code,
                    } => {
                        if let Some(item) = parsers[k][*ch].push(*code) {
                            let r = &mut recent[k][*ch];
                            let repeat =
                                matches!(item, h242::BasItem::Command(_)) && r.contains(&item);
                            r.push(item.clone());
                            if r.len() > 3 {
                                r.remove(0);
                            }
                            if repeat {
                                continue;
                            }
                            println!("{ms:5} ms {:8} ch{} tx {:?}", t.name, ch, item);
                        }
                    }
                    Event::Bas { .. } => {}
                    other => println!("{ms:5} ms {:8} {:?}", t.name, other),
                }
            }
            seen[k] = t.events.len();
        }
    }
}
