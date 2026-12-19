# Phase 3 Workstream B - 1 vs 2 vCPUs (umm, 800M, kernel 7.2.0-rc4)

Date: 2026-12-18/19 (UTC). Order alternated A1(1) -> B(2) -> A2(1).
Same binary all legs: host and guest sha256
8263738c43108f349b07079f1c654af7cf3dc5437fe26d6fd42d5a82219cb252.
kernel_args stayed empty; config restored to cpus=4, kernel_args= afterwards.

## Boots

| Leg | cpus | console smp line | guest nproc | host UML threads | MemAvailable at boot (kB) |
|---|---|---|---|---|---|
| A1 | 1 | smp: Brought up 1 node, 1 CPU | 1 | 3 | 1379584 |
| B  | 2 | smp: Brought up 1 node, 2 CPUs | 2 | 4 | 1421260 |
| A2 | 1 | smp: Brought up 1 node, 1 CPU | 1 | 3 | 1318564 |

## Compiled suite medians (ms), 3 reps, same binary/settings (int_multi threads = nproc)

| case | A1 | B | A2 | A1/A2 noise | B/A2 | B/A1 |
|---|---:|---:|---:|---:|---:|---:|
| int_single | 176.4 | 144.4 | 145.9 | 1.21 | 0.99 | 0.82 |
| int_multi (1/2/1 thr) | 175.6 | 295.3 | 146.8 | 1.20 | 2.01 | 1.68 |
| memcpy_bw | 154.8 | 140.0 | 139.2 | 1.11 | 1.01 | 0.90 |
| malloc_free | 12.2 | 13.6 | 9.9 | 1.23 | 1.38 | 1.12 |
| fork_exec | 3075.1 | 2790.8 | 1984.4 | 1.55 | 1.41 | 0.91 |
| syscall_getpid | 4766.4 | 3392.4 | 3128.0 | 1.52 | 1.08 | 0.71 |
| syscall_open_close | 773.1 | 720.5 | 597.1 | 1.29 | 1.21 | 0.93 |
| pipe_pingpong | 23632.7 | 31093.4 | 14477.2 | 1.63 | 2.15 | 1.32 |
| pipe_stream | 106.7 | 88.4 | 86.8 | 1.23 | 1.02 | 0.83 |
| file_write_sync | 198.7 | 297.3 | 125.9 | 1.58 | 2.36 | 1.50 |
| file_read | 15.5 | 18.0 | 16.2 | 1.05 | 1.11 | 1.16 |
| compress_lz | 330.7 | 327.3 | 302.2 | 1.09 | 1.08 | 0.99 |

min/max per leg are in summary.txt / the raw files.

## Targeted 5-rep (int_single, memcpy_bw) - same cases, both 1-vCPU legs vs 2

| case | A1 median (min-max) | B median (min-max) | A2 median (min-max) |
|---|---|---|---|
| int_single | 153.4 (152.2-154.2) | 153.0 (152.3-154.3) | 124.8 (123.0-128.0) |
| memcpy_bw | 166.0 (126.5-170.9) | 133.2 (125.0-153.7) | 139.1 (114.7-161.4) |

## Host UML CPU ticks (utime+stime, 100 Hz)

| Leg | suite (3 reps) | targeted (5 reps) |
|---|---:|---:|
| A1 | 4028 | 56 |
| B  | 5362 | 54 |
| A2 | 3318 | 50 |

## Thread samples (5 samples, 1 s apart, during rep 1 of the suite)

Per-thread tick deltas over the ~5 s window:

| Leg | thread | ticks | observed states | wchan |
|---|---|---:|---|---|
| A1 | 6313 (main) | 272 | S,S,R,R,R | futex_wait_queue when S, 0 when R |
| A1 | 6316 | 0 | S x5 | do_sys_poll |
| A1 | 6317 | 0 | S x5 | do_epoll_wait |
| B | 9739 (main) | 41 | S,R,S,S,S | 0, then do_sys_poll at samples 4-5 |
| B | 9742 (vcpu1) | 339 | R x5 | 0 |
| B | 9743 | 0 | S x5 | do_sys_poll |
| B | 9744 | 0 | S x5 | do_epoll_wait |
| A2 | 12369 (main) | 365 | D,S,R,R,R | futex_wait_queue when D |
| A2 | 12375 | 0 | S x5 | do_sys_poll |
| A2 | 12376 | 0 | S x5 | do_epoll_wait |

## Memory / OOM

Boot gates passed (all >= 1200000 kB). Lowest MemAvailable seen: 1135444 kB
(A1 during sampling) - below the 1.2 GB gate but above the 900 MB harness
guard. After stop: 1432316 / 1371328 / 1372400 kB. No OOM/LMK lines in the
console. No guest death.

## Shutdown anomaly

Both 1-vCPU legs (A1, A2), not B, ended `uml4t stop` with a guest kernel panic
`Segfault with no mm: addr 0x0, ip 0x0` in `rcu_sched` (console.log lines 1776
and 2677). It happened after all measurements completed (post targeted run,
during poweroff); root cause unresolved.

## Interpretation

- A1-vs-A2 spread (identical config) is 1.05x-1.63x on the suite and 1.23x
  on targeted int_single: the noise floor is as large as any 1-vs-2 effect.
- Nothing in the suite separates B from the A1/A2 envelope reproducibly.
  pipe_pingpong (2.15x vs A2) and file_write_sync (2.36x vs A2) are the
  largest B regressions but their own spreads are similarly large.
- int_multi at B is 2 threads vs 1 - a different workload, not a vCPU effect.
- Targeted (tight, 5 reps): B == A1 exactly for int_single (153.0 vs 153.4)
  while A2 is 18% faster; memcpy B is between A1 and A2. Direction is not
  consistent, so no reproducible 1-vs-2 effect there either.
- Host CPU: targeted ticks are flat (56/54/50) - the extra idle vCPU costs
  nothing measurable for single-threaded+memory work. Suite ticks are not
  comparable across legs (different wall time and int_multi thread count).
- Thread samples show no new busy helper thread at 2 vCPUs: helpers stay
  blocked (do_sys_poll / do_epoll_wait, 0 ticks); instead the guest work
  migrates almost entirely to the second vCPU thread (339 of 380 ticks),
  with the main thread mostly parked. That is consistent with cross-vCPU
  scheduling/IPI churn but does not isolate it.
- Unresolved: whether the A1/A2 drift is thermal, frequency-governor or
  vCPU placement on A55 vs A710 (not recorded). The shutdown panic.
