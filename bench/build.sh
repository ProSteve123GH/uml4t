#!/usr/bin/env bash
# Build the compiled benchmark binary as ONE static aarch64 musl executable.
#
# The same binary runs on the Termux host and inside the UML guest: Termux's
# clang/gcc target Android bionic (and there is no static bionic libc), while
# Zig ships a musl libc and can link it statically.
#
# Usage: bench/build.sh
# Env:   BENCH_CC / BENCH_CFLAGS override the toolchain in one place.

set -eu

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
SRC="$HERE/compiled/bench.c"
OUT="$HERE/bin/bench"
CC=${BENCH_CC:-"zig cc"}
CFLAGS=${BENCH_CFLAGS:-"-target aarch64-linux-musl -O2 -Wall -Wextra -pthread -static"}

if ! command -v zig >/dev/null 2>&1; then
  echo "build: zig not found; install it with: pkg install -y zig" >&2
  exit 1
fi

# Keep zig's local cache inside bench/bin instead of a .zig-cache dir at the
# repo root; the global cache stays in its usual user location.
export ZIG_LOCAL_CACHE_DIR=${ZIG_LOCAL_CACHE_DIR:-"$HERE/bin/.zig-cache"}
export ZIG_GLOBAL_CACHE_DIR=${ZIG_GLOBAL_CACHE_DIR:-"$HOME/.cache/zig"}

mkdir -p "$HERE/bin"
# $CC is intentionally word-split ("zig cc"); flags live in $CFLAGS.
# shellcheck disable=SC2086
$CC $CFLAGS -o "$OUT" "$SRC"

file "$OUT" 2>/dev/null || true
echo "built $OUT"
