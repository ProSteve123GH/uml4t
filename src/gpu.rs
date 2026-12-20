//! Guest Vulkan-RPC forwarding (alpha): daemon lifecycle and guest ICD files.
//!
//! The host daemon is the hidden `uml4t __vk-daemon` command (see vk.rs); this
//! module only wires it into the instance lifecycle. The guest-side ICD ships
//! in the base rootfs (installed by setup/repair) and is compiled in the guest
//! by `/usr/local/sbin/u4t-vk-install` when gcc is available.

use std::ffi::{c_char, c_int, CString};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::arch;
use crate::config::Config;
use crate::guest_files;
use crate::store;
use crate::store::Store;
use crate::util;

extern "C" {
    fn fork() -> c_int;
    fn setsid() -> c_int;
    fn execv(path: *const c_char, argv: *const *const c_char) -> c_int;
    fn _exit(code: c_int) -> !;
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn dup2(old: c_int, new: c_int) -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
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

/// Hidden command implemented by vk.rs.
pub const DAEMON_CMD: &str = "__vk-daemon";
/// The guest reaches the host through gvproxy's NAT rule.
pub const HOST_IP: &str = "192.168.127.254";

/// Guest-side payloads installed into the base rootfs, as (relative path,
/// content, mode). `repair --init` writes the same set into an ext4 image with
/// the guest absolute paths prefixed by `/`. The Vulkan manifest and installer
/// carry the guest multiarch triplet, so the set depends on the guest
/// architecture (pure, so both variants are testable on either host).
pub fn guest_files(is_x86_64: bool) -> Vec<(String, String, u32)> {
    vec![
        (
            "usr/local/share/uml4t/vk/uml4t_icd.c".to_string(),
            guest_files::VK_ICD_C.to_string(),
            0o644,
        ),
        (
            "usr/local/share/uml4t/vk/vk_rpc.h".to_string(),
            guest_files::VK_ICD_H.to_string(),
            0o644,
        ),
        (
            "usr/local/share/uml4t/vk/trap_procs.h".to_string(),
            guest_files::VK_TRAP_PROCS_H.to_string(),
            0o644,
        ),
        (
            format!(
                "usr/local/share/uml4t/vk/{}",
                store::vk_icd_json_name(is_x86_64)
            ),
            store::vk_icd_json(is_x86_64),
            0o644,
        ),
        (
            "usr/local/sbin/u4t-vk-install".to_string(),
            store::vk_install_script(is_x86_64),
            0o755,
        ),
    ]
}

// ---------------------------------------------------------------------------
// runtime paths
// ---------------------------------------------------------------------------

pub fn pidfile(store: &Store, name: &str) -> PathBuf {
    store.runtime_dir(name).join("vk.pid")
}

pub fn port_file(store: &Store, name: &str) -> PathBuf {
    store.runtime_dir(name).join("vk.port")
}

pub fn token_file(store: &Store, name: &str) -> PathBuf {
    store.runtime_dir(name).join("vk.token")
}

pub fn logfile(store: &Store, name: &str) -> PathBuf {
    store.runtime_dir(name).join("vk-daemon.log")
}

// ---------------------------------------------------------------------------
// port and token
// ---------------------------------------------------------------------------

/// Bind 127.0.0.1:0, read the assigned port and release it again.
pub fn pick_free_port() -> Result<u16, String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| format!("cannot pick a free port: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("cannot read the picked port: {e}"))?
        .port();
    drop(listener);
    Ok(port)
}

/// 0 = auto-pick; otherwise the requested port must be free right now.
pub fn resolve_port(requested: i32) -> Result<u16, String> {
    if requested <= 0 {
        return pick_free_port();
    }
    let port = u16::try_from(requested).map_err(|_| format!("invalid port: {requested}"))?;
    match TcpListener::bind(("127.0.0.1", port)) {
        Ok(listener) => {
            drop(listener);
            Ok(port)
        }
        Err(e) => Err(format!("port {port} is not available: {e}")),
    }
}

/// `auto` becomes a random 16-hex token; anything else is used verbatim.
pub fn resolve_token(cfg: &Config) -> String {
    let token = cfg.gpu_token.trim();
    if token.eq_ignore_ascii_case("auto") {
        util::random_hex(8)
    } else {
        token.to_string()
    }
}

pub fn write_runtime_files(
    store: &Store,
    name: &str,
    port: u16,
    token: &str,
) -> Result<(), String> {
    let dir = store.runtime_dir(name);
    if !util::ensure_dir(&dir) {
        return Err(format!("cannot create {}", dir.display()));
    }
    if !util::write_file(&port_file(store, name), format!("{port}\n").as_bytes(), 0o644) {
        return Err(format!("cannot write {}", port_file(store, name).display()));
    }
    if !util::write_file(
        &token_file(store, name),
        format!("{token}\n").as_bytes(),
        0o600,
    ) {
        return Err(format!(
            "cannot write {}",
            token_file(store, name).display()
        ));
    }
    Ok(())
}

pub fn read_runtime_port(store: &Store, name: &str) -> Option<u16> {
    let mut found = false;
    let text = util::read_file(&port_file(store, name), Some(&mut found));
    if !found {
        return None;
    }
    util::trim(&text).parse().ok()
}

pub fn read_runtime_token(store: &Store, name: &str) -> Option<String> {
    let mut found = false;
    let text = util::read_file(&token_file(store, name), Some(&mut found));
    if !found {
        return None;
    }
    let token = util::trim(&text);
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

// ---------------------------------------------------------------------------
// daemon lifecycle
// ---------------------------------------------------------------------------

/// True when `start`/`run` should spawn the Vulkan daemon.
pub fn should_autostart(cfg: &Config) -> bool {
    crate::config::gpu_enabled(cfg) && cfg.gpu_autostart
}

/// The recorded pid, but only when it is still our daemon process.
pub fn running_pid(store: &Store, name: &str) -> i32 {
    let pid = util::read_pid(&pidfile(store, name));
    if pid > 1 && util::pid_alive(pid) && util::process_matches(pid, DAEMON_CMD) {
        pid
    } else {
        -1
    }
}

fn tcp_accepts(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok()
}

/// Spawn the detached daemon and wait until it listens. Returns (pid, port).
pub fn start_daemon(store: &Store, cfg: &Config) -> Result<(i32, u16), String> {
    let existing = running_pid(store, &cfg.name);
    if existing > 0 {
        return Ok((existing, read_runtime_port(store, &cfg.name).unwrap_or(0)));
    }
    let port = resolve_port(cfg.gpu_port)?;
    let token = resolve_token(cfg);
    let dir = store.runtime_dir(&cfg.name);
    if !util::ensure_dir(&dir) {
        return Err(format!("cannot create {}", dir.display()));
    }
    let logpath = logfile(store, &cfg.name);
    let _ = std::fs::remove_file(pidfile(store, &cfg.name));

    let log_c = CString::new(logpath.as_os_str().as_bytes()).unwrap_or_default();
    let log = unsafe { open(log_c.as_ptr(), O_WRONLY | O_CREAT | O_APPEND, 0o600u32) };
    if log < 0 {
        return Err(format!("cannot open {}", logpath.display()));
    }

    // Everything the child needs is prepared before fork: only
    // async-signal-safe work happens afterwards.
    let exe = CString::new("/proc/self/exe").unwrap();
    let argv: Vec<CString> = [
        b"uml4t".to_vec(),
        DAEMON_CMD.as_bytes().to_vec(),
        b"--port".to_vec(),
        port.to_string().into_bytes(),
        b"--token".to_vec(),
        token.as_bytes().to_vec(),
        b"--log".to_vec(),
        logpath.as_os_str().as_bytes().to_vec(),
    ]
    .iter()
    .map(|v| CString::new(v.as_slice()).unwrap_or_default())
    .collect();
    let mut av: Vec<*const c_char> = argv.iter().map(|c| c.as_ptr()).collect();
    av.push(std::ptr::null());
    let devnull = CString::new("/dev/null").unwrap();

    let pid = unsafe { fork() };
    if pid < 0 {
        unsafe {
            close(log);
        }
        return Err("cannot fork the Vulkan daemon".to_string());
    }
    if pid == 0 {
        unsafe {
            setsid();
            let nullfd = open(devnull.as_ptr(), O_RDONLY);
            if nullfd >= 0 {
                dup2(nullfd, STDIN_FILENO);
                if nullfd > 2 {
                    close(nullfd);
                }
            }
            dup2(log, STDOUT_FILENO);
            dup2(log, STDERR_FILENO);
            if log > 2 {
                close(log);
            }
            execv(exe.as_ptr(), av.as_ptr());
            _exit(127);
        }
    }
    unsafe {
        close(log);
    }

    // Ready once the RPC port accepts connections; abort early if it died.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if tcp_accepts(port) {
            break;
        }
        let mut st = 0;
        if unsafe { waitpid(pid, &mut st, WNOHANG) } == pid {
            return Err(format!(
                "Vulkan daemon exited during startup (see {})",
                logpath.display()
            ));
        }
        if Instant::now() >= deadline {
            unsafe {
                kill(pid, SIGKILL);
                waitpid(pid, &mut st, 0);
            }
            return Err(format!(
                "Vulkan daemon did not listen on 127.0.0.1:{port} (see {})",
                logpath.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    write_runtime_files(store, &cfg.name, port, &token)?;
    if !util::write_file(&pidfile(store, &cfg.name), format!("{pid}\n").as_bytes(), 0o644) {
        unsafe {
            kill(pid, SIGTERM);
        }
        return Err(format!(
            "cannot write {}",
            pidfile(store, &cfg.name).display()
        ));
    }
    Ok((pid, port))
}

/// Stop the recorded daemon; returns the signalled pid or -1. Best effort:
/// used by stop/cleanup paths, which must never fail.
pub fn stop_daemon(store: &Store, name: &str) -> i32 {
    let pid = running_pid(store, name);
    if pid > 0 {
        unsafe {
            kill(pid, SIGTERM);
        }
        for _ in 0..20 {
            if !util::pid_alive(pid) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if util::pid_alive(pid) {
            unsafe {
                kill(pid, SIGKILL);
            }
        }
    }
    let _ = std::fs::remove_file(pidfile(store, name));
    let _ = std::fs::remove_file(port_file(store, name));
    let _ = std::fs::remove_file(token_file(store, name));
    pid
}

// ---------------------------------------------------------------------------
// guest files
// ---------------------------------------------------------------------------

/// Copy the ICD payloads and the installer helper into a rootfs directory.
pub fn install_base_files(rootfs: &Path) -> Result<(), String> {
    for (rel, body, mode) in guest_files(arch::X86_64) {
        let dest = rootfs.join(&rel);
        let parent = dest.parent().unwrap_or(rootfs);
        if !util::ensure_dir(parent) {
            return Err(format!("cannot create {}", parent.display()));
        }
        if !util::write_file(&dest, body.as_bytes(), mode) {
            return Err(format!("cannot write {rel}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_store(tag: &str) -> Store {
        let dir = std::env::temp_dir().join(format!("uml4t-gpu-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Store::from_root(dir)
    }

    #[test]
    fn runtime_paths_layout() {
        let store = Store::from_root(PathBuf::from("/tmp/u4t-test"));
        let run = PathBuf::from("/tmp/u4t-test/instances/dev/run");
        assert_eq!(pidfile(&store, "dev"), run.join("vk.pid"));
        assert_eq!(port_file(&store, "dev"), run.join("vk.port"));
        assert_eq!(token_file(&store, "dev"), run.join("vk.token"));
        assert_eq!(logfile(&store, "dev"), run.join("vk-daemon.log"));
    }

    #[test]
    fn token_auto_and_explicit() {
        let mut c = Config::default();
        let auto = resolve_token(&c);
        assert_eq!(auto.len(), 16);
        assert!(auto.bytes().all(|b| b.is_ascii_hexdigit()), "{auto}");
        assert_ne!(auto, resolve_token(&c));
        c.gpu_token = "deadBEEF".to_string();
        assert_eq!(resolve_token(&c), "deadBEEF");
        c.gpu_token = "AUTO".to_string();
        assert_eq!(resolve_token(&c).len(), 16);
    }

    #[test]
    fn port_auto_pick_with_a_bound_socket() {
        let held = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let busy = held.local_addr().unwrap().port();
        // A port that is already bound is rejected...
        assert!(resolve_port(busy as i32).is_err());
        // ...while 0 asks the kernel for one that is free right now.
        let picked = resolve_port(0).unwrap();
        assert_ne!(picked, 0);
        let probe = TcpListener::bind(("127.0.0.1", picked)).unwrap();
        assert_eq!(probe.local_addr().unwrap().port(), picked);
        drop(probe);
        drop(held);
        // Once released, the same explicit port is accepted again.
        assert_eq!(resolve_port(busy as i32).unwrap(), busy);
    }

    #[test]
    fn runtime_files_roundtrip_and_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let store = tmp_store("files");
        write_runtime_files(&store, "dev", 9512, "0123456789abcdef").unwrap();
        assert_eq!(read_runtime_port(&store, "dev"), Some(9512));
        assert_eq!(
            read_runtime_token(&store, "dev").as_deref(),
            Some("0123456789abcdef")
        );
        let mode = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(token_file(&store, "dev")), 0o600);
        assert_eq!(mode(port_file(&store, "dev")), 0o644);
        // Missing files read as None, not a bogus default.
        assert_eq!(read_runtime_port(&store, "other"), None);
        assert_eq!(read_runtime_token(&store, "other"), None);
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn install_base_files_writes_guest_payloads() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("uml4t-gpu-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        install_base_files(&root).unwrap();
        for (rel, body, mode) in guest_files(arch::X86_64) {
            let p = root.join(&rel);
            assert_eq!(std::fs::read_to_string(&p).unwrap(), body, "{rel}");
            assert_eq!(
                std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                mode,
                "{rel}"
            );
        }
        // Idempotent: a second run rewrites the same content.
        install_base_files(&root).unwrap();
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn guest_files_follow_guest_arch() {
        let has = |files: &[(String, String, u32)], rel: &str, needle: &str| {
            files
                .iter()
                .any(|(r, body, _)| r == rel && body.contains(needle))
        };
        let arm = guest_files(false);
        assert!(has(
            &arm,
            "usr/local/share/uml4t/vk/uml4t_icd.aarch64.json",
            "/usr/lib/aarch64-linux-gnu/libvulkan_uml4t.so"
        ));
        assert!(has(
            &arm,
            "usr/local/sbin/u4t-vk-install",
            "LIB=/usr/lib/aarch64-linux-gnu/libvulkan_uml4t.so"
        ));
        assert!(has(
            &arm,
            "usr/local/sbin/u4t-vk-install",
            "uml4t_icd.aarch64.json"
        ));
        let x86 = guest_files(true);
        assert!(has(
            &x86,
            "usr/local/share/uml4t/vk/uml4t_icd.x86_64.json",
            "/usr/lib/x86_64-linux-gnu/libvulkan_uml4t.so"
        ));
        assert!(has(
            &x86,
            "usr/local/sbin/u4t-vk-install",
            "LIB=/usr/lib/x86_64-linux-gnu/libvulkan_uml4t.so"
        ));
        assert!(has(
            &x86,
            "usr/local/sbin/u4t-vk-install",
            "uml4t_icd.x86_64.json"
        ));
        // Neither variant leaves a placeholder behind.
        for (rel, body, _) in arm.iter().chain(x86.iter()) {
            assert!(!body.contains("@U4T_"), "{rel}: {body}");
        }
    }

    #[test]
    fn should_autostart_follows_config() {
        let mut c = Config::default();
        assert!(!should_autostart(&c));
        c.gpu_mode = "vulkan".to_string();
        assert!(should_autostart(&c));
        c.gpu_autostart = false;
        assert!(!should_autostart(&c));
        c.gpu_mode = "off".to_string();
        c.gpu_autostart = true;
        assert!(!should_autostart(&c));
    }
}
