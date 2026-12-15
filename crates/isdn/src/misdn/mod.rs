//! mISDN backend: the kernel's `AF_ISDN` sockets in NT mode.
//!
//! - The D-channel is one `ISDN_P_LAPD_NT` socket bound to the group TEI.
//!   The kernel runs LAPD and network-side TEI assignment, creates one
//!   layer-2 instance per terminal TEI, and tags every message with that
//!   instance's channel number, which this backend uses as the [`Ces`](crate::port::Ces).
//! - Each B-channel is an `ISDN_P_B_RAW` socket (transparent 64 kbit/s).
//!
//! Works on Linux up to 7.0 with the `hfcsusb` driver loaded (the
//! miniVigor 128 USB is USB ID 0675:1688). Linux 7.1 removed mISDN.
//!
//! Details checked against the v6.18 source (`drivers/isdn/mISDN/socket.c`,
//! `stack.c`, `tei.c`) but not yet on hardware are marked SPEC-CHECK.

mod sys;

use std::io;
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;

use tokio::io::unix::AsyncFd;
use tokio::io::Interest;

use crate::port::{
    reverse_bits_in_place, BChannelId, BChannelRx, BChannelTx, DEvent, IsdnPort, L2Dest,
};

pub use sys::AF_ISDN;

/// One mISDN device as the kernel reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub id: u8,
    pub name: String,
    /// Bit mask of supported D-channel protocols (bit n = protocol n).
    pub d_protocols: u32,
    pub b_protocols: u32,
    pub nr_bchannels: u32,
}

impl DeviceInfo {
    pub fn supports_nt(&self) -> bool {
        self.d_protocols & (1 << sys::ISDN_P_NT_S0) != 0
    }
}

fn socket(ty: libc::c_int, protocol: libc::c_int) -> io::Result<OwnedFd> {
    // SAFETY: plain syscall; the result is checked before use.
    let fd = unsafe { libc::socket(sys::AF_ISDN, ty | libc::SOCK_CLOEXEC, protocol) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a fresh, owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn bind(fd: &OwnedFd, addr: &sys::SockaddrMisdn) -> io::Result<()> {
    // SAFETY: addr points to a properly sized sockaddr_mISDN.
    let r = unsafe {
        libc::bind(
            fd.as_raw_fd(),
            addr as *const _ as *const libc::sockaddr,
            mem::size_of::<sys::SockaddrMisdn>() as libc::socklen_t,
        )
    };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_nonblocking(fd: &OwnedFd) -> io::Result<()> {
    // SAFETY: fcntl on an owned descriptor.
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn register(fd: OwnedFd) -> io::Result<AsyncFd<OwnedFd>> {
    // SAFETY: the AsyncFd takes ownership of the descriptor and nothing
    // else closes or replaces it.
    Ok(unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE)? })
}

fn addr(dev: u8, channel: u8, sapi: u8, tei: u8) -> sys::SockaddrMisdn {
    sys::SockaddrMisdn {
        family: sys::AF_ISDN as libc::sa_family_t,
        dev,
        channel,
        sapi,
        tei,
    }
}

/// List the mISDN devices. Fails with `EAFNOSUPPORT` when the kernel has
/// no mISDN (not built, module not loaded, or Linux 7.1 and later).
pub fn devices() -> io::Result<Vec<DeviceInfo>> {
    let fd = socket(libc::SOCK_RAW, sys::ISDN_P_BASE)?;
    let mut count: libc::c_int = 0;
    // SAFETY: IMGETCOUNT writes one int.
    if unsafe { libc::ioctl(fd.as_raw_fd(), sys::IMGETCOUNT, &mut count) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut out = Vec::new();
    // Device ids come from a bitmap and can have gaps after unplugging.
    for id in 0..64u32 {
        if out.len() >= count as usize {
            break;
        }
        // SAFETY: zeroed is a valid MisdnDevinfo.
        let mut di: sys::MisdnDevinfo = unsafe { mem::zeroed() };
        di.id = id;
        // SAFETY: IMGETDEVINFO reads the id and fills the struct.
        if unsafe { libc::ioctl(fd.as_raw_fd(), sys::IMGETDEVINFO, &mut di) } < 0 {
            continue;
        }
        let end = di
            .name
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(di.name.len());
        out.push(DeviceInfo {
            id: id as u8,
            name: String::from_utf8_lossy(&di.name[..end]).into_owned(),
            d_protocols: di.dprotocols,
            b_protocols: di.bprotocols,
            nr_bchannels: di.nrbchan,
        });
    }
    Ok(out)
}

/// Find a device by its kernel name (such as `hfc-s_usb.1`) or its id.
pub fn find_device(name_or_id: &str) -> io::Result<DeviceInfo> {
    let devs = devices()?;
    devs.iter()
        .find(|d| d.name == name_or_id || d.id.to_string() == name_or_id)
        .cloned()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "no mISDN device {name_or_id:?}; have {:?}",
                    devs.iter().map(|d| &d.name).collect::<Vec<_>>()
                ),
            )
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MisdnConfig {
    /// Reverse the bits of every B-channel octet, so callers see the first
    /// bit on the line as the most significant. Confirmed on hardware
    /// (2026-12-11): with this on, the Vision 600's H.221 FAS arrives in
    /// bit 8, the least significant bit, as H.221 numbers it.
    pub reverse_b_bits: bool,
}

impl Default for MisdnConfig {
    fn default() -> Self {
        MisdnConfig {
            reverse_b_bits: true,
        }
    }
}

/// A basic-rate port on an mISDN device, in NT (network) mode.
pub struct MisdnPort {
    dev: u8,
    cfg: MisdnConfig,
    d: AsyncFd<OwnedFd>,
    buf: Vec<u8>,
    /// Raw `ISDN_P_NT_S0` D-channel socket, used only to send
    /// `PH_ACTIVATE_REQ`: the TEI manager behind the LAPD socket ignores
    /// it. The kernel copies every D-channel message here too, so it is
    /// drained and the copies dropped.
    l1: OwnedFd,
    /// Layer 1 state as last reported (G3 = up).
    phys_up: bool,
    /// When `recv_event` next asks layer 1 to activate if it is down.
    next_activate: tokio::time::Instant,
}

/// How often to ask a deactivated line to come up. The Vision 600 waits
/// for the network to activate layer 1 ("ISDN network is NOT ACTIVE")
/// rather than activating it itself, so the NT must keep asking.
const ACTIVATE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

impl MisdnPort {
    /// Open device `dev` in NT mode. Only one NT layer-2 user is allowed
    /// per device; `EBUSY` means another process holds it.
    pub fn open(dev: u8, cfg: MisdnConfig) -> io::Result<Self> {
        let fd = socket(libc::SOCK_DGRAM, sys::ISDN_P_LAPD_NT)?;
        // Binding LAPD_NT to TEI 127 makes this socket the network-side
        // manager's upper layer: it receives from every terminal's L2.
        bind(&fd, &addr(dev, 0, 0, sys::GROUP_TEI))?;
        set_nonblocking(&fd)?;
        // A raw NT D-channel socket can share the stack with the LAPD
        // socket (confirmed on hfcsusb): both are layer-2 users of it.
        let l1 = socket(libc::SOCK_DGRAM, sys::ISDN_P_NT_S0)?;
        bind(&l1, &addr(dev, 0, 0, 0))?;
        set_nonblocking(&l1)?;
        let mut port = MisdnPort {
            dev,
            cfg,
            d: register(fd)?,
            buf: vec![0; sys::MAX_DATA_SIZE + sys::HEADER_LEN],
            l1,
            phys_up: false,
            next_activate: tokio::time::Instant::now(),
        };
        port.activate_layer1()?;
        Ok(port)
    }

    /// Ask layer 1 to activate (NT sends INFO 2). Harmless when it is
    /// already active.
    pub fn activate_layer1(&mut self) -> io::Result<()> {
        self.drain_l1();
        self.next_activate = tokio::time::Instant::now() + ACTIVATE_INTERVAL;
        sendto(
            &self.l1,
            &sys::head(sys::PH_ACTIVATE_REQ, sys::MISDN_ID_ANY),
            None,
        )
    }

    fn drain_l1(&mut self) {
        let mut buf = [0u8; 512];
        // SAFETY: buffer is valid for its length; the socket is non-blocking.
        while unsafe {
            libc::recv(
                self.l1.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                0,
            )
        } > 0
        {}
    }

    /// Keep layer 1 active even with no calls, so terminals do not need to
    /// reactivate the line for each call. The Vision 600 does not activate
    /// the line itself, so the gateway holds it up.
    pub fn hold_layer1(&self, hold: bool) -> io::Result<()> {
        let v: libc::c_int = hold as libc::c_int;
        // SAFETY: IMHOLD_L1 reads one int.
        if unsafe { libc::ioctl(self.d.get_ref().as_raw_fd(), sys::IMHOLD_L1, &v) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

fn try_recv_d(fd: &OwnedFd, buf: &mut [u8]) -> io::Result<Option<DEvent>> {
    {
        let mut sa = sys::SockaddrMisdn::default();
        let mut salen = mem::size_of::<sys::SockaddrMisdn>() as libc::socklen_t;
        // SAFETY: buffer and address are valid for the given lengths.
        let n = unsafe {
            libc::recvfrom(
                fd.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                0,
                &mut sa as *mut _ as *mut libc::sockaddr,
                &mut salen,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(parse_d(&buf[..n as usize], &sa))
    }
}

/// Map one message from the LAPD_NT socket to an event, or None for
/// messages the gateway does not care about.
fn parse_d(buf: &[u8], sa: &sys::SockaddrMisdn) -> Option<DEvent> {
    let (prim, _id) = sys::parse_head(buf)?;
    let payload = &buf[sys::HEADER_LEN..];
    tracing::debug!(
        "D rx: prim {prim:#x} ces {} tei {}: {}",
        sa.channel,
        sa.tei,
        payload
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    // recvmsg fills channel/tei/sapi from the message id for LAPD sockets.
    let ces = sa.channel as u16;
    Some(match prim {
        sys::DL_ESTABLISH_IND | sys::DL_ESTABLISH_CNF => DEvent::LinkUp {
            ces,
            tei: Some(sa.tei),
        },
        sys::DL_RELEASE_IND | sys::DL_RELEASE_CNF => DEvent::LinkDown { ces },
        sys::DL_DATA_IND => DEvent::Data {
            ces,
            data: payload.to_vec(),
        },
        sys::DL_UNITDATA_IND => DEvent::UnitData {
            ces,
            data: payload.to_vec(),
        },
        sys::PH_ACTIVATE_IND => DEvent::PhysicalUp,
        sys::PH_DEACTIVATE_IND => DEvent::PhysicalDown,
        sys::DL_INFORMATION_IND => {
            let info = payload
                .get(..4)
                .map(|b| u32::from_ne_bytes(b.try_into().unwrap()));
            if info == Some(sys::DL_INFO_L2_REMOVED) {
                DEvent::LinkDown { ces }
            } else {
                return None;
            }
        }
        _ => return None,
    })
}

fn sendto(fd: &OwnedFd, data: &[u8], sa: Option<&sys::SockaddrMisdn>) -> io::Result<()> {
    let (p, l) = match sa {
        Some(a) => (
            a as *const _ as *const libc::sockaddr,
            mem::size_of::<sys::SockaddrMisdn>() as libc::socklen_t,
        ),
        None => (std::ptr::null(), 0),
    };
    // SAFETY: data and address are valid for the given lengths.
    let n = unsafe {
        libc::sendto(
            fd.as_raw_fd(),
            data.as_ptr() as *const libc::c_void,
            data.len(),
            0,
            p,
            l,
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl IsdnPort for MisdnPort {
    type BRx = MisdnBRx;
    type BTx = MisdnBTx;

    async fn send_l3(&mut self, dest: L2Dest, frame: &[u8]) -> io::Result<()> {
        // The kernel takes the destination layer-2 instance from the
        // address's channel field. Channel 0 is the TEI manager, which
        // sends DL_UNITDATA_REQ as a UI frame to TEI 127. SPEC-CHECK.
        let (prim, channel) = match dest {
            L2Dest::Link(ces) => (sys::DL_DATA_REQ, ces as u8),
            L2Dest::Broadcast => (sys::DL_UNITDATA_REQ, 0),
        };
        tracing::debug!(
            "D tx: prim {prim:#x} ces {channel}: {}",
            frame.iter().map(|b| format!("{b:02x}")).collect::<String>()
        );
        let mut msg = Vec::with_capacity(sys::HEADER_LEN + frame.len());
        msg.extend_from_slice(&sys::head(prim, channel as u32));
        msg.extend_from_slice(frame);
        // Datagram sockets on mISDN do not block on send.
        sendto(
            self.d.get_ref(),
            &msg,
            Some(&addr(self.dev, channel, 0, sys::GROUP_TEI)),
        )
    }

    async fn recv_event(&mut self) -> io::Result<DEvent> {
        loop {
            let mut guard = tokio::select! {
                g = self.d.readable() => g?,
                _ = tokio::time::sleep_until(self.next_activate) => {
                    if self.phys_up {
                        self.drain_l1();
                        self.next_activate = tokio::time::Instant::now() + ACTIVATE_INTERVAL;
                    } else {
                        self.activate_layer1()?;
                    }
                    continue;
                }
            };
            match try_recv_d(guard.get_ref().get_ref(), &mut self.buf) {
                Ok(Some(ev)) => {
                    match ev {
                        DEvent::PhysicalUp => self.phys_up = true,
                        DEvent::PhysicalDown => {
                            self.phys_up = false;
                            self.next_activate =
                                tokio::time::Instant::now() + std::time::Duration::from_millis(500);
                        }
                        _ => {}
                    }
                    return Ok(ev);
                }
                Ok(None) => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    guard.clear_ready();
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn open_b(&mut self, ch: BChannelId) -> io::Result<(MisdnBRx, MisdnBTx)> {
        let fd = socket(libc::SOCK_DGRAM, sys::ISDN_P_B_RAW)?;
        bind(&fd, &addr(self.dev, ch.number(), 0, 0))?;
        set_nonblocking(&fd)?;
        sendto(
            &fd,
            &sys::head(sys::PH_ACTIVATE_REQ, sys::MISDN_ID_ANY),
            None,
        )?;
        let fd = Arc::new(register(fd)?);
        Ok((
            MisdnBRx {
                fd: fd.clone(),
                buf: vec![0; sys::MAX_DATA_SIZE + sys::HEADER_LEN],
                pending: Vec::new(),
                reverse: self.cfg.reverse_b_bits,
            },
            MisdnBTx {
                fd,
                reverse: self.cfg.reverse_b_bits,
                scratch: Vec::new(),
                pending: Vec::new(),
            },
        ))
    }
}

/// Receive half of a raw B-channel socket.
pub struct MisdnBRx {
    fd: Arc<AsyncFd<OwnedFd>>,
    buf: Vec<u8>,
    /// Octets received but not yet read.
    pending: Vec<u8>,
    reverse: bool,
}

impl BChannelRx for MisdnBRx {
    async fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pending.is_empty() {
            let mut guard = self.fd.readable().await?;
            // SAFETY: buffer valid for its length.
            let n = unsafe {
                libc::recv(
                    self.fd.get_ref().as_raw_fd(),
                    self.buf.as_mut_ptr() as *mut libc::c_void,
                    self.buf.len(),
                    0,
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::WouldBlock {
                    guard.clear_ready();
                    continue;
                }
                return Err(e);
            }
            let msg = &self.buf[..n as usize];
            match sys::parse_head(msg) {
                Some((sys::PH_DATA_IND, _)) => {
                    self.pending.extend_from_slice(&msg[sys::HEADER_LEN..]);
                    if self.reverse {
                        reverse_bits_in_place(&mut self.pending);
                    }
                }
                Some((sys::PH_DEACTIVATE_IND, _)) => return Ok(0),
                // PH_ACTIVATE_IND, PH_DATA_CNF and the like.
                _ => {}
            }
        }
        let n = out.len().min(self.pending.len());
        out[..n].copy_from_slice(&self.pending[..n]);
        self.pending.drain(..n);
        Ok(n)
    }
}

/// Transmit half of a raw B-channel socket.
///
/// The caller must pace transmission at 8000 octets per second. The
/// simplest way is to send as many octets as were received, since
/// received data arrives at exactly the line rate.
///
/// The kernel holds at most two messages per B-channel (the one being
/// sent and one more, `hwchannel.c`); a third is refused with `EBUSY`.
/// Octets are therefore kept here until the kernel has room, and sent as
/// one message, so nothing is dropped and whatever was written ahead
/// (such as an initial cushion) stays ahead. When the kernel runs dry,
/// hfcsusb sends idle, which shifts the H.221 framing; seen on hardware
/// as the Vision 600 losing frame alignment every few seconds.
pub struct MisdnBTx {
    fd: Arc<AsyncFd<OwnedFd>>,
    reverse: bool,
    scratch: Vec<u8>,
    /// Octets written but not yet accepted by the kernel.
    pending: Vec<u8>,
}

/// Octets kept back at most; beyond this the oldest are dropped, which
/// only happens if the channel stops taking data.
const MAX_PENDING: usize = 8 * sys::MAX_DATA_SIZE;

impl BChannelTx for MisdnBTx {
    async fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.pending.extend_from_slice(data);
        if self.pending.len() > MAX_PENDING {
            let excess = self.pending.len() - MAX_PENDING;
            self.pending.drain(..excess);
        }
        while !self.pending.is_empty() {
            let n = self.pending.len().min(sys::MAX_DATA_SIZE);
            self.scratch.clear();
            self.scratch
                .extend_from_slice(&sys::head(sys::PH_DATA_REQ, sys::MISDN_ID_ANY));
            self.scratch.extend_from_slice(&self.pending[..n]);
            if self.reverse {
                reverse_bits_in_place(&mut self.scratch[sys::HEADER_LEN..]);
            }
            match sendto(self.fd.get_ref(), &self.scratch, None) {
                Ok(()) => {
                    self.pending.drain(..n);
                }
                // The kernel's two slots are full: keep it for next time.
                Err(e) if e.raw_os_error() == Some(libc::EBUSY) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sa(channel: u8, tei: u8) -> sys::SockaddrMisdn {
        addr(0, channel, 0, tei)
    }

    fn msg(prim: u32, payload: &[u8]) -> Vec<u8> {
        let mut v = sys::head(prim, 0).to_vec();
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn d_channel_messages_map_to_events() {
        assert_eq!(
            parse_d(&msg(sys::DL_ESTABLISH_IND, &[]), &sa(2, 65)),
            Some(DEvent::LinkUp {
                ces: 2,
                tei: Some(65)
            })
        );
        assert_eq!(
            parse_d(&msg(sys::DL_DATA_IND, &[8, 1, 1, 5]), &sa(2, 65)),
            Some(DEvent::Data {
                ces: 2,
                data: vec![8, 1, 1, 5]
            })
        );
        assert_eq!(
            parse_d(&msg(sys::DL_RELEASE_IND, &[]), &sa(2, 65)),
            Some(DEvent::LinkDown { ces: 2 })
        );
        assert_eq!(
            parse_d(
                &msg(
                    sys::DL_INFORMATION_IND,
                    &sys::DL_INFO_L2_REMOVED.to_ne_bytes()
                ),
                &sa(3, 66)
            ),
            Some(DEvent::LinkDown { ces: 3 })
        );
        assert_eq!(
            parse_d(
                &msg(
                    sys::DL_INFORMATION_IND,
                    &sys::DL_INFO_L2_CONNECT.to_ne_bytes()
                ),
                &sa(0, 127)
            ),
            None
        );
        assert_eq!(
            parse_d(&msg(sys::PH_ACTIVATE_IND, &[]), &sa(0, 0)),
            Some(DEvent::PhysicalUp)
        );
        assert_eq!(parse_d(&[1, 2, 3], &sa(0, 0)), None);
    }

    #[test]
    fn missing_misdn_is_a_clean_error() {
        // Build machines and Linux >= 7.1 have no AF_ISDN.
        if let Err(e) = devices() {
            assert!(e.raw_os_error().is_some(), "{e}");
        }
    }
}
