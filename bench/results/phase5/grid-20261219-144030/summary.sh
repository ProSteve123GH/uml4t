#!/bin/bash
# Build the grid summary tables from the raw leg files.
cd "$(dirname "$0")"
median() { sort -n | awk '{a[NR]=$1} END { if (NR==0) {print "n/a"; exit} if (NR%2) print a[(NR+1)/2]; else printf "%.6f\n", (a[NR/2]+a[NR/2+1])/2 }'; }
secs() { awk '{printf "%.3f", $1/1e9}'; }
tickdelta() { # file -> total after - before
  local b a
  b=$(grep -o 'total=[0-9]*' "$1" | sed -n 1p | cut -d= -f2)
  a=$(grep -o 'total=[0-9]*' "$1" | sed -n 2p | cut -d= -f2)
  echo $((a - b))
}

echo "## Leg configuration and validity"
echo
echo "| leg | N | seccomp_spin | guest nproc | bench sha | OOM/LMK |"
echo "|-----|---|--------------|-------------|-----------|---------|"
for L in L1 L2 L3 L4 L5; do
  N=$(head -1 "$L/guest-check.txt"); V=$(grep -o 'seccomp_spin=[0-9]*' "$L/argv.txt" | cut -d= -f2)
  sha=ok; grep -q def8b54a2b212b662b871222c42f52359744c909ab5ab5323c9ae4042ee7b035 "$L/guest-check.txt" || sha=MISMATCH
  oom=none; [ -s "$L/console-oom.txt" ] && oom="$(wc -l < "$L/console-oom.txt") lines"
  echo "| $L | $N | $V | $N | $sha | $oom |"
done
echo
echo "## sys_sys wall time (5 reps, seconds)"
echo
echo "| leg | N | V | reps | median | min-max | thread0 med | thread1 med |"
echo "|-----|---|---|------|--------|---------|-------------|-------------|"
for L in L1 L2 L3 L4 L5; do
  N=$(head -1 "$L/guest-check.txt"); V=$(grep -o 'seccomp_spin=[0-9]*' "$L/argv.txt" | cut -d= -f2)
  vals=$(grep '^CASE thread_mix' "$L/workloads.txt" | head -5 | awk '{print $4}')
  reps=$(echo "$vals" | awk '{printf "%.3f ", $1/1e9}')
  med=$(echo "$vals" | median | secs)
  mn=$(echo "$vals" | sort -n | head -1 | secs); mx=$(echo "$vals" | sort -n | tail -1 | secs)
  t0=$(grep 'thread_mix thread0' "$L/workloads.txt" | head -5 | awk '{print $5}' | median | secs)
  t1=$(grep 'thread_mix thread1' "$L/workloads.txt" | head -5 | awk '{print $5}' | median | secs)
  echo "| $L | $N | $V | $reps| $med | $mn-$mx | $t0 | $t1 |"
done
echo
echo "## pipe_pingpong (3 reps, seconds)"
echo
echo "| leg | N | V | reps | median | min-max |"
echo "|-----|---|---|------|--------|---------|"
for L in L1 L2 L3 L4 L5; do
  N=$(head -1 "$L/guest-check.txt"); V=$(grep -o 'seccomp_spin=[0-9]*' "$L/argv.txt" | cut -d= -f2)
  vals=$(grep '^CASE pipe_pingpong' "$L/workloads.txt" | awk '{print $4}')
  reps=$(echo "$vals" | awk '{printf "%.3f ", $1/1e9}')
  med=$(echo "$vals" | median | secs)
  mn=$(echo "$vals" | sort -n | head -1 | secs); mx=$(echo "$vals" | sort -n | tail -1 | secs)
  echo "| $L | $N | $V | $reps| $med | $mn-$mx |"
done
echo
echo "## cpu_sys context (1 rep, seconds)"
echo
echo "| leg | N | V | wall | thread0 cpu | thread1 sys |"
echo "|-----|---|---|------|-------------|-------------|"
for L in L1 L2 L3 L4 L5; do
  N=$(head -1 "$L/guest-check.txt"); V=$(grep -o 'seccomp_spin=[0-9]*' "$L/argv.txt" | cut -d= -f2)
  w=$(grep '^CASE thread_mix' "$L/workloads.txt" | sed -n 6p | awk '{print $4}' | secs)
  c=$(grep 'thread_mix thread0' "$L/workloads.txt" | sed -n 6p | awk '{print $5}' | secs)
  s=$(grep 'thread_mix thread1' "$L/workloads.txt" | sed -n 6p | awk '{print $5}' | secs)
  echo "| $L | $N | $V | $w | $c | $s |"
done
echo
echo "## Host UML process-tree CPU (USER_HZ=100; ticks = 10 ms CPU)"
echo
echo "| leg | N | V | idle 30s delta (ticks = s CPU) | workload block delta (ticks = s CPU) |"
echo "|-----|---|---|------------------------------|--------------------------------------|"
for L in L1 L2 L3 L4 L5; do
  N=$(head -1 "$L/guest-check.txt"); V=$(grep -o 'seccomp_spin=[0-9]*' "$L/argv.txt" | cut -d= -f2)
  i=$(tickdelta "$L/idle-ticks.txt")
  wb=$(grep -o 'total=[0-9]*' "$L/work-before.txt" | head -1 | cut -d= -f2)
  wt=$(grep -o 'total=[0-9]*' "$L/work-after.txt" | head -1 | cut -d= -f2)
  w=$((wt - wb))
  echo "| $L | $N | $V | $i = $(awk -v t=$i 'BEGIN{printf "%.2f", t/100}') | $w ($wb -> $wt) = $(awk -v t=$w 'BEGIN{printf "%.2f", t/100}') |"
done
echo
echo "## MemAvailable per leg (kB)"
echo
echo "| leg | gate pass | workload before | workload after | min seen |"
echo "|-----|-----------|-----------------|----------------|----------|"
for L in L1 L2 L3 L4 L5; do
  gate=$(grep 'gate passed' "$L/notes.txt" | grep -o 'MemAvailable=[0-9]*' | cut -d= -f2)
  wb=$(grep MemAvailable "$L/work-before.txt" | cut -d= -f2)
  wa=$(grep MemAvailable "$L/work-after.txt" | cut -d= -f2)
  mn=$( { grep -o 'MemAvailable=[0-9]*' "$L/gate.log" | cut -d= -f2; grep -o 'MemAvailable=[0-9]*' "$L/idle-ticks.txt" | cut -d= -f2; echo $wb; echo $wa; } | sort -n | head -1)
  echo "| $L | $gate | $wb | $wa | $mn |"
done
