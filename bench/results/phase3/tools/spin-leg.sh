#!/data/data/com.termux/files/usr/bin/bash
# One seccomp_spin measurement leg on the umm guest (Phase 3 Workstream C).
# usage: spin-leg.sh <LABEL> <SPIN_VALUE>
# Saves raw files under bench/results/phase3/spin-<LABEL>-*.
set -u
LABEL=${1:?usage: spin-leg.sh <LABEL> <SPIN_VALUE>}
VALUE=${2:?usage: spin-leg.sh <LABEL> <SPIN_VALUE>}
ROOT=/data/data/com.termux/files/home/uml4t
OUT=$ROOT/bench/results/phase3
TS=$(date -u +%Y%m%d-%H%M%S)
cd "$ROOT" || exit 1
export PATH="$ROOT/rust/target/debug:$PATH"
export SSH_ASKPASS="$PREFIX/tmp/askpass.sh" SSH_ASKPASS_REQUIRE=force DISPLAY=:0
export GUEST_RUNNER='ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o PreferredAuthentications=password -o PubkeyAuthentication=no -p 2222 root@127.0.0.1'
BENCH_CASES=syscall_getpid,syscall_open_close,pipe_pingpong,fork_exec,int_single,memcpy_bw

mem() { awk '$1=="MemAvailable:"{print $2}' /proc/meminfo; }

note=$OUT/spin-$LABEL-notes-$TS.txt
: > "$note"
say() { echo "$*" | tee -a "$note"; }

say "leg=$LABEL spin=$VALUE date=$(date -u +%Y-%m-%dT%H:%M:%SZ)"

# --- stop if running, configure, boot -------------------------------------
uml4t stop umm >/dev/null 2>&1 || true
uml4t config set umm backend.kernel_args "seccomp_spin=$VALUE" >> "$note" 2>&1 || { say "FATAL config set failed"; exit 2; }
say "configured_kernel_args=$(uml4t config show umm | sed -n 's/^kernel_args=//p')"

# memory gate: MemAvailable >= 1200000 kB before this boot (poll up to 60 s)
ok=0 m=0
for i in $(seq 1 12); do
  m=$(mem)
  if [ "$m" -ge 1200000 ]; then ok=1; break; fi
  sleep 5
done
say "mem_available_before_boot_kb=$m gate=$([ "$ok" = 1 ] && echo pass || echo FAIL)"
[ "$ok" = 1 ] || { say "REFUSING boot: MemAvailable $m kB < 1200000 kB"; exit 3; }

console=$HOME/.uml4t/instances/umm/console.log
con_off=$(wc -c < "$console" 2>/dev/null || echo 0)

uml4t start umm > "$OUT/spin-$LABEL-boot-$TS.log" 2>&1 || { say "FATAL start failed"; tail -5 "$OUT/spin-$LABEL-boot-$TS.log" >> "$note"; exit 4; }

pid=$(pgrep -f '^/data/data/com.termux/files/home/.uml4t/bin/linux-bionic' | awk '{print $1}' | head -1)
[ -n "${pid:-}" ] || { say "FATAL no UML pid after start"; exit 5; }
argv=$(tr '\0' ' ' < "/proc/$pid/cmdline")
say "uml_pid=$pid"
say "uml_cmdline=$argv"
seen=$(pgrep -af '^/data/data/com.termux/files/home/.uml4t/bin/linux-bionic' | grep -o 'seccomp_spin=[0-9]*' | head -1)
say "verified_running_arg=${seen:-<none>}"
if [ "$seen" != "seccomp_spin=$VALUE" ]; then
  say "WARN: running arg mismatch (expected seccomp_spin=$VALUE) - marking leg INVALID"
  echo "invalid-arg-mismatch" > "$OUT/spin-$LABEL-status-$TS.txt"
fi
say "smp_line=$(grep -a 'smp: Brought up' "$console" 2>/dev/null | tail -1)"

# wait for ssh
ssh_ok=0
for i in $(seq 1 30); do
  if $GUEST_RUNNER true </dev/null >/dev/null 2>&1; then ssh_ok=1; break; fi
  sleep 1
done
say "ssh_ready=$ssh_ok"
[ "$ssh_ok" = 1 ] || { say "FATAL ssh not reachable"; exit 6; }
guest_sha=$($GUEST_RUNNER 'sha256sum /root/bench 2>/dev/null' </dev/null | awk '{print $1}')
host_sha=$(sha256sum bench/bin/bench | awk '{print $1}')
say "host_bin_sha256=$host_sha"
say "guest_bin_sha256=${guest_sha:-missing}"
if [ "$guest_sha" != "$host_sha" ]; then
  say "redeploying /root/bench from bench/bin/bench"
  $GUEST_RUNNER 'cat > /root/bench && chmod +x /root/bench' < bench/bin/bench || { say "FATAL deploy failed"; exit 7; }
  guest_sha=$($GUEST_RUNNER 'sha256sum /root/bench' </dev/null | awk '{print $1}')
  say "guest_bin_sha256_after_deploy=$guest_sha"
  [ "$guest_sha" = "$host_sha" ] || { say "FATAL sha mismatch after deploy"; exit 7; }
fi

# --- idle CPU over 30 s ----------------------------------------------------
tasksnap() { for t in /proc/$pid/task/*; do [ -d "$t" ] || continue; echo "tid=${t##*/} comm=$(cat $t/comm 2>/dev/null) $(awk '{print "state="$3" utime="$14" stime="$15}' $t/stat 2>/dev/null)"; done; }
t0=$(awk '{print $14+$15}' /proc/$pid/stat)
tasksnap > "$OUT/spin-$LABEL-idle-tasks-before-$TS.txt"
sleep 30
t1=$(awk '{print $14+$15}' /proc/$pid/stat)
tasksnap > "$OUT/spin-$LABEL-idle-tasks-after-$TS.txt"
say "idle_window_s=30 idle_ticks_utime_stime=$((t1 - t0))"
say "mem_available_after_idle_kb=$(mem)"

# --- targeted run, 5 reps, ONE ssh call; sample threads during pipe_pingpong rep 1
targeted=$OUT/spin-$LABEL-targeted-$TS.txt
t0=$(awk '{print $14+$15}' /proc/$pid/stat)
$GUEST_RUNNER "BENCH_CASES=$BENCH_CASES REP=5 BENCH_WORK=/root/benchwork /root/bench all" > "$targeted" 2>&1 &
suite_pid=$!
# the case immediately before pipe_pingpong in each rep is syscall_open_close
for i in $(seq 1 1200); do
  grep -q '^CASE syscall_open_close 1 ' "$targeted" 2>/dev/null && break
  sleep 0.1
done
bash "$OUT/tools/sample.sh" "$pid" 5 1 > "$OUT/spin-$LABEL-threads-$TS.txt" 2>&1
wait "$suite_pid"
suite_status=$?
t1=$(awk '{print $14+$15}' /proc/$pid/stat)
say "targeted_exit=$suite_status targeted_host_ticks=$((t1 - t0))"
say "targeted_file=$targeted"
say "mem_available_after_targeted_kb=$(mem)"

# --- stop -----------------------------------------------------------------
uml4t stop umm > "$OUT/spin-$LABEL-stop-$TS.log" 2>&1 || true
say "mem_available_after_stop_kb=$(mem)"
if [ -f "$console" ]; then
  tail -c +$((con_off + 1)) "$console" > "$OUT/spin-$LABEL-console-$TS.log" 2>/dev/null
  oom=$(grep -aiE 'out of memory|oom-kill|oom_reaper|killed process|lowmemorykiller|lmkd' "$OUT/spin-$LABEL-console-$TS.log" | head -5)
  say "console_oom_lines=${oom:-none}"
  panic=$(grep -aiE 'kernel panic|segfault with no mm' "$OUT/spin-$LABEL-console-$TS.log" | head -3)
  say "console_panic_lines=${panic:-none}"
else
  say "console log missing"
fi
say "leg_done=1"
