#!/bin/bash
# One grid leg: configure cpus + seccomp_spin, boot, verify, idle ticks,
# workload block (one ssh call), host process-tree ticks, MemAvailable, stop.
# usage: RUN_DIR=<run dir> leg.sh <LEG> <N> <V>
set -u
LEG=$1; N=$2; V=$3
REPO=/data/data/com.termux/files/home/uml4t
RUN=${RUN_DIR:?RUN_DIR must be set}
D=$RUN/$LEG
mkdir -p "$D"
export PATH="$REPO/rust/target/debug:$PATH"
export SSH_ASKPASS=${SSH_ASKPASS:-$PREFIX/tmp/askpass.sh} SSH_ASKPASS_REQUIRE=force DISPLAY=:0
SSH=(ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
  -o PreferredAuthentications=password -o PubkeyAuthentication=no \
  -o ConnectTimeout=10 -p 2222 root@127.0.0.1)
TICKS=$RUN/tree_ticks.sh
CONSOLE=$HOME/.uml4t/instances/umm/console.log
SHA=def8b54a2b212b662b871222c42f52359744c909ab5ab5323c9ae4042ee7b035
mem() { awk '$1=="MemAvailable:"{print $2}' /proc/meminfo; }
log() { echo "[$(date +%Y-%m-%dT%H:%M:%S%z)] $*" >> "$D/notes.txt"; }
fail() { log "FAIL: $*"; echo "FAIL: $*" >&2; exit 1; }

log "LEG $LEG N=$N seccomp_spin=$V start"
log "MemAvailable at leg start: $(mem) kB"
log "Battery/thermal/power telemetry: UNAVAILABLE on this device (no /sys/class/power_supply, dumpsys battery unavailable, thermal unreadable). seccomp_spin power impact cannot be measured directly; idle CPU ticks are the proxy."

# console offset, to grep only new bytes afterwards for OOM/LMK
[ -r "$CONSOLE" ] && stat -c %s "$CONSOLE" > "$D/console-offset.txt" || echo 0 > "$D/console-offset.txt"

# 1. stop umm if running; ensure ONE guest at a time
uml4t stop umm > "$D/stop-pre.log" 2>&1 || true
for i in $(seq 1 30); do pgrep -f linux-bionic >/dev/null || break; sleep 1; done
if pgrep -f linux-bionic >/dev/null; then pgrep -af linux-bionic > "$D/running-pids.txt"; fail "UML still running after stop"; fi

uml4t config set umm resources.cpus "$N" > "$D/config.log" 2>&1 || fail "config set resources.cpus"
uml4t config set umm backend.kernel_args "seccomp_spin=$V" >> "$D/config.log" 2>&1 || fail "config set backend.kernel_args"
uml4t config show umm > "$D/config-before-boot.txt" 2>&1

# memory gate: MemAvailable >= 1200000 kB before boot; re-check every 30 s, max 10 min
gate_start=$(date +%s)
while :; do
  m=$(mem)
  echo "$(date +%Y-%m-%dT%H:%M:%S%z) MemAvailable=$m kB" >> "$D/gate.log"
  [ "$m" -ge 1200000 ] && break
  elapsed=$(( $(date +%s) - gate_start ))
  if [ "$elapsed" -ge 600 ]; then fail "MemAvailable=$m kB below 1200000 for ${elapsed}s (10 min)"; fi
  sleep 30
done
log "gate passed: MemAvailable=$(mem) kB"

# 2. boot and verify
uml4t start umm > "$D/boot.log" 2>&1 || fail "uml4t start"
pid=$(pgrep -f linux-bionic | head -1)
[ -n "$pid" ] || fail "no UML pid after start"
echo "UML pid=$pid" > "$D/pid.txt"
tr '\0' ' ' < "/proc/$pid/cmdline" > "$D/argv.txt"
if grep -q -- "seccomp_spin=$V" "$D/argv.txt"; then log "argv contains seccomp_spin=$V"; else fail "seccomp_spin=$V not in UML argv"; fi

ok=0
for i in $(seq 1 30); do
  if "${SSH[@]}" 'true' >/dev/null 2>>"$D/ssh-stderr.txt"; then ok=1; break; fi
  sleep 2
done
[ "$ok" = 1 ] || fail "ssh not ready"
"${SSH[@]}" 'nproc; uname -r; sha256sum /root/bench' > "$D/guest-check.txt" 2>>"$D/ssh-stderr.txt" || fail "guest check ssh"
gn=$(head -1 "$D/guest-check.txt")
[ "$gn" = "$N" ] || fail "guest nproc=$gn != N=$N"
grep -q "$SHA" "$D/guest-check.txt" || fail "guest bench sha256 mismatch"
log "guest nproc=$gn, bench sha ok"

# 3. idle 30 s window: host kernel-process ticks
bash "$TICKS" "$pid" > "$D/idle-before.txt"
t0=$(date +%s.%N)
sleep 30
t1=$(date +%s.%N)
bash "$TICKS" "$pid" > "$D/idle-after.txt"
{ echo "window_start=$t0"; echo "window_end=$t1"; \
  echo "before: $(cat "$D/idle-before.txt")"; \
  echo "after: $(cat "$D/idle-after.txt")"; \
  echo "MemAvailable=$(mem)"; } > "$D/idle-ticks.txt"

# 4. workload block in ONE ssh call
REMOTE='echo "## sys_sys"; for i in 1 2 3 4 5; do MIX=sys_sys BENCH_CASES=thread_mix REP=1 BENCH_WORK=/tmp/bw /root/bench all; done; echo "## cpu_sys"; MIX=cpu_sys BENCH_CASES=thread_mix REP=1 BENCH_WORK=/tmp/bw /root/bench all; echo "## pipe_pingpong"; BENCH_CASES=pipe_pingpong REP=3 BENCH_WORK=/tmp/bw /root/bench all; echo "## done"'
bash "$TICKS" "$pid" > "$D/work-before.txt"
echo "MemAvailable=$(mem)" >> "$D/work-before.txt"
"${SSH[@]}" "$REMOTE" > "$D/workloads.txt" 2> "$D/workloads-ssh-stderr.txt"
ssh_rc=$?
bash "$TICKS" "$pid" > "$D/work-after.txt"
echo "MemAvailable=$(mem)" >> "$D/work-after.txt"
echo "ssh exit=$ssh_rc" >> "$D/work-before.txt"
echo "ssh exit=$ssh_rc" >> "$D/work-after.txt"
log "workload ssh exit=$ssh_rc"
[ "$ssh_rc" -eq 0 ] || fail "workload ssh failed rc=$ssh_rc"
grep -q '## done' "$D/workloads.txt" || fail "workload block did not complete"
"${SSH[@]}" 'true' >/dev/null 2>&1 || fail "guest dead after workload"
log "guest alive after workload"

# 5. stop and check console for OOM/LMK
uml4t stop umm > "$D/stop.log" 2>&1
stop_rc=$?
for i in $(seq 1 30); do pgrep -f linux-bionic >/dev/null || break; sleep 1; done
pgrep -f linux-bionic >/dev/null && fail "UML still running after stop (rc=$stop_rc)"
off=$(cat "$D/console-offset.txt")
if [ -r "$CONSOLE" ]; then
  tail -c +$((off + 1)) "$CONSOLE" | grep -iE 'out of memory|oom-kill|killed process|oom_reaper' > "$D/console-oom.txt" || true
else
  echo "console log unreadable" > "$D/console-oom.txt"
fi
if [ -s "$D/console-oom.txt" ]; then log "OOM/LMK messages in console: $(wc -l < "$D/console-oom.txt") lines"; else log "no OOM/LMK messages in console"; fi
log "stopped umm (rc=$stop_rc); MemAvailable=$(mem) kB"
log "LEG $LEG done"
