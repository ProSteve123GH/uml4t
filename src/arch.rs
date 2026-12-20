//! Architecture constants. One static manager binary per host architecture.
//! The UML kernel, Ubuntu base, guest support archive and systemd packages are
//! pinned per arch in a separate runtime-assets release so the two variants
//! never overwrite each other's cache or rootfs tag.
//!
//! arm64 values are intentionally unchanged: existing Termux installs keep
//! using the same release, asset names and guest scripts as v1.2.0.

/// `UML4T_ARCH_X86_64` from arch.hpp: true only on x86_64 hosts.
pub const X86_64: bool = cfg!(target_arch = "x86_64");

// Every value is picked by a pure helper taking `is_x86_64`, so the test
// suite checks both branches even when it runs on only one host architecture.

pub const fn name(is_x86_64: bool) -> &'static str {
    if is_x86_64 {
        "x86_64"
    } else {
        "arm64"
    }
}

pub const NAME: &str = name(X86_64);

pub const fn assets_tag(is_x86_64: bool) -> &'static str {
    if is_x86_64 {
        "runtime-assets-x86_64"
    } else {
        "runtime-assets"
    }
}

pub const ASSETS_TAG: &str = assets_tag(X86_64);

pub const fn assets_base(is_x86_64: bool) -> &'static str {
    if is_x86_64 {
        "https://github.com/ProSteve123GH/uml4t/releases/download/runtime-assets-x86_64/"
    } else {
        "https://github.com/ProSteve123GH/uml4t/releases/download/runtime-assets/"
    }
}

pub const ASSETS_BASE: &str = assets_base(X86_64);

pub const MANIFEST_ASSET: &str = "SHA256SUMS";

pub const fn kernel_asset(is_x86_64: bool) -> &'static str {
    if is_x86_64 {
        "linux-x86_64"
    } else {
        "linux-bionic"
    }
}

pub const KERNEL_ASSET: &str = kernel_asset(X86_64);

pub const STUB_ASSET: &str = "stub_exe";

pub const fn gvproxy_asset(is_x86_64: bool) -> &'static str {
    if is_x86_64 {
        "gvproxy-linux-amd64"
    } else {
        "gvproxy-linux-arm64"
    }
}

pub const GVPROXY_ASSET: &str = gvproxy_asset(X86_64);

pub const fn ubuntu_asset(is_x86_64: bool) -> &'static str {
    if is_x86_64 {
        "ubuntu-base-26.04.1-base-amd64.tar.gz"
    } else {
        "ubuntu-base-26.04.1-base-arm64.tar.gz"
    }
}

pub const UBUNTU_ASSET: &str = ubuntu_asset(X86_64);

pub const SUPPORT_ASSET: &str = "guest-support.tar.gz";

pub const fn base_tag(is_x86_64: bool) -> &'static str {
    if is_x86_64 {
        "ubuntu-26.04.1-net6-systemd-dns-x86_64"
    } else {
        "ubuntu-26.04.1-net6-systemd-dns"
    }
}

pub const BASE_TAG: &str = base_tag(X86_64);

pub const fn systemd_fallback(is_x86_64: bool) -> &'static str {
    if is_x86_64 {
        "https://archive.ubuntu.com/ubuntu/pool/main/s/systemd/"
    } else {
        "https://ports.ubuntu.com/ubuntu-ports/pool/main/s/systemd/"
    }
}

pub const SYSTEMD_FALLBACK: &str = systemd_fallback(X86_64);

/// `__NR_reboot`: 142 on arm64/asm-generic, 169 on x86_64.
pub const fn reboot_nr(is_x86_64: bool) -> &'static str {
    if is_x86_64 {
        "169"
    } else {
        "142"
    }
}

pub const REBOOT_NR: &str = reboot_nr(X86_64);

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

    #[test]
    fn arm64_values_unchanged() {
        assert_eq!(name(false), "arm64");
        assert_eq!(assets_tag(false), "runtime-assets");
        assert_eq!(
            assets_base(false),
            "https://github.com/ProSteve123GH/uml4t/releases/download/runtime-assets/"
        );
        assert_eq!(kernel_asset(false), "linux-bionic");
        assert_eq!(gvproxy_asset(false), "gvproxy-linux-arm64");
        assert_eq!(ubuntu_asset(false), "ubuntu-base-26.04.1-base-arm64.tar.gz");
        assert_eq!(base_tag(false), "ubuntu-26.04.1-net6-systemd-dns");
        assert_eq!(
            systemd_fallback(false),
            "https://ports.ubuntu.com/ubuntu-ports/pool/main/s/systemd/"
        );
        assert_eq!(reboot_nr(false), "142");
    }

    #[test]
    fn x86_64_values() {
        assert_eq!(name(true), "x86_64");
        assert_eq!(assets_tag(true), "runtime-assets-x86_64");
        assert_eq!(
            assets_base(true),
            "https://github.com/ProSteve123GH/uml4t/releases/download/runtime-assets-x86_64/"
        );
        assert_eq!(kernel_asset(true), "linux-x86_64");
        assert_eq!(gvproxy_asset(true), "gvproxy-linux-amd64");
        assert_eq!(ubuntu_asset(true), "ubuntu-base-26.04.1-base-amd64.tar.gz");
        assert_eq!(base_tag(true), "ubuntu-26.04.1-net6-systemd-dns-x86_64");
        assert_eq!(
            systemd_fallback(true),
            "https://archive.ubuntu.com/ubuntu/pool/main/s/systemd/"
        );
        assert_eq!(reboot_nr(true), "169");
    }

    #[test]
    fn consts_match_host_helper_branch() {
        assert_eq!(NAME, name(X86_64));
        assert_eq!(ASSETS_TAG, assets_tag(X86_64));
        assert_eq!(ASSETS_BASE, assets_base(X86_64));
        assert_eq!(KERNEL_ASSET, kernel_asset(X86_64));
        assert_eq!(GVPROXY_ASSET, gvproxy_asset(X86_64));
        assert_eq!(UBUNTU_ASSET, ubuntu_asset(X86_64));
        assert_eq!(BASE_TAG, base_tag(X86_64));
        assert_eq!(SYSTEMD_FALLBACK, systemd_fallback(X86_64));
        assert_eq!(REBOOT_NR, reboot_nr(X86_64));
    }
}
