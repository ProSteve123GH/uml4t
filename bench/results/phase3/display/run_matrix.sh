#!/data/data/com.termux/files/usr/bin/bash
# Measurement harness for the UML4T presenter against a live Termux:X11 server.
# Writes one TSV row per run: mode size rep wall_s user_s sys_s exit
set -u
cd "$(dirname "$0")/../../../../" || exit 1
BIN=rust/target/release/uml4t
OUT=bench/results/phase3/display
mkdir -p "$OUT/logs"
export DISPLAY=:0
TIMEFORMAT='%R %U %S'

run_one() {
  local mode=$1 size=$2 rep=$3
  shift 3
  local tag="${mode}_${size}_r${rep}"
  local tf="$OUT/logs/${tag}.time" sf="$OUT/logs/${tag}.stdout" ef="$OUT/logs/${tag}.stderr"
  { time "$@" ; } >"$sf" 2>"$tf"  # note: time writes to stderr, mixed with program stderr
  local rc=$?
  # TIMEFORMAT line is the last line of the time file; program stderr may precede it
  local last
  last=$(tail -n 1 "$tf")
  local wall user sys
  wall=$(echo "$last" | awk '{print $1}')
  user=$(echo "$last" | awk '{print $2}')
  sys=$(echo "$last" | awk '{print $3}')
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$mode" "$size" "$rep" "$wall" "$user" "$sys" "$rc" | tee -a "$OUT/matrix.tsv"
}

: > "$OUT/matrix.tsv"
for size in 640x480 1280x720 1280x1024 641x481; do
  for rep in 1 2 3; do
    run_one pattern "$size" "$rep" "$BIN" __presenter :0 --size "$size" --pattern
  done
  for rep in 1 2 3; do
    run_one stream "$size" "$rep" "$BIN" __presenter :0 --size "$size" --fps 60 --frames 300
  done
done
echo DONE
