#!/usr/bin/env bash
# End-to-end M3a test: build the guest ICD and the WSI test on the host,
# start __vk-daemon against the Termux Vulkan loader (lavapipe), and present a
# triangle into a real X11 window, then verify the pixels with XGetImage.
#
# Needs: a C compiler, Vulkan headers (UML4T_VK_HEADERS or target/vk-headers2),
# X11 headers + libX11, a running X server ($DISPLAY, default :0), a Vulkan
# loader with lavapipe ($PREFIX/lib/libvulkan.so) and a built
# target/release/uml4t.
#
#   ./rust/vk/test/run_wsi.sh
set -euo pipefail

here=$(cd -- "$(dirname -- "$0")" && pwd)
root=$(cd -- "$here/../.." && pwd) # rust/
prefix=${PREFIX:-/data/data/com.termux/files/usr}
headers=${UML4T_VK_HEADERS:-$root/target/vk-headers2}
loader=${UML4T_VK_TEST_LOADER:-$prefix/lib/libvulkan.so}
binary=${UML4T_VK_DAEMON:-$root/target/release/uml4t}
display=${DISPLAY:-:0}
cc=${CC:-clang}

for path in "$headers/vulkan/vulkan.h" "$headers/vulkan/vulkan_xlib.h" \
    "$loader" "$binary" "$prefix/include/X11/Xlib.h" "$prefix/lib/libX11.so"; do
    if [ ! -e "$path" ]; then
        echo "missing $path" >&2
        exit 1
    fi
done

tmp=$(mktemp -d "${TMPDIR:-$prefix/tmp}/uml4t-vk-wsi.XXXXXX")
daemon_pid=
cleanup() {
    if [ -n "$daemon_pid" ] && kill -0 "$daemon_pid" 2>/dev/null; then
        kill "$daemon_pid" 2>/dev/null || true
        wait "$daemon_pid" 2>/dev/null || true
    fi
    rm -rf "$tmp"
}
trap cleanup EXIT

port=$((20000 + RANDOM % 30000))

# -Wl,-Bsymbolic is required, see vk/icd/Makefile. -ldl for the runtime libX11.
"$cc" -std=c11 -O2 -Wall -Wextra -Werror -fPIC -shared \
    -I "$headers" -I "$root/vk/icd" -Wl,-Bsymbolic -pthread \
    -o "$tmp/libvulkan_uml4t.so" "$root/vk/icd/uml4t_icd.c" -ldl
"$cc" -std=c11 -O2 -Wall -Wextra -Werror \
    -I "$headers" -o "$tmp/vk_wsi_test" "$root/vk/test/vk_wsi_test.c" \
    -L "$prefix/lib" -Wl,-rpath,"$prefix/lib" -lvulkan -lX11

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
output=$(DISPLAY="$display" UML4T_VK_HOST=127.0.0.1 UML4T_VK_PORT=$port UML4T_VK_TOKEN=dev \
    VK_DRIVER_FILES="$tmp/uml4t_icd.json" VK_LOADER_DEBUG=error \
    "$tmp/vk_wsi_test" 2>"$tmp/test.err")
status=$?
set -e
cat "$tmp/test.err" >&2
echo "$output"

if [ "$status" -ne 0 ]; then
    echo "wsi test failed ($status); daemon log:" >&2
    cat "$tmp/daemon.log" >&2
    exit 1
fi
case "$output" in
"WSI OK pixel=0x"*) ;;
*)
    echo "unexpected wsi output" >&2
    exit 1
    ;;
esac
