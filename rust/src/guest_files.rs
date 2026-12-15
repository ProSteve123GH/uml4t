//! Guest patch payloads embedded at compile time.
//!
//! Single source of truth stays `arm64/patches/guest/*`; the C++ build
//! generates `guest_files.inc` from the same files with embed-patches.sh.
//! `@U4T_REBOOT_NR@` is intentionally NOT substituted here: store.rs performs
//! the substitution at runtime, exactly like the C++ `guest_script()` helper.

pub const INIT_SCRIPT: &str = include_str!("../../arm64/patches/guest/init");
pub const POWEROFF_SCRIPT: &str = include_str!("../../arm64/patches/guest/poweroff");
pub const REBOOT_SCRIPT: &str = include_str!("../../arm64/patches/guest/reboot");
pub const BASHRC_SCRIPT: &str = include_str!("../../arm64/patches/guest/bashrc");
pub const NET_SCRIPT: &str = include_str!("../../arm64/patches/guest/u4t-net");
pub const NET_UNIT: &str = include_str!("../../arm64/patches/guest/u4t-net.service");
pub const DROPBEAR_UNIT: &str = include_str!("../../arm64/patches/guest/u4t-dropbear.service");
pub const DOCKER_UNIT: &str = include_str!("../../arm64/patches/guest/u4t-docker.service");
pub const SHARE_INIT_SCRIPT: &str = include_str!("../guest/u4t-init");
pub const HOSTFS_BENCH_PL: &str = include_str!("../guest/hostfs-bench.pl");

// Guest-side Vulkan-RPC shim (alpha). vk/icd/ stays the single source of
// truth; setup/repair copy these into the base rootfs.
pub const VK_ICD_C: &str = include_str!("../vk/icd/uml4t_icd.c");
pub const VK_ICD_H: &str = include_str!("../vk/icd/vk_rpc.h");
pub const VK_TRAP_PROCS_H: &str = include_str!("../vk/icd/trap_procs.h");
pub const VK_ICD_JSON: &str = include_str!("../vk/icd/uml4t_icd.aarch64.json");

// Installed as /usr/local/sbin/u4t-vk-install and called best-effort from the
// guest /init. Kept inline (not a guest/ file) so it ships with the binary.
pub const VK_INSTALL_SCRIPT: &str = r#"#!/bin/sh
# UML4T guest Vulkan shim installer (alpha).
# Compiles the Vulkan-RPC ICD when a compiler is available and installs its
# ICD manifest. Best effort: always exits 0 so a boot hook never fails.
SRC=/usr/local/share/uml4t/vk
LIB=/usr/lib/aarch64-linux-gnu/libvulkan_uml4t.so
JSON=/usr/share/vulkan/icd.d/uml4t_icd.aarch64.json
hint() {
  echo "uml4t: $*" >&2
  [ -w /dev/console ] && echo "uml4t: $*" > /dev/console
  return 0
}
[ -f "$SRC/uml4t_icd.c" ] && [ -f "$SRC/vk_rpc.h" ] || exit 0
if [ -f "$LIB" ] && [ -f "$JSON" ] && \
   [ "$LIB" -nt "$SRC/uml4t_icd.c" ] && [ "$LIB" -nt "$SRC/vk_rpc.h" ]; then
  exit 0
fi
if ! command -v gcc >/dev/null 2>&1; then
  hint "gcc not found; guest Vulkan stays disabled (apt-get install gcc libvulkan-dev libx11-dev)"
  exit 0
fi
mkdir -p "$(dirname "$LIB")" "$(dirname "$JSON")"
if ! gcc -shared -fPIC -O2 -Wl,-Bsymbolic -o "$LIB" "$SRC/uml4t_icd.c" -pthread -lX11; then
  hint "Vulkan ICD build failed; guest Vulkan stays disabled"
  rm -f "$LIB"
  exit 0
fi
chmod 0755 "$LIB"
install -D -m 0644 "$SRC/uml4t_icd.aarch64.json" "$JSON"
hint "guest Vulkan ICD installed"
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_are_embedded_and_nonempty() {
        for (name, s) in [
            ("init", INIT_SCRIPT),
            ("poweroff", POWEROFF_SCRIPT),
            ("reboot", REBOOT_SCRIPT),
            ("bashrc", BASHRC_SCRIPT),
            ("u4t-net", NET_SCRIPT),
            ("u4t-net.service", NET_UNIT),
            ("u4t-dropbear.service", DROPBEAR_UNIT),
            ("u4t-docker.service", DOCKER_UNIT),
            ("u4t-init", SHARE_INIT_SCRIPT),
            ("hostfs-bench.pl", HOSTFS_BENCH_PL),
            ("vk uml4t_icd.c", VK_ICD_C),
            ("vk vk_rpc.h", VK_ICD_H),
            ("vk trap_procs.h", VK_TRAP_PROCS_H),
            ("vk uml4t_icd.aarch64.json", VK_ICD_JSON),
            ("u4t-vk-install", VK_INSTALL_SCRIPT),
        ] {
            assert!(!s.is_empty(), "{name} should not be empty");
        }
    }
}
