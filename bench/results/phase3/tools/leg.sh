#!/data/data/com.termux/files/usr/bin/bash
# One measurement leg on the already-booted umm guest (bench binary deployed).
# usage: leg.sh <LEG>   e.g. A1, B, A2
# Saves raw files under bench/results/phase3/.
set -u
LEG=${1:?usage: leg.sh <LEG>}
ROOT=/data/data/com.termux/files/home/uml4t
OUT=$ROOT/bench/results/phase3
cd "$ROOT" || exit 1
export PATH="$ROOT/rust/target/debug:$PATH"
export SSH_ASKPASS="$PREFIX/tmp/askpass.sh" SSH_ASKPASS_REQUIRE=force DISPLAY=:0
export GUEST_RUNNER='ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o PreferredAuthentications=password -o PubkeyAuthentication=no -p 2222 root@127.0.0.1'
export BENCH_MIN_MEM_KB=1200000

pid=$(pgrep -f 'linux-bionic' | head -1)
if [ -z "${pid:-}" ]; then echo "no UML pid" >&2; exit 1; fi

mem() { awk '$1=="MemAvailable:"{print $2}' /proc/meminfo; }
ticks() { awk '{print $14+$15}' "/proc/$pid/stat"; }

notes=$OUT/$LEG-notes.txt
: > "$notes"
{
  echo "leg=$LEG"
  echo "date=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "uml_pid=$pid"
  echo "uml_cmdline=$(tr '\0' ' ' < /proc/$pid/cmdline)"
  echo "mem_available_before_suite_kb=$(mem)"
  echo "host_ticks_before_suite=$(ticks)"
} >> "$notes"

# ---- full compiled suite, 3 reps, sampled during rep 1 ----
BENCH_TIMESTAMP="$LEG-c3" bench/run.sh compiled-guest umm 3 > "$OUT/$LEG-c3.log" 2>&1 &
suite_pid=$!
sleep 2
bash "$OUT/tools/sample.sh" "$pid" 5 1 > "$OUT/$LEG-threads.txt" 2>&1
wait "$suite_pid"
suite_status=$?
{
  echo "suite_exit=$suite_status"
  echo "host_ticks_after_suite=$(ticks)"
  echo "mem_available_after_suite_kb=$(mem)"
} >> "$notes"
[ -f "bench/results/compiled-guest-umm-$LEG-c3.txt" ] && mv "bench/results/compiled-guest-umm-$LEG-c3.txt" "$OUT/"

# ---- targeted single-threaded + memory cases, 5 reps, direct in guest ----
t0=$(ticks)
$GUEST_RUNNER 'BENCH_CASES=int_single,memcpy_bw REP=5 BENCH_WORK=/root/benchwork /root/bench all' > "$OUT/$LEG-targeted.txt" 2>&1
tgt_status=$?
t1=$(ticks)
{
  echo "targeted_exit=$tgt_status"
  echo "host_ticks_targeted=$((t1 - t0))"
  echo "mem_available_after_targeted_kb=$(mem)"
} >> "$notes"
echo "done $LEG"
