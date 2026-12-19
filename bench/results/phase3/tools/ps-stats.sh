#!/data/data/com.termux/files/usr/bin/bash
# Summarize the Phase 3 PS-N* raw files: wall-time medians/min/max for A and B,
# single-process reference, speedup and scaling efficiency, host process-tree
# ticks and CPU use. Pure text processing over the raw files.
# usage: ps-stats.sh [phase3 dir]
set -u
DIR=${1:-/data/data/com.termux/files/home/uml4t/bench/results/phase3}
ls "$DIR"/PS-N[0-9]*-2026*.txt 2>/dev/null | grep -v -- '-boot' | sort | while read -r f; do
  cat "$f"
done | awk '
function med(a, n,   b, i, j, t) {
  if (n == 0) return -1
  for (i = 1; i <= n; i++) b[i] = a[i]
  for (i = 2; i <= n; i++) { t = b[i]; j = i - 1; while (j >= 1 && b[j] > t) { b[j+1] = b[j]; j-- } b[j+1] = t }
  if (n % 2) return b[(n+1)/2]
  return (b[n/2] + b[n/2+1]) / 2
}
function mn(a, n,   m, i) { if (!n) return -1; m = a[1]; for (i = 2; i <= n; i++) if (a[i] < m) m = a[i]; return m }
function mx(a, n,   m, i) { if (!n) return -1; m = a[1]; for (i = 2; i <= n; i++) if (a[i] > m) m = a[i]; return m }
/^REP / {
  for (i = 2; i <= NF; i++) if ($i ~ /=/) { split($i, p, "="); kv[p[1]] = p[2] }
  n = kv["n"]; k = kv["k"]; kind = kv["kind"]; w = kv["GUEST_WALL_NS"] + 0
  if (kv["timed"] != 1 || w <= 0) next
  if (kind == "REF") { ref[n, ++nref[n]] = w; next }
  c = ++cnt[n, kind]
  kk[n] = k
  wt[n, kind, c] = w; mt[n, kind, c] = kv["main_ticks"] + 0; tt[n, kind, c] = kv["tree_ticks"] + 0
}
END {
  print "## Wall times (timed reps, guest clock)"
  printf "%-3s %-3s %-4s %6s %10s %10s %10s %10s\n", "N", "k", "kind", "n", "median_ms", "min_ms", "max_ms", "spread"
  for (n = 1; n <= 8; n++) {
    if (!(n in kk)) continue
    for (x = 1; x <= 2; x++) {
      kind = (x == 1) ? "A" : "B"; c = cnt[n, kind]
      for (i = 1; i <= c; i++) wa[i] = wt[n, kind, i]
      m = med(wa, c); lo = mn(wa, c); hi = mx(wa, c)
      printf "%-3s %-3s %-4s %6d %10.1f %10.1f %10.1f %9.2fx\n", n, kk[n], kind, c, m/1e6, lo/1e6, hi/1e6, hi/m
    }
  }
  print ""
  print "## Single-process single-thread reference (int_single REP=10)"
  printf "%-3s %6s %10s %10s %10s\n", "N", "n", "median_ms", "min_ms", "max_ms"
  for (n = 1; n <= 8; n++) {
    if (!(n in kk)) continue
    for (i = 1; i <= nref[n]; i++) ra[i] = ref[n, i]
    printf "%-3s %6d %10.1f %10.1f %10.1f\n", n, nref[n], med(ra, nref[n])/1e6, mn(ra, nref[n])/1e6, mx(ra, nref[n])/1e6
  }
  print ""
  print "## Speedup vs reference and scaling efficiency (work-normalized)"
  print "   speedup = k * ref_median / wall_median ; efficiency = speedup / k = ref_median / wall_median"
  printf "%-3s %-4s %10s %10s %10s\n", "N", "kind", "ref_med_ms", "speedup", "efficiency"
  for (n = 1; n <= 8; n++) {
    if (!(n in kk)) continue
    for (i = 1; i <= nref[n]; i++) ra[i] = ref[n, i]
    r = med(ra, nref[n])
    for (x = 1; x <= 2; x++) {
      kind = (x == 1) ? "A" : "B"; c = cnt[n, kind]
      for (i = 1; i <= c; i++) wa[i] = wt[n, kind, i]
      m = med(wa, c)
      printf "%-3s %-4s %10.1f %10.2fx %10.2f\n", n, kind, r/1e6, kk[n]*r/m, r/m
    }
  }
  print ""
  print "## Host process-tree CPU ticks (100 Hz) and CPU use during each timed rep"
  printf "%-3s %-4s %10s %10s %10s %10s\n", "N", "kind", "tree_med", "tree_min", "tree_max", "cpu_frac_med"
  for (n = 1; n <= 8; n++) {
    if (!(n in kk)) continue
    for (x = 1; x <= 2; x++) {
      kind = (x == 1) ? "A" : "B"; c = cnt[n, kind]
      for (i = 1; i <= c; i++) { ta[i] = tt[n, kind, i]; ca[i] = (tt[n, kind, i] * 10000000) / wt[n, kind, i] }
      printf "%-3s %-4s %10d %10d %10d %10.2f\n", n, kind, med(ta, c), mn(ta, c), mx(ta, c), med(ca, c)
    }
  }
}
'
