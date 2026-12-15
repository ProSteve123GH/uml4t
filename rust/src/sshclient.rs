//! Built-in SSH client used by `uml4t ssh` when OpenSSH is not installed.
//!
//! Password authentication as the instance user (the guest is root/root),
//! any host key accepted (equivalent to `StrictHostKeyChecking=accept-new`),
//! a PTY shell for interactive use and an exec channel for
//! `uml4t ssh <name> <cmd...>`.

use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use russh::client;
use russh::keys::PublicKeyOrCertificate;
use russh::ChannelMsg;

/// Deadline for TCP connect + key exchange + auth + channel setup, so a
/// black-holed port never hangs the command.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);

/// Inactivity limit for non-interactive exec sessions. Interactive shells
/// stay unbounded, like `ssh`.
const INACTIVITY_TIMEOUT: Duration = Duration::from_secs(5 * 60);

// ---------------------------------------------------------------------------
// backend selection
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    System,
    Builtin,
}

/// Use the system `ssh` when one was found on PATH, else the built-in client.
pub fn select_backend(system_ssh: &str) -> Backend {
    if system_ssh.is_empty() {
        Backend::Builtin
    } else {
        Backend::System
    }
}

// ---------------------------------------------------------------------------
// small pure helpers (unit tested)
// ---------------------------------------------------------------------------

/// Join the command argv the way OpenSSH does: one string, space separated,
/// interpreted by the remote shell.
pub fn exec_command(argv: &[String]) -> Vec<u8> {
    argv.join(" ").into_bytes()
}

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Winsize {
    pub ws_row: u16,
    pub ws_col: u16,
    pub ws_xpixel: u16,
    pub ws_ypixel: u16,
}

/// Convert a terminal winsize into the PTY request fields
/// `(col_width, row_height, pix_width, pix_height)`.
pub fn pty_size(ws: Winsize) -> (u32, u32, u32, u32) {
    (
        ws.ws_col as u32,
        ws.ws_row as u32,
        ws.ws_xpixel as u32,
        ws.ws_ypixel as u32,
    )
}

// ---------------------------------------------------------------------------
// password resolution (unit tested)
// ---------------------------------------------------------------------------

/// OpenSSH's default `NumberOfPasswordPrompts`.
const PASSWORD_PROMPTS: usize = 3;

/// Environment override for the password when no terminal is available.
pub const PASSWORD_ENV: &str = "UML4T_SSH_PASSWORD";

/// Guest default password ("root/root") used when nothing else is available.
const DEFAULT_PASSWORD: &str = "root";

/// Where the SSH password comes from.
#[derive(Debug, PartialEq, Eq)]
enum PasswordSource {
    /// Use this password directly.
    Given(String),
    /// Ask on the terminal, up to `PASSWORD_PROMPTS` times.
    Prompt,
}

/// Non-interactive password: `UML4T_SSH_PASSWORD` when set and non-empty,
/// else the guest default, so scripted `uml4t ssh <name> <cmd>` keeps working.
fn fallback_password(env_password: Option<&str>) -> String {
    match env_password {
        Some(v) if !v.is_empty() => v.to_string(),
        _ => DEFAULT_PASSWORD.to_string(),
    }
}

/// Decide where the password comes from: an explicit password wins (tests and
/// automation), a terminal prompts like OpenSSH, and otherwise the environment
/// override or the guest default is used.
fn password_source(
    password: Option<&str>,
    can_prompt: bool,
    env_password: Option<&str>,
) -> PasswordSource {
    match password {
        Some(p) => PasswordSource::Given(p.to_string()),
        None if can_prompt => PasswordSource::Prompt,
        None => PasswordSource::Given(fallback_password(env_password)),
    }
}

/// Prompt shown for the password, like OpenSSH: `user@host's password: `.
fn password_prompt(user: &str, host: &str) -> String {
    format!("{user}@{host}'s password: ")
}

// ---------------------------------------------------------------------------
// terminal FFI (same shapes as runtime.rs; std already links libc)
// ---------------------------------------------------------------------------

mod tty {
    use std::ffi::{c_int, c_ulong};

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

    extern "C" {
        pub fn isatty(fd: c_int) -> c_int;
        pub fn tcgetattr(fd: c_int, t: *mut Termios) -> c_int;
        pub fn tcsetattr(fd: c_int, act: c_int, t: *const Termios) -> c_int;
        pub fn cfmakeraw(t: *mut Termios);
        pub fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
        pub fn signal(sig: c_int, handler: usize) -> usize;
        pub fn raise(sig: c_int) -> c_int;
        pub fn read(fd: c_int, buf: *mut std::ffi::c_void, count: usize) -> isize;
        pub fn write(fd: c_int, buf: *const std::ffi::c_void, count: usize) -> isize;
    }

    pub const TIOCGWINSZ: c_ulong = 0x5413;
    pub const TCSANOW: c_int = 0;
    pub const SIGINT: c_int = 2;
}

fn current_winsize() -> Option<Winsize> {
    if unsafe { tty::isatty(0) } == 0 {
        return None;
    }
    let mut ws = Winsize::default();
    if unsafe { tty::ioctl(0, tty::TIOCGWINSZ, &mut ws) } != 0 {
        return None;
    }
    Some(ws)
}

/// Puts the local terminal in raw mode and restores it on drop (all exits).
struct RawMode {
    saved: tty::Termios,
}

impl RawMode {
    fn enter() -> Option<RawMode> {
        if unsafe { tty::isatty(0) } == 0 {
            return None;
        }
        let mut saved = tty::Termios::default();
        if unsafe { tty::tcgetattr(0, &mut saved) } != 0 {
            return None;
        }
        let mut raw = saved;
        unsafe {
            tty::cfmakeraw(&mut raw);
            if tty::tcsetattr(0, tty::TCSANOW, &raw) != 0 {
                return None;
            }
        }
        Some(RawMode { saved })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        unsafe {
            tty::tcsetattr(0, tty::TCSANOW, &self.saved);
        }
    }
}

// ---------------------------------------------------------------------------
// password prompt
// ---------------------------------------------------------------------------

/// The terminal used for password prompts: `/dev/tty` when it can be opened
/// (so the prompt never consumes stdin), else stdin when it is a terminal.
struct Terminal {
    fd: std::ffi::c_int,
    /// Kept open for the lifetime of the prompt; `None` when using stdin.
    _tty: Option<std::fs::File>,
}

impl Terminal {
    fn open() -> Option<Terminal> {
        use std::os::unix::io::AsRawFd;
        if let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
        {
            let fd = file.as_raw_fd();
            if unsafe { tty::isatty(fd) } != 0 {
                return Some(Terminal {
                    fd,
                    _tty: Some(file),
                });
            }
        }
        if unsafe { tty::isatty(0) } != 0 {
            return Some(Terminal { fd: 0, _tty: None });
        }
        None
    }
}

/// Puts `fd` in raw mode (no echo, no line buffering, no ISIG so Ctrl-C is
/// read as a byte) and restores the saved settings on drop. Drop runs on every
/// normal return, error return and unwind, so echo comes back on all of them.
struct NoEcho {
    fd: std::ffi::c_int,
    saved: tty::Termios,
}

impl NoEcho {
    fn enter(fd: std::ffi::c_int) -> Option<NoEcho> {
        if unsafe { tty::isatty(fd) } == 0 {
            return None;
        }
        let mut saved = tty::Termios::default();
        if unsafe { tty::tcgetattr(fd, &mut saved) } != 0 {
            return None;
        }
        let mut raw = saved;
        unsafe {
            tty::cfmakeraw(&mut raw);
            if tty::tcsetattr(fd, tty::TCSANOW, &raw) != 0 {
                return None;
            }
        }
        Some(NoEcho { fd, saved })
    }
}

impl Drop for NoEcho {
    fn drop(&mut self) {
        unsafe {
            tty::tcsetattr(self.fd, tty::TCSANOW, &self.saved);
        }
    }
}

/// Result of one password prompt.
enum PromptOutcome {
    Password(String),
    /// Ctrl-C: the terminal is already restored; the caller re-raises SIGINT.
    Interrupted,
    /// No terminal, or its settings could not be changed.
    Unavailable,
}

fn write_all(fd: std::ffi::c_int, mut data: &[u8]) {
    while !data.is_empty() {
        let n = unsafe { tty::write(fd, data.as_ptr() as *const _, data.len()) };
        if n > 0 {
            data = &data[n as usize..];
        } else if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
        {
            continue;
        } else {
            break;
        }
    }
}

fn read_byte(fd: std::ffi::c_int) -> std::io::Result<Option<u8>> {
    let mut byte = 0u8;
    loop {
        let n = unsafe { tty::read(fd, &mut byte as *mut u8 as *mut _, 1) };
        if n == 1 {
            return Ok(Some(byte));
        }
        if n == 0 {
            return Ok(None);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Ask for the password on `term` with echo off. The terminal is restored
/// before this returns (including on Ctrl-C, which is handled as a byte).
fn prompt_password(term: &Terminal, user: &str, host: &str) -> PromptOutcome {
    write_all(term.fd, password_prompt(user, host).as_bytes());
    let guard = match NoEcho::enter(term.fd) {
        Some(guard) => guard,
        None => {
            write_all(term.fd, b"\r\n");
            return PromptOutcome::Unavailable;
        }
    };
    let mut password = Vec::new();
    let mut interrupted = false;
    loop {
        match read_byte(term.fd) {
            Ok(Some(b'\r' | b'\n')) => break,
            Ok(Some(3)) => {
                interrupted = true;
                break;
            }
            Ok(Some(4)) => break, // Ctrl-D submits what was typed.
            Ok(Some(0x7f | 8)) => {
                password.pop();
            }
            Ok(Some(c)) if c >= 0x20 => password.push(c),
            Ok(Some(_)) => {}  // Ignore other control keys.
            Ok(None) => break, // EOF.
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                interrupted = true;
                break;
            }
        }
    }
    write_all(term.fd, b"\r\n");
    drop(guard);
    if interrupted {
        PromptOutcome::Interrupted
    } else {
        PromptOutcome::Password(String::from_utf8_lossy(&password).into_owned())
    }
}

/// Re-raise SIGINT with its default action once the terminal is restored, so
/// Ctrl-C still terminates the process like it does at an OpenSSH prompt.
fn raise_sigint() {
    unsafe {
        tty::signal(tty::SIGINT, 0); // SIG_DFL
        tty::raise(tty::SIGINT);
    }
}

// SIGWINCH: the handler only flags the event; the async loop turns the flag
// (or an observed size change) into SSH window-change requests.
const SIGWINCH: std::ffi::c_int = 28;
static WINCH: AtomicBool = AtomicBool::new(false);

extern "C" fn on_winch(_: std::ffi::c_int) {
    WINCH.store(true, Ordering::SeqCst);
}

fn install_winch() {
    WINCH.store(false, Ordering::SeqCst);
    unsafe {
        tty::signal(SIGWINCH, on_winch as extern "C" fn(std::ffi::c_int) as usize);
    }
}

fn sig_number(sig: &russh::Sig) -> i32 {
    use russh::Sig;
    match sig {
        Sig::HUP => 1,
        Sig::INT => 2,
        Sig::QUIT => 3,
        Sig::ILL => 4,
        Sig::ABRT => 6,
        Sig::FPE => 8,
        Sig::KILL => 9,
        Sig::USR1 => 10,
        Sig::SEGV => 11,
        Sig::PIPE => 13,
        Sig::ALRM => 14,
        Sig::TERM => 15,
        Sig::Custom(_) => 0,
    }
}

// ---------------------------------------------------------------------------
// known_hosts (trust on first use)
// ---------------------------------------------------------------------------

/// `known_hosts` host field: the bare host on port 22, `[host]:port` else.
fn host_field(host: &str, port: u16) -> String {
    if port == 22 {
        host.to_string()
    } else {
        format!("[{host}]:{port}")
    }
}

/// Normalize an OpenSSH public key line to `"<type> <base64>"` (no comment).
fn key_fields(openssh: &str) -> String {
    openssh
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The plain public key behind a server key or host certificate.
fn plain_key(key: &PublicKeyOrCertificate) -> russh::keys::PublicKey {
    match key {
        PublicKeyOrCertificate::PublicKey { key, .. } => key.clone(),
        PublicKeyOrCertificate::Certificate(cert) => {
            russh::keys::PublicKey::new(cert.public_key().clone(), "")
        }
    }
}

enum KnownHost {
    Match,
    Unknown,
    Changed { line: usize },
}

/// Look `field` up in a known_hosts file. Any entry for the host means the
/// key must match one of them exactly.
fn check_known_host(path: &Path, field: &str, key: &str) -> std::io::Result<KnownHost> {
    let data = match std::fs::read_to_string(path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(KnownHost::Unknown),
        Err(e) => return Err(e),
    };
    let mut wanted = key.split_whitespace();
    let want_type = wanted.next().unwrap_or("");
    let want_key = wanted.next().unwrap_or("");
    let mut first_line = None;
    for (i, line) in data.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('@') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let hosts = parts.next().unwrap_or("");
        let key_type = parts.next().unwrap_or("");
        let key_data = parts.next().unwrap_or("");
        if !hosts.split(',').any(|h| h == field) {
            continue;
        }
        first_line.get_or_insert(i + 1);
        if key_type == want_type && key_data == want_key {
            return Ok(KnownHost::Match);
        }
    }
    Ok(match first_line {
        Some(line) => KnownHost::Changed { line },
        None => KnownHost::Unknown,
    })
}

/// Append `field key` to known_hosts, creating the parent directory with
/// mode 0700 and the file with mode 0600.
fn learn_known_host(path: &Path, field: &str, key: &str) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    let len = f.metadata()?.len();
    let mut needs_newline = false;
    if len > 0 {
        use std::io::{Seek, SeekFrom};
        f.seek(SeekFrom::Start(len - 1))?;
        let mut last = [0u8; 1];
        f.read_exact(&mut last)?;
        needs_newline = last[0] != b'\n';
    }
    if needs_newline {
        f.write_all(b"\n")?;
    }
    writeln!(f, "{field} {key}")
}

// ---------------------------------------------------------------------------
// russh client handler
// ---------------------------------------------------------------------------

struct ClientHandler {
    /// Per-instance known_hosts file (same one the system `ssh` path uses).
    known_hosts: Option<PathBuf>,
    host: String,
    port: u16,
    /// Set when the host key was rejected, so the caller can exit 255.
    rejected: Arc<AtomicBool>,
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let path = match &self.known_hosts {
            Some(path) => path.clone(),
            None => return Ok(true),
        };
        let key = key_fields(&plain_key(server_public_key).to_openssh().unwrap_or_default());
        if key.is_empty() {
            return Ok(false);
        }
        let field = host_field(&self.host, self.port);
        match check_known_host(&path, &field, &key) {
            Ok(KnownHost::Match) => Ok(true),
            Ok(KnownHost::Unknown) => {
                if let Err(e) = learn_known_host(&path, &field, &key) {
                    eprintln!("ssh: cannot update {}: {e}", path.display());
                }
                Ok(true)
            }
            Ok(KnownHost::Changed { line }) => {
                eprintln!(
                    "@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
                     @    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n\
                     @@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
                     IT IS POSSIBLE THAT SOMEONE IS DOING SOMETHING NASTY!\n\
                     Someone could be eavesdropping on you right now (man-in-the-middle attack)!\n\
                     It is also possible that a host key has just been changed.\n\
                     The host key for {field} is already known in {} at line {line}.\n\
                     Remove the old key from that file to connect to the new host.\n\
                     Host key verification failed.",
                    path.display()
                );
                self.rejected.store(true, Ordering::SeqCst);
                Ok(false)
            }
            Err(e) => {
                eprintln!("ssh: cannot read {}: {e}", path.display());
                self.rejected.store(true, Ordering::SeqCst);
                Ok(false)
            }
        }
    }
}

/// Inactivity timeout for non-interactive exec sessions (remote command and
/// stdin not a terminal). Interactive shells return `None`.
fn exec_inactivity_timeout(command: Option<&[String]>, stdin_is_tty: bool) -> Option<Duration> {
    if command.is_some() && !stdin_is_tty {
        Some(INACTIVITY_TIMEOUT)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// entry point
// ---------------------------------------------------------------------------

/// Connect to `host:port`, authenticate as `user`/`password` and either run
/// `command` (exec channel) or open an interactive shell (PTY when stdin is a
/// terminal). Host keys are pinned in `known_hosts` (trust on first use) when
/// a path is given. Returns the remote exit status.
///
/// `password` is `Some` for tests and automation. `None` prompts on the
/// terminal like OpenSSH when stdin is one, and otherwise uses
/// `UML4T_SSH_PASSWORD` or the guest default.
pub fn run(
    host: &str,
    port: u16,
    user: &str,
    password: Option<&str>,
    known_hosts: Option<&Path>,
    command: Option<&[String]>,
) -> Result<i32, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start async runtime: {e}"))?;
    rt.block_on(run_async(host, port, user, password, known_hosts, command))
}

async fn run_async(
    host: &str,
    port: u16,
    user: &str,
    password: Option<&str>,
    known_hosts: Option<&Path>,
    command: Option<&[String]>,
) -> Result<i32, String> {
    let addr = format!("{host}:{port}");
    let interactive = command.is_none();
    let stdin_tty = std::io::stdin().is_terminal();
    let want_pty = interactive && stdin_tty;
    let exec_timeout = exec_inactivity_timeout(command, stdin_tty);
    // Prompt only when stdin is a terminal; a piped stdin keeps the scripted
    // behavior. The prompt itself prefers /dev/tty over stdin.
    let terminal = if password.is_none() && stdin_tty {
        Terminal::open()
    } else {
        None
    };
    let env_password = std::env::var(PASSWORD_ENV).ok();
    let mut source = password_source(password, terminal.is_some(), env_password.as_deref());
    let mut remaining = match source {
        PasswordSource::Prompt => PASSWORD_PROMPTS,
        PasswordSource::Given(_) => 1,
    };

    let rejected = Arc::new(AtomicBool::new(false));
    let handler = ClientHandler {
        known_hosts: known_hosts.map(|p| p.to_path_buf()),
        host: host.to_string(),
        port,
        rejected: rejected.clone(),
    };
    let config = Arc::new(client::Config {
        inactivity_timeout: None,
        ..Default::default()
    });

    let mut session = match tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        client::connect(config, addr.as_str(), handler),
    )
    .await
    {
        Err(_) => {
            return Err(format!(
                "cannot connect to {addr}: timed out after {}s",
                HANDSHAKE_TIMEOUT.as_secs()
            ))
        }
        Ok(Err(e)) => {
            if rejected.load(Ordering::SeqCst) {
                return Ok(255);
            }
            return Err(format!("cannot connect to {addr}: {e}"));
        }
        Ok(Ok(s)) => s,
    };

    // A given password gets exactly one attempt (as before); a prompted one
    // gets OpenSSH's three, re-prompting after each rejection. The prompt runs
    // outside the handshake timeout so typing time does not count.
    loop {
        let mut unavailable = false;
        let secret = match &source {
            PasswordSource::Given(p) => p.clone(),
            PasswordSource::Prompt => {
                match terminal.as_ref().map(|t| prompt_password(t, user, host)) {
                    Some(PromptOutcome::Password(p)) => p,
                    Some(PromptOutcome::Interrupted) => {
                        raise_sigint();
                        return Ok(255);
                    }
                    // No usable terminal after all: behave like a script.
                    _ => {
                        unavailable = true;
                        String::new()
                    }
                }
            }
        };
        if unavailable {
            source = PasswordSource::Given(fallback_password(env_password.as_deref()));
            remaining = 1;
            continue;
        }
        match tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            session.authenticate_password(user.to_string(), secret),
        )
        .await
        {
            Err(_) => return Err(format!("authentication to {addr} timed out")),
            Ok(Err(e)) => return Err(format!("authentication to {addr} failed: {e}")),
            Ok(Ok(res)) if res.success() => break,
            Ok(Ok(_)) => {
                remaining -= 1;
                if remaining == 0 {
                    // OpenSSH exits 255 when the prompted passwords run out;
                    // a caller-supplied password keeps the old error path.
                    if matches!(&source, PasswordSource::Prompt) {
                        eprintln!("ssh: authentication to {addr} failed for {user}");
                        return Ok(255);
                    }
                    return Err(format!("authentication to {addr} failed for {user}"));
                }
            }
        }
    }

    let channel =
        match tokio::time::timeout(HANDSHAKE_TIMEOUT, session.channel_open_session()).await {
            Err(_) => return Err(format!("cannot open a session on {addr}: timed out")),
            Ok(Err(e)) => return Err(format!("cannot open a session on {addr}: {e}")),
            Ok(Ok(c)) => c,
        };

    if want_pty {
        let ws = current_winsize().unwrap_or_default();
        let (cols, rows, xpix, ypix) = pty_size(ws);
        let term = std::env::var("TERM").unwrap_or_else(|_| "xterm".to_string());
        channel
            .request_pty(true, &term, cols, rows, xpix, ypix, &[])
            .await
            .map_err(|e| format!("cannot request a terminal: {e}"))?;
    }
    if interactive {
        channel
            .request_shell(true)
            .await
            .map_err(|e| format!("cannot start a shell: {e}"))?;
    } else {
        channel
            .exec(true, exec_command(command.unwrap_or(&[])))
            .await
            .map_err(|e| format!("cannot run the command: {e}"))?;
    }

    // Raw mode only matters for the interactive PTY; restored by Drop.
    let _raw = if want_pty { RawMode::enter() } else { None };
    if want_pty {
        install_winch();
    }

    let (mut read_half, write_half) = channel.split();
    let write_half = Arc::new(write_half);

    // stdin is read on a plain thread (blocking fd) and forwarded through a
    // bounded channel, so the async loop never loses input to cancellation.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut buf = [0u8; 1024];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });
    let pump = {
        let wh = write_half.clone();
        tokio::spawn(async move {
            while let Some(bytes) = rx.recv().await {
                if wh.data_bytes(bytes).await.is_err() {
                    break;
                }
            }
            let _ = wh.eof().await;
        })
    };

    let mut exit_status: Option<i32> = None;
    let mut exit_signal: Option<i32> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_ws = current_winsize();
    let mut last_data = std::time::Instant::now();
    let mut timed_out = false;

    loop {
        tokio::select! {
            _ = tick.tick(), if want_pty || exec_timeout.is_some() => {
                if want_pty {
                    let ws = current_winsize();
                    let winched = WINCH.swap(false, Ordering::SeqCst);
                    if winched || ws != last_ws {
                        if let Some(ws) = ws {
                            last_ws = Some(ws);
                        }
                        let (cols, rows, xpix, ypix) = pty_size(ws.unwrap_or_default());
                        let _ = write_half.window_change(cols, rows, xpix, ypix).await;
                    }
                }
                if let Some(limit) = exec_timeout {
                    if last_data.elapsed() >= limit {
                        eprintln!(
                            "ssh: no data received from {addr} for {}s; disconnecting",
                            limit.as_secs()
                        );
                        timed_out = true;
                        break;
                    }
                }
            }
            msg = read_half.wait() => {
                last_data = std::time::Instant::now();
                match msg {
                    Some(ChannelMsg::Data { data }) => {
                        let mut out = std::io::stdout();
                        let _ = out.write_all(&data);
                        let _ = out.flush();
                    }
                    Some(ChannelMsg::ExtendedData { data, ext }) => {
                        if ext == 1 {
                            let mut err = std::io::stderr();
                            let _ = err.write_all(&data);
                            let _ = err.flush();
                        } else {
                            let mut out = std::io::stdout();
                            let _ = out.write_all(&data);
                            let _ = out.flush();
                        }
                    }
                    Some(ChannelMsg::ExitStatus { exit_status: code }) => {
                        exit_status = Some(code as i32);
                    }
                    Some(ChannelMsg::ExitSignal { signal_name, .. }) => {
                        exit_signal = Some(sig_number(&signal_name));
                    }
                    Some(ChannelMsg::Eof) => {
                        // ExitStatus can follow EOF; keep draining until close.
                    }
                    Some(ChannelMsg::Close) | None => break,
                    Some(_) => {}
                }
            }
        }
    }

    pump.abort();
    let _ = tokio::time::timeout(Duration::from_secs(2), write_half.close()).await;
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        session.disconnect(russh::Disconnect::ByApplication, "", "en"),
    )
    .await;

    if timed_out {
        return Ok(255);
    }
    if let Some(code) = exit_status {
        return Ok(code);
    }
    if let Some(sig) = exit_signal {
        return Ok(128 + sig);
    }
    // Plausible OpenSSH behavior: a shell that just ends is success, a command
    // that closed without an exit status is a failure.
    Ok(if interactive { 0 } else { 255 })
}

// ---------------------------------------------------------------------------
// tests (offline, no server)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use russh::client::Handler as _;

    const TEST_KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOoafm2WQuoPXcoPyUbgrGYbCYMtN0v09nrQfrjPKmW1 test@uml4t";
    const OTHER_KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJt6QGAGM26g7UGj3cvKpgiNxdUeJvbarrG57P8p38YK other@uml4t";

    fn test_key() -> russh::keys::PublicKey {
        russh::keys::PublicKey::from_openssh(TEST_KEY).unwrap()
    }

    fn other_key() -> russh::keys::PublicKey {
        russh::keys::PublicKey::from_openssh(OTHER_KEY).unwrap()
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("uml4t-ssh-{tag}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn handler(known_hosts: Option<PathBuf>) -> ClientHandler {
        ClientHandler {
            known_hosts,
            host: "127.0.0.1".to_string(),
            port: 2222,
            rejected: Arc::new(AtomicBool::new(false)),
        }
    }

    fn check(handler: &mut ClientHandler, key: russh::keys::PublicKey) -> bool {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let key: PublicKeyOrCertificate = key.into();
            handler.check_server_key(&key).await.unwrap()
        })
    }

    #[test]
    fn backend_selection_prefers_system_ssh() {
        assert_eq!(select_backend(""), Backend::Builtin);
        assert_eq!(select_backend("/usr/bin/ssh"), Backend::System);
        assert_eq!(select_backend("ssh"), Backend::System);
    }

    #[test]
    fn pty_size_maps_winsize_fields() {
        let ws = Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 640,
            ws_ypixel: 480,
        };
        assert_eq!(pty_size(ws), (80, 24, 640, 480));
        assert_eq!(pty_size(Winsize::default()), (0, 0, 0, 0));
    }

    #[test]
    fn exec_command_joins_argv_with_spaces() {
        let argv = vec!["uname".to_string(), "-a".to_string()];
        assert_eq!(exec_command(&argv), b"uname -a".to_vec());
        assert_eq!(exec_command(&[]), Vec::<u8>::new());
    }

    #[test]
    fn password_source_resolves_explicit_terminal_and_fallback() {
        // An explicit password always wins, terminal or not.
        assert_eq!(
            password_source(Some("secret"), true, Some("env")),
            PasswordSource::Given("secret".to_string())
        );
        assert_eq!(
            password_source(Some("secret"), false, None),
            PasswordSource::Given("secret".to_string())
        );
        // A terminal prompts, ignoring the environment fallback.
        assert_eq!(
            password_source(None, true, Some("env")),
            PasswordSource::Prompt
        );
        assert_eq!(password_source(None, true, None), PasswordSource::Prompt);
        // No terminal: env when set and non-empty, else the guest default.
        assert_eq!(
            password_source(None, false, Some("env")),
            PasswordSource::Given("env".to_string())
        );
        assert_eq!(
            password_source(None, false, Some("")),
            PasswordSource::Given("root".to_string())
        );
        assert_eq!(
            password_source(None, false, None),
            PasswordSource::Given("root".to_string())
        );
    }

    #[test]
    fn password_prompt_matches_openssh_format() {
        assert_eq!(
            password_prompt("root", "127.0.0.1"),
            "root@127.0.0.1's password: "
        );
    }

    #[test]
    fn host_key_callback_accepts_any_key_without_known_hosts() {
        let mut h = handler(None);
        assert!(check(&mut h, test_key()));
    }

    #[test]
    fn host_field_formats_ports() {
        assert_eq!(host_field("127.0.0.1", 22), "127.0.0.1");
        assert_eq!(host_field("127.0.0.1", 2222), "[127.0.0.1]:2222");
        assert_eq!(host_field("::1", 2222), "[::1]:2222");
    }

    #[test]
    fn key_fields_drops_comments() {
        assert_eq!(key_fields(TEST_KEY), TEST_KEY.split(' ').take(2).collect::<Vec<_>>().join(" "));
        assert_eq!(key_fields(""), "");
    }

    #[test]
    fn tofu_learns_then_pins_and_detects_changes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmpdir("tofu");
        let path = dir.join("ssh_known_hosts");

        // Unknown host: accepted and recorded.
        let mut h = handler(Some(path.clone()));
        assert!(check(&mut h, test_key()));
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.starts_with("[127.0.0.1]:2222 ssh-ed25519 "), "{content}");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );

        // Same key: pinned, accepted, nothing appended.
        let mut h = handler(Some(path.clone()));
        assert!(check(&mut h, test_key()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content);

        // Different key for the same host: rejected.
        let mut h = handler(Some(path.clone()));
        assert!(!check(&mut h, other_key()));
        assert!(h.rejected.load(Ordering::SeqCst));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn exec_inactivity_timeout_only_for_non_interactive_exec() {
        let argv = vec!["true".to_string()];
        assert_eq!(exec_inactivity_timeout(None, false), None);
        assert_eq!(exec_inactivity_timeout(None, true), None);
        assert_eq!(exec_inactivity_timeout(Some(&argv), true), None);
        assert_eq!(
            exec_inactivity_timeout(Some(&argv), false),
            Some(INACTIVITY_TIMEOUT)
        );
    }
}
