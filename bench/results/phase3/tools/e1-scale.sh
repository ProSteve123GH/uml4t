#!/data/data/com.termux/files/usr/bin/bash
# Scratch diagnostic: validate host tick accounting at 1/2/4 parallel guest processes.
set -u
export SSH_ASKPASS="$PREFIX/tmp/askpass.sh" SSH_ASKPASS_REQUIRE=force DISPLAY=:0
CTL=$PREFIX/tmp/e1-ssh-mux
SSH="ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o PreferredAuthentications=password -o PubkeyAuthentication=no -o ControlMaster=auto -o ControlPath=$CTL -o ControlPersist=900 -p 2222 root@127.0.0.1"
pid=$(pgrep -f 'linux-bionic' | head -1)
echo "pgrep matches: $(pgrep -f 'linux-bionic' | tr '\n' ' ')"
echo "using uml pid: $pid"
for k in 1 2 4; do
  t0=$(awk '{print $14+$15}' /proc/$pid/stat)
  if [ "$k" = 1 ]; then
    out=$($SSH 't0=$(date +%s%N); BENCH_CASES=int_single REP=10 /root/bench all >/dev/null; t1=$(date +%s%N); echo "GUEST_WALL_NS $((t1-t0))"' 2>/dev/null)
  elif [ "$k" = 2 ]; then
    out=$($SSH 't0=$(date +%s%N); for i in 1 2; do BENCH_CASES=int_single REP=10 /root/bench all >/dev/null & done; wait; t1=$(date +%s%N); echo "GUEST_WALL_NS $((t1-t0))"' 2>/dev/null)
  else
    out=$($SSH 't0=$(date +%s%N); for i in 1 2 3 4; do BENCH_CASES=int_single REP=10 /root/bench all >/dev/null & done; wait; t1=$(date +%s%N); echo "GUEST_WALL_NS $((t1-t0))"' 2>/dev/null)
  fi
  t1=$(awk '{print $14+$15}' /proc/$pid/stat)
  echo "procs=$k host_ticks=$((t1-t0)) $out"
done
# host-side sanity: busy loop for ~2 s
bash -c 'end=$((SECONDS+2)); while [ $SECONDS -lt $end ]; do :; done' &
bp=$!
sleep 2
echo "host busy loop ~2s ticks: $(awk '{print $14+$15}' /proc/$bp/stat)"
kill "$bp" 2>/dev/null
wait "$bp" 2>/dev/null
