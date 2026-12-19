#!/bin/bash
# Build the phase 5 summary tables from the raw leg files.
cd "$(dirname "$0")"
R=$PWD
median() { sort -n | awk '{a[NR]=$1} END { if (NR==0) {print "n/a"; exit} if (NR%2) print a[(NR+1)/2]; else printf "%.6f\n", (a[NR/2]+a[NR/2+1])/2 }'; }
secs() { awk '{printf "%.3f", $1/1e9}'; }

echo "# Phase 5 - sys_sys N=1 vs N=4, controlled A/B/A/B (2026-12-19)"
echo
echo "Device: SM-X230 (0-3 A55, 4-7 A710), Termux/Android 16, aarch64. Store \$HOME/.uml4t."
echo "Guest: umm 800M, kernel 7.2.0-rc4, SSH :2222, seccomp_spin default (kernel_args empty)."
echo "Bench sha256 host=guest=def8b54a2b212b662b871222c42f52359744c909ab5ab5323c9ae4042ee7b035."
echo "Order: A1(N=4), B1(N=1), A2(N=4), B2(N=1). 5 sys_sys reps + 1 cpu_sys rep + 1 sampled sys_sys rep per leg."
echo
echo "## sys_sys wall time per leg (seconds)"
echo
echo "| leg | N | reps | median | min-max |"
echo "|-----|---|------|--------|---------|"
for L in A1 B1 A2 B2; do
  N=4; [ "${L:0:1}" = B ] && N=1
  vals=$(grep '^CASE thread_mix' $L/sys_sys-5rep.txt | awk '{print $4}')
  reps=$(echo "$vals" | awk '{printf "%.3f ", $1/1e9}')
  med=$(echo "$vals" | median | secs)
  mn=$(echo "$vals" | sort -n | head -1 | secs); mx=$(echo "$vals" | sort -n | tail -1 | secs)
  echo "| $L | $N | $reps| $med | $mn-$mx |"
done
echo
echo "## sys_sys per-thread times (seconds, median of the 5 reps)"
echo
echo "| leg | N | thread0 | thread1 |"
echo "|-----|---|---------|---------|"
for L in A1 B1 A2 B2; do
  N=4; [ "${L:0:1}" = B ] && N=1
  t0=$(grep 'thread_mix thread0' $L/sys_sys-5rep.txt | awk '{print $5}' | median | secs)
  t1=$(grep 'thread_mix thread1' $L/sys_sys-5rep.txt | awk '{print $5}' | median | secs)
  echo "| $L | $N | $t0 | $t1 |"
done
echo
echo "## N=4/N=1 ratios (median wall)"
echo
A1=$(grep '^CASE thread_mix' A1/sys_sys-5rep.txt | awk '{print $4}' | median)
B1=$(grep '^CASE thread_mix' B1/sys_sys-5rep.txt | awk '{print $4}' | median)
A2=$(grep '^CASE thread_mix' A2/sys_sys-5rep.txt | awk '{print $4}' | median)
B2=$(grep '^CASE thread_mix' B2/sys_sys-5rep.txt | awk '{print $4}' | median)
awk -v a1=$A1 -v b1=$B1 -v a2=$A2 -v b2=$B2 'BEGIN {
  printf "- Pair 1: A1/B1 = %.3f (N=4 %s N=1)\n", a1/b1, (a1>b1?"slower than":"faster than");
  printf "- Pair 2: A2/B2 = %.3f (N=4 %s N=1)\n", a2/b2, (a2>b2?"slower than":"faster than");
  printf "- Mean of N=4 medians / mean of N=1 medians = %.3f\n", ((a1+a2)/2)/((b1+b2)/2);
  printf "- A1 vs A2 (same N=4 setting): %.3f\n", a1/a2;
  printf "- B1 vs B2 (same N=1 setting): %.3f\n", b1/b2;
}'
echo
echo "## cpu_sys context (1 rep per leg, seconds)"
echo
echo "| leg | N | wall | thread0 cpu | thread1 sys |"
echo "|-----|---|------|-------------|-------------|"
for L in A1 B1 A2 B2; do
  N=4; [ "${L:0:1}" = B ] && N=1
  w=$(grep '^CASE thread_mix' $L/cpu_sys-1rep.txt | awk '{print $4}' | secs)
  c=$(grep 'thread_mix thread0' $L/cpu_sys-1rep.txt | awk '{print $5}' | secs)
  s=$(grep 'thread_mix thread1' $L/cpu_sys-1rep.txt | awk '{print $5}' | secs)
  echo "| $L | $N | $w | $c | $s |"
done
echo
echo "## Host UML process-tree CPU ticks (USER_HZ=100; 1 tick = 10 ms CPU)"
echo
echo "| leg | N | sys_sys block delta (5 reps) | cpu_sys rep delta |"
echo "|-----|---|------------------------------|-------------------|"
for L in A1 B1 A2 B2; do
  N=4; [ "${L:0:1}" = B ] && N=1
  d=$(awk '/^before:/{b=$4} /^after:/{a=$4} END{}' $L/sys_sys-hostticks.txt)
  b=$(grep -o 'total=[0-9]*' $L/sys_sys-hostticks.txt | sed -n 1p | cut -d= -f2)
  a=$(grep -o 'total=[0-9]*' $L/sys_sys-hostticks.txt | sed -n 2p | cut -d= -f2)
  b2=$(grep -o 'total=[0-9]*' $L/cpu_sys-hostticks.txt | sed -n 1p | cut -d= -f2)
  a2=$(grep -o 'total=[0-9]*' $L/cpu_sys-hostticks.txt | sed -n 2p | cut -d= -f2)
  echo "| $L | $N | $((a-b)) ($b -> $a) | $((a2-b2)) ($b2 -> $a2) |"
done
echo
echo "## MemAvailable per leg (kB)"
echo
echo "| leg | pre-boot (gate) | min during runs | before stop |"
echo "|-----|-----------------|-----------------|-------------|"
for L in A1 B1 A2 B2; do
  pre=$(grep -o 'MemAvailable[=:]* *[0-9]*' $L/notes.txt | head -1 | grep -o '[0-9]*')
  min=$(cat $L/*hostticks.txt | grep -o 'MemAvailable=[0-9]*' | cut -d= -f2 | sort -n | head -1)
  stop=$(grep -o 'MemAvailable before stop: [0-9]*' $L/notes.txt | grep -o '[0-9]*')
  echo "| $L | $pre | $min | $stop |"
done
echo
echo "## OOM status"
echo
echo "- No OOM/LMK message in the guest console for any leg (grep for out of memory|oom-kill|killed process|oom_reaper over only the new console bytes per leg: none)."
echo "- No guest death; every ssh command exited 0 and umm was alive until each deliberate stop."
echo "- MemAvailable gate (>= 1200000 kB) was checked and passed before every boot (see pre-boot column)."
