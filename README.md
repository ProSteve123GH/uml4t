# UML4T

**Current release: 2.2.2.**

UML4T is a rootless container manager for Termux on Android (aarch64) and for
x86_64 Linux. It boots a real Linux kernel as an ordinary unprivileged process
(User-Mode Linux) and gives each container its own sparse ext4 disks, a PTY
console, a Unix control socket, a userspace network with NAT/DHCP/DNS, and a
built-in Dropbear SSH server.

No root, no proot, no QEMU. The guest is a real Linux kernel running as your
Termux user, so Android needs no special privileges or kernel modules.

- **Implementation:** the Rust crate at the repository root ([`src/`](src/)).
- **Guest:** Ubuntu 26.04.1 LTS (arm64 on aarch64 hosts, amd64 on x86_64 hosts).
- **Kernel:** UML 7.2.0-rc4, built by CI from the pinned
  [`Raymer8639/linux-um-arm64`](https://github.com/Raymer8639/linux-um-arm64) fork
  with `SUBARCH` selecting the guest ISA.
- **Host:** Termux on Android, aarch64 (validated on Android 16, Samsung SM-X230),
  or x86_64 Linux - see [docs/x86_64-port.md](docs/x86_64-port.md) for the port
  status.

> Docker cannot run on the Termux **host**, but it runs normally *inside* the UML
> guest, where the guest kernel provides cgroups, namespaces, overlayfs and
> netfilter. `dockerd` is started automatically on first use. Read
> [DISCLAIMER.md](DISCLAIMER.md) before you start.

---

## Features

- **Rootless by design.** User-Mode Linux is a normal process; there is no root,
  proot, chroot, loop device or TUN/TAP on the host.
- **Real Linux guest.** Ubuntu 26.04.1 LTS on a UML kernel for the host
  architecture, with SMP (one host thread per vCPU), a PTY console and a Unix
  control socket per container.
- **Persistent storage.** Sparse ext4 root disk per container plus an optional
  second disk mounted at `/data`. Images are created, repaired and grown by a
  native ext4 writer.
- **Networking without root.** `gvproxy` (BESS transport) provides DHCP, DNS and
  userspace NAT on `192.168.127.0/24`.
- **SSH in and out of the box.** Dropbear runs inside the guest on `:22`; the
  manager forwards a deterministic host loopback port and `uml4t ssh` connects
  through it (system OpenSSH when present, otherwise a built-in Rust client).
- **Docker-capable guest kernel.** The CI kernel is built with cgroup v2,
  overlayfs, veth/bridge, netfilter and nftables symbols.
- **Self-contained runtime.** Native ext4, tar.gz, `.deb` extraction, HTTPS
  downloads, SSH client and SHA-256; only `$EDITOR` is an optional external.
- **Full instance lifecycle.** `create`, `ls`, `info`, `stats`, `run`, `start`,
  `stop`, `restart`, `console`, `ssh`, `exec`, `logs`, `rename`, `reset`,
  `repair`, `rm`, `export`/`import`, `backup`/`restore`, `storage`.
- **Configuration and presets.** Versioned INI v2 config with legacy 1.x
  migration, `config` and `profile` commands, and per-instance overrides.
- **Experimental graphics.** X11 bridge, host display viewer and guest Vulkan
  (alpha); see [Host share, X11, display and GPU](#host-share-x11-display-and-gpu).
- **Machine-friendly output.** Global `--json`, `--quiet`, `--verbose`,
  `--dry-run`, `--color`, `--no-color`, `--ascii` and shell completion for
  bash/zsh/fish.

---

## Requirements

- Termux on Android, aarch64, no root - or x86_64 Linux, where the static
  `uml4t-x86_64` binary also runs in Termux x86_64. Other Android terminal
  emulators also work: when `$HOME` is unset or not writable the store falls
  back to a writable directory (see [Store layout](#store-layout)).
- Enough free memory for the guests (default 512 MB each) and disk space for the
  runtime assets plus one sparse image per container.
- Internet access on the host for `uml4t setup`.
- Optional: `$EDITOR`/`$VISUAL` for `config edit` (the interactive menu works
  without it).

The x86_64 port is covered by unit tests and CI builds (manager, kernel and
asset pipeline), but booting the x86_64 guest has not been validated yet; the
remaining checks are listed in [docs/x86_64-port.md](docs/x86_64-port.md).

Docker is **not** required on the host. If you want the compiled benchmark
suite, install `zig` (`pkg install zig`).

---

## Install

Pick the block for your host; both end with the same `setup`/`doctor` steps.

```sh
# aarch64 / Termux on Android
pkg update
cd "$PREFIX/bin"
curl -fLO https://github.com/ProSteve123GH/uml4t/releases/latest/download/uml4t
curl -fLO https://github.com/ProSteve123GH/uml4t/releases/latest/download/SHA256SUMS
sha256sum -c --ignore-missing SHA256SUMS   # optional, verifies uml4t
chmod +x uml4t

# x86_64 Linux (static musl; the same file works in Termux x86_64)
mkdir -p "$HOME/.local/bin" && cd "$HOME/.local/bin"
curl -fLO https://github.com/ProSteve123GH/uml4t/releases/latest/download/uml4t-x86_64
curl -fLO https://github.com/ProSteve123GH/uml4t/releases/latest/download/SHA256SUMS
sha256sum -c --ignore-missing SHA256SUMS   # optional, verifies uml4t-x86_64
chmod +x uml4t-x86_64
ln -sf uml4t-x86_64 uml4t
export PATH="$HOME/.local/bin:$PATH"

uml4t version
uml4t setup      # fetch and verify the kernel, stub, gvproxy, Ubuntu base and guest support
uml4t doctor
```

The v2.2.0 release publishes both manager binaries plus `SHA256SUMS`:

| Host | Manager binary | Runtime payload release |
|------|----------------|-------------------------|
| aarch64 / Termux on Android | `uml4t` (bionic, dynamic) | `runtime-assets` |
| x86_64 Linux | `uml4t-x86_64` (static musl) | `runtime-assets-x86_64` |

The runtime payload lives in separate, non-stable releases, one per
architecture: the UML kernel (`linux-bionic` on arm64, `linux-x86_64` on
x86_64), `stub_exe`, gvproxy (`gvproxy-linux-arm64` / `gvproxy-linux-amd64`), the
Ubuntu 26.04.1 base mirror (arm64 / amd64), `guest-support.tar.gz` (BusyBox +
Dropbear) and the pinned systemd `.deb` packages used by
`create --init systemd`. The manager selects its release tag at compile time,
so `uml4t setup` always fetches the payload for the host it was built for, and
verifies each asset against that release's `SHA256SUMS` manifest.

On aarch64 the manager is a normal Android (bionic) executable for Termux,
linked only against the system libraries (`libc`, `libdl`, `libm`). The x86_64
build (`uml4t-x86_64`) is a static musl executable with no dynamic loader or
shared-library dependencies, so it runs on any x86_64 Linux (including Termux
x86_64).

### `setup` fetch sources

`uml4t setup [--force] [--github-ip[=IP]] [--github-proxy[=PREFIX]]`

Each tier falls through to the next on failure:

| Flags | Order |
|-------|-------|
| (none) | direct → pinned IP pool → proxy |
| `--github-ip` | IP pool → direct → proxy |
| `--github-proxy` | proxy → direct → IP pool |
| both | proxy → IP pool → direct |

- `--github-ip` with a value pins that address; bare `--github-ip` uses the
  bundled pool of `github.com` edge IPs (`140.82.112.3`, `140.82.113.3`,
  `140.82.114.3`). Override with `UML4T_GITHUB_IP=1.2.3.4,5.6.7.8`.
  One address is used for every GitHub host, including redirects; the real
  hostname is still used for the `Host` header and TLS SNI/certificate
  verification, so a hijacked DNS answer fails loudly instead of being trusted.
- `--github-proxy` defaults to `https://githubproxy.cc/` (prefix style) and
  accepts any other prefix. The env equivalents are `UML4T_GITHUB_PROXY=1`
  (default prefix) or `UML4T_GITHUB_PROXY=https://your-proxy/`.
- The `• fetching via github ip …` / `• fetching via proxy …` info line only
  appears when a non-direct tier is used.

This is useful on hosts inside proot containers where `/etc/hosts` cannot be
edited and DNS answers are hijacked.

### Zero-install runtime

A fresh Termux needs no extra `pkg install` for the core flow. The binary
contains native implementations of everything that used to require external
tools:

- **ext4 images** (`ext4.rs`) — create sparse images from a rootfs directory,
  repair them in place (`repair --fsck`) and grow them (`storage grow`) without
  `mke2fs`/`e2fsck`/`resize2fs`/`debugfs`.
- **tar.gz** (`targz.rs`) — extract the base rootfs and guest support, and write
  `export`/`import`/`backup`/`restore` archives, without `tar`/`gzip`. Modes and
  symlink targets are preserved; a symlink-escape guard protects extraction.
- **`.deb` extraction** (`deb.rs`) — unpack the pinned systemd packages.
- **HTTPS downloads** (`download.rs`) — `rustls` + `webpki-roots`, redirect
  following (HTTPS only), chunked transfer decoding and progress reporting,
  without `curl`.
- **SSH client** (`sshclient.rs`) — `russh` + minimal `tokio`, used when system
  OpenSSH is absent.
- **SHA-256** (`sha256.rs`) — verifies every asset checksum at `setup` time.

The only remaining optional external is `$EDITOR`/`$VISUAL` for `config edit`.

### Store layout

`setup` keeps everything under `~/.uml4t` (override with `UML4T_HOME=/path`).
When `$HOME` is missing or not writable - common in Android terminals other
than Termux - the store falls back in order to `$PWD/.uml4t`, then
`<exe dir>/.uml4t`, printing one warning line. The UML kernel child always gets
a writable `TMPDIR`: `$TMPDIR` when usable, else `<store>/tmp` (mode 0700), else
`<exe dir>/.uml4t-tmp`. UML4T therefore runs from generic Android terminal
emulators, not just Termux (the runtime assets are still fetched with
`uml4t setup`):

```
~/.uml4t/
├── bin/                 kernel, stub_exe, gvproxy (arch-specific names)
├── cache/               Ubuntu base mirror, guest-support.tar.gz, SHA256SUMS, systemd .debs
├── base/rootfs/         patched Ubuntu 26.04.1 rootfs, extracted once
├── instances/<name>/    config, rootfs.ext4, data.ext4, console.log, ssh_known_hosts,
│                        share/ (host share), run/ (control.sock, gvproxy.*, pid files)
├── profiles/            saved profiles
├── exports/             default export destination (created on demand)
└── backups/             timestamped backups (created on demand)
```

The `bin/` asset names follow the host architecture: `linux-bionic` and
`gvproxy-linux-arm64` on arm64, `linux-x86_64` and `gvproxy-linux-amd64` on
x86_64. The base rootfs is tagged per arch (`ubuntu-26.04.1-net6-systemd-dns`
vs `...-x86_64`), so an arm64 and an x86_64 store never mix.

---

## Quick start

```sh
uml4t create ubuntu --mem 768M --cpus 2 --disk 3G --data 1G
uml4t run ubuntu
```

`run` attaches to the live console. Log in with:

```
login: root
password: root
```

Type `exit` to log out; getty respawns a fresh `login:` and the guest keeps
running. Use `poweroff -f` inside the guest to stop the VM.

### Detached / background use

```sh
uml4t start ubuntu          # boot detached, stream the boot log, return to the shell
uml4t console ubuntu        # attach; Ctrl-D detaches without stopping the guest
uml4t ssh ubuntu            # host loopback -> guest :22 (root / root)
uml4t exec ubuntu 'uname -a; cat /etc/os-release'
uml4t logs ubuntu           # tail console.log (-f follows, -n N sets the line count)
uml4t stop ubuntu           # sync + clean poweroff via the control socket
```

Console keys while attached: **Ctrl-D** detach, **Ctrl-]** stop the guest,
**Ctrl-$** show the SSH address and port.

`stop` requests a clean guest poweroff and waits; if the guest does not
cooperate it escalates to SIGTERM and finally SIGKILL. `stop --all` stops every
running container.

### SSH

Each container gets a deterministic loopback port in `22000–29999` (derived
from the container name, shown by `create`, `info`, `start`, `run` and `ssh`),
or a pinned one:

```sh
uml4t create ubuntu --ssh-port 2222
uml4t ssh ubuntu
uml4t ssh ubuntu 'docker ps'      # remote command
ssh -p 2222 root@127.0.0.1         # equivalent direct command
```

`gvproxy` binds the SSH forward to `127.0.0.1` only. To reach it from another
device on the LAN, forward that loopback port from Termux (for example with
`socat` or an SSH `-L` tunnel) and treat the host key as disposable.

`uml4t ssh` uses system OpenSSH when `ssh` is on `PATH`. Otherwise a built-in
pure-Rust client is used automatically with the same arguments:

- It prompts for the password (echo off, up to 3 attempts) on a TTY, and uses
  `UML4T_SSH_PASSWORD` (else `root`) when stdin is not a TTY, so scripts work.
- Host keys are trust-on-first-use pinned in
  `~/.uml4t/instances/<name>/ssh_known_hosts` (the same file OpenSSH uses); a
  changed key aborts before the password is sent.
- Non-interactive `ssh <name> <cmd>` has a 5-minute inactivity timeout;
  interactive sessions have none.

### Guest networking

The guest gets `vec0` over BESS to `gvproxy`, which provides DHCP and NAT on
`192.168.127.0/24`:

```
guest    192.168.127.2/24
gateway  192.168.127.1
host     192.168.127.254   (NAT to the Termux side)
DNS      host IPv4 resolvers, passed on the kernel command line (uml4t.dns=)
```

The guest `/init` first tries DHCP and then falls back to the static lease.
Android has no `/etc/resolv.conf` for gvproxy's built-in DNS to read, so the
manager extracts the host's IPv4 resolvers and passes them to the guest.
Internet access is available immediately after boot; install packages with the
guest's own `apt`. Use `uml4t create <name> --no-network` to boot without
networking.

### Docker inside the guest

The runtime kernel is built with what Docker needs (cgroup v2, `CPUSETS`,
`BLK_CGROUP`, `BLK_DEV_THROTTLING`, `OVERLAY_FS`, `VETH`, `BRIDGE`, `NF_NAT`,
nftables, netfilter and namespaces). After booting a network-enabled guest:

```sh
apt update
apt install -y docker.io
docker run --rm hello-world
docker run -it --rm ubuntu:24.04 bash
```

With the default `current` init there is no systemd: `/init` installs a `docker`
wrapper that starts `dockerd` on the first `docker` command and waits for
`/var/run/docker.sock`. If Docker is not installed yet, the wrapper prints the
`apt install` hint instead of failing. With `create --init systemd` the guest
boots `/sbin/init` and UML4T installs a Docker unit alongside the Dropbear and
networking units.

Docker is happier with more RAM: use `--mem 1G` or more for container work.
This is a development sandbox, not a hardened OCI host.

### Multiple containers

```sh
uml4t create dev  --mem 768M --disk 2G
uml4t create test --mem 512M --disk 2G --hostname testbox
uml4t start dev
uml4t start test
uml4t ls
uml4t rename test qa
uml4t reset qa              # wipe guest disks, keep config
uml4t rm qa                # stop + delete everything
```

Keep an eye on free RAM: each guest defaults to 512 MB and phones have limited
memory, so run one or two guests at a time.

---

## Commands

Commands can also be written in group form: `uml4t instance start dev` is
normalized to `uml4t start dev`, and `uml4t config set …`, `profile …`,
`network …`, `storage …` are the grouped forms of the subcommands below.
`backend` is a planned group and is not implemented.

### Command reference

| Command | Description |
|---|---|
| `uml4t setup [--force] [--github-ip[=IP]] [--github-proxy[=PREFIX]]` | Download and verify runtime assets, then prepare the Ubuntu base rootfs. |
| `uml4t doctor` | Check host prerequisites, asset checksums, guest patches, login and guest support. |
| `uml4t version` | Print version and runtime summary (`-v`/`-V` are aliases). |
| `uml4t completion bash\|zsh\|fish` | Print a shell completion script. |
| `uml4t create <name> [options]` (alias `new`) | Create a container with sparse ext4 images. |
| `uml4t ls` (aliases `list`, `ps`) | List containers with state, resources, disk sizes and creation time. |
| `uml4t info <name>` (alias `inspect`) | Show configuration, network/SSH ports, paths and disk usage. |
| `uml4t stats <name>` | Runtime state, host RSS, disk usage and SSH port (`--json` for automation). |
| `uml4t run <name> [--background]` | Boot and attach to the live console, or detach with `--background`. |
| `uml4t start <name>` | Boot detached and stream the boot log. |
| `uml4t stop <name> \| --all` | Request a clean guest poweroff; escalates to signals if the guest hangs. |
| `uml4t restart <name>` | Stop, then start. |
| `uml4t console <name>` (aliases `attach`, `shell`) | Attach to a running guest (Ctrl-D detach, Ctrl-] stop, Ctrl-$ SSH details). |
| `uml4t ssh <name> [cmd...]` | SSH into the guest through the host loopback forward. |
| `uml4t exec <name> <command...>` | Run a command through the guest console (the guest must be logged in). |
| `uml4t logs <name> [-f] [-n N]` (alias `log`) | Show/follow `console.log` (default: last 40 lines). |
| `uml4t rename <old> <new>` (alias `mv`) | Rename a stopped container. |
| `uml4t reset <name> [--keep-data] [--force]` | Rebuild the rootfs (and, by default, the data disk) from the base. |
| `uml4t repair <name> [--init] [--resolv] [--fsck] [--systemd] [--all]` | Repair a stopped instance in place; default is `--all` (init, resolv, fsck). |
| `uml4t rm <name> [--force]` (aliases `remove`, `delete`) | Stop and delete a container, its disks and runtime state. |
| `uml4t export <name> [archive.tar.gz] [-o FILE]` | Write config + ext4 disks as one tar.gz (default `~/.uml4t/exports/`). |
| `uml4t import <archive.tar.gz> [--name x] [--force]` | Restore an instance from an archive. |
| `uml4t backup <name>` | Timestamped archive under `~/.uml4t/backups/`. |
| `uml4t restore <archive.tar.gz> [--name x] [--force]` | Restore from a backup or export archive. |
| `uml4t storage usage [name]` | Store, base and per-instance disk usage. |
| `uml4t storage grow <name> <size> [--data]` | Grow a stopped instance's root disk (or the `/data` disk). |
| `uml4t config show\|get\|set\|reset\|validate\|migrate\|edit <name> ...` | Read, change, validate or migrate instance configuration. |
| `uml4t profile list\|show\|save\|apply\|delete ...` | List, inspect, save, apply or delete profiles. |
| `uml4t network inspect\|dns\|forward add [--proto tcp\|udp\|http]\|list\|rm ...` | Inspect networking, set DNS, manage host-to-guest forwards. |
| `uml4t x11 <name> [--display N] [--stop] [-- <cmd...>]` | Bridge Termux:X11 into the guest over TCP. |
| `uml4t display <name> [--stop]` | Show the host display viewer status, or stop it. |
| `uml4t backend ...` | Planned execution-backend selection; not implemented. |

Internal helper commands (`__presenter`, `__display-viewer`, `__vk-daemon`,
`__x11proxy`, `__bench-hostfs`, `__tcp-echo`, `__unix-echo`, `__gpu-probe`,
`__display-selftest`, `__complete`) exist for the host services and are not part
of the public CLI.

### Port forwards

`uml4t network forward add <name> HOST_PORT:GUEST_PORT [--proto tcp|udp|http]`
adds a host-to-guest forward on `127.0.0.1` (change the bind address with
`--host`) next to the automatic SSH forward. `--host-port`, `--guest-port` and
`--host` are also accepted as flags (with `=` or a separate value):

```sh
uml4t network forward add dev 8080:80                # tcp (the default)
uml4t network forward add dev 5353:53 --proto udp    # real UDP forwarding
uml4t network forward add dev --host-port 8443 --guest-port 443 --proto=http
uml4t network forward list dev
uml4t network forward rm dev 8080                    # remove by host port
```

- `tcp` (default) writes `"<host>:<port>": "192.168.127.2:<guest>"` to
  gvproxy's `forwards` map.
- `udp` writes `"udp:<host>:<port>": "192.168.127.2:<guest>"` and is real UDP
  forwarding (verified end-to-end: a host datagram arrived in the guest).
- `http` is only a label for TCP (HTTP runs over TCP). `forward list` shows
  `http over tcp`, and the generated gvproxy YAML is byte-identical to `tcp`.
  Measured: an HTTP server forwarded with `--proto tcp` and with `--proto http`
  both returned HTTP 200 - there is no behavioural difference. An earlier
  observation that switching tcp to http "fixed" a forward was not
  reproducible; the likely cause was the restart.

Duplicate rules are checked per transport: `tcp` and `udp` may share a host
port, while `tcp` and `http` collide. Known limitation: `forward rm <name>
HOST_PORT` removes every rule on that host port, regardless of protocol. Host
ports must be 1024-65535 (unprivileged only), guest ports 1-65535, and changes
apply after `uml4t restart <name>`.

### `create` options

| Flag | Default | Meaning |
|---|---|---|
| `-m, --mem SIZE` | `512M` | Guest RAM (UML `mem=`). |
| `-c, --cpus N` | `1` | vCPUs (1–64, UML `ncpus=`). |
| `-s, --disk SIZE` | `2G` | Sparse root ext4 image size. |
| `-d, --data SIZE` | `0` | Optional second disk mounted at `/data`; `0` disables. |
| `--init MODE` | `current` | `current` (UML4T `/init`) or `systemd` (`/sbin/init`). |
| `-H, --hostname NAME` | device model | Guest hostname (sanitized to RFC-1123-ish). |
| `-p, --ssh-port PORT` | auto `22000–29999` | Host loopback port forwarded to guest `:22` (1024–65535). |
| `--no-network` | off | Don't start gvproxy or attach `vec0`. |
| `--gpu` / `--no-gpu` | off | Forward guest Vulkan to the host GPU (**alpha**, unstable). |
| `--x11` / `--no-x11` | off | Auto-start the Termux:X11 bridge with the instance. |
| `--fast-io` | off | Opt-in: `noatime` remount + apt cache in tmpfs. |
| `--io-cache MB` | `128` | **Reserved; currently no effect** (accepted and validated 8–4096). |
| `--profile NAME` | — | Start from a built-in or saved profile. |
| `--wizard` / `--no-wizard` | auto | Force or skip the interactive wizard (it appears on a TTY with no other flags). |
| `-y, --yes` | off | Accept wizard defaults without prompting. |

Names are 1–40 characters of `A-Z a-z 0-9 . _ -` and may not start with `.` or
`-`. Sizes accept `K`/`M`/`G`/`T` suffixes (case-insensitive) or bare numbers,
which default to MiB for `--mem` and GiB for `--disk`/`--data`.

### Global options

| Flag | Effect |
|---|---|
| `-h, --help` | Top-level usage, or `uml4t help <command>` for one command. |
| `-v, -V, --version` | Print the version. |
| `--json` | Machine-readable output. |
| `--quiet` | Minimal output. |
| `--verbose` | Verbose output. |
| `--dry-run` | Show actions without changing anything. |
| `--color` | Force ANSI colors. |
| `--no-color` | Disable ANSI colors. |
| `--ascii` | ASCII-only glyphs. |

Global flags are accepted anywhere on the command line (they are stripped
before command parsing). Color is also disabled automatically when stdout is
not a terminal, when `NO_COLOR` is set, or when `TERM=dumb`.

---

## Host share, X11, display and GPU

### Host share

```sh
uml4t config set <name> resources.host_share on    # or auto / off
```

Mounts `~/.uml4t/instances/<name>/share` at `/mnt/host` inside the guest through
UML hostfs (`auto` only mounts when the directory already exists). It is live
and two-way, but hostfs does no ownership translation, does not support UNIX
sockets, and is a convenience rather than a confinement boundary. Restart the
instance to apply the change.

### X11 bridge

```sh
uml4t x11 <name> [--display N] [--stop] [-- <command...>]
```

Termux:X11 exposes its X server on a UNIX socket the guest cannot reach, so the
bridge listens on TCP `127.0.0.1:6000+N` and forwards it to that socket; inside
the guest, `DISPLAY=192.168.127.254:N` reaches the host through gvproxy's NAT.
It is software rendering only (no GPU), and it does not add X11 authentication.
With `--`, the command runs detached in the guest with `DISPLAY` set and its
output in `/tmp/uml4t-x11.log`.

`create --x11` (or `uml4t config set <name> x11.enabled 1`) auto-starts the
bridge with the instance; the `[x11]` config section holds `enabled` and
`display`.

### Host display (experimental)

```sh
uml4t display <name> [--stop]
```

`start` launches a detached vhost-user GPU/input viewer that presents guest
frames on Termux:X11 when the `[display]` section enables it:

```sh
uml4t config set <name> display.mode gpu      # off | gpu | thin (off disables)
uml4t config set <name> display.size 1280x720 # default 640x480, sides 64-4096
uml4t config set <name> display.x11_display 0 # display number, socket path, or empty to auto-discover
```

The viewer needs a guest kernel built with the display symbols
(`virtio_uml` + virtio-gpu/input); the current runtime kernel does not have
them, so guest-driven display is not validated yet. Presenter-level rendering
was validated against a live X server at 640x480, 1280x720 and 1280x1024.
Treat the display path as experimental.

### Guest Vulkan (alpha)

> **Guest Vulkan is alpha: it does NOT work reliably - many bugs, unstable,
> and it can hang or crash the guest. Keep it off unless you are
> experimenting.**

The guest Vulkan-RPC shim forwards Vulkan calls from the guest to the host's
Vulkan driver through the detached `__vk-daemon`:

```sh
uml4t create dev --gpu --x11   # guest Vulkan + auto-start the X11 bridge
uml4t config set dev gpu.mode vulkan
uml4t config set dev x11.enabled 1
uml4t start dev
```

The `[gpu]` section holds `mode` (`off|vulkan`), `port`, `token` and
`autostart`; `start`/`run` write the runtime port/token to `vk.port`/`vk.token`
in the instance runtime directory. `uml4t stop <name>` stops the daemon and the
X11 bridge.

Guest-side prerequisites (the sources are installed by `setup`, and
`/usr/local/sbin/u4t-vk-install` compiles them at boot):

```sh
apt-get update
apt-get install -y gcc libvulkan-dev libx11-dev
```

The ICD reads `UML4T_VK_HOST` (default `192.168.127.254`), `UML4T_VK_PORT`,
`UML4T_VK_TOKEN` and `VK_DRIVER_FILES` (point it at
`/usr/share/vulkan/icd.d/uml4t_icd.aarch64.json` on arm64 or
`uml4t_icd.x86_64.json` on x86_64). Without `gcc` the shim stays
disabled and boot prints a hint; `uml4t setup` and `uml4t repair <name> --init`
reinstall the sources and helper.

Known alpha limitations: many workloads are buggy, browser WebGL stays
software-rendered, and Firefox's content sandbox must be disabled under UML.

---

## Storage and filesystems

The native ext4 writer (`ext4.rs`) produces **ext2-layout images**: classic
inode/block layout with the `filetype` feature, no extents, no journal, no
`metadata_csum` and no `64bit`. The kernel's ext4 driver mounts them as "ext4
without a journal".

- **Geometry:** 4 KiB blocks, 32 KiB blocks per group, 8192 inodes per group
  (1 inode per 16 KiB), linear directories and `sparse_super` backups. New
  images reserve 32 GDT blocks so `storage grow` can work in place without
  relocating bitmaps or inode tables.
- **No journal, crash-tolerable via `repair --fsck`.** Unclean guest shutdown
  (`poweroff -f`, a killed app) can leave free-count/state drift; `repair
  --fsck` detects and fixes it (cross-verified with `e2fsck`). Disks are
  disposable: `reset` or `import` rebuilds from the base rootfs in seconds.
  Images created by the old `mke2fs` path still work; in-place repair refuses
  images that carry `metadata_csum`.
- **Android hardlinks.** Android `/data` refuses hardlinks, so `setup` replaces
  Ubuntu's hardlink farm with relative symlinks. Package upgrades can restore
  hardlinks; re-run `uml4t doctor` if that happens.

### Fast I/O (`--fast-io`)

An opt-in disk-wear reducer: on boot the guest remounts the root disk with
`noatime,nodiratime` and keeps `/var/cache/apt/archives` on a tmpfs. Journal-off
is deliberately **not** enabled, so crashes stay recoverable. The effect is
modest; the journal-less ext2 layout is the bigger factor and is already the
default.

### Practical advice

- Keep the store (`~/.uml4t`) on internal storage, not FUSE/sdcard.
- Give guests more RAM (`--mem 1G`+) so the guest page cache absorbs writes.
- 1–2 vCPUs are usually enough; more adds scheduler overhead for thread-heavy
  guest work (see [Performance](#performance)).

---

## How it works

UML4T boots the host-architecture UML kernel (`linux-bionic` on arm64,
`linux-x86_64` on x86_64) as a normal unprivileged process, with a PTY console
and a Unix control socket managed by a supervisor process.

- **Userspace mode: SECCOMP.** Guest syscalls execute in a stub process and
  trap through a seccomp BPF filter; stub and kernel hand off through a shared
  futex word plus a bounded busy-poll (`seccomp_spin`, default 10 µs). `ptrace`
  remains only in the fallback mode and teardown.
- **Address space: SKAS-style stub + MMU.** One stub process per guest mm; the
  guest threads of a process share it, serialized around `userspace()` by
  `mm->context.turnstile`.
- **SMP:** each vCPU is a host thread (IPIs use `pthread_sigqueue`).
- **Defaults:** 1 vCPU and 512 MB RAM per container.
- **I/O:** the root disk is a sparse ext4 image served over UML `ubd`, with the
  CI kernel's UBD flush and vectored-I/O patches.
- **Networking:** `vec0` over a BESS socket to a per-instance `gvproxy`
  process, which also owns the SSH forward.

---

## Performance

The performance investigation lives in [`docs/`](docs/); the consolidated
index is [`docs/performance-investigation-index.md`](docs/performance-investigation-index.md)
with reports for phases 1–5 and an implementation-readiness review. Numbers,
methods and confidence levels are in each report; these conclusions stayed
stable:

- **SECCOMP + SKAS/MMU remains the selected design.** No kernel redesign is
  justified by the evidence.
- **Thread-parallel guest work is limited by per-mm stub serialization**
  (source-verified: one stub process per mm, serialized around `userspace()` by
  the turnstile mutex).
- **Process-parallel work scales with vCPUs** (5.05× throughput at 8 vCPUs in
  Phase 3); thread-parallel work does not (0.93× at 8).
- **The cross-vCPU syscall penalty is unexplained.** It is not reproducibly a
  wall-time regression and has not been attributed to a specific mechanism.
- **`seccomp_spin=50` is an opt-in for pipe/IPC-heavy guests, not a universal
  win.** The gain is large and repeatable for `pipe_pingpong`; the evidence for
  syscall-thread mixes is weak, and 0 is measurably bad.
- **The global default stays 10 µs** (the UML kernel default).
- **No battery/thermal/power claim is supported.** That telemetry is
  unavailable on the reference device.
- **Display:** presenter-level output was validated at 640x480, 1280x720 and
  1280x1024; guest-driven display and long-run stress remain unvalidated.

### Tuning `seccomp_spin`

`seccomp_spin` is not a manager config key: it is passed through the
per-instance free-form kernel arguments string.

```sh
uml4t config set <name> backend.kernel_args "seccomp_spin=50"
uml4t restart <name>
# restore the default behaviour afterwards
uml4t config set <name> backend.kernel_args ""
```

`backend.kernel_args` is appended last to the kernel command line (so it can
override built-in arguments) and is not validated: a malformed value is
accepted silently.

### Benchmark harness

[`bench/`](bench/) contains the reproducible benchmark harness and raw results
used by the investigation:

```sh
bench/run.sh host 3                        # shell suite on the host
bench/run.sh guest umm 3                   # shell suite in a running guest (via uml4t exec)
bash bench/build.sh                       # compiled suite -> bench/bin/bench (needs zig)
bench/run.sh compiled-host 3
bench/run.sh compiled-guest umm 3
bench/run.sh compare <host-file> <guest-file>
```

See [`bench/README.md`](bench/README.md) for the suites, environment variables
and caveats.

---

## Build and test

### Rust manager

```sh
pkg install rust        # on Termux
cargo build --release
cargo test
```

The binary is at `target/release/uml4t`. `make install
PREFIX="$PREFIX"` is available too (`Makefile`).

CI runs the unit tests on an x86_64 Ubuntu host, cross-builds
`aarch64-linux-android` with the Android NDK (r27c, API 24+) and builds
`x86_64-unknown-linux-musl` with `musl-gcc`, then publishes `uml4t`,
`uml4t-x86_64` and `SHA256SUMS` on tags. The arm64 release binary is about
5.7 MB (stripped, thin LTO); the x86_64 one is a static musl binary. To
cross-compile arm64 locally:

```sh
NDK="${ANDROID_NDK_HOME:-$ANDROID_SDK_ROOT/ndk/27.2.12479018}"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android24-clang"
export CC_aarch64_linux_android="$CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER"
export AR_aarch64_linux_android="$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-ar"

rustup target add aarch64-linux-android
cargo build --release --target aarch64-linux-android
```

The result is `target/aarch64-linux-android/release/uml4t`, a normal
dynamically linked Android (bionic) executable for Termux - not a static musl
binary. It cannot run on the x86_64 build host.

For x86_64 Linux, with `musl-gcc` (Debian/Ubuntu: `musl-tools`):

```sh
rustup target add x86_64-unknown-linux-musl
CC_x86_64_unknown_linux_musl=musl-gcc cargo build --release --target x86_64-unknown-linux-musl
```

The result is `target/x86_64-unknown-linux-musl/release/uml4t`, a static musl
binary: CI verifies it has no `NEEDED` entries and no interpreter, so it runs
on any x86_64 Linux (including Termux x86_64).

### Kernel and runtime payload

[`.github/workflows/runtime-assets.yml`](.github/workflows/runtime-assets.yml)
(arm64) and
[`.github/workflows/runtime-assets-x86_64.yml`](.github/workflows/runtime-assets-x86_64.yml)
(x86_64) clone the same pinned kernel fork and commit, apply the UBD
flush/vectored-I/O patches from `kernel/patches/`, and build with the config in
`kernel/cfg-smp.txt` plus the Docker/netfilter/display symbols. arm64 uses
`SUBARCH=arm64` and the NDK r29 clang; x86_64 uses `SUBARCH=x86_64` and the
runner's native gcc, pinned to the baseline x86-64 ISA (`-march=x86-64
-mtune=generic`, no BMI2) with `CONFIG_X86_NATIVE_CPU` disabled. Each publishes
to its own release - `runtime-assets` (`linux-bionic`, arm64 payload) and
`runtime-assets-x86_64` (`linux-x86_64`, amd64 payload). Neither is marked
"latest"; `uml4t setup` fetches from the release matching its build
architecture.

The x86_64 kernel is built from the same fork on purpose: an earlier
mainline-built x86_64 UML kernel showed runaway guest memory growth during
installs, unpacking and downloads (observation). The root cause is a
hypothesis, not proven, and booting the x86_64 payload still has to be
validated - see [docs/x86_64-port.md](docs/x86_64-port.md).

---

## Repository layout

```
Cargo.toml                crate manifest (flate2, ruzstd, rustls+webpki-roots, russh+tokio)
Makefile                  build / install / test convenience targets
src/                      Rust manager sources (v2.2.0)
  main.rs                 CLI dispatch and command implementations
  cli.rs                  command registry, aliases, help, completion
  config.rs               INI v2 config, validation, legacy 1.x migration
  store.rs                assets, rootfs patching, ext4 images, kernel argv
  runtime.rs              supervisor, PTY, control socket, gvproxy lifecycle
  ext4.rs                 native ext4 writer (create/repair/grow)
  targz.rs                native tar.gz reader/writer
  deb.rs                  native .deb extraction
  download.rs             HTTPS downloads (rustls + webpki-roots)
  sha256.rs               native SHA-256
  sshclient.rs            built-in SSH client (russh + tokio)
  display.rs              vhost-user GPU/input display viewer
  presenter.rs            minimal X11 presenter
  vhost_gpu.rs            virtio-gpu command handling
  input.rs                virtio-input handling
  x11.rs                  Termux:X11 -> guest TCP bridge
  gpu.rs                  Vulkan-RPC host daemon lifecycle (alpha)
  vk.rs                   Vulkan-RPC protocol and daemon (alpha)
  probe.rs                GPU/host probes
  bench_hostfs.rs         internal hostfs mmap benchmark
  arch.rs                 architecture-specific constants
  util.rs                 colors, output, device/hostname detection, shell helpers
  guest_files.rs          embeds guest/* and vk/icd/* via include_str!
guest/                    guest init, network/SSH/Docker units and host-share helper
kernel/                   pinned UML config (cfg-smp.txt) + UBD patches
vk/icd/                   guest Vulkan ICD sources (alpha)

bench/                    benchmark harness (shell + compiled suites) and raw results
docs/                     performance investigation reports, x86_64 port report and indexes
.github/workflows/        build.yml, release.yml, runtime-assets.yml, runtime-assets-x86_64.yml
```

Guest scripts are owned by `guest/*`; `src/guest_files.rs` embeds them with
`include_str!`. The `@U4T_REBOOT_NR@` placeholder is substituted at runtime in
`src/store.rs`.

---

## Changelog

### 2.2.2

- **Guest systemd packages refreshed:** the pinned systemd `.deb` files and
  digests now match the runtime-assets payload (259.5-0ubuntu3.4 for both
  arm64 and amd64), fixing `uml4t setup` failing to fetch the systemd
  components.
- No other behaviour changes.

### 2.2.1

- **Private instance config:** new config files are written atomically with
  mode 0600, so instance configuration stays readable only by the owner.
- **x86_64 UML kernel build fix:** a new kernel patch
  (`0003-um-host-headers-guard-alloc-size.patch`) guards the kernel
  `__alloc_size__` macro around host glibc includes, fixing the x86_64 UML
  build.
- **Refreshed runtime pins:** the systemd `.deb` pins in both runtime-asset
  workflows are updated to 259.5-0ubuntu3.4 (arm64 and amd64), restoring both
  `runtime-assets` pipelines.
- No behaviour changes otherwise.

### 2.2.0

- **x86_64 port:** the manager now targets two host architectures -
  aarch64/Android (Termux, bionic `uml4t`) and x86_64 Linux (static musl
  `uml4t-x86_64`, also usable in Termux x86_64). `src/arch.rs` selects the
  runtime release tag (`runtime-assets` / `runtime-assets-x86_64`), kernel
  (`linux-bionic` / `linux-x86_64`), gvproxy, Ubuntu base (arm64 / amd64), base
  rootfs tag and `__NR_reboot` (142 / 169) at compile time.
- **x86_64 kernel and asset pipeline:** a new
  `.github/workflows/runtime-assets-x86_64.yml` builds the kernel from the same
  pinned fork as arm64 with `ARCH=um SUBARCH=x86_64` and the runner's gcc
  (baseline x86-64 ISA, `CONFIG_X86_NATIVE_CPU` off), and publishes
  `linux-x86_64`, `stub_exe`, gvproxy, the amd64 Ubuntu base, guest support and
  the amd64 systemd packages to the separate `runtime-assets-x86_64` release.
  The mainline-built x86_64 UML kernel showed runaway guest memory growth
  during installs/unpacking/downloads; using the shared fork is a hypothesis,
  not a proven fix.
- **Arch-derived guest paths:** the guest Vulkan ICD/installer paths follow the
  guest triplet (`aarch64-linux-gnu` / `x86_64-linux-gnu`), the hostfs benchmark
  uses the per-arch `msync` number, and the shutdown helpers get the per-arch
  reboot syscall.
- **CI and tests:** the arch-selection tests cover both branches on any host;
  CI runs the unit tests on x86_64, builds both manager targets and verifies
  the x86_64 binary is static. Booting the x86_64 guest is not validated yet -
  see [docs/x86_64-port.md](docs/x86_64-port.md).

### 2.1.1

- **Forward protocols:** `network forward add --proto tcp|udp|http`. UDP is
  forwarded natively by gvproxy (verified end-to-end); `http` is a label for
  TCP with byte-identical output and no measured behavioural difference.
- **Unique forward section names:** `rm` followed by `add` could create
  duplicate `[forward.fN]` sections and silently drop a forward on reload; new
  names now use the highest suffix + 1, with a regression test.
- **HOME/TMPDIR fallbacks:** when `$HOME` is missing or unwritable the store
  falls back to `$PWD/.uml4t` or the executable directory, and the kernel child
  always gets a writable `TMPDIR` - UML4T now runs from generic Android terminal
  emulators, not just Termux.
- **Repository restructure:** the Rust crate is at the repository root, kernel CI
  inputs live in `kernel/`, and the frozen C++ reference tree is gone.
- **Docs:** README cleanup and updated store/port-forward documentation.

### 2.1.0

- **Runtime fixes:** an Exec client disconnect no longer leaves the supervisor
  stuck "busy"; the done-marker scanner caps pid digits to restore its overlap
  invariant; the presenter's 32-bpp encoder validates the input length before
  allocating; the boot scanner is test-only.
- **`backend.kernel_args` wiring:** extra kernel parameters are now passed to
  the kernel (appended last), enabling per-instance `seccomp_spin` and
  block-layer experiments.
- **Display fast path:** 32-bpp presenter path and row-wise rectangle
  conversion, verified byte-identical against the generic path; the viewer
  sleeps only when idle.
- **Benchmark and performance work:** `bench/` harness, hostfs mmap benchmark,
  and the phase 1–5 investigation plus readiness review in `docs/`. No product
  or kernel defaults were changed.
- **Docs:** rewritten README and the performance investigation index.

### 2.0.0

- **Self-contained runtime:** native ext4 writer, tar.gz reader/writer, `.deb`
  extraction, HTTPS downloader, SSH client and SHA-256; only `$EDITOR` remains
  as an optional external.
- **Host display:** `uml4t display <name> [--stop]` and the `[display]` section
  (`mode = off|gpu|thin`, `size`, `x11_display`) drive a virtio-gpu/input
  viewer presenting on Termux:X11 (experimental).
- **X11 bridge:** `uml4t x11` plus the `[x11]` section (`enabled`, `display`)
  forward Termux:X11 to the guest over TCP.
- **Guest Vulkan (alpha):** `[gpu]` section, `create --gpu`/`--x11`, the host
  `__vk-daemon`, and guest ICD sources/installer installed by `setup` and
  `repair --init` (compiled in the guest when `gcc` is present). It does **not**
  work reliably - many bugs, unstable, can hang or crash the guest.
- **Alpha limitations:** browser WebGL stays software-rendered; Firefox's
  content sandbox must be disabled under UML.

Older 1.x release notes are in the git history.

---

## FAQ

**Does Docker run inside UML4T?**
Docker runs inside the guest because the CI-built UML kernel includes cgroups,
namespaces, overlayfs, veth/bridge and netfilter. The base image is minimal, so
install Docker Engine with the guest's `apt`. The Termux host itself still
cannot run Docker without root.

**Can the guest reach the internet?**
Yes, by default: gvproxy provides DHCP/DNS/NAT over a BESS socket and the guest
gets `vec0` at `192.168.127.2/24`. Use `--no-network` to opt out.

**How do I connect over SSH?**
Use `uml4t ssh <name>` while the guest is running, or `ssh -p <port>
root@127.0.0.1`. The password is `root`; the forwarded port is shown by
`uml4t info <name>`.

**Do I need to install anything on a fresh Termux?**
No. `pkg update` is enough for the core flow. The only optional external is
`$EDITOR`/`$VISUAL` for `config edit` (the interactive menu works without it).
No `dpkg`, `e2fsprogs`, `tar`, `gzip`, `curl` or `openssh` packages are needed
at runtime.

**Is `uml4t ssh` different from OpenSSH?**
System `ssh` is used when present (same arguments). When it is absent, the
built-in pure-Rust client is used automatically: it accepts host keys on first
connect and pins them in the instance's `ssh_known_hosts`.

**Exit killed my VM on an older build.**
Old `/init` used `exec /bin/bash -i`, so exiting PID 1 panicked the kernel.
Current patches use a getty respawn loop (like Podroid's `::respawn:` inittab
entry).

**Why is my hostname `SM-X230`?**
That is Android's `ro.product.model`, read via `/system/bin/getprop`,
sanitized and passed as `uml4t.hostname=` on the kernel command line. Override
it with `--hostname` at creation (or edit the instance config later).

**Is the default `root`/`root` login safe?**
No - it is a documented local development convenience. Change it with `passwd`
inside the guest, and treat the SSH forward as a development convenience too.
See [DISCLAIMER.md](DISCLAIMER.md).

**Is this a rewrite? Will my containers survive?**
The Rust manager at the repository root is the implementation. Configs, disks,
SSH ports, control-socket protocol and guest patches are unchanged, so existing
`~/.uml4t` stores keep working without migration.

---

## Acknowledgements

UML4T stands on a lot of open-source work:

- **User-Mode Linux** via the [`Raymer8639/linux-um-arm64`](https://github.com/Raymer8639/linux-um-arm64)
  fork (pinned commit `169b17ff3f66d507cb137b770ceb1fd9f4547a32`, built by CI
  with the NDK) - the guest kernel, including `virtio_uml`. Kernel configuration
  and packaging reference:
  [`michaelamoetoevsky/uml4termux`](https://github.com/michaelamoetoevsky/uml4termux).
- **gvproxy** ([`containers/gvisor-tap-vsock`](https://github.com/containers/gvisor-tap-vsock),
  v0.9.0) - userspace networking: BESS transport, DHCP, DNS and NAT.
- **Termux:X11** - the X server the X11 bridge and display presenter target.
- **QEMU / libvhost-user**, **virglrenderer** and **rust-vmm**
  (`vhost-device-gpu`, `virtio-queue`, `vm-memory`) - references for the
  vhost-user GPU backend and virtqueue/memory handling.
- **Mesa** (virgl, zink, llvmpipe, lavapipe, Venus) - the guest OpenGL/Vulkan
  stack.
- **uproot** - the userspace GPU shim and host daemon architecture the
  Vulkan-RPC path is modelled on.
- **Khronos Group** - the Vulkan specification and headers.
- **Canonical / Ubuntu** and **systemd** - the guest base image and the pinned
  systemd packages used by `create --init systemd`.
- **Rust crates** - `flate2`, `ruzstd`, `rustls`, `webpki-roots`, `russh`,
  `tokio`.
- **Podroid** ([ExTV/Podroid](https://github.com/ExTV/Podroid)) - login-respawn
  inspiration.
- **Guest support:** Ubuntu 26.04 `busybox-static`, `dropbear-bin` and their
  library dependencies.

## License

UML4T is MIT-licensed - see [LICENSE](LICENSE). Read
[DISCLAIMER.md](DISCLAIMER.md) before running it.
