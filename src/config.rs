//! INI v2 configuration with legacy 1.x migration.

use std::collections::HashMap;
use std::ffi::c_int;
use std::os::fd::IntoRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::util::{self, ensure_dir, join, read_file, split, starts_with, strerror, trim};

extern "C" {
    fn close(fd: c_int) -> c_int;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardRule {
    pub name: String,
    pub host: String,
    pub host_port: i32,
    pub guest_port: i32,
    pub proto: String,
}

impl Default for ForwardRule {
    fn default() -> Self {
        ForwardRule {
            name: String::new(),
            host: "127.0.0.1".to_string(),
            host_port: 0,
            guest_port: 0,
            proto: "tcp".to_string(),
        }
    }
}

impl ForwardRule {
    /// Transport gvproxy actually uses. `http` is a user-facing label for
    /// HTTP over TCP (gvproxy has no separate http protocol), so it shares
    /// the TCP namespace with `tcp`.
    pub fn transport(&self) -> &'static str {
        if self.proto.eq_ignore_ascii_case("udp") {
            "udp"
        } else {
            "tcp"
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub schema_version: i32,

    pub name: String,
    pub mem: String,
    pub cpus: i32,
    pub disk_size: String,
    pub data_size: String,
    pub image: String,
    pub hostname: String,
    pub network: bool, // vec0 over BESS -> gvproxy userspace NAT/DNS
    pub ssh_port: i32, // host 127.0.0.1 port -> guest :22; 0 = derive
    pub created: String,

    // v2 settings. Defaults preserve the 1.x behavior.
    pub backend: String,
    pub kernel: String,
    pub kernel_args: String,
    pub fast_io: bool,
    pub io_cache_mb: u32,
    pub host_share: String, // off | on | auto: hostfs share mounted at /mnt/host

    pub autostart: bool,
    pub ready_timeout: i32,
    pub init: String,
    pub env: Vec<String>,

    // vhost-user GPU display served by a detached viewer on the host.
    pub display_mode: String, // off | gpu | thin
    pub display_size: String, // WxH, 64..4096 per side
    pub display_x11: String,  // display number, X11 socket path, or "" to auto-discover

    // Guest Vulkan-RPC forwarding (alpha). The daemon is the hidden
    // `__vk-daemon` command; the guest ICD talks to it over gvproxy NAT.
    pub gpu_mode: String,   // off | vulkan
    pub gpu_port: i32,      // 0 = pick a free port at start
    pub gpu_token: String,  // auto (random at start) or 8-64 hex characters
    pub gpu_autostart: bool, // start the daemon with the instance

    // Termux:X11 bridge autostart.
    pub x11_enabled: bool,
    pub x11_display: i32, // X display number used by the bridge

    pub dns: Vec<String>,
    pub forwards: Vec<ForwardRule>,

    pub log_level: String,
    pub log_file: String,

    pub migrated: bool, // runtime-only: loaded from a legacy 1.x file
}

impl Default for Config {
    fn default() -> Self {
        Config {
            schema_version: 2,
            name: String::new(),
            mem: "512M".to_string(),
            cpus: 1,
            disk_size: "2G".to_string(),
            data_size: "0".to_string(),
            image: "ubuntu-26.04.1".to_string(),
            hostname: String::new(),
            network: true,
            ssh_port: 0,
            created: String::new(),
            backend: "uml".to_string(),
            kernel: "auto".to_string(),
            kernel_args: String::new(),
            fast_io: false,
            io_cache_mb: 128,
            host_share: "off".to_string(),
            autostart: false,
            ready_timeout: 60,
            init: "/init".to_string(),
            env: Vec::new(),
            display_mode: "off".to_string(),
            display_size: "640x480".to_string(),
            display_x11: String::new(),
            gpu_mode: "off".to_string(),
            gpu_port: 0,
            gpu_token: "auto".to_string(),
            gpu_autostart: true,
            x11_enabled: false,
            x11_display: 0,
            dns: Vec::new(),
            forwards: Vec::new(),
            log_level: "info".to_string(),
            log_file: "auto".to_string(),
            migrated: false,
        }
    }
}

fn lower(s: &str) -> String {
    s.to_ascii_lowercase()
}

fn csv(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    for item in split(s, ',') {
        let v = trim(&item);
        if !v.is_empty() {
            out.push(v);
        }
    }
    out
}

fn truthy(s: &str) -> bool {
    let v = lower(&trim(s));
    v == "1" || v == "true" || v == "yes" || v == "on"
}

fn to_int(s: &str, fallback: i32) -> i32 {
    let t = trim(s);
    if t.is_empty() {
        return fallback;
    }
    match t.parse::<i64>() {
        Ok(v) if v >= i64::from(i32::MIN) && v <= i64::from(i32::MAX) => v as i32,
        _ => fallback,
    }
}

fn to_uint(s: &str, fallback: u32) -> u32 {
    let v = to_int(s, -1);
    if v < 0 {
        fallback
    } else {
        v as u32
    }
}

fn safe_name(s: &str) -> bool {
    if s.is_empty() || s.len() > 63 {
        return false;
    }
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
            continue;
        }
        return false;
    }
    true
}

fn join_csv(v: &[String]) -> String {
    join(v, ",")
}

fn json_escape(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out
}

fn json_array(v: &[String]) -> String {
    let mut out = String::from("[");
    for (i, item) in v.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!("\"{}\"", json_escape(item)));
    }
    out.push(']');
    out
}

fn write_kv(out: &mut String, key: &str, value: &str) {
    out.push_str(key);
    out.push('=');
    out.push_str(value);
    out.push('\n');
}

fn write_section(out: &mut String, name: &str) {
    out.push('[');
    out.push_str(name);
    out.push_str("]\n");
}

fn errno_text(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(n) => strerror(n),
        None => e.to_string(),
    }
}

fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    let parent = path.parent().unwrap_or(Path::new(""));
    if !parent.as_os_str().is_empty() && !parent.exists() && !ensure_dir(parent) {
        return Err(format!(
            "cannot create config directory: {}",
            parent.display()
        ));
    }

    let tmp = format!("{}.tmp.{}", path.display(), std::process::id());
    let tmp_path = Path::new(&tmp);
    let mut f = match std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        // The instance config can hold secrets (e.g. gpu.token), so keep it
        // private to the owner.
        .mode(0o600)
        .open(tmp_path)
    {
        Ok(f) => f,
        Err(e) => return Err(format!("cannot open temp config: {}", errno_text(&e))),
    };

    use std::io::Write;
    if let Err(e) = f.write_all(data) {
        drop(f);
        std::fs::remove_file(tmp_path).ok();
        return Err(format!("cannot write temp config: {}", errno_text(&e)));
    }
    // Some Android filesystems reject fsync on this path; the rename is still
    // atomic, so treat this as non-fatal (same as C++).
    f.sync_all().ok();
    let fd = f.into_raw_fd();
    if unsafe { close(fd) } != 0 {
        std::fs::remove_file(tmp_path).ok();
        return Err("cannot close temp config".to_string());
    }

    if let Err(e) = std::fs::rename(tmp_path, path) {
        std::fs::remove_file(tmp_path).ok();
        return Err(format!("cannot replace config: {}", errno_text(&e)));
    }

    if !parent.as_os_str().is_empty() {
        if let Ok(dfd) = std::fs::File::open(parent) {
            dfd.sync_all().ok();
        }
    }
    Ok(())
}

pub fn canonical_size(s: &str, fallback_unit: &str) -> String {
    let mut out = s.to_string();
    if out.len() >= 2 {
        let b = out.as_bytes();
        let unit = b[b.len() - 2].to_ascii_uppercase();
        let last = b[b.len() - 1].to_ascii_uppercase();
        if last == b'B' && matches!(unit, b'K' | b'M' | b'G' | b'T') {
            out.pop(); // KB/MB/GB/TB -> K/M/G/T
        }
    }
    if !out.is_empty() {
        let last = out.as_bytes()[out.len() - 1].to_ascii_uppercase();
        if matches!(last, b'K' | b'M' | b'G' | b'T') {
            out.pop();
            out.push(last as char);
        } else if !fallback_unit.is_empty() && out != "0" {
            let digits = out.bytes().all(|c| c.is_ascii_digit());
            if digits {
                out.push_str(fallback_unit);
            }
        }
    }
    out
}

pub fn valid_size(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let canonical = canonical_size(s, "");
    let mut digits = canonical.len();
    let last = canonical.as_bytes()[canonical.len() - 1];
    if matches!(last, b'K' | b'M' | b'G' | b'T') {
        digits -= 1;
    }
    if digits == 0 {
        return false;
    }
    canonical.as_bytes()[..digits]
        .iter()
        .all(|c| c.is_ascii_digit())
}

/// `WxH` with each side in 64..=4096 (the X11 window / virtio-gpu 2D range).
pub fn valid_display_size(s: &str) -> bool {
    let (w, h) = match s.split_once(['x', 'X']) {
        Some(v) => v,
        None => return false,
    };
    let parse = |v: &str| -> Option<u32> {
        if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        v.parse().ok()
    };
    match (parse(w), parse(h)) {
        (Some(w), Some(h)) => (64..=4096).contains(&w) && (64..=4096).contains(&h),
        _ => false,
    }
}

/// True when the display viewer should be started for this configuration.
pub fn display_enabled(c: &Config) -> bool {
    lower(&c.display_mode) != "off"
}

/// True when guest Vulkan forwarding is enabled (the daemon may still be
/// started manually when autostart is off).
pub fn gpu_enabled(c: &Config) -> bool {
    lower(&c.gpu_mode) != "off"
}

/// `auto` or 8-64 hexadecimal characters.
pub fn valid_gpu_token(s: &str) -> bool {
    let t = trim(s);
    if t.eq_ignore_ascii_case("auto") {
        return true;
    }
    (8..=64).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn load(path: &Path) -> Result<Config, String> {
    let mut found = false;
    let data = read_file(path, Some(&mut found));
    if !found {
        return Err(format!("no such container config: {}", path.display()));
    }

    let mut c = Config::default();
    let mut flat: HashMap<String, String> = HashMap::new();
    let mut keyed: HashMap<String, String> = HashMap::new();
    let mut forward_sections: Vec<(String, String)> = Vec::new();

    let mut section = String::new();
    let mut saw_section = false;
    for raw in split(&data, '\n') {
        let line = trim(&raw);
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = trim(&line[1..line.len() - 1]);
            saw_section = true;
            continue;
        }
        let eq = match line.find('=') {
            Some(i) => i,
            None => continue,
        };
        let key = trim(&line[..eq]);
        let value = trim(&line[eq + 1..]);
        if key.is_empty() {
            continue;
        }
        if section.is_empty() {
            flat.insert(key, value);
        } else if starts_with(&section, "forward.") {
            forward_sections.push((section.clone(), format!("{key}={value}")));
        } else {
            keyed.insert(format!("{section}.{key}"), value);
        }
    }

    let fget = |key: &str, fallback: &str| -> String {
        flat.get(key).cloned().unwrap_or_else(|| fallback.to_string())
    };
    let sget = |key: &str, fallback: &str| -> String {
        keyed.get(key).cloned().unwrap_or_else(|| fallback.to_string())
    };

    let version = to_int(
        &fget("schema_version", &sget("instance.schema_version", "")),
        1,
    );
    let legacy = !saw_section && version < 2;

    if legacy {
        c.schema_version = 1;
        c.migrated = true;
        c.name = fget("name", &c.name);
        c.mem = fget("mem", &c.mem);
        c.cpus = std::cmp::max(1, to_int(&fget("cpus", ""), c.cpus));
        c.disk_size = fget("disk_size", &c.disk_size);
        c.data_size = fget("data_size", &c.data_size);
        c.image = fget("image", &c.image);
        c.hostname = fget("hostname", &c.hostname);
        let net = lower(&fget("network", "1"));
        c.network = !(net == "0" || net == "false" || net == "off");
        c.ssh_port = to_int(&fget("ssh_port", ""), 0);
        c.created = fget("created", &c.created);
        return Ok(c);
    }

    c.schema_version = if version > 0 { version } else { 2 };
    c.name = sget("instance.name", &fget("name", &c.name));
    c.hostname = sget("instance.hostname", &fget("hostname", &c.hostname));
    c.image = sget("instance.image", &fget("image", &c.image));
    c.created = sget("instance.created", &fget("created", &c.created));

    c.mem = sget(
        "resources.memory",
        &sget("resources.mem", &fget("mem", &c.mem)),
    );
    c.cpus = std::cmp::max(
        1,
        to_int(&sget("resources.cpus", &fget("cpus", "")), c.cpus),
    );
    c.disk_size = sget(
        "resources.root_disk",
        &sget("resources.disk_size", &fget("disk_size", &c.disk_size)),
    );
    c.data_size = sget(
        "resources.data_disk",
        &sget("resources.data_size", &fget("data_size", &c.data_size)),
    );
    c.host_share = lower(&sget("resources.host_share", &c.host_share));

    c.backend = sget("backend.type", &c.backend);
    c.kernel = sget("backend.kernel", &c.kernel);
    c.kernel_args = sget("backend.kernel_args", &c.kernel_args);
    c.fast_io = truthy(&sget("backend.fast_io", "0"));
    c.io_cache_mb = to_uint(&sget("backend.io_cache", "128"), 128);

    let mode = sget("network.mode", "gvproxy");
    let enabled = sget("network.enabled", &fget("network", "1"));
    c.network = !(lower(&enabled) == "0"
        || lower(&enabled) == "false"
        || lower(&enabled) == "off");
    if lower(&mode) == "none" || lower(&mode) == "off" {
        c.network = false;
    }
    c.ssh_port = to_int(&sget("network.ssh_port", &fget("ssh_port", "")), 0);
    c.dns = csv(&sget(
        "network.dns",
        &join_csv(&util::host_dns_servers()),
    ));

    c.autostart = truthy(&sget("boot.autostart", "0"));
    c.ready_timeout = to_int(&sget("boot.ready_timeout", "60"), 60);
    c.init = sget("boot.init", &c.init);
    c.env = csv(&sget("boot.env", ""));

    c.display_mode = lower(&sget("display.mode", &c.display_mode));
    c.display_size = sget("display.size", &c.display_size);
    c.display_x11 = sget("display.x11_display", &c.display_x11);

    c.gpu_mode = lower(&sget("gpu.mode", &c.gpu_mode));
    c.gpu_port = to_int(&sget("gpu.port", "0"), 0);
    c.gpu_token = sget("gpu.token", &c.gpu_token);
    c.gpu_autostart = truthy(&sget("gpu.autostart", "1"));
    c.x11_enabled = truthy(&sget("x11.enabled", "0"));
    c.x11_display = to_int(&sget("x11.display", "0"), 0);

    c.log_level = sget("logging.level", &c.log_level);
    c.log_file = sget("logging.file", &c.log_file);

    let mut active_section = String::new();
    let mut rule = ForwardRule::default();
    let mut have_rule = false;
    for item in &forward_sections {
        if item.0 != active_section {
            if have_rule {
                if rule.name.is_empty() {
                    rule.name = format!("f{}", c.forwards.len() + 1);
                }
                c.forwards.push(rule.clone());
                rule = ForwardRule::default();
            }
            active_section = item.0.clone();
            rule.name = active_section["forward.".len()..].to_string();
            have_rule = true;
        }
        let eq = match item.1.find('=') {
            Some(i) => i,
            None => continue,
        };
        let key = trim(&item.1[..eq]);
        let value = trim(&item.1[eq + 1..]);
        if key == "host" {
            rule.host = value;
        } else if key == "host_port" {
            rule.host_port = to_int(&value, 0);
        } else if key == "guest_port" {
            rule.guest_port = to_int(&value, 0);
        } else if key == "proto" {
            rule.proto = lower(&value);
        }
    }
    if have_rule {
        if rule.name.is_empty() {
            rule.name = format!("f{}", c.forwards.len() + 1);
        }
        c.forwards.push(rule);
    }

    Ok(c)
}

pub fn serialize(c: &Config) -> String {
    let mut out = String::new();
    write_kv(&mut out, "schema_version", "2");

    write_section(&mut out, "instance");
    write_kv(&mut out, "name", &c.name);
    write_kv(&mut out, "hostname", &c.hostname);
    write_kv(&mut out, "image", &c.image);
    write_kv(&mut out, "created", &c.created);
    out.push('\n');

    write_section(&mut out, "resources");
    write_kv(&mut out, "memory", &c.mem);
    write_kv(&mut out, "cpus", &c.cpus.to_string());
    write_kv(&mut out, "root_disk", &c.disk_size);
    write_kv(&mut out, "data_disk", &c.data_size);
    // Default ("off") stays out of the file so existing configs are unchanged.
    if c.host_share.to_ascii_lowercase() != "off" {
        write_kv(&mut out, "host_share", &c.host_share);
    }
    out.push('\n');

    write_section(&mut out, "backend");
    write_kv(&mut out, "type", &c.backend);
    write_kv(&mut out, "kernel", &c.kernel);
    write_kv(&mut out, "kernel_args", &c.kernel_args);
    write_kv(&mut out, "fast_io", if c.fast_io { "1" } else { "0" });
    write_kv(&mut out, "io_cache", &c.io_cache_mb.to_string());
    out.push('\n');

    write_section(&mut out, "network");
    write_kv(&mut out, "mode", if c.network { "gvproxy" } else { "none" });
    write_kv(&mut out, "enabled", if c.network { "1" } else { "0" });
    write_kv(&mut out, "ssh_port", &c.ssh_port.to_string());
    write_kv(&mut out, "dns", &join_csv(&c.dns));
    out.push('\n');

    // Only non-default keys are written, and the whole section disappears at
    // the defaults so existing config files stay byte-identical.
    let display_off = lower(&c.display_mode) == "off";
    if !display_off || c.display_size != "640x480" || !c.display_x11.is_empty() {
        write_section(&mut out, "display");
        if !display_off {
            write_kv(&mut out, "mode", &c.display_mode);
        }
        if c.display_size != "640x480" {
            write_kv(&mut out, "size", &c.display_size);
        }
        if !c.display_x11.is_empty() {
            write_kv(&mut out, "x11_display", &c.display_x11);
        }
        out.push('\n');
    }

    let gpu_off = lower(&c.gpu_mode) == "off";
    let token_auto = lower(&c.gpu_token) == "auto";
    if !gpu_off || c.gpu_port != 0 || !token_auto || !c.gpu_autostart {
        write_section(&mut out, "gpu");
        if !gpu_off {
            write_kv(&mut out, "mode", &c.gpu_mode);
        }
        if c.gpu_port != 0 {
            write_kv(&mut out, "port", &c.gpu_port.to_string());
        }
        if !token_auto {
            write_kv(&mut out, "token", &c.gpu_token);
        }
        if !c.gpu_autostart {
            write_kv(&mut out, "autostart", "0");
        }
        out.push('\n');
    }
    if c.x11_enabled || c.x11_display != 0 {
        write_section(&mut out, "x11");
        if c.x11_enabled {
            write_kv(&mut out, "enabled", "1");
        }
        if c.x11_display != 0 {
            write_kv(&mut out, "display", &c.x11_display.to_string());
        }
        out.push('\n');
    }

    for r in &c.forwards {
        write_section(
            &mut out,
            &format!("forward.{}", if r.name.is_empty() { "rule" } else { &r.name }),
        );
        write_kv(&mut out, "host", &r.host);
        write_kv(&mut out, "host_port", &r.host_port.to_string());
        write_kv(&mut out, "guest_port", &r.guest_port.to_string());
        write_kv(&mut out, "proto", &r.proto);
        out.push('\n');
    }

    write_section(&mut out, "boot");
    write_kv(&mut out, "autostart", if c.autostart { "1" } else { "0" });
    write_kv(&mut out, "init", &c.init);
    write_kv(&mut out, "env", &join_csv(&c.env));
    write_kv(&mut out, "ready_timeout", &c.ready_timeout.to_string());
    out.push('\n');

    write_section(&mut out, "logging");
    write_kv(&mut out, "level", &c.log_level);
    write_kv(&mut out, "file", &c.log_file);
    out
}

pub fn to_json(c: &Config) -> String {
    let mut out = String::new();
    out.push_str(&format!("{{\"schema_version\":{}", c.schema_version));
    out.push_str(&format!(",\"name\":\"{}\"", json_escape(&c.name)));
    out.push_str(&format!(",\"hostname\":\"{}\"", json_escape(&c.hostname)));
    out.push_str(&format!(",\"image\":\"{}\"", json_escape(&c.image)));
    out.push_str(&format!(",\"created\":\"{}\"", json_escape(&c.created)));
    out.push_str(&format!(",\"memory\":\"{}\"", json_escape(&c.mem)));
    out.push_str(&format!(",\"cpus\":{}", c.cpus));
    out.push_str(&format!(",\"root_disk\":\"{}\"", json_escape(&c.disk_size)));
    out.push_str(&format!(",\"data_disk\":\"{}\"", json_escape(&c.data_size)));
    out.push_str(&format!(
        ",\"host_share\":\"{}\"",
        json_escape(&c.host_share)
    ));
    out.push_str(&format!(
        ",\"display_mode\":\"{}\"",
        json_escape(&c.display_mode)
    ));
    out.push_str(&format!(
        ",\"display_size\":\"{}\"",
        json_escape(&c.display_size)
    ));
    out.push_str(&format!(
        ",\"display_x11\":\"{}\"",
        json_escape(&c.display_x11)
    ));
    out.push_str(&format!(
        ",\"gpu_mode\":\"{}\"",
        json_escape(&c.gpu_mode)
    ));
    out.push_str(&format!(",\"gpu_port\":{}", c.gpu_port));
    out.push_str(&format!(
        ",\"gpu_token\":\"{}\"",
        json_escape(&c.gpu_token)
    ));
    out.push_str(&format!(
        ",\"gpu_autostart\":{}",
        if c.gpu_autostart { "true" } else { "false" }
    ));
    out.push_str(&format!(
        ",\"x11_enabled\":{}",
        if c.x11_enabled { "true" } else { "false" }
    ));
    out.push_str(&format!(",\"x11_display\":{}", c.x11_display));
    out.push_str(&format!(",\"backend\":\"{}\"", json_escape(&c.backend)));
    out.push_str(&format!(",\"kernel\":\"{}\"", json_escape(&c.kernel)));
    out.push_str(&format!(
        ",\"kernel_args\":\"{}\"",
        json_escape(&c.kernel_args)
    ));
    out.push_str(&format!(
        ",\"fast_io\":{}",
        if c.fast_io { "true" } else { "false" }
    ));
    out.push_str(&format!(",\"io_cache_mb\":{}", c.io_cache_mb));
    out.push_str(&format!(
        ",\"network\":{}",
        if c.network { "true" } else { "false" }
    ));
    out.push_str(&format!(",\"ssh_port\":{}", c.ssh_port));
    out.push_str(&format!(",\"dns\":{}", json_array(&c.dns)));
    out.push_str(&format!(
        ",\"autostart\":{}",
        if c.autostart { "true" } else { "false" }
    ));
    out.push_str(&format!(",\"init\":\"{}\"", json_escape(&c.init)));
    out.push_str(&format!(",\"env\":{}", json_array(&c.env)));
    out.push_str(&format!(",\"ready_timeout\":{}", c.ready_timeout));
    out.push_str(&format!(
        ",\"log_level\":\"{}\"",
        json_escape(&c.log_level)
    ));
    out.push_str(&format!(",\"log_file\":\"{}\"", json_escape(&c.log_file)));
    out.push_str(",\"forwards\":[");
    for (i, r) in c.forwards.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!("{{\"name\":\"{}\"", json_escape(&r.name)));
        out.push_str(&format!(",\"host\":\"{}\"", json_escape(&r.host)));
        out.push_str(&format!(",\"host_port\":{}", r.host_port));
        out.push_str(&format!(",\"guest_port\":{}", r.guest_port));
        out.push_str(&format!(",\"proto\":\"{}\"}}", json_escape(&r.proto)));
    }
    out.push_str("]}");
    out
}

pub fn save(path: &Path, c: &Config) -> Result<(), String> {
    atomic_write(path, serialize(c).as_bytes())
}

pub fn validate(c: &Config) -> Vec<String> {
    let mut errors = Vec::new();
    if !safe_name(&c.name) {
        errors.push("instance name must be 1-63 safe characters".to_string());
    }
    if !valid_size(&c.mem) || c.mem == "0" {
        errors.push(format!("invalid memory size: {}", c.mem));
    }
    if !valid_size(&c.disk_size) || c.disk_size == "0" {
        errors.push(format!("invalid root disk size: {}", c.disk_size));
    }
    if !valid_size(&c.data_size) {
        errors.push(format!("invalid data disk size: {}", c.data_size));
    }
    if c.cpus < 1 || c.cpus > 64 {
        errors.push("cpus must be between 1 and 64".to_string());
    }
    if c.ssh_port < 0 || (c.ssh_port != 0 && (c.ssh_port < 1024 || c.ssh_port > 65535)) {
        errors.push("ssh port must be between 1024 and 65535 or 0 for auto".to_string());
    }
    if c.backend != "uml" {
        errors.push(format!("backend '{}' is not available yet", c.backend));
    }
    if c.io_cache_mb < 8 || c.io_cache_mb > 4096 {
        errors.push("io_cache must be between 8 and 4096 MB".to_string());
    }
    // Case-insensitive like load(), which lowercases the stored value.
    let host_share = lower(&c.host_share);
    if host_share != "off" && host_share != "on" && host_share != "auto" {
        errors.push(format!(
            "host_share must be off, on or auto: {}",
            c.host_share
        ));
    }
    if c.ready_timeout < 1 || c.ready_timeout > 3600 {
        errors.push("ready_timeout must be between 1 and 3600 seconds".to_string());
    }
    // display.mode is case-insensitive like load(), which lowercases it.
    let display_mode = lower(&c.display_mode);
    if display_mode != "off" && display_mode != "gpu" && display_mode != "thin" {
        errors.push(format!(
            "display.mode must be off, gpu or thin: {}",
            c.display_mode
        ));
    }
    if !valid_display_size(&c.display_size) {
        errors.push(format!(
            "display.size must be WxH with sides 64-4096: {}",
            c.display_size
        ));
    }
    // The X11 target ends up in argv, so keep it free of separators.
    if c.display_x11.contains(' ') || c.display_x11.contains(',') {
        errors.push("display.x11_display must not contain spaces or commas".to_string());
    }
    // gpu.mode is case-insensitive like load(), which lowercases it.
    let gpu_mode = lower(&c.gpu_mode);
    if gpu_mode != "off" && gpu_mode != "vulkan" {
        errors.push(format!("gpu.mode must be off or vulkan: {}", c.gpu_mode));
    }
    if c.gpu_port < 0 || c.gpu_port > 65535 {
        errors.push("gpu.port must be between 0 and 65535".to_string());
    }
    if !valid_gpu_token(&c.gpu_token) {
        errors.push("gpu.token must be auto or 8-64 hex characters".to_string());
    }
    if c.x11_display < 0 || c.x11_display > 99 {
        errors.push("x11.display must be between 0 and 99".to_string());
    }
    if !c.init.is_empty() && !c.init.starts_with('/') {
        errors.push("boot.init must be an absolute path".to_string());
    }
    for (i, r) in c.forwards.iter().enumerate() {
        let prefix = format!("forward[{}]: ", i + 1);
        if r.host.is_empty() {
            errors.push(format!("{prefix}host is empty"));
        }
        if r.host_port < 1024 || r.host_port > 65535 {
            errors.push(format!(
                "{prefix}host_port must be 1024-65535 (unprivileged only)"
            ));
        }
        if r.guest_port < 1 || r.guest_port > 65535 {
            errors.push(format!("{prefix}guest_port must be 1-65535"));
        }
        // tcp and udp map onto gvproxy directly; http is accepted as a
        // user-facing label and is forwarded over TCP.
        let proto = lower(&r.proto);
        if proto != "tcp" && proto != "udp" && proto != "http" {
            errors.push(format!("{prefix}proto must be tcp, udp or http: {}", r.proto));
        }
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("uml4t-cfg-{tag}-{}", std::process::id()));
        std::fs::remove_dir_all(&d).ok();
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn canonical_size_cases() {
        assert_eq!(canonical_size("512MB", ""), "512M");
        assert_eq!(canonical_size("2GB", ""), "2G");
        assert_eq!(canonical_size("1kb", ""), "1K");
        assert_eq!(canonical_size("4", "G"), "4G");
        assert_eq!(canonical_size("4", ""), "4");
        assert_eq!(canonical_size("0", "G"), "0");
        assert_eq!(canonical_size("128m", ""), "128M");
        assert_eq!(canonical_size("", "G"), "");
    }

    #[test]
    fn valid_size_cases() {
        assert!(valid_size("512M"));
        assert!(valid_size("2G"));
        assert!(valid_size("0"));
        assert!(valid_size("123"));
        assert!(!valid_size(""));
        assert!(!valid_size("G"));
        assert!(!valid_size("12X"));
        assert!(!valid_size("M5"));
    }

    #[test]
    fn v2_roundtrip() {
        let dir = tmpdir("roundtrip");
        let mut c = Config::default();
        c.name = "dev".to_string();
        c.hostname = "sm-x230".to_string();
        c.created = "2026-12-12T00:00:00Z".to_string();
        c.mem = "1G".to_string();
        c.cpus = 4;
        c.disk_size = "8G".to_string();
        c.data_size = "1G".to_string();
        c.network = false;
        c.ssh_port = 2222;
        c.fast_io = true;
        c.io_cache_mb = 256;
        c.dns = vec!["1.1.1.1".to_string(), "8.8.8.8".to_string()];
        c.env = vec!["A=1".to_string(), "B=two".to_string()];
        c.forwards.push(ForwardRule {
            name: "web".to_string(),
            host: "127.0.0.1".to_string(),
            host_port: 8080,
            guest_port: 80,
            proto: "tcp".to_string(),
        });
        let p = dir.join("dev.ini");
        save(&p, &c).unwrap();
        let got = load(&p).unwrap();
        assert!(!got.migrated);
        assert_eq!(got, c);
        // The file on disk is exactly serialize().
        assert_eq!(std::fs::read_to_string(&p).unwrap(), serialize(&c));
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        // The config can hold secrets, so the intended mode is private 0600.
        // open(2) masks the requested mode with the process umask, which can
        // only clear bits: owner rw must be set and nothing else (group,
        // other, exec) may ever be, independent of the umask.
        assert_eq!(mode & 0o600, 0o600);
        assert_eq!(mode & !0o600, 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn legacy_flat_migration() {
        let dir = tmpdir("legacy");
        let p = dir.join("old.ini");
        std::fs::write(
            &p,
            "name=old\nmem=1G\ncpus=2\ndisk_size=4G\nnetwork=0\nssh_port=2222\nhostname=Foo\ncreated=x\n",
        )
        .unwrap();
        let c = load(&p).unwrap();
        assert!(c.migrated);
        assert_eq!(c.schema_version, 1);
        assert_eq!(c.name, "old");
        assert_eq!(c.mem, "1G");
        assert_eq!(c.cpus, 2);
        assert_eq!(c.disk_size, "4G");
        assert!(!c.network);
        assert_eq!(c.ssh_port, 2222);
        assert_eq!(c.hostname, "Foo");
        assert_eq!(c.created, "x");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_config_is_error() {
        let err = load(Path::new("/nonexistent/uml4t-test.ini")).unwrap_err();
        assert!(err.starts_with("no such container config: "), "{err}");
    }

    #[test]
    fn to_json_golden() {
        let mut c = Config::default();
        c.name = "dev".to_string();
        assert_eq!(
            to_json(&c),
            "{\"schema_version\":2,\"name\":\"dev\",\"hostname\":\"\",\"image\":\"ubuntu-26.04.1\",\"created\":\"\",\"memory\":\"512M\",\"cpus\":1,\"root_disk\":\"2G\",\"data_disk\":\"0\",\"host_share\":\"off\",\"display_mode\":\"off\",\"display_size\":\"640x480\",\"display_x11\":\"\",\"gpu_mode\":\"off\",\"gpu_port\":0,\"gpu_token\":\"auto\",\"gpu_autostart\":true,\"x11_enabled\":false,\"x11_display\":0,\"backend\":\"uml\",\"kernel\":\"auto\",\"kernel_args\":\"\",\"fast_io\":false,\"io_cache_mb\":128,\"network\":true,\"ssh_port\":0,\"dns\":[],\"autostart\":false,\"init\":\"/init\",\"env\":[],\"ready_timeout\":60,\"log_level\":\"info\",\"log_file\":\"auto\",\"forwards\":[]}"
        );
    }

    #[test]
    fn json_escaping() {
        let mut c = Config::default();
        c.name = "a\"b\\c\nd\te".to_string();
        let j = to_json(&c);
        assert!(j.contains("\"name\":\"a\\\"b\\\\c\\nd\\te\""), "{j}");
    }

    #[test]
    fn serialize_layout() {
        let mut c = Config::default();
        c.name = "dev".to_string();
        let s = serialize(&c);
        assert!(s.starts_with("schema_version=2\n[instance]\nname=dev\n"));
        assert!(s.contains("[resources]\nmemory=512M\ncpus=1\nroot_disk=2G\ndata_disk=0\n\n"));
        assert!(s.ends_with("[logging]\nlevel=info\nfile=auto\n"));
    }

    #[test]
    fn host_share_serializes_only_when_enabled() {
        let dir = tmpdir("host-share");
        let mut c = Config::default();
        c.name = "dev".to_string();
        // Default: absent from the file, byte-identical to the old layout.
        assert!(!serialize(&c).contains("host_share"));
        c.host_share = "on".to_string();
        let s = serialize(&c);
        assert!(s.contains("[resources]\nmemory=512M\ncpus=1\nroot_disk=2G\ndata_disk=0\nhost_share=on\n"), "{s}");
        let p = dir.join("dev.ini");
        save(&p, &c).unwrap();
        assert_eq!(load(&p).unwrap(), c);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn host_share_load_defaults_and_normalizes() {
        let dir = tmpdir("host-share-load");
        let p = dir.join("c.ini");
        let mut c = Config::default();
        c.name = "dev".to_string();
        save(&p, &c).unwrap();
        assert_eq!(load(&p).unwrap().host_share, "off");
        let text = std::fs::read_to_string(&p).unwrap();
        std::fs::write(&p, text.replace("data_disk=0\n", "data_disk=0\nhost_share=ON\n")).unwrap();
        assert_eq!(load(&p).unwrap().host_share, "on");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn host_share_validation() {
        let mut c = Config::default();
        c.name = "ok".to_string();
        for good in ["off", "on", "auto", "ON", "Auto"] {
            c.host_share = good.to_string();
            assert!(validate(&c).is_empty(), "{good}: {:?}", validate(&c));
        }
        for bad in ["yes", "/tmp", "", "off,on"] {
            c.host_share = bad.to_string();
            let e = validate(&c);
            assert!(
                e.iter().any(|m| m.starts_with("host_share must be")),
                "{bad}: {e:?}"
            );
        }
    }

    #[test]
    fn display_roundtrip_and_defaults_omitted() {
        let dir = tmpdir("display");
        let mut c = Config::default();
        c.name = "dev".to_string();
        let p = dir.join("dev.ini");
        save(&p, &c).unwrap();
        // Defaults: no [display] section at all, old configs stay byte-identical.
        assert!(!serialize(&c).contains("[display]"), "{}", serialize(&c));
        assert!(!std::fs::read_to_string(&p).unwrap().contains("display"));

        c.display_mode = "gpu".to_string();
        c.display_size = "800x600".to_string();
        c.display_x11 = "1".to_string();
        save(&p, &c).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.contains("[display]\nmode=gpu\nsize=800x600\nx11_display=1\n\n"),
            "{text}"
        );
        assert_eq!(load(&p).unwrap(), c);

        // A mode-only section keeps the other keys out of the file.
        let mut c = Config::default();
        c.name = "dev".to_string();
        c.display_mode = "thin".to_string();
        let s = serialize(&c);
        assert!(s.contains("[display]\nmode=thin\n\n"), "{s}");
        assert!(!s.contains("size="), "{s}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn display_load_normalizes_mode() {
        let dir = tmpdir("display-load");
        let p = dir.join("c.ini");
        let mut c = Config::default();
        c.name = "dev".to_string();
        save(&p, &c).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        std::fs::write(
            &p,
            text.replace(
                "[network]",
                "[display]\nmode=GPU\nsize=1024x768\nx11_display=:0\n\n[network]",
            ),
        )
        .unwrap();
        let got = load(&p).unwrap();
        assert_eq!(got.display_mode, "gpu");
        assert_eq!(got.display_size, "1024x768");
        assert_eq!(got.display_x11, ":0");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn display_validation() {
        let mut c = Config::default();
        c.name = "ok".to_string();
        for good in ["off", "gpu", "thin", "GPU"] {
            c.display_mode = good.to_string();
            assert!(validate(&c).is_empty(), "{good}: {:?}", validate(&c));
        }
        for bad in ["on", "wayland", ""] {
            c.display_mode = bad.to_string();
            let e = validate(&c);
            assert!(
                e.iter().any(|m| m.starts_with("display.mode must be")),
                "{bad}: {e:?}"
            );
        }
        c.display_mode = "gpu".to_string();
        for good in ["64x64", "640x480", "4096x4096", "800X600"] {
            c.display_size = good.to_string();
            assert!(validate(&c).is_empty(), "{good}: {:?}", validate(&c));
        }
        for bad in ["", "640", "640x", "x480", "63x480", "640x4097", "axb", "640 x480"] {
            c.display_size = bad.to_string();
            let e = validate(&c);
            assert!(
                e.iter().any(|m| m.starts_with("display.size must be")),
                "{bad}: {e:?}"
            );
        }
        c.display_size = "640x480".to_string();
        c.display_x11 = "/tmp/.X11-unix/X0".to_string();
        assert!(validate(&c).is_empty(), "{:?}", validate(&c));
        for bad in ["a b", "a,b"] {
            c.display_x11 = bad.to_string();
            let e = validate(&c);
            assert!(
                e.iter().any(|m| m.starts_with("display.x11_display")),
                "{bad}: {e:?}"
            );
        }
    }

    #[test]
    fn gpu_roundtrip_and_defaults_omitted() {
        let dir = tmpdir("gpu");
        let mut c = Config::default();
        c.name = "dev".to_string();
        let p = dir.join("dev.ini");
        save(&p, &c).unwrap();
        // Defaults: no [gpu] section at all, old configs stay byte-identical.
        assert!(!serialize(&c).contains("[gpu]"), "{}", serialize(&c));
        let got = load(&p).unwrap();
        assert_eq!(got.gpu_mode, "off");
        assert_eq!(got.gpu_port, 0);
        assert_eq!(got.gpu_token, "auto");
        assert!(got.gpu_autostart);
        assert!(!gpu_enabled(&got));

        c.gpu_mode = "vulkan".to_string();
        c.gpu_port = 9500;
        c.gpu_token = "0123456789abcdef".to_string();
        c.gpu_autostart = false;
        save(&p, &c).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.contains("[gpu]\nmode=vulkan\nport=9500\ntoken=0123456789abcdef\nautostart=0\n\n"),
            "{text}"
        );
        assert_eq!(load(&p).unwrap(), c);
        assert!(gpu_enabled(&c));

        // A mode-only section keeps the other keys out of the file.
        let mut d = Config::default();
        d.name = "dev".to_string();
        d.gpu_mode = "vulkan".to_string();
        let s = serialize(&d);
        assert!(s.contains("[gpu]\nmode=vulkan\n\n"), "{s}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn gpu_load_normalizes_and_parses() {
        let dir = tmpdir("gpu-load");
        let p = dir.join("c.ini");
        let mut c = Config::default();
        c.name = "dev".to_string();
        save(&p, &c).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        std::fs::write(
            &p,
            text.replace(
                "[network]",
                "[gpu]\nmode=VULKAN\nport=7000\ntoken=ABCDEF01\nautostart=0\n\n[network]",
            ),
        )
        .unwrap();
        let got = load(&p).unwrap();
        assert_eq!(got.gpu_mode, "vulkan");
        assert_eq!(got.gpu_port, 7000);
        assert_eq!(got.gpu_token, "ABCDEF01");
        assert!(!got.gpu_autostart);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn gpu_validation() {
        let mut c = Config::default();
        c.name = "ok".to_string();
        for good in ["off", "vulkan", "VULKAN"] {
            c.gpu_mode = good.to_string();
            assert!(validate(&c).is_empty(), "{good}: {:?}", validate(&c));
        }
        for bad in ["on", "venus", ""] {
            c.gpu_mode = bad.to_string();
            let e = validate(&c);
            assert!(
                e.iter().any(|m| m.starts_with("gpu.mode must be")),
                "{bad}: {e:?}"
            );
        }
        c.gpu_mode = "vulkan".to_string();
        for good in [0, 1, 9500, 65535] {
            c.gpu_port = good;
            assert!(validate(&c).is_empty(), "{good}: {:?}", validate(&c));
        }
        for bad in [-1, 65536] {
            c.gpu_port = bad;
            let e = validate(&c);
            assert!(
                e.iter().any(|m| m.starts_with("gpu.port must be")),
                "{bad}: {e:?}"
            );
        }
        c.gpu_port = 0;
        for good in ["auto", "AUTO", "0123456789abcdef", "deadBEEF"] {
            c.gpu_token = good.to_string();
            assert!(validate(&c).is_empty(), "{good}: {:?}", validate(&c));
        }
        let too_long = "a".repeat(65);
        for bad in ["", "short", "zzzzzzzz", too_long.as_str()] {
            c.gpu_token = bad.to_string();
            let e = validate(&c);
            assert!(
                e.iter().any(|m| m.starts_with("gpu.token must be")),
                "{bad}: {e:?}"
            );
        }
        c.gpu_token = "auto".to_string();
        assert!(valid_gpu_token("auto"));
        assert!(valid_gpu_token("01234567"));
        assert!(!valid_gpu_token("0123456"));
        assert!(!valid_gpu_token("not-hex!"));
    }

    #[test]
    fn x11_roundtrip_and_defaults_omitted() {
        let dir = tmpdir("x11");
        let mut c = Config::default();
        c.name = "dev".to_string();
        let p = dir.join("dev.ini");
        save(&p, &c).unwrap();
        assert!(!serialize(&c).contains("[x11]"), "{}", serialize(&c));
        let got = load(&p).unwrap();
        assert!(!got.x11_enabled);
        assert_eq!(got.x11_display, 0);

        c.x11_enabled = true;
        c.x11_display = 2;
        save(&p, &c).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("[x11]\nenabled=1\ndisplay=2\n\n"), "{text}");
        assert_eq!(load(&p).unwrap(), c);

        // A display-only section keeps enabled out of the file.
        let mut d = Config::default();
        d.name = "dev".to_string();
        d.x11_display = 5;
        let s = serialize(&d);
        assert!(s.contains("[x11]\ndisplay=5\n\n"), "{s}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn x11_validation() {
        let mut c = Config::default();
        c.name = "ok".to_string();
        for good in [0, 1, 99] {
            c.x11_display = good;
            assert!(validate(&c).is_empty(), "{good}: {:?}", validate(&c));
        }
        for bad in [-1, 100] {
            c.x11_display = bad;
            let e = validate(&c);
            assert!(
                e.iter().any(|m| m.starts_with("x11.display must be")),
                "{bad}: {e:?}"
            );
        }
    }

    #[test]
    fn gpu_and_x11_do_not_change_kernel_argv() {
        let store = crate::store::Store::from_root(PathBuf::from("/tmp/u4t-gpu-kernel-argv"));
        let mut c = Config::default();
        c.name = "dev".to_string();
        let base = store.kernel_argv(&c);
        c.gpu_mode = "vulkan".to_string();
        c.gpu_port = 9500;
        c.gpu_token = "0123456789abcdef".to_string();
        c.x11_enabled = true;
        c.x11_display = 1;
        assert_eq!(store.kernel_argv(&c), base);
    }

    #[test]
    fn validate_errors() {
        let mut c = Config::default();
        c.name = "bad name".to_string();
        c.mem = "0".to_string();
        c.cpus = 0;
        c.ssh_port = 22;
        c.backend = "qemu".to_string();
        c.io_cache_mb = 4;
        c.ready_timeout = 0;
        c.init = "init".to_string();
        c.forwards.push(ForwardRule {
            name: String::new(),
            host: String::new(),
            host_port: 80,
            guest_port: 0,
            proto: "sctp".to_string(),
        });
        let e = validate(&c);
        assert!(e.contains(&"instance name must be 1-63 safe characters".to_string()));
        assert!(e.contains(&"invalid memory size: 0".to_string()));
        assert!(e.contains(&"cpus must be between 1 and 64".to_string()));
        assert!(e.contains(&"ssh port must be between 1024 and 65535 or 0 for auto".to_string()));
        assert!(e.contains(&"backend 'qemu' is not available yet".to_string()));
        assert!(e.contains(&"io_cache must be between 8 and 4096 MB".to_string()));
        assert!(e.contains(&"ready_timeout must be between 1 and 3600 seconds".to_string()));
        assert!(e.contains(&"boot.init must be an absolute path".to_string()));
        assert!(e.contains(&"forward[1]: host is empty".to_string()));
        assert!(e.contains(&"forward[1]: host_port must be 1024-65535 (unprivileged only)".to_string()));
        assert!(e.contains(&"forward[1]: guest_port must be 1-65535".to_string()));
        assert!(e.contains(&"forward[1]: proto must be tcp, udp or http: sctp".to_string()));
        assert_eq!(validate(&{
            let mut d = Config::default();
            d.name = "ok".to_string();
            d
        }), Vec::<String>::new());
    }

    #[test]
    fn forward_proto_validation_and_transport() {
        let mut c = Config::default();
        c.name = "ok".to_string();
        c.forwards.push(ForwardRule {
            name: "f1".to_string(),
            host: "127.0.0.1".to_string(),
            host_port: 8080,
            guest_port: 80,
            proto: "tcp".to_string(),
        });
        for good in ["tcp", "udp", "http", "UDP", "Http"] {
            c.forwards[0].proto = good.to_string();
            assert!(validate(&c).is_empty(), "{good}: {:?}", validate(&c));
        }
        for bad in ["", "sctp", "tcpp"] {
            c.forwards[0].proto = bad.to_string();
            let e = validate(&c);
            assert!(
                e.iter().any(|m| m.starts_with("forward[1]: proto must be")),
                "{bad}: {e:?}"
            );
        }
        // http is a label for TCP; udp is its own transport.
        c.forwards[0].proto = "http".to_string();
        assert_eq!(c.forwards[0].transport(), "tcp");
        c.forwards[0].proto = "TCP".to_string();
        assert_eq!(c.forwards[0].transport(), "tcp");
        c.forwards[0].proto = "udp".to_string();
        assert_eq!(c.forwards[0].transport(), "udp");
    }

    #[test]
    fn forward_proto_load_normalizes_case() {
        let dir = tmpdir("proto-case");
        let p = dir.join("dev.ini");
        let mut c = Config::default();
        c.name = "dev".to_string();
        c.forwards.push(ForwardRule {
            name: "f1".to_string(),
            host: "127.0.0.1".to_string(),
            host_port: 8080,
            guest_port: 80,
            proto: "tcp".to_string(),
        });
        save(&p, &c).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        std::fs::write(&p, text.replace("proto=tcp", "proto=UDP")).unwrap();
        assert_eq!(load(&p).unwrap().forwards[0].proto, "udp");
        std::fs::remove_dir_all(&dir).ok();
    }
}
