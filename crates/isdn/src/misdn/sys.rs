//! mISDN userspace ABI, transcribed from `include/linux/mISDNif.h` in
//! Linux v6.18 (mISDN was removed in 7.1).

#![allow(dead_code)]

/// `AF_ISDN` / `PF_ISDN` from `include/linux/socket.h`.
pub const AF_ISDN: libc::c_int = 34;

// Socket protocols.
pub const ISDN_P_BASE: libc::c_int = 0x00;
pub const ISDN_P_TE_S0: libc::c_int = 0x01;
pub const ISDN_P_NT_S0: libc::c_int = 0x02;
pub const ISDN_P_LAPD_TE: libc::c_int = 0x10;
pub const ISDN_P_LAPD_NT: libc::c_int = 0x11;
pub const ISDN_P_B_RAW: libc::c_int = 0x21;
pub const ISDN_P_B_HDLC: libc::c_int = 0x22;

// Primitives.
pub const PH_ACTIVATE_REQ: u32 = 0x0101;
pub const PH_DEACTIVATE_REQ: u32 = 0x0201;
pub const PH_DATA_REQ: u32 = 0x2001;
pub const PH_ACTIVATE_IND: u32 = 0x0102;
pub const PH_ACTIVATE_CNF: u32 = 0x4102;
pub const PH_DEACTIVATE_IND: u32 = 0x0202;
pub const PH_DEACTIVATE_CNF: u32 = 0x4202;
pub const PH_DATA_IND: u32 = 0x2002;
pub const PH_DATA_CNF: u32 = 0x6002;
pub const DL_ESTABLISH_REQ: u32 = 0x1004;
pub const DL_RELEASE_REQ: u32 = 0x1104;
pub const DL_DATA_REQ: u32 = 0x3004;
pub const DL_UNITDATA_REQ: u32 = 0x3104;
pub const DL_ESTABLISH_IND: u32 = 0x1008;
pub const DL_ESTABLISH_CNF: u32 = 0x5008;
pub const DL_RELEASE_IND: u32 = 0x1108;
pub const DL_RELEASE_CNF: u32 = 0x5108;
pub const DL_DATA_IND: u32 = 0x3008;
pub const DL_UNITDATA_IND: u32 = 0x3108;
pub const DL_INFORMATION_IND: u32 = 0x0008;

pub const DL_INFO_L2_CONNECT: u32 = 0x0001;
pub const DL_INFO_L2_REMOVED: u32 = 0x0002;

pub const MISDN_ID_ANY: u32 = 0xFFFF;
pub const GROUP_TEI: u8 = 127;
pub const MAX_DATA_SIZE: usize = 2048;
pub const HEADER_LEN: usize = 8;

/// `_IOR('I', nr, int)`.
const fn ior_int(nr: u32) -> libc::c_ulong {
    ((2u32 << 30) | (4 << 16) | ((b'I' as u32) << 8) | nr) as libc::c_ulong
}

pub const IMGETVERSION: libc::c_ulong = ior_int(66);
pub const IMGETCOUNT: libc::c_ulong = ior_int(67);
pub const IMGETDEVINFO: libc::c_ulong = ior_int(68);
pub const IMCTRLREQ: libc::c_ulong = ior_int(69);
pub const IMCLEAR_L2: libc::c_ulong = ior_int(70);
pub const IMHOLD_L1: libc::c_ulong = ior_int(72);

pub const MISDN_MAX_IDLEN: usize = 20;
pub const MISDN_CHMAP_SIZE: usize = 16;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SockaddrMisdn {
    pub family: libc::sa_family_t,
    pub dev: u8,
    pub channel: u8,
    pub sapi: u8,
    pub tei: u8,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MisdnDevinfo {
    pub id: u32,
    pub dprotocols: u32,
    pub bprotocols: u32,
    pub protocol: u32,
    pub channelmap: [u8; MISDN_CHMAP_SIZE],
    pub nrbchan: u32,
    pub name: [u8; MISDN_MAX_IDLEN],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct MisdnVersion {
    pub major: u8,
    pub minor: u8,
    pub release: u16,
}

/// Encode a `struct mISDNhead` (host byte order, packed).
pub fn head(prim: u32, id: u32) -> [u8; HEADER_LEN] {
    let mut h = [0u8; HEADER_LEN];
    h[..4].copy_from_slice(&prim.to_ne_bytes());
    h[4..].copy_from_slice(&id.to_ne_bytes());
    h
}

/// Decode a `struct mISDNhead`: (prim, id).
pub fn parse_head(buf: &[u8]) -> Option<(u32, u32)> {
    if buf.len() < HEADER_LEN {
        return None;
    }
    let prim = u32::from_ne_bytes(buf[..4].try_into().unwrap());
    let id = u32::from_ne_bytes(buf[4..8].try_into().unwrap());
    Some((prim, id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_match_the_kernel() {
        assert_eq!(std::mem::size_of::<SockaddrMisdn>(), 6);
        assert_eq!(std::mem::size_of::<MisdnDevinfo>(), 56);
        assert_eq!(std::mem::size_of::<MisdnVersion>(), 4);
        assert_eq!(IMGETCOUNT, 0x8004_4943);
        assert_eq!(IMGETDEVINFO, 0x8004_4944);
    }

    #[test]
    fn head_roundtrip() {
        let h = head(DL_DATA_REQ, 5);
        assert_eq!(parse_head(&h), Some((DL_DATA_REQ, 5)));
        assert_eq!(parse_head(&h[..7]), None);
    }
}
