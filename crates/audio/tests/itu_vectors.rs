//! ITU-T G.728 Appendix I test vectors, run against this crate's wrapper.
//!
//! The vectors are ITU copyright and are not in the repository. Point
//! `G728_VECTORS` at a directory holding them and run
//! `cargo test -p audio --test itu_vectors -- --nocapture`. Without the
//! variable every test passes with a note.
//!
//! Expected files (any case, with or without `.bin`), one 16-bit word per
//! sample or codeword:
//! - `inN`: encoder input speech, N = 1..6;
//! - `incwNg`: Annex G (fixed-point) encoder output codewords;
//! - `cwN`: decoder input codewords;
//! - `outaNg`: Annex G decoder output, postfilter off;
//! - `outbNg`: Annex G decoder output, postfilter on.
//!
//! Byte order is detected from the codeword files (all codewords fit in
//! 10 bits in the right order).

use std::path::{Path, PathBuf};

use audio::g728::{Decoder, Encoder};

fn dir() -> Option<PathBuf> {
    std::env::var_os("G728_VECTORS").map(PathBuf::from)
}

fn find(dir: &Path, stem: &str) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            let name = p.file_name().unwrap().to_string_lossy().to_lowercase();
            name == stem || name == format!("{stem}.bin")
        })
}

fn words(path: &Path, big_endian: bool) -> Vec<i16> {
    let b = std::fs::read(path).unwrap();
    b.as_chunks::<2>()
        .0
        .iter()
        .map(|c| {
            if big_endian {
                i16::from_be_bytes([c[0], c[1]])
            } else {
                i16::from_le_bytes([c[0], c[1]])
            }
        })
        .collect()
}

/// Little-endian unless the codeword file only makes sense big-endian.
fn detect_big_endian(codewords: &Path) -> bool {
    let le = words(codewords, false);
    !le.iter().all(|&w| (0..1024).contains(&w))
}

fn compare(name: &str, ours: &[i16], reference: &[i16]) -> usize {
    let n = ours.len().min(reference.len());
    let diffs: Vec<usize> = (0..n).filter(|&i| ours[i] != reference[i]).collect();
    eprintln!(
        "{name}: {} of {n} differ{}",
        diffs.len(),
        diffs
            .first()
            .map(|&i| format!(", first at {i} (ours {}, ref {})", ours[i], reference[i]))
            .unwrap_or_default()
    );
    diffs.len()
}

#[test]
fn g728_itu_vectors() {
    let Some(dir) = dir() else {
        eprintln!("G728_VECTORS not set, skipping the ITU vector check");
        return;
    };
    let mut checked = 0;
    let mut failures = 0;
    for n in 1..=6 {
        if let (Some(input), Some(cw)) = (
            find(&dir, &format!("in{n}")),
            find(&dir, &format!("incw{n}g")),
        ) {
            let be = detect_big_endian(&cw);
            let pcm = words(&input, be);
            let mut enc = Encoder::new();
            let mut got = vec![];
            enc.encode(&pcm[..pcm.len() / 5 * 5], &mut got);
            let got: Vec<i16> = got.iter().map(|&c| c as i16).collect();
            failures += compare(&format!("encoder in{n} -> incw{n}g"), &got, &words(&cw, be));
            checked += 1;
        }
        let Some(cw) = find(&dir, &format!("cw{n}")) else {
            continue;
        };
        let be = detect_big_endian(&cw);
        let codewords: Vec<u16> = words(&cw, be).iter().map(|&w| w as u16).collect();
        for (stem, postfilter) in [(format!("outa{n}g"), false), (format!("outb{n}g"), true)] {
            let Some(reference) = find(&dir, &stem) else {
                continue;
            };
            let mut dec = if postfilter {
                Decoder::new()
            } else {
                Decoder::without_postfilter()
            };
            let mut got = vec![];
            dec.decode(&codewords, &mut got);
            failures += compare(
                &format!("decoder cw{n} -> {stem}"),
                &got,
                &words(&reference, be),
            );
            checked += 1;
        }
    }
    eprintln!("{checked} vector pairs checked");
    assert!(
        checked > 0,
        "no recognisable vector files in {}",
        dir.display()
    );
    assert_eq!(failures, 0);
}
