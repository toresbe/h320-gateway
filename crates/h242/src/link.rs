//! Runs a [`Control`] over real H.221 channels.
//!
//! A [`Link`] owns one H.221 [`Receiver`] and [`Transmitter`] per B-channel
//! and connects them to the H.242 state machine. Push received octets in
//! with [`Link::push_rx`]; every 10 ms call [`Link::tx_frames`] for the next
//! frame of each connected channel. Media goes through the multiplex of the
//! current mode on both sides.

use std::collections::VecDeque;

use h221::bits::{BitWriter, Frame};
use h221::multichannel::frame_key;
use h221::{Aligner, Allocation, Receiver, RxEvent, Transmitter, OCTETS_PER_FRAME};

use crate::control::{ChannelStatus, Config, Control, Event};
use crate::mode::Mode;

/// Media from one received frame time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RxMedia {
    /// The far end's mode for these frames.
    pub mode: Mode,
    /// Audio bits of each octet, MSB-aligned.
    pub audio: [u8; OCTETS_PER_FRAME],
    pub video: Vec<bool>,
    /// The far end's audio can be trusted: it is not sending capabilities,
    /// and has commanded its audio mode since it last did. During a
    /// capability set its audio is unreliable: the Vision 600 changes its
    /// audio coding while its BAS is still busy with the set, 240 ms
    /// before the command for it can go out. Covers the start of the call
    /// and any later capability exchange.
    pub settled: bool,
}

#[derive(Debug, Clone)]
struct ChanIo {
    rx: Receiver,
    tx: Transmitter,
    status: ChannelStatus,
}

impl ChanIo {
    fn new(channel_number: u8) -> Self {
        Self {
            rx: Receiver::new(),
            tx: Transmitter::new(channel_number),
            status: ChannelStatus::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Link {
    control: Control,
    io: Vec<Option<ChanIo>>,
    frames_sent: u64,
    aligner: Aligner,
    /// Initial-channel frames are going through the aligner.
    aligning: bool,
    /// Keys of initial-channel frames in the aligner, with their mode.
    aligned_modes: VecDeque<(u8, Mode)>,
    /// The far end's mode for the frames being demultiplexed now, and
    /// changes still to come: (first frame `seq` of the initial channel,
    /// new mode).
    frame_mode: Mode,
    mode_changes: VecDeque<(u64, Mode)>,
    /// The far end's audio is trusted from this initial-channel frame on
    /// (see [`RxMedia::settled`]); `None` while it is sending capabilities
    /// and has not commanded its audio since.
    settled_from: Option<u64>,
    settled: bool,
    /// Classifies the initial channel's BAS codes for the above.
    bas_items: crate::parse::BasParser,
    media: VecDeque<RxMedia>,
    events: VecDeque<Event>,
}

impl Link {
    /// A link whose initial channel is already connected.
    pub fn new(cfg: Config) -> Self {
        let n = cfg.max_channels.max(1);
        let mut io = vec![None; n];
        io[0] = Some(ChanIo::new(1));
        Self {
            control: Control::new(cfg),
            io,
            frames_sent: 0,
            aligner: Aligner::new(n),
            aligning: false,
            aligned_modes: VecDeque::new(),
            frame_mode: Mode::INITIAL,
            mode_changes: VecDeque::new(),
            settled_from: None,
            settled: false,
            bas_items: crate::parse::BasParser::new(),
            media: VecDeque::new(),
            events: VecDeque::new(),
        }
    }

    pub fn control(&self) -> &Control {
        &self.control
    }

    pub fn control_mut(&mut self) -> &mut Control {
        &mut self.control
    }

    pub fn is_connected(&self, ch: usize) -> bool {
        self.io.get(ch).is_some_and(|c| c.is_some())
    }

    pub fn status(&self, ch: usize) -> Option<ChannelStatus> {
        self.io.get(ch)?.as_ref().map(|c| c.status)
    }

    /// B-channel `ch` is now connected to the far end.
    pub fn connect_channel(&mut self, ch: usize) {
        let mut c = ChanIo::new(ch as u8 + 1);
        // Put the new channel's multiframe count in step with channel 0, so
        // the far end can line up frames from both.
        let mut scratch = [0u8; OCTETS_PER_FRAME];
        for _ in 0..self.frames_sent % 256 {
            c.tx.stamp(&mut scratch);
        }
        self.io[ch] = Some(c);
        self.control.channel_connected(ch);
    }

    /// B-channel `ch` was cleared.
    pub fn disconnect_channel(&mut self, ch: usize) {
        self.io[ch] = None;
        self.control.channel_disconnected(ch);
    }

    /// Feeds octets received on channel `ch`.
    pub fn push_rx(&mut self, ch: usize, octets: &[u8]) {
        let Some(io) = self.io[ch].as_mut() else {
            return;
        };
        io.rx.push(octets);
        let events: Vec<RxEvent> = io.rx.drain().collect();
        for ev in events {
            self.on_rx_event(ch, ev);
        }
        self.pump_events();
    }

    fn on_rx_event(&mut self, ch: usize, ev: RxEvent) {
        let Some(io) = self.io[ch].as_mut() else {
            return;
        };
        let before = io.status;
        match ev {
            RxEvent::FrameAligned => io.status.frame_aligned = true,
            RxEvent::FrameAlignmentLost => {
                io.tx.set_e_bit(false);
                io.status.frame_aligned = false;
                io.status.multiframe_aligned = false;
            }
            RxEvent::MultiframeAligned => io.status.multiframe_aligned = true,
            RxEvent::MultiframeAlignmentLost => io.status.multiframe_aligned = false,
            RxEvent::RemoteAlarm(a) => io.status.remote_alarm = a,
            RxEvent::Bas { code, seq, .. } => {
                self.control.rx_bas(ch, code);
                if ch == 0 {
                    // While the far end sends a capability set, its audio
                    // may already be in a mode it can only command once the
                    // set is through (the Vision 600 switches 240 ms early).
                    // Trust it again from the next audio command on.
                    match self.bas_items.push(code) {
                        Some(item)
                            if item.is_capability() || item == crate::parse::BasItem::CapMark =>
                        {
                            self.settled_from = None;
                            self.settled = false;
                        }
                        _ => {}
                    }
                    if self.settled_from.is_none()
                        && code.attribute() == h221::bas::Attribute::AudioCommand
                        && self.control.remote_capabilities().is_some()
                    {
                        self.settled_from = Some(seq + 1);
                    }
                }
                if ch == 0 {
                    let mode = self.control.rx_mode();
                    let last = self
                        .mode_changes
                        .back()
                        .map_or(self.frame_mode, |&(_, m)| m);
                    if mode != last {
                        // Effective from the next sub-multiframe.
                        self.mode_changes.push_back((seq + 1, mode));
                    }
                }
            }
            RxEvent::Frame(f) => self.on_frame(ch, f),
            RxEvent::Multiframe(info) => {
                if self.control.config().trace_bas {
                    self.events.push_back(Event::Multiframe { ch, info });
                }
            }
            // H.221 2.6.2.1: tell the far end about a CRC error it can count.
            RxEvent::Crc { ok } => io.tx.set_e_bit(!ok),
            RxEvent::BasUncorrectable | RxEvent::RemoteCrcError(_) => {}
        }
        if let Some(io) = self.io[ch].as_ref() {
            if io.status != before {
                let st = io.status;
                self.control.rx_status(ch, st);
            }
        }
    }

    /// Demultiplexes received frames with the far end's mode for each
    /// frame. A mode command takes effect at the start of the
    /// sub-multiframe after the one that carried it (H.242), which the
    /// receiver's frame sequence numbers pin down exactly, even for frames
    /// it held back for multiframe numbering.
    fn on_frame(&mut self, ch: usize, f: h221::RxFrame) {
        if ch == 0 {
            while let Some(&(seq, m)) = self.mode_changes.front() {
                if seq > f.seq {
                    break;
                }
                self.frame_mode = m;
                self.mode_changes.pop_front();
            }
            if self.mode_changes.is_empty() {
                // Changes without a BAS code (a reset after lost
                // alignment) apply at once.
                self.frame_mode = self.control.rx_mode();
            }
            if !self.settled && self.settled_from.is_some_and(|s| f.seq >= s) {
                // (`settled` drops at once when capabilities start, above.)
                self.settled = true;
            }
            let mode = self.frame_mode;
            if mode.channels <= 1 {
                if self.aligning {
                    self.aligning = false;
                    self.aligner = Aligner::new(self.io.len());
                    self.aligned_modes.clear();
                }
                self.demux(mode, &[f.data]);
                return;
            }
            if self.aligner.channels() != usize::from(mode.channels) {
                self.aligner = Aligner::new(usize::from(mode.channels));
                self.aligned_modes.clear();
            }
            self.aligning = true;
            if self.aligner.push(0, &f) {
                if let Some(key) = frame_key(&f) {
                    self.aligned_modes.push_back((key, mode));
                }
            }
        } else if ch < self.aligner.channels() {
            self.aligner.push(ch, &f);
            if !self.aligning {
                // Only the initial channel is in use: keep the others'
                // recent frames ready for when the rate goes up.
                self.aligner.trim(32);
            }
        }
        while let Some((key, set)) = self.aligner.pop_keyed() {
            let mode = loop {
                match self.aligned_modes.pop_front() {
                    Some((k, m)) if k == key => break Some(m),
                    Some(_) => continue,
                    None => break None,
                }
            };
            if let Some(mode) = mode {
                self.demux(mode, &set);
            }
        }
    }

    fn demux(&mut self, mode: Mode, frames: &[Frame]) {
        let alloc = mode.allocation();
        let mut audio = [0u8; OCTETS_PER_FRAME];
        let mut video = BitWriter::new();
        alloc.demux(frames, &mut audio, &mut video);
        let n = video.len();
        let video = h221::bits::BitReader::with_len(video.as_bytes(), n).collect();
        self.media.push_back(RxMedia {
            mode,
            audio,
            video,
            settled: self.settled,
        });
    }

    /// The next 10 ms of frames, one per connected channel (`None` for
    /// channels that are not connected). `audio` holds this frame's audio
    /// bits MSB-aligned; video bits are taken from `video` as needed.
    pub fn tx_frames(
        &mut self,
        audio: &[u8; OCTETS_PER_FRAME],
        video: &mut impl Iterator<Item = bool>,
    ) -> Vec<Option<Frame>> {
        self.control.tick(10);
        self.pump_events();
        for ch in 0..self.io.len() {
            if let Some(io) = self.io[ch].as_mut() {
                io.tx.set_a_bit(!io.status.aligned());
                if io.tx.frame_index() % 2 == 0 {
                    let code = self.control.tx_submultiframe(ch);
                    io.tx.send_bas(code);
                }
            }
        }
        let mode = self.control.tx_mode();
        let connected = self.io.iter().take_while(|c| c.is_some()).count();
        let mut alloc: Allocation = mode.allocation();
        alloc.channels = alloc.channels.min(connected).max(1);
        let mut frames = vec![[0xFFu8; OCTETS_PER_FRAME]; alloc.channels];
        alloc.mux(audio, video, &mut frames);
        let mut out = Vec::with_capacity(self.io.len());
        for (ch, io) in self.io.iter_mut().enumerate() {
            out.push(io.as_mut().map(|io| {
                let mut f = frames.get(ch).copied().unwrap_or([0xFF; OCTETS_PER_FRAME]);
                io.tx.stamp(&mut f);
                f
            }));
        }
        self.frames_sent += 1;
        self.pump_events();
        out
    }

    /// Moves events from the controller, acting on the ones that concern
    /// the channels themselves.
    fn pump_events(&mut self) {
        while let Some(ev) = self.control.poll_event() {
            if let Event::DropChannel(ch) = ev {
                self.io[ch] = None;
            }
            self.events.push_back(ev);
        }
    }

    pub fn poll_event(&mut self) -> Option<Event> {
        self.pump_events();
        self.events.pop_front()
    }

    pub fn poll_media(&mut self) -> Option<RxMedia> {
        self.media.pop_front()
    }
}
