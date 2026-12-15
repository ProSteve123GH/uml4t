#!/usr/bin/env bash
# End-to-end test: run vkmark (a native Vulkan benchmark) through the guest
# ICD -> TCP -> __vk-daemon -> the host Vulkan loader. The ICD is built on the
# host and installed through a temporary manifest; vkmark is the stock Termux
# build.
#
# Needs: a C compiler, Vulkan headers (UML4T_VK_HEADERS or target/vk-headers2),
# a running X server ($DISPLAY, default :0), vkmark and a built
# target/release/uml4t.
#
# UML4T_VK_TEST_LOADER selects the host Vulkan driver behind the daemon:
#   unset/empty    lavapipe ($PREFIX/lib/libvulkan.so), deterministic
#   android        the platform loader (/system/lib64/libvulkan.so, Mali)
#   /path/to.so    any other loader
#
#   ./rust/vk/test/run_vkmark.sh                 # cube scene, 2 s, lavapipe
#   UML4T_VK_TEST_LOADER=android ./rust/vk/test/run_vkmark.sh
# Extra arguments are passed to vkmark instead of the default benchmark.
set -euo pipefail

here=$(cd -- "$(dirname -- "$0")" && pwd)
root=$(cd -- "$here/../.." && pwd) # rust/
prefix=${PREFIX:-/data/data/com.termux/files/usr}
headers=${UML4T_VK_HEADERS:-$root/target/vk-headers2}
loader=${UML4T_VK_TEST_LOADER:-$prefix/lib/libvulkan.so}
binary=${UML4T_VK_DAEMON:-$root/target/release/uml4t}
display=${DISPLAY:-:0}
cc=${CC:-clang}
bench=${UML4T_VK_VKMARK_BENCH:-cube:duration=2}
size=${UML4T_VK_VKMARK_SIZE:-320x240}

for path in "$headers/vulkan/vulkan.h" "$headers/vulkan/vulkan_xlib.h" \
    "$binary" "$prefix/bin/vkmark"; do
    if [ ! -e "$path" ]; then
        echo "missing $path" >&2
        exit 1
    fi
done
if [ "$loader" != android ] && [ ! -e "$loader" ]; then
    echo "missing $loader" >&2
    exit 1
fi

tmp=$(mktemp -d "${TMPDIR:-$prefix/tmp}/uml4t-vk-vkmark.XXXXXX")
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

# The daemon itself must drive the host loader, not our ICD.
daemon_args=(__vk-daemon --port "$port" --token dev --log "$tmp/rpc.log")
if [ "$loader" != android ]; then
    daemon_args+=(--loader "$loader")
fi
env -u VK_DRIVER_FILES -u VK_ICD_FILENAMES -u VK_ADD_DRIVER_FILES \
    "$binary" "${daemon_args[@]}" >"$tmp/daemon.log" 2>&1 &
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
# The ICD implements X11 WSI only, so pin vkmark's window system to xcb (its
# "choose best" default also probes the display winsys and asks for
# VK_KHR_display, which this ICD does not provide).
if [ "$#" -gt 0 ]; then
    vkmark_args=("$@")
else
    vkmark_args=(--winsys xcb -b "$bench" -s "$size")
fi
output=$(DISPLAY="$display" UML4T_VK_HOST=127.0.0.1 UML4T_VK_PORT=$port \
    UML4T_VK_TOKEN=dev UML4T_VK_LOG="${UML4T_VK_LOG:-0}" \
    VK_DRIVER_FILES="$tmp/uml4t_icd.json" VK_LOADER_DEBUG="${VK_LOADER_DEBUG:-error}" \
    "$prefix/bin/vkmark" "${vkmark_args[@]}" 2>"$tmp/test.err")
status=$?
set -e
cat "$tmp/test.err" >&2
echo "$output"

if [ "$status" -ne 0 ]; then
    echo "vkmark run failed ($status); daemon log:" >&2
    cat "$tmp/daemon.log" >&2
    exit 1
fi
