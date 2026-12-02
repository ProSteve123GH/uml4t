# UML4T

**A single, static C++ binary that manages Ubuntu 26.04 User-Mode Linux containers on
Termux / Android.**

UML4T boots a real (downstream arm64) Linux kernel as an ordinary process, gives each
container its own sparse ext4 disk(s), a PTY console, a Unix control socket and a
respawning `agetty` login. No root, no proot, no QEMU required.

> ⚠️ **Docker does not work on stock Android/Termux** and the **guest has no networking**.
> Read [DISCLAIMER.md](DISCLAIMER.md) before you start. Host (Termux) internet is required
> only once, for `setup`.

---

## Features

- 🧱 **One binary** — `setup`, `doctor`, `create`, `ls`, `info`, `run`, `start`, `stop`,
  `restart`, `console`, `exec`, `logs`, `rename`, `reset`, `rm`, `version`.
- 🐧 **Ubuntu 26.04.1 LTS** guest, pinned by SHA-256.
- 💾 **Persistent sparse ext4** root disk per container + optional second disk mounted at
  `/data`.
- ⚙️ **Configurable** memory (`--mem`), vCPUs (`--cpus`), disk size (`--disk`), hostname
  (`--hostname`, defaults to your **Android device model**, e.g. `SM-X230`).
- 🎨 **Beautified CLI/TUI**: colors, box-drawing glyphs, arrows, badges and spinners;
  `--no-color` for dumb terminals.
- 📺 **Live boot log streaming** on `run` until the login prompt appears.
- 🔁 **Podroid-style login**: `exit` logs out and getty respawns a fresh `login:`.
  `poweroff -f` is the clean VM shutdown.
- 🧩 **Self-contained guest patches** embedded at compile time (see
  [patches/README.md](patches/README.md)).

---

## Install (Termux, aarch64)

```sh
pkg update && pkg install -y zig e2fsprogs file curl
mkdir -p "$HOME/.local/bin"
curl -fL --retry 3 -o "$HOME/.local/bin/uml4t" \
  https://github.com/ProSteve123GH/uml4t/releases/latest/download/uml4t
chmod +x "$HOME/.local/bin/uml4t"
export PATH="$HOME/.local/bin:$PATH"   # add to ~/.bashrc

uml4t version
uml4t setup                            # downloads ~150 MB rootfs + kernel
uml4t doctor
```

`setup` stores everything under `~/.uml4t`:

```
~/.uml4t/
├── bin/linux-bionic, stub_exe       # pinned UML kernel
├── cache/ubuntu-26.04.1-arm64.tar.gz
├── base/                            # patched rootfs, extracted once
└── instances/<name>/                # config, rootfs.ext4, data.ext4, run/
```

## First container

```sh
uml4t create ubuntu --mem 512M --cpus 2 --disk 3G --data 1G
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
uml4t exec ubuntu 'uname -a; cat /etc/os-release'
uml4t logs ubuntu           # tail console.log
uml4t stop ubuntu           # sync + clean poweroff via control socket
```

### Multiple containers

```sh
uml4t create dev  --mem 512M --disk 2G
uml4t create test --mem 384M --disk 2G --hostname testbox
uml4t start dev
uml4t start test
uml4t ls
uml4t rename test qa
uml4t reset qa              # wipe guest disks, keep config
uml4t rm qa                 # stop + delete everything
```

> Keep an eye on free RAM — each guest defaults to 512 MB and phones have limited memory.

---

## Command reference

| Command | Description |
|---|---|
| `uml4t setup` | Download/verify kernel, stub and rootfs; patch the base. Idempotent. |
| `uml4t doctor` | Check host tools, assets, patches, login config and `mke2fs -d`. |
| `uml4t create <name> [flags]` | Create a container with sparse ext4 images. |
| `uml4t ls` | Table of containers with state badges. |
| `uml4t info <name>` | Detailed config and runtime paths. |
| `uml4t run <name>` | Boot in foreground, stream boot log, attach console. `Ctrl-]` powers off. |
| `uml4t start <name>` | Boot detached, stream boot log, return to shell. |
| `uml4t stop <name>` | Clean shutdown (`sync; poweroff -f`). |
| `uml4t restart <name>` | Stop then start. |
| `uml4t console <name>` | Attach to a running guest (`Ctrl-]` detaches). |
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

`make` / `make install PREFIX=…` are also available. CI (`.github/workflows/build.yml`)
verifies generated files are current, builds the aarch64 artifact, checksums it, and runs a
CLI smoke test with an x86_64 build. Tagged releases publish `uml4t` + `SHA256SUMS`.

### Layout

```
src/
  util.hpp/.cpp        colors, spinners, device/hostname detection, shell helpers
  store.hpp/.cpp       downloads, checksums, rootfs patching, ext4 images, config
  runtime.hpp/.cpp     supervisor, PTY, control socket, attach/exec, boot-log streaming
  main.cpp             CLI dispatch and presentation
  guest_files.inc      GENERATED from patches/guest/ — do not edit
patches/guest/         init, poweroff, reboot, bashrc (single source of truth)
tools/embed-patches.sh generates src/guest_files.inc
.github/workflows/     build + release pipelines
```

---

## FAQ

**Does Docker run inside UML4T?**
No. Android gives Termux no cgroups, namespaces, overlayfs or iptables. A userspace kernel
cannot grant privileges the host does not have. UML4T gives you a persistent Linux shell,
not an OCI runtime.

**Why can't the guest reach the internet?**
The prebuilt arm64 UML kernel has no usable unprivileged guest NIC on Android. `setup`
downloads assets from the **Termux host** (which does have internet). Guest networking is
out of scope for v1.

**Exit killed my VM on an older build.**
Old `/init` used `exec /bin/bash -i`, so exiting PID 1 panicked the kernel. Current patches
use a getty respawn loop exactly like Podroid's `::respawn:` inittab entry.

**Why is my hostname `SM-X230`?**
That is Android's `ro.product.model`. It is read via `/system/bin/getprop`, sanitized and
passed to the guest as `uml4t.hostname=` on the kernel command line. Use `--hostname` to
override it on creation (edit `~/.uml4t/instances/<name>/config` to change later).

**Is the default `root`/`root` login safe?**
No — it is a documented local dev convenience. Change it with `passwd` inside the guest.
See [DISCLAIMER.md](DISCLAIMER.md).

---

## Credits & license

* UML kernel & `stub_exe`: [`michaelamoetoevsky/uml4termux`](https://github.com/michaelamoetoevsky/uml4termux)
  v0.5.0 (archived; assets pinned in `src/store.cpp`).
* Login-respawn inspiration: [Podroid](https://github.com/ExTV/Podroid).
* Ubuntu base: Canonical Ubuntu 26.04.1 LTS arm64 cloud/rootfs image.
* UML4T: MIT — see [LICENSE](LICENSE) and [DISCLAIMER.md](DISCLAIMER.md).
