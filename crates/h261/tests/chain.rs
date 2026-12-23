//! End-to-end tests with a synthetic H.261-shaped bitstream: picture and
//! GOB headers with random filler that never emulates a start code.

use h261::fec::{self, Decoder, Encoder};
use h261::rtp::{Depacketizer, DepacketizerEvent, H261Header, Packetizer, HEADER_LEN};
use h261::BitBuf;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

/// Random bits with no run of more than 8 zeros.
fn filler(rng: &mut Rng, n: usize, out: &mut BitBuf) {
    let mut zeros = 0;
    for _ in 0..n {
        let bit = zeros >= 8 || rng.next() & 1 == 1;
        zeros = if bit { 0 } else { zeros + 1 };
        out.push_bit(bit);
    }
}

/// A CIF-shaped stream: each picture has a PSC, TR, PTYPE and 12 GOBs.
/// Returns the stream and, for each picture, its TR.
fn stream(
    rng: &mut Rng,
    pictures: usize,
    gob_bits: impl Fn(&mut Rng) -> usize,
) -> (BitBuf, Vec<u8>) {
    let mut s = BitBuf::new();
    let mut trs = Vec::new();
    for p in 0..pictures {
        let tr = (p as u32 * 3) % 32;
        trs.push(tr as u8);
        s.push_bits(0x0001, 16);
        s.push_bits(0, 4); // PSC
        s.push_bits(tr, 5);
        s.push_bits(0b000101, 6); // PTYPE (CIF bit set)
        s.push_bit(false); // PEI
        for gn in 1..=12u32 {
            s.push_bits(0x0001, 16);
            s.push_bits(gn, 4);
            s.push_bit(true); // keep GQUANT nonzero so no zero run
            s.push_bits(0b1010, 4);
            let n = gob_bits(rng);
            filler(rng, n, &mut s);
        }
    }
    (s, trs)
}

fn packetize_all(p: &mut Packetizer, s: &BitBuf) -> Vec<h261::Packet> {
    p.push(&mut s.clone());
    p.flush();
    std::iter::from_fn(|| p.pop()).collect()
}

#[test]
fn rtp_round_trip_with_markers_and_tr() {
    let mut rng = Rng(11);
    let (s, trs) = stream(&mut rng, 5, |r| 50 + (r.next() % 3000) as usize);
    let max = 200;
    let mut pk = Packetizer::new(max);
    let packets = packetize_all(&mut pk, &s);

    let mut prev_ebit = 0u8;
    let mut picture = 0;
    for pkt in &packets {
        assert!(pkt.payload().len() <= max);
        // Consecutive packets share a byte split exactly.
        // RFC 4587 does not require this, but vic and others do it.
        assert_eq!((prev_ebit + pkt.header.sbit) % 8, 0);
        prev_ebit = pkt.header.ebit;
        assert_eq!(pkt.temporal_reference, Some(trs[picture]));
        if pkt.marker {
            picture += 1;
        }
    }
    assert_eq!(picture, 5, "one marker per picture");

    let mut dp = Depacketizer::new();
    for (i, pkt) in packets.iter().enumerate() {
        dp.push(1000u16.wrapping_add(i as u16), &pkt.payload());
    }
    assert!(dp.take_events().is_empty());
    assert_eq!(*dp.output(), s);
}

#[test]
fn packets_start_at_gobs_when_they_fit() {
    let mut rng = Rng(5);
    let (s, _) = stream(&mut rng, 2, |_| 400);
    let mut pk = Packetizer::new(1400);
    let packets = packetize_all(&mut pk, &s);
    // One packet per GOB; the picture header shares GOB 1's packet.
    assert_eq!(packets.len(), 24);
    for pkt in &packets {
        assert_eq!(pkt.header.gobn, 0);
        let mut b = BitBuf::from_bytes(&pkt.data);
        b.discard(pkt.header.sbit as usize);
        assert_eq!(
            b.peek_bits(0, 16),
            Some(1),
            "packet starts with a start code"
        );
    }
}

#[test]
fn oversized_gob_is_split_with_gobn() {
    let mut rng = Rng(6);
    let (s, _) = stream(&mut rng, 1, |_| 5000);
    let mut pk = Packetizer::new(300);
    let packets = packetize_all(&mut pk, &s);
    assert!(packets.iter().any(|p| p.header.gobn == 7));
    assert!(packets.iter().all(|p| p.payload().len() <= 300));
}

#[test]
fn loss_resyncs_at_next_start_code() {
    let mut rng = Rng(7);
    let (mut s, _) = stream(&mut rng, 2, |_| 600);
    // A start code ends the last GOB: its filler is not macroblocks, so a
    // flush could take its tail for one cut short, and hold it back.
    s.push_bits(0x0001, 16);
    s.push_bits(0, 4);
    let mut pk = Packetizer::new(1400);
    let packets = packetize_all(&mut pk, &s);
    let mut dp = Depacketizer::new();
    for (i, pkt) in packets.iter().enumerate() {
        if i == 4 {
            continue;
        }
        dp.push(i as u16, &pkt.payload());
    }
    assert_eq!(dp.take_events(), vec![DepacketizerEvent::Loss(1)]);
    // Output is the stream minus exactly packet 4's bits.
    let lost = {
        let mut b = BitBuf::from_bytes(&packets[4].data);
        b.discard(packets[4].header.sbit as usize);
        b.len() - packets[4].header.ebit as usize
    };
    assert_eq!(dp.output().len(), s.len() - 20 - lost);
}

#[test]
fn depacketizer_rejects_short_payload() {
    let mut dp = Depacketizer::new();
    dp.push(0, &[0, 0]);
    assert_eq!(dp.take_events(), vec![DepacketizerEvent::Malformed]);
    let mut bad = H261Header {
        sbit: 7,
        ebit: 7,
        ..Default::default()
    }
    .to_bytes()
    .to_vec();
    bad.push(0xFF);
    dp.push(1, &bad);
    assert_eq!(dp.take_events(), vec![DepacketizerEvent::Malformed]);
    assert_eq!(bad.len(), HEADER_LEN + 1);
}

/// Vision -> FEC line -> gateway -> RTP -> gateway -> FEC line -> Vision.
#[test]
fn full_chain() {
    let mut rng = Rng(8);
    let (s, _) = stream(&mut rng, 4, |r| 100 + (r.next() % 1500) as usize);

    // Terminal side: FEC-encode, pad with fill so everything is sent.
    let mut enc = Encoder::new();
    let mut line = enc.pull(fec::FRAME_BITS * 2);
    enc.push_data(&mut s.clone());
    let frames = s.len().div_ceil(fec::DATA_BITS) + 12;
    line.append(&mut enc.pull(fec::FRAME_BITS * frames));
    // Leftover under 492 bits stays in the encoder; send it padded with
    // something decodable-agnostic by checking only the prefix below.
    let mut rx_line = BitBuf::new();
    rx_line.push_bits(0b1011, 4); // bit offset
    rx_line.append(&mut line);

    // Gateway: strip FEC, packetize.
    let mut dec = Decoder::default();
    dec.push(&mut rx_line);
    assert!(dec.is_locked());
    let mut video = dec.output().take(usize::MAX);
    let sent = video.len();
    assert_eq!(video, s.clone().take(sent));
    let mut pk = Packetizer::new(1200);
    pk.push(&mut video);
    pk.flush();

    // Gateway, other direction: depacketize, FEC-encode.
    let mut dp = Depacketizer::new();
    let mut seq = 0u16;
    while let Some(p) = pk.pop() {
        dp.push(seq, &p.payload());
        seq += 1;
    }
    let mut enc2 = Encoder::new();
    enc2.push_data(dp.output());
    let mut line2 = enc2.pull(fec::FRAME_BITS * (frames + 10));

    // Terminal: strip FEC again.
    let mut dec2 = Decoder::default();
    dec2.push(&mut line2);
    let out = dec2.output().take(usize::MAX);
    let n = out.len();
    assert!(n + fec::DATA_BITS > sent);
    assert_eq!(out, s.clone().take(n));
}
