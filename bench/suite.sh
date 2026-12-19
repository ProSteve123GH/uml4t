#!/usr/bin/env bash
# UML4T benchmark suite, shared verbatim by host and guest runs.
#
# Emits stable machine-parsable lines:
#   CASE <name> <rep> <value_ns>
#
# Environment:
#   REPS  number of repetitions (default 3)
#   WORK  scratch directory (default $HOME/benchwork)
#
# The script sticks to portable shell syntax (no arrays, no [[ ]]) so it also
# runs under dash if a guest runner executes it with /bin/sh.

set -u

REPS=${REPS:-3}
WORK=${WORK:-${HOME:-/root}/benchwork}

case "$WORK" in
  /|"") echo "suite: refusing unsafe WORK directory: '$WORK'" >&2; exit 2 ;;
esac

NPROC=$(nproc 2>/dev/null || echo 1)
PAR=2
[ "$NPROC" -ge 2 ] || PAR=$NPROC
[ "$PAR" -ge 1 ] || PAR=1

now_ns() { date +%s%N; }

run_timed() { # <case-name> <rep> <command...>
  local name rep t0 t1
  name=$1
  rep=$2
  shift 2
  t0=$(now_ns)
  "$@"
  t1=$(now_ns)
  echo "CASE $name $rep $((t1 - t0))"
}

# ---------------------------------------------------------------- payloads ---

prepare() {
  rm -rf "$WORK"
  mkdir -p "$WORK/tree" || exit 1
  # 64 MiB of zeros, reused by pipe_io and sha256_cpu.
  dd if=/dev/zero of="$WORK/blob64m.bin" bs=1048576 count=64 2>/dev/null
  # 128 x 64 KiB of pseudorandom data for tar_gzip_cpu.
  local i=1
  while [ "$i" -le 128 ]; do
    dd if=/dev/urandom of="$WORK/tree/f$i.bin" bs=1024 count=64 2>/dev/null
    i=$((i + 1))
  done
}

cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT
trap 'cleanup; exit 130' INT TERM HUP

# ------------------------------------------------------------------- cases ---

cpu_loop() {
  local i=0 x=0
  while [ "$i" -lt 100000 ]; do
    i=$((i + 1))
    x=$((x + i))
  done
}

case_cpu_single() {
  cpu_loop
}

case_cpu_multi() {
  local k=1
  while [ "$k" -le "$PAR" ]; do
    cpu_loop &
    k=$((k + 1))
  done
  wait
}

case_fork_exec() {
  local i=0
  while [ "$i" -lt 300 ]; do
    env true
    i=$((i + 1))
  done
}

case_syscalls() {
  local i=0
  mkdir -p "$WORK/fs" || return 1
  cd "$WORK/fs" || return 1
  while [ "$i" -lt 1000 ]; do
    : > f
    [ -f f ]
    rm -f f
    i=$((i + 1))
  done
  cd - >/dev/null
}

case_pipe_io() {
  dd if="$WORK/blob64m.bin" bs=1048576 2>/dev/null | cat > /dev/null
}

case_sha256() {
  sha256sum "$WORK/blob64m.bin" > /dev/null
}

case_disk_write_sync() {
  local i=1
  while [ "$i" -le 16 ]; do
    dd if=/dev/zero of="$WORK/dw.bin" bs=1048576 count=1 seek=$((i - 1)) \
      conv=fsync,notrunc 2>/dev/null
    i=$((i + 1))
  done
}

case_disk_read() {
  dd if="$WORK/dw.bin" of=/dev/null bs=1048576 2>/dev/null
}

case_tar_gzip() {
  tar cf - -C "$WORK/tree" . | gzip -1 > /dev/null
}

# -------------------------------------------------------------------- main ---

prepare

rep=1
while [ "$rep" -le "$REPS" ]; do
  run_timed cpu_single      "$rep" case_cpu_single
  run_timed cpu_multi       "$rep" case_cpu_multi
  run_timed fork_exec       "$rep" case_fork_exec
  run_timed syscalls        "$rep" case_syscalls
  run_timed pipe_io         "$rep" case_pipe_io
  run_timed sha256_cpu      "$rep" case_sha256
  run_timed disk_write_sync "$rep" case_disk_write_sync
  run_timed disk_read       "$rep" case_disk_read
  run_timed tar_gzip_cpu    "$rep" case_tar_gzip
  rep=$((rep + 1))
done
