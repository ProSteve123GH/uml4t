# Phase 4 follow-up - attributing the same-mm syscall-thread regression: seccomp_spin sweep at cpus=4

Date: 2026-12-19 05:16-05:23 UTC (13:16-13:23 +08). Device SM-X230, Termux/Android 16,
aarch64. Guest `umm` (800M, cpus=4, SSH :2222, root). Bench sha256
def8b54a2b212b662b871222c42f52359744c909ab5ab5323c9ae4042ee7b035 (host == guest
throughout, no redeploy needed). No OOM, no guest death; every ssh run exited 0.

## Exact commands

Per leg (script `tools/spin-leg2.sh <LABEL> <V>`, run in this order: V10, V50, V0, V100, V10r):

    uml4t stop umm
    uml4t config set umm backend.kernel_args "seccomp_spin=$V"
    # MemAvailable gate >= 1200000 kB, then:
    uml4t start umm
    # verify argv: tr '\0' ' ' < /proc/<pid>/cmdline | grep -o 'seccomp_spin=[0-9]*'
    ssh ... root@127.0.0.1 'for r in 1 2 3; do MIX=sys_sys BENCH_CASES=thread_mix REP=1 \
        BENCH_WORK=/root/benchwork /root/bench all; done'
    ssh ... root@127.0.0.1 'MIX=sys_sys BENCH_CASES=thread_mix REP=1 BENCH_WORK=/root/benchwork /root/bench all' &
    bash tools/sample.sh <pid> 5 1          # /proc/<pid>/task/*/stat, 5x1s
    ssh ... root@127.0.0.1 'MIX=cpu_sys BENCH_CASES=thread_mix REP=1 BENCH_WORK=/root/benchwork /root/bench all'
    uml4t stop umm

SSH runner:
    ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o PreferredAuthentications=password -o PubkeyAuthentication=no \
        -p 2222 root@127.0.0.1
with SSH_ASKPASS=$PREFIX/tmp/askpass.sh SSH_ASKPASS_REQUIRE=force DISPLAY=:0.

Every leg booted with `ncpus=4` and `smp: Brought up 1 node, 4 CPUs`; the configured
value was verified in the running UML argv for all five legs
(verified_running_arg=seccomp_spin=<V>).

After the campaign: `uml4t config set umm backend.kernel_args ""` -> verified
`kernel_args=` empty via `uml4t config show umm` and `uml4t config get umm
backend.kernel_args` (exit 0). `umm` is stopped; no UML process remains.

Kernel documentation found in the kernel binary:
`seccomp_spin=<microseconds> ... busy-poll the stub<->kernel handoff word this long
before sleeping in FUTEX_WAIT ... Default: 10 (SECCOMP_SPIN_DEFAULT_US)`.
So kernel_args empty (the phase-4 baseline) == V=10, not V=0.

## Files (bench/results/phase4/followup/)

Per leg <L> in V0 V10 V10r V50 V100 (timestamped):
  spin-<L>-notes-<ts>.txt             commands, argv verification, tree snapshots, mem gate
  spin-<L>-sys_sys-3rep-<ts>.txt      3 sys_sys reps (thread comment lines kept)
  spin-<L>-sys_sys-sampledrep-<ts>.txt  the rep sampled 5x1s
  spin-<L>-threads-<ts>.txt           thread samples
  spin-<L>-cpu_sys-1rep-<ts>.txt      cpu_sys context rep
  spin-<L>-console-<ts>.log           new console output (no OOM/panic lines)
  spin-<L>-boot-<ts>.log, spin-<L>-stop-<ts>.log
Tools: tools/spin-leg2.sh, tools/sample.sh.

## sys_sys: wall seconds per rep (median, min-max) and per-thread medians

V=10r is the repeat of V=10 (noise estimate).

| V   | wall reps              | median | min-max       | thread0 sys | thread1 sys |
|-----|------------------------|--------|---------------|-------------|-------------|
| 0   | 13.901 13.840 13.556   | 13.840 | 13.556-13.901 | 13.728      | 13.807      |
| 10  | 1.762 1.704 1.787      | 1.762  | 1.704-1.787   | 1.611       | 1.703       |
| 10r | 1.784 1.735 1.797      | 1.785  | 1.735-1.797   | 1.733       | 1.767       |
| 50  | 1.697 1.687 1.695      | 1.695  | 1.687-1.697   | 1.693       | 1.563       |
| 100 | 1.698 1.648 1.693      | 1.693  | 1.648-1.698   | 1.660       | 1.691       |

- V=0 / V=10 wall ratio: 13.840 / 1.762 = 7.85x.
- V=10 repeat noise: wall median +1.2%; per-thread medians +7.6% (t0) and +3.8% (t1).
- V=10..100 are flat within ~5% (1.693-1.785 medians); V=0 is in a different regime.
- Caveat: absolute values drift between sessions (phase-4's baseline at the same
  default V=10 was 2.947 s median earlier the same day, vs 1.76 s now), so only
  within-campaign comparisons are used for the verdict.
- Phase-3 corroboration (different suite, same guest): at V=0 syscall_getpid 32.2 s,
  at V=25/50/100 ~2.7-4.3 s; same 0-vs-rest cliff.

Note: the first V=10 leg's thread samples were taken after its sampled rep had
finished (ssh output buffering), so V=10r was run with sampling started 0.4 s
after launching the rep; the V=10r samples are the ones used below.

## cpu_sys context (1 rep per leg)

| V   | cpu thread | sys thread | wall |
|-----|-----------|------------|--------|
| 0   | 1.255     | 12.340     | 12.341 |
| 10  | 1.351     | 2.457      | 2.458  |
| 10r | 1.442     | 4.069      | 4.070  |
| 50  | 1.609     | 2.837      | 2.838  |
| 100 | 1.567     | 2.790      | 2.792  |

The CPU-side thread is unaffected (1.25-1.61 s); the sys-side thread collapses at
V=0 (12.34 s, 4.3-5x the V>=10 values) and sets the wall. Single-rep sys values at
V>=10 are noisy (2.46-4.07).

## Thread samples (5x1s, deltas of utime+stime per host UML thread during one rep)

- V=0: two vCPU threads R the whole window, +291u/+83s and +290u/+84s ticks
  (~7.4 s CPU in a 5 s window across two threads); other threads S in
  do_sys_poll/do_epoll_wait.
- V=10r: two vCPU threads hot, +140u/+11s and +106u/+20s; rest S in do_sys_poll.
- V=50: two vCPU threads hot, +164u/+14s and +153u/+18s; rest S in do_sys_poll.
- V=100: two vCPU threads hot, +161u/+18s and +159u/+15s; rest S in do_sys_poll.
- V=10 (first leg): window missed the rep (all deltas ~0) - not used.

At V=0 the guest burns far more host CPU per wall second (spin/sleep-retry churn);
at V>=10 the two vCPU threads account for ~3 s CPU per 5 s window.

## Host process-tree CPU ticks per leg (100 Hz), bench phase only

Method: sum utime+stime over every UML thread, plus cutime/cstime counted once
from the leader (verified that cutime/cstime are thread-group-wide and identical
in every thread), plus live descendant (stub) utime+stime; after-runs minus
after-boot snapshot.

| V   | ticks | ~CPU s |
|-----|-------|--------|
| 0   | 11079 | 110.8  |
| 10  | 2563* | 25.6   |
| 10r | 2705  | 27.1   |
| 50  | 2775  | 27.8   |
| 100 | 2790  | 27.9   |

*V=10 was the first leg and used the earlier snapshot code that summed cutime/cstime
per thread (overcount x6, nthreads constant 6); corrected post hoc by dividing the
reaped-children component by 6. V=10r vs V=10: +5.5% (noise). V=0 uses ~4x the host
CPU of V>=10.

## MemAvailable / OOM

Before each boot (kB): 1492500, 1488544, 1481976, 1385228, 1431384 - all >= 1200000
gate. Lowest during runs: 1323936 (after V10r cpu_sys). No OOM/LMK lines in any
leg's console output, no panic, guest alive until each deliberate stop.

Pre-existing (not from this campaign): the old console content before the campaign
contains an IPI-related stack trace (__local_ipi_set / os_local_ipi_enable /
unblock_signals around try_to_wake_up) - kept as context, not part of these legs.

## Verdict

Does seccomp_spin strongly change sys_sys? YES, between 0 and 10 us; flat above 10.

- V=0 sys_sys wall 13.84 s vs 1.76-1.79 s at V=10 (7.85x), same per-thread pattern,
  with ~4x host CPU; cpu_sys sys thread 12.34 s vs 2.46-4.07 s.
- 10 -> 100 us: no further gain (1.693-1.785 s, inside a ~5% band; the V=10 repeat
  differs by 1.2% on wall).

Interpretation: since seccomp_spin only controls busy-polling of the stub<->kernel
handoff word before sleeping in FUTEX_WAIT, the 8x V=0 penalty is direct evidence
that futex handoff sleep/wake latency is a large part of same-mm syscall-thread
cost, and that 10 us of spin removes nearly all of it. At the default 10 us the
remaining N=4-vs-N=1 regression (1.55x in phase 4) is NOT explained by that sleep
path - it must come from the rest of the picture: turnstile mutex contention,
vCPU migration/IPI, and the shared stub execution slot.

Confidence: high for the V=0-vs-V>=10 cliff (3 reps x 5 legs, repeatable, host CPU
and cpu_sys agree, phase-3 data shows the same cliff); medium for "flat above 10"
(only one repeat at V=10, 5% band across V=50/100); low for attributing the residual
1.55x at default - this experiment does not measure N=1 in the same session and
cannot separate the remaining mechanisms.

Unresolved: which of turnstile mutex / migration-IPI / stub-slot serialization
dominates at the default spin; whether the absolute session-to-session drift
(2.95 s vs 1.76 s at the same V=10) is thermal or load; per-thread sample noise.
