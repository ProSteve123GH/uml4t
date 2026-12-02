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

zig c++ \
    -target "$TARGET" \
    -D_GNU_SOURCE \
    -std=c++20 -O2 -static -s \
    -Wall -Wextra \
    src/util.cpp src/config.cpp src/cli.cpp src/store.cpp src/runtime.cpp src/main.cpp \
    -o "$OUT"

file "$OUT"
ls -lh "$OUT"
