//! Supervisor, PTY, gvproxy lifecycle and the control socket.
//! Poll-based and single-threaded.

use std::ffi::{c_char, c_int, c_short, c_ulong, c_void, CString, OsString};
use std::io::{IsTerminal, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::arch;
use crate::config::Config;
use crate::store::Store;
use crate::util::{self, info, ok, warn};

const LOG_ROTATE: u64 = 8 * 1024 * 1024;
const DONE_PREFIX: &[u8] = b"__UML4T_DONE_";

/// Supervisor -> EXEC client message when the exec deadline expires. The
/// supervisor closes the socket right after writing it, so the client must
/// recognize it on the stream: EOF alone cannot tell a timeout from a
/// completed command, and a timeout must not be reported as success.
const EXEC_TIMEOUT_MSG: &[u8] = b"\n[uml4t: exec timed out]\n";

const STDIN_FILENO: c_int = 0;
const STDOUT_FILENO: c_int = 1;
const STDERR_FILENO: c_int = 2;

// ---------------------------------------------------------------------------
// libc FFI (std links libc already; no libc crate)
// ---------------------------------------------------------------------------
mod ffi {
    use std::ffi::{c_char, c_int, c_short, c_ulong, c_void};

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct PollFd {
        pub fd: c_int,
        pub events: c_short,
        pub revents: c_short,
    }

    #[repr(C)]
    pub struct SockAddrUn {
        pub sun_family: u16,
        pub sun_path: [c_char; 108],
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct Winsize {
        pub ws_row: u16,
        pub ws_col: u16,
        pub ws_xpixel: u16,
        pub ws_ypixel: u16,
    }

    // Verified against the Termux/bionic headers on device:
    // sizeof(struct termios) == 36, c_cc at offset 17 (NCCS == 19).
    #[cfg(target_os = "android")]
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Termios {
        pub c_iflag: u32,
        pub c_oflag: u32,
        pub c_cflag: u32,
        pub c_lflag: u32,
        pub c_line: u8,
        pub c_cc: [u8; 19],
    }

    #[cfg(not(target_os = "android"))]
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Termios {
        pub c_iflag: u32,
        pub c_oflag: u32,
        pub c_cflag: u32,
        pub c_lflag: u32,
        pub c_line: u8,
        pub c_cc: [u8; 32],
        pub c_ispeed: u32,
        pub c_ospeed: u32,
    }

    impl Default for Termios {
        fn default() -> Self {
            unsafe { std::mem::zeroed() }
        }
    }

    // bionic LP64: sizeof(struct sigaction) == 32, flags at 0, handler at 8,
    // mask at 16, restorer at 24 (probed on device).
    #[cfg(target_os = "android")]
    #[repr(C)]
    pub struct SigAction {
        pub sa_flags: c_int,
        pub _pad: c_int,
        pub sa_handler: usize,
        pub sa_mask: u64,
        pub sa_restorer: usize,
    }

    #[cfg(not(target_os = "android"))]
    #[repr(C)]
    pub struct SigAction {
        pub sa_handler: usize,
        pub sa_mask: [u64; 16],
        pub sa_flags: c_int,
        pub _pad: c_int,
        pub sa_restorer: usize,
    }

    impl Default for SigAction {
        fn default() -> Self {
            unsafe { std::mem::zeroed() }
        }
    }

    #[repr(C)]
    pub struct SockAddr {
        pub sa_family: u16,
        pub sa_data: [u8; 14],
    }

    extern "C" {
        pub fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
        pub fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
        pub fn close(fd: c_int) -> c_int;
        pub fn poll(fds: *mut PollFd, nfds: u32, timeout: c_int) -> c_int;
        pub fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
        pub fn socket(domain: c_int, ty: c_int, protocol: c_int) -> c_int;
        pub fn connect(sockfd: c_int, addr: *const SockAddr, addrlen: u32) -> c_int;
        pub fn bind(sockfd: c_int, addr: *const SockAddr, addrlen: u32) -> c_int;
        pub fn listen(sockfd: c_int, backlog: c_int) -> c_int;
        pub fn accept4(sockfd: c_int, addr: *mut SockAddr, addrlen: *mut u32, flags: c_int) -> c_int;
        pub fn unlink(path: *const c_char) -> c_int;
        pub fn chmod(path: *const c_char, mode: u32) -> c_int;
        pub fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
        pub fn isatty(fd: c_int) -> c_int;
        pub fn tcgetattr(fd: c_int, t: *mut Termios) -> c_int;
        pub fn tcsetattr(fd: c_int, act: c_int, t: *const Termios) -> c_int;
        pub fn cfmakeraw(t: *mut Termios);
        pub fn forkpty(
            amaster: *mut c_int,
            name: *mut c_char,
            termp: *const Termios,
            winp: *const Winsize,
        ) -> c_int;
        pub fn fork() -> c_int;
        pub fn execv(path: *const c_char, argv: *const *const c_char) -> c_int;
        pub fn _exit(code: c_int) -> !;
        pub fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
        pub fn kill(pid: c_int, sig: c_int) -> c_int;
        pub fn pipe2(fds: *mut c_int, flags: c_int) -> c_int;
        pub fn dup2(old: c_int, new: c_int) -> c_int;
        pub fn open(path: *const c_char, flags: c_int, ...) -> c_int;
        pub fn setsid() -> c_int;
        pub fn getppid() -> c_int;
        pub fn getpid() -> c_int;
        pub fn prctl(option: c_int, ...) -> c_int;
        pub fn setenv(name: *const c_char, value: *const c_char, overwrite: c_int) -> c_int;
        pub fn sigaction(sig: c_int, act: *const SigAction, old: *mut SigAction) -> c_int;
        pub fn signal(sig: c_int, handler: usize) -> usize;
    }
}

use ffi::{PollFd, SockAddrUn, Termios, Winsize};

const AF_UNIX: c_int = 1;
const SOCK_STREAM: c_int = 1;
const SOCK_CLOEXEC: c_int = 0o2000000;
const SOCK_NONBLOCK: c_int = 0o4000;
const POLLIN: c_short = 0x001;
const POLLOUT: c_short = 0x004;
const POLLERR: c_short = 0x008;
const POLLHUP: c_short = 0x010;
const WNOHANG: c_int = 1;
const SIGCHLD: c_int = 17;
const SIGKILL: c_int = 9;
const SIGTERM: c_int = 15;
const SIGINT: c_int = 2;
const SIGHUP: c_int = 1;
const SIGWINCH: c_int = 28;
const SA_NOCLDSTOP: c_int = 1;
const SIG_DFL: usize = 0;
const F_GETFL: c_int = 3;
const F_SETFL: c_int = 4;
const O_NONBLOCK: c_int = 0o4000;
const O_CLOEXEC: c_int = 0o2000000;
const O_RDONLY: c_int = 0;
const O_RDWR: c_int = 2;
const O_WRONLY: c_int = 1;
const O_CREAT: c_int = 0o100;
const O_APPEND: c_int = 0o2000;
const TIOCGWINSZ: c_ulong = 0x5413;
const TIOCSWINSZ: c_ulong = 0x5414;
const TCSANOW: c_int = 0;
const PR_SET_PDEATHSIG: c_int = 1;
const EINTR: i32 = 4;
const EAGAIN: i32 = 11;
const ECHILD: i32 = 10;

// ---------------------------------------------------------------------------
// small helpers
// ---------------------------------------------------------------------------
fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// C atoi on raw bytes: optional sign plus leading digits, 0 when none.
fn atoi_bytes(b: &[u8]) -> i32 {
    let mut i = 0usize;
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
        i += 1;
    }
    let mut sign = 1i64;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        if b[i] == b'-' {
            sign = -1;
        }
        i += 1;
    }
    let mut v: i64 = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        v = v.wrapping_mul(10).wrapping_add((b[i] - b'0') as i64);
        i += 1;
    }
    v.wrapping_mul(sign) as i32
}

/// C++ uses `path.c_str()`: raw filesystem bytes, never a lossy UTF-8 string.
fn cpath(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).unwrap_or_else(|_| CString::new("").unwrap())
}

/// `prefix + raw path bytes` as an OsString (for gvproxy's unix:// args).
fn os_prefixed(prefix: &[u8], p: &Path) -> OsString {
    let mut v = prefix.to_vec();
    v.extend_from_slice(p.as_os_str().as_bytes());
    OsString::from_vec(v)
}

fn read_fd(fd: c_int, buf: &mut [u8]) -> isize {
    unsafe { ffi::read(fd, buf.as_mut_ptr() as *mut c_void, buf.len()) }
}

fn write_all(fd: c_int, data: &[u8]) -> bool {
    let mut off = 0usize;
    while off < data.len() {
        let w = unsafe {
            ffi::write(
                fd,
                data[off..].as_ptr() as *const c_void,
                data.len() - off,
            )
        };
        if w > 0 {
            off += w as usize;
        } else if w < 0 && errno() == EINTR {
            continue;
        } else if w < 0 && errno() == EAGAIN {
            let mut pfd = PollFd {
                fd,
                events: POLLOUT,
                revents: 0,
            };
            if unsafe { ffi::poll(&mut pfd, 1, 1000) } <= 0 {
                return false;
            }
        } else {
            return false;
        }
    }
    true
}

fn close_fd(fd: c_int) {
    if fd >= 0 {
        unsafe {
            ffi::close(fd);
        }
    }
}

fn set_nonblock(fd: c_int) {
    let fl = unsafe { ffi::fcntl(fd, F_GETFL, 0) };
    if fl >= 0 {
        unsafe {
            ffi::fcntl(fd, F_SETFL, fl | O_NONBLOCK);
        }
    }
}

fn connect_sock(path: &Path) -> c_int {
    let fd = unsafe { ffi::socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return -1;
    }
    let mut a: SockAddrUn = unsafe { std::mem::zeroed() };
    a.sun_family = AF_UNIX as u16;
    let bytes = path.as_os_str().as_bytes();
    let n = bytes.len().min(a.sun_path.len() - 1);
    for (i, b) in bytes[..n].iter().enumerate() {
        a.sun_path[i] = *b as c_char;
    }
    if unsafe {
        ffi::connect(
            fd,
            &a as *const _ as *const ffi::SockAddr,
            std::mem::size_of::<SockAddrUn>() as u32,
        )
    } != 0
    {
        close_fd(fd);
        return -1;
    }
    fd
}

// C waitpid status macros.
fn wifexited(st: c_int) -> bool {
    st & 0x7f == 0
}
fn wexitstatus(st: c_int) -> c_int {
    (st >> 8) & 0xff
}
fn wifsignaled(st: c_int) -> bool {
    (((st & 0x7f) + 1) as i8) >> 1 > 0
}
fn wtermsig(st: c_int) -> c_int {
    st & 0x7f
}

/// C strtol(text, nullptr, 10) for the pid file contents.
fn strtol_prefix(b: &[u8]) -> i64 {
    let mut i = 0usize;
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
        i += 1;
    }
    let mut neg = false;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        neg = b[i] == b'-';
        i += 1;
    }
    let start = i;
    let mut v: i64 = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        v = v.wrapping_mul(10).wrapping_add((b[i] - b'0') as i64);
        i += 1;
    }
    if i == start {
        return 0;
    }
    if neg {
        -v
    } else {
        v
    }
}

// ---------------------------------------------------------------------------
// signals
// ---------------------------------------------------------------------------
static G_CHLD: AtomicBool = AtomicBool::new(false);
static G_TERM: AtomicBool = AtomicBool::new(false);
static G_WINCH: AtomicBool = AtomicBool::new(false);

extern "C" fn on_chld(_: c_int) {
    G_CHLD.store(true, Ordering::SeqCst);
}
extern "C" fn on_term(_: c_int) {
    G_TERM.store(true, Ordering::SeqCst);
}
extern "C" fn on_winch(_: c_int) {
    G_WINCH.store(true, Ordering::SeqCst);
}

fn install_signals() {
    unsafe {
        let mut sa = ffi::SigAction::default();
        sa.sa_handler = on_chld as extern "C" fn(c_int) as usize;
        sa.sa_flags = SA_NOCLDSTOP;
        ffi::sigaction(SIGCHLD, &sa, std::ptr::null_mut());

        sa.sa_handler = on_term as extern "C" fn(c_int) as usize;
        sa.sa_flags = 0;
        ffi::sigaction(SIGTERM, &sa, std::ptr::null_mut());
        ffi::sigaction(SIGINT, &sa, std::ptr::null_mut());
        ffi::sigaction(SIGHUP, &sa, std::ptr::null_mut());

        sa.sa_handler = on_winch as extern "C" fn(c_int) as usize;
        ffi::sigaction(SIGWINCH, &sa, std::ptr::null_mut());
    }
}

fn reset_signals() {
    unsafe {
        ffi::signal(SIGCHLD, SIG_DFL);
        ffi::signal(SIGTERM, SIG_DFL);
        ffi::signal(SIGINT, SIG_DFL);
        ffi::signal(SIGHUP, SIG_DFL);
        ffi::signal(SIGWINCH, SIG_DFL);
    }
    G_CHLD.store(false, Ordering::SeqCst);
    G_TERM.store(false, Ordering::SeqCst);
    G_WINCH.store(false, Ordering::SeqCst);
}

// ---------------------------------------------------------------------------
// runtime paths and liveness
// ---------------------------------------------------------------------------
#[derive(Clone, Debug)]
pub struct RuntimePaths {
    pub dir: PathBuf,
    pub sock: PathBuf,
    pub logfile: PathBuf,
    pub pidfile: PathBuf,
    pub guestpid: PathBuf,
    pub modefile: PathBuf,
    pub bess: PathBuf,
    pub gvproxy_sock: PathBuf,
    pub gvproxy_log: PathBuf,
    pub gvproxy_pid: PathBuf,
    pub gvproxy_config: PathBuf,
}

pub fn runtime_paths(store: &Store, name: &str) -> RuntimePaths {
    let dir = store.runtime_dir(name);
    RuntimePaths {
        sock: dir.join("control.sock"),
        logfile: store.instance_dir(name).join("console.log"),
        pidfile: dir.join("supervisor.pid"),
        guestpid: dir.join("guest.pid"),
        modefile: dir.join("mode"),
        bess: dir.join("bess.sock"),
        gvproxy_sock: dir.join("gvproxy.sock"),
        gvproxy_log: dir.join("gvproxy.log"),
        gvproxy_pid: dir.join("gvproxy.pid"),
        gvproxy_config: dir.join("gvproxy.yaml"),
        dir,
    }
}

/// Returns (active, supervisor pid, guest pid). Pids are `None` where the C++
/// writes -1 (not alive).
pub fn runtime_active(store: &Store, name: &str) -> (bool, Option<i32>, Option<i32>) {
    let r = runtime_paths(store, name);
    let s = util::read_pid(&r.pidfile);
    let g = util::read_pid(&r.guestpid);
    let s_alive = s > 0
        && util::pid_alive(s)
        && (util::process_matches(s, "uml4t") || util::process_matches(s, arch::KERNEL_ASSET));
    let g_alive = g > 0 && util::pid_alive(g) && util::process_matches(g, arch::KERNEL_ASSET);
    (
        s_alive || g_alive,
        if s_alive { Some(s) } else { None },
        if g_alive { Some(g) } else { None },
    )
}

fn pid_is_gvproxy(pid: i32, rp: &RuntimePaths) -> bool {
    if pid <= 1 {
        return false;
    }
    let mut found = false;
    let cmd = util::read_file_bytes(Path::new(&format!("/proc/{pid}/cmdline")), Some(&mut found));
    if !found {
        return false;
    }
    let contains = |needle: &[u8]| {
        needle.is_empty() || cmd.windows(needle.len()).any(|w| w == needle)
    };
    contains(b"gvproxy") && contains(rp.dir.as_os_str().as_bytes())
}

/// Remove sockets/pidfiles left by a dead supervisor and stop a recorded
/// gvproxy that survived it.
pub fn cleanup_orphan_runtime(store: &Store, name: &str) {
    let rp = runtime_paths(store, name);
    let pid = util::read_pid(&rp.gvproxy_pid);
    if pid_is_gvproxy(pid, &rp) {
        unsafe {
            ffi::kill(pid, SIGTERM);
        }
        let mut i = 0;
        while i < 20 && pid_is_gvproxy(pid, &rp) {
            std::thread::sleep(Duration::from_millis(100));
            i += 1;
        }
        if pid_is_gvproxy(pid, &rp) {
            unsafe {
                ffi::kill(pid, SIGKILL);
            }
        }
    }
    for p in [
        &rp.bess,
        &rp.gvproxy_sock,
        &rp.gvproxy_pid,
        &rp.gvproxy_config,
        &rp.sock,
        &rp.pidfile,
        &rp.guestpid,
        &rp.modefile,
    ] {
        let _ = std::fs::remove_file(p);
    }
    // Detached X11 bridge children of an earlier CLI invocation.
    crate::x11::stop_all(store, name);
    // Detached display viewer (and its GPU socket) of an earlier invocation.
    crate::display::stop_viewer(store, name);
    // Detached Vulkan-RPC daemon of an earlier invocation.
    crate::gpu::stop_daemon(store, name);
}

// ---------------------------------------------------------------------------
// supervisor
// ---------------------------------------------------------------------------
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ClientMode {
    Handshake,
    Attach,
    Exec,
}

struct Client {
    mode: ClientMode,
    fd: c_int,
    hs: Vec<u8>,
    acc: Vec<u8>,
    /// Exec only: how much of `acc` the done-marker scan has covered. Bytes
    /// before this cursor cannot start a marker any more (see
    /// `DONE_SCAN_OVERLAP`), so each console chunk is scanned once instead of
    /// rescanning the whole accumulator.
    scanned: usize,
    deadline: Instant,
}

impl Client {
    fn new(fd: c_int) -> Client {
        Client {
            mode: ClientMode::Handshake,
            fd,
            hs: Vec::new(),
            acc: Vec::new(),
            scanned: 0,
            deadline: Instant::now(),
        }
    }
}

struct Supervisor<'a> {
    store: &'a Store,
    cfg: Config,
    fg: bool,
    rp: RuntimePaths,

    master: c_int,
    listener: c_int,
    logfd: c_int,
    child: i32,
    gvproxy: i32,
    stopping: bool,
    child_exited: bool,
    child_status: c_int,
    term_sent: bool,
    stop_deadline: Instant,
    kill_deadline: Instant,
    exec_busy: bool,

    saved_tty: Termios,
    raw_tty: bool,
    clients: Vec<Client>,

    /// Test-only injection point for the PTY child argv. `None` in production,
    /// where `Store::kernel_argv` is used exactly like the C++.
    kernel_argv_override: Option<Vec<String>>,
}

fn gvproxy_yaml(cfg: &Config, rp: &RuntimePaths, port: i32) -> String {
    let mut y = String::new();
    y += &format!("listen:\n  - unix://{}\n", rp.gvproxy_sock.display());
    y += &format!("interfaces:\n  bess: unixpacket://{}\n", rp.bess.display());
    y += "stack:\n";
    y += "  subnet: 192.168.127.0/24\n";
    y += "  gatewayIP: 192.168.127.1\n";
    y += "  deviceIP: 192.168.127.2\n";
    y += "  hostIP: 192.168.127.254\n";
    y += "  gatewayMacAddress: 5a:94:ef:e4:0c:dd\n";
    y += "  dns:\n";
    y += "    - name: containers.internal.\n      protected: true\n      records:\n";
    y += "        - name: gateway\n          ip: 192.168.127.1\n";
    y += "        - name: host\n          ip: 192.168.127.254\n";
    y += "    - name: docker.internal.\n      protected: true\n      records:\n";
    y += "        - name: gateway\n          ip: 192.168.127.1\n";
    y += "        - name: host\n          ip: 192.168.127.254\n";
    y += "  dnsSearchDomains:\n    - containers.internal\n    - docker.internal\n";
    y += "  forwards:\n";
    y += &format!("    \"127.0.0.1:{port}\": \"192.168.127.2:22\"\n");
    for r in &cfg.forwards {
        // gvproxy has no http protocol: http forwards over TCP. Only udp
        // gets the `udp:` prefix on the local address.
        let local = if r.transport() == "udp" {
            format!("udp:{}:{}", r.host, r.host_port)
        } else {
            format!("{}:{}", r.host, r.host_port)
        };
        y += &format!("    \"{local}\": \"192.168.127.2:{}\"\n", r.guest_port);
    }
    y += "  nat:\n    \"192.168.127.254\": \"127.0.0.1\"\n";
    y += "  gatewayVirtualIPs:\n    - 192.168.127.254\n";
    y += "  dhcpStaticLeases:\n    \"192.168.127.2\": \"5a:94:ef:e4:0c:ee\"\n";
    y
}

fn rotate_console_log(logfile: &Path) {
    if util::file_size(logfile) > LOG_ROTATE {
        let mut name = logfile.as_os_str().to_os_string();
        name.push(".1");
        let rotated = PathBuf::from(name);
        let _ = std::fs::remove_file(&rotated);
        let _ = std::fs::rename(logfile, &rotated);
    }
}

fn find_done_marker(s: &[u8]) -> Option<(usize, usize)> {
    let pre = DONE_PREFIX;
    let mut pos = 0usize;
    while pos + pre.len() <= s.len() {
        let rel = match s[pos..].windows(pre.len()).position(|w| w == pre) {
            Some(r) => r,
            None => return None,
        };
        let p = pos + rel;
        let mut i = p + pre.len();
        let d0 = i;
        while i < s.len() && s[i].is_ascii_digit() {
            i += 1;
        }
        // A pid is a 32-bit int: a longer digit run is a forged/coincidental
        // prefix, not a marker. DONE_SCAN_OVERLAP relies on this bound.
        if i > d0
            && i - d0 <= DONE_MAX_PID_DIGITS
            && i + 2 <= s.len()
            && s[i] == b'_'
            && s[i + 1] == b'_'
        {
            return Some((p, i + 2));
        }
        pos = p + pre.len();
    }
    None
}

/// Maximum digits of a shell `$$` pid (pid_t is a 32-bit signed int).
const DONE_MAX_PID_DIGITS: usize = 10;

/// Bytes kept in front of the cursor between scans: the longest prefix of a
/// done marker that can still be completed by a later console chunk (marker
/// prefix + pid digits + one trailing `_`), rounded up by one byte.
const DONE_SCAN_OVERLAP: usize = DONE_PREFIX.len() + DONE_MAX_PID_DIGITS + 2;

/// Incremental form of [`find_done_marker`] for the exec accumulator.
///
/// `scanned` is the first byte that may still start a marker; after a failed
/// search it advances to the end of `acc`, keeping [`DONE_SCAN_OVERLAP`] bytes
/// of overlap so a marker split across console chunks is still recognized.
/// The returned indices are absolute positions in `acc`, and the first valid
/// marker is the same one a full rescan would find.
fn scan_done_marker(acc: &[u8], scanned: &mut usize) -> Option<(usize, usize)> {
    let from = (*scanned).min(acc.len());
    if let Some((start, end)) = find_done_marker(&acc[from..]) {
        return Some((from + start, from + end));
    }
    *scanned = acc.len().saturating_sub(DONE_SCAN_OVERLAP);
    None
}

impl<'a> Supervisor<'a> {
    fn new(store: &'a Store, cfg: &Config, fg: bool) -> Supervisor<'a> {
        Supervisor {
            store,
            cfg: cfg.clone(),
            fg,
            rp: runtime_paths(store, &cfg.name),
            master: -1,
            listener: -1,
            logfd: -1,
            child: -1,
            gvproxy: -1,
            stopping: false,
            child_exited: false,
            child_status: 0,
            term_sent: false,
            stop_deadline: Instant::now(),
            kill_deadline: Instant::now(),
            exec_busy: false,
            saved_tty: Termios::default(),
            raw_tty: false,
            clients: Vec::new(),
            kernel_argv_override: None,
        }
    }

    fn child_argv(&self) -> Vec<String> {
        match &self.kernel_argv_override {
            Some(v) => v.clone(),
            None => self.store.kernel_argv(&self.cfg),
        }
    }

    fn prepare(&mut self) -> Result<(), String> {
        if runtime_active(self.store, &self.cfg.name).0 {
            return Err("container is already running".to_string());
        }
        if !util::ensure_dir(&self.rp.dir) {
            return Err("cannot create runtime directory".to_string());
        }

        for p in [
            &self.rp.sock,
            &self.rp.pidfile,
            &self.rp.guestpid,
            &self.rp.modefile,
            &self.rp.bess,
            &self.rp.gvproxy_sock,
            &self.rp.gvproxy_pid,
        ] {
            let _ = std::fs::remove_file(p);
        }
        self.store.cleanup_uml_dir(&self.cfg.name);

        rotate_console_log(&self.rp.logfile);
        let log_c = cpath(&self.rp.logfile);
        self.logfd = unsafe {
            ffi::open(
                log_c.as_ptr(),
                O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC,
                0o600u32,
            )
        };
        if self.logfd < 0 {
            return Err("cannot open console log".to_string());
        }

        self.listener = unsafe { ffi::socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0) };
        if self.listener < 0 {
            return Err("cannot create control socket".to_string());
        }
        let mut a: SockAddrUn = unsafe { std::mem::zeroed() };
        a.sun_family = AF_UNIX as u16;
        let sock_bytes = self.rp.sock.as_os_str().as_bytes();
        if sock_bytes.len() >= a.sun_path.len() {
            // C++ embeds the raw path; a Rust String can only carry the
            // lossy form, but the length check itself is byte-exact.
            return Err(format!(
                "runtime path is too long for a Unix socket: {}",
                self.rp.sock.to_string_lossy()
            ));
        }
        for (i, b) in sock_bytes.iter().enumerate() {
            a.sun_path[i] = *b as c_char;
        }
        let sock_c = cpath(&self.rp.sock);
        unsafe {
            ffi::unlink(sock_c.as_ptr());
        }
        if unsafe {
            ffi::bind(
                self.listener,
                &a as *const _ as *const ffi::SockAddr,
                std::mem::size_of::<SockAddrUn>() as u32,
            )
        } != 0
        {
            return Err("cannot bind control socket".to_string());
        }
        unsafe {
            ffi::chmod(sock_c.as_ptr(), 0o600);
        }
        if unsafe { ffi::listen(self.listener, 16) } != 0 {
            return Err("cannot listen on control socket".to_string());
        }
        set_nonblock(self.listener);

        self.start_gvproxy()?;
        install_signals();

        let mut ep = [0 as c_int; 2];
        if unsafe { ffi::pipe2(ep.as_mut_ptr(), O_CLOEXEC) } != 0 {
            return Err("pipe failed".to_string());
        }

        let mut ws = Winsize::default();
        if self.fg && unsafe { ffi::isatty(STDIN_FILENO) } != 0 {
            unsafe {
                ffi::ioctl(STDIN_FILENO, TIOCGWINSZ, &mut ws);
            }
        }

        // Everything the child needs is prepared before forkpty: only
        // async-signal-safe work happens after the fork.
        if let Some(share) = self.store.host_share(&self.cfg) {
            let path = share.to_string_lossy();
            if path.contains(' ') || path.contains(',') {
                return Err(format!(
                    "host share path cannot contain spaces or commas: {}",
                    share.display()
                ));
            }
        }
        let argv: Vec<String> = self.child_argv();
        let argv_c: Vec<CString> = argv
            .iter()
            .map(|s| CString::new(s.as_bytes()).unwrap_or_default())
            .collect();
        let mut av: Vec<*const c_char> = argv_c.iter().map(|c| c.as_ptr()).collect();
        av.push(std::ptr::null());
        let term_key = CString::new("TERM").unwrap();
        let term_val = CString::new("xterm-256color").unwrap();
        // The UML kernel needs a writable TMPDIR, and Android terminals often
        // leave it unset or pointing at a missing directory. Resolve the
        // fallback before forkpty (it may create directories) and export it to
        // the child only, next to TERM.
        let tmp_key = CString::new("TMPDIR").unwrap();
        let tmp_val = if Store::env_tmpdir().is_some() {
            None
        } else {
            let dir = self.store.tmp_dir()?;
            Some(
                CString::new(dir.as_os_str().as_bytes())
                    .map_err(|_| "TMPDIR path contains a NUL byte".to_string())?,
            )
        };

        let pid = unsafe {
            ffi::forkpty(
                &mut self.master as *mut c_int,
                std::ptr::null_mut(),
                std::ptr::null(),
                if ws.ws_row != 0 {
                    &ws as *const Winsize
                } else {
                    std::ptr::null()
                },
            )
        };
        if pid < 0 {
            unsafe {
                ffi::close(ep[0]);
                ffi::close(ep[1]);
            }
            return Err("forkpty failed".to_string());
        }
        if pid == 0 {
            unsafe {
                ffi::close(ep[0]);
                ffi::setenv(term_key.as_ptr(), term_val.as_ptr(), 1);
                if let Some(v) = tmp_val.as_ref() {
                    ffi::setenv(tmp_key.as_ptr(), v.as_ptr(), 1);
                }
                let mut t = Termios::default();
                if ffi::tcgetattr(STDIN_FILENO, &mut t) == 0 {
                    ffi::cfmakeraw(&mut t);
                    ffi::tcsetattr(STDIN_FILENO, TCSANOW, &t);
                }
                ffi::execv(av[0], av.as_ptr());
                let e = errno();
                ffi::write(ep[1], &e as *const i32 as *const c_void, 4);
                ffi::_exit(127);
            }
        }

        unsafe {
            ffi::close(ep[1]);
        }
        let mut err: c_int = 0;
        let n = unsafe { ffi::read(ep[0], &mut err as *mut c_int as *mut c_void, 4) };
        unsafe {
            ffi::close(ep[0]);
        }
        if n == 4 {
            unsafe {
                ffi::kill(pid, SIGKILL);
                let mut st = 0;
                ffi::waitpid(pid, &mut st, 0);
            }
            return Err(format!("cannot execute UML kernel: {}", util::strerror(err)));
        }

        self.child = pid;
        set_nonblock(self.master);

        util::write_file(
            &self.rp.pidfile,
            format!("{}\n", unsafe { ffi::getpid() }).as_bytes(),
            0o644,
        );
        util::write_file(&self.rp.guestpid, format!("{pid}\n").as_bytes(), 0o644);
        util::write_file(
            &self.rp.modefile,
            if self.fg {
                b"foreground\n"
            } else {
                b"detached\n"
            },
            0o644,
        );

        if self.fg {
            if unsafe { ffi::tcgetattr(STDIN_FILENO, &mut self.saved_tty) } != 0 {
                return Err("cannot read terminal settings".to_string());
            }
            let mut t = self.saved_tty;
            unsafe {
                ffi::cfmakeraw(&mut t);
                ffi::tcsetattr(STDIN_FILENO, TCSANOW, &t);
            }
            self.raw_tty = true;
            if ws.ws_row != 0 {
                unsafe {
                    ffi::ioctl(self.master, TIOCSWINSZ, &ws);
                }
            }
        }
        Ok(())
    }

    fn start_gvproxy(&mut self) -> Result<(), String> {
        if !self.cfg.network {
            return Ok(());
        }
        let exe = self.store.gvproxy_path();
        if !exe.exists() {
            return Err("gvproxy is missing (run: uml4t setup)".to_string());
        }

        for p in [
            &self.rp.bess,
            &self.rp.gvproxy_sock,
            &self.rp.gvproxy_pid,
            &self.rp.gvproxy_log,
            &self.rp.gvproxy_config,
        ] {
            let _ = std::fs::remove_file(p);
        }

        let log_c = cpath(&self.rp.gvproxy_log);
        let log = unsafe {
            ffi::open(
                log_c.as_ptr(),
                O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC,
                0o600u32,
            )
        };
        if log < 0 {
            return Err("cannot open gvproxy log".to_string());
        }

        let port = if self.cfg.ssh_port > 0 {
            self.cfg.ssh_port
        } else {
            util::derive_ssh_port(&self.cfg.name)
        };
        let bess_len = self.rp.bess.as_os_str().as_bytes().len();
        let api_len = self.rp.gvproxy_sock.as_os_str().as_bytes().len();
        if bess_len >= 108 || api_len >= 108 {
            close_fd(log);
            return Err(format!(
                "runtime path is too long for gvproxy's Unix sockets: {}",
                self.rp.dir.display()
            ));
        }
        let api = os_prefixed(b"unix://", &self.rp.gvproxy_sock);
        let bess = os_prefixed(b"unixpacket://", &self.rp.bess);

        if !self.cfg.forwards.is_empty()
            && !util::write_file(
                &self.rp.gvproxy_config,
                gvproxy_yaml(&self.cfg, &self.rp, port).as_bytes(),
                0o600,
            )
        {
            close_fd(log);
            return Err(format!(
                "cannot write gvproxy config: {}",
                self.rp.gvproxy_config.display()
            ));
        }

        let os = |s: &str| OsString::from(s);
        let argv: Vec<OsString> = if self.cfg.forwards.is_empty() {
            vec![
                exe.as_os_str().to_owned(),
                os("-listen"),
                api,
                os("-listen-bess"),
                bess,
                os("-ssh-port"),
                os(&port.to_string()),
            ]
        } else {
            vec![
                exe.as_os_str().to_owned(),
                os("-config"),
                self.rp.gvproxy_config.as_os_str().to_owned(),
            ]
        };
        let argv_c: Vec<CString> = argv
            .iter()
            .map(|s| CString::new(s.as_os_str().as_bytes()).unwrap_or_default())
            .collect();
        let mut av: Vec<*const c_char> = argv_c.iter().map(|c| c.as_ptr()).collect();
        av.push(std::ptr::null());
        let devnull = CString::new("/dev/null").unwrap();

        let pid = unsafe { ffi::fork() };
        if pid < 0 {
            close_fd(log);
            return Err("cannot fork gvproxy".to_string());
        }
        if pid == 0 {
            unsafe {
                ffi::setsid();
                // If the supervisor is killed hard, do not leave gvproxy
                // holding the forwarded SSH port or stale BESS socket behind.
                ffi::prctl(PR_SET_PDEATHSIG, SIGTERM);
                if ffi::getppid() == 1 {
                    ffi::_exit(0);
                }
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
                ffi::execv(av[0], av.as_ptr());
                ffi::_exit(127);
            }
        }
        close_fd(log);
        self.gvproxy = pid;
        util::write_file(&self.rp.gvproxy_pid, format!("{pid}\n").as_bytes(), 0o644);

        // Wait for gvproxy to publish the BESS socket. Without this the UML
        // kernel can start before the userspace switch is ready.
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            let mut st = 0;
            let p = unsafe { ffi::waitpid(pid, &mut st, WNOHANG) };
            if p == pid {
                self.gvproxy = -1;
                return Err(format!(
                    "gvproxy exited during startup (see {})",
                    self.rp.gvproxy_log.display()
                ));
            }
            if self.rp.bess.exists() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err("gvproxy did not create its BESS socket".to_string())
    }

    fn stop_gvproxy(&mut self) {
        let mut pid = self.gvproxy;
        if pid <= 0 {
            // A previous supervisor may have been killed before cleanup. Only
            // signal the recorded PID if it is still our gvproxy, so a reused
            // PID can never take down an unrelated process.
            let mut found = false;
            let data = util::read_file_bytes(&self.rp.gvproxy_pid, Some(&mut found));
            let text = util::trim_bytes(&data);
            if found && !text.is_empty() {
                pid = strtol_prefix(text) as i32;
                if !pid_is_gvproxy(pid, &self.rp) {
                    pid = -1;
                }
            } else {
                pid = -1;
            }
        }
        if pid > 0 {
            unsafe {
                ffi::kill(pid, SIGTERM);
            }
            for _ in 0..20 {
                if pid == self.gvproxy {
                    let mut st = 0;
                    let p = unsafe { ffi::waitpid(pid, &mut st, WNOHANG) };
                    if p == pid || (p < 0 && errno() == ECHILD) {
                        break;
                    }
                } else if !pid_is_gvproxy(pid, &self.rp) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if pid_is_gvproxy(pid, &self.rp) {
                unsafe {
                    ffi::kill(pid, SIGKILL);
                }
            }
            if pid == self.gvproxy {
                let mut st = 0;
                unsafe {
                    ffi::waitpid(pid, &mut st, WNOHANG);
                }
            }
        }
        self.gvproxy = -1;
        let _ = std::fs::remove_file(&self.rp.gvproxy_pid);
    }

    fn request_stop(&mut self) {
        if self.stopping {
            return;
        }
        self.stopping = true;
        self.stop_deadline = Instant::now() + Duration::from_secs(20);
        // Interrupt whatever the guest shell is doing, flush, then power off.
        if self.master >= 0 {
            write_all(self.master, b"\x03sync; poweroff -f\n");
        }
    }

    fn reap(&mut self) {
        if self.child <= 0 {
            return;
        }
        let mut st = 0;
        let p = unsafe { ffi::waitpid(self.child, &mut st, WNOHANG) };
        if p == self.child {
            self.child_exited = true;
            self.child_status = st;
        }
    }

    fn broadcast(&mut self, data: &[u8]) {
        for c in self.clients.iter_mut() {
            if c.fd >= 0 && c.mode == ClientMode::Attach && !write_all(c.fd, data) {
                close_fd(c.fd);
                c.fd = -1;
            }
        }
    }

    fn read_master(&mut self) {
        if self.master < 0 {
            return;
        }
        let mut buf = [0u8; 8192];
        loop {
            let n = read_fd(self.master, &mut buf);
            if n > 0 {
                let chunk = &buf[..n as usize];
                if self.logfd >= 0 {
                    write_all(self.logfd, chunk);
                }
                if self.fg {
                    write_all(STDOUT_FILENO, chunk);
                }
                self.broadcast(chunk);
                if self.exec_busy {
                    for i in 0..self.clients.len() {
                        if self.clients[i].fd < 0 || self.clients[i].mode != ClientMode::Exec {
                            continue;
                        }
                        self.clients[i].acc.extend_from_slice(chunk);
                        let c = &mut self.clients[i];
                        if let Some((start, _end)) = scan_done_marker(&c.acc, &mut c.scanned) {
                            let out = self.clients[i].acc[..start].to_vec();
                            let fd = self.clients[i].fd;
                            write_all(fd, &out);
                            close_fd(fd);
                            self.clients[i].fd = -1;
                            self.exec_busy = false;
                        } else if self.clients[i].acc.len() > 8 * 1024 * 1024 {
                            let acc = self.clients[i].acc.clone();
                            let fd = self.clients[i].fd;
                            write_all(fd, &acc);
                            write_all(fd, b"\n[uml4t: output limit reached]\n");
                            close_fd(fd);
                            self.clients[i].fd = -1;
                            self.exec_busy = false;
                        }
                    }
                }
            } else if n == 0 {
                close_fd(self.master);
                self.master = -1;
                break;
            } else {
                let e = errno();
                if e == EINTR {
                    continue;
                }
                if e == EAGAIN {
                    break;
                }
                close_fd(self.master);
                self.master = -1;
                break;
            }
        }
    }

    fn apply_winsize(&self) {
        if self.master < 0 || unsafe { ffi::isatty(STDIN_FILENO) } == 0 {
            return;
        }
        let mut ws = Winsize::default();
        if unsafe { ffi::ioctl(STDIN_FILENO, TIOCGWINSZ, &mut ws) } == 0 {
            unsafe {
                ffi::ioctl(self.master, TIOCSWINSZ, &ws);
            }
        }
    }

    fn handle_command(&mut self, idx: usize, line: &[u8]) {
        let fd = self.clients[idx].fd;
        if line.starts_with(b"ATTACH") {
            self.clients[idx].mode = ClientMode::Attach;
            let parts: Vec<&[u8]> = line.split(|&b| b == b' ').collect();
            if parts.len() >= 3 && self.master >= 0 {
                let mut ws = Winsize::default();
                ws.ws_row = atoi_bytes(parts[1]) as u16;
                ws.ws_col = atoi_bytes(parts[2]) as u16;
                if ws.ws_row != 0 && ws.ws_col != 0 {
                    unsafe {
                        ffi::ioctl(self.master, TIOCSWINSZ, &ws);
                    }
                }
            }
            // Do not replay console.log here: a stale "login:" prompt makes
            // users type into a prompt the guest is no longer showing.
            write_all(
                fd,
                "\n\u{1b}[38;5;245m[uml4t] attached \u{2014} Ctrl-D detach \u{b7} Ctrl-] stop \u{b7} Ctrl-$ SSH\u{1b}[0m\n".as_bytes(),
            );
        } else if line.starts_with(b"EXEC ") {
            if self.exec_busy {
                write_all(fd, b"err busy\n");
                close_fd(fd);
                self.clients[idx].fd = -1;
                return;
            }
            // C++ operates on raw bytes: only \n and \r become spaces.
            let mut wire: Vec<u8> = line[5..]
                .iter()
                .map(|&b| if b == b'\n' || b == b'\r' { b' ' } else { b })
                .collect();
            if wire.is_empty() || self.master < 0 {
                write_all(fd, b"err empty or guest not ready\n");
                close_fd(fd);
                self.clients[idx].fd = -1;
                return;
            }
            wire.extend_from_slice(b"; printf '\\n__UML4T_DONE_%s__\\n' $$;\n");
            if !write_all(self.master, &wire) {
                write_all(fd, b"err cannot write to console\n");
                close_fd(fd);
                self.clients[idx].fd = -1;
                return;
            }
            self.exec_busy = true;
            self.clients[idx].mode = ClientMode::Exec;
            self.clients[idx].scanned = 0;
            self.clients[idx].deadline = Instant::now() + Duration::from_secs(60);
        } else if line == b"STOP" {
            write_all(fd, b"ok\n");
            close_fd(fd);
            self.clients[idx].fd = -1;
            self.request_stop();
        } else if line == b"PING" {
            write_all(fd, b"pong\n");
            close_fd(fd);
            self.clients[idx].fd = -1;
        } else {
            write_all(fd, b"err unknown command\n");
            close_fd(fd);
            self.clients[idx].fd = -1;
        }
    }

    fn handle_handshake(&mut self, idx: usize) {
        let mut buf = [0u8; 4096];
        loop {
            if self.clients[idx].fd < 0 {
                return;
            }
            let fd = self.clients[idx].fd;
            let n = read_fd(fd, &mut buf);
            if n > 0 {
                self.clients[idx].hs.extend_from_slice(&buf[..n as usize]);
                loop {
                    if self.clients[idx].fd < 0 {
                        break;
                    }
                    let nl = match self.clients[idx].hs.iter().position(|&b| b == b'\n') {
                        Some(i) => i,
                        None => break,
                    };
                    // C++ trims raw bytes and dispatches on byte prefixes; no
                    // UTF-8 validation or replacement happens on the wire.
                    let line = util::trim_bytes(&self.clients[idx].hs[..nl]).to_vec();
                    self.clients[idx].hs.drain(..nl + 1);
                    if self.clients[idx].mode == ClientMode::Handshake {
                        self.handle_command(idx, &line);
                    }
                }
                if self.clients[idx].fd < 0 {
                    return;
                }
                if self.clients[idx].mode == ClientMode::Attach && !self.clients[idx].hs.is_empty()
                {
                    let data = std::mem::take(&mut self.clients[idx].hs);
                    for ch in data {
                        if ch == 0x04 {
                            close_fd(self.clients[idx].fd);
                            self.clients[idx].fd = -1;
                            return;
                        }
                        if self.master >= 0 {
                            write_all(self.master, &[ch]);
                        }
                    }
                }
            } else if n == 0 {
                close_fd(self.clients[idx].fd);
                self.clients[idx].fd = -1;
                return;
            } else {
                let e = errno();
                if e == EINTR {
                    continue;
                }
                if e == EAGAIN {
                    return;
                }
                close_fd(self.clients[idx].fd);
                self.clients[idx].fd = -1;
                return;
            }
        }
    }

    /// Close a client's fd, releasing the exec slot if it was the Exec client.
    /// The timeout loop and the done-marker scan only see clients with an open
    /// fd, so a disconnected Exec client must clear `exec_busy` here or the
    /// supervisor would answer "busy" forever.
    fn close_client(&mut self, idx: usize) {
        close_fd(self.clients[idx].fd);
        self.clients[idx].fd = -1;
        if self.clients[idx].mode == ClientMode::Exec {
            self.exec_busy = false;
        }
    }

    fn client_event(&mut self, idx: usize, revents: c_short) {
        if self.clients[idx].fd < 0 || revents & (POLLIN | POLLHUP | POLLERR) == 0 {
            return;
        }
        if self.clients[idx].mode == ClientMode::Handshake {
            self.handle_handshake(idx);
            return;
        }
        let mut buf = [0u8; 4096];
        loop {
            if self.clients[idx].fd < 0 {
                return;
            }
            let fd = self.clients[idx].fd;
            let n = read_fd(fd, &mut buf);
            if n > 0 {
                if self.clients[idx].mode == ClientMode::Attach {
                    for i in 0..n as usize {
                        let ch = buf[i];
                        if ch == 0x04 {
                            close_fd(fd);
                            self.clients[idx].fd = -1;
                            return;
                        }
                        if self.master >= 0 {
                            write_all(self.master, &[ch]);
                        }
                    }
                }
            } else if n == 0 {
                self.close_client(idx);
                return;
            } else {
                let e = errno();
                if e == EINTR {
                    continue;
                }
                if e == EAGAIN {
                    return;
                }
                self.close_client(idx);
                return;
            }
        }
    }

    fn accept_clients(&mut self) {
        loop {
            let fd = unsafe {
                ffi::accept4(
                    self.listener,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    SOCK_NONBLOCK | SOCK_CLOEXEC,
                )
            };
            if fd < 0 {
                break;
            }
            self.clients.push(Client::new(fd));
        }
    }

    #[allow(unused_assignments)]
    fn event_loop(&mut self) {
        loop {
            if G_CHLD.swap(false, Ordering::SeqCst) {
                self.reap();
            }
            if G_TERM.swap(false, Ordering::SeqCst) {
                self.request_stop();
            }
            if G_WINCH.swap(false, Ordering::SeqCst) && self.fg {
                self.apply_winsize();
            }
            if self.child_exited {
                // The guest kernel has exited. Hang up the console so attached
                // clients see EOF and the supervisor can tear the instance
                // down; otherwise the pty master keeps the loop alive forever.
                if self.master >= 0 {
                    close_fd(self.master);
                    self.master = -1;
                }
                for c in self.clients.iter_mut() {
                    if c.fd < 0 {
                        continue;
                    }
                    write_all(c.fd, b"\r\n[uml4t] guest exited\r\n");
                    close_fd(c.fd);
                    c.fd = -1;
                }
                if self.fg {
                    write_all(STDOUT_FILENO, b"\n[uml4t] guest exited\n");
                }
                break;
            }
            if self.child_exited && self.master < 0 && self.clients.is_empty() {
                break;
            }

            let now = Instant::now();
            if self.stopping {
                if !self.term_sent && now > self.stop_deadline {
                    unsafe {
                        ffi::kill(self.child, SIGTERM);
                    }
                    self.term_sent = true;
                    self.kill_deadline = now + Duration::from_secs(5);
                } else if self.term_sent && now > self.kill_deadline {
                    unsafe {
                        ffi::kill(self.child, SIGKILL);
                    }
                }
            }
            for c in self.clients.iter_mut() {
                if c.fd >= 0 && c.mode == ClientMode::Exec && now > c.deadline {
                    write_all(c.fd, EXEC_TIMEOUT_MSG);
                    close_fd(c.fd);
                    c.fd = -1;
                    self.exec_busy = false;
                }
            }

            let mut pfds: Vec<PollFd> = Vec::new();
            let mut client_idx: Vec<i32> = Vec::new();
            let mut master_i: i32 = -1;
            let mut listener_i: i32 = -1;
            let mut stdin_i: i32 = -1;
            if self.master >= 0 {
                master_i = pfds.len() as i32;
                pfds.push(PollFd {
                    fd: self.master,
                    events: POLLIN,
                    revents: 0,
                });
                client_idx.push(-1);
            }
            if self.listener >= 0 {
                listener_i = pfds.len() as i32;
                pfds.push(PollFd {
                    fd: self.listener,
                    events: POLLIN,
                    revents: 0,
                });
                client_idx.push(-1);
            }
            if self.fg {
                stdin_i = pfds.len() as i32;
                pfds.push(PollFd {
                    fd: STDIN_FILENO,
                    events: POLLIN,
                    revents: 0,
                });
                client_idx.push(-1);
            }
            for (i, c) in self.clients.iter().enumerate() {
                if c.fd < 0 {
                    continue;
                }
                pfds.push(PollFd {
                    fd: c.fd,
                    events: POLLIN,
                    revents: 0,
                });
                client_idx.push(i as i32);
            }

            let pr = unsafe { ffi::poll(pfds.as_mut_ptr(), pfds.len() as u32, 100) };
            if pr < 0 {
                if errno() == EINTR {
                    continue;
                }
                break;
            }
            if pr == 0 {
                continue;
            }

            if master_i >= 0 {
                let rev = pfds[master_i as usize].revents;
                if rev & (POLLIN | POLLHUP | POLLERR) != 0 {
                    self.read_master();
                }
            }
            if listener_i >= 0 {
                let rev = pfds[listener_i as usize].revents;
                if rev & POLLIN != 0 {
                    self.accept_clients();
                }
            }
            if stdin_i >= 0 {
                let rev = pfds[stdin_i as usize].revents;
                if rev & (POLLIN | POLLHUP) != 0 {
                    let mut buf = [0u8; 4096];
                    let n = read_fd(STDIN_FILENO, &mut buf);
                    if n > 0 {
                        for i in 0..n as usize {
                            let ch = buf[i];
                            if ch == 0x04 {
                                stdin_i = -1;
                                write_all(STDOUT_FILENO, b"\n[uml4t] detached\n");
                            } else if ch == 0x14 {
                                let port = if self.cfg.ssh_port > 0 {
                                    self.cfg.ssh_port
                                } else {
                                    util::derive_ssh_port(&self.cfg.name)
                                };
                                let mut ip = util::host_lan_ip();
                                if ip.is_empty() {
                                    ip = "127.0.0.1".to_string();
                                }
                                let msg = format!(
                                    "\n[uml4t] SSH: root@{ip}:{port} -> guest :22 (root/root)  [forward is loopback-only]\n"
                                );
                                write_all(STDOUT_FILENO, msg.as_bytes());
                            } else if ch == 0x1d {
                                self.request_stop();
                            } else if self.master >= 0 {
                                write_all(self.master, &[ch]);
                            }
                        }
                    } else if n == 0 {
                        self.request_stop();
                    }
                }
            }

            for k in 0..client_idx.len() {
                let idx = client_idx[k];
                if idx < 0 || idx as usize >= self.clients.len() {
                    continue;
                }
                if self.clients[idx as usize].fd >= 0 {
                    let rev = pfds[k].revents;
                    self.client_event(idx as usize, rev);
                }
            }

            self.clients.retain(|c| c.fd >= 0);
        }
    }

    fn cleanup(&mut self) {
        if self.raw_tty {
            unsafe {
                ffi::tcsetattr(STDIN_FILENO, TCSANOW, &self.saved_tty);
            }
            self.raw_tty = false;
        }
        for c in self.clients.iter_mut() {
            if c.fd >= 0 {
                close_fd(c.fd);
            }
        }
        self.clients.clear();
        if self.listener >= 0 {
            close_fd(self.listener);
        }
        self.listener = -1;
        if self.master >= 0 {
            close_fd(self.master);
        }
        self.master = -1;
        if self.logfd >= 0 {
            close_fd(self.logfd);
        }
        self.logfd = -1;
        if self.child > 0 && !self.child_exited {
            unsafe {
                ffi::kill(self.child, SIGTERM);
            }
            for _ in 0..50 {
                self.reap();
                if self.child_exited {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if !self.child_exited {
                unsafe {
                    ffi::kill(self.child, SIGKILL);
                    let mut st = 0;
                    ffi::waitpid(self.child, &mut st, 0);
                }
                self.child_exited = true;
            }
        }
        self.stop_gvproxy();
        for p in [
            &self.rp.sock,
            &self.rp.pidfile,
            &self.rp.guestpid,
            &self.rp.modefile,
            &self.rp.bess,
            &self.rp.gvproxy_sock,
            &self.rp.gvproxy_pid,
        ] {
            let _ = std::fs::remove_file(p);
        }
        let _ = std::fs::remove_dir(&self.rp.dir);
        reset_signals();
    }

    fn run(&mut self, mut ready_fd: c_int) -> i32 {
        if let Err(e) = self.prepare() {
            if ready_fd >= 0 {
                write_all(ready_fd, format!("ERR {e}\n").as_bytes());
                close_fd(ready_fd);
            }
            self.cleanup();
            if self.fg {
                util::fail(&e);
            }
            return 1;
        }
        if ready_fd >= 0 {
            write_all(ready_fd, b"READY\n");
            close_fd(ready_fd);
            ready_fd = -1;
        }
        let _ = ready_fd;
        self.event_loop();
        let status = self.child_status;
        self.cleanup();
        if wifexited(status) {
            return wexitstatus(status);
        }
        if wifsignaled(status) {
            return 128 + wtermsig(status);
        }
        0
    }
}

// ---------------------------------------------------------------------------
// log helpers
// ---------------------------------------------------------------------------
fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

/// Boot markers found in a slice of fresh console output.
fn boot_markers(fresh: &[u8]) -> (bool, bool) {
    (
        contains(fresh, b"default login:"),
        contains(fresh, b"Kernel panic"),
    )
}

/// Fresh console bytes after `offset`, plus the boot markers found in them.
#[cfg(test)]
fn boot_scan(data: &[u8], offset: u64) -> Option<(&[u8], bool, bool)> {
    if data.len() as u64 > offset {
        let fresh = &data[offset as usize..];
        let (ready, panic) = boot_markers(fresh);
        Some((fresh, ready, panic))
    } else {
        None
    }
}

/// Read console-log bytes written after `offset`. The file is reopened every
/// call so log rotation is picked up; if it shrank below `offset` (truncated
/// or replaced), the offset is reset to 0 and the new contents are returned.
/// Read errors yield no data and leave `offset` untouched.
fn read_log_since(path: &Path, offset: &mut u64) -> Vec<u8> {
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    let len = match file.metadata() {
        Ok(m) => m.len(),
        Err(_) => return Vec::new(),
    };
    if len < *offset {
        *offset = 0;
    }
    if len <= *offset {
        return Vec::new();
    }
    if file.seek(SeekFrom::Start(*offset)).is_err() {
        return Vec::new();
    }
    let mut data = Vec::new();
    if file.read_to_end(&mut data).is_err() {
        return Vec::new();
    }
    data
}

/// Stream new console output (the UML kernel boot log) until the guest banner
/// appears, a panic is seen, or the timeout expires.
pub fn stream_boot_log(rp: &RuntimePaths, mut offset: u64, seconds: i32) -> bool {
    util::rule("kernel log");
    let mut ready = false;
    let mut panic = false;
    let deadline = Instant::now() + Duration::from_secs(seconds.max(0) as u64);
    while Instant::now() < deadline {
        // Only read bytes written since the last tick; the logfile is appended
        // across restarts and may contain an older panic/login prompt.
        let data = read_log_since(&rp.logfile, &mut offset);
        if !data.is_empty() {
            let (is_ready, is_panic) = boot_markers(&data);
            let mut out = std::io::stdout();
            let _ = out.write_all(&data);
            let _ = out.flush();
            offset += data.len() as u64;
            if is_ready {
                ready = true;
                break;
            }
            if is_panic {
                panic = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    println!();
    if panic {
        util::fail("Guest kernel panicked");
    } else if !ready {
        util::warn("Guest still booting; use: uml4t logs <name> -f");
    } else {
        util::ok("Guest booted");
    }
    ready
}

/// Read one line from a pipe with timeout (used for daemon readiness).
pub fn read_line_timeout(fd: c_int, ms: i32) -> String {
    let mut out: Vec<u8> = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(ms.max(0) as u64);
    while Instant::now() < deadline {
        let mut p = PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        };
        let pr = unsafe { ffi::poll(&mut p, 1, 100) };
        if pr <= 0 {
            continue;
        }
        let mut buf = [0u8; 512];
        let n = read_fd(fd, &mut buf);
        if n <= 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
        if out.contains(&b'\n') {
            break;
        }
    }
    util::trim(&String::from_utf8_lossy(&out))
}

// ---------------------------------------------------------------------------
// public entry points
// ---------------------------------------------------------------------------
/// Optional host services started with the instance: (X11 bridge, Vulkan).
fn aux_services(cfg: &Config) -> (bool, bool) {
    (cfg.x11_enabled, crate::gpu::should_autostart(cfg))
}

/// Spawn the configured detached host services. Best effort: a failure is a
/// warning, never a boot blocker. The services are independent of each other.
fn start_aux_services(store: &Store, cfg: &Config, quiet: bool) {
    let (x11_on, vk_on) = aux_services(cfg);
    if x11_on {
        match crate::x11::autostart(store, cfg) {
            Ok(pid) if pid > 0 => {
                if !quiet {
                    info(&format!("X11 bridge: pid {pid}"));
                }
            }
            Ok(_) => {}
            Err(e) => warn(&format!("X11 bridge not started: {e}")),
        }
    }
    if vk_on {
        match crate::gpu::start_daemon(store, cfg) {
            Ok((pid, port)) => {
                if !quiet {
                    info(&format!(
                        "Vulkan daemon: pid {pid} on 127.0.0.1:{port} (alpha)"
                    ));
                }
            }
            Err(e) => warn(&format!("Vulkan daemon not started: {e}")),
        }
    }
}

#[allow(dead_code)] // public API parity: defined but unused in the C++ too
pub fn run_foreground(store: &Store, cfg: &Config) -> i32 {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        util::fail(&format!(
            "Run needs an interactive terminal; use 'uml4t start {}' instead",
            cfg.name
        ));
        return 1;
    }
    if crate::config::display_enabled(cfg) {
        if let Err(e) = crate::display::start_viewer(store, cfg) {
            warn(&format!("Display viewer not started: {e}"));
        }
    }
    start_aux_services(store, cfg, false);
    let mut sup = Supervisor::new(store, cfg, true);
    sup.run(-1)
}

pub fn start_detached(store: &Store, cfg: &Config, quiet: bool) -> i32 {
    let rp = runtime_paths(store, &cfg.name);
    // The display viewer is detached from the supervisor and optional: a
    // failure only means the guest boots without the GPU device.
    if crate::config::display_enabled(cfg) {
        match crate::display::start_viewer(store, cfg) {
            Ok(pid) => {
                if !quiet {
                    info(&format!(
                        "Display viewer: pid {pid} ({})",
                        crate::display::viewer_socket(store, &cfg.name).display()
                    ));
                }
            }
            Err(e) => warn(&format!("Display viewer not started: {e}")),
        }
    }
    // X11 bridge and Vulkan daemon follow the same best-effort rule.
    start_aux_services(store, cfg, quiet);
    let before = util::file_size(&rp.logfile);
    let mut p = [0 as c_int; 2];
    if unsafe { ffi::pipe2(p.as_mut_ptr(), O_CLOEXEC) } != 0 {
        util::fail("Pipe failed");
        return 1;
    }
    let pid = unsafe { ffi::fork() };
    if pid < 0 {
        util::fail("Fork failed");
        return 1;
    }
    if pid == 0 {
        unsafe {
            ffi::close(p[0]);
        }
        if unsafe { ffi::setsid() } < 0 {
            unsafe { ffi::_exit(1) };
        }
        let devnull = CString::new("/dev/null").unwrap();
        let dn = unsafe { ffi::open(devnull.as_ptr(), O_RDWR) };
        if dn >= 0 {
            unsafe {
                ffi::dup2(dn, STDIN_FILENO);
                ffi::dup2(dn, STDOUT_FILENO);
                ffi::dup2(dn, 2);
                if dn > 2 {
                    ffi::close(dn);
                }
            }
        }
        let mut sup = Supervisor::new(store, cfg, false);
        let rc = sup.run(p[1]);
        unsafe { ffi::_exit(rc) };
    }
    unsafe {
        ffi::close(p[1]);
    }
    let line = read_line_timeout(p[0], 20000);
    unsafe {
        ffi::close(p[0]);
    }
    if !line.starts_with("READY") {
        util::fail(if line.is_empty() {
            "Daemon did not start"
        } else {
            line.get(4..).unwrap_or("")
        });
        return 1;
    }
    if !quiet {
        ok(&format!("Started {} (pid {pid})", cfg.name));
    }
    // Quiet mode is used by `run`, which attaches the live console right away.
    // Streaming the old log there would show a stale login prompt and delay
    // the attach by up to 20 s (systemd never prints our "default login:" tag).
    if !quiet {
        stream_boot_log(&rp, before, 20);
    }
    if !quiet && runtime_active(store, &cfg.name).0 {
        info(&format!("Attach with: uml4t console {}", cfg.name));
    }
    0
}

pub fn stop_instance(store: &Store, cfg: &Config, quiet: bool) {
    // The X11 bridge is detached from the supervisor; kill it on every path,
    // whether the guest is still running or not. Best effort by design.
    crate::x11::stop_all(store, &cfg.name);
    // Same for the display viewer and its GPU socket.
    crate::display::stop_viewer(store, &cfg.name);
    // And the Vulkan-RPC daemon (port/token files go with it).
    crate::gpu::stop_daemon(store, &cfg.name);
    let rp = runtime_paths(store, &cfg.name);
    let (live, sup_o, guest_o) = runtime_active(store, &cfg.name);
    let sup = sup_o.unwrap_or(-1);
    let guest = guest_o.unwrap_or(-1);
    if !live {
        cleanup_orphan_runtime(store, &cfg.name);
        if !quiet {
            info(&format!("{} is not running", cfg.name));
        }
        return;
    }
    if rp.sock.exists() {
        let fd = connect_sock(&rp.sock);
        if fd >= 0 {
            write_all(fd, b"STOP\n");
            let mut p = PollFd {
                fd,
                events: POLLIN,
                revents: 0,
            };
            if unsafe { ffi::poll(&mut p, 1, 2000) } > 0 {
                let mut buf = [0u8; 64];
                read_fd(fd, &mut buf);
            }
            close_fd(fd);
        }
    }
    if !quiet {
        info(&format!("Shutting down {}\u{2026}", cfg.name));
    }
    for _ in 0..300 {
        if !runtime_active(store, &cfg.name).0 {
            if !quiet {
                ok(&format!("{} stopped", cfg.name));
            }
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // The guest did not cooperate: terminate the supervisor and kernel.
    if !quiet {
        warn("Graceful shutdown timed out; sending signals");
    }
    if sup > 0 {
        unsafe {
            ffi::kill(sup, SIGTERM);
        }
    }
    if guest > 0 {
        unsafe {
            ffi::kill(guest, SIGTERM);
        }
    }
    for _ in 0..50 {
        if !runtime_active(store, &cfg.name).0 {
            if !quiet {
                ok(&format!("{} stopped (forced)", cfg.name));
            }
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if sup > 0 {
        unsafe {
            ffi::kill(sup, SIGKILL);
        }
    }
    if guest > 0 {
        unsafe {
            ffi::kill(guest, SIGKILL);
        }
    }
    cleanup_orphan_runtime(store, &cfg.name);
    for p in [&rp.sock, &rp.pidfile, &rp.guestpid, &rp.modefile] {
        let _ = std::fs::remove_file(p);
    }
    if !quiet {
        ok(&format!("{} stopped (killed)", cfg.name));
    }
}

pub fn attach_console(store: &Store, cfg: &Config) -> i32 {
    let rp = runtime_paths(store, &cfg.name);
    if !runtime_active(store, &cfg.name).0 {
        util::fail(&format!(
            "{} is not running (use: uml4t start {})",
            cfg.name, cfg.name
        ));
        return 1;
    }
    let fd = connect_sock(&rp.sock);
    if fd < 0 {
        util::fail("Cannot connect to control socket");
        return 1;
    }
    let mut ws = Winsize::default();
    if unsafe { ffi::isatty(STDIN_FILENO) } != 0 {
        unsafe {
            ffi::ioctl(STDIN_FILENO, TIOCGWINSZ, &mut ws);
        }
    }
    let mut hs = String::from("ATTACH");
    if ws.ws_row != 0 {
        hs += &format!(" {} {}", ws.ws_row, ws.ws_col);
    }
    hs += "\n";
    if !write_all(fd, hs.as_bytes()) {
        close_fd(fd);
        util::fail("Cannot send attach request");
        return 1;
    }

    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    // Forward stdin for interactive TTYs and for pipes. The latter makes
    // scripted login/recovery possible: printf 'root\nroot\n' | uml4t console c.
    let read_stdin = tty || !std::io::stdin().is_terminal();
    let mut saved = Termios::default();
    if tty {
        unsafe {
            ffi::tcgetattr(STDIN_FILENO, &mut saved);
        }
        let mut t = saved;
        unsafe {
            ffi::cfmakeraw(&mut t);
            ffi::tcsetattr(STDIN_FILENO, TCSANOW, &t);
        }
    }
    let mut done = false;
    while !done {
        let mut pfds = [PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        }; 2];
        let mut n = 1usize;
        if read_stdin {
            pfds[n] = PollFd {
                fd: STDIN_FILENO,
                events: POLLIN,
                revents: 0,
            };
            n += 1;
        }
        let pr = unsafe { ffi::poll(pfds.as_mut_ptr(), n as u32, 200) };
        if pr < 0 {
            if errno() == EINTR {
                continue;
            }
            break;
        }
        if pr == 0 {
            continue;
        }
        if pfds[0].revents & (POLLIN | POLLHUP | POLLERR) != 0 {
            let mut buf = [0u8; 4096];
            let r = read_fd(fd, &mut buf);
            if r <= 0 {
                break;
            }
            write_all(STDOUT_FILENO, &buf[..r as usize]);
        }
        if read_stdin && n > 1 && pfds[1].revents & (POLLIN | POLLHUP | POLLERR) != 0 {
            let mut buf = [0u8; 1024];
            let r = read_fd(STDIN_FILENO, &mut buf);
            if r > 0 {
                for i in 0..r as usize {
                    let ch = buf[i];
                    if ch == 0x04 {
                        // Ctrl-D: detach, guest keeps running
                        done = true;
                        break;
                    }
                    if ch == 0x1d {
                        // Ctrl-]: graceful stop via control socket
                        let sfd = connect_sock(&rp.sock);
                        if sfd >= 0 {
                            write_all(sfd, b"STOP\n");
                            close_fd(sfd);
                        }
                        done = true;
                        break;
                    }
                    if ch == 0x14 {
                        // Ctrl-$: show SSH forward details
                        let port = if cfg.ssh_port > 0 {
                            cfg.ssh_port
                        } else {
                            util::derive_ssh_port(&cfg.name)
                        };
                        let mut ip = util::host_lan_ip();
                        if ip.is_empty() {
                            ip = "127.0.0.1".to_string();
                        }
                        print!(
                            "\n[uml4t] SSH: root@{ip}:{port} -> guest :22 (root/root)  [forward is loopback-only]\n"
                        );
                        let _ = std::io::stdout().flush();
                        continue;
                    }
                    write_all(fd, &[ch]);
                }
            } else if r == 0 {
                done = true;
            }
        }
    }
    if tty {
        unsafe {
            ffi::tcsetattr(STDIN_FILENO, TCSANOW, &saved);
        }
    }
    close_fd(fd);
    println!();
    0
}

/// Recognizes [`EXEC_TIMEOUT_MSG`] in the EXEC client's stream. Only the
/// last `EXEC_TIMEOUT_MSG.len() - 1` bytes are kept between reads, so a
/// message split across chunks is still found without buffering the output.
#[derive(Default)]
struct ExecTimeoutScan {
    tail: Vec<u8>,
    seen: bool,
}

impl ExecTimeoutScan {
    fn feed(&mut self, chunk: &[u8]) {
        if self.seen {
            return;
        }
        self.tail.extend_from_slice(chunk);
        if self
            .tail
            .windows(EXEC_TIMEOUT_MSG.len())
            .any(|w| w == EXEC_TIMEOUT_MSG)
        {
            self.seen = true;
            self.tail.clear();
            return;
        }
        let keep = EXEC_TIMEOUT_MSG.len() - 1;
        if self.tail.len() > keep {
            self.tail.drain(..self.tail.len() - keep);
        }
    }

    fn timed_out(&self) -> bool {
        self.seen
    }
}

pub fn exec_in(store: &Store, cfg: &Config, command: &str) -> i32 {
    let rp = runtime_paths(store, &cfg.name);
    if !runtime_active(store, &cfg.name).0 {
        util::fail(&format!("{} is not running", cfg.name));
        return 1;
    }
    let fd = connect_sock(&rp.sock);
    if fd < 0 {
        util::fail("Cannot connect to control socket");
        return 1;
    }
    if !write_all(fd, format!("EXEC {command}\n").as_bytes()) {
        close_fd(fd);
        util::fail("Cannot send command");
        return 1;
    }
    let deadline = Instant::now() + Duration::from_secs(70);
    let mut timeout_scan = ExecTimeoutScan::default();
    while Instant::now() < deadline {
        let mut p = PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        };
        let pr = unsafe { ffi::poll(&mut p, 1, 200) };
        if pr <= 0 {
            continue;
        }
        let mut buf = [0u8; 4096];
        let n = read_fd(fd, &mut buf);
        if n > 0 {
            let chunk = &buf[..n as usize];
            write_all(STDOUT_FILENO, chunk);
            timeout_scan.feed(chunk);
        } else {
            if n == 0 {
                close_fd(fd);
                // The supervisor closes the socket after both a completed
                // command and an exec timeout; the timeout message is the
                // only way to tell them apart.
                return if timeout_scan.timed_out() { 1 } else { 0 };
            }
            break;
        }
    }
    close_fd(fd);
    util::fail("Exec timed out");
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::fd::{AsRawFd, IntoRawFd};
    use std::os::unix::net::UnixStream;

    fn tmp_store(tag: &str) -> Store {
        let dir = std::env::temp_dir().join(format!("uml4t-rt-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Store::from_root(dir)
    }

    fn pipe_pair() -> (c_int, c_int) {
        let mut fds = [0 as c_int; 2];
        assert_eq!(unsafe { ffi::pipe2(fds.as_mut_ptr(), O_CLOEXEC) }, 0);
        (fds[0], fds[1])
    }

    fn test_supervisor<'a>(store: &'a Store, name: &str) -> Supervisor<'a> {
        let mut cfg = Config::default();
        cfg.name = name.to_string();
        cfg.network = false;
        Supervisor::new(store, &cfg, false)
    }

    fn read_available(peer: &mut UnixStream) -> String {
        peer.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        let mut out = String::new();
        let mut buf = [0u8; 4096];
        loop {
            match peer.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => out.push_str(&String::from_utf8_lossy(&buf[..n])),
                Err(_) => break,
            }
        }
        out
    }

    #[test]
    fn runtime_paths_layout() {
        let store = Store::from_root(PathBuf::from("/tmp/u4t-test"));
        let rp = runtime_paths(&store, "dev");
        let run = PathBuf::from("/tmp/u4t-test/instances/dev/run");
        assert_eq!(rp.dir, run);
        assert_eq!(rp.sock, run.join("control.sock"));
        assert_eq!(rp.logfile, PathBuf::from("/tmp/u4t-test/instances/dev/console.log"));
        assert_eq!(rp.pidfile, run.join("supervisor.pid"));
        assert_eq!(rp.guestpid, run.join("guest.pid"));
        assert_eq!(rp.modefile, run.join("mode"));
        assert_eq!(rp.bess, run.join("bess.sock"));
        assert_eq!(rp.gvproxy_sock, run.join("gvproxy.sock"));
        assert_eq!(rp.gvproxy_log, run.join("gvproxy.log"));
        assert_eq!(rp.gvproxy_pid, run.join("gvproxy.pid"));
        assert_eq!(rp.gvproxy_config, run.join("gvproxy.yaml"));
    }

    #[test]
    fn aux_service_decisions_follow_config() {
        let mut c = Config::default();
        assert_eq!(aux_services(&c), (false, false));
        c.x11_enabled = true;
        assert_eq!(aux_services(&c), (true, false));
        c.gpu_mode = "vulkan".to_string();
        assert_eq!(aux_services(&c), (true, true));
        c.gpu_autostart = false;
        assert_eq!(aux_services(&c), (true, false));
    }

    #[test]
    fn runtime_active_without_pidfiles() {
        let dir = std::env::temp_dir().join(format!("uml4t-runtime-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::from_root(dir);
        assert_eq!(runtime_active(&store, "dev"), (false, None, None));
        cleanup_orphan_runtime(&store, "dev"); // must not panic on missing files
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn done_marker_parsing() {
        assert_eq!(find_done_marker(b"hello"), None);
        assert_eq!(
            find_done_marker(b"out\n__UML4T_DONE_123__\n"),
            Some((4, 4 + "__UML4T_DONE_123__".len()))
        );
        // digits are required
        assert_eq!(find_done_marker(b"__UML4T_DONE___"), None);
        // trailing "__" is required
        assert_eq!(find_done_marker(b"__UML4T_DONE_7_"), None);
        // a bogus prefix before the real marker is skipped
        let s = b"__UML4T_DONE_x__ __UML4T_DONE_9__";
        assert_eq!(find_done_marker(s), Some((17, s.len())));
        // body before the marker is kept by the caller
        let s = b"line1\nline2\n__UML4T_DONE_42__\n";
        let (start, end) = find_done_marker(s).unwrap();
        assert_eq!(&s[..start], b"line1\nline2\n");
        assert_eq!(&s[end..], b"\n");
    }

    #[test]
    fn done_marker_split_across_chunks() {
        // The marker is split at every interesting point: inside the prefix,
        // between prefix and pid, inside the pid, and inside the trailing "__".
        let chunks: [&[u8]; 6] = [
            b"line1\n",
            b"__UML4",
            b"T_DONE_1",
            b"23_",
            b"_",
            b"\ntail",
        ];
        let mut acc: Vec<u8> = Vec::new();
        let mut scanned = 0usize;
        for (i, chunk) in chunks.iter().enumerate() {
            acc.extend_from_slice(chunk);
            let found = scan_done_marker(&acc, &mut scanned);
            if i < 4 {
                assert_eq!(found, None, "chunk {i}");
            } else {
                let (start, end) = found.expect("marker split across chunks was lost");
                assert_eq!(&acc[..start], b"line1\n");
                assert_eq!(&acc[start..end], b"__UML4T_DONE_123__");
            }
        }
    }

    #[test]
    fn incremental_done_scan_matches_full_scan() {
        // Every byte of this stream is fed separately: the incremental scan
        // must agree with a full rescan at each step (bogus prefix, digits and
        // the final valid marker all straddle chunk boundaries).
        let data = b"xx__UML4T_DONE_x__ __UML4T_DONE_123__ yy __UML4T_DONE_4";
        let mut acc: Vec<u8> = Vec::new();
        let mut scanned = 0usize;
        for &b in data {
            acc.push(b);
            let inc = scan_done_marker(&acc, &mut scanned);
            assert_eq!(
                inc,
                find_done_marker(&acc),
                "diverged at {:?}",
                String::from_utf8_lossy(&acc)
            );
        }

        // A forged marker with more pid digits than a pid can have is
        // rejected, and the incremental cursor must not lose the valid marker
        // that follows it. Fed in two chunks: prefix+digits, then the rest.
        let mut acc: Vec<u8> = Vec::new();
        let mut scanned = 0usize;
        for chunk in [
            &b"__UML4T_DONE_1234567890123"[..],
            b"__ __UML4T_DONE_7__",
        ] {
            acc.extend_from_slice(chunk);
            assert_eq!(
                scan_done_marker(&acc, &mut scanned),
                find_done_marker(&acc),
                "diverged at {:?}",
                String::from_utf8_lossy(&acc)
            );
        }
        assert_eq!(find_done_marker(&acc), Some((29, 45)));
    }

    #[test]
    fn exec_scan_large_buffer_stays_incremental() {
        // Feed 1 MiB in 8 KiB chunks (the PTY read size) and count how many
        // bytes are handed to the scan: each byte is examined once plus a
        // bounded overlap per chunk, not the O(n^2) full rescan.
        let mut acc: Vec<u8> = Vec::new();
        let mut scanned = 0usize;
        let mut examined = 0usize;
        for _ in 0..128 {
            acc.extend_from_slice(&[b'x'; 8192]);
            let from = scanned;
            assert_eq!(scan_done_marker(&acc, &mut scanned), None);
            examined += acc.len() - from;
        }
        assert!(
            examined <= acc.len() + 128 * DONE_SCAN_OVERLAP,
            "examined {examined} bytes for a {} byte buffer",
            acc.len()
        );

        // A marker split across the next two chunks is still found at its
        // absolute position.
        let marker = b"__UML4T_DONE_777__";
        let (a, b) = marker.split_at(5);
        acc.extend_from_slice(a);
        assert_eq!(scan_done_marker(&acc, &mut scanned), None);
        acc.extend_from_slice(b);
        let (start, end) = scan_done_marker(&acc, &mut scanned).unwrap();
        assert_eq!(start, 128 * 8192);
        assert_eq!(&acc[start..end], marker);
    }

    #[test]
    fn gvproxy_yaml_matches_reference_layout() {
        let store = Store::from_root(PathBuf::from("/tmp/u4t-yaml"));
        let mut cfg = Config::default();
        cfg.name = "dev".to_string();
        cfg.forwards.push(crate::config::ForwardRule {
            name: "f1".to_string(),
            host: "127.0.0.1".to_string(),
            host_port: 8080,
            guest_port: 80,
            proto: "tcp".to_string(),
        });
        let rp = runtime_paths(&store, "dev");
        let y = gvproxy_yaml(&cfg, &rp, 2222);
        assert!(y.starts_with(&format!(
            "listen:\n  - unix://{}\ninterfaces:\n  bess: unixpacket://{}\n",
            rp.gvproxy_sock.display(),
            rp.bess.display()
        )));
        assert!(y.contains("  gatewayMacAddress: 5a:94:ef:e4:0c:dd\n"));
        assert!(y.contains("    \"127.0.0.1:2222\": \"192.168.127.2:22\"\n"));
        assert!(y.contains("    \"127.0.0.1:8080\": \"192.168.127.2:80\"\n"));
        assert!(y.contains("  nat:\n    \"192.168.127.254\": \"127.0.0.1\"\n"));
        assert!(y.ends_with("  dhcpStaticLeases:\n    \"192.168.127.2\": \"5a:94:ef:e4:0c:ee\"\n"));
    }

    #[test]
    fn gvproxy_yaml_forward_protocols() {
        let store = Store::from_root(PathBuf::from("/tmp/u4t-yaml-proto"));
        let mut cfg = Config::default();
        cfg.name = "dev".to_string();
        let rule = |name: &str, port: i32, proto: &str| crate::config::ForwardRule {
            name: name.to_string(),
            host: "127.0.0.1".to_string(),
            host_port: port,
            guest_port: 53,
            proto: proto.to_string(),
        };
        cfg.forwards.push(rule("tcp", 8080, "tcp"));
        cfg.forwards.push(rule("http", 8081, "http"));
        cfg.forwards.push(rule("udp", 5353, "udp"));
        let rp = runtime_paths(&store, "dev");
        let y = gvproxy_yaml(&cfg, &rp, 2222);
        println!("{y}");
        // tcp and http produce identical plain TCP keys...
        assert!(y.contains("    \"127.0.0.1:8080\": \"192.168.127.2:53\"\n"), "{y}");
        assert!(y.contains("    \"127.0.0.1:8081\": \"192.168.127.2:53\"\n"), "{y}");
        // ...while udp gets the local-address prefix.
        assert!(y.contains("    \"udp:127.0.0.1:5353\": \"192.168.127.2:53\"\n"), "{y}");
        assert!(!y.contains("tcp:127.0.0.1:8080"), "{y}");
        assert!(!y.contains("http:127.0.0.1:8081"), "{y}");
    }

    #[test]
    fn boot_scan_ignores_old_log_and_detects_markers() {
        let old = b"old boot\nKernel panic - not syncing: boom\ndefault login:";
        let offset = old.len() as u64;
        // Nothing new yet.
        assert!(boot_scan(old, offset).is_none());
        let mut data = old.to_vec();
        data.extend_from_slice(b"\nnew boot\n");
        let (fresh, ready, panic) = boot_scan(&data, offset).unwrap();
        assert_eq!(fresh, b"\nnew boot\n");
        assert!(!ready && !panic);

        let mut data2 = old.to_vec();
        data2.extend_from_slice(b"\nWelcome\ndefault login: root\n");
        let (_, ready, panic) = boot_scan(&data2, offset).unwrap();
        assert!(ready && !panic);

        let mut data3 = old.to_vec();
        data3.extend_from_slice(b"\nKernel panic - not syncing: nope\n");
        let (_, ready, panic) = boot_scan(&data3, offset).unwrap();
        assert!(!ready && panic);
    }

    #[test]
    fn console_log_rotation_at_eight_mib() {
        let dir = std::env::temp_dir().join(format!("uml4t-rotate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("console.log");
        std::fs::write(&log, b"x").unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(&log).unwrap();
        f.set_len(LOG_ROTATE).unwrap(); // exactly 8 MiB: no rotation
        rotate_console_log(&log);
        assert!(log.exists());
        f.set_len(LOG_ROTATE + 1).unwrap(); // one byte more: rotate
        std::fs::write(dir.join("console.log.1"), b"stale").unwrap();
        rotate_console_log(&log);
        assert!(!log.exists());
        assert_eq!(std::fs::metadata(dir.join("console.log.1")).unwrap().len(), LOG_ROTATE + 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn stream_boot_log_reads_synthetic_console_log() {
        let store = tmp_store("bootlog");
        let rp = runtime_paths(&store, "dev");
        std::fs::create_dir_all(rp.logfile.parent().unwrap()).unwrap();
        // An old login prompt before the offset must not count as this boot.
        std::fs::write(&rp.logfile, b"stale default login:\n").unwrap();
        let offset = util::file_size(&rp.logfile);
        std::fs::write(&rp.logfile, b"stale default login:\nbooting...\n").unwrap();
        assert!(!stream_boot_log(&rp, offset, 1));
        std::fs::write(
            &rp.logfile,
            b"stale default login:\nbooting...\ndefault login: root\n",
        )
        .unwrap();
        assert!(stream_boot_log(&rp, offset, 5));
        std::fs::write(
            &rp.logfile,
            b"stale default login:\nbooting...\nKernel panic - not syncing\n",
        )
        .unwrap();
        assert!(!stream_boot_log(&rp, offset, 5));
        let _ = std::fs::remove_dir_all(&store.root);
    }

    #[test]
    fn read_log_since_reads_tail_and_handles_truncation() {
        let dir = std::env::temp_dir().join(format!("uml4t-logsince-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("console.log");
        std::fs::write(&log, b"0123456789").unwrap();

        let mut offset = 4u64;
        let tail = read_log_since(&log, &mut offset);
        assert_eq!(tail.as_slice(), b"456789");
        assert_eq!(offset, 4, "the caller advances the offset");
        offset += tail.len() as u64;
        // Nothing new: no bytes are returned (and none are re-read).
        assert!(read_log_since(&log, &mut offset).is_empty());

        // Truncated below the offset: restart from 0.
        std::fs::write(&log, b"abc").unwrap();
        let mut offset = 9u64;
        assert_eq!(read_log_since(&log, &mut offset).as_slice(), b"abc");
        assert_eq!(offset, 0);

        // Missing file: no data, offset untouched.
        let mut offset = 3u64;
        assert!(read_log_since(&dir.join("missing.log"), &mut offset).is_empty());
        assert_eq!(offset, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stream_boot_log_resets_offset_after_truncation() {
        let store = tmp_store("bootlog-trunc");
        let rp = runtime_paths(&store, "dev");
        std::fs::create_dir_all(rp.logfile.parent().unwrap()).unwrap();
        std::fs::write(&rp.logfile, vec![b'x'; 4096]).unwrap();
        let offset = util::file_size(&rp.logfile);
        // The log was rotated/truncated: the old offset is past EOF now, and
        // the marker in the new (shorter) contents must still be seen.
        std::fs::write(&rp.logfile, b"default login: root\n").unwrap();
        assert!(stream_boot_log(&rp, offset, 5));
        let _ = std::fs::remove_dir_all(&store.root);
    }

    /// bionic LP64 layout: sizeof(sigaction) == 32 with flags first
    /// (bits/signal_types.h). A field-order regression here would silently
    /// corrupt signal masks at runtime, so pin it at compile/test time.
    #[test]
    fn ffi_struct_layouts_match_bionic() {
        use super::ffi::{SigAction, Termios, Winsize};
        use std::mem::{offset_of, size_of};
        #[cfg(target_os = "android")]
        {
            assert_eq!(size_of::<SigAction>(), 32);
            assert_eq!(offset_of!(SigAction, sa_flags), 0);
            assert_eq!(offset_of!(SigAction, sa_handler), 8);
            assert_eq!(offset_of!(SigAction, sa_mask), 16);
            assert_eq!(offset_of!(SigAction, sa_restorer), 24);
            assert_eq!(size_of::<Termios>(), 36);
            assert_eq!(offset_of!(Termios, c_cc), 17);
        }
        assert_eq!(size_of::<Winsize>(), 8);
    }

    /// Locks the C wait-status semantics (glibc/bionic macros).
    #[test]
    fn wait_status_macros_match_glibc() {
        // (raw status, exited?, exit code, signaled?, term signal, stopped?)
        let cases: &[(c_int, bool, c_int, bool, c_int, bool)] = &[
            (0, true, 0, false, 0, false),
            (1, false, 0, true, 1, false),   // killed by SIGHUP
            (256, true, 1, false, 0, false), // exit(1)
            (2, false, 0, true, 2, false),   // SIGINT
            (6, false, 0, true, 6, false),   // SIGABRT
            (9, false, 0, true, 9, false),   // SIGKILL
            (15, false, 0, true, 15, false), // SIGTERM
            (137, false, 0, true, 9, false), // 0x89: SIGKILL + core flag
            (127, false, 0, false, 127, true), // 0x7f: stopped, not signaled
            (0x137, false, 0, true, 55, false), // low byte 0x37: not a stop status
            (0x137f, false, 0, false, 0x7f, true), // stopped by SIGSTOP (19 << 8 | 0x7f)
        ];
        for &(st, exited, code, signaled, sig, stopped) in cases {
            assert_eq!(wifexited(st), exited, "WIFEXITED({st:#x})");
            if exited {
                assert_eq!(wexitstatus(st), code, "WEXITSTATUS({st:#x})");
            }
            assert_eq!(wifsignaled(st), signaled, "WIFSIGNALED({st:#x})");
            if signaled {
                assert_eq!(wtermsig(st), sig, "WTERMSIG({st:#x})");
            }
            // glibc WIFSTOPPED: (status & 0xff) == 0x7f
            assert_eq!((st & 0xff) == 0x7f, stopped, "WIFSTOPPED({st:#x})");
        }
    }

    #[test]
    fn pid_text_parsing_matches_strtol() {
        assert_eq!(strtol_prefix(b"123\n"), 123);
        assert_eq!(strtol_prefix(b"  -7x"), -7);
        assert_eq!(strtol_prefix(b"abc"), 0);
        assert_eq!(strtol_prefix(b""), 0);
        // Raw non-UTF-8 bytes: digits still parse, junk prefix yields 0.
        assert_eq!(strtol_prefix(b"42\xff"), 42);
        assert_eq!(strtol_prefix(b"\xff42"), 0);
    }

    #[test]
    fn write_all_retries_eagain_until_drained() {
        let (r, w) = pipe_pair();
        set_nonblock(w);
        let data: Vec<u8> = (0..131072u32).map(|i| (i % 251) as u8).collect();
        let expect = data.clone();
        let reader = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            let mut got = Vec::new();
            let mut buf = [0u8; 8192];
            while got.len() < expect.len() {
                let n = unsafe { ffi::read(r, buf.as_mut_ptr() as *mut c_void, buf.len()) };
                if n <= 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n as usize]);
            }
            unsafe { ffi::close(r) };
            got
        });
        assert!(write_all(w, &data));
        unsafe { ffi::close(w) };
        let got = reader.join().unwrap();
        assert_eq!(got.len(), data.len());
        assert_eq!(got, data);
    }

    #[test]
    fn write_all_fails_on_closed_fd() {
        let (r, w) = pipe_pair();
        unsafe { ffi::close(r) };
        assert!(!write_all(w, b"x"));
        unsafe { ffi::close(w) };
    }

    #[test]
    fn read_line_timeout_reads_and_times_out() {
        let (mut a, b) = UnixStream::pair().unwrap();
        a.write_all(b"ERR boom\n").unwrap();
        assert_eq!(read_line_timeout(b.as_raw_fd(), 1000), "ERR boom");
        // No data: returns an empty string after the timeout.
        let start = Instant::now();
        assert_eq!(read_line_timeout(b.as_raw_fd(), 150), "");
        assert!(start.elapsed() >= Duration::from_millis(100));
    }

    #[test]
    fn handle_command_protocol_replies() {
        let store = tmp_store("proto");
        let mut sup = test_supervisor(&store, "dev");
        let (master_r, master_w) = pipe_pair();
        sup.master = master_w;

        // PING -> pong, then the client is closed.
        let (client, mut peer) = UnixStream::pair().unwrap();
        sup.clients.push(Client::new(client.into_raw_fd()));
        sup.handle_command(0, b"PING");
        assert_eq!(read_available(&mut peer), "pong\n");
        assert!(sup.clients[0].fd < 0);

        // Unknown command.
        sup.clients.clear();
        let (client, mut peer) = UnixStream::pair().unwrap();
        sup.clients.push(Client::new(client.into_raw_fd()));
        sup.handle_command(0, b"NOPE");
        assert_eq!(read_available(&mut peer), "err unknown command\n");

        // EXEC writes the done-marker wrapper to the console.
        sup.clients.clear();
        let (client, mut peer) = UnixStream::pair().unwrap();
        sup.clients.push(Client::new(client.into_raw_fd()));
        sup.handle_command(0, b"EXEC echo hi");
        assert_eq!(sup.clients[0].mode, ClientMode::Exec);
        assert!(sup.exec_busy);
        let mut wire = Vec::new();
        let mut buf = [0u8; 256];
        let n = unsafe { ffi::read(master_r, buf.as_mut_ptr() as *mut c_void, buf.len()) };
        wire.extend_from_slice(&buf[..n.max(0) as usize]);
        assert_eq!(
            String::from_utf8_lossy(&wire),
            "echo hi; printf '\\n__UML4T_DONE_%s__\\n' $$;\n"
        );
        // A second EXEC while busy is rejected.
        let (client2, mut peer2) = UnixStream::pair().unwrap();
        sup.clients.push(Client::new(client2.into_raw_fd()));
        sup.handle_command(1, b"EXEC true");
        assert_eq!(read_available(&mut peer2), "err busy\n");

        // STOP acknowledges and requests shutdown (Ctrl-C + poweroff).
        sup.clients.clear();
        let (client, mut peer) = UnixStream::pair().unwrap();
        sup.clients.push(Client::new(client.into_raw_fd()));
        sup.handle_command(0, b"STOP");
        assert_eq!(read_available(&mut peer), "ok\n");
        assert!(sup.stopping);
        let n = unsafe { ffi::read(master_r, buf.as_mut_ptr() as *mut c_void, buf.len()) };
        assert_eq!(&buf[..n.max(0) as usize], b"\x03sync; poweroff -f\n");

        // ATTACH without a guest is still allowed (live console only).
        sup.clients.clear();
        let (client, mut peer) = UnixStream::pair().unwrap();
        sup.clients.push(Client::new(client.into_raw_fd()));
        sup.handle_command(0, b"ATTACH 24 80");
        assert_eq!(sup.clients[0].mode, ClientMode::Attach);
        let reply = read_available(&mut peer);
        assert!(reply.contains("[uml4t] attached"), "{reply:?}");
        assert!(reply.contains("Ctrl-D detach"), "{reply:?}");

        unsafe {
            ffi::close(master_r);
        }
        let _ = std::fs::remove_dir_all(&store.root);
    }

    #[test]
    fn exec_without_guest_is_rejected() {
        let store = tmp_store("execnoguest");
        let mut sup = test_supervisor(&store, "dev");
        let (client, mut peer) = UnixStream::pair().unwrap();
        sup.clients.push(Client::new(client.into_raw_fd()));
        sup.handle_command(0, b"EXEC true");
        assert_eq!(
            read_available(&mut peer),
            "err empty or guest not ready\n"
        );
        let _ = std::fs::remove_dir_all(&store.root);
    }

    #[test]
    fn exec_client_disconnect_clears_busy() {
        let store = tmp_store("execdisc");
        let mut sup = test_supervisor(&store, "dev");
        let (master_r, master_w) = pipe_pair();
        sup.master = master_w;
        let (client, peer) = UnixStream::pair().unwrap();
        sup.clients.push(Client::new(client.into_raw_fd()));
        sup.handle_command(0, b"EXEC true");
        assert!(sup.exec_busy);
        assert_eq!(sup.clients[0].mode, ClientMode::Exec);
        // The Exec client goes away before the done marker arrives. Once its
        // fd is closed the timeout loop can no longer see it, so the busy flag
        // must be released on the close path or the supervisor stays "busy"
        // forever.
        drop(peer);
        sup.client_event(0, POLLIN);
        assert!(!sup.exec_busy);
        assert!(sup.clients[0].fd < 0);
        sup.clients.retain(|c| c.fd >= 0);
        assert!(sup.clients.is_empty());
        unsafe {
            ffi::close(master_r);
        }
        let _ = std::fs::remove_dir_all(&store.root);
    }

    #[test]
    fn exec_timeout_scan_detects_marker_across_chunks() {
        // The marker can be split at any point between two socket reads.
        for split in 0..=EXEC_TIMEOUT_MSG.len() {
            let mut scan = ExecTimeoutScan::default();
            scan.feed(&EXEC_TIMEOUT_MSG[..split]);
            scan.feed(&EXEC_TIMEOUT_MSG[split..]);
            assert!(scan.timed_out(), "split at {split}");
        }
        // Ordinary output alone is not a timeout.
        let mut scan = ExecTimeoutScan::default();
        scan.feed(b"login: ");
        assert!(!scan.timed_out());
    }

    #[test]
    fn exec_timeout_scan_ignores_other_messages() {
        let mut scan = ExecTimeoutScan::default();
        scan.feed(b"hi\n[uml4t: output limit reached]\n");
        assert!(!scan.timed_out());
        // A truncated marker followed by unrelated bytes is not a match.
        scan.feed(b"[uml4t: exec tim");
        scan.feed(b"XX not a timeout\n");
        assert!(!scan.timed_out());
    }

    /// Run `exec_in` against a fake supervisor that writes `payload` and then
    /// hangs up, and return the CLI exit code.
    fn exec_exit_code(payload: &[u8]) -> i32 {
        let store = tmp_store("exec-exit");
        let rp = runtime_paths(&store, "dev");
        std::fs::create_dir_all(&rp.dir).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&rp.sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        std::fs::write(&rp.pidfile, format!("{}\n", std::process::id())).unwrap();
        let payload = payload.to_vec();
        let server = std::thread::spawn(move || {
            // Bounded accept: never hang the suite if the client bails out.
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut conn, _)) => {
                        let mut req = [0u8; 256];
                        let _ = conn.read(&mut req);
                        conn.write_all(&payload).unwrap();
                        return;
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        });
        let mut cfg = Config::default();
        cfg.name = "dev".to_string();
        let rc = exec_in(&store, &cfg, "true");
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&store.root);
        rc
    }

    #[test]
    fn exec_exit_status_reports_timeout() {
        // Timeout: the supervisor writes the marker and hangs up, so the
        // command never ran and the CLI must not exit 0.
        assert_eq!(exec_exit_code(EXEC_TIMEOUT_MSG), 1);
        // Completed command (EOF with no marker) is still a success.
        assert_eq!(exec_exit_code(b""), 0);
        // The output-limit path keeps its existing success status.
        assert_eq!(exec_exit_code(b"[uml4t: output limit reached]\n"), 0);
    }

    #[test]
    fn cpath_preserves_raw_os_bytes() {
        use std::ffi::OsStr;
        let p = Path::new(OsStr::from_bytes(b"/tmp/u4t-\xff\xfe.sock"));
        assert_eq!(cpath(p).as_bytes(), b"/tmp/u4t-\xff\xfe.sock");
        // os_prefixed builds gvproxy's unix:// args from the same raw bytes.
        let arg = os_prefixed(b"unix://", p);
        assert_eq!(arg.as_os_str().as_bytes(), b"unix:///tmp/u4t-\xff\xfe.sock");
    }

    #[test]
    fn handshake_tolerates_invalid_utf8() {
        let store = tmp_store("hs-bytes");
        let mut sup = test_supervisor(&store, "dev");
        let (client, mut peer) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        sup.clients.push(Client::new(client.into_raw_fd()));
        // C++ trims bytes and compares byte prefixes; stray non-UTF-8 bytes
        // must not panic or be silently dropped.
        peer.write_all(b" \xffPING\xff \n").unwrap();
        sup.handle_handshake(0);
        assert_eq!(read_available(&mut peer), "err unknown command\n");
        let _ = std::fs::remove_dir_all(&store.root);
    }

    #[test]
    fn handshake_ping_attach_and_detach() {
        let store = tmp_store("hs");
        let mut sup = test_supervisor(&store, "dev");
        let (master_r, master_w) = pipe_pair();
        sup.master = master_w;
        set_nonblock(master_r);
        let (client, mut peer) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        sup.clients.push(Client::new(client.into_raw_fd()));

        peer.write_all(b"PING\n").unwrap();
        sup.handle_handshake(0);
        assert_eq!(read_available(&mut peer), "pong\n");
        assert!(sup.clients[0].fd < 0);
        sup.clients.clear();

        // ATTACH then forward bytes, Ctrl-D detaches.
        let (client, mut peer) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        sup.clients.push(Client::new(client.into_raw_fd()));
        peer.write_all(b"ATTACH\n").unwrap();
        sup.handle_handshake(0);
        assert_eq!(sup.clients[0].mode, ClientMode::Attach);
        let mut reply = [0u8; 256];
        let n = unsafe { ffi::read(master_r, reply.as_mut_ptr() as *mut c_void, reply.len()) };
        assert_eq!(n, -1); // nothing written to the guest yet (EAGAIN)
        let _ = read_available(&mut peer);

        peer.write_all(b"hi\x04").unwrap();
        sup.handle_handshake(0);
        let mut buf = [0u8; 16];
        let n = unsafe { ffi::read(master_r, buf.as_mut_ptr() as *mut c_void, buf.len()) };
        assert_eq!(&buf[..n as usize], b"hi");
        assert!(sup.clients[0].fd < 0);

        unsafe {
            ffi::close(master_r);
        }
        let _ = std::fs::remove_dir_all(&store.root);
    }
}
