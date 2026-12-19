#!/data/data/com.termux/files/usr/bin/bash
# Scratch diagnostic 3: where does guest CPU time show up?
set -u
ROOT=/data/data/com.termux/files/home/uml4t
BIN=$ROOT/bench/bin/bench
export SSH_ASKPASS="$PREFIX/tmp/askpass.sh" SSH_ASKPASS_REQUIRE=force DISPLAY=:0
CTL=$PREFIX/tmp/e1-ssh-mux
SSH="ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o PreferredAuthentications=password -o PubkeyAuthentication=no -o ControlMaster=auto -o ControlPath=$CTL -o ControlPersist=900 -p 2222 root@127.0.0.1"
pid=$(pgrep -f 'linux-bionic' | head -1)

echo "== host multithread accounting sanity (int_multi THREADS=4 REP=10)"
BENCH_CASES=int_multi THREADS=4 REP=10 "$BIN" all >/dev/null &
p=$!
t0=$(awk '{print $14+$15}' /proc/$p/stat)
wait $p
# process is gone after wait; sample just before exit is racy, so instead use bash time
{ time BENCH_CASES=int_multi THREADS=4 REP=10 "$BIN" all >/dev/null ; } 2>&1 | grep real

echo "== host 4 parallel processes accounting sanity"
t0=$(awk '{print $14+$15}' /proc/$pid/stat)
h0=$(date +%s%N)
for i in 1 2 3 4; do BENCH_CASES=int_single REP=10 "$BIN" all >/dev/null & done
wait
h1=$(date +%s%N)
t1=$(awk '{print $14+$15}' /proc/$pid/stat)
echo "UML pid ticks delta during HOST 4-proc bench (should be ~0): $((t1-t0)) host_wall_ns=$((h1-h0))"

echo "== single guest process: host wall vs guest wall vs UML ticks"
t0=$(awk '{print $14+$15}' /proc/$pid/stat)
h0=$(date +%s%N)
out=$($SSH 't0=$(date +%s%N); BENCH_CASES=int_single REP=10 /root/bench all >/dev/null; t1=$(date +%s%N); echo "GUEST_WALL_NS $((t1-t0))"' 2>/dev/null)
h1=$(date +%s%N)
t1=$(awk '{print $14+$15}' /proc/$pid/stat)
echo "host_wall_ns=$((h1-h0)) uml_ticks=$((t1-t0)) $out"

echo "== schedstat deltas of UML threads during one A block"
declare -A before after
for t in /proc/$pid/task/*; do
  [ -d "$t" ] || continue
  before[${t##*/}]=$(awk '{print $1}' "$t/schedstat" 2>/dev/null)
done
$SSH 't0=$(date +%s%N); for i in 1 2 3 4; do BENCH_CASES=int_single REP=10 /root/bench all >/dev/null & done; wait; t1=$(date +%s%N); echo "A_GUEST_WALL_NS $((t1-t0))"' 2>/dev/null
for t in /proc/$pid/task/*; do
  [ -d "$t" ] || continue
  tid=${t##*/}
  after=$(awk '{print $1}' "$t/schedstat" 2>/dev/null)
  echo "tid=$tid schedstat_runtime_delta_ns=$((after - ${before[$tid]:-0}))"
done

echo "== /proc/stat host-wide around one A block"
if head -1 /proc/stat >/dev/null 2>&1; then
  c0=$(awk '/^cpu /{print $2+$3+$4+$5+$6+$7+$8+$9+$10}' /proc/stat)
  $SSH 't0=$(date +%s%N); for i in 1 2 3 4; do BENCH_CASES=int_single REP=10 /root/bench all >/dev/null & done; wait; t1=$(date +%s%N); echo "A_GUEST_WALL_NS $((t1-t0))"' 2>/dev/null
  c1=$(awk '/^cpu /{print $2+$3+$4+$5+$6+$7+$8+$9+$10}' /proc/stat)
  echo "host /proc/stat total jiffies during A: $((c1-c0))"
else
  echo "/proc/stat unreadable"
fi

echo "== top processes by CPU time after A"
ps -eLo pid,tid,time,comm --sort=-time 2>/dev/null | head -8
