# UML4T

**Current stable release: 1.3.0** (arm64). The x86_64 variant is experimental (1.3.2 beta).

The repository keeps **two independent source trees** so neither line affects the other:
`arm64/` is the frozen stable code (v1.3.0), and `x86_64/` is the experimental line.
Each directory has its own `build.sh`, `Makefile`, `src/`, `patches/`, `ci/` and `tools/`.

**A single, static C++ binary per host architecture that manages Ubuntu 26.04 User-Mode
Linux containers on Termux / Android or x86_64 Linux.**

UML4T boots a real Linux kernel as an ordinary process, gives each
container its own sparse ext4 disk(s), a PTY console, a Unix control socket, a userspace
network with NAT/DHCP, and a built-in Dropbear SSH server. No root, no proot, no QEMU.

> ℹ️ Docker cannot run on the **Termux host**, but it runs normally *inside the UML guest*,
> where the guest kernel provides cgroups, namespaces, overlayfs and netfilter. `dockerd` is
> auto-started on first use. Read [DISCLAIMER.md](DISCLAIMER.md) before you start.

---

## Features

- 🧱 **One binary** — `setup`, `doctor`, `create`, `ls`, `info`, `stats`, `run`, `start`,
  `stop`, `restart`, `console`, `ssh`, `exec`, `logs`, `rename`, `reset`, `repair`, `rm`,
  `export`/`import`, `backup`/`restore`, `storage`, `config`, `profile`, `network`,
  `completion`, `ui`, `version`.
- 🧺 **Machine-friendly output** — global `--json`, `--verbose`, `--quiet`, `--dry-run`
  (show actions without changing anything) and shell completion for bash/zsh/fish.
- 🧯 **`instance repair`** — restore guest init/helpers and fix a dangling
  `/etc/resolv.conf` or run `e2fsck` straight from the CLI (deep recovery after a crash).
- 🐧 **Ubuntu 26.04.1 LTS** guest, pinned by SHA-256.
- 💾 **Persistent sparse ext4** root disk per container + optional second disk mounted at
  `/data`.
- ⚙️ **Configurable** memory (`--mem`), vCPUs (`--cpus`), disk size (`--disk`), hostname
  (`--hostname`, defaults to your **Android device model**, e.g. `SM-X230`), and SSH port.
- 🌐 **Guest internet** through `gvproxy`: BESS transport, DHCP, DNS and userspace NAT.
  No host root, TUN/TAP or proot required.
- 🔐 **Built-in SSH**: Dropbear runs as `root`/`root` on guest `:22`; the manager forwards a
  host loopback port (`uml4t ssh <name>`) so external SSH clients can connect.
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

---

## Install (Termux, aarch64)

```sh
pkg update && pkg install -y e2fsprogs tar gzip curl openssh
mkdir -p "$HOME/.local/bin"
curl -fL --retry 3 -o "$HOME/.local/bin/uml4t" \
  https://github.com/ProSteve123GH/uml4t/releases/latest/download/uml4t
chmod +x "$HOME/.local/bin/uml4t"
export PATH="$HOME/.local/bin:$PATH"   # add to ~/.bashrc

uml4t version
uml4t setup                            # kernel + gvproxy + rootfs + guest support
uml4t doctor
```

**Self-contained runtime.** Asset checksums are verified with a built-in SHA-256
implementation, and archive listing/imports use a built-in tar.gz reader (public-domain
miniz `tinfl`), so `sha256sum`, `tar -t` and `gzip` are not needed at runtime. External
tools remain only where they are unavoidable: `curl` for `setup` downloads, e2fsprogs
(`mke2fs`/`e2fsck`/`resize2fs`) for disk create/grow/repair, and the optional `ssh` client
for `uml4t ssh`.

The stable release contains two manager binaries (`uml4t` for aarch64/Termux and
`uml4t-x86_64` for x86_64 Linux) plus `SHA256SUMS`. Each architecture has its own
runtime-assets release, so the two never overwrite each other's payload:

| Host | Manager | Release | Kernel / gvproxy / base |
|---|---|---|---|
| Termux / Android (arm64) | `uml4t` | `runtime-assets` | `linux-bionic` / `gvproxy-linux-arm64` / arm64 base |
| x86_64 Linux | `uml4t-x86_64` | `runtime-assets-x86_64` | `linux-x86_64` / `gvproxy-linux-amd64` / amd64 base |

Both releases carry `stub_exe`, the Ubuntu 26.04.1 base mirror,
`guest-support.tar.gz` (BusyBox + Dropbear), and the pinned Ubuntu 26.04.1 systemd
`.deb` packages used by `create --init systemd`. `SHA256SUMS` in each release is the
manifest used by that binary's `setup`.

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
| `uml4t logs <name>` | Follow `console.log`. |
| `uml4t rename <old> <new>` | Rename a stopped container. |
| `uml4t reset <name>` | Delete and recreate guest disks from the base. |
| `uml4t repair <name> [--init] [--resolv] [--fsck]` | Repair a broken image in place. |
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
| `--fast-io` | off | Opt-in: `noatime` remount + apt cache in tmpfs (see below). |
| `--io-cache MB` | `128` | Host block cache hint (8–4096 MB). |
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

---

## Build from source (CI-friendly)

Builds are done in GitHub Actions so your phone does not have to compile. The binary is a
statically linked musl C++20 executable produced by Zig 0.17.1.

```sh
git clone -b uml4t https://github.com/ProSteve123GH/uml4t.git
cd uml4t
./tools/embed-patches.sh    # regenerate src/guest_files.inc from patches/guest/*
./build.sh                  # -> build/uml4t (aarch64-linux-musl, static)
TARGET=x86_64-linux-musl OUT=build/uml4t-x86_64 ./build.sh   # x86_64 Linux
```

`make` / `make install PREFIX=…` are also available. CI
(`.github/workflows/build.yml`) verifies generated files are current and builds,
checksums and uploads both binaries. Tagged releases publish `uml4t`, `uml4t-x86_64`
and `SHA256SUMS`.

Two payload pipelines are separate from the stable release and are not marked "latest":

- `.github/workflows/runtime-assets.yml`: applies the pinned UBD kernel patches
  (`ci/kernel/patches/`), cross-builds the arm64 UML kernel from
  `Raymer8639/linux-um-arm64` with NDK r29, and publishes to **`runtime-assets`**.
- `.github/workflows/runtime-assets-x86_64.yml`: applies the same patches to pinned
  mainline v7.2-rc4 (`arch/um`, x86_64), builds natively, and publishes to
  **`runtime-assets-x86_64`**.

Both mirror the Ubuntu 26.04.1 base and gvproxy, build the BusyBox + Dropbear support
archive, and fetch the matching systemd packages.

## Changelog

### 1.3.0
- x86_64 Linux support: `uml4t-x86_64` binary and a separate
  `runtime-assets-x86_64` release (mainline UML v7.2-rc4 kernel, amd64 gvproxy,
  Ubuntu amd64 base, amd64 guest support and systemd packages). The kernel is
  compiled for the baseline x86-64 ISA so pre-Haswell CPUs work too.
- Architecture-selected asset names, cache tags and guest reboot syscall
  (142 on arm64, 169 on x86_64); arm64 behavior is unchanged.
- Both binaries and their checksums are published in the same stable release.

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

### Layout

```
arm64/                 frozen stable source tree (v1.3.0)
  build.sh, Makefile   build the aarch64/Termux binary from this directory
  src/, patches/, ci/, tools/   same layout as below
x86_64/                experimental source tree (v1.3.2 beta line)
  build.sh, Makefile   build the x86_64 Linux binary from this directory
  src/, patches/, ci/, tools/   same layout as below

Each source tree contains:
src/
  util.hpp/.cpp        colors, spinners, device/hostname detection, shell helpers
  sha256.hpp/.cpp      native SHA-256 for asset verification
  targz.hpp/.cpp       native tar.gz reader (gzip header + tinfl inflate + tar parse)
  store.hpp/.cpp       asset manifest/downloads, rootfs patching, ext4 images, config
  runtime.hpp/.cpp     supervisor, PTY, gvproxy lifecycle, control socket, SSH attach
  cli.hpp/.cpp         command registry, aliases, help, completion, output
  main.cpp             CLI dispatch and presentation
  guest_files.inc      GENERATED from patches/guest/ — do not edit
patches/guest/         init (network + Dropbear + fast-io), poweroff, reboot, bashrc
ci/kernel/             pinned UML config + build helpers
ci/kernel/patches/     UBD flush fix + vectored I/O patches for the pinned kernel
tools/embed-patches.sh generates src/guest_files.inc
tools/miniz_tinfl.{c,h} public-domain inflate (vendored), linked statically
.github/workflows/     build, stable release and two per-arch runtime-assets pipelines
```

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

**`setup` cannot reach GitHub (bogus/hijacked DNS).**
`setup` falls back to the read-only `https://githubproxy.cc/` prefix for public release
assets when the direct download fails or its checksum mismatches. Nothing is trusted from
the proxy: every payload is still verified against `SHA256SUMS`. Set `U4T_FORCE_PROXY=1`
to skip the direct URL entirely, `U4T_PROXY_BASE=<prefix>` to use another proxy, or
`U4T_PROXY_BASE=none` to disable the fallback. `curl` still needs to resolve the proxy
host normally.

**First boot says "Exec format error" / "permission denied" on x86_64.**
`create`/`setup` now preflight the base rootfs: it must contain amd64 (or arm64)
`dash`, systemd and BusyBox binaries, the `bin/sh`/`sbin`/`lib`/`usr/sbin/init` entries
must still be symlinks, and `/init` must be executable. A copied arm64 rootfs or an old
`mke2fs -d` that flattened symlinks is rejected with a clear error. Fix: remove
`~/.uml4t/base` and rerun `setup`.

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

---

## Credits & license

* UML kernel source: [`Raymer8639/linux-um-arm64`](https://github.com/Raymer8639/linux-um-arm64),
  pinned commit `169b17ff3f66d507cb137b770ceb1fd9f4547a32`, built by CI with the NDK.
* Kernel configuration and packaging reference:
  [`michaelamoetoevsky/uml4termux`](https://github.com/michaelamoetoevsky/uml4termux).
* Userspace networking: [`containers/gvisor-tap-vsock`](https://github.com/containers/gvisor-tap-vsock)
  `gvproxy` v0.9.0.
* Guest support: Ubuntu 26.04 `busybox-static` and `dropbear-bin` packages.
* Login-respawn inspiration: [Podroid](https://github.com/ExTV/Podroid).
* Ubuntu base: Canonical Ubuntu 26.04.1 LTS arm64 cloud/rootfs image.
* UML4T: MIT — see [LICENSE](LICENSE) and [DISCLAIMER.md](DISCLAIMER.md).
