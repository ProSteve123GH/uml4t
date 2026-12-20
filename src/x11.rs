//! Termux:X11 -> guest bridge.
//!
//! Termux:X11 exposes the X server on a UNIX socket the guest cannot reach
//! (UML hostfs does not carry sockets), so a tiny TCP-to-UNIX proxy listens on
//! 127.0.0.1 and gvproxy's NAT rule makes that reachable at 192.168.127.254
//! from inside the guest.

use std::ffi::{c_char, c_int, CString, OsStr};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::sshclient;
use crate::store::Store;
use crate::util;

// libc FFI (std links libc already; no libc crate), same approach as runtime.rs.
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

/// The guest sees the host through gvproxy's `nat` rule.
const HOST_IP: &str = "192.168.127.254";

fn kv(key: &str, value: &str) {
    util::kv(key, value, 10);
}

// ---------------------------------------------------------------------------
// display / port / path helpers
// ---------------------------------------------------------------------------

/// Accept both `0` and `:0` (and any non-negative display number).
fn parse_display(s: &str) -> Option<u32> {
    let s = s.strip_prefix(':').unwrap_or(s);
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok()
}

/// X display `n` listens on TCP 6000 + n.
fn x11_port(display: u32) -> Option<u16> {
    u16::try_from(6000u32.checked_add(display)?).ok()
}

fn display_env(display: u32) -> String {
    format!("DISPLAY={HOST_IP}:{display}")
}

fn pidfile_name(display: u32) -> String {
    format!("x11-{display}.pid")
}

fn logfile_name(display: u32) -> String {
    format!("x11-{display}.log")
}

fn x11_pidfile(store: &Store, name: &str, display: u32) -> PathBuf {
    store.runtime_dir(name).join(pidfile_name(display))
}

// ---------------------------------------------------------------------------
// Termux:X11 socket discovery
// ---------------------------------------------------------------------------

/// Directories Termux:X11 may keep `.X11-unix` in, in lookup order.
fn socket_dirs(prefix: Option<&OsStr>, tmpdir: Option<&OsStr>, home: Option<&OsStr>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut add = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !out.contains(&p) {
            out.push(p);
        }
    };
    if let Some(p) = prefix {
        add(PathBuf::from(p).join("tmp/.X11-unix"));
    }
    if let Some(t) = tmpdir {
        add(PathBuf::from(t).join(".X11-unix"));
    }
    add(PathBuf::from("/tmp/.X11-unix"));
    // Some Termux installs only expose the prefix tmp through $HOME.
    if let Some(h) = home {
        add(PathBuf::from(h).join("../usr/tmp/.X11-unix"));
    }
    out
}

fn x11_socket_candidates(display: u32) -> Vec<PathBuf> {
    socket_dirs(
        std::env::var_os("PREFIX").as_deref(),
        std::env::var_os("TMPDIR").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .into_iter()
    .map(|d| d.join(format!("X{display}")))
    .collect()
}

fn find_x11_socket(display: u32) -> Option<PathBuf> {
    x11_socket_candidates(display)
        .into_iter()
        .find(|p| p.exists())
}

// ---------------------------------------------------------------------------
// internal proxy: __x11proxy <unix-socket-path> <port>
// ---------------------------------------------------------------------------

/// Forward 127.0.0.1:<port> to the Termux:X11 unix socket until killed.
pub fn proxy_main(args: &[String]) -> i32 {
    if args.len() < 2 {
        eprintln!("usage: uml4t __x11proxy <unix-socket-path> <port>");
        return 2;
    }
    let sock = PathBuf::from(&args[0]);
    let port: u16 = match args[1].parse() {
        Ok(p) => p,
        Err(_) => {
            eprintln!("invalid port: {}", args[1]);
            return 2;
        }
    };
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot listen on 127.0.0.1:{port}: {e}");
            return 1;
        }
    };
    // The process is managed through its pidfile; there is no in-process stop.
    static STOP: AtomicBool = AtomicBool::new(false);
    serve(listener, &sock, &STOP);
    0
}

fn serve(listener: TcpListener, sock: &Path, stop: &AtomicBool) {
    let _ = listener.set_nonblocking(true);
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((tcp, _)) => handle_connection(tcp, sock),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn handle_connection(tcp: TcpStream, sock: &Path) {
    let sock = sock.to_path_buf();
    std::thread::spawn(move || {
        // Per-connection failures are ignored: the X client just sees EOF.
        if let Ok(unix) = UnixStream::connect(&sock) {
            bridge(tcp, unix);
        }
    });
}

/// Pump bytes both ways; when either direction ends, shut both sockets down
/// so the opposite pump cannot stay blocked forever.
fn bridge(tcp: TcpStream, unix: UnixStream) {
    let _ = tcp.set_nodelay(true);
    let (t, u) = (&tcp, &unix);
    std::thread::scope(|s| {
        let up = s.spawn(move || {
            let _ = pump(t, u);
            let _ = t.shutdown(Shutdown::Both);
            let _ = u.shutdown(Shutdown::Both);
        });
        let down = s.spawn(move || {
            let _ = pump(u, t);
            let _ = t.shutdown(Shutdown::Both);
            let _ = u.shutdown(Shutdown::Both);
        });
        let _ = up.join();
        let _ = down.join();
    });
}

fn pump(mut from: impl Read, mut to: impl Write) -> std::io::Result<()> {
    let mut buf = [0u8; 8192];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        to.write_all(&buf[..n])?;
        to.flush()?;
    }
}

// ---------------------------------------------------------------------------
// bridge pidfiles
// ---------------------------------------------------------------------------

fn tcp_accepts(port: u16) -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok()
}

/// The recorded pid, but only when it is still our proxy process.
fn bridge_pid(pidfile: &Path) -> i32 {
    let pid = util::read_pid(pidfile);
    if pid > 1 && util::pid_alive(pid) && util::process_matches(pid, "__x11proxy") {
        pid
    } else {
        -1
    }
}

fn kill_bridge(pid: i32) {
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

/// Stop every recorded proxy in `dir`, returning how many were signalled.
fn stop_recorded(dir: &Path) -> usize {
    let mut stopped = 0usize;
    let rd = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return 0,
    };
    for e in rd.flatten() {
        let fname = e.file_name().to_string_lossy().into_owned();
        if !fname.starts_with("x11-") || !fname.ends_with(".pid") {
            continue;
        }
        let p = e.path();
        let pid = bridge_pid(&p);
        if pid > 0 {
            kill_bridge(pid);
            stopped += 1;
        }
        let _ = std::fs::remove_file(&p);
    }
    stopped
}

/// Best-effort bridge cleanup used by runtime stop paths.
pub fn stop_all(store: &Store, name: &str) {
    let _ = stop_recorded(&store.runtime_dir(name));
}

fn stop_bridges(store: &Store, name: &str) -> i32 {
    let stopped = stop_recorded(&store.runtime_dir(name));
    if stopped > 0 {
        util::ok(&format!("Stopped {stopped} X11 bridge(s)"));
    } else {
        util::info("No X11 bridge was running");
    }
    0
}

/// Start the bridge for an instance's `[x11]` config, detached and best
/// effort. Returns the bridge pid, or -1 when Termux:X11 already listens on
/// TCP directly (no proxy needed). Used by the runtime start path.
pub fn autostart(store: &Store, cfg: &Config) -> Result<i32, String> {
    let display = u32::try_from(cfg.x11_display)
        .map_err(|_| format!("invalid X11 display: {}", cfg.x11_display))?;
    let port = x11_port(display).ok_or_else(|| format!("X11 display out of range: {display}"))?;
    if tcp_accepts(port) {
        return Ok(-1);
    }
    let pidfile = x11_pidfile(store, &cfg.name, display);
    let existing = bridge_pid(&pidfile);
    if existing > 0 {
        return Ok(existing);
    }
    let _ = std::fs::remove_file(&pidfile);
    let sock = find_x11_socket(display)
        .ok_or_else(|| format!("no X11 socket for DISPLAY=:{display} (start Termux:X11)"))?;
    spawn_proxy(store, &cfg.name, &sock, display, port)
}

// ---------------------------------------------------------------------------
// spawning the detached proxy
// ---------------------------------------------------------------------------

fn spawn_proxy(
    store: &Store,
    name: &str,
    sock: &Path,
    display: u32,
    port: u16,
) -> Result<i32, String> {
    let dir = store.runtime_dir(name);
    if !util::ensure_dir(&dir) {
        return Err("cannot create runtime directory".to_string());
    }
    let logpath = dir.join(logfile_name(display));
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
        b"__x11proxy".to_vec(),
        sock.as_os_str().as_bytes().to_vec(),
        port.to_string().into_bytes(),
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
        return Err("cannot fork the X11 bridge".to_string());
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

    // Report success only once the TCP port actually accepts connections.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if tcp_accepts(port) {
            break;
        }
        let mut st = 0;
        if unsafe { ffi::waitpid(pid, &mut st, WNOHANG) } == pid {
            return Err(format!(
                "X11 bridge exited during startup (see {})",
                logpath.display()
            ));
        }
        if Instant::now() >= deadline {
            unsafe {
                ffi::kill(pid, SIGKILL);
                ffi::waitpid(pid, &mut st, 0);
            }
            return Err(format!(
                "X11 bridge did not start (see {})",
                logpath.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let pidfile = dir.join(pidfile_name(display));
    if !util::write_file(&pidfile, format!("{pid}\n").as_bytes(), 0o644) {
        unsafe {
            ffi::kill(pid, SIGTERM);
        }
        return Err(format!("cannot write {}", pidfile.display()));
    }
    Ok(pid)
}

// ---------------------------------------------------------------------------
// user-facing command
// ---------------------------------------------------------------------------

struct X11Args {
    display: u32,
    stop: bool,
    command: Vec<String>,
}

fn parse_args(args: &[String], default_display: u32) -> Result<X11Args, String> {
    let mut out = X11Args {
        display: default_display,
        stop: false,
        command: Vec::new(),
    };
    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            out.command = args[i + 1..].to_vec();
            break;
        } else if a == "--stop" {
            out.stop = true;
        } else if a == "--display" {
            i += 1;
            if i >= args.len() {
                return Err("--display needs a value".to_string());
            }
            out.display = parse_display(&args[i])
                .ok_or_else(|| format!("invalid display: {}", args[i]))?;
        } else if let Some(v) = a.strip_prefix("--display=") {
            out.display = parse_display(v).ok_or_else(|| format!("invalid display: {v}"))?;
        } else {
            return Err(format!("unknown x11 option: {a}"));
        }
        i += 1;
    }
    Ok(out)
}

fn report_missing(display: u32, port: u16) {
    util::fail(&format!("No X11 server found for DISPLAY=:{display}"));
    util::info("Looked for unix sockets:");
    for p in x11_socket_candidates(display) {
        println!("    {}", p.display());
    }
    util::info(&format!("127.0.0.1:{port} is not listening either"));
    util::info("Start the Termux:X11 app, then retry");
    util::info(&format!("Or run termux-x11 :{display} with a TCP listener"));
}

/// Print the guest environment, optionally launching a detached command.
fn finish(store: &Store, cfg: &Config, display: u32, command: &[String]) -> Result<i32, String> {
    util::rule("guest environment");
    println!("{}", display_env(display));
    if command.is_empty() {
        util::info("Use this DISPLAY inside the guest");
        return Ok(0);
    }
    let remote = format!(
        "{} nohup {} >/tmp/uml4t-x11.log 2>&1 &",
        display_env(display),
        command.join(" ")
    );
    let port = if cfg.ssh_port > 0 {
        cfg.ssh_port
    } else {
        util::derive_ssh_port(&cfg.name)
    };
    let known_hosts = store.instance_dir(&cfg.name).join("ssh_known_hosts");
    // Same wiring as `cmd_ssh`: guest default password, per-instance pinning.
    match sshclient::run(
        "127.0.0.1",
        port as u16,
        "root",
        None,
        Some(&known_hosts),
        Some(&[remote]),
    ) {
        Ok(0) => {
            util::ok("Command launched in the guest");
            println!("guest log: /tmp/uml4t-x11.log");
            Ok(0)
        }
        Ok(code) => {
            util::fail(&format!("SSH command failed with status {code}"));
            Ok(code)
        }
        Err(err) => {
            util::fail(&format!("SSH: {err}"));
            Ok(1)
        }
    }
}

pub fn run(store: &Store, cfg: &Config, args: &[String]) -> Result<i32, String> {
    // `[x11] display` is the default; --display still overrides it.
    let opts = parse_args(args, cfg.x11_display.max(0) as u32)?;
    let display = opts.display;
    let port = match x11_port(display) {
        Some(p) => p,
        None => return Err(format!("display number out of range: {display}")),
    };

    if opts.stop {
        return Ok(stop_bridges(store, &cfg.name));
    }

    if !crate::runtime::runtime_active(store, &cfg.name).0 {
        return Err(format!(
            "{} is not running (start it first: uml4t start {})",
            cfg.name, cfg.name
        ));
    }
    if !cfg.network {
        return Err(format!(
            "{} was created with --no-network; the guest cannot reach the host X11 server",
            cfg.name
        ));
    }

    util::banner(&format!("x11 · {} · display :{}", cfg.name, display));
    let pidfile = x11_pidfile(store, &cfg.name, display);

    let existing = bridge_pid(&pidfile);
    if existing > 0 {
        util::ok(&format!("Bridge: already running (pid {existing})"));
        kv("tcp", &format!("127.0.0.1:{port}"));
        return finish(store, cfg, display, &opts.command);
    }
    let _ = std::fs::remove_file(&pidfile);

    // Termux:X11 may already listen on TCP (no proxy needed).
    if tcp_accepts(port) {
        util::ok("Bridge: direct");
        kv("tcp", &format!("127.0.0.1:{port}"));
        return finish(store, cfg, display, &opts.command);
    }

    let sock = match find_x11_socket(display) {
        Some(p) => p,
        None => {
            report_missing(display, port);
            return Ok(1);
        }
    };
    kv("socket", &sock.to_string_lossy());
    match spawn_proxy(store, &cfg.name, &sock, display, port) {
        Ok(pid) => util::ok(&format!(
            "Bridge: 127.0.0.1:{port} -> {} (pid {pid})",
            sock.display()
        )),
        Err(e) => {
            util::fail(&e);
            return Ok(1);
        }
    }
    finish(store, cfg, display, &opts.command)
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;

    #[test]
    fn display_parsing() {
        assert_eq!(parse_display("0"), Some(0));
        assert_eq!(parse_display(":0"), Some(0));
        assert_eq!(parse_display(":2"), Some(2));
        assert_eq!(parse_display("12"), Some(12));
        assert_eq!(parse_display(""), None);
        assert_eq!(parse_display(":"), None);
        assert_eq!(parse_display(":x"), None);
        assert_eq!(parse_display("-1"), None);
        assert_eq!(parse_display(":1.0"), None);
    }

    #[test]
    fn port_math() {
        assert_eq!(x11_port(0), Some(6000));
        assert_eq!(x11_port(2), Some(6002));
        assert_eq!(x11_port(99), Some(6099));
        assert_eq!(x11_port(u32::MAX), None);
    }

    #[test]
    fn pidfile_names_per_display() {
        assert_eq!(pidfile_name(0), "x11-0.pid");
        assert_eq!(pidfile_name(12), "x11-12.pid");
        assert_eq!(logfile_name(12), "x11-12.log");
        let store = Store::from_root(PathBuf::from("/tmp/u4t-x11"));
        assert_eq!(
            x11_pidfile(&store, "dev", 3),
            PathBuf::from("/tmp/u4t-x11/instances/dev/run/x11-3.pid")
        );
    }

    #[test]
    fn socket_candidate_order() {
        let dirs = socket_dirs(
            Some(OsStr::new("/prefix")),
            Some(OsStr::new("/tmpdir")),
            Some(OsStr::new("/home/u")),
        );
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/prefix/tmp/.X11-unix"),
                PathBuf::from("/tmpdir/.X11-unix"),
                PathBuf::from("/tmp/.X11-unix"),
                PathBuf::from("/home/u/../usr/tmp/.X11-unix"),
            ]
        );
        assert_eq!(
            socket_dirs(None, None, None),
            vec![PathBuf::from("/tmp/.X11-unix")]
        );
        // Repeated directories are collapsed.
        assert_eq!(
            socket_dirs(Some(OsStr::new("/tmp")), Some(OsStr::new("/tmp")), None),
            vec![
                PathBuf::from("/tmp/tmp/.X11-unix"),
                PathBuf::from("/tmp/.X11-unix"),
            ]
        );
    }

    /// Accept `count` connections and echo each one until EOF.
    fn echo_server(listener: UnixListener, count: usize) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let mut handlers = Vec::new();
            for _ in 0..count {
                let (s, _) = match listener.accept() {
                    Ok(v) => v,
                    Err(_) => break,
                };
                handlers.push(std::thread::spawn(move || {
                    let mut s = s;
                    let mut buf = [0u8; 4096];
                    loop {
                        match s.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                if s.write_all(&buf[..n]).is_err() {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }));
            }
            for h in handlers {
                let _ = h.join();
            }
        })
    }

    #[test]
    fn proxy_roundtrips_two_connections() {
        let dir = std::env::temp_dir().join(format!("uml4t-x11-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sockpath = dir.join("X0");
        let ul = UnixListener::bind(&sockpath).unwrap();
        let echo = echo_server(ul, 2);

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = stop.clone();
        let server_sock = sockpath.clone();
        let server = std::thread::spawn(move || serve(listener, &server_sock, &server_stop));

        for msg in [&b"hello"[..], &b"second connection"[..]] {
            let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            (&tcp).write_all(msg).unwrap();
            let mut got = vec![0u8; msg.len()];
            (&tcp).read_exact(&mut got).unwrap();
            assert_eq!(got, msg);
        }

        stop.store(true, Ordering::SeqCst);
        server.join().unwrap();
        echo.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }
}
