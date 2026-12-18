//! Lines up the frames of several B-channels (H.221 multi-connection).
//!
//! Each channel of a 2B call reaches us with its own network delay. Frames
//! carry a multiframe number (N1..N4) and their index in the multiframe, so
//! frame `(n, i)` of every channel was sent at the same time. The aligner
//! holds frames back until every channel has delivered the same `(n, i)`,
//! which tolerates up to 16 multiframes (2.56 s) of differential delay.

use std::collections::VecDeque;

use crate::bits::Frame;
use crate::rx::RxFrame;

/// Position of a frame for alignment, increasing with time modulo 256:
/// 16 times how far the multiframe number has counted down (H.221 §2.2
/// numbers multiframes in descending order), plus the frame's index.
pub fn frame_key(frame: &RxFrame) -> Option<u8> {
    let up = frame.mf_number?.wrapping_neg() & 0x0F;
    Some(up.wrapping_mul(16).wrapping_add(frame.index?))
}

/// Frames older than this many frame times are dropped.
const MAX_QUEUE: usize = 256;

#[derive(Debug, Clone)]
pub struct Aligner {
    queues: Vec<VecDeque<(u8, Frame)>>,
}

impl Aligner {
    /// An aligner for `channels` channels, in channel-number order.
    pub fn new(channels: usize) -> Self {
        Self {
            queues: vec![VecDeque::new(); channels],
        }
    }

    pub fn channels(&self) -> usize {
        self.queues.len()
    }

    /// Adds a received frame from channel `ch` (0 = the initial channel).
    /// Frames without multiframe alignment are ignored; returns whether the
    /// frame was accepted.
    pub fn push(&mut self, ch: usize, frame: &RxFrame) -> bool {
        let Some(key) = frame_key(frame) else {
            return false;
        };
        let q = &mut self.queues[ch];
        q.push_back((key, frame.data));
        if q.len() > MAX_QUEUE {
            q.pop_front();
        }
        true
    }

    /// Frames each channel currently holds back.
    pub fn depth(&self, ch: usize) -> usize {
        self.queues[ch].len()
    }

    /// Drops the oldest frames of any channel holding more than `max`.
    /// While only some channels are in use, keep the others short with
    /// this, so stale frames never wrap round the 256-frame numbering.
    pub fn trim(&mut self, max: usize) {
        for q in &mut self.queues {
            while q.len() > max {
                q.pop_front();
            }
        }
    }

    /// The next set of time-aligned frames, one per channel.
    pub fn pop(&mut self) -> Option<Vec<Frame>> {
        self.pop_keyed().map(|(_, f)| f)
    }

    /// Like [`Aligner::pop`], with the set's position: multiframe number
    /// times 16 plus frame index, modulo 256.
    pub fn pop_keyed(&mut self) -> Option<(u8, Vec<Frame>)> {
        loop {
            let heads: Vec<u8> = self
                .queues
                .iter()
                .map(|q| q.front().map(|&(s, _)| s))
                .collect::<Option<_>>()?;
            // The newest head: every other head is at most 128 behind it.
            // (With two channels exactly 128 apart either could be newest;
            // "at most 128" picks one rather than none.)
            let newest = heads
                .iter()
                .copied()
                .find(|&cand| heads.iter().all(|&h| cand.wrapping_sub(h) <= 128))
                .unwrap_or(heads[0]);
            if heads.iter().all(|&h| h == newest) {
                return Some((
                    newest,
                    self.queues
                        .iter_mut()
                        .map(|q| q.pop_front().unwrap().1)
                        .collect(),
                ));
            }
            let mut dropped = false;
            for q in &mut self.queues {
                while let Some(&(s, _)) = q.front() {
                    let behind = newest.wrapping_sub(s);
                    if behind > 0 && behind <= 128 {
                        q.pop_front();
                        dropped = true;
                    } else {
                        break;
                    }
                }
            }
            if !dropped {
                // No head is behind the chosen one, yet they differ: never
                // spin here (this hung the gateway once); drop the heads
                // that are not at it.
                for q in &mut self.queues {
                    if q.front().is_some_and(|&(s, _)| s != newest) {
                        q.pop_front();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(mf_number: u8, index: u8) -> RxFrame {
        RxFrame {
            data: [0; crate::bits::OCTETS_PER_FRAME],
            seq: 0,
            index: Some(index),
            mf_number: Some(mf_number),
        }
    }

    #[test]
    fn heads_half_the_numbering_apart_do_not_hang() {
        // Keys 0 and 128: each head is exactly 128 behind the other. This
        // once spun forever and hung the gateway.
        let mut a = Aligner::new(2);
        a.push(0, &frame(0, 0));
        a.push(1, &frame(8, 0));
        assert_eq!(frame_key(&frame(8, 0)), Some(128));
        assert!(a.pop().is_none());
        a.push(1, &frame(0, 0));
        assert!(a.pop().is_some());
    }
}
