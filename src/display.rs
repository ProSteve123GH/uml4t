//! End-to-end display self test.
//!
//! Hidden command:
//!
//! ```text
//! uml4t __display-selftest <x11-socket> [--size WxH] [--frames N]
//! ```
//!
//! Each frame runs a complete vhost-user GPU session: a temporary listener is
//! served by `VhostUserBackend`, a mock vhost-user client hands over a real
//! memfd-backed guest RAM region, sets up virtqueue 0 and submits a virtio-gpu
//! 2D chain (create / attach backing / transfer / flush) with a colour-bar
//! pattern. The resulting `PresentFrame` is polled from the shared `GpuState`
//! and shown on the Termux:X11 server through `presenter::Window`.

use std::ffi::{c_char, c_int, c_long, CString};
use std::fs::File;
use std::io::Write as _;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::presenter::{Window, XEvent};
use crate::store::Store;
use crate::util;
use crate::vhost_gpu::{
    send_message, CtrlHdr, GpuState, VhostUserBackend, VIRTIO_F_VERSION_1,
    VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING, VIRTIO_GPU_CMD_RESOURCE_CREATE_2D,
    VIRTIO_GPU_CMD_RESOURCE_FLUSH, VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D,
    VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM, VHOST_USER_SET_FEATURES, VHOST_USER_SET_MEM_TABLE,
    VHOST_USER_SET_VRING_ADDR, VHOST_USER_SET_VRING_ENABLE, VHOST_USER_SET_VRING_KICK,
    VHOST_USER_SET_VRING_NUM, VHOST_USER_VERSION,
};

// input.rs is owned by the display backend; keep it scoped to this module.
#[path = "input.rs"]
mod input;

// libc FFI for the detached viewer (std links libc already; no libc crate),
// same approach as x11.rs / runtime.rs.
mod ffi {
    use std::ffi::{c_char, c_int};

    extern "C" {
        pub fn fork() -> c_int;
        pub fn setsid() -> c_int;
        pub fn execv(path: *const c_char, argv: *const *const c_char) -> c_int;
        pub fn _exit(code: c_int) -> !;
        pub fn open(path: *const c_char, flags: c_int, ...) -> c_int;
        pub fn close(fd: c_int) -> c_int;
        pub fn dup2(old: c_int, new: c_int) -> c_int;
        pub fn kill(pid: c_int, sig: c_int) -> c_int;
        pub fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    }
}

const STDIN_FILENO: c_int = 0;
const STDOUT_FILENO: c_int = 1;
const STDERR_FILENO: c_int = 2;
const O_RDONLY: c_int = 0;
const O_WRONLY: c_int = 1;
const O_CREAT: c_int = 0o100;
const O_APPEND: c_int = 0o2000;
const WNOHANG: c_int = 1;
const SIGTERM: c_int = 15;
const SIGKILL: c_int = 9;


// ---------------------------------------------------------------------------
// guest memory layout (one region, guest-physical == user address == 0)
// ---------------------------------------------------------------------------

/// Size of the guest RAM region handed to the backend.
pub const MEM_SIZE: u64 = 4 << 20;
pub const DESC_TABLE: u64 = 0x1000;
pub const AVAIL_RING: u64 = 0x2000;
pub const USED_RING: u64 = 0x3000;
/// Per-chain command buffers: header, payload and response.
pub const CMD_BASE: u64 = 0x4000;
pub const CMD_STRIDE: u64 = 0x1000;
pub const BUF_HEADER: u64 = 0x000;
pub const BUF_PAYLOAD: u64 = 0x100;
pub const BUF_RESPONSE: u64 = 0x200;
/// Resource backing pixels (1 MiB into the region).
pub const PIXEL_BASE: u64 = 0x100000;
/// Descriptors in the ring (4 chains x 3 descriptors fit; must be a power of 2).
pub const QUEUE_NUM: u32 = 16;

const DESC_F_NEXT: u16 = 1;
const DESC_F_WRITE: u16 = 2;
const CTRL_HDR_LEN: u32 = 24;
const RESPONSE_LEN: u32 = 24;

// ---------------------------------------------------------------------------
// virtio-gpu control chain encoding (pure, unit tested)
// ---------------------------------------------------------------------------

/// One control-queue command: header, payload and a writable response area.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CtrlCmd {
    pub kind: u32,
    pub payload: Vec<u8>,
    pub response_len: u32,
}

/// Addresses of the three buffers of chain `index`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChainLayout {
    pub header_addr: u64,
    pub payload_addr: u64,
    pub response_addr: u64,
}

pub fn chain_layout(index: usize) -> ChainLayout {
    let base = CMD_BASE + index as u64 * CMD_STRIDE;
    ChainLayout {
        header_addr: base + BUF_HEADER,
        payload_addr: base + BUF_PAYLOAD,
        response_addr: base + BUF_RESPONSE,
    }
}

/// One 16-byte split-virtqueue descriptor.
pub fn encode_descriptor(addr: u64, len: u32, flags: u16, next: u16) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0..8].copy_from_slice(&addr.to_le_bytes());
    out[8..12].copy_from_slice(&len.to_le_bytes());
    out[12..14].copy_from_slice(&flags.to_le_bytes());
    out[14..16].copy_from_slice(&next.to_le_bytes());
    out
}

/// Descriptor table for `cmds`: header -> payload -> writable response.
pub fn encode_descriptor_table(cmds: &[CtrlCmd]) -> Vec<u8> {
    let mut out = Vec::with_capacity(cmds.len() * 3 * 16);
    for (i, cmd) in cmds.iter().enumerate() {
        let layout = chain_layout(i);
        let base = (i * 3) as u16;
        out.extend_from_slice(&encode_descriptor(
            layout.header_addr,
            CTRL_HDR_LEN,
            DESC_F_NEXT,
            base + 1,
        ));
        out.extend_from_slice(&encode_descriptor(
            layout.payload_addr,
            cmd.payload.len() as u32,
            DESC_F_NEXT,
            base + 2,
        ));
        out.extend_from_slice(&encode_descriptor(
            layout.response_addr,
            cmd.response_len,
            DESC_F_WRITE,
            0,
        ));
    }
    out
}

/// Avail ring: flags, idx and one head per chain.
pub fn encode_avail_ring(heads: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + heads.len() * 2 + 2);
    out.extend_from_slice(&0u16.to_le_bytes()); // flags
    out.extend_from_slice(&(heads.len() as u16).to_le_bytes()); // idx
    for head in heads {
        out.extend_from_slice(&head.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes()); // used_event
    out
}

/// Virtio-gpu control header for `kind`.
pub fn ctrl_header(kind: u32) -> Vec<u8> {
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

pub fn create_2d_payload(resource_id: u32, format: u32, width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    for value in [resource_id, format, width, height] {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

pub fn attach_backing_payload(resource_id: u32, addr: u64, len: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(24);
    out.extend_from_slice(&resource_id.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes()); // nr_entries
    out.extend_from_slice(&addr.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // padding
    out
}

fn rect_bytes(rect: (u32, u32, u32, u32)) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    for value in [rect.0, rect.1, rect.2, rect.3] {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

pub fn transfer_payload(
    rect: (u32, u32, u32, u32),
    offset: u64,
    resource_id: u32,
) -> Vec<u8> {
    let mut out = rect_bytes(rect);
    out.extend_from_slice(&offset.to_le_bytes());
    out.extend_from_slice(&resource_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // padding
    out
}

pub fn flush_payload(rect: (u32, u32, u32, u32), resource_id: u32) -> Vec<u8> {
    let mut out = rect_bytes(rect);
    out.extend_from_slice(&resource_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // padding
    out
}

/// The full chain submitted for one frame: create, attach, transfer, flush.
pub fn frame_commands(width: u32, height: u32, backing_len: u32) -> Vec<CtrlCmd> {
    let rect = (0, 0, width, height);
    vec![
        CtrlCmd {
            kind: VIRTIO_GPU_CMD_RESOURCE_CREATE_2D,
            payload: create_2d_payload(1, VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM, width, height),
            response_len: RESPONSE_LEN,
        },
        CtrlCmd {
            kind: VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING,
            payload: attach_backing_payload(1, PIXEL_BASE, backing_len),
            response_len: RESPONSE_LEN,
        },
        CtrlCmd {
            kind: VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D,
            payload: transfer_payload(rect, 0, 1),
            response_len: RESPONSE_LEN,
        },
        CtrlCmd {
            kind: VIRTIO_GPU_CMD_RESOURCE_FLUSH,
            payload: flush_payload(rect, 1),
            response_len: RESPONSE_LEN,
        },
    ]
}

/// Header bytes for every command, in chain order.
pub fn encode_headers(cmds: &[CtrlCmd]) -> Vec<(u64, Vec<u8>)> {
    cmds.iter()
        .enumerate()
        .map(|(i, cmd)| (chain_layout(i).header_addr, ctrl_header(cmd.kind)))
        .collect()
}

// ---------------------------------------------------------------------------
// test pattern
// ---------------------------------------------------------------------------

const BAR_COLORS_RGBA: [[u8; 4]; 8] = [
    [255, 255, 255, 255],
    [255, 255, 0, 255],
    [0, 255, 255, 255],
    [0, 255, 0, 255],
    [255, 0, 255, 255],
    [255, 0, 0, 255],
    [0, 0, 255, 255],
    [0, 0, 0, 255],
];

/// Vertical colour bars, shifted by `frame`, with a white mid-line.
pub fn test_pattern(width: u32, height: u32, frame: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity((width as usize) * (height as usize) * 4);
    for y in 0..height {
        for x in 0..width {
            let bar = ((x * 8 / width.max(1)) + frame) % 8;
            let mut color = BAR_COLORS_RGBA[bar as usize];
            if height > 8 && y == height / 2 {
                color = [255, 255, 255, 255];
            }
            out.extend_from_slice(&color);
        }
    }
    out
}

/// PresentFrame pixels are RGBA; X11 PutImage wants BGRA rows.
pub fn rgba_to_bgra(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    for px in rgba.chunks_exact(4) {
        out.push(px[2]);
        out.push(px[1]);
        out.push(px[0]);
        out.push(0);
    }
    out
}

// ---------------------------------------------------------------------------
// mock vhost-user client
// ---------------------------------------------------------------------------

// bionic only exports the memfd wrapper from API 30 and CI links against
// android24, so go through the raw syscall (Linux 3.17+) and fall back to an
// anonymous temp file when the kernel does not implement it.

#[cfg(target_arch = "aarch64")]
const SYS_MEMFD_CREATE: c_long = 279;
#[cfg(target_arch = "x86_64")]
const SYS_MEMFD_CREATE: c_long = 319;

const MFD_CLOEXEC: u32 = 1;

const O_RDWR: c_int = 0o2;
const O_CLOEXEC: c_int = 0o2000000;
const O_TMPFILE: c_int = 0o20000000 | 0o200000; // __O_TMPFILE | O_DIRECTORY

extern "C" {
    fn syscall(num: c_long, ...) -> c_long;
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn memfd_syscall(name: &[u8], flags: u32) -> Option<c_int> {
    // SAFETY: SYS_MEMFD_CREATE takes (const char *, unsigned int).
    let fd = unsafe { syscall(SYS_MEMFD_CREATE, name.as_ptr(), flags as c_long) } as c_int;
    (fd >= 0).then_some(fd)
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
fn memfd_syscall(_name: &[u8], _flags: u32) -> Option<c_int> {
    None
}

/// An anonymous, unlinked file fd in `dir`, via `O_TMPFILE` when supported.
fn open_anonymous(dir: &Path) -> c_int {
    let mut cpath = dir.as_os_str().as_bytes().to_vec();
    if cpath.last() != Some(&0) {
        cpath.push(0);
    }
    // SAFETY: path is NUL-terminated; O_TMPFILE needs a mode argument.
    unsafe {
        ffi::open(
            cpath.as_ptr() as *const c_char,
            O_TMPFILE | O_RDWR | O_CLOEXEC,
            0o600 as c_int,
        )
    }
}

fn temp_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("TMPDIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    let android_tmp = Path::new("/data/local/tmp");
    if android_tmp.is_dir() {
        return android_tmp.to_path_buf();
    }
    std::env::temp_dir()
}

/// Anonymous memory file without the bionic wrapper; the fd is always CLOEXEC.
fn memfd_create_compat(name: &[u8], flags: u32) -> c_int {
    memfd_create_with(name, flags, false)
}

fn memfd_create_with(name: &[u8], flags: u32, force_fallback: bool) -> c_int {
    let mut cname = name.to_vec();
    if cname.last() != Some(&0) {
        cname.push(0);
    }
    if !force_fallback {
        if let Some(fd) = memfd_syscall(&cname, flags | MFD_CLOEXEC) {
            return fd;
        }
    }
    let dir = temp_dir();
    let fd = open_anonymous(&dir);
    if fd >= 0 {
        return fd;
    }
    // O_TMPFILE unsupported: create a unique file and unlink it right away.
    // std opens files with O_CLOEXEC on Linux.
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);
    for _ in 0..32 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let path = dir.join(format!("uml4t-{}-{seq}-{nanos}.tmp", std::process::id()));
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => {
                let _ = std::fs::remove_file(&path);
                return file.into_raw_fd();
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => break,
        }
    }
    -1
}

/// A real file-backed guest RAM region; memfd when available (Android 11+),
/// otherwise an unlinked temporary file.
fn guest_memory(size: u64) -> Result<File, String> {
    let fd = memfd_create_compat(b"uml4t-display", MFD_CLOEXEC);
    let file = if fd >= 0 {
        // SAFETY: memfd_create_compat returned a fresh owned fd.
        unsafe { File::from_raw_fd(fd) }
    } else {
        let path = std::env::temp_dir().join(format!("uml4t-display-{}.mem", std::process::id()));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .map_err(|e| format!("cannot create guest memory: {e}"))?;
        let _ = std::fs::remove_file(&path);
        file
    };
    file.set_len(size)
        .map_err(|e| format!("cannot size guest memory: {e}"))?;
    Ok(file)
}

struct MockClient {
    stream: UnixStream,
    mem: File,
    /// Peer of the kick socketpair; writing to it wakes the backend.
    kick: Option<UnixStream>,
}

impl MockClient {
    fn connect(path: &Path) -> Result<Self, String> {
        let stream = UnixStream::connect(path)
            .map_err(|e| format!("mock client cannot connect to {}: {e}", path.display()))?;
        let mem = guest_memory(MEM_SIZE)?;
        Ok(Self {
            stream,
            mem,
            kick: None,
        })
    }

    fn write_mem(&self, offset: u64, data: &[u8]) -> Result<(), String> {
        self.mem
            .write_all_at(data, offset)
            .map_err(|e| format!("guest memory write at {offset:#x} failed: {e}"))
    }

    fn send(&self, request: u32, body: &[u8]) -> Result<(), String> {
        send_message(
            self.stream.as_raw_fd(),
            request,
            VHOST_USER_VERSION,
            body,
            &[],
        )
        .map_err(|e| format!("vhost-user send failed: {e}"))
    }

    fn send_with_fd(&self, request: u32, body: &[u8], fd: RawFd) -> Result<(), String> {
        send_message(
            self.stream.as_raw_fd(),
            request,
            VHOST_USER_VERSION,
            body,
            &[fd],
        )
        .map_err(|e| format!("vhost-user send failed: {e}"))
    }

    /// SET_MEM_TABLE, SET_FEATURES, queue 0 address/num/kick/enable.
    fn handshake(&mut self) -> Result<(), String> {
        let mut body = Vec::with_capacity(40);
        body.extend_from_slice(&1u32.to_le_bytes()); // nregions
        body.extend_from_slice(&0u32.to_le_bytes()); // padding
        body.extend_from_slice(&0u64.to_le_bytes()); // guest_phys
        body.extend_from_slice(&MEM_SIZE.to_le_bytes()); // size
        body.extend_from_slice(&0u64.to_le_bytes()); // user_addr
        body.extend_from_slice(&0u64.to_le_bytes()); // mmap_offset
        self.send_with_fd(VHOST_USER_SET_MEM_TABLE, &body, self.mem.as_raw_fd())?;

        self.send(
            VHOST_USER_SET_FEATURES,
            &VIRTIO_F_VERSION_1.to_le_bytes(),
        )?;

        let mut body = Vec::with_capacity(8);
        body.extend_from_slice(&0u32.to_le_bytes()); // index
        body.extend_from_slice(&QUEUE_NUM.to_le_bytes());
        self.send(VHOST_USER_SET_VRING_NUM, &body)?;

        let mut body = Vec::with_capacity(40);
        body.extend_from_slice(&0u32.to_le_bytes()); // index
        body.extend_from_slice(&0u32.to_le_bytes()); // flags
        body.extend_from_slice(&DESC_TABLE.to_le_bytes());
        body.extend_from_slice(&USED_RING.to_le_bytes());
        body.extend_from_slice(&AVAIL_RING.to_le_bytes());
        body.extend_from_slice(&0u64.to_le_bytes()); // log
        self.send(VHOST_USER_SET_VRING_ADDR, &body)?;

        let (kick, peer) =
            UnixStream::pair().map_err(|e| format!("kick socketpair failed: {e}"))?;
        let mut body = Vec::with_capacity(8);
        body.extend_from_slice(&0u32.to_le_bytes()); // index
        body.extend_from_slice(&0u32.to_le_bytes()); // flags
        self.send_with_fd(VHOST_USER_SET_VRING_KICK, &body, kick.as_raw_fd())?;
        self.kick = Some(peer);

        let mut body = Vec::with_capacity(8);
        body.extend_from_slice(&0u32.to_le_bytes()); // index
        body.extend_from_slice(&1u32.to_le_bytes()); // enable
        self.send(VHOST_USER_SET_VRING_ENABLE, &body)?;
        Ok(())
    }

    /// Write the chain into guest memory and kick the backend.
    fn submit(&mut self, cmds: &[CtrlCmd], pixels: &[u8]) -> Result<(), String> {
        for (addr, header) in encode_headers(cmds) {
            self.write_mem(addr, &header)?;
        }
        for (i, cmd) in cmds.iter().enumerate() {
            self.write_mem(chain_layout(i).payload_addr, &cmd.payload)?;
        }
        self.write_mem(PIXEL_BASE, pixels)?;
        self.write_mem(DESC_TABLE, &encode_descriptor_table(cmds))?;
        let heads: Vec<u16> = (0..cmds.len()).map(|i| (i * 3) as u16).collect();
        self.write_mem(AVAIL_RING, &encode_avail_ring(&heads))?;
        let kick = self.kick.as_mut().ok_or("kick socket not set up")?;
        kick.write_all(&1u64.to_ne_bytes())
            .map_err(|e| format!("kick write failed: {e}"))
    }
}

// ---------------------------------------------------------------------------
// one frame: server + client + present
// ---------------------------------------------------------------------------

fn run_frame(
    window: &mut Window,
    width: u16,
    height: u16,
    frame: u32,
    socket: &Path,
) -> Result<Duration, String> {
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket)
        .map_err(|e| format!("cannot bind {}: {e}", socket.display()))?;
    let gpu = Arc::new(Mutex::new(GpuState::with_display_size(
        width as u32,
        height as u32,
    )));
    let server_gpu = Arc::clone(&gpu);
    let server = std::thread::spawn(move || VhostUserBackend::serve_shared(listener, server_gpu));

    let started = Instant::now();
    let mut client = MockClient::connect(socket)?;
    client.handshake()?;
    let pixels = test_pattern(width as u32, height as u32, frame);
    let cmds = frame_commands(width as u32, height as u32, pixels.len() as u32);
    client.submit(&cmds, &pixels)?;

    // Poll the shared GPU state for the presented frame (up to 5 s).
    let deadline = started + Duration::from_secs(5);
    let presented = loop {
        if let Some(frame) = gpu.lock().unwrap().take_present() {
            break Some(frame);
        }
        if Instant::now() >= deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let elapsed = started.elapsed();

    drop(client);
    let served = server
        .join()
        .map_err(|_| "vhost-user server thread panicked".to_string())?;

    let frame = presented.ok_or_else(|| {
        format!(
            "no present after {:.1} s (server: {:?})",
            elapsed.as_secs_f64(),
            served.as_ref().err()
        )
    })?;
    served?;

    let bgra = rgba_to_bgra(&frame.pixels);
    let rect = (
        frame.rect.x as u16,
        frame.rect.y as u16,
        frame.rect.width as u16,
        frame.rect.height as u16,
    );
    window.present(&bgra, rect)?;
    window.flush()?;
    Ok(elapsed)
}

// ---------------------------------------------------------------------------
// command line
// ---------------------------------------------------------------------------

struct Options {
    target: String,
    width: u16,
    height: u16,
    frames: u32,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            target: String::new(),
            width: 640,
            height: 480,
            frames: 3,
        }
    }
}

fn parse_size(s: &str) -> Result<(u16, u16), String> {
    let (w, h) = s
        .split_once(['x', 'X'])
        .ok_or_else(|| format!("invalid size: {s} (expected WxH)"))?;
    let w: u16 = w.parse().map_err(|_| format!("invalid width: {w}"))?;
    let h: u16 = h.parse().map_err(|_| format!("invalid height: {h}"))?;
    if w == 0 || h == 0 {
        return Err("size must be positive".to_string());
    }
    Ok((w, h))
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut opts = Options::default();
    let mut i = 0usize;
    let next_value = |i: &mut usize, what: &str| -> Result<String, String> {
        *i += 1;
        args.get(*i)
            .cloned()
            .ok_or_else(|| format!("{what} needs a value"))
    };
    while i < args.len() {
        let arg = &args[i];
        if let Some(v) = arg.strip_prefix("--size=") {
            (opts.width, opts.height) = parse_size(v)?;
        } else if arg == "--size" {
            let v = next_value(&mut i, "--size")?;
            (opts.width, opts.height) = parse_size(&v)?;
        } else if let Some(v) = arg.strip_prefix("--frames=") {
            opts.frames = v.parse().map_err(|_| format!("invalid frame count: {v}"))?;
        } else if arg == "--frames" {
            let v = next_value(&mut i, "--frames")?;
            opts.frames = v.parse().map_err(|_| format!("invalid frame count: {v}"))?;
        } else if arg.starts_with('-') {
            return Err(format!("unknown display-selftest option: {arg}"));
        } else if opts.target.is_empty() {
            opts.target = arg.clone();
        } else {
            return Err(format!("unexpected argument: {arg}"));
        }
        i += 1;
    }
    if opts.target.is_empty() {
        return Err("display-selftest needs an X11 socket path".to_string());
    }
    if opts.frames == 0 {
        return Err("frame count must be positive".to_string());
    }
    Ok(opts)
}

fn print_usage() {
    println!(
        "Usage: uml4t __display-selftest <x11-socket> [options]\n\
         Drive the vhost-user GPU backend and present its frames on X11.\n\
         \n\
         Options:\n\
         \x20 --size WxH    guest display size (default 640x480)\n\
         \x20 --frames N    number of frames to present (default 3)"
    );
}

/// Hidden command entry point: `uml4t __display-selftest ...`.
pub fn main(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_usage();
        return 0;
    }
    match parse_args(args).and_then(run) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

fn run(opts: Options) -> Result<(), String> {
    let socket = std::env::temp_dir().join("gpu.sock");
    let mut window = Window::connect(Path::new(&opts.target), opts.width, opts.height)?;
    println!(
        "display selftest: {}x{}, {} frame(s) on {}",
        opts.width, opts.height, opts.frames, opts.target
    );
    let result = (0..opts.frames)
        .try_for_each(|frame| {
            let elapsed = run_frame(&mut window, opts.width, opts.height, frame, &socket)?;
            println!(
                "frame {}/{}: present after {:.2} ms",
                frame + 1,
                opts.frames,
                elapsed.as_secs_f64() * 1000.0
            );
            Ok(())
        });
    let _ = std::fs::remove_file(&socket);
    result
}

// ---------------------------------------------------------------------------
// detached viewer: __display-viewer <instance> <WxH> <x11-socket>
// ---------------------------------------------------------------------------

pub const VIEWER_CMD: &str = "__display-viewer";

pub fn viewer_pidfile(store: &Store, name: &str) -> PathBuf {
    store.runtime_dir(name).join("display.pid")
}

pub fn viewer_logfile(store: &Store, name: &str) -> PathBuf {
    store.runtime_dir(name).join("display.log")
}

pub fn viewer_socket(store: &Store, name: &str) -> PathBuf {
    store.runtime_dir(name).join("gpu.sock")
}

/// Listening socket of the virtio-input device (virtio id 18).
pub fn input_socket(store: &Store, name: &str) -> PathBuf {
    store.runtime_dir(name).join("input.sock")
}

/// Accept `0` and `:0` (same syntax as the x11 bridge).
pub fn parse_display_number(s: &str) -> Option<u32> {
    let s = s.strip_prefix(':').unwrap_or(s);
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Termux:X11 socket candidates for a display, in the same lookup order as
/// `x11::socket_dirs` (PREFIX, TMPDIR, /tmp, then the HOME fallback).
fn x11_candidates(display: u32) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut add = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !dirs.contains(&p) {
            dirs.push(p);
        }
    };
    if let Some(p) = std::env::var_os("PREFIX") {
        add(PathBuf::from(p).join("tmp/.X11-unix"));
    }
    if let Some(t) = std::env::var_os("TMPDIR") {
        add(PathBuf::from(t).join(".X11-unix"));
    }
    add(PathBuf::from("/tmp/.X11-unix"));
    if let Some(h) = std::env::var_os("HOME") {
        add(PathBuf::from(h).join("../usr/tmp/.X11-unix"));
    }
    dirs.into_iter()
        .map(|d| d.join(format!("X{display}")))
        .collect()
}

/// Resolve `display.x11_display`: empty = auto-discover :0, a number (or
/// `:N`) = that display, anything else = an explicit socket path.
pub fn resolve_x11_target(spec: &str) -> Option<PathBuf> {
    let spec = spec.trim();
    if spec.is_empty() {
        return x11_candidates(0).into_iter().find(|p| p.exists());
    }
    if let Some(n) = parse_display_number(spec) {
        return x11_candidates(n).into_iter().find(|p| p.exists());
    }
    let path = PathBuf::from(spec);
    if path.exists() {
        Some(path)
    } else {
        None
    }
}

/// The recorded pid, but only when it is still our viewer process.
pub fn running_pid(store: &Store, name: &str) -> i32 {
    let pid = util::read_pid(&viewer_pidfile(store, name));
    if pid > 1 && util::pid_alive(pid) && util::process_matches(pid, VIEWER_CMD) {
        pid
    } else {
        -1
    }
}

fn kill_viewer(pid: i32) {
    if pid <= 1 || !util::pid_alive(pid) {
        return;
    }
    unsafe {
        ffi::kill(pid, SIGTERM);
    }
    for _ in 0..20 {
        if !util::pid_alive(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    unsafe {
        ffi::kill(pid, SIGKILL);
    }
}

/// Stop the viewer recorded for `name`; returns the signalled pid or -1.
/// Best effort: used by stop/cleanup paths, which must never fail.
pub fn stop_viewer(store: &Store, name: &str) -> i32 {
    let pid = running_pid(store, name);
    if pid > 0 {
        kill_viewer(pid);
    }
    let _ = std::fs::remove_file(viewer_pidfile(store, name));
    let _ = std::fs::remove_file(viewer_socket(store, name));
    let _ = std::fs::remove_file(input_socket(store, name));
    pid
}

/// Spawn the detached viewer for `cfg` and wait for its GPU socket.
/// The caller treats an error as a warning: display must never block boot.
pub fn start_viewer(store: &Store, cfg: &Config) -> Result<i32, String> {
    let existing = running_pid(store, &cfg.name);
    if existing > 0 {
        return Ok(existing);
    }
    let dir = store.runtime_dir(&cfg.name);
    if !util::ensure_dir(&dir) {
        return Err("cannot create runtime directory".to_string());
    }
    let _ = std::fs::remove_file(viewer_pidfile(store, &cfg.name));
    // A socket left by a dead viewer would make the readiness check lie.
    let _ = std::fs::remove_file(viewer_socket(store, &cfg.name));
    let _ = std::fs::remove_file(input_socket(store, &cfg.name));

    let x11 = resolve_x11_target(&cfg.display_x11).ok_or_else(|| {
        if cfg.display_x11.is_empty() {
            "no X11 socket found (start Termux:X11 or set display.x11_display)".to_string()
        } else {
            format!(
                "X11 target not found: {} (start Termux:X11 or fix display.x11_display)",
                cfg.display_x11
            )
        }
    })?;
    // Validate the size here: the viewer would only fail in its log.
    let (width, height) = parse_size(&cfg.display_size)?;

    let logpath = viewer_logfile(store, &cfg.name);
    let log_c = CString::new(logpath.as_os_str().as_bytes()).unwrap_or_default();
    let log = unsafe { ffi::open(log_c.as_ptr(), O_WRONLY | O_CREAT | O_APPEND, 0o600u32) };
    if log < 0 {
        return Err(format!("cannot open {}", logpath.display()));
    }

    // Everything the child needs is prepared before fork: only
    // async-signal-safe work happens afterwards.
    let exe = CString::new("/proc/self/exe").unwrap();
    let argv: Vec<CString> = [
        b"uml4t".to_vec(),
        VIEWER_CMD.as_bytes().to_vec(),
        cfg.name.as_bytes().to_vec(),
        format!("{width}x{height}").into_bytes(),
        x11.as_os_str().as_bytes().to_vec(),
    ]
    .iter()
    .map(|v| CString::new(v.as_slice()).unwrap_or_default())
    .collect();
    let mut av: Vec<*const c_char> = argv.iter().map(|c| c.as_ptr()).collect();
    av.push(std::ptr::null());
    let devnull = CString::new("/dev/null").unwrap();

    let pid = unsafe { ffi::fork() };
    if pid < 0 {
        unsafe {
            ffi::close(log);
        }
        return Err("cannot fork the display viewer".to_string());
    }
    if pid == 0 {
        unsafe {
            ffi::setsid();
            let nullfd = ffi::open(devnull.as_ptr(), O_RDONLY);
            if nullfd >= 0 {
                ffi::dup2(nullfd, STDIN_FILENO);
                if nullfd > 2 {
                    ffi::close(nullfd);
                }
            }
            ffi::dup2(log, STDOUT_FILENO);
            ffi::dup2(log, STDERR_FILENO);
            if log > 2 {
                ffi::close(log);
            }
            ffi::execv(exe.as_ptr(), av.as_ptr());
            ffi::_exit(127);
        }
    }
    unsafe {
        ffi::close(log);
    }

    // Ready once the kernel can connect; abort early if the viewer died.
    let sock = viewer_socket(store, &cfg.name);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if sock.exists() {
            break;
        }
        let mut st = 0;
        if unsafe { ffi::waitpid(pid, &mut st, WNOHANG) } == pid {
            return Err(format!(
                "display viewer exited during startup (see {})",
                logpath.display()
            ));
        }
        if Instant::now() >= deadline {
            unsafe {
                ffi::kill(pid, SIGKILL);
                ffi::waitpid(pid, &mut st, 0);
            }
            return Err(format!(
                "display viewer did not create {} (see {})",
                sock.display(),
                logpath.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let pidfile = viewer_pidfile(store, &cfg.name);
    if !util::write_file(&pidfile, format!("{pid}\n").as_bytes(), 0o644) {
        unsafe {
            ffi::kill(pid, SIGTERM);
        }
        return Err(format!("cannot write {}", pidfile.display()));
    }
    Ok(pid)
}

/// Hidden command entry point: `uml4t __display-viewer ...`.
pub fn viewer_main(args: &[String]) -> i32 {
    match viewer_run(args) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("display viewer: {e}");
            1
        }
    }
}

/// Create the runtime directory and unlink stale socket files before the
/// viewer binds them. The viewer can be started directly (without
/// `start_viewer` having prepared anything), and a viewer stopped with
/// SIGTERM leaves its sockets behind.
fn prepare_viewer_runtime(dir: &Path, sockets: &[&Path]) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    for path in sockets {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot remove stale {}: {e}", path.display())),
        }
    }
    Ok(())
}

fn viewer_run(args: &[String]) -> Result<(), String> {
    if args.len() < 3 {
        return Err("usage: __display-viewer <instance> <WxH> <x11-socket>".to_string());
    }
    let instance = &args[0];
    let (width, height) = parse_size(&args[1])?;
    let x11 = Path::new(&args[2]);
    let store = Store::new()?;
    let runtime = store.runtime_dir(instance);
    let sock = viewer_socket(&store, instance);
    let input_sock = input_socket(&store, instance);

    // The window must exist before the kernel can connect to the socket.
    let mut window = Window::connect(x11, width, height)?;
    // Do this even when start_viewer spawned us: it is cheap and keeps a
    // direct invocation working without a pre-created runtime directory.
    prepare_viewer_runtime(&runtime, &[&sock, &input_sock])?;
    // Bind the input socket first: once gpu.sock exists (the readiness signal
    // used by start_viewer) both backends are listening.
    let input_listener = UnixListener::bind(&input_sock)
        .map_err(|e| format!("cannot bind {}: {e}", input_sock.display()))?;
    let listener = UnixListener::bind(&sock)
        .map_err(|e| format!("cannot bind {}: {e}", sock.display()))?;
    eprintln!(
        "display viewer: {width}x{height} on {} (gpu {}, input {})",
        x11.display(),
        sock.display(),
        input_sock.display()
    );

    let gpu = Arc::new(Mutex::new(GpuState::with_display_size(
        width as u32,
        height as u32,
    )));
    let server_gpu = Arc::clone(&gpu);
    let server = std::thread::spawn(move || VhostUserBackend::serve_shared(listener, server_gpu));

    // The vhost-user control plane and the X11 loop share one input buffer:
    // the X11 side pushes events and wakes the backend thread, which moves
    // them into the guest's event queue (also on buffer kicks).
    let (mut input, input_wake) = input::input_channel();
    let _input_server = std::thread::spawn(move || {
        if let Err(e) = input::InputServer::serve(input_listener, input_wake) {
            eprintln!("display viewer: input backend: {e}");
        }
    });

    let mut translator = InputTranslator::new();
    loop {
        let frame = gpu.lock().unwrap().take_present();
        let presented = frame.is_some();
        if let Some(frame) = frame {
            let bgra = rgba_to_bgra(&frame.pixels);
            let rect = (
                frame.rect.x as u16,
                frame.rect.y as u16,
                frame.rect.width as u16,
                frame.rect.height as u16,
            );
            window.present(&bgra, rect)?;
            window.flush()?;
        }
        let events = window.poll_events();
        let had_events = !events.is_empty();
        if had_events {
            for event in events {
                translator.translate(event, &mut |ev_type, code, value| {
                    input.push(ev_type, code, value);
                });
            }
            input.flush();
        }
        if server.is_finished() {
            break;
        }
        // Sleep only when idle: a frame stream or pending input must not be
        // throttled by the poll interval, while an idle viewer must not spin.
        if !presented && !had_events {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_file(&input_sock);
    // The input backend may still be blocked in accept() when no guest ever
    // connected; the process exits right after this function, so it is simply
    // detached instead of joined.
    drop(_input_server);
    match server.join() {
        Ok(result) => result,
        Err(_) => Err("vhost-user server thread panicked".to_string()),
    }
}

/// Translates X11 events into evdev events for the combined virtio-input
/// device, keeping the pointer position needed for relative motion.
struct InputTranslator {
    last: Option<(i16, i16)>,
}

impl InputTranslator {
    fn new() -> Self {
        Self { last: None }
    }

    fn translate(&mut self, event: XEvent, push: &mut dyn FnMut(u16, u16, u32)) {
        match event {
            XEvent::Key { pressed, keycode } => {
                // Xorg keycodes follow evdev: evdev_code = X11 keycode - 8.
                if keycode >= 8 {
                    push(input::EV_KEY, u16::from(keycode - 8), u32::from(pressed));
                }
            }
            XEvent::Button { pressed, button, .. } => match button {
                // X11 buttons: 1 left, 2 middle, 3 right.
                1 => push(input::EV_KEY, input::BTN_LEFT, u32::from(pressed)),
                2 => push(input::EV_KEY, input::BTN_MIDDLE, u32::from(pressed)),
                3 => push(input::EV_KEY, input::BTN_RIGHT, u32::from(pressed)),
                // Wheel buttons only generate one event, on press.
                4 if pressed => push(input::EV_REL, input::REL_WHEEL, 1),
                5 if pressed => push(input::EV_REL, input::REL_WHEEL, (-1i32) as u32),
                _ => {}
            },
            XEvent::Motion { x, y } => {
                if let Some((last_x, last_y)) = self.last {
                    let dx = i32::from(x) - i32::from(last_x);
                    let dy = i32::from(y) - i32::from(last_y);
                    if dx != 0 {
                        push(input::EV_REL, input::REL_X, dx as u32);
                    }
                    if dy != 0 {
                        push(input::EV_REL, input::REL_Y, dy as u32);
                    }
                }
                self.last = Some((x, y));
            }
            XEvent::Expose { .. } => {}
            XEvent::Configure { w, h } => {
                eprintln!("display viewer: window resized to {w}x{h} (frame size unchanged)");
            }
            XEvent::Other => {}
        }
    }
}

// ---------------------------------------------------------------------------
// tests (pure encoding only; the live test runs against X0 manually)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_table_layout() {
        let cmds = frame_commands(640, 480, 640 * 480 * 4);
        assert_eq!(cmds.len(), 4);
        let table = encode_descriptor_table(&cmds);
        assert_eq!(table.len(), 4 * 3 * 16);

        // Chain 0: header (read, next 1), payload (read, next 2), response (write).
        let desc = |i: usize| {
            let off = i * 16;
            (
                u64::from_le_bytes(table[off..off + 8].try_into().unwrap()),
                u32::from_le_bytes(table[off + 8..off + 12].try_into().unwrap()),
                u16::from_le_bytes(table[off + 12..off + 14].try_into().unwrap()),
                u16::from_le_bytes(table[off + 14..off + 16].try_into().unwrap()),
            )
        };
        assert_eq!(
            desc(0),
            (chain_layout(0).header_addr, CTRL_HDR_LEN, DESC_F_NEXT, 1)
        );
        assert_eq!(
            desc(1),
            (chain_layout(0).payload_addr, cmds[0].payload.len() as u32, DESC_F_NEXT, 2)
        );
        assert_eq!(
            desc(2),
            (chain_layout(0).response_addr, RESPONSE_LEN, DESC_F_WRITE, 0)
        );
        // Chain 1 starts at descriptor 3 with head 3.
        assert_eq!(desc(3).0, chain_layout(1).header_addr);
        assert_eq!(desc(3).3, 4);
        // Responses are writable in every chain.
        assert_eq!(desc(5).2, DESC_F_WRITE);
        assert_eq!(desc(11).2, DESC_F_WRITE);
        assert_eq!(desc(11).3, 0);
    }

    #[test]
    fn avail_ring_encoding() {
        let ring = encode_avail_ring(&[0, 3, 6, 9]);
        assert_eq!(ring.len(), 4 + 8 + 2);
        assert_eq!(u16::from_le_bytes(ring[0..2].try_into().unwrap()), 0); // flags
        assert_eq!(u16::from_le_bytes(ring[2..4].try_into().unwrap()), 4); // idx
        let heads: Vec<u16> = (0..4)
            .map(|i| u16::from_le_bytes(ring[4 + i * 2..6 + i * 2].try_into().unwrap()))
            .collect();
        assert_eq!(heads, vec![0, 3, 6, 9]);
        assert_eq!(u16::from_le_bytes(ring[12..14].try_into().unwrap()), 0); // used_event
    }

    #[test]
    fn payload_encodings() {
        let create = create_2d_payload(1, VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM, 640, 480);
        assert_eq!(create.len(), 16);
        assert_eq!(u32::from_le_bytes(create[0..4].try_into().unwrap()), 1);
        assert_eq!(
            u32::from_le_bytes(create[4..8].try_into().unwrap()),
            VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM
        );
        assert_eq!(u32::from_le_bytes(create[8..12].try_into().unwrap()), 640);
        assert_eq!(u32::from_le_bytes(create[12..16].try_into().unwrap()), 480);

        let attach = attach_backing_payload(1, PIXEL_BASE, 0x1234);
        assert_eq!(attach.len(), 24);
        assert_eq!(u32::from_le_bytes(attach[4..8].try_into().unwrap()), 1); // nr_entries
        assert_eq!(
            u64::from_le_bytes(attach[8..16].try_into().unwrap()),
            PIXEL_BASE
        );
        assert_eq!(u32::from_le_bytes(attach[16..20].try_into().unwrap()), 0x1234);

        let transfer = transfer_payload((0, 0, 640, 480), 0, 1);
        assert_eq!(transfer.len(), 32);
        assert_eq!(u32::from_le_bytes(transfer[8..12].try_into().unwrap()), 640);
        assert_eq!(u64::from_le_bytes(transfer[16..24].try_into().unwrap()), 0); // offset
        assert_eq!(u32::from_le_bytes(transfer[24..28].try_into().unwrap()), 1);

        let flush = flush_payload((0, 0, 640, 480), 1);
        assert_eq!(flush.len(), 24);
        assert_eq!(u32::from_le_bytes(flush[8..12].try_into().unwrap()), 640);
        assert_eq!(u32::from_le_bytes(flush[12..16].try_into().unwrap()), 480);
        assert_eq!(u32::from_le_bytes(flush[16..20].try_into().unwrap()), 1);
    }

    #[test]
    fn headers_match_command_kinds() {
        let cmds = frame_commands(8, 8, 8 * 8 * 4);
        let headers = encode_headers(&cmds);
        assert_eq!(headers.len(), 4);
        for (i, (addr, bytes)) in headers.iter().enumerate() {
            assert_eq!(*addr, chain_layout(i).header_addr);
            assert_eq!(bytes.len(), CTRL_HDR_LEN as usize);
            assert_eq!(
                u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
                cmds[i].kind
            );
        }
        assert_eq!(
            u32::from_le_bytes(headers[3].1[0..4].try_into().unwrap()),
            VIRTIO_GPU_CMD_RESOURCE_FLUSH
        );
    }

    #[test]
    fn gpu_backend_produces_present() {
        let sock = std::env::temp_dir().join(format!(
            "uml4t-display-test-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let gpu = Arc::new(Mutex::new(GpuState::with_display_size(64, 48)));
        let server_gpu = Arc::clone(&gpu);
        let server =
            std::thread::spawn(move || VhostUserBackend::serve_shared(listener, server_gpu));

        let (w, h) = (64u32, 48u32);
        let mut client = MockClient::connect(&sock).unwrap();
        client.handshake().unwrap();
        let pixels = test_pattern(w, h, 1);
        let cmds = frame_commands(w, h, pixels.len() as u32);
        client.submit(&cmds, &pixels).unwrap();

        // The present frame is queued before its used-ring entry is published,
        // so poll both: reading the used index too early races the backend.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut presented = None;
        let mut used_idx = 0u16;
        while Instant::now() < deadline {
            if presented.is_none() {
                presented = gpu.lock().unwrap().take_present();
            }
            let mut idx = [0u8; 2];
            client.mem.read_exact_at(&mut idx, USED_RING + 2).unwrap();
            used_idx = u16::from_le_bytes(idx);
            if presented.is_some() && used_idx == cmds.len() as u16 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        // Diagnostics: used-ring entries and response kinds.
        let mut used_entries = Vec::new();
        for i in 0..cmds.len() {
            let mut entry = [0u8; 8];
            client
                .mem
                .read_exact_at(&mut entry, USED_RING + 4 + i as u64 * 8)
                .unwrap();
            used_entries.push((
                u32::from_le_bytes(entry[0..4].try_into().unwrap()),
                u32::from_le_bytes(entry[4..8].try_into().unwrap()),
            ));
        }
        let mut kinds = Vec::new();
        for i in 0..cmds.len() {
            let mut kind = [0u8; 4];
            client
                .mem
                .read_exact_at(&mut kind, chain_layout(i).response_addr)
                .unwrap();
            kinds.push(u32::from_le_bytes(kind));
        }
        drop(client);
        let served = server.join().unwrap();
        let _ = std::fs::remove_file(&sock);
        assert!(served.is_ok(), "{served:?}");
        assert_eq!(
            used_idx,
            cmds.len() as u16,
            "used entries {used_entries:?} response kinds {kinds:?}"
        );
        let frame = presented.unwrap_or_else(|| {
            panic!("no present; used entries {used_entries:?} response kinds {kinds:?}")
        });
        assert_eq!(frame.rect.width, w);
        assert_eq!(frame.rect.height, h);
        assert_eq!(frame.pixels, pixels);
    }

    #[test]
    fn pattern_and_bgra_conversion() {
        let pattern = test_pattern(8, 4, 0);
        assert_eq!(pattern.len(), 8 * 4 * 4);
        // One pixel per bar across the width.
        for x in 0..8 {
            assert_eq!(&pattern[x * 4..x * 4 + 4], &BAR_COLORS_RGBA[x]);
        }
        // A shifted frame differs from the first one.
        assert_ne!(test_pattern(8, 4, 0), test_pattern(8, 4, 1));
        // Width 8 and frame 8 wrap back to the start.
        assert_eq!(test_pattern(8, 4, 0), test_pattern(8, 4, 8));

        let rgba = [1u8, 2, 3, 255, 10, 20, 30, 40];
        assert_eq!(rgba_to_bgra(&rgba), vec![3, 2, 1, 0, 30, 20, 10, 0]);
    }

    #[test]
    fn viewer_paths_and_pidfile_naming() {
        let store = Store::from_root(PathBuf::from("/tmp/u4t-display"));
        assert_eq!(
            viewer_pidfile(&store, "dev"),
            PathBuf::from("/tmp/u4t-display/instances/dev/run/display.pid")
        );
        assert_eq!(
            viewer_logfile(&store, "dev"),
            PathBuf::from("/tmp/u4t-display/instances/dev/run/display.log")
        );
        assert_eq!(
            viewer_socket(&store, "dev"),
            PathBuf::from("/tmp/u4t-display/instances/dev/run/gpu.sock")
        );
    }

    #[test]
    fn display_number_and_x11_target_resolution() {
        assert_eq!(parse_display_number("0"), Some(0));
        assert_eq!(parse_display_number(":12"), Some(12));
        assert_eq!(parse_display_number(""), None);
        assert_eq!(parse_display_number(":"), None);
        assert_eq!(parse_display_number(":x"), None);
        assert_eq!(parse_display_number("/tmp/.X11-unix/X0"), None);

        let dir = std::env::temp_dir().join(format!("uml4t-display-x11-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("X0");
        std::fs::write(&sock, b"").unwrap();
        assert_eq!(resolve_x11_target(sock.to_str().unwrap()), Some(sock.clone()));
        assert_eq!(resolve_x11_target("/nonexistent/X0"), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn viewer_arg_parsing_rejects_bad_input() {
        assert!(viewer_run(&[]).unwrap_err().contains("usage"));
        assert_eq!(
            viewer_run(&["dev".to_string(), "10x10".to_string()]).unwrap_err(),
            "usage: __display-viewer <instance> <WxH> <x11-socket>"
        );
        // Size is validated before any X11/store work.
        let err = viewer_run(&[
            "dev".to_string(),
            "nope".to_string(),
            "/tmp/.X11-unix/X0".to_string(),
        ])
        .unwrap_err();
        assert!(err.starts_with("invalid size"), "{err}");
    }

    #[test]
    fn viewer_setup_creates_runtime_dir_and_clears_stale_sockets() {
        use std::os::unix::fs::FileTypeExt;

        let base =
            std::env::temp_dir().join(format!("uml4t-viewer-setup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let runtime = base.join("instances/chk/run");
        let gpu = runtime.join("gpu.sock");
        let input = runtime.join("input.sock");

        // A missing runtime directory is created from scratch.
        assert!(!runtime.exists());
        prepare_viewer_runtime(&runtime, &[&gpu, &input]).unwrap();
        assert!(runtime.is_dir());

        // Plain files left where the sockets were (as after SIGTERM) are
        // unlinked, so the binds below succeed.
        std::fs::write(&gpu, b"stale").unwrap();
        std::fs::write(&input, b"stale").unwrap();
        prepare_viewer_runtime(&runtime, &[&gpu, &input]).unwrap();
        assert!(!gpu.exists());
        assert!(!input.exists());

        let gpu_listener = UnixListener::bind(&gpu).unwrap();
        let input_listener = UnixListener::bind(&input).unwrap();
        assert!(std::fs::symlink_metadata(&gpu)
            .unwrap()
            .file_type()
            .is_socket());
        assert!(std::fs::symlink_metadata(&input)
            .unwrap()
            .file_type()
            .is_socket());
        drop(gpu_listener);
        drop(input_listener);
        let _ = std::fs::remove_dir_all(&base);
    }

    fn translate(t: &mut InputTranslator, event: XEvent) -> Vec<(u16, u16, u32)> {
        let mut out = Vec::new();
        t.translate(event, &mut |ev_type, code, value| out.push((ev_type, code, value)));
        out
    }

    #[test]
    fn x11_events_translate_to_evdev() {
        let mut t = InputTranslator::new();
        // X keycode 38 is evdev 30 (KEY_A).
        assert_eq!(
            translate(&mut t, XEvent::Key { pressed: true, keycode: 38 }),
            vec![(input::EV_KEY, 30, 1)]
        );
        assert_eq!(
            translate(&mut t, XEvent::Key { pressed: false, keycode: 38 }),
            vec![(input::EV_KEY, 30, 0)]
        );
        // Keycodes below 8 have no evdev equivalent.
        assert!(translate(&mut t, XEvent::Key { pressed: true, keycode: 3 }).is_empty());

        // Buttons 1/2/3 are left/middle/right.
        for (button, code) in [(1, input::BTN_LEFT), (2, input::BTN_MIDDLE), (3, input::BTN_RIGHT)]
        {
            assert_eq!(
                translate(&mut t, XEvent::Button { pressed: true, button, x: 0, y: 0 }),
                vec![(input::EV_KEY, code, 1)]
            );
        }
        // Wheel press maps to REL_WHEEL +-1; release is ignored.
        assert_eq!(
            translate(&mut t, XEvent::Button { pressed: true, button: 4, x: 0, y: 0 }),
            vec![(input::EV_REL, input::REL_WHEEL, 1)]
        );
        assert_eq!(
            translate(&mut t, XEvent::Button { pressed: true, button: 5, x: 0, y: 0 }),
            vec![(input::EV_REL, input::REL_WHEEL, u32::MAX)]
        );
        assert!(translate(&mut t, XEvent::Button { pressed: false, button: 4, x: 0, y: 0 })
            .is_empty());

        // The first motion only records the position; deltas follow.
        assert!(translate(&mut t, XEvent::Motion { x: 10, y: 20 }).is_empty());
        assert_eq!(
            translate(&mut t, XEvent::Motion { x: 13, y: 18 }),
            vec![(input::EV_REL, input::REL_X, 3), (input::EV_REL, input::REL_Y, (-2i32) as u32)]
        );
        assert!(translate(&mut t, XEvent::Motion { x: 13, y: 18 }).is_empty());
        assert!(translate(&mut t, XEvent::Expose { x: 0, y: 0, w: 1, h: 1 }).is_empty());
    }

    fn check_memfd_fd(fd: c_int) {
        use std::io::{Read, Seek, SeekFrom, Write};

        extern "C" {
            fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
        }
        const F_GETFD: c_int = 1;
        const FD_CLOEXEC: c_int = 1;

        // SAFETY: F_GETFD only inspects the descriptor flags.
        let fd_flags = unsafe { fcntl(fd, F_GETFD) };
        assert!(fd_flags >= 0, "F_GETFD failed");
        assert_ne!(fd_flags & FD_CLOEXEC, 0, "fd is not CLOEXEC");

        // SAFETY: fd is a fresh owned descriptor returned by the helper.
        let mut file = unsafe { File::from_raw_fd(fd) };
        let payload = b"uml4t shared memory";
        file.write_all(payload).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut read_back = vec![0u8; payload.len()];
        file.read_exact(&mut read_back).unwrap();
        assert_eq!(read_back.as_slice(), payload.as_slice());
        file.seek(SeekFrom::Start(6)).unwrap();
        let mut tail = String::new();
        file.read_to_string(&mut tail).unwrap();
        assert_eq!(tail, "shared memory");
    }

    #[test]
    fn memfd_compat_fd_is_cloexec_and_seekable() {
        let fd = memfd_create_compat(b"uml4t-test", MFD_CLOEXEC);
        assert!(fd >= 0, "memfd_create_compat failed");
        check_memfd_fd(fd);
    }

    #[test]
    fn memfd_compat_fallback_fd_is_cloexec_and_seekable() {
        let fd = memfd_create_with(b"uml4t-test", MFD_CLOEXEC, true);
        assert!(fd >= 0, "memfd fallback failed");
        check_memfd_fd(fd);
    }
}
