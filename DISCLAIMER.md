# Disclaimer — read before running UML4T

UML4T is experimental software. It runs a **real Ubuntu 26.04 guest kernel** as an ordinary
unprivileged process (User-Mode Linux, downstream `linux-bionic` arm64 port) inside Termux.
That is a unusual thing to do on Android, and a few things that work on a normal Linux PC do
not work here.

## What this tool does

* Downloads a fixed-size Ubuntu 26.04.1 LTS arm64 rootfs tarball and a prebuilt UML kernel
  plus `stub_exe` from the archived [`uml4termux`](https://github.com/michaelamoetoevsky/uml4termux)
  v0.5.0 release, verifying SHA-256 checksums.
* Extracts the base once into `~/.uml4t/base/`, then creates **sparse ext4 images** for each
  container (default 2G root, optional second disk).
* Starts `linux-bionic` as a detached supervisor process with a dedicated PTY, a Unix control
  socket and a growing `console.log`. `uml4t run` streams the kernel boot log into your
  terminal until the login prompt appears.
* Boots guest `/init` from `patches/guest/init`, which mounts proc/sys/dev/pts/tmp, sets the
  hostname to your Android device model, starts a respawning `agetty` login, and provides
  `poweroff` / `reboot` helpers based on the UML reboot syscall.
* Ships a default guest login **`root` / `root`** and a colored bash prompt. This is a
  **single-user development environment**, not a hardened system.

## Hard limits on stock Android / Termux

| Topic | Reality |
|---|---|
| **Root privileges** | None. UML runs as your Termux app UID (`u0_a…`). No `sudo`, no real `chroot`, no mount namespaces, no loop devices. |
| **Docker / OCI** | **Does not work.** No cgroups, no namespaces, no overlayfs, no iptables, no privileged mounts. UML gives you a kernel, but it is still sandboxed by Android's security model. |
| **Guest networking** | Not wired up. The prebuilt UML kernel used here does not expose a usable unprivileged inbound NIC on Android. Outbound host networking is not automatic. You can use Termux's own network from the host side, but do not assume guest `apt update` will work. |
| **Internet from guest** | Usually unavailable. `setup` needs internet *on the host* (Termux) to download the ~150 MB rootfs and ~15 MB kernel. The guest itself has no configured network device. |
| **Hardlinks** | Android `/data` blocks hardlinks. Ubuntu's `/usr/bin` uses a Rust-coreutils hardlink farm; `uml4t setup` replaces those links with relative symlinks. Package upgrades may restore the hardlinks — avoid them, or re-run `uml4t doctor`. |
| **Memory** | Default guest RAM is 512 MB. Phones/Tabs have limited free memory; do not run many guests at once. |
| **Shutdown** | Always use `poweroff -f` inside the guest. `exit` logs out and returns to the login prompt; it does **not** stop the VM. Closing the app/killing Termux without a clean poweroff can leave an inconsistent ext4 image (journal will usually recover). |
| **Device identity** | Hostname is taken from Android's `ro.product.model` (e.g. `SM-X230`) via `/system/bin/getprop`; override with `--hostname`. Some devices expose a generic/empty model — then it falls back to `uml`. |
| **Kernel provenance** | `linux-bionic` is a **downstream** arm64 UML port, not mainline `arch/um` (mainline UML is x86-only). The upstream repo is archived; assets are pinned by SHA-256 in `src/store.cpp`. |
| **Security** | Guest is untrusted-by-design and runs your code; do not expose it to untrusted networks. Default password is public — change it with `passwd` if you care. |

## Guest patches

The patch files in `patches/guest/` are the single source of truth. `tools/embed-patches.sh`
embeds them into `src/guest_files.inc` at build time so the final binary is self-contained.
See `patches/README.md` for the rationale and the exact changes (init, shutdown helpers,
login/password, shell theme).

## No warranty

THIS SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED,
INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR
PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE
FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE. See `LICENSE` for the MIT text.
