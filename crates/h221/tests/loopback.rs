//! End-to-end tests: Transmitter -> octet stream -> Receiver.

use h221::bas::codes;
use h221::bits::{BitReader, BitWriter};
use h221::{Aligner, Allocation, BasCode, Frame, Receiver, RxEvent, Transmitter};

/// Small deterministic PRNG so the tests need no dependencies.
struct XorShift(u64);
impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn byte(&mut self) -> u8 {
        self.next() as u8
    }
    fn bit(&mut self) -> bool {
        self.next() & 1 == 1
    }
}

/// Builds `n` stamped frames with random payload.
fn make_frames(tx: &mut Transmitter, rng: &mut XorShift, n: usize) -> Vec<Frame> {
    (0..n)
        .map(|_| {
            let mut f: Frame = std::array::from_fn(|_| rng.byte());
            tx.stamp(&mut f);
            f
        })
        .collect()
}

fn frames_of(events: &[RxEvent]) -> Vec<h221::RxFrame> {
    events
        .iter()
        .filter_map(|e| match e {
            RxEvent::Frame(f) => Some(f.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn aligns_after_random_prefix_and_delivers_frames() {
    let mut rng = XorShift(0x1234_5678);
    let mut tx = Transmitter::new(1);
    tx.send_bas(codes::AUDIO_G728);
    tx.send_bas(codes::RATE_64);
    let frames = make_frames(&mut tx, &mut rng, 64);

    // Start mid-frame, after 37 octets of noise and 50 octets of frame 0.
    let mut stream: Vec<u8> = (0..37).map(|_| rng.byte()).collect();
    for f in &frames {
        stream.extend_from_slice(f);
    }
    let stream = &stream[37 + 50..];

    let mut rx = Receiver::new();
    // Deliver in odd-sized chunks, as a B-channel driver would.
    for chunk in stream.chunks(33) {
        rx.push(chunk);
    }
    let events: Vec<RxEvent> = rx.drain().collect();

    assert!(events.contains(&RxEvent::FrameAligned));
    assert!(events.contains(&RxEvent::MultiframeAligned));
    assert!(!events
        .iter()
        .any(|e| matches!(e, RxEvent::FrameAlignmentLost)));
    assert!(!events
        .iter()
        .any(|e| matches!(e, RxEvent::Crc { ok: false })));
    assert!(
        events
            .iter()
            .filter(|e| matches!(e, RxEvent::Crc { ok: true }))
            .count()
            > 20
    );

    let bas: Vec<BasCode> = events
        .iter()
        .filter_map(|e| match e {
            RxEvent::Bas { code, .. } => Some(*code),
            _ => None,
        })
        .collect();
    assert!(bas.contains(&codes::RATE_64));

    // Alignment starts at the first even frame, frame 2. Every frame from
    // there on arrives intact and in order.
    let got = frames_of(&events);
    assert_eq!(got.len(), frames.len() - 2);
    for (g, f) in got.iter().zip(&frames[2..]) {
        assert_eq!(&g.data, f);
    }
    // Once multiframe aligned, index and number match the transmitter.
    for (k, g) in got.iter().enumerate() {
        let sent = k + 2;
        if let (Some(i), Some(n)) = (g.index, g.mf_number) {
            assert_eq!(usize::from(i), sent % 16);
            // Multiframes are numbered counting down (H.221 §2.2).
            assert_eq!(usize::from(n), (16 - (sent / 16) % 16) % 16);
        }
    }
    assert!(got.last().unwrap().index.is_some());
}

#[test]
fn corrects_bas_errors_and_reports_crc_errors() {
    let mut rng = XorShift(99);
    let mut tx = Transmitter::new(1);
    tx.set_idle_bas(vec![codes::AUDIO_G722_56]);
    let mut frames = make_frames(&mut tx, &mut rng, 32);
    // Two bit errors in the BAS of sub-multiframe 10 (frames 20 and 21):
    // SC bit 12 (octet 12) of the even frame and SC bit 15 of the odd frame.
    frames[20][11] ^= 1;
    frames[21][14] ^= 1;

    let mut rx = Receiver::new();
    for f in &frames {
        rx.push(f);
    }
    let events: Vec<RxEvent> = rx.drain().collect();
    assert!(events.iter().any(|e| matches!(
        e,
        RxEvent::Bas {
            code: codes::AUDIO_G722_56,
            corrected: 2,
            ..
        }
    )));
    assert!(!events
        .iter()
        .any(|e| matches!(e, RxEvent::BasUncorrectable)));
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, RxEvent::Crc { ok: false }))
            .count(),
        1
    );
}

#[test]
fn loses_and_regains_frame_alignment() {
    let mut rng = XorShift(7);
    let mut tx = Transmitter::new(1);
    let mut frames = make_frames(&mut tx, &mut rng, 80);
    // Break the FAW of three consecutive even frames: 20, 22, 24.
    for i in [20, 22, 24] {
        frames[i][2] ^= 1;
    }
    let mut rx = Receiver::new();
    for f in &frames {
        rx.push(f);
    }
    let events: Vec<RxEvent> = rx.drain().collect();
    let lost = events
        .iter()
        .position(|e| *e == RxEvent::FrameAlignmentLost)
        .expect("lost");
    assert!(events[lost..].contains(&RxEvent::FrameAligned));
    assert!(events[lost..].contains(&RxEvent::MultiframeAligned));
    assert!(rx.is_frame_aligned());
}

#[test]
fn two_channels_with_differential_delay_are_realigned() {
    let mut rng = XorShift(0xBEEF);
    let alloc = Allocation::audio_video(2, 2);
    let mut tx1 = Transmitter::new(1);
    let mut tx2 = Transmitter::new(2);
    tx1.send_bas(codes::RATE_2X64);

    let nframes = 120;
    let video: Vec<bool> = (0..alloc.video_bits_per_frame() * nframes)
        .map(|_| rng.bit())
        .collect();
    let mut video_iter = video.iter().copied();
    let mut audio_sent = Vec::new();
    let mut ch1 = Vec::new();
    let mut ch2 = Vec::new();
    for _ in 0..nframes {
        let audio: [u8; 80] = std::array::from_fn(|_| rng.byte() & 0xC0);
        let mut set = [[0u8; 80]; 2];
        alloc.mux(&audio, &mut video_iter, &mut set);
        tx1.stamp(&mut set[0]);
        tx2.stamp(&mut set[1]);
        ch1.extend_from_slice(&set[0]);
        ch2.extend_from_slice(&set[1]);
        audio_sent.push(audio);
    }

    // Channel 2 arrives 37 frames and 13 octets later than channel 1.
    let delay = 37 * 80 + 13;
    let mut ch2_delayed: Vec<u8> = (0..delay).map(|_| rng.byte()).collect();
    ch2_delayed.extend_from_slice(&ch2);

    let mut rx = [Receiver::new(), Receiver::new()];
    let mut aligner = Aligner::new(2);
    let mut video_got = BitWriter::new();
    let mut audio_got = Vec::new();
    let mut channel_numbers = [None, None];
    let step = 160;
    let total = ch2_delayed.len().max(ch1.len());
    for start in (0..total).step_by(step) {
        for (c, data) in [&ch1, &ch2_delayed].into_iter().enumerate() {
            if start < data.len() {
                rx[c].push(&data[start..(start + step).min(data.len())]);
            }
            while let Some(ev) = rx[c].poll() {
                match ev {
                    RxEvent::Frame(f) => {
                        aligner.push(c, &f);
                    }
                    RxEvent::Multiframe(info) => channel_numbers[c] = Some(info.channel),
                    _ => {}
                }
            }
        }
        while let Some(set) = aligner.pop() {
            let mut audio = [0u8; 80];
            alloc.demux(&set, &mut audio, &mut video_got);
            audio_got.push(audio);
        }
    }

    assert_eq!(channel_numbers, [Some(1), Some(2)]);
    assert!(
        audio_got.len() > 40,
        "only {} aligned frames",
        audio_got.len()
    );

    // The aligned output is a contiguous run of the sent frames.
    let first = audio_sent
        .iter()
        .position(|a| *a == audio_got[0])
        .expect("first frame found");
    for (k, a) in audio_got.iter().enumerate() {
        assert_eq!(*a, audio_sent[first + k], "audio frame {k}");
    }
    let per = alloc.video_bits_per_frame();
    let got: Vec<bool> = BitReader::with_len(video_got.as_bytes(), video_got.len()).collect();
    assert_eq!(got.len(), audio_got.len() * per);
    assert_eq!(got[..], video[first * per..(first + audio_got.len()) * per]);
}
