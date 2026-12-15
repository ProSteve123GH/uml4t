# UML4T Rust Port — 100% Feature-Parity Implementation Plan

**Target**: Single static aarch64 binary for Termux/Android, managing Ubuntu 26.04 UML containers.
**Source**: `arm64/` frozen stable v1.3.0 (C++20, Zig-built, static musl).
**Constraint**: No git push. Plan only. Implementation must not push.

---

## 1. Project Structure (Rust)

```
uml4t/
├── Cargo.toml
├── Cargo.lock
├── build.rs                 # embed guest patches + version
├── src/
│   ├── main.rs              # CLI dispatch (clap)
│   ├── arch.rs              # arch constants (replaces arch.hpp)
│   ├── cli.rs               # command registry, help, completion
│   ├── config.rs            # INI v2 + legacy 1.x migration
│   ├── runtime.rs           # supervisor, PTY, gvproxy, control socket
│   ├── store.rs             # assets, rootfs, ext4 images, kernel argv
│   ├── util.rs              # colors, spinners, hostname, shell helpers
│   ├── sha256.rs            # native SHA-256 (or use sha2 crate)
│   ├── targz.rs             # native tar.gz reader (flate2 + tar)
│   ├── guest/               # embedded guest patches
│   │   ├── init.rs
│   │   ├── poweroff.rs
│   │   ├── reboot.rs
│   │   ├── bashrc.rs
│   │   ├── net.rs
│   │   ├── net_unit.rs
│   │   ├── dropbear_unit.rs
│   │   └── docker_unit.rs
│   └── error.rs             # unified error type
├── patches/guest/           # source of truth (unchanged)
│   ├── init
│   ├── poweroff
│   ├── reboot
│   ├── bashrc
│   ├── u4t-net
│   ├── u4t-net.service
│   ├── u4t-dropbear.service
│   └── u4t-docker.service
├── tools/embed-patches.rs   # build-time generator (replaces embed-patches.sh)
├── .github/workflows/
│   ├── build.yml            # cargo build, verify guest files
│   ├── release.yml          # cargo build, publish binary+SHA256SUMS
│   └── runtime-assets.yml   # unchanged (kernel pipeline)
└── README.md                # spec (unchanged)
```

---

## 2. Crate Dependencies (Cargo.toml)

```toml
[package]
name = "uml4t"
version = "1.3.0"
edition = "2021"
authors = ["ProSteve123GH"]
license = "MIT"
description = "Static UML container manager for Termux/Android aarch64"

[profile.release]
lto = true
codegen-units = 1
strip = "symbols"
panic = "abort"
opt-level = "z"        # smallest static binary

[dependencies]
# CLI
clap = { version = "4.5", features = ["derive", "env", "wrap_help"] }

# Async runtime for supervisor event loop
tokio = { version = "1.40", features = ["rt", "signal", "process", "fs", "io-std", "macros", "time"] }

# Low-level syscalls (fork, pty, signals, unix sockets)
nix = "0.28"

# Serialization
serde = { version = "1.0", features = ["derive"] }
serde_json = "1.0"
toml = "0.8"           # for profile INI-like files (or use ini crate)
ini = "0.20"           # INI v2 config parsing/writing

# Crypto & archives
sha2 = "0.10"          # replaces custom sha256.cpp
flate2 = "1.0"         # gzip decompression
tar = "0.4"            # tar parsing

# Filesystem & paths
tempfile = "3.8"
directories = "5.0"    # cross-platform config dirs (we'll override with UML4T_HOME)

# Utilities
anyhow = "1.0"         # error handling
thiserror = "1.0"      # derive Error
regex = "1.10"         # hostname sanitization, parsing
which = "6.0"          # find executables in PATH
humantime = "2.1"      # parse human durations
byteorder = "1.5"      # for gzip trailer parsing
chrono = { version = "0.4", features = ["serde"] }  # timestamps

# Terminal/PTY
tokio-pty = "0.2"      # async PTY handling (or use nix + raw fd)

# Completion generation
clap_complete = "4.5"

# Build-time
embedded-resource = "0.1"  # embed guest patches at compile time
```

**Note**: Target `aarch64-linux-android` with static musl. Use `cargo build --release --target aarch64-linux-android`. Requires `rustup target add aarch64-linux-android` and Android NDK for linker (or use `cargo-zigbuild` for pure-Rust static linking like Zig does). Given Termux provides `aarch64-linux-android` sysroot, prefer native toolchain.

---

## 3. Module-by-Module Port Plan

### 3.1 `arch.rs` — Architecture Constants
**Source**: `arm64/src/arch.hpp`  
**Mapping**: Direct translation of `constexpr` to `const`.  
**Keys**:
- `x86_64` (compile-time `cfg!(target_arch = "x86_64")`)
- `name`, `assets_tag`, `assets_base`, `manifest_asset`
- `kernel_asset`, `stub_asset`, `gvproxy_asset`, `ubuntu_asset`, `support_asset`
- `base_tag`, `systemd_fallback`, `reboot_nr` (142 arm64, 169 x86_64)

**Feature flag**: `cfg!(target_arch = "x86_64")` for dual-arch support.

---

### 3.2 `guest/` — Embedded Guest Patches
**Source**: `arm64/src/guest_files.inc` (generated from `patches/guest/*`)  
**Strategy**: Use `include_str!` in a build script or `embedded-resource` crate.  
**Files to embed as `&'static str`**:
- `INIT_SCRIPT` → `guest/init.rs`
- `POWEROFF_SCRIPT` → `guest/poweroff.rs` (substitute `@U4T_REBOOT_NR@` at build time)
- `REBOOT_SCRIPT` → `guest/reboot.rs` (substitute `@U4T_REBOOT_NR@`)
- `BASHRC_SCRIPT` → `guest/bashrc.rs`
- `NET_SCRIPT` → `guest/net.rs`
- `NET_UNIT` → `guest/net_unit.rs`
- `DROPBEAR_UNIT` → `guest/dropbear_unit.rs`
- `DOCKER_UNIT` → `guest/docker_unit.rs`

**Build script** (`build.rs`):
```rust
fn main() {
    // Read patches/guest/* and write to OUT_DIR/guest_*.rs as const strings
    // Substitute @U4T_REBOOT_NR@ with arch::reboot_nr()
    // Tell cargo to rerun if patches/guest/* change
}
```

**Verification**: CI step `cargo build` + `git diff --exit-code` on generated files (mirrors current `embed-patches.sh` check).

---

### 3.3 `util.rs` — Colors, Spinners, Device/Hostname, Shell Helpers
**Source**: `arm64/src/util.hpp/.cpp`  
**Mapping**:
| C++ Function | Rust Equivalent |
|---|---|
| `trim`, `split`, `starts_with`, `ends_with`, `join` | `str` methods, `split`, `join` |
| `human_size` | Same logic |
| `now_iso` | `chrono::Utc::now().format(...)` |
| `random_hex` | `rand::rng().fill()` or `getrandom` |
| `getenv_or` | `std::env::var().unwrap_or()` |
| `detect_hostname` | `/system/bin/getprop` via `tokio::process::Command` |
| `sanitize_hostname` | Regex replace |
| `guest_mac` | Const `5a:94:ef:e4:0c:ee` |
| `derive_ssh_port` | FNV-1a hash (port 22000-29999) |
| `host_lan_ip` | `getifaddrs` via `nix` or `ifaddrs` crate |
| `host_dns_servers` | Parse `$PREFIX/etc/resolv.conf`, `/etc/resolv.conf`, `getprop net.dns1/2` |
| `read_file`, `write_file`, `ensure_dir` | `tokio::fs` + `std::fs` for sync ops |
| `file_size`, `which`, `pid_alive`, `process_matches`, `read_pid` | `std::fs`, `which` crate, `nix::sys::signal::kill`, `/proc` parsing |
| `run_capture`, `run_inherit` | `tokio::process::Command` with piped stdout/stderr |
| **Colors/banners** | `owo-colors` or custom ANSI (respect `NO_COLOR`, `TERM=dumb`, `--no-color`, `--color`, `--ascii`) |
| **Spinners** | Unicode braille + ASCII fallback |

**Global flags** (parsed before clap subcommand):
- `--json`, `--quiet`, `--verbose`, `--dry-run`, `--color`, `--no-color`, `--ascii`
- Store in `cli::GlobalOpts` struct, accessible via `OnceLock` or passed explicitly.

---

### 3.4 `sha256.rs` — Native SHA-256
**Source**: `arm64/src/sha256.hpp/.cpp`  
**Decision**: Use `sha2::Sha256` crate (FIPS-validated, optimized).  
**API**:
```rust
fn sha256_bytes(data: &[u8]) -> String;
fn sha256_file(path: &Path) -> Result<String>;
```
**Verification**: Output must match C++ implementation byte-for-byte (test vectors).

---

### 3.5 `targz.rs` — Native tar.gz Reader
**Source**: `arm64/src/targz.hpp/.cpp` + `miniz_tinfl`  
**Decision**: Use `flate2::read::GzDecoder` + `tar::Archive`.  
**API**:
```rust
struct TarEntry { name, link, mode, type, size, offset }

fn gunzip(path: &Path) -> Result<Vec<u8>>;
fn targz_entries(path: &Path) -> Result<Vec<TarEntry>>;
fn targz_extract(path: &Path, dest: &Path) -> Result<()>;
```
**Behavioral parity**:
- Skip `ustar` extended headers (`L`/`K` type)
- Safe path sanitization (strip leading `/`, reject `..`)
- Hardlinks → symlinks (Android blocks hardlinks)
- Permissions preserved (`mode & 0o7777`)
- CRC32 + ISIZE verification on gzip trailer

**Testing**: Round-trip test with known `guest-support.tar.gz`.

---

### 3.6 `config.rs` — INI v2 Config + Legacy 1.x Migration
**Source**: `arm64/src/config.hpp/.cpp`  
**Structs**: `Config`, `ForwardRule` (exact field parity).  
**Parsing**:
- Section-based INI v2 (schema_version=2)
- Legacy flat keys (schema_version=1) → auto-migrate
- Forward rules in `[forward.<name>]` sections
- CSV parsing for `dns`, `env`, `forwards`
- Boolean truthy: `1`, `true`, `yes`, `on`
- Size canonicalization: `512MB`→`512M`, `2GB`→`2G`, bare number + fallback unit

**Serialization**: `serialize(&Config) -> String` (INI v2), `to_json(&Config) -> String`.  
**Atomic write**: Temp file + `rename` + parent dir `fsync` (matches `atomic_write`).  
**Validation**: `validate(&Config) -> Vec<String>` (empty = OK).

---

### 3.7 `store.rs` — Asset Management, Rootfs, Ext4 Images, Kernel Argv
**Source**: `arm64/src/store.hpp/.cpp`  
**Key responsibilities**:
1. **Store paths**: `~/.uml4t/{bin,cache,base,instances,profiles}` (respect `UML4T_HOME`)
2. **`setup(force)`**: Download/verify assets via `curl`, extract Ubuntu base, fix hardlinks, install guest support, install systemd debs, write guest patches, set root password, write `.uml4t-ready`
3. **`doctor()`**: Verify host tools, asset checksums, guest patches, login config
4. **`create(Config)`**: Validate, `mke2fs -d base_rootfs` for rootfs, optional data disk
5. **`kernel_argv(Config)`**: Build UML command line (mem, cpus, ubd0/ubd1, root, init, stub_exe, hostname, fast_io, dns, vec0 BESS, panic, con, umid)
6. **`reset_data`, `rename`, `remove`, `list`, `load`, `save`**: Instance lifecycle
7. **Manifest parsing**: `SHA256SUMS` → asset name → SHA256
8. **Systemd debs**: Download pinned `.deb` files, `dpkg-deb -x` into rootfs

**External commands** (via `tokio::process::Command`):
- `curl` (downloads)
- `tar`, `gzip` (extraction — but we have native targz for verification)
- `mke2fs`, `e2fsck`, `resize2fs` (ext4 ops)
- `dpkg-deb` (systemd package extraction)
- `chmod`, `cp`, `mv` (file ops — prefer native Rust)

**Asset URLs**: `arch::assets_base + asset_name` (from `runtime-assets` release).  
**Manifest refresh**: Download `SHA256SUMS` on each `setup`; fallback to cached if offline.

---

### 3.8 `runtime.rs` — Supervisor, PTY, gvproxy, Control Socket
**Source**: `arm64/src/runtime.hpp/.cpp` (most complex module)  
**Architecture**: Event loop with `poll`/`epoll` on:
- PTY master (guest console output)
- Unix control socket (client commands: ATTACH, EXEC, STOP, PING)
- stdin (when foreground)
- Signal fds (SIGCHLD, SIGTERM, SIGINT, SIGHUP, SIGWINCH)

**Key components to port**:

| C++ Class/Function | Rust Approach |
|---|---|
| `Supervisor` struct | `struct Supervisor { ... }` with `async fn run(&mut self)` |
| `Client` (handshake/attach/exec) | Enum `ClientMode`, `struct Client { fd, mode, buffer, deadline }` |
| `forkpty` | `nix::unistd::forkpty` or `tokio-pty` |
| `gvproxy` lifecycle | `tokio::process::Command` + BESS socket wait |
| Control socket protocol | Line-based: `ATTACH [rows cols]`, `EXEC <cmd>`, `STOP`, `PING` |
| Console keys | Ctrl-D (0x04) detach, Ctrl-] (0x1d) stop, Ctrl-$ (0x14) SSH info |
| `__UML4T_DONE_<pid>__` marker | Same protocol for `EXEC` completion |
| Boot log streaming | Tail `console.log` until `default login:` or `Kernel panic` |
| `cleanup_orphan_runtime` | Kill stale gvproxy, remove sockets/pidfiles |
| `run_foreground`, `start_detached`, `stop_instance` | Public async fns |
| `attach_console`, `exec_in` | Client connect + protocol |

**Concurrency**: Single-threaded async event loop (like C++ `poll` loop). Use `tokio::select!` or `mio::Poll` for raw fd control.  
**Signals**: `tokio::signal::unix::signal` for SIGCHLD, SIGTERM, SIGINT, SIGHUP, SIGWINCH.  
**PTY**: Raw mode via `nix::sys::termios` (cfmakeraw equivalent).  
**Winsize**: `TIOCGWINSZ`/`TIOCSWINSZ` via `nix::sys::termios`.

**gvproxy YAML generation**: Same static subnet `192.168.127.0/24`, gateway `192.168.127.1`, device `192.168.127.2`, host `192.168.127.254`, MAC `5a:94:ef:e4:0c:ee`, SSH forward `127.0.0.1:<port> -> 192.168.127.2:22`, NAT `192.168.127.254 -> 127.0.0.1`, plus user forwards.

---

### 3.9 `cli.rs` — Command Registry, Aliases, Help, Completion
**Source**: `arm64/src/cli.hpp/.cpp`  
**Strategy**: Use `clap` derive API with subcommands. Map 1:1.

**Command table** (from `cli.cpp` `commands()`):
- System: `setup`, `doctor`, `version`, `completion`, `__complete`
- Instance: `create`, `list` (aliases: `ls`, `ps`), `info` (alias: `inspect`), `stats`, `run`, `start`, `stop`, `restart`, `console` (aliases: `attach`, `shell`), `ssh`, `exec`, `logs` (alias: `log`), `rename` (alias: `mv`), `reset`, `repair`, `rm` (aliases: `remove`, `delete`), `export`, `import`, `backup`, `restore`
- Config: `config-show`, `config-edit`, `config-get`, `config-set`, `config-reset`, `config-validate`, `config-migrate`, `config` (group)
- Profile: `profile-list`, `profile-show`, `profile-save`, `profile-apply`, `profile-delete`, `profile` (group)
- Network: `network-inspect`, `network-dns`, `network-forward-add`, `network-forward-list`, `network-forward-rm`, `network` (group)
- Storage: `storage-usage`, `storage-grow`, `storage` (group)
- Backend: `backend` (group, planned)

**Global flags** (pre-subcommand): `--json`, `--quiet`, `--verbose`, `--dry-run`, `--color`, `--no-color`, `--ascii`, `-h/--help`, `-v/--version`.

**Help formatting**: Custom `clap` templates to match v1.1-style ASCII banner + colored sections.  
**Completion**: `clap_complete` for bash/zsh/fish (generate at runtime).  
**`__complete`**: Internal command for shell completion (list instance names).

**Error output**: JSON when `--json`, else human-readable.

---

### 3.10 `main.rs` — Entry Point & Dispatch
**Source**: `arm64/src/main.cpp`  
**Flow**:
1. Parse global flags early (before clap) → set global state
2. `clap` parses subcommand + args
3. Dispatch to command handlers (in `main.rs` or delegated modules)
4. `Store` initialization (reads `UML4T_HOME` or `$HOME/.uml4t`)
5. Error handling: `anyhow::Result<()>` → exit code mapping

**Commands implemented as functions** (mirroring `main.cpp` static `cmd_*`):
- `cmd_setup`, `cmd_doctor`, `cmd_create`, `cmd_list`, `cmd_info`, `cmd_stats`
- `cmd_run`, `cmd_start`, `cmd_stop`, `cmd_restart`, `cmd_console`, `cmd_ssh`, `cmd_exec`, `cmd_logs`
- `cmd_rename`, `cmd_reset`, `cmd_repair`, `cmd_rm`
- `cmd_archive` (export/import/backup/restore)
- `cmd_storage` (usage/grow)
- `cmd_config` (show/get/set/reset/validate/migrate/edit)
- `cmd_profile` (list/show/save/apply/delete)
- `cmd_network` (inspect/dns/forward-add/forward-list/forward-rm)

**Dry-run**: Check `cli::dry_run` before mutating operations.  
**JSON output**: Serialize structs via `serde_json`.

---

## 4. Build System

### 4.1 `Cargo.toml` Target Config
```toml
[target.aarch64-linux-android]
linker = "aarch64-linux-android-clang"  # or use zig cc
rustflags = ["-C", "target-feature=+crt-static", "-C", "link-arg=-static"]
```

### 4.2 `build.rs` — Guest Patch Embedding
```rust
fn main() {
    let out_dir = std::env::var("OUT_DIR").unwrap();
    let patches_dir = std::path::Path::new("patches/guest");
    let reboot_nr = if cfg!(target_arch = "x86_64") { "169" } else { "142" };
    
    for entry in std::fs::read_dir(patches_dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_stem().unwrap().to_str().unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        let content = content.replace("@U4T_REBOOT_NR@", reboot_nr);
        let var_name = name.to_uppercase().replace('-', "_");
        let code = format!("pub const {}: &str = r#\"{}\"#;\n\n", var_name, content);
        std::fs::write(std::path::Path::new(&out_dir).join(format!("guest_{}.rs", name)), code).unwrap();
    }
    
    // Rerun if patches change
    println!("cargo:rerun-if-changed=patches/guest/");
}
```

Then in `guest/mod.rs`:
```rust
include!(concat!(env!("OUT_DIR"), "/guest_init.rs"));
include!(concat!(env!("OUT_DIR"), "/guest_poweroff.rs"));
// ... etc
```

### 4.3 Static Linking
- Target: `aarch64-linux-android` (Termux sysroot)
- Use `cargo build --release --target aarch64-linux-android`
- Requires: `rustup target add aarch64-linux-android`, Android NDK for linker, or `cargo-zigbuild` (uses Zig's libc)
- Termux provides `aarch64-linux-android` toolchain; prefer native.

---

## 5. CI/CD Updates

### 5.1 `.github/workflows/build.yml`
```yaml
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: dtolnay/rust-toolchain@stable
        with:
          target: aarch64-linux-android
      - name: Install Android NDK
        uses: android-actions/setup-android@v3
        with:
          ndk-version: r26
      - name: Verify embedded guest files are current
        run: |
          cargo build --target aarch64-linux-android 2>&1 | tail -20
          git diff --exit-code -- src/guest/  # or check generated files
      - name: Build static aarch64 binary
        run: cargo build --release --target aarch64-linux-android
      - name: Record checksums
        run: |
          mkdir -p build
          sha256sum target/aarch64-linux-android/release/uml4t > build/SHA256SUMS
      - name: Upload artifact
        uses: actions/upload-artifact@v4
        with:
          name: uml4t-aarch64
          path: |
            target/aarch64-linux-android/release/uml4t
            build/SHA256SUMS
```

### 5.2 `.github/workflows/release.yml`
- Same build step, publish `uml4t` + `SHA256SUMS` to GitHub release on tag push.
- Body template updated for Rust build.

### 5.3 `.github/workflows/runtime-assets.yml`
- **Unchanged** — kernel pipeline is separate from manager binary.

---

## 6. Testing Strategy (Verification)

### 6.1 Unit Tests (cargo test)
- `config`: INI v2 parse/serialize round-trip, legacy migration, validation
- `sha256`: Test vectors vs known SHA-256
- `targz`: Extract known `guest-support.tar.gz`, verify entries
- `util`: `derive_ssh_port` determinism, `sanitize_hostname`, `human_size`
- `store`: `kernel_argv` construction, manifest parsing
- `cli`: Command resolution, alias mapping, suggestion logic

### 6.2 Integration Tests (require Termux/Android device)
- `uml4t setup` → `doctor` passes
- `uml4t create test --mem 256M --disk 1G --no-network` → `run` → login → `exit` → `stop`
- `create --init systemd` → verify systemd units active
- `network forward add` → `inspect` → `rm`
- `storage grow` → verify ext4 size
- `export` → `import --name new` → `run`
- `backup` → `restore`
- `config set/get/show/edit/validate/migrate`
- `profile save/apply/delete`
- `completion bash|zsh|fish` → source and verify

### 6.3 Binary Compatibility Checks
- Config file format identical (INI v2) → existing instances load without migration
- `guest_files.inc` content identical → guest patches byte-for-byte same
- SSH port derivation identical → existing instances keep same port
- `console.log` format identical → `logs -f` works
- Control socket protocol identical → `console`, `ssh`, `exec` work

---

## 7. Risk Assessment & Mitigations

| Risk | Likelihood | Impact | Mitigation |
|---|---|---|---|
| PTY/signal handling differences on Android | Medium | High | Test early on device; use `nix` crate which abstracts Linux syscalls; fallback to raw `libc` if needed |
| Static linking musl on aarch64-android | Low | High | Use `cargo-zigbuild` or Termux's `aarch64-linux-android` toolchain; verify `ldd` shows static |
| `tokio` runtime overhead vs C++ poll loop | Low | Medium | Single-threaded `current_thread` runtime; benchmark startup latency |
| gvproxy BESS socket path length > 108 (sun_path limit) | Low | High | Same check as C++: error early if runtime dir too deep |
| Hardlink→symlink conversion in `setup` | Low | High | Port `fix_hardlinks` exactly; test with Ubuntu base tarball |
| Systemd deb extraction (`dpkg-deb`) | Medium | Medium | Keep external `dpkg-deb` call; verify deps in `doctor` |
| Config migration 1.x → 2.0 | Low | High | Port `config.cpp` logic exactly; test with real v1.x configs |
| Guest patch `@U4T_REBOOT_NR@` substitution | Low | High | Build script does substitution; verify in `guest_files.inc` equivalent |

---

## 8. Open Questions

1. **Async vs sync for external commands**: `run_capture` with spinner is synchronous in C++. In Rust, `tokio::process::Command` is async. Keep spinner on stderr (blocking) or make async? → **Decision**: Use `tokio::process::Command` with async stdout/stderr capture; spinner on separate task writing to stderr.

2. **`forkpty` in async context**: `fork` + async runtime is tricky (only async-signal-safe functions in child). → **Decision**: Do `forkpty` before spawning tokio runtime, or use `tokio::process::Command` with `pty` feature. The C++ code forks *after* setting up pipes for readiness. Port the same pattern: fork, child execs kernel, parent runs supervisor event loop.

3. **Signal handling**: C++ uses global `sig_atomic_t` flags + `poll` loop. Rust `tokio::signal` delivers via stream. → **Decision**: Use `tokio::signal::unix::signal` for SIGCHLD/SIGTERM/SIGINT/SIGHUP/SIGWINCH; set flags in handler, process in event loop.

4. **Binary size**: Static Rust binary with `tokio` + `clap` + `serde` may exceed C++ binary (~2-3 MB). → **Mitigation**: `opt-level = "z"`, `lto = true`, `strip = "symbols"`, `panic = "abort"`, minimize deps (e.g., avoid `regex` if `sanitize_hostname` can use `str::chars`).

5. **Termux-specific paths**: `$PREFIX/etc/resolv.conf` for DNS. → **Decision**: Use `std::env::var("PREFIX")` in `host_dns_servers`.

6. **Guest patch embedding**: `include_str!` vs build script. → **Decision**: Build script generates `OUT_DIR/guest_*.rs` with substituted reboot nr; `include!` in `guest/mod.rs`. Ensures CI can verify freshness.

---

## 9. Implementation Phases

### Phase 1: Foundation (Week 1)
- `Cargo.toml`, `build.rs`, `arch.rs`, `guest/` embedding
- `util.rs` (core helpers, colors, hostname, DNS, SSH port)
- `sha256.rs` (wrap `sha2`)
- `targz.rs` (wrap `flate2` + `tar`)
- Unit tests for above

### Phase 2: Config & Store (Week 2)
- `config.rs` (INI v2, migration, validation, serialization)
- `store.rs` (paths, manifest, setup, doctor, create, kernel_argv, instance lifecycle)
- Integration test: `setup` → `doctor` on device

### Phase 3: Runtime (Week 3)
- `runtime.rs` (Supervisor, PTY, gvproxy, control socket, console attach, exec)
- Signal handling, winsize, boot log streaming
- Integration test: `create` → `run` → `console` → `ssh` → `exec` → `stop`

### Phase 4: CLI & Commands (Week 4)
- `cli.rs` (clap derive, command table, help templates, completion)
- `main.rs` (dispatch, all `cmd_*` functions)
- All subcommands: config, profile, network, storage, archive
- Global flags, dry-run, JSON output

### Phase 5: CI & Polish (Week 5)
- Update `.github/workflows/build.yml`, `release.yml`
- Verify binary runs on Termux (SM-X230, Android 16)
- Binary size optimization
- Documentation updates (README.md unchanged)

---

## 10. File Inventory (C++ → Rust Mapping)

| C++ File | Lines | Rust Module | Est. Lines |
|---|---|---|---|
| `main.cpp` | 1635 | `main.rs` + command fns | ~1200 |
| `runtime.cpp` | 1176 | `runtime.rs` | ~1000 |
| `store.cpp` | 698 | `store.rs` | ~600 |
| `cli.cpp` | 518 | `cli.rs` | ~400 |
| `config.cpp` | 445 | `config.rs` | ~400 |
| `util.cpp` | 505 | `util.rs` | ~400 |
| `sha256.cpp` | 106 | `sha256.rs` | ~50 |
| `targz.cpp` | 194 | `targz.rs` | ~150 |
| `guest_files.inc` | 320 | `guest/` (generated) | ~300 |
| Headers (7) | ~300 | Inline in modules | — |
| `embed-patches.sh` | 34 | `build.rs` | ~50 |
| `build.sh` / `Makefile` | — | `Cargo.toml` | — |
| CI workflows (3) | — | Updated YAML | — |

**Total Rust estimate**: ~4,500 lines (vs ~5,900 C++). Reduction from crate leverage (clap, serde, flate2, tar, sha2).

---

## 11. Deliverables

1. **`RUST-PORT-PLAN.md`** — This document (written to repo root).
2. **Implementation** — Complete Rust source tree per structure in §1.
3. **Updated CI** — `build.yml`, `release.yml` using cargo.
4. **Verification** — Binary passes all integration tests on SM-X230/Termux.
5. **No git push** — Per instructions.

---

## 12. Assumptions to Validate During Implementation

1. Termux's `aarch64-linux-android` target works with `cargo build --target aarch64-linux-android` using system linker (`clang` from NDK or Termux `binutils`).
2. `tokio` + `nix` work correctly on Android 16 (API 34+) aarch64.
3. `forkpty` behavior matches Linux (UML requires PTY for console).
4. `gvproxy` BESS socket path length < 108 bytes (enforced by C++ and Rust).
5. `mke2fs -d` (offline population) works on Termux's e2fsprogs.
6. `dpkg-deb -x` extracts systemd debs correctly on Termux.
7. Guest patches compile to identical strings (reboot nr substitution verified).

---

*End of Plan*

---

## Amendment — implementation decisions

The following decisions supersede §1, §2, §3.9 and §4 above. They were made
during Milestone 1 after verifying the frozen C++ sources, and prioritize
100% behavioral parity plus on-device buildability in Termux.

1. **Crate location.** The Rust crate lives in `rust/` (`rust/Cargo.toml`) and
   produces the `uml4t` binary. The C++ tree in `arm64/` stays frozen and
   untouched as the reference implementation.

2. **No external CLI/async/serialization crates.** `clap`, `tokio`, `serde`,
   `ini`, `toml`, `regex`, `chrono`, `anyhow`, `thiserror`, `nix` and `libc`
   are not used. 100% parity requires replicating the C++ custom CLI parser
   (global flags only before the subcommand, `instance <cmd>` group
   normalization, aliases, suggestion errors, exact help/completion strings,
   exit codes), the exact INI v2 serialization plus legacy 1.x migration and
   JSON string formats, and the C++ synchronous `poll()` supervisor built
   around `forkpty` (async + `fork` is unsafe). `cli.cpp`, `config.cpp` and
   `util.cpp` are therefore hand-ported faithfully. External commands use
   std::process::Command (synchronous, like the C++), and
   `std::os::unix` FFI is used only where unavoidable (for example
   `getifaddrs` in `host_lan_ip`), with `extern "C"` structs declared locally.

3. **Dependencies: std only except gzip inflate.** The sole dependency is
   `flate2` with `default-features = false, features = ["rust_backend"]`.
   `cargo fetch` succeeded on the Termux device, so raw DEFLATE uses
   `flate2::Decompress` (the C++ used miniz's tinfl) while the gzip header and
   CRC32/ISIZE trailer checks are hand-ported. If the fetch had failed, gzip
   would have been implemented through system zlib FFI instead. No other
   crate is added.

4. **Guest embedding without `build.rs`.** `rust/src/guest_files.rs` embeds
   the eight files with `include_str!("../../arm64/patches/guest/<file>")`.
   The single source of truth remains `arm64/patches/guest/*`.
   `@U4T_REBOOT_NR@` is substituted at runtime in `store.rs` exactly like the
   C++ `guest_script()`, never at build time.

5. **Release profile.** `opt-level = 2`, `strip = true`, `lto = "thin"`,
   default `codegen-units`, and no `panic = "abort"` requirement. This keeps
   peak build memory modest on 8-core/6 GB Android hardware.

6. **Stage A: self-contained runtime.** Downloads use a native HTTP(S) client
   (`rust/src/download.rs`: rustls + webpki-roots, chunked transfer decoding,
   redirects) instead of `curl`. Ubuntu base and guest-support extraction, and
   `uml4t export` archives, use the native tar.gz reader/writer in `targz.rs`
   instead of `tar`. `setup` applies the `chmod -R go+rX` pass with a native
   recursive walk, and the SELinux probe uses `access(2)` directly. Remaining external programs: `dpkg-deb` (only for `create --init systemd`) and `$EDITOR` (`config edit`); system `ssh` is used when available but is no longer required, since the built-in client handles both interactive and non-interactive sessions.

## Amendment: post-review changes

- Bounded `fsck` findings: `repair --fsck` caps output at 1000 lines (`… truncated: N more findings`); corrupt directory sizes reported once, not per-block.
- Tar symlink-escape guard: `targz_extract` refuses to traverse or overwrite through pre-existing symlinks; absolute/relative link targets preserved.
- SSH host-key pinning + password prompt + exec timeout: `sshclient.rs` pins keys in per-instance `ssh_known_hosts` (TOFU), prompts `root@127.0.0.1's password:` on TTY (3 attempts), uses `UML4T_SSH_PASSWORD`/`root` non-interactively; non-interactive exec has 5 min inactivity timeout.
- HTTPS-only redirects: `download.rs` refuses any redirect to `http://` (downgrade protection).
- Checked ext4 arithmetic: all block/inode count updates use checked_add/checked_sub; under/overflow aborts instead of wrapping.
- Mode preservation: extracted file modes match `tar -tvzf` (e.g. `/etc/shadow` 0640, `/tmp` 1777, setuid 04755); directory modes applied post-order.
- `--github-ip`/`--github-proxy`: `setup` fetch tiers with env fallbacks (`UML4T_GITHUB_IP`, `UML4T_GITHUB_PROXY`); tier order per flag combination; info line only on non-direct tier.

