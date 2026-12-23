//! Cutting real H.261 (from ffmpeg's encoder) at macroblock boundaries.
//!
//! `ffmpeg-cif.h261` is busy, finely quantized CIF whose GOBs do not fit
//! one RTP packet; `ffmpeg-qcif.h261` has moving objects (motion vectors)
//! at 60 kbit/s.

use h261::mb::{last_boundary, MbState};
use h261::rtp::{Depacketizer, H261Header, Packetizer, HEADER_LEN};
use h261::BitBuf;

const CIF: &[u8] = include_bytes!("data/ffmpeg-cif.h261");
const QCIF: &[u8] = include_bytes!("data/ffmpeg-qcif.h261");

/// The stream cut at GOB start codes, picture headers kept with GOB 1.
fn gobs(stream: &[u8]) -> Vec<BitBuf> {
    let bits = BitBuf::from_bytes(stream);
    let mut starts = Vec::new();
    let mut after_picture = false;
    for i in 0..bits.len().saturating_sub(20) {
        if bits.peek_bits(i, 16) == Some(1) {
            if !after_picture {
                starts.push(i);
            }
            after_picture = bits.peek_bits(i + 16, 4) == Some(0);
        }
    }
    starts.push(bits.len());
    starts
        .windows(2)
        .map(|w| (w[0]..w[1]).map(|i| bits.get(i).unwrap()).collect())
        .collect()
}

#[test]
fn every_gob_parses_to_its_end() {
    for (stream, pictures, per_picture) in [(CIF, 4, 12), (QCIF, 12, 3)] {
        let gobs = gobs(stream);
        assert_eq!(gobs.len(), pictures * per_picture);
        let mut vectors = 0;
        for g in &gobs {
            let b = last_boundary(g, None, g.len()).expect("valid").unwrap();
            // At most byte alignment follows, at the end of the stream.
            assert!(g.len() - b.pos < 8, "{} of {} bits", b.pos, g.len());
            assert!((1..=33).contains(&b.state.mba));
            vectors += u32::from(b.state.mv != (0, 0));
        }
        if stream == QCIF {
            assert!(vectors > 0, "the test stream has no motion");
        }
    }
}

/// Starting again from any boundary gives the same end as one pass, so the
/// state carried between packets is all a decoder needs.
#[test]
fn state_carries_across_every_boundary() {
    for g in gobs(QCIF) {
        let whole = last_boundary(&g, None, g.len()).unwrap().unwrap();
        for limit in (0..whole.pos).step_by(499) {
            let Some(b) = last_boundary(&g, None, limit).unwrap() else {
                continue;
            };
            let rest: BitBuf = g.iter().skip(b.pos).collect();
            let end = last_boundary(&rest, Some(b.state), rest.len())
                .unwrap()
                .unwrap();
            assert_eq!((b.pos + end.pos, end.state), (whole.pos, whole.state));
        }
    }
}

#[test]
fn oversized_gobs_are_cut_between_macroblocks() {
    let max = 600;
    let mut p = Packetizer::new(max);
    p.push(&mut BitBuf::from_bytes(CIF));
    p.flush();
    let mut d = Depacketizer::new();
    let mut inside = 0;
    let mut seq = 0;
    while let Some(pkt) = p.pop() {
        let payload = pkt.payload();
        assert!(payload.len() <= max, "{} bytes", payload.len());
        let h = H261Header::parse(&payload).unwrap();
        let mut bits = BitBuf::from_bytes(&payload[HEADER_LEN..]);
        bits.discard(usize::from(h.sbit));
        let bits = bits.take(bits.len() - usize::from(h.ebit));
        // Each packet parses on its own, from its header alone, to its end.
        let start = (h.gobn != 0).then(|| MbState {
            gobn: h.gobn,
            mba: h.mbap + 1,
            quant: h.quant,
            mv: (h.hmvd, h.vmvd),
        });
        inside += u32::from(start.is_some());
        let end = last_boundary(&bits, start, bits.len())
            .expect("macroblocks")
            .expect("at least one");
        // (ffmpeg pads each picture to a whole byte.)
        assert!(
            bits.len() - end.pos < 8,
            "packet {seq} ends inside a macroblock"
        );
        d.push(seq, &payload);
        seq += 1;
    }
    assert!(inside > 20, "only {inside} packets start inside a GOB");
    // Nothing is lost but the final byte alignment.
    let sent = BitBuf::from_bytes(CIF);
    let got = d.output();
    assert!(sent.len() - got.len() < 8);
    assert!(got.iter().eq(sent.iter().take(got.len())));
}

/// A pause in the middle of a macroblock holds that macroblock back.
#[test]
fn flush_stops_at_a_macroblock() {
    let mut p = Packetizer::new(1200);
    let mut d = Depacketizer::new();
    let mut seq = 0;
    let stream = BitBuf::from_bytes(QCIF);
    let mut all = stream.clone();
    while !all.is_empty() {
        // One BCH frame of video at a time, with a pause after each.
        p.push(&mut all.take(492));
        p.flush();
        while let Some(pkt) = p.pop() {
            let h = pkt.header;
            if h.gobn != 0 {
                assert!(h.quant != 0, "state unknown inside a GOB");
            }
            d.push(seq, &pkt.payload());
            seq += 1;
        }
    }
    let got = d.output();
    assert!(stream.len() - got.len() < 8);
    assert!(got.iter().eq(stream.iter().take(got.len())));
}

#[test]
fn nonsense_is_not_macroblocks() {
    let mut b = BitBuf::new();
    b.push_bits(1, 16);
    b.push_bits(3, 4);
    b.push_bits(10, 5);
    b.push_bit(false);
    b.push_bits(0b0000_0001_0000, 12); // no such MBA code
    b.push_bits(0xFFFF, 16);
    assert!(last_boundary(&b, None, b.len()).is_err());
}
