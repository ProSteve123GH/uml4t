#!/data/data/com.termux/files/usr/bin/bash
# Scratch diagnostic 2: is /proc tick accounting trustworthy on this host?
set -u
ROOT=/data/data/com.termux/files/home/uml4t
BIN=$ROOT/bench/bin/bench

echo "== host bench (known workload)"
for spec in "int_single 1" "int_single 10" "int_multi 1"; do
  set -- $spec
  case=$1 rep=$2
  if [ "$case" = int_multi ]; then
    BENCH_CASES=int_multi THREADS=4 REP=$rep "$BIN" all >/dev/null &
  else
    BENCH_CASES=$case REP=$rep "$BIN" all >/dev/null &
  fi
  p=$!
  t0=$(awk '{print $14+$15}' /proc/$p/stat 2>/dev/null)
  # process may finish quickly; sample until it exits
  while kill -0 "$p" 2>/dev/null; do
    t1=$(awk '{print $14+$15}' /proc/$p/stat 2>/dev/null)
    sleep 0.02
  done
  wait "$p" 2>/dev/null
  echo "$case rep=$rep last_ticks_read=$t1 (start=$t0)"
done

echo "== UML threads during one A block (4 procs)"
export SSH_ASKPASS="$PREFIX/tmp/askpass.sh" SSH_ASKPASS_REQUIRE=force DISPLAY=:0
CTL=$PREFIX/tmp/e1-ssh-mux
SSH="ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o PreferredAuthentications=password -o PubkeyAuthentication=no -o ControlMaster=auto -o ControlPath=$CTL -o ControlPersist=900 -p 2222 root@127.0.0.1"
pid=$(pgrep -f 'linux-bionic' | head -1)
$SSH 't0=$(date +%s%N); for i in 1 2 3 4; do BENCH_CASES=int_single REP=10 /root/bench all >/dev/null & done; wait; t1=$(date +%s%N); echo "A_WALL $((t1-t0))"' >/dev/null 2>&1 &
sp=$!
for s in 1 2 3; do
  echo "-- A sample $s"
  awk '{print "  tgid_stat utime="$14" stime="$15}' /proc/$pid/stat
  for t in /proc/$pid/task/*; do
    [ -d "$t" ] || continue
    awk -v tid="${t##*/}" '{print "  tid="tid" state="$3" utime="$14" stime="$15}' "$t/stat"
  done
  sleep 0.5
done
wait $sp

echo "== schedstat readability"
head -c 100 /proc/$pid/schedstat 2>&1; echo
head -c 100 /proc/$pid/task/*/schedstat 2>&1 | head -5
