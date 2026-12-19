# UML4T performance investigation - Phase 3

Date: 2026-12-19.
Target: UML4T on Termux / Android 16, aarch64, Samsung SM-X230, no root.
Scope: go one level below the benchmark numbers - map the SECCOMP/SMP
execution path in the shipped binaries, isolate the 1-vs-2 vCPU question with
an alternating control design, and queue the remaining experiments.
Companion: `docs/performance-investigation-phase2.md` (Phase 2). This document
references Phase 2 instead of repeating it; Phase 1 is reached through it.

**VERIFIED** marks measured, observed or binary-derived facts;
**HYPOTHESIS** marks unproven explanations, with the confidence from the
analysis. No number is estimated.

---

## 1. Executive summary

- **VERIFIED: no reproducible 1-vs-2 vCPU effect survives the noise floor.**
  Three alternating legs A1(1) / B(2) / A2(1), 3 suite reps + 5 targeted reps
  each: the A1-vs-A2 spread at identical config is 1.05x-1.63x on suite medians
  and 1.23x on targeted `int_single` - as large as any B difference. B is
  inside the A1/A2 envelope for 10 of 12 suite cases.
- **VERIFIED: at 2 vCPUs no new busy helper thread appears.** Work migrates
  almost entirely to the second vCPU thread (339 of 380 ticks, `R`); the main
  thread is mostly parked and both helpers stay at 0 ticks.
- **VERIFIED (binary analysis): one stub process per guest mm.** A guest
  syscall is a host `svc` in the stub, trapped by a 19-instruction IP-based
  seccomp filter (TSYNC) and handed to the kernel thread through a shared futex
  word plus a bounded spin. Cross-vCPU IPIs are `pthread_sigqueue(SIGRTMIN)`.
  The host thread count is N+2 (N CPU threads + console and UBD helpers), plus
  one host thread per guest task and one stub process per mm.
- **VERIFIED (E1): H1 is SUPPORTED.** At N=4 vCPUs with identical work, 4
  separate processes beat one 4-thread process by 3.7x; process-parallel work
  scales 4.4x from 1->4 vCPUs while thread-parallel work scales 0.82x.
  Confidence: HIGH that per-mm serialization blocks thread parallelism,
  MODERATE that it is specifically the stub turnstile (section 7.4).
- **VERIFIED (process-parallel):** 8 vCPUs help process-parallel work
  (throughput 1.02 -> 2.17 -> 3.63 -> 5.05x at N=1/2/4/8) but not
  thread-parallel work (0.93x at N=8; 5.4x slower than processes). The N=8
  efficiency dip (0.63) is largely the big.LITTLE host itself (bare-host
  control 0.52). This refines the Phase 2 "8 vCPUs hurt" conclusion, which was
  thread-based (section 7.5).
- **HYPOTHESIS (unchanged):** H2-H9 remain unproven as mechanisms. The leading
  one is futex handoff latency (H2, HIGH for pipe/spin, MED for the `getpid`
  floor); the sweep supports its prediction but does not isolate it.
- **VERIFIED (sweep):** the `seccomp_spin` dose-response exists only on
  `pipe_pingpong` (30.6/30.2 s at V10/V10r -> 14.6 at V25 -> 4.06 at V50 ->
  4.42 at V100), while V0 is catastrophic on syscall-heavy cases.
  Per-instance `seccomp_spin=50` is fully proven (section 8).
- **ASSESSMENT:** no kernel build/configuration change is justified by the
  current evidence; H3/H5 remain unresolved without diagnostic counters
  (section 11.1).
- **VERIFIED (display, release profile):** 24/24 runs valid at 640x480/
  1280x720/1280x1024/641x481; effective fps 49.8/48.9/37.5/38.8 against a
  60 fps target, with 1280x1024 CPU-bound (18.58 ms/frame > the 16.67 ms
  budget). Visual correctness still needs a human (section 9).
- **Complete:** all Phase 3 write-ups are filled; open follow-ups are listed in
  sections 11.1 and 12.

No product default was changed in Phase 3.

---

## 2. Exact device/build environment

| Item | Value |
|---|---|
| Device | Samsung SM-X230 tablet |
| OS | Android 16 (SDK 36), Termux, no root |
| Architecture | aarch64 |
| Host CPUs | 8: cpu0-3 Cortex-A55 efficiency (2.0 GHz, capacity 228); cpu4-7 Cortex-A710 performance (2.5 GHz, capacity 1024) |
| Host kernel | `6.1.145-android14` |
| Guest kernel | arm64 UML `7.2.0-rc4` |
| Userspace mode | SECCOMP on a SKAS-style stub + MMU |
| Guest instance `umm` | 800M RAM, 4 vCPU (config restored after the tests), Ubuntu 26.04 |

**VERIFIED.** Same device as Phase 2; the topology method is in Phase 2
section 2. Capacity is the kernel's relative per-CPU capacity, so the
performance cluster is about 4.5x the efficiency cluster (1024 vs 228).

Two constraints apply to everything below:

- **The Linux kernel source is not in this checkout.** `arm64/ci/kernel/`
  holds only the build config (`cfg-smp.txt`) and patches; `arm64/src/` is the
  C++ reference launcher. Kernel-side facts are therefore derived from the
  shipped binaries, not from source.
- **In-guest tracing/perf is unavailable:** `CONFIG_PROFILING` is off, and
  there is no debugfs or tracer. Instrumentation is host-side (`/proc`, thread
  samples) plus the guest console.

---

## 3. Baseline configuration and hashes

Branch `uml4t` at `c84bb32`. Uncommitted at the time of writing: modified
`rust/src/{display,presenter,runtime,store,vhost_gpu}.rs`; untracked `bench/`
and `docs/`. Nothing was committed or pushed in any phase; existing work was
preserved.

Binary hashes at phase start (**VERIFIED** with `sha256sum`):

| Artifact | sha256 |
|---|---|
| `bench/bin/bench` | `8263738c43108f349b07079f1c654af7cf3dc5437fe26d6fd42d5a82219cb252` |
| `rust/target/debug/uml4t` | `82d1fc3ede8590cb0e1f848df3a537e701982ee7d73dc804f201537b3eb15c78` |
| installed `$PREFIX/bin/uml4t` (old release) | `f786252f37241f380bf3e2f37104e25536ff03e172aa2e5f83352f8bff9f0ed1` |

Guest `/root/bench` was redeployed during the 1-vs-2-vCPU round and verified to
match the host binary (`8263738c...`) in every isolation leg. `kernel_args`
stayed empty during isolation; `resources.cpus` was returned to 4 afterwards.

---

## 4. Source-level SECCOMP/SMP execution-path map

Provenance: binary analysis of `linux-bionic` and `stub_exe`. Addresses are
offsets from the shipped binaries. These are **VERIFIED** as binary-derived
facts; the behavior they imply grounds the hypotheses and is not yet proven by
isolation.

### 4.1 One guest syscall end to end

**Stub side.** Guest user code runs in the single-threaded per-mm `stub_exe`
process (one stub per guest mm: `mm_init` -> `init_new_context` ->
`start_userspace`; `destroy_context` kills it). A guest `svc` is a host `svc`
in the stub, trapped by the stub's own 19-instruction IP-based seccomp filter
(installed at `stub_exe:0x200580` with `SECCOMP_SET_MODE_FILTER|TSYNC`). The
SIGSYS handler `stub_signal_interrupt` (`linux-bionic:0x607840a8`) records
signal/frame offsets in a shared page (`+0x3f7c` signo, `+0x3f80` siginfo,
`+0x3f82` ucontext), takes a futex word at `shared+0x40`, busy-polls up to
`seccomp_spin` microseconds (CNTVCT; budget `+0x3f84`), then futex-waits.

**Kernel-thread side.** The guest task's host thread runs `userspace()`
(`0x60052e8c`):

```
enter_turnstile (mutex mm+0x30 at 0x60052ef8)
-> current_mm_sync/um_tlb_sync (0x6003e360)
-> set_stub_state (writes the previous syscall result into the stub
   rt_sigreturn frame, 0x60057b08)
-> wait_stub_done_seccomp (0x600528a4: clear shared+0x40, futex wake
   0x600529c4, spin/futex wait 0x60052aa8)
-> get_stub_state (copies GP regs + FPSIMD 0x200 B + ESR, 0x60057a10-0x60057aec)
-> memcpy siginfo (0x60052fcc)
-> exit_turnstile (0x600532c8)
-> handle_syscall (0x6003fc88 -> sys_call_table 0x60789aa0
   -> syscall_trace_enter/leave)
```

The next `userspace()` call writes the result and releases the stub, whose
`rt_sigreturn` resumes the guest.

### 4.2 Thread inventory

- **N CPU threads** (`os_start_cpu_thread` `0x600537dc`; parked on a futex when
  idle).
- **One host thread per guest task** (`copy_thread -> new_thread`).
- **2 helper threads** (SIGIO/epoll console + UBD I/O) - this matches the
  observed N+2 `linux-bionic` thread count.
- **One stub process per mm.**

### 4.3 Wakeup and signal paths

- **Stub <-> kernel:** futex + bounded spin (section 4.1).
- **Cross-vCPU IPIs:** `pthread_sigqueue(SIGRTMIN)` (`os_send_ipi`
  `0x60053968` -> `ipi_sig_handler` `0x60053a3c` -> `uml_ipi_handler`
  `0x600407f0`; types reschedule/call-single/call-mask/CPU-park).
- **Per-vCPU tick:** POSIX timer with `SIGEV_THREAD_ID` delivering SIGALRM
  (`os_timer_create` `0x600517c0`).
- **Idle vCPUs:** park on a signalfd + poll.
- **Kernel critical sections:** defer signals via a TLS counter
  (`block_signals` `0x6005117c`).

---

## 5. Hypotheses tested and isolation method

### 5.1 Ranked hypotheses

All of these are **HYPOTHESIS**; confidence comes from the binary analysis,
not from isolation.

| ID | Hypothesis | Confidence | Phase 3 status |
|---|---|---|---|
| H1 | Per-mm stub turnstile serializes all guest user threads of one process | HIGH | E1 done: supported (section 7.4); E1 cannot distinguish the stub turnstile from another per-mm lock |
| H2 | Futex sleep/wake latency in the handoff dominates syscall/pipe workloads | HIGH for pipe/spin, MED for the `getpid` floor | Sweep done (section 8); E5/E7 planned |
| H3 | SIGRTMIN IPI delivery via `pthread_sigqueue` is expensive and grows with N | MED-HIGH | E2/E3/E4/E7 planned |
| H4 | Host oversubscription and heterogeneous A55/A710 placement | MED | E2/E4/E6 planned; Phase 2 affinity data is relevant |
| H5 | Guest SMP lock contention with un-preemptible vCPU spinning | MED | E2/E8 planned |
| H6 | Per-usermode-entry MMU/TLB work and register-frame copies | MED-LOW | No dedicated experiment yet |
| H7 | Per-vCPU timer tick overhead | LOW-MED | E3/E8 planned |
| H8 | Stub register-frame/siginfo copying | LOW | No dedicated experiment yet |
| H9 | Seccomp BPF filter cost | LOW | No dedicated experiment yet |
| H10 | Thermal throttling | LOW | Largely ruled out by the Phase 2 thermal control (Phase 2 section 4.5) |

### 5.2 Isolation method (1 vs 2 vCPUs)

- Three legs in alternating order, **A1(1) -> B(2) -> A2(1)**, so drift affects
  both 1-vCPU legs symmetrically. Each leg: 3 reps of the full compiled suite
  plus 5 reps of the targeted cases (`int_single`, `memcpy_bw`).
- **VERIFIED** per leg: guest CPU counts 1/2/1 (console
  `smp: Brought up 1 node, 1/2/1 CPUs`), guest `nproc` 1/2/1, host UML threads
  3/4/3. The same binary ran everywhere and its hash was verified in-guest each
  leg. `kernel_args` stayed empty.
- Every leg kept all raw lines: 36/36 suite `CASE` lines and 10/10 targeted
  lines.
- `int_multi` runs with `THREADS=nproc` (1 thread at 1 vCPU, 2 at 2 vCPUs), so
  it measures a different workload, not a like-for-like vCPU effect.

The isolation tests H1/H3/H4/H5 **indirectly**: a large 2-vCPU win would
support them, but their absence does not refute them.

### 5.3 Planned experiments

None of these requires a kernel rebuild.

| ID | Experiment | Tests |
|---|---|---|
| E1 | Processes-vs-threads: N separate `bench int_single` processes in parallel vs one `int_multi` with N threads, same total work, at N=1 and N=4 vCPUs | H1 (decisive) |
| E2 | Fixed `THREADS`=1/2/8 across N=1/2/4/8 vCPUs | H1/H3/H4/H5 |
| E3 | Guest `/proc/interrupts` + `/proc/stat` deltas | H3/H7 |
| E4 | Host per-thread `utime`/`stime` | H3/H4/H5 |
| E5 | Spin 0/10/50 at fixed N=8 | H2 |
| E6 | `/proc/<pid>/task/*` placement and futex states during E2 | H1/H4 |
| E7 | `pipe_pingpong` at spin=50 across N | H2/H3 |
| E8 | `ncpus=8` with `maxcpus=1` if honored | H5/H7 |

---

## 6. Raw measurements and summary statistics

All Phase 3 isolation data is in `bench/results/phase3/`:

```
compiled-guest-umm-{A1,B,A2}-c3.txt   # full compiled suite, 3 reps
{A1,B,A2}-targeted.txt                # int_single + memcpy_bw, 5 reps
{A1,B,A2}-threads.txt                 # 5 x 1 s per-thread samples
{A1,B,A2}-notes.txt                   # leg metadata, memory, host ticks
{A1,B,A2}-boot.txt                    # boot verification
{A1,B,A2}-c3.log                      # suite console log
summary.txt                           # per-case n / median / min / max
table-suite.txt, table-targeted.txt   # A1/B/A2 side by side
analysis.md                           # interpretation
tools/                                # drivers used for the legs
```

Reps: 3 for the suite, 5 for targeted. Medians only are quoted; the raw
`CASE` lines and min/max stay in the files above.

**Host UML CPU ticks** (utime+stime, 100 Hz) from the notes:

| Leg | Suite (3 reps) | Targeted (5 reps) |
|---|---:|---:|
| A1 | 4028 | 56 |
| B | 5362 | 54 |
| A2 | 3318 | 50 |

The suite totals are not comparable across legs (different wall time, and
`int_multi` runs 1 thread at 1 vCPU but 2 at 2 vCPUs). The targeted ticks are
flat.

**Thread samples** (5 samples, 1 s apart, during suite rep 1):

| Leg | Thread | Ticks | Observed states | wchan |
|---|---|---:|---|---|
| A1 | main | 272 | S,S,R,R,R | `futex_wait_queue` when S |
| A1 | 2 helpers | 0 | S x5 | `do_sys_poll` / `do_epoll_wait` |
| B | main | 41 | S,R,S,S,S | 0, then `do_sys_poll` at samples 4-5 |
| B | vcpu1 | 339 | R x5 | 0 |
| B | 2 helpers | 0 | S x5 | `do_sys_poll` / `do_epoll_wait` |
| A2 | main | 365 | D,S,R,R,R | `futex_wait_queue` when D |

At 2 vCPUs, 339 of 380 ticks are on the second vCPU thread and no new busy
helper appears. That is consistent with cross-vCPU scheduling/IPI churn but
does not isolate it (**HYPOTHESIS**).

---

## 7. Results for 1-vCPU and 2-vCPU workloads

### 7.1 Suite medians (ms, 3 reps)

**VERIFIED**, `summary.txt` / `analysis.md`:

| Case | A1 (1 vCPU) | B (2 vCPU) | A2 (1 vCPU) | A1/A2 spread |
|---|---:|---:|---:|---:|
| `int_single` | 176.4 | 144.4 | 145.9 | 1.21 |
| `int_multi` (threads 1/2/1) | 175.6 | 295.3 | 146.8 | 1.20 |
| `memcpy_bw` | 154.8 | 140.0 | 139.2 | 1.11 |
| `malloc_free` | 12.2 | 13.6 | 9.9 | 1.23 |
| `fork_exec` | 3075.1 | 2790.8 | 1984.4 | 1.55 |
| `syscall_getpid` | 4766.4 | 3392.4 | 3128.0 | 1.52 |
| `syscall_open_close` | 773.1 | 720.5 | 597.1 | 1.29 |
| `pipe_pingpong` | 23632.7 | 31093.4 | 14477.2 | 1.63 |
| `pipe_stream` | 106.7 | 88.4 | 86.8 | 1.23 |
| `file_write_sync` | 198.7 | 297.3 | 125.9 | 1.58 |
| `file_read` | 15.5 | 18.0 | 16.2 | 1.05 |
| `compress_lz` | 330.7 | 327.3 | 302.2 | 1.09 |

### 7.2 Targeted medians (ms, 5 reps)

| Case | A1 | B | A2 |
|---|---:|---:|---:|
| `int_single` | 153.4 | 153.0 | 124.8 |
| `memcpy_bw` | 166.0 | 133.2 | 139.1 |

### 7.3 Verdict

**VERIFIED (measurement): no reproducible 1-vs-2 vCPU effect survives the
noise floor.** The A1-vs-A2 spread at identical config is 1.05x-1.63x on suite
medians and 1.23x on targeted `int_single` - as large as any B difference. B is
inside the A1/A2 envelope for 10 of 12 suite cases.

Details from the same data:

- `pipe_pingpong` (2.15x vs A2) and `file_write_sync` (2.36x vs A2) are the
  largest B regressions, but their own spreads are similarly large.
- Targeted: B equals A1 exactly for `int_single` (153.0 vs 153.4) while A2 is
  18% faster; `memcpy_bw` at B sits between A1 and A2. The direction is not
  consistent.
- Host targeted ticks are flat (56/54/50), so the extra idle vCPU costs
  nothing measurable for single-threaded + memory work.

### 7.4 Processes vs threads (E1)

**VERIFIED.** Question: does the per-mm stub turnstile serialize threads of one
guest process (H1)?

Method: identical total work per unit (`BENCH_CASES=int_single REP=10`).
A = 4 units as 4 separate processes in parallel; B = one process,
`int_multi THREADS=4 REP=10`. A/B alternating, 5 reps each, at N=4 vCPUs
(`cpus=4`) and at N=1 as control. Guest clock validated; `bench` sha256
verified in the guest.

Wall times (s), median (min-max):

| Config | A (4 processes) | B (1 process, 4 threads) | B/A |
|---|---:|---:|---:|
| N=4 vCPU | 1.798 median over one run (1.931 combining both runs, n=10), min 1.444, max 2.134 | 6.439 (7.155 combined, n=10), min 5.934, max 7.476 | 3.6-3.8x |
| N=1 vCPU | 7.988 (7.680-8.153) | 5.265 (5.202-5.507) | 0.66x |

Scaling 1->4 vCPUs: A is 4.4x faster, B is 0.82x (slower).

Host CPU (process-tree ticks, 100 Hz medians): N=4 A 684, N=4 B 1785; N=1 A
796, N=1 B 535. Accounting caveat: this arm64 UML fork runs guest userspace in
stub children, so the main-pid stat alone undercounts by up to ~25x;
process-tree ticks (cutime+cstime) are the honest figure.

Thread samples during B (5x1 s): at N=4, main + three vCPU threads alternate
R/S and park on `futex_wait_queue` / `do_sys_poll`, ~2-2.6 host CPUs busy per
window; one vCPU task gained 0 ticks and another stayed in `do_epoll_wait` -
only 3 of 4 vCPUs ever ran. At N=1 the main thread is mostly S in
`futex_wait_queue`.

Memory: boot gates passed; 1.08-1.83 GB during; no OOM/LMK; clean stops;
config restored to `cpus=4`.

**VERDICT: H1 SUPPORTED.** At N=4, with identical work, processes beat
threads by 3.7x; A scales 4.4x from 1->4 vCPUs while B scales 0.82x. Since A
and B differ only in mm sharing, host scheduling/IPI is ruled out as the main
limiter (A scales fine) and pthread create/join overhead is ruled out (B is
faster at N=1). Confidence: **HIGH** that per-mm serialization prevents
threads from running in parallel; **MODERATE** that it is specifically the
stub turnstile (E1 cannot distinguish it from another per-mm lock).

Files: `bench/results/phase3/E1-e1-N4-20261219-004719.txt`,
`E1-e1b-N4-20261219-010142.txt` (primary N=4),
`E1-e1n1-N1-20261219-010408.txt`, `E1-notes-20261219-011500.md`, plus
`-threads-*.txt` and tools `e1.sh`/`e1-stats.sh`/`e1-threadsum.sh`.

### 7.5 Process-parallel scaling (follow-up to E1)

**VERIFIED.** For N=1/2/4/8 vCPUs (`cpus=N`, restored to 4 after; console
`smp: Brought up ... N CPU(s)`, guest `nproc` matched): k=N parallel processes
(A) vs one process with k threads (B), same total work per unit, 3 timed reps
alternating, guest clock; a single-process reference run (REF) per leg.
`/root/bench` hash verified each leg; `MemAvailable` at boot 1.37-1.54 GB (gate
passed); no OOM/LMK.

Wall medians (min-max), ms:

| N | A (k processes) | B (1 process, k threads) | REF |
|---|---:|---:|---:|
| 1 | 1404.0 (1403.5-1464.5) | 1421.0 (1378.4-1422.1) | 1435.7 |
| 2 | 1684.3 (1646.2-2000.4) | 3326.8 (3251.8-6292.2) | 1827.5 |
| 4 | 1782.0 (1607.7-1918.1) | 7287.2 (5952.6-8214.0) | 1617.7 |
| 8 | 2566.1 (2561.8-2835.1) | 13912.6 (13761.1-14078.1) | 1619.1 |

Speedup vs REF (aggregate throughput) and scaling efficiency (speedup/N):

| N | A processes | B threads |
|---|---|---|
| 1 | 1.02x / 1.02 | 1.01x / 1.01 |
| 2 | 2.17x / 1.09 | 1.10x / 0.55 |
| 4 | 3.63x / 0.91 | 0.89x / 0.22 |
| 8 | 5.05x / 0.63 | 0.93x / 0.12 |

Bare-host control (no UML, same SoC, same process workload): k=1 1.244 s; k=4
1.254 s (efficiency 0.99); k=8 2.378 s (efficiency 0.52, range 0.51-0.63). A's
efficiency dip at N=8 (0.63) is therefore not attributable to UML - the host
itself is only 0.52-efficient with 8 processes on this big.LITTLE SoC.

Stub children: the user-mode stubs are named `uml-userspace` (not `stub_exe`);
count during A = 5 + k (e.g. 13 at N=8 with k=8). The kernel thread group
(3/4/6/10 threads at N=1/2/4/8) stays mostly parked
(`futex_wait_queue`/`do_sys_poll`, 0-6 ticks) during A - the work is in the stub
children. Host process-tree ticks per rep (median CPU): A
1.08/1.89/3.71/5.96 CPUs; B 1.09/1.56/2.70/3.60 CPUs at N=1/2/4/8.

Not attributable given the noise: the exact efficiency at a single N (REF
moved 1.28x across legs; earlier identical-config spread 1.05-1.63x; cpufreq
varied 1.2-2.5 GHz), and the mechanism behind B's serialization.

**VERDICT:** 8 vCPUs clearly help **process**-parallel workloads (throughput
1.02 -> 2.17 -> 3.63 -> 5.05x; each doubling still adds ~40% at N=8) but give
**thread**-parallel work nothing (0.93x at N=8; B is 5.4x slower than A at
N=8). This refines the Phase 2 conclusion (which used thread-based
`int_multi`): recommend 1-2 vCPUs for normal/interactive use, and 4-8 vCPUs
for process-parallel workloads (builds, apt, Docker) when memory allows.
Thread-parallel applications remain the main limitation.

Files: `bench/results/phase3/PS-N{1,2,4,8}-*.txt` (+ `-boot`, `-threads`),
`PS-summary-20261219-015821.txt`, `PS-host-control-20261219-020051.txt`,
`PS-notes-20261219-020051.md`, `tools/ps-run.sh`, `tools/ps-stats.sh`.

---

## 8. seccomp_spin sweep and tradeoff analysis

**VERIFIED** (Phase 3 Workstream C, 6/6 legs valid). `seccomp_spin` bounds the
stub's busy-poll before the futex wait (section 4.1). Phase 2's full-suite
sweep (Phase 2 section 6) found spin=0 clearly bad for syscall-heavy work and
`pipe_pingpong` saturating at 50 us; this controlled sweep re-checks it with 5
reps and an interleaved baseline repeat.

### 8.1 Setup

- Order: **V10, V50, V25, V100, V0** (negative control), **V10r** (baseline
  repeat).
- Per leg: set `backend.kernel_args "seccomp_spin=V"`, boot, verify the
  argument in the UML process argv, 30 s idle tick window, one SSH call
  running 5 reps of
  `BENCH_CASES=syscall_getpid,syscall_open_close,pipe_pingpong,fork_exec,int_single,memcpy_bw`,
  thread sampling during `pipe_pingpong` rep 1, stop.
- Guest `/root/bench` matched `bench/bin/bench` (`8263738c...cb252`) every leg.
- 6/6 legs valid: no OOM, no panic; config restored (`kernel_args` empty,
  `cpus=4`) and verified; guest stopped.

### 8.2 Medians (min-max), ms

Cells without a range show the median only.

| Case | V0 | V10 | V10r | V25 | V50 | V100 |
|---|---:|---:|---:|---:|---:|---:|
| `int_single` | 137.2 (132.1-154.7) | 139.0 (131.1-163.0) | 147.4 (125.6-177.1) | 127.7 (121.5-154.0) | 154.8 (126.4-174.4) | 193.4 (132.4-208.7) |
| `memcpy_bw` | 185.9 (159.4-481.6) | 140.2 (118.7-348.7) | 161.9 (128.0-347.2) | 209.3 (159.3-368.9) | 165.3 (134.0-201.9) | 156.3 (139.9-188.1) |
| `fork_exec` | 3691.0 | 3464.3 | 3738.3 | 3553.6 | 3345.5 | 3203.4 |
| `syscall_getpid` | 35025.9 (32212.6-46016.7) | 3075.2 (2904.1-3607.9) | 3625.7 (2957.5-3962.9) | 3379.4 | 3451.1 | 4081.2 |
| `syscall_open_close` | 4355.2 | 608.4 | 784.9 | 651.8 | 662.8 | 778.5 |
| `pipe_pingpong` | 34171.4 | 30612.9 (21708.6-50798.2) | 30230.5 (28958.6-37769.1) | 14586.9 (8845.4-26869.3) | 4059.2 (3255.8-6347.7) | 4417.3 (3869.3-8599.8) |

### 8.3 Noise

`V10r/V10`: `int_single` 1.06, `memcpy` 1.15, `fork_exec` 1.08, `getpid` 1.18,
`open_close` 1.29, `pipe_pingpong` 0.99.

### 8.4 Host metrics

- Idle ticks / 30 s: flat 12-17 across all legs (no dose-response).
- Targeted host ticks (shorter run = less CPU): V0 15339; V10 9143; V10r 9436;
  V25 7628; V50 5348; V100 5808.
- `MemAvailable` stayed above the harness guard in every leg (minimum sampled
  1,132,660 kB); no OOM, no panic.
- Thread samples during `pipe_pingpong` (5.7 s window): the spin/work CPU lands
  on the vCPU threads (main/vCPU0-3, spread across all four; e.g. V50
  90/112/98/113 ticks); both helper threads stayed at 0 ticks in every leg.
  There is no dedicated spin thread.

### 8.5 Verdict

- **V0 is catastrophic on syscall-heavy cases:** `getpid` 35.0 s vs 3.1-4.1 s
  (7-11x); `open_close` 4.36 s vs 0.61-0.78 s (6-7x). The V0 -> V>=10 cliff is
  far outside noise.
- **Only `pipe_pingpong` shows a dose-response:** 30.6/30.2 s (V10/V10r) ->
  14.6 (V25) -> 4.06 (V50) -> 4.42 (V100); plateau at 50-100. V50's slowest rep
  is still 3.4x faster than V10's fastest.
- `getpid`/`open_close` saturate at 10.
- `int_single`/`memcpy_bw` are flat noise; V100 `int_single` is an unexplained
  outlier with no mechanism.
- 50 is confirmed over 10 for `pipe_pingpong`, with no regression beyond noise
  on the other cases, zero idle cost and lower host CPU during the workload.
- **Per-instance `seccomp_spin=50` is fully proven.** A built-in default change
  (10 -> 50) is supported in direction and cost, but should carry a V50 repeat
  plus a power/battery check before approval.

### 8.6 Tradeoff

**HYPOTHESIS** (H2): a longer spin trades CPU burned while the peer is slow
against futex wake latency. The sweep supports the latency side for
`pipe_pingpong` (section 8.5) and shows no idle-cost dose-response (section
8.4). The host-tick numbers are per completed workload, not per unit time, so
they do not by themselves settle the per-second cost.

### 8.7 Artifacts

`bench/results/phase3/spin-summary.txt` and the 49 per-leg `spin-<leg>-*`
files; runner `bench/results/phase3/tools/spin-leg.sh`.

---

## 9. Display live/release validation

**VERIFIED** (release profile). Release binary `rust/target/release/uml4t`
sha256 `b97281fae6e4e18ea0b4e58f238ef00c6fffa49f60be6a349861dfb579f39fe5`
(opt-level 2, thin LTO, strip), built on-device. Termux:X11 server live on `:0`
(pid started for the test, killed afterwards; a stale socket was left,
harmless). 24 runs: for each of 640x480, 1280x720, 1280x1024 and 641x481, 3
reps of `__presenter :0 --size WxH --pattern` and 3 reps of
`--fps 60 --frames 300`. All 24 exit 0; all 12 stream logs contain exactly 300
frames; no stderr/X11 errors; no truncated runs.

Medians (3 reps):

| Size | Pattern wall | Stream wall (min-max) | Stream CPU | Wait (wall-CPU) | Effective fps | CPU ms/frame |
|---|---:|---:|---:|---:|---:|---:|
| 640x480 | 0.110 s | 6.028 s (5.38-6.42) | 1.725 s | 4.303 s | 49.8 (46.7-55.8) | 5.75 |
| 1280x720 | 0.144 s | 6.141 s (5.89-7.15) | 3.879 s | 2.262 s | 48.9 (41.9-50.9) | 12.93 |
| 1280x1024 | 0.161 s | 8.006 s (7.89-9.40) | 5.574 s | 2.447 s | 37.5 (31.9-38.0) | 18.58 |
| 641x481 | 0.149 s | 7.730 s (7.50-8.12) | 1.730 s | 6.010 s | 38.8 (37.0-40.0) | 5.77 |

Interpretation: a 60 fps target needs 5.0 s for 300 frames; no size achieves
it, but they tier clearly. 640x480 is closest (in-loop windows 55.4-60.6 fps).
1280x720 is mixed (dips to ~40 fps, p99 up to 71.8 ms). 1280x1024 never exceeds
44.4 fps and its 18.58 ms/frame CPU already exceeds the 16.67 ms budget, so it
cannot hit 60 fps on this device. The X path remains a measurable bottleneck:
1280x1024 spends 2.4 s beyond CPU with no pacing sleep possible (write
backpressure/flush), and 641x481 has the same CPU as 640x480 yet 2.2-2.8 s more
time outside the frame loop (hypothesis: server slow path for the odd width;
the data cannot distinguish).

Visual correctness (channel order, tearing, stale regions, input
responsiveness) cannot be asserted by an agent that cannot see the screen -
the summary lists exact manual commands and what to look for.

Artifacts: `bench/results/phase3/display/{matrix.tsv,run_matrix.sh,logs/,summary.md}`.

---

## 10. Memory/thermal guardrail outcomes

**VERIFIED** (`analysis.md`, notes files):

| Metric | Value |
|---|---|
| `MemAvailable` at boot, A1/B/A2 | 1,379,584 / 1,421,260 / 1,318,564 kB (all above the 1,200,000 kB gate) |
| Lowest seen | 1,135,444 kB (during A1 sampling) |
| Harness guard | 900,000 kB (`BENCH_MIN_MEM_KB`) |
| `MemAvailable` after stop | 1,432,316 / 1,371,328 / 1,372,400 kB |
| OOM/LMK lines | none |
| Guest death | none |
| Missing `CASE` lines | none (36/36 suite, 10/10 targeted per leg) |

The lowest value dipped below the 1.2 GB pre-boot gate but stayed above the
900 MB harness guard; the gate applies before boot, and the dip happened during
sampling.

**Thermal.** Phase 3 did not record thermal/cpufreq state per leg, so the
A1/A2 drift cannot be attributed. H10 remains LOW confidence; Phase 2's
thermal control is the only evidence that heat is not the driver.
**Confidence: LOW** for any thermal attribution in Phase 3.

**Shutdown anomaly. VERIFIED observation:** both 1-vCPU legs (A1 and A2, not B)
ended `uml4t stop` with a guest kernel panic, `Segfault with no mm (rcu_sched)`
(`addr 0x0, ip 0x0`; console lines 1776 and 2677 as recorded in `analysis.md`).
It happened after all measurements completed, during poweroff. Root cause
unresolved.

---

## 11. Known limitations and confidence level for every conclusion

| Conclusion | Confidence | Basis |
|---|---|---|
| Execution path: one single-threaded stub per mm, TSYNC seccomp filter, futex+spin handoff, SIGRTMIN IPIs, N+2 threads | HIGH for the mechanism as binary-derived | Binary analysis of `linux-bionic`/`stub_exe`; kernel source not in this checkout |
| No reproducible 1-vs-2 vCPU effect | MEDIUM | 3 alternating legs, 3+5 reps; A1/A2 drift 1.05x-1.63x; thermal/frequency/placement not recorded; one device |
| Process-parallel work scales with vCPUs; thread-parallel work does not | HIGH for the direction; MEDIUM for exact per-N efficiency | PS curve (section 7.5): 5.05x vs 0.93x throughput at N=8; REF drift 1.28x, cpufreq 1.2-2.5 GHz |
| The N=8 process-efficiency dip is mostly the big.LITTLE host, not UML | MEDIUM | Bare-host control: 0.52 efficiency at k=8 vs A 0.63 |
| At 2 vCPUs no new busy helper; work runs on the second vCPU thread | HIGH for the observation; interpretation is HYPOTHESIS | 5 x 1 s thread samples in 3 legs |
| Targeted host ticks flat (56/54/50) | MEDIUM | 100 Hz tick resolution, 5 reps |
| H1 turnstile serialization dominates | HYPOTHESIS, supported by E1; HIGH that per-mm serialization blocks threads, MODERATE that it is the stub turnstile | E1 (section 7.4): 3.7x process advantage at N=4; cannot distinguish the stub turnstile from another per-mm lock |
| H2 futex handoff dominates syscall/pipe | HYPOTHESIS, HIGH for pipe/spin, MED for the `getpid` floor | Sweep supports the pipe/latency side (section 8); E5/E7 planned |
| H3 IPI cost grows with N | HYPOTHESIS, MED-HIGH | Not isolated; E2/E3/E4/E7 planned |
| H4 oversubscription/placement | HYPOTHESIS, MED | Not isolated; E2/E4/E6 planned |
| H10 thermal throttling | HYPOTHESIS, LOW | Phase 2 thermal control; no Phase 3 thermal record |
| No OOM/LMK in these legs | HIGH (for these runs only) | Clean console, guest alive, all CASE lines present |
| Shutdown panic in both 1-vCPU legs | HIGH for the observation; cause UNKNOWN | Recorded in `analysis.md`; not reproduced in B |
| Release display stream (640x480 to 1280x1024) | HIGH for the measured fps/CPU numbers; visual correctness UNPROVEN | 24/24 runs valid, 300 frames each, 3 reps; the agent cannot see the screen |

Measurement limitations:

- The kernel source is not in this checkout, so the execution-path map is
  binary-derived; symbol names and offsets could be mislabeled without source.
- No in-guest profiler: `CONFIG_PROFILING` off, no debugfs/tracers - host-side
  instrumentation only.
- 3 suite reps + 5 targeted reps; medians are noise-bound, as the A1/A2 spread
  shows.
- A1/A2 drift is unexplained: thermal state, cpufreq and vCPU placement were
  not recorded (Phase 2 measured up to 2.19x from affinity alone).
- Shared device: background Android load and thermal state add variance.
- `int_multi` thread count differs between 1 and 2 vCPU legs, so it is not a
  like-for-like comparison.
- Single device, single guest kernel; absolute numbers may not transfer.
- The teardown panic is post-measurement but unresolved.

### 11.1 Kernel and scheduler hypotheses - assessment

**Evidence base:** E1 (processes scale 4.4x from 1->4 vCPUs while threads of
one process scale 0.82x; HIGH confidence that per-mm serialization blocks
thread parallelism, MODERATE that it is specifically the stub turnstile),
process-parallel scaling (5.05x at N=8 vs bare-host control efficiency 0.52),
the `seccomp_spin` sweep (`pipe_pingpong` 7.5x faster at 50 vs 10; V0
catastrophic; `getpid`/`open_close` saturate at 10), the Phase 2 affinity
matrix (no reliable win), and the binary path map (section 4).

**ASSESSMENT: no kernel build/configuration change is justified by the
current evidence.**

- The dominant thread-scaling limiter is the per-mm stub/turnstile
  serialization in UML's userspace stub design, not host scheduler policy:
  separate processes (separate mm) scale while threads (shared mm) do not.
  HZ, preemption model or compiler-optimization settings would not remove
  that serialization.
- The largest syscall-path lever is `seccomp_spin`, a boot parameter (already
  tunable per instance), not a kernel config.
- Host oversubscription/heterogeneous placement is partly real, but the
  bare-host control already shows big.LITTLE limits 8-process efficiency to
  ~0.52 without UML.
- The SIGRTMIN-IPI hypothesis (H3) and guest SMP lock contention (H5) remain
  **UNRESOLVED**: no IPI counters, lock statistics, tracing or profiling are
  available (`CONFIG_LOCK_STAT`/`SCHEDSTATS`/`FUNCTION_TRACER`/`DEBUG_FS`/`PROFILING`
  all off; no root). They would need a diagnostic kernel rebuild and are
  listed as future work.

**Candidate kernel experiments (NOT RUN).** Each requires a CI kernel
rebuild, a written hypothesis, single-variable comparison, correctness/boot
tests and repeated benchmarks - and explicit approval.

| Setting | Current | Hypothesis | Expected tradeoff |
|---|---|---|---|
| `CONFIG_CC_OPTIMIZE_FOR_PERFORMANCE` | off (`FOR_SIZE=y`) | fewer instructions in hot guest paths -> modest CPU-bound gain | larger kernel image; effect likely small vs stub serialization |
| `CONFIG_HZ` | 100 | higher HZ -> finer scheduling but more timer overhead | unclear direction; measure tick cost and latency |
| `CONFIG_PREEMPT` vs `PREEMPT_VOLUNTARY` | voluntary | lower tail latency for interactive/IPC | more preemption overhead; unproven |
| `CONFIG_FRAME_POINTER` | on | dropping it frees a register -> small CPU gain | loses stack unwinding for diagnostics |
| `LOCK_STAT`/`SCHEDSTATS`/`FUNCTION_TRACER`/`DEBUG_FS`/`PROFILING` | off | diagnostic-only builds to resolve H3/H5 | overhead; temporary diagnostic builds only |
| PV spinlocks / turnstile granularity / per-thread stubs | - | directly target H1/H5 | deep kernel design change; not a config toggle |

Also unresolved without a rebuild: the `seccomp_spin` default change (needs a
V50 repeat + power/battery check), and any stub/protocol change (`stub_exe` is
embedded in `linux-bionic`).

In-guest `/proc/interrupts`-based E3 was not run; if a future round boots the
guest, it is the cheapest remaining H3 test.

---

## 12. Recommended next steps (proven / likely / unproven)

**Proven** (by measurement on this device):

- Per-instance `seccomp_spin=50` for IPC/pipe-heavy guests (`pipe_pingpong`
  7.5x faster than 10, no regression at 50 beyond noise, zero idle cost, lower
  host CPU during the workload); never 0 (7-11x worse on
  `getpid`/`open_close`).
- vCPU sizing: 1-2 vCPUs for normal/interactive use; 4-8 for process-parallel
  workloads (5.05x throughput at N=8, efficiency 0.63 vs the 0.52 bare-host
  8-process control) when memory allows. Thread-parallel applications do not
  scale (0.93x at N=8).
- No default CPU affinity: no mask was a reliable win; never pin to the
  efficiency cluster (`getpid` 40x slower).
- No storage config change: UBD flush works; `io_cache` stays inert; prefer
  large I/O.
- Display fast path is correct (byte-identical tests) and ~3.15x faster in
  conversion; at 1280x1024 the viewer is CPU-bound at ~37 fps on this device.

**Likely**:

- The per-mm stub turnstile is the main thread-scaling limiter (E1: processes
  scale, threads don't; MODERATE that it is specifically the turnstile).
- The N=8 process-parallel efficiency dip is mostly the big.LITTLE host, not
  UML.
- Higher `seccomp_spin` mainly removes futex sleep/wake latency (H2).

**Unproven / open**:

- A built-in `seccomp_spin` default change (10 -> 50): needs a V50 repeat, a
  power/battery check, and explicit approval.
- H3 SIGRTMIN IPI cost (cheapest remaining test: guest `/proc/interrupts`
  deltas), H4 host placement, H5 guest SMP lock contention, exact turnstile
  mechanism - all need counters/tracers or a diagnostic kernel rebuild.
- Kernel config experiments (HZ, PREEMPT, `CC_OPTIMIZE_FOR_PERFORMANCE`,
  `FRAME_POINTER`) - CI rebuild required.
- Whether >8 vCPUs helps process-parallel work; thread-parallel workloads
  remain the main limitation.
- Live visual/input validation by a human at 640x480/1280x720/1280x1024.

---

Status: documentation only. No commits, no pushes.
