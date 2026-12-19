# Phase 5 obj 3+4 - bounded seccomp_spin x vCPU grid + V50 repeat (2026-12-19)

Device: SM-X230 (0-3 A55, 4-7 A710), Termux/Android 16, aarch64, 8 host CPUs.
Store: `$HOME/.uml4t`. Guest: existing `umm` (800M RAM, unchanged), Ubuntu 26.04.1,
kernel 7.2.0-rc4-g169b17ff3f66-dirty, SSH :2222 (root/root), one guest at a time.
Bench binary sha256 `def8b54a2b212b662b871222c42f52359744c909ab5ab5323c9ae4042ee7b035`
verified on host and in the guest for every leg.

Battery/thermal/power telemetry: **UNAVAILABLE** on this device (no
`/sys/class/power_supply`, `dumpsys battery` unavailable, thermal zones
unreadable). `seccomp_spin=50` power impact cannot be measured directly; idle
CPU ticks are the available proxy. No readings were invented.

## Grid (run order, alternating N and V)

| leg | N (vCPU) | seccomp_spin (us) | role |
|-----|----------|-------------------|------|
| L1 | 4 | 10 | baseline N=4 V=10 |
| L2 | 1 | 50 | N=1 V=50 |
| L3 | 4 | 50 | N=4 V=50 |
| L4 | 1 | 10 | N=1 V=10 |
| L5 | 4 | 10 | repeat of L1 -> noise control |

Each leg: stop `umm`; `config set resources.cpus N`;
`config set backend.kernel_args "seccomp_spin=V"`; MemAvailable gate
>= 1200000 kB; boot; verify `seccomp_spin=V` in `/proc/<pid>/cmdline`
(UML consumes its own option, so it never appears in the guest `Kernel
command line:`) and guest `nproc == N`; 30 s idle window with host
process-tree ticks; then one ssh call running sys_sys x5, cpu_sys x1,
pipe_pingpong x3, with host process-tree ticks around the whole block;
MemAvailable before/after; stop `umm`.

All five legs are **valid**: no OOM/LMK message in the guest console
(new-bytes grep), no guest death (every ssh exited 0 and the guest answered
after the workload), all `uml4t stop` exit 0, no second UML ever running.

## Exact commands

```
# per leg (driver):
cd /data/data/com.termux/files/home/uml4t
RUN_DIR=bench/results/phase5/grid-20261219-144030 bash bench/results/phase5/grid-20261219-144030/leg.sh <LEG> <N> <V>
#   L1 4 10 | L2 1 50 | L3 4 50 | L4 1 10 | L5 4 10

# inside leg.sh:
uml4t stop umm
uml4t config set umm resources.cpus <N>
uml4t config set umm backend.kernel_args "seccomp_spin=<V>"
uml4t start umm
# one ssh call (askpass: SSH_ASKPASS=$PREFIX/tmp/askpass.sh SSH_ASKPASS_REQUIRE=force DISPLAY=:0):
ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
    -o PreferredAuthentications=password -o PubkeyAuthentication=no \
    -p 2222 root@127.0.0.1 'echo "## sys_sys"; for i in 1 2 3 4 5; do MIX=sys_sys BENCH_CASES=thread_mix REP=1 BENCH_WORK=/tmp/bw /root/bench all; done; echo "## cpu_sys"; MIX=cpu_sys BENCH_CASES=thread_mix REP=1 BENCH_WORK=/tmp/bw /root/bench all; echo "## pipe_pingpong"; BENCH_CASES=pipe_pingpong REP=3 BENCH_WORK=/tmp/bw /root/bench all; echo "## done"'
uml4t stop umm

# restore at the end (verified with `uml4t config show umm`):
uml4t config set umm backend.kernel_args ""
uml4t config set umm resources.cpus 4
```

Raw files: `bench/results/phase5/grid-20261219-144030/{L1..L5}/`
(`argv.txt`, `guest-check.txt`, `idle-ticks.txt`, `workloads.txt`,
`work-before.txt`, `work-after.txt`, `gate.log`, `console-oom.txt`, `notes.txt`).
Tables: `summary-tables.md`. The earlier phase5 run (`20261219-142536`) was not touched.

## Results

### sys_sys (thread_mix MIX=sys_sys), 5 reps, wall seconds

| leg | N | V | median | min-max | thread0 med | thread1 med |
|-----|---|---|--------|---------|-------------|-------------|
| L1 | 4 | 10 | 2.238 | 1.808-2.340 | 2.135 | 2.238 |
| L2 | 1 | 50 | 2.176 | 1.940-2.217 | 2.184 | 2.187 |
| L3 | 4 | 50 | 1.808 | 1.758-1.887 | 1.806 | 1.765 |
| L4 | 1 | 10 | 1.673 | 1.662-1.701 | 1.682 | 1.675 |
| L5 | 4 | 10 | 2.055 | 1.935-2.952 | 2.054 | 2.041 |

### pipe_pingpong, 3 reps, seconds

| leg | N | V | median | min-max |
|-----|---|---|--------|---------|
| L1 | 4 | 10 | 44.283 | 35.831-52.428 |
| L2 | 1 | 50 | 4.727 | 2.810-4.888 |
| L3 | 4 | 50 | 5.204 | 4.479-6.125 |
| L4 | 1 | 10 | 25.818 | 25.172-27.933 |
| L5 | 4 | 10 | 30.569 | 30.294-31.698 |

### cpu_sys context (1 rep, seconds; weak, single sample)

| leg | N | V | wall | thread0 cpu | thread1 sys |
|-----|---|---|------|-------------|-------------|
| L1 | 4 | 10 | 2.355 | 1.280 | 2.354 |
| L2 | 1 | 50 | 2.478 | 2.486 | 2.315 |
| L3 | 4 | 50 | 2.576 | 1.299 | 2.575 |
| L4 | 1 | 10 | 2.423 | 2.432 | 2.422 |
| L5 | 4 | 10 | 2.674 | 1.434 | 2.673 |

At N=4 the CPU thread is ~2x faster than at N=1 (2 vCPUs available); V has no
clear effect. One rep per leg - not conclusive either way.

### Idle CPU (30 s window) and host CPU for the workload block
Host UML process-tree ticks, USER_HZ=100 (1 tick = 10 ms). Workload block =
5x sys_sys + 1x cpu_sys + 3x pipe_pingpong.

| leg | N | V | idle 30 s (ticks = s) | workload block (ticks = s CPU) |
|-----|---|---|-----------------------|-------------------------------|
| L1 | 4 | 10 | 11 = 0.11 | 10847 = 108.47 |
| L2 | 1 | 50 | 5 = 0.05 | 4728 = 47.28 |
| L3 | 4 | 50 | 10 = 0.10 | 5462 = 54.62 |
| L4 | 1 | 10 | 4 = 0.04 | 7457 = 74.57 |
| L5 | 4 | 10 | 16 = 0.16 | 10542 = 105.42 |

Idle: N=4 ~0.10-0.16 s CPU per 30 s (0.3-0.5% of one core), N=1 ~0.04-0.05 s;
no usable V difference at this resolution. Power proxy only - not a power
measurement.

### MemAvailable (kB) and OOM status

| leg | gate (pre-boot) | workload before | workload after | OOM/LMK |
|-----|-----------------|-----------------|----------------|---------|
| L1 | 1228920 | 1220360 | 984900 | none |
| L2 | 1247128 | 1380888 | 996596 | none |
| L3 | 1214264 | 1271896 | 1263924 | none |
| L4 | 1225944 | 1199772 | 1317476 | none |
| L5 | 1319740 | 1267700 | 1226684 | none |

The gate (>= 1200000 kB before every boot) was met for every leg; L4 waited
~7.5 min for memory to recover (lowest during the wait: 880484 kB). During L1
and L2 the workload itself dropped MemAvailable below 1 GB; no OOM/LMK was
logged and the guest stayed healthy.

## L1 vs L5 noise estimate (same setting N=4 V=10)

| metric | L1 | L5 | L1/L5 |
|--------|----|----|-------|
| sys_sys median | 2.238 | 2.055 | 1.089 |
| pipe_pingpong median | 44.283 | 30.569 | 1.449 |
| host workload ticks | 10847 | 10542 | 1.029 |

Within-leg spread is large at N=4 (sys_sys L5 max/median 1.44x, pipe L1 1.46x)
and small at N=1 (L4 sys 1.02x; L2 pipe 1.74x). This confirms the earlier
finding: **N=4 wall results are highly variable; N=1 is tight.**

## Verdict

**Does spin=50 beat 10 beyond L1/L5 noise?**

- **pipe_pingpong: YES, at both N - strong.**
  N=4: V50 5.204 s vs V10 44.283 (L1) / 30.569 (L5) = **5.9-8.5x faster**
  (noise 1.45x). N=1: V50 4.727 vs V10 25.818 = **5.5x faster** (no repeat at
  N=1, but the margin dwarfs all observed spread). Confidence: **high** at
  N=4, **moderate-high** at N=1.
- **sys_sys: only marginal at N=4, negative at N=1 - not conclusive.**
  N=4: V50 1.808 vs V10 2.238/2.055 = **1.14-1.24x faster** (noise 1.09x);
  V50 is also much tighter (1.07x spread vs 1.29-1.53x). N=1: V50 2.176 vs
  V10 1.673 = **1.30x slower**. Confidence: **low** (single pair per
  condition; the direction flips with N).
- **cpu_sys:** no readable V effect (1 rep per leg). Confidence: **low**.

**Is V50 suitable as an opt-in per-instance setting?** Yes for pipe/IPC
workloads - that is where the evidence is strong. For syscall-thread mixes the
evidence is weak: it may help at N=4 and hurt at N=1, so it should not be
promised there. Confidence: **high** for pipe, **low** for sys_sys.

**Is any default change justified?** No. The default stays unchanged
(`seccomp_spin` unset = kernel default 10 us). V50 is a large win only for
pipe/IPC and is not uniformly better (sys_sys at N=1 was worse); a default
change would need repeats at N=1 and a workload-mix justification. Expected
default answer "unchanged" is supported.

Caveat: one run per cell except N=4 V=10 (L1/L5). N=4 wall numbers remain
high-variance; the pipe conclusion survives that variance by a wide margin,
the sys_sys conclusions do not.
