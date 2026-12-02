# UML4T

**A single, static C++ binary that manages Ubuntu 26.04 User-Mode Linux containers on
Termux / Android.**

UML4T boots a real (downstream arm64) Linux kernel as an ordinary process, gives each
container its own sparse ext4 disk(s), a PTY console, a Unix control socket, a userspace
network with NAT/DHCP, and a built-in Dropbear SSH server. No root, no proot, no QEMU.

> ℹ️ Docker cannot run on the **Termux host**, but it runs normally *inside the UML guest*,
> where the guest kernel provides cgroups, namespaces, overlayfs and netfilter. `dockerd` is
> auto-started on first use. Read [DISCLAIMER.md](DISCLAIMER.md) before you start.

---

## Features

- 🧱 **One binary** — `setup`, `doctor`, `create`, `ls`, `info`, `run`, `start`, `stop`,
  `restart`, `console`, `ssh`, `exec`, `logs`, `rename`, `reset`, `rm`, `version`.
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
- 🎨 **Beautified CLI/TUI**: colors, box-drawing glyphs, arrows, badges and spinners;
  `--no-color` for dumb terminals.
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
pkg update && pkg install -y e2fsprogs file curl openssh
mkdir -p "$HOME/.local/bin"
curl -fL --retry 3 -o "$HOME/.local/bin/uml4t" \
  https://github.com/ProSteve123GH/uml4t/releases/latest/download/uml4t
chmod +x "$HOME/.local/bin/uml4t"
export PATH="$HOME/.local/bin:$PATH"   # add to ~/.bashrc

uml4t version
uml4t setup                            # kernel + gvproxy + rootfs + guest support
uml4t doctor
```

The stable release contains only `uml4t` and `SHA256SUMS`. The runtime payload lives in a
separate **`runtime-assets`** release: `linux-bionic`, `stub_exe`, `gvproxy-linux-arm64`,
the Ubuntu base mirror and `guest-support.tar.gz` (BusyBox + Dropbear). `SHA256SUMS` in
that release is the manifest used by `setup`.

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
uml4t console ubuntu        # attach; Ctrl-] detaches without stopping the guest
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

There is no systemd in the guest. `/init` installs a `docker` wrapper that starts `dockerd`
on the first `docker` command and waits for `/var/run/docker.sock`, so no manual daemon
start is required — even when Docker is installed after the guest has booted. If Docker is
not installed yet, `docker` prints the `apt install` hint instead of failing.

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
| `uml4t run <name>` | Boot in foreground, stream boot log, attach console. `Ctrl-]` powers off. |
| `uml4t start <name>` | Boot detached, stream boot log, return to shell. |
| `uml4t stop <name>` | Clean shutdown (`sync; poweroff -f`). |
| `uml4t restart <name>` | Stop then start. |
| `uml4t console <name>` | Attach to a running guest (`Ctrl-]` detaches). |
| `uml4t ssh <name> [cmd...]` | SSH into the guest through the host loopback forward. |
| `uml4t exec <name> <cmd...>` | Run a command through the guest console. |
| `uml4t logs <name>` | Follow `console.log`. |
| `uml4t rename <old> <new>` | Rename a stopped container. |
| `uml4t reset <name>` | Delete and recreate guest disks from the base. |
| `uml4t rm <name>` | Stop and delete a container. |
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

Global flags: `--no-color`, `--ascii` (disable Unicode glyphs). Put them before the
subcommand, e.g. `uml4t --no-color ls`.

---

## Build from source (CI-friendly)

Builds are done in GitHub Actions so your phone does not have to compile. The binary is a
statically linked musl C++20 executable produced by Zig 0.17.1.

```sh
git clone -b termux https://github.com/ProSteve123GH/uml4t.git
cd uml4t
./tools/embed-patches.sh    # regenerate src/guest_files.inc from patches/guest/*
./build.sh                  # -> build/uml4t (aarch64-linux-musl, static)
# or: TARGET=x86_64-linux-musl OUT=/tmp/uml4t ./build.sh
```

`make` / `make install PREFIX=…` are also available. CI
(`.github/workflows/build.yml`) verifies generated files are current, builds the aarch64
artifact, checksums it, and runs a CLI smoke test with an x86_64 build. Tagged releases
publish only `uml4t` + `SHA256SUMS`.

`.github/workflows/runtime-assets.yml` is separate: it cross-builds the arm64 UML kernel
with NDK r29, mirrors the Ubuntu base and gvproxy, builds the BusyBox + Dropbear support
archive, and publishes everything to the persistent **`runtime-assets`** release. It is
not the stable release and is not marked "latest".

### Layout

```
src/
  util.hpp/.cpp        colors, spinners, device/hostname detection, shell helpers
  store.hpp/.cpp       asset manifest/downloads, rootfs patching, ext4 images, config
  runtime.hpp/.cpp     supervisor, PTY, gvproxy lifecycle, control socket, SSH attach
  main.cpp             CLI dispatch and presentation
  guest_files.inc      GENERATED from patches/guest/ — do not edit
patches/guest/         init (network + Dropbear), poweroff, reboot, bashrc
ci/kernel/             pinned UML config + build helpers
tools/embed-patches.sh generates src/guest_files.inc
.github/workflows/     build, stable release and runtime-assets pipelines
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
