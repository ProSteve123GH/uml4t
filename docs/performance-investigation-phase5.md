# UML4T performance investigation - Phase 5

Date: 2026-12-19.
Target: UML4T on Termux / Android 16, aarch64, Samsung SM-X230, no root.
Scope: reproduce Phase 4's `sys_sys` N=1 vs N=4 result under controlled
A/B/A/B alternation, then run a bounded `seccomp_spin` x vCPU grid with a V50
repeat, and decide whether `seccomp_spin=50` or any default change is
justified.
Companion: `docs/performance-investigation-phase4.md` (Phase 3, 2 and 1 are
reached through it).

**VERIFIED** marks facts checked against measured data or the repository.
**INFERENCE** marks conclusions derived from that evidence. **UNRESOLVED**
marks open questions. Telemetry that could not be read is marked
**UNAVAILABLE**; no number is invented.

---

## 1. Scope and environment

Objectives:

1. Objective 2: reproduce the Phase 4 `sys_sys` N=1 vs N=4 difference with
   the same binary, alternating legs.
2. Objectives 3+4: `seccomp_spin` x N grid, plus a repeat of the V50 leg.

| Item | Value |
|---|---|
| Device | Samsung SM-X230 tablet, Android 16, Termux, aarch64, no root |
| Host CPUs | 8: cpu0-3 Cortex-A55 (efficiency), cpu4-7 Cortex-A710 (performance) |
| Host kernel | 6.1.145-android14 |
| Guest kernel | arm64 UML 7.2.0-rc4, SECCOMP userspace mode on SKAS/MMU |
| Guest instance | `umm`, 800M RAM, SSH :2222 |
| vCPUs | N=1 or N=4 per leg; restored to 4 after every round |
| Battery/thermal/power | UNAVAILABLE (section 7) |

VERIFIED for the whole phase.

---

## 2. Exact repository state before and after

VERIFIED: unchanged.

- Branch `uml4t` at `c84bb32` before and after the phase.
- Uncommitted: modified `rust/src/{display,presenter,runtime,store,vhost_gpu}.rs`;
  untracked `bench/` and `docs/`.
- Nothing was committed or pushed in any phase, and no existing work was
  discarded.

---

## 3. Commands and configurations used

### 3.1 Objective 2 - A/B/A/B (default `seccomp_spin`)

Legs in order A1(N=4), B1(N=1), A2(N=4), B2(N=1); 5 `sys_sys` reps, 1
`cpu_sys` rep and 1 sampled `sys_sys` rep per leg. `backend.kernel_args` was
empty (kernel default spin); `resources.cpus` was set to 1 for the N=1 legs and
restored to 4. `nproc` was verified in the guest per leg.

```
uml4t start umm                                  # MemAvailable gate checked first
ssh -p 2222 root@127.0.0.1 'nproc'
for r in 1 2 3 4 5; do MIX=sys_sys BENCH_CASES=thread_mix REP=1 \
  BENCH_WORK=/root/benchwork /root/bench all; done
MIX=cpu_sys BENCH_CASES=thread_mix REP=1 BENCH_WORK=/root/benchwork /root/bench all
```

### 3.2 Objectives 3+4 - grid (driver `leg.sh <LEG> <N> <V>`)

Run order: L1 N4V10, L2 N1V50, L3 N4V50, L4 N1V10, L5 N4V10 (repeat of L1).
Per leg: idle-tick window of 30 s, then one ssh call running `sys_sys` x5,
`cpu_sys` x1 and `pipe_pingpong` x3.

```
uml4t stop umm
uml4t config set umm resources.cpus <N>
uml4t config set umm backend.kernel_args "seccomp_spin=<V>"
uml4t start umm
# verify seccomp_spin=<V> in /proc/<pid>/cmdline and guest nproc == N
# 30 s idle tick window, then the workload ssh call
uml4t stop umm
# restore at the end:
uml4t config set umm backend.kernel_args ""
uml4t config set umm resources.cpus 4
```

VERIFIED: UML consumes its own boot option, so `seccomp_spin` never appears in
the guest `Kernel command line:`; it was verified in the host
`/proc/<pid>/cmdline` per leg. Guest `nproc` matched N per leg.

---

## 4. Benchmark binary identity and hash verification

VERIFIED:

- `bench/bin/bench`, static musl build.
- sha256 `def8b54a2b212b662b871222c42f52359744c909ab5ab5323c9ae4042ee7b035`.
- Host hash == guest hash in every leg of both rounds.

---

## 5. Raw result references

All under `bench/results/phase5/`:

- `20261219-142536/` - Objective 2 A/B/A/B: `summary.md` plus raw per-leg
  files.
- `grid-20261219-144030/` - Objectives 3+4: `summary-grid.md`,
  `summary-tables.md`, the `leg.sh` driver, and `L1..L5/` raw per-leg files
  (`argv.txt`, `guest-check.txt`, `idle-ticks.txt`, `workloads.txt`,
  `work-before.txt`, `work-after.txt`, `gate.log`, `console-oom.txt`,
  `notes.txt`).

---

## 6. Tables with medians and spread

### 6.1 Objective 2 - `sys_sys` N=4 vs N=1 (default spin, 5 reps per leg)

Wall seconds, median (min-max):

| Leg | N | Median | Min-max |
|---|---|---|---|
| A1 | 4 | 2.568 | 1.828-2.688 |
| B1 | 1 | 1.910 | 1.891-1.928 |
| A2 | 4 | 1.826 | 1.766-2.841 |
| B2 | 1 | 2.137 | 1.818-2.148 |

Per-thread medians (s), thread0/thread1:

| Leg | N | thread0 | thread1 |
|---|---|---|---|
| A1 | 4 | 2.568 | 2.527 |
| B1 | 1 | 1.889 | 1.907 |
| A2 | 4 | 1.773 | 1.827 |
| B2 | 1 | 2.127 | 2.150 |

Ratios (median wall): A1/B1 = 1.345 (N=4 slower); A2/B2 = 0.854 (N=4 faster).
Same-setting drift: A1/A2 = 1.407; B1/B2 = 0.894.

Host UML process-tree CPU ticks (`sys_sys` 5-rep block, USER_HZ=100):
A1 2962; B1 1842; A2 2651; B2 1954 -> N=4 uses 1.61x and 1.36x more host CPU
for the same guest work.

`cpu_sys` context (wall / cpu thread / sys thread, s):

| Leg | N | wall | cpu thread | sys thread |
|---|---|---|---|---|
| A1 | 4 | 1.949 | 1.074 | 1.948 |
| B1 | 1 | 1.887 | 1.895 | 1.801 |
| A2 | 4 | 2.122 | 1.166 | 2.121 |
| B2 | 1 | 2.576 | 2.584 | 2.483 |

Thread samples: at N=4 two vCPU threads accumulate CPU; at N=1 the main
thread does.

MemAvailable per leg (pre-boot / min during runs / before stop, kB):

| Leg | pre-boot | min | before stop |
|---|---|---|---|
| A1 | 1512820 | 1253852 | 1136756 |
| B1 | 1500620 | 1278372 | 1348684 |
| A2 | 1294872 | 1229628 | 1198636 |
| B2 | 1237632 | 1154528 | 1283988 |

The gate was met before every boot (some legs waited). No OOM/LMK, no guest
death, all ssh exits 0.

### 6.2 Objectives 3+4 - spin x N grid (5 legs)

Wall seconds, median (min-max); idle and host ticks as measured:

| Leg | N | V (us) | sys_sys | pipe_pingpong | idle 30 s ticks | workload block ticks |
|---|---|---|---|---|---|---|
| L1 | 4 | 10 | 2.238 (1.808-2.340) | 44.283 (35.831-52.428) | 11 | 10847 |
| L2 | 1 | 50 | 2.176 (1.940-2.217) | 4.727 (2.810-4.888) | 5 | 4728 |
| L3 | 4 | 50 | 1.808 (1.758-1.887) | 5.204 (4.479-6.125) | 10 | 5462 |
| L4 | 1 | 10 | 1.673 (1.662-1.701) | 25.818 (25.172-27.933) | 4 | 7457 |
| L5 | 4 | 10 | 2.055 (1.935-2.952) | 30.569 (30.294-31.698) | 16 | 10542 |

Noise L1/L5 (same setting): `sys_sys` 1.089x, `pipe_pingpong` 1.449x, host
ticks 1.029x. Within-leg spread is large at N=4 (up to 1.53x) and tight at
N=1 (1.02x).

`cpu_sys` context (1 rep per leg, weak): N=4 CPU thread 1.28-1.43 s vs N=1
2.43-2.49 s; no readable spin effect.

---

## 7. Battery, thermal, memory and background-load context

- **Battery/charging/thermal/power: UNAVAILABLE** on this device. There are
  no `/sys/class/power_supply` entries, `dumpsys battery` returns
  "Can't find service: battery", thermal zones are unreadable, and
  `/proc/loadavg` is permission denied.
- Only MemAvailable and idle CPU ticks were usable as context; no power claim
  can be made from this phase.
- Idle CPU (30 s window, power proxy only): N=4 ~0.10-0.16 s, N=1 ~0.04-0.05 s;
  no usable V difference at this resolution.
- Memory: the MemAvailable gate (>= 1200000 kB) was met before every boot in
  both rounds (some legs waited for memory to recover); no OOM/LMK message,
  no guest death.
- Background load could not be measured; legs alternated to spread any drift.

---

## 8. Failures, invalid runs, skipped work, limitations

- No invalid runs: every leg in both rounds was valid (all ssh exits 0, no
  OOM/LMK, no guest death, all `uml4t stop` exit 0).
- Limitations:
  - N=4 wall results are highly variable; a single leg is one sample of a
    wide distribution (same-setting drift 1.41x in Objective 2).
  - One run per grid cell except N=4 V=10 (L1/L5); N=1 V=50 has no repeat.
  - No battery/thermal/power telemetry (section 7).
  - No counters or tracers, so the residual `sys_sys` penalty cannot be
    attributed to a mechanism.
  - Session drift across phases: 2.95 s vs 1.76 s at the same setting
    (Phase 4), and 2.568 s vs 1.826 s at N=4 within this phase.
  - Display validation covers the presenter path against a real X server
    only; guest-driven display and long-run refresh behavior remain manual
    follow-ups (section 12).

---

## 9. Conclusions with explicit confidence levels

- **Phase 4's 1.55x does NOT reproduce within noise.** The two controlled
  pairs disagree in direction (1.345 and 0.854), and same-setting drift is as
  large as the claimed effect. Confidence that it is not reproducible:
  **HIGH**. Confidence in any specific N=4/N=1 wall ratio: **LOW**.
- **Reproducible:** N=1 is tight (~1.9-2.1 s); N=4 is much noisier
  (same-setting drift 1.41x) and consistently uses more host CPU (1.61x and
  1.36x for the same guest work). Confidence: **HIGH**.
- **`seccomp_spin=50` vs 10 for `pipe_pingpong`:** 5.9-8.5x faster at N=4
  (well beyond the 1.45x noise) and 5.5x at N=1. Confidence: **HIGH** at N=4,
  **MODERATE-HIGH** at N=1 (no repeat).
- **`sys_sys` spin effect:** marginal at N=4 (1.14-1.24x vs 1.09x noise, V50
  much tighter) and worse at N=1 (1.30x slower). Confidence: **LOW**;
  inconclusive.
- **`cpu_sys`:** N=4 CPU thread 1.28-1.43 s vs N=1 2.43-2.49 s; no readable
  spin effect. Confidence: **LOW** (single rep per leg).
- **Idle CPU:** N=4 ~0.10-0.16 s per 30 s vs N=1 ~0.04-0.05 s; no usable V
  difference. Power proxy only - no power measurement is possible.

---

## 10. Is `seccomp_spin=50` justified as opt-in?

**YES, for pipe/IPC-heavy guests.** `seccomp_spin=50` is justified as an
**opt-in per-instance setting** for pipe/IPC-heavy workloads, where the
`pipe_pingpong` gain is 5.5-8.5x and survives all observed noise. Evidence for
syscall-thread mixes is weak (it may help at N=4 and hurt at N=1), so no
benefit should be promised there. It remains a per-instance knob, not a
default.

---

## 11. Is any default change justified?

**NO.** The default stays unchanged (kernel default 10 us). V50 is a large
win only for pipe/IPC and is not uniformly better (`sys_sys` at N=1 was 1.30x
slower); a default change would need N=1 repeats and a workload-mix
justification. The expected "default unchanged" answer is supported.

---

## 12. Display validation status

COMPLETED (human check, user-performed) under Termux:X11.

Live session: release binary `rust/target/release/uml4t`, sha256
`b97281fae6e4e18ea0b4e58f238ef00c6fffa49f60be6a349861dfb579f39fe5`, against a
live Termux:X11 server (`:0`, started for the test and stopped afterwards;
fresh X0 socket). Three runs at 10 fps x 400 frames:

| Resolution | Wall | Exit | CPU ticks |
|---|---:|---:|---:|
| 640x480 | 40046 ms | 0 | 286 |
| 1280x720 | 40098 ms | 0 | 873 |
| 1280x1024 | 40176 ms | 0 | 980 |

Frame pacing was steady (~100 ms/frame) and no log contained error output.
Logs: `bench/results/phase5/display/{640x480,1280x720,1280x1024,xserver,run}.log`
and `summary.txt`.

Human observation (user): "All three looked correct" - the test pattern
rendered correctly at every resolution, and keyboard/pointer input did not
freeze or crash the presenter. The user's screenshots show the color-bar
pattern displayed proportionally at each requested size (640x480, 1280x720,
1280x1024) with the frame updating between captures (a moving black cursor
block), and no visible corruption or channel-order problems.

Caveats: this validates rendering, scaling and basic input responsiveness for
the presenter path against a real X server. It does not validate guest-driven
display (which requires a guest kernel with the display symbols), long-run
tearing/refresh behavior, or every input mapping; those remain manual
follow-ups if desired.

---

## 13. Final implementation-readiness decision

**READY to keep the current SECCOMP + SKAS/MMU implementation.** No kernel
redesign is justified: the Phase 4 thread-scaling limiter stands, but the
residual `sys_sys` penalty is not reproducibly a wall-time regression and is
not attributed to a mechanism. Defer options A/B/C per the Phase 4 gate.
Diagnostic counters are proposed only as a CI step (a temporary diagnostic
build, not a product change).

Display does not block implementation readiness: it is validated at the
presenter level (section 12). Overall decision unchanged: keep the current
SECCOMP + SKAS implementation, no kernel redesign, A/B/C deferred per the
Phase 4 gate, `seccomp_spin=50` opt-in only for pipe/IPC workloads, no default
changes.

Preserved: current execution model, all defaults, all uncommitted work; no
commits or pushes.

---

Status: documentation only. No commits, no pushes.
