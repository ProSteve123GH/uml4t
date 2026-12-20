//! virtio-input backend for the UML display viewer.
//!
//! UML's `virtio_uml` transport is a vhost-user client: the kernel parameter
//! `virtio_uml.device=<socket>:<virtio_id>` makes the guest connect to our
//! socket, and the virtio-input device id is 18. This module is the server
//! side: a vhost-user control plane (config space + two queues) plus the
//! evdev event encoding.
//!
//! Device model: ONE virtio-input device that reports both keyboard keys and
//! relative pointer motion, with the three mouse buttons and the wheel. The
//! guest therefore gets a single evdev node with `EV_KEY`, `EV_REL` and
//! `EV_SYN` capabilities instead of separate keyboard and mouse devices.
//! Splitting into two devices would need two config spaces and two sockets for
//! no behavioural gain here, and a combined device is exactly what an
//! all-in-one "virtual input" HID is expected to look like to libinput.
//!
//! Layout (little-endian throughout):
//! - config space: `struct virtio_input_config`, 136 bytes: `select` u8,
//!   `subsel` u8, `size` u8, reserved[5], union[128] (string / bitmap / range).
//! - event queue (0): driver-owned buffers filled with
//!   `struct virtio_input_event { le16 type; le16 code; le32 value; }`
//!   (8 bytes) and completed with `push_used`.
//! - status queue (1): driver descriptors that are read and discarded.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};

use crate::vhost_gpu::{
    recv_message, send_message, MemoryTable, SplitQueue, VhostUserMsg, VhostUserReply,
    VHOST_USER_F_PROTOCOL_FEATURES, VHOST_USER_FLAGS_REPLY, VHOST_USER_GET_CONFIG,
    VHOST_USER_GET_FEATURES, VHOST_USER_GET_PROTOCOL_FEATURES, VHOST_USER_GET_QUEUE_NUM,
    VHOST_USER_PROTOCOL_F_CONFIG, VHOST_USER_PROTOCOL_F_REPLY_ACK, VHOST_USER_SET_CONFIG,
    VHOST_USER_SET_FEATURES, VHOST_USER_SET_MEM_TABLE, VHOST_USER_SET_PROTOCOL_FEATURES,
    VHOST_USER_SET_VRING_ADDR, VHOST_USER_SET_VRING_BASE, VHOST_USER_SET_VRING_CALL,
    VHOST_USER_SET_VRING_ENABLE, VHOST_USER_SET_VRING_ERR, VHOST_USER_SET_VRING_KICK,
    VHOST_USER_SET_VRING_NUM, VHOST_USER_VERSION, VIRTIO_F_VERSION_1,
};

// ---------------------------------------------------------------------------
// ffi (only what vhost_gpu does not expose)
// ---------------------------------------------------------------------------

mod ffi {
    use std::ffi::c_void;

    #[repr(C)]
    pub struct PollFd {
        pub fd: i32,
        pub events: i16,
        pub revents: i16,
    }

    // ppoll rather than poll: other modules already declare poll with their
    // own fd types, and clashing extern declarations are warned about.
    extern "C" {
        pub fn ppoll(
            fds: *mut PollFd,
            nfds: usize,
            timeout: *const TimeSpec,
            sigmask: *const c_void,
        ) -> i32;
        pub fn read(fd: i32, buf: *mut c_void, count: usize) -> isize;
        pub fn write(fd: i32, buf: *const c_void, count: usize) -> isize;
        pub fn pipe2(fds: *mut i32, flags: i32) -> i32;
    }

    #[repr(C)]
    pub struct TimeSpec {
        pub tv_sec: i64,
        pub tv_nsec: i64,
    }
}

const POLLIN: i16 = 0x001;
const POLLERR: i16 = 0x008;
const POLLHUP: i16 = 0x010;

// ---------------------------------------------------------------------------
// evdev constants
// ---------------------------------------------------------------------------

pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;

pub const SYN_REPORT: u16 = 0x00;
pub const REL_X: u16 = 0x00;
pub const REL_Y: u16 = 0x01;
pub const REL_WHEEL: u16 = 0x08;

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;

/// `struct virtio_input_event` (8 bytes): `le16 type; le16 code; le32 value`.
/// This is the virtio transport format, NOT the 24-byte evdev
/// `struct input_event` (which adds a timestamp and is a userspace ABI).
pub const INPUT_EVENT_SIZE: usize = 8;

/// One Linux input event, encoded little-endian for the guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputEvent {
    pub ev_type: u16,
    pub code: u16,
    pub value: u32,
}

impl InputEvent {
    pub fn encode(self) -> [u8; INPUT_EVENT_SIZE] {
        let mut out = [0u8; INPUT_EVENT_SIZE];
        out[0..2].copy_from_slice(&self.ev_type.to_le_bytes());
        out[2..4].copy_from_slice(&self.code.to_le_bytes());
        out[4..8].copy_from_slice(&self.value.to_le_bytes());
        out
    }
}

// ---------------------------------------------------------------------------
// virtio-input config space
// ---------------------------------------------------------------------------

pub const VIRTIO_INPUT_CFG_UNSET: u8 = 0x00;
pub const VIRTIO_INPUT_CFG_ID_NAME: u8 = 0x01;
pub const VIRTIO_INPUT_CFG_ID_SERIAL: u8 = 0x02;
pub const VIRTIO_INPUT_CFG_ID_DEVIDS: u8 = 0x03;
pub const VIRTIO_INPUT_CFG_PROP_BITS: u8 = 0x10;
pub const VIRTIO_INPUT_CFG_EV_BITS: u8 = 0x11;
pub const VIRTIO_INPUT_CFG_ABS_INFO: u8 = 0x12;

/// `sizeof(struct virtio_input_config)`.
pub const VIRTIO_INPUT_CFG_SIZE: usize = 136;
const CFG_UNION: usize = 8;
const CFG_UNION_LEN: usize = 128;

/// `INPUT_PROP_POINTER` from `linux/input-event-codes.h`.
pub const INPUT_PROP_POINTER: u8 = 0x00;

/// `ID_NAME` of the single combined device.
pub const DEVICE_NAME: &[u8] = b"UML4T virtual input";

/// `BUS_VIRTUAL` from `linux/input.h`.
const BUS_VIRTUAL: u16 = 0x06;
const VIRTIO_VENDOR: u16 = 0x1af4;
const DEVICE_PRODUCT: u16 = 0x0001;
const DEVICE_VERSION: u16 = 0x0001;

/// `EV_BITS` subsel that carries the `BTN_*` codes.
const KEY_PAGE_BUTTONS: u8 = 0x11;

/// Guest-visible virtio-input config space.
///
/// The driver programs `select`/`subsel` with 1-byte config writes and then
/// reads `size` and the union. We keep the raw 136 bytes so partial reads and
/// writes work exactly like the device spec describes, and recompute the union
/// from `select`/`subsel` whenever it is read.
#[derive(Clone)]
pub struct InputConfig {
    raw: [u8; VIRTIO_INPUT_CFG_SIZE],
}

impl InputConfig {
    pub fn new() -> Self {
        let mut raw = [0u8; VIRTIO_INPUT_CFG_SIZE];
        raw[0] = VIRTIO_INPUT_CFG_UNSET;
        Self { raw }
    }

    pub fn select(&self) -> u8 {
        self.raw[0]
    }

    pub fn subsel(&self) -> u8 {
        self.raw[1]
    }

    /// Apply a `SET_CONFIG` payload at `offset`, clamping to the 136-byte unit.
    pub fn write_at(&mut self, offset: usize, data: &[u8]) {
        for (i, byte) in data.iter().enumerate() {
            if let Some(slot) = self.raw.get_mut(offset + i) {
                *slot = *byte;
            }
        }
    }

    /// Full config unit with `size` and the union filled in for the current
    /// `select`/`subsel`.
    pub fn snapshot(&self) -> [u8; VIRTIO_INPUT_CFG_SIZE] {
        let mut out = self.raw;
        let mut union = [0u8; CFG_UNION_LEN];
        let size = match (self.select(), self.subsel()) {
            (VIRTIO_INPUT_CFG_ID_NAME, _) => {
                union[..DEVICE_NAME.len()].copy_from_slice(DEVICE_NAME);
                // The spec excludes the NUL from size; the zero-padded union
                // still terminates the string.
                DEVICE_NAME.len() as u8
            }
            (VIRTIO_INPUT_CFG_ID_SERIAL, _) => {
                let serial = b"uml4t-input-0";
                union[..serial.len()].copy_from_slice(serial);
                serial.len() as u8
            }
            (VIRTIO_INPUT_CFG_ID_DEVIDS, _) => {
                // struct virtio_input_devids: bustype, vendor, product, version.
                union[0..2].copy_from_slice(&BUS_VIRTUAL.to_le_bytes());
                union[2..4].copy_from_slice(&VIRTIO_VENDOR.to_le_bytes());
                union[4..6].copy_from_slice(&DEVICE_PRODUCT.to_le_bytes());
                union[6..8].copy_from_slice(&DEVICE_VERSION.to_le_bytes());
                8
            }
            (VIRTIO_INPUT_CFG_PROP_BITS, _) => {
                // A relative pointer: INPUT_PROP_POINTER.
                union[0] = 1 << INPUT_PROP_POINTER;
                1
            }
            // EV_BITS subsel 0: supported event types.
            (VIRTIO_INPUT_CFG_EV_BITS, 0) => {
                union[0] = ((1u16 << EV_SYN) | (1u16 << EV_KEY) | (1u16 << EV_REL)) as u8;
                1
            }
            // EV_BITS subsel EV_KEY: ordinary keys plus the mouse buttons.
            // "page 1" holds the keys, "page 0x11" the BTN_* codes, all in one
            // bitmap (the Linux driver reads exactly this one).
            (VIRTIO_INPUT_CFG_EV_BITS, 1) => {
                union[0] = 0xfe; // bits 1..7 (KEY_RESERVED stays clear)
                for byte in union.iter_mut().take(32).skip(1) {
                    *byte = 0xff; // bits 8..255
                }
                union[0x110 / 8] |= 0x07; // BTN_LEFT/RIGHT/MIDDLE
                (0x112 / 8 + 1) as u8
            }
            // EV_BITS subsel EV_REL: X/Y motion and the wheel.
            (VIRTIO_INPUT_CFG_EV_BITS, 2) => {
                for bit in [REL_X, REL_Y, REL_WHEEL] {
                    union[usize::from(bit / 8)] |= 1 << (bit % 8);
                }
                (REL_WHEEL / 8 + 1) as u8
            }
            // EV_BITS subsel 3 (EV_ABS): no absolute axes.
            (VIRTIO_INPUT_CFG_EV_BITS, 3) => 0,
            // Alias of the BTN_* page; the Linux driver finds these bits in
            // subsel 1 already, but the page is cheap to answer.
            (VIRTIO_INPUT_CFG_EV_BITS, KEY_PAGE_BUTTONS) => {
                union[0x110 / 8] = 0x07;
                (0x112 / 8 + 1) as u8
            }
            (VIRTIO_INPUT_CFG_EV_BITS, _) => 0,
            (VIRTIO_INPUT_CFG_ABS_INFO, _) => {
                // No absolute axes are advertised, so the kernel never asks;
                // the range union member is implemented for completeness.
                let (min, max) = match out[1] {
                    0 | 1 => (0u32, 32767u32), // ABS_X / ABS_Y
                    _ => (0, 0),
                };
                union[0..4].copy_from_slice(&min.to_le_bytes());
                union[4..8].copy_from_slice(&max.to_le_bytes());
                8
            }
            _ => 0,
        };
        out[2] = size;
        out[CFG_UNION..].copy_from_slice(&union);
        out
    }

    /// `GET_CONFIG` slice: `size` bytes starting at `offset`.
    pub fn read(&self, offset: usize, size: usize) -> Vec<u8> {
        let unit = self.snapshot();
        let start = offset.min(unit.len());
        let end = start.saturating_add(size).min(unit.len());
        unit[start..end].to_vec()
    }
}

impl Default for InputConfig {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// event backend
// ---------------------------------------------------------------------------

/// Buffers evdev events and writes them into the driver's event queue.
pub struct InputBackend {
    pending: Vec<(u16, u16, u32)>,
}

impl InputBackend {
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
        }
    }

    /// Queue one event. `flush` appends `SYN_REPORT` after the batch.
    pub fn push(&mut self, ev_type: u16, code: u16, value: u32) {
        self.pending.push((ev_type, code, value));
    }

    #[cfg(test)]
    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// Write buffered events (plus a trailing `SYN_REPORT`) into the available
    /// descriptor chains of `queue`. Partial chains are completed with what
    /// fits, unwritten events stay buffered for the next call. Returns the
    /// number of bytes written to guest memory.
    pub fn flush(&mut self, queue: &mut SplitQueue, mem: &MemoryTable) -> usize {
        if self.pending.is_empty() {
            return 0;
        }
        let mut events: Vec<InputEvent> = self
            .pending
            .iter()
            .map(|&(ev_type, code, value)| InputEvent {
                ev_type,
                code,
                value,
            })
            .collect();
        events.push(InputEvent {
            ev_type: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        });

        let mut written = 0usize;
        let mut bytes = 0usize;
        while written < events.len() {
            let Some(chain) = queue.pop(mem) else {
                break;
            };
            let mut used_len = 0u32;
            for desc in chain.descs.iter().filter(|desc| desc.write) {
                let mut offset = 0u64;
                while written < events.len()
                    && offset + INPUT_EVENT_SIZE as u64 <= u64::from(desc.len)
                {
                    if !mem.write(desc.addr + offset, &events[written].encode()) {
                        break;
                    }
                    offset += INPUT_EVENT_SIZE as u64;
                    used_len += INPUT_EVENT_SIZE as u32;
                    bytes += INPUT_EVENT_SIZE;
                    written += 1;
                }
                if written == events.len() {
                    break;
                }
            }
            queue.push_used(mem, chain.head, used_len);
        }
        // The synthetic SYN is regenerated on the next flush, so only keep the
        // real events that did not fit.
        let consumed = written.min(self.pending.len());
        self.pending.drain(..consumed);
        bytes
    }
}

impl Default for InputBackend {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// device state (the backend buffer is shared with the X11 thread)
// ---------------------------------------------------------------------------

pub const VIRTQ_EVENT: usize = 0;
pub const VIRTQ_STATUS: usize = 1;

fn wake_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    if unsafe { ffi::pipe2(fds.as_mut_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pipe2 returned two fresh fds owned by us.
    unsafe {
        Ok((
            OwnedFd::from_raw_fd(fds[0]),
            OwnedFd::from_raw_fd(fds[1]),
        ))
    }
}

fn wake(fd: RawFd) {
    let raw = 1u64.to_ne_bytes();
    unsafe { ffi::write(fd, raw.as_ptr() as *const std::ffi::c_void, raw.len()) };
}

/// The X11 side of the input path: queue events and wake the backend thread
/// so it can move them into the guest's event queue.
pub struct InputSource {
    backend: Arc<Mutex<InputBackend>>,
    wake: OwnedFd,
}

impl InputSource {
    pub fn push(&mut self, ev_type: u16, code: u16, value: u32) {
        self.backend.lock().unwrap().push(ev_type, code, value);
    }

    /// Ask the backend thread to flush the queued events. The pipe has plenty
    /// of capacity and the backend drains one wake per poll, so this only
    /// blocks under extreme backpressure.
    pub fn flush(&mut self) {
        wake(self.wake.as_raw_fd());
    }
}

/// The backend side of the shared buffer and wake pipe.
pub struct InputWake {
    backend: Arc<Mutex<InputBackend>>,
    wake: OwnedFd,
}

/// Create the shared event buffer plus the wake pipe connecting the X11 loop
/// to the vhost-user thread.
pub fn input_channel() -> (InputSource, InputWake) {
    let (read_end, write_end) = wake_pipe().expect("input wake pipe");
    let backend = Arc::new(Mutex::new(InputBackend::new()));
    (
        InputSource {
            backend: Arc::clone(&backend),
            wake: write_end,
        },
        InputWake {
            backend,
            wake: read_end,
        },
    )
}

/// Everything the vhost-user control plane owns: the shared event buffer plus
/// the guest memory and queues (which never leave the backend thread).
pub struct InputDevice {
    pub backend: Arc<Mutex<InputBackend>>,
    pub queues: Vec<SplitQueue>,
    pub mem: MemoryTable,
    pub config: InputConfig,
}

impl InputDevice {
    pub fn new() -> Self {
        Self {
            backend: Arc::new(Mutex::new(InputBackend::new())),
            queues: vec![SplitQueue::new(0), SplitQueue::new(1)],
            mem: MemoryTable::new(),
            config: InputConfig::new(),
        }
    }

    /// Flush buffered events into the event queue; returns bytes written.
    pub fn flush(&mut self) -> usize {
        self.backend
            .lock()
            .unwrap()
            .flush(&mut self.queues[VIRTQ_EVENT], &self.mem)
    }

    pub fn queue_mut(&mut self, index: u32) -> Result<&mut SplitQueue, String> {
        self.queues
            .get_mut(index as usize)
            .ok_or_else(|| format!("invalid virtqueue index {index}"))
    }

    /// Event-queue kicks mean new buffers: flush. Status-queue chains are
    /// read and immediately completed.
    pub fn process_queue(&mut self, index: usize) {
        match index {
            VIRTQ_EVENT => {
                self.flush();
            }
            VIRTQ_STATUS => {
                while let Some(chain) = self.queues[VIRTQ_STATUS].pop(&self.mem) {
                    self.queues[VIRTQ_STATUS].push_used(&self.mem, chain.head, 0);
                }
            }
            _ => {}
        }
    }
}

impl Default for InputDevice {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// vhost-user control plane
// ---------------------------------------------------------------------------

fn get_u32(buf: &[u8], off: usize) -> Option<u32> {
    let bytes = buf.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn get_u64(buf: &[u8], off: usize) -> Option<u64> {
    let bytes = buf.get(off..off.checked_add(8)?)?;
    Some(u64::from_le_bytes(bytes.try_into().ok()?))
}

fn take_fd(fds: &mut Vec<OwnedFd>) -> Result<OwnedFd, String> {
    if fds.is_empty() {
        Err("vhost-user message is missing an fd".to_string())
    } else {
        Ok(fds.remove(0))
    }
}

fn consume_eventfd(fd: RawFd) {
    let mut raw = [0u8; 8];
    unsafe { ffi::read(fd, raw.as_mut_ptr() as *mut std::ffi::c_void, raw.len()) };
}

/// Server side of the vhost-user protocol for one virtio-input device.
pub struct InputServer {
    stream: UnixStream,
    features: u64,
    protocol_features: u64,
    acked_features: u64,
    acked_protocol_features: u64,
    device: InputDevice,
    wake: OwnedFd,
}

impl InputServer {
    /// `wake` is the backend half of [`input_channel`].
    pub fn new(stream: UnixStream, wake: InputWake) -> Self {
        Self {
            stream,
            features: VIRTIO_F_VERSION_1 | VHOST_USER_F_PROTOCOL_FEATURES,
            protocol_features: VHOST_USER_PROTOCOL_F_CONFIG | VHOST_USER_PROTOCOL_F_REPLY_ACK,
            acked_features: 0,
            acked_protocol_features: 0,
            device: InputDevice {
                backend: wake.backend,
                queues: vec![SplitQueue::new(0), SplitQueue::new(1)],
                mem: MemoryTable::new(),
                config: InputConfig::new(),
            },
            wake: wake.wake,
        }
    }

    /// Accept one UML connection and serve it until it disconnects.
    pub fn serve(listener: UnixListener, wake: InputWake) -> Result<(), String> {
        let (stream, _addr) = listener
            .accept()
            .map_err(|err| format!("virtio-input accept failed: {err}"))?;
        Self::new(stream, wake).run()
    }

    fn run(&mut self) -> Result<(), String> {
        loop {
            let mut pollfds = vec![
                ffi::PollFd {
                    fd: self.stream.as_raw_fd(),
                    events: POLLIN,
                    revents: 0,
                },
                ffi::PollFd {
                    fd: self.wake.as_raw_fd(),
                    events: POLLIN,
                    revents: 0,
                },
            ];
            let mut kicks: Vec<(usize, usize)> = Vec::new();
            for (queue_index, queue) in self.device.queues.iter().enumerate() {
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
            let n = unsafe {
                ffi::ppoll(
                    pollfds.as_mut_ptr(),
                    pollfds.len(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(format!("virtio-input poll failed: {err}"));
            }
            if pollfds[0].revents & (POLLIN | POLLHUP | POLLERR) != 0 {
                match recv_message(self.stream.as_raw_fd())
                    .map_err(|err| format!("virtio-input recv failed: {err}"))?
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
                            .map_err(|err| format!("virtio-input reply failed: {err}"))?;
                        }
                        Ok(None) => {}
                        // Malformed control message: keep the connection alive.
                        Err(_) => {}
                    },
                }
            }
            if pollfds[1].revents & POLLIN != 0 {
                consume_eventfd(self.wake.as_raw_fd());
                self.device.flush();
            }
            for (poll_index, queue_index) in kicks {
                if pollfds[poll_index].revents & POLLIN != 0 {
                    if let Some(kick) = &self.device.queues[queue_index].kick {
                        consume_eventfd(kick.as_raw_fd());
                    }
                    self.device.process_queue(queue_index);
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
                self.acked_features = get_u64(&body, 0).ok_or("SET_FEATURES: short payload")?;
            }
            VHOST_USER_GET_PROTOCOL_FEATURES => {
                reply = Some(self.protocol_features.to_le_bytes().to_vec());
            }
            VHOST_USER_SET_PROTOCOL_FEATURES => {
                self.acked_protocol_features =
                    get_u64(&body, 0).ok_or("SET_PROTOCOL_FEATURES: short payload")?;
            }
            VHOST_USER_SET_MEM_TABLE => {
                let table = MemoryTable::from_vhost_user(&body, std::mem::take(&mut fds))?;
                self.device.mem = table;
            }
            VHOST_USER_SET_VRING_NUM => {
                let index = get_u32(&body, 0).ok_or("SET_VRING_NUM: short payload")?;
                let num = get_u32(&body, 4).ok_or("SET_VRING_NUM: short payload")?;
                self.device.queue_mut(index)?.set_num(num);
            }
            VHOST_USER_SET_VRING_ADDR => {
                let index = get_u32(&body, 0).ok_or("SET_VRING_ADDR: short payload")?;
                let desc = get_u64(&body, 8).ok_or("SET_VRING_ADDR: short payload")?;
                let used = get_u64(&body, 16).ok_or("SET_VRING_ADDR: short payload")?;
                let avail = get_u64(&body, 24).ok_or("SET_VRING_ADDR: short payload")?;
                self.device.queue_mut(index)?.set_addr(desc, avail, used);
            }
            VHOST_USER_SET_VRING_BASE => {
                let index = get_u32(&body, 0).ok_or("SET_VRING_BASE: short payload")?;
                let base = get_u32(&body, 4).ok_or("SET_VRING_BASE: short payload")?;
                self.device.queue_mut(index)?.set_base(base);
            }
            VHOST_USER_SET_VRING_KICK => {
                let index = get_u32(&body, 0).ok_or("SET_VRING_KICK: short payload")?;
                let fd = take_fd(&mut fds)?;
                self.device.queue_mut(index)?.kick = Some(fd);
            }
            VHOST_USER_SET_VRING_CALL => {
                let index = get_u32(&body, 0).ok_or("SET_VRING_CALL: short payload")?;
                let fd = take_fd(&mut fds)?;
                self.device.queue_mut(index)?.call = Some(fd);
            }
            VHOST_USER_SET_VRING_ERR => {
                let index = get_u32(&body, 0).ok_or("SET_VRING_ERR: short payload")?;
                let fd = take_fd(&mut fds)?;
                self.device.queue_mut(index)?.err = Some(fd);
            }
            VHOST_USER_SET_VRING_ENABLE => {
                let index = get_u32(&body, 0).ok_or("SET_VRING_ENABLE: short payload")?;
                let enable = get_u32(&body, 4).ok_or("SET_VRING_ENABLE: short payload")?;
                self.device.queue_mut(index)?.enabled = enable != 0;
            }
            VHOST_USER_GET_QUEUE_NUM => {
                let queues = self.device.queues.len() as u64;
                reply = Some(queues.to_le_bytes().to_vec());
            }
            VHOST_USER_GET_CONFIG => {
                let offset = get_u32(&body, 0).ok_or("GET_CONFIG: short payload")?;
                let size = get_u32(&body, 4).ok_or("GET_CONFIG: short payload")?;
                let data = self
                    .device
                    .config
                    .read(offset as usize, size as usize);
                let mut out = Vec::with_capacity(8 + data.len());
                out.extend_from_slice(&offset.to_le_bytes());
                out.extend_from_slice(&size.to_le_bytes());
                out.extend_from_slice(&[0u8; 4]);
                out.extend_from_slice(&data);
                reply = Some(out);
            }
            VHOST_USER_SET_CONFIG => {
                let offset = get_u32(&body, 0).ok_or("SET_CONFIG: short payload")?;
                // offset, size, flags, then the config bytes.
                let payload = body.get(12..).ok_or("SET_CONFIG: short payload")?;
                self.device.config.write_at(offset as usize, payload);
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

    #[cfg(test)]
    pub fn acked_features(&self) -> u64 {
        self.acked_features
    }

    #[cfg(test)]
    pub fn acked_protocol_features(&self) -> u64 {
        self.acked_protocol_features
    }
}

// ---------------------------------------------------------------------------
// tests (synthetic virtqueue, no kernel, no sockets beyond a socketpair)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;
    use std::sync::atomic::{AtomicU32, Ordering};

    const DESC: u64 = 0x1000;
    const AVAIL: u64 = 0x2000;
    const USED: u64 = 0x3000;
    const BUF: u64 = 0x4000;
    const DESC_F_WRITE: u16 = 2;

    fn temp_file(size: usize) -> std::fs::File {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "uml4t-input-{}-{}.mem",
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
        let mut body = Vec::new();
        body.extend_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&0u64.to_le_bytes()); // guest phys
        body.extend_from_slice(&(size as u64).to_le_bytes());
        body.extend_from_slice(&0u64.to_le_bytes()); // user addr
        body.extend_from_slice(&0u64.to_le_bytes()); // mmap offset
        MemoryTable::from_vhost_user(&body, vec![temp_file(size).into()]).unwrap()
    }

    fn pipe() -> (OwnedFd, OwnedFd) {
        wake_pipe().unwrap()
    }

    fn write_desc(mem: &MemoryTable, index: u16, addr: u64, len: u32, flags: u16) {
        let desc = DESC + u64::from(index) * 16;
        assert!(mem.write_u64(desc, addr));
        assert!(mem.write_u32(desc + 8, len));
        assert!(mem.write_u16(desc + 12, flags));
        assert!(mem.write_u16(desc + 14, 0));
    }

    /// Queue with one writable descriptor chain per `(addr, len)`.
    fn test_queue(chains: &[(u64, u32)]) -> (MemoryTable, SplitQueue) {
        let mem = test_memory(1 << 20);
        for (i, (addr, len)) in chains.iter().enumerate() {
            write_desc(&mem, i as u16, *addr, *len, DESC_F_WRITE);
        }
        assert!(mem.write_u16(AVAIL + 2, chains.len() as u16));
        for i in 0..chains.len() {
            assert!(mem.write_u16(AVAIL + 4 + i as u64 * 2, i as u16));
        }
        let mut queue = SplitQueue::new(0);
        queue.set_num(8);
        queue.set_addr(DESC, AVAIL, USED);
        queue.set_base(0);
        (mem, queue)
    }

    fn read_event(mem: &MemoryTable, addr: u64) -> InputEvent {
        let bytes = mem.read(addr, INPUT_EVENT_SIZE).unwrap();
        InputEvent {
            ev_type: u16::from_le_bytes(bytes[0..2].try_into().unwrap()),
            code: u16::from_le_bytes(bytes[2..4].try_into().unwrap()),
            value: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
        }
    }

    fn used_idx(mem: &MemoryTable) -> u16 {
        mem.read_u16(USED + 2).unwrap()
    }

    fn used_len(mem: &MemoryTable, slot: u16) -> u32 {
        mem.read_u32(USED + 4 + u64::from(slot) * 8 + 4).unwrap()
    }

    fn select(config: &mut InputConfig, select: u8, subsel: u8) {
        config.write_at(0, &[select, subsel]);
    }

    // -- config space ------------------------------------------------------

    #[test]
    fn config_id_name_is_a_nul_terminated_string() {
        let mut config = InputConfig::new();
        assert_eq!(config.select(), VIRTIO_INPUT_CFG_UNSET);
        select(&mut config, VIRTIO_INPUT_CFG_ID_NAME, 0);
        let unit = config.snapshot();
        // The spec excludes the NUL from size.
        assert_eq!(unit[2] as usize, DEVICE_NAME.len());
        assert_eq!(&unit[8..8 + DEVICE_NAME.len()], DEVICE_NAME);
        assert_eq!(unit[8 + DEVICE_NAME.len()], 0);
    }

    #[test]
    fn config_id_devids_reports_virtio_ids() {
        let mut config = InputConfig::new();
        select(&mut config, VIRTIO_INPUT_CFG_ID_DEVIDS, 0);
        let unit = config.snapshot();
        assert_eq!(unit[2], 8);
        assert_eq!(u16::from_le_bytes(unit[8..10].try_into().unwrap()), BUS_VIRTUAL);
        assert_eq!(u16::from_le_bytes(unit[10..12].try_into().unwrap()), VIRTIO_VENDOR);
        assert_eq!(u16::from_le_bytes(unit[12..14].try_into().unwrap()), DEVICE_PRODUCT);
        assert_eq!(u16::from_le_bytes(unit[14..16].try_into().unwrap()), DEVICE_VERSION);
    }

    #[test]
    fn config_ev_bits_advertises_syn_key_rel() {
        let mut config = InputConfig::new();
        select(&mut config, VIRTIO_INPUT_CFG_EV_BITS, 0);
        let unit = config.snapshot();
        assert_eq!(unit[2], 1);
        assert_eq!(unit[8], 0x07u8); // EV_SYN|EV_KEY|EV_REL
    }

    #[test]
    fn config_key_bits_pages() {
        let mut config = InputConfig::new();
        // Page 1: keys, page 0x11: BTN_* -- one bitmap.
        select(&mut config, VIRTIO_INPUT_CFG_EV_BITS, 1);
        let unit = config.snapshot();
        assert_eq!(unit[2], 35);
        assert_eq!(unit[8], 0xfe); // KEY_RESERVED clear, KEY_ESC.. set
        assert_eq!(unit[9], 0xff);
        assert_eq!(unit[8 + 31], 0xff);
        assert_eq!(unit[8 + 32], 0);
        assert_eq!(unit[8 + 34], 0x07); // BTN_LEFT/RIGHT/MIDDLE

        // The 0x11 page is also answered directly.
        select(&mut config, VIRTIO_INPUT_CFG_EV_BITS, KEY_PAGE_BUTTONS);
        let unit = config.snapshot();
        assert_eq!(unit[2], 35);
        assert_eq!(unit[8 + 0x110 / 8], 0x07);
        assert!(unit[8..8 + 0x110 / 8].iter().all(|&b| b == 0));
    }

    #[test]
    fn config_rel_bits_and_abs_bits() {
        let mut config = InputConfig::new();
        select(&mut config, VIRTIO_INPUT_CFG_EV_BITS, 2); // EV_REL
        let unit = config.snapshot();
        assert_eq!(unit[2], 2);
        assert_eq!(unit[8], 0x03); // REL_X | REL_Y
        assert_eq!(unit[9], 0x01); // REL_WHEEL

        select(&mut config, VIRTIO_INPUT_CFG_EV_BITS, 3); // EV_ABS
        let unit = config.snapshot();
        assert_eq!(unit[2], 0);
        assert!(unit[8..].iter().all(|&b| b == 0));
    }

    #[test]
    fn config_abs_info_range() {
        let mut config = InputConfig::new();
        select(&mut config, VIRTIO_INPUT_CFG_ABS_INFO, 0);
        let unit = config.snapshot();
        assert_eq!(unit[2], 8);
        assert_eq!(u32::from_le_bytes(unit[8..12].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(unit[12..16].try_into().unwrap()), 32767);
        select(&mut config, VIRTIO_INPUT_CFG_ABS_INFO, 9);
        let unit = config.snapshot();
        assert_eq!(u32::from_le_bytes(unit[8..12].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(unit[12..16].try_into().unwrap()), 0);
    }

    #[test]
    fn config_prop_bits_marks_a_pointer() {
        let mut config = InputConfig::new();
        select(&mut config, VIRTIO_INPUT_CFG_PROP_BITS, 0);
        let unit = config.snapshot();
        assert_eq!(unit[2], 1);
        assert_eq!(unit[8], 1 << INPUT_PROP_POINTER);
    }

    #[test]
    fn config_partial_reads_and_writes() {
        let mut config = InputConfig::new();
        config.write_at(0, &[VIRTIO_INPUT_CFG_ID_NAME]);
        config.write_at(1, &[0]);
        assert_eq!(config.select(), VIRTIO_INPUT_CFG_ID_NAME);
        assert_eq!(config.subsel(), 0);
        // The driver reads `size` alone, then the union.
        assert_eq!(config.read(2, 1), vec![DEVICE_NAME.len() as u8]);
        assert_eq!(&config.read(8, 4), b"UML4");
        // Reads past the end clamp.
        assert_eq!(config.read(130, 32).len(), 6);
        assert!(config.read(200, 4).is_empty());
        // Writes past the end are ignored, not panics.
        config.write_at(200, &[1, 2, 3]);
    }

    // -- event encoding ----------------------------------------------------

    #[test]
    fn input_event_is_8_bytes_little_endian() {
        let event = InputEvent {
            ev_type: 0x0102,
            code: 0x0304,
            value: 0x0506_0708,
        };
        let bytes = event.encode();
        assert_eq!(bytes.len(), INPUT_EVENT_SIZE);
        assert_eq!(&bytes[0..2], &0x0102u16.to_le_bytes());
        assert_eq!(&bytes[2..4], &0x0304u16.to_le_bytes());
        assert_eq!(&bytes[4..8], &0x0506_0708u32.to_le_bytes());
    }

    // -- flush -------------------------------------------------------------

    #[test]
    fn flush_writes_events_and_syn_then_pushes_used() {
        let (mem, mut queue) = test_queue(&[(BUF, 4 * INPUT_EVENT_SIZE as u32)]);
        let mut backend = InputBackend::new();
        backend.push(EV_KEY, 30, 1); // KEY_A press
        backend.push(EV_REL, REL_X, 5);
        let bytes = backend.flush(&mut queue, &mem);
        // Two events plus the automatic SYN_REPORT.
        assert_eq!(bytes, 3 * INPUT_EVENT_SIZE);
        assert_eq!(backend.pending(), 0);
        assert_eq!(used_idx(&mem), 1);
        assert_eq!(used_len(&mem, 0), 3 * INPUT_EVENT_SIZE as u32);

        let first = read_event(&mem, BUF);
        assert_eq!((first.ev_type, first.code, first.value), (EV_KEY, 30, 1));
        let second = read_event(&mem, BUF + INPUT_EVENT_SIZE as u64);
        assert_eq!((second.ev_type, second.code, second.value), (EV_REL, REL_X, 5));
        let syn = read_event(&mem, BUF + 2 * INPUT_EVENT_SIZE as u64);
        assert_eq!((syn.ev_type, syn.code, syn.value), (EV_SYN, SYN_REPORT, 0));
    }

    #[test]
    fn flush_without_pending_does_not_consume_buffers() {
        let (mem, mut queue) = test_queue(&[(BUF, INPUT_EVENT_SIZE as u32)]);
        let mut backend = InputBackend::new();
        assert_eq!(backend.flush(&mut queue, &mem), 0);
        assert_eq!(used_idx(&mem), 0);
    }

    #[test]
    fn flush_keeps_events_that_do_not_fit() {
        // One chain with room for exactly one event.
        let (mem, mut queue) = test_queue(&[(BUF, INPUT_EVENT_SIZE as u32)]);
        let mut backend = InputBackend::new();
        backend.push(EV_KEY, 30, 1);
        backend.push(EV_KEY, 31, 0);
        assert_eq!(backend.flush(&mut queue, &mem), INPUT_EVENT_SIZE);
        assert_eq!(used_len(&mem, 0), INPUT_EVENT_SIZE as u32);
        // The second event (and the regenerated SYN) are still pending.
        assert_eq!(backend.pending(), 1);
        let first = read_event(&mem, BUF);
        assert_eq!((first.ev_type, first.code, first.value), (EV_KEY, 30, 1));

        // A second buffer completes the batch.
        assert!(mem.write_u16(AVAIL + 2, 2));
        assert!(mem.write_u16(AVAIL + 6, 1));
        write_desc(&mem, 1, BUF + 0x100, INPUT_EVENT_SIZE as u32 * 2, DESC_F_WRITE);
        assert_eq!(backend.flush(&mut queue, &mem), 2 * INPUT_EVENT_SIZE);
        assert_eq!(used_idx(&mem), 2);
        let second = read_event(&mem, BUF + 0x100);
        assert_eq!((second.ev_type, second.code, second.value), (EV_KEY, 31, 0));
        let syn = read_event(&mem, BUF + 0x100 + INPUT_EVENT_SIZE as u64);
        assert_eq!((syn.ev_type, syn.code), (EV_SYN, SYN_REPORT));
    }

    #[test]
    fn flush_kicks_the_call_eventfd() {
        let (mem, mut queue) = test_queue(&[(BUF, INPUT_EVENT_SIZE as u32)]);
        let (read_end, write_end) = pipe();
        queue.call = Some(write_end);
        let mut backend = InputBackend::new();
        backend.push(EV_KEY, 30, 1);
        backend.flush(&mut queue, &mem);
        let mut file = std::fs::File::from(read_end);
        let mut raw = [0u8; 8];
        file.read_exact(&mut raw).unwrap();
        assert_eq!(u64::from_ne_bytes(raw), 1);
    }

    #[test]
    fn status_queue_chains_are_discarded() {
        let (mem, queue) = test_queue(&[(BUF, 16)]);
        let mut device = InputDevice::new();
        device.mem = mem;
        device.queues[VIRTQ_STATUS] = queue;
        device.process_queue(VIRTQ_STATUS);
        assert_eq!(used_idx(&device.mem), 1);
        assert_eq!(used_len(&device.mem, 0), 0);
        assert!(device.queues[VIRTQ_STATUS].pop(&device.mem).is_none());
    }

    // -- vhost-user control plane -----------------------------------------

    fn msg(request: u32, body: Vec<u8>) -> VhostUserMsg {
        VhostUserMsg {
            header: crate::vhost_gpu::VhostUserHeader {
                request,
                flags: VHOST_USER_VERSION,
                size: body.len() as u32,
            },
            body,
            fds: Vec::new(),
        }
    }

    fn u32_at(buf: &[u8], off: usize) -> u32 {
        u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
    }

    #[test]
    fn config_select_and_read_via_vhost_user_messages() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let mut server = InputServer::new(stream, input_channel().1);

        // SET_CONFIG: offset 0, size 1, flags 0, payload = ID_NAME.
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.push(VIRTIO_INPUT_CFG_ID_NAME);
        assert!(server
            .handle_message(msg(VHOST_USER_SET_CONFIG, body))
            .unwrap()
            .is_none());

        // GET_CONFIG: offset 0, size 136.
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&(VIRTIO_INPUT_CFG_SIZE as u32).to_le_bytes());
        let reply = server
            .handle_message(msg(VHOST_USER_GET_CONFIG, body))
            .unwrap()
            .unwrap();
        assert_eq!(reply.request, VHOST_USER_GET_CONFIG);
        assert_eq!(u32_at(&reply.body, 0), 0);
        assert_eq!(u32_at(&reply.body, 4), VIRTIO_INPUT_CFG_SIZE as u32);
        // offset, size, flags, then the config unit.
        assert_eq!(reply.body[12 + 2] as usize, DEVICE_NAME.len());
        assert_eq!(
            &reply.body[12 + 8..12 + 8 + DEVICE_NAME.len()],
            DEVICE_NAME
        );
    }

    #[test]
    fn features_and_queue_count_replies() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let mut server = InputServer::new(stream, input_channel().1);
        let features = server
            .handle_message(msg(VHOST_USER_GET_FEATURES, Vec::new()))
            .unwrap()
            .unwrap();
        let bits = u64::from_le_bytes(features.body[..8].try_into().unwrap());
        assert_eq!(bits & VIRTIO_F_VERSION_1, VIRTIO_F_VERSION_1);
        assert_eq!(bits & VHOST_USER_F_PROTOCOL_FEATURES, VHOST_USER_F_PROTOCOL_FEATURES);

        // SET_FEATURES is remembered.
        assert!(server
            .handle_message(msg(VHOST_USER_SET_FEATURES, bits.to_le_bytes().to_vec()))
            .unwrap()
            .is_none());
        assert_eq!(server.acked_features(), bits);
        assert_eq!(server.acked_protocol_features(), 0);

        let queues = server
            .handle_message(msg(VHOST_USER_GET_QUEUE_NUM, Vec::new()))
            .unwrap()
            .unwrap();
        assert_eq!(u64::from_le_bytes(queues.body[..8].try_into().unwrap()), 2);

        let protocol = server
            .handle_message(msg(VHOST_USER_GET_PROTOCOL_FEATURES, Vec::new()))
            .unwrap()
            .unwrap();
        let bits = u64::from_le_bytes(protocol.body[..8].try_into().unwrap());
        assert_eq!(bits & VHOST_USER_PROTOCOL_F_CONFIG, VHOST_USER_PROTOCOL_F_CONFIG);

        // Reply required even for a request we ignore.
        let reply = server
            .handle_message(VhostUserMsg {
                header: crate::vhost_gpu::VhostUserHeader {
                    request: 999,
                    flags: VHOST_USER_VERSION | crate::vhost_gpu::VHOST_USER_FLAGS_NEED_REPLY,
                    size: 0,
                },
                body: Vec::new(),
                fds: Vec::new(),
            })
            .unwrap()
            .unwrap();
        assert_eq!(reply.request, 999);
        assert!(reply.body.is_empty());
    }
}
