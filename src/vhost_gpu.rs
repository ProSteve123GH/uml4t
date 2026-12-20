//! vhost-user backend for virtio-gpu 2D.
//!
//! UML's `virtio_uml` driver is the vhost-user *client*: it connects to this
//! backend's UNIX socket, negotiates features, hands over guest RAM with
//! `VHOST_USER_SET_MEM_TABLE` (fd via `SCM_RIGHTS`) and drives the split
//! virtqueues. We are the listener/slave side.
//!
//! The module is std-only and self-contained: bionic FFI for `recvmsg`/
//! `sendmsg`/`mmap`/`poll` is declared locally, the same way `runtime.rs` and
//! `x11.rs` do it. It can be exercised stand-alone with
//! `rustc --edition 2021 --test src/vhost_gpu.rs`.
#![allow(dead_code)] // wiring into cli/main lands in a separate change

use std::collections::HashMap;
use std::ffi::{c_int, c_void};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{fence, Ordering};
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// bionic FFI (std already links libc; no libc crate)
// ---------------------------------------------------------------------------

mod ffi {
    use std::ffi::{c_int, c_void};

    #[repr(C)]
    pub struct Iovec {
        pub iov_base: *mut c_void,
        pub iov_len: usize,
    }

    /// bionic LP64 layout: 8 + 4 (+4 pad) + 8 + 8 + 8 + 8 + 4 (+4 pad) = 56.
    #[repr(C)]
    pub struct Msghdr {
        pub msg_name: *mut c_void,
        pub msg_namelen: u32,
        pub msg_iov: *mut Iovec,
        pub msg_iovlen: usize,
        pub msg_control: *mut c_void,
        pub msg_controllen: usize,
        pub msg_flags: c_int,
    }

    #[repr(C)]
    pub struct Cmsghdr {
        pub cmsg_len: usize,
        pub cmsg_level: c_int,
        pub cmsg_type: c_int,
    }

    #[repr(C)]
    pub struct PollFd {
        pub fd: c_int,
        pub events: i16,
        pub revents: i16,
    }

    extern "C" {
        pub fn recv(fd: c_int, buf: *mut c_void, len: usize, flags: c_int) -> isize;
        pub fn send(fd: c_int, buf: *const c_void, len: usize, flags: c_int) -> isize;
        pub fn recvmsg(fd: c_int, msg: *mut Msghdr, flags: c_int) -> isize;
        pub fn sendmsg(fd: c_int, msg: *const Msghdr, flags: c_int) -> isize;
        pub fn mmap(
            addr: *mut c_void,
            len: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            off: i64,
        ) -> *mut c_void;
        pub fn munmap(addr: *mut c_void, len: usize) -> c_int;
        pub fn poll(fds: *mut PollFd, nfds: u32, timeout: c_int) -> c_int;
        pub fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
        pub fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    }
}

const SOL_SOCKET: c_int = 1;
const SCM_RIGHTS: c_int = 1;
const MSG_WAITALL: c_int = 0x100;
const MSG_NOSIGNAL: c_int = 0x4000;

const PROT_READ: c_int = 0x1;
const PROT_WRITE: c_int = 0x2;
const MAP_SHARED: c_int = 0x1;

const POLLIN: i16 = 0x001;
const POLLERR: i16 = 0x008;
const POLLHUP: i16 = 0x010;

fn cmsg_align(len: usize) -> usize {
    let align = std::mem::size_of::<usize>();
    (len + align - 1) & !(align - 1)
}

fn cmsg_space(data_len: usize) -> usize {
    cmsg_align(std::mem::size_of::<ffi::Cmsghdr>() + data_len)
}

// ---------------------------------------------------------------------------
// vhost-user protocol constants
// ---------------------------------------------------------------------------

pub const VHOST_USER_HEADER_SIZE: usize = 12;

pub const VHOST_USER_VERSION: u32 = 1;
pub const VHOST_USER_FLAGS_VERSION_MASK: u32 = 0x3;
pub const VHOST_USER_FLAGS_REPLY: u32 = 1 << 2;
pub const VHOST_USER_FLAGS_NEED_REPLY: u32 = 1 << 3;

pub const VHOST_USER_GET_FEATURES: u32 = 1;
pub const VHOST_USER_SET_FEATURES: u32 = 2;
pub const VHOST_USER_SET_OWNER: u32 = 3;
pub const VHOST_USER_RESET_OWNER: u32 = 4;
pub const VHOST_USER_SET_MEM_TABLE: u32 = 5;
pub const VHOST_USER_SET_LOG_BASE: u32 = 6;
pub const VHOST_USER_SET_LOG_FD: u32 = 7;
pub const VHOST_USER_SET_VRING_NUM: u32 = 8;
pub const VHOST_USER_SET_VRING_ADDR: u32 = 9;
pub const VHOST_USER_SET_VRING_BASE: u32 = 10;
pub const VHOST_USER_SET_VRING_KICK: u32 = 12;
pub const VHOST_USER_SET_VRING_CALL: u32 = 13;
pub const VHOST_USER_SET_VRING_ERR: u32 = 14;
pub const VHOST_USER_GET_PROTOCOL_FEATURES: u32 = 15;
pub const VHOST_USER_SET_PROTOCOL_FEATURES: u32 = 16;
pub const VHOST_USER_GET_QUEUE_NUM: u32 = 17;
pub const VHOST_USER_SET_VRING_ENABLE: u32 = 18;
pub const VHOST_USER_GET_CONFIG: u32 = 24;
pub const VHOST_USER_SET_CONFIG: u32 = 25;
pub const VHOST_USER_GET_STATUS: u32 = 40;
pub const VHOST_USER_SET_STATUS: u32 = 41;

/// Bit 30 of the vhost-user feature word: protocol features via
/// `GET_PROTOCOL_FEATURES` / `SET_PROTOCOL_FEATURES`.
pub const VHOST_USER_F_PROTOCOL_FEATURES: u64 = 1 << 30;

pub const VHOST_USER_PROTOCOL_F_MQ: u64 = 1 << 1;
pub const VHOST_USER_PROTOCOL_F_REPLY_ACK: u64 = 1 << 3;
pub const VHOST_USER_PROTOCOL_F_CONFIG: u64 = 1 << 9;

/// `VIRTIO_F_VERSION_1`: the guest driver requires it from any modern device.
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;

/// Largest vhost-user body we accept from the client.
const MAX_MESSAGE_BODY: u32 = 4 << 20;
/// Control-data buffer for `SCM_RIGHTS` (room for 254 fds).
const FD_CONTROL_BUFFER: usize = 1024;

// ---------------------------------------------------------------------------
// vhost-user message codec
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VhostUserHeader {
    pub request: u32,
    pub flags: u32,
    pub size: u32,
}

impl VhostUserHeader {
    pub fn encode(self) -> [u8; VHOST_USER_HEADER_SIZE] {
        let mut out = [0u8; VHOST_USER_HEADER_SIZE];
        out[0..4].copy_from_slice(&self.request.to_le_bytes());
        out[4..8].copy_from_slice(&self.flags.to_le_bytes());
        out[8..12].copy_from_slice(&self.size.to_le_bytes());
        out
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < VHOST_USER_HEADER_SIZE {
            return None;
        }
        Some(Self {
            request: get_u32(buf, 0)?,
            flags: get_u32(buf, 4)?,
            size: get_u32(buf, 8)?,
        })
    }

    pub fn version(self) -> u32 {
        self.flags & VHOST_USER_FLAGS_VERSION_MASK
    }

    pub fn is_reply(self) -> bool {
        self.flags & VHOST_USER_FLAGS_REPLY != 0
    }

    pub fn needs_reply(self) -> bool {
        self.flags & VHOST_USER_FLAGS_NEED_REPLY != 0
    }
}

pub struct VhostUserMsg {
    pub header: VhostUserHeader,
    pub body: Vec<u8>,
    pub fds: Vec<OwnedFd>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VhostUserReply {
    pub request: u32,
    pub body: Vec<u8>,
}

fn get_u32(buf: &[u8], off: usize) -> Option<u32> {
    let end = off.checked_add(4)?;
    let bytes = buf.get(off..end)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn get_u64(buf: &[u8], off: usize) -> Option<u64> {
    let end = off.checked_add(8)?;
    let bytes = buf.get(off..end)?;
    Some(u64::from_le_bytes(bytes.try_into().ok()?))
}

/// Receive one framed vhost-user message (12-byte header + body) plus any
/// `SCM_RIGHTS` fds. `Ok(None)` means the peer closed the connection.
pub fn recv_message(fd: RawFd) -> io::Result<Option<VhostUserMsg>> {
    let mut raw_header = [0u8; VHOST_USER_HEADER_SIZE];
    let mut control = [0u8; FD_CONTROL_BUFFER];
    let mut iov = ffi::Iovec {
        iov_base: raw_header.as_mut_ptr() as *mut c_void,
        iov_len: raw_header.len(),
    };
    let mut msg: ffi::Msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr() as *mut c_void;
    msg.msg_controllen = control.len();

    let n = loop {
        let n = unsafe { ffi::recvmsg(fd, &mut msg, MSG_WAITALL) };
        if n >= 0 {
            break n;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    };
    if n == 0 {
        return Ok(None);
    }
    let got = n as usize;
    if got < raw_header.len() && !recv_exact(fd, &mut raw_header[got..])? {
        return Ok(None);
    }

    let mut fds = Vec::new();
    // SAFETY: the kernel filled msg_control/msg_controllen with cmsghdrs.
    unsafe {
        collect_fds(msg.msg_control as *const u8, msg.msg_controllen, &mut fds);
    }

    let header = VhostUserHeader::decode(&raw_header)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "short vhost-user header"))?;
    if header.size > MAX_MESSAGE_BODY {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "vhost-user body too large",
        ));
    }
    let mut body = vec![0u8; header.size as usize];
    if !body.is_empty() && !recv_exact(fd, &mut body)? {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated vhost-user body",
        ));
    }
    Ok(Some(VhostUserMsg { header, body, fds }))
}

fn recv_exact(fd: RawFd, buf: &mut [u8]) -> io::Result<bool> {
    let mut done = 0;
    while done < buf.len() {
        let n = unsafe {
            ffi::recv(
                fd,
                buf[done..].as_mut_ptr() as *mut c_void,
                buf.len() - done,
                0,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Ok(false);
        }
        done += n as usize;
    }
    Ok(true)
}

/// Parse `SCM_RIGHTS` control data into owned fds.
///
/// # Safety
/// `control` must point at `controllen` bytes of cmsghdr data written by the
/// kernel, and the fds must not be owned anywhere else.
unsafe fn collect_fds(control: *const u8, controllen: usize, out: &mut Vec<OwnedFd>) {
    let hdr_size = std::mem::size_of::<ffi::Cmsghdr>();
    let mut off = 0usize;
    while off + hdr_size <= controllen {
        let cmsg = control.add(off) as *const ffi::Cmsghdr;
        let len = (*cmsg).cmsg_len;
        let Some(end) = off.checked_add(len) else {
            break;
        };
        if len < hdr_size || end > controllen {
            break;
        }
        if (*cmsg).cmsg_level == SOL_SOCKET && (*cmsg).cmsg_type == SCM_RIGHTS {
            let data_len = len - hdr_size;
            let data = control.add(off + hdr_size);
            let mut i = 0;
            while i + 4 <= data_len {
                let mut raw = [0u8; 4];
                std::ptr::copy_nonoverlapping(data.add(i), raw.as_mut_ptr(), 4);
                out.push(OwnedFd::from_raw_fd(i32::from_ne_bytes(raw)));
                i += 4;
            }
        }
        match off.checked_add(cmsg_align(len)) {
            Some(next) => off = next,
            None => break,
        }
    }
}

/// Send one framed vhost-user message, optionally with `SCM_RIGHTS` fds.
pub fn send_message(
    fd: RawFd,
    request: u32,
    flags: u32,
    body: &[u8],
    fds: &[RawFd],
) -> io::Result<()> {
    let header = VhostUserHeader {
        request,
        flags,
        size: u32::try_from(body.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "body too large"))?,
    };
    let mut data = Vec::with_capacity(VHOST_USER_HEADER_SIZE + body.len());
    data.extend_from_slice(&header.encode());
    data.extend_from_slice(body);

    let mut iov = ffi::Iovec {
        iov_base: data.as_ptr() as *mut c_void,
        iov_len: data.len(),
    };
    let mut control = if fds.is_empty() {
        Vec::new()
    } else {
        vec![0u8; cmsg_space(fds.len() * 4)]
    };
    let mut msg: ffi::Msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    if !fds.is_empty() {
        // SAFETY: `control` is sized by cmsg_space for exactly fds.len() fds.
        unsafe {
            let cmsg = control.as_mut_ptr() as *mut ffi::Cmsghdr;
            (*cmsg).cmsg_len = std::mem::size_of::<ffi::Cmsghdr>() + fds.len() * 4;
            (*cmsg).cmsg_level = SOL_SOCKET;
            (*cmsg).cmsg_type = SCM_RIGHTS;
            std::ptr::copy_nonoverlapping(
                fds.as_ptr() as *const u8,
                control.as_mut_ptr().add(std::mem::size_of::<ffi::Cmsghdr>()),
                fds.len() * 4,
            );
        }
        msg.msg_control = control.as_mut_ptr() as *mut c_void;
        msg.msg_controllen = control.len();
    }

    let n = unsafe { ffi::sendmsg(fd, &msg, MSG_NOSIGNAL) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut sent = n as usize;
    while sent < data.len() {
        let n = unsafe {
            ffi::send(
                fd,
                data[sent..].as_ptr() as *const c_void,
                data.len() - sent,
                MSG_NOSIGNAL,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short send"));
        }
        sent += n as usize;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// guest memory (SET_MEM_TABLE)
// ---------------------------------------------------------------------------

struct MemRegion {
    guest_phys: u64,
    size: u64,
    user_addr: u64,
    mmap_offset: u64,
    map_len: usize,
    base: *mut u8,
    _fd: OwnedFd,
}

impl MemRegion {
    fn map(
        fd: OwnedFd,
        guest_phys: u64,
        size: u64,
        user_addr: u64,
        mmap_offset: u64,
    ) -> Result<Self, String> {
        if size == 0 {
            return Err("SET_MEM_TABLE: empty memory region".to_string());
        }
        let map_len = usize::try_from(size)
            .map_err(|_| "SET_MEM_TABLE: region larger than address space".to_string())?;
        let offset = i64::try_from(mmap_offset)
            .map_err(|_| "SET_MEM_TABLE: mmap offset out of range".to_string())?;
        let base = unsafe {
            ffi::mmap(
                std::ptr::null_mut(),
                map_len,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                fd.as_raw_fd(),
                offset,
            )
        };
        if base as usize == usize::MAX {
            return Err(format!(
                "SET_MEM_TABLE: mmap failed: {}",
                io::Error::last_os_error()
            ));
        }
        Ok(Self {
            guest_phys,
            size,
            user_addr,
            mmap_offset,
            map_len,
            base: base as *mut u8,
            _fd: fd,
        })
    }

    fn offset_of_user(&self, addr: u64) -> Option<u64> {
        let rel = addr.checked_sub(self.user_addr)?;
        (rel < self.size).then_some(rel)
    }

    fn offset_of_guest(&self, addr: u64) -> Option<u64> {
        let rel = addr.checked_sub(self.guest_phys)?;
        (rel < self.size).then_some(rel)
    }
}

impl Drop for MemRegion {
    fn drop(&mut self) {
        if self.map_len > 0 {
            unsafe { ffi::munmap(self.base as *mut c_void, self.map_len) };
        }
    }
}

/// Guest RAM handed over by `VHOST_USER_SET_MEM_TABLE`.
#[derive(Default)]
pub struct MemoryTable {
    regions: Vec<MemRegion>,
}

impl MemoryTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.regions.is_empty()
    }

    /// Build the table from a `SET_MEM_TABLE` body and the fds received with
    /// it (one fd per region, in region order).
    pub fn from_vhost_user(body: &[u8], fds: Vec<OwnedFd>) -> Result<Self, String> {
        let nregions = get_u32(body, 0)
            .ok_or_else(|| "SET_MEM_TABLE: truncated header".to_string())?
            as usize;
        let entries = nregions
            .checked_mul(32)
            .and_then(|n| n.checked_add(8))
            .ok_or_else(|| "SET_MEM_TABLE: region count overflow".to_string())?;
        if body.len() < entries {
            return Err("SET_MEM_TABLE: truncated region list".to_string());
        }
        if fds.len() < nregions {
            return Err(format!(
                "SET_MEM_TABLE: {} regions but only {} fds",
                nregions,
                fds.len()
            ));
        }
        let mut table = Self::new();
        let mut fds = fds.into_iter();
        for i in 0..nregions {
            let off = 8 + i * 32;
            let guest_phys = get_u64(body, off).ok_or("SET_MEM_TABLE: short region")?;
            let size = get_u64(body, off + 8).ok_or("SET_MEM_TABLE: short region")?;
            let user_addr = get_u64(body, off + 16).ok_or("SET_MEM_TABLE: short region")?;
            let mmap_offset = get_u64(body, off + 24).ok_or("SET_MEM_TABLE: short region")?;
            let fd = fds
                .next()
                .ok_or_else(|| "SET_MEM_TABLE: missing region fd".to_string())?;
            table.map_region(fd, guest_phys, size, user_addr, mmap_offset)?;
        }
        Ok(table)
    }

    fn map_region(
        &mut self,
        fd: OwnedFd,
        guest_phys: u64,
        size: u64,
        user_addr: u64,
        mmap_offset: u64,
    ) -> Result<(), String> {
        self.regions
            .push(MemRegion::map(fd, guest_phys, size, user_addr, mmap_offset)?);
        Ok(())
    }

    /// Resolve an address. Vring addresses are client *user* addresses while
    /// virtio-gpu backing entries are *guest physical* addresses; accept both
    /// interpretations (UML often has them differ only by a constant).
    fn resolve(&self, addr: u64) -> Option<(&MemRegion, u64)> {
        self.regions
            .iter()
            .find_map(|r| r.offset_of_user(addr).map(|off| (r, off)))
            .or_else(|| {
                self.regions
                    .iter()
                    .find_map(|r| r.offset_of_guest(addr).map(|off| (r, off)))
            })
    }

    pub fn contains(&self, addr: u64, len: u64) -> bool {
        match self.resolve(addr) {
            Some((region, off)) => off.checked_add(len).is_some_and(|end| end <= region.size),
            None => false,
        }
    }

    pub fn read(&self, addr: u64, len: usize) -> Option<&[u8]> {
        let (region, off) = self.resolve(addr)?;
        let off = usize::try_from(off).ok()?;
        let end = off.checked_add(len)?;
        if end > region.map_len {
            return None;
        }
        // SAFETY: the range was bounds-checked against the live mapping.
        Some(unsafe { std::slice::from_raw_parts(region.base.add(off), len) })
    }

    pub fn write(&self, addr: u64, data: &[u8]) -> bool {
        let Some((region, off)) = self.resolve(addr) else {
            return false;
        };
        let Ok(off) = usize::try_from(off) else {
            return false;
        };
        let Some(end) = off.checked_add(data.len()) else {
            return false;
        };
        if end > region.map_len {
            return false;
        }
        // SAFETY: the range was bounds-checked against the live mapping.
        // Guest RAM is shared with the UML process, so it is written through
        // a raw pointer rather than a `&mut` borrow.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), region.base.add(off), data.len());
        }
        true
    }

    pub fn read_u16(&self, addr: u64) -> Option<u16> {
        let bytes = self.read(addr, 2)?;
        Some(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    pub fn read_u32(&self, addr: u64) -> Option<u32> {
        let bytes = self.read(addr, 4)?;
        Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    pub fn read_u64(&self, addr: u64) -> Option<u64> {
        let bytes = self.read(addr, 8)?;
        Some(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    pub fn write_u16(&self, addr: u64, value: u16) -> bool {
        self.write(addr, &value.to_le_bytes())
    }

    pub fn write_u32(&self, addr: u64, value: u32) -> bool {
        self.write(addr, &value.to_le_bytes())
    }

    pub fn write_u64(&self, addr: u64, value: u64) -> bool {
        self.write(addr, &value.to_le_bytes())
    }
}

// ---------------------------------------------------------------------------
// split virtqueue (legacy vring layout)
// ---------------------------------------------------------------------------

const VRING_DESC_F_NEXT: u16 = 1;
const VRING_DESC_F_WRITE: u16 = 2;
const VRING_DESC_F_INDIRECT: u16 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChainDesc {
    pub addr: u64,
    pub len: u32,
    pub write: bool,
}

#[derive(Clone, Debug)]
pub struct Chain {
    pub head: u16,
    pub descs: Vec<ChainDesc>,
}

/// One split virtqueue. Addresses are the values from `SET_VRING_ADDR`
/// (desc/avail/used), resolved through [`MemoryTable`] on every access.
pub struct SplitQueue {
    pub index: u32,
    num: u16,
    desc: u64,
    avail: u64,
    used: u64,
    last_avail: u16,
    used_idx: u16,
    pub kick: Option<OwnedFd>,
    pub call: Option<OwnedFd>,
    pub err: Option<OwnedFd>,
    pub enabled: bool,
}

impl SplitQueue {
    pub fn new(index: u32) -> Self {
        Self {
            index,
            num: 0,
            desc: 0,
            avail: 0,
            used: 0,
            last_avail: 0,
            used_idx: 0,
            kick: None,
            call: None,
            err: None,
            enabled: false,
        }
    }

    pub fn num(&self) -> u16 {
        self.num
    }

    pub fn set_num(&mut self, num: u32) {
        self.num = u16::try_from(num).unwrap_or(0);
    }

    pub fn set_addr(&mut self, desc: u64, avail: u64, used: u64) {
        self.desc = desc;
        self.avail = avail;
        self.used = used;
    }

    pub fn set_base(&mut self, base: u32) {
        self.last_avail = base as u16;
    }

    pub fn ready(&self) -> bool {
        self.num > 0 && self.desc != 0 && self.avail != 0 && self.used != 0
    }

    /// Pop the next available descriptor chain. A malformed chain (bad index,
    /// out-of-range descriptor, indirect descriptor, cycle) is returned with
    /// an empty `descs` list so the caller can still put it in the used ring.
    pub fn pop(&mut self, mem: &MemoryTable) -> Option<Chain> {
        if !self.ready() {
            return None;
        }
        let avail_idx = mem.read_u16(self.avail.checked_add(2)?)?;
        if avail_idx == self.last_avail {
            return None;
        }
        let slot = (self.last_avail % self.num) as u64;
        let head_addr = self
            .avail
            .checked_add(4)?
            .checked_add(slot.checked_mul(2)?)?;
        let head = mem.read_u16(head_addr)?;
        self.last_avail = self.last_avail.wrapping_add(1);

        let mut descs = Vec::new();
        let mut next = head;
        for _ in 0..self.num {
            if next >= self.num {
                descs.clear();
                break;
            }
            let Some(desc_addr) = self
                .desc
                .checked_add(u64::from(next).checked_mul(16)?)
            else {
                descs.clear();
                break;
            };
            let (Some(addr), Some(len), Some(flags), Some(link)) = (
                mem.read_u64(desc_addr),
                mem.read_u32(desc_addr + 8),
                mem.read_u16(desc_addr + 12),
                mem.read_u16(desc_addr + 14),
            ) else {
                descs.clear();
                break;
            };
            if flags & VRING_DESC_F_INDIRECT != 0 || !mem.contains(addr, u64::from(len)) {
                descs.clear();
                break;
            }
            descs.push(ChainDesc {
                addr,
                len,
                write: flags & VRING_DESC_F_WRITE != 0,
            });
            if flags & VRING_DESC_F_NEXT == 0 {
                break;
            }
            next = link;
        }
        Some(Chain { head, descs })
    }

    /// Publish a completed chain in the used ring and kick the call eventfd.
    pub fn push_used(&mut self, mem: &MemoryTable, head: u16, len: u32) -> bool {
        if !self.ready() {
            return false;
        }
        let slot = (self.used_idx % self.num) as u64;
        let Some(entry) = self
            .used
            .checked_add(4)
            .and_then(|base| base.checked_add(slot.checked_mul(8)?))
        else {
            return false;
        };
        let Some(len_addr) = entry.checked_add(4) else {
            return false;
        };
        let Some(idx_addr) = self.used.checked_add(2) else {
            return false;
        };
        if !mem.write_u32(entry, u32::from(head)) || !mem.write_u32(len_addr, len) {
            return false;
        }
        fence(Ordering::SeqCst);
        self.used_idx = self.used_idx.wrapping_add(1);
        if !mem.write_u16(idx_addr, self.used_idx) {
            return false;
        }
        if let Some(call) = &self.call {
            signal_eventfd(call.as_raw_fd(), 1);
        }
        true
    }
}

fn signal_eventfd(fd: RawFd, value: u64) {
    let raw = value.to_ne_bytes();
    unsafe { ffi::write(fd, raw.as_ptr() as *const c_void, raw.len()) };
}

fn consume_eventfd(fd: RawFd) {
    let mut raw = [0u8; 8];
    unsafe { ffi::read(fd, raw.as_mut_ptr() as *mut c_void, raw.len()) };
}

// ---------------------------------------------------------------------------
// virtio-gpu 2D
// ---------------------------------------------------------------------------

pub const VIRTIO_GPU_CTRL_HDR_SIZE: usize = 24;

pub const VIRTIO_GPU_CMD_GET_DISPLAY_INFO: u32 = 0x0100;
pub const VIRTIO_GPU_CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
pub const VIRTIO_GPU_CMD_RESOURCE_UNREF: u32 = 0x0102;
pub const VIRTIO_GPU_CMD_SET_SCANOUT: u32 = 0x0103;
pub const VIRTIO_GPU_CMD_RESOURCE_FLUSH: u32 = 0x0104;
pub const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
pub const VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
pub const VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
pub const VIRTIO_GPU_CMD_GET_CAPSET_INFO: u32 = 0x0108;
pub const VIRTIO_GPU_CMD_GET_CAPSET: u32 = 0x0109;
pub const VIRTIO_GPU_CMD_RESOURCE_ASSIGN_UUID: u32 = 0x010a;
pub const VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB: u32 = 0x010b;
pub const VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB: u32 = 0x010c;
pub const VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB: u32 = 0x010d;
pub const VIRTIO_GPU_CMD_CTX_CREATE: u32 = 0x0200;
pub const VIRTIO_GPU_CMD_CTX_DESTROY: u32 = 0x0201;
pub const VIRTIO_GPU_CMD_CTX_RESOURCE_CREATE: u32 = 0x0202;
pub const VIRTIO_GPU_CMD_CTX_RESOURCE_UNREF: u32 = 0x0203;
pub const VIRTIO_GPU_CMD_CTX_SUBMIT: u32 = 0x0204;
pub const VIRTIO_GPU_CMD_SUBMIT_3D: u32 = 0x0300;
pub const VIRTIO_GPU_CMD_CMD_SUBMIT_3D: u32 = 0x0301;

pub const VIRTIO_GPU_RESP_OK_NODATA: u32 = 0x1100;
pub const VIRTIO_GPU_RESP_OK_DISPLAY_INFO: u32 = 0x1101;
pub const VIRTIO_GPU_RESP_OK_CAPSET_INFO: u32 = 0x1102;
pub const VIRTIO_GPU_RESP_OK_CAPSET: u32 = 0x1103;
pub const VIRTIO_GPU_RESP_ERR_UNSPEC: u32 = 0x1200;
pub const VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY: u32 = 0x1201;
pub const VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
pub const VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
pub const VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID: u32 = 0x1204;
pub const VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

pub const VIRTIO_GPU_FLAG_FENCE: u32 = 1 << 0;
/// Task-defined out-of-memory error flag carried in the response header
/// (0x1). It shares bit 0 with `VIRTIO_GPU_FLAG_FENCE`, but the two never
/// appear together: the fence bit is echoed on success, this one only on
/// out-of-memory error responses.
pub const VIRTIO_GPU_FLAG_ERR_OUT_OF_MEMORY: u32 = 1 << 0;
/// Task-defined generic error flag carried in the response header.
pub const VIRTIO_GPU_FLAG_ERR_UNSPEC: u32 = 1 << 1;

pub const VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM: u32 = 1;
pub const VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM: u32 = 2;
pub const VIRTIO_GPU_FORMAT_A8R8G8B8_UNORM: u32 = 3;
pub const VIRTIO_GPU_FORMAT_X8R8G8B8_UNORM: u32 = 4;
pub const VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM: u32 = 67;
pub const VIRTIO_GPU_FORMAT_X8B8G8R8_UNORM: u32 = 68;
pub const VIRTIO_GPU_FORMAT_B8G8R8A8_SRGB: u32 = 69;
pub const VIRTIO_GPU_FORMAT_R8G8B8A8_SRGB: u32 = 70;

/// 3D capsets. Venus (4) is reserved but deferred.
pub const VIRTIO_GPU_CAPSET_VIRGL: u32 = 1;
pub const VIRTIO_GPU_CAPSET_VIRGL2: u32 = 2;
pub const VIRTIO_GPU_CAPSET_VENUS: u32 = 4;

const VIRTIO_GPU_MAX_SCANOUTS: usize = 16;
const VIRTIO_GPU_DISPLAY_INFO_BYTES: usize = 1024;
/// Refuse absurd resource allocations instead of aborting on OOM.
const MAX_RESOURCE_BYTES: usize = 64 << 20;
/// Refuse absurd payload accumulation from a descriptor chain.
const MAX_GPU_PAYLOAD: usize = 4 << 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CtrlHdr {
    pub kind: u32,
    pub flags: u32,
    pub fence_id: u64,
    pub ctx_id: u32,
    pub ring_idx: u8,
}

impl CtrlHdr {
    pub fn parse(buf: &[u8]) -> Option<Self> {
        if buf.len() < VIRTIO_GPU_CTRL_HDR_SIZE {
            return None;
        }
        Some(Self {
            kind: get_u32(buf, 0)?,
            flags: get_u32(buf, 4)?,
            fence_id: get_u64(buf, 8)?,
            ctx_id: get_u32(buf, 16)?,
            ring_idx: *buf.get(20)?,
        })
    }

    pub fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.kind.to_le_bytes());
        out.extend_from_slice(&self.flags.to_le_bytes());
        out.extend_from_slice(&self.fence_id.to_le_bytes());
        out.extend_from_slice(&self.ctx_id.to_le_bytes());
        out.push(self.ring_idx);
        out.extend_from_slice(&[0u8; 3]);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    fn parse(buf: &[u8], off: usize) -> Option<Self> {
        Some(Self {
            x: get_u32(buf, off)?,
            y: get_u32(buf, off + 4)?,
            width: get_u32(buf, off + 8)?,
            height: get_u32(buf, off + 12)?,
        })
    }

    fn x_end(self) -> Option<u32> {
        self.x.checked_add(self.width)
    }

    fn y_end(self) -> Option<u32> {
        self.y.checked_add(self.height)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scanout {
    pub resource_id: u32,
    pub rect: Rect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresentFrame {
    pub rect: Rect,
    /// Tightly packed RGBA8888 pixels for `rect`, row-major.
    pub pixels: Vec<u8>,
}

#[derive(Debug)]
pub struct Resource {
    pub format: u32,
    pub width: u32,
    pub height: u32,
    /// Guest backing entries `(guest address, length)`, contiguous.
    pub backing: Vec<(u64, u32)>,
    /// Host-side RGBA8888-ish buffer (`width * height * 4`).
    pub buffer: Vec<u8>,
}

// ---------------------------------------------------------------------------
// virtio-gpu 3D renderer interface
// ---------------------------------------------------------------------------

/// One capset (3D API + version) offered by a [`Renderer3D`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapsetInfo {
    pub capset_id: u32,
    pub version: u32,
    pub size: u32,
}

/// Host-side 3D backend behind the virtio-gpu context commands.
///
/// `Send` is part of the contract because [`GpuState`] is shared with worker
/// threads through `Arc<Mutex<GpuState>>`. Implementations must not panic on
/// malformed guest input: lengths are validated by the caller, and errors are
/// reported as errno-style codes (`ENOMEM` maps to an out-of-memory reply).
pub trait Renderer3D: Send {
    fn capset_info(&self, capset_id: u32) -> Option<CapsetInfo>;
    fn capset(&self, capset_id: u32) -> Option<Vec<u8>>;
    fn ctx_create(&mut self, capset_id: u32, debug_name: &str) -> Result<u32, i32>;
    fn ctx_destroy(&mut self, ctx_id: u32) -> Result<(), i32>;
    fn resource_create(
        &mut self,
        res_id: u32,
        target: u32,
        format: u32,
        bind: u32,
        width: u32,
        height: u32,
        depth: u32,
        array_size: u32,
        last_level: u32,
        nr_samples: u32,
        flags: u32,
        blob_mem: u32,
    ) -> Result<(), i32>;
    fn resource_unref(&mut self, res_id: u32);
    fn submit(&mut self, ctx_id: u32, buf: &[u8]) -> Result<(), i32>;
}

/// Renderer used by the 2D-only device: every 3D request is rejected.
#[derive(Clone, Copy, Debug, Default)]
pub struct NullRenderer;

impl Renderer3D for NullRenderer {
    fn capset_info(&self, _capset_id: u32) -> Option<CapsetInfo> {
        None
    }

    fn capset(&self, _capset_id: u32) -> Option<Vec<u8>> {
        None
    }

    fn ctx_create(&mut self, _capset_id: u32, _debug_name: &str) -> Result<u32, i32> {
        Err(-1)
    }

    fn ctx_destroy(&mut self, _ctx_id: u32) -> Result<(), i32> {
        Err(-1)
    }

    fn resource_create(
        &mut self,
        _res_id: u32,
        _target: u32,
        _format: u32,
        _bind: u32,
        _width: u32,
        _height: u32,
        _depth: u32,
        _array_size: u32,
        _last_level: u32,
        _nr_samples: u32,
        _flags: u32,
        _blob_mem: u32,
    ) -> Result<(), i32> {
        Err(-1)
    }

    fn resource_unref(&mut self, _res_id: u32) {}

    fn submit(&mut self, _ctx_id: u32, _buf: &[u8]) -> Result<(), i32> {
        Err(-1)
    }
}

/// Capset used when the guest creates a 3D context (the context payload
/// itself carries no capset id).
const GPU3D_CONTEXT_CAPSET: u32 = VIRTIO_GPU_CAPSET_VIRGL2;

/// Linux `ENOMEM`, the only renderer errno with a dedicated reply type.
const ENOMEM: i32 = 12;

/// Failed 3D command: virtio-gpu error response type plus header error flag.
#[derive(Clone, Copy, Debug)]
struct GpuError {
    kind: u32,
    flags: u32,
}

impl GpuError {
    const fn new(kind: u32, flags: u32) -> Self {
        Self { kind, flags }
    }

    fn invalid() -> Self {
        Self::new(
            VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER,
            VIRTIO_GPU_FLAG_ERR_UNSPEC,
        )
    }

    fn invalid_ctx() -> Self {
        Self::new(
            VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID,
            VIRTIO_GPU_FLAG_ERR_UNSPEC,
        )
    }

    fn unspec() -> Self {
        Self::new(VIRTIO_GPU_RESP_ERR_UNSPEC, VIRTIO_GPU_FLAG_ERR_UNSPEC)
    }

    fn oom() -> Self {
        Self::new(
            VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY,
            VIRTIO_GPU_FLAG_ERR_OUT_OF_MEMORY,
        )
    }

    /// Map a renderer errno-style code onto a virtio-gpu error reply.
    fn from_renderer(err: i32) -> Self {
        if err == ENOMEM {
            Self::oom()
        } else {
            Self::unspec()
        }
    }
}

/// 2D virtio-gpu device state.
pub struct GpuState {
    resources: HashMap<u32, Resource>,
    scanout: Option<Scanout>,
    pub present: Option<PresentFrame>,
    display_width: u32,
    display_height: u32,
    renderer: Box<dyn Renderer3D>,
    /// Live 3D contexts, `ctx_id -> capset_id`.
    contexts: HashMap<u32, u32>,
    /// Submits handed to the renderer but not yet answered (always back to 0
    /// once a synchronous renderer returns).
    inflight_submits: u32,
}

impl GpuState {
    pub fn new() -> Self {
        Self::with_renderer(Box::new(NullRenderer))
    }

    pub fn with_display_size(width: u32, height: u32) -> Self {
        let mut gpu = Self::new();
        if width > 0 && height > 0 {
            gpu.display_width = width;
            gpu.display_height = height;
        }
        gpu
    }

    /// Build a device backed by a 3D renderer (virgl, a test mock, ...).
    pub fn with_renderer(renderer: Box<dyn Renderer3D>) -> Self {
        Self {
            resources: HashMap::new(),
            scanout: None,
            present: None,
            display_width: 640,
            display_height: 480,
            renderer,
            contexts: HashMap::new(),
            inflight_submits: 0,
        }
    }

    /// Number of renderer submits currently in flight (0 between commands).
    pub fn inflight_submits(&self) -> u32 {
        self.inflight_submits
    }

    pub fn resource(&self, id: u32) -> Option<&Resource> {
        self.resources.get(&id)
    }

    pub fn scanout(&self) -> Option<Scanout> {
        self.scanout
    }

    pub fn take_present(&mut self) -> Option<PresentFrame> {
        self.present.take()
    }

    fn response(hdr: &CtrlHdr, kind: u32, flags: u32, body: &[u8]) -> Vec<u8> {
        let out_hdr = CtrlHdr {
            kind,
            flags,
            fence_id: hdr.fence_id,
            ctx_id: hdr.ctx_id,
            ring_idx: hdr.ring_idx,
        };
        let mut out = Vec::with_capacity(VIRTIO_GPU_CTRL_HDR_SIZE + body.len());
        out_hdr.write(&mut out);
        out.extend_from_slice(body);
        out
    }

    /// Handle one control-queue command. `request` is the header descriptor,
    /// `payload` the concatenated readable descriptors after it, and `mem` the
    /// guest RAM used by backing/transfer commands.
    pub fn handle_command(
        &mut self,
        request: &[u8],
        payload: &[u8],
        mem: &MemoryTable,
    ) -> Vec<u8> {
        let Some(hdr) = CtrlHdr::parse(request) else {
            return Vec::new();
        };
        match hdr.kind {
            VIRTIO_GPU_CMD_GET_DISPLAY_INFO => {
                Self::response(&hdr, VIRTIO_GPU_RESP_OK_DISPLAY_INFO, hdr.flags, &self.display_info())
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_2D => {
                Self::finish(&hdr, self.cmd_create_2d(payload))
            }
            VIRTIO_GPU_CMD_RESOURCE_UNREF => Self::finish(&hdr, self.cmd_unref(payload)),
            VIRTIO_GPU_CMD_SET_SCANOUT => Self::finish(&hdr, self.cmd_set_scanout(payload)),
            VIRTIO_GPU_CMD_RESOURCE_FLUSH => Self::finish(&hdr, self.cmd_flush(payload)),
            VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D => {
                Self::finish(&hdr, self.cmd_transfer(payload, mem))
            }
            VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING => {
                Self::finish(&hdr, self.cmd_attach_backing(payload, mem))
            }
            VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING => {
                Self::finish(&hdr, self.cmd_detach_backing(payload))
            }
            VIRTIO_GPU_CMD_GET_CAPSET_INFO => {
                Self::finish_body(&hdr, self.cmd_capset_info(payload))
            }
            VIRTIO_GPU_CMD_GET_CAPSET => Self::finish_body(&hdr, self.cmd_capset(payload)),
            VIRTIO_GPU_CMD_CTX_CREATE => Self::finish_body(&hdr, self.cmd_ctx_create(payload)),
            VIRTIO_GPU_CMD_CTX_DESTROY => Self::finish_body(&hdr, self.cmd_ctx_destroy(payload)),
            VIRTIO_GPU_CMD_CTX_RESOURCE_CREATE => {
                Self::finish_body(&hdr, self.cmd_ctx_resource_create(payload))
            }
            VIRTIO_GPU_CMD_CTX_RESOURCE_UNREF => {
                Self::finish_body(&hdr, self.cmd_ctx_resource_unref(&hdr, payload))
            }
            VIRTIO_GPU_CMD_CTX_SUBMIT
            | VIRTIO_GPU_CMD_SUBMIT_3D
            | VIRTIO_GPU_CMD_CMD_SUBMIT_3D => {
                Self::finish_body(&hdr, self.cmd_submit(&hdr, payload))
            }
            VIRTIO_GPU_CMD_RESOURCE_ASSIGN_UUID
            | VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB
            | VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB
            | VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB => {
                Self::response(&hdr, VIRTIO_GPU_RESP_ERR_UNSPEC, hdr.flags, &[])
            }
            _ => Self::response(
                &hdr,
                hdr.kind | 0x0100,
                hdr.flags | VIRTIO_GPU_FLAG_ERR_UNSPEC,
                &[],
            ),
        }
    }

    /// Cursor queue: 2D-only backend has no cursor support.
    pub fn handle_cursor(&mut self, request: &[u8]) -> Vec<u8> {
        let Some(hdr) = CtrlHdr::parse(request) else {
            return Vec::new();
        };
        Self::response(
            &hdr,
            hdr.kind | 0x0100,
            hdr.flags | VIRTIO_GPU_FLAG_ERR_UNSPEC,
            &[],
        )
    }

    fn finish(hdr: &CtrlHdr, result: Result<u32, u32>) -> Vec<u8> {
        match result {
            Ok(kind) => Self::response(hdr, kind, hdr.flags, &[]),
            Err(kind) => Self::response(hdr, kind, hdr.flags, &[]),
        }
    }

    /// Like [`Self::finish`], but success replies may carry a body and
    /// failures add their error flag to the response header.
    fn finish_body(hdr: &CtrlHdr, result: Result<(u32, Vec<u8>), GpuError>) -> Vec<u8> {
        match result {
            Ok((kind, body)) => Self::response(hdr, kind, hdr.flags, &body),
            Err(err) => Self::response(hdr, err.kind, hdr.flags | err.flags, &[]),
        }
    }

    fn display_info(&self) -> Vec<u8> {
        let mut body = vec![0u8; VIRTIO_GPU_DISPLAY_INFO_BYTES - VIRTIO_GPU_CTRL_HDR_SIZE];
        // pmodes[0] at body offset 0: rect {x, y, width, height}, enabled, flags.
        body[8..12].copy_from_slice(&self.display_width.to_le_bytes());
        body[12..16].copy_from_slice(&self.display_height.to_le_bytes());
        body[16..20].copy_from_slice(&1u32.to_le_bytes()); // enabled
        debug_assert!(VIRTIO_GPU_MAX_SCANOUTS * 24 <= body.len());
        body
    }

    fn cmd_create_2d(&mut self, payload: &[u8]) -> Result<u32, u32> {
        let resource_id = get_u32(payload, 0).ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        let format = get_u32(payload, 4).ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        let width = get_u32(payload, 8).ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        let height = get_u32(payload, 12).ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        if bpp(format).is_none() || width == 0 || height == 0 {
            return Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        }
        let bytes = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        if bytes > MAX_RESOURCE_BYTES {
            return Err(VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY);
        }
        let mut buffer = Vec::new();
        buffer
            .try_reserve_exact(bytes)
            .map_err(|_| VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY)?;
        buffer.resize(bytes, 0);
        self.resources.insert(
            resource_id,
            Resource {
                format,
                width,
                height,
                backing: Vec::new(),
                buffer,
            },
        );
        Ok(VIRTIO_GPU_RESP_OK_NODATA)
    }

    fn cmd_unref(&mut self, payload: &[u8]) -> Result<u32, u32> {
        let resource_id = get_u32(payload, 0).ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        if self.resources.remove(&resource_id).is_none() {
            return Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
        }
        if self
            .scanout
            .is_some_and(|scanout| scanout.resource_id == resource_id)
        {
            self.scanout = None;
        }
        Ok(VIRTIO_GPU_RESP_OK_NODATA)
    }

    fn cmd_set_scanout(&mut self, payload: &[u8]) -> Result<u32, u32> {
        let rect = Rect::parse(payload, 0).ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        let scanout_id = get_u32(payload, 16).ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        let resource_id = get_u32(payload, 20).ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        if scanout_id as usize >= VIRTIO_GPU_MAX_SCANOUTS {
            return Err(VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID);
        }
        if resource_id == 0 {
            self.scanout = None;
            return Ok(VIRTIO_GPU_RESP_OK_NODATA);
        }
        let resource = self
            .resources
            .get(&resource_id)
            .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID)?;
        if rect.x_end().is_none_or(|end| end > resource.width)
            || rect.y_end().is_none_or(|end| end > resource.height)
        {
            return Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        }
        self.scanout = Some(Scanout { resource_id, rect });
        Ok(VIRTIO_GPU_RESP_OK_NODATA)
    }

    fn cmd_attach_backing(
        &mut self,
        payload: &[u8],
        mem: &MemoryTable,
    ) -> Result<u32, u32> {
        let resource_id = get_u32(payload, 0).ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        let nr_entries = get_u32(payload, 4).ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)? as usize;
        let needed = nr_entries
            .checked_mul(16)
            .and_then(|n| n.checked_add(8))
            .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        if payload.len() < needed {
            return Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        }
        let mut entries = Vec::with_capacity(nr_entries);
        for i in 0..nr_entries {
            let off = 8 + i * 16;
            let addr = get_u64(payload, off).ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
            let len = get_u32(payload, off + 8).ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
            if !mem.contains(addr, u64::from(len)) {
                return Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
            }
            entries.push((addr, len));
        }
        let resource = self
            .resources
            .get_mut(&resource_id)
            .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID)?;
        resource.backing = entries;
        Ok(VIRTIO_GPU_RESP_OK_NODATA)
    }

    fn cmd_detach_backing(&mut self, payload: &[u8]) -> Result<u32, u32> {
        let resource_id = get_u32(payload, 0).ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        let resource = self
            .resources
            .get_mut(&resource_id)
            .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID)?;
        resource.backing.clear();
        Ok(VIRTIO_GPU_RESP_OK_NODATA)
    }

    fn cmd_transfer(&mut self, payload: &[u8], mem: &MemoryTable) -> Result<u32, u32> {
        let rect = Rect::parse(payload, 0).ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        let offset = get_u64(payload, 16).ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        let resource_id = get_u32(payload, 24).ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        let resource = self
            .resources
            .get_mut(&resource_id)
            .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID)?;
        if rect.x_end().is_none_or(|end| end > resource.width)
            || rect.y_end().is_none_or(|end| end > resource.height)
        {
            return Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        }
        let row_bytes = (rect.width as usize)
            .checked_mul(4)
            .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        let mut row = Vec::new();
        row.try_reserve_exact(row_bytes)
            .map_err(|_| VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY)?;
        row.resize(row_bytes, 0);
        for y in 0..rect.height {
            let src = offset
                .checked_add(u64::from(y) * u64::from(rect.width) * 4)
                .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
            read_backing(mem, &resource.backing, src, &mut row)
                .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
            let dst = ((u64::from(rect.y + y) * u64::from(resource.width)
                + u64::from(rect.x)) * 4) as usize;
            let end = dst + row_bytes;
            let target = resource
                .buffer
                .get_mut(dst..end)
                .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
            target.copy_from_slice(&row);
        }
        Ok(VIRTIO_GPU_RESP_OK_NODATA)
    }

    fn cmd_flush(&mut self, payload: &[u8]) -> Result<u32, u32> {
        let rect = Rect::parse(payload, 0).ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        let resource_id = get_u32(payload, 16).ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        let resource = self
            .resources
            .get(&resource_id)
            .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID)?;
        if rect.width == 0 || rect.height == 0 {
            return Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        }
        if rect.x_end().is_none_or(|end| end > resource.width)
            || rect.y_end().is_none_or(|end| end > resource.height)
        {
            return Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        }
        let pixels = convert_rect(resource.format, &resource.buffer, resource.width, rect)?;
        self.present = Some(PresentFrame { rect, pixels });
        Ok(VIRTIO_GPU_RESP_OK_NODATA)
    }

    // -- 3D commands -------------------------------------------------------

    fn cmd_capset_info(&self, payload: &[u8]) -> Result<(u32, Vec<u8>), GpuError> {
        let capset_id = get_u32(payload, 0).ok_or_else(GpuError::invalid)?;
        // Module index: we expose a single module per capset.
        let _module = get_u32(payload, 4).ok_or_else(GpuError::invalid)?;
        let info = self
            .renderer
            .capset_info(capset_id)
            .ok_or_else(GpuError::unspec)?;
        let mut body = Vec::with_capacity(16);
        body.extend_from_slice(&info.capset_id.to_le_bytes());
        body.extend_from_slice(&info.version.to_le_bytes());
        body.extend_from_slice(&info.size.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        Ok((VIRTIO_GPU_RESP_OK_CAPSET_INFO, body))
    }

    fn cmd_capset(&self, payload: &[u8]) -> Result<(u32, Vec<u8>), GpuError> {
        let capset_id = get_u32(payload, 0).ok_or_else(GpuError::invalid)?;
        let version = get_u32(payload, 4).ok_or_else(GpuError::invalid)?;
        let info = self
            .renderer
            .capset_info(capset_id)
            .ok_or_else(GpuError::unspec)?;
        if version > info.version {
            return Err(GpuError::invalid());
        }
        let data = self
            .renderer
            .capset(capset_id)
            .ok_or_else(GpuError::unspec)?;
        let mut body = Vec::with_capacity(16 + data.len());
        body.extend_from_slice(&capset_id.to_le_bytes());
        body.extend_from_slice(&version.to_le_bytes());
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&data);
        Ok((VIRTIO_GPU_RESP_OK_CAPSET, body))
    }

    fn cmd_ctx_create(&mut self, payload: &[u8]) -> Result<(u32, Vec<u8>), GpuError> {
        let nlen = get_u32(payload, 0).ok_or_else(GpuError::invalid)? as usize;
        let _context_init = get_u32(payload, 4).ok_or_else(GpuError::invalid)?;
        let end = 8usize.checked_add(nlen).ok_or_else(GpuError::invalid)?;
        let name = payload.get(8..end).ok_or_else(GpuError::invalid)?;
        let debug_name = String::from_utf8_lossy(name);
        let ctx_id = self
            .renderer
            .ctx_create(GPU3D_CONTEXT_CAPSET, &debug_name)
            .map_err(GpuError::from_renderer)?;
        self.contexts.insert(ctx_id, GPU3D_CONTEXT_CAPSET);
        let mut body = Vec::with_capacity(8);
        body.extend_from_slice(&ctx_id.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        Ok((VIRTIO_GPU_RESP_OK_NODATA, body))
    }

    fn cmd_ctx_destroy(&mut self, payload: &[u8]) -> Result<(u32, Vec<u8>), GpuError> {
        let ctx_id = get_u32(payload, 0).ok_or_else(GpuError::invalid)?;
        if self.contexts.remove(&ctx_id).is_none() {
            return Err(GpuError::invalid_ctx());
        }
        self.renderer
            .ctx_destroy(ctx_id)
            .map_err(GpuError::from_renderer)?;
        Ok((VIRTIO_GPU_RESP_OK_NODATA, Vec::new()))
    }

    fn cmd_ctx_resource_create(
        &mut self,
        payload: &[u8],
    ) -> Result<(u32, Vec<u8>), GpuError> {
        let res_id = get_u32(payload, 0).ok_or_else(GpuError::invalid)?;
        let target = get_u32(payload, 4).ok_or_else(GpuError::invalid)?;
        let format = get_u32(payload, 8).ok_or_else(GpuError::invalid)?;
        let bind = get_u32(payload, 12).ok_or_else(GpuError::invalid)?;
        let width = get_u32(payload, 16).ok_or_else(GpuError::invalid)?;
        let height = get_u32(payload, 20).ok_or_else(GpuError::invalid)?;
        let depth = get_u32(payload, 24).ok_or_else(GpuError::invalid)?;
        let array_size = get_u32(payload, 28).ok_or_else(GpuError::invalid)?;
        let last_level = get_u32(payload, 32).ok_or_else(GpuError::invalid)?;
        let nr_samples = get_u32(payload, 36).ok_or_else(GpuError::invalid)?;
        let flags = get_u32(payload, 40).ok_or_else(GpuError::invalid)?;
        let ctx_id = get_u32(payload, 44).ok_or_else(GpuError::invalid)?;
        let _padding = get_u32(payload, 48).ok_or_else(GpuError::invalid)?;
        if !self.contexts.contains_key(&ctx_id) {
            return Err(GpuError::invalid_ctx());
        }
        self.renderer
            .resource_create(
                res_id,
                target,
                format,
                bind,
                width,
                height,
                depth,
                array_size,
                last_level,
                nr_samples,
                flags,
                0,
            )
            .map_err(GpuError::from_renderer)?;
        Ok((VIRTIO_GPU_RESP_OK_NODATA, Vec::new()))
    }

    fn cmd_ctx_resource_unref(
        &mut self,
        hdr: &CtrlHdr,
        payload: &[u8],
    ) -> Result<(u32, Vec<u8>), GpuError> {
        let res_id = get_u32(payload, 0).ok_or_else(GpuError::invalid)?;
        // The context is in the control header on most guests; accept the
        // payload copy as a fallback.
        let ctx_id = if hdr.ctx_id != 0 {
            hdr.ctx_id
        } else {
            get_u32(payload, 8).unwrap_or(0)
        };
        if !self.contexts.contains_key(&ctx_id) {
            return Err(GpuError::invalid_ctx());
        }
        self.renderer.resource_unref(res_id);
        Ok((VIRTIO_GPU_RESP_OK_NODATA, Vec::new()))
    }

    fn cmd_submit(&mut self, hdr: &CtrlHdr, payload: &[u8]) -> Result<(u32, Vec<u8>), GpuError> {
        let size = get_u32(payload, 0).ok_or_else(GpuError::invalid)? as usize;
        let end = 4usize.checked_add(size).ok_or_else(GpuError::invalid)?;
        let commands = payload.get(4..end).ok_or_else(GpuError::invalid)?;
        if !self.contexts.contains_key(&hdr.ctx_id) {
            return Err(GpuError::invalid_ctx());
        }
        self.inflight_submits = self.inflight_submits.saturating_add(1);
        let result = self.renderer.submit(hdr.ctx_id, commands);
        self.inflight_submits -= 1;
        result.map_err(GpuError::from_renderer)?;
        Ok((VIRTIO_GPU_RESP_OK_NODATA, Vec::new()))
    }
}

impl Default for GpuState {
    fn default() -> Self {
        Self::new()
    }
}

fn bpp(format: u32) -> Option<usize> {
    match format {
        VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM
        | VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM
        | VIRTIO_GPU_FORMAT_A8R8G8B8_UNORM
        | VIRTIO_GPU_FORMAT_X8R8G8B8_UNORM
        | VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM
        | VIRTIO_GPU_FORMAT_X8B8G8R8_UNORM
        | VIRTIO_GPU_FORMAT_B8G8R8A8_SRGB
        | VIRTIO_GPU_FORMAT_R8G8B8A8_SRGB => Some(4),
        _ => None,
    }
}

/// Convert one 4-byte pixel to RGBA byte order (format names are read as
/// memory byte order). Kept as the single-pixel reference the row-wise
/// [`convert_rect`] tests compare against.
#[cfg(test)]
fn to_rgba(format: u32, px: [u8; 4]) -> [u8; 4] {
    match format {
        VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM | VIRTIO_GPU_FORMAT_B8G8R8A8_SRGB => {
            [px[2], px[1], px[0], px[3]]
        }
        VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM => [px[2], px[1], px[0], 255],
        VIRTIO_GPU_FORMAT_A8R8G8B8_UNORM => [px[1], px[2], px[3], px[0]],
        VIRTIO_GPU_FORMAT_X8R8G8B8_UNORM => [px[1], px[2], px[3], 255],
        VIRTIO_GPU_FORMAT_X8B8G8R8_UNORM => [px[3], px[2], px[1], 255],
        _ => px,
    }
}

/// Copy the pixels of `rect` out of a 4-byte-per-pixel resource buffer,
/// converting them to RGBA byte order.
///
/// The format is resolved once per row instead of once per pixel, and each
/// row's source range is validated with a single bounds check (the buffer is
/// contiguous, so "every pixel of the row is backed" is exactly one range
/// check).
fn convert_rect(format: u32, buffer: &[u8], width: u32, rect: Rect) -> Result<Vec<u8>, u32> {
    let row_bytes = (rect.width as usize)
        .checked_mul(4)
        .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
    let total = row_bytes
        .checked_mul(rect.height as usize)
        .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(total)
        .map_err(|_| VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY)?;
    for y in 0..rect.height {
        let off = ((u64::from(rect.y + y) * u64::from(width) + u64::from(rect.x)) * 4) as usize;
        let end = off
            .checked_add(row_bytes)
            .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        let row = buffer
            .get(off..end)
            .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        match format {
            VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM | VIRTIO_GPU_FORMAT_B8G8R8A8_SRGB => {
                let start = pixels.len();
                pixels.extend_from_slice(row);
                for px in pixels[start..].chunks_exact_mut(4) {
                    px.swap(0, 2);
                }
            }
            VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM => {
                let start = pixels.len();
                pixels.extend_from_slice(row);
                for px in pixels[start..].chunks_exact_mut(4) {
                    px.swap(0, 2);
                    px[3] = 255;
                }
            }
            VIRTIO_GPU_FORMAT_A8R8G8B8_UNORM => {
                let start = pixels.len();
                pixels.extend_from_slice(row);
                for px in pixels[start..].chunks_exact_mut(4) {
                    px.rotate_left(1); // [B,G,R,A] -> [G,R,A,B]
                }
            }
            VIRTIO_GPU_FORMAT_X8R8G8B8_UNORM => {
                let start = pixels.len();
                pixels.extend_from_slice(row);
                for px in pixels[start..].chunks_exact_mut(4) {
                    px.rotate_left(1); // [B,G,R,X] -> [G,R,X,255]
                    px[3] = 255;
                }
            }
            VIRTIO_GPU_FORMAT_X8B8G8R8_UNORM => {
                for px in row.chunks_exact(4) {
                    pixels.extend_from_slice(&[px[3], px[2], px[1], 255]);
                }
            }
            // R8G8B8A8 (and anything else) is already RGBA in memory.
            _ => pixels.extend_from_slice(row),
        }
    }
    Ok(pixels)
}

/// Read `out.len()` bytes starting at `offset` across contiguous guest backing
/// entries. Returns `None` when the span is not fully backed/mapped.
fn read_backing(
    mem: &MemoryTable,
    backing: &[(u64, u32)],
    mut offset: u64,
    out: &mut [u8],
) -> Option<()> {
    let mut done = 0;
    for &(addr, len) in backing {
        if done == out.len() {
            break;
        }
        let len = u64::from(len);
        if offset >= len {
            offset -= len;
            continue;
        }
        let within = offset;
        offset = 0;
        let available = usize::try_from(len - within).ok()?;
        let take = available.min(out.len() - done);
        let bytes = mem.read(addr.checked_add(within)?, take)?;
        out.get_mut(done..done + take)?.copy_from_slice(bytes);
        done += take;
    }
    (done == out.len()).then_some(())
}

// ---------------------------------------------------------------------------
// virtio-gpu config space
// ---------------------------------------------------------------------------

/// `struct virtio_gpu_config` (20 bytes): events_read, events_clear,
/// num_scanouts, num_capsets, reserved.
#[derive(Clone, Copy)]
pub struct GpuConfig {
    bytes: [u8; 20],
}

impl GpuConfig {
    pub fn new() -> Self {
        let mut bytes = [0u8; 20];
        bytes[8..12].copy_from_slice(&1u32.to_le_bytes()); // num_scanouts
        Self { bytes }
    }

    pub fn encode(&self) -> [u8; 20] {
        self.bytes
    }

    pub fn num_scanouts(&self) -> u32 {
        get_u32(&self.bytes, 8).unwrap_or(0)
    }

    pub fn write_at(&mut self, offset: usize, data: &[u8]) {
        for (i, byte) in data.iter().enumerate() {
            if let Some(slot) = self.bytes.get_mut(offset + i) {
                *slot = *byte;
            }
        }
    }
}

impl Default for GpuConfig {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// vhost-user backend
// ---------------------------------------------------------------------------

/// Listener side of the vhost-user protocol for a virtio-gpu device.
pub struct VhostUserBackend {
    stream: UnixStream,
    features: u64,
    protocol_features: u64,
    acked_features: u64,
    acked_protocol_features: u64,
    mem: MemoryTable,
    pub queues: Vec<SplitQueue>,
    config: GpuConfig,
    /// Shared so the owner of `serve_shared` can poll `take_present()` while
    /// the backend runs.
    pub gpu: Arc<Mutex<GpuState>>,
}

impl VhostUserBackend {
    pub fn new(stream: UnixStream, gpu: GpuState) -> Self {
        Self::with_shared_gpu(stream, Arc::new(Mutex::new(gpu)))
    }

    pub fn with_shared_gpu(stream: UnixStream, gpu: Arc<Mutex<GpuState>>) -> Self {
        Self {
            stream,
            features: VIRTIO_F_VERSION_1 | VHOST_USER_F_PROTOCOL_FEATURES,
            protocol_features: VHOST_USER_PROTOCOL_F_MQ
                | VHOST_USER_PROTOCOL_F_REPLY_ACK
                | VHOST_USER_PROTOCOL_F_CONFIG,
            acked_features: 0,
            acked_protocol_features: 0,
            mem: MemoryTable::new(),
            queues: vec![SplitQueue::new(0), SplitQueue::new(1)],
            config: GpuConfig::new(),
            gpu,
        }
    }

    /// Accept a single UML connection and serve it until it disconnects.
    pub fn serve(listener: UnixListener, gpu: GpuState) -> Result<(), String> {
        Self::serve_shared(listener, Arc::new(Mutex::new(gpu)))
    }

    /// Like `serve`, but the caller keeps a handle on the GPU state (for
    /// example to poll `GpuState::take_present` from another thread).
    pub fn serve_shared(
        listener: UnixListener,
        gpu: Arc<Mutex<GpuState>>,
    ) -> Result<(), String> {
        let (stream, _addr) = listener
            .accept()
            .map_err(|err| format!("vhost-user accept failed: {err}"))?;
        let mut backend = Self::with_shared_gpu(stream, gpu);
        backend.run()
    }

    pub fn run(&mut self) -> Result<(), String> {
        loop {
            let mut pollfds = vec![ffi::PollFd {
                fd: self.stream.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            }];
            let mut kicks: Vec<(usize, usize)> = Vec::new();
            for (queue_index, queue) in self.queues.iter().enumerate() {
                if !queue.enabled {
                    continue;
                }
                if let Some(kick) = &queue.kick {
                    pollfds.push(ffi::PollFd {
                        fd: kick.as_raw_fd(),
                        events: POLLIN,
                        revents: 0,
                    });
                    kicks.push((pollfds.len() - 1, queue_index));
                }
            }
            let n = unsafe { ffi::poll(pollfds.as_mut_ptr(), pollfds.len() as u32, -1) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(format!("vhost-user poll failed: {err}"));
            }
            let socket_events = pollfds[0].revents;
            if socket_events & (POLLIN | POLLHUP | POLLERR) != 0 {
                match recv_message(self.stream.as_raw_fd())
                    .map_err(|err| format!("vhost-user recv failed: {err}"))?
                {
                    None => return Ok(()),
                    Some(msg) => match self.handle_message(msg) {
                        Ok(Some(reply)) => {
                            send_message(
                                self.stream.as_raw_fd(),
                                reply.request,
                                VHOST_USER_VERSION | VHOST_USER_FLAGS_REPLY,
                                &reply.body,
                                &[],
                            )
                            .map_err(|err| format!("vhost-user reply failed: {err}"))?;
                        }
                        Ok(None) => {}
                        // Malformed control message: keep the connection alive.
                        Err(_) => {}
                    },
                }
            }
            for (poll_index, queue_index) in kicks {
                if pollfds[poll_index].revents & POLLIN != 0 {
                    if let Some(kick) = &self.queues[queue_index].kick {
                        consume_eventfd(kick.as_raw_fd());
                    }
                    self.process_queue(queue_index);
                }
            }
        }
    }

    /// Handle one vhost-user control message. Returns a reply when the
    /// request needs one (always for GET_*, or when NEED_REPLY is set).
    pub fn handle_message(&mut self, msg: VhostUserMsg) -> Result<Option<VhostUserReply>, String> {
        let VhostUserMsg {
            header,
            body,
            mut fds,
        } = msg;
        let request = header.request;
        let need_reply = header.needs_reply();
        let mut reply: Option<Vec<u8>> = None;

        match request {
            VHOST_USER_GET_FEATURES => {
                reply = Some(self.features.to_le_bytes().to_vec());
            }
            VHOST_USER_SET_FEATURES => {
                self.acked_features =
                    get_u64(&body, 0).ok_or("SET_FEATURES: short payload")?;
            }
            VHOST_USER_GET_PROTOCOL_FEATURES => {
                reply = Some(self.protocol_features.to_le_bytes().to_vec());
            }
            VHOST_USER_SET_PROTOCOL_FEATURES => {
                self.acked_protocol_features =
                    get_u64(&body, 0).ok_or("SET_PROTOCOL_FEATURES: short payload")?;
            }
            VHOST_USER_SET_MEM_TABLE => {
                self.mem = MemoryTable::from_vhost_user(&body, std::mem::take(&mut fds))?;
            }
            VHOST_USER_SET_VRING_NUM => {
                let index = get_u32(&body, 0).ok_or("SET_VRING_NUM: short payload")?;
                let num = get_u32(&body, 4).ok_or("SET_VRING_NUM: short payload")?;
                self.queue_mut(index)?.set_num(num);
            }
            VHOST_USER_SET_VRING_ADDR => {
                let index = get_u32(&body, 0).ok_or("SET_VRING_ADDR: short payload")?;
                let desc = get_u64(&body, 8).ok_or("SET_VRING_ADDR: short payload")?;
                let used = get_u64(&body, 16).ok_or("SET_VRING_ADDR: short payload")?;
                let avail = get_u64(&body, 24).ok_or("SET_VRING_ADDR: short payload")?;
                self.queue_mut(index)?.set_addr(desc, avail, used);
            }
            VHOST_USER_SET_VRING_BASE => {
                let index = get_u32(&body, 0).ok_or("SET_VRING_BASE: short payload")?;
                let base = get_u32(&body, 4).ok_or("SET_VRING_BASE: short payload")?;
                self.queue_mut(index)?.set_base(base);
            }
            VHOST_USER_SET_VRING_KICK => {
                let index = get_u32(&body, 0).ok_or("SET_VRING_KICK: short payload")?;
                let fd = take_fd(&mut fds)?;
                self.queue_mut(index)?.kick = Some(fd);
            }
            VHOST_USER_SET_VRING_CALL => {
                let index = get_u32(&body, 0).ok_or("SET_VRING_CALL: short payload")?;
                let fd = take_fd(&mut fds)?;
                self.queue_mut(index)?.call = Some(fd);
            }
            VHOST_USER_SET_VRING_ERR => {
                let index = get_u32(&body, 0).ok_or("SET_VRING_ERR: short payload")?;
                let fd = take_fd(&mut fds)?;
                self.queue_mut(index)?.err = Some(fd);
            }
            VHOST_USER_SET_VRING_ENABLE => {
                let index = get_u32(&body, 0).ok_or("SET_VRING_ENABLE: short payload")?;
                let enable = get_u32(&body, 4).ok_or("SET_VRING_ENABLE: short payload")?;
                self.queue_mut(index)?.enabled = enable != 0;
            }
            VHOST_USER_GET_QUEUE_NUM => {
                reply = Some((self.queues.len() as u64).to_le_bytes().to_vec());
            }
            VHOST_USER_GET_CONFIG => {
                let offset = get_u32(&body, 0).ok_or("GET_CONFIG: short payload")?;
                let size = get_u32(&body, 4).ok_or("GET_CONFIG: short payload")?;
                let config = self.config.encode();
                let start = (offset as usize).min(config.len());
                let end = start.saturating_add(size as usize).min(config.len());
                let mut out = Vec::with_capacity(8 + end - start);
                out.extend_from_slice(&offset.to_le_bytes());
                out.extend_from_slice(&size.to_le_bytes());
                out.extend_from_slice(&[0u8; 4]);
                out.extend_from_slice(&config[start..end]);
                reply = Some(out);
            }
            VHOST_USER_SET_CONFIG => {
                let offset = get_u32(&body, 0).ok_or("SET_CONFIG: short payload")?;
                self.config.write_at(offset as usize, &body[8..]);
            }
            // Owner, logging, status and unknown requests are accepted and
            // ignored; their fds are closed when `fds` drops.
            _ => {}
        }

        if need_reply && reply.is_none() {
            reply = Some(Vec::new());
        }
        Ok(reply.map(|body| VhostUserReply { request, body }))
    }

    fn queue_mut(&mut self, index: u32) -> Result<&mut SplitQueue, String> {
        self.queues
            .get_mut(index as usize)
            .ok_or_else(|| format!("invalid virtqueue index {index}"))
    }

    /// Drain the available ring of one queue, dispatching every chain.
    pub fn process_queue(&mut self, queue_index: usize) {
        loop {
            let Some(queue) = self.queues.get_mut(queue_index) else {
                return;
            };
            let Some(chain) = queue.pop(&self.mem) else {
                return;
            };
            self.dispatch_chain(queue_index, &chain);
        }
    }

    fn dispatch_chain(&mut self, queue_index: usize, chain: &Chain) {
        let mut used_len = 0u32;
        if let Some(first) = chain.descs.first().copied() {
            if !first.write {
                if let Some(header) = self.mem.read(first.addr, first.len as usize) {
                    let mut payload = Vec::new();
                    let mut writable = None;
                    for desc in &chain.descs[1..] {
                        if desc.write {
                            if writable.is_none() {
                                writable = Some(*desc);
                            }
                        } else if let Some(bytes) = self.mem.read(desc.addr, desc.len as usize) {
                            if payload.len() + bytes.len() > MAX_GPU_PAYLOAD {
                                payload.clear();
                                break;
                            }
                            payload.extend_from_slice(bytes);
                        }
                    }
                    if let Some(response_desc) = writable {
                        let response = {
                            let mut gpu = self.gpu.lock().unwrap();
                            if queue_index == 0 {
                                gpu.handle_command(header, &payload, &self.mem)
                            } else {
                                gpu.handle_cursor(header)
                            }
                        };
                        let len = response.len().min(response_desc.len as usize);
                        if len > 0 && self.mem.write(response_desc.addr, &response[..len]) {
                            used_len = len as u32;
                        }
                    }
                }
            }
        }
        if let Some(queue) = self.queues.get_mut(queue_index) {
            queue.push_used(&self.mem, chain.head, used_len);
        }
    }

    pub fn gpu(&self) -> std::sync::MutexGuard<'_, GpuState> {
        self.gpu.lock().unwrap()
    }

    pub fn gpu_mut(&self) -> std::sync::MutexGuard<'_, GpuState> {
        self.gpu.lock().unwrap()
    }

    pub fn take_present(&mut self) -> Option<PresentFrame> {
        self.gpu.lock().unwrap().take_present()
    }
}

fn take_fd(fds: &mut Vec<OwnedFd>) -> Result<OwnedFd, String> {
    if fds.is_empty() {
        Err("vhost-user message is missing an fd".to_string())
    } else {
        Ok(fds.remove(0))
    }
}

// ---------------------------------------------------------------------------
// tests (no kernel, no live UML boot)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::sync::atomic::AtomicU32;
    use std::sync::mpsc;
    use std::time::Duration;

    extern "C" {
        fn pipe2(fds: *mut c_int, flags: c_int) -> c_int;
    }

    fn temp_file(size: usize) -> std::fs::File {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "uml4t-vhost-gpu-{}-{}.mem",
            std::process::id(),
            n
        ));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        file.set_len(size as u64).unwrap();
        file
    }

    fn test_memory(size: usize) -> MemoryTable {
        test_memory_at(size, 0, 0)
    }

    fn test_memory_at(size: usize, guest_phys: u64, user_addr: u64) -> MemoryTable {
        let mut table = MemoryTable::new();
        table
            .map_region(temp_file(size).into(), guest_phys, size as u64, user_addr, 0)
            .unwrap();
        table
    }

    fn pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [0 as c_int; 2];
        assert_eq!(unsafe { pipe2(fds.as_mut_ptr(), 0) }, 0);
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    fn write_desc(
        mem: &MemoryTable,
        table: u64,
        index: u64,
        addr: u64,
        len: u32,
        flags: u16,
        next: u16,
    ) {
        let desc = table + index * 16;
        assert!(mem.write_u64(desc, addr));
        assert!(mem.write_u32(desc + 8, len));
        assert!(mem.write_u16(desc + 12, flags));
        assert!(mem.write_u16(desc + 14, next));
    }

    fn msg(request: u32, flags: u32, body: Vec<u8>) -> VhostUserMsg {
        VhostUserMsg {
            header: VhostUserHeader {
                request,
                flags,
                size: body.len() as u32,
            },
            body,
            fds: Vec::new(),
        }
    }

    fn ctrl(kind: u32) -> Vec<u8> {
        let header = CtrlHdr {
            kind,
            flags: 0,
            fence_id: 0,
            ctx_id: 0,
            ring_idx: 0,
        };
        let mut out = Vec::new();
        header.write(&mut out);
        out
    }

    fn resp_kind(resp: &[u8]) -> u32 {
        u32_at(resp, 0)
    }

    fn u32_at(buf: &[u8], off: usize) -> u32 {
        u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
    }

    fn rect_bytes(rect: Rect) -> Vec<u8> {
        let mut out = Vec::new();
        for value in [rect.x, rect.y, rect.width, rect.height] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out
    }

    // -- codec -------------------------------------------------------------

    #[test]
    fn header_round_trip() {
        let header = VhostUserHeader {
            request: VHOST_USER_SET_VRING_ADDR,
            flags: VHOST_USER_VERSION | VHOST_USER_FLAGS_NEED_REPLY,
            size: 40,
        };
        let encoded = header.encode();
        assert_eq!(encoded.len(), VHOST_USER_HEADER_SIZE);
        assert_eq!(VhostUserHeader::decode(&encoded), Some(header));
        let decoded = VhostUserHeader::decode(&encoded).unwrap();
        assert!(decoded.needs_reply());
        assert!(!decoded.is_reply());
        assert_eq!(decoded.version(), VHOST_USER_VERSION);
        assert!(VhostUserHeader::decode(&encoded[..11]).is_none());
    }

    #[test]
    fn message_round_trip_over_socketpair() {
        let (tx, rx) = UnixStream::pair().unwrap();
        let body = vec![1, 2, 3, 4, 5, 6, 7, 8];
        send_message(
            tx.as_raw_fd(),
            VHOST_USER_GET_FEATURES,
            VHOST_USER_VERSION | VHOST_USER_FLAGS_REPLY,
            &body,
            &[],
        )
        .unwrap();
        let received = recv_message(rx.as_raw_fd()).unwrap().unwrap();
        assert_eq!(received.header.request, VHOST_USER_GET_FEATURES);
        assert!(received.header.is_reply());
        assert_eq!(received.header.size as usize, body.len());
        assert_eq!(received.body, body);
        assert!(received.fds.is_empty());
        drop(tx);
        assert!(recv_message(rx.as_raw_fd()).unwrap().is_none());
    }

    #[test]
    fn replies_only_when_needed() {
        let (tx, _rx) = UnixStream::pair().unwrap();
        let mut backend = VhostUserBackend::new(tx, GpuState::new());
        let mut vring_num = Vec::new();
        vring_num.extend_from_slice(&0u32.to_le_bytes());
        vring_num.extend_from_slice(&8u32.to_le_bytes());
        assert!(backend
            .handle_message(msg(
                VHOST_USER_SET_VRING_NUM,
                VHOST_USER_VERSION,
                vring_num.clone()
            ))
            .unwrap()
            .is_none());
        let reply = backend
            .handle_message(msg(
                VHOST_USER_SET_VRING_NUM,
                VHOST_USER_VERSION | VHOST_USER_FLAGS_NEED_REPLY,
                vring_num,
            ))
            .unwrap()
            .unwrap();
        assert_eq!(reply.request, VHOST_USER_SET_VRING_NUM);
        assert!(reply.body.is_empty());

        let reply = backend
            .handle_message(msg(
                VHOST_USER_GET_PROTOCOL_FEATURES,
                VHOST_USER_VERSION,
                Vec::new(),
            ))
            .unwrap()
            .unwrap();
        let protocol = u64::from_le_bytes(reply.body[..8].try_into().unwrap());
        assert_ne!(protocol & VHOST_USER_PROTOCOL_F_REPLY_ACK, 0);
        assert_ne!(protocol & VHOST_USER_PROTOCOL_F_MQ, 0);
        assert_ne!(protocol & VHOST_USER_PROTOCOL_F_CONFIG, 0);

        let mut config_req = Vec::new();
        config_req.extend_from_slice(&0u32.to_le_bytes());
        config_req.extend_from_slice(&20u32.to_le_bytes());
        let reply = backend
            .handle_message(msg(VHOST_USER_GET_CONFIG, VHOST_USER_VERSION, config_req))
            .unwrap()
            .unwrap();
        assert_eq!(u32_at(&reply.body, 20), 1); // num_scanouts
    }

    // -- fd receipt / guest memory -----------------------------------------

    #[test]
    fn set_mem_table_receives_fd() {
        let (tx, rx) = UnixStream::pair().unwrap();
        let mut file = temp_file(0x1000);
        file.write_all(b"guest-written").unwrap();
        let fd: OwnedFd = file.try_clone().unwrap().into();

        let mut body = Vec::new();
        body.extend_from_slice(&1u32.to_le_bytes()); // nregions
        body.extend_from_slice(&0u32.to_le_bytes()); // padding
        body.extend_from_slice(&0u64.to_le_bytes()); // guest_phys
        body.extend_from_slice(&0x1000u64.to_le_bytes()); // size
        body.extend_from_slice(&0u64.to_le_bytes()); // user_addr
        body.extend_from_slice(&0u64.to_le_bytes()); // mmap_offset
        send_message(
            tx.as_raw_fd(),
            VHOST_USER_SET_MEM_TABLE,
            VHOST_USER_VERSION,
            &body,
            &[fd.as_raw_fd()],
        )
        .unwrap();

        let received = recv_message(rx.as_raw_fd()).unwrap().unwrap();
        assert_eq!(received.header.request, VHOST_USER_SET_MEM_TABLE);
        assert_eq!(received.fds.len(), 1);
        let table = MemoryTable::from_vhost_user(&received.body, received.fds).unwrap();
        assert_eq!(table.read(0, 13), Some(&b"guest-written"[..]));
        assert!(table.read(0x1000, 1).is_none());
    }

    #[test]
    fn memory_resolves_user_and_guest_addresses() {
        let mem = test_memory_at(0x1000, 0x1000, 0x4000_0000);
        assert!(mem.write(0x4000_0100, b"user"));
        assert_eq!(mem.read(0x4000_0100, 4), Some(&b"user"[..]));
        assert_eq!(mem.read(0x1100, 4), Some(&b"user"[..]));
        assert!(mem.read(0x4000_1000, 4).is_none());
        assert!(mem.read(0x100, 4).is_none());
        assert!(!mem.write(0x4000_0fff, &[0u8; 2]));
        assert!(mem.contains(0x4000_0ffe, 2));
        assert!(!mem.contains(0x4000_0fff, 2));
    }

    // -- virtqueue ---------------------------------------------------------

    #[test]
    fn virtqueue_pops_descriptor_chain() {
        let mem = test_memory(0x10000);
        let mut queue = SplitQueue::new(0);
        queue.set_num(8);
        queue.set_addr(0x1000, 0x2000, 0x3000);
        queue.set_base(0);
        write_desc(&mem, 0x1000, 0, 0x4000, 24, VRING_DESC_F_NEXT, 1);
        write_desc(&mem, 0x1000, 1, 0x5000, 100, VRING_DESC_F_WRITE, 0);
        assert!(mem.write_u16(0x2000, 0));
        assert!(mem.write_u16(0x2002, 1));
        assert!(mem.write_u16(0x2004, 0));

        let chain = queue.pop(&mem).unwrap();
        assert_eq!(chain.head, 0);
        assert_eq!(chain.descs.len(), 2);
        assert_eq!(
            chain.descs[0],
            ChainDesc {
                addr: 0x4000,
                len: 24,
                write: false
            }
        );
        assert!(chain.descs[1].write);
        assert!(queue.pop(&mem).is_none());
    }

    #[test]
    fn virtqueue_push_used_signals_call_fd() {
        let mem = test_memory(0x10000);
        let (read_end, write_end) = pipe();
        let mut queue = SplitQueue::new(0);
        queue.set_num(8);
        queue.set_addr(0x1000, 0x2000, 0x3000);
        queue.call = Some(write_end);
        assert!(queue.push_used(&mem, 3, 42));
        assert_eq!(mem.read_u16(0x3002), Some(1));
        assert_eq!(mem.read_u32(0x3004), Some(3));
        assert_eq!(mem.read_u32(0x3008), Some(42));

        let mut buf = [0u8; 8];
        let n = unsafe {
            ffi::read(
                read_end.as_raw_fd(),
                buf.as_mut_ptr() as *mut c_void,
                buf.len(),
            )
        };
        assert_eq!(n, 8);
        assert_eq!(u64::from_ne_bytes(buf), 1);
    }

    #[test]
    fn virtqueue_rejects_bad_descriptors_without_panicking() {
        let mut mem = test_memory(0x10000);
        // Second region whose guest-physical range ends at u64::MAX, so a
        // descriptor chain can walk its base past the address space.
        mem.map_region(
            temp_file(0x1000).into(),
            u64::MAX - 0x100,
            0x1000,
            u64::MAX - 0x100,
            0,
        )
        .unwrap();
        let mut queue = SplitQueue::new(0);
        queue.set_num(8);
        queue.set_addr(0x1000, 0x2000, 0x3000);
        assert!(mem.write_u16(0x2002, 2));
        assert!(mem.write_u16(0x2004, 0));
        assert!(mem.write_u16(0x2006, 1));

        // Descriptor 0 points outside guest RAM.
        write_desc(&mem, 0x1000, 0, 0x2_0000, 24, 0, 0);
        let chain = queue.pop(&mem).unwrap();
        assert_eq!(chain.head, 0);
        assert!(chain.descs.is_empty());

        // Descriptor 1 links to itself: bounded by the queue size.
        write_desc(&mem, 0x1000, 1, 0x4000, 8, VRING_DESC_F_NEXT, 1);
        let chain = queue.pop(&mem).unwrap();
        assert_eq!(chain.head, 1);
        assert_eq!(chain.descs.len(), 8);

        // Descriptor-table base near u64::MAX: following `next` overflows the
        // address space instead of panicking.
        assert!(mem.write_u16(0x2002, 3));
        assert!(mem.write_u16(0x2008, 0));
        queue.set_addr(u64::MAX - 0x20, 0x2000, 0x3000);
        write_desc(&mem, u64::MAX - 0x20, 0, 0x4000, 24, VRING_DESC_F_NEXT, 3);
        let chain = queue.pop(&mem).unwrap();
        assert_eq!(chain.head, 0);
        assert!(chain.descs.is_empty());
    }

    // -- virtio-gpu 2D -----------------------------------------------------

    #[test]
    fn gpu_display_info_reports_640x480_scanout() {
        let mem = test_memory(0x1000);
        let mut gpu = GpuState::new();
        let resp = gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_GET_DISPLAY_INFO), &[], &mem);
        assert_eq!(resp.len(), 1024);
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_OK_DISPLAY_INFO);
        assert_eq!(u32_at(&resp, 24), 0); // x
        assert_eq!(u32_at(&resp, 32), 640); // width
        assert_eq!(u32_at(&resp, 36), 480); // height
        assert_eq!(u32_at(&resp, 40), 1); // enabled
    }

    #[test]
    fn gpu_2d_resource_lifecycle() {
        let mem = test_memory(0x10000);
        let pattern: Vec<u8> = (0..32).collect();
        assert!(mem.write(0x8000, &pattern));
        let mut gpu = GpuState::new();

        // RESOURCE_CREATE_2D 4x2 R8G8B8A8
        let mut payload = Vec::new();
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(&VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM.to_le_bytes());
        payload.extend_from_slice(&4u32.to_le_bytes());
        payload.extend_from_slice(&2u32.to_le_bytes());
        let resp = gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D), &payload, &mem);
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_OK_NODATA);
        assert_eq!(gpu.resource(1).unwrap().buffer.len(), 32);

        // RESOURCE_ATTACH_BACKING
        let mut payload = Vec::new();
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(&0x8000u64.to_le_bytes());
        payload.extend_from_slice(&32u32.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        let resp =
            gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING), &payload, &mem);
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_OK_NODATA);
        assert_eq!(gpu.resource(1).unwrap().backing, vec![(0x8000, 32)]);

        // TRANSFER_TO_HOST_2D
        let mut payload = rect_bytes(Rect {
            x: 0,
            y: 0,
            width: 4,
            height: 2,
        });
        payload.extend_from_slice(&0u64.to_le_bytes());
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        let resp =
            gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D), &payload, &mem);
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_OK_NODATA);
        assert_eq!(gpu.resource(1).unwrap().buffer, pattern);

        // SET_SCANOUT
        let mut payload = rect_bytes(Rect {
            x: 0,
            y: 0,
            width: 4,
            height: 2,
        });
        payload.extend_from_slice(&0u32.to_le_bytes());
        payload.extend_from_slice(&1u32.to_le_bytes());
        let resp = gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_SET_SCANOUT), &payload, &mem);
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_OK_NODATA);
        assert_eq!(
            gpu.scanout(),
            Some(Scanout {
                resource_id: 1,
                rect: Rect {
                    x: 0,
                    y: 0,
                    width: 4,
                    height: 2
                }
            })
        );

        // RESOURCE_FLUSH of the 2x2 sub-rect at (1, 0)
        let mut payload = rect_bytes(Rect {
            x: 1,
            y: 0,
            width: 2,
            height: 2,
        });
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        let resp = gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_RESOURCE_FLUSH), &payload, &mem);
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_OK_NODATA);
        let frame = gpu.take_present().unwrap();
        assert_eq!(
            frame.rect,
            Rect {
                x: 1,
                y: 0,
                width: 2,
                height: 2
            }
        );
        let mut expected = Vec::new();
        expected.extend_from_slice(&pattern[4..12]);
        expected.extend_from_slice(&pattern[20..28]);
        assert_eq!(frame.pixels, expected);

        // RESOURCE_UNREF clears the scanout
        let mut payload = Vec::new();
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        let resp = gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_RESOURCE_UNREF), &payload, &mem);
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_OK_NODATA);
        assert!(gpu.resource(1).is_none());
        assert!(gpu.scanout().is_none());
    }

    /// The pre-optimization per-pixel conversion, kept as the reference for
    /// the row-wise [`convert_rect`].
    fn reference_convert(format: u32, buffer: &[u8], width: u32, rect: Rect) -> Vec<u8> {
        let mut pixels = Vec::new();
        for y in 0..rect.height {
            for x in 0..rect.width {
                let off = ((u64::from(rect.y + y) * u64::from(width)
                    + u64::from(rect.x + x))
                    * 4) as usize;
                let px = &buffer[off..off + 4];
                let rgba = to_rgba(format, [px[0], px[1], px[2], px[3]]);
                pixels.extend_from_slice(&rgba);
            }
        }
        pixels
    }

    #[test]
    fn flush_conversion_matches_reference_for_every_format() {
        let formats = [
            VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM,
            VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM,
            VIRTIO_GPU_FORMAT_A8R8G8B8_UNORM,
            VIRTIO_GPU_FORMAT_X8R8G8B8_UNORM,
            VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM,
            VIRTIO_GPU_FORMAT_X8B8G8R8_UNORM,
            VIRTIO_GPU_FORMAT_B8G8R8A8_SRGB,
            VIRTIO_GPU_FORMAT_R8G8B8A8_SRGB,
        ];
        let (width, height) = (7u32, 5u32);
        let buffer: Vec<u8> = (0..width as usize * height as usize * 4)
            .map(|i| (i * 37 + 11) as u8)
            .collect();
        for format in formats {
            for rect in [
                Rect { x: 0, y: 0, width: 3, height: 2 },
                Rect { x: 1, y: 1, width: 4, height: 3 },
                Rect { x: 2, y: 0, width: 5, height: 5 },
                Rect { x: 0, y: 4, width: 7, height: 1 },
                Rect { x: 6, y: 2, width: 1, height: 3 },
            ] {
                assert_eq!(
                    convert_rect(format, &buffer, width, rect).unwrap(),
                    reference_convert(format, &buffer, width, rect),
                    "format {format} rect {rect:?}"
                );
            }
        }
        // A source row that is not fully present is rejected like before.
        let short = &buffer[..buffer.len() - 1];
        assert_eq!(
            convert_rect(
                formats[0],
                short,
                width,
                Rect { x: 0, y: 4, width: 7, height: 1 }
            ),
            Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)
        );
    }

    #[test]
    fn gpu_unknown_command_sets_error_flag() {
        let mem = test_memory(0x1000);
        let mut gpu = GpuState::new();
        let resp = gpu.handle_command(&ctrl(0x0400), &[], &mem);
        assert_eq!(resp_kind(&resp), 0x0500);
        assert_ne!(u32_at(&resp, 4) & VIRTIO_GPU_FLAG_ERR_UNSPEC, 0);
    }

    #[test]
    fn gpu_rejects_malformed_input_without_panicking() {
        let mem = test_memory(0x2000);
        let mut gpu = GpuState::new();
        let mut payload = Vec::new();
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(&VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM.to_le_bytes());
        payload.extend_from_slice(&2u32.to_le_bytes());
        payload.extend_from_slice(&2u32.to_le_bytes());
        assert_eq!(
            resp_kind(&gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D), &payload, &mem)),
            VIRTIO_GPU_RESP_OK_NODATA
        );

        // nr_entries promises four entries but the payload has one.
        let mut payload = Vec::new();
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(&4u32.to_le_bytes());
        payload.extend_from_slice(&0x100u64.to_le_bytes());
        payload.extend_from_slice(&16u32.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            resp_kind(
                &gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING), &payload, &mem)
            ),
            VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER
        );

        // Entry outside the mapped region.
        let mut payload = Vec::new();
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(&0x8000u64.to_le_bytes());
        payload.extend_from_slice(&16u32.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            resp_kind(
                &gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING), &payload, &mem)
            ),
            VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER
        );

        // Transfer without backing fails cleanly.
        let mut payload = rect_bytes(Rect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        });
        payload.extend_from_slice(&0u64.to_le_bytes());
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            resp_kind(
                &gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D), &payload, &mem)
            ),
            VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER
        );

        // Unknown resource.
        let mut payload = Vec::new();
        payload.extend_from_slice(&99u32.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            resp_kind(&gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_RESOURCE_UNREF), &payload, &mem)),
            VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID
        );
    }

    // -- virtio-gpu 3D (mock renderer) -------------------------------------

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum MockCall {
        CapsetInfo(u32),
        Capset(u32),
        CtxCreate(u32, String, u32),
        CtxDestroy(u32),
        ResourceCreate([u32; 12]),
        ResourceUnref(u32),
        Submit(u32, Vec<u8>),
    }

    struct MockState {
        calls: Vec<MockCall>,
        next_ctx: u32,
        capsets: Vec<(CapsetInfo, Vec<u8>)>,
        fail_next: Option<i32>,
    }

    #[derive(Clone)]
    struct MockRenderer {
        state: Arc<Mutex<MockState>>,
    }

    impl MockRenderer {
        fn new() -> Self {
            Self {
                state: Arc::new(Mutex::new(MockState {
                    calls: Vec::new(),
                    next_ctx: 1,
                    capsets: vec![(
                        CapsetInfo {
                            capset_id: VIRTIO_GPU_CAPSET_VIRGL2,
                            version: 2,
                            size: 8,
                        },
                        vec![0x11; 8],
                    )],
                    fail_next: None,
                })),
            }
        }

        fn calls(&self) -> Vec<MockCall> {
            self.state.lock().unwrap().calls.clone()
        }

        fn fail_next(&self, code: i32) {
            self.state.lock().unwrap().fail_next = Some(code);
        }
    }

    impl Renderer3D for MockRenderer {
        fn capset_info(&self, capset_id: u32) -> Option<CapsetInfo> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(MockCall::CapsetInfo(capset_id));
            state
                .capsets
                .iter()
                .find(|(info, _)| info.capset_id == capset_id)
                .map(|(info, _)| *info)
        }

        fn capset(&self, capset_id: u32) -> Option<Vec<u8>> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(MockCall::Capset(capset_id));
            state
                .capsets
                .iter()
                .find(|(info, _)| info.capset_id == capset_id)
                .map(|(_, data)| data.clone())
        }

        fn ctx_create(&mut self, capset_id: u32, debug_name: &str) -> Result<u32, i32> {
            let mut state = self.state.lock().unwrap();
            if let Some(code) = state.fail_next.take() {
                return Err(code);
            }
            let ctx_id = state.next_ctx;
            state.next_ctx += 1;
            state
                .calls
                .push(MockCall::CtxCreate(capset_id, debug_name.to_string(), ctx_id));
            Ok(ctx_id)
        }

        fn ctx_destroy(&mut self, ctx_id: u32) -> Result<(), i32> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(MockCall::CtxDestroy(ctx_id));
            Ok(())
        }

        fn resource_create(
            &mut self,
            res_id: u32,
            target: u32,
            format: u32,
            bind: u32,
            width: u32,
            height: u32,
            depth: u32,
            array_size: u32,
            last_level: u32,
            nr_samples: u32,
            flags: u32,
            blob_mem: u32,
        ) -> Result<(), i32> {
            self.state.lock().unwrap().calls.push(MockCall::ResourceCreate([
                res_id, target, format, bind, width, height, depth, array_size, last_level,
                nr_samples, flags, blob_mem,
            ]));
            Ok(())
        }

        fn resource_unref(&mut self, res_id: u32) {
            self.state
                .lock()
                .unwrap()
                .calls
                .push(MockCall::ResourceUnref(res_id));
        }

        fn submit(&mut self, ctx_id: u32, buf: &[u8]) -> Result<(), i32> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(MockCall::Submit(ctx_id, buf.to_vec()));
            match state.fail_next.take() {
                Some(code) => Err(code),
                None => Ok(()),
            }
        }
    }

    fn ctrl_ctx(kind: u32, ctx_id: u32) -> Vec<u8> {
        let header = CtrlHdr {
            kind,
            flags: 0,
            fence_id: 0,
            ctx_id,
            ring_idx: 0,
        };
        let mut out = Vec::new();
        header.write(&mut out);
        out
    }

    fn capset_query(capset_id: u32, module: u32) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&capset_id.to_le_bytes());
        payload.extend_from_slice(&module.to_le_bytes());
        payload
    }

    #[test]
    fn gpu_3d_capset_queries() {
        let mem = test_memory(0x1000);
        let mock = MockRenderer::new();
        let mut gpu = GpuState::with_renderer(Box::new(mock.clone()));

        let resp = gpu.handle_command(
            &ctrl(VIRTIO_GPU_CMD_GET_CAPSET_INFO),
            &capset_query(VIRTIO_GPU_CAPSET_VIRGL2, 0),
            &mem,
        );
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_OK_CAPSET_INFO);
        assert_eq!(u32_at(&resp, 24), VIRTIO_GPU_CAPSET_VIRGL2);
        assert_eq!(u32_at(&resp, 28), 2); // max version
        assert_eq!(u32_at(&resp, 32), 8); // max size
        assert_eq!(u32_at(&resp, 36), 0); // padding

        let resp = gpu.handle_command(
            &ctrl(VIRTIO_GPU_CMD_GET_CAPSET),
            &capset_query(VIRTIO_GPU_CAPSET_VIRGL2, 2),
            &mem,
        );
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_OK_CAPSET);
        assert_eq!(u32_at(&resp, 24), VIRTIO_GPU_CAPSET_VIRGL2);
        assert_eq!(u32_at(&resp, 28), 2); // version
        assert_eq!(u32_at(&resp, 32), 8); // size
        assert_eq!(u32_at(&resp, 36), 0); // padding
        assert_eq!(&resp[40..48], &[0x11; 8]);

        // Version above the renderer maximum is rejected.
        let resp = gpu.handle_command(
            &ctrl(VIRTIO_GPU_CMD_GET_CAPSET),
            &capset_query(VIRTIO_GPU_CAPSET_VIRGL2, 3),
            &mem,
        );
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        assert_ne!(u32_at(&resp, 4) & VIRTIO_GPU_FLAG_ERR_UNSPEC, 0);
    }

    #[test]
    fn gpu_3d_capset_queries_without_renderer() {
        let mem = test_memory(0x1000);
        let mut gpu = GpuState::new();
        for kind in [VIRTIO_GPU_CMD_GET_CAPSET_INFO, VIRTIO_GPU_CMD_GET_CAPSET] {
            let resp = gpu.handle_command(
                &ctrl(kind),
                &capset_query(VIRTIO_GPU_CAPSET_VIRGL2, 0),
                &mem,
            );
            assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_ERR_UNSPEC);
            assert_ne!(u32_at(&resp, 4) & VIRTIO_GPU_FLAG_ERR_UNSPEC, 0);
        }
    }

    #[test]
    fn gpu_3d_context_lifecycle() {
        let mem = test_memory(0x1000);
        let mock = MockRenderer::new();
        let mut gpu = GpuState::with_renderer(Box::new(mock.clone()));

        // CTX_CREATE with debug name "gl".
        let mut payload = Vec::new();
        payload.extend_from_slice(&2u32.to_le_bytes()); // nlen
        payload.extend_from_slice(&0u32.to_le_bytes()); // context_init
        payload.extend_from_slice(b"gl");
        let resp = gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_CTX_CREATE), &payload, &mem);
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_OK_NODATA);
        assert_eq!(u32_at(&resp, 24), 1); // ctx id
        assert_eq!(u32_at(&resp, 28), 0); // padding

        // CTX_RESOURCE_CREATE for a 16x16 RGBA texture in ctx 1.
        let mut payload = Vec::new();
        for value in [
            7u32,
            2,
            VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM,
            4,
            16,
            16,
            1,
            1,
            0,
            0,
            0,
        ] {
            payload.extend_from_slice(&value.to_le_bytes());
        }
        payload.extend_from_slice(&1u32.to_le_bytes()); // ctx_id
        payload.extend_from_slice(&0u32.to_le_bytes()); // padding
        let resp = gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_CTX_RESOURCE_CREATE), &payload, &mem);
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_OK_NODATA);

        // CTX_SUBMIT / SUBMIT_3D / CMD_SUBMIT_3D share the submit path.
        let mut payload = Vec::new();
        payload.extend_from_slice(&4u32.to_le_bytes());
        payload.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        for kind in [
            VIRTIO_GPU_CMD_CTX_SUBMIT,
            VIRTIO_GPU_CMD_SUBMIT_3D,
            VIRTIO_GPU_CMD_CMD_SUBMIT_3D,
        ] {
            let resp = gpu.handle_command(&ctrl_ctx(kind, 1), &payload, &mem);
            assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_OK_NODATA);
            assert_eq!(gpu.inflight_submits(), 0);
        }

        // CTX_RESOURCE_UNREF takes the context from the header.
        let mut payload = Vec::new();
        payload.extend_from_slice(&7u32.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        let resp =
            gpu.handle_command(&ctrl_ctx(VIRTIO_GPU_CMD_CTX_RESOURCE_UNREF, 1), &payload, &mem);
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_OK_NODATA);

        // CTX_DESTROY.
        let mut payload = Vec::new();
        payload.extend_from_slice(&1u32.to_le_bytes());
        let resp = gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_CTX_DESTROY), &payload, &mem);
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_OK_NODATA);

        assert_eq!(
            mock.calls(),
            vec![
                MockCall::CtxCreate(VIRTIO_GPU_CAPSET_VIRGL2, "gl".to_string(), 1),
                MockCall::ResourceCreate([
                    7,
                    2,
                    VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM,
                    4,
                    16,
                    16,
                    1,
                    1,
                    0,
                    0,
                    0,
                    0
                ]),
                MockCall::Submit(1, vec![0xde, 0xad, 0xbe, 0xef]),
                MockCall::Submit(1, vec![0xde, 0xad, 0xbe, 0xef]),
                MockCall::Submit(1, vec![0xde, 0xad, 0xbe, 0xef]),
                MockCall::ResourceUnref(7),
                MockCall::CtxDestroy(1),
            ]
        );
    }

    #[test]
    fn gpu_3d_rejects_bad_input_without_panicking() {
        let mem = test_memory(0x1000);
        let mock = MockRenderer::new();
        let mut gpu = GpuState::with_renderer(Box::new(mock.clone()));

        // `size` promises more commands than the payload carries.
        let mut payload = Vec::new();
        payload.extend_from_slice(&64u32.to_le_bytes());
        payload.extend_from_slice(&[0u8; 4]);
        let resp = gpu.handle_command(&ctrl_ctx(VIRTIO_GPU_CMD_CTX_SUBMIT, 1), &payload, &mem);
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        assert_ne!(u32_at(&resp, 4) & VIRTIO_GPU_FLAG_ERR_UNSPEC, 0);

        // Truncated debug name.
        let mut payload = Vec::new();
        payload.extend_from_slice(&16u32.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        payload.extend_from_slice(b"short");
        let resp = gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_CTX_CREATE), &payload, &mem);
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        assert_ne!(u32_at(&resp, 4) & VIRTIO_GPU_FLAG_ERR_UNSPEC, 0);

        // Absurd nlen must not overflow.
        let mut payload = Vec::new();
        payload.extend_from_slice(&u32::MAX.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        let resp = gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_CTX_CREATE), &payload, &mem);
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);

        // Unknown context id for submit / destroy / resource create.
        let mut payload = Vec::new();
        payload.extend_from_slice(&0u32.to_le_bytes());
        let resp = gpu.handle_command(&ctrl_ctx(VIRTIO_GPU_CMD_CTX_SUBMIT, 9), &payload, &mem);
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID);
        let resp = gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_CTX_DESTROY), &payload, &mem);
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID);
        let mut payload = Vec::new();
        payload.extend_from_slice(&[0u8; 44]);
        payload.extend_from_slice(&9u32.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        let resp = gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_CTX_RESOURCE_CREATE), &payload, &mem);
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID);
        assert!(mock.calls().is_empty());

        // A renderer ENOMEM becomes the OOM reply type and flag.
        let mut payload = Vec::new();
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        payload.extend_from_slice(b"x");
        let resp = gpu.handle_command(&ctrl(VIRTIO_GPU_CMD_CTX_CREATE), &payload, &mem);
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_OK_NODATA);
        mock.fail_next(ENOMEM);
        let mut payload = Vec::new();
        payload.extend_from_slice(&0u32.to_le_bytes());
        let resp = gpu.handle_command(&ctrl_ctx(VIRTIO_GPU_CMD_SUBMIT_3D, 1), &payload, &mem);
        assert_eq!(resp_kind(&resp), VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY);
        assert_ne!(
            u32_at(&resp, 4) & VIRTIO_GPU_FLAG_ERR_OUT_OF_MEMORY,
            0
        );
        assert_eq!(gpu.inflight_submits(), 0);
    }

    // -- backend end-to-end (no kernel) ------------------------------------

    #[test]
    fn backend_processes_control_chain() {
        let (tx, _rx) = UnixStream::pair().unwrap();
        let mut backend = VhostUserBackend::new(tx, GpuState::new());
        backend.mem = test_memory(0x10000);

        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&8u32.to_le_bytes());
        backend
            .handle_message(msg(VHOST_USER_SET_VRING_NUM, VHOST_USER_VERSION, body))
            .unwrap();

        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_le_bytes()); // index
        body.extend_from_slice(&0u32.to_le_bytes()); // flags
        body.extend_from_slice(&0x1000u64.to_le_bytes()); // desc
        body.extend_from_slice(&0x3000u64.to_le_bytes()); // used
        body.extend_from_slice(&0x2000u64.to_le_bytes()); // avail
        body.extend_from_slice(&0u64.to_le_bytes()); // log
        backend
            .handle_message(msg(VHOST_USER_SET_VRING_ADDR, VHOST_USER_VERSION, body))
            .unwrap();

        // header descriptor -> writable response descriptor
        write_desc(&backend.mem, 0x1000, 0, 0x4000, 24, VRING_DESC_F_NEXT, 1);
        write_desc(&backend.mem, 0x1000, 1, 0x6000, 1024, VRING_DESC_F_WRITE, 0);
        assert!(backend
            .mem
            .write(0x4000, &ctrl(VIRTIO_GPU_CMD_GET_DISPLAY_INFO)));
        assert!(backend.mem.write_u16(0x2000, 0));
        assert!(backend.mem.write_u16(0x2002, 1));
        assert!(backend.mem.write_u16(0x2004, 0));

        backend.process_queue(0);
        assert_eq!(
            backend.mem.read_u32(0x6000),
            Some(VIRTIO_GPU_RESP_OK_DISPLAY_INFO)
        );
        assert_eq!(backend.mem.read_u32(0x6020), Some(640));
        assert_eq!(backend.mem.read_u16(0x3002), Some(1));
        assert_eq!(backend.mem.read_u32(0x3004), Some(0));
        assert_eq!(backend.mem.read_u32(0x3008), Some(1024));

        // Second chain: descriptor address outside guest RAM.
        write_desc(&backend.mem, 0x1000, 2, 0x2_0000, 24, 0, 0);
        assert!(backend.mem.write_u16(0x2002, 2));
        assert!(backend.mem.write_u16(0x2006, 2));
        backend.process_queue(0);
        assert_eq!(backend.mem.read_u16(0x3002), Some(2));
        assert_eq!(backend.mem.read_u32(0x300c), Some(2));
        assert_eq!(backend.mem.read_u32(0x3010), Some(0));
    }

    #[test]
    fn serve_handshake_and_disconnect() {
        let path = std::env::temp_dir().join(format!(
            "uml4t-vhost-gpu-{}-serve.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            done_tx
                .send(VhostUserBackend::serve(listener, GpuState::new()))
                .unwrap();
        });

        let client = UnixStream::connect(&path).unwrap();
        send_message(
            client.as_raw_fd(),
            VHOST_USER_GET_FEATURES,
            VHOST_USER_VERSION | VHOST_USER_FLAGS_NEED_REPLY,
            &[],
            &[],
        )
        .unwrap();
        let reply = recv_message(client.as_raw_fd()).unwrap().unwrap();
        assert_eq!(reply.header.request, VHOST_USER_GET_FEATURES);
        assert!(reply.header.is_reply());
        let features = u64::from_le_bytes(reply.body[..8].try_into().unwrap());
        assert_ne!(features & VIRTIO_F_VERSION_1, 0);
        assert_ne!(features & VHOST_USER_F_PROTOCOL_FEATURES, 0);

        drop(client);
        let result = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("serve did not stop");
        assert!(result.is_ok(), "{result:?}");
        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }
}
