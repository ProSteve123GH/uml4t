//! Entry point, command dispatch and command implementations.

mod arch;
mod bench_hostfs;
mod cli;
mod config;
mod deb;
mod display;
mod download;
mod ext4;
mod guest_files;
mod gpu;
mod presenter;
mod probe;
mod runtime;
mod sha256;
mod sshclient;
mod store;
mod targz;
mod util;
mod vhost_gpu;
mod vk;
mod x11;

use std::ffi::c_int;
use std::io::{IsTerminal, Read, Seek, SeekFrom, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use crate::config as cfg;
use crate::config::{Config, ForwardRule};
use crate::download::FetchPolicy;
use crate::store::Store;

extern "C" {
    fn getpagesize() -> c_int;
    fn signal(sig: c_int, handler: usize) -> usize;
    fn _exit(code: c_int) -> !;
}

extern "C" fn on_sigint(_: c_int) {
    unsafe { _exit(0) }
}

const UML4T_VERSION: &str = "2.2.2";

type CmdResult = Result<i32, String>;

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------
fn usage() {
    cli::print_usage();
}

/// Missing-argument error: what the subcommand needs plus its usage line,
/// e.g. "network forward rm needs a host port\nUsage: uml4t network forward rm <name> HOST_PORT".
fn missing(a: &[String], what: &str) -> String {
    let shown = a[1].replace('-', " ");
    let usage = cli::usage_line(&a[1]);
    if usage.is_empty() {
        format!("{shown} needs {what}")
    } else {
        format!("{shown} needs {what}\n{usage}")
    }
}

fn kv(key: &str, value: &str) {
    util::kv(key, value, 14);
}

/// Report a mutating command that was suppressed by global --dry-run.
fn dry_run_skip(action: &str) -> bool {
    if !cli::dry_run() {
        return false;
    }
    util::info(&format!("Dry-run: would {action}"));
    true
}

/// C atoi/atol: optional sign plus leading digits, 0 when there are none.
fn c_atoi(s: &str) -> i64 {
    let t = s.trim_start();
    let b = t.as_bytes();
    let mut i = 0usize;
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
    v.wrapping_mul(sign)
}

fn atoi(s: &str) -> i32 {
    c_atoi(s) as i32
}

fn atol(s: &str) -> i64 {
    c_atoi(s)
}

fn parse_size_bytes(s: &str) -> u64 {
    if s.is_empty() {
        return 0;
    }
    let canonical = cfg::canonical_size(s, "");
    let mut digits = canonical.clone();
    let mut mult: u64 = 1;
    if let Some(last) = canonical.chars().last() {
        if !last.is_ascii_digit() {
            digits.pop();
            match last.to_ascii_uppercase() {
                'K' => mult = 1024,
                'M' => mult = 1024 * 1024,
                'G' => mult = 1024 * 1024 * 1024,
                'T' => mult = 1024 * 1024 * 1024 * 1024,
                _ => return 0,
            }
        }
    }
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return 0;
    }
    match digits.parse::<u64>() {
        Ok(n) => n * mult,
        Err(_) => 0, // strtoull sets errno on overflow and the C++ returns 0
    }
}

fn archive_stamp() -> String {
    // C++: strftime("%Y%m%d-%H%M%S") on localtime. now_iso is the same civil
    // time already formatted, so re-shape it instead of another localtime FFI.
    let iso = util::now_iso();
    let digits: String = iso.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() < 14 {
        return iso;
    }
    format!("{}-{}", &digits[..8], &digits[8..14])
}

fn version() {
    if cli::json() {
        println!(
            "{{\"version\":\"{}\",\"kernel\":\"{} 7.2.0-rc4\",\"arch\":\"{}\",\"base\":\"Ubuntu 26.04.1 LTS\",\"network\":\"gvproxy BESS + Dropbear sshd\"}}",
            UML4T_VERSION,
            arch::KERNEL_ASSET,
            arch::NAME
        );
        return;
    }
    println!("uml4t {} ({})", UML4T_VERSION, arch::NAME);
    println!(
        "  kernel: {} 7.2.0-rc4 ({} CI build)",
        arch::KERNEL_ASSET,
        if arch::X86_64 {
            "mainline x86_64 UML"
        } else {
            "downstream arm64 UML port"
        }
    );
    println!("  base:   Ubuntu 26.04.1 LTS ({})", arch::NAME);
    println!("  net:    gvproxy BESS userspace stack + Dropbear sshd");
}

fn require_instance(store: &Store, name: &str) -> Result<(), String> {
    if !store.exists(name) {
        return Err(format!("no such container: {name}"));
    }
    Ok(())
}

fn live_instance(store: &Store, name: &str) -> bool {
    if !runtime::runtime_active(store, name).0 {
        return false;
    }
    if !runtime::runtime_paths(store, name).sock.exists() {
        runtime::cleanup_orphan_runtime(store, name);
        return false;
    }
    true
}

fn ensure_setup(store: &Store) -> Result<(), String> {
    if store.base_ready() {
        return Ok(());
    }
    util::info("No base image yet; running setup");
    store.setup(false, &FetchPolicy::default())
}

fn config_get_value(c: &Config, key: &str) -> Option<String> {
    let v = match key {
        "instance.name" => c.name.clone(),
        "instance.hostname" => c.hostname.clone(),
        "instance.image" => c.image.clone(),
        "instance.created" => c.created.clone(),
        "resources.memory" => c.mem.clone(),
        "resources.cpus" => c.cpus.to_string(),
        "resources.root_disk" => c.disk_size.clone(),
        "resources.data_disk" => c.data_size.clone(),
        "resources.host_share" => c.host_share.clone(),
        "backend.type" => c.backend.clone(),
        "backend.kernel" => c.kernel.clone(),
        "backend.kernel_args" => c.kernel_args.clone(),
        "backend.fast_io" => (if c.fast_io { "1" } else { "0" }).to_string(),
        "backend.io_cache" => c.io_cache_mb.to_string(),
        "network.mode" => (if c.network { "gvproxy" } else { "none" }).to_string(),
        "network.enabled" => (if c.network { "1" } else { "0" }).to_string(),
        "network.ssh_port" => c.ssh_port.to_string(),
        "network.dns" => util::join(&c.dns, ","),
        "boot.autostart" => (if c.autostart { "1" } else { "0" }).to_string(),
        "boot.init" => c.init.clone(),
        "boot.env" => util::join(&c.env, ","),
        "boot.ready_timeout" => c.ready_timeout.to_string(),
        "display.mode" => c.display_mode.clone(),
        "display.size" => c.display_size.clone(),
        "display.x11_display" => c.display_x11.clone(),
        "gpu.mode" => c.gpu_mode.clone(),
        "gpu.port" => c.gpu_port.to_string(),
        "gpu.token" => c.gpu_token.clone(),
        "gpu.autostart" => (if c.gpu_autostart { "1" } else { "0" }).to_string(),
        "x11.enabled" => (if c.x11_enabled { "1" } else { "0" }).to_string(),
        "x11.display" => c.x11_display.to_string(),
        "logging.level" => c.log_level.clone(),
        "logging.file" => c.log_file.clone(),
        "forward.count" => c.forwards.len().to_string(),
        _ => return None,
    };
    Some(v)
}

/// Returns whether a restart is required, or the error text.
fn config_set_value(c: &mut Config, key: &str, value: &str) -> Result<bool, String> {
    let mut restart = false;
    match key {
        "instance.hostname" => c.hostname = util::sanitize_hostname(value),
        "resources.memory" => {
            c.mem = cfg::canonical_size(value, "M");
            restart = true;
        }
        "resources.cpus" => {
            c.cpus = atoi(value);
            restart = true;
        }
        "resources.root_disk" => {
            c.disk_size = cfg::canonical_size(value, "G");
            restart = true;
        }
        "resources.data_disk" => {
            c.data_size = cfg::canonical_size(value, "G");
            restart = true;
        }
        "resources.host_share" => {
            c.host_share = value.to_ascii_lowercase();
            restart = true;
        }
        "backend.type" => {
            c.backend = value.to_string();
            restart = true;
        }
        "backend.kernel" => {
            c.kernel = value.to_string();
            restart = true;
        }
        "backend.kernel_args" => {
            c.kernel_args = value.to_string();
            restart = true;
        }
        "backend.fast_io" => {
            c.fast_io = value == "1" || value == "true" || value == "yes";
            restart = true;
        }
        "backend.io_cache" => {
            c.io_cache_mb = atoi(value) as u32;
            restart = true;
        }
        "network.mode" => {
            if value == "none" || value == "off" {
                c.network = false;
            } else if value == "gvproxy" {
                c.network = true;
            } else {
                return Err("network.mode must be gvproxy or none".to_string());
            }
            restart = true;
        }
        "network.enabled" => {
            c.network = value == "1" || value == "true" || value == "yes";
            restart = true;
        }
        "network.ssh_port" => {
            c.ssh_port = atoi(value);
            restart = true;
        }
        "network.dns" => {
            c.dns = util::split(value, ',');
            restart = true;
        }
        "boot.autostart" => c.autostart = value == "1" || value == "true" || value == "yes",
        "boot.init" => {
            c.init = value.to_string();
            restart = true;
        }
        "boot.env" => c.env = util::split(value, ','),
        "boot.ready_timeout" => c.ready_timeout = atoi(value),
        "display.mode" => {
            let v = value.to_ascii_lowercase();
            if v != "off" && v != "gpu" && v != "thin" {
                return Err("display.mode must be off, gpu or thin".to_string());
            }
            c.display_mode = v;
            restart = true;
        }
        "display.size" => {
            c.display_size = value.to_string();
            restart = true;
        }
        "display.x11_display" => {
            c.display_x11 = value.to_string();
            restart = true;
        }
        "gpu.mode" => {
            let v = value.to_ascii_lowercase();
            if v != "off" && v != "vulkan" {
                return Err("gpu.mode must be off or vulkan".to_string());
            }
            c.gpu_mode = v;
            restart = true;
        }
        "gpu.port" => {
            c.gpu_port = atoi(value);
            restart = true;
        }
        "gpu.token" => {
            c.gpu_token = value.to_string();
            restart = true;
        }
        "gpu.autostart" => {
            c.gpu_autostart = value == "1" || value == "true" || value == "yes";
            restart = true;
        }
        "x11.enabled" => {
            c.x11_enabled = value == "1" || value == "true" || value == "yes";
            restart = true;
        }
        "x11.display" => {
            c.x11_display = atoi(value);
            restart = true;
        }
        "logging.level" => c.log_level = value.to_string(),
        "logging.file" => c.log_file = value.to_string(),
        _ => return Err(format!("unknown key: {key}")),
    }
    let errors = cfg::validate(c);
    if let Some(first) = errors.first() {
        return Err(first.clone());
    }
    Ok(restart)
}

fn config_restart_hint(name: &str, restart: bool) {
    if restart {
        util::info(&format!("Restart required: uml4t instance restart {name}"));
    }
}

fn read_line_stdin() -> Option<String> {
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line),
    }
}

fn config_interactive_edit(c: &mut Config) -> i32 {
    const FIELDS: [&str; 13] = [
        "instance.hostname",
        "resources.memory",
        "resources.cpus",
        "resources.root_disk",
        "resources.data_disk",
        "backend.fast_io",
        "backend.io_cache",
        "network.enabled",
        "network.ssh_port",
        "network.dns",
        "boot.autostart",
        "boot.ready_timeout",
        "logging.level",
    ];
    loop {
        println!("Config · {}", c.name);
        for (i, f) in FIELDS.iter().enumerate() {
            let value = config_get_value(c, f).unwrap_or_default();
            println!("  {:2}. {:<24} {}", i + 1, f, value);
        }
        println!("  q. save and quit");
        print!("choice> ");
        let _ = std::io::stdout().flush();
        let line = match read_line_stdin() {
            None => return 0,
            Some(l) => l,
        };
        let line = util::trim(&line);
        if line == "q" || line == "Q" {
            return 0;
        }
        let idx = atoi(&line);
        if idx <= 0 || idx > 13 {
            util::fail("Choose 1-13 or q");
            continue;
        }
        print!("new value> ");
        let _ = std::io::stdout().flush();
        let line = match read_line_stdin() {
            None => return 0,
            Some(l) => l,
        };
        let line = util::trim(&line);
        if line.is_empty() {
            continue;
        }
        match config_set_value(c, FIELDS[(idx - 1) as usize], &line) {
            Err(err) => util::fail(&err),
            Ok(restart) => config_restart_hint(&c.name, restart),
        }
    }
}

fn cmd_config(store: &Store, a: &[String]) -> CmdResult {
    if a.len() < 3 {
        return Err(missing(a, "a container name"));
    }
    let canonical = &a[1];
    let sub = &canonical["config-".len()..];
    let name = &a[2];
    require_instance(store, name)?;
    let mut c = store.load(name)?;
    let path = store.instance_dir(name).join("config");

    if sub == "show" {
        if cli::json() {
            println!("{}", cfg::to_json(&c));
        } else {
            print!("{}", cfg::serialize(&c));
        }
        return Ok(0);
    }
    if sub == "get" {
        if a.len() < 4 {
            return Err(missing(a, "a key"));
        }
        match config_get_value(&c, &a[3]) {
            Some(value) => {
                println!("{value}");
                return Ok(0);
            }
            None => {
                util::fail(&format!("Unknown key: {}", a[3]));
                return Ok(1);
            }
        }
    }
    if sub == "set" {
        if a.len() < 5 {
            return Err(missing(a, "a key and a value"));
        }
        let restart = match config_set_value(&mut c, &a[3], &a[4]) {
            Ok(r) => r,
            Err(err) => {
                util::fail(&err);
                return Ok(1);
            }
        };
        if dry_run_skip(&format!("set {} for {}", a[3], name)) {
            return Ok(0);
        }
        if let Err(err) = cfg::save(&path, &c) {
            util::fail(&err);
            return Ok(1);
        }
        util::ok(&format!("Set {}", a[3]));
        config_restart_hint(name, restart);
        return Ok(0);
    }
    if sub == "reset" {
        if dry_run_skip(&format!("reset configuration of {name}")) {
            return Ok(0);
        }
        let mut fresh = Config::default();
        fresh.name = c.name.clone();
        fresh.hostname = c.hostname.clone();
        fresh.created = c.created.clone();
        if let Err(err) = cfg::save(&path, &fresh) {
            util::fail(&err);
            return Ok(1);
        }
        util::ok("Config reset to defaults");
        return Ok(0);
    }
    if sub == "validate" {
        let errors = cfg::validate(&c);
        if errors.is_empty() {
            util::ok("Configuration valid");
            return Ok(0);
        }
        for e in &errors {
            util::fail(e);
        }
        return Ok(1);
    }
    if sub == "migrate" {
        let loaded = cfg::load(&path)?;
        if !loaded.migrated && loaded.schema_version >= 2 {
            util::ok("Configuration already v2");
            return Ok(0);
        }
        if dry_run_skip(&format!("migrate configuration of {name}")) {
            return Ok(0);
        }
        if let Err(err) = cfg::save(&path, &loaded) {
            util::fail(&err);
            return Ok(1);
        }
        util::ok("Migrated to v2");
        return Ok(0);
    }
    if sub == "edit" {
        if dry_run_skip(&format!("edit configuration of {name}")) {
            return Ok(0);
        }
        let force_interactive = a.len() >= 4 && a[3] == "--interactive";
        let mut editor = util::getenv_or("VISUAL", "");
        if editor.is_empty() {
            editor = util::getenv_or("EDITOR", "");
        }
        if force_interactive || editor.is_empty() || !std::io::stdin().is_terminal() {
            let rc = config_interactive_edit(&mut c);
            if let Err(err) = cfg::save(&path, &c) {
                util::fail(&err);
                return Ok(1);
            }
            util::ok("Configuration updated");
            return Ok(rc);
        }
        let tmp = PathBuf::from(format!("{}.edit.{}", path.display(), std::process::id()));
        if !util::write_file(&tmp, cfg::serialize(&c).as_bytes(), 0o600) {
            util::fail("Cannot create editor temp file");
            return Ok(1);
        }
        let mut cmd: Vec<String> = util::split(&editor, ' ')
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect();
        cmd.push(tmp.to_string_lossy().into_owned());
        let rc = util::run_inherit(&cmd);
        if rc != 0 {
            let _ = std::fs::remove_file(&tmp);
            util::fail(&format!("Editor exited with status {rc}"));
            return Ok(1);
        }
        let edited = cfg::load(&tmp)?;
        let errors = cfg::validate(&edited);
        if !errors.is_empty() {
            util::fail(&errors[0]);
            let _ = std::fs::remove_file(&tmp);
            return Ok(1);
        }
        if let Err(err) = cfg::save(&path, &edited) {
            util::fail(&err);
            let _ = std::fs::remove_file(&tmp);
            return Ok(1);
        }
        let _ = std::fs::remove_file(&tmp);
        util::ok("Configuration updated");
        return Ok(0);
    }
    util::fail(&format!("Unknown config subcommand: {sub}"));
    Ok(2)
}

// ---------------------------------------------------------------------------
// repair
// ---------------------------------------------------------------------------
fn cmd_repair(store: &Store, a: &[String]) -> CmdResult {
    if a.len() < 3 {
        return Err(missing(a, "a container name"));
    }
    let name = &a[2];
    require_instance(store, name)?;
    if live_instance(store, name) {
        return Err(format!("{name} is running; stop it before repair"));
    }

    let (mut do_init, mut do_resolv, mut do_fsck, mut do_systemd, mut do_all) =
        (false, false, false, false, false);
    for x in &a[3..] {
        match x.as_str() {
            "--init" => do_init = true,
            "--resolv" => do_resolv = true,
            "--fsck" => do_fsck = true,
            "--systemd" => do_systemd = true,
            "--all" => do_all = true,
            _ => return Err(format!("unknown repair option: {x}")),
        }
    }
    if !do_init && !do_resolv && !do_fsck && !do_systemd && !do_all {
        do_all = true;
    }
    if do_all {
        do_init = true;
        do_resolv = true;
        do_fsck = true;
    }

    if cli::dry_run() {
        util::info(&format!(
            "[dry-run] would repair {name} (init={}, resolv={}, fsck={}, systemd={})",
            if do_init { "yes" } else { "no" },
            if do_resolv { "yes" } else { "no" },
            if do_fsck { "yes" } else { "no" },
            if do_systemd { "yes" } else { "no" }
        ));
        return Ok(0);
    }

    let _ = store.load(name)?;
    let img = store.rootfs_image(name);
    util::banner(&format!("repair · {name}"));
    if do_fsck {
        match ext4::check_image(&img, true) {
            Ok(findings) => {
                for f in &findings {
                    util::info(f);
                }
                if findings.is_empty() {
                    util::ok("ext4 filesystem check complete");
                } else {
                    util::ok(&format!(
                        "ext4 filesystem repaired ({} issue(s))",
                        findings.len()
                    ));
                }
            }
            Err(err) => util::warn(&format!("Cannot check ext4 filesystem: {err}")),
        }
    }
    if do_init {
        if let Err(err) = ext4::write_file(
            &img,
            "/init",
            crate::store::guest_init_script().as_bytes(),
            0o755,
        ) {
            util::fail(&format!("Cannot repair /init: {err}"));
            return Ok(1);
        }
        let r = ext4::write_file(
            &img,
            "/usr/local/sbin/poweroff",
            crate::store::guest_script(guest_files::POWEROFF_SCRIPT).as_bytes(),
            0o755,
        )
        .and_then(|_| {
            ext4::write_file(
                &img,
                "/usr/local/sbin/reboot",
                crate::store::guest_script(guest_files::REBOOT_SCRIPT).as_bytes(),
                0o755,
            )
        })
        .and_then(|_| {
            ext4::write_file(
                &img,
                "/usr/local/sbin/u4t-init",
                guest_files::SHARE_INIT_SCRIPT.as_bytes(),
                0o755,
            )
        })
        .and_then(|_| {
            ext4::write_file(&img, "/root/.bashrc", guest_files::BASHRC_SCRIPT.as_bytes(), 0o644)
        });
        if let Err(err) = r {
            util::fail(&format!("Cannot repair guest helper scripts: {err}"));
            return Ok(1);
        }
        // Guest Vulkan shim sources and the boot-time installer helper.
        for (rel, body, mode) in gpu::guest_files(arch::X86_64) {
            let path = format!("/{rel}");
            if let Err(err) = ext4::write_file(&img, &path, body.as_bytes(), mode) {
                util::fail(&format!("Cannot repair {path}: {err}"));
                return Ok(1);
            }
        }
        util::ok("Guest init and helpers restored");
    }
    if do_resolv {
        if let Err(err) = ext4::write_file(&img, "/etc/resolv.conf", b"", 0o644) {
            util::fail(&format!("Cannot repair /etc/resolv.conf: {err}"));
            return Ok(1);
        }
        util::ok("Resolv.conf replaced with a regular file");
    }
    if do_systemd {
        let files: [(&str, &str, u32); 4] = [
            ("/usr/local/sbin/u4t-net", guest_files::NET_SCRIPT, 0o755),
            ("/etc/systemd/system/u4t-net.service", guest_files::NET_UNIT, 0o644),
            (
                "/etc/systemd/system/u4t-dropbear.service",
                guest_files::DROPBEAR_UNIT,
                0o644,
            ),
            (
                "/etc/systemd/system/u4t-docker.service",
                guest_files::DOCKER_UNIT,
                0o644,
            ),
        ];
        for (path, body, mode) in files {
            if let Err(err) = ext4::write_file(&img, path, body.as_bytes(), mode) {
                util::fail(&format!("Cannot repair {path}: {err}"));
                return Ok(1);
            }
        }
        let links: [(&str, &str); 4] = [
            (
                "/etc/systemd/system/multi-user.target.wants/getty@tty0.service",
                "/usr/lib/systemd/system/getty@.service",
            ),
            (
                "/etc/systemd/system/multi-user.target.wants/u4t-net.service",
                "../u4t-net.service",
            ),
            (
                "/etc/systemd/system/multi-user.target.wants/u4t-dropbear.service",
                "../u4t-dropbear.service",
            ),
            (
                "/etc/systemd/system/multi-user.target.wants/u4t-docker.service",
                "../u4t-docker.service",
            ),
        ];
        for (link, target) in links {
            if let Err(err) = ext4::symlink(&img, link, target) {
                util::fail(&format!("Cannot repair {link}: {err}"));
                return Ok(1);
            }
        }
        util::ok("systemd units and tty0 getty restored");
    }
    util::info(&format!("Start with: uml4t start {name}"));
    Ok(0)
}

// ---------------------------------------------------------------------------
// stats
// ---------------------------------------------------------------------------
#[allow(dead_code)] // mirrors the C++ ProcStat fields
#[derive(Default)]
struct ProcStat {
    utime: i64,
    stime: i64,
    rss_pages: i64,
    starttime: i64,
}

fn read_proc_stat(pid: i32, out: &mut ProcStat) -> bool {
    let mut found = false;
    let data = util::read_file(
        Path::new(&format!("/proc/{pid}/stat")),
        Some(&mut found),
    );
    if !found {
        return false;
    }
    let close = match data.rfind(')') {
        Some(i) => i,
        None => return false,
    };
    let f = util::split(&util::trim(&data[close + 1..]), ' ');
    // After comm: state(3) ppid(4) ... utime(14) stime(15) ... starttime(22) ... rss(24)
    let num = |n: usize| -> i64 {
        let idx = n - 3;
        if idx < f.len() {
            atol(&f[idx])
        } else {
            0
        }
    };
    out.utime = num(14);
    out.stime = num(15);
    out.starttime = num(22);
    out.rss_pages = num(24);
    true
}

fn cmd_stats(store: &Store, a: &[String]) -> CmdResult {
    if a.len() < 3 {
        return Err(missing(a, "a container name"));
    }
    let c = store.load(&a[2])?;
    let (live, sup, guest) = runtime::runtime_active(store, &c.name);
    let sup = sup.unwrap_or(-1);
    let guest = guest.unwrap_or(-1);
    let mut ps = ProcStat::default();
    if sup > 0 {
        read_proc_stat(sup, &mut ps);
    }
    let page = unsafe { getpagesize() };
    let page = if page > 0 { page as i64 } else { 4096 };
    let rss_kb = ps.rss_pages * page / 1024;
    let root_used = disk_usage(&store.rootfs_image(&c.name));
    let data_used = if c.data_size != "0" {
        disk_usage(&store.data_image(&c.name))
    } else {
        0
    };

    if cli::json() {
        println!(
            "{{\"name\":\"{}\",\"state\":\"{}\",\"cpus\":{},\"memory\":\"{}\",\"supervisor\":{},\"guest\":{},\"rss_kb\":{},\"root_used\":{},\"data_used\":{},\"ssh_port\":{}}}",
            c.name,
            if live { "running" } else { "stopped" },
            c.cpus,
            c.mem,
            sup,
            guest,
            rss_kb,
            root_used,
            data_used,
            c.ssh_port
        );
        return Ok(0);
    }
    util::banner(&format!("stats · {}", c.name));
    kv("state", if live { "running" } else { "stopped" });
    kv("supervisor", &if sup > 0 { sup.to_string() } else { "-".to_string() });
    kv("guest", &if guest > 0 { guest.to_string() } else { "-".to_string() });
    kv("memory", &c.mem);
    kv("cpus", &c.cpus.to_string());
    if live {
        kv("host RSS", &format!("{rss_kb} KiB"));
    }
    kv(
        "root disk",
        &format!("{} ({} on disk)", c.disk_size, util::human_size(root_used)),
    );
    if c.data_size != "0" {
        kv(
            "data disk",
            &format!("{} ({} on disk)", c.data_size, util::human_size(data_used)),
        );
    }
    if c.network {
        kv("ssh", &format!("127.0.0.1:{}", c.ssh_port));
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// network
// ---------------------------------------------------------------------------
/// Protocol shown by `network forward list`: http is a label for TCP, so its
/// effective transport is spelled out.
fn forward_proto_label(r: &ForwardRule) -> String {
    let proto = r.proto.to_ascii_lowercase();
    if proto != r.transport() {
        format!("{proto} over {}", r.transport())
    } else {
        proto
    }
}

/// Section name for a newly added forward. Names are the `[forward.<name>]`
/// suffix, so they must be unique: reusing `f{len+1}` after a removal can
/// collide with an existing section and make a rule vanish on reload. Use
/// 1 + the highest numeric suffix in use, which is always free.
fn next_forward_name(forwards: &[ForwardRule]) -> String {
    let max = forwards
        .iter()
        .filter_map(|r| r.name.strip_prefix('f'))
        .filter_map(|n| n.parse::<u64>().ok())
        .max()
        .unwrap_or(0);
    format!("f{}", max + 1)
}

/// Parse the `network forward add` arguments after the instance name:
/// `HOST_PORT:GUEST_PORT` or `--host-port/--guest-port/--host` flags, plus
/// `--proto tcp|udp|http` (also `--proto=<value>`). The proto is normalized to
/// lower case; http is kept as a label and forwarded over TCP.
fn parse_forward_add(opts: &[String]) -> Result<ForwardRule, String> {
    let mut r = ForwardRule::default();
    let mut have_ports = false;
    let mut i = 0usize;
    while i < opts.len() {
        let arg = &opts[i];
        if arg == "--host-port" || arg == "--guest-port" || arg == "--host" || arg == "--proto" {
            if i + 1 >= opts.len() {
                return Err(format!("{arg} needs a value"));
            }
            let value = &opts[i + 1];
            match arg.as_str() {
                "--host-port" => r.host_port = atoi(value),
                "--guest-port" => r.guest_port = atoi(value),
                "--host" => r.host = value.clone(),
                _ => r.proto = value.clone(),
            }
            i += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--proto=") {
            r.proto = value.to_string();
        } else if let Some(value) = arg.strip_prefix("--host-port=") {
            r.host_port = atoi(value);
        } else if let Some(value) = arg.strip_prefix("--guest-port=") {
            r.guest_port = atoi(value);
        } else if let Some(value) = arg.strip_prefix("--host=") {
            r.host = value.to_string();
        } else if !have_ports && arg.contains(':') {
            let parts = util::split(arg, ':');
            if parts.len() != 2 {
                return Err("Use HOST_PORT:GUEST_PORT".to_string());
            }
            r.host_port = atoi(&parts[0]);
            r.guest_port = atoi(&parts[1]);
            have_ports = true;
        }
        i += 1;
    }
    r.proto = r.proto.to_ascii_lowercase();
    if r.proto != "tcp" && r.proto != "udp" && r.proto != "http" {
        return Err(format!("Unknown proto '{}' (use tcp, udp or http)", r.proto));
    }
    Ok(r)
}

fn cmd_network(store: &Store, a: &[String]) -> CmdResult {
    if a.len() < 3 {
        return Err(missing(a, "a container name"));
    }
    let canonical = &a[1];
    let sub = &canonical["network-".len()..];
    let name = &a[2];
    require_instance(store, name)?;
    let mut c = store.load(name)?;
    let path = store.instance_dir(name).join("config");

    if sub == "inspect" {
        util::banner(&format!("network · {}", c.name));
        kv(
            "backend",
            if c.network {
                "gvproxy (BESS / NAT / DHCP)"
            } else {
                "disabled"
            },
        );
        if !c.network {
            return Ok(0);
        }
        kv("guest", "192.168.127.2");
        kv("gateway", "192.168.127.1");
        kv("dns", &util::join(&c.dns, ","));
        kv("ssh", &format!("127.0.0.1:{} -> guest :22", c.ssh_port));
        util::rule("forwards");
        if c.forwards.is_empty() {
            util::info("None");
        } else {
            for r in &c.forwards {
                println!(
                    "  {}:{} -> 192.168.127.2:{} ({})",
                    r.host, r.host_port, r.guest_port, r.proto
                );
            }
        }
        return Ok(0);
    }

    if sub == "dns" {
        if a.len() < 4 {
            return Err(missing(a, "at least one server"));
        }
        c.dns = a[3..].to_vec();
        if dry_run_skip(&format!("update dns of {name}")) {
            return Ok(0);
        }
        if let Err(err) = cfg::save(&path, &c) {
            util::fail(&err);
            return Ok(1);
        }
        util::ok("DNS updated");
        util::info(&format!("Restart required: uml4t instance restart {name}"));
        return Ok(0);
    }

    if sub == "forward-add" {
        if a.len() < 4 {
            return Err(missing(a, "a host port and a guest port"));
        }
        let mut r = match parse_forward_add(&a[3..]) {
            Ok(r) => r,
            Err(e) => {
                util::fail(&e);
                eprintln!("{}", cli::usage_line("network-forward-add"));
                return Ok(1);
            }
        };
        if r.host_port < 1024 || r.host_port > 65535 {
            util::fail("Host port must be 1024-65535 (unprivileged only)");
            return Ok(1);
        }
        if r.guest_port < 1 || r.guest_port > 65535 {
            util::fail("Guest port must be 1-65535");
            return Ok(1);
        }
        for existing in &c.forwards {
            if existing.host == r.host
                && existing.host_port == r.host_port
                && existing.transport() == r.transport()
            {
                util::fail(&format!(
                    "Host port already forwarded over {}: {}",
                    r.transport(),
                    r.host_port
                ));
                return Ok(1);
            }
        }
        if dry_run_skip(&format!(
            "add forward {} -> guest :{} for {}",
            r.host_port, r.guest_port, name
        )) {
            return Ok(0);
        }
        r.name = next_forward_name(&c.forwards);
        c.forwards.push(r.clone());
        if let Err(err) = cfg::save(&path, &c) {
            util::fail(&err);
            return Ok(1);
        }
        util::ok(&format!(
            "Forward added: {}:{} -> guest :{} ({})",
            r.host, r.host_port, r.guest_port, r.proto
        ));
        util::info(&format!("Restart required: uml4t instance restart {name}"));
        return Ok(0);
    }

    if sub == "forward-list" {
        if c.forwards.is_empty() {
            util::info("No forwards");
            return Ok(0);
        }
        for r in &c.forwards {
            println!(
                "  {}:{} -> 192.168.127.2:{} ({})",
                r.host,
                r.host_port,
                r.guest_port,
                forward_proto_label(r)
            );
        }
        return Ok(0);
    }

    if sub == "forward-rm" {
        if a.len() < 4 {
            return Err(missing(a, "a host port"));
        }
        let port = atoi(&a[3]);
        let before = c.forwards.len();
        c.forwards.retain(|r| r.host_port != port);
        if c.forwards.len() == before {
            util::fail(&format!("No forward on host port {port}"));
            return Ok(1);
        }
        if dry_run_skip(&format!("remove forward {port} from {name}")) {
            return Ok(0);
        }
        if let Err(err) = cfg::save(&path, &c) {
            util::fail(&err);
            return Ok(1);
        }
        util::ok(&format!("Forward removed: {port}"));
        util::info(&format!("Restart required: uml4t instance restart {name}"));
        return Ok(0);
    }

    util::fail(&format!("Unknown network subcommand: {sub}"));
    Ok(2)
}

// ---------------------------------------------------------------------------
// disk usage helpers
// ---------------------------------------------------------------------------
fn file_blocks(p: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(p) {
        Ok(m) => m.blocks() * 512,
        Err(_) => 0,
    }
}

fn disk_usage(p: &Path) -> u64 {
    if !p.is_dir() {
        return file_blocks(p);
    }
    let mut total = 0u64;
    let mut stack = vec![p.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            Err(_) => break,
        };
        for entry in rd {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => break,
            };
            let path = entry.path();
            let is_real_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_real_dir {
                stack.push(path);
            } else if std::fs::metadata(&path).map(|m| m.is_file()).unwrap_or(false) {
                total += file_blocks(&path);
            }
        }
    }
    total
}

fn pad(s: &str, w: usize) -> String {
    util::pad_to(s, w)
}

fn pad_colored(plain: &str, colored: &str, w: usize) -> String {
    if plain.len() >= w {
        return colored.to_string();
    }
    format!("{colored}{}", " ".repeat(w - plain.len()))
}

// ---------------------------------------------------------------------------
// create
// ---------------------------------------------------------------------------
#[derive(Default)]
struct CreateFlags {
    force_wizard: bool,
    no_wizard: bool,
    yes: bool,
    dry_run: bool,
    profile: String,
    gpu: Option<bool>,
    x11: Option<bool>,
}

fn apply_builtin_profile(c: &mut Config, profile: &str) -> Result<(), String> {
    if profile.is_empty() || profile == "custom" {
        return Ok(());
    }
    match profile {
        "default" => {
            c.mem = "512M".to_string();
            c.cpus = 1;
            c.disk_size = "2G".to_string();
        }
        "dev" => {
            c.mem = "1G".to_string();
            c.cpus = 2;
            c.disk_size = "4G".to_string();
        }
        "build" => {
            c.mem = "2G".to_string();
            c.cpus = 4;
            c.disk_size = "8G".to_string();
        }
        "fast-io" => {
            c.mem = "512M".to_string();
            c.cpus = 1;
            c.disk_size = "2G".to_string();
            c.fast_io = true;
        }
        "minimal" => {
            c.mem = "256M".to_string();
            c.cpus = 1;
            c.disk_size = "2G".to_string();
            c.network = false;
        }
        "docker" => {
            c.mem = "1G".to_string();
            c.cpus = 2;
            c.disk_size = "8G".to_string();
        }
        _ => return Err(format!("unknown profile: {profile}")),
    }
    Ok(())
}

fn prompt_value(label: &str, def: &str) -> String {
    print!("{label} [{def}]: ");
    let _ = std::io::stdout().flush();
    let line = match read_line_stdin() {
        None => return def.to_string(),
        Some(l) => l,
    };
    let line = util::trim(&line);
    if line.is_empty() {
        def.to_string()
    } else {
        line
    }
}

fn wizard_ask(c: &mut Config, key: &str, label: &str) -> bool {
    let current = config_get_value(c, key).unwrap_or_default();
    let value = prompt_value(label, &current);
    match config_set_value(c, key, &value) {
        Ok(_restart) => true,
        Err(err) => {
            util::fail(&err);
            false
        }
    }
}

/// Yes/no wizard question, default No.
fn wizard_yes(label: &str) -> bool {
    let v = prompt_value(label, "n");
    matches!(v.as_str(), "y" | "Y" | "yes" | "YES" | "Yes" | "1")
}

fn run_create_wizard(c: &mut Config, flags: &CreateFlags) -> Result<bool, String> {
    println!("Create wizard · {}", c.name);
    let profile = prompt_value(
        "profile (default/dev/build/fast-io/minimal/docker/custom)",
        if flags.profile.is_empty() {
            "default"
        } else {
            &flags.profile
        },
    );
    apply_builtin_profile(c, &profile)?;

    if !wizard_ask(c, "resources.memory", "memory") {
        return Ok(false);
    }
    if !wizard_ask(c, "resources.cpus", "cpus") {
        return Ok(false);
    }
    if !wizard_ask(
        c,
        "resources.root_disk",
        "root disk (e.g. 4G or bare 4 = GiB)",
    ) {
        return Ok(false);
    }
    if !wizard_ask(
        c,
        "resources.data_disk",
        "data disk (0 = none; bare number = GiB)",
    ) {
        return Ok(false);
    }
    println!("\n  init: 1 = current UML4T /init, 2 = systemd (/sbin/init)");
    let init_choice = prompt_value("init (1/2, default 1)", "1");
    c.init = if init_choice == "2" {
        "/sbin/init".to_string()
    } else {
        "/init".to_string()
    };
    if !wizard_ask(c, "instance.hostname", "hostname") {
        return Ok(false);
    }
    if !wizard_ask(c, "network.enabled", "network (1/0)") {
        return Ok(false);
    }
    if c.network && !wizard_ask(c, "network.ssh_port", "ssh port (0 = auto)") {
        return Ok(false);
    }
    if !wizard_ask(c, "backend.fast_io", "fast I/O (1/0)") {
        return Ok(false);
    }
    if flags.gpu.is_none() && wizard_yes("Enable guest Vulkan (alpha)?") {
        c.gpu_mode = "vulkan".to_string();
    }
    if flags.x11.is_none() && wizard_yes("Auto-start the X11 bridge?") {
        c.x11_enabled = true;
    }

    println!("\nSummary:");
    println!(
        "  memory {} · cpus {} · disk {} · network {} · ssh {} · gpu {} · x11 {} · init {}",
        c.mem,
        c.cpus,
        c.disk_size,
        if c.network { "on" } else { "off" },
        c.ssh_port,
        if cfg::gpu_enabled(c) { "on" } else { "off" },
        if c.x11_enabled { "on" } else { "off" },
        c.init
    );
    let confirm = prompt_value("create now? (y/N)", "n");
    if confirm != "y" && confirm != "Y" && confirm != "yes" {
        util::info("Create cancelled");
        return Ok(false);
    }
    Ok(true)
}

fn create_has_flags(a: &[String]) -> bool {
    for x in &a[2..] {
        if !x.is_empty() && x.starts_with('-') && x != "--help" && x != "-h" {
            return true;
        }
    }
    false
}

fn need(a: &[String], i: &mut usize, what: &str) -> Result<String, String> {
    if *i + 1 >= a.len() {
        return Err(format!("missing value for {what}"));
    }
    *i += 1;
    Ok(a[*i].clone())
}

fn parse_create(a: &[String]) -> Result<(Config, CreateFlags), String> {
    let mut flags = CreateFlags::default();
    let mut c = Config::default();
    c.hostname = util::detect_hostname();
    let mut i = 2usize;
    while i < a.len() {
        let x = a[i].clone();
        match x.as_str() {
            "-m" | "--mem" => c.mem = cfg::canonical_size(&need(a, &mut i, "--mem")?, "M"),
            "-c" | "--cpus" => c.cpus = atoi(&need(a, &mut i, "--cpus")?),
            "-s" | "--disk" => c.disk_size = cfg::canonical_size(&need(a, &mut i, "--disk")?, "G"),
            "-d" | "--data" => c.data_size = cfg::canonical_size(&need(a, &mut i, "--data")?, "G"),
            "--init" => {
                let v = need(a, &mut i, "--init")?;
                if v == "systemd" || v == "/sbin/init" {
                    c.init = "/sbin/init".to_string();
                } else if v == "current" || v == "/init" {
                    c.init = "/init".to_string();
                } else {
                    return Err("--init must be 'current' or 'systemd'".to_string());
                }
            }
            "-H" | "--hostname" => c.hostname = need(a, &mut i, "--hostname")?,
            "-p" | "--ssh-port" => c.ssh_port = atoi(&need(a, &mut i, "--ssh-port")?),
            "--no-network" => c.network = false,
            "--gpu" => {
                c.gpu_mode = "vulkan".to_string();
                flags.gpu = Some(true);
            }
            "--no-gpu" => {
                c.gpu_mode = "off".to_string();
                flags.gpu = Some(false);
            }
            "--x11" => {
                c.x11_enabled = true;
                flags.x11 = Some(true);
            }
            "--no-x11" => {
                c.x11_enabled = false;
                flags.x11 = Some(false);
            }
            "--wizard" => flags.force_wizard = true,
            "--no-wizard" => flags.no_wizard = true,
            "--yes" | "-y" => flags.yes = true,
            "--dry-run" => flags.dry_run = true,
            "--profile" => flags.profile = need(a, &mut i, "--profile")?,
            "--fast-io" => c.fast_io = true,
            "--io-cache" => c.io_cache_mb = atoi(&need(a, &mut i, "--io-cache")?) as u32,
            "-h" | "--help" => {
                usage();
                std::process::exit(0);
            }
            _ => {
                if x.starts_with('-') {
                    return Err(format!("unknown create option: {x}"));
                } else if c.name.is_empty() {
                    c.name = x;
                } else {
                    return Err(format!("unexpected argument: {x}"));
                }
            }
        }
        i += 1;
    }
    if c.name.is_empty() {
        return Err(missing(a, "a name"));
    }
    if c.ssh_port < 0 || (c.ssh_port != 0 && (c.ssh_port < 1024 || c.ssh_port > 65535)) {
        return Err("ssh port must be between 1024 and 65535".to_string());
    }
    if c.ssh_port == 0 {
        c.ssh_port = util::derive_ssh_port(&c.name);
    }
    Ok((c, flags))
}

fn cmd_setup(store: &Store, a: &[String]) -> CmdResult {
    let mut force = false;
    let mut github_ip: Option<Option<IpAddr>> = None;
    let mut github_proxy: Option<Option<String>> = None;
    let mut i = 2;
    while i < a.len() {
        let x = &a[i];
        if x == "--force" {
            force = true;
        } else if x == "-h" || x == "--help" {
            usage();
            return Ok(0);
        } else if let Some((opt, consumed)) =
            cli::parse_fetch_opt(x, a.get(i + 1).map(|s| s.as_str()))?
        {
            match opt {
                cli::FetchOpt::GithubIp(ip) => github_ip = Some(ip),
                cli::FetchOpt::GithubProxy(prefix) => github_proxy = Some(prefix),
            }
            if consumed {
                i += 1;
            }
        } else {
            return Err(format!("unknown setup option: {x}"));
        }
        i += 1;
    }
    let policy = FetchPolicy::from_options(github_ip, github_proxy);
    if dry_run_skip("download and install runtime assets") {
        return Ok(0);
    }
    util::banner("setup · install kernel, stub and guest base");
    store.setup(force, &policy)?;
    util::rule("installed");
    kv("store", &store.root.to_string_lossy());
    kv("kernel", &store.kernel_path().to_string_lossy());
    kv("stub", &store.stub_path().to_string_lossy());
    kv("gvproxy", &store.gvproxy_path().to_string_lossy());
    kv("base rootfs", &store.base_rootfs().to_string_lossy());
    kv("base size", &util::human_size(disk_usage(&store.base_rootfs())));
    kv("guest login", "root / root");
    kv("guest sshd", "Dropbear on guest :22");
    println!();
    util::bullet(&format!(
        "Create your first container: {}",
        util::accent("uml4t create default")
    ));
    util::bullet(&format!("Boot it: {}", util::accent("uml4t run default")));
    util::bullet(&format!("SSH in:  {}", util::accent("uml4t ssh default")));
    println!();
    Ok(0)
}

fn cmd_doctor(store: &Store, _a: &[String]) -> CmdResult {
    util::banner("doctor · environment check");
    store.doctor();
    println!();
    Ok(0)
}

fn cmd_create(store: &Store, a: &[String]) -> CmdResult {
    let (mut c, flags) = parse_create(a)?;
    if !flags.profile.is_empty() {
        apply_builtin_profile(&mut c, &flags.profile)?;
    }

    let wizard = flags.force_wizard
        || (!flags.no_wizard
            && !flags.yes
            && !cli::json()
            && !cli::quiet()
            && std::io::stdin().is_terminal()
            && !create_has_flags(a));
    if wizard && !run_create_wizard(&mut c, &flags)? {
        return Ok(1);
    }

    if flags.dry_run || cli::dry_run() {
        print!("{}", cfg::serialize(&c));
        return Ok(0);
    }

    ensure_setup(store)?;
    store.create(&c)?;
    util::banner(&format!("create · {}", c.name));
    let mut summary = format!(
        "Created ({}, {} RAM, {} CPUs, {} disk",
        c.backend, c.mem, c.cpus, c.disk_size
    );
    if c.network {
        summary.push_str(&format!(", SSH {}", c.ssh_port));
    }
    if cfg::gpu_enabled(&c) {
        summary.push_str(", Vulkan (alpha)");
    }
    if c.x11_enabled {
        summary.push_str(", X11 bridge");
    }
    summary.push(')');
    util::ok(&summary);
    util::info(&format!("Next: uml4t start {}", c.name));
    Ok(0)
}

fn cmd_list(store: &Store, _a: &[String]) -> CmdResult {
    let all = store.list();
    if cli::json() {
        print!("[");
        let mut first = true;
        for c in &all {
            let live = runtime::runtime_active(store, &c.name).0;
            if !first {
                print!(",");
            }
            first = false;
            print!(
                "{{\"name\":\"{}\",\"state\":\"{}\",\"cpus\":{},\"memory\":\"{}\",\"root_disk\":\"{}\",\"data_disk\":\"{}\",\"ssh_port\":{},\"created\":\"{}\"}}",
                c.name,
                if live { "running" } else { "stopped" },
                c.cpus,
                c.mem,
                c.disk_size,
                c.data_size,
                c.ssh_port,
                c.created
            );
        }
        println!("]");
        return Ok(0);
    }
    util::banner(&format!("containers · {} total", all.len()));

    if all.is_empty() {
        util::info("No containers yet");
        println!();
        util::bullet(&format!(
            "Create one: {}",
            util::accent("uml4t create default")
        ));
        println!();
        return Ok(0);
    }

    let mut name_w = 4usize;
    for c in &all {
        name_w = name_w.max(c.name.len());
    }

    println!(
        "   {}  {}  {}  {}  {}  {}  {}",
        util::bold(&pad("NAME", name_w)),
        util::bold(&pad("STATE", 10)),
        util::bold(&pad("CPU", 3)),
        util::bold(&pad("RAM", 6)),
        util::bold(&pad("DISK", 6)),
        util::bold(&pad("DATA", 6)),
        util::bold("CREATED")
    );
    util::rule("");
    for c in &all {
        let live = runtime::runtime_active(store, &c.name).0;
        let plain_state = if live { "running" } else { "stopped" };
        let colored_state = if live {
            util::running_badge()
        } else {
            util::stopped_badge()
        };
        println!(
            "   {}  {}  {}  {}  {}  {}  {}",
            util::bold(&pad(&c.name, name_w)),
            pad_colored(plain_state, &colored_state, 10),
            pad(&c.cpus.to_string(), 3),
            pad(&c.mem, 6),
            pad(&c.disk_size, 6),
            pad(if c.data_size == "0" { "-" } else { &c.data_size }, 6),
            util::dim(if c.created.is_empty() { "-" } else { &c.created })
        );
    }
    println!();
    util::info(&format!("Store: {}", store.root.display()));
    println!();
    Ok(0)
}

fn cmd_info(store: &Store, a: &[String]) -> CmdResult {
    if a.len() < 3 {
        return Err(missing(a, "a container name"));
    }
    let c = store.load(&a[2])?;
    let (live, sup, guest) = runtime::runtime_active(store, &c.name);
    let sup = sup.unwrap_or(-1);
    let guest = guest.unwrap_or(-1);
    if cli::json() {
        println!(
            "{{\"name\":\"{}\",\"state\":\"{}\",\"hostname\":\"{}\",\"image\":\"{}\",\"memory\":\"{}\",\"cpus\":{},\"root_disk\":\"{}\",\"data_disk\":\"{}\",\"network\":{},\"ssh_port\":{},\"created\":\"{}\",\"supervisor\":{},\"guest\":{},\"directory\":\"{}\",\"rootfs\":\"{}\"}}",
            c.name,
            if live { "running" } else { "stopped" },
            c.hostname,
            c.image,
            c.mem,
            c.cpus,
            c.disk_size,
            c.data_size,
            if c.network { "true" } else { "false" },
            c.ssh_port,
            c.created,
            sup,
            guest,
            store.instance_dir(&c.name).display(),
            store.rootfs_image(&c.name).display()
        );
        return Ok(0);
    }
    util::banner(&format!("info · {}", c.name));
    let state = if live {
        util::running_badge()
    } else {
        util::stopped_badge()
    };
    kv("state", &state);
    kv("hostname", &c.hostname);
    kv("image", &c.image);
    kv("memory", &c.mem);
    kv("cpus", &c.cpus.to_string());
    kv(
        "root disk",
        &format!(
            "{}  ({} on disk)",
            c.disk_size,
            util::human_size(disk_usage(&store.rootfs_image(&c.name)))
        ),
    );
    if c.data_size != "0" {
        kv(
            "data disk",
            &format!(
                "{}  ({} on disk)",
                c.data_size,
                util::human_size(disk_usage(&store.data_image(&c.name)))
            ),
        );
    } else {
        kv("data disk", "none");
    }
    kv(
        "network",
        if c.network {
            "gvproxy (BESS / NAT / DHCP)"
        } else {
            "disabled"
        },
    );
    if c.network {
        kv(
            "ssh",
            &format!("127.0.0.1:{} -> guest :22 (root/root)", c.ssh_port),
        );
    }
    kv("created", &c.created);
    if live {
        if sup > 0 {
            kv("supervisor pid", &sup.to_string());
        }
        if guest > 0 {
            kv("guest pid", &guest.to_string());
        }
    }
    kv("directory", &store.instance_dir(&c.name).to_string_lossy());
    kv("rootfs", &store.rootfs_image(&c.name).to_string_lossy());
    if c.data_size != "0" {
        kv("data", &store.data_image(&c.name).to_string_lossy());
    }
    kv(
        "log",
        &store.instance_dir(&c.name).join("console.log").to_string_lossy(),
    );
    println!();
    Ok(0)
}

fn cmd_run(store: &Store, a: &[String]) -> CmdResult {
    if a.len() < 3 {
        return Err(missing(a, "a container name"));
    }
    let mut background = false;
    for x in &a[3..] {
        if x == "--background" {
            background = true;
        } else {
            return Err(format!("unknown run option: {x}"));
        }
    }
    let c = store.load(&a[2])?;
    if live_instance(store, &c.name) {
        return Err(format!(
            "{} is already running (use: uml4t console {})",
            c.name, c.name
        ));
    }
    if dry_run_skip(&format!(
        "boot {}{}",
        c.name,
        if background {
            " in the background"
        } else {
            " in the foreground"
        }
    )) {
        return Ok(0);
    }
    ensure_setup(store)?;
    if background {
        util::banner(&format!("run · {} · background", c.name));
        let rc = runtime::start_detached(store, &c, false);
        if rc != 0 {
            return Ok(rc);
        }
        util::info(&format!("Attach with: uml4t console {}", c.name));
        return Ok(0);
    }
    util::banner(&format!(
        "run · {} · attached (Ctrl-D detach · Ctrl-] stop · Ctrl-$ SSH)",
        c.name
    ));
    let rc = runtime::start_detached(store, &c, true);
    if rc != 0 {
        return Ok(rc);
    }
    Ok(runtime::attach_console(store, &c))
}

fn cmd_start(store: &Store, a: &[String]) -> CmdResult {
    if a.len() < 3 {
        return Err(missing(a, "a container name"));
    }
    let c = store.load(&a[2])?;
    if live_instance(store, &c.name) {
        return Err(format!("{} is already running", c.name));
    }
    if dry_run_skip(&format!("start {}", c.name)) {
        return Ok(0);
    }
    ensure_setup(store)?;
    util::banner(&format!("start · {} · detached", c.name));
    if c.network {
        kv("ssh", &format!("127.0.0.1:{} -> guest :22", c.ssh_port));
    }
    Ok(runtime::start_detached(store, &c, false))
}

fn cmd_stop(store: &Store, a: &[String]) -> CmdResult {
    if a.len() < 3 {
        return Err(missing(a, "a container name or --all"));
    }
    if a[2] == "--all" {
        util::banner("stop · all containers");
        let all = store.list();
        let mut stopped = 0;
        for c in &all {
            if !live_instance(store, &c.name) {
                continue;
            }
            if dry_run_skip(&format!("stop {}", c.name)) {
                stopped += 1;
                continue;
            }
            util::info(&format!("Stopping {}", c.name));
            runtime::stop_instance(store, c, true);
            util::ok(&format!("{} stopped", c.name));
            stopped += 1;
        }
        if stopped == 0 {
            util::info("Nothing was running");
        }
        println!();
        return Ok(0);
    }
    let c = store.load(&a[2])?;
    if dry_run_skip(&format!("stop {}", c.name)) {
        return Ok(0);
    }
    util::banner(&format!("stop · {}", c.name));
    runtime::stop_instance(store, &c, false);
    println!();
    Ok(0)
}

fn cmd_restart(store: &Store, a: &[String]) -> CmdResult {
    if a.len() < 3 {
        return Err(missing(a, "a container name"));
    }
    let c = store.load(&a[2])?;
    if dry_run_skip(&format!("restart {}", c.name)) {
        return Ok(0);
    }
    util::banner(&format!("restart · {}", c.name));
    runtime::stop_instance(store, &c, true);
    ensure_setup(store)?;
    Ok(runtime::start_detached(store, &c, false))
}

fn cmd_console(store: &Store, a: &[String]) -> CmdResult {
    if a.len() < 3 {
        return Err(missing(a, "a container name"));
    }
    let c = store.load(&a[2])?;
    if !live_instance(store, &c.name) {
        return Err(format!(
            "{} is not running (use: uml4t start {})",
            c.name, c.name
        ));
    }
    Ok(runtime::attach_console(store, &c))
}

fn cmd_ssh(store: &Store, a: &[String]) -> CmdResult {
    if a.len() < 3 {
        return Err(missing(a, "a container name"));
    }
    let c = store.load(&a[2])?;
    if !c.network {
        return Err(format!("{} was created with --no-network", c.name));
    }
    if !live_instance(store, &c.name) {
        return Err(format!(
            "{} is not running (use: uml4t start {})",
            c.name, c.name
        ));
    }
    let port = if c.ssh_port > 0 {
        c.ssh_port
    } else {
        util::derive_ssh_port(&c.name)
    };
    let known_hosts = store.instance_dir(&c.name).join("ssh_known_hosts");
    util::banner(&format!("ssh · {} · root@{}", c.name, c.hostname));
    util::info(&format!("Forwarded at 127.0.0.1:{port}  (password: root)"));
    if sshclient::select_backend(&util::which("ssh")) == sshclient::Backend::Builtin {
        // No OpenSSH on this device: use the built-in client instead of failing.
        let command: Option<&[String]> = if a.len() > 3 { Some(&a[3..]) } else { None };
        let rc = sshclient::run(
            "127.0.0.1",
            port as u16,
            "root",
            None,
            Some(&known_hosts),
            command,
        );
        println!();
        return match rc {
            Ok(code) => Ok(code),
            Err(err) => {
                util::fail(&format!("SSH: {err}"));
                Ok(1)
            }
        };
    }
    let mut args = vec![
        "ssh".to_string(),
        "-p".to_string(),
        port.to_string(),
        "-o".to_string(),
        "StrictHostKeyChecking=accept-new".to_string(),
        "-o".to_string(),
        format!("UserKnownHostsFile={}", known_hosts.display()),
        "root@127.0.0.1".to_string(),
    ];
    for x in &a[3..] {
        args.push(x.clone());
    }
    let rc = util::run_inherit(&args);
    println!();
    Ok(rc)
}

fn cmd_exec(store: &Store, a: &[String]) -> CmdResult {
    if a.len() < 4 {
        return Err(missing(a, "a container name and a command"));
    }
    let c = store.load(&a[2])?;
    let cmd = a[3..].join(" ");
    Ok(runtime::exec_in(store, &c, &cmd))
}

fn cmd_x11(store: &Store, a: &[String]) -> CmdResult {
    if a.len() < 3 {
        return Err(missing(a, "a container name"));
    }
    let c = store.load(&a[2])?;
    x11::run(store, &c, &a[3..])
}

fn cmd_display(store: &Store, a: &[String]) -> CmdResult {
    if a.len() < 3 {
        return Err(missing(a, "a container name"));
    }
    let mut stop = false;
    for x in &a[3..] {
        if x == "--stop" {
            stop = true;
        } else {
            return Err(format!("unknown display option: {x}"));
        }
    }
    let c = store.load(&a[2])?;
    if stop {
        if dry_run_skip(&format!("stop display viewer of {}", c.name)) {
            return Ok(0);
        }
        let pid = display::stop_viewer(store, &c.name);
        if pid > 0 {
            util::ok(&format!("Stopped display viewer (pid {pid})"));
        } else {
            util::info("No display viewer was running");
        }
        return Ok(0);
    }
    if !cfg::display_enabled(&c) {
        util::info(&format!("Display is off for {}", c.name));
        util::info(&format!(
            "Enable with: uml4t config set {} display.mode gpu",
            c.name
        ));
        return Ok(0);
    }
    let (live, _, _) = runtime::runtime_active(store, &c.name);
    let pid = display::running_pid(store, &c.name);
    util::banner(&format!("display · {}", c.name));
    kv("mode", &c.display_mode);
    kv("size", &c.display_size);
    if pid > 0 {
        util::ok(&format!("Viewer: running (pid {pid})"));
    } else if live {
        util::warn("Viewer: not running (restart the instance to spawn it)");
    } else {
        util::info("Viewer: not running (the instance is stopped)");
    }
    match display::resolve_x11_target(&c.display_x11) {
        Some(path) => {
            kv("x11", &path.to_string_lossy());
            let display_num = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix('X'))
                .and_then(|n| n.parse::<u32>().ok());
            if let Some(n) = display_num {
                kv("DISPLAY", &format!(":{n}"));
            }
        }
        None => util::warn("No X11 socket found (start Termux:X11 or set display.x11_display)"),
    }
    kv("gpu", &display::viewer_socket(store, &c.name).to_string_lossy());
    Ok(0)
}

/// Last `n` lines (byte-exact C++ `tail_lines`).
fn tail_slice(data: &[u8], n: usize) -> &[u8] {
    if n == 0 {
        return &[];
    }
    let mut count = 0usize;
    let mut pos = data.len();
    while pos > 0 {
        pos -= 1;
        if data[pos] == b'\n' {
            count += 1;
            if count > n {
                pos += 1;
                break;
            }
        }
    }
    if pos >= data.len() {
        pos = 0;
    }
    &data[pos..]
}

fn tail_lines(data: &[u8], n: usize) {
    let out = tail_slice(data, n);
    let mut so = std::io::stdout();
    let _ = so.write_all(out);
}

fn cmd_logs(store: &Store, a: &[String]) -> CmdResult {
    if a.len() < 3 {
        return Err(missing(a, "a container name"));
    }
    let c = store.load(&a[2])?;
    let mut follow = false;
    let mut n: usize = 40;
    let mut i = 3usize;
    while i < a.len() {
        if a[i] == "-f" || a[i] == "--follow" {
            follow = true;
        } else if a[i] == "-n" && i + 1 < a.len() {
            i += 1;
            // C++ static_cast<size_t>(atoi(...)): a negative value wraps.
            n = atoi(&a[i]) as usize;
        } else {
            return Err(format!("unknown logs option: {}", a[i]));
        }
        i += 1;
    }
    let log = store.instance_dir(&c.name).join("console.log");
    if !log.exists() {
        util::info(&format!("No console log for {} yet", c.name));
        return Ok(1);
    }
    util::banner(&format!("logs · {}", c.name));
    // C++ writes the raw file bytes; console.log can contain partial UTF-8.
    tail_lines(&util::read_file_bytes(&log, None), n);
    if !follow {
        return Ok(0);
    }

    unsafe {
        signal(2, on_sigint as extern "C" fn(c_int) as usize);
    }
    let mut f = match std::fs::File::open(&log) {
        Ok(f) => f,
        Err(_) => return Ok(1),
    };
    let _ = f.seek(SeekFrom::End(0));
    println!(
        "\n{}\n",
        util::dim("[following console.log — Ctrl-C to stop]")
    );
    loop {
        let mut buf = [0u8; 4096];
        match f.read(&mut buf) {
            Ok(r) if r > 0 => {
                let mut so = std::io::stdout();
                let _ = so.write_all(&buf[..r]);
                let _ = so.flush();
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
}

fn cmd_rename(store: &Store, a: &[String]) -> CmdResult {
    if a.len() < 4 {
        return Err(missing(a, "old and new names"));
    }
    require_instance(store, &a[2])?;
    let c = store.load(&a[2])?;
    if live_instance(store, &c.name) {
        return Err(format!("stop {} before renaming it", c.name));
    }
    if dry_run_skip(&format!("rename {} to {}", a[2], a[3])) {
        return Ok(0);
    }
    util::banner(&format!("rename · {} → {}", a[2], a[3]));
    store.rename(&a[2], &a[3])?;
    util::ok(&format!("Renamed to {}", a[3]));
    Ok(0)
}

fn cmd_reset(store: &Store, a: &[String]) -> CmdResult {
    if a.len() < 3 {
        return Err(missing(a, "a container name"));
    }
    let mut keep_data = false;
    let mut force = false;
    for x in &a[3..] {
        if x == "--keep-data" {
            keep_data = true;
        } else if x == "--force" || x == "-f" {
            force = true;
        } else {
            return Err(format!("unknown reset option: {x}"));
        }
    }
    let mut c = store.load(&a[2])?;
    if live_instance(store, &c.name) {
        if !force {
            return Err(format!("{} is running; stop it or use --force", c.name));
        }
        if !cli::dry_run() {
            runtime::stop_instance(store, &c, true);
        }
    }
    if dry_run_skip(&format!(
        "reset {}{}",
        c.name,
        if keep_data { " (keeping /data)" } else { "" }
    )) {
        return Ok(0);
    }
    util::banner(&format!("reset · {}", c.name));
    if !keep_data {
        util::warn(&format!(
            "This erases the root filesystem{}",
            if c.data_size != "0" {
                " and the /data disk"
            } else {
                ""
            }
        ));
    } else {
        util::warn("This erases the root filesystem (keeping /data)");
    }
    if keep_data {
        let _ = std::fs::remove_file(store.rootfs_image(&c.name));
        let mut updated = c.clone();
        updated.data_size = "0".to_string();
        store.make_images(&updated)?;
        c.created = util::now_iso();
        store.save(&c)?;
    } else {
        store.reset_data(&c.name)?;
    }
    let _ = std::fs::remove_file(store.instance_dir(&c.name).join("ssh_known_hosts"));
    util::ok(&format!("{} reset to a clean {}", c.name, c.image));
    println!();
    Ok(0)
}

fn cmd_rm(store: &Store, a: &[String]) -> CmdResult {
    if a.len() < 3 {
        return Err(missing(a, "a container name"));
    }
    let mut force = false;
    for x in &a[3..] {
        if x == "--force" || x == "-f" {
            force = true;
        } else {
            return Err(format!("unknown rm option: {x}"));
        }
    }
    let c = store.load(&a[2])?;
    util::banner(&format!("remove · {}", c.name));
    if live_instance(store, &c.name) {
        if !force {
            return Err(format!("{} is running; stop it or use --force", c.name));
        }
        if !cli::dry_run() {
            runtime::stop_instance(store, &c, true);
        } else {
            util::info(&format!("Stopping {}", c.name));
        }
    }
    if dry_run_skip(&format!("remove {}", c.name)) {
        return Ok(0);
    }
    let used = disk_usage(&store.rootfs_image(&c.name)) + disk_usage(&store.data_image(&c.name));
    store.remove(&c.name)?;
    util::ok(&format!(
        "Removed {} (freed {} on disk)",
        c.name,
        util::human_size(used)
    ));
    println!();
    Ok(0)
}

// ---------------------------------------------------------------------------
// profiles
// ---------------------------------------------------------------------------
fn profile_is_builtin(name: &str) -> bool {
    matches!(name, "default" | "dev" | "build" | "fast-io" | "minimal" | "docker")
}

fn profile_config(store: &Store, name: &str) -> Result<Config, String> {
    let mut c = Config::default();
    c.name = format!("profile-{name}");
    if profile_is_builtin(name) {
        apply_builtin_profile(&mut c, name)?;
        c.hostname = util::detect_hostname();
        c.ssh_port = 0;
        c.dns = util::host_dns_servers();
        return Ok(c);
    }
    let p = store.profiles_dir.join(format!("{name}.ini"));
    if !p.exists() {
        return Err(format!("no such profile: {name}"));
    }
    cfg::load(&p)
}

fn cmd_profile(store: &Store, a: &[String]) -> CmdResult {
    let sub = &a[1]["profile-".len()..];

    if sub == "list" {
        util::banner("profiles");
        util::rule("built-in");
        for n in ["default", "dev", "build", "fast-io", "minimal", "docker"] {
            println!("  • {n}");
        }
        if store.profiles_dir.exists() {
            util::rule("saved");
            if let Ok(rd) = std::fs::read_dir(&store.profiles_dir) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.extension().map(|x| x == "ini").unwrap_or(false) {
                        println!(
                            "  • {}",
                            p.file_stem()
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        );
                    }
                }
            }
        }
        return Ok(0);
    }
    if sub == "show" {
        if a.len() < 3 {
            return Err(missing(a, "a profile name"));
        }
        let c = profile_config(store, &a[2])?;
        print!("{}", cfg::serialize(&c));
        return Ok(0);
    }
    if sub == "save" {
        if a.len() < 4 {
            return Err(missing(a, "an instance and a profile name"));
        }
        let mut c = store.load(&a[2])?;
        if dry_run_skip(&format!("save profile {} from {}", a[3], a[2])) {
            return Ok(0);
        }
        c.name = format!("profile-{}", a[3]);
        let p = store.profiles_dir.join(format!("{}.ini", a[3]));
        if let Err(err) = cfg::save(&p, &c) {
            util::fail(&err);
            return Ok(1);
        }
        util::ok(&format!("Saved profile {}", a[3]));
        return Ok(0);
    }
    if sub == "apply" {
        if a.len() < 4 {
            return Err(missing(a, "an instance and a profile name"));
        }
        let mut c = store.load(&a[2])?;
        let p = profile_config(store, &a[3])?;
        let old_name = c.name.clone();
        let old_host = c.hostname.clone();
        let old_created = c.created.clone();
        let old_port = c.ssh_port;
        let p_host = p.hostname.clone();
        c = p;
        c.name = old_name;
        c.hostname = if old_host.is_empty() { p_host } else { old_host };
        c.created = old_created;
        c.ssh_port = old_port;
        let errors = cfg::validate(&c);
        if !errors.is_empty() {
            util::fail(&errors[0]);
            return Ok(1);
        }
        if dry_run_skip(&format!("apply profile {} to {}", a[3], c.name)) {
            return Ok(0);
        }
        if let Err(err) = cfg::save(&store.instance_dir(&c.name).join("config"), &c) {
            util::fail(&err);
            return Ok(1);
        }
        util::ok(&format!("Applied profile {} to {}", a[3], c.name));
        util::info(&format!("Restart required: uml4t instance restart {}", c.name));
        return Ok(0);
    }
    if sub == "delete" {
        if a.len() < 3 {
            return Err(missing(a, "a profile name"));
        }
        let p = store.profiles_dir.join(format!("{}.ini", a[2]));
        if !p.exists() {
            util::fail(&format!("No such profile: {}", a[2]));
            return Ok(1);
        }
        if dry_run_skip(&format!("delete profile {}", a[2])) {
            return Ok(0);
        }
        let _ = std::fs::remove_file(&p);
        util::ok(&format!("Deleted profile {}", a[2]));
        return Ok(0);
    }
    util::fail(&format!("Unknown profile subcommand: {sub}"));
    Ok(2)
}

// ---------------------------------------------------------------------------
// archives and storage
// ---------------------------------------------------------------------------
fn stage_copy(src: &Path, dst: &Path, err: &mut String) -> bool {
    if !src.exists() {
        *err = format!(
            "archive is missing {}",
            src.file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        );
        return false;
    }
    if let Err(e) = util::copy_sparse(src, dst) {
        *err = match e.raw_os_error() {
            Some(n) => util::strerror(n),
            None => e.to_string(),
        };
        return false;
    }
    true
}

fn export_archive(store: &Store, name: &str, out: &Path) -> CmdResult {
    let c = store.load(name)?;
    if live_instance(store, name) {
        return Err(format!("{name} is running; stop it before export"));
    }
    if dry_run_skip(&format!("export {name} to {}", out.display())) {
        return Ok(0);
    }

    let stage = store
        .tmp_dir()
        .map_err(|e| format!("cannot create export staging directory: {e}"))?
        .join(format!("u4t-export-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&stage);
    if !util::ensure_dir(&stage) {
        return Err("cannot create export staging directory".to_string());
    }
    let mut err = String::new();
    if !stage_copy(&store.instance_dir(name).join("config"), &stage.join("config"), &mut err)
        || !stage_copy(&store.rootfs_image(name), &stage.join("rootfs.ext4"), &mut err)
    {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(err);
    }
    let has_data = c.data_size != "0" && store.data_image(name).exists();
    if has_data && !stage_copy(&store.data_image(name), &stage.join("data.ext4"), &mut err) {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(err);
    }
    let parent = out.parent().unwrap_or(Path::new(""));
    // C++ ensure_dir("") fails (create_directories sets an error on an empty
    // path), so a bare filename is rejected exactly like the reference.
    if parent.as_os_str().is_empty() || !util::ensure_dir(parent) {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(format!(
            "cannot create archive directory: {}",
            parent.display()
        ));
    }
    let mut entries: Vec<(String, PathBuf)> = vec![
        ("config".to_string(), stage.join("config")),
        ("rootfs.ext4".to_string(), stage.join("rootfs.ext4")),
    ];
    if has_data {
        entries.push(("data.ext4".to_string(), stage.join("data.ext4")));
    }
    util::info(&format!(
        "Writing {}",
        out.file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));
    let written = targz::targz_write_gz(out, &entries);
    let _ = std::fs::remove_dir_all(&stage);
    if let Err(err) = written {
        return Err(format!("tar failed: {err}"));
    }
    util::banner(&format!("export · {name}"));
    kv("archive", &out.to_string_lossy());
    kv("size", &util::human_size(util::file_size(out)));
    Ok(0)
}

fn import_archive(
    store: &Store,
    archive: &Path,
    override_name: &str,
    force: bool,
) -> CmdResult {
    if !archive.exists() {
        return Err(format!("no such archive: {}", archive.display()));
    }
    let stage = store
        .tmp_dir()
        .map_err(|e| format!("cannot create import staging directory: {e}"))?
        .join(format!("u4t-import-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&stage);
    if !util::ensure_dir(&stage) {
        return Err("cannot create import staging directory".to_string());
    }
    if let Err(unzip_err) = targz::targz_extract(archive, &stage) {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(if unzip_err.is_empty() {
            format!("cannot read {}", archive.display())
        } else {
            unzip_err
        });
    }
    // Like the C++: a config parse failure or an invalid name propagates and
    // leaves the staging directory behind (only the later checks clean up).
    let mut c = cfg::load(&stage.join("config"))?;
    if !override_name.is_empty() {
        c.name = override_name.to_string();
    }
    Store::validate_name(&c.name)?;
    let errors = cfg::validate(&c);
    if !errors.is_empty() {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(errors[0].clone());
    }
    if !stage.join("rootfs.ext4").exists() {
        let _ = std::fs::remove_dir_all(&stage);
        return Err("archive has no rootfs.ext4".to_string());
    }
    if store.exists(&c.name) {
        if !force {
            let _ = std::fs::remove_dir_all(&stage);
            return Err(format!("container already exists: {}", c.name));
        }
        if live_instance(store, &c.name) {
            runtime::stop_instance(store, &c, true);
        }
    }
    if dry_run_skip(&format!("import {} from {}", c.name, archive.display())) {
        let _ = std::fs::remove_dir_all(&stage);
        return Ok(0);
    }
    let dst = store.instance_dir(&c.name);
    if !util::ensure_dir(&dst) {
        let _ = std::fs::remove_dir_all(&stage);
        return Err("cannot create instance directory".to_string());
    }
    let mut err = String::new();
    if !stage_copy(&stage.join("config"), &dst.join("config"), &mut err)
        || !stage_copy(&stage.join("rootfs.ext4"), &dst.join("rootfs.ext4"), &mut err)
    {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(err);
    }
    if stage.join("data.ext4").exists()
        && !stage_copy(&stage.join("data.ext4"), &dst.join("data.ext4"), &mut err)
    {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(err);
    }
    let _ = std::fs::remove_dir_all(&stage);
    store.save(&c)?;
    util::banner(&format!("import · {}", c.name));
    kv("archive", &archive.to_string_lossy());
    kv("root disk", &c.disk_size);
    if c.data_size != "0" {
        kv("data disk", &c.data_size);
    }
    util::ok(&format!("Imported {}", c.name));
    Ok(0)
}

fn cmd_archive(store: &Store, a: &[String]) -> CmdResult {
    let sub = &a[1];
    if sub == "export" {
        if a.len() < 3 {
            return Err(missing(a, "a container name"));
        }
        let mut out = PathBuf::new();
        if a.len() >= 5 && (a[3] == "-o" || a[3] == "--output") {
            out = PathBuf::from(&a[4]);
        } else if a.len() >= 4 && !a[3].starts_with('-') {
            out = PathBuf::from(&a[3]);
        }
        if out.as_os_str().is_empty() {
            out = store
                .root
                .join("exports")
                .join(format!("{}-{}.tar.gz", a[2], archive_stamp()));
        }
        return export_archive(store, &a[2], &out);
    }
    if sub == "backup" {
        if a.len() < 3 {
            return Err(missing(a, "a container name"));
        }
        let out = store
            .root
            .join("backups")
            .join(format!("{}-{}.tar.gz", a[2], archive_stamp()));
        return export_archive(store, &a[2], &out);
    }
    let mut override_name = String::new();
    let mut archive = PathBuf::new();
    let mut force = false;
    if a.len() >= 3 {
        archive = PathBuf::from(&a[2]);
    }
    let mut i = 3usize;
    while i < a.len() {
        if (a[i] == "--name" || a[i] == "-n") && i + 1 < a.len() {
            i += 1;
            override_name = a[i].clone();
        } else if a[i] == "--force" || a[i] == "-f" {
            force = true;
        } else {
            return Err(format!("unknown option: {}", a[i]));
        }
        i += 1;
    }
    if (sub == "import" || sub == "restore") && archive.as_os_str().is_empty() {
        return Err(missing(a, "an archive path"));
    }
    if sub == "import" || sub == "restore" {
        return import_archive(store, &archive, &override_name, force);
    }
    Err(format!("unknown archive command: {sub}"))
}

fn cmd_storage(store: &Store, a: &[String]) -> CmdResult {
    let sub = &a[1]["storage-".len()..];
    if sub == "usage" {
        let mut all = store.list();
        if a.len() >= 3 {
            all = vec![store.load(&a[2])?];
        }
        let mut total = 0u64;
        let mut sizes: Vec<u64> = Vec::new();
        for c in &all {
            let n = disk_usage(&store.rootfs_image(&c.name))
                + if c.data_size != "0" {
                    disk_usage(&store.data_image(&c.name))
                } else {
                    0
                };
            sizes.push(n);
            total += n;
        }
        if cli::json() {
            print!(
                "{{\"store\":\"{}\",\"base_bytes\":{},\"total_bytes\":{},\"instances\":[",
                store.root.display(),
                disk_usage(&store.base_rootfs()),
                total
            );
            for (i, c) in all.iter().enumerate() {
                if i > 0 {
                    print!(",");
                }
                print!("{{\"name\":\"{}\",\"bytes\":{}}}", c.name, sizes[i]);
            }
            println!("]}}");
            return Ok(0);
        }
        util::banner("storage usage");
        kv("store", &store.root.to_string_lossy());
        kv("base rootfs", &util::human_size(disk_usage(&store.base_rootfs())));
        util::rule("instances");
        for (i, c) in all.iter().enumerate() {
            println!("  {:<20} {}", c.name, util::human_size(sizes[i]));
        }
        kv("total", &util::human_size(total));
        return Ok(0);
    }
    if sub == "grow" {
        if a.len() < 4 {
            return Err(missing(a, "a name and a size"));
        }
        let c = store.load(&a[2])?;
        let size = cfg::canonical_size(&a[3], "G");
        let mut data = false;
        for x in &a[4..] {
            if x == "--data" {
                data = true;
            } else {
                return Err(format!("unknown storage grow option: {x}"));
            }
        }
        if live_instance(store, &c.name) {
            return Err(format!("{} is running; stop it before growing", c.name));
        }
        if !cfg::valid_size(&size) || size == "0" {
            return Err(format!("invalid target size: {size}"));
        }
        let img = if data {
            store.data_image(&c.name)
        } else {
            store.rootfs_image(&c.name)
        };
        if data && c.data_size == "0" {
            return Err("instance has no data disk".to_string());
        }
        let want = parse_size_bytes(&size);
        let have = util::file_size(&img);
        if want <= have {
            return Err(format!(
                "target size must be larger than {}",
                util::human_size(have)
            ));
        }
        if dry_run_skip(&format!(
            "grow {} of {} to {}",
            img.file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
            c.name,
            size
        )) {
            return Ok(0);
        }
        util::banner(&format!("storage grow · {}", c.name));
        util::info(&format!("Extending image to {size}"));
        if let Err(e) = ext4::grow_image(&img, want) {
            return Err(format!("cannot grow ext4 image: {e}"));
        }
        match ext4::check_image(&img, true) {
            Ok(findings) => {
                for f in &findings {
                    util::info(f);
                }
                if findings.is_empty() {
                    util::ok("ext4 filesystem check complete");
                } else {
                    util::ok(&format!(
                        "ext4 filesystem repaired ({} issue(s))",
                        findings.len()
                    ));
                }
            }
            Err(e) => return Err(format!("cannot check ext4 image: {e}")),
        }
        let mut c = c;
        if data {
            c.data_size = size.clone();
        } else {
            c.disk_size = size.clone();
        }
        store.save(&c)?;
        util::ok(&format!("Disk grown to {size}"));
        util::info(&format!("Restart with: uml4t instance start {}", c.name));
        return Ok(0);
    }
    Err(format!("unknown storage subcommand: {sub}"))
}

// ---------------------------------------------------------------------------
// dispatch
// ---------------------------------------------------------------------------
fn dispatch(store: &Store, a: &[String]) -> CmdResult {
    match a[1].as_str() {
        "setup" => cmd_setup(store, a),
        "doctor" => cmd_doctor(store, a),
        "create" => cmd_create(store, a),
        "list" => cmd_list(store, a),
        "info" => cmd_info(store, a),
        "stats" => cmd_stats(store, a),
        "run" => cmd_run(store, a),
        "start" => cmd_start(store, a),
        "stop" => cmd_stop(store, a),
        "restart" => cmd_restart(store, a),
        "console" => cmd_console(store, a),
        "ssh" => cmd_ssh(store, a),
        "x11" => cmd_x11(store, a),
        "display" => cmd_display(store, a),
        "__bench-hostfs" => bench_hostfs::cmd(store, a),
        "exec" => cmd_exec(store, a),
        "logs" => cmd_logs(store, a),
        "rename" => cmd_rename(store, a),
        "reset" => cmd_reset(store, a),
        "repair" => cmd_repair(store, a),
        "export" | "import" | "backup" | "restore" => cmd_archive(store, a),
        "rm" => cmd_rm(store, a),
        s if s.starts_with("storage-") => cmd_storage(store, a),
        s if s.starts_with("config-") => cmd_config(store, a),
        s if s.starts_with("network-") => cmd_network(store, a),
        s if s.starts_with("profile-") => cmd_profile(store, a),
        other => {
            cli::print_error(&format!("unknown command: {other}"), 2);
            Ok(2)
        }
    }
}

fn real_main() -> i32 {
    let args: Vec<String> = std::env::args().collect();

    let mut force_color = false;
    for arg in args.iter().skip(1) {
        match arg.as_str() {
            "--no-color" => util::set_color(false),
            "--ascii" => util::set_unicode(false),
            "--color" => force_color = true,
            "--json" => cli::set_json(true),
            "--quiet" => cli::set_quiet(true),
            "--verbose" => cli::set_verbose(true),
            "--dry-run" => cli::set_dry_run(true),
            _ => {}
        }
    }
    if !std::io::stdout().is_terminal() && !force_color {
        util::set_color(false);
    }
    if std::env::var_os("NO_COLOR").is_some() {
        util::set_color(false);
    }
    if std::env::var_os("TERM")
        .map(|v| v.to_string_lossy() == "dumb")
        .unwrap_or(false)
    {
        util::set_color(false);
    }

    // Strip global flags so command parsing stays simple.
    let mut a: Vec<String> = Vec::new();
    a.push(args.first().cloned().unwrap_or_else(|| "uml4t".to_string()));
    for arg in args.iter().skip(1) {
        if matches!(
            arg.as_str(),
            "--no-color" | "--ascii" | "--color" | "--json" | "--quiet" | "--verbose" | "--dry-run"
        ) {
            continue;
        }
        a.push(arg.clone());
    }

    if a.len() < 2 {
        usage();
        return 0;
    }
    let cmd = a[1].clone();
    if cmd == "-h" || cmd == "--help" || cmd == "help" {
        if a.len() >= 3 {
            let mut key = a[2].clone();
            if matches!(
                key.as_str(),
                "config" | "profile" | "storage" | "backend" | "network" | "instance" | "system"
            ) {
                if a.len() >= 4 {
                    if key == "network" && a[3] == "forward" {
                        if a.len() >= 5 {
                            key = format!("network-forward-{}", a[4]);
                        } else {
                            key = "network-forward".to_string();
                        }
                    } else if key == "instance" || key == "system" {
                        // Their subcommands are top-level commands.
                        key = a[3].clone();
                    } else {
                        key = format!("{key}-{}", a[3]);
                    }
                }
            }
            if key == "network-forward" {
                cli::print_group_help("network forward");
            } else if cli::is_group(&key) {
                cli::print_group_help(&key);
            } else {
                cli::print_help(&cli::resolve(&key));
            }
        } else {
            usage();
        }
        return 0;
    }
    if cmd == "-v" || cmd == "-V" || cmd == "--version" || cmd == "version" {
        version();
        return 0;
    }

    // `uml4t <group>` lists its subcommands; `uml4t <group> -h` prints the
    // same listing and exits successfully. A bare group keeps the historical
    // non-zero "needs a subcommand" convention (exit 2).
    if let Some((path, wants_help)) = cli::group_invocation(&a[1..]) {
        if wants_help {
            cli::print_group_help(&path);
            return 0;
        }
        cli::print_error(&format!("group '{path}' needs a subcommand"), 2);
        if !cli::json() {
            cli::print_group_help_err(&path);
        }
        return 2;
    }

    let store = match Store::new() {
        Ok(s) => s,
        Err(e) => {
            cli::print_error(&e, 1);
            return 1;
        }
    };
    if let Err(err) = cli::normalize(&mut a) {
        cli::print_error(&err, 2);
        return 2;
    }
    let canonical = a[1].clone();
    if canonical == "completion" {
        if a.len() < 3 {
            cli::print_error(
                "completion needs bash, zsh or fish\nUsage: uml4t completion bash|zsh|fish",
                1,
            );
            return 1;
        }
        print!("{}", cli::completion(&a[2]));
        return 0;
    }
    if canonical == "__complete" {
        let prefix = if a.len() >= 3 {
            a[2].clone()
        } else {
            String::new()
        };
        for c in store.list() {
            if c.name.starts_with(&prefix) {
                println!("{}", c.name);
            }
        }
        return 0;
    }
    if canonical == "__x11proxy" {
        return x11::proxy_main(&a[2..]);
    }
    if canonical == "__tcp-echo" {
        return probe::tcp_echo_main(&a[2..]);
    }
    if canonical == "__unix-echo" {
        return probe::unix_echo_main(&a[2..]);
    }
    if canonical == "__gpu-probe" {
        return probe::gpu_probe_main();
    }
    if canonical == "__vk-daemon" {
        return vk::vk_daemon_main(&a[2..]);
    }
    if canonical == "__presenter" {
        return presenter::main(&a[2..]);
    }
    if canonical == "__display-selftest" {
        return display::main(&a[2..]);
    }
    if canonical == "__display-viewer" {
        return display::viewer_main(&a[2..]);
    }
    if matches!(
        canonical.as_str(),
        "config" | "profile" | "network" | "storage" | "backend"
    ) {
        cli::print_error(
            &format!("{canonical} group is not implemented in this build"),
            2,
        );
        return 2;
    }

    match dispatch(&store, &a) {
        Ok(code) => code,
        Err(e) => {
            cli::print_error(&e, 1);
            1
        }
    }
}

fn main() {
    // Rust's runtime ignores SIGPIPE by default; the C++ reference keeps the
    // default disposition, so restore it for identical signal semantics.
    unsafe {
        signal(13, 0); // SIGPIPE, SIG_DFL
    }
    std::process::exit(real_main());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_store(tag: &str) -> Store {
        let dir = std::env::temp_dir().join(format!("uml4t-main-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Store::from_root(dir)
    }

    fn seed_instance(store: &Store, name: &str) {
        let mut c = Config::default();
        c.name = name.to_string();
        c.hostname = "test-host".to_string();
        c.ssh_port = 2222;
        c.dns = vec!["9.9.9.9".to_string()];
        store.save(&c).unwrap();
    }

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn config_get_set_roundtrip() {
        let mut c = Config::default();
        c.name = "dev".to_string();
        let cases: [(&str, &str); 29] = [
            ("resources.memory", "1G"),
            ("resources.cpus", "4"),
            ("resources.root_disk", "8G"),
            ("resources.data_disk", "2G"),
            ("resources.host_share", "on"),
            ("backend.type", "uml"),
            ("backend.kernel", "auto"),
            ("backend.kernel_args", "foo=bar"),
            ("backend.fast_io", "1"),
            ("backend.io_cache", "256"),
            ("network.mode", "none"),
            ("network.enabled", "0"),
            ("network.ssh_port", "2222"),
            ("network.dns", "1.1.1.1,8.8.8.8"),
            ("boot.autostart", "1"),
            ("boot.init", "/sbin/init"),
            ("boot.env", "A=1,B=2"),
            ("boot.ready_timeout", "30"),
            ("display.mode", "gpu"),
            ("display.size", "800x600"),
            ("display.x11_display", "1"),
            ("gpu.mode", "vulkan"),
            ("gpu.port", "9500"),
            ("gpu.token", "0123456789abcdef"),
            ("gpu.autostart", "0"),
            ("x11.enabled", "1"),
            ("x11.display", "2"),
            ("logging.level", "debug"),
            ("logging.file", "/tmp/x.log"),
        ];
        for (k, v) in cases {
            config_set_value(&mut c, k, v).unwrap_or_else(|e| panic!("{k}: {e}"));
            assert_eq!(config_get_value(&c, k).unwrap(), v, "{k}");
        }
        assert_eq!(
            config_get_value(&c, "instance.name").unwrap(),
            "dev".to_string()
        );
        assert!(config_get_value(&c, "nope").is_none());
        assert_eq!(
            config_set_value(&mut c, "nope", "x").unwrap_err(),
            "unknown key: nope"
        );
        assert_eq!(
            config_set_value(&mut c, "network.mode", "bogus").unwrap_err(),
            "network.mode must be gvproxy or none"
        );
        assert_eq!(
            config_set_value(&mut c, "resources.memory", "512MB").unwrap(),
            true
        );
        assert_eq!(config_get_value(&c, "resources.memory").unwrap(), "512M");
        // host_share is normalized to lowercase and validated.
        config_set_value(&mut c, "resources.host_share", "AUTO").unwrap();
        assert_eq!(config_get_value(&c, "resources.host_share").unwrap(), "auto");
        assert_eq!(
            config_set_value(&mut c, "resources.host_share", "yes").unwrap_err(),
            "host_share must be off, on or auto: yes"
        );
        assert_eq!(
            config_set_value(&mut c, "resources.cpus", "0").unwrap_err(),
            "cpus must be between 1 and 64"
        );
        // Invalid values leave partial state behind, so check each on a fresh
        // config.
        let bad = |key: &str, value: &str| {
            let mut d = Config::default();
            d.name = "dev".to_string();
            config_set_value(&mut d, key, value).unwrap_err()
        };
        assert_eq!(
            bad("display.mode", "on"),
            "display.mode must be off, gpu or thin"
        );
        assert_eq!(
            bad("display.size", "10x10"),
            "display.size must be WxH with sides 64-4096: 10x10"
        );
        assert_eq!(
            bad("display.x11_display", "a b"),
            "display.x11_display must not contain spaces or commas"
        );
        assert_eq!(bad("gpu.mode", "on"), "gpu.mode must be off or vulkan");
        assert_eq!(
            bad("gpu.token", "xyz"),
            "gpu.token must be auto or 8-64 hex characters"
        );
        assert_eq!(bad("x11.display", "100"), "x11.display must be between 0 and 99");
    }

    #[test]
    fn create_flags_set_gpu_and_x11_in_any_order() {
        let (c, f) = parse_create(&args(&["uml4t", "create", "dev", "--gpu", "--x11"])).unwrap();
        assert_eq!(c.gpu_mode, "vulkan");
        assert!(c.x11_enabled);
        assert_eq!(f.gpu, Some(true));
        assert_eq!(f.x11, Some(true));

        let (c, f) = parse_create(&args(&[
            "uml4t", "create", "dev", "--x11", "--no-gpu", "--no-x11",
        ]))
        .unwrap();
        assert_eq!(c.gpu_mode, "off");
        assert!(!c.x11_enabled);
        assert_eq!(f.gpu, Some(false));
        assert_eq!(f.x11, Some(false));

        // Defaults preserve the old behavior: both off.
        let (c, f) = parse_create(&args(&["uml4t", "create", "dev"])).unwrap();
        assert_eq!(c.gpu_mode, "off");
        assert!(!c.x11_enabled);
        assert_eq!(f.gpu, None);
        assert_eq!(f.x11, None);
    }

    #[test]
    fn display_command_hints_when_off_and_stop_is_safe() {
        let store = tmp_store("display-cmd");
        seed_instance(&store, "dev");
        // Off (default): just a hint, no error.
        assert_eq!(cmd_display(&store, &args(&["uml4t", "display", "dev"])), Ok(0));
        // --stop with no viewer recorded is a no-op.
        assert_eq!(
            cmd_display(&store, &args(&["uml4t", "display", "dev", "--stop"])),
            Ok(0)
        );
        assert_eq!(
            cmd_display(&store, &args(&["uml4t", "display", "dev", "--bogus"])).unwrap_err(),
            "unknown display option: --bogus"
        );
        // Enabled but not running: still reports without touching anything.
        let mut c = store.load("dev").unwrap();
        c.display_mode = "gpu".to_string();
        store.save(&c).unwrap();
        assert_eq!(cmd_display(&store, &args(&["uml4t", "display", "dev"])), Ok(0));
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn missing_arg_errors_include_usage() {
        let e = missing(
            &args(&["uml4t", "network-forward-add"]),
            "a host port and a guest port",
        );
        assert_eq!(
            e,
            "network forward add needs a host port and a guest port\n\
             Usage: uml4t network forward add <name> HOST_PORT:GUEST_PORT [--proto tcp|udp|http]"
        );
        let e = missing(&args(&["uml4t", "config-get"]), "a key");
        assert_eq!(
            e,
            "config get needs a key\nUsage: uml4t config get <name> <key>"
        );
        // Unknown canonicals fall back to a generic usage line.
        assert_eq!(
            missing(&args(&["uml4t", "bogus"]), "x"),
            "bogus needs x\nUsage: uml4t bogus"
        );
    }

    #[test]
    fn leaf_missing_arg_prints_usage() {
        let store = tmp_store("missing-arg");
        seed_instance(&store, "dev");

        let e = cmd_network(&store, &args(&["uml4t", "network-forward-rm", "dev"]))
            .unwrap_err();
        assert_eq!(
            e,
            "network forward rm needs a host port\n\
             Usage: uml4t network forward rm <name> HOST_PORT"
        );

        let e = cmd_network(&store, &args(&["uml4t", "network-forward-add", "dev"]))
            .unwrap_err();
        assert_eq!(
            e,
            "network forward add needs a host port and a guest port\n\
             Usage: uml4t network forward add <name> HOST_PORT:GUEST_PORT [--proto tcp|udp|http]"
        );

        let e = cmd_config(&store, &args(&["uml4t", "config-get", "dev"])).unwrap_err();
        assert_eq!(
            e,
            "config get needs a key\nUsage: uml4t config get <name> <key>"
        );

        let e = cmd_storage(&store, &args(&["uml4t", "storage-grow", "dev"])).unwrap_err();
        assert_eq!(
            e,
            "storage grow needs a name and a size\n\
             Usage: uml4t storage grow <name> <size> [--data]"
        );

        // Successful subcommands are unchanged.
        assert_eq!(
            cmd_network(&store, &args(&["uml4t", "network-forward-list", "dev"])),
            Ok(0)
        );
        assert_eq!(
            cmd_config(&store, &args(&["uml4t", "config-validate", "dev"])),
            Ok(0)
        );

        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn forward_add_proto_parsing() {
        let p = |v: &[&str]| parse_forward_add(&args(v));
        let r = p(&["8080:80"]).unwrap();
        assert_eq!((r.host_port, r.guest_port, r.proto.as_str()), (8080, 80, "tcp"));
        assert_eq!(p(&["8080:80", "--proto", "udp"]).unwrap().proto, "udp");
        assert_eq!(p(&["8080:80", "--proto=UDP"]).unwrap().proto, "udp");
        assert_eq!(p(&["8080:80", "--proto", "http"]).unwrap().proto, "http");
        let r = p(&["--host-port", "8080", "--guest-port", "80", "--host", "0.0.0.0"]).unwrap();
        assert_eq!((r.host_port, r.guest_port, r.host.as_str()), (8080, 80, "0.0.0.0"));
        assert_eq!(
            p(&["8080:80", "--proto", "sctp"]).unwrap_err(),
            "Unknown proto 'sctp' (use tcp, udp or http)"
        );
        assert_eq!(
            p(&["8080:80", "--proto="]).unwrap_err(),
            "Unknown proto '' (use tcp, udp or http)"
        );
        assert_eq!(p(&["8080:80", "--proto"]).unwrap_err(), "--proto needs a value");
        assert_eq!(p(&["8080:80:90"]).unwrap_err(), "Use HOST_PORT:GUEST_PORT");
    }

    #[test]
    fn forward_add_duplicate_check_uses_transport() {
        let store = tmp_store("forward-dup");
        seed_instance(&store, "dev");
        let mut c = store.load("dev").unwrap();
        c.forwards.push(ForwardRule {
            name: "f1".to_string(),
            host: "127.0.0.1".to_string(),
            host_port: 8080,
            guest_port: 80,
            proto: "tcp".to_string(),
        });
        c.forwards.push(ForwardRule {
            name: "f2".to_string(),
            host: "127.0.0.1".to_string(),
            host_port: 8080,
            guest_port: 53,
            proto: "udp".to_string(),
        });
        store.save(&c).unwrap();
        let add = |v: &[&str]| {
            let mut all = vec!["uml4t", "network-forward-add", "dev"];
            all.extend_from_slice(v);
            cmd_network(&store, &args(&all))
        };
        // tcp/http share the TCP namespace and collide with the tcp rule; udp
        // has its own namespace. All duplicates are rejected.
        assert_eq!(add(&["8080:81", "--proto", "http"]), Ok(1));
        assert_eq!(add(&["8080:81", "--proto", "tcp"]), Ok(1));
        assert_eq!(add(&["8080:81"]), Ok(1));
        assert_eq!(add(&["8080:81", "--proto", "udp"]), Ok(1));
        // tcp and udp already coexist on 8080; a fresh port is accepted.
        assert_eq!(add(&["9090:90", "--proto", "udp"]), Ok(0));
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn forward_add_after_remove_gets_unique_section_name() {
        let store = tmp_store("forward-name");
        seed_instance(&store, "dev");
        let rule = |name: &str, host_port: i32| ForwardRule {
            name: name.to_string(),
            host: "127.0.0.1".to_string(),
            host_port,
            guest_port: 80,
            proto: "tcp".to_string(),
        };
        let mut c = store.load("dev").unwrap();
        c.forwards.push(rule("f1", 8080));
        c.forwards.push(rule("f2", 8081));
        store.save(&c).unwrap();

        let run = |v: &[&str]| cmd_network(&store, &args(v));
        // Remove f2, add one back.
        assert_eq!(run(&["uml4t", "network-forward-rm", "dev", "8081"]), Ok(0));
        assert_eq!(
            run(&["uml4t", "network-forward-add", "dev", "9090:90", "--proto", "udp"]),
            Ok(0)
        );
        // Remove f1 while f2 remains: the next add must not reuse f2 (the old
        // f{len+1} naming did, writing two [forward.f2] sections).
        assert_eq!(run(&["uml4t", "network-forward-rm", "dev", "8080"]), Ok(0));
        assert_eq!(
            run(&["uml4t", "network-forward-add", "dev", "9091:91", "--proto", "udp"]),
            Ok(0)
        );

        // After reload both remaining forwards are still there, with distinct
        // section names and one [forward.<name>] section each.
        let c = store.load("dev").unwrap();
        let names: Vec<&str> = c.forwards.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(c.forwards.len(), 2, "both forwards must survive reload: {names:?}");
        assert_ne!(names[0], names[1], "section names must be unique: {names:?}");
        let text = std::fs::read_to_string(store.instance_dir("dev").join("config")).unwrap();
        for name in &names {
            assert_eq!(
                text.matches(&format!("[forward.{name}]")).count(),
                1,
                "duplicate [forward.{name}] section:\n{text}"
            );
        }
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn dry_run_config_set_writes_nothing_and_read_commands_run() {
        let store = tmp_store("dryrun");
        seed_instance(&store, "dev");
        let path = store.instance_dir("dev").join("config");
        let before = std::fs::read_to_string(&path).unwrap();

        cli::set_dry_run(true);
        let rc = cmd_config(
            &store,
            &args(&["uml4t", "config-set", "dev", "resources.memory", "1G"]),
        );
        cli::set_dry_run(false);
        assert_eq!(rc, Ok(0));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

        let rc = cmd_config(
            &store,
            &args(&["uml4t", "config-set", "dev", "resources.memory", "1G"]),
        );
        assert_eq!(rc, Ok(0));
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("memory=1G"), "{after}");
        assert_ne!(after, before);

        // Read-only commands must not crash on an instance without disk images.
        assert_eq!(cmd_list(&store, &args(&["uml4t", "list"])), Ok(0));
        assert_eq!(cmd_info(&store, &args(&["uml4t", "info", "dev"])), Ok(0));
        assert_eq!(
            cmd_config(&store, &args(&["uml4t", "config-show", "dev"])),
            Ok(0)
        );
        assert_eq!(cmd_config(&store, &args(&["uml4t", "config-validate", "dev"])), Ok(0));
        assert_eq!(cmd_stats(&store, &args(&["uml4t", "stats", "dev"])), Ok(0));
        assert_eq!(cmd_storage(&store, &args(&["uml4t", "storage-usage"])), Ok(0));
        assert_eq!(
            cmd_network(&store, &args(&["uml4t", "network-inspect", "dev"])),
            Ok(0)
        );

        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn tail_slice_matches_cpp_tail_lines() {
        let data = b"a\nb\nc\n";
        assert_eq!(tail_slice(data, 0), b"");
        assert_eq!(tail_slice(data, 1), b"c\n");
        assert_eq!(tail_slice(data, 2), b"b\nc\n");
        assert_eq!(tail_slice(data, 40), b"a\nb\nc\n");
        assert_eq!(tail_slice(b"no newline", 3), b"no newline");
        assert_eq!(tail_slice(b"", 3), b"");
        // A negative -n wraps to a huge size_t in the C++: everything prints.
        assert_eq!(tail_slice(data, usize::MAX), b"a\nb\nc\n");
    }

    #[test]
    fn archive_stamp_shape() {
        let s = archive_stamp();
        assert_eq!(s.len(), 15, "{s}");
        assert_eq!(&s[8..9], "-");
        assert!(s.chars().enumerate().all(|(i, c)| i == 8 || c.is_ascii_digit()));
    }
}
