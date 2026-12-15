//! Strings, device identity, process/shell helpers and pretty output.
//! Faithful port of arm64/src/util.hpp / util.cpp.
//!
//! Only the glibc/bionic symbols the C++ code already uses are declared here
//! (no libc crate); everything else is std.

use std::ffi::{c_char, c_int, c_short, c_uint, c_void, CStr, CString};
use std::fs::{File, OpenOptions};
use std::io::{IsTerminal, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// ---- global presentation switches -----------------------------------------
static G_COLOR: AtomicBool = AtomicBool::new(true);
static G_UNICODE: AtomicBool = AtomicBool::new(true);

pub fn color() -> bool {
    G_COLOR.load(Ordering::Relaxed)
}
pub fn set_color(v: bool) {
    G_COLOR.store(v, Ordering::Relaxed);
}
pub fn unicode() -> bool {
    G_UNICODE.load(Ordering::Relaxed)
}
pub fn set_unicode(v: bool) {
    G_UNICODE.store(v, Ordering::Relaxed);
}

// ---- libc FFI (std links libc already; no libc crate) -----------------------
mod ffi {
    use std::ffi::{c_char, c_int, c_short, c_uint, c_void};

    #[repr(C)]
    pub struct Tm {
        pub tm_sec: c_int,
        pub tm_min: c_int,
        pub tm_hour: c_int,
        pub tm_mday: c_int,
        pub tm_mon: c_int,
        pub tm_year: c_int,
        pub tm_wday: c_int,
        pub tm_yday: c_int,
        pub tm_isdst: c_int,
        pub tm_gmtoff: std::ffi::c_long,
        pub tm_zone: *const c_char,
    }

    impl Default for Tm {
        fn default() -> Self {
            Tm {
                tm_sec: 0,
                tm_min: 0,
                tm_hour: 0,
                tm_mday: 0,
                tm_mon: 0,
                tm_year: 0,
                tm_wday: 0,
                tm_yday: 0,
                tm_isdst: 0,
                tm_gmtoff: 0,
                tm_zone: std::ptr::null(),
            }
        }
    }

    #[repr(C)]
    pub struct PollFd {
        pub fd: c_int,
        pub events: c_short,
        pub revents: c_short,
    }

    #[repr(C)]
    pub struct SockAddr {
        pub sa_family: u16,
        pub sa_data: [u8; 14],
    }

    #[repr(C)]
    pub struct SockAddrIn {
        pub sin_family: u16,
        pub sin_port: u16,
        pub sin_addr: [u8; 4],
        pub sin_zero: [u8; 8],
    }

    #[repr(C)]
    pub struct IfAddrs {
        pub ifa_next: *mut IfAddrs,
        pub ifa_name: *mut c_char,
        pub ifa_flags: c_uint,
        pub ifa_addr: *mut SockAddr,
        pub ifa_netmask: *mut SockAddr,
        pub ifa_ifu: *mut SockAddr,
        pub ifa_data: *mut c_void,
    }

    extern "C" {
        pub fn localtime_r(t: *const i64, tm: *mut Tm) -> *mut Tm;
        pub fn gethostname(name: *mut c_char, len: usize) -> c_int;
        pub fn kill(pid: c_int, sig: c_int) -> c_int;
        pub fn access(path: *const c_char, mode: c_int) -> c_int;
        pub fn getifaddrs(ifap: *mut *mut IfAddrs) -> c_int;
        pub fn freeifaddrs(ifa: *mut IfAddrs);
        pub fn inet_ntop(af: c_int, src: *const c_void, dst: *mut c_char, size: u32) -> *const c_char;
        pub fn inet_pton(af: c_int, src: *const c_char, dst: *mut c_void) -> c_int;
        pub fn poll(fds: *mut PollFd, nfds: u32, timeout: c_int) -> c_int;
        pub fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
        pub fn srand(seed: c_uint);
        pub fn rand() -> c_int;
        pub fn strerror(errnum: c_int) -> *mut c_char;
    }
}

const X_OK: c_int = 1;
const F_GETFL: c_int = 3;
const F_SETFL: c_int = 4;
const O_NONBLOCK: c_int = 0o4000;
const AF_INET: c_int = 2;
const IFF_LOOPBACK: c_uint = 0x8;
const POLLIN: c_short = 0x0001;
const POLLERR: c_short = 0x0008;
const POLLHUP: c_short = 0x0010;

/// C `strerror` text for an errno, used where the C++ code embeds it in errors.
pub fn strerror(errno: i32) -> String {
    unsafe {
        let p = ffi::strerror(errno);
        if p.is_null() {
            return format!("errno {errno}");
        }
        CStr::from_ptr(p).to_string_lossy().into_owned()
    }
}

// ---- strings / misc --------------------------------------------------------

pub fn trim(s: &str) -> String {
    s.trim_matches(|c: char| c == ' ' || c == '\t' || c == '\r' || c == '\n')
        .to_string()
}

/// Byte-oriented equivalent of the C++ `trim` (ASCII space, tab, CR, LF).
/// Used wherever the C++ code treats a file/protocol payload as raw bytes.
pub fn trim_bytes(s: &[u8]) -> &[u8] {
    let mut a = 0usize;
    let mut b = s.len();
    while a < b && matches!(s[a], b' ' | b'\t' | b'\r' | b'\n') {
        a += 1;
    }
    while b > a && matches!(s[b - 1], b' ' | b'\t' | b'\r' | b'\n') {
        b -= 1;
    }
    &s[a..b]
}

pub fn split(s: &str, sep: char) -> Vec<String> {
    s.split(sep).map(|v| v.to_string()).collect()
}

pub fn starts_with(s: &str, p: &str) -> bool {
    s.starts_with(p)
}

pub fn ends_with(s: &str, p: &str) -> bool {
    s.ends_with(p)
}

pub fn join(v: &[String], sep: &str) -> String {
    v.join(sep)
}

pub fn human_size(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0usize;
    while v >= 1024.0 && u < 4 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{v:.0} {}", UNITS[u])
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

pub fn now_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    iso_from_unix(secs)
}

fn iso_from_unix(secs: i64) -> String {
    let mut tm = ffi::Tm::default();
    unsafe {
        ffi::localtime_r(&secs, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

pub fn random_hex(bytes: usize) -> String {
    let bytes = bytes.min(64);
    let mut out = String::new();
    let mut buf = [0u8; 64];
    let mut n: usize = 0;
    if let Ok(mut f) = File::open("/dev/urandom") {
        if let Ok(got) = f.read(&mut buf[..bytes]) {
            n = got;
        }
    }
    const HX: &[u8; 16] = b"0123456789abcdef";
    for b in &buf[..n] {
        out.push(HX[(b >> 4) as usize] as char);
        out.push(HX[(b & 15) as usize] as char);
    }
    if out.is_empty() {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let seed = ((secs as u64) ^ (std::process::id() as u64)) as u32;
        unsafe {
            ffi::srand(seed);
            for _ in 0..bytes * 2 {
                out.push(HX[(ffi::rand() & 15) as usize] as char);
            }
        }
    }
    out
}

pub fn getenv_or(name: &str, fallback: &str) -> String {
    match std::env::var_os(name) {
        Some(v) if !v.is_empty() => v.to_string_lossy().into_owned(),
        _ => fallback.to_string(),
    }
}

// ---- files / processes -----------------------------------------------------

pub fn read_file_bytes(p: &Path, ok: Option<&mut bool>) -> Vec<u8> {
    match std::fs::read(p) {
        Ok(data) => {
            if let Some(flag) = ok {
                *flag = true;
            }
            data
        }
        Err(_) => {
            if let Some(flag) = ok {
                *flag = false;
            }
            Vec::new()
        }
    }
}

pub fn read_file(p: &Path, ok: Option<&mut bool>) -> String {
    String::from_utf8_lossy(&read_file_bytes(p, ok)).into_owned()
}

pub fn write_file(p: &Path, data: &[u8], mode: u32) -> bool {
    let mut f = match OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(p)
    {
        Ok(f) => f,
        Err(_) => return false,
    };
    if f.write_all(data).is_err() {
        return false;
    }
    if f.set_permissions(std::fs::Permissions::from_mode(mode)).is_err() {
        return false;
    }
    true
}

pub fn ensure_dir(p: &Path) -> bool {
    if p.as_os_str().is_empty() {
        return true;
    }
    std::fs::create_dir_all(p).is_ok()
}

pub fn file_size(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

/// Copy `src` to `dst` preserving holes: an all-zero 1 MiB chunk becomes a
/// seek instead of a write, so sparse images stay sparse. Permissions are
/// copied like `std::fs::copy` does.
pub fn copy_sparse(src: &Path, dst: &Path) -> std::io::Result<()> {
    const CHUNK: usize = 1024 * 1024;
    let meta = std::fs::metadata(src)?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the source path is neither a regular file nor a symlink to a regular file",
        ));
    }
    let mut input = File::open(src)?;
    let mut output = File::create(dst)?;
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf[..n].iter().all(|&b| b == 0) {
            output.seek(SeekFrom::Current(n as i64))?;
        } else {
            output.write_all(&buf[..n])?;
        }
    }
    // Trailing holes: the last seek may have moved past EOF without a write.
    output.set_len(meta.len())?;
    std::fs::set_permissions(dst, meta.permissions())?;
    Ok(())
}

pub fn which(prog: &str) -> String {
    if prog.contains('/') {
        let c = match CString::new(prog) {
            Ok(c) => c,
            Err(_) => return String::new(),
        };
        return if unsafe { ffi::access(c.as_ptr(), X_OK) } == 0 {
            prog.to_string()
        } else {
            String::new()
        };
    }
    let path = getenv_or("PATH", "");
    for d in split(&path, ':') {
        if d.is_empty() {
            continue;
        }
        let cand = format!("{d}/{prog}");
        let c = match CString::new(cand.clone()) {
            Ok(c) => c,
            Err(_) => continue,
        };
        if unsafe { ffi::access(c.as_ptr(), X_OK) } == 0 {
            return cand;
        }
    }
    String::new()
}

pub fn pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    if unsafe { ffi::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(1) // EPERM
}

pub fn process_matches(pid: i32, needle: &str) -> bool {
    process_matches_bytes(pid, needle.as_bytes())
}

/// Byte-exact C++ `process_matches`: the cmdline is raw bytes (non-UTF-8
/// included), NUL separators become spaces, and the needle is matched as bytes.
pub fn process_matches_bytes(pid: i32, needle: &[u8]) -> bool {
    if !pid_alive(pid) {
        return false;
    }
    let cmd = read_file_bytes(Path::new(&format!("/proc/{pid}/cmdline")), None);
    cmdline_matches(&cmd, needle)
}

/// C++ `process_matches` body after reading `/proc/<pid>/cmdline`.
fn cmdline_matches(cmd: &[u8], needle: &[u8]) -> bool {
    if cmd.is_empty() {
        return true; // kernel thread / permission oddity
    }
    if needle.is_empty() {
        return true; // C++ find("") == 0
    }
    let mut buf = cmd.to_vec();
    for c in buf.iter_mut() {
        if *c == 0 {
            *c = b' ';
        }
    }
    buf.windows(needle.len()).any(|w| w == needle)
}

/// `std::stol` semantics on raw bytes: C-locale whitespace, optional sign,
/// decimal digits, trailing junk ignored. Returns None when no conversion is
/// possible or the value overflows `long`.
fn stol_prefix(b: &[u8]) -> Option<i64> {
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
    let mut v: i128 = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        v = v * 10 + i128::from(b[i] - b'0');
        i += 1;
    }
    if i == start {
        return None;
    }
    if neg {
        v = -v;
    }
    if v < i64::MIN as i128 || v > i64::MAX as i128 {
        return None;
    }
    Some(v as i64)
}

pub fn read_pid(p: &Path) -> i32 {
    let data = read_file_bytes(p, None);
    let s = trim_bytes(&data);
    if s.is_empty() {
        return -1;
    }
    match stol_prefix(s) {
        Some(v) => v as i32,
        None => -1,
    }
}

#[derive(Clone, Debug)]
pub struct CmdResult {
    pub status: i32,
    pub out: String,
    pub err: String,
}

impl Default for CmdResult {
    fn default() -> Self {
        CmdResult {
            status: -1,
            out: String::new(),
            err: String::new(),
        }
    }
}

impl CmdResult {
    pub fn ok(&self) -> bool {
        self.status == 0
    }
}

pub fn run_capture(argv: &[String], spinner: &str) -> CmdResult {
    let mut r = CmdResult::default();
    if argv.is_empty() {
        r.status = 127;
        return r;
    }
    let mut child = match Command::new(&argv[0])
        .args(&argv[1..])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => {
            r.status = 127;
            return r;
        }
    };
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    if let Some(p) = out_pipe.as_ref() {
        unsafe {
            let fl = ffi::fcntl(p.as_raw_fd(), F_GETFL);
            ffi::fcntl(p.as_raw_fd(), F_SETFL, fl | O_NONBLOCK);
        }
    }
    if let Some(p) = err_pipe.as_ref() {
        unsafe {
            let fl = ffi::fcntl(p.as_raw_fd(), F_GETFL);
            ffi::fcntl(p.as_raw_fd(), F_SETFL, fl | O_NONBLOCK);
        }
    }

    let animate = !spinner.is_empty() && std::io::stderr().is_terminal();
    const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    const ASCII_FRAMES: [&str; 4] = ["|", "/", "-", "\\"];
    let mut frame = 0usize;
    let mut last = Instant::now();

    let mut out_bytes: Vec<u8> = Vec::new();
    let mut err_bytes: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8192];
    let mut open_fds = 2;
    while open_fds > 0 {
        let mut pfd: Vec<ffi::PollFd> = Vec::with_capacity(2);
        if let Some(p) = out_pipe.as_ref() {
            pfd.push(ffi::PollFd {
                fd: p.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            });
        }
        if let Some(p) = err_pipe.as_ref() {
            pfd.push(ffi::PollFd {
                fd: p.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            });
        }
        let timeout = if animate { 80 } else { 500 };
        let pr = unsafe { ffi::poll(pfd.as_mut_ptr(), pfd.len() as u32, timeout) };
        if pr > 0 {
            for entry in pfd.iter() {
                if entry.revents & (POLLIN | POLLHUP | POLLERR) == 0 {
                    continue;
                }
                let fd = entry.fd;
                let is_out = out_pipe.as_ref().map(|p| p.as_raw_fd()) == Some(fd);
                loop {
                    let got = if is_out {
                        match out_pipe.as_mut() {
                            Some(p) => p.read(&mut buf),
                            None => break,
                        }
                    } else {
                        match err_pipe.as_mut() {
                            Some(p) => p.read(&mut buf),
                            None => break,
                        }
                    };
                    match got {
                        Ok(0) => {
                            if is_out {
                                out_pipe = None;
                            } else {
                                err_pipe = None;
                            }
                            open_fds -= 1;
                            break;
                        }
                        Ok(n) => {
                            if is_out {
                                out_bytes.extend_from_slice(&buf[..n]);
                            } else {
                                err_bytes.extend_from_slice(&buf[..n]);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            if is_out {
                                out_pipe = None;
                            } else {
                                err_pipe = None;
                            }
                            open_fds -= 1;
                            break;
                        }
                    }
                }
            }
        }
        if animate {
            let now = Instant::now();
            if now.duration_since(last) > Duration::from_millis(80) {
                last = now;
                let f = if unicode() {
                    FRAMES[frame % 10]
                } else {
                    ASCII_FRAMES[frame % 4]
                };
                frame += 1;
                if color() {
                    eprint!("\r\x1b[2K  \x1b[38;5;81m{f}\x1b[0m {spinner}");
                } else {
                    eprint!("\r\x1b[2K  {f} {spinner}");
                }
                let _ = std::io::stderr().flush();
            }
        }
    }

    let status = child.wait();
    if animate {
        eprint!("\r\x1b[2K");
        let _ = std::io::stderr().flush();
    }
    r.out = String::from_utf8_lossy(&out_bytes).into_owned();
    r.err = String::from_utf8_lossy(&err_bytes).into_owned();
    match status {
        Ok(st) => {
            use std::os::unix::process::ExitStatusExt;
            if let Some(code) = st.code() {
                r.status = code;
            } else if let Some(sig) = st.signal() {
                r.status = 128 + sig;
            } else {
                r.status = -1;
            }
        }
        Err(_) => r.status = -1,
    }
    r
}

pub fn run_inherit(argv: &[String]) -> i32 {
    if argv.is_empty() {
        return 127;
    }
    match Command::new(&argv[0]).args(&argv[1..]).status() {
        Ok(st) => {
            use std::os::unix::process::ExitStatusExt;
            if let Some(code) = st.code() {
                code
            } else if let Some(sig) = st.signal() {
                128 + sig
            } else {
                -1
            }
        }
        Err(_) => 127,
    }
}

// ---- device identity -------------------------------------------------------

pub fn sanitize_hostname(s: &str) -> String {
    // C++ iterates raw bytes (`for (char c : s)`) and `std::isalnum` in the C
    // locale only accepts ASCII, so every non-ASCII UTF-8 byte is a separator
    // and the 63 limit counts bytes, not characters.
    let mut out = String::new();
    let mut dash = false;
    for &c in s.as_bytes() {
        if c.is_ascii_alphanumeric() || c == b'.' {
            out.push(c as char);
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
        if out.len() >= 63 {
            break;
        }
    }
    while out.ends_with('-') || out.ends_with('.') {
        out.pop();
    }
    while out.starts_with('-') || out.starts_with('.') {
        out.remove(0);
    }
    out
}

pub fn detect_hostname() -> String {
    // Android properties: model first ("SM-X230"), then device codename.
    const PROPS: [&str; 4] = [
        "ro.product.model",
        "ro.product.marketname",
        "ro.product.device",
        "net.hostname",
    ];
    for prop in PROPS {
        let r = run_capture(
            &[
                "/system/bin/getprop".to_string(),
                prop.to_string(),
            ],
            "",
        );
        if !r.ok() {
            continue;
        }
        let h = sanitize_hostname(&trim(&r.out));
        if !h.is_empty() && h != "localhost" {
            return h;
        }
    }
    let mut buf = [0 as c_char; 256];
    let rc = unsafe { ffi::gethostname(buf.as_mut_ptr(), buf.len() - 1) };
    if rc == 0 {
        let h = sanitize_hostname(&unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy());
        if !h.is_empty() && h != "localhost" {
            return h;
        }
    }
    "uml".to_string()
}

pub fn guest_mac(_name: &str) -> String {
    // gvproxy's default configuration reserves 192.168.127.2 for this MAC
    // (DHCPStaticLeases) and forwards the SSH port to that DeviceIP. Matching
    // it keeps DHCP, the static fallback and the SSH forward on the same
    // address. Every container has its own gvproxy/BESS network, so sharing
    // the MAC between isolated guests is harmless.
    "5a:94:ef:e4:0c:ee".to_string()
}

pub fn derive_ssh_port(name: &str) -> i32 {
    // Keep forwarded ports out of the privileged range and away from the
    // common 2222 default. FNV-1a makes the value stable across runs.
    let mut h: u64 = 14695981039346656037;
    for c in name.bytes() {
        h ^= u64::from(c);
        h = h.wrapping_mul(1099511628211);
    }
    22000 + (h % 8000) as i32
}

pub fn host_lan_ip() -> String {
    let mut ifa: *mut ffi::IfAddrs = std::ptr::null_mut();
    if unsafe { ffi::getifaddrs(&mut ifa) } != 0 {
        return String::new();
    }
    let mut fallback = String::new();
    let mut preferred = String::new();
    let mut cur = ifa;
    while !cur.is_null() {
        let e = unsafe { &*cur };
        cur = e.ifa_next;
        if e.ifa_addr.is_null() || unsafe { (*e.ifa_addr).sa_family } != AF_INET as u16 {
            continue;
        }
        if e.ifa_flags & IFF_LOOPBACK != 0 {
            continue;
        }
        let mut buf = [0 as c_char; 16]; // INET_ADDRSTRLEN
        let sin = e.ifa_addr as *const ffi::SockAddrIn;
        let src = unsafe { (*sin).sin_addr.as_ptr() } as *const c_void;
        let rc = unsafe { ffi::inet_ntop(AF_INET, src, buf.as_mut_ptr(), buf.len() as u32) };
        if rc.is_null() {
            continue;
        }
        let ip = unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        let name = if e.ifa_name.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(e.ifa_name) }
                .to_string_lossy()
                .into_owned()
        };
        if name.starts_with("wlan") || name.starts_with("eth") || name.starts_with("en") {
            preferred = ip;
            break;
        }
        if fallback.is_empty() {
            fallback = ip;
        }
    }
    unsafe { ffi::freeifaddrs(ifa) };
    if preferred.is_empty() {
        fallback
    } else {
        preferred
    }
}

pub fn host_dns_servers() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    fn add(out: &mut Vec<String>, s: &str) {
        let s = trim(s);
        if s.is_empty() {
            return;
        }
        // IPv6 is not plumbed through vec0 yet; only forward IPv4 literals.
        let mut a = [0u8; 4];
        let clean = s.split('\0').next().unwrap_or("");
        let c = match CString::new(clean) {
            Ok(c) => c,
            Err(_) => return,
        };
        if unsafe { ffi::inet_pton(AF_INET, c.as_ptr(), a.as_mut_ptr() as *mut c_void) } != 1 {
            return;
        }
        if s == "0.0.0.0" || s.starts_with("127.") {
            return;
        }
        if !out.iter().any(|v| v == &s) {
            out.push(s);
        }
    }

    let mut files: Vec<String> = Vec::new();
    let prefix = getenv_or("PREFIX", "");
    if !prefix.is_empty() {
        files.push(format!("{prefix}/etc/resolv.conf"));
    }
    files.push("/etc/resolv.conf".to_string());
    for path in &files {
        let mut found = false;
        let data = read_file(Path::new(path), Some(&mut found));
        if !found {
            continue;
        }
        for raw in split(&data, '\n') {
            let line = trim(&raw);
            if !line.starts_with("nameserver") {
                continue;
            }
            let line = trim(&line["nameserver".len()..]);
            add(&mut out, &line);
        }
        if !out.is_empty() {
            break;
        }
    }

    // Android normally exposes DNS through netd, not resolv.conf. These
    // properties are empty on many releases, but cost nothing to consult.
    if out.is_empty() {
        for prop in ["net.dns1", "net.dns2"] {
            let r = run_capture(&["getprop".to_string(), prop.to_string()], "");
            if r.ok() {
                add(&mut out, &trim(&r.out));
            }
        }
    }

    // Public fallbacks keep DNS usable even when Android hides its resolver.
    add(&mut out, "8.8.8.8");
    add(&mut out, "8.8.4.4");
    if out.len() > 3 {
        out.truncate(3);
    }
    out
}

// ---- styling ---------------------------------------------------------------

const ACCENT: &str = "38;5;81";
const GREEN: &str = "38;5;42";
const RED: &str = "38;5;203";
const YELLOW: &str = "38;5;220";
const MAGENTA: &str = "38;5;213";
const GREY: &str = "38;5;245";

pub fn col(s: &str, code: &str) -> String {
    if !color() || code.is_empty() {
        return s.to_string();
    }
    format!("\x1b[{code}m{s}\x1b[0m")
}
pub fn bold(s: &str) -> String {
    col(s, "1")
}
pub fn dim(s: &str) -> String {
    col(s, "2")
}
pub fn accent(s: &str) -> String {
    col(s, ACCENT)
}
pub fn green(s: &str) -> String {
    col(s, GREEN)
}
pub fn red(s: &str) -> String {
    col(s, RED)
}
pub fn yellow(s: &str) -> String {
    col(s, YELLOW)
}
pub fn cyan(s: &str) -> String {
    col(s, ACCENT)
}
pub fn magenta(s: &str) -> String {
    col(s, MAGENTA)
}
pub fn grey(s: &str) -> String {
    col(s, GREY)
}

pub fn pad_to(s: &str, width: usize) -> String {
    if s.len() >= width {
        return s.to_string();
    }
    format!("{s}{}", " ".repeat(width - s.len()))
}

pub fn banner(subtitle: &str) {
    print!("{}", banner_text(subtitle));
}

pub fn banner_text(subtitle: &str) -> String {
    let title = "UML4T  ·  User-Mode Linux for Termux";
    let w = title.len().max(subtitle.len()) + 4;
    let (mut top, mut bot, hor, ver) = if unicode() {
        ("╭".to_string(), "╰".to_string(), "─", "│")
    } else {
        ("+".to_string(), "+".to_string(), "-", "|")
    };
    for _ in 0..w {
        top.push_str(hor);
        bot.push_str(hor);
    }
    top.push_str(if unicode() { "╮" } else { "+" });
    bot.push_str(if unicode() { "╯" } else { "+" });
    let mut out = String::new();
    out.push_str(&format!(" {}\n", accent(&top)));
    out.push_str(&format!(
        " {}  {}{}\n",
        accent(ver),
        bold(title),
        " ".repeat(if w > title.len() + 2 {
            w - title.len() - 2
        } else {
            0
        })
    ));
    if !subtitle.is_empty() {
        out.push_str(&format!(
            " {}  {}\n",
            accent(ver),
            grey(&pad_to(subtitle, w - 2))
        ));
    }
    out.push_str(&format!(" {}\n", accent(&bot)));
    out
}

pub fn rule(title: &str) {
    let hor = if unicode() { "─" } else { "-" };
    if title.is_empty() {
        // NOTE: the C++ code repeats the first *byte* of the UTF-8 glyph
        // (`std::string(52, hor[0])`), which emits invalid UTF-8 for "─".
        // A Rust String cannot hold invalid UTF-8, so repeat the full glyph.
        println!("  {}", grey(&hor.repeat(52)));
        return;
    }
    let t = format!(" {title} ");
    let left = format!("{hor}{hor}");
    let n = 46i64 - t.len() as i64;
    let right = hor.repeat(if n > 0 { n as usize } else { 0 });
    println!("  {}{}{}", accent(&left), bold(&t), grey(&right));
}

pub fn ok(msg: &str) {
    println!("  {} {}", green(if unicode() { "✔" } else { "+" }), msg);
}
pub fn fail(msg: &str) {
    // Errors go to stderr so `--json` output on stdout stays machine-readable.
    eprintln!("  {} {}", red(if unicode() { "✖" } else { "x" }), msg);
}
pub fn warn(msg: &str) {
    println!("  {} {}", yellow("!"), msg);
}
pub fn info(msg: &str) {
    println!("  {} {}", grey(if unicode() { "•" } else { "-" }), msg);
}
pub fn bullet(msg: &str) {
    println!("  {} {}", accent(if unicode() { "➜" } else { ">" }), msg);
}
pub fn kv(key: &str, value: &str, key_width: usize) {
    println!("  {} {}", grey(&pad_to(key, key_width)), value);
}
pub fn running_badge() -> String {
    green(if unicode() { "● running" } else { "[running]" })
}
pub fn stopped_badge() -> String {
    grey(if unicode() { "○ stopped" } else { "[stopped]" })
}
pub fn arrow() -> String {
    accent(if unicode() { "➜" } else { "->" })
}
pub fn bullet_glyph() -> String {
    accent(if unicode() { "›" } else { ">" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_only_cpp_whitespace() {
        assert_eq!(trim(" \t\r\n hi there \n"), "hi there");
        assert_eq!(trim("\u{a0}x\u{a0}"), "\u{a0}x\u{a0}");
        assert_eq!(trim("   "), "");
    }

    #[test]
    fn split_keeps_trailing_empty() {
        assert_eq!(split("a,b,", ','), vec!["a", "b", ""]);
        assert_eq!(split("", ','), vec![""]);
        assert_eq!(split("a", ','), vec!["a"]);
    }

    #[test]
    fn join_roundtrip() {
        assert_eq!(join(&["a".into(), "b".into()], ","), "a,b");
        assert_eq!(join(&[], ","), "");
    }

    #[test]
    fn human_size_cases() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1023), "1023 B");
        assert_eq!(human_size(1024), "1.0 KiB");
        assert_eq!(human_size(1536), "1.5 KiB");
        assert_eq!(human_size(1024 * 1024), "1.0 MiB");
        assert_eq!(human_size(2 * 1024 * 1024 * 1024 + 512 * 1024 * 1024), "2.5 GiB");
        // Clamped at TiB: (2^64-1)/1024^4 rounds to 16777216.0.
        assert_eq!(human_size(u64::MAX), "16777216.0 TiB");
    }

    #[test]
    fn sanitize_hostname_cases() {
        assert_eq!(sanitize_hostname("SM-X230"), "SM-X230");
        assert_eq!(sanitize_hostname("Foo Bar!!"), "Foo-Bar");
        assert_eq!(sanitize_hostname("---x---"), "x");
        assert_eq!(sanitize_hostname(".a."), "a");
        assert_eq!(sanitize_hostname("a..b"), "a..b");
        assert_eq!(sanitize_hostname(""), "");
        let long = sanitize_hostname(&"a".repeat(100));
        assert_eq!(long.len(), 63);
    }

    #[test]
    fn sanitize_hostname_is_byte_wise() {
        // C++ iterates bytes: 0xC3 and 0xA9 are each non-alnum separators, so
        // "café" -> "caf-" -> trailing '-' trimmed -> "caf".
        assert_eq!(sanitize_hostname("café"), "caf");
        // 100-byte input: 62 ASCII bytes then a 2-byte UTF-8 char (2 bytes as
        // separators, the first appends '-' reaching the 63-byte cap) then 36
        // more bytes that are never reached.
        let input = format!("{}{}{}", "a".repeat(62), "é", "b".repeat(36));
        assert_eq!(input.len(), 100);
        assert_eq!(sanitize_hostname(&input), "a".repeat(62));
        // Pure-byte cap on a long ASCII input.
        assert_eq!(sanitize_hostname(&"z".repeat(100)), "z".repeat(63));
    }

    #[test]
    fn ssh_port_matches_fnv1a() {
        // Independent FNV-1a implementation of the documented derivation.
        fn expected(name: &str) -> i32 {
            let mut h: u64 = 14695981039346656037;
            for b in name.as_bytes() {
                h ^= *b as u64;
                h = h.wrapping_mul(1099511628211);
            }
            22000 + (h % 8000) as i32
        }
        for name in ["dev", "web", "a", "instance-42"] {
            assert_eq!(derive_ssh_port(name), expected(name));
        }
        assert_eq!(derive_ssh_port("dev"), derive_ssh_port("dev"));
        assert!((22000..30000).contains(&derive_ssh_port("dev")));
    }

    #[test]
    fn guest_mac_is_static_lease() {
        assert_eq!(guest_mac("anything"), "5a:94:ef:e4:0c:ee");
    }

    #[test]
    fn stol_prefix_semantics() {
        assert_eq!(stol_prefix(b" 42x"), Some(42));
        assert_eq!(stol_prefix(b"-7"), Some(-7));
        assert_eq!(stol_prefix(b"+9"), Some(9));
        assert_eq!(stol_prefix(b"x"), None);
        assert_eq!(stol_prefix(b""), None);
        assert_eq!(stol_prefix(b"999999999999999999999999"), None);
        // Raw non-UTF-8 bytes around the number behave like C strtol.
        assert_eq!(stol_prefix(b"\xff42"), None);
        assert_eq!(stol_prefix(b"42\xff"), Some(42));
        assert_eq!(stol_prefix(b" \x0b12\x0c"), Some(12));
    }

    #[test]
    fn trim_bytes_matches_cpp_trim() {
        assert_eq!(trim_bytes(b" \t\r\n hi there \n"), b"hi there");
        assert_eq!(trim_bytes(b"\xff x \xff"), b"\xff x \xff");
        assert_eq!(trim_bytes(b"   "), b"");
        assert_eq!(trim_bytes(b""), b"");
    }

    #[test]
    fn read_pid_raw_bytes() {
        let dir = std::env::temp_dir().join(format!("uml4t-pid-{}", std::process::id()));
        assert!(ensure_dir(&dir));
        let p = dir.join("pid");

        assert!(write_file(&p, b" 1234\n", 0o600));
        assert_eq!(read_pid(&p), 1234);

        // Invalid UTF-8 prefix: C++ stol throws -> -1.
        assert!(write_file(&p, b"\xff 1234\n", 0o600));
        assert_eq!(read_pid(&p), -1);

        // Invalid UTF-8 suffix after the digits is ignored by stol.
        assert!(write_file(&p, b"1234\xff\n", 0o600));
        assert_eq!(read_pid(&p), 1234);

        assert!(write_file(&p, b"", 0o600));
        assert_eq!(read_pid(&p), -1);
        assert_eq!(read_pid(&dir.join("missing")), -1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn cmdline_matches_raw_bytes() {
        // NUL-separated argv with non-UTF-8 bytes, as /proc/<pid>/cmdline.
        let cmd = b"uml4t\0run\0--name\0caf\xc3\xa9\0";
        assert!(cmdline_matches(cmd, b"uml4t"));
        assert!(cmdline_matches(cmd, b"caf\xc3\xa9"));
        assert!(cmdline_matches(cmd, b"caf\xc3")); // byte-substring, not UTF-8 aware
        assert!(!cmdline_matches(cmd, b"cafe"));
        assert!(!cmdline_matches(cmd, b"nope"));
        // Empty cmdline (kernel thread / permission oddity) matches like C++.
        assert!(cmdline_matches(b"", b"anything"));
        assert!(cmdline_matches(cmd, b""));
    }

    #[test]
    fn iso_format_shape() {
        let s = now_iso();
        assert_eq!(s.len(), 20);
        assert!(s.ends_with('Z'));
        assert_eq!(&s[4..5], "-");
        assert_eq!(&s[10..11], "T");
        // A known UTC-independent instant still keeps the field layout; the
        // civil conversion must round-trip through localtime_r without panics.
        let _ = iso_from_unix(0);
    }

    #[test]
    fn file_helpers_roundtrip() {
        let dir = std::env::temp_dir().join(format!("uml4t-util-{}", std::process::id()));
        assert!(ensure_dir(&dir));
        let p = dir.join("f.txt");
        assert!(write_file(&p, b"hello", 0o600));
        assert_eq!(read_file(&p, None), "hello");
        assert_eq!(file_size(&p), 5);
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let mut ok = true;
        assert_eq!(read_file(&dir.join("missing"), Some(&mut ok)), "");
        assert!(!ok);
        assert_eq!(file_size(&dir.join("missing")), 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn copy_sparse_preserves_holes_and_mode() {
        use std::io::{Seek, SeekFrom};
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = std::env::temp_dir().join(format!("uml4t-sparse-{}", std::process::id()));
        assert!(ensure_dir(&dir));
        let src = dir.join("src.img");
        let dst = dir.join("dst.img");
        const LEN: u64 = 64 * 1024 * 1024;
        {
            let mut f = std::fs::File::create(&src).unwrap();
            f.write_all(b"head!").unwrap();
            f.seek(SeekFrom::Start(LEN - 8)).unwrap();
            f.write_all(b"tail!!!!").unwrap();
        }
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o640)).unwrap();

        copy_sparse(&src, &dst).unwrap();

        let sm = std::fs::metadata(&src).unwrap();
        let dm = std::fs::metadata(&dst).unwrap();
        assert_eq!(dm.len(), sm.len());
        assert_eq!(dm.permissions().mode() & 0o7777, 0o640);

        // Only assert sparseness when the source file system kept the file
        // sparse; some file systems do not support holes at all.
        let src_alloc = sm.blocks() * 512;
        let dst_alloc = dm.blocks() * 512;
        if src_alloc * 4 < sm.len() {
            assert!(
                dst_alloc * 4 < dm.len(),
                "copy densified: {dst_alloc} allocated of {} (source {src_alloc})",
                dm.len()
            );
        }

        // Random-offset reads must match byte for byte (deterministic LCG).
        let mut a = std::fs::File::open(&src).unwrap();
        let mut b = std::fs::File::open(&dst).unwrap();
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..32 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let off = seed % (LEN - 4096);
            let mut ba = [0u8; 4096];
            let mut bb = [0u8; 4096];
            a.seek(SeekFrom::Start(off)).unwrap();
            b.seek(SeekFrom::Start(off)).unwrap();
            a.read_exact(&mut ba).unwrap();
            b.read_exact(&mut bb).unwrap();
            assert_eq!(ba, bb, "mismatch at offset {off}");
        }
        let mut edge = [0u8; 8];
        b.seek(SeekFrom::Start(0)).unwrap();
        b.read_exact(&mut edge[..5]).unwrap();
        assert_eq!(&edge[..5], b"head!");
        b.seek(SeekFrom::Start(LEN - 8)).unwrap();
        b.read_exact(&mut edge).unwrap();
        assert_eq!(&edge, b"tail!!!!");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn random_hex_shape() {
        let h = random_hex(8);
        assert_eq!(h.len(), 16);
        assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(random_hex(0), "");
    }

    #[test]
    fn which_finds_sh() {
        // Termux always has /bin/sh on PATH.
        assert!(!which("sh").is_empty());
        assert_eq!(which("definitely-not-a-real-tool-xyz"), "");
    }
}
