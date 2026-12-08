#pragma once

// One static manager binary per host architecture. The UML kernel, Ubuntu
// base, guest support archive and systemd packages are pinned per arch in a
// separate runtime-assets release so the two variants never overwrite each
// other's cache or rootfs tag.
//
// arm64 values are intentionally unchanged: existing Termux installs keep
// using the same release, asset names and guest scripts as v1.2.0.
#if defined(__x86_64__) && !defined(__aarch64__)
#define UML4T_ARCH_X86_64 1
#else
#define UML4T_ARCH_X86_64 0
#endif

namespace arch {
inline constexpr bool x86_64 = UML4T_ARCH_X86_64 != 0;
inline constexpr const char* name = x86_64 ? "x86_64" : "arm64";

inline constexpr const char* assets_tag =
    x86_64 ? "runtime-assets-x86_64" : "runtime-assets";
inline constexpr const char* assets_base =
    x86_64
        ? "https://github.com/ProSteve123GH/uml4t/releases/download/"
          "runtime-assets-x86_64/"
        : "https://github.com/ProSteve123GH/uml4t/releases/download/"
          "runtime-assets/";
inline constexpr const char* manifest_asset = "SHA256SUMS";

inline constexpr const char* kernel_asset = x86_64 ? "linux-x86_64" : "linux-bionic";
inline constexpr const char* stub_asset = "stub_exe";
inline constexpr const char* gvproxy_asset =
    x86_64 ? "gvproxy-linux-amd64" : "gvproxy-linux-arm64";
inline constexpr const char* ubuntu_asset =
    x86_64 ? "ubuntu-base-26.04.1-base-amd64.tar.gz"
           : "ubuntu-base-26.04.1-base-arm64.tar.gz";
inline constexpr const char* support_asset = "guest-support.tar.gz";

inline constexpr const char* base_tag =
    x86_64 ? "ubuntu-26.04.1-net6-systemd-dns-x86_64"
           : "ubuntu-26.04.1-net6-systemd-dns";

inline constexpr const char* systemd_fallback =
    x86_64 ? "https://archive.ubuntu.com/ubuntu/pool/main/s/systemd/"
           : "https://ports.ubuntu.com/ubuntu-ports/pool/main/s/systemd/";

// __NR_reboot: 142 on arm64/asm-generic, 169 on x86_64.
inline constexpr const char* reboot_nr = x86_64 ? "169" : "142";
}  // namespace arch
