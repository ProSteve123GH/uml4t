//! `__bench-hostfs`: hostfs `MAP_SHARED` mmap coherence and throughput.
//!
//! The host maps `<instance>/share/bench/data.bin` with `MAP_SHARED` and the
//! guest maps the same file through hostfs (`Sys::Mmap`, or a raw mmap
//! syscall). They handshake through mailbox files, the guest verifies every
//! 4 KiB page against a deterministic pattern and a page 0 / page 1 ping-pong
//! measures one-way visibility latency. The verdict gates the GPU-ring plan.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::cli;
use crate::guest_files;
use crate::runtime;
use crate::sshclient;
use crate::store::Store;
use crate::util;

// libc FFI (std links libc already; no libc crate), same approach as runtime.rs.
// aarch64 bionic: off_t is 64-bit (`long`), mmap/msync/munmap are the
// asm-generic numbers with these flag values.
mod ffi {
    use std::ffi::{c_int, c_long, c_void};

    extern "C" {
        pub fn mmap(
            addr: *mut c_void,
            length: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            offset: c_long,
        ) -> *mut c_void;
        pub fn msync(addr: *mut c_void, length: usize, flags: c_int) -> c_int;
        pub fn munmap(addr: *mut c_void, length: usize) -> c_int;
    }

    pub const PROT_READ: c_int = 1;
    pub const PROT_WRITE: c_int = 2;
    pub const MAP_SHARED: c_int = 1;
    pub const MS_SYNC: c_int = 4;
}

pub const PAGE_SIZE: usize = 4096;
pub const PATTERN_SEED: u32 = 0x5eed_1234;
pub const MAX_SIZE: u64 = 256 * 1024 * 1024;

/// The embedded Perl probe is written for the arm64 guest: its raw mmap/msync
/// fallback (used when Sys::Mmap is unavailable) carries asm-generic syscall
/// numbers. Rewrite them for x86_64 so that tier works there too.
pub fn hostfs_bench_script(is_x86_64: bool) -> String {
    let src = guest_files::HOSTFS_BENCH_PL;
    if !is_x86_64 {
        return src.to_string();
    }
    src.replace("syscall(222,", "syscall(9,") // mmap
        .replace("syscall(227,", "syscall(26,") // msync
        .replace(
            "# aarch64: msync = 227, MS_SYNC = 4.",
            "# x86_64: msync = 26, MS_SYNC = 4.",
        )
}

/// Verdict thresholds from the GPU-gate spec.
pub const COHERENCE_P99_MS: f64 = 50.0;
pub const THROUGHPUT_GPU_MBPS: f64 = 200.0;
pub const THROUGHPUT_DEMO_MBPS: f64 = 50.0;

const MAILBOX_TIMEOUT: Duration = Duration::from_secs(15);
const FINAL_TIMEOUT: Duration = Duration::from_secs(60);
const ACK_TIMEOUT: Duration = Duration::from_secs(15);

// ---------------------------------------------------------------------------
// mapping
// ---------------------------------------------------------------------------

struct Mapping {
    ptr: *mut u8,
    len: usize,
}

impl Mapping {
    fn map(file: &std::fs::File, len: usize) -> Result<Mapping, String> {
        use std::os::fd::AsRawFd;
        if len == 0 {
            return Err("cannot map an empty file".to_string());
        }
        let ptr = unsafe {
            ffi::mmap(
                std::ptr::null_mut(),
                len,
                ffi::PROT_READ | ffi::PROT_WRITE,
                ffi::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr.is_null() || ptr as usize == usize::MAX {
            return Err(format!("mmap failed: {}", std::io::Error::last_os_error()));
        }
        Ok(Mapping {
            ptr: ptr as *mut u8,
            len,
        })
    }

    fn slice_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }

    fn msync(&self, offset: usize, len: usize) -> bool {
        unsafe { ffi::msync(self.ptr.add(offset) as *mut c_void, len, ffi::MS_SYNC) == 0 }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            ffi::munmap(self.ptr as *mut c_void, self.len);
        }
    }
}

fn write_pattern(map: &mut Mapping, seed: u32) {
    let slice = map.slice_mut();
    for page in 0..(slice.len() / PAGE_SIZE) {
        let start = page * PAGE_SIZE;
        fill_page(seed, page as u64, &mut slice[start..start + PAGE_SIZE]);
    }
}

// ---------------------------------------------------------------------------
// deterministic pattern (shared with guest/hostfs-bench.pl)
// ---------------------------------------------------------------------------

pub fn round_seed(round: u32) -> u32 {
    PATTERN_SEED ^ round.wrapping_mul(2_654_435_761)
}

pub fn page_state(seed: u32, page: u64) -> u32 {
    seed ^ (page as u32).wrapping_mul(2_654_435_761)
}

/// 32-bit LCG: every intermediate value also stays below 2**53, so the Perl
/// probe computes the same bytes with plain doubles.
pub fn fill_page(seed: u32, page: u64, out: &mut [u8]) {
    let mut state = page_state(seed, page);
    for chunk in out.chunks_mut(4) {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let bytes = state.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
}

#[cfg(test)]
pub fn page_matches(seed: u32, page: u64, data: &[u8]) -> bool {
    let mut want = vec![0u8; data.len()];
    fill_page(seed, page, &mut want);
    want == data
}

// ---------------------------------------------------------------------------
// mailbox protocol
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailLine {
    pub tag: String,
    pub round: u32,
    pub seq: u64,
    pub rest: Vec<String>,
}

/// Parse one `ready <round> <seq>` / `done <round> <seq> ...` line.
pub fn parse_mail_line(s: &str) -> Option<MailLine> {
    let mut it = s.split_whitespace();
    let tag = it.next()?;
    if tag != "ready" && tag != "done" {
        return None;
    }
    let round = it.next()?.parse().ok()?;
    let seq = it.next()?.parse().ok()?;
    Some(MailLine {
        tag: tag.to_string(),
        round,
        seq,
        rest: it.map(|v| v.to_string()).collect(),
    })
}

pub fn format_ready(round: u32, seq: u64) -> String {
    format!("ready {round} {seq}\n")
}

fn write_mail(path: &Path, text: &str) -> Result<(), String> {
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("cannot rename {}: {e}", tmp.display()))
}

fn wait_for_done(
    dir: &Path,
    round: u32,
    seq: u64,
    timeout: Duration,
    ssh_code: &Arc<Mutex<Option<i32>>>,
) -> Result<MailLine, String> {
    let path = dir.join("guest.done");
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Some(line) = parse_mail_line(&text) {
                if line.tag == "done" && line.round == round && line.seq == seq {
                    return Ok(line);
                }
            }
        }
        let code = *ssh_code.lock().unwrap();
        if let Some(c) = code {
            if c != 0 && c != 3 {
                // The guest may have written guest.done just before exiting;
                // read it once more so a fast exit never hides a result.
                if let Ok(text) = std::fs::read_to_string(&path) {
                    if let Some(line) = parse_mail_line(&text) {
                        if line.tag == "done" && line.round == round && line.seq == seq {
                            return Ok(line);
                        }
                    }
                }
                let hint = if c == 135 {
                    " (SIGBUS)".to_string()
                } else {
                    String::new()
                };
                return Err(format!("guest probe exited with {c}{hint}"));
            }
        }
        if Instant::now() >= deadline {
            let hint = if code == Some(135) {
                " (guest received SIGBUS)".to_string()
            } else {
                String::new()
            };
            return Err(format!(
                "timeout after {}s waiting for the guest{hint}",
                timeout.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

// ---------------------------------------------------------------------------
// metrics
// ---------------------------------------------------------------------------

pub fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let rank = (p / 100.0) * (sorted.len() - 1) as f64;
    let lo = rank.floor() as usize;
    let hi = (lo + 1).min(sorted.len() - 1);
    let frac = rank - lo as f64;
    sorted[lo] * (1.0 - frac) + sorted[hi] * frac
}

/// One-way visibility latency in ms (RTT/2) as `(p50, p99)`.
pub fn one_way_ms(rtt_us: &[f64]) -> (f64, f64) {
    if rtt_us.is_empty() {
        return (0.0, 0.0);
    }
    let mut sorted = rtt_us.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    (
        percentile(&sorted, 50.0) / 2000.0,
        percentile(&sorted, 99.0) / 2000.0,
    )
}

pub fn throughput_mbps(size: u64, write_ms: f64, verify_ms: f64) -> f64 {
    let total_s = (write_ms + verify_ms) / 1000.0;
    if total_s <= 0.0 {
        return 0.0;
    }
    (size as f64 / (1024.0 * 1024.0)) / total_s
}

/// The guest `dd` baseline is reported in decimal bytes/s (`MB/s` = 10^6);
/// convert it to MiB/s so it is comparable with `throughput_mbps`.
pub fn baseline_mibps(bytes_per_sec: f64) -> f64 {
    bytes_per_sec / (1024.0 * 1024.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    pub verdict: &'static str,
    pub tier: &'static str,
}

/// `timeout` covers a ping-pong stall or a mailbox wait that did not finish;
/// it is a failure, never inconclusive. Coherence is only relevant once a
/// mapping exists, and both directions must hold for the GPU gate.
pub fn compute_verdict(
    mmap_available: bool,
    mismatches: u64,
    sigbus: bool,
    timeout: bool,
    coherent_host_to_guest: bool,
    coherent_guest_to_host: bool,
    p99_ms: Option<f64>,
    throughput: Option<f64>,
) -> Verdict {
    if !mmap_available {
        return Verdict {
            verdict: "inconclusive",
            tier: "none",
        };
    }
    if mismatches > 0 || sigbus || timeout {
        return Verdict {
            verdict: "fail",
            tier: "fail",
        };
    }
    if !coherent_host_to_guest || !coherent_guest_to_host {
        return Verdict {
            verdict: "fail",
            tier: "fail",
        };
    }
    match p99_ms {
        Some(p) if p <= COHERENCE_P99_MS => {}
        _ => {
            return Verdict {
                verdict: "fail",
                tier: "fail",
            }
        }
    }
    match throughput {
        Some(t) if t >= THROUGHPUT_GPU_MBPS => Verdict {
            verdict: "pass",
            tier: "gpu",
        },
        Some(t) if t >= THROUGHPUT_DEMO_MBPS => Verdict {
            verdict: "pass",
            tier: "demo",
        },
        _ => Verdict {
            verdict: "fail",
            tier: "fail",
        },
    }
}

// ---------------------------------------------------------------------------
// size parsing
// ---------------------------------------------------------------------------

pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let last = s.chars().last()?.to_ascii_uppercase();
    let (digits, mult) = match last {
        'K' => (&s[..s.len() - 1], 1024u64),
        'M' => (&s[..s.len() - 1], 1024 * 1024),
        'G' => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        'T' => (&s[..s.len() - 1], 1024 * 1024 * 1024 * 1024),
        _ => (s, 1),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u64 = digits.parse().ok()?;
    n.checked_mul(mult)
}

/// Cap at `MAX_SIZE` and round down to a whole page.
pub fn normalize_size(size: u64) -> u64 {
    let capped = size.min(MAX_SIZE);
    capped - capped % PAGE_SIZE as u64
}

// ---------------------------------------------------------------------------
// ping-pong
// ---------------------------------------------------------------------------

fn ping_pong(map: &Mapping, pairs: u32) -> Result<Vec<f64>, String> {
    let mut rtts = Vec::with_capacity(pairs as usize);
    let page0 = map.ptr as *mut u64;
    let page1 = unsafe { map.ptr.add(PAGE_SIZE) } as *mut u64;
    // Page 1 starts as pattern bytes; clear it so the first ack is unambiguous.
    unsafe { page1.write_volatile(0) };
    map.msync(PAGE_SIZE, 8);
    let mut seq: u64 = 0;
    for _ in 0..pairs {
        seq += 2;
        unsafe { page0.write_volatile(seq) };
        map.msync(0, 8);
        let start = Instant::now();
        loop {
            let ack = unsafe { page1.read_volatile() };
            if ack == seq + 1 {
                break;
            }
            if start.elapsed() > ACK_TIMEOUT {
                return Err(format!(
                    "timeout after {}s waiting for the guest ack of seq {seq}",
                    ACK_TIMEOUT.as_secs()
                ));
            }
            std::hint::spin_loop();
        }
        rtts.push(start.elapsed().as_secs_f64() * 1e6);
    }
    Ok(rtts)
}

// ---------------------------------------------------------------------------
// report
// ---------------------------------------------------------------------------

struct Report {
    name: String,
    size: u64,
    pairs: u32,
    mmap: bool,
    mismatches: u64,
    sigbus: bool,
    timeout: bool,
    coherent_host_to_guest: bool,
    coherent_guest_to_host: bool,
    p50_ms: Option<f64>,
    p99_ms: Option<f64>,
    throughput: Option<f64>,
    host_write_ms: f64,
    guest_verify_ms: f64,
    baseline: Option<f64>,
    verdict: Verdict,
    note: Option<String>,
}

fn opt_json(v: Option<f64>) -> String {
    match v {
        Some(x) => format!("{x:.3}"),
        None => "null".to_string(),
    }
}

/// `baseline_read_mbps` keeps its historical name but is MiB/s, matching the
/// `throughput_mbps` field.
fn report_json(r: &Report) -> String {
    format!(
        "{{\"name\":\"{}\",\"size\":{},\"pairs\":{},\"mmap\":{},\"mismatches\":{},\"sigbus\":{},\"p50_ms\":{},\"p99_ms\":{},\"throughput_mbps\":{},\"host_write_ms\":{:.3},\"guest_verify_ms\":{:.3},\"baseline_read_mbps\":{},\"tier\":\"{}\",\"verdict\":\"{}\",\"timeout\":{},\"coherent_host_to_guest\":{},\"coherent_guest_to_host\":{}}}",
        r.name,
        r.size,
        r.pairs,
        r.mmap,
        r.mismatches,
        r.sigbus,
        opt_json(r.p50_ms),
        opt_json(r.p99_ms),
        opt_json(r.throughput),
        r.host_write_ms,
        r.guest_verify_ms,
        opt_json(r.baseline),
        r.verdict.tier,
        r.verdict.verdict,
        r.timeout,
        r.coherent_host_to_guest,
        r.coherent_guest_to_host
    )
}

fn print_report(r: &Report) {
    if cli::json() {
        println!("{}", report_json(r));
        if let Some(note) = &r.note {
            eprintln!("note: {note}");
        }
        return;
    }
    util::banner(&format!("hostfs mmap bench · {}", r.name));
    let kv = |k: &str, v: &str| util::kv(k, v, 13);
    kv("size", &util::human_size(r.size));
    kv("pairs", &r.pairs.to_string());
    kv(
        "mmap tier",
        if r.mmap {
            "guest MAP_SHARED"
        } else {
            "unavailable"
        },
    );
    kv("mismatches", &r.mismatches.to_string());
    if r.mmap {
        let h2g = if r.coherent_host_to_guest { "yes" } else { "no" };
        let g2h = if r.coherent_guest_to_host { "yes" } else { "no" };
        kv("coherence", &format!("host→guest {h2g} · guest→host {g2h}"));
    }
    if r.timeout {
        kv("timeout", "yes (ping-pong or mailbox wait)");
    }
    if let Some(p50) = r.p50_ms {
        kv(
            "latency",
            &format!(
                "p50 {p50:.3} ms · p99 {:.3} ms (one-way)",
                r.p99_ms.unwrap_or(0.0)
            ),
        );
    }
    if let Some(t) = r.throughput {
        kv(
            "throughput",
            &format!(
                "{t:.1} MB/s (write {:.0} ms + verify {:.0} ms)",
                r.host_write_ms, r.guest_verify_ms
            ),
        );
    }
    if let Some(b) = r.baseline {
        kv("read baseline", &format!("{b:.1} MiB/s (guest dd)"));
    }
    let badge = match r.verdict.verdict {
        "pass" if r.verdict.tier == "gpu" => util::green("pass · GPU gate open"),
        "pass" => util::yellow("pass · demo tier (50-200 MB/s)"),
        "inconclusive" => util::yellow("inconclusive · no mmap tier"),
        _ => util::red("fail"),
    };
    kv("verdict", &badge);
    if let Some(note) = &r.note {
        util::warn(note);
    }
    println!();
}

struct Cleanup {
    dir: PathBuf,
    keep: bool,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

// ---------------------------------------------------------------------------
// command
// ---------------------------------------------------------------------------

fn ssh_run(port: u16, known_hosts: &Path, argv: &[&str]) -> Result<i32, String> {
    let command: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    sshclient::run(
        "127.0.0.1",
        port,
        "root",
        None,
        Some(known_hosts),
        Some(&command),
    )
}

pub fn cmd(store: &Store, a: &[String]) -> Result<i32, String> {
    if a.iter().skip(2).any(|x| x == "-h" || x == "--help") {
        cli::print_help("__bench-hostfs");
        return Ok(0);
    }
    if a.len() < 3 {
        return Err("__bench-hostfs needs a container name".to_string());
    }
    let name = a[2].clone();
    let mut size: u64 = 64 * 1024 * 1024;
    let mut pairs: u32 = 1000;
    let mut install_perl = false;
    let mut keep = false;
    let mut do_msync = true;
    let mut i = 3usize;
    while i < a.len() {
        match a[i].as_str() {
            "--size" => {
                i += 1;
                let v = a.get(i).ok_or("--size needs a value")?;
                size = parse_size(v).ok_or_else(|| format!("invalid size: {v}"))?;
            }
            "--pairs" => {
                i += 1;
                let v = a.get(i).ok_or("--pairs needs a value")?;
                pairs = v
                    .parse()
                    .map_err(|_| format!("invalid pair count: {v}"))?;
            }
            "--install-perl" => install_perl = true,
            "--keep" => keep = true,
            "--no-msync" => do_msync = false,
            "--json" => {}
            other => return Err(format!("unknown __bench-hostfs option: {other}")),
        }
        i += 1;
    }
    if size == 0 {
        return Err("size must be greater than zero".to_string());
    }
    if size > MAX_SIZE {
        util::warn(&format!("size capped at {}", util::human_size(MAX_SIZE)));
    }
    let size = normalize_size(size);
    if size < 2 * PAGE_SIZE as u64 {
        return Err("size must be at least 8192 bytes (the ping-pong uses two pages)".to_string());
    }
    if pairs == 0 {
        return Err("--pairs must be at least 1".to_string());
    }

    if !store.exists(&name) {
        return Err(format!("no such container: {name}"));
    }
    let c = store.load(&name)?;
    if !runtime::runtime_active(store, &name).0 {
        return Err(format!("{name} is not running; start it with: uml4t start {name}"));
    }
    if !c.network {
        return Err(format!("{name} was created with --no-network; SSH is required"));
    }
    let share = store.host_share(&c).ok_or_else(|| {
        format!("host_share is not enabled for {name}; set resources.host_share = on and restart")
    })?;
    let port = if c.ssh_port > 0 {
        c.ssh_port
    } else {
        util::derive_ssh_port(&name)
    } as u16;
    let known_hosts = store.instance_dir(&name).join("ssh_known_hosts");

    let rc = ssh_run(port, &known_hosts, &["mount", "|", "grep", "-q", "hostfs"])?;
    if rc != 0 {
        return Err(format!(
            "/mnt/host is not mounted in {name}; the hostfs share is missing (host_share on, guest booted with it)"
        ));
    }

    if install_perl {
        util::info("Installing libsys-mmap-perl in the guest (apt-get)");
        let rc = ssh_run(
            port,
            &known_hosts,
            &[
                "apt-get",
                "update",
                "1>&2",
                "&&",
                "apt-get",
                "install",
                "-y",
                "libsys-mmap-perl",
                "1>&2",
            ],
        )?;
        if rc != 0 {
            return Err(format!("apt-get failed in the guest (exit {rc})"));
        }
    }

    let bench_dir = share.join("bench");
    std::fs::create_dir_all(&bench_dir)
        .map_err(|e| format!("cannot create {}: {e}", bench_dir.display()))?;
    let _cleanup = Cleanup {
        dir: bench_dir.clone(),
        keep,
    };

    let probe = bench_dir.join("probe.pl");
    let script = hostfs_bench_script(crate::arch::X86_64);
    if !util::write_file(&probe, script.as_bytes(), 0o755) {
        return Err(format!("cannot write {}", probe.display()));
    }
    let data_path = bench_dir.join("data.bin");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&data_path)
        .map_err(|e| format!("cannot create {}: {e}", data_path.display()))?;
    file.set_len(size)
        .map_err(|e| format!("cannot size {}: {e}", data_path.display()))?;
    let mut map = Mapping::map(&file, size as usize)?;

    let t0 = Instant::now();
    write_pattern(&mut map, round_seed(0));
    if do_msync && !map.msync(0, size as usize) {
        return Err(format!(
            "msync failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let host_write_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let command: Vec<String> = vec![
        "perl".to_string(),
        "/mnt/host/bench/probe.pl".to_string(),
        pairs.to_string(),
    ];
    let ssh_code: Arc<Mutex<Option<i32>>> = Arc::new(Mutex::new(None));
    let thread_code = ssh_code.clone();
    let thread_hosts = known_hosts.clone();
    std::thread::spawn(move || {
        let code = sshclient::run(
            "127.0.0.1",
            port,
            "root",
            None,
            Some(&thread_hosts),
            Some(&command),
        )
        .unwrap_or(-1);
        *thread_code.lock().unwrap() = Some(code);
    });

    let _ = std::fs::remove_file(bench_dir.join("guest.done"));
    write_mail(&bench_dir.join("host.ready"), &format_ready(0, 0))?;
    let done = wait_for_done(&bench_dir, 0, 0, MAILBOX_TIMEOUT, &ssh_code)?;
    let status = done.rest.first().cloned().unwrap_or_default();
    let mismatches_a = done
        .rest
        .get(1)
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let verify_ms = done
        .rest
        .get(2)
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0);
    // The guest reports decimal bytes/s from dd; store MiB/s for the report.
    let baseline = done
        .rest
        .get(5)
        .and_then(|v| v.parse::<f64>().ok())
        .map(baseline_mibps);

    if status != "ok" {
        // `guard` means the raw mmap succeeded but did not alias the shared
        // file: that is a data mismatch, so it fails rather than being
        // inconclusive. Only a missing mmap tier is inconclusive.
        let guard = status == "guard";
        let note = if guard {
            "raw mmap fallback did not alias the shared file (fail)"
        } else {
            "mmap tier unavailable; rerun with --install-perl to install libsys-mmap-perl"
        };
        let report = Report {
            name,
            size,
            pairs,
            mmap: guard,
            mismatches: mismatches_a,
            sigbus: false,
            timeout: false,
            coherent_host_to_guest: false,
            coherent_guest_to_host: false,
            p50_ms: None,
            p99_ms: None,
            throughput: None,
            host_write_ms,
            guest_verify_ms: verify_ms,
            baseline,
            verdict: compute_verdict(guard, mismatches_a, false, false, false, false, None, None),
            note: Some(note.to_string()),
        };
        print_report(&report);
        return Ok(if guard { 1 } else { 3 });
    }

    let mut pairs_err = None;
    let rtts = match ping_pong(&map, pairs) {
        Ok(v) => v,
        Err(e) => {
            pairs_err = Some(e);
            Vec::new()
        }
    };
    let mut sigbus = *ssh_code.lock().unwrap() == Some(135);

    let mut final_err = None;
    let mut mismatches_b = 0u64;
    let mut final_ok = false;
    let mut guest_token: Option<u64> = None;
    if pairs_err.is_none() {
        write_pattern(&mut map, round_seed(1));
        if do_msync {
            map.msync(0, size as usize);
        }
        let seq_final = u64::from(pairs) * 2;
        let _ = std::fs::remove_file(bench_dir.join("guest.done"));
        write_mail(&bench_dir.join("host.ready"), &format_ready(1, seq_final))?;
        match wait_for_done(&bench_dir, 1, seq_final, FINAL_TIMEOUT, &ssh_code) {
            Ok(done2) => {
                let status2 = done2.rest.first().map(String::as_str).unwrap_or("");
                mismatches_b = done2
                    .rest
                    .get(1)
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
                // The guest writes a token to page 1 offset 8 after its
                // verify; the host reads it back for guest->host coherence.
                guest_token = done2.rest.get(5).and_then(|v| v.parse::<u64>().ok());
                final_ok = status2 == "ok";
            }
            Err(e) => {
                final_err = Some(e);
                sigbus = sigbus || *ssh_code.lock().unwrap() == Some(135);
            }
        }
    }

    // host->guest: the guest re-verified every page after the host rewrote
    // the pattern (a post-mapping write), so zero mismatches means it saw it.
    let coherent_host_to_guest = final_ok && mismatches_b == 0;
    // guest->host: the host must read back the token the guest wrote (and
    // msynced when it has an address) after that same mapping was established.
    let host_saw_token = unsafe { (map.ptr.add(PAGE_SIZE + 8) as *const u64).read_volatile() };
    let coherent_guest_to_host =
        final_ok && guest_token.is_some() && guest_token == Some(host_saw_token);

    let mismatches = mismatches_a + mismatches_b;
    let (p50_ms, p99_ms) = if rtts.is_empty() {
        (None, None)
    } else {
        let (p50, p99) = one_way_ms(&rtts);
        (Some(p50), Some(p99))
    };
    let throughput = if verify_ms > 0.0 {
        Some(throughput_mbps(size, host_write_ms, verify_ms))
    } else {
        None
    };
    let timeout = pairs_err.is_some() || final_err.is_some();
    let verdict = compute_verdict(
        true,
        mismatches,
        sigbus,
        timeout,
        coherent_host_to_guest,
        coherent_guest_to_host,
        p99_ms,
        throughput,
    );
    let note = pairs_err.or(final_err);
    let report = Report {
        name,
        size,
        pairs,
        mmap: true,
        mismatches,
        sigbus,
        timeout,
        coherent_host_to_guest,
        coherent_guest_to_host,
        p50_ms,
        p99_ms,
        throughput,
        host_write_ms,
        guest_verify_ms: verify_ms,
        baseline,
        verdict,
        note,
    };
    print_report(&report);
    Ok(match verdict.verdict {
        "pass" => 0,
        "inconclusive" => 3,
        _ => 1,
    })
}

// ---------------------------------------------------------------------------
// tests (unit only, no guest)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_roundtrip_detects_changes() {
        let mut page = vec![0u8; PAGE_SIZE];
        fill_page(round_seed(0), 7, &mut page);
        assert!(page_matches(round_seed(0), 7, &page));
        // Page index and round seed are mixed in.
        assert!(!page_matches(round_seed(0), 8, &page));
        assert!(!page_matches(round_seed(1), 7, &page));
        // Any flipped byte is a mismatch.
        page[123] ^= 0x40;
        assert!(!page_matches(round_seed(0), 7, &page));
    }

    #[test]
    fn pattern_is_deterministic_and_page_specific() {
        let mut a = vec![0u8; PAGE_SIZE];
        let mut b = vec![0u8; PAGE_SIZE];
        let mut c = vec![0u8; PAGE_SIZE];
        fill_page(PATTERN_SEED, 0, &mut a);
        fill_page(PATTERN_SEED, 0, &mut b);
        fill_page(PATTERN_SEED, 1, &mut c);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, vec![0u8; PAGE_SIZE]);
    }

    #[test]
    fn bench_script_uses_guest_syscall_numbers() {
        let arm = hostfs_bench_script(false);
        assert!(arm.contains("syscall(222,"));
        assert!(arm.contains("syscall(227,"));
        let x86 = hostfs_bench_script(true);
        assert!(x86.contains("syscall(9,"));
        assert!(x86.contains("syscall(26,"));
        assert!(!x86.contains("syscall(222,"));
        assert!(!x86.contains("syscall(227,"));
        assert!(x86.contains("# x86_64: msync = 26, MS_SYNC = 4."));
    }

    #[test]
    fn mailbox_line_parsing() {
        let ready = parse_mail_line("ready 0 0\n").unwrap();
        assert_eq!(ready.tag, "ready");
        assert_eq!((ready.round, ready.seq), (0, 0));
        assert!(ready.rest.is_empty());

        let done = parse_mail_line("done 1 42 ok 3 12.5 30.0 90.0 123.4").unwrap();
        assert_eq!(done.tag, "done");
        assert_eq!((done.round, done.seq), (1, 42));
        assert_eq!(
            done.rest,
            vec!["ok", "3", "12.5", "30.0", "90.0", "123.4"]
        );

        assert!(parse_mail_line("").is_none());
        assert!(parse_mail_line("ready 0").is_none());
        assert!(parse_mail_line("ready x 0").is_none());
        assert!(parse_mail_line("nope 0 0").is_none());
        assert!(parse_mail_line("done 0 0").is_some());
    }

    #[test]
    fn percentile_interpolates() {
        assert_eq!(percentile(&[], 50.0), 0.0);
        assert_eq!(percentile(&[7.0], 99.0), 7.0);
        assert_eq!(percentile(&[1.0, 2.0, 3.0, 4.0], 50.0), 2.5);
        let v: Vec<f64> = (1..=100).map(|x| x as f64).collect();
        assert!((percentile(&v, 99.0) - 99.01).abs() < 1e-9);
    }

    #[test]
    fn one_way_latency_halves_rtt() {
        let (p50, p99) = one_way_ms(&[4000.0, 2000.0]);
        // p50 RTT 3000 us -> 1.5 ms one-way; p99 RTT 3980 us -> 1.99 ms.
        assert!((p50 - 1.5).abs() < 1e-9, "{p50}");
        assert!((p99 - 1.99).abs() < 1e-9, "{p99}");
        assert_eq!(one_way_ms(&[]), (0.0, 0.0));
    }

    #[test]
    fn throughput_aggregation() {
        // 64 MiB written+verified in 1000 ms -> 64 MB/s.
        let t = throughput_mbps(64 * 1024 * 1024, 400.0, 600.0);
        assert!((t - 64.0).abs() < 1e-9, "{t}");
        assert_eq!(throughput_mbps(1024, 0.0, 0.0), 0.0);
    }

    #[test]
    fn baseline_converts_bytes_per_sec_to_mibps() {
        assert_eq!(baseline_mibps(0.0), 0.0);
        assert!((baseline_mibps(1024.0 * 1024.0) - 1.0).abs() < 1e-12);
        // dd prints decimal units: 361 MB/s is 361e6 bytes/s -> 344.276 MiB/s.
        let m = baseline_mibps(361_000_000.0);
        assert!((m - 344.276_428_2).abs() < 1e-6, "{m}");
    }

    #[test]
    fn verdict_matrix() {
        let pass = compute_verdict(true, 0, false, false, true, true, Some(10.0), Some(300.0));
        assert_eq!((pass.verdict, pass.tier), ("pass", "gpu"));
        let demo = compute_verdict(true, 0, false, false, true, true, Some(10.0), Some(100.0));
        assert_eq!((demo.verdict, demo.tier), ("pass", "demo"));
        // Boundary values: exactly 200 MB/s is the GPU tier, 50 is demo.
        assert_eq!(
            compute_verdict(true, 0, false, false, true, true, Some(50.0), Some(200.0)).tier,
            "gpu"
        );
        assert_eq!(
            compute_verdict(true, 0, false, false, true, true, Some(50.0), Some(50.0)).tier,
            "demo"
        );
        // Slow throughput fails.
        assert_eq!(
            compute_verdict(true, 0, false, false, true, true, Some(10.0), Some(49.9)).verdict,
            "fail"
        );
        // Coherence gate: p99 over 50 ms fails even with fast throughput.
        assert_eq!(
            compute_verdict(true, 0, false, false, true, true, Some(50.1), Some(500.0)).verdict,
            "fail"
        );
        // Missing latency samples fail.
        assert_eq!(
            compute_verdict(true, 0, false, false, true, true, None, Some(500.0)).verdict,
            "fail"
        );
        // Correctness wins over everything.
        assert_eq!(
            compute_verdict(true, 1, false, false, true, true, Some(1.0), Some(500.0)).verdict,
            "fail"
        );
        assert_eq!(
            compute_verdict(true, 0, true, false, true, true, Some(1.0), Some(500.0)).verdict,
            "fail"
        );
        // A ping-pong timeout is a failure, never inconclusive or pass.
        let timed_out = compute_verdict(true, 0, false, true, false, false, Some(1.0), Some(500.0));
        assert_eq!((timed_out.verdict, timed_out.tier), ("fail", "fail"));
        // Incoherent in either direction fails the GPU gate.
        assert_eq!(
            compute_verdict(true, 0, false, false, false, true, Some(1.0), Some(500.0)).verdict,
            "fail"
        );
        assert_eq!(
            compute_verdict(true, 0, false, false, true, false, Some(1.0), Some(500.0)).verdict,
            "fail"
        );
        // No mmap tier is inconclusive regardless of other values.
        let inc = compute_verdict(false, 0, false, false, false, false, None, None);
        assert_eq!((inc.verdict, inc.tier), ("inconclusive", "none"));
    }

    fn sample_report() -> Report {
        Report {
            name: "demo".to_string(),
            size: 64 * 1024 * 1024,
            pairs: 10,
            mmap: true,
            mismatches: 0,
            sigbus: false,
            timeout: false,
            coherent_host_to_guest: true,
            coherent_guest_to_host: true,
            p50_ms: Some(1.0),
            p99_ms: Some(2.0),
            throughput: Some(100.0),
            host_write_ms: 10.0,
            guest_verify_ms: 20.0,
            baseline: Some(baseline_mibps(361_000_000.0)),
            verdict: compute_verdict(true, 0, false, false, true, true, Some(2.0), Some(100.0)),
            note: None,
        }
    }

    #[test]
    fn report_json_exposes_coherence_timeout_and_mibps() {
        let mut r = sample_report();
        let j = report_json(&r);
        assert!(j.contains("\"baseline_read_mbps\":344.276"), "{j}");
        assert!(j.contains("\"coherent_host_to_guest\":true"), "{j}");
        assert!(j.contains("\"coherent_guest_to_host\":true"), "{j}");
        assert!(j.contains("\"timeout\":false"), "{j}");
        assert!(j.contains("\"verdict\":\"pass\""), "{j}");

        r.coherent_guest_to_host = false;
        r.timeout = true;
        r.baseline = None;
        let j = report_json(&r);
        assert!(j.contains("\"coherent_guest_to_host\":false"), "{j}");
        assert!(j.contains("\"timeout\":true"), "{j}");
        assert!(j.contains("\"baseline_read_mbps\":null"), "{j}");
    }

    #[test]
    fn size_parsing() {
        assert_eq!(parse_size("64M"), Some(64 * 1024 * 1024));
        assert_eq!(parse_size("1G"), Some(1024 * 1024 * 1024));
        assert_eq!(parse_size("512K"), Some(512 * 1024));
        assert_eq!(parse_size("1048576"), Some(1048576));
        assert_eq!(parse_size("2T"), Some(2 * 1024 * 1024 * 1024 * 1024));
        assert_eq!(parse_size(" 8m "), Some(8 * 1024 * 1024));
        assert_eq!(parse_size(""), None);
        assert_eq!(parse_size("M"), None);
        assert_eq!(parse_size("1.5G"), None);
        assert_eq!(parse_size("abc"), None);
        assert_eq!(parse_size("99999999999999999999T"), None);
    }

    #[test]
    fn size_is_capped_and_page_aligned() {
        assert_eq!(normalize_size(64 * 1024 * 1024 + 100), 64 * 1024 * 1024);
        assert_eq!(normalize_size(MAX_SIZE + 1), MAX_SIZE);
        assert_eq!(normalize_size(4097), 4096);
        assert_eq!(normalize_size(0), 0);
    }

    #[test]
    fn mapping_ffi_writes_through_to_the_file() {
        let dir = std::env::temp_dir().join(format!("uml4t-benchhostfs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data.bin");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        file.set_len(2 * PAGE_SIZE as u64).unwrap();
        let mut map = Mapping::map(&file, 2 * PAGE_SIZE).unwrap();
        write_pattern(&mut map, round_seed(0));
        assert!(map.msync(0, 2 * PAGE_SIZE));

        // The pattern reached the file through the MAP_SHARED mapping.
        let data = std::fs::read(&path).unwrap();
        assert_eq!(data.len(), 2 * PAGE_SIZE);
        assert!(page_matches(round_seed(0), 0, &data[..PAGE_SIZE]));
        assert!(page_matches(round_seed(0), 1, &data[PAGE_SIZE..]));

        // A page-1 store is readable back from the mapping.
        let p1 = unsafe { map.ptr.add(PAGE_SIZE) as *mut u64 };
        unsafe { p1.write_volatile(0x1234_5678_9abc_def0) };
        assert!(map.msync(PAGE_SIZE, 8));
        let ack = unsafe { (map.ptr.add(PAGE_SIZE) as *const u64).read_volatile() };
        assert_eq!(ack, 0x1234_5678_9abc_def0);
        std::fs::remove_dir_all(&dir).ok();
    }
}
