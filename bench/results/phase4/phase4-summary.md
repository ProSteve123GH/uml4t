# Phase 4 - thread_mix: where does same-mm thread serialization happen?

Date: 2026-12-19. Device: SM-X230 (0-3 A55, 4-7 A710), Termux/Android 16, aarch64.
Guest: umm 800M, kernel 7.2.0-rc4, SSH :2222. Bench binary sha256
def8b54a2b212b662b871222c42f52359744c909ab5ab5323c9ae4042ee7b035 (host == guest).

## Commands

Deploy + verify:
    ssh ... root@127.0.0.1 'cat > /root/bench && chmod +x /root/bench' < bench/bin/bench
    sha256sum bench/bin/bench ; ssh ... 'sha256sum /root/bench'

Per N leg (N=4 first, then N=1 via config cpus=1, restored to 4 after):
    uml4t start umm                     # after: MemAvailable >= 1200000 kB check
    ssh ... 'nproc'
    for r in 1 2 3; do MIX=<mix> BENCH_CASES=thread_mix REP=1 \
      BENCH_WORK=/root/benchwork /root/bench all; done
with <mix> in cpu_cpu cpu_sys sys_sys, SSH runner:
    ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o PreferredAuthentications=password -o PubkeyAuthentication=no \
        -p 2222 root@127.0.0.1
During one run per mix: /proc/<uml-pid>/task/*/stat sampled 5x1s (comm, state,
utime/stime, wchan) - see *-samples.txt.

## Result files (bench/results/phase4/)

3-rep legs:  N4-<mix>-20261219-124648.txt   (N=4, UML pid 25161)
             N1-<mix>-20261219-124822.txt   (N=1, UML pid 27046)
Samples:     N4-<mix>-20261219-124648-samples.txt, N1-<mix>-20261219-124822-samples.txt
Host CPU:    N4-<mix>-20261219-125158-hostcpu.txt (+ -hostcpu-bench.txt)
             N1-<mix>-20261219-125049-hostcpu.txt (+ -hostcpu-bench.txt)

## Guest medians (3 reps, seconds)

N=4 vCPU:
| mix     | wall  | thread0  | thread1  |
|---------|-------|----------|----------|
| cpu_cpu | 2.016 | cpu 1.869| cpu 1.996|
| cpu_sys | 2.142 | cpu 1.008| sys 2.141|
| sys_sys | 2.947 | sys 2.856| sys 2.925|

N=1 vCPU:
| mix     | wall  | thread0  | thread1  |
|---------|-------|----------|----------|
| cpu_cpu | 1.991 | cpu 1.987| cpu 1.981|
| cpu_sys | 2.069 | cpu 2.077| sys 1.981|
| sys_sys | 1.906 | sys 1.916| sys 1.922|

Wall N=4/N=1: cpu_cpu 1.01x, cpu_sys 1.04x, sys_sys 1.55x (slower).

## Host UML-process-tree CPU (corrected pass, clock ticks of 100 Hz)

N=1: cpu_cpu 223, cpu_sys 275, sys_sys 376
N=4: cpu_cpu 231, cpu_sys 406, sys_sys 603
(leader-only before/after snapshots in the first pass undercounted - they miss
exited stub children; the corrected pass sums every thread plus reaped-child
cutime/cstime. Raw data in the hostcpu files.)

## MemAvailable / OOM

Before boots: 1439732, 1491076, 1368980 kB (all >= 1200000).
Lowest observed around runs: 1258708 kB. No OOM, no guest death; every run
exited 0 and umm was alive until each deliberate stop.

## Thread-state samples (host UML threads)

- N=4 cpu_cpu: vCPU threads alternate R and futex_wait_queue/do_sys_poll;
  wchan readable. Two threads accumulate utime but guest threads still each
  take ~2 s.
- N=4 cpu_sys: one vCPU thread R nearly the whole window (utime 244 -> 551).
- N=4 sys_sys: two vCPU threads both R across samples (utime 274 -> 519 and
  682 -> 1170) - yet wall is worse than N=1.
- N=1 cpu_cpu: main UML thread mostly S in futex_wait (utime 48 -> 52); the
  work runs in the stub (not visible as a UML task).
- N=1 cpu_sys: main thread R in later samples (utime 67 -> 271).

## Interpretation

- cpu_cpu does NOT speed up ~2x from N=1 to N=4 (wall 1.991 -> 2.016 s, 0.99x).
  A single cpu worker on N=4 takes ~1.0 s (cpu_sys thread0), two take ~2 s
  each: they share one execution slot. Serialization is therefore during pure
  user-mode execution, i.e. in the stub, not only at syscall handoff.
- cpu_sys at N=4: the CPU thread does not degrade - it improves to 1.008 s
  (1.85x faster than its cpu_cpu 1.869 s) because the sys thread releases the
  stub while in the kernel. The sys thread does not stall badly but gains
  nothing: 2.141 s vs 1.981 s at N=1 (1.08x slower), and it sets the wall.
- sys_sys scales worse than cpu_cpu: 2.947 s at N=4 vs 1.906 s at N=1 (1.55x
  slower), with extra host CPU burned (603 vs 376 ticks) - cross-vCPU
  contention on the syscall/stub path.
- Calibration: medians are 1.9-2.9 s per mix, inside the 1-3 s target; one
  N=4 cpu_sys rep hit 3.016 s, marginally over. No bench.c change made.
