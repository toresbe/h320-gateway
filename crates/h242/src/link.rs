//! Runs a [`Control`] over real H.221 channels.
//!
//! A [`Link`] owns one H.221 [`Receiver`] and [`Transmitter`] per B-channel
//! and connects them to the H.242 state machine. Push received octets in
//! with [`Link::push_rx`]; every 10 ms call [`Link::tx_frames`] for the next
//! frame of each connected channel. Media goes through the multiplex of the
//! current mode on both sides.

use std::collections::VecDeque;

use h221::bits::{BitWriter, Frame};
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
    aligner_mode: Option<Mode>,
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
            aligner_mode: None,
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
                io.status.frame_aligned = false;
                io.status.multiframe_aligned = false;
            }
            RxEvent::MultiframeAligned => io.status.multiframe_aligned = true,
            RxEvent::MultiframeAlignmentLost => io.status.multiframe_aligned = false,
            RxEvent::RemoteAlarm(a) => io.status.remote_alarm = a,
            RxEvent::Bas { code, .. } => self.control.rx_bas(ch, code),
            RxEvent::Frame(f) => self.on_frame(ch, f),
            RxEvent::BasUncorrectable
            | RxEvent::Crc { .. }
            | RxEvent::RemoteCrcError(_)
            | RxEvent::Multiframe(_) => {}
        }
        if let Some(io) = self.io[ch].as_ref() {
            if io.status != before {
                let st = io.status;
                self.control.rx_status(ch, st);
            }
        }
    }

    /// Demultiplexes received frames with the far end's current mode.
    ///
    /// SPEC-CHECK / TODO: a mode command applies from the sub-multiframe
    /// after the one that carried it. The H.221 receiver reports the BAS
    /// code before it releases frames it held back for multiframe
    /// numbering, so here a new mode can apply up to 6 frames early. A
    /// frame sequence number from the receiver would make this exact.
    fn on_frame(&mut self, ch: usize, f: h221::RxFrame) {
        let mode = self.control.rx_mode();
        if mode.channels <= 1 {
            self.aligner_mode = None;
            if ch == 0 {
                self.demux(mode, &[f.data]);
            }
            return;
        }
        if self.aligner_mode != Some(mode) {
            self.aligner = Aligner::new(usize::from(mode.channels));
            self.aligner_mode = Some(mode);
        }
        if ch < self.aligner.channels() {
            self.aligner.push(ch, &f);
        }
        while let Some(set) = self.aligner.pop() {
            self.demux(mode, &set);
        }
    }

    fn demux(&mut self, mode: Mode, frames: &[Frame]) {
        let alloc = mode.allocation();
        let mut audio = [0u8; OCTETS_PER_FRAME];
        let mut video = BitWriter::new();
        alloc.demux(frames, &mut audio, &mut video);
        let n = video.len();
        let video = h221::bits::BitReader::with_len(video.as_bytes(), n).collect();
        self.media.push_back(RxMedia { mode, audio, video });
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
