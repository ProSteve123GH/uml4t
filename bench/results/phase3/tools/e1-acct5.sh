#!/data/data/com.termux/files/usr/bin/bash
# Scratch diagnostic 5: does guest userspace CPU land in children (uml-userspace) / cutime+cstime?
set -u
export SSH_ASKPASS="$PREFIX/tmp/askpass.sh" SSH_ASKPASS_REQUIRE=force DISPLAY=:0
CTL=$PREFIX/tmp/e1-ssh-mux
SSH="ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o PreferredAuthentications=password -o PubkeyAuthentication=no -o ControlMaster=auto -o ControlPath=$CTL -o ControlPersist=900 -p 2222 root@127.0.0.1"
pid=$(pgrep -f 'linux-bionic' | head -1)

sum4() { awk '{print $14+$15+$16+$17}' /proc/$pid/stat; }
sum_children() { local s=0 p; for p in $(pgrep -P $pid); do s=$((s + $(awk '{print $14+$15+$16+$17}' /proc/$p/stat 2>/dev/null || echo 0))); done; echo $s; }

echo "now: utime+stime=$(awk '{print $14+$15}' /proc/$pid/stat) cutime+cstime=$(awk '{print $16+$17}' /proc/$pid/stat) children_sum=$(sum_children)"

for kind in A B; do
  if [ "$kind" = A ]; then
    cmd='t0=$(date +%s%N); for i in 1 2 3 4; do BENCH_CASES=int_single REP=10 /root/bench all >/dev/null & done; wait; t1=$(date +%s%N); echo "GUEST_WALL_NS $((t1-t0))"'
  else
    cmd='t0=$(date +%s%N); BENCH_CASES=int_multi THREADS=4 REP=10 /root/bench all >/dev/null; t1=$(date +%s%N); echo "GUEST_WALL_NS $((t1-t0))"'
  fi
  s0=$(sum4); c0=$(sum_children)
  # sample children while running
  $SSH "$cmd" >"$PREFIX/tmp/e1diag.out" 2>/dev/null &
  sp=$!
  samples=""
  for i in 1 2 3; do
    sleep 0.4
    kill -0 $sp 2>/dev/null || break
    ch=$(pgrep -P $pid | tr '\n' ',')
    st=""
    for p in $(pgrep -P $pid); do st="$st $p:$(awk '{print $3}' /proc/$p/stat 2>/dev/null)"; done
    samples="$samples [$i children=$ch states=$st]"
  done
  wait $sp
  s1=$(sum4); c1=$(sum_children)
  echo "kind=$kind $(cat "$PREFIX/tmp/e1diag.out")"
  echo "  ticks utime+stime delta=$((s1-s0)) (incl cutime+cstime) children_sum_delta=$((c1-c0))"
  echo "  samples:$samples"
done
