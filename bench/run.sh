#!/usr/bin/env bash
# UML4T benchmark harness.
#
#   bench/run.sh host [reps]
#   bench/run.sh guest <instance> [reps]
#   bench/run.sh compiled-host [reps]
#   bench/run.sh compiled-guest <instance> [reps]
#   bench/run.sh compare <file-a> <file-b>
#
# Host mode runs bench/suite.sh locally. Guest mode assembles the whole suite
# into ONE command and runs it through a single `uml4t exec` call (per-case
# exec would be far too slow), then parses the CASE lines on the host side.
#
# The compiled-* modes run the static binary from bench/bin/bench instead of
# the shell suite. Build it first with bench/build.sh; for compiled-guest the
# same binary must already be in the guest at $BENCH_GUEST_BIN.
#
# Env overrides:
#   GUEST_RUNNER      command prefix used instead of "uml4t exec <instance>".
#                     It is split on whitespace (no shell quoting) and the
#                     suite is appended as ONE argument. Example:
#                       GUEST_RUNNER='ssh root@192.168.1.50' bench/run.sh guest umm
#                     If the runner does not interpret its argument as a
#                     shell command, add a shell: 'uml4t exec umm bash -c'.
#   BENCH_MIN_MEM_KB  minimum MemAvailable in kB for guest runs (default 900000)
#   BENCH_HOST_WORK   host scratch dir (default $HOME/benchwork)
#   BENCH_GUEST_WORK  guest scratch dir (default /root/benchwork)
#   BENCH_GUEST_BIN   compiled binary inside the guest (default /root/bench)
#   BENCH_THREADS     THREADS for int_multi (default: min(nproc, 8) in guest/host)
#   BENCH_UML_PATTERN pgrep pattern for UML kernels (default linux-bionic)
#   BENCH_TIMESTAMP   fixed timestamp for result file names (default: now)

set -u

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
SUITE="$HERE/suite.sh"
COMPILED_BIN="$HERE/bin/bench"
RESULTS="$HERE/results"
DEFAULT_REPS=3
HOST_WORK=${BENCH_HOST_WORK:-"$HOME/benchwork"}
GUEST_WORK=${BENCH_GUEST_WORK:-/root/benchwork}
GUEST_BIN=${BENCH_GUEST_BIN:-/root/bench}
MIN_MEM_KB=${BENCH_MIN_MEM_KB:-900000}
UML_PATTERN=${BENCH_UML_PATTERN:-linux-bionic}
TS=${BENCH_TIMESTAMP:-$(date +%Y%m%d-%H%M%S)}

usage() {
  cat >&2 <<EOF
usage:
  $0 host [reps]
  $0 guest <instance> [reps]
  $0 compiled-host [reps]
  $0 compiled-guest <instance> [reps]
  $0 compare <file-a> <file-b>
EOF
  exit 2
}

mem_available_kb() {
  awk '$1 == "MemAvailable:" { print $2 }' /proc/meminfo
}

emit_header() { # <mode> <reps> [instance] [runner] [work]
  local mode=$1 reps=$2 instance=${3:-} runner=${4:-} work=${5:-}
  echo "# uml4t benchmark results"
  echo "# mode: $mode"
  if [ -n "$instance" ]; then echo "# instance: $instance"; fi
  if [ -n "$runner" ]; then echo "# runner: $runner"; fi
  if [ -n "$work" ]; then echo "# work: $work"; fi
  echo "# timestamp: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "# uname: $(uname -sr)"
  echo "# nproc: $(nproc 2>/dev/null || echo unknown)"
  echo "# mem_available_kb: $(mem_available_kb)"
  echo "# reps: $reps"
}

suite_digest() {
  echo "# suite_sha256: $(sha256sum "$SUITE" | awk '{ print $1 }')"
}

binary_digest() { # [label]
  local label=${1:-binary_sha256}
  if [ -f "$COMPILED_BIN" ]; then
    echo "# $label: $(sha256sum "$COMPILED_BIN" | awk '{ print $1 }')"
  else
    echo "# $label: unknown"
  fi
}

check_reps() {
  case "$1" in
    ''|*[!0-9]*) echo "reps must be a positive integer, got '$1'" >&2; exit 2 ;;
  esac
  if [ "$1" -lt 1 ]; then echo "reps must be >= 1" >&2; exit 2; fi
}

# ------------------------------------------------------------------- host ----

cmd_host() {
  local reps=${1:-$DEFAULT_REPS} out status
  check_reps "$reps"
  mkdir -p "$RESULTS"
  out="$RESULTS/host-$TS.txt"
  {
    emit_header host "$reps" "" "" "$HOST_WORK"
    suite_digest
    REPS=$reps WORK=$HOST_WORK bash "$SUITE"
  } > "$out"
  status=$?
  cat "$out"
  echo "# wrote $out" >&2
  return $status
}

# ---------------------------------------------------------- guest helpers ----

guest_guard() { # <instance>
  local mem count

  mem=$(mem_available_kb)
  if [ "${mem:-0}" -lt "$MIN_MEM_KB" ]; then
    echo "refusing guest run: MemAvailable ${mem:-unknown} kB < required ${MIN_MEM_KB} kB" >&2
    exit 1
  fi

  if ! command -v pgrep >/dev/null 2>&1; then
    echo "refusing guest run: pgrep not found; cannot check for a running UML kernel" >&2
    exit 1
  fi
  count=$(pgrep -f "$UML_PATTERN" 2>/dev/null | wc -l)
  if [ "$count" -gt 1 ]; then
    echo "refusing guest run: $count processes match '$UML_PATTERN' (more than one UML kernel)" >&2
    pgrep -af "$UML_PATTERN" >&2 || true
    exit 1
  fi
  if [ "$count" -eq 0 ]; then
    echo "warning: no UML kernel process matches '$UML_PATTERN'; 'uml4t exec' may fail or boot on demand" >&2
  fi
}

RUNNER=()
RUNNER_DESC=

resolve_runner() { # <instance>
  local instance=$1

  if [ -n "${GUEST_RUNNER:-}" ]; then
    read -r -a RUNNER <<< "$GUEST_RUNNER"
    RUNNER_DESC=$GUEST_RUNNER
  else
    if ! command -v uml4t >/dev/null 2>&1; then
      echo "uml4t not found in PATH and GUEST_RUNNER is not set" >&2
      exit 1
    fi
    RUNNER=(uml4t exec "$instance")
    RUNNER_DESC="uml4t exec $instance"
  fi
}

# ------------------------------------------------------------------ guest ----

cmd_guest() {
  local instance=${1:-} reps=${2:-$DEFAULT_REPS} out status cmd payload b64
  [ -n "$instance" ] || usage
  check_reps "$reps"

  if [ ! -f "$SUITE" ]; then
    echo "refusing guest run: benchmark suite not found at $SUITE" >&2
    exit 1
  fi

  guest_guard "$instance"
  resolve_runner "$instance"

  # ONE command, ONE line: the default `uml4t exec` runner is a line
  # protocol and would execute only the first line of a multi-line script.
  # The payload (env prefix + complete suite) is base64-encoded and decoded
  # in the guest, so every runner that accepts a single shell command works.
  # The variables are exported inside the decoded script: a bare assignment
  # line would not reach child processes.
  payload=$( { printf 'export REPS=%s WORK=%s\n' "$reps" "$GUEST_WORK"; cat "$SUITE"; } )
  b64=$(printf '%s' "$payload" | base64 | tr -d '\n')
  cmd=$(printf "printf '%%s' '%s' | base64 -d | bash" "$b64")

  mkdir -p "$RESULTS"
  out="$RESULTS/guest-$instance-$TS.txt"
  {
    emit_header guest "$reps" "$instance" "$RUNNER_DESC" "$GUEST_WORK"
    suite_digest
    "${RUNNER[@]}" "$cmd"
  } > "$out"
  status=$?
  cat "$out"
  echo "# wrote $out" >&2
  return $status
}

# --------------------------------------------------------------- compiled ----

cmd_compiled_host() {
  local reps=${1:-$DEFAULT_REPS} out status
  check_reps "$reps"
  if [ ! -x "$COMPILED_BIN" ]; then
    echo "no compiled binary at $COMPILED_BIN (run bench/build.sh first)" >&2
    exit 1
  fi
  mkdir -p "$RESULTS"
  out="$RESULTS/compiled-host-$TS.txt"
  {
    emit_header compiled-host "$reps" "" "" "$HOST_WORK"
    binary_digest
    echo "# threads: ${BENCH_THREADS:-auto}"
    REP=$reps THREADS=${BENCH_THREADS:-} BENCH_WORK=$HOST_WORK "$COMPILED_BIN" all
  } > "$out"
  status=$?
  cat "$out"
  echo "# wrote $out" >&2
  return $status
}

cmd_compiled_guest() {
  local instance=${1:-} reps=${2:-$DEFAULT_REPS} out status cmd
  [ -n "$instance" ] || usage
  check_reps "$reps"

  guest_guard "$instance"
  resolve_runner "$instance"

  # ONE command: binary env prefix + the binary itself, run in the guest.
  # The prefix is inline on the same line as the binary: a separate
  # `REP=...` line would be a shell variable, not exported, and the binary
  # would fall back to REP=1.
  if [ -n "${BENCH_THREADS:-}" ]; then
    cmd=$(printf 'REP=%s THREADS=%s BENCH_WORK=%s %s all' \
      "$reps" "$BENCH_THREADS" "$GUEST_WORK" "$GUEST_BIN")
  else
    cmd=$(printf 'REP=%s BENCH_WORK=%s %s all' \
      "$reps" "$GUEST_WORK" "$GUEST_BIN")
  fi

  mkdir -p "$RESULTS"
  out="$RESULTS/compiled-guest-$instance-$TS.txt"
  {
    emit_header compiled-guest "$reps" "$instance" "$RUNNER_DESC" "$GUEST_WORK"
    binary_digest host_binary_sha256
    echo "# guest_bin: $GUEST_BIN"
    echo "# threads: ${BENCH_THREADS:-auto}"
    "${RUNNER[@]}" "$cmd"
  } > "$out"
  status=$?
  cat "$out"
  echo "# wrote $out" >&2
  return $status
}

# ---------------------------------------------------------------- compare ----

cmd_compare() {
  local hf=${1:-} gf=${2:-}
  [ -n "$hf" ] && [ -n "$gf" ] || usage
  if [ ! -f "$hf" ]; then echo "no such file: $hf" >&2; exit 1; fi
  if [ ! -f "$gf" ]; then echo "no such file: $gf" >&2; exit 1; fi

  awk '
    function med(s, key, n,   a, i, j, t, m) {
      if (n <= 0) return -1
      for (i = 1; i <= n; i++) a[i] = s[key, i]
      for (i = 2; i <= n; i++) {
        t = a[i]; j = i - 1
        while (j >= 1 && a[j] > t) { a[j + 1] = a[j]; j-- }
        a[j + 1] = t
      }
      m = int((n + 1) / 2)
      if (n % 2) return a[m]
      return (a[m] + a[m + 1]) / 2
    }
    function spread(s, key, n, center,   i, mn, mx) {
      if (n <= 0 || center <= 0) return -1
      mn = s[key, 1]; mx = mn
      for (i = 2; i <= n; i++) {
        if (s[key, i] < mn) mn = s[key, i]
        if (s[key, i] > mx) mx = s[key, i]
      }
      return (mx - mn) / center * 100
    }
    FNR == 1 { file++; if (file == 1) hname = FILENAME; else gname = FILENAME }
    $1 == "CASE" {
      key = $2; v = $4 + 0
      if (!(key in seen)) { seen[key] = 1; order[++nk] = key }
      if (file == 1) h[key, ++hn[key]] = v
      else           g[key, ++gn[key]] = v
    }
    END {
      printf "# host:  %s\n", hname
      printf "# guest: %s\n", gname
      printf "%-18s %10s %10s %7s %9s %11s %11s\n", \
        "case", "host_ms", "guest_ms", "ratio", "overhead", "host_spread", "guest_spread"
      for (k = 1; k <= nk; k++) {
        key = order[k]
        hm = med(h, key, hn[key])
        gm = med(g, key, gn[key])
        if (hm <= 0 || gm <= 0) {
          printf "%-18s  (missing data: host=%s guest=%s)\n", key, \
            (hm <= 0 ? "none" : "ok"), (gm <= 0 ? "none" : "ok")
          continue
        }
        ratio = gm / hm
        printf "%-18s %10.3f %10.3f %7.3f %8.1f%% %10.1f%% %10.1f%%\n", \
          key, hm / 1e6, gm / 1e6, ratio, (ratio - 1) * 100, \
          spread(h, key, hn[key], hm), spread(g, key, gn[key], gm)
      }
    }
  ' "$hf" "$gf"
}

# ------------------------------------------------------------------- main ----

[ $# -ge 1 ] || usage
sub=$1
shift
case "$sub" in
  host)           cmd_host "$@" ;;
  guest)          cmd_guest "$@" ;;
  compiled-host)  cmd_compiled_host "$@" ;;
  compiled-guest) cmd_compiled_guest "$@" ;;
  compare)        cmd_compare "$@" ;;
  -h|--help|help) usage ;;
  *) usage ;;
esac
