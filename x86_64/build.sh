#!/bin/sh
# Build a fully static uml4t binary.
#
#   ./build.sh                              # aarch64 (Termux/Android)
#   TARGET=x86_64-linux-musl OUT=/tmp/u ./build.sh   # host smoke build
set -eu
cd "$(dirname "$0")"

TARGET="${TARGET:-aarch64-linux-musl}"
OUT="${OUT:-build/uml4t}"

./tools/embed-patches.sh
mkdir -p "$(dirname "$OUT")"

# Public-domain miniz low-level inflate, compiled as C then linked statically.
zig cc -target "$TARGET" -O2 -I tools -c tools/miniz_tinfl.c -o tools/miniz_tinfl.o

zig c++ \
    -target "$TARGET" \
    -D_GNU_SOURCE \
    -std=c++20 -O2 -static -s \
    -Wall -Wextra \
    src/util.cpp src/config.cpp src/cli.cpp src/sha256.cpp src/targz.cpp \
    src/store.cpp src/runtime.cpp src/main.cpp \
    tools/miniz_tinfl.o \
    -o "$OUT"

command -v file >/dev/null 2>&1 && file "$OUT" || true
ls -lh "$OUT"
