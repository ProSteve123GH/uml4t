# UML4T

**Current stable release: 2.0.0** (aarch64 / Termux).

2.0 adds the self-contained runtime, host display and X11 bridge, and the
experimental guest Vulkan path (alpha: does NOT work reliably - many bugs,
unstable, can hang or crash the guest) on top of the 1.3.0 manager; the release
notes are in the [Changelog](#changelog).

The manager is implemented in the **Rust crate at `rust/`** — feature/byte parity with
the frozen C++ v1.3.0 tree in `arm64/`, which remains in the repo as the reference
implementation. Guest scripts still come from `arm64/patches/guest/` and are embedded at
compile time via `include_str!`; the `@U4T_REBOOT_NR@` token is substituted at runtime,
exactly as the C++ did.

**A single aarch64 Android (bionic) binary that manages Ubuntu 26.04 User-Mode Linux
containers on Termux / Android (aarch64).**

UML4T boots a real Linux kernel as an ordinary process, gives each
container its own sparse ext4 disk(s), a PTY console, a Unix control socket, a userspace
network with NAT/DHCP, and a built-in Dropbear SSH server. No root, no proot, no QEMU.

The **Rust crate at `rust/` is the maintained port**; the C++ tree in `arm64/`
is frozen at v1.3.0 and kept as the reference implementation. Guest scripts are
still owned by `arm64/patches/guest/` and embedded at compile time via
`include_str!`; the `@U4T_REBOOT_NR@` token is substituted at runtime in
`rust/src/store.rs`, exactly as the C++ did.

> ℹ️ Docker cannot run on the **Termux host**, but it runs normally *inside the UML guest*,
> where the guest kernel provides cgroups, namespaces, overlayfs and netfilter. `dockerd` is
> auto-started on first use. Read [DISCLAIMER.md](DISCLAIMER.md) before you start.

---

## Features

- 🧱 **One binary** — `setup`, `doctor`, `create`, `ls`, `info`, `stats`, `run`, `start`,
  `stop`, `restart`, `console`, `ssh`, `exec`, `logs`, `rename`, `reset`, `repair`, `rm`,
  `export`/`import`, `backup`/`restore`, `storage`, `config`, `profile`, `network`,
  `display`, `completion`, `version`, `x11`.
- 📁 **Host share** — `config set <name> resources.host_share on|auto|off` mounts
  `~/.uml4t/instances/<name>/share` at `/mnt/host` inside the guest (live two-way,
  no ownership translation, UNIX sockets not supported, confinement root caveat).
- 🖥️ **X11 bridge** — `uml4t x11 <name> [--display N] [--stop] [-- <cmd...>]` forwards
  the host's Termux:X11 UNIX socket to the guest over TCP (software rendering only,
  no cookie auth, no GPU). `create --x11` (or `config set <name> x11.enabled 1`)
  auto-starts it with the instance; the `[x11]` section holds `enabled` and `display`.
- 🎮 **Guest Vulkan (alpha)** — **does NOT work reliably at the moment - many bugs,
  unstable, can hang or crash the guest. Keep it off unless you are experimenting.**
  `create --gpu` (or `config set <name> gpu.mode vulkan`) forwards guest Vulkan calls
  to the host GPU through a detached `__vk-daemon`; the ICD sources and
  `/usr/local/sbin/u4t-vk-install` are installed by `setup` and `repair --init`, and
  the ICD is compiled in the guest at boot when `gcc` is present. Browser WebGL
  currently stays software-rendered, and Firefox's content sandbox must be disabled
  under UML.
- 🖼️ **Host display** — `uml4t display <name> [--stop]` reports or stops the detached
  virtio-gpu/input viewer that `start` launches when the `[display]` section enables it
  (`mode = off|gpu|thin`, `size`, `x11_display`); it needs a guest kernel built with
  the display symbols (the current runtime kernel lacks them).
- 🧺 **Machine-friendly output** — global `--json`, `--verbose`, `--quiet`, `--dry-run`
  (show actions without changing anything) and shell completion for bash/zsh/fish.
- 🧯 **`instance repair`** — restore guest init/helpers and fix a dangling
  `/etc/resolv.conf` or run native ext4 `fsck` straight from the CLI (deep recovery after
  a crash; also fixes free-count/state drift from unclean `poweroff -f`). `repair --fsck`
  reports at most 1000 findings, then `… truncated: N more findings`; corrupt directory
  sizes are reported once instead of walking every block.
- 🐧 **Ubuntu 26.04.1 LTS** guest, pinned by SHA-256.
- 💾 **Persistent sparse ext4** root disk per container + optional second disk mounted at
  `/data`.
- ⚙️ **Configurable** memory (`--mem`), vCPUs (`--cpus`), disk size (`--disk`), hostname
  (`--hostname`, defaults to your **Android device model**, e.g. `SM-X230`), and SSH port.
- 🌐 **Guest internet** through `gvproxy`: BESS transport, DHCP, DNS and userspace NAT.
  No host root, TUN/TAP or proot required.
- 🔐 **Built-in SSH**: Dropbear runs as `root`/`root` on guest `:22`; the manager forwards a
  host loopback port (`uml4t ssh <name>`) so external SSH clients can connect. The `ssh`
  subcommand uses the system OpenSSH when available; otherwise a built-in pure-Rust client
  (via `russh`) is used automatically — same args, accepts host keys on first connect.
- 🐳 **Docker inside the guest**: the CI kernel is built with the required cgroup v2,
  overlayfs, veth/bridge and netfilter symbols. `dockerd` starts automatically on the first
  `docker` command; no systemd needed.
- 🎨 **Beautified CLI**: colored v1.1-style help with the ASCII banner, detailed
  command help, aliases, shell completion, and global `--json`, `--quiet`, `--verbose`,
  `--dry-run`, `--color`, `--no-color`, `--ascii`. No interactive dashboard by default.
- 🧰 **Extended commands**: `stats`, `repair`, `profile`, `config`, `network`,
  `storage usage/grow`, `export/import`, `backup/restore`.
- 🖥️ **Optional init choice**: `create --init current|systemd`. systemd guests get pinned
  Ubuntu packages plus UML4T networking/Dropbear/Docker units; the default remains the
  custom `/init`.
- 📺 **Live boot log streaming** on `run` until the login prompt appears.
- 🔁 **Podroid-style login**: `exit` logs out and getty respawns a fresh `login:`.
  `poweroff -f` is the clean VM shutdown.
- 🧩 **Self-contained guest patches** embedded at compile time (see
  [patches/README.md](patches/README.md)).
- 🏗️ **CI-built kernel** from the pinned arm64 UML tree, with the cgroup, namespace,
  overlayfs, veth/bridge and netfilter symbols Docker expects.
- ⚡ **Zero-install self-contained runtime** — native ext4 writer (create/repair/grow),
  native tar.gz reader/writer, native `.deb` extraction, native HTTPS (rustls +
  webpki-roots), built-in SSH client (russh), native SHA-256. Only `$EDITOR` (for
  `config edit`) remains as an optional external.

---

## Install (Termux, aarch64)

```sh
pkg update
mkdir -p "$HOME/.local/bin"
curl -fL --retry 3 -o "$HOME/.local/bin/uml4t" \
  https://github.com/ProSteve123GH/uml4t/releases/latest/download/uml4t
chmod +x "$HOME/.local/bin/uml4t"
export PATH="$HOME/.local/bin:$PATH"   # add to ~/.bashrc

uml4t version
uml4t setup                            # kernel + gvproxy + rootfs + guest support
uml4t doctor
```

### `setup` fetch sources

`uml4t setup [--force] [--github-ip[=IP]] [--github-proxy[=PREFIX]]`

The command downloads the runtime assets (kernel, gvproxy, Ubuntu base, guest support)
from the `runtime-assets` GitHub release. Each asset is verified against the
`SHA256SUMS` manifest regardless of the fetch path.

**Tier order** (each tier falls through on failure):

| Flags | Order |
|-------|-------|
| (none) | direct → pinned IP pool → proxy |
| `--github-ip` | IP pool → direct → proxy |
| `--github-proxy` | proxy → direct → IP pool |
| both | proxy → IP pool → direct |

- `--github-ip` with a value pins that address; bare `--github-ip` uses a bundled
  pool of `github.com` edge IPs (`140.82.112.3`, `140.82.113.3`, `140.82.114.3`).
  They can go stale; override with `UML4T_GITHUB_IP=1.2.3.4,5.6.7.8` (comma-separated).
  One address is used for every GitHub host, including redirects to
  `objects.githubusercontent.com`; the real hostname is still used for the `Host`
  header and TLS SNI/certificate verification, so a hijacked DNS answer fails
  loudly instead of being trusted.
- `--github-proxy` defaults to the prefix `https://githubproxy.cc/`
  (append-the-original-URL style) and accepts any other prefix. Note the
  upstream's documented limits: public repos only, 100 MiB per file, short edge
  cache. The env equivalent is `UML4T_GITHUB_PROXY=1` (default prefix) or
  `UML4T_GITHUB_PROXY=https://your-proxy/`.
- The new info line (`• fetching via github ip …` or `• fetching via proxy …`)
  only appears when a non-direct tier is used.

Use case: hosts inside proot containers where `/etc/hosts` cannot be edited and
DNS answers are hijacked.

**Zero-install self-contained runtime.** A fresh Termux needs no extra `pkg install`
for the core flow. The binary now includes native implementations for everything that
previously required external tools:

- **ext4 disk images** — `ext4.rs` creates sparse images from a rootfs dir,
  repairs them in place (`repair --fsck`), and grows them (`storage grow`) without
  `mke2fs`/`e2fsck`/`resize2fs`/`debugfs`. Images are ext2-layout (4 KiB blocks,
  1 inode per 16 KiB, linear directories, no xattrs/extents/checksums/journal)
  mounted by the kernel's ext4 driver.
- **tar.gz read/write** — `targz.rs` extracts base rootfs and guest support, and
  writes `export`/`import`/`backup`/`restore` archives, replacing external `tar`/`gzip`.
  File modes are preserved exactly: extracted modes match `tar -tvzf` (e.g.
  `/etc/shadow` 0640, `/tmp` 1777, setuid binaries 04755). Symlink targets are kept
  verbatim (absolute or relative) and a symlink-escape guard prevents extraction
  through pre-existing symlinks.
- **HTTPS downloads** — `download.rs` uses `rustls` + `webpki-roots` (Mozilla root
  store) with redirect following, chunked transfer decoding, streaming and progress
  reporting, replacing `curl`. Redirects are HTTPS-only; a server cannot downgrade
  the download to plain HTTP.
- **SSH client** — `sshclient.rs` uses `russh` + minimal `tokio` for a pure-Rust
  client. `uml4t ssh` uses the system OpenSSH when present (unchanged args), and
  falls back to the built-in client when `ssh` is absent. The built-in path accepts
  host keys on first connect (`StrictHostKeyChecking=accept-new` equivalent) and
  pins them in `~/.uml4t/instances/<name>/ssh_known_hosts` (the same file OpenSSH
  uses); a changed key aborts before the password is sent.
- **SHA-256** — `sha256.rs` verifies all asset checksums at `setup` time.

**Remaining optional external** (only one):
- `$EDITOR` / `$VISUAL` — used only by `config edit` (interactive menu works without).

No `e2fsprogs`, `tar`, `gzip`, `curl`, or `openssh` packages are required at runtime.

The stable release contains the manager binary (`uml4t` for aarch64/Termux) plus
`SHA256SUMS`. Its runtime payload is published in the separate `runtime-assets`
release (`linux-bionic` / `gvproxy-linux-arm64` / arm64 base). The manager binary is
a normal dynamically linked Android (bionic) executable for Termux — not a static musl
binary.

That release carries `stub_exe`, the Ubuntu 26.04.1 base mirror,
`guest-support.tar.gz` (BusyBox + Dropbear), and the pinned Ubuntu 26.04.1 systemd
`.deb` packages used by `create --init systemd`. `SHA256SUMS` there is the manifest
used by `setup`.

`setup` stores everything under `~/.uml4t`:

```
~/.uml4t/
├── bin/linux-bionic, stub_exe, gvproxy-linux-arm64
├── cache/ubuntu-base-26.04.1-base-arm64.tar.gz, guest-support.tar.gz, SHA256SUMS
├── base/                            # patched rootfs, extracted once
└── instances/<name>/                # config, rootfs.ext4, data.ext4, run/
```

## First container

```sh
uml4t create ubuntu --mem 768M --cpus 2 --disk 3G --data 1G
uml4t run ubuntu
```

`run` streams kernel boot messages, then hands you the guest console. Log in with:

```
login: root
password: root
```

Type `exit` to log out — you get another `login:` prompt (the guest keeps running).
Use `poweroff -f` to actually stop the VM.

### Detached / background mode

```sh
uml4t start ubuntu          # boots in background, streams boot log, then detaches
uml4t console ubuntu        # attach; Ctrl-D detaches without stopping the guest
uml4t ssh ubuntu            # host loopback -> guest :22 (root / root)
uml4t exec ubuntu 'uname -a; cat /etc/os-release'
uml4t logs ubuntu           # tail console.log
uml4t stop ubuntu           # sync + clean poweroff via control socket
```

### SSH from outside the guest

Each container gets a deterministic loopback port (shown by `create`, `info`, `start`,
`run` and `ssh`). The manager's convenience command is:

```sh
uml4t ssh ubuntu
uml4t ssh ubuntu 'docker ps'   # run a remote command
```

Equivalent direct command:

```sh
ssh -p <port> root@127.0.0.1
```

The port defaults to the `22000–29999` range and can be pinned at creation:

```sh
uml4t create ubuntu --ssh-port 2222
```

`gvproxy` binds its SSH forward to `127.0.0.1` only. To reach it from another device on
your LAN, forward that loopback port from Termux (for example with `socat` or an SSH
`-L` tunnel) and treat the host key as a disposable development key.

**`uml4t ssh` backend**: uses system OpenSSH when `ssh` is on `PATH`; otherwise a
built-in pure-Rust client (via `russh`) is used automatically — same args.

- The built-in client prompts `root@127.0.0.1's password:` (echo off, up to 3
  attempts) when stdin is a TTY, and uses `UML4T_SSH_PASSWORD` (else `root`) when
  it is not — so scripts keep working.
- Host keys are trust-on-first-use pinned in
  `~/.uml4t/instances/<name>/ssh_known_hosts` (the same file OpenSSH uses); a
  changed key aborts before the password is sent.
- Non-interactive `ssh <name> <cmd>` has a 5-minute inactivity timeout;
  interactive sessions have none.

### Guest networking

The ARM64 UML kernel exposes `vec0` over BESS to `gvproxy`, which provides DHCP and NAT on
`192.168.127.0/24`:

```
guest   192.168.127.2/24
gateway 192.168.127.1
DNS     host resolvers (Termux $PREFIX/etc/resolv.conf, e.g. 8.8.8.8)
```

The guest `/init` first tries DHCP, then falls back to a static lease. Android has no
`/etc/resolv.conf` for gvproxy's built-in DNS to read, so the manager passes the host's
IPv4 resolvers to the guest on the kernel command line (`uml4t.dns=`). Internet access is
available immediately; install packages with the guest's own `apt`. To boot without
networking, use `uml4t create <name> --no-network`.

### Docker inside the guest

The runtime kernel is built with the prerequisites Docker needs (`CPUSETS`, `BLK_CGROUP`,
`BLK_DEV_THROTTLING`, `OVERLAY_FS`, `VETH`, `BRIDGE`, `NF_NAT`, netfilter, namespaces and
cgroup v2). After booting a network-enabled guest:

```sh
apt update
apt install -y docker.io
docker run --rm hello-world
docker run -it --rm ubuntu:24.04 bash
```

With the default `current` init there is no systemd; `/init` installs a `docker` wrapper
that starts `dockerd` on the first `docker` command and waits for `/var/run/docker.sock`.
If Docker is not installed yet, `docker` prints the `apt install` hint instead of failing.
With `create --init systemd` the guest boots `/sbin/init` instead; UML4T installs a Docker
unit alongside the Dropbear and networking units.

Docker is happiest with more RAM; create guests with `--mem 1G` or more for containers.
This is a development sandbox, not a hardened OCI host. The host Termux environment still
cannot run Docker directly.

### Guest Vulkan (alpha): unstable, keep it off

> ⚠️ **Guest Vulkan (alpha): does NOT work reliably at the moment - many bugs,
> unstable, can hang or crash the guest. Keep it off unless you are experimenting.**

The guest Vulkan-RPC shim forwards Vulkan calls from the guest to the host's Vulkan
driver (Mali on this device). It is experimental and unstable:

- It may report the host GPU (`Mali-G615 MC2`) in `vulkaninfo`, but that does not
  mean it is usable: many workloads are buggy, and some hang or crash the guest.
- Browser WebGL currently stays software-rendered. Firefox inside the guest needs
  its content sandbox disabled under UML, or pages fail to start.

Enable it per container only if you are experimenting (both toggles default to off):

```sh
uml4t create dev --gpu --x11   # guest Vulkan + auto-start the X11 bridge
uml4t config set dev gpu.mode vulkan
uml4t config set dev x11.enabled 1
uml4t start dev
```

The `[gpu]` section holds `mode` (`off|vulkan`), `port`, `token` and `autostart`.
`start`/`run` then launch the hidden `__vk-daemon` (port/token in the instance runtime
directory: `vk.port`, `vk.token`) and, independently, the Termux:X11 bridge.
`uml4t stop dev` stops both.

Guest prerequisites for the ICD build (the sources are installed by `setup`, and
`/usr/local/sbin/u4t-vk-install` compiles them at boot):

```sh
apt-get update
apt-get install -y gcc libvulkan-dev libx11-dev
```

Inside the guest the ICD reads `UML4T_VK_HOST` (default `192.168.127.254`),
`UML4T_VK_PORT`, `UML4T_VK_TOKEN` and `VK_DRIVER_FILES` (point it at
`/usr/share/vulkan/icd.d/uml4t_icd.aarch64.json`). Without gcc the shim stays
disabled and boot prints a hint; `uml4t setup` and `uml4t repair <name> --init`
reinstall the sources and helper.

### Multiple containers

```sh
uml4t create dev  --mem 768M --disk 2G
uml4t create test --mem 512M --disk 2G --hostname testbox
uml4t start dev
uml4t start test
uml4t ls
uml4t rename test qa
uml4t reset qa              # wipe guest disks, keep config
uml4t rm qa                 # stop + delete everything
```

> Keep an eye on free RAM — each guest defaults to 512 MB and phones have limited memory.
> Run one or two guests at a time.

---

## Command reference

| Command | Description |
|---|---|
| `uml4t setup` | Download/verify kernel, gvproxy, rootfs and guest support; patch the base. |
| `uml4t doctor` | Check host tools, asset checksums, patches, login and guest support. |
| `uml4t create <name> [flags]` | Create a container with sparse ext4 images. |
| `uml4t ls` | Table of containers with state badges. |
| `uml4t info <name>` | Detailed config, network/SSH ports and runtime paths. |
| `uml4t run <name> [--background]` | Boot and attach to the live console; `--background` detaches. |
| `uml4t start <name>` | Boot detached, stream boot log, return to shell. |
| `uml4t stop <name>` | Clean shutdown (`sync; poweroff -f`). |
| `uml4t restart <name>` | Stop then start. |
| `uml4t console <name>` | Attach: Ctrl-D detaches, Ctrl-] stops, Ctrl-$ shows SSH address/port. |
| `uml4t ssh <name> [cmd...]` | SSH into the guest through the host loopback forward. |
| `uml4t exec <name> <cmd...>` | Run a command through the guest console. |
| `uml4t logs <name> [-f] [-n N]` | Show `console.log` (last 40 lines; `-f` follows). |
| `uml4t rename <old> <new>` | Rename a stopped container. |
| `uml4t reset <name>` | Delete and recreate guest disks from the base. |
| `uml4t repair <name> [--init] [--resolv] [--fsck]` | Repair a broken image in place (`--init` also restores the Vulkan shim). `--fsck` reports ≤1000 findings. |
| `uml4t rm <name>` | Stop and delete a container. |
| `uml4t stats <name>` | Runtime state, host RSS, disk usage, SSH port (`--json`). |
| `uml4t export <name> [out.tar.gz]` | Write config + ext4 disks as one archive. |
| `uml4t import <in.tar.gz> [--name x] [--force]` | Restore an instance. |
| `uml4t backup <name>` | Timestamped copy under `~/.uml4t/backups/`. |
| `uml4t restore <in.tar.gz> [--name x] [--force]` | Restore from a backup. |
| `uml4t storage usage [name]` | Store, base rootfs and per-instance disk usage. |
| `uml4t storage grow <name> <size> [--data]` | Grow a stopped instance's ext4 disk. |
| `uml4t config <show/get/set/reset/validate/migrate/edit> <name>` | Tune settings. |
| `uml4t profile <list/show/save/apply/delete>` | Built-in and saved presets. |
| `uml4t network <inspect/dns/forward add|list|rm> <name>` | Networking and port forwards. |
| `uml4t completion bash\|zsh\|fish` | Print a shell completion script. |
| `uml4t version` | Version and provenance. |
| `uml4t display <name> [--stop]` | Host GPU display viewer (virtio-gpu/input → Termux:X11); `--stop` kills it. |
| `uml4t x11 <name> [--display N] [--stop] [-- <cmd...>]` | Bridge Termux:X11 to the guest over TCP. |

### `create` flags

| Flag | Default | Meaning |
|---|---|---|
| `-m, --mem 512M` | `512M` | Guest RAM (UML `mem=`). |
| `-c, --cpus N` | `1` | vCPUs (`ncpus=`, max 64). |
| `-s, --disk 2G` | `2G` | Sparse root ext4 size. |
| `-d, --data SIZE` | `0` | Optional second disk mounted at `/data`; `0` disables. |
| `-H, --hostname NAME` | device model | Guest hostname (sanitized to RFC-1123-ish). |
| `-p, --ssh-port PORT` | auto `22000–29999` | Host loopback port forwarded to guest `:22`. |
| `--no-network` | off | Don't start gvproxy or attach `vec0`. |
| `--gpu` / `--no-gpu` | off | Forward guest Vulkan to the host GPU (alpha: does NOT work reliably - many bugs, unstable, can hang or crash the guest). |
| `--x11` / `--no-x11` | off | Auto-start the Termux:X11 bridge with the instance. |
| `--fast-io` | off | Opt-in: `noatime` remount + apt cache in tmpfs (see below). |
| `--io-cache MB` | `128` | **Reserved; currently no effect** (accepted and validated 8–4096 MB). |
| `--profile NAME` | — | Start from a built-in or saved profile. |

Global flags: `--no-color`, `--ascii`, `--json`, `--quiet`, `--verbose`, `--dry-run`.
Put them before the subcommand, e.g. `uml4t --dry-run config set ubuntu memory 1G` shows the
change without writing it.

### Port forwarding

The guest SSH forward is created automatically. For additional host→guest forwards,
stop the instance and add an unprivileged port (1024–65535 only):

```sh
uml4t network forward add ubuntu 8080:80
uml4t network forward list ubuntu
uml4t network inspect ubuntu
```

Forwards are written to a gvproxy YAML only when they exist; the default CLI invocation is
unchanged otherwise. Restart the instance for changes to apply.

### Fast I/O (`--fast-io`)

An opt-in reduce-disk-wear mode. On boot the guest remounts the root disk with
`noatime,nodiratime` and keeps `/var/cache/apt/archives` on a tmpfs (RAM). `--fast-io`
drives writes into memory for package installs and log churn. Journal-off is deliberately
**not** enabled, so crashes stay recoverable.

### Storage and filesystem

The native ext4 writer (`ext4.rs`) produces **ext2-layout images** (classic inode/block
layout, `filetype` feature, no extents, no journal, no `metadata_csum`, no `64bit`).
The kernel's ext4 driver mounts them as "ext4 without a journal."

- **No journal → faster writes, crash-tolerable via `repair --fsck`.** Unclean guest
  poweroff (`poweroff -f`) leaves free-count/state drift; `repair --fsck` detects and
  fixes it (cross-verified with `e2fsck`). Disks are disposable — `reset` or `import`
  rebuilds from the base rootfs in seconds.
- **Geometry:** 4 KiB blocks, 32 KiB blocks/group, 8192 inodes/group (1 inode per 16 KiB),
  linear directories, `sparse_super` backups. New images reserve 32 GDT blocks so
  `storage grow` works in place without relocating bitmaps/inode tables.
- **Compatibility:** Images created by the old `mke2fs` path still work. In-place repair
  refuses images that have `metadata_csum` (the native writer never emits them).
- **`--fast-io` is modest.** It only adds `noatime,nodiratime` remount and an apt-cache
  tmpfs. The real performance lever is the journal-less ext2 layout, which the native
  writer already uses by default.
- **Practical performance advice** (no benchmark promises):
  - Keep the store (`~/.uml4t`) on **internal storage**, not FUSE/sdcard.
  - Give guests more RAM (`--mem 1G`+) — the guest page cache absorbs most writes.
  - 1–2 vCPUs (`--cpus 1` or `2`) is usually enough; more adds scheduler overhead.

---

## Build from source (CI-friendly)

Builds are done in GitHub Actions so your phone does not have to compile. The primary
manager is the Rust crate in `rust/`:

```sh
git clone -b uml4t https://github.com/ProSteve123GH/uml4t.git
cd uml4t/rust
pkg install rust   # on Termux/aarch64
cargo build --release
cargo test
```

Binary at `rust/target/release/uml4t`. `make -C rust install PREFIX=…` is also available
(`rust/Makefile`). CI cross-builds with the Android NDK for `aarch64-linux-android`
(API 24+ because bionic exposes `forkpty()` from API 23) and publishes `uml4t` +
`SHA256SUMS`.

The frozen C++ reference in `arm64/` can still be built with Zig 0.17.1 if desired
(e.g. for differential testing):

```sh
cd uml4t/arm64
./tools/embed-patches.sh    # regenerate src/guest_files.inc from patches/guest/*
./build.sh                  # -> build/uml4t (aarch64-linux-musl, static)
```

The payload pipeline is separate from the stable release and is not marked "latest":
`.github/workflows/runtime-assets.yml` applies the pinned UBD kernel patches
(`arm64/ci/kernel/patches/`), cross-builds the arm64 UML kernel from
`Raymer8639/linux-um-arm64` with NDK r29, and publishes to **`runtime-assets`**.
It mirrors the Ubuntu 26.04.1 base and gvproxy, builds the BusyBox + Dropbear support
archive, and fetches the matching systemd packages. `.github/workflows/runtime-assets.yml`
is unchanged.

## Changelog

### 2.0.0
- **Self-contained runtime:** native ext4 writer, tar.gz reader/writer, `.deb`
  extraction, HTTPS downloader, SSH client and SHA-256; only `$EDITOR` remains
  as an optional external.
- **Host display:** `uml4t display <name> [--stop]` and the `[display]` section
  (`mode = off|gpu|thin`, `size`, `x11_display`) drive a virtio-gpu/input viewer
  presenting on Termux:X11.
- **X11 bridge:** `uml4t x11` plus the `[x11]` section (`enabled`, `display`)
  forward Termux:X11 to the guest over TCP.
- **Guest Vulkan (alpha):** `[gpu]` section, `create --gpu`/`--x11` flags, the
  host `__vk-daemon`, and the guest ICD sources/installer auto-installed by
  `setup` and `repair --init` (compiled in the guest when `gcc` is present).
  It does **not** work reliably at the moment - many bugs, unstable, can hang
  or crash the guest. Keep it off unless you are experimenting.
- **Alpha limitations:** browser WebGL currently stays software-rendered; the
  Firefox content sandbox must be disabled under UML.

### 1.2.0
- CLI: non-interactive by default; colored v1.1-style help with the ASCII banner;
  detailed help, aliases, completion, JSON/quiet/verbose/dry-run/color flags.
- New instance commands: `stats`, `repair`, `profiles`, `config`, `network`,
  `storage usage/grow`, `export/import`, `backup/restore`.
- `create`: `--fast-io`, `--io-cache`, `--profile`, `--init current|systemd`, MB/GB
  sizes (bare numbers default to GiB/MiB), wizard and `--wizard`/`--no-wizard`.
- `run`: attaches to the live console; `--background` detaches. Console keys:
  Ctrl-D detach, Ctrl-] stop, Ctrl-$ show host SSH address and port.
- Guest: optional systemd with pinned packages and units; silent login respawn;
  `repair --systemd` for existing images.
- I/O: native SHA-256 and tar.gz reader; UBD flush fix and vectored I/O patches.
- Version numbering: this is the 2.0 CLI work released as 1.2.0.

### Rust port
- 1:1 Rust port of the C++ manager (same CLI/help/completion output, config format +
  legacy migration, native SHA-256/tar.gz, forkpty supervisor + control socket protocol,
  gvproxy lifecycle and guest embedding).
- **Self-contained runtime:** native ext4 writer (`ext4.rs`) for image create/repair/grow,
  native tar.gz reader/writer (`targz.rs`), native `.deb` extraction (`deb.rs`), native
  HTTPS downloader (`download.rs`) via `rustls` + `webpki-roots`, built-in SSH client
  (`sshclient.rs`) via `russh` + minimal `tokio`, native SHA-256 (`sha256.rs`). Only
  `$EDITOR` (for `config edit`) remains as an optional external.
- Crate dependencies: `flate2` (DEFLATE), `ruzstd` (zstd for `.deb` payloads), `rustls` +
  `webpki-roots` (HTTPS), `russh` + minimal `tokio` (built-in SSH). Still no clap, serde,
  or other framework crates —
  hand-ported CLI parser, help, completion, INI v2 + legacy 1.x config, poll()-based
  supervisor.
- **Built-in SSH fallback:** `uml4t ssh` uses system OpenSSH when present; otherwise the
  pure-Rust client is used automatically (accepts host keys on first connect, no
  `known_hosts` persistence).
- **`repair --fsck` drift repair:** detects and fixes free-block/inode count mismatches,
  bitmap padding bits, and unclean filesystem state caused by guest `poweroff -f`,
  cross-verified with `e2fsck -fy`.
- Binary size ~5.7 MB (aarch64 release, stripped, LTO).
- Differential-tested against the frozen C++ reference in `arm64/`; CI runs `cargo test`
  and verifies parity.
- No store migration needed — existing `~/.uml4t` stores keep working; it is a drop-in
  replacement.

### Layout

```
rust/                  primary manager source (Rust crate, v2.0.0)
  Cargo.toml           crate manifest (flate2, ruzstd, rustls+webpki-roots, russh+tokio)
  Makefile             convenience targets (build, test, install)
  src/
    main.rs            CLI dispatch and presentation
    cli.rs             command registry, aliases, help, completion, output
    config.rs          INI v2 + legacy 1.x config, migration
    store.rs           asset manifest/downloads, rootfs patching, ext4 images, config
    runtime.rs         poll()-based supervisor, forkpty, control socket, gvproxy lifecycle
    util.rs            colors, spinners, device/hostname detection, shell helpers
    sha256.rs          native SHA-256 for asset verification
    targz.rs           native tar.gz reader/writer (gzip header parse + CRC32/ISIZE checks)
    ext4.rs            native ext4 writer (create/repair/grow images from rootfs dir)
    download.rs        native HTTPS downloader (rustls + webpki-roots, redirects, streaming)
    sshclient.rs       built-in SSH client (russh + tokio, fallback when system ssh absent)
    arch.rs            architecture-specific constants
    guest_files.rs     GENERATED from ../arm64/patches/guest/ via include_str! — do not edit
  target/              cargo build artifacts (release binary at target/release/uml4t)

arm64/                 frozen C++ reference tree (v1.3.0) — not the primary implementation
  build.sh, Makefile   build the aarch64/Termux binary from this directory (reference only)
  src/
    util.hpp/.cpp      colors, spinners, device/hostname detection, shell helpers
    sha256.hpp/.cpp    native SHA-256 for asset verification
    targz.hpp/.cpp     native tar.gz reader (gzip header + tinfl inflate + tar parse)
    store.hpp/.cpp     asset manifest/downloads, rootfs patching, ext4 images, config
    runtime.hpp/.cpp   supervisor, PTY, gvproxy lifecycle, control socket, SSH attach
    cli.hpp/.cpp       command registry, aliases, help, completion, output
    main.cpp           CLI dispatch and presentation
    guest_files.inc    GENERATED from patches/guest/ — do not edit
  patches/guest/       init (network + Dropbear + fast-io), poweroff, reboot, bashrc
  ci/kernel/           pinned UML config + build helpers
  ci/kernel/patches/   UBD flush fix + vectored I/O patches for the pinned kernel
  tools/embed-patches.sh generates src/guest_files.inc
  tools/miniz_tinfl.{c,h} public-domain inflate (vendored), linked statically
.github/workflows/     build (Rust + C++ reference), stable release, runtime-assets pipeline
                        CI verifies parity between the two implementations
```

Guest scripts are owned by `arm64/patches/guest/*`; `rust/src/guest_files.rs` embeds them
with `include_str!`. The `@U4T_REBOOT_NR@` placeholder is substituted at runtime in
`rust/src/store.rs`, exactly as the C++ did.

---

## FAQ

**Does Docker run inside UML4T?**
Docker can run inside the guest because the CI-built UML kernel includes cgroups,
namespaces, overlayfs, veth/bridge and netfilter. The base image is deliberately minimal,
so install Docker Engine inside the guest with `apt`. The Termux host itself still cannot
run Docker without root.

**Can the guest reach the internet?**
Yes, by default. `gvproxy` provides DHCP/DNS/NAT over a BESS socket, and the UML guest
gets `vec0` at `192.168.127.2/24`. Use `--no-network` to opt out.

**How do I connect over SSH?**
Use `uml4t ssh <name>` after the guest is running, or `ssh -p <port> root@127.0.0.1`.
The password is `root`. The forwarded port is shown by `uml4t info <name>`.

**Do I need to install anything on a fresh Termux?**
No. `pkg update` alone is enough for the core flow. The only optional external is:
- `$EDITOR` / `$VISUAL` — used only by `config edit` (interactive menu works without).
No `dpkg`, `e2fsprogs`, `tar`, `gzip`, `curl`, or `openssh` packages are required at runtime.

**Is `uml4t ssh` different now?**
System `ssh` is used when present (unchanged args). When `ssh` is absent, a built-in
pure-Rust client (via `russh`) is used automatically. The built-in path accepts host
keys on first connect (`StrictHostKeyChecking=accept-new` equivalent) but does **not**
persist a `known_hosts` file.

**Exit killed my VM on an older build.**
Old `/init` used `exec /bin/bash -i`, so exiting PID 1 panicked the kernel. Current patches
use a getty respawn loop exactly like Podroid's `::respawn:` inittab entry.

**Why is my hostname `SM-X230`?**
That is Android's `ro.product.model`. It is read via `/system/bin/getprop`, sanitized and
passed to the guest as `uml4t.hostname=` on the kernel command line. Use `--hostname` to
override it on creation (edit `~/.uml4t/instances/<name>/config` to change later).

**Is the default `root`/`root` login safe?**
No — it is a documented local dev convenience. Change it with `passwd` inside the guest,
and remember that the SSH forward is a development convenience too. See
[DISCLAIMER.md](DISCLAIMER.md).

**Is this a rewrite? Will my containers survive?**
Yes, it is a drop-in replacement. The Rust manager in `rust/` is the new primary
implementation; the C++ tree in `arm64/` is now the frozen reference. Configs, disks,
SSH ports, control socket protocol, and guest patches are unchanged — existing
`~/.uml4t` stores keep working without migration.

---

## Acknowledgements

UML4T stands on a lot of open-source work:

- **uproot** — the userspace GPU shim and host daemon architecture the
  Vulkan-RPC path is modelled on.
- **User-Mode Linux** via the [`Raymer8639/linux-um-arm64`](https://github.com/Raymer8639/linux-um-arm64)
  fork (pinned commit `169b17ff3f66d507cb137b770ceb1fd9f4547a32`, built by CI
  with the NDK) — the guest kernel, including `virtio_uml`. Kernel
  configuration and packaging reference:
  [`michaelamoetoevsky/uml4termux`](https://github.com/michaelamoetoevsky/uml4termux).
- **QEMU / libvhost-user** — the vhost-user protocol spoken between UML and the
  display backend.
- **gvproxy** ([`containers/gvisor-tap-vsock`](https://github.com/containers/gvisor-tap-vsock),
  v0.9.0) — userspace networking: BESS transport, DHCP, DNS and NAT.
- **Termux:X11** — the X server the display viewer and the X11 bridge present to.
- **Mesa** (virgl, zink, llvmpipe, lavapipe, Venus) — the guest OpenGL/Vulkan stack.
- **virglrenderer** — reference for virtio-gpu 3D command handling.
- **rust-vmm** (`vhost-device-gpu`, `virtio-queue`, `vm-memory`) — reference for
  the vhost-user GPU backend and its virtqueue/memory handling.
- **Khronos Group** — the Vulkan specification and headers (`vulkan.h`,
  `trap_procs.h`).
- **Canonical / Ubuntu** and **systemd** — the guest base image and the pinned
  systemd packages used by `create --init systemd`.
- **Rust crates** — `flate2`, `rustls`, `webpki-roots`, `russh`, `tokio`, `ruzstd`.
- **Podroid** ([ExTV/Podroid](https://github.com/ExTV/Podroid)) — login-respawn
  inspiration.
- Guest support: Ubuntu 26.04 `busybox-static` and `dropbear-bin` packages.

## License

UML4T is MIT-licensed — see [LICENSE](LICENSE) and [DISCLAIMER.md](DISCLAIMER.md).
