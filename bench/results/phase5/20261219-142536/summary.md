# Phase 5 - sys_sys N=1 vs N=4, controlled A/B/A/B (2026-12-19)

Device: SM-X230 (0-3 A55, 4-7 A710), Termux/Android 16, aarch64. Store $HOME/.uml4t.
Guest: umm 800M, kernel 7.2.0-rc4, SSH :2222, seccomp_spin default (kernel_args empty).
Bench sha256 host=guest=def8b54a2b212b662b871222c42f52359744c909ab5ab5323c9ae4042ee7b035.
Order: A1(N=4), B1(N=1), A2(N=4), B2(N=1). 5 sys_sys reps + 1 cpu_sys rep + 1 sampled sys_sys rep per leg.

## sys_sys wall time per leg (seconds)

| leg | N | reps | median | min-max |
|-----|---|------|--------|---------|
| A1 | 4 | 2.527 2.568 1.828 2.576 2.688 | 2.568 | 1.828-2.688 |
| B1 | 1 | 1.910 1.928 1.914 1.891 1.907 | 1.910 | 1.891-1.928 |
| A2 | 4 | 1.826 1.766 1.823 1.933 2.841 | 1.826 | 1.766-2.841 |
| B2 | 1 | 1.818 2.063 2.148 2.146 2.137 | 2.137 | 1.818-2.148 |

## sys_sys per-thread times (seconds, median of the 5 reps)

| leg | N | thread0 | thread1 |
|-----|---|---------|---------|
| A1 | 4 | 2.568 | 2.527 |
| B1 | 1 | 1.889 | 1.907 |
| A2 | 4 | 1.773 | 1.827 |
| B2 | 1 | 2.127 | 2.150 |

## N=4/N=1 ratios (median wall)

- Pair 1: A1/B1 = 1.345 (N=4 slower than N=1)
- Pair 2: A2/B2 = 0.854 (N=4 faster than N=1)
- Mean of N=4 medians / mean of N=1 medians = 1.086
- A1 vs A2 (same N=4 setting): 1.407
- B1 vs B2 (same N=1 setting): 0.894

## cpu_sys context (1 rep per leg, seconds)

| leg | N | wall | thread0 cpu | thread1 sys |
|-----|---|------|-------------|-------------|
| A1 | 4 | 1.949 | 1.074 | 1.948 |
| B1 | 1 | 1.887 | 1.895 | 1.801 |
| A2 | 4 | 2.122 | 1.166 | 2.121 |
| B2 | 1 | 2.576 | 2.584 | 2.483 |

## Host UML process-tree CPU ticks (USER_HZ=100; 1 tick = 10 ms CPU)

| leg | N | sys_sys block delta (5 reps) | cpu_sys rep delta |
|-----|---|------------------------------|-------------------|
| A1 | 4 | 2962 (314 -> 3276) | 458 (3281 -> 3739) |
| B1 | 1 | 1842 (156 -> 1998) | 285 (2001 -> 2286) |
| A2 | 4 | 2651 (255 -> 2906) | 480 (2912 -> 3392) |
| B2 | 1 | 1954 (177 -> 2131) | 371 (2132 -> 2503) |

## MemAvailable per leg (kB)

| leg | pre-boot (gate) | min during runs | before stop |
|-----|-----------------|-----------------|-------------|
| A1 | 1507532 | 1253852 | 1136756 |
| B1 | 1500208 | 1278372 | 1348684 |
| A2 | 1294872 | 1229628 | 1198636 |
| B2 | 1224920 | 1154528 | 1283988 |

## OOM status

- No OOM/LMK message in the guest console for any leg (grep for out of memory|oom-kill|killed process|oom_reaper over only the new console bytes per leg: none).
- No guest death; every ssh command exited 0 and umm was alive until each deliberate stop.
- MemAvailable gate (>= 1200000 kB) was checked and passed before every boot (see pre-boot column).

## Analysis

**Is N=4 still slower than N=1?** Not consistently. A1/B1 = 1.345 (slower),
A2/B2 = 0.854 (faster). The two controlled pairs disagree in direction, so the
mean ratio (1.086) is not a reliable estimate of any stable N effect.

**Noise level.** Same-setting repeats differ by more than the effect:
A1 vs A2 (both N=4) = 1.407x, i.e. 41%. B1 vs B2 (both N=1) = 0.894x, i.e. 11%.
Within-leg spread is also much larger at N=4: A1 1.828-2.688 (47% of median),
A2 1.766-2.841 (59%), B1 1.891-1.928 (2%), B2 1.818-2.148 (18%).
N=1 is tight and reproducible; N=4 is bimodal-ish and drifts between legs.

**Does Phase 4's 1.55x reproduce?** No, not within the noise. Phase 4 reported
N=4/N=1 = 2.947/1.906 = 1.55. Here one pair is 1.345 and the other 0.854, and
the same-setting N=4 drift (1.41x) is as large as the claimed effect. The
1.55x is not reproducible in this A/B/A/B run. Confidence in that conclusion:
high (the pairs contradict each other). Confidence in any specific N=4 vs N=1
wall ratio: low.

**What is reproducible:** host UML-tree CPU for the 5-rep sys_sys block is
higher at N=4 in both pairs (A1 2962 vs B1 1842 = 1.61x; A2 2651 vs B2 1954 =
1.36x). N=4 does more total host CPU work for the same guest work even when
its wall time happens to be lower (A2). That is consistent with cross-vCPU
contention/spin on the syscall path, but it does not translate into a stable
wall-time penalty.

**Session drift (Phase 4: 2.95 s vs 1.76 s at the same setting).** The same
pattern appears here: N=4 sys_sys medians 2.568 (A1) vs 1.826 (A2), and a
single A2 rep hit 2.841 while another hit 1.766. Any single-leg N=4 number
from this device should be treated as a sample from a wide distribution, not
a stable value.

**cpu_sys context.** At N=4 the CPU thread is consistently faster
(A1 1.074, A2 1.166) than at N=1 (B1 1.895, B2 2.584) while the sys thread
sets the wall time - the same asymmetry Phase 4 saw. B2 was globally slow
(sys_sys 2.137, cpu_sys 2.576) versus B1 (1.910, 1.887), another sign of
leg-to-leg drift rather than a configuration effect.

**Confidence.** High: N=1 is stable ~1.9-2.1 s; N=4 uses more host CPU;
N=4 is much noisier. Low: any claim that N=4 is slower or faster in wall
time than N=1 for sys_sys.
