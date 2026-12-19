#!/data/data/com.termux/files/usr/bin/bash
# Phase 3 follow-up to E1: process-parallel vs thread-parallel scaling at N vCPUs.
# A: k separate processes, one int_single unit each (REP=10), in parallel (k = N, capped 8).
# B: one process, k threads (int_multi THREADS=k, REP=10), same total work.
# REF: single process, single thread, one int_single unit (REP=10).
# Boots/stops umm for this leg only; never touches other instances or memory.
# usage: ps-run.sh <N> [reps] [tag]
# Raw output: bench/results/phase3/<tag>-N<N>-<ts>.txt (+ -boot.txt, -threads-*.txt)
set -u
N=${1:?usage: ps-run.sh <N> [reps] [tag]}
REPS=${2:-3}
TAG=${3:-PS}
ROOT=/data/data/com.termux/files/home/uml4t
OUT=$ROOT/bench/results/phase3
TS=$(date -u +%Y%m%d-%H%M%S)
K=$N; [ "$K" -gt 8 ] && K=8
RAW=$OUT/${TAG}-N${N}-${TS}.txt
BOOTREC=$OUT/${TAG}-N${N}-${TS}-boot.txt
cd "$ROOT" || exit 1
mkdir -p "$OUT"
export PATH="$ROOT/rust/target/debug:$PATH"
export SSH_ASKPASS="$PREFIX/tmp/askpass.sh" SSH_ASKPASS_REQUIRE=force DISPLAY=:0
MUX=$PREFIX/tmp/ps-ssh-mux
SSH="ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o PreferredAuthentications=password -o PubkeyAuthentication=no -o ControlMaster=auto -o ControlPath=$MUX -o ControlPersist=900 -p 2222 root@127.0.0.1"

mem() { awk '$1=="MemAvailable:"{print $2}' /proc/meminfo; }
kpid() { pgrep -f "$HOME/.uml4t/bin/linux-bionic" | head -1; }
main_ticks() { awk '{print $14+$15}' "/proc/$PID/stat" 2>/dev/null || echo 0; }
# Process-tree CPU ticks: main utime+stime+cutime+cstime plus live children's
# utime+stime+cutime+cstime (guest userspace runs in stub_exe children on this fork).
tree_ticks() {
  local total p f
  total=$(awk '{print $14+$15+$16+$17}' "/proc/$PID/stat" 2>/dev/null) || { echo 0; return; }
  for p in $(pgrep -P "$PID" 2>/dev/null); do
    f=$(awk '{print $14+$15+$16+$17}' "/proc/$p/stat" 2>/dev/null) || continue
    total=$((total + f))
  done
  echo "$total"
}
thread_ticks() {
  local t tid v out=
  for t in /proc/$PID/task/*; do
    [ -d "$t" ] || continue
    tid=${t##*/}
    v=$(awk '{print $14+$15}' "$t/stat" 2>/dev/null) || continue
    out="$out $tid:$v"
  done
  printf '%s' "${out# }"
}
delta() {
  local old="$1" new="$2" pair tid nv ov out=
  for pair in $new; do
    tid=${pair%%:*}; nv=${pair#*:}
    ov=$(for o in $old; do case $o in "$tid":*) echo "${o#*:}"; break;; esac; done)
    [ -n "${ov:-}" ] && out="$out $tid:$((nv-ov))"
  done
  printf '%s' "${out# }"
}
sample_once() {
  local i=$1 kids c t tid
  echo "== sample $i $(date +%s.%N) mem_available_kb=$(mem)"
  echo "-- main $(awk '{print "state="$3" utime="$14" stime="$15" cutime="$16" cstime="$17" threads="$20}' "/proc/$PID/stat" 2>/dev/null)"
  kids=$(pgrep -P "$PID" 2>/dev/null | tr '\n' ' ')
  echo "-- kernel_children_comm [$kids]"
  for c in $kids; do
    echo "--   child pid=$c comm=$(cat "/proc/$c/comm" 2>/dev/null) state=$(awk '{print $3}' "/proc/$c/stat" 2>/dev/null)"
  done
  echo "-- stub_exe_children=$(pgrep -P "$PID" stub_exe 2>/dev/null | tr '\n' ' ') uml_userspace_children=$(pgrep -P "$PID" uml-userspace 2>/dev/null | tr '\n' ' ')"
  for t in /proc/$PID/task/*; do
    [ -d "$t" ] || continue
    tid=${t##*/}
    echo "-- tid=$tid comm=$(cat "$t/comm" 2>/dev/null) $(awk '{print "state="$3" utime="$14" stime="$15}' "$t/stat" 2>/dev/null) wchan=$(cat "$t/wchan" 2>/dev/null)"
  done
}

# run_block <kind> <cmd> <pair> <timed 0|1> <sample 0|1>
run_block() {
  local kind=$1 cmd=$2 pair=$3 timed=$4 do_sample=$5
  local t0 m0 tt0 th0 t1 m1 tt1 th1 rc out gw tmp tf sp i=0
  tf=$OUT/${TAG}-N${N}-${TS}-threads-${kind}-pair${pair}.txt
  tmp=$OUT/.PS-tmp-${TAG}-${N}-${kind}-${pair}
  t0=$(main_ticks); tt0=$(tree_ticks); th0=$(thread_ticks); m0=$(mem)
  : > "$tf"
  timeout 900 $SSH "$cmd" > "$tmp" 2>&1 &
  sp=$!
  if [ "$do_sample" = 1 ]; then
    while kill -0 "$sp" 2>/dev/null && [ "$i" -lt 25 ]; do
      i=$((i+1)); sample_once "$i" >> "$tf"
      kill -0 "$sp" 2>/dev/null && sleep 0.2
    done
    echo "-- samples=$i still_running_at_last_sample=$(kill -0 "$sp" 2>/dev/null && echo yes || echo no)" >> "$tf"
  fi
  wait "$sp"; rc=$?
  t1=$(main_ticks); tt1=$(tree_ticks); th1=$(thread_ticks); m1=$(mem)
  out=$(tr '\n' ' ' < "$tmp")
  gw=$(echo "$out" | sed -n 's/.*GUEST_WALL_NS \([0-9][0-9]*\).*/\1/p')
  printf 'REP n=%s k=%s pair=%s kind=%s timed=%s main_ticks=%s tree_ticks=%s mem_before_kb=%s mem_after_kb=%s rc=%s GUEST_WALL_NS=%s thread_delta=[%s] out=[%s]\n' \
    "$N" "$K" "$pair" "$kind" "$timed" "$((t1-t0))" "$((tt1-tt0))" "$m0" "$m1" "$rc" "${gw:-MISSING}" "$(delta "$th0" "$th1")" "$out" >> "$RAW"
  rm -f "$tmp"
  [ "$rc" = 0 ] && [ -n "${gw:-}" ] || { echo "BLOCK FAILED kind=$kind rc=$rc out=$out" >&2; }
}

A_CMD="t0=\$(date +%s%N); for i in \$(seq $K); do BENCH_CASES=int_single REP=10 /root/bench all >/dev/null & done; wait; t1=\$(date +%s%N); echo GUEST_WALL_NS \$((t1-t0))"
B_CMD="t0=\$(date +%s%N); BENCH_CASES=int_multi THREADS=$K REP=10 /root/bench all >/dev/null; t1=\$(date +%s%N); echo GUEST_WALL_NS \$((t1-t0))"
REF_CMD="t0=\$(date +%s%N); BENCH_CASES=int_single REP=10 /root/bench all >/dev/null; t1=\$(date +%s%N); echo GUEST_WALL_NS \$((t1-t0))"

# ---- boot this leg -------------------------------------------------------
uml4t stop umm >/dev/null 2>&1
uml4t config set umm resources.cpus "$N" >/dev/null || { echo "config set failed" >&2; exit 1; }
mboot=$(mem)
if [ "$mboot" -lt 1200000 ]; then
  echo "REFUSING boot N=$N: MemAvailable $mboot kB < 1200000 kB" >&2
  exit 1
fi
uml4t start umm > "$OUT/${TAG}-N${N}-${TS}-start.log" 2>&1 || { echo "start failed" >&2; tail -5 "$OUT/${TAG}-N${N}-${TS}-start.log" >&2; exit 1; }
smp=$(grep -a "smp: Brought up" "$HOME/.uml4t/instances/umm/console.log" | tail -1)
gnproc=$($SSH 'nproc' </dev/null 2>/dev/null)
hsha=$(sha256sum bench/bin/bench | awk '{print $1}')
gsha=$($SSH 'sha256sum /root/bench' </dev/null 2>/dev/null | awk '{print $1}')
{
  echo "leg=N$N k=$K reps=$REPS tag=$TAG ts=$TS"
  echo "date_utc=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "smp_line=$smp"
  echo "guest_nproc=$gnproc"
  echo "host_bin_sha256=$hsha"
  echo "guest_bin_sha256=$gsha"
  echo "mem_available_before_boot_kb=$mboot"
  echo "mem_available_after_boot_kb=$(mem)"
  echo "host_nproc=$(nproc) host_cpu_freqs_khz=$(cat /sys/devices/system/cpu/cpu*/cpufreq/scaling_cur_freq 2>/dev/null | tr '\n' ' ')"
} | tee "$BOOTREC"
[ "$gsha" = "$hsha" ] || { echo "SHA MISMATCH in guest" >&2; exit 1; }

PID=$(kpid)
if [ -z "${PID:-}" ]; then echo "no UML pid after boot" >&2; exit 1; fi

{
  echo "# PS phase3 process/thread scaling n=$N k=$K reps=$REPS tag=$TAG ts=$TS"
  echo "# date_utc=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "# uml_pid=$PID uml_threads=$(ls /proc/$PID/task | wc -l)"
  echo "# uml_cmdline=$(tr '\0' ' ' < "/proc/$PID/cmdline")"
  echo "# guest_nproc=$gnproc guest_kernel=$($SSH 'uname -r' </dev/null 2>/dev/null)"
  echo "# bench_sha256=$gsha"
  echo "# smp_line=$smp"
  echo "# mem_available_after_boot_kb=$(mem) host_ticks_before=$(main_ticks) tree_ticks_before=$(tree_ticks)"
  echo "# A_CMD=$A_CMD"
  echo "# B_CMD=$B_CMD"
  echo "# REF_CMD=$REF_CMD"
} > "$RAW"

# warmup pair (untimed)
run_block A "$A_CMD" 0 0 0
run_block B "$B_CMD" 0 0 0
# single-process single-thread references, before and after the timed pairs
run_block REF "$REF_CMD" ref-pre 1 0
for p in $(seq 1 "$REPS"); do
  if [ "$p" = 1 ]; then
    run_block A "$A_CMD" "$p" 1 1
  else
    run_block A "$A_CMD" "$p" 1 0
  fi
  run_block B "$B_CMD" "$p" 1 0
done
run_block REF "$REF_CMD" ref-post 1 0

{
  echo "# mem_available_after_suite_kb=$(mem) host_ticks_after=$(main_ticks) tree_ticks_after=$(tree_ticks)"
} >> "$RAW"

$SSH -O exit >/dev/null 2>&1
uml4t stop umm >/dev/null 2>&1
echo "# mem_available_after_stop_kb=$(mem)" >> "$RAW"
echo "$RAW"
