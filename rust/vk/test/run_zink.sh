#!/usr/bin/env bash
# End-to-end GL test: run glmark2 through Mesa's zink GL driver, which talks
# Vulkan to our guest ICD -> TCP -> __vk-daemon -> the host Vulkan loader
# (lavapipe). The ICD is built on the host and installed through a temporary
# manifest; glmark2 is the stock Termux build.
#
# Needs: a C compiler, Vulkan headers (UML4T_VK_HEADERS or target/vk-headers2),
# a running X server ($DISPLAY, default :0), Mesa with zink, glmark2-es2, a
# Vulkan loader with lavapipe ($PREFIX/lib/libvulkan.so) and a built
# target/release/uml4t.
#
#   ./rust/vk/test/run_zink.sh                # default benchmark
#   ./rust/vk/test/run_zink.sh --validate     # glmark2 validation mode
# Extra arguments are passed to glmark2-es2 instead of the default benchmark.
set -euo pipefail

here=$(cd -- "$(dirname -- "$0")" && pwd)
root=$(cd -- "$here/../.." && pwd) # rust/
prefix=${PREFIX:-/data/data/com.termux/files/usr}
headers=${UML4T_VK_HEADERS:-$root/target/vk-headers2}
loader=${UML4T_VK_TEST_LOADER:-$prefix/lib/libvulkan.so}
binary=${UML4T_VK_DAEMON:-$root/target/release/uml4t}
display=${DISPLAY:-:0}
cc=${CC:-clang}
bench=${UML4T_VK_ZINK_BENCH:-build:duration=2}
size=${UML4T_VK_ZINK_SIZE:-320x240}

for path in "$headers/vulkan/vulkan.h" "$headers/vulkan/vulkan_xlib.h" \
    "$loader" "$binary" "$prefix/bin/glmark2-es2"; do
    if [ ! -e "$path" ]; then
        echo "missing $path" >&2
        exit 1
    fi
done

tmp=$(mktemp -d "${TMPDIR:-$prefix/tmp}/uml4t-vk-zink.XXXXXX")
daemon_pid=
cleanup() {
    if [ -n "$daemon_pid" ] && kill -0 "$daemon_pid" 2>/dev/null; then
        kill "$daemon_pid" 2>/dev/null || true
        wait "$daemon_pid" 2>/dev/null || true
    fi
    if [ -n "${UML4T_VK_KEEP:-}" ]; then
        echo "kept $tmp" >&2
    else
        rm -rf "$tmp"
    fi
}
trap cleanup EXIT

port=$((20000 + RANDOM % 30000))

# -Wl,-Bsymbolic is required, see vk/icd/Makefile. -ldl for the runtime libX11.
"$cc" -std=c11 -O2 -Wall -Wextra -Werror -fPIC -shared \
    -I "$headers" -I "$root/vk/icd" -Wl,-Bsymbolic -pthread \
    -o "$tmp/libvulkan_uml4t.so" "$root/vk/icd/uml4t_icd.c" -ldl

cat >"$tmp/uml4t_icd.json" <<EOF
{"file_format_version":"1.0.0","ICD":{"library_path":"$tmp/libvulkan_uml4t.so","api_version":"1.3.0"}}
EOF

# The daemon itself must drive lavapipe, not our ICD.
env -u VK_DRIVER_FILES -u VK_ICD_FILENAMES -u VK_ADD_DRIVER_FILES \
    "$binary" __vk-daemon --port "$port" --token dev --loader "$loader" \
    --log "$tmp/rpc.log" >"$tmp/daemon.log" 2>&1 &
daemon_pid=$!

# Wait for the daemon to listen.
for _ in $(seq 1 50); do
    if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
        exec 3>&-
        break
    fi
    sleep 0.1
done

set +e
if [ "$#" -gt 0 ]; then
    glmark_args=("$@")
else
    glmark_args=(-b "$bench")
fi
output=$(DISPLAY="$display" UML4T_VK_HOST=127.0.0.1 UML4T_VK_PORT=$port \
    UML4T_VK_TOKEN=dev UML4T_VK_LOG="${UML4T_VK_LOG:-0}" \
    VK_DRIVER_FILES="$tmp/uml4t_icd.json" VK_LOADER_DEBUG="${VK_LOADER_DEBUG:-error}" \
    MESA_LOADER_DRIVER_OVERRIDE=zink LIBGL_ALWAYS_SOFTWARE=1 \
    "$prefix/bin/glmark2-es2" "${glmark_args[@]}" -s "$size" 2>"$tmp/test.err")
status=$?
set -e
cat "$tmp/test.err" >&2
echo "$output"

if [ "$status" -ne 0 ]; then
    if [ "$status" -eq 139 ] || [ "$status" -eq 134 ]; then
        echo "note: glmark2 crashed inside Mesa zink: the ICD does not implement" >&2
        echo "      a Vulkan entry point zink calls (first known one:" >&2
        echo "      vkCreateDescriptorSetLayout). See rust/vk/README.md, M3b." >&2
    fi
    echo "zink run failed ($status); daemon log:" >&2
    cat "$tmp/daemon.log" >&2
    exit 1
fi
