//! Command registry, aliases, help texts and shell completion.

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::arch;
use crate::util::{accent, banner_text, bold, dim};

static JSON: AtomicBool = AtomicBool::new(false);
static QUIET: AtomicBool = AtomicBool::new(false);
static VERBOSE: AtomicBool = AtomicBool::new(false);
static DRY_RUN: AtomicBool = AtomicBool::new(false);

pub fn json() -> bool {
    JSON.load(Ordering::Relaxed)
}
pub fn set_json(v: bool) {
    JSON.store(v, Ordering::Relaxed);
}
pub fn quiet() -> bool {
    QUIET.load(Ordering::Relaxed)
}
pub fn set_quiet(v: bool) {
    QUIET.store(v, Ordering::Relaxed);
}
pub fn verbose() -> bool {
    VERBOSE.load(Ordering::Relaxed)
}
pub fn set_verbose(v: bool) {
    VERBOSE.store(v, Ordering::Relaxed);
}
pub fn dry_run() -> bool {
    DRY_RUN.load(Ordering::Relaxed)
}
pub fn set_dry_run(v: bool) {
    DRY_RUN.store(v, Ordering::Relaxed);
}

pub struct Command {
    pub canonical: &'static str,
    pub group: &'static str,
    pub aliases: &'static str, // space-separated
    pub summary: &'static str,
}

pub static COMMANDS: &[Command] = &[
    Command { canonical: "setup", group: "system", aliases: "", summary: "fetch and verify runtime assets" },
    Command { canonical: "doctor", group: "system", aliases: "", summary: "check store and runtime health" },
    Command { canonical: "version", group: "system", aliases: "-v -V", summary: "print version" },
    Command { canonical: "completion", group: "system", aliases: "", summary: "generate shell completion" },
    Command { canonical: "__complete", group: "system", aliases: "", summary: "internal completion helper" },
    Command { canonical: "__x11proxy", group: "system", aliases: "", summary: "internal X11 TCP bridge" },
    Command { canonical: "__bench-hostfs", group: "system", aliases: "", summary: "internal hostfs mmap benchmark" },
    Command { canonical: "__tcp-echo", group: "system", aliases: "", summary: "" },
    Command { canonical: "__unix-echo", group: "system", aliases: "", summary: "" },
    Command { canonical: "__gpu-probe", group: "system", aliases: "", summary: "" },
    Command { canonical: "__vk-daemon", group: "system", aliases: "", summary: "" },
    Command { canonical: "__presenter", group: "system", aliases: "", summary: "" },
    Command { canonical: "__display-selftest", group: "system", aliases: "", summary: "" },
    Command { canonical: "__display-viewer", group: "system", aliases: "", summary: "" },
    Command { canonical: "create", group: "instance", aliases: "new", summary: "create a container" },
    Command { canonical: "list", group: "instance", aliases: "ls ps", summary: "list containers" },
    Command { canonical: "info", group: "instance", aliases: "inspect", summary: "inspect a container" },
    Command { canonical: "stats", group: "instance", aliases: "", summary: "runtime and storage statistics" },
    Command { canonical: "run", group: "instance", aliases: "", summary: "boot in the foreground" },
    Command { canonical: "start", group: "instance", aliases: "", summary: "boot detached" },
    Command { canonical: "stop", group: "instance", aliases: "", summary: "stop a container" },
    Command { canonical: "restart", group: "instance", aliases: "", summary: "restart a container" },
    Command { canonical: "console", group: "instance", aliases: "attach shell", summary: "attach to the console" },
    Command { canonical: "ssh", group: "instance", aliases: "", summary: "SSH into a container" },
    Command { canonical: "x11", group: "instance", aliases: "", summary: "share the host X server with a container" },
    Command { canonical: "display", group: "instance", aliases: "", summary: "host GPU display viewer for a container" },
    Command { canonical: "exec", group: "instance", aliases: "", summary: "run a command in a container" },
    Command { canonical: "logs", group: "instance", aliases: "log", summary: "show the console log" },
    Command { canonical: "rename", group: "instance", aliases: "mv", summary: "rename a container" },
    Command { canonical: "reset", group: "instance", aliases: "", summary: "rebuild a rootfs" },
    Command { canonical: "repair", group: "instance", aliases: "", summary: "repair guest init and ext4 problems" },
    Command { canonical: "rm", group: "instance", aliases: "remove delete", summary: "delete a container" },
    Command { canonical: "export", group: "instance", aliases: "", summary: "export an instance as tar.gz" },
    Command { canonical: "import", group: "instance", aliases: "", summary: "import an instance from tar.gz" },
    Command { canonical: "backup", group: "instance", aliases: "", summary: "create a timestamped backup" },
    Command { canonical: "restore", group: "instance", aliases: "", summary: "restore from a backup archive" },
    Command { canonical: "config-show", group: "config", aliases: "show", summary: "show configuration" },
    Command { canonical: "config-edit", group: "config", aliases: "edit", summary: "edit configuration" },
    Command { canonical: "config-get", group: "config", aliases: "get", summary: "read one setting" },
    Command { canonical: "config-set", group: "config", aliases: "set", summary: "change one setting" },
    Command { canonical: "config-reset", group: "config", aliases: "reset", summary: "reset configuration" },
    Command { canonical: "config-validate", group: "config", aliases: "validate", summary: "validate configuration" },
    Command { canonical: "config-migrate", group: "config", aliases: "migrate", summary: "migrate legacy config" },
    Command { canonical: "config", group: "config", aliases: "", summary: "configuration management" },
    Command { canonical: "profile-list", group: "profile", aliases: "list", summary: "list profiles" },
    Command { canonical: "profile-show", group: "profile", aliases: "show", summary: "show a profile" },
    Command { canonical: "profile-save", group: "profile", aliases: "save", summary: "save an instance as a profile" },
    Command { canonical: "profile-apply", group: "profile", aliases: "apply", summary: "apply a profile to an instance" },
    Command { canonical: "profile-delete", group: "profile", aliases: "delete", summary: "delete a saved profile" },
    Command { canonical: "profile", group: "profile", aliases: "", summary: "profiles and presets" },
    Command { canonical: "network-inspect", group: "network", aliases: "inspect", summary: "inspect guest networking" },
    Command { canonical: "network-dns", group: "network", aliases: "dns", summary: "set guest DNS servers" },
    Command { canonical: "network-forward-add", group: "network", aliases: "add", summary: "add a host-to-guest forward" },
    Command { canonical: "network-forward-list", group: "network", aliases: "list", summary: "list port forwards" },
    Command { canonical: "network-forward-rm", group: "network", aliases: "rm", summary: "remove a port forward" },
    Command { canonical: "network", group: "network", aliases: "", summary: "network inspection and forwards" },
    Command { canonical: "storage-usage", group: "storage", aliases: "usage", summary: "show store and instance disk usage" },
    Command { canonical: "storage-grow", group: "storage", aliases: "grow", summary: "grow an ext4 disk image" },
    Command { canonical: "storage", group: "storage", aliases: "", summary: "storage management" },
    Command { canonical: "backend", group: "backend", aliases: "", summary: "execution backend selection (planned)" },
];

pub fn commands() -> &'static [Command] {
    COMMANDS
}

fn words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let b = s.as_bytes();
    while i < b.len() {
        while i < b.len() && b[i] == b' ' {
            i += 1;
        }
        let start = i;
        while i < b.len() && b[i] != b' ' {
            i += 1;
        }
        if i > start {
            out.push(s[start..i].to_string());
        }
    }
    out
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a = a.as_bytes();
    let b = b.as_bytes();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            cur[j] = (cur[j - 1] + 1).min(prev[j] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

pub fn is_group(s: &str) -> bool {
    const GROUPS: [&str; 7] = [
        "system", "instance", "config", "profile", "network", "storage", "backend",
    ];
    GROUPS.contains(&s)
}

pub fn help_for(c: &str) -> String {
    match c {
        "setup" => "Usage: uml4t setup [--force] [--github-ip[=IP]] [--github-proxy[=PREFIX]]\n\
Download and verify runtime assets, then prepare the Ubuntu base rootfs.\n\
  --force                 rebuild the base even when it is already prepared\n\
  --github-ip[=IP]        reach GitHub through a pinned address (default: bundled pool)\n\
  --github-proxy[=PREFIX] fetch GitHub assets through a proxy (default: https://githubproxy.cc/)\n".to_string(),
        "doctor" => "Usage: uml4t doctor\n\
Check store paths, asset checksums, guest patches and host prerequisites.\n".to_string(),
        "completion" => "Usage: uml4t completion bash|zsh|fish\n\
Print a shell completion script to stdout.\n".to_string(),
        "version" => "Usage: uml4t version\n\
Print the manager version and runtime summary.\n".to_string(),
        "create" => concat!(
            "Usage: uml4t create <name> [options]\n",
            "Create a persistent container from the prepared base rootfs.\n",
            "  -m, --mem <size>       guest RAM (default 512M)\n",
            "  -c, --cpus <n>         guest CPUs, 1-64 (default 1)\n",
            "  -s, --disk <size>      root ext4 image size (default 2G)\n",
            "  -d, --data <size>      optional second ext4 image at /data\n",
            "      --init <mode>      'current' (UML4T /init) or 'systemd' (/sbin/init)\n",
            "  -H, --hostname <name>  guest hostname (default: device model)\n",
            "  -p, --ssh-port <port>  host loopback port for guest SSH\n",
            "      --no-network      boot without gvproxy networking\n",
            "      --gpu             enable guest Vulkan forwarding (alpha)\n",
            "      --no-gpu          disable guest Vulkan (default)\n",
            "      --x11             auto-start the Termux:X11 bridge for this guest\n",
            "      --no-x11          do not auto-start the X11 bridge (default)\n",
            "      --profile <name>  start from a built-in or saved profile\n",
            "      --fast-io         opt-in: noatime + apt cache in tmpfs\n",
            "      --io-cache <mb>   host block cache hint (8-4096, default 128)\n",
            "      --wizard          force the interactive create wizard\n",
            "      --no-wizard       skip the wizard even on a terminal\n",
            "  -y, --yes             accept wizard defaults without prompting\n",
        ).to_string(),
        "list" => "Usage: uml4t instance list\n\
List containers with state, resources, disk usage and creation time.\n".to_string(),
        "info" => "Usage: uml4t instance info <name>\n\
Show configuration, paths, runtime state and disk usage for one container.\n".to_string(),
        "stats" => "Usage: uml4t instance stats <name>\n\
Show runtime state, host RSS, disk usage and SSH port. Use --json for automation.\n".to_string(),
        "run" => "Usage: uml4t instance run <name> [--background]\n\
Boot and attach: Ctrl-D detaches, Ctrl-] stops, Ctrl-$ shows SSH.\n\
With --background, boot detached and return; attach with `uml4t console <name>`.\n".to_string(),
        "start" => "Usage: uml4t instance start <name>\n\
Boot detached. Attach with `console`, `ssh` or watch `logs -f`.\n".to_string(),
        "stop" => "Usage: uml4t instance stop <name> | --all\n\
Request a clean guest poweroff. Add --force to kill a stuck guest.\n".to_string(),
        "restart" => "Usage: uml4t instance restart <name>\n\
Stop, then start a container.\n".to_string(),
        "console" => "Usage: uml4t instance console <name>\n\
Attach: Ctrl-D detaches, Ctrl-] stops the guest, Ctrl-$ shows SSH details.\n".to_string(),
        "ssh" => "Usage: uml4t instance ssh <name> [cmd...]\n\
Open an SSH session through the manager-created host loopback port.\n".to_string(),
        "x11" => concat!(
            "Usage: uml4t instance x11 <name> [--display N] [-- <command...>]\n",
            "       uml4t instance x11 <name> --stop\n",
            "Bridge the host Termux:X11 server into the guest over TCP.\n",
            "  --display N   X display number, 0 or :0 (default 0)\n",
            "  --stop        kill the bridge for this instance\n",
            "With '--', the command runs detached in the guest with DISPLAY set\n",
            "and its output in /tmp/uml4t-x11.log.\n",
            "Auto-start with `create --x11` or: uml4t config set <name> x11.enabled 1\n",
        ).to_string(),
        "__x11proxy" => "Usage: uml4t __x11proxy <unix-socket-path> <port>\n\
Internal: forward 127.0.0.1:<port> to the Termux:X11 unix socket.\n".to_string(),
        "__bench-hostfs" => concat!(
            "Usage: uml4t __bench-hostfs <name> [--size 64M] [--pairs 1000] [--install-perl] [--json]\n",
            "Internal: measure hostfs MAP_SHARED mmap coherence and throughput.\n",
            "  --size <size>    data size (default 64M, capped at 256M)\n",
            "  --pairs <n>      ping-pong round trips (default 1000)\n",
            "  --install-perl   apt-get install libsys-mmap-perl in the guest first\n",
            "  --json           machine-readable result\n",
            "  --keep           keep share/bench after the run\n",
            "  --no-msync       skip the host msync (measures without flushing)\n",
        ).to_string(),
        "__tcp-echo" => "Usage: uml4t __tcp-echo <port>\n\
Internal: echo TCP bytes on 127.0.0.1:<port> for transport probes.\n".to_string(),
        "__unix-echo" => "Usage: uml4t __unix-echo <path>\n\
Internal: echo bytes on a UNIX stream socket at <path>.\n".to_string(),
        "__gpu-probe" => "Usage: uml4t __gpu-probe\n\
Internal: probe /dev/mali0 VERSION_CHECK and dma-heap access.\n".to_string(),
        "__vk-daemon" => "Usage: uml4t __vk-daemon --selftest [--loader PATH]\n\
       uml4t __vk-daemon --port <port> --token <token> [--bind 127.0.0.1]\n\
              [--log FILE] [--once] [--loader PATH]\n\
Internal: Vulkan-RPC host daemon for the guest ICD (or a loader selftest).\n".to_string(),
        "__presenter" => "Usage: uml4t __presenter <x11-socket-path> [--size WxH] [--fps N] [--frames N] [--pattern]\n\
Internal: present frames on the Termux:X11 server.\n".to_string(),
        "__display-selftest" => "Usage: uml4t __display-selftest <x11-socket> [--size WxH] [--frames N]\n\
Internal: drive the vhost-user GPU backend and present its frames on X11.\n".to_string(),
        "__display-viewer" => "Usage: uml4t __display-viewer <instance> <WxH> <x11-socket>\n\
Internal: serve the vhost-user GPU socket and present frames on X11.\n".to_string(),
        "display" => concat!(
            "Usage: uml4t display <name> [--stop]\n",
            "Show the host GPU display viewer for a container, or stop it.\n",
            "  --stop   kill the viewer process\n",
            "Configure with: uml4t config set <name> display.mode gpu|thin|off\n",
        ).to_string(),
        "exec" => "Usage: uml4t instance exec <name> <command...>\n\
Run a command through the guest console. The guest must be logged in.\n".to_string(),
        "logs" => "Usage: uml4t instance logs <name> [-f] [-n N]\n\
Show the console log; -f follows it and -n limits tail lines.\n".to_string(),
        "rename" => "Usage: uml4t instance rename <old> <new>\n\
Rename a container and update its config and runtime paths.\n".to_string(),
        "reset" => "Usage: uml4t instance reset <name> [--keep-data] [--force]\n\
Rebuild rootfs (and by default data) from the base rootfs.\n".to_string(),
        "repair" => concat!(
            "Usage: uml4t instance repair <name> [--init] [--resolv] [--fsck] [--systemd] [--all]\n",
            "Repair an existing ext4 image in place. Default is --all.\n",
            "  --init     restore /init and guest helper scripts\n",
            "  --resolv   replace a dangling /etc/resolv.conf symlink\n",
            "  --fsck     check and repair the root ext4 image\n",
            "  --systemd  restore systemd units and the tty0 getty enablement\n",
        ).to_string(),
        "rm" => "Usage: uml4t instance rm <name> [--force]\n\
Stop and delete a container, its disks and runtime state.\n".to_string(),
        "network-inspect" => "Usage: uml4t network inspect <name>\n\
Show guest IP, gateway, DNS, SSH port and port forwards.\n".to_string(),
        "network-dns" => "Usage: uml4t network dns <name> <server>...\n\
Set the DNS servers written to guest /etc/resolv.conf.\n".to_string(),
        "network-forward-add" => concat!(
            "Usage: uml4t network forward add <name> HOST_PORT:GUEST_PORT [--proto tcp|udp|http]\n",
            "       uml4t network forward add <name> --host-port 8080 --guest-port 80 [--proto udp]\n",
            "Expose a guest service on an unprivileged host loopback port.\n",
            "  --proto  tcp (default), udp, or http (http is forwarded over TCP).\n",
        ).to_string(),
        "network-forward-list" => "Usage: uml4t network forward list <name>\n\
List configured host-to-guest forwards.\n".to_string(),
        "network-forward-rm" => "Usage: uml4t network forward rm <name> HOST_PORT\n\
Remove a port forward by host port.\n".to_string(),
        "config-show" => "Usage: uml4t config show <name>\n\
Print the instance configuration as versioned INI, or JSON with --json.\n".to_string(),
        "config-edit" => "Usage: uml4t config edit <name> [--interactive]\n\
Edit with $VISUAL/$EDITOR, or use the interactive menu.\n".to_string(),
        "config-get" => "Usage: uml4t config get <name> <key>\n\
Read one setting, e.g. resources.memory.\n".to_string(),
        "config-set" => "Usage: uml4t config set <name> <key> <value>\n\
Change one setting and validate it. Restart-required keys are reported.\n".to_string(),
        "config-reset" => "Usage: uml4t config reset <name>\n\
Reset to defaults while keeping name, hostname and created time.\n".to_string(),
        "config-validate" => "Usage: uml4t config validate <name>\n\
Validate the instance configuration without changing it.\n".to_string(),
        "config-migrate" => "Usage: uml4t config migrate <name>\n\
Rewrite a legacy 1.x config as versioned INI v2.\n".to_string(),
        "profile-list" => "Usage: uml4t profile list\n\
List built-in and saved profiles.\n".to_string(),
        "profile-show" => "Usage: uml4t profile show <profile>\n\
Print the effective configuration of a profile.\n".to_string(),
        "profile-save" => "Usage: uml4t profile save <instance> <profile>\n\
Save an instance's settings as a reusable profile.\n".to_string(),
        "profile-apply" => "Usage: uml4t profile apply <instance> <profile>\n\
Apply a profile while preserving instance name, hostname and port.\n".to_string(),
        "profile-delete" => "Usage: uml4t profile delete <profile>\n\
Delete a saved profile.\n".to_string(),
        "export" | "backup" => format!(
            "Usage: uml4t instance {c} <name> [archive.tar.gz]\n\
Write a tar.gz containing the config and ext4 disks.\n\
With no archive path, writes under ~/.uml4t/exports or ~/.uml4t/backups.\n"
        ),
        "import" | "restore" => format!(
            "Usage: uml4t instance {c} <archive.tar.gz> [--name <new>] [--force]\n\
Restore an instance from an export or backup archive.\n"
        ),
        "storage-usage" => "Usage: uml4t storage usage [name]\n\
Show store, base rootfs and per-instance disk usage. Use --json for automation.\n".to_string(),
        "storage-grow" => "Usage: uml4t storage grow <name> <size> [--data]\n\
Grow a stopped instance's root ext4 image (or --data for /data).\n\
Example: uml4t storage grow dev 8G\n".to_string(),
        "config" | "profile" | "network" | "storage" | "backend" | "instance" | "system" => {
            group_help(c).unwrap_or_default()
        }
        "network-forward" => group_help("network forward").unwrap_or_default(),
        _ => format!("Usage: uml4t {c}\n"),
    }
}

/// First `Usage: uml4t ...` line of a command's help text, if any.
pub fn usage_line(canonical: &str) -> String {
    help_for(canonical)
        .lines()
        .find(|line| line.starts_with("Usage: uml4t "))
        .unwrap_or("")
        .to_string()
}

/// Subcommand rows `(argument hint, summary)` for a group path such as
/// `network`, `instance` or the nested `network forward`.
fn group_rows(path: &str) -> Option<Vec<(String, &'static str)>> {
    let top = path.split(' ').next().unwrap_or("");
    if !is_group(top) {
        return None;
    }
    let prefix = format!("{path} ");
    let nested = path.contains(' ');
    let mut rows = Vec::new();
    for c in commands() {
        if c.canonical.starts_with("__") || is_group(c.canonical) {
            continue;
        }
        if !nested && c.group != path {
            continue;
        }
        let usage = usage_line(c.canonical);
        let invocation = match usage.strip_prefix("Usage: uml4t ") {
            Some(rest) => rest,
            None => continue,
        };
        if nested && !invocation.starts_with(&prefix) {
            continue;
        }
        let hint = invocation.strip_prefix(&prefix).unwrap_or(invocation);
        rows.push((hint.to_string(), c.summary));
    }
    if nested && rows.is_empty() {
        return None;
    }
    Some(rows)
}

/// Help text for a command group: the group usage line, every subcommand with
/// its argument hint and one-line summary, then where to find details.
pub fn group_help(path: &str) -> Option<String> {
    let rows = group_rows(path)?;
    let mut s = format!("Usage: uml4t {path} <subcommand>\n");
    if rows.is_empty() {
        s.push_str("No subcommands are available in this build.\n");
        return Some(s);
    }
    let width = rows.iter().map(|(hint, _)| hint.len()).max().unwrap_or(0) + 2;
    s.push_str("\nSubcommands:\n");
    for (hint, summary) in &rows {
        if summary.is_empty() {
            s.push_str(&format!("  {hint}\n"));
        } else {
            s.push_str(&format!("  {hint:<width$} {summary}\n"));
        }
    }
    s.push('\n');
    let footer = match path {
        "instance" | "system" => "Run `uml4t help <subcommand>` for details.".to_string(),
        "network forward" => {
            "Run `uml4t help network forward <subcommand>` for details.".to_string()
        }
        _ => format!("Run `uml4t help {path}-<subcommand>` for details."),
    };
    s.push_str(&footer);
    s.push('\n');
    Some(s)
}

/// Print group help to stdout.
pub fn print_group_help(path: &str) {
    if let Some(text) = group_help(path) {
        print!("{text}");
    }
}

/// Print group help to stderr, after a missing-subcommand error.
pub fn print_group_help_err(path: &str) {
    if let Some(text) = group_help(path) {
        eprint!("{text}");
    }
}

/// A bare group invocation (`uml4t <group>` or `uml4t <group> -h`), as
/// `(group path, help flag given)`. `args` excludes the program name.
pub fn group_invocation(args: &[String]) -> Option<(String, bool)> {
    let first = args.first()?;
    if !is_group(first) {
        return None;
    }
    let depth = if first == "network" && args.len() >= 2 && args[1] == "forward" {
        2
    } else {
        1
    };
    let rest = &args[depth..];
    let path = args[..depth].join(" ");
    if rest.is_empty() {
        return Some((path, false));
    }
    if rest.len() == 1 && (rest[0] == "-h" || rest[0] == "--help") {
        return Some((path, true));
    }
    None
}

/// One of the `setup` fetch-source flags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchOpt {
    /// `--github-ip[=IP]`; `None` means the bundled/env address pool.
    GithubIp(Option<IpAddr>),
    /// `--github-proxy[=PREFIX]`; `None` means the default prefix.
    GithubProxy(Option<String>),
}

/// Parse one `--github-ip` / `--github-proxy` token. Returns `None` when
/// `arg` is not a fetch-source flag, and whether `next` was consumed as its
/// value: a bare `--github-ip` only takes the next token when it is an IP
/// literal, while `--github-proxy` never consumes the next token.
pub fn parse_fetch_opt(
    arg: &str,
    next: Option<&str>,
) -> Result<Option<(FetchOpt, bool)>, String> {
    if let Some(value) = arg.strip_prefix("--github-ip=") {
        let ip = value
            .parse::<IpAddr>()
            .map_err(|_| format!("invalid github ip: {value}"))?;
        return Ok(Some((FetchOpt::GithubIp(Some(ip)), false)));
    }
    if arg == "--github-ip" {
        if let Some(value) = next {
            if let Ok(ip) = value.parse::<IpAddr>() {
                return Ok(Some((FetchOpt::GithubIp(Some(ip)), true)));
            }
        }
        return Ok(Some((FetchOpt::GithubIp(None), false)));
    }
    if let Some(value) = arg.strip_prefix("--github-proxy=") {
        if value.is_empty() {
            return Err("invalid github proxy: empty prefix".to_string());
        }
        return Ok(Some((FetchOpt::GithubProxy(Some(value.to_string())), false)));
    }
    if arg == "--github-proxy" {
        return Ok(Some((FetchOpt::GithubProxy(None), false)));
    }
    Ok(None)
}

pub fn resolve(token: &str) -> String {
    for c in commands() {
        if token == c.canonical {
            return c.canonical.to_string();
        }
        for alias in words(c.aliases) {
            if token == alias {
                return c.canonical.to_string();
            }
        }
    }
    String::new()
}

pub fn suggest(token: &str) -> String {
    let mut best = String::new();
    let mut best_d = 100usize;
    for c in commands() {
        let mut d = edit_distance(token, c.canonical);
        if d < best_d {
            best_d = d;
            best = c.canonical.to_string();
        }
        for alias in words(c.aliases) {
            d = edit_distance(token, &alias);
            if d < best_d {
                best_d = d;
                best = c.canonical.to_string();
            }
        }
    }
    if best.is_empty() || best_d > 3 {
        return String::new();
    }
    best
}

pub fn normalize(a: &mut Vec<String>) -> Result<(), String> {
    if a.len() < 2 {
        return Err("no command given".to_string());
    }

    if a[1] == "help" {
        if a.len() < 3 {
            return Ok(()); // main prints top-level usage
        }
        let target = resolve(&a[2]);
        if target.is_empty() {
            let s = suggest(&a[2]);
            let mut err = format!("unknown command '{}'", a[2]);
            if !s.is_empty() {
                err.push_str(&format!("\ndid you mean: {s}?"));
            }
            return Err(err);
        }
        *a = vec![a[0].clone(), "help".to_string(), target];
        return Ok(());
    }

    if is_group(&a[1]) {
        let group = a[1].clone();
        if a.len() < 3 {
            return Err(format!("group '{group}' needs a subcommand"));
        }
        if group == "network" && a[2] == "forward" && a.len() >= 4 {
            let mut nested = format!("network-forward-{}", a[3]);
            let mut found = false;
            for c in commands() {
                if c.canonical == nested {
                    nested = c.canonical.to_string();
                    found = true;
                    break;
                }
            }
            if found {
                let mut out = vec![a[0].clone(), nested];
                out.extend_from_slice(&a[4..]);
                *a = out;
                return Ok(());
            }
            return Err(format!("unknown network forward command '{}'", a[3]));
        }

        let mut sub = String::new();
        for c in commands() {
            if c.group != group {
                continue;
            }
            if a[2] == c.canonical {
                sub = c.canonical.to_string();
                break;
            }
            for alias in words(c.aliases) {
                if a[2] == alias {
                    sub = c.canonical.to_string();
                    break;
                }
            }
            if !sub.is_empty() {
                break;
            }
        }
        if sub.is_empty() {
            let mut s = String::new();
            let mut best_d = 100usize;
            for c in commands() {
                if c.group != group {
                    continue;
                }
                let d = edit_distance(&a[2], c.canonical);
                if d < best_d {
                    best_d = d;
                    s = c.canonical.to_string();
                }
            }
            let mut err = format!("unknown command '{group} {}'", a[2]);
            if !s.is_empty() && best_d <= 3 {
                err.push_str(&format!("\ndid you mean: {group} {s}?"));
            }
            return Err(err);
        }
        let mut out = vec![a[0].clone(), sub];
        out.extend_from_slice(&a[3..]);
        *a = out;
        return Ok(());
    }

    let canonical = resolve(&a[1]);
    if canonical.is_empty() {
        let s = suggest(&a[1]);
        let mut err = format!("unknown command '{}'", a[1]);
        if !s.is_empty() {
            err.push_str(&format!("\ndid you mean: {s}?"));
        }
        return Err(err);
    }
    a[1] = canonical;
    Ok(())
}

const LOGO: &str = r#" ___  ___  _____ ______   ___      ___   ___  _________   
|\  \|\  \|\   _ \  _   \|\  \    |\  \ |\  \|\___   ___\ 
\ \  \\\  \ \  \\\__\ \  \ \  \   \ \  \\_\  \|___ \  \_| 
 \ \  \\\  \ \  \\|__| \  \ \  \   \ \______  \   \ \  \  
  \ \  \\\  \ \  \    \ \  \ \  \___\|_____|\  \   \ \  \ 
   \ \_______\ \__\    \ \__\ \_______\    \ \__\   \ \__\
    \|_______|\|__|     \|__|\|_______|     \|__|    \|__|
"#;

pub fn usage_string() -> String {
    let mut s = String::new();
    s.push_str(&accent(LOGO));
    s.push('\n');
    s.push_str(&banner_text("static manager · setup · run · multi-container"));

    s.push_str(&format!(" {}\n", bold("USAGE")));
    s.push_str("   uml4t [global flags] <command> [args]\n\n");

    s.push_str(&format!(" {}\n", bold("SETUP")));
    s.push_str(&format!("   {:<42} {}\n", "setup [--force]", "fetch kernel, gvproxy, Ubuntu base + guest support"));
    s.push_str(&format!("   {:<42} {}\n", "doctor", "check host tools, asset checksums and patches"));
    s.push_str(&format!("   {:<42} {}\n\n", "version", "print version and provenance"));

    s.push_str(&format!(" {}\n", bold("CONTAINERS")));
    s.push_str(&format!("   {:<42} {}\n", "create <name> [options]", "make a new persistent container"));
    s.push_str(&format!("   {:<42} {}\n", "ls | list | ps", "list containers and their state"));
    s.push_str(&format!("   {:<42} {}\n", "info <name>", "configuration, disk usage and paths"));
    s.push_str(&format!("   {:<42} {}\n", "stats <name>", "runtime stats, RSS and disks (--json)"));
    s.push_str(&format!("   {:<42} {}\n", "rename <old> <new>", "rename a container"));
    s.push_str(&format!("   {:<42} {}\n", "reset <name> [--keep-data]", "rebuild rootfs (and data) from base"));
    s.push_str(&format!("   {:<42} {}\n", "repair <name> [--init] [--resolv]", "repair guest init, resolv.conf or ext4"));
    s.push_str(&format!("   {:<42} {}\n\n", "rm <name> [--force]", "delete a container and its disks"));

    s.push_str(&format!(" {}\n", bold("RUNNING")));
    s.push_str(&format!("   {:<42} {}\n", "run <name> [--background]", "boot and attach, or detach with --background"));
    s.push_str(&format!("   {:<42} {}\n", "start <name>", "boot detached, stream the kernel log"));
    s.push_str(&format!("   {:<42} {}\n", "stop <name> | --all", "graceful guest poweroff"));
    s.push_str(&format!("   {:<42} {}\n", "restart <name>", "stop then start"));
    s.push_str(&format!("   {:<42} {}\n", "console <name>", "attach to a running guest"));
    s.push_str(&format!("   {:<42} {}\n", "ssh <name> [cmd...]", "SSH into the guest (root / root)"));
    s.push_str(&format!("   {:<42} {}\n", "x11 <name> [--display N]", "share the host X server with the guest"));
    s.push_str(&format!("   {:<42} {}\n", "display <name> [--stop]", "host GPU viewer status or stop"));
    s.push_str(&format!("   {:<42} {}\n", "exec <name> <cmd...>", "run a command through the console"));
    s.push_str(&format!("   {:<42} {}\n\n", "logs <name> [-f] [-n N]", "show the console/kernel log"));

    s.push_str(&format!(" {}\n", bold("EXTENDED")));
    s.push_str(&format!("   {:<42} {}\n", "export <name> [file]", "archive config + ext4 disks as tar.gz"));
    s.push_str(&format!("   {:<42} {}\n", "import <file> [--name x] [--force]", "restore an instance from an archive"));
    s.push_str(&format!("   {:<42} {}\n", "backup <name>", "timestamped copy under ~/.uml4t/backups"));
    s.push_str(&format!("   {:<42} {}\n", "restore <file> [--name x]", "restore from a backup archive"));
    s.push_str(&format!("   {:<42} {}\n", "storage usage [name]", "store, base and per-instance disk usage"));
    s.push_str(&format!("   {:<42} {}\n", "storage grow <name> <size>", "grow a stopped ext4 disk (--data for /data)"));
    s.push_str(&format!("   {:<42} {}\n", "config <show|get|set|reset|...>", "read or change instance settings"));
    s.push_str(&format!("   {:<42} {}\n", "profile <list|show|save|apply|delete>", "built-in and saved presets"));
    s.push_str(&format!("   {:<42} {}\n", "network <inspect|dns|forward ...>", "guest networking and host forwards"));
    s.push_str(&format!("   {:<42} {}\n\n", "completion bash|zsh|fish", "print a shell completion script"));

    s.push_str(&format!(" {}\n", bold("CREATE OPTIONS")));
    s.push_str(&format!("   {:<42} {}\n", "-m, --mem 512M", "guest RAM (default 512M)"));
    s.push_str(&format!("   {:<42} {}\n", "-c, --cpus 1", "guest CPUs (1-64, default 1)"));
    s.push_str(&format!("   {:<42} {}\n", "-s, --disk 2G", "root ext4 image size (default 2G)"));
    s.push_str(&format!("   {:<42} {}\n", "-d, --data 0", "optional second ext4 mounted at /data"));
    s.push_str(&format!("   {:<42} {}\n", "-H, --hostname <name>", "guest hostname (default: device model)"));
    s.push_str(&format!("   {:<42} {}\n", "-p, --ssh-port <port>", "host loopback port forwarded to guest :22"));
    s.push_str(&format!("   {:<42} {}\n", "--no-network", "boot without vec0/gvproxy networking"));
    s.push_str(&format!("   {:<42} {}\n", "--init <current|systemd>", "guest init implementation (default: current)"));
    s.push_str(&format!("   {:<42} {}\n", "--fast-io", "opt-in noatime + apt cache in tmpfs"));
    s.push_str(&format!("   {:<42} {}\n", "--io-cache <mb>", "host block cache hint (8-4096, default 128)"));
    s.push_str(&format!("   {:<42} {}\n", "--profile <name>", "start from a built-in or saved profile"));
    s.push_str(&format!("   {:<42} {}\n\n", "--wizard | --no-wizard", "force or skip the interactive create wizard"));

    s.push_str(&format!(" {}\n", bold("GLOBAL OPTIONS")));
    s.push_str(&format!("   {:<42} {}\n", "-h, --help", "this help (or `help <command>`)"));
    s.push_str(&format!("   {:<42} {}\n", "-v, --version", "print version"));
    s.push_str(&format!("   {:<42} {}\n", "--json", "machine-readable output"));
    s.push_str(&format!("   {:<42} {}\n", "--quiet", "minimal output"));
    s.push_str(&format!("   {:<42} {}\n", "--verbose", "verbose output"));
    s.push_str(&format!("   {:<42} {}\n", "--dry-run", "show actions without changing anything"));
    s.push_str(&format!("   {:<42} {}\n", "--color", "force ANSI colors"));
    s.push_str(&format!("   {:<42} {}\n", "--no-color", "disable ANSI colors"));
    s.push_str(&format!("   {:<42} {}\n\n", "--ascii", "ASCII-only glyphs"));

    s.push_str(&format!(" {}\n", bold("GUEST LOGIN / KEYS")));
    s.push_str(&format!("   login:           {}   (change with 'passwd')\n", accent("root / root")));
    s.push_str(&format!("   log out:         {} returns to the login prompt\n", accent("exit")));
    s.push_str(&format!("   shut down:       {}\n", accent("poweroff -f")));
    s.push_str(&format!("   detach console:  {} (guest keeps running)\n", accent("Ctrl-D")));
    s.push_str(&format!("   stop guest:      {} from the console\n", accent("Ctrl-]")));
    s.push_str(&format!("   ssh details:     {} from the console\n\n", accent("Ctrl-$")));

    s.push_str(&format!(" {}\n", dim("store: ~/.uml4t   override with UML4T_HOME=/path")));
    s.push_str(&format!(
        " {}\n",
        dim(&format!(
            "kernel: {}, see DISCLAIMER.md",
            if arch::X86_64 {
                "mainline x86_64 UML"
            } else {
                "downstream arm64 UML port"
            }
        ))
    ));
    s
}

pub fn print_usage() {
    print!("{}", usage_string());
}

pub fn print_help(canonical: &str) {
    println!("{}", help_for(canonical));
}

pub fn print_error(msg: &str, code: i32) {
    if json() {
        let mut escaped = String::new();
        for ch in msg.chars() {
            match ch {
                '"' => escaped.push_str("\\\""),
                '\\' => escaped.push_str("\\\\"),
                '\n' => escaped.push_str("\\n"),
                '\r' => escaped.push_str("\\r"),
                _ => escaped.push(ch),
            }
        }
        eprintln!("{{\"error\":\"{escaped}\",\"code\":{code}}}");
        return;
    }
    eprintln!("Error: {msg}");
}

pub fn completion(shell: &str) -> String {
    let mut all = String::new();
    for c in commands() {
        if c.canonical.starts_with("__") {
            continue;
        }
        all.push_str(c.canonical);
        all.push(' ');
        for alias in words(c.aliases) {
            all.push_str(&alias);
            all.push(' ');
        }
    }
    all.push_str("--help --version --verbose --json --quiet --dry-run --no-color --ascii");
    if shell == "bash" {
        return format!(
            "_uml4t_complete() {{\n  local cur=\"${{COMP_WORDS[COMP_CWORD]}}\"\n  COMPREPLY=( $(compgen -W \"{all}\" -- \"$cur\") )\n}}\ncomplete -F _uml4t_complete uml4t\n"
        );
    }
    if shell == "zsh" {
        return format!(
            "#compdef uml4t\n_uml4t_complete() {{\n  compadd {all}\n}}\ncompdef _uml4t_complete uml4t\n"
        );
    }
    if shell == "fish" {
        let mut out = String::from("complete -c uml4t -f\n");
        for w in words(&all) {
            out.push_str(&format!(
                "complete -c uml4t -n '__fish_use_subcommand' -a '{w}'\n"
            ));
        }
        return out;
    }
    format!("# unsupported shell: {shell}\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util;

    #[test]
    fn command_table_has_all_entries() {
        assert_eq!(commands().len(), 60);
        assert_eq!(commands()[0].canonical, "setup");
        assert_eq!(commands().last().unwrap().canonical, "backend");
    }

    #[test]
    fn resolve_aliases() {
        assert_eq!(resolve("ls"), "list");
        assert_eq!(resolve("inspect"), "info");
        assert_eq!(resolve("rm"), "rm");
        assert_eq!(resolve("remove"), "rm");
        assert_eq!(resolve("mv"), "rename");
        assert_eq!(resolve("show"), "config-show");
        assert_eq!(resolve("nope"), "");
    }

    #[test]
    fn suggest_typos() {
        assert_eq!(suggest("lss"), "list");
        assert_eq!(suggest("consoel"), "console");
        assert_eq!(suggest("versio"), "version");
        assert_eq!(suggest("zzzzzz"), "");
    }

    #[test]
    fn normalize_grouped_forms() {
        let mut a = vec!["uml4t".to_string(), "instance".to_string(), "start".to_string(), "dev".to_string()];
        normalize(&mut a).unwrap();
        assert_eq!(a, vec!["uml4t", "start", "dev"]);

        let mut a = vec!["uml4t".to_string(), "config".to_string(), "set".to_string(), "dev".to_string(), "k".to_string(), "v".to_string()];
        normalize(&mut a).unwrap();
        assert_eq!(a, vec!["uml4t", "config-set", "dev", "k", "v"]);

        let mut a = vec!["uml4t".to_string(), "network".to_string(), "forward".to_string(), "add".to_string(), "dev".to_string(), "8080:80".to_string()];
        normalize(&mut a).unwrap();
        assert_eq!(a, vec!["uml4t", "network-forward-add", "dev", "8080:80"]);

        let mut a = vec!["uml4t".to_string(), "ls".to_string()];
        normalize(&mut a).unwrap();
        assert_eq!(a, vec!["uml4t", "list"]);

        let mut a = vec!["uml4t".to_string(), "help".to_string(), "ls".to_string()];
        normalize(&mut a).unwrap();
        assert_eq!(a, vec!["uml4t", "help", "list"]);
    }

    #[test]
    fn normalize_errors() {
        let mut a = vec!["uml4t".to_string()];
        assert_eq!(normalize(&mut a).unwrap_err(), "no command given");

        let mut a = vec!["uml4t".to_string(), "bogus".to_string()];
        let e = normalize(&mut a).unwrap_err();
        assert!(e.starts_with("unknown command 'bogus'"), "{e}");

        let mut a = vec!["uml4t".to_string(), "instance".to_string()];
        assert_eq!(normalize(&mut a).unwrap_err(), "group 'instance' needs a subcommand");

        let mut a = vec!["uml4t".to_string(), "instance".to_string(), "bogus".to_string()];
        let e = normalize(&mut a).unwrap_err();
        assert!(e.starts_with("unknown command 'instance bogus'"), "{e}");

        let mut a = vec!["uml4t".to_string(), "network".to_string(), "forward".to_string(), "bogus".to_string(), "x".to_string()];
        let e = normalize(&mut a).unwrap_err();
        assert_eq!(e, "unknown network forward command 'bogus'");
    }

    #[test]
    fn fetch_flag_parsing() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();

        // `=` forms always take the value.
        assert_eq!(
            parse_fetch_opt("--github-ip=1.2.3.4", None).unwrap(),
            Some((FetchOpt::GithubIp(Some(ip("1.2.3.4"))), false))
        );
        assert_eq!(
            parse_fetch_opt("--github-ip=2001:db8::1", None).unwrap(),
            Some((FetchOpt::GithubIp(Some(ip("2001:db8::1"))), false))
        );
        assert_eq!(
            parse_fetch_opt("--github-proxy=https://ghproxy.net/", None).unwrap(),
            Some((
                FetchOpt::GithubProxy(Some("https://ghproxy.net/".to_string())),
                false
            ))
        );

        // A bare --github-ip consumes the next token only when it is an IP.
        assert_eq!(
            parse_fetch_opt("--github-ip", Some("1.2.3.4")).unwrap(),
            Some((FetchOpt::GithubIp(Some(ip("1.2.3.4"))), true))
        );
        assert_eq!(
            parse_fetch_opt("--github-ip", Some("--force")).unwrap(),
            Some((FetchOpt::GithubIp(None), false))
        );
        assert_eq!(
            parse_fetch_opt("--github-ip", None).unwrap(),
            Some((FetchOpt::GithubIp(None), false))
        );

        // A bare --github-proxy never consumes the next token.
        assert_eq!(
            parse_fetch_opt("--github-proxy", Some("https://ghproxy.net/")).unwrap(),
            Some((FetchOpt::GithubProxy(None), false))
        );

        // Invalid values are rejected.
        assert!(parse_fetch_opt("--github-ip=nope", None).is_err());
        assert!(parse_fetch_opt("--github-ip=", None).is_err());
        assert!(parse_fetch_opt("--github-ip=1.2.3.999", None).is_err());
        assert!(parse_fetch_opt("--github-proxy=", None).is_err());

        // Anything else is not a fetch flag.
        assert_eq!(parse_fetch_opt("--force", None).unwrap(), None);
        assert_eq!(parse_fetch_opt("dev", None).unwrap(), None);
    }

    #[test]
    fn setup_help_documents_fetch_flags() {
        let h = help_for("setup");
        assert!(h.contains("--github-ip[=IP]"), "{h}");
        assert!(h.contains("--github-proxy[=PREFIX]"), "{h}");
        assert!(h.contains("--force"), "{h}");
    }

    #[test]
    fn logo_matches_expected_art() {
        // Golden copy of the banner: seven lines, each exactly as rendered.
        let expected = r#" ___  ___  _____ ______   ___      ___   ___  _________   
|\  \|\  \|\   _ \  _   \|\  \    |\  \ |\  \|\___   ___\ 
\ \  \\\  \ \  \\\__\ \  \ \  \   \ \  \\_\  \|___ \  \_| 
 \ \  \\\  \ \  \\|__| \  \ \  \   \ \______  \   \ \  \  
  \ \  \\\  \ \  \    \ \  \ \  \___\|_____|\  \   \ \  \ 
   \ \_______\ \__\    \ \__\ \_______\    \ \__\   \ \__\
    \|_______|\|__|     \|__|\|_______|     \|__|    \|__|
"#;
        assert_eq!(LOGO, expected);
    }

    #[test]
    fn help_texts_are_well_formed() {
        // Every command's help text must be a well-formed usage block.
        for c in commands() {
            if c.canonical == "__complete" {
                continue;
            }
            let h = help_for(c.canonical);
            assert!(h.starts_with("Usage: uml4t "), "{}: {h}", c.canonical);
        }
        assert!(help_for("config").starts_with("Usage: uml4t config <subcommand>\n"));
        assert!(help_for("config").contains("Run `uml4t help config-<subcommand>` for details.\n"));
        assert_eq!(help_for(""), "Usage: uml4t \n");
    }

    #[test]
    fn group_help_lists_subcommands() {
        for g in [
            "system", "instance", "config", "profile", "network", "storage", "backend",
        ] {
            let h = group_help(g).unwrap_or_else(|| panic!("no group help for {g}"));
            assert!(
                h.starts_with(&format!("Usage: uml4t {g} <subcommand>\n")),
                "{g}: {h}"
            );
            // Every public command in the group appears with its argument hint.
            for c in commands().iter().filter(|c| {
                c.group == g && !c.canonical.starts_with("__") && c.canonical != g
            }) {
                let usage = usage_line(c.canonical);
                let hint = usage.strip_prefix("Usage: uml4t ").unwrap_or(&usage);
                let hint = hint.strip_prefix(&format!("{g} ")).unwrap_or(hint);
                assert!(h.contains(hint), "{g}: missing '{hint}' in\n{h}");
            }
        }
        assert!(group_help("backend")
            .unwrap()
            .contains("No subcommands are available in this build."));
        assert_eq!(group_help("bogus"), None);
    }

    #[test]
    fn nested_group_help_lists_subcommands() {
        let h = group_help("network forward").unwrap();
        assert!(
            h.starts_with("Usage: uml4t network forward <subcommand>\n"),
            "{h}"
        );
        assert!(h.contains("add <name> HOST_PORT:GUEST_PORT"), "{h}");
        assert!(h.contains("--proto tcp|udp|http"), "{h}");
        assert!(h.contains("list <name>"), "{h}");
        assert!(h.contains("rm <name> HOST_PORT"), "{h}");
        assert!(h.contains("add a host-to-guest forward"), "{h}");
        assert!(!h.contains("inspect"), "{h}");
        assert_eq!(group_help("network bogus"), None);
        // help_for knows the nested group too.
        assert_eq!(help_for("network-forward"), h);
    }

    #[test]
    fn group_invocations_are_detected() {
        let inv = |v: &[&str]| {
            let v: Vec<String> = v.iter().map(|s| s.to_string()).collect();
            group_invocation(&v)
        };
        assert_eq!(inv(&["network"]), Some(("network".to_string(), false)));
        assert_eq!(inv(&["network", "-h"]), Some(("network".to_string(), true)));
        assert_eq!(inv(&["network", "--help"]), Some(("network".to_string(), true)));
        assert_eq!(inv(&["backend"]), Some(("backend".to_string(), false)));
        assert_eq!(
            inv(&["network", "forward"]),
            Some(("network forward".to_string(), false))
        );
        assert_eq!(
            inv(&["network", "forward", "-h"]),
            Some(("network forward".to_string(), true))
        );
        assert_eq!(inv(&["network", "inspect", "dev"]), None);
        assert_eq!(inv(&["network", "forward", "add", "dev"]), None);
        assert_eq!(inv(&["network", "-h", "extra"]), None);
        assert_eq!(inv(&["create", "dev"]), None);
        assert_eq!(inv(&[]), None);
    }

    #[test]
    fn usage_renders_without_color() {
        util::set_color(false);
        util::set_unicode(true);
        let s = usage_string();
        assert!(s.starts_with(" ___  ___  _____ ______"));
        assert!(s.contains(" UML4T  ·  User-Mode Linux for Termux"));
        assert!(s.contains("   uml4t [global flags] <command> [args]\n"));
        assert!(s.contains(&format!("   {:<42} {}\n", "setup [--force]", "fetch kernel, gvproxy, Ubuntu base + guest support")));
        assert!(s.contains("   login:           root / root   (change with 'passwd')\n"));
        assert!(s.contains(" store: ~/.uml4t   override with UML4T_HOME=/path\n"));
        assert!(!s.contains('\u{1b}'));
        util::set_color(true);
    }

    #[test]
    fn completion_scripts() {
        let bash = completion("bash");
        assert!(bash.starts_with("_uml4t_complete() {\n"));
        assert!(bash.contains("complete -F _uml4t_complete uml4t\n"));
        assert!(bash.contains("setup doctor version -v -V completion create new list ls ps "));
        assert!(bash.contains("--help --version --verbose --json --quiet --dry-run --no-color --ascii"));
        assert!(!bash.contains("__complete"));
        let zsh = completion("zsh");
        assert!(zsh.starts_with("#compdef uml4t\n"));
        let fish = completion("fish");
        assert!(fish.starts_with("complete -c uml4t -f\n"));
        assert!(fish.contains("complete -c uml4t -n '__fish_use_subcommand' -a 'setup'\n"));
        assert_eq!(completion("tcsh"), "# unsupported shell: tcsh\n");
    }

    #[test]
    fn error_output_escapes() {
        set_json(false);
        // Human form goes to stderr; JSON form is exercised for its escaping.
        set_json(true);
        print_error("a\"b\\c\nd", 2);
        set_json(false);
    }
}
