//! ITU-T G.722 (09/2012) Appendix II test sequences, run against
//! `audio::g722::{Encoder, Decoder}` with the QMF bypassed.
//!
//! The sequences are ITU copyright and not in the repository. Point
//! `G722_VECTORS` at the directory of 16-bit little-endian binaries from
//! the G.722 software package (`G.722_MB-testvectors/g722-ts-le/bin`, files
//! `bt1c1.xmt`, `bt2r1.cod`, `bt3l1.rc1`, `bt3h1.rc0` ...) and run
//! `cargo test -p audio --test itu_g722 -- --nocapture`.
//!
//! Formats (G.722 clause II.2.3): bit 0 of every word is the reset flag
//! (RSS). Input `X#`: XL = XH = X# >> 1. Codes `I#`: IH in bits 15-14, IL
//! in bits 13-8. Outputs `RL#`/`RH#`: value << 1, bit 0 a flag. While RSS
//! is set the codec is reset and the expected output word is 0x0001.

use std::path::{Path, PathBuf};

use audio::g722::{Decoder, Encoder, Rate};

fn find(dir: &Path, name: &str) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.file_name().unwrap().to_string_lossy().to_lowercase() == name)
}

fn words(path: &Path) -> Vec<u16> {
    let b = std::fs::read(path).unwrap();
    b.as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect()
}

fn compare(name: &str, ours: &[u16], reference: &[u16]) -> usize {
    assert_eq!(ours.len(), reference.len(), "{name}: length");
    let diffs: Vec<usize> = (0..ours.len())
        .filter(|&i| ours[i] != reference[i])
        .collect();
    eprintln!(
        "{name}: {} of {} differ{}",
        diffs.len(),
        ours.len(),
        diffs
            .first()
            .map(|&i| format!(
                ", first at {i} (ours {:04x}, ref {:04x})",
                ours[i], reference[i]
            ))
            .unwrap_or_default()
    );
    diffs.len()
}

fn encode(input: &[u16]) -> Vec<u16> {
    let mut enc = Encoder::new();
    input
        .iter()
        .map(|&w| {
            if w & 1 != 0 {
                enc = Encoder::new();
                return 1;
            }
            let x = (w as i16 as i32) >> 1;
            u16::from(enc.encode_subbands(x, x)) << 8
        })
        .collect()
}

fn decode(codes: &[u16], rate: Rate) -> (Vec<u16>, Vec<u16>) {
    let mut dec = Decoder::new(rate);
    codes
        .iter()
        .map(|&w| {
            if w & 1 != 0 {
                dec = Decoder::new(rate);
                return (1, 1);
            }
            let (rl, rh) = dec.decode_subbands((w >> 8) as u8);
            (((rl << 1) as i16) as u16, ((rh << 1) as i16) as u16)
        })
        .unzip()
}

#[test]
fn g722_itu_sequences() {
    let Some(dir) = std::env::var_os("G722_VECTORS").map(PathBuf::from) else {
        eprintln!("G722_VECTORS not set, skipping the ITU sequence check");
        return;
    };
    let mut checked = 0;
    let mut failures = 0;
    for (input, codes) in [("bt1c1.xmt", "bt2r1.cod"), ("bt1c2.xmt", "bt2r2.cod")] {
        if let (Some(i), Some(c)) = (find(&dir, input), find(&dir, codes)) {
            failures += compare(&format!("encode {input}"), &encode(&words(&i)), &words(&c));
            checked += 1;
        }
    }
    // Decoder references are named by class T3: bt3l{k}.rc{mode} for RL and
    // bt3h{k}.rc0 for RH (the same for every mode).
    for (k, stem) in [(1, "bt2r1"), (2, "bt2r2"), (3, "bt1d3")] {
        let Some(c) = find(&dir, &format!("{stem}.cod")) else {
            continue;
        };
        let codes = words(&c);
        for (n, rate) in [(1, Rate::K64), (2, Rate::K56), (3, Rate::K48)] {
            let (rl, rh) = decode(&codes, rate);
            if let Some(r) = find(&dir, &format!("bt3l{k}.rc{n}")) {
                failures += compare(&format!("decode {stem} RL mode {n}"), &rl, &words(&r));
                checked += 1;
            }
            if let Some(r) = find(&dir, &format!("bt3h{k}.rc0")) {
                failures += compare(&format!("decode {stem} RH mode {n}"), &rh, &words(&r));
                checked += 1;
            }
        }
    }
    eprintln!("{checked} comparisons");
    assert_eq!(checked, 20, "expected 2 encoder and 18 decoder comparisons");
    assert!(checked > 0, "no recognisable files in {}", dir.display());
    assert_eq!(failures, 0);
}
