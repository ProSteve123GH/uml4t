#!/data/data/com.termux/files/usr/bin/bash
# One seccomp_spin attribution leg at cpus=4 (Phase 4 follow-up).
# usage: spin-leg2.sh <LABEL> <SPIN_VALUE>
# Saves raw files under bench/results/phase4/followup/.
set -u
LABEL=${1:?usage: spin-leg2.sh <LABEL> <SPIN_VALUE>}
VALUE=${2:?usage: spin-leg2.sh <LABEL> <SPIN_VALUE>}
ROOT=/data/data/com.termux/files/home/uml4t
OUT=$ROOT/bench/results/phase4/followup
TS=$(date -u +%Y%m%d-%H%M%S)
cd "$ROOT" || exit 1
export PATH="$ROOT/rust/target/debug:$PATH"
export SSH_ASKPASS="$PREFIX/tmp/askpass.sh" SSH_ASKPASS_REQUIRE=force DISPLAY=:0
export GUEST_RUNNER='ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o PreferredAuthentications=password -o PubkeyAuthentication=no -p 2222 root@127.0.0.1'
UML_BIN=$HOME/.uml4t/bin/linux-bionic

mem() { awk '$1=="MemAvailable:"{print $2}' /proc/meminfo; }

note=$OUT/spin-$LABEL-notes-$TS.txt
: > "$note"
say() { echo "$*" | tee -a "$note"; }

# host process-tree CPU: every thread utime+stime plus reaped children cutime/cstime
tree_ticks() {
  local pid=$1 total=0 f t
  for t in /proc/$pid/task/*; do
    [ -d "$t" ] || continue
    f=$(awk '{print $14+$15+$16+$17}' "$t/stat" 2>/dev/null) || continue
    total=$((total + ${f:-0}))
  done
  echo "$total"
}
# live descendant processes (stub_exe children), utime+stime, recursive
desc_ticks() {
  local p=$1 total=0 c f
  for c in $(pgrep -P "$p" 2>/dev/null); do
    f=$(awk '{print $14+$15}' "/proc/$c/stat" 2>/dev/null) || f=0
    total=$((total + ${f:-0}))
    total=$((total + $(desc_ticks "$c")))
  done
  echo "$total"
}
snap() { # snap <tag> : prints and records full tree snapshot
  # cutime/cstime are thread-group-wide (verified: identical in every thread),
  # so they are counted ONCE from the leader, not summed over threads.
  local pid=$1 tag=$2 tt rt lt nt
  tt=0 rt=0 nt=0
  local t f
  for t in /proc/$pid/task/*; do
    [ -d "$t" ] || continue
    nt=$((nt + 1))
    f=$(awk '{print $14+$15}' "$t/stat" 2>/dev/null) || continue
    tt=$((tt + ${f:-0}))
  done
  rt=$(awk '{print $16+$17}' "/proc/$pid/stat" 2>/dev/null || echo 0)
  lt=$(desc_ticks "$pid")
  say "tree_snapshot tag=$tag nthreads=$nt threads_ticks=$tt reaped_children_ticks_once=$rt live_desc_ticks=$lt total=$((tt+rt+lt))"
  for t in /proc/$pid/task/*; do
    [ -d "$t" ] || continue
    say "  task ${t##*/} comm=$(cat "$t/comm" 2>/dev/null) stat14-17=$(awk '{print $14,$15,$16,$17}' "$t/stat" 2>/dev/null)"
  done
}

say "leg=$LABEL spin=$VALUE date=$(date -u +%Y-%m-%dT%H:%M:%SZ)"

# --- stop if running, configure -------------------------------------------
uml4t stop umm >/dev/null 2>&1 || true
uml4t config set umm backend.kernel_args "seccomp_spin=$VALUE" >> "$note" 2>&1 || { say "FATAL config set failed"; exit 2; }
say "configured_kernel_args=$(uml4t config show umm | sed -n 's/^kernel_args=//p')"
say "configured_cpus=$(uml4t config show umm | sed -n 's/^cpus=//p')"

# --- memory gate: MemAvailable >= 1200000 kB before this boot (poll up to 180 s)
ok=0 m=0
for i in $(seq 1 36); do
  m=$(mem)
  if [ "$m" -ge 1200000 ]; then ok=1; break; fi
  sleep 5
done
say "mem_available_before_boot_kb=$m gate=$([ "$ok" = 1 ] && echo pass || echo FAIL)"
[ "$ok" = 1 ] || { say "REFUSING boot: MemAvailable $m kB < 1200000 kB"; exit 3; }

console=$HOME/.uml4t/instances/umm/console.log
con_off=$(wc -c < "$console" 2>/dev/null || echo 0)

# --- boot -----------------------------------------------------------------
uml4t start umm > "$OUT/spin-$LABEL-boot-$TS.log" 2>&1 || { say "FATAL start failed"; tail -5 "$OUT/spin-$LABEL-boot-$TS.log" >> "$note"; exit 4; }

pid=$(pgrep -f "^$UML_BIN" | head -1)
[ -n "${pid:-}" ] || { say "FATAL no UML pid after start"; exit 5; }
argv=$(tr '\0' ' ' < "/proc/$pid/cmdline")
seen=$(echo "$argv" | grep -o 'seccomp_spin=[0-9]*' | head -1)
say "uml_pid=$pid"
say "uml_cmdline=$argv"
say "verified_running_arg=${seen:-<none>}"
if [ "$seen" != "seccomp_spin=$VALUE" ]; then
  say "WARN: running arg mismatch (expected seccomp_spin=$VALUE) - marking leg INVALID"
  echo "invalid-arg-mismatch" > "$OUT/spin-$LABEL-status-$TS.txt"
fi
say "smp_line=$(grep -a 'smp: Brought up' "$console" 2>/dev/null | tail -1)"

ssh_ok=0
for i in $(seq 1 60); do
  if $GUEST_RUNNER true </dev/null >/dev/null 2>&1; then ssh_ok=1; break; fi
  sleep 1
done
say "ssh_ready=$ssh_ok"
[ "$ssh_ok" = 1 ] || { say "FATAL ssh not reachable"; exit 6; }
say "guest_nproc=$($GUEST_RUNNER nproc </dev/null 2>&1)"
host_sha=$(sha256sum bench/bin/bench | awk '{print $1}')
guest_sha=$($GUEST_RUNNER 'sha256sum /root/bench 2>/dev/null' </dev/null | awk '{print $1}')
say "host_bin_sha256=$host_sha"
say "guest_bin_sha256=${guest_sha:-missing}"
if [ "$guest_sha" != "$host_sha" ]; then
  say "redeploying /root/bench from bench/bin/bench"
  $GUEST_RUNNER 'cat > /root/bench && chmod +x /root/bench' < bench/bin/bench || { say "FATAL deploy failed"; exit 7; }
  guest_sha=$($GUEST_RUNNER 'sha256sum /root/bench' </dev/null | awk '{print $1}')
  say "guest_bin_sha256_after_deploy=$guest_sha"
  [ "$guest_sha" = "$host_sha" ] || { say "FATAL sha mismatch after deploy"; exit 7; }
fi
say "mem_available_after_boot_kb=$(mem)"
snap "$pid" after-boot

# --- 3 sys_sys reps in one ssh call --------------------------------------
targeted=$OUT/spin-$LABEL-sys_sys-3rep-$TS.txt
say "targeted_cmd=for r in 1 2 3; do MIX=sys_sys BENCH_CASES=thread_mix REP=1 BENCH_WORK=/root/benchwork /root/bench all; done"
$GUEST_RUNNER 'for r in 1 2 3; do MIX=sys_sys BENCH_CASES=thread_mix REP=1 BENCH_WORK=/root/benchwork /root/bench all; done' > "$targeted" 2>&1
say "targeted_exit=$? targeted_file=$targeted"
say "mem_available_after_targeted_kb=$(mem)"

# --- one sys_sys rep sampled 5x1s ----------------------------------------
sample_run=$OUT/spin-$LABEL-sys_sys-sampledrep-$TS.txt
$GUEST_RUNNER 'MIX=sys_sys BENCH_CASES=thread_mix REP=1 BENCH_WORK=/root/benchwork /root/bench all' > "$sample_run" 2>&1 &
spid=$!
sleep 0.4
bash "$OUT/tools/sample.sh" "$pid" 5 1 > "$OUT/spin-$LABEL-threads-$TS.txt" 2>&1
wait "$spid"
say "sampledrep_exit=$? sampledrep_file=$sample_run threads_file=$OUT/spin-$LABEL-threads-$TS.txt"
say "mem_available_after_sampledrep_kb=$(mem)"

# --- one cpu_sys rep for context ----------------------------------------
cpu_sys=$OUT/spin-$LABEL-cpu_sys-1rep-$TS.txt
$GUEST_RUNNER 'MIX=cpu_sys BENCH_CASES=thread_mix REP=1 BENCH_WORK=/root/benchwork /root/bench all' > "$cpu_sys" 2>&1
say "cpu_sys_exit=$? cpu_sys_file=$cpu_sys"
say "mem_available_after_cpu_sys_kb=$(mem)"
snap "$pid" after-runs

# --- stop and post-mortem ------------------------------------------------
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
