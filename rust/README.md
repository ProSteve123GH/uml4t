# uml4t (Rust)

Rust implementation of the UML4T manager (2.0.0). This crate builds the `uml4t`
binary that manages User-Mode Linux containers on Termux / Android.

The frozen C++ tree in [`../arm64/`](../arm64) remains the reference
implementation and is not modified from here. Notably, the guest scripts are
still owned by `arm64/patches/guest/*`: `src/guest_files.rs` embeds them with
`include_str!`, so editing them in `arm64/patches/guest/` is what changes the
guest side (the `@U4T_REBOOT_NR@` placeholder is substituted at runtime in
`src/store.rs`).

## Layout

- `src/` — manager source:
  - `main.rs` — CLI dispatch and presentation
  - `cli.rs` — command registry, aliases, help, completion, output
  - `config.rs` — INI v2 + legacy 1.x config, migration
  - `store.rs` — asset manifest/downloads, rootfs patching, ext4 images, config
  - `runtime.rs` — poll()-based supervisor, forkpty, control socket, gvproxy lifecycle
  - `util.rs` — colors, spinners, device/hostname detection, shell helpers
  - `sha256.rs` — native SHA-256 for asset verification
  - `targz.rs` — native tar.gz reader/writer (gzip header parse + CRC32/ISIZE checks)
  - `deb.rs` — native `.deb` extraction (ar container + zstd/gzip payload)
  - `ext4.rs` — native ext4 writer (create from rootfs dir, in-place repair/grow)
  - `download.rs` — native HTTPS downloader (rustls + webpki-roots, redirects, chunked, streaming)
  - `sshclient.rs` — built-in SSH client (russh + tokio, used when system `ssh` absent)
  - `arch.rs` — architecture-specific constants
  - `guest_files.rs` — GENERATED from `../arm64/patches/guest/` via `include_str!` — do not edit
- `Cargo.toml` / `Cargo.lock` — crate manifest and pinned dependency set:
  - `flate2` (rust_backend) — raw DEFLATE for tar.gz
  - `ruzstd` — pure-Rust zstd decoder for `.deb` payloads
  - `rustls` + `webpki-roots` — TLS with Mozilla root store
  - `russh` + minimal `tokio` (rt, net, io-util, time, macros, sync) — built-in SSH
- `Makefile` — convenience targets mirroring `arm64/Makefile`.

## Build

On Termux (native aarch64):

```sh
pkg install rust
cargo build --release
```

The binary lands at `target/release/uml4t` and can be run with
`./target/release/uml4t --help`. Binary size is ~5.7 MB (aarch64 release,
stripped, LTO).

### Cross-compiling to aarch64-linux-android

CI cross-builds on x86_64 Linux with the Android NDK (r27c) and API level 24
(bionic only added `forkpty()` in API 23, and the runtime supervisor uses it):

```sh
NDK="${ANDROID_NDK_HOME:-$ANDROID_SDK_ROOT/ndk/27.2.12479018}"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android24-clang"
export CC_aarch64_linux_android="$CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER"
export AR_aarch64_linux_android="$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-ar"

rustup target add aarch64-linux-android
cargo build --release --target aarch64-linux-android
```

The result is `target/aarch64-linux-android/release/uml4t`, a normal
dynamically linked Android (bionic) executable for Termux — not a static musl
binary. It cannot be executed on the CI runner; CI only checks it with `file`.

## Runtime externals

The manager is **self-contained** at runtime. No `e2fsprogs`, `tar`, `gzip`,
`curl`, or `openssh` packages are required:

- **ext4** — `ext4.rs` creates sparse images from a rootfs dir, repairs them in
  place (`repair --fsck`), and grows them (`storage grow`) without external
  tools. Images are ext2-layout (no journal, no extents, no checksums) mounted
  by the kernel's ext4 driver. `repair --fsck` reports at most 1000 findings,
  then `… truncated: N more findings`; corrupt directory sizes are reported once
  instead of walking every block.
- **tar.gz** — `targz.rs` extracts base rootfs/guest-support and writes
  `export`/`import`/`backup`/`restore` archives. File modes are preserved
  exactly (`tar -tvzf` parity: `/etc/shadow` 0640, `/tmp` 1777, setuid binaries
  04755). Symlink targets are kept verbatim and a symlink-escape guard prevents
  extraction through pre-existing symlinks.
- **`.deb`** — `deb.rs` extracts systemd packages natively (ar container,
  `data.tar.gz`/`data.tar.zst` payload via `flate2`/`ruzstd`).
- **HTTPS** — `download.rs` uses `rustls` + `webpki-roots` with redirect
  following, chunked transfer decoding, streaming and progress. Redirects are
  HTTPS-only; a server cannot downgrade the download to plain HTTP.
  `setup` supports `--github-ip[=IP]` (pinned address or bundled pool) and
  `--github-proxy[=PREFIX]` (default `https://githubproxy.cc/`) with env
  equivalents `UML4T_GITHUB_IP` (comma-separated) and `UML4T_GITHUB_PROXY`
  (`1` = default prefix). Tier order: no flags → direct, IP pool, proxy;
  `--github-ip` → IP, direct, proxy; `--github-proxy` → proxy, direct, IP;
  both → proxy, IP, direct. The info line only appears when a non-direct tier
  is used.
- **SSH** — `sshclient.rs` provides a pure-Rust client via `russh`. `uml4t ssh`
  uses system OpenSSH when present (unchanged args), and falls back to the
  built-in client when `ssh` is absent. The built-in client prompts
  `root@127.0.0.1's password:` (echo off, up to 3 attempts) when stdin is a
  TTY, and uses `UML4T_SSH_PASSWORD` (else `root`) when it is not. Host keys
  are trust-on-first-use pinned in `~/.uml4t/instances/<name>/ssh_known_hosts`
  (the same file OpenSSH uses); a changed key aborts before the password is
  sent. Non-interactive `ssh <name> <cmd>` has a 5-minute inactivity timeout;
  interactive sessions have none.
- **SHA-256** — `sha256.rs` verifies all asset checksums.

**Only one optional external remains:**
- `$EDITOR` / `$VISUAL` — used only by `config edit` (interactive menu works
  without).

## Test

```sh
cargo test
```

The suite is host-based and also runs on x86_64 Linux in CI, so keep code and
tests portable across the `target_arch` and `target_os = "android"` cfgs.
Test count is not fixed; new tests are added with each native module.

## Makefile

```sh
make            # cargo build --release
make test       # cargo test
make install    # install -Dm755 target/release/uml4t $(PREFIX)/bin/uml4t
make clean      # cargo clean
```

`PREFIX` defaults to `$(HOME)/.local`.

## Features

### Host share (`hostfs`)

The `[resources]` section accepts a `host_share` key that mounts the instance's
`share/` directory inside the guest at `/mnt/host`.

```ini
[resources]
host_share = off        # off (default) | on | auto
```

- **off** — no hostfs at all; the kernel command line is byte-identical to the C++ reference.
- **on** — the directory `~/.uml4t/instances/<name>/share` is created if missing
  and mounted inside the guest at `/mnt/host` on every boot.
- **auto** — mounted only when that directory already exists; `mkdir` it and the
  next boot mounts it, no config change.

Set it with the existing config command:

```sh
uml4t config set dev resources.host_share on
uml4t config get dev resources.host_share
```

How it works: the manager passes `hostfs=<share dir>` on the kernel command line,
which the UML kernel treats as a *confinement root*; a small guest-side wrapper
(`/usr/local/sbin/u4t-init`) mounts `hostfs` at `/mnt/host` before handing over
to the real init. No `dpkg`, no `socat`, no extra packages.

Behaviour:
- Live two-way view, no snapshot: host writes appear in the guest and vice
  versa, immediately.
- Files created by the guest's root appear on the host owned by the Termux app
  uid (UML runs unprivileged, so there is no ownership translation).
- UNIX sockets do not work on the share (the kernel cannot represent a host
  socket as an inode); char/block devices resolve to host devices.
- Path access is confined to the share directory — mount data is appended to the
  confinement root, so `-o /etc` cannot escape it.
- **Caveat**: a malicious/compromised guest root should be assumed to be able to
  mount `..`-relative data, so treat the share as a trust boundary and never
  point it at `$HOME`.
- The wrapper is used whenever host sharing is enabled (including systemd
  guests via `uml4t.real_init=`); `u4t-init` mounts the share and then `exec`s
  the configured init (`/init`, `/sbin/init`, or a custom one).

Usage example:

```sh
uml4t config set dev resources.host_share on
uml4t start dev
# Host: echo hello > ~/.uml4t/instances/dev/share/note.txt
# Guest: cat /mnt/host/note.txt
```

### X11 bridge (`uml4t x11`)

Purpose: let GUI apps inside the guest draw on the host's Termux:X11 server.

```
uml4t x11 <name> [--display N] [--stop] [-- <command...>]
```

- The named instance must be running with networking enabled (the guest reaches
  the host at `192.168.127.254` through gvproxy's `nat` rule that already
  exists).
- `--display N` selects the X display, default `0`; both `0` and `:0` are
  accepted.
- No command: build the bridge, print the guest's
  `DISPLAY=192.168.127.254:N` line and exit.
- `-- <command...>`: build the bridge, start the command inside the guest
  detached (`nohup`, output to `/tmp/uml4t-x11.log`), print the log path and
  return.
- `--stop`: stop the bridge for that instance.

How the bridge works: Termux:X11 listens on a UNIX socket
(`$PREFIX/tmp/.X11-unix/X<N>`), UML cannot carry UNIX sockets across hostfs, so
the manager runs a small built-in TCP→UNIX proxy on `127.0.0.1:6000+N` and the
guest connects to it at `192.168.127.254:6000+N`. If discovery finds no UNIX
socket but `127.0.0.1:6000+N` already accepts connections (Termux:X11 started
with a TCP listener), it uses that directly instead of spawning the proxy. No
`socat`, no extra packages. The proxy itself is the internal helper
`uml4t __x11proxy <unix-socket-path> <port>` (hidden from `uml4t help`). The
proxy is killed on `uml4t stop`.

Limitations:
- X11 over TCP: no MIT-SHM/XShm, no DRI3, so rendering is software — fine for
  terminals and simple toolkits, not for 3D or video.
- Authentication: the bridge expects a server that accepts the connection
  without a cookie (Termux:X11's default). `.Xauthority` copy-in is not
  implemented yet; if your server requires a cookie, `DISPLAY` alone will not
  be enough.
- The guest app keeps running after `uml4t x11` returns; read
  `/tmp/uml4t-x11.log` inside the guest for its output.
- GPU acceleration is *not* part of this feature. The guest kernel shipped with
  the current runtime assets has no DRM/fbdev/virtio-gpu. The separate guest
  Vulkan path is alpha and does NOT work reliably - many bugs, unstable, can
  hang or crash the guest; browser WebGL currently stays software-rendered (see
  [Guest Vulkan](#guest-vulkan-alpha-unstable-keep-it-off) below). For the
  separate virtio-gpu viewer, see
  [Host display](#host-display-uml4t-display) below.

Troubleshooting:

| Check | What to verify |
|-------|----------------|
| Termux:X11 running | `$PREFIX/tmp/.X11-unix/X<N>` socket exists |
| Proxy listening | `127.0.0.1:6000+N` accepts connections |
| Guest reachability | Guest can reach `192.168.127.254` (ping works) |
| X server accepts client | `xeyes` or `xterm` launched with the printed `DISPLAY` opens a window |

The bridge can also start automatically with the instance:

```ini
[x11]
enabled = 0       # 0 (default) | 1: spawn the bridge on start/run
display = 0       # X display number used by the bridge
```

```sh
uml4t create dev --x11          # or: uml4t config set dev x11.enabled 1
```

The detached bridge records its pid in the instance runtime directory
(`x11-<N>.pid`) and is killed by `uml4t stop`.

### Guest Vulkan (alpha): unstable, keep it off

> ⚠️ **Guest Vulkan (alpha): does NOT work reliably at the moment - many bugs,
> unstable, can hang or crash the guest. Keep it off unless you are experimenting.**

Purpose: give the guest a Vulkan device by forwarding calls to the host's Vulkan
driver (Mali on this device). The host daemon is the hidden `uml4t __vk-daemon`
command (see `src/vk.rs`); the guest ICD is the C source under `vk/icd/`, shipped in
the base rootfs and compiled inside the guest.

- It may report the host GPU (`Mali-G615 MC2`) in `vulkaninfo`, but that does not
  mean it is usable: many workloads are buggy, and some hang or crash the guest.
- Browser WebGL currently stays software-rendered. Firefox inside the guest needs
  its content sandbox disabled under UML.

Both toggles are optional, default to off and are omitted from the config file
at their defaults:

```ini
[gpu]
mode = off        # off | vulkan
port = 0          # 0 = pick a free port when the daemon starts
token = auto      # auto = random 16-hex token, or 8-64 hex characters
autostart = 1     # start the daemon with the instance

[x11]
enabled = 0       # auto-start the Termux:X11 bridge with the instance
display = 0       # X display number used by the bridge
```

```sh
uml4t create dev --gpu --x11
uml4t config set dev gpu.mode vulkan
uml4t config set dev x11.enabled 1
uml4t start dev
```

With `gpu.mode = vulkan` and `autostart = 1`, `start`/`run` spawn a detached
`__vk-daemon --port <p> --token <t> --log <runtime>/vk-daemon.log` and write
`vk.port`, `vk.token` (0600) and `vk.pid` in the instance runtime directory.
With `x11.enabled = 1` they also spawn the X11 bridge. The two are independent
(either, both or neither) and are killed by `uml4t stop`.

Guest prerequisites for the ICD build:

```sh
apt-get update
apt-get install -y gcc libvulkan-dev libx11-dev
```

`setup` installs the ICD sources at `/usr/local/share/uml4t/vk/` plus
`/usr/local/sbin/u4t-vk-install`; the guest `/init` runs that helper in the
background at boot. It compiles the ICD with `-Wl,-Bsymbolic` and installs the
ICD JSON when gcc is present, and prints a hint otherwise. `uml4t repair
<name> --init` restores the same files and helper. Inside the guest the ICD
reads `UML4T_VK_HOST` (default `192.168.127.254`), `UML4T_VK_PORT`,
`UML4T_VK_TOKEN` and `VK_DRIVER_FILES` (point it at
`/usr/share/vulkan/icd.d/uml4t_icd.aarch64.json`); the port and token are the
values in the instance runtime directory.

### Host display (`uml4t display`)

Purpose: show the guest on the host's Termux:X11 server through a virtio-gpu
device, with keyboard and mouse forwarded into the guest.

```
uml4t display <name> [--stop]
```

- Without `--stop`: report the configured mode, size, X11 target and whether the
  viewer is running.
- `--stop`: kill the viewer for that instance.

Configuration uses an optional `[display]` section:

```ini
[display]
mode = off        # off (default) | gpu | thin
size = 640x480    # WxH, 64..4096 per side
x11_display =     # X display number, socket path, or empty = auto-discover $PREFIX/tmp/.X11-unix/X0
```

```sh
uml4t config set dev display.mode gpu
uml4t config get dev display.mode
uml4t config show dev
```

With `mode != off`, `uml4t start` also spawns a detached viewer. It opens a
Termux:X11 window and serves two vhost-user sockets in the instance runtime
directory: `gpu.sock` (virtio-gpu, id 16) and `input.sock` (virtio-input, id 18).
The kernel command line gains
`virtio_uml.device=<runtime>/gpu.sock:16` and `.../input.sock:18`. Keyboard and
mouse events from the X11 window are forwarded into the guest.

`mode = gpu` and `mode = thin` currently behave identically: both enable the
viewer.

With the default `mode = off` nothing changes: no extra kernel arguments, no
viewer, and no `[display]` section is written to the config file.

Prerequisite: a running Termux:X11 server socket, for example
`termux-x11 com.termux.x11 :0` from the `termux-x11-nightly` package, with its
socket at `$PREFIX/tmp/.X11-unix/X0` (or set `display.x11_display`).

Kernel requirement: the guest kernel must be built with `CONFIG_VIRTIO_UML`,
`CONFIG_UML_IOMEM_EMULATION`, `CONFIG_UML_DMA_EMULATION`, `CONFIG_DRM`,
`CONFIG_DRM_VIRTIO_GPU` (with KMS), `CONFIG_VIRTIO_INPUT` and
`CONFIG_INPUT_EVDEV`. The kernel shipped with the current runtime assets does
**not** have them: with that kernel the viewer runs, but the display device does
not appear in the guest.

GPU acceleration inside the guest for the display path (virgl/3D) is **not**
implemented: the display currently presents guest-rendered (software) content.
For the guest Vulkan path forwarded to the host GPU, see
[Guest Vulkan](#guest-vulkan-alpha-unstable-keep-it-off) above - it is alpha and
does NOT work reliably.

## Acknowledgements

- **uproot** — userspace GPU shim and host daemon architecture.
- **User-Mode Linux** via the `Raymer8639/linux-um-arm64` fork — guest kernel
  and `virtio_uml`.
- **QEMU / libvhost-user** — the vhost-user protocol.
- **gvproxy** (`containers/gvisor-tap-vsock`) — userspace networking.
- **Termux:X11** — the X server.
- **Mesa** (virgl, zink, llvmpipe, lavapipe, Venus), **virglrenderer**,
  **rust-vmm** (`vhost-device-gpu`, `virtio-queue`, `vm-memory`) and the
  **Khronos Group** (Vulkan specification and headers) — the graphics stack.
- **Canonical / Ubuntu** and **systemd** — guest base image and packages.
- Rust crates: `flate2`, `rustls`, `webpki-roots`, `russh`, `tokio`, `ruzstd`.
