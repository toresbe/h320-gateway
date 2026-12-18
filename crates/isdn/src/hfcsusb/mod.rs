//! Userspace driver for Cologne Chip HFC-S USB adapters in NT mode, such
//! as the DrayTek miniVigor 128 USB (0675:1688). Implements [`Chip`].
//!
//! It talks to the device through Linux usbfs, with no kernel ISDN
//! support: the chip logic is ported from the kernel's mISDN `hfcsusb.c`
//! (Peter Sprenger, Martin Bachem). The chip does the D-channel HDLC
//! framing and FCS in hardware; the B-channels run transparent.
//!
//! One thread per device runs the USB side: it keeps isochronous OUT
//! URBs queued for the D- and B-channel transmit FIFOs (one packet per
//! millisecond, sized by [`fifo::TxFlow`]), keeps the receive endpoints
//! (interrupt or isochronous, depending on the device) polled, and does
//! register writes. Layer-1 state comes from the status octets of the
//! receive transfers.
//!
//! The process needs read-write access to the device node; see
//! `rig/udev/`. If the kernel's `hfcsusb` module is bound to the device,
//! it is detached (not reset).

pub mod fifo;
pub mod regs;
pub mod usbfs;

use std::collections::VecDeque;
use std::io;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use tokio::sync::mpsc;

use crate::chip::{Chip, ChipEvent, L1Command, NtState};
use crate::port::{reverse_bits_in_place, BChannelId, BChannelRx, BChannelTx};
use fifo::{EndpointConfig, RxFifo, TxFlow, ISO_PACKETS};
use regs::{Led, Leds};
use usbfs::{DeviceHandle, TransferType, Urb, UsbDevice};

#[derive(Debug, Clone)]
pub struct HfcConfig {
    /// Reverse the bits of every B-channel octet, so callers see the first
    /// bit on the line as the most significant. The HFC puts the first bit
    /// in the least significant bit. Confirmed on the miniVigor with the
    /// Vision 600 (2026-12-11).
    pub reverse_b_bits: bool,
    /// Isochronous URBs kept queued per FIFO, each 8 ms. The kernel driver
    /// uses 2; a userspace thread gets more slack with 3.
    pub urbs_per_fifo: usize,
    /// Ask for real-time scheduling (SCHED_FIFO) for the USB thread.
    /// Needs CAP_SYS_NICE; without it the thread runs normally.
    pub realtime: bool,
}

impl Default for HfcConfig {
    fn default() -> Self {
        HfcConfig {
            reverse_b_bits: true,
            urbs_per_fifo: 3,
            realtime: true,
        }
    }
}

/// HFC-S USB devices present, with their model.
pub fn devices() -> io::Result<Vec<(UsbDevice, &'static regs::Model)>> {
    Ok(usbfs::list_devices()?
        .into_iter()
        .filter_map(|d| regs::model(d.vendor, d.product).map(|m| (d, m)))
        .collect())
}

/// Find a device: `None` takes the first one; otherwise a sysfs port
/// name (such as `3-2`), `BUS:ADDR` or `VID:PID` in hex.
pub fn find(which: Option<&str>) -> io::Result<(UsbDevice, &'static regs::Model)> {
    let devs = devices()?;
    let found = match which {
        None => devs.first(),
        Some(w) => devs.iter().find(|(d, _)| {
            d.port == w
                || format!("{}:{}", d.bus, d.address) == w
                || format!("{:04x}:{:04x}", d.vendor, d.product) == w.to_lowercase()
        }),
    };
    found.cloned().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "no HFC-S USB device{}; found {:?}",
                which.map(|w| format!(" {w:?}")).unwrap_or_default(),
                devs.iter()
                    .map(|(d, m)| format!("{} {}", d.port, m.name))
                    .collect::<Vec<_>>()
            ),
        )
    })
}

/// A B-channel's state shared between its halves and the USB thread.
struct BShared {
    tx: Mutex<VecDeque<u8>>,
}

/// Most octets a B-channel transmit queue holds (2 s); beyond this the
/// oldest are dropped, which only happens if the line stops taking data.
const MAX_TX_QUEUE: usize = 16000;

enum Cmd {
    L1(L1Command),
    SendD(Vec<u8>),
    OpenB {
        ch: BChannelId,
        gen: u64,
        shared: Arc<BShared>,
        rx: mpsc::UnboundedSender<Vec<u8>>,
    },
    CloseB {
        ch: BChannelId,
        gen: u64,
    },
    Shutdown,
}

/// The chip, as seen from the async side.
pub struct HfcsUsb {
    cmds: std_mpsc::Sender<Cmd>,
    events: mpsc::UnboundedReceiver<ChipEvent>,
    error: Arc<Mutex<Option<io::Error>>>,
    thread: Option<thread::JoinHandle<()>>,
    cfg: HfcConfig,
    gen: u64,
    name: String,
}

impl HfcsUsb {
    /// Open and initialise the device in NT mode and start its USB thread.
    pub fn open(dev: &UsbDevice, cfg: HfcConfig) -> io::Result<Self> {
        let model = regs::model(dev.vendor, dev.product)
            .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "not an HFC-S USB device"))?;
        let mut h = DeviceHandle::open(dev)?;
        let alts = h.descriptors()?;
        let ep = fifo::select(&alts).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                format!("no usable endpoint layout in {alts:?}"),
            )
        })?;
        h.claim_interface(ep.interface as u32)?;
        let id = read_reg(&h, regs::CHIP_ID)?;
        if id != regs::CHIP_ID_HFCSUSB {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("chip id {id:#04x}, not an HFC-S USB"),
            ));
        }
        h.set_interface(ep.interface as u32, ep.alt as u32)?;
        let name = format!("{} at {}", model.name, dev.port);
        tracing::info!(
            "HFC-S USB: {name}, {:?}, interface {} alt {}",
            ep.layout,
            ep.interface,
            ep.alt
        );

        let (ctx, crx) = std_mpsc::channel();
        let (etx, erx) = mpsc::unbounded_channel();
        let error = Arc::new(Mutex::new(None));
        let mut io = Io::new(h, ep, model.leds.map(Leds::new), cfg.clone(), crx, etx);
        io.init()?;
        let err2 = error.clone();
        let realtime = cfg.realtime;
        let thread = thread::Builder::new()
            .name("hfcsusb".into())
            .spawn(move || {
                if realtime {
                    set_realtime();
                }
                if let Err(e) = io.run() {
                    tracing::error!("HFC-S USB: {e}");
                    *err2.lock().unwrap() = Some(e);
                }
                io.shutdown();
            })?;
        Ok(HfcsUsb {
            cmds: ctx,
            events: erx,
            error,
            thread: Some(thread),
            cfg,
            gen: 0,
            name,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn send(&self, c: Cmd) -> io::Result<()> {
        self.cmds.send(c).map_err(|_| self.dead())
    }

    fn dead(&self) -> io::Error {
        match self.error.lock().unwrap().as_ref() {
            Some(e) => io::Error::new(e.kind(), format!("HFC-S USB thread stopped: {e}")),
            None => io::Error::new(io::ErrorKind::BrokenPipe, "HFC-S USB thread stopped"),
        }
    }
}

impl Drop for HfcsUsb {
    fn drop(&mut self) {
        let _ = self.cmds.send(Cmd::Shutdown);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn set_realtime() {
    let p = libc::sched_param { sched_priority: 20 };
    // SAFETY: plain syscall on the calling thread.
    let r = unsafe { libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &p) };
    if r != 0 {
        tracing::info!(
            "HFC-S USB: no real-time scheduling ({}); running at normal priority",
            io::Error::from_raw_os_error(r)
        );
    }
}

impl Chip for HfcsUsb {
    type BRx = HfcBRx;
    type BTx = HfcBTx;

    fn l1_command(&mut self, cmd: L1Command) -> io::Result<()> {
        self.send(Cmd::L1(cmd))
    }

    fn send_d(&mut self, frame: &[u8]) -> io::Result<()> {
        self.send(Cmd::SendD(frame.to_vec()))
    }

    async fn next_event(&mut self) -> io::Result<ChipEvent> {
        match self.events.recv().await {
            Some(e) => Ok(e),
            None => Err(self.dead()),
        }
    }

    fn open_b(&mut self, ch: BChannelId) -> io::Result<(HfcBRx, HfcBTx)> {
        self.gen += 1;
        let shared = Arc::new(BShared {
            tx: Mutex::new(VecDeque::new()),
        });
        let (rtx, rrx) = mpsc::unbounded_channel();
        self.send(Cmd::OpenB {
            ch,
            gen: self.gen,
            shared: shared.clone(),
            rx: rtx,
        })?;
        let guard = Arc::new(BGuard {
            ch,
            gen: self.gen,
            cmds: self.cmds.clone(),
        });
        Ok((
            HfcBRx {
                rx: rrx,
                pending: VecDeque::new(),
                _guard: guard.clone(),
            },
            HfcBTx {
                shared,
                reverse: self.cfg.reverse_b_bits,
                _guard: guard,
            },
        ))
    }
}

/// Switches the channel off when both halves are gone.
struct BGuard {
    ch: BChannelId,
    gen: u64,
    cmds: std_mpsc::Sender<Cmd>,
}

impl Drop for BGuard {
    fn drop(&mut self) {
        let _ = self.cmds.send(Cmd::CloseB {
            ch: self.ch,
            gen: self.gen,
        });
    }
}

/// Receive half of a B-channel.
pub struct HfcBRx {
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
    pending: VecDeque<u8>,
    _guard: Arc<BGuard>,
}

impl BChannelRx for HfcBRx {
    async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pending.is_empty() {
            match self.rx.recv().await {
                Some(c) => self.pending.extend(c),
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.pending.len());
        for (d, s) in buf.iter_mut().zip(self.pending.drain(..n)) {
            *d = s;
        }
        Ok(n)
    }
}

/// Transmit half of a B-channel.
///
/// Writes go into a queue that the USB thread drains at the line rate
/// (8000 octets per second). The caller paces itself by writing as many
/// octets as it reads: both directions share the S0 clock. If the queue
/// runs dry the line gets idle octets, which shifts H.221 framing, so
/// keep some octets queued ahead.
pub struct HfcBTx {
    shared: Arc<BShared>,
    reverse: bool,
    _guard: Arc<BGuard>,
}

impl HfcBTx {
    /// Octets queued and not yet handed to the chip.
    pub fn queued(&self) -> usize {
        self.shared.tx.lock().unwrap().len()
    }
}

impl BChannelTx for HfcBTx {
    async fn write(&mut self, data: &[u8]) -> io::Result<()> {
        let mut q = self.shared.tx.lock().unwrap();
        if self.reverse {
            q.extend(data.iter().map(|b| b.reverse_bits()));
        } else {
            q.extend(data);
        }
        if q.len() > MAX_TX_QUEUE {
            let excess = q.len() - MAX_TX_QUEUE;
            q.drain(..excess);
            tracing::warn!("HFC-S USB: B-channel transmit queue overflow, {excess} octets dropped");
        }
        Ok(())
    }
}

// --- the USB thread ------------------------------------------------------------

fn read_reg(h: &DeviceHandle, reg: u8) -> io::Result<u8> {
    let mut b = [0u8];
    let n = h.control(0xc0, regs::REQ_READ, 0, reg as u16, &mut b, CTRL_TIMEOUT)?;
    if n != 1 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "short register read",
        ));
    }
    Ok(b[0])
}

const CTRL_TIMEOUT: Duration = Duration::from_millis(100);

/// One open B-channel, as the thread sees it.
struct BChan {
    gen: u64,
    shared: Arc<BShared>,
    rx: mpsc::UnboundedSender<Vec<u8>>,
}

/// Per-FIFO state in the thread.
struct FifoState {
    ep: fifo::FifoEndpoint,
    /// URB slots of this FIFO that are submitted.
    in_flight: usize,
    active: bool,
    tx: Option<TxFlow>,
    rx: Option<RxFifo>,
}

struct Slot {
    urb: Box<Urb>,
    fifo: usize,
    submitted: bool,
}

struct Io {
    h: DeviceHandle,
    ep: EndpointConfig,
    leds: Option<Leds>,
    cfg: HfcConfig,
    cmds: std_mpsc::Receiver<Cmd>,
    events: mpsc::UnboundedSender<ChipEvent>,
    fifos: Vec<Option<FifoState>>,
    slots: Vec<Slot>,
    /// Threshold report bits from the last receive status.
    threshold: u8,
    l1_state: Option<u8>,
    d_queue: VecDeque<Vec<u8>>,
    d_cur: Option<(Vec<u8>, usize)>,
    b: [Option<BChan>; 2],
    /// B-channels enabled in SCTRL/SCTRL_R.
    b_active: [bool; 2],
    scratch: Vec<u8>,
}

fn is_tx(fifo: usize) -> bool {
    fifo % 2 == 0
}

fn urb_status_name(st: i32) -> String {
    io::Error::from_raw_os_error(-st).to_string()
}

impl Io {
    fn new(
        h: DeviceHandle,
        ep: EndpointConfig,
        leds: Option<Leds>,
        cfg: HfcConfig,
        cmds: std_mpsc::Receiver<Cmd>,
        events: mpsc::UnboundedSender<ChipEvent>,
    ) -> Self {
        let fifos = (0..regs::NUM_FIFOS)
            .map(|i| {
                ep.fifos[i].map(|e| FifoState {
                    ep: e,
                    in_flight: 0,
                    active: false,
                    tx: None,
                    rx: None,
                })
            })
            .collect();
        Io {
            h,
            ep,
            leds,
            cfg,
            cmds,
            events,
            fifos,
            slots: Vec::new(),
            threshold: 0,
            l1_state: None,
            d_queue: VecDeque::new(),
            d_cur: None,
            b: [None, None],
            b_active: [false, false],
            scratch: Vec::new(),
        }
    }

    fn write_reg(&self, reg: u8, val: u8) -> io::Result<()> {
        self.h
            .control(
                0x40,
                regs::REQ_WRITE,
                val as u16,
                reg as u16,
                &mut [],
                CTRL_TIMEOUT,
            )
            .map(|_| ())
            .map_err(|e| io::Error::new(e.kind(), format!("register {reg:#04x} write: {e}")))
    }

    fn led(&mut self, led: Led, on: bool) -> io::Result<()> {
        if let Some(v) = self.leds.as_mut().and_then(|l| l.set(led, on)) {
            self.write_reg(regs::P_DATA, v)?;
        }
        Ok(())
    }

    /// `reset_hfcsusb` and `setPortMode` for NT, then start the D-channel.
    fn init(&mut self) -> io::Result<()> {
        use regs::*;
        self.write_reg(CIRM, 8)?; // chip reset
        self.write_reg(CIRM, 0x10)?; // aux = output, reset off
        let ps = (self.ep.packet_size / 8) as u8;
        self.write_reg(USB_SIZE, ps | (ps << 4))?;
        self.write_reg(USB_SIZE_I, self.ep.iso_packet_size as u8)?;
        self.write_reg(MST_MODE1, 0)?;
        self.write_reg(MST_MODE0, 1)?; // PCM/GCI master mode
        self.write_reg(F_THRES, (TX_THRESHOLD / 8) | ((RX_THRESHOLD / 8) << 4))?;
        for i in 0..NUM_FIFOS as u8 {
            self.write_reg(FIFO, i)?;
            self.write_reg(HDLC_PAR, if (i as usize) <= B2_RX { 0 } else { 2 })?;
            self.write_reg(CON_HDLC, 0x08)?; // FIFO enabled, HDLC
            self.write_reg(INC_RES_F, 2)?; // reset the FIFO
        }
        self.write_reg(SCTRL_R, 0)?; // both B receivers off
        if let Some(v) = self.leds.as_mut().map(Leds::power_on) {
            self.write_reg(P_DATA, v)?;
        }
        // NT mode, G1.
        self.write_reg(SCTRL, 0x44)?;
        self.write_reg(SCTRL_E, 0x09)?;
        self.write_reg(CLKDEL, CLKDEL_NT)?;
        self.write_reg(STATES, 1 | STATES_LOAD_STATE)?;
        self.write_reg(STATES, 1)?;
        self.start_fifo(D_TX)?;
        self.start_fifo(D_RX)?;
        Ok(())
    }

    fn start_fifo(&mut self, n: usize) -> io::Result<()> {
        let urbs = self.cfg.urbs_per_fifo;
        let Some(f) = self.fifos[n].as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("device has no endpoint for FIFO {n}"),
            ));
        };
        if f.active {
            return Ok(());
        }
        f.active = true;
        let max = f.ep.max_packet as usize;
        let iso = f.ep.ty == TransferType::Isochronous;
        if is_tx(n) {
            f.tx = Some(TxFlow::new(n == regs::D_TX));
        } else {
            f.rx = Some(RxFifo::new(max, n >= regs::D_RX));
        }
        let addr = f.ep.address;
        // Interrupt IN endpoints: two transfers queued, as the host
        // controller then polls back to back.
        let count = if iso { urbs } else { 2 };
        // Reuse idle slots of this FIFO from an earlier open first.
        let mut have: Vec<usize> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.fifo == n && !s.submitted)
            .map(|(i, _)| i)
            .collect();
        while have.len() < count {
            let idx = self.slots.len();
            let urb = if iso {
                Urb::new(
                    usbfs::URB_TYPE_ISO,
                    addr,
                    ISO_PACKETS,
                    max * ISO_PACKETS,
                    idx,
                )
            } else {
                Urb::new(usbfs::URB_TYPE_INTERRUPT, addr, 0, max, idx)
            };
            self.slots.push(Slot {
                urb,
                fifo: n,
                submitted: false,
            });
            have.push(idx);
        }
        for idx in have.into_iter().take(count) {
            self.prepare_and_submit(idx)?;
        }
        Ok(())
    }

    /// Cancel a FIFO's URBs; they are reaped (and not resubmitted) later.
    fn stop_fifo(&mut self, n: usize) {
        let Some(f) = self.fifos[n].as_mut() else {
            return;
        };
        f.active = false;
        for s in self.slots.iter_mut().filter(|s| s.fifo == n && s.submitted) {
            // SAFETY: submitted on this handle and not yet reaped.
            unsafe { self.h.discard(s.urb.ptr()) };
        }
    }

    fn prepare_and_submit(&mut self, idx: usize) -> io::Result<()> {
        let n = self.slots[idx].fifo;
        if is_tx(n) {
            self.fill_tx(idx);
        } else {
            let slot = &mut self.slots[idx];
            let raw = slot.urb.raw();
            if raw.ty == usbfs::URB_TYPE_ISO {
                let max = self.fifos[n].as_ref().unwrap().ep.max_packet as u32;
                raw.buffer_length = (max as usize * ISO_PACKETS) as libc::c_int;
                for p in slot.urb.packets() {
                    *p = usbfs::IsoPacketDesc {
                        length: max,
                        actual_length: 0,
                        status: 0,
                    };
                }
            }
        }
        let slot = &mut self.slots[idx];
        let raw = slot.urb.raw();
        raw.status = 0;
        raw.actual_length = 0;
        raw.start_frame = 0;
        raw.error_count = 0;
        raw.flags = if raw.ty == usbfs::URB_TYPE_ISO {
            usbfs::URB_ISO_ASAP
        } else {
            0
        };
        // SAFETY: the URB and its buffer are boxed in self.slots and stay
        // put until reaped.
        unsafe { self.h.submit(slot.urb.ptr())? };
        slot.submitted = true;
        if let Some(f) = self.fifos[n].as_mut() {
            f.in_flight += 1;
        }
        Ok(())
    }

    /// Build the next eight transmit packets for a TX FIFO's URB.
    fn fill_tx(&mut self, idx: usize) {
        let n = self.slots[idx].fifo;
        let threshold = self.threshold & (1 << n) != 0;
        let mut lens = [0u32; ISO_PACKETS];
        self.scratch.clear();
        let f = self.fifos[n].as_mut().unwrap();
        let flow = f.tx.as_mut().unwrap();
        if n == regs::D_TX {
            for l in &mut lens {
                *l = flow.d_packet(
                    threshold,
                    &mut self.d_cur,
                    &mut self.d_queue,
                    &mut self.scratch,
                ) as u32;
            }
        } else {
            let b = &self.b[n / 2];
            let mut empty = VecDeque::new();
            let mut guard = b.as_ref().map(|b| b.shared.tx.lock().unwrap());
            let q = guard.as_deref_mut().unwrap_or(&mut empty);
            for l in &mut lens {
                *l = flow.b_packet(threshold, q, &mut self.scratch) as u32;
            }
        }
        let slot = &mut self.slots[idx];
        let (buf, packets) = slot.urb.buf_and_packets();
        buf[..self.scratch.len()].copy_from_slice(&self.scratch);
        for (p, l) in packets.iter_mut().zip(lens) {
            *p = usbfs::IsoPacketDesc {
                length: l,
                actual_length: 0,
                status: 0,
            };
        }
        slot.urb.raw().buffer_length = self.scratch.len() as libc::c_int;
    }

    fn on_status(&mut self, n: usize, st: fifo::RxStatus, iso: bool) {
        self.threshold = st.threshold;
        // With isochronous IN only the D FIFO's state is meaningful, and
        // 0 means "no report" there.
        if iso && (n != regs::D_RX || st.s0_state == 0) {
            return;
        }
        if self.l1_state != Some(st.s0_state) {
            self.l1_state = Some(st.s0_state);
            let _ = self.led(Led::S0, st.s0_state == 3);
            if let Some(s) = NtState::from_g(st.s0_state) {
                let _ = self.events.send(ChipEvent::State(s));
            }
        }
    }

    fn on_rx(&mut self, idx: usize) {
        let n = self.slots[idx].fifo;
        let mut data = Vec::new();
        let mut frames = Vec::new();
        let mut statuses = Vec::new();
        let slot = &mut self.slots[idx];
        let iso = slot.urb.raw().ty == usbfs::URB_TYPE_ISO;
        let Some(f) = self.fifos[n].as_mut() else {
            return;
        };
        let max = f.ep.max_packet as usize;
        let Some(rx) = f.rx.as_mut() else {
            return;
        };
        if iso {
            let (buf, packets) = slot.urb.buf_and_packets();
            for (k, p) in packets.iter().enumerate() {
                if p.status != 0 {
                    continue;
                }
                let off = k * max;
                let len = (p.actual_length as usize).min(max);
                if let Some(st) = rx.packet(&buf[off..off + len], &mut data, &mut frames) {
                    statuses.push(st);
                }
            }
        } else {
            let len = slot.urb.raw().actual_length as usize;
            let buf = &slot.urb.buf()[..len];
            if let Some(st) = rx.packet(buf, &mut data, &mut frames) {
                statuses.push(st);
            }
        }
        for st in statuses {
            self.on_status(n, st, iso);
        }
        for f in frames {
            let _ = self.events.send(ChipEvent::DFrame(f));
        }
        if !data.is_empty() && n != regs::D_RX && n != regs::PCM_RX {
            if let Some(b) = &self.b[n / 2] {
                if self.cfg.reverse_b_bits {
                    reverse_bits_in_place(&mut data);
                }
                let _ = b.rx.send(data);
            }
        }
    }

    fn on_reaped(&mut self, idx: usize) -> io::Result<()> {
        let n = self.slots[idx].fifo;
        self.slots[idx].submitted = false;
        let f = self.fifos[n].as_mut().unwrap();
        f.in_flight -= 1;
        let active = f.active;
        let status = self.slots[idx].urb.raw().status;
        match -status {
            0 | libc::EXDEV => {}
            libc::ENOENT | libc::ECONNRESET => return Ok(()), // discarded
            libc::ENODEV | libc::ESHUTDOWN => {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "device unplugged",
                ))
            }
            _ => tracing::debug!("HFC-S USB: FIFO {n} URB status {}", urb_status_name(status)),
        }
        if !active {
            return Ok(());
        }
        if !is_tx(n) && (status == 0 || -status == libc::EXDEV) {
            self.on_rx(idx);
        }
        match self.prepare_and_submit(idx) {
            Ok(()) => Ok(()),
            Err(e) if e.raw_os_error() == Some(libc::ENODEV) => Err(e),
            Err(e) => {
                tracing::warn!("HFC-S USB: resubmitting FIFO {n}: {e}");
                Ok(())
            }
        }
    }

    fn l1_command(&mut self, c: L1Command) -> io::Result<()> {
        use regs::*;
        match c {
            L1Command::Activate => {
                if self.l1_state == Some(3) {
                    // Already active: report it again.
                    let _ = self.events.send(ChipEvent::State(NtState::Active));
                    Ok(())
                } else {
                    self.write_reg(STATES, STATES_ACTIVATE | STATES_DO_ACTION | STATES_NT_G2_G3)
                }
            }
            L1Command::Deactivate => self.write_reg(STATES, STATES_DO_ACTION),
            L1Command::AllowActivation => self.write_reg(STATES, 2 | STATES_NT_G2_G3),
        }
    }

    /// `hfcsusb_setup_bch`: switch a B-channel's FIFOs and S/T bits.
    fn setup_b(&mut self, i: usize, on: bool) -> io::Result<()> {
        use regs::*;
        let conhdlc = if on { 0x08 | 0x02 } else { 0 }; // FIFO on, transparent
        for fifo in [i * 2, i * 2 + 1] {
            self.write_reg(FIFO, fifo as u8)?;
            self.write_reg(CON_HDLC, conhdlc)?;
            self.write_reg(INC_RES_F, 2)?;
        }
        self.b_active[i] = on;
        let bits = self.b_active[0] as u8 | (self.b_active[1] as u8) << 1;
        self.write_reg(SCTRL, 0x44 | bits)?;
        self.write_reg(SCTRL_R, bits)?;
        self.led(if i == 0 { Led::B1 } else { Led::B2 }, on)
    }

    fn command(&mut self, c: Cmd) -> io::Result<bool> {
        match c {
            Cmd::L1(c) => self.l1_command(c)?,
            Cmd::SendD(f) => self.d_queue.push_back(f),
            Cmd::OpenB {
                ch,
                gen,
                shared,
                rx,
            } => {
                let i = ch.index();
                self.b[i] = Some(BChan { gen, shared, rx });
                if !self.b_active[i] {
                    self.setup_b(i, true)?;
                }
                // A FIFO still stopping from the last call restarts once
                // its URBs are reaped (see run).
                if self.fifos[i * 2].as_ref().is_some_and(|f| f.in_flight == 0) {
                    self.start_fifo(i * 2)?;
                }
                if self.fifos[i * 2 + 1]
                    .as_ref()
                    .is_some_and(|f| f.in_flight == 0)
                {
                    self.start_fifo(i * 2 + 1)?;
                }
            }
            Cmd::CloseB { ch, gen } => {
                let i = ch.index();
                if self.b[i].as_ref().is_some_and(|b| b.gen == gen) {
                    self.b[i] = None;
                    self.stop_fifo(i * 2);
                    self.stop_fifo(i * 2 + 1);
                    self.setup_b(i, false)?;
                }
            }
            Cmd::Shutdown => return Ok(false),
        }
        Ok(true)
    }

    fn run(&mut self) -> io::Result<()> {
        loop {
            loop {
                match self.cmds.try_recv() {
                    Ok(c) => {
                        if !self.command(c)? {
                            return Ok(());
                        }
                    }
                    Err(std_mpsc::TryRecvError::Empty) => break,
                    Err(std_mpsc::TryRecvError::Disconnected) => return Ok(()),
                }
            }
            self.h.wait(Duration::from_millis(4))?;
            while let Some(p) = self.h.reap()? {
                // SAFETY: the kernel hands back a URB this handle submitted.
                let idx = unsafe { (*p).usercontext } as usize;
                self.on_reaped(idx)?;
            }
            // Restart B FIFOs whose earlier URBs have all come back.
            for i in 0..2 {
                if self.b[i].is_some() {
                    for n in [i * 2, i * 2 + 1] {
                        if let Some(f) = &self.fifos[n] {
                            if !f.active && f.in_flight == 0 {
                                self.start_fifo(n)?;
                            }
                        }
                    }
                }
            }
            if self.events.is_closed() {
                return Ok(());
            }
        }
    }

    /// Stop everything and let the line go: terminals see layer 1 drop.
    fn shutdown(&mut self) {
        for n in 0..regs::NUM_FIFOS {
            self.stop_fifo(n);
        }
        let _ = self.write_reg(regs::STATES, regs::STATES_DO_ACTION);
        for i in 0..2 {
            if self.b_active[i] {
                let _ = self.setup_b(i, false);
            }
        }
        if let Some(l) = self.leds.as_mut() {
            l.power_on();
            let _ = self.led(Led::Power, false);
        }
        // Reap what was cancelled so the kernel lets go of our buffers
        // before they are freed.
        let mut left: usize = self.slots.iter().filter(|s| s.submitted).count();
        for _ in 0..50 {
            if left == 0 {
                break;
            }
            let _ = self.h.wait(Duration::from_millis(10));
            while let Ok(Some(p)) = self.h.reap() {
                // SAFETY: the kernel hands back a URB this handle submitted.
                let idx = unsafe { (*p).usercontext } as usize;
                if let Some(s) = self.slots.get_mut(idx) {
                    s.submitted = false;
                }
                left = left.saturating_sub(1);
            }
        }
        if left > 0 {
            // Freeing buffers the kernel still holds would be unsound.
            tracing::error!("HFC-S USB: {left} URBs not returned; leaking them");
            std::mem::forget(std::mem::take(&mut self.slots));
        }
    }
}
