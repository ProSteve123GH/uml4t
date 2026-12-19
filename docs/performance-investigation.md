# UML4T performance investigation

Date: 2026-12-18.
Target: UML4T on Termux / Android 16, aarch64, host kernel `6.1.145-android14`.

This document records what was verified about how a UML4T guest executes on the
device, what the baseline benchmark says, what the code audit found, and which
optimizations are worth doing. It deliberately separates **verified facts**
(with evidence) from **hypotheses and estimates**.

Line references were recorded during the investigation. Source files change,
so treat a line number as an anchor, not an exact position.

---

## 1. Mission and scope

Investigate the performance of UML4T guests on this Android/Termux device and
answer:

1. How does a guest actually execute today (userspace mode, address spaces,
   stub, syscall interception)?
2. Is `ptrace` involved, and what is the role of `seccomp`?
3. Is guest SMP real, and how is it implemented?
4. Which launcher and kernel command-line choices matter?
5. Which kernel configuration options plausibly matter, and which can be
   measured on-device?
6. What is the host-vs-guest baseline?
7. Where does the supervisor (Rust) code waste time?
8. Which optimizations are worth doing, in what order?
9. Is an alternative backend (NOMMU, other userspace modes) feasible?

Out of scope: changing the kernel or the runtime backend without approval,
committing code, and any measurement that would require root or a kernel
rebuild. The deliverable is this document; the code changes described in
section 10 are uncommitted.

---

## 2. Verified current architecture and execution model

The kernel source is **not in this checkout**. CI clones the pinned fork
`Raymer8639/linux-um-arm64` at commit
`169b17ff3f66d507cb137b770ceb1fd9f4547a32` (`.github/workflows/runtime-assets.yml`).
Kernel-internal findings therefore come from the investigation's binary and
boot-log evidence, not from kernel source in this repository.

### 2.1 Execution model

- Userspace mode is **SECCOMP**, not `ptrace`: the boot log says
  `Userspace mode: SECCOMP` (`~/.uml4t/instances/umm/console.log:20`), and the
  launcher passes `seccomp=on` unconditionally (`rust/src/store.rs:1104`).
- The stub installs its own **19-instruction seccomp BPF filter** and a
  `SIGSYS` handler (`stub_exe:0x200570-0x200584`), and cooperates with the UML
  kernel through a **shared page**.
- Handoff between stub and kernel uses a **futex plus a bounded busy-poll**.
  `seccomp_spin` defaults to 10 microseconds (kernel data `seccomp_spin_us = 10`;
  boot options `seccomp=<on/auto/off>` and `seccomp_spin=<microseconds>`).
- The kernel branches on a `using_seccomp` flag into `wait_stub_done_seccomp`,
  which contains **no ptrace**.

### 2.2 Address space

- SKAS-style **stub + MMU** (kernel string `mode : skas`; `CONFIG_MMU=y`).
- Host user VA top is **512 GiB**. The stub data area is **48 KiB at the top**
  (16 KiB RX + 32 KiB RW `MAP_FIXED`). Guest `TASK_SIZE` is the host top minus
  **1 GiB** (`console.log:9`).
- **One stub process per guest mm**: `init_new_context` -> `start_userspace`
  does `clone(CLONE_VM|CLONE_PIDFD|CLONE_VFORK|SIGCHLD)` and then `execveat` of
  `stub_exe`.
- Guest pages are host `mmap`s; kernel host-side memory operations are
  `mmap64` / `mprotect` / `munmap` / `madvise`. Stub address-space
  `mmap`/`munmap` requests are submitted through a **stub-syscall queue with
  128 slots**.

### 2.3 What is not in the hot path

`ptrace` remains only in the ptrace fallback mode, its boot probes, and
`os_kill_ptraced_process` teardown. None of that runs during normal SECCOMP
operation, and the `SMP is not supported with ptrace userspace` restriction is
absent from this boot (it applies only to the ptrace path).

---

## 3. ptrace and seccomp findings

These are three different things and must not be conflated:

| Concept | Role in UML4T today | Evidence |
|---|---|---|
| seccomp BPF filter + `SIGSYS` handler | **Syscall-interception mechanism**: the stub traps guest syscalls and hands them to the UML kernel through the shared page | `stub_exe:0x200570-0x200584`; `seccomp=on` at `rust/src/store.rs:1104`; `Userspace mode: SECCOMP` (`console.log:20`) |
| ptrace | **Fallback only**: an alternative userspace mode, its boot probes, and process teardown | Present in the binary, not exercised in this boot |
| SKAS stub + MMU | **Address-space mechanism**: per-guest-mm stub process, host mappings, guest `TASK_SIZE` | `mode : skas`; `CONFIG_MMU=y`; `console.log:9` |

Key points:

- seccomp is **not** an address-space or MMU mechanism. Address spaces come
  from the SKAS stub + MMU design (section 2.2).
- seccomp is **not proposed as a security "optimization"**. It is the mechanism
  by which a guest syscall enters the kernel; the tunable `seccomp_spin` is a
  latency/CPU trade-off, not a hardening change.
- The syscall-heavy benchmark ratios (`syscalls` 2.888x, `fork_exec` 3.853x,
  `pipe_io` 4.589x) include interception cost, but they also mix in CPU speed,
  so they cannot be attributed to seccomp alone.

---

## 4. Launcher and kernel command line

The launcher uses `forkpty` (`rust/src/runtime.rs:777`) and `execv` (`:804`).
The argv is built by `Store::kernel_argv` (`rust/src/store.rs:1100-1190`):

| Argument | Source / condition |
|---|---|
| `mem=` | instance memory |
| `seccomp=on` | always (`rust/src/store.rs:1104`) |
| `ncpus=` | instance CPU count |
| `ubd0=` / `ubd1=` | root disk; second disk only when configured |
| `root=/dev/ubda`, `rw` | root filesystem |
| `init=` | guest init (or `/init`) |
| `stub_exe=` | external SKAS stub (arm64) |
| `uml4t.hostname=` | configured or detected hostname |
| `uml4t.fast_io=1` | optional |
| `vec0:transport=bess,...,depth=128,gro=1` | optional network; `depth=128` is already the maximum virtqueue size, GRO on |
| `uml4t.dns=` | optional, when networking is enabled |
| `panic=-1`, `con=null`, `con0=fd:0,fd:1`, `umid=` | fixed |

Notably:

- There is **no CPU affinity, `nice`, `ionice`, cgroup or `mlock`** set by the
  launcher.
- `backend.io_cache` (default 128 MB) is **never passed** to the kernel.
- Console traffic necessarily goes through the supervisor PTY relay
  (`forkpty` + the master fd).
- The defaults `cpus=1` and `mem=512M` are worth experimenting with.

---

## 5. Guest SMP

- Guest SMP is real: `CONFIG_SMP=y`, `CONFIG_NR_CPUS=16`
  (`arm64/ci/kernel/cfg-smp.txt`).
- With `ncpus=4` the boot log shows `smp: Brought up 1 node, 4 CPUs`
  (`console.log:59-60`) and `RCU restricting CPUs from NR_CPUS=16 to
  nr_cpu_ids=4` (`console.log:42`).
- Each vCPU is a host pthread; IPIs use `pthread_sigqueue`.
- The benchmark guest ran with **4 vCPUs and 781 MiB** usable memory. The host
  has **8 heterogeneous CPUs (4+4)**, and no affinity is applied.
- Multi-vCPU scaling (1/2/4 vCPUs on parallel workloads) has **not** been
  measured yet (section 9, item 11).

---

## 6. Kernel configuration factors

Values are from `arm64/ci/kernel/cfg-smp.txt` (the CI base config). The shipped
kernel embeds its actual config as IKCFG, so the two can differ in detail.

| Setting | Value | Effect | Plausibly measurable? |
|---|---|---|---|
| `CONFIG_HZ` / `NO_HZ_IDLE` / `HIGH_RES_TIMERS` | 100 Hz; idle tick stopped; hrtimers on | 10 ms tick, tickless idle, high-resolution timeouts | **No** - no bench case isolates timer behavior, and it needs a kernel rebuild to change |
| `CONFIG_PREEMPT_VOLUNTARY` | y (`PREEMPT` not set) | Preemption only at explicit points | **No** - throughput effect expected to be small; needs a rebuild and a latency-focused test |
| `CONFIG_CC_OPTIMIZE_FOR_SIZE` | y (`CC_OPTIMIZE_FOR_PERFORMANCE` not set) | `-Os` code generation | **No on-device** - plausible few % across all cases, but requires a CI kernel rebuild |
| `CONFIG_LTO_NONE` | y | No link-time optimization | **No on-device** - same rebuild constraint |
| `CONFIG_FRAME_POINTER` | y | Frame pointer kept in every function | **No on-device** - same rebuild constraint |
| `CONFIG_DEBUG_INFO` | y | Debug info at build time | **No** - build-time only; the shipped ELF has no DWARF |
| `CONFIG_PAGE_SIZE_16KB` | y (host uses 4 KiB pages) | 16 KiB guest pages over 4 KiB host pages | **No on-device** - structural; needs a rebuild and a different benchmark design |
| `CONFIG_SECCOMP` / `SECCOMP_FILTER` | y / y | The syscall-interception path used by the stub | **Yes** - syscall-heavy cases (`syscalls`, `fork_exec`, `pipe_io`) already exercise it |
| `CONFIG_BLK_DEV_UBD` (async) | y; `BLK_DEV_UBD_SYNC` not set | Async UML block device plus the local UBD flush/vectored-IO patches | **Yes** - `disk_write_sync` and `disk_read` cases |
| `CONFIG_HOSTFS` | y, but `host_share` defaults to off | Host directory sharing; unused by default | **No** - not mounted unless host_share is enabled |
| `CONFIG_MEMCG` / `CONFIG_CGROUPS` | y / y | cgroup v2 and memory accounting (Docker support) | **No** - overhead is small and no bench case isolates it |
| `CONFIG_TMPFS` | y | tmpfs support in the guest | **No** - filesystem availability, not a hot path |
| `CONFIG_PROFILING` | not set | No in-guest `perf` | **N/A** - a measurement limitation, not a speed factor |
| Swap | none configured (`SWAP=y` but unused; `ZSWAP`, `COMPACTION`, `KSM` off) | No reclaim to swap, no compaction/KSM | **No** - memory-pressure behavior differs, but changing it is a guest-config experiment |
| `CONFIG_SMP` / `CONFIG_NR_CPUS` | y / 16 | Real multi-vCPU guest | **Yes** - via the 1/2/4 vCPU scaling experiment |

---

## 7. Baseline benchmark

### 7.1 Methodology

The harness is `bench/run.sh` (driver) and `bench/suite.sh` (the suite, shared
verbatim by host and guest):

- 9 shell-only cases, 3 repetitions each, timed with `date +%s%N` around the
  case only (payload generation is untimed); each sample is emitted as
  `CASE <name> <rep> <value_ns>`.
- The same `suite.sh` runs on both sides; its SHA-256 is recorded in every
  result header (`452a320d...` in both files below, so the runs are comparable).
- `compare` computes the median per case, then `ratio = guest/host` and
  `spread = (max - min) / median * 100 %`.
- The whole guest suite is sent as **one** `uml4t exec` (or `GUEST_RUNNER`)
  command; per-case exec would be far too slow.

Cases: `cpu_single`, `cpu_multi` (at most 2 parallel copies), `fork_exec`
(300 x `env true`), `syscalls` (1000 x create/stat/unlink), `pipe_io` (64 MiB
through `cat`), `sha256_cpu` (64 MiB), `disk_write_sync` (16 x 1 MiB with
`fsync`), `disk_read` (16 MiB), `tar_gzip_cpu` (128 x 64 KiB tree).

### 7.2 Results (3 reps, medians)

Files: `bench/results/host-20261218-165521.txt`,
`bench/results/guest-umm-20261218-165727.txt`,
`bench/results/compare-20261218-170216.txt`.

| Case | Host (ms) | Guest (ms) | Ratio | Host spread | Guest spread |
|---|---:|---:|---:|---:|---:|
| `cpu_single` | 1213.647 | 2539.611 | 2.093 | 30.2% | 186.4% |
| `cpu_multi` | 1214.239 | 2439.056 | 2.009 | 29.7% | 248.0% |
| `fork_exec` | 6348.044 | 24456.264 | 3.853 | 38.8% | 3.2% |
| `syscalls` | 13103.871 | 37847.613 | 2.888 | 12.2% | 5.1% |
| `pipe_io` | 72.439 | 332.446 | 4.589 | 64.2% | 27.4% |
| `sha256_cpu` | 89.511 | 310.756 | 3.472 | 14.2% | 29.9% |
| `disk_write_sync` | 263.093 | 1552.198 | 5.900 | 0.5% | 33.8% |
| `disk_read` | 30.259 | 202.511 | 6.693 | 18.4% | 21.9% |
| `tar_gzip_cpu` | 316.422 | 483.604 | 1.528 | 9.5% | 14.1% |

Run context: guest `umm` (Ubuntu 26.04, internal storage) with 4 vCPUs and
781 MiB; host run first, guest run about two minutes later. MemAvailable
stayed at 1.39-1.68 GB; there was no OOM or LMK activity, and
all 27 CASE lines (9 cases x 3 reps) were recorded on both sides.

The `nproc` / `mem_available_kb` header fields in the guest result file are
recorded **on the host** by `bench/run.sh` before the guest command runs; the
guest itself reported `nproc=4`. Do not read the header's `nproc: 8` as a guest
CPU count.

### 7.3 Caveats

- **High spreads**: host up to ~64%, guest up to ~248%. Repetition 3 of
  `cpu_single` / `cpu_multi` was 2.5-3.5x slower than the earlier reps; treat
  those two ratios as noisy.
- **No cache dropping** is possible on Android (no root), so `disk_read` is
  mostly warm page cache - a read-path indicator, not a cold-cache disk test.
- The **CPU cases are bash-bound**: they measure the shell interpreter plus
  syscalls, not raw CPU throughput.
- The **host has 8 cores, the guest 4 vCPUs**; `cpu_multi` limits itself to 2
  parallel copies, but scheduling still differs.
- **Android thermals and background load** can swing numbers by tens of
  percent; the two files were taken at different moments.
- The 16 KiB guest page size vs 4 KiB host pages is part of every number.
- Ratios mix CPU speed, syscall interception, and I/O virtualization; do not
  over-interpret a single case.

---

## 8. Bottleneck analysis

This is a **code audit, ranked by expected impact**. There are no measurements
for these items yet; the guest has `CONFIG_PROFILING` unset, so in-guest `perf`
is unavailable and host-side instrumentation is the only measurement route.

| # | Severity | Finding | Evidence |
|---|---|---|---|
| 1 | HIGH | Exec output accumulator is rescanned from byte 0 on every 8 KiB console chunk - O(n^2) up to the 8 MiB cap | `rust/src/runtime.rs:611-631` (`find_done_marker`), `:1113-1128` |
| 2 | MED | Display pipeline copies each frame 3-4 times with 4+ allocations per frame | `rust/src/vhost_gpu.rs:1459-1475`, `rust/src/display.rs:1064`, `rust/src/presenter.rs:1069-1101`, `:400-409` |
| 3 | MED | Per-pixel bounds-checked conversion loop in `cmd_flush`, running in the guest-synchronous vhost-user backend thread | `rust/src/vhost_gpu.rs:1463-1474` |
| 4 | MED-LOW | Boot-log streaming re-reads the whole `console.log` every 120 ms | `rust/src/runtime.rs:1655` |
| 5 | MED-LOW | Viewer loop does a blocking X round-trip (`flush`) per frame plus an unconditional 5 ms sleep | `rust/src/display.rs:1072`, `:1086` |
| 6 | LOW | Console input is written one byte per `write` syscall | `rust/src/runtime.rs:1267`, `:1315`, `:1510`, `:2058` |
| 7 | LOW | `Vec`-drain-as-queue with per-message allocation in the X11 reader | `rust/src/presenter.rs:821-832` |
| 8 | LOW | Unbounded pending input backlog | `rust/src/input.rs:288` |
| 9 | LOW | Per-iteration `Vec` allocations in poll loops | `rust/src/runtime.rs:1415-1416`, `rust/src/vhost_gpu.rs:1787-1792`, `rust/src/input.rs:563-575` |
| 10 | LOW | `write_all` can block the supervisor up to 1 s on a stuck client | `rust/src/runtime.rs:256-264` |
| 11 | NIT | `Damage::merge` is O(n^2) with per-pass allocation; demo CLI only | `rust/src/presenter.rs:173-192` |

**Checked clean:** no busy waits anywhere (all poll/sleep based), no unbounded
console/GPU queue, the PTY read path allocates nothing per chunk, gvproxy
startup/shutdown polling is bounded, the X11 proxy and vk RPC loop are not hot,
and `MemoryTable` accesses are borrowed slices.

Kernel command line observations (section 4): the `vec0` virtqueue depth is
already the maximum (128) with GRO on; console traffic necessarily goes through
the supervisor PTY relay; the `cpus=1` / `mem=512M` defaults are worth
experimenting with; there is no affinity code.

---

## 9. Optimization ranking and trade-offs

Benefit and risk are qualitative estimates. Effort is filled only where the
source material constrains it ("Not estimated" means no estimate was made, not
that it is large).

| # | Optimization | Expected benefit | Risk | Effort | Status |
|---|---|---|---|---|---|
| 1 | Incremental exec done-marker scan | High for large `exec` output | Low | Small surface (`runtime.rs` only) | **Done (tested)** |
| 2 | Boot-log tail read | Medium-low | Low | Small surface (`runtime.rs` only) | **Done (tested)** |
| 3 | Display 32-bpp fast path (skip the RGBA->BGRA->u32->bytes chain) | Medium | Low-medium | Not estimated | Proposed |
| 4 | Row-wise `cmd_flush` conversion, hoisting the format match | Medium | Low | Not estimated | Proposed |
| 5 | Viewer loop: flush only when idle, skip the sleep after work | Medium-low | Low | Not estimated | Proposed |
| 6 | Batch console writes around control bytes | Low | Low | Not estimated | Proposed |
| 7 | CPU-affinity pinning to the big cluster | Unknown - needs measurement | Low (config/experiment) | Low (config experiment) | Experiment: promising (40-55% on syscall/IO-heavy cases), unproven - needs 3-rep alternating confirmation |
| 8 | `seccomp_spin` tuning (0 vs 10 vs 100 us) | Unknown - needs measurement | Low (boot parameter `backend.kernel_args`) | Low (boot parameter) | Proposed |
| 9 | Guest kernel config: `CC_OPTIMIZE_FOR_PERFORMANCE`, `HZ`, `FRAME_POINTER` | Plausible few % | Not estimated (needs approval) | CI kernel rebuild; cannot be measured on-device | Needs approval |
| 10 | `io_cache` wiring | No current effect (reserved field) | - | - | Do not do until designed |
| 11 | Multi-vCPU scaling (1/2/4) on parallel workloads | Unknown | Low | Not estimated | Proposed |

---

## 10. Implemented changes

Two low-risk fixes were implemented in `rust/src/runtime.rs` only. They are
**uncommitted** (this investigation made no commits).

### 10.1 Incremental exec done-marker scan

- `Client` gained `scanned: usize` (`:530`, initialized `:541`, reset `:1242`).
- `DONE_SCAN_OVERLAP = 25` bytes (prefix + 10 pid digits + 2) at `:640-645`.
- `scan_done_marker` (`:654-661`) searches only `acc[scanned..]` and advances
  the cursor, keeping the overlap so a marker split across chunks is still
  found.
- `read_master` uses it (`:1145`). The 8 MiB cap, writes and closes are
  unchanged, and first-valid-marker semantics are identical to a full rescan.

### 10.2 Boot-log tail reads

- `boot_markers` (`:1666-1670`) and `read_log_since` (`:1688-1715`): reopen the
  log, stat it, reset the offset on truncation, seek and read only the tail.
- `stream_boot_log` uses it (`:1719-1749`), so each 120 ms tick reads only new
  bytes instead of the whole file.

### 10.3 Tests

Five new tests: `done_marker_split_across_chunks`,
`incremental_done_scan_matches_full_scan`,
`exec_scan_large_buffer_stays_incremental` (asserts examined bytes <=
buffer + 128 * overlap), `read_log_since_reads_tail_and_handles_truncation`,
`stream_boot_log_resets_offset_after_truncation`.

Last recorded run:

```
cargo test --bin uml4t runtime   # 27 passed, 0 failed
cargo test                      # 293 passed, 0 failed, 3 ignored
```

No new warnings.

### 10.4 Code-review verdict

**APPROVE WITH NITS** - no blockers; no behavior change for real inputs.

Independently verified by review:

- `DONE_SCAN_OVERLAP = 25` bytes is exactly sufficient (worst-case incomplete
  marker = 13-byte prefix + 10 pid digits + one trailing underscore = 24
  bytes).
- `scanned` is reset only when a client enters Exec mode and never outlives
  its append-only buffer (clients are dropped on close).
- The 8 MiB cap check still precedes its branch, and writes/closes are
  byte-identical to HEAD.
- The boot offset advances by bytes actually consumed, resets only when the
  file shrank, and a missing file leaves it untouched.
- Ready-before-panic ordering is preserved.

Accepted nits (documented, not fixed in this change set):

1. `boot_scan` is now test-only and not gated, so a `dead_code` warning may
   appear in a plain build (cosmetic; could be `#[cfg(test)]`).
2. `read_log_since` doc wording: a detected truncation resets the offset to 0
   even if the following seek/read fails; open/metadata errors leave the
   offset untouched.
3. The `scan_done_marker` equivalence wording is exact for pids up to 12
   digits (all real shell pids); adversarial text with 13+ digit runs or
   self-overlapping prefixes could differ from a full rescan, but a real
   marker can never be missed.
4. Rotation is detected by size only (a rename-replace with a new file >=
   offset would skip its beginning) - same as the previous whole-file
   behavior, no regression.
5. A marker split across two 120 ms boot-log ticks is still missed -
   pre-existing behavior, unchanged.

Suggested future tests: pin the overlap boundary with a 10-digit pid appended
one byte at a time (assert incremental == full scan at every step), and an
explicit test for the cross-tick limitation if it is accepted.

### 10.5 Affinity A/B experiment

Setup: full benchmark suite, 1 rep per leg, new binary, same `umm` guest
(4 vCPU, 781 MiB), one guest at a time, MemAvailable 1.56-1.62 GB throughout,
no guest kills.

Legs: A1 unpinned; B pinned with `taskset -c 4-7`; A2 unpinned control (to
separate affinity from order/warm-cache noise). `taskset` was verified on
every thread of the tree (supervisor, gvproxy, `linux-bionic` kernel: all
4-7).

Files: `bench/results/guest-umm-20261218-171655.txt` (A1 unpinned),
`bench/results/guest-umm-20261218-172053.txt` (B pinned),
`bench/results/guest-umm-20261218-172335.txt` (A2 control); the 3-rep baseline
is `bench/results/guest-umm-20261218-165727.txt`.

Pinned/unpinned ratio (A1 vs B; < 1 = pinning faster):

| Case | Ratio | Delta |
|---|---:|---:|
| `cpu_single` | 0.833 | -16.7% |
| `cpu_multi` | 1.127 | +12.7% |
| `fork_exec` | 0.549 | -45.1% |
| `syscalls` | 0.481 | -51.9% |
| `pipe_io` | 0.527 | -47.3% |
| `sha256_cpu` | 0.643 | -35.7% |
| `disk_write_sync` | 0.568 | -43.2% |
| `disk_read` | 0.614 | -38.6% |
| `tar_gzip_cpu` | 0.886 | -11.4% |

Noise check: the two identical unpinned runs (A1 vs A2) differed by up to
+87% on short CPU cases, so those are noise-bound. The stable syscall/IO-heavy
cases (`fork_exec` ~23-25 s, `syscalls` ~39-42 s unpinned) dropped ~41-58%
when pinned, and the pinned run beat both unpinned runs on every case except
`cpu_multi` vs A1.

Verdict: **PROMISING, NOT PROVEN**. Do not change the default; confirm with a
3-rep alternating-order (A/B/A/B) run before acting. No product code was
changed based on this experiment.

---

## 11. Alternative-backend feasibility

- This kernel supports **MMU + SKAS only**. The userspace modes available are
  **SECCOMP** and **ptrace**; there is **no NOMMU code in the shipped binary**.
- A **NOMMU** build (if the pinned fork supports it - **unverified**, the kernel
  source is not in this checkout) would lose per-process address spaces and
  page protection. That is a compatibility and security downgrade, not a
  performance shortcut.
- Conclusion: the current backend must remain the compatibility fallback. **No
  alternative backend is justified without further work.**

---

## 12. Android constraints

- **No root**: no cache dropping, no cgroup reads, no control over the rest of
  the system.
- **LMK / OOM**: Android's low-memory killer can kill processes under memory
  pressure; the device has ~5.5 GiB RAM shared with everything else. The
  benchmark run stayed clear of OOM/LMK, but that is not guaranteed.
- **seccomp filters are installable** by apps (verified), which is what the
  stub's filter relies on.
- **memfd exec is refused** by Android, so the kernel cannot exec the stub from
  a memfd; `stub_exe=` is required (`rust/src/store.rs:1141`).
- **`PROT_EXEC` mmap works**, and the **stub cycle counter works**.
- **Host page size is 4 KiB** while the guest uses 16 KiB pages.
- **8 heterogeneous CPUs (4+4)**, no affinity applied; thermal throttling and
  background load add variance.
- **tempdir is not tmpfs**; core dumps are disabled.

---

## 13. Open questions and recommended next steps

1. **Affinity A/B** - does pinning to the big cluster help? First experiment:
   promising (40-55% on syscall/IO-heavy cases, 1 rep per leg) but unproven
   because of noise; needs a 3-rep alternating-order (A/B/A/B) confirmation
   before any default change.
2. **`seccomp_spin`** - is 0, 10 or 100 microseconds best? Unknown; cheap to
   test via `backend.kernel_args`.
3. **vCPU scaling** - how do the parallel cases scale at 1/2/4 vCPUs? Unknown.
4. **`mem` / `cpus` defaults** - 512M and 1 vCPU are worth experimenting with.
5. **Display pipeline** - which of the three copy stages dominates? Needs
   host-side instrumentation (no in-guest `perf`).
6. **Kernel config wins** (`CC_OPTIMIZE_FOR_PERFORMANCE`, `HZ`,
   `FRAME_POINTER`) - plausible few %, but they require a CI kernel rebuild and
   approval, and cannot be measured on-device.
7. **`io_cache`** - reserved field with no current effect; needs a design
   before wiring.
8. **Benchmark noise** - more reps and alternating host/guest runs are needed
   before trusting the `cpu_single` / `cpu_multi` ratios.

Recommended order: finish the affinity A/B, then the `seccomp_spin` sweep,
then vCPU scaling, then the display fast path. Defer kernel-config changes
until a rebuild is approved.

---

## 14. Reproduction appendix

### 14.1 Benchmark harness

```
cd /data/data/com.termux/files/home/uml4t
termux-wake-lock

# host run
bench/run.sh host 3

# guest run - "umm" must already be running; the harness never boots it
GUEST_RUNNER='ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -p 2222 root@127.0.0.1' \
  bench/run.sh guest umm 3

# compare (recorded output: bench/results/compare-20261218-170216.txt)
bench/run.sh compare bench/results/host-20261218-165521.txt \
                    bench/results/guest-umm-20261218-165727.txt
```

The `GUEST_RUNNER` above is the runner recorded in the guest result header.
Without it, `bench/run.sh guest umm 3` uses `uml4t exec umm`.

### 14.2 Kernel-argument experiments

`seccomp_spin` is a boot parameter (`backend.kernel_args`):

```
uml4t config set umm backend.kernel_args "seccomp_spin=0"   # or =100
uml4t restart umm
```

Save the current value first and restore it afterwards - `kernel_args` is
configuration, not a per-run flag. Measure with the same bench commands and
compare medians; do not compare single reps.

For CPU scaling, run the suite against instances created with `--cpus N`
(passed as `ncpus=`, `rust/src/store.rs:1105`) and with different `--mem`
values, then rerun the suite.

### 14.3 Evidence files used by this document

- `bench/README.md`, `bench/run.sh`, `bench/suite.sh`
- `bench/results/host-20261218-165521.txt`
- `bench/results/guest-umm-20261218-165727.txt`
- `bench/results/compare-20261218-170216.txt`
- `arm64/ci/kernel/cfg-smp.txt`
- `.github/workflows/runtime-assets.yml`
- `rust/src/store.rs` (`kernel_argv`), `rust/src/runtime.rs` (cited sections)
- Boot log: `~/.uml4t/instances/umm/console.log` (investigation evidence; not
  part of the repository)

### 14.4 Known measurement gaps

- No in-guest profiler (`CONFIG_PROFILING` not set).
- No cold-cache disk test (no root, no `drop_caches`).
- Affinity A/B: only a 1-rep-per-leg result so far; a 3-rep alternating
  confirmation is still missing.
- No `seccomp_spin` sweep yet.
- No 1/2/4 vCPU scaling data yet.
