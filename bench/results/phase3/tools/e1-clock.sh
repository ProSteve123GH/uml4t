#!/data/data/com.termux/files/usr/bin/bash
# Scratch diagnostic 4: is guest time real time under parallel load?
set -u
ROOT=/data/data/com.termux/files/home/uml4t
BIN=$ROOT/bench/bin/bench
export SSH_ASKPASS="$PREFIX/tmp/askpass.sh" SSH_ASKPASS_REQUIRE=force DISPLAY=:0
CTL=$PREFIX/tmp/e1-ssh-mux
SSH="ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o PreferredAuthentications=password -o PubkeyAuthentication=no -o ControlMaster=auto -o ControlPath=$CTL -o ControlPersist=900 -p 2222 root@127.0.0.1"

echo "== test 1: guest sleep 2 without load"
h0=$(date +%s%N)
out=$($SSH 't0=$(date +%s%N); sleep 2; t1=$(date +%s%N); echo "GUEST_DELTA_NS $((t1-t0))"' 2>/dev/null)
h1=$(date +%s%N)
echo "host_wall_ns=$((h1-h0)) $out"

echo "== test 2: guest sleep 2 while 4 guest CPU burners run"
# start 4 long bench runs in background guest sessions (each a separate ssh, on the mux)
for i in 1 2 3 4; do
  $SSH 'BENCH_CASES=int_single REP=100 /root/bench all >/dev/null' >/dev/null 2>&1 &
done
sleep 1
h0=$(date +%s%N)
out=$($SSH 't0=$(date +%s%N); sleep 2; t1=$(date +%s%N); echo "GUEST_DELTA_NS $((t1-t0))"' 2>/dev/null)
h1=$(date +%s%N)
echo "host_wall_ns=$((h1-h0)) $out"
wait

echo "== test 3: host bench wall alone vs during guest A block"
bw() { local a b; a=$(date +%s%N); BENCH_CASES=int_single REP=10 "$BIN" all >/dev/null; b=$(date +%s%N); echo $((b-a)); }
alone1=$(bw); alone2=$(bw)
$SSH 'for i in 1 2 3 4; do BENCH_CASES=int_single REP=30 /root/bench all >/dev/null & done; wait' >/dev/null 2>&1 &
gp=$!
sleep 0.5
during1=$(bw); during2=$(bw)
wait $gp
echo "host bench wall alone_ns=$alone1,$alone2 during_guestA_ns=$during1,$during2"

echo "== host nproc: $(nproc)"
