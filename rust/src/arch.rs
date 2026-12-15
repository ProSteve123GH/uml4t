//! Architecture constants. One static manager binary per host architecture.
//! The UML kernel, Ubuntu base, guest support archive and systemd packages are
//! pinned per arch in a separate runtime-assets release so the two variants
//! never overwrite each other's cache or rootfs tag.
//!
//! arm64 values are intentionally unchanged: existing Termux installs keep
//! using the same release, asset names and guest scripts as v1.2.0.

/// `UML4T_ARCH_X86_64` from arch.hpp: true only on x86_64 hosts.
pub const X86_64: bool = cfg!(target_arch = "x86_64");

pub const NAME: &str = if X86_64 { "x86_64" } else { "arm64" };

pub const ASSETS_TAG: &str = if X86_64 {
    "runtime-assets-x86_64"
} else {
    "runtime-assets"
};

pub const ASSETS_BASE: &str = if X86_64 {
    "https://github.com/ProSteve123GH/uml4t/releases/download/runtime-assets-x86_64/"
} else {
    "https://github.com/ProSteve123GH/uml4t/releases/download/runtime-assets/"
};

pub const MANIFEST_ASSET: &str = "SHA256SUMS";

pub const KERNEL_ASSET: &str = if X86_64 { "linux-x86_64" } else { "linux-bionic" };
pub const STUB_ASSET: &str = "stub_exe";
pub const GVPROXY_ASSET: &str = if X86_64 {
    "gvproxy-linux-amd64"
} else {
    "gvproxy-linux-arm64"
};
pub const UBUNTU_ASSET: &str = if X86_64 {
    "ubuntu-base-26.04.1-base-amd64.tar.gz"
} else {
    "ubuntu-base-26.04.1-base-arm64.tar.gz"
};
pub const SUPPORT_ASSET: &str = "guest-support.tar.gz";

pub const BASE_TAG: &str = if X86_64 {
    "ubuntu-26.04.1-net6-systemd-dns-x86_64"
} else {
    "ubuntu-26.04.1-net6-systemd-dns"
};

pub const SYSTEMD_FALLBACK: &str = if X86_64 {
    "https://archive.ubuntu.com/ubuntu/pool/main/s/systemd/"
} else {
    "https://ports.ubuntu.com/ubuntu-ports/pool/main/s/systemd/"
};

/// `__NR_reboot`: 142 on arm64/asm-generic, 169 on x86_64.
pub const REBOOT_NR: &str = if X86_64 { "169" } else { "142" };

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_arch_values() {
        // This suite runs on aarch64 Termux; the x86_64 constants are selected
        // at compile time by cfg!.
        if cfg!(target_arch = "x86_64") {
            assert_eq!(NAME, "x86_64");
            assert_eq!(REBOOT_NR, "169");
        } else {
            assert_eq!(NAME, "arm64");
            assert_eq!(REBOOT_NR, "142");
            assert_eq!(KERNEL_ASSET, "linux-bionic");
            assert_eq!(GVPROXY_ASSET, "gvproxy-linux-arm64");
            assert_eq!(UBUNTU_ASSET, "ubuntu-base-26.04.1-base-arm64.tar.gz");
            assert_eq!(ASSETS_TAG, "runtime-assets");
            assert_eq!(BASE_TAG, "ubuntu-26.04.1-net6-systemd-dns");
        }
    }
}
