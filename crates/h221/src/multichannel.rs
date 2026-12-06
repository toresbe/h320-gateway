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

/// Position of a frame for alignment: multiframe number times 16 plus
/// its index, modulo 256.
pub fn frame_key(frame: &RxFrame) -> Option<u8> {
    Some(frame.mf_number?.wrapping_mul(16).wrapping_add(frame.index?))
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
            // The newest head: every other head is at most 127 behind it.
            let newest = heads
                .iter()
                .copied()
                .find(|&cand| heads.iter().all(|&h| cand.wrapping_sub(h) < 128))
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
            for q in &mut self.queues {
                while let Some(&(s, _)) = q.front() {
                    let behind = newest.wrapping_sub(s);
                    if behind > 0 && behind < 128 {
                        q.pop_front();
                    } else {
                        break;
                    }
                }
            }
        }
    }
}
