#!/data/data/com.termux/files/usr/bin/bash
# E1 (Phase 3): processes vs threads at N vCPUs on the umm guest.
# Tests H1: per-mm stub turnstile serializes threads of one guest process.
# usage: e1.sh <N> [pairs] [tag]
# Saves raw output to bench/results/phase3/E1-<tag>-N<N>-<ts>.txt
# Existing results are never overwritten (unique timestamped names).
set -u
N=${1:?usage: e1.sh <N> [pairs] [tag]}
PAIRS=${2:-5}
TAG=${3:-e1}
ROOT=/data/data/com.termux/files/home/uml4t
OUT=$ROOT/bench/results/phase3
TS=$(date -u +%Y%m%d-%H%M%S)
RAW=$OUT/E1-${TAG}-N${N}-${TS}.txt
cd "$ROOT" || exit 1
mkdir -p "$OUT"
export SSH_ASKPASS="$PREFIX/tmp/askpass.sh" SSH_ASKPASS_REQUIRE=force DISPLAY=:0
MUX=$PREFIX/tmp/e1-ssh-mux
SSH="ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o PreferredAuthentications=password -o PubkeyAuthentication=no -o ControlMaster=auto -o ControlPath=$MUX -o ControlPersist=900 -p 2222 root@127.0.0.1"

pid=$(pgrep -f 'linux-bionic' | head -1)
if [ -z "${pid:-}" ]; then echo "no UML pid" >&2; exit 1; fi
mem()   { awk '$1=="MemAvailable:"{print $2}' /proc/meminfo; }
ticks() { awk '{print $14+$15}' "/proc/$pid/stat"; }
# Guest userspace on this arm64 UML fork runs in uml-userspace stub children
# (their time lands in cutime/cstime when reaped), so total UML CPU = the
# process tree: main 4 fields + live children's 4 fields.
tree_ticks() {
  local total p f
  total=$(awk '{print $14+$15+$16+$17}' "/proc/$pid/stat")
  for p in $(pgrep -P "$pid"); do
    f=$(awk '{print $14+$15+$16+$17}' "/proc/$p/stat" 2>/dev/null) || continue
    total=$((total + f))
  done
  echo "$total"
}

sample_once() {
  echo "== sample $(date +%s.%N) mem_available_kb=$(mem)"
  echo "-- aggregate $(awk '{print "state="$3" utime="$14" stime="$15" threads="$20}' "/proc/$pid/stat")"
  for t in /proc/$pid/task/*; do
    [ -d "$t" ] || continue
    tid=${t##*/}
    echo "tid=$tid comm=$(cat "$t/comm" 2>/dev/null || echo '?') $(awk '{print "state="$3" utime="$14" stime="$15}' "$t/stat" 2>/dev/null) wchan=$(cat "$t/wchan" 2>/dev/null || echo '?')"
  done
}

# A: four separate processes, one int_single unit of work each, in parallel.
A_CMD='t0=$(date +%s%N); for i in 1 2 3 4; do BENCH_CASES=int_single REP=10 /root/bench all >/dev/null & done; wait; t1=$(date +%s%N); echo "GUEST_WALL_NS $((t1-t0))"'
# B: one process, four threads, same total work.
B_CMD='t0=$(date +%s%N); BENCH_CASES=int_multi THREADS=4 REP=10 /root/bench all >/dev/null; t1=$(date +%s%N); echo "GUEST_WALL_NS $((t1-t0))"'

# run_block <kind> <cmd> <sample 0|1> <pair> [timed 0|1]
run_block() {
  local kind=$1 cmd=$2 do_sample=$3 pair=$4 timed=${5:-1}
  local t0 m0 t1 m1 rc sp i=0 tf tmp
  tf=$OUT/E1-${TAG}-N${N}-${TS}-threads-${kind}-pair${pair}.txt
  tmp=$OUT/.E1-tmp-${TAG}-${kind}-${pair}
  t0=$(ticks); tt0=$(tree_ticks); m0=$(mem)
  : > "$tf"
  timeout 900 $SSH "$cmd" > "$tmp" 2>&1 &
  sp=$!
  if [ "$do_sample" = 1 ]; then
    while kill -0 "$sp" 2>/dev/null && [ "$i" -lt 5 ]; do
      i=$((i+1))
      sample_once >> "$tf"
      kill -0 "$sp" 2>/dev/null && sleep 1
    done
    echo "-- samples_taken=$i still_running_at_last_sample=$(kill -0 "$sp" 2>/dev/null && echo yes || echo no)" >> "$tf"
  fi
  wait "$sp"; rc=$?
  t1=$(ticks); tt1=$(tree_ticks); m1=$(mem)
  printf 'REP n=%s pair=%s kind=%s timed=%s host_ticks_main=%s host_ticks_tree=%s mem_before_kb=%s mem_after_kb=%s rc=%s %s\n' \
    "$N" "$pair" "$kind" "$timed" "$((t1-t0))" "$((tt1-tt0))" "$m0" "$m1" "$rc" "$(tr '\n' ' ' < "$tmp")" >> "$RAW"
  rm -f "$tmp"
}

{
  echo "# E1 processes-vs-threads n=$N pairs=$PAIRS tag=$TAG ts=$TS"
  echo "# date_utc=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "# uml_pid=$pid uml_threads=$(ls /proc/$pid/task | wc -l)"
  echo "# uml_cmdline=$(tr '\0' ' ' < "/proc/$pid/cmdline")"
  echo "# guest_nproc=$($SSH nproc 2>/dev/null) guest_kernel=$($SSH uname -r 2>/dev/null)"
  echo "# bench_sha256=$($SSH sha256sum /root/bench 2>/dev/null | awk '{print $1}')"
  echo "# mem_available_before_kb=$(mem) host_ticks_before=$(ticks) tree_ticks_before=$(tree_ticks)"
} > "$RAW"

# one untimed warmup pair
run_block A "$A_CMD" 0 0 0
run_block B "$B_CMD" 0 0 0

for p in $(seq 1 "$PAIRS"); do
  if [ "$p" = 1 ]; then
    run_block A "$A_CMD" 1 "$p"
  else
    run_block A "$A_CMD" 0 "$p"
  fi
  run_block B "$B_CMD" 1 "$p"
done

{
  echo "# mem_available_after_kb=$(mem) host_ticks_after=$(ticks) tree_ticks_after=$(tree_ticks)"
} >> "$RAW"

$SSH -O exit >/dev/null 2>&1
echo "$RAW"
