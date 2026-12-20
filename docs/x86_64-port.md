# UML4T x86_64 port report

Date: 2026-12-20.
Scope: UML4T 2.2.0 - the manager, UML kernel pipeline and runtime payload for
x86_64 Linux, next to the existing aarch64/Android (Termux) target.

Status: **implemented and covered by unit tests and CI builds; booting the
x86_64 guest is not validated yet.** The manual checks at the end of this
document still have to run on a real x86_64 Android/Linux host.

---

## Scope

- Two host architectures: aarch64/Android (Termux, bionic) and x86_64 Linux.
  The x86_64 manager binary is static musl, so it also runs in Termux x86_64.
- The guest follows the host: Ubuntu 26.04.1 arm64 on aarch64, amd64 on x86_64.
- Out of scope: other architectures; any change to the arm64 payload, asset
  names or existing Termux stores (those values are intentionally unchanged).

---

## What changed

### Manager: one binary per host architecture

`src/arch.rs` picks every host-dependent constant at compile time through pure
helpers that take `is_x86_64`, so the arch tests check both branches on either
host.

| Constant | arm64 (Termux) | x86_64 |
|---|---|---|
| Runtime release tag | `runtime-assets` | `runtime-assets-x86_64` |
| Kernel asset | `linux-bionic` | `linux-x86_64` |
| gvproxy asset | `gvproxy-linux-arm64` | `gvproxy-linux-amd64` |
| Ubuntu base mirror | `ubuntu-base-26.04.1-base-arm64.tar.gz` | `ubuntu-base-26.04.1-base-amd64.tar.gz` |
| Base rootfs tag | `ubuntu-26.04.1-net6-systemd-dns` | `ubuntu-26.04.1-net6-systemd-dns-x86_64` |
| systemd fallback pool | `ports.ubuntu.com` | `archive.ubuntu.com` |
| `__NR_reboot` | `142` | `169` |

Also arch-derived:

- **Manager binaries.** `uml4t` is the aarch64 Android (bionic) build, linked
  only against `libc`, `libdl` and `libm`. `uml4t-x86_64` is a static musl
  build with no dynamic loader or shared-library dependencies.
- **Kernel command line.** `stub_exe=` is only passed on arm64; x86_64 UML
  embeds the SKAS stub in the kernel image.
- **Shutdown helpers.** `guest/poweroff` and `guest/reboot` share one source
  with `@U4T_REBOOT_NR@`, substituted from `arch::REBOOT_NR` at setup time.
- **Guest Vulkan paths (alpha).** The ICD manifest/installer follow the guest
  multiarch triplet: `aarch64-linux-gnu` / `uml4t_icd.aarch64.json` versus
  `x86_64-linux-gnu` / `uml4t_icd.x86_64.json`.
- **hostfs benchmark.** `__bench-hostfs` uses the per-arch `msync` number in the
  guest probe script (227 on aarch64, 26 on x86_64).

### Kernel pipeline

`.github/workflows/runtime-assets-x86_64.yml` is the x86_64 counterpart of
`runtime-assets.yml`. Both:

- clone `Raymer8639/linux-um-arm64` at the same pinned commit
  `169b17ff3f66d507cb137b770ceb1fd9f4547a32`;
- apply the UBD flush and vectored-I/O patches from `kernel/patches/`;
- seed the config from `kernel/cfg-smp.txt` plus the Docker/netfilter/display
  overrides.

The differences are the guest ISA and toolchain:

- arm64: `ARCH=um SUBARCH=arm64`, NDK r29 clang targeting
  `aarch64-linux-android30`.
- x86_64: `ARCH=um SUBARCH=x86_64`, the runner's native gcc/g++, with
  `KCFLAGS="-march=x86-64 -mtune=generic"` so the guest stays on the baseline
  x86-64 ISA (GCC 15 otherwise emits x86-64-v3/BMI2 instructions). The
  workflow disables `CONFIG_X86_NATIVE_CPU` and fails if `olddefconfig`
  re-enables it.

**Why the same fork?** An earlier x86_64 UML kernel built from mainline Linux
showed runaway guest memory growth during package installs, unpacking and
downloads, inflating memory until the OOM killer fired (user observation).
Building x86_64 from the same pinned fork is a **hypothesis** for keeping both
payloads consistent - the root cause is not proven.

### Runtime assets

- The x86_64 payload goes to its own persistent release,
  **`runtime-assets-x86_64`** (not "latest", files overwritten on rebuild):
  `linux-x86_64`, `stub_exe`, `gvproxy-linux-amd64`, the amd64 Ubuntu base
  mirror, `guest-support.tar.gz`, the pinned amd64 systemd `.deb` packages and
  `SHA256SUMS`.
- `uml4t setup` and `uml4t doctor` read the tag from `arch::ASSETS_TAG`; the
  arm64 and x86_64 payloads never overwrite each other's kernel, base image or
  manifest.

### CI and release

- `build.yml` runs on an x86_64 Ubuntu runner: host compile and unit tests,
  `aarch64-linux-android` build with NDK r27c, `x86_64-unknown-linux-musl` build
  with `musl-gcc`, and a static-binary check (no `NEEDED`, no interpreter).
- `release.yml` builds both targets and publishes `uml4t`, `uml4t-x86_64` and
  `SHA256SUMS`.
- `runtime-assets-x86_64.yml` runs on `kernel/**` or workflow changes (or
  manually) and publishes the x86_64 payload.

---

## Validation

### Validated

- **Reference arm64 device (Termux, Android 16, Samsung SM-X230):** the arm64
  manager build and the full Rust suite - **333 passed, 0 failed, 4 ignored**.
  This includes the arch-selection tests, which exercise both the arm64 and
  x86_64 branches on any host, the guest Vulkan path derivation and the hostfs
  syscall-number probe.
- **CI on x86_64 Ubuntu:** host compile and the full unit tests for the x86_64
  target, the static musl binary build and its static-link verification, and
  the x86_64 kernel/asset pipeline.

### Not validated yet

These need a real x86_64 Android/Linux host:

- booting the x86_64 UML kernel and guest;
- memory behaviour during installs, unpacking and downloads;
- guest Vulkan on x86_64;
- reboot/poweroff through `__NR_reboot` 169;
- the hostfs probe on x86_64;
- amd64 asset downloads end-to-end (`uml4t setup` on x86_64).

No claim is made that any of the above works.

---

## Known risks

- **Stale amd64 systemd `.deb` URLs.** The pinned Ubuntu 26.04.1 amd64 package
  URLs returned 404 when checked on 2026-12-20; the publish job fetches them
  and will fail until the URLs/hashes are refreshed.
- **Kernel build fixes.** The pinned fork was developed for arm64 UML; it may
  need x86_64-specific build fixes.
- **Config symbol drift.** x86_64 kconfig symbols differ from arm64; the
  workflow verifies the required Docker/netfilter set after `olddefconfig`,
  but new symbol changes can still drop features.
- **Stale labels.** `uml4t version` and the help footer still call the x86_64
  kernel "mainline x86_64 UML"; the payload is now built from the pinned fork.
  Cosmetic, to be corrected in code.
- **Alpha paths.** Guest Vulkan is alpha and the display viewer is
  experimental on arm64, and both are unvalidated on x86_64.

---

## Manual validation on an x86_64 host

Prerequisites: x86_64 Linux (or Termux x86_64), network access, a few GB of
free disk, and a shell where `~/.local/bin` can be added to `PATH`.

### 1. Install and identify the build

```sh
mkdir -p "$HOME/.local/bin" && cd "$HOME/.local/bin"
curl -fLO https://github.com/ProSteve123GH/uml4t/releases/latest/download/uml4t-x86_64
curl -fLO https://github.com/ProSteve123GH/uml4t/releases/latest/download/SHA256SUMS
sha256sum -c --ignore-missing SHA256SUMS
chmod +x uml4t-x86_64 && ln -sf uml4t-x86_64 uml4t
export PATH="$HOME/.local/bin:$PATH"
uml4t version          # expect: uml4t 2.2.0 (x86_64)
file uml4t-x86_64      # expect: statically linked
```

### 2. Fetch the x86_64 runtime and check the host

```sh
uml4t setup
uml4t doctor
```

Expected in the output: the manifest refresh names `runtime-assets-x86_64`,
the kernel is `linux-x86_64`, gvproxy is `gvproxy-linux-amd64`, and the Ubuntu
base is the amd64 mirror. `doctor` should report matching checksums and a
prepared rootfs tagged `...-x86_64`.

### 3. Boot a small guest

```sh
uml4t create smoke --mem 512M --cpus 1 --disk 2G
uml4t start smoke
uml4t ssh smoke 'uname -m; free -m'
```

`uname -m` must print `x86_64`. If the guest does not boot, capture
`uml4t logs smoke` and the kernel output before going further.

### 4. Memory during install, unpack and download

```sh
uml4t ssh smoke 'free -m'                              # baseline
uml4t stats smoke                                      # baseline host RSS
uml4t ssh smoke 'apt-get update'
uml4t ssh smoke 'apt-get install -y --no-install-recommends python3'
# while the install runs, from a second host shell:
uml4t stats smoke
uml4t ssh smoke 'grep -E "MemTotal|MemFree|MemAvailable" /proc/meminfo'
```

Then repeat with a larger package (`docker.io` or `build-essential`) to stress
unpacking and downloads. Pass criteria: guest memory and host RSS return near
the baseline afterwards and never climb monotonically into OOM; `dmesg` in the
guest (`uml4t ssh smoke dmesg`) shows no OOM kill.

### 5. Reboot and poweroff (`__NR_reboot` 169)

```sh
uml4t ssh smoke 'poweroff -f'    # the SSH command may drop; the VM must stop
uml4t ls                        # smoke should be stopped
uml4t start smoke
uml4t ssh smoke 'reboot -f'      # the guest must react (restart or exit), not stay up
uml4t stop smoke                # clean poweroff through the control socket
```

With the wrong syscall number the helper gets `ENOSYS` and nothing happens, so
the observable is that the guest actually powers off/reboots.

### 6. hostfs probe

```sh
uml4t config set smoke resources.host_share on
uml4t restart smoke
uml4t __bench-hostfs smoke --install-perl   # drop --install-perl if the guest has it
```

This runs the guest probe script with the x86_64 `msync` number (26). A wrong
number shows up as a probe failure, not a silent pass.

### 7. Optional: guest Vulkan path (alpha)

```sh
uml4t ssh smoke 'apt-get install -y gcc libvulkan-dev libx11-dev'
uml4t ssh smoke '/usr/local/sbin/u4t-vk-install'
uml4t ssh smoke 'ls /usr/share/vulkan/icd.d/'
```

Expect `uml4t_icd.x86_64.json` and the `x86_64-linux-gnu` library path. This is
a path/compile check only; Vulkan is alpha and unvalidated on x86_64, so hangs
or crashes are expected, not a pass criterion.

### Reporting

Attach `uml4t version`, `uml4t doctor`, `uml4t info smoke`, `uml4t logs smoke`
and the guest `dmesg` to any issue. Record which steps passed and the observed
memory numbers so the hypothesis in this report can be confirmed or rejected.
