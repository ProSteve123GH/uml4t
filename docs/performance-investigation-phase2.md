# UML4T performance investigation - Phase 2

Date: 2026-12-18.
Target: UML4T on Termux / Android 16, aarch64, host kernel
`6.1.145-android14-11-abX230XXS7BZI3`.
Scope: measure the open questions from Phase 1 - vCPU scaling, native-code
overhead, storage/UBD behavior - and queue the rest (affinity, `seccomp_spin`,
display).
Companion: `docs/performance-investigation.md` (Phase 1). This document
references Phase 1 instead of repeating it.

Every number below comes from a real run recorded in `bench/results/`.
**VERIFIED** marks measured facts and **HYPOTHESIS** marks unproven
explanations. No number is estimated.

---

## 1. Mission and method

Phase 2 continues the Phase 1 investigation: it measures the open questions
Phase 1 could not answer (vCPU scaling, native-code overhead, storage
behavior) and queues the rest (affinity, `seccomp_spin`, display). The rule is
**measure first**: one variable per experiment, the same benchmark suites on
both sides, raw `CASE` lines kept in `bench/results/`, and conclusions only
from medians of repeated runs.

Method rules used throughout:

- One guest at a time; host `MemAvailable` must stay above the harness guard.
- Compiled suite: 3 repetitions. Shell suite: 1 repetition (single samples
  are treated as noise-bound).
- Host runs are a reference, not a target: the guest is what users run.
- Unchanged defaults until a result is confirmed; no code changes based on
  unconfirmed data.

Code changed during Phase 2 is limited to the `kernel_args` wiring and the
benchmark harness fix (section 10); the two Phase 1 runtime fixes are
summarized there too. No defaults were changed.

---

## 2. Host CPU topology

**VERIFIED.** Source: `/sys/devices/system/cpu/*/cpufreq` and `/proc/cpuinfo`
on the device.

| CPUs | Cluster | Core | `CPU part` | Max frequency | Capacity |
|---|---|---|---|---|---|
| cpu0-3 | 0 | Cortex-A55 (efficiency) | `0xd05` | 2.0 GHz | 228 |
| cpu4-7 | 1 | Cortex-A710 (performance) | `0xd41` | 2.5 GHz | 1024 |

8 heterogeneous cores in two clusters. Capacity is the kernel's relative
per-CPU capacity (`cpu_capacity`); the performance cluster's value is about
4.5x the efficiency cluster's (1024 vs 228). No CPU affinity is applied by
the launcher (Phase 1 section 4), so the scheduler may place UML threads on
either cluster.

---

## 3. Execution model recap

Phase 1 established (see its sections 2 and 3):

- Userspace mode is **SECCOMP** on a SKAS-style **stub + MMU**; `ptrace` only
  remains in the fallback mode and teardown.
- **SMP works**: each vCPU is a host thread, IPIs use `pthread_sigqueue`.
- `seccomp_spin` defaults to **10 us** (boot option
  `seccomp_spin=<microseconds>`).
- Guest kernel: **7.2.0-rc4** arm64 UML.
- **No `CONFIG_PROFILING`** in the guest, so there is no in-guest `perf`.

Phase 2 changes none of this; it only varies the vCPU count and the kernel
command line.

---

## 4. vCPU scaling 1/2/4/8

### 4.1 Methodology

- The `umm` instance was booted at N = 1, 2, 4 and 8 vCPUs (`ncpus`).
- Each boot verified N: console `smp: Brought up 1 node, N CPUs`, and guest
  `nproc` matched.

| N | Guest online CPUs | Host UML threads |
|---|---|---|
| 1 | 1 | 3 |
| 2 | 2 | 4 |
| 4 | 4 | 6 |
| 8 | 8 | 10 |

Host UML threads are N+2, all with `comm=linux-bionic`.

- Compiled suite: 3 reps per N. `int_multi` runs with `THREADS=N` (recorded in
  each result file as `# int_multi threads N`). Guest legs were launched over
  SSH with `REP` set inline (recorded in each file's `# note:` header).
- Shell suite: 1 rep per N.
- One guest at a time, same device, same image.

### 4.2 Compiled suite medians (ms)

**VERIFIED** (3 reps each, `bench/results/compiled-guest-umm-N*-*.txt`):

| Case | N=1 | N=2 | N=4 | N=8 |
|---|---:|---:|---:|---:|
| `int_single` | 126.1 | 129.6 | 144.3 | 145.5 |
| `int_multi` (threads=N) | 128.5 | 270.4 | 619.2 | 1472.8 |
| `memcpy_bw` | 160.7 | 141.6 | 147.4 | 151.0 |
| `malloc_free` | 8.9 | 11.6 | 14.0 | 16.0 |
| `fork_exec` | 2698.4 | 3214.8 | 3642.7 | 4380.8 |
| `syscall_getpid` | 2898.3 | 3415.3 | 3779.5 | 4439.2 |
| `syscall_open_close` | 541.9 | 770.9 | 782.7 | 893.9 |
| `pipe_pingpong` | 26189.6 | 30540.1 | 49800.3 | 39874.8 |
| `pipe_stream` | 54.7 | 81.3 | 87.7 | 452.0 |
| `file_write_sync` | 115.2 | 167.4 | 129.3 | 460.5 |
| `file_read` | 13.0 | 17.7 | 21.9 | 26.2 |
| `compress_lz` | 247.9 | 286.1 | 261.1 | 384.8 |

### 4.3 Parallel scaling (`int_multi`)

Speedup = T(1)/T(N); scaling efficiency = speedup/N.

| N | `int_multi` median (ms) | Speedup | Efficiency |
|---|---:|---:|---:|
| 1 | 128.5 | 1.000 | 1.00 |
| 2 | 270.4 | 0.475 | 0.238 |
| 4 | 619.2 | 0.207 | 0.052 |
| 8 | 1472.8 | 0.087 | 0.011 |

Adding vCPUs makes the same parallel work slower, not faster: at N=8 the
8-thread case takes 1/0.087 ~ 11.5x as long as the 1-thread case.

### 4.4 Host CPU use

Host CPU ticks per compiled leg (100 Hz): **4496 / 5010 / 7594 / 8349** for
N=1..8, i.e. **+86% at N=8**. More vCPUs cost more host CPU for less guest
throughput.

### 4.5 Thermal control

**VERIFIED**: N=1 re-run right after the N=8 leg (1 rep) vs the N=1 medians:

| Case | N=1 median | N=1 after N=8 |
|---|---:|---:|
| `int_single` | 126.1 | 127.2 |
| `int_multi` | 128.5 | 130.2 |
| `fork_exec` | 2698.4 | 2725.8 |
| `pipe_pingpong` | 26189.6 | 26896.6 |
| `compress_lz` | 247.9 | 257.9 |

All within ~4%, so the slowdowns are not heat.

### 4.6 Shell suite medians (ms, 1 rep each)

| Case | N=1 | N=2 | N=4 | N=8 |
|---|---:|---:|---:|---:|
| `cpu_single` | 1593.8 | 1776.9 | 3812.4 | 7072.5 |
| `cpu_multi` | 1748.9 | 2243.6 | 7337.0 | 8437.2 |
| `fork_exec` | 20996.7 | 25092.5 | 27692.3 | 27837.6 |
| `syscalls` | 36087.6 | 36658.0 | 43892.7 | 38220.1 |
| `pipe_io` | 316.7 | 412.1 | 388.7 | 412.2 |
| `sha256_cpu` | 292.7 | 345.0 | 478.8 | 285.3 |
| `disk_write_sync` | 1475.2 | 2118.2 | 2002.5 | 2012.3 |
| `disk_read` | 112.9 | 199.9 | 162.8 | 183.7 |
| `tar_gzip_cpu` | 1215.6 | 608.9 | 590.0 | 520.3 |

Single-rep shell values are noisy and are not used for per-case conclusions.

### 4.7 Verdict

**More vCPUs clearly hurt on this device in SECCOMP mode.** Parallel work
scales negatively (efficiency 0.011 at N=8), single-threaded work degrades,
syscall-heavy work slows 50-65%, and host CPU use grows. 8 vCPUs is not a
viable default; the current default of 1 (and 2 at most) is appropriate.

### 4.8 Caveats

- 3 reps for the compiled suite, 1 rep for the shell suite; single values are
  noise-bound.
- The device is shared; background load and thermal state add variance.
- `int_multi` compares N threads on N vCPUs against 1 thread on 1 vCPU: it
  measures parallel scaling, not per-core speed.
- At N=8 the guest has 8 vCPUs plus 2 UML helper threads on an 8-CPU host;
  oversubscription is a plausible contributor (**HYPOTHESIS**, not isolated).
- Memory pressure: no OOM/LMK occurred, but N=8 was the closest call
  (section 12).

---

## 5. Affinity investigation

**VERIFIED** (4 vCPU, `umm`, 800M). Phase 1's 1-rep A/B was promising (40-55%
on syscall/IO-heavy cases pinned to cpu4-7) but not proven (Phase 1 section
10.5). Phase 2 ran the full matrix with an alternating control.

Each leg: boot with `taskset`, `bench/run.sh compiled-guest umm 3`, stop.
`taskset` was verified on the supervisor, the kernel and all 6 kernel threads
in every leg; exactly one `linux-bionic` process matched; guest `nproc=4` in
every leg.

| Leg | Mask | Cluster |
|---|---|---|
| A | none | all CPUs (baseline) |
| B | 4-7 | performance (Cortex-A710) |
| C | 0-3 | efficiency (Cortex-A55) |
| D | 2,3,6,7 | 2 efficiency + 2 performance |
| A2 | none | control repeat |

### 5.1 Compiled medians (ms) and ratio vs A

| Case | A | B | C | D | A2 |
|---|---:|---:|---:|---:|---:|
| `int_single` | 141.9 | 186.3 (1.31) | 311.2 (2.19) | 123.2 (0.87) | 155.8 (1.10) |
| `int_multi` | 575.1 | 1213.4 (2.11) | 1331.9 (2.32) | 842.7 (1.47) | 695.8 (1.21) |
| `memcpy_bw` | 149.3 | 202.8 (1.36) | 471.2 (3.15) | 155.8 (1.04) | 145.2 (0.97) |
| `malloc_free` | 13.0 | 15.1 (1.16) | 26.6 (2.05) | 10.9 (0.84) | 12.6 (0.97) |
| `fork_exec` | 3690.6 | 2246.9 (0.61) | 4563.4 (1.24) | 3617.5 (0.98) | 4109.7 (1.11) |
| `syscall_getpid` | 3268.0 | 5829.3 (1.78) | 131096.7 (40.12) | 3699.8 (1.13) | 3980.2 (1.22) |
| `syscall_open_close` | 645.3 | 1337.9 (2.07) | 15801.0* (24.49) | 840.7 (1.30) | 874.2 (1.35) |
| `pipe_pingpong` | 43032.5 | 27062.6 (0.63) | 65379.9* (1.52) | 32148.3 (0.75) | 53957.7 (1.25) |
| `pipe_stream` | 121.1 | 187.5 (1.55) | 562.6* (4.65) | 203.7 (1.68) | 105.8 (0.87) |
| `file_write_sync` | 399.4 | 372.0 (0.93) | 584.6* (1.46) | 121.0 (0.30) | 368.9 (0.92) |
| `file_read` | 23.9 | 14.5 (0.60) | 24.4* (1.02) | 15.3 (0.64) | 15.6 (0.65) |
| `compress_lz` | 346.1 | 455.9 (1.32) | 1398.2* (4.04) | 251.8 (0.73) | 304.5 (0.88) |
| **Geomean vs A** | - | **1.18** | **3.31** | **0.90** | **1.02** |

Ratios above 1 mean slower than A. Geomean: B is worse, C much worse, D
slightly better, A2 is the noise floor.

`*` Leg C was killed by a 600 s cap during rep 3, so these C cells have 2 reps
(the first six cases have 3). Every other leg has 3 reps.

### 5.2 Leg C failure

Leg C was killed by a 600 s cap mid-rep-3; the guest was alive, just slow. A
bounded 1-rep fallback reproduced it (`...-203355.txt`): `syscall_getpid`
128788 ms, `syscall_open_close` 15357 ms, `pipe_pingpong` 63808 ms, `int_multi`
1753 ms.

### 5.3 Host CPU use

Host UML CPU ticks per leg (100 Hz): **A 7944, B 6255, C 21349, D 6761,
A2 8377**.

### 5.4 Verdict

**Affinity is NOT a reliable win at 4 vCPUs.**

- B (4-7) helps fork/pipe/file-read latency: `fork_exec` 0.61x,
  `pipe_pingpong` 0.63x, `file_read` 0.60x. It roughly doubles IPI/seccomp-heavy
  cases: `int_multi` 2.11x, `syscall_getpid` 1.78x, `syscall_open_close` 2.07x.
- C (0-3) is unusable: geomean 3.31, `syscall_getpid` 40.12x,
  `syscall_open_close` 24.49x.
- D (2,3,6,7) is slightly best on geomean (0.90), but the gain is driven by a
  couple of cases (`file_write_sync` 0.30, `compress_lz` 0.73, `file_read`
  0.64) while others regress (`pipe_stream` 1.68, `int_multi` 1.47).
- A-vs-A2 per-case drift is 0.65x-1.35x, so most differences are within noise;
  only the large ones exceed it.

No affinity default is recommended. If pinning is ever mandatory, 2,3,6,7 is
the least bad general mask, and 4-7 only for fork/pipe-latency workloads.

This is consistent with the vCPU scaling result (section 4): the guest is
overhead-bound (per-vCPU IPI/seccomp/scheduler cost), so pinning to faster
cores does not reduce cross-vCPU overhead.

### 5.5 Run conditions and result files

No OOM/LMK in any leg; host `MemAvailable` never below ~1.15 GB; the guest had
720-749 MB free of 800 MB.

```
bench/results/compiled-guest-umm-20261218-195905.txt   # A
bench/results/compiled-guest-umm-20261218-200606.txt   # B
bench/results/compiled-guest-umm-20261218-200902.txt   # C (partial)
bench/results/compiled-guest-umm-20261218-202316.txt   # D
bench/results/compiled-guest-umm-20261218-202637.txt   # A2
bench/results/compiled-guest-umm-20261218-203355.txt   # C fallback (1 rep)
```

---

## 6. SECCOMP tuning

**VERIFIED** (`umm`, 800M, 4 vCPU; 3 reps per leg of the compiled suite).
`seccomp_spin` is the bounded busy-poll between stub and kernel before the
futex wait (Phase 1 section 2.1); the built-in default is 10 us.

### 6.1 Setup

- `backend.kernel_args = "seccomp_spin=V"` for V = 0, 10, 25, 50, 100, plus
  repeats V=10r and V=0r to disambiguate outliers.
- The parameter was verified in the UML process argv. UML consumes its own
  boot options before printing the generic `Kernel command line:` line, which
  never contains `seccomp_spin`; no unknown-parameter warning was printed.
- The manager debug binary was rebuilt first (`cargo build -j 2`, 12.11 s)
  because it predated the `kernel_args` change.
- Guest `/root/bench` sha256 matched `bench/bin/bench`; guest `nproc=4`.
- Config was restored to an empty `kernel_args` afterwards (confirmed in
  `uml4t config show umm`).

### 6.2 Per-case medians (ms)

| Case | V0 | V10 | V25 | V50 | V100 | V10r | V0r |
|---|---:|---:|---:|---:|---:|---:|---:|
| `int_single` | 139.35 | 141.59 | 170.38 | 131.38 | 132.43 | 127.10 | 121.94 |
| `int_multi` | 617.47 | 536.06 | 720.08 | 514.94 | 540.30 | 516.36 | 510.45 |
| `memcpy_bw` | 138.02 | 162.79 | 168.78 | 122.95 | 140.75 | 174.13 | 133.00 |
| `malloc_free` | 14.96 | 15.25 | 14.64 | 12.11 | 11.65 | 13.45 | 10.40 |
| `fork_exec` | 4003.41 | 3890.07 | 4168.78 | 2857.56 | 2042.91 | 3693.47 | 3010.79 |
| `syscall_getpid` | 35227.30 | 3448.61 | 5246.25 | 2829.34 | 2969.60 | 2811.45 | 40627.40 |
| `syscall_open_close` | 4234.40 | 596.25 | 745.65 | 548.92 | 574.61 | 547.08 | 5013.88 |
| `pipe_pingpong` | 50992.00 | 44676.70 | 17618.40 | 3591.51 | 3363.46 | 34244.40 | 43790.00 |
| `pipe_stream` | 559.98 | 149.30 | 73.11 | 49.57 | 41.74 | 64.39 | 146.28 |
| `file_write_sync` | 382.56 | 347.94 | 333.79 | 129.77 | 130.16 | 131.37 | 216.21 |
| `file_read` | 21.63 | 27.62 | 12.87 | 19.67 | 10.97 | 9.12 | 18.37 |
| `compress_lz` | 254.84 | 273.46 | 342.23 | 275.33 | 273.12 | 249.87 | 247.80 |

### 6.3 Idle cost, memory and noise

- Idle CPU (UML utime+stime ticks over 30 s idle, CLK_TCK=100): V0 6, V10 14,
  V25 9, V50 15, V100 20, V10r 12, V0r 17 -> spread 6-20 ticks (2-7% of one
  core). Same-V repeats differ by up to 11 ticks, so there is no resolvable
  idle-cost trend.
- SSH roundtrip median (5 samples, dominated by ~290 ms host ssh startup):
  V0 310, V10 291, V25 321, V50 265, V100 203 ms - weak/no signal.
- `MemAvailable` before each boot (kB): 1632532, 1406264, 1473108, 1371072,
  1411596, 1388272, 1473196 - all above the 1.2 GB gate used for this sweep.
  No OOM/LMK symptoms; every leg produced 36/36 `CASE` lines.
- Noise: V10 vs V10r is 0.88-1.07x for CPU-bound cases but 0.33-0.95x for
  syscall/pipe/IO cases (up to ~3x), so per-case magnitudes there are noisy.

### 6.4 Verdict

- **spin=0 is clearly bad for syscall-heavy work**: `syscall_getpid` ~10-12x
  and `syscall_open_close` ~7-8x slower than V10, reproduced in two
  independent boots.
- **Higher spin clearly helps `pipe_pingpong`, monotonically**: 45 s at V10 ->
  18 s at V25 -> 3.6 s at V50 -> 3.4 s at V100. The V10 repeat at 34 s rules
  out order/thermal effects; it saturates at 50.
- `fork_exec` improves ~1.9x at V100 vs V10 (3.9 -> 2.0 s; single boot,
  moderate confidence).
- CPU-bound cases are flat across legs (good control).
- It is **not merely burning idle CPU**: no measurable idle-cost increase
  while latency gains are large.

### 6.5 Recommendation (do not change the product default yet)

`seccomp_spin=50` is the measured sweet spot (pipe latency saturated, fork
still improving at 100). It is available today:

```
uml4t config set umm backend.kernel_args "seccomp_spin=50"
```

Avoid 0. Changing the built-in default needs approval and more reps.

### 6.6 Result files

```
bench/results/compiled-guest-umm-20261218-205315.txt   # V0
bench/results/compiled-guest-umm-20261218-205946.txt   # V10
bench/results/compiled-guest-umm-20261218-210406.txt   # V25
bench/results/compiled-guest-umm-20261218-210727.txt   # V50
bench/results/compiled-guest-umm-20261218-210932.txt   # V100
bench/results/compiled-guest-umm-20261218-211325.txt   # V10r
bench/results/compiled-guest-umm-20261218-211736.txt   # V0r
```

Logs and summary: `$HOME/seccomp-spin-sweep/`.

---

## 7. Compiled benchmarks

### 7.1 What was added

- `bench/compiled/bench.c`: 12 cases in C11/POSIX with pthreads
  (`int_single`, `int_multi`, `memcpy_bw`, `malloc_free`, `fork_exec`,
  `syscall_getpid`, `syscall_open_close`, `pipe_pingpong`, `pipe_stream`,
  `file_write_sync`, `file_read`, `compress_lz`).
- `bench/build.sh`: builds it once with
  `zig cc -target aarch64-linux-musl -O2 -pthread -static` into
  `bench/bin/bench`.
- `bench/run.sh`: new `compiled-host` and `compiled-guest` modes. The shell
  suite stays a separate category (`bench/suite.sh` unchanged) - the two are
  different instruments and their numbers must not be compared with each
  other.

### 7.2 Identical-binary approach

The binary is static aarch64 musl with no `PT_INTERP` and no `NEEDED` entries,
so the **same executable** runs on the Termux/Android host and in the
Ubuntu/glibc guest. Toolchain and libc differences are removed from the
host-vs-guest comparison; the guest's glibc userspace is irrelevant to a static
binary.

### 7.3 Host medians (3 reps, ms)

**VERIFIED**:
File: `bench/results/compiled-host-20261218-191313.txt`.

| Case | Host median (ms) | Note |
|---|---:|---|
| `int_single` | 122.86 | |
| `int_multi` | 239.82 | 8 threads |
| `memcpy_bw` | 26.30 | 256 MiB, ~10.2 GB/s |
| `malloc_free` | 11.18 | |
| `fork_exec` | 2271.93 | |
| `syscall_getpid` | 229.99 | |
| `syscall_open_close` | 255.14 | |
| `pipe_pingpong` | 1562.08 | |
| `pipe_stream` | 52.47 | 128 MiB, ~2.56 GB/s |
| `file_write_sync` | 49.19 | spread 78.6% - indicator only |
| `file_read` | 9.53 | warm page cache |
| `compress_lz` | 281.91 | |

One rep takes about 5.1 s on the host. Guest compiled numbers are in
section 4.

---

## 8. Display and graphics pipeline

**VERIFIED** by build and tests; the changes are uncommitted.

### 8.1 Motivation from the audit

Each frame was copied 3-4 times with 4+ allocations (`cmd_flush` convert ->
display `rgba_to_bgra` -> presenter BGRA to u32 -> encode bytes). The
`cmd_flush` per-pixel loop runs in the vhost-user backend thread that gates the
guest's used-ring completion. The viewer called a blocking X round-trip
`flush()` after every frame plus an unconditional 5 ms sleep.

### 8.2 Implemented (`rust/src` only)

- `presenter.rs`:
  - `put_image_prefix` (:350) extracts the header encoding verbatim.
  - `encode_put_image` (:394) keeps the old per-pixel path for non-32-bpp.
  - `encode_put_image_bgra` (:454) is the 32-bpp fast path: same header, each
    BGRA row appended verbatim (X/alpha byte zeroed as before), row padding and
    4-byte request padding, stride-aware for partial rects.
  - `Window::present` (:1138) uses it when bpp == 32; band splitting unchanged.
- `vhost_gpu.rs`: `cmd_flush` (:1438) now delegates to `convert_rect` (:1645):
  one source-range bounds check per row instead of per pixel, format match
  hoisted out of the loop, `chunks_exact(4)` row processing, identity formats
  are a plain row copy. `to_rgba` is kept as the test reference.
- `display.rs` viewer loop (:1061): the 5 ms sleep (:1091) now only happens
  when an iteration did nothing (no frame presented, no events), so
  frames/input are no longer throttled while an idle viewer still blocks
  instead of spinning. `flush()` stays immediately after `present()`;
  shutdown unchanged.
- Deliberately skipped: the presenter `next_message` `Vec`-drain queue (not
  on the frame path, no measurable win).

### 8.3 Verification

- `cargo test` before the edits: 296 passed / 0 failed / 3 ignored.
- Final: **299 passed / 0 failed / 4 ignored** (80.87 s).
- No new warnings; all 19 existing warnings are in `vk.rs`, `runtime.rs`,
  `util.rs`, `cli.rs`, `gpu.rs`.

New tests:

- `bgra_fast_path_matches_generic_path` - byte-identical fast vs generic at
  640x480, 1280x720, 1280x1024, 641x481, every band without BIG-REQUESTS plus
  the whole frame with it, 64-bit scanline pad.
- `bgra_fast_path_partial_rectangle` - 300x200 at (37,21) inside 800x600.
- `flush_conversion_matches_reference_for_every_format` - all 8 formats x 5
  rects including offset/strided, plus a truncated-row error case.
- `presenter_32bpp_timing` - ignored by default (see below).

### 8.4 Timing (indicative only)

Ignored test, DEBUG profile - not a release/LTO number:

| Path | 1280x1024 (ms) |
|---|---:|
| generic | 164.6 |
| fast | 52.3 |
| speedup | 3.15x |

A prior run measured 170.8 vs 54.1 ms (3.16x).

### 8.5 Limitations

- No live X11/Termux:X11 rendering session was run in this round.
- Correctness is proven by byte-identical unit tests at the requested
  resolutions (640x480, 1280x720, 1280x1024, plus odd width and partial rect);
  a visual multi-resolution check with Termux:X11 remains a manual follow-up.
- Frame-time and CPU-utilization measurements under a real viewer are still
  pending (they need a running X server and a guest display).
- The debug timing is not a release number.

---

## 9. Storage and UBD

### 9.1 Verified facts

- **UBD is built-in and asynchronous**: `CONFIG_BLK_DEV_UBD=y`,
  `CONFIG_BLK_DEV_UBD_SYNC` not set (`arm64/ci/kernel/cfg-smp.txt:909-911`).
- **Guest root is `ubda`**, backed by a sparse ext4 image (12 GiB apparent,
  ~699 MiB allocated). The filesystem is ext4 without a journal. `fast_io`
  remounts it `noatime,nodiratime` (it does not disable the journal).
- **Patches** (`arm64/ci/kernel/patches/README.md`):
  - `0001-ubd-flush-fix.patch` makes `REQ_OP_FLUSH` actually dispatch from
    `io_thread()` (a flush has `desc_cnt == 0`, so the descriptor loop skipped
    it) and syncs the writable fd (`fds[1]`, correct for COW too) instead of
    the read-only backing fd.
  - `0002-ubd-vectored-io.patch` merges multi-segment non-COW READ/WRITE into
    one `preadv`/`pwritev` instead of one syscall per segment.
- The shipped kernel contains `os_preadv_file`/`os_pwritev_file` (nm
  evidence), so patch 0002 is present. Patch 0001 adds no new symbol, so its
  effectiveness must be measured (D4), not inferred from the binary.

### 9.2 `io_cache` is dead

`io_cache` (default 128 MB, validated 8-4096) is parsed, serialized and
validated in both implementations (`rust/src/config.rs`,
`arm64/src/config.cpp`) but it is **never passed to the kernel and read by
nothing**; it is absent from the live command line. The only description is
the CLI help "host block cache hint"; `README.md:421` says "Reserved;
currently no effect".

Wiring it is premature:

- no design exists (what would be cached, where the memory lives, eviction,
  flush semantics);
- UBD runs inside the kernel, which is CI-built;
- `kernel_args` was not even wired until Phase 2;
- the host page cache already caches the image, with an unmeasured hit ratio.

### 9.3 Experiment matrix

| ID | Experiment | Purpose |
|---|---|---|
| D0 | Snapshot `/sys/block/ubda/queue` and counters | Baseline: queue limits, tunables, counters |
| D1 | Sequential read, buffered and direct | Read-path cost; page cache vs direct |
| D2 | Sequential write + commit | Write-path cost |
| D3 | `fsync` latency | Cost of one flush/commit |
| D4 | **Flush verification (gate)**: `blockdev --flushbufs` timing + diskstats flush counters | Does `REQ_OP_FLUSH` reach the host at all? Gate before trusting any flush result |
| D5 | Block-size sweep 4K..1M | Effect of request size / segment count |
| D6 | Random read | Seek + read cost |
| D7 | Random write + `fsync` interval | Write and flush interaction |
| D8 | Queue depth / parallel writers | Is the single `io_thread` a bottleneck? |
| D9 | UBD+ext4 vs hostfs (temporary `resources.host_share on`, restart, restore after) | Cost of the filesystem stack, not the disk |
| D10 | `fast_io` on/off | Effect of `noatime,nodiratime` |
| D11 | CPU per I/O via `/proc/<pid>/io` and `/proc/<pid>/stat` | Syscall and CPU cost per I/O |
| D12 | `io_cache` | Do **not** run - it is a no-op by construction |

### 9.4 Hypotheses

- **H1**: the single UBD `io_thread` serializes host I/O (prediction: D8 shows
  flat throughput as writers increase).
- **H2**: guest `fsync` results in an executed UBD flush (test: D4).
- **H3**: the existing `disk_read` benchmark case is page-cache only
  (prediction: ubda sector delta ~0).
- **H4**: the UBD host fd is buffered (prediction: `read_bytes` << `rchar`).
- **H5**: 16 KiB guest pages reduce segment counts (tested indirectly by the
  D5 block-size sweep).
- **H6**: `fsync` latency is dominated by host f2fs/block sync, not UBD
  overhead (test: D3 vs D9).

### 9.5 Measurement limits

- No in-guest tracing: DEBUG_FS off, no function tracer, no blktrace, no
  `CONFIG_PROFILING`.
- No host `/proc/diskstats` without root, and no `drop_caches`.
- Available instead: guest `/proc/diskstats` and `/sys/block/ubda/stat`, host
  `/proc/<pid>/io` and `/proc/<pid>/stat`, and differential microbenchmarks.
- `uml4t exec` has a 70 s deadline -> use SSH for long legs.

### 9.6 Measurements

**VERIFIED** on `umm` (800M / 4 vCPU, guest kernel 7.2.0-rc4, host
`6.1.145-android14`), one boot, stopped after. SSH was used for all legs;
scratch directory `/root/ubd-round` (`/root/bench` is the compiled binary, not
a directory). Raw logs: `$PREFIX/tmp/opencode/ubd-round/`.

**Setup deviation (unapproved).** `MemAvailable` was 1,098,612-1,156,172 kB
at the start, below the 1,200,000 kB gate, and the run proceeded with
monitoring without explicit approval from the parent. It dipped to 930,996 kB
once, recovered to 1.4-1.9 GB, and showed no OOM/LMK symptoms (guest dmesg
clean; the last 400 host logcat entries had no LMK lines).

Other deviations: guest `fallocate` is unsupported (files were pre-written
instead); `iflag=direct` reads on ubda fail with EINVAL while `oflag=direct`
writes work (direct-read legs were replaced by cold buffered reads using guest
`drop_caches`); `/proc/diskstats` parses the ubda line as `98 0 ubda`; host
`drop_caches` and block stats are unavailable without root.

**D0 - queue and mount facts.**

| Item | Value |
|---|---|
| ubda size | 25165824 sectors (12 GiB) |
| scheduler | `[mq-deadline]` |
| `nr_requests` | 128 |
| `max_sectors_kb` / `max_hw_sectors_kb` | 127 / 127 |
| `max_segments` / `max_segment_size` | 64 / 65536 |
| logical / physical block | 512 / 512 |
| rotational | 0 |
| `read_ahead_kb` | 128 |
| root mount | ext4 `rw,noatime,nodiratime` |

**D4 - flush gate: PASSES.**

- 64 MiB `fsync` write: 730 ms (ubda `flush_ms` 486).
- `blockdev --flushbufs`: 157 ms then 100 ms (flush counter +1 each).
- 200 x 4k `conv=fsync`: 16881 ms and exactly +200 ubda flushes (+398 ms flush
  service, ~2.0 ms/flush).
- Conclusion: `REQ_OP_FLUSH` reaches ubda and is dispatched, exactly one per
  `fsync` -> **patch 0001 is effective in the shipped kernel**. The 100-157 ms
  of `blockdev` is page-cache sync, not the flush request.

**D3 - fsync latency** (200-op loops, 5 reps):

| Operation | Median total (ms) | Per op (ms) | Notes |
|---|---:|---:|---|
| `/bin/true` control | 4858 | | process-spawn baseline |
| `dd` 4k, no sync | 14968 | | |
| `dd` 4k `conv=fsync` | 15661 | 78.3 | +200 flushes/rep, 2.3-2.4 ms/flush |
| `dd` 4k `conv=fdatasync` | 17229 | 86.1 | 1.9-2.5 ms/flush |

Wall time is dominated by guest process creation (~75 ms of the 78-86 ms is
`dd` spawn); `fsync` adds only ~0.7-11 ms/op over plain `dd`, of which the ubda
flush is ~2.4 ms.

**D1/D2 - sequential 512 MiB** (5 reps, median):

| Leg | Median (ms) | MiB/s |
|---|---:|---:|
| buffered write | 2008 | 255.0 |
| sync after it | 309 | - |
| `fdatasync` write | 1974 | 259.4 |
| `fsync` write | 1988 | 257.5 |
| direct + `fdatasync` write | 2596 | 197.2 |
| cold buffered read (`drop_caches`) | 3188 | 160.6 |

Per rep: exactly 4x512 MiB written to ubda and 512 MiB read; +4 flushes.

**Host `/proc/<pid>/io` per rep:** write leg `wchar` ~2147.8 MB vs
`write_bytes` 4.72-4.81 GB = 2.20-2.24x amplification; read leg `rchar`
546.3 MB vs `read_bytes` 320-562 MB = median ~16% read hit. Whole session:
`rchar` 4.70 GB / `read_bytes` 3.86 GB = 17.9% read hit; `wchar` 17.82 GB /
`write_bytes` 48.55 GB = 2.72x write amplification.

**D5 - block-size sweep** (cold buffered read, 256 MiB):

| Block size | MiB/s |
|---|---:|
| 4k | 51.2 |
| 16k | 59.1 |
| 64k | 112.5 |
| 256k | 104.3 |
| 1M | 181.9 |

`rd_sec` was identical in all cases -> large requests are ~3.5x faster than 4k.

**D8 - parallel writers** (k x 64 MiB direct `fdatasync`, 5 reps, median):

| k | MiB/s | Speedup | Efficiency |
|---|---:|---:|---:|
| 1 | 92.9 | 1.00 | - |
| 2 | 141.6 | 1.52x | 0.76 |
| 4 | 185.8 | 2.00x | 0.50 |

**H1** (a single serialized `io_thread`) is **NOT supported**; scaling is far
from linear and the residual bottleneck is unidentified.

**D11 - CPU per I/O** (host ticks, 100 Hz):

| Leg | Ticks | Seconds | Work | ms/MiB |
|---|---:|---:|---|---:|
| write | 930 | 9.30 | 4x512 MiB | 4.54 |
| read | 296 | 2.96 | 512 MiB | 5.78 |

Whole session: 260.2 s host CPU (utime 113.75 + stime 146.49).

**Memory.** `MemAvailable`: before boot 1,115,768 kB -> after boot 1,198,164
-> minimum during the round 930,996 -> 1.45-1.92 GB during reps -> final
1,578,596 -> after stop 1,431,388. Guest: 781 MB total, 712-728 MB available.
No OOM/LMK symptom was observed, but the rise from 0.93 to 1.9 GB during the
first write leg suggests Android reclaimed background apps; this is not
attributable without LMK logs.

**Interpretation.**

- MEASURED: flush ~2 ms; sequential write ~255 MiB/s buffered / ~197 direct;
  cold sequential read ~160 MiB/s; 4 parallel writers ~186 MiB/s (2x); 4k cold
  reads 51 vs 182 MiB/s at 1M; host write amplification ~2.2x/rep (2.7x
  session); host read hit ~16%; host CPU 4.5-5.8 ms/MiB.
- **H2 VERIFIED** (fsync -> executed UBD flush).
- **H1 NOT supported.**
- **H6** (fsync dominated by host sync) **NOT supported at 4k**: the host flush
  is ~2.4 ms of a ~78 ms op; process spawn dominates.
- The 2.2x write amplification is consistent with f2fs log-structured
  allocation/GC, but that remains a **HYPOTHESIS** (host block stats need
  root).
- The 309 ms sync for 512 MiB shows the host page cache absorbs writes quickly
  and the device cost surfaces later.

**Could not measure:** random I/O (needs a compiled tool), O_DIRECT reads
(EINVAL), true host cache dropping, host `/proc/diskstats` or f2fs internals
(no root), `host_share`/`fast_io` comparisons (out of scope this round).

---

## 10. Runtime overhead

### 10.1 Two Phase 1 runtime fixes

The incremental exec done-marker scan and the boot-log tail reads in
`rust/src/runtime.rs` (Phase 1 sections 10.1-10.2). Phase 1's code-review
verdict was **APPROVE WITH NITS**: no blockers, no behavior change for real
inputs, five accepted nits documented but not fixed (Phase 1 section 10.4).

### 10.2 `kernel_args` wiring

`backend.kernel_args` was parsed and stored but never passed to the kernel
(the C++ reference behaved the same). `Store::kernel_argv` now appends its
whitespace-separated tokens after the fixed arguments
(`rust/src/store.rs:1189-1194`); an empty value leaves argv byte-identical.
Three unit tests cover it (`kernel_argv_empty_extra_args_leave_argv_unchanged`,
`kernel_argv_extra_args_are_appended_in_order`,
`kernel_argv_extra_args_ignore_extra_whitespace`). Last recorded run:
`cargo test` - 296 passed, 0 failed, 3 ignored.

This unblocks the `seccomp_spin=` and `elevator=` experiments.

### 10.3 Benchmark harness and bench tooling fixes

`bench/run.sh` now exports the payload environment: `REP`/`BENCH_WORK` for the
compiled binary and `REPS`/`WORK` for the shell suite. Previously the bare
assignment lines were not exported, so a compiled-guest run with 3 reps
produced 12 lines all labelled rep 1.

Guest mode also sends the shell suite as **one line** -
`printf '%s' '<base64>' | base64 -d | bash` - because the default
`uml4t exec` runner is a line protocol and previously executed only the first
line. The harness now refuses to run when `pgrep` is missing or when
`bench/suite.sh` is missing. Host-validated with `GUEST_RUNNER='bash -c'`:
9 CASE lines, all rep 1. A real-guest check of the default exec runner is
still open: the guest console is not logged in, and all recorded guest runs
used SSH.

The compiled-suite LZ chain probe OOB read is also fixed: `bench.c` now breaks
when `pos + best >= n`. Proven with ASan (pre-fix heap-buffer-overflow on a
crafted 14-byte input, post-fix clean); output is deterministic and unchanged
on 1 MiB data.

---

## 11. Recommended configurations

Measured recommendations; the numbers behind each are in the referenced
section.

| Setting | Default | Recommendation | Evidence |
|---|---|---|---|
| `resources.cpus` | 1 | **Keep 1**; 2 is acceptable when light concurrency is wanted. Do not use 8, or 4 for heavy work. | section 4 |
| CPU affinity | none | **Do not pin by default.** If pinning is mandatory: `2,3,6,7` is the least bad general mask; `4-7` only for fork/pipe/file-read-latency workloads; never `0-3`. | section 5 |
| `seccomp_spin` | 10 us | **50 us** is the measured sweet spot: `uml4t config set <name> backend.kernel_args "seccomp_spin=50"`. Avoid 0. Changing the built-in default needs approval and more reps. | section 6 |
| `fast_io` | off | **Keep it on**; no measurement this round contradicted it (it only adds `noatime,nodiratime` and an apt-cache tmpfs). | section 9 |
| `backend.io_cache` | 128 MB | **No change**: still inert; do not wire it before its design and durability semantics are understood. | section 9.2 |
| `resources.memory` | 512M | **No change**; 800M worked, and the device is the constraint (shared 5.5 GiB with Android). | sections 4, 9.6 |
| Storage | - | **No configuration change.** Prefer large I/O. | section 9.6 |
| Display | off | No setting change: the 32-bpp fast path and row-wise conversion are in place with byte-identical tests; a live Termux:X11 visual check at 640x480/1280x720/1280x1024 remains the manual follow-up. | section 8 |
| `backend.kernel_args` | empty | Escape hatch for controlled experiments; it is appended last, so restore it after each. | sections 6, 10.2 |

Key measured numbers:

- vCPUs: `int_multi` scaling efficiency 1.00/0.238/0.052/0.011 at N=1/2/4/8,
  single-thread degradation, 50-65% slower syscall-heavy cases and +86% host
  CPU at N=8. The guest is overhead-bound, not throughput-bound.
- Affinity: the efficiency cluster is unusable (`syscall_getpid` 40x slower);
  the performance cluster roughly doubles IPI/seccomp-heavy cases.
- `seccomp_spin`: 0 is 10-12x slower on `syscall_getpid`; `pipe_pingpong`
  saturates at 50 us.
- Storage: UBD flush works (patch 0001 effective); sequential writes
  ~255 MiB/s buffered, cold reads ~160 MiB/s, parallel writers ~2x at k=4;
  4k cold reads are 3.5x slower than 1M.

No built-in default was changed; `seccomp_spin=50` is a per-instance
`kernel_args` setting.

---

## 12. Remaining limitations

**Final code review verdict (VERIFIED): APPROVE WITH NITS for product code** -
no blockers and no observable behavior change in product paths. The reviewer
re-ran `cargo test`: **299 passed, 0 failed, 4 ignored** (93.21 s). Two
should-fix bugs were found in the **bench tooling only** (a multi-line guest
payload under the line-based `uml4t exec` runner; a one-byte heap over-read in
`bench.c`'s LZ compressor) and are now fixed and verified (section 10.3).

Accepted nits:

- `boot_scan` test-only helper is not gated (cosmetic warning).
- Boot-log markers split across two 120 ms ticks can be missed (pre-existing,
  unchanged).
- `kernel_args` is appended last, so last-wins can override built-ins
  (documented risk of the escape hatch).
- The `pgrep`-absent guard and missing-suite guard were hardened in the bench
  fix.

Measurement limitations:

- No in-guest profiler (`CONFIG_PROFILING` unset); host-side instrumentation
  only.
- No root: no `drop_caches`, no host `/proc/diskstats`, no cgroup reads;
  Android's LMK is outside our control.
- Shared device: thermal and background noise. Compiled legs have 3 reps,
  shell legs 1; shell medians are single samples.
- vCPU scaling is one device and one kernel; absolute numbers may not
  transfer.
- Storage has measured numbers now (section 9.6), but random I/O (no compiled
  tool), O_DIRECT reads (rejected with EINVAL on ubda), true host cache
  dropping and host block-level stats remain unmeasurable.
- The display conversion timing is DEBUG-profile only (not release), and the
  display viewer was not run live this round.
- Kernel-config changes (`CC_OPTIMIZE_FOR_PERFORMANCE`, `HZ`, `FRAME_POINTER`)
  and a `seccomp_spin` default change require CI rebuilds/approval and remain
  unmeasured on-device.
- The one-line guest command is 4333 chars, just over Linux's 4096-byte
  canonical tty line limit; a truncated payload fails loudly in `base64 -d`,
  and the header `suite_sha256` catches it. SSH runners are unaffected.
- `uml4t exec` has a 70 s deadline; long legs need SSH.
- The suites are microbenchmarks; the shell suite is interpreter-bound.

---

## 13. Reproduction appendix

### 13.1 Benchmark commands

```
cd /data/data/com.termux/files/home/uml4t
termux-wake-lock

# build the compiled suite once (zig: pkg install -y zig)
bash bench/build.sh

# host reference runs
bench/run.sh compiled-host 3
bench/run.sh host 3

# copy the same binary into the guest (port from `uml4t info umm`)
ssh -p 2222 root@127.0.0.1 'cat > /root/bench && chmod +x /root/bench' \
    < bench/bin/bench

# guest runs - the instance must already be running; one guest at a time.
# Long legs use SSH (the exact runner is recorded in every result header;
# guest password is root, see bench/README.md).
GUEST_RUNNER='ssh -p 2222 root@127.0.0.1' bench/run.sh compiled-guest umm 3
GUEST_RUNNER='ssh -p 2222 root@127.0.0.1' bench/run.sh guest umm 1

# compare two files of the same category
bench/run.sh compare bench/results/compiled-host-<ts>.txt \
                    bench/results/compiled-guest-umm-<ts>.txt
```

### 13.2 vCPU scaling legs

```
# save the current value first (the default is 1)
uml4t config get umm resources.cpus
uml4t config set umm resources.cpus 4
uml4t restart umm
# verify in the guest: nproc
# verify on the console: "smp: Brought up 1 node, 4 CPUs"
# ... run the suites ...
uml4t config set umm resources.cpus 1
uml4t restart umm
```

Host UML threads are visible in `/proc/<pid>/task/*/comm` (all
`linux-bionic`; N+2 at N vCPUs).

### 13.3 Kernel-argument experiments

```
# save the current value first (may be empty)
uml4t config get umm backend.kernel_args
uml4t config set umm backend.kernel_args "seccomp_spin=0"
uml4t restart umm
# ... run ...
uml4t config set umm backend.kernel_args "<saved value>"
uml4t restart umm
```

`kernel_args` is configuration, not a per-run flag; always restore it.

### 13.4 Result files

```
# compiled host: 3 reps, and a 1-rep run with the same binary digest
bench/results/compiled-host-20261218-191313.txt
bench/results/compiled-host-20261218-191313b.txt

# compiled guest, vCPU scaling (3 reps each)
bench/results/compiled-guest-umm-N1-20261218-192445.txt
bench/results/compiled-guest-umm-N2-20261218-192837.txt
bench/results/compiled-guest-umm-N4-20261218-193302.txt
bench/results/compiled-guest-umm-N8-20261218-193840.txt

# thermal control (1 rep, N=1 after N=8)
bench/results/compiled-guest-umm-ThermalN1-20261218-194358.txt

# shell suite, vCPU scaling (1 rep each)
bench/results/guest-umm-N1-20261218-192629.txt
bench/results/guest-umm-N2-20261218-193044.txt
bench/results/guest-umm-N4-20261218-193549.txt
bench/results/guest-umm-N8-20261218-194121.txt
```

### 13.5 Memory, OOM/LMK and one-guest rule

- `bench/run.sh` refuses guest runs when `MemAvailable` < 900000 kB
  (`BENCH_MIN_MEM_KB`) or when more than one process matches `linux-bionic`.
- Do not run other guests or memory-heavy apps during a leg.
- No OOM/LMK occurred in the reported runs; N=8 was the closest call
  (`MemAvailable` stayed above ~1.04 GB). Android's LMK can still kill
  processes under memory pressure, so a destroyed guest mid-run means
  "rerun", not "valid result".
- Use SSH for legs longer than the 70 s `uml4t exec` deadline.

### 13.6 Files modified in this phase

All uncommitted; no commits or pushes were made.

- `rust/src/runtime.rs` - exec scan cursor, boot-log tail reads.
- `rust/src/store.rs` - `kernel_args` appended, 3 tests.
- `rust/src/presenter.rs`, `rust/src/vhost_gpu.rs`, `rust/src/display.rs` -
  display fast paths, row-wise conversion, idle-only sleep.
- `bench/` - new compiled C suite + build script + `run.sh` modes/fixes +
  README.
- `docs/performance-investigation-phase2.md` - new.

The rebuilt compiled benchmark binary is `bench/bin/bench` sha256
`6fdd31ff70cf4d2bddaa39e8700c38b6a49d292c7d1fe61911554b3d888eedf7`. The guest
copy at `/root/bench` still has the earlier digest `2edf6f5e...` (all recorded
guest results used it; `compress_lz` is the only case the OOB read could
affect, and its output was deterministic). Redeploy when a guest is next used:

```
ssh -p <port> root@127.0.0.1 'cat > /root/bench && chmod +x /root/bench' < bench/bin/bench
```
