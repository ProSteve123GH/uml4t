# Disclaimer — read before running UML4T

UML4T is experimental software. It runs a **real Ubuntu 26.04 guest kernel** as an ordinary
unprivileged process (User-Mode Linux). On Termux it uses the downstream `linux-bionic`
arm64 port; on x86_64 Linux it uses a pinned mainline UML kernel. Both are unusual setups,
and a few things that work on a normal Linux PC do not work on Android.

## What this tool does

* Downloads the CI-built UML kernel, `stub_exe`, `gvproxy`, the Ubuntu 26.04.1 LTS base
  mirror and a small guest-support archive from the persistent **`runtime-assets`**
  release (Android/arm64) or **`runtime-assets-x86_64`** (x86_64 Linux). Every file is
  verified against the matching release's `SHA256SUMS` manifest.
* Extracts the base once into `~/.uml4t/base/`, then creates **sparse ext4 images** for each
  container (default 2G root, optional second disk).
* Starts `linux-bionic` as a detached supervisor process with a dedicated PTY, a Unix control
  socket and a growing `console.log`. `uml4t run` streams the kernel boot log into your
  terminal until the login prompt appears.
* Boots guest `/init` from `patches/guest/init`, which mounts proc/sys/dev/pts/tmp, sets the
  hostname to your Android device model, brings up `vec0` through gvproxy, starts Dropbear,
  respawns `agetty`, and provides `poweroff` / `reboot` helpers based on the UML reboot
  syscall.
* Ships a default guest login **`root` / `root`** and a colored bash prompt. This is a
  **single-user development environment**, not a hardened system.

## Hard limits on stock Android / Termux

| Topic | Reality |
|---|---|
| **Root privileges** | None. UML runs as your Termux app UID (`u0_a…`). No `sudo`, no real `chroot`, no host mount namespaces, no loop devices. Guest root is root only *inside* the UML kernel sandbox. |
| **Host Docker / OCI** | **Does not work in Termux.** No host cgroups, namespaces, overlayfs or iptables. Docker *does* run inside the guest, where the UML kernel supplies those features; `dockerd` is auto-started on first use. It is still constrained by Android's process sandbox and is not a hardened OCI host. |
| **Guest networking** | Enabled by default through `gvproxy`: `vec0` over BESS, DHCP/NAT on `192.168.127.0/24`, with DNS taken from the host's resolvers. No host root, TUN/TAP or proot is required. Use `--no-network` to disable. |
| **Internet from guest** | Works through gvproxy's userspace NAT. `setup` needs internet on the host (Termux) to fetch the mirrored runtime assets; after boot the guest can use `apt` and Docker pulls. |
| **SSH** | Dropbear listens on guest `:22`. The manager forwards a deterministic host loopback port (`22000–29999`) to it; `uml4t ssh <name>` uses that forward. The forward binds `127.0.0.1` only, and the default password is public. |
| **Hardlinks** | Android `/data` blocks hardlinks. Ubuntu's `/usr/bin` uses a Rust-coreutils hardlink farm; `uml4t setup` replaces those links with relative symlinks. Package upgrades may restore the hardlinks — avoid them, or re-run `uml4t doctor`. |
| **Memory** | Default guest RAM is 512 MB. Phones/tablets have limited free memory; do not run many guests at once. |
| **Shutdown** | Always use `poweroff -f` inside the guest. `exit` logs out and returns to the login prompt; it does **not** stop the VM. Closing the app/killing Termux without a clean poweroff can leave an inconsistent ext4 image (journal will usually recover). |
| **Device identity** | Hostname is taken from Android's `ro.product.model` (e.g. `SM-X230`) via `/system/bin/getprop`; override with `--hostname`. Some devices expose a generic/empty model — then it falls back to `uml`. |
| **Kernel provenance** | On arm64, `linux-bionic` is built by `.github/workflows/runtime-assets.yml` from the pinned downstream UML tree (`Raymer8639/linux-um-arm64`). On x86_64, `linux-x86_64` is built by `.github/workflows/runtime-assets-x86_64.yml` from pinned mainline v7.2-rc4 `arch/um`. Both payloads live in separate, non-stable GitHub releases from the manager binaries. |
| **Security** | Guest is untrusted-by-design and runs your code; do not expose it to untrusted networks. Default password is public — change it with `passwd` if you care. |

## Guest patches

The patch files in `patches/guest/` are the single source of truth. `tools/embed-patches.sh`
embeds them into `src/guest_files.inc` at build time so the final binary is self-contained.
See `patches/README.md` for the rationale and the exact changes (init, network, sshd,
shutdown helpers, login/password, shell theme).

## No warranty

THIS SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED,
INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR
PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE
FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE. See `LICENSE` for the MIT text.
