//! Just enough of Linux usbfs (`/dev/bus/usb/BBB/DDD`) for the HFC-S USB
//! driver: find a device through sysfs, read its descriptors, claim an
//! interface, do control transfers, and run asynchronous interrupt and
//! isochronous URBs.
//!
//! The ioctls and structures are from `include/uapi/linux/usbdevice_fs.h`.
//! Nothing here resets the device: a USB reset hung the host controller
//! on the rig (2026-12-11).

use std::ffi::CString;
use std::fs;
use std::io;
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::Duration;

// --- ioctl numbers ---------------------------------------------------------

const fn ioc(dir: u32, nr: u32, size: usize) -> libc::c_ulong {
    ((dir << 30) | ((size as u32) << 16) | ((b'U' as u32) << 8) | nr) as libc::c_ulong
}
const IOC_NONE: u32 = 0;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

#[repr(C)]
struct CtrlTransfer {
    b_request_type: u8,
    b_request: u8,
    w_value: u16,
    w_index: u16,
    w_length: u16,
    timeout: u32,
    data: *mut libc::c_void,
}

#[repr(C)]
struct SetInterface {
    interface: libc::c_uint,
    altsetting: libc::c_uint,
}

#[repr(C)]
struct DisconnectClaim {
    interface: libc::c_uint,
    flags: libc::c_uint,
    driver: [libc::c_char; 256],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct IsoPacketDesc {
    pub length: libc::c_uint,
    pub actual_length: libc::c_uint,
    pub status: libc::c_uint,
}

/// `struct usbdevfs_urb`, followed in memory by its iso packet
/// descriptors.
#[repr(C)]
pub struct RawUrb {
    pub ty: u8,
    pub endpoint: u8,
    pub status: libc::c_int,
    pub flags: libc::c_uint,
    pub buffer: *mut libc::c_void,
    pub buffer_length: libc::c_int,
    pub actual_length: libc::c_int,
    pub start_frame: libc::c_int,
    pub number_of_packets: libc::c_int,
    pub error_count: libc::c_int,
    pub signr: libc::c_uint,
    pub usercontext: *mut libc::c_void,
}

const USBDEVFS_CONTROL: libc::c_ulong =
    ioc(IOC_READ | IOC_WRITE, 0, mem::size_of::<CtrlTransfer>());
const USBDEVFS_SETINTERFACE: libc::c_ulong = ioc(IOC_READ, 4, mem::size_of::<SetInterface>());
const USBDEVFS_SUBMITURB: libc::c_ulong = ioc(IOC_READ, 10, mem::size_of::<RawUrb>());
const USBDEVFS_DISCARDURB: libc::c_ulong = ioc(IOC_NONE, 11, 0);
const USBDEVFS_REAPURBNDELAY: libc::c_ulong =
    ioc(IOC_WRITE, 13, mem::size_of::<*mut libc::c_void>());
const USBDEVFS_CLAIMINTERFACE: libc::c_ulong = ioc(IOC_READ, 15, mem::size_of::<libc::c_uint>());
const USBDEVFS_RELEASEINTERFACE: libc::c_ulong = ioc(IOC_READ, 16, mem::size_of::<libc::c_uint>());
const USBDEVFS_DISCONNECT_CLAIM: libc::c_ulong =
    ioc(IOC_READ, 27, mem::size_of::<DisconnectClaim>());

pub const URB_TYPE_ISO: u8 = 0;
pub const URB_TYPE_INTERRUPT: u8 = 1;
pub const URB_ISO_ASAP: libc::c_uint = 0x02;

// --- discovery ---------------------------------------------------------------

/// A USB device as sysfs lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDevice {
    /// sysfs name, such as `3-2`: the bus and port path. Stable across
    /// replugging into the same port.
    pub port: String,
    pub vendor: u16,
    pub product: u16,
    pub bus: u8,
    pub address: u8,
}

impl UsbDevice {
    pub fn devnode(&self) -> PathBuf {
        PathBuf::from(format!("/dev/bus/usb/{:03}/{:03}", self.bus, self.address))
    }
}

fn read_trim(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

/// All USB devices present.
pub fn list_devices() -> io::Result<Vec<UsbDevice>> {
    let mut out = Vec::new();
    for e in fs::read_dir("/sys/bus/usb/devices")? {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        // Interfaces are named like 3-2:1.0; root hubs usb3.
        if name.contains(':') {
            continue;
        }
        let d = e.path();
        let (Some(v), Some(p), Some(b), Some(a)) = (
            read_trim(&d.join("idVendor")),
            read_trim(&d.join("idProduct")),
            read_trim(&d.join("busnum")),
            read_trim(&d.join("devnum")),
        ) else {
            continue;
        };
        let (Ok(vendor), Ok(product), Ok(bus), Ok(address)) = (
            u16::from_str_radix(&v, 16),
            u16::from_str_radix(&p, 16),
            b.parse(),
            a.parse(),
        ) else {
            continue;
        };
        out.push(UsbDevice {
            port: name,
            vendor,
            product,
            bus,
            address,
        });
    }
    out.sort_by(|a, b| a.port.cmp(&b.port));
    Ok(out)
}

// --- descriptors -------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferType {
    Control,
    Isochronous,
    Bulk,
    Interrupt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub address: u8,
    pub ty: TransferType,
    pub max_packet: u16,
    pub interval: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AltSetting {
    pub interface: u8,
    pub alt: u8,
    pub endpoints: Vec<Endpoint>,
}

/// Parse the interfaces of the first configuration from what reading a
/// usbfs device node returns: the device descriptor, then each
/// configuration descriptor with everything under it.
pub fn parse_descriptors(raw: &[u8]) -> io::Result<Vec<AltSetting>> {
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "bad USB descriptors");
    if raw.len() < 18 || raw[1] != 1 {
        return Err(bad());
    }
    let cfg = &raw[raw[0] as usize..];
    if cfg.len() < 9 || cfg[1] != 2 {
        return Err(bad());
    }
    let total = u16::from_le_bytes([cfg[2], cfg[3]]) as usize;
    let cfg = &cfg[..total.min(cfg.len())];
    let mut alts: Vec<AltSetting> = Vec::new();
    let mut i = 0;
    while i + 2 <= cfg.len() {
        let len = cfg[i] as usize;
        if len < 2 || i + len > cfg.len() {
            break;
        }
        let d = &cfg[i..i + len];
        match d[1] {
            4 if len >= 9 => alts.push(AltSetting {
                interface: d[2],
                alt: d[3],
                endpoints: Vec::new(),
            }),
            5 if len >= 7 => {
                if let Some(a) = alts.last_mut() {
                    a.endpoints.push(Endpoint {
                        address: d[2],
                        ty: match d[3] & 3 {
                            0 => TransferType::Control,
                            1 => TransferType::Isochronous,
                            2 => TransferType::Bulk,
                            _ => TransferType::Interrupt,
                        },
                        max_packet: u16::from_le_bytes([d[4], d[5]]) & 0x7ff,
                        interval: d[6],
                    });
                }
            }
            _ => {}
        }
        i += len;
    }
    Ok(alts)
}

// --- the open device ----------------------------------------------------------

pub struct DeviceHandle {
    fd: OwnedFd,
    claimed: Option<u32>,
}

fn check(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

impl DeviceHandle {
    pub fn open(dev: &UsbDevice) -> io::Result<Self> {
        let path = CString::new(dev.devnode().into_os_string().into_encoded_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: plain open(2); the result is checked.
        let fd = check(unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDWR | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        })
        .map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "{}: {e} (see rig/udev for permissions)",
                    dev.devnode().display()
                ),
            )
        })?;
        // SAFETY: fd is fresh and owned.
        Ok(DeviceHandle {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
            claimed: None,
        })
    }

    pub fn raw_fd(&self) -> libc::c_int {
        self.fd.as_raw_fd()
    }

    /// The descriptors, as the kernel caches them.
    pub fn descriptors(&self) -> io::Result<Vec<AltSetting>> {
        let mut buf = vec![0u8; 4096];
        // SAFETY: buffer valid for its length; pread from offset 0.
        let n = check(unsafe {
            libc::pread(self.raw_fd(), buf.as_mut_ptr() as *mut _, buf.len(), 0) as libc::c_int
        })?;
        parse_descriptors(&buf[..n as usize])
    }

    /// Claim an interface, detaching a kernel driver (such as `hfcsusb`)
    /// if one is bound. Detaching is not a reset.
    pub fn claim_interface(&mut self, iface: u32) -> io::Result<()> {
        let dc = DisconnectClaim {
            interface: iface,
            flags: 0,
            driver: [0; 256],
        };
        // SAFETY: valid struct for this ioctl.
        let r = unsafe { libc::ioctl(self.raw_fd(), USBDEVFS_DISCONNECT_CLAIM, &dc) };
        if r < 0 {
            // Kernels before 3.8 lack DISCONNECT_CLAIM; plain claim then.
            let mut i: libc::c_uint = iface;
            // SAFETY: valid pointer to an unsigned int.
            check(unsafe { libc::ioctl(self.raw_fd(), USBDEVFS_CLAIMINTERFACE, &mut i) })?;
        }
        self.claimed = Some(iface);
        Ok(())
    }

    pub fn set_interface(&self, iface: u32, alt: u32) -> io::Result<()> {
        let si = SetInterface {
            interface: iface,
            altsetting: alt,
        };
        // SAFETY: valid struct for this ioctl.
        check(unsafe { libc::ioctl(self.raw_fd(), USBDEVFS_SETINTERFACE, &si) })?;
        Ok(())
    }

    /// Synchronous control transfer. Returns bytes transferred.
    pub fn control(
        &self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        data: &mut [u8],
        timeout: Duration,
    ) -> io::Result<usize> {
        let mut ct = CtrlTransfer {
            b_request_type: request_type,
            b_request: request,
            w_value: value,
            w_index: index,
            w_length: data.len() as u16,
            timeout: timeout.as_millis() as u32,
            data: if data.is_empty() {
                std::ptr::null_mut()
            } else {
                data.as_mut_ptr() as *mut _
            },
        };
        // SAFETY: ct and its data buffer are valid for the call.
        let n = check(unsafe { libc::ioctl(self.raw_fd(), USBDEVFS_CONTROL, &mut ct) })?;
        Ok(n as usize)
    }

    /// Submit a URB. The caller keeps `urb` and its buffer alive and
    /// unmoved until it is reaped.
    ///
    /// # Safety
    /// `urb` must point to a valid `RawUrb` followed by
    /// `number_of_packets` iso descriptors, with a valid buffer.
    pub unsafe fn submit(&self, urb: *mut RawUrb) -> io::Result<()> {
        check(libc::ioctl(self.raw_fd(), USBDEVFS_SUBMITURB, urb))?;
        Ok(())
    }

    /// Cancel a submitted URB; it is still reaped afterwards.
    ///
    /// # Safety
    /// `urb` must be a URB submitted on this handle.
    pub unsafe fn discard(&self, urb: *mut RawUrb) {
        libc::ioctl(self.raw_fd(), USBDEVFS_DISCARDURB, urb);
    }

    /// A completed URB, if any.
    pub fn reap(&self) -> io::Result<Option<*mut RawUrb>> {
        let mut p: *mut RawUrb = std::ptr::null_mut();
        // SAFETY: writes one pointer.
        let r = unsafe { libc::ioctl(self.raw_fd(), USBDEVFS_REAPURBNDELAY, &mut p) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EAGAIN) {
                return Ok(None);
            }
            return Err(e);
        }
        Ok(Some(p))
    }

    /// Wait until a URB completes or `timeout` passes. Returns false on
    /// timeout. Fails with ENODEV once the device is unplugged.
    pub fn wait(&self, timeout: Duration) -> io::Result<bool> {
        let mut p = libc::pollfd {
            fd: self.raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        let r = unsafe { libc::poll(&mut p, 1, timeout.as_millis() as libc::c_int) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(e);
        }
        if p.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }
        Ok(r > 0)
    }
}

impl Drop for DeviceHandle {
    fn drop(&mut self) {
        if let Some(i) = self.claimed {
            let mut i: libc::c_uint = i;
            // SAFETY: valid pointer to an unsigned int.
            unsafe { libc::ioctl(self.raw_fd(), USBDEVFS_RELEASEINTERFACE, &mut i) };
        }
    }
}

/// A URB with room for `packets` iso descriptors and its own buffer, at
/// a fixed address (boxed) so the kernel can hold on to it.
pub struct Urb {
    mem: Box<[u64]>,
    buf: Box<[u8]>,
    packets: usize,
}

// SAFETY: the raw pointers inside only point into the URB's own boxes.
unsafe impl Send for Urb {}

impl Urb {
    pub fn new(ty: u8, endpoint: u8, packets: usize, buf_len: usize, tag: usize) -> Box<Urb> {
        let bytes = mem::size_of::<RawUrb>() + packets * mem::size_of::<IsoPacketDesc>();
        let mut u = Box::new(Urb {
            mem: vec![0u64; bytes.div_ceil(8)].into_boxed_slice(),
            buf: vec![0u8; buf_len].into_boxed_slice(),
            packets,
        });
        let bufp = u.buf.as_mut_ptr();
        let raw = u.raw();
        raw.ty = ty;
        raw.endpoint = endpoint;
        raw.buffer = bufp as *mut _;
        raw.buffer_length = buf_len as libc::c_int;
        raw.number_of_packets = packets as libc::c_int;
        raw.usercontext = tag as *mut _;
        u
    }

    pub fn ptr(&mut self) -> *mut RawUrb {
        self.mem.as_mut_ptr() as *mut RawUrb
    }

    pub fn raw(&mut self) -> &mut RawUrb {
        // SAFETY: mem is large enough and 8-aligned for RawUrb.
        unsafe { &mut *self.ptr() }
    }

    pub fn tag(&mut self) -> usize {
        self.raw().usercontext as usize
    }

    pub fn packets(&mut self) -> &mut [IsoPacketDesc] {
        let n = self.packets;
        // SAFETY: the descriptors follow the header inside mem.
        unsafe {
            std::slice::from_raw_parts_mut(
                (self.ptr() as *mut u8).add(mem::size_of::<RawUrb>()) as *mut IsoPacketDesc,
                n,
            )
        }
    }

    pub fn buf(&mut self) -> &mut [u8] {
        &mut self.buf
    }

    /// Split borrow of buffer and iso descriptors.
    pub fn buf_and_packets(&mut self) -> (&mut [u8], &mut [IsoPacketDesc]) {
        let n = self.packets;
        let p = self.ptr();
        // SAFETY: descriptors live in mem, the buffer in buf: disjoint.
        let d = unsafe {
            std::slice::from_raw_parts_mut(
                (p as *mut u8).add(mem::size_of::<RawUrb>()) as *mut IsoPacketDesc,
                n,
            )
        };
        (&mut self.buf, d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_layouts_match_the_kernel_abi() {
        if mem::size_of::<usize>() == 8 {
            assert_eq!(mem::size_of::<CtrlTransfer>(), 24);
            assert_eq!(mem::size_of::<RawUrb>(), 56);
            assert_eq!(USBDEVFS_SUBMITURB, 0x8038550a);
            assert_eq!(USBDEVFS_CONTROL, 0xc0185500);
            assert_eq!(USBDEVFS_REAPURBNDELAY, 0x4008550d);
        }
        assert_eq!(mem::size_of::<IsoPacketDesc>(), 12);
        assert_eq!(USBDEVFS_CLAIMINTERFACE, 0x8004550f);
        assert_eq!(USBDEVFS_SETINTERFACE, 0x80085504);
        assert_eq!(USBDEVFS_DISCARDURB, 0x550b);
        assert_eq!(USBDEVFS_DISCONNECT_CLAIM, 0x8108551b);
    }

    #[test]
    fn descriptors_parse() {
        // Device descriptor, then a config with one interface, two alts.
        let mut raw = vec![
            18, 1, 0x10, 1, 0, 0, 0, 8, 0x75, 0x06, 0x88, 0x16, 0, 1, 1, 2, 0, 1,
        ];
        let cfg_body: Vec<u8> = [
            vec![9, 4, 0, 0, 1, 0xff, 0, 0, 0],
            vec![7, 5, 0x81, 3, 16, 0, 1],
            vec![9, 4, 0, 1, 2, 0xff, 0, 0, 0],
            vec![7, 5, 0x85, 1, 16, 0, 1],
            vec![7, 5, 0x05, 1, 16, 0, 1],
        ]
        .concat();
        let total = 9 + cfg_body.len() as u16;
        raw.extend([9, 2, total as u8, (total >> 8) as u8, 1, 1, 0, 0x80, 50]);
        raw.extend(cfg_body);
        let alts = parse_descriptors(&raw).unwrap();
        assert_eq!(alts.len(), 2);
        assert_eq!(alts[0].endpoints[0].ty, TransferType::Interrupt);
        assert_eq!(alts[1].alt, 1);
        assert_eq!(
            alts[1].endpoints[1],
            Endpoint {
                address: 5,
                ty: TransferType::Isochronous,
                max_packet: 16,
                interval: 1
            }
        );
    }
}
