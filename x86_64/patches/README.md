# Guest patches (Ubuntu 26.04.1 arm64 base)

These files are copied into the base rootfs during `uml4t setup`. They are the **source of
truth**; `tools/embed-patches.sh` turns them into C++ string literals in
`src/guest_files.inc` so the compiled `uml4t` binary needs no external patch directory.

| File | Guest destination | Purpose |
|---|---|---|
| `init` | `/init` | PID 1: mounts pseudo-filesystems, sets hostname, brings up vec0/DHCP, starts Dropbear, prints banner, respawns `agetty`. Also applies opt-in `uml4t.fast_io=1` (noatime remount + apt cache in tmpfs). |
| `poweroff` | `/usr/local/sbin/poweroff` | `sync; syscall(142)` — the UML reboot syscall that powers the VM down cleanly. |
| `reboot` | `/usr/local/sbin/reboot` | `sync; syscall(142, 0x01234567)` — UML guest reboot. |
| `bashrc` | `/root/.bashrc` | Colored `user@host:dir#` prompt and aliases. |

## Why patch `/init` at all?

The Ubuntu rootfs is a normal system rootfs, designed to be booted by a host kernel with an
initramfs and a real `/sbin/init` (systemd). Under UML we boot it directly with `init=/init`.
Without our init there is no console login and no clean shutdown path.

### Key behaviour

1. Mounts `/proc`, `/sys`, `/dev`, `/dev/pts`, `/dev/shm`, `/tmp`, `/run` and cgroup2 when
   available. `/dev/pts` matters for interactive tools (`tmux`, `vim`, etc.).
2. Reads `uml4t.hostname=` from `/proc/cmdline` — this is your Android device model, e.g.
   `SM-X230` — writes it to `/proc/sys/kernel/hostname` and adds a matching `127.0.1.1`
   line to `/etc/hosts`. Override with `uml4t create --hostname <name>`.
3. Optionally mounts the second sparse ext4 image (`ubd1`) at `/data`.
4. Brings up `vec0` (created by the manager's `vec0:transport=bess,...` kernel argument):
   runs BusyBox `udhcpc` with a tiny lease script, falls back to
   `192.168.127.2/24` via `192.168.127.1`, and writes `/etc/resolv.conf` from
   `uml4t.dns=` (the host's resolvers). Android has no `/etc/resolv.conf`, so gvproxy's
   built-in DNS cannot discover upstream servers.
5. Generates Dropbear host keys on first boot and starts `dropbear -p 22` as root. The
   manager starts `gvproxy` before the guest and forwards a host loopback port to guest
   `:22` (`uml4t ssh <name>`).
6. Installs a `docker` wrapper at `/usr/local/bin/docker`. On the first `docker` command it
   starts `dockerd` (if Docker is installed) and waits for `/var/run/docker.sock`; if Docker
   is absent it prints the install hint. No systemd is needed. When Docker is already
   present at boot, `/init` starts the daemon proactively.
7. Prints a small colored banner with the hostname, network, architecture, CPU count and
   memory.
8. Runs `while :; do /sbin/agetty --noclear tty0 xterm-256color; sleep 1; done`.
   This mirrors an `/etc/inittab` `respawn` entry: **`exit` logs out and immediately shows a
   fresh `login:` prompt**; it does not terminate the guest. Only `poweroff -f` shuts down.

The minimal Ubuntu base has no `ip`, DHCP client or sshd. `uml4t setup` extracts
`guest-support.tar.gz` from the runtime-assets release into the base: static BusyBox
(`ip`, `udhcpc`, `nc`, `wget`) plus Dropbear and its small library dependencies. The
`ip` and `udhcpc` wrappers delegate to `/usr/sbin` once iproute2/a real DHCP client is
installed, so they never shadow the distro tools Docker expects.

## Login credentials

Ubuntu base images ship with a **locked** root account (`root:*`). We set a SHA-512 hash for
`root` / `root` in `etc/shadow` during setup (`src/store.cpp`) and set `etc/issue` so getty
shows `uml login:`. This is a deliberate convenience for a local development sandbox.
Change it with `passwd` inside the guest if desired.

No PAM or `/etc/securetty` surgery is needed: Debian/Ubuntu's `/etc/pam.d/login` uses
`common-account`, `common-auth`, `common-password`, `common-session`; with the hash present
and no `securetty`, `login` accepts root on the UML console. Dropbear reads the same
`/etc/shadow` hash, so `uml4t ssh <name>` also accepts `root` / `root`.

## Shutdown helpers

The UML guest can request the host to power it down with reboot syscall 142. The helpers are:

```sh
#!/bin/sh
sync
perl -e 'syscall(142)'
```

`/usr/local/sbin` precedes `/usr/sbin` in root's default `PATH`, so `poweroff -f` resolves
to our helper even though other flags are ignored. We deliberately avoid systemd's
`systemctl poweroff` (no systemd running here).

## Hardlink repair

Ubuntu 26.04 uses a hardlink farm in `/usr/bin` (Rust coreutils). Android's `/data`
filesystem does not permit hardlinks, so `uml4t setup` walks the extracted base and replaces
each hardlink with a relative symlink before baking it into the ext4 image. The operation is
idempotent and recorded in `.uml4t-ready` so subsequent `setup` runs are fast. The hardlink
scan uses the built-in tar.gz reader (no external `tar`).

## Guest exit handling

When the guest runs `poweroff -f`, the UML kernel process exits. The supervisor detects the
exit, hangs up the console (attached clients see `[uml4t] guest exited`), stops gvproxy and
cleans the runtime files, so `uml4t info <name>` reports the instance as stopped.

## Rebuilding / verifying

```sh
./tools/embed-patches.sh   # regenerate src/guest_files.inc
./build.sh                 # static aarch64 binary
uml4t setup                # downloads + patches base on device
uml4t doctor               # confirms patches and login are present
```

CI verifies that `src/guest_files.inc` is up to date with these patch files on every push.
