//! Asset management, rootfs preparation, ext4 images and kernel argv.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use crate::arch;
use crate::config::{self as cfg, Config};
use crate::deb;
use crate::download::FetchPolicy;
use crate::ext4;
use crate::guest_files;
use crate::runtime;
use crate::sha256;
use crate::targz;
use crate::util::{
    self, ensure_dir, fail, file_size, getenv_or, human_size, info, join, ok, read_file, split,
    trim, warn, which, write_file,
};

// Default guest credential: root / root. The guest is a single-user dev
// environment; change it inside with `passwd`. See DISCLAIMER.md.
const ROOT_HASH: &str =
    "$6$uml4t$dNwsXH/J2B8pdOh3LYCyps88udFd4CqOJCrPw8WkBe9NsxKWMjKAyenEfolPFi9cKdVYndeMdXL37PP7XAQjj/";

// Real systemd for `create --init systemd`, pinned from Ubuntu 26.04.1.
// Prefer the arch-specific runtime-assets release; fall back to the distro
// pool (Ubuntu ports for arm64, the main archive for amd64).
struct SystemdDeb {
    file: &'static str,
    sha: &'static str,
}

#[cfg(target_arch = "x86_64")]
const SYSTEMD_DEBS: &[SystemdDeb] = &[
    SystemdDeb {
        file: "libsystemd0_259.5-0ubuntu3.4_amd64.deb",
        sha: "d14d911e893527ee8d75855289bd180f94676607177aeae46946093584b493ce",
    },
    SystemdDeb {
        file: "libudev1_259.5-0ubuntu3.4_amd64.deb",
        sha: "160b6b18d41c94171a3a6894cbc05f183a534adf8775c2c6fbdd550c4cf42534",
    },
    SystemdDeb {
        file: "libsystemd-shared_259.5-0ubuntu3.4_amd64.deb",
        sha: "9b30b1e96cc8b48f94a2df5c1cbee7690e16f727d71b40c458a64aabe15db35f",
    },
    SystemdDeb {
        file: "systemd_259.5-0ubuntu3.4_amd64.deb",
        sha: "1b2eca56c5cfdbc1aca78591a68f94b7e1c996abd52095587069776b816b9dca",
    },
    SystemdDeb {
        file: "systemd-sysv_259.5-0ubuntu3.4_amd64.deb",
        sha: "2c76e690808c26fbc3bdbfe47d760ba50e7dcb0a821eded3d00412117ae0516e",
    },
    SystemdDeb {
        file: "udev_259.5-0ubuntu3.4_amd64.deb",
        sha: "b4de0a05d8cd58e5de0ebb7a5c73784dda6a61df2fe5129affa7e4a5aef282ad",
    },
];

#[cfg(not(target_arch = "x86_64"))]
const SYSTEMD_DEBS: &[SystemdDeb] = &[
    SystemdDeb {
        file: "libsystemd0_259.5-0ubuntu3.4_arm64.deb",
        sha: "da6d19b78ccfd457838dff702b67c1deea1070c6aa2315d785229208fc21f9cb",
    },
    SystemdDeb {
        file: "libudev1_259.5-0ubuntu3.4_arm64.deb",
        sha: "860a41281e6d90b25c8bbd0db89c3ad1c0c1a75126fedf47e3149f15015708fa",
    },
    SystemdDeb {
        file: "libsystemd-shared_259.5-0ubuntu3.4_arm64.deb",
        sha: "aea5d40b9db50c324813f427b233f9b7f4996c93539c78e19effdcd9b2838229",
    },
    SystemdDeb {
        file: "systemd_259.5-0ubuntu3.4_arm64.deb",
        sha: "ff995fbcdc49dab7e101b42011f2970db62cfafd1c03ae832fc0370f94acd547",
    },
    SystemdDeb {
        file: "systemd-sysv_259.5-0ubuntu3.4_arm64.deb",
        sha: "c647112ec81befa0e8674d3e9d02f2d7246464708bffddd89152010301eae8f6",
    },
    SystemdDeb {
        file: "udev_259.5-0ubuntu3.4_arm64.deb",
        sha: "06326363293814a351f8d77ddb441de1d821c94167acf037f3e8763413294d0e",
    },
];

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s: OsString = p.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

fn size_bytes(s: &str) -> u64 {
    let mut canonical = cfg::canonical_size(s, "");
    let mut mult: u64 = 1;
    if let Some(last) = canonical.chars().last() {
        match last {
            'K' => mult = 1024,
            'M' => mult = 1024 * 1024,
            'G' => mult = 1024 * 1024 * 1024,
            'T' => mult = 1024 * 1024 * 1024 * 1024,
            _ => {}
        }
        if matches!(last, 'K' | 'M' | 'G' | 'T') {
            canonical.pop();
        }
    }
    if canonical.is_empty() {
        return 0;
    }
    // strtoull semantics: leading digits only; overflow saturates to u64::MAX
    // and the multiplication wraps like unsigned arithmetic in C++.
    let digits: String = canonical
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        return 0;
    }
    let n: u64 = digits.parse().unwrap_or(u64::MAX);
    n.wrapping_mul(mult)
}

fn sha256_of(p: &Path) -> String {
    sha256::sha256_file(p)
}

fn sha_matches(p: &Path, expected: &str) -> bool {
    if !p.exists() {
        return false;
    }
    let got = sha256_of(p);
    got.len() == expected.len() && got.eq_ignore_ascii_case(expected)
}

fn download(
    url: &str,
    dest: &Path,
    sha: &str,
    label: &str,
    policy: &FetchPolicy,
) -> Result<(), String> {
    if sha_matches(dest, sha) {
        info(&format!("{label} already cached"));
        return Ok(());
    }
    let part = with_suffix(dest, ".part");
    let _ = std::fs::remove_file(&part);
    info(&format!("{label} downloading…"));
    // Three tries per fetch tier, 500 ms apart, like the old single-source
    // retry loop.
    if let Err(e) = policy.fetch_to_file(url, &part, 3) {
        let _ = std::fs::remove_file(&part);
        return Err(format!("download failed: {label}: {e}"));
    }
    if !sha_matches(&part, sha) {
        let _ = std::fs::remove_file(&part);
        return Err(format!("checksum mismatch: {label}"));
    }
    if std::fs::rename(&part, dest).is_err() {
        let _ = std::fs::remove_file(&part);
        return Err(format!("cannot store {}", dest.display()));
    }
    ok(&format!("{label} verified"));
    Ok(())
}

fn asset_url(name: &str) -> String {
    format!("{}{}", arch::ASSETS_BASE, name)
}

// Refresh SHA256SUMS from the runtime-assets release. If the network is down
// but an earlier manifest is cached, keep using it so an installed setup can
// still be repaired and verified offline.
fn refresh_manifest(dest: &Path, policy: &FetchPolicy) -> Result<(), String> {
    let part = with_suffix(dest, ".part");
    let _ = std::fs::remove_file(&part);
    let url = asset_url(arch::MANIFEST_ASSET);
    // The manifest retry keeps its old two tries (500 ms apart).
    let fetched = policy.fetch_to_file(&url, &part, 2).is_ok();
    if fetched && part.exists() && file_size(&part) > 0 {
        if std::fs::rename(&part, dest).is_err() {
            return Err("cannot store runtime asset manifest".to_string());
        }
        return Ok(());
    }
    let _ = std::fs::remove_file(&part);
    if dest.exists() {
        warn("Cannot refresh runtime asset manifest; using cached copy");
        return Ok(());
    }
    Err(format!(
        "cannot download the runtime asset manifest from the {} release",
        arch::ASSETS_TAG
    ))
}

fn manifest_sha(manifest: &Path, name: &str) -> String {
    let mut found = false;
    let data = read_file(manifest, Some(&mut found));
    if !found {
        return String::new();
    }
    for raw in split(&data, '\n') {
        let line = trim(&raw);
        let mut it = line.split_whitespace();
        let sha = match it.next() {
            Some(s) => s,
            None => continue,
        };
        let mut file = match it.next() {
            Some(s) => s.to_string(),
            None => continue,
        };
        if file.starts_with('*') {
            file.remove(0);
        }
        if let Some(slash) = file.rfind('/') {
            file = file[slash + 1..].to_string();
        }
        if file == name {
            return sha.to_ascii_lowercase();
        }
    }
    String::new()
}

fn download_asset(
    manifest: &Path,
    name: &str,
    dest: &Path,
    label: &str,
    policy: &FetchPolicy,
) -> Result<(), String> {
    let sha = manifest_sha(manifest, name);
    if sha.is_empty() {
        return Err(format!("runtime asset manifest has no entry for {name}"));
    }
    download(&asset_url(name), dest, &sha, label, policy)
}

/// Lexically normalized components, used to mirror std::filesystem::relative.
fn normalized(p: &Path) -> Vec<OsString> {
    let mut out: Vec<OsString> = Vec::new();
    for c in p.components() {
        match c {
            Component::Prefix(_) => {}
            Component::RootDir => out.push(OsString::from("/")),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s.to_owned()),
        }
    }
    out
}

/// Relative path of `p` under `base` after lexical normalization.
fn relative_under(p: &Path, base: &Path) -> Option<PathBuf> {
    let bp = normalized(base);
    let pp = normalized(p);
    if pp.len() < bp.len() || pp[..bp.len()] != bp[..] {
        return None;
    }
    let mut out = PathBuf::new();
    for c in &pp[bp.len()..] {
        out.push(c);
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    Some(out)
}

fn fix_hardlinks(tar_path: &Path, rootfs: &Path) -> Result<(), String> {
    let entries = targz::targz_entries(tar_path)
        .map_err(|err| format!("cannot list Ubuntu tarball: {err}"))?;
    let mut made = 0usize;
    let mut already = 0usize;
    for e in &entries {
        if e.r#type != b'1' {
            continue;
        }
        let mut path = e.name.clone();
        let mut target = e.link.clone();
        if path.is_empty() || target.is_empty() {
            continue;
        }
        if path.starts_with('/') {
            path.remove(0);
        }
        if target.starts_with('/') {
            target.remove(0);
        }
        let dst = rootfs.join(&path);
        // Native extraction already turns hardlinks into symlinks when the
        // platform refuses hardlinks; keep those. A broken link is re-created
        // below: targz_extract's fallback target is root-relative, which does
        // not resolve from a nested directory.
        if let Ok(meta) = std::fs::symlink_metadata(&dst) {
            if meta.file_type().is_symlink() && std::fs::metadata(&dst).is_ok() {
                already += 1;
                continue;
            }
        }
        let parent = dst.parent().unwrap_or(Path::new(""));
        ensure_dir(parent);
        let _ = std::fs::remove_file(&dst);
        // Keep the replacement link relative so it resolves inside the rootfs
        // both on the host and after the ext4 writer copies it into the image.
        let parent_rel =
            relative_under(parent, rootfs).ok_or_else(|| format!("cannot resolve {path}"))?;
        let mut up = String::new();
        if parent_rel != Path::new(".") {
            for _ in parent_rel.components() {
                up.push_str("../");
            }
        }
        if symlink(format!("{up}{target}"), &dst).is_err() {
            return Err(format!("cannot create symlink for {path}"));
        }
        made += 1;
    }
    if made == 0 && already == 0 {
        return Err("no hardlink entries found in Ubuntu tarball".to_string());
    }
    if made > 0 {
        info(&format!("Replaced {made} blocked hardlinks with symlinks"));
    }
    Ok(())
}

// `chmod -R go+rX`: add group/other read, plus search/execute on directories
// (or files that already have an execute bit). Symlinks are left untouched,
// like GNU chmod. Best-effort: per-entry errors are ignored.
fn relax_permissions(root: &Path) {
    fn visit(p: &Path) {
        let meta = match std::fs::symlink_metadata(p) {
            Ok(m) => m,
            Err(_) => return,
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            return;
        }
        let mut mode = meta.permissions().mode() & 0o7777;
        mode |= 0o044;
        if ft.is_dir() || mode & 0o111 != 0 {
            mode |= 0o011;
        }
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode));
        if ft.is_dir() {
            if let Ok(rd) = std::fs::read_dir(p) {
                for e in rd.flatten() {
                    visit(&e.path());
                }
            }
        }
    }
    visit(root);
}

// The Ubuntu base image ships root with a locked password ("*"). Replace it
// with the documented default so the respawning getty/login is usable.
fn set_root_password(rootfs: &Path) -> bool {
    let shadow = rootfs.join("etc/shadow");
    let mut found = false;
    let data = read_file(&shadow, Some(&mut found));
    if !found {
        return false;
    }
    let line = format!("root:{ROOT_HASH}:20691:0:99999:7:::");
    let mut lines = split(&data, '\n');
    let mut replaced = false;
    for l in lines.iter_mut() {
        if l.starts_with("root:") {
            *l = line.clone();
            replaced = true;
        }
    }
    let mut out = join(&lines, "\n");
    if !replaced {
        out = format!("{line}\n{out}");
    }
    write_file(&shadow, out.as_bytes(), 0o600)
}

// The minimal Ubuntu base has no iproute2, DHCP client or sshd. The
// guest-support archive (built in CI from pinned Ubuntu packages) adds a
// static BusyBox plus Dropbear and its small library dependencies.
fn install_guest_support(rootfs: &Path, tar: &Path) -> Result<(), String> {
    info("Installing guest network/SSH support");
    targz::targz_extract(tar, rootfs)
        .map_err(|err| format!("cannot extract guest support: {err}"))?;
    let required = [
        rootfs.join("usr/local/bin/busybox"),
        rootfs.join("usr/sbin/dropbear"),
        rootfs.join("usr/bin/dropbearkey"),
        rootfs.join("usr/local/sbin/ip"),
    ];
    for p in &required {
        if !p.exists() {
            return Err(format!("guest support archive is missing {}", p.display()));
        }
    }
    Ok(())
}

// Shared token expansion for embedded guest sources: the arm64 wording is the
// checked-in file and the architecture-dependent bits are placeholders, so the
// arm64 output stays byte-identical to the original scripts.
fn substitute(body: &str, token: &str, value: &str) -> String {
    let mut out = body.to_string();
    let mut p = out.find(token);
    while let Some(idx) = p {
        out.replace_range(idx..idx + token.len(), value);
        let from = idx + value.len();
        p = out[from..].find(token).map(|q| from + q);
    }
    out
}

// The shutdown helpers use a raw reboot syscall number, which differs between
// arm64 (142) and x86_64 (169). Both variants share one embedded source with a
// placeholder so the generated guest files stay identical for arm64 installs.
pub(crate) fn guest_script(body: &str) -> String {
    substitute(body, "@U4T_REBOOT_NR@", arch::REBOOT_NR)
}

// The guest Vulkan ICD is built for the guest's multiarch triplet and its
// manifest name follows the guest architecture. Both are pure functions of
// `is_x86_64` so the arm64 suite also checks the x86_64 strings.
pub(crate) fn vk_triplet(is_x86_64: bool) -> &'static str {
    if is_x86_64 {
        "x86_64-linux-gnu"
    } else {
        "aarch64-linux-gnu"
    }
}

pub(crate) fn vk_icd_json_name(is_x86_64: bool) -> &'static str {
    if is_x86_64 {
        "uml4t_icd.x86_64.json"
    } else {
        "uml4t_icd.aarch64.json"
    }
}

pub(crate) fn vk_install_script(is_x86_64: bool) -> String {
    let script = substitute(
        guest_files::VK_INSTALL_SCRIPT,
        guest_files::VK_TRIPLET_TOKEN,
        vk_triplet(is_x86_64),
    );
    substitute(
        &script,
        guest_files::VK_ICD_JSON_TOKEN,
        vk_icd_json_name(is_x86_64),
    )
}

// The checked-in manifest is the arm64 one; only the multiarch triplet in its
// library path differs per guest architecture.
pub(crate) fn vk_icd_json(is_x86_64: bool) -> String {
    guest_files::VK_ICD_JSON.replace(vk_triplet(false), vk_triplet(is_x86_64))
}

// Boot-time hook for the guest Vulkan-RPC shim (alpha). It is inserted by the
// manager rather than kept in guest/init, so the reference init script stays
// unchanged for guests that do not need Vulkan.
const VK_BOOT_HOOK: &str = "\
# --- guest Vulkan shim (alpha) ---------------------------------------------
if [ -x /usr/local/sbin/u4t-vk-install ]; then
  /usr/local/sbin/u4t-vk-install >/run/u4t-vk-install.log 2>&1 &
fi
";

// The guest /init as written by setup and `repair --init`: the embedded
// reference script with the Vulkan hook inserted just before the final
// getty/login section, so the respawning login stays the last thing it does.
pub(crate) fn guest_init_script() -> String {
    let src = guest_files::INIT_SCRIPT;
    let anchor = src
        .find("# getty/login, respawned after logout")
        .or_else(|| src.find("memtotal()"));
    match anchor {
        Some(idx) => format!("{}{VK_BOOT_HOOK}\n{}", &src[..idx], &src[idx..]),
        None => src.to_string(),
    }
}

// Guest helper scripts. Idempotent, so setup calls it both for a fresh
// extraction and for an already-prepared rootfs: that is how existing
// installs pick up helpers added by newer builds without `setup --force`.
fn ensure_guest_helpers(rootfs: &Path) -> Result<(), String> {
    let sbin = rootfs.join("usr/local/sbin");
    let _ = ensure_dir(&sbin);
    if !write_file(&rootfs.join("init"), guest_init_script().as_bytes(), 0o755) {
        return Err("cannot write guest /init".to_string());
    }
    if !write_file(
        &sbin.join("poweroff"),
        guest_script(guest_files::POWEROFF_SCRIPT).as_bytes(),
        0o755,
    ) || !write_file(
        &sbin.join("reboot"),
        guest_script(guest_files::REBOOT_SCRIPT).as_bytes(),
        0o755,
    ) || !write_file(
        &sbin.join("u4t-init"),
        guest_files::SHARE_INIT_SCRIPT.as_bytes(),
        0o755,
    ) {
        return Err("cannot write guest helper scripts".to_string());
    }
    if !write_file(
        &rootfs.join("root/.bashrc"),
        guest_files::BASHRC_SCRIPT.as_bytes(),
        0o644,
    ) {
        return Err("cannot write guest /root/.bashrc".to_string());
    }
    if !write_file(
        &sbin.join("u4t-net"),
        guest_files::NET_SCRIPT.as_bytes(),
        0o755,
    ) {
        return Err("cannot write guest network helper".to_string());
    }
    Ok(())
}

fn install_systemd(cache: &Path, rootfs: &Path, policy: &FetchPolicy) -> Result<(), String> {
    for d in SYSTEMD_DEBS {
        let deb = cache.join(d.file);
        let label = format!("systemd component {}", d.file);
        if download(
            &format!("{}{}", arch::ASSETS_BASE, d.file),
            &deb,
            d.sha,
            &label,
            policy,
        )
        .is_err()
        {
            download(
                &format!("{}{}", arch::SYSTEMD_FALLBACK, d.file),
                &deb,
                d.sha,
                &label,
                policy,
            )?;
        }
        deb::extract_deb(&deb, rootfs)
            .map_err(|e| format!("cannot extract {}: {}", d.file, e))?;
    }
    Ok(())
}

fn errno_text(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(n) => util::strerror(n),
        None => e.to_string(),
    }
}

// W_OK probe for the SELinux label file (the C++ ran `sh -c "test -w ..."` and
// discarded the result). std already links libc, so no libc crate is needed.
const W_OK: std::ffi::c_int = 2;

extern "C" {
    fn access(path: *const std::ffi::c_char, mode: std::ffi::c_int) -> std::ffi::c_int;
}

fn path_writable(p: &Path) -> bool {
    match std::ffi::CString::new(p.as_os_str().as_bytes()) {
        Ok(c) => unsafe { access(c.as_ptr(), W_OK) == 0 },
        Err(_) => false,
    }
}

/// True when `p` is (or can be created as) a writable directory: an existing
/// directory must itself be writable, otherwise its parent must be.
fn dir_writable(p: &Path) -> bool {
    if p.is_dir() {
        return path_writable(p);
    }
    if p.exists() {
        return false;
    }
    match p.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            parent.is_dir() && path_writable(parent)
        }
        _ => false,
    }
}

fn nonempty_env(name: &str) -> Option<PathBuf> {
    match std::env::var_os(name) {
        Some(v) if !v.is_empty() => Some(PathBuf::from(v)),
        _ => None,
    }
}

/// Store-root fallback chain. `$UML4T_HOME` wins outright; otherwise
/// `$HOME/.uml4t`, `$PWD/.uml4t`, then `<exe dir>/.uml4t`, and the first one
/// the `writable` probe accepts is chosen. Returns the choice plus every path
/// tried (duplicates dropped). Pure: the probe is injected so tests never
/// touch process env.
fn store_root_chain(
    uml4t_home: Option<&Path>,
    home: Option<&Path>,
    pwd: Option<&Path>,
    exe_dir: Option<&Path>,
    writable: &dyn Fn(&Path) -> bool,
) -> (Option<PathBuf>, Vec<PathBuf>) {
    if let Some(h) = uml4t_home {
        return (Some(h.to_path_buf()), vec![h.to_path_buf()]);
    }
    let mut tried: Vec<PathBuf> = Vec::new();
    for base in [home, pwd, exe_dir].into_iter().flatten() {
        let cand = base.join(".uml4t");
        if !tried.contains(&cand) {
            tried.push(cand);
        }
    }
    let chosen = tried.iter().find(|p| writable(p)).cloned();
    (chosen, tried)
}

#[derive(Clone, Debug)]
pub struct Store {
    pub root: PathBuf,
    pub bin_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub base_dir: PathBuf,
    pub instances_dir: PathBuf,
    pub profiles_dir: PathBuf,
}

impl Store {
    pub fn new() -> Result<Store, String> {
        let uml4t_home = nonempty_env("UML4T_HOME");
        let home = nonempty_env("HOME");
        let pwd = std::env::current_dir().ok();
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.to_path_buf()));
        let (chosen, tried) = store_root_chain(
            uml4t_home.as_deref(),
            home.as_deref(),
            pwd.as_deref(),
            exe_dir.as_deref(),
            &dir_writable,
        );
        let root = match chosen {
            Some(root) => root,
            None => {
                return Err(format!(
                    "no writable store directory (tried: {})",
                    tried
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            }
        };
        // One warning line when the store falls back away from $HOME.
        if uml4t_home.is_none() && home.as_ref().map(|h| h.join(".uml4t")).as_deref() != Some(&root)
        {
            eprintln!(
                "warning: {}; using store at {}",
                if home.is_some() {
                    "$HOME is not writable"
                } else {
                    "$HOME is not set"
                },
                root.display()
            );
        }
        Ok(Store::from_root(root))
    }

    /// `$TMPDIR` when it is set to an existing writable directory.
    pub fn env_tmpdir() -> Option<PathBuf> {
        nonempty_env("TMPDIR").filter(|p| p.is_dir() && path_writable(p))
    }

    /// Writable temporary directory for staging and for the UML kernel child:
    /// `$TMPDIR`, else `<store>/tmp` (0700), else `<exe dir>/.uml4t-tmp`.
    pub fn tmp_dir(&self) -> Result<PathBuf, String> {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.to_path_buf()));
        self.tmp_dir_from(Self::env_tmpdir().as_deref(), exe_dir.as_deref())
    }

    /// `tmp_dir` with the environment injected, so tests can use real
    /// directories without mutating the process environment.
    pub fn tmp_dir_from(
        &self,
        tmpdir: Option<&Path>,
        exe_dir: Option<&Path>,
    ) -> Result<PathBuf, String> {
        let mut tried: Vec<PathBuf> = Vec::new();
        if let Some(t) = tmpdir {
            tried.push(t.to_path_buf());
            if t.is_dir() && path_writable(t) {
                return Ok(t.to_path_buf());
            }
        }
        let store_tmp = self.root.join("tmp");
        if ensure_dir(&store_tmp) {
            let _ = std::fs::set_permissions(&store_tmp, std::fs::Permissions::from_mode(0o700));
            if path_writable(&store_tmp) {
                return Ok(store_tmp);
            }
        }
        tried.push(store_tmp);
        if let Some(dir) = exe_dir {
            let exe_tmp = dir.join(".uml4t-tmp");
            if ensure_dir(&exe_tmp) {
                let _ = std::fs::set_permissions(&exe_tmp, std::fs::Permissions::from_mode(0o700));
                if path_writable(&exe_tmp) {
                    return Ok(exe_tmp);
                }
            }
            tried.push(exe_tmp);
        }
        Err(format!(
            "no writable temporary directory (tried: {})",
            tried
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }

    /// Store rooted at an explicit directory. The C++ constructor only has the
    /// env-based form; this is the same layout without touching process env
    /// (used by tests).
    pub fn from_root(root: PathBuf) -> Store {
        let bin_dir = root.join("bin");
        let cache_dir = root.join("cache");
        let base_dir = root.join("base");
        let instances_dir = root.join("instances");
        let profiles_dir = root.join("profiles");
        Store {
            root,
            bin_dir,
            cache_dir,
            base_dir,
            instances_dir,
            profiles_dir,
        }
    }

    // ---- setup ------------------------------------------------------------

    pub fn base_ready(&self) -> bool {
        trim(&read_file(&self.base_dir.join("rootfs").join(".uml4t-ready"), None))
            == arch::BASE_TAG
    }

    pub fn tools_ok(&self, missing: Option<&mut Vec<String>>) -> bool {
        // Everything the store needs is bundled (native tar.gz and .deb
        // extraction); kept as a list for the C++ parity shape.
        let need: [&str; 0] = [];
        match missing {
            Some(m) => {
                for t in need {
                    if which(t).is_empty() {
                        m.push(t.to_string());
                    }
                }
                m.is_empty()
            }
            // The C++ returns true when the out-parameter is null.
            None => true,
        }
    }

    pub fn setup(&self, force: bool, policy: &FetchPolicy) -> Result<(), String> {
        let mut missing: Vec<String> = Vec::new();
        if !self.tools_ok(Some(&mut missing)) {
            for m in &missing {
                fail(&format!("Missing dependency: {m}"));
            }
            return Err("install the missing host tools".to_string());
        }
        for d in [
            &self.root,
            &self.bin_dir,
            &self.cache_dir,
            &self.base_dir,
            &self.instances_dir,
            &self.profiles_dir,
        ] {
            if !ensure_dir(d) {
                return Err(format!("cannot create {}", d.display()));
            }
        }

        let manifest = self.cache_dir.join(arch::MANIFEST_ASSET);
        info(&format!(
            "Refreshing runtime asset manifest ({})…",
            arch::ASSETS_TAG
        ));
        refresh_manifest(&manifest, policy)?;

        let kernel = self.kernel_path();
        let stub = self.stub_path();
        let gvproxy = self.gvproxy_path();
        download_asset(
            &manifest,
            arch::KERNEL_ASSET,
            &kernel,
            &format!(
                "UML kernel 7.2.0-rc4 ({}{}",
                arch::NAME,
                if arch::X86_64 {
                    ", mainline CI build)"
                } else {
                    ", custom CI build)"
                }
            ),
            policy,
        )?;
        download_asset(&manifest, arch::STUB_ASSET, &stub, "loader stub", policy)?;
        download_asset(
            &manifest,
            arch::GVPROXY_ASSET,
            &gvproxy,
            "gvproxy userspace network stack",
            policy,
        )?;
        let exec = std::fs::Permissions::from_mode(0o755);
        if std::fs::set_permissions(&kernel, exec.clone()).is_err()
            || std::fs::set_permissions(&stub, exec.clone()).is_err()
            || std::fs::set_permissions(&gvproxy, exec).is_err()
        {
            return Err("cannot mark kernel/stub/gvproxy executable".to_string());
        }

        let tar_path = self.cache_dir.join(arch::UBUNTU_ASSET);
        let support_tar = self.cache_dir.join(arch::SUPPORT_ASSET);
        download_asset(
            &manifest,
            arch::UBUNTU_ASSET,
            &tar_path,
            &format!("Ubuntu 26.04.1 base ({} mirror)", arch::NAME),
            policy,
        )?;
        download_asset(
            &manifest,
            arch::SUPPORT_ASSET,
            &support_tar,
            "guest BusyBox + Dropbear support",
            policy,
        )?;

        if self.base_ready() && !force {
            // Keep an existing base usable across upgrades: the helper writes
            // are idempotent and do not touch base_ready()'s marker.
            ensure_guest_helpers(&self.base_rootfs())?;
            crate::gpu::install_base_files(&self.base_rootfs())?;
            ok("Guest rootfs already prepared");
            return Ok(());
        }

        let tmp = self.base_dir.join("rootfs.tmp");
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = ensure_dir(&tmp);

        info("Extracting Ubuntu base…");
        targz::targz_extract(&tar_path, &tmp).map_err(|err| format!("tar failed: {err}"))?;

        fix_hardlinks(&tar_path, &tmp)?;
        install_guest_support(&tmp, &support_tar)?;
        install_systemd(&self.cache_dir, &tmp, policy)?;

        // Apply the guest-side patches.
        ensure_guest_helpers(&tmp)?;
        // Guest Vulkan-RPC shim sources + installer helper (alpha).
        crate::gpu::install_base_files(&tmp)?;

        // systemd units for guests created with `create --init systemd`.
        let _ = ensure_dir(&tmp.join("etc/systemd/system/multi-user.target.wants"));
        let units: [(&str, &str); 3] = [
            ("u4t-net.service", guest_files::NET_UNIT),
            ("u4t-dropbear.service", guest_files::DROPBEAR_UNIT),
            ("u4t-docker.service", guest_files::DOCKER_UNIT),
        ];
        for (name, body) in units {
            let dest = tmp.join("etc/systemd/system").join(name);
            if !write_file(&dest, body.as_bytes(), 0o644) {
                return Err(format!("cannot write {name}"));
            }
            let link = tmp
                .join("etc/systemd/system/multi-user.target.wants")
                .join(name);
            let _ = std::fs::remove_file(&link);
            let _ = symlink(format!("../{name}"), link);
        }
        // UML's console is tty0; stock Ubuntu only enables getty@tty1.
        {
            let link = tmp
                .join("etc/systemd/system/multi-user.target.wants")
                .join("getty@tty0.service");
            let _ = std::fs::remove_file(&link);
            let _ = symlink("/usr/lib/systemd/system/getty@.service", link);
        }
        if !set_root_password(&tmp) {
            return Err("cannot set the default guest password".to_string());
        }
        let _ = write_file(
            &tmp.join("etc/issue"),
            b"Ubuntu 26.04.1 LTS (UML4T) \\n \\l\n\n",
            0o644,
        );
        let _ = write_file(
            &tmp.join(".uml4t-ready"),
            format!("{}\n", arch::BASE_TAG).as_bytes(),
            0o644,
        );

        relax_permissions(&tmp);

        if !tmp.join("bin/bash").exists()
            || !tmp.join("usr/bin/coreutils").exists()
            || !tmp.join("init").exists()
            || !tmp.join("sbin/init").exists()
        {
            return Err("extracted rootfs is incomplete".to_string());
        }

        let final_dir = self.base_rootfs();
        let _ = std::fs::remove_dir_all(&final_dir);
        if std::fs::rename(&tmp, &final_dir).is_err() {
            return Err("cannot activate guest rootfs".to_string());
        }
        ok("Guest rootfs ready: Ubuntu 26.04.1 LTS");
        Ok(())
    }

    pub fn doctor(&self) {
        util::rule("doctor");
        let mut missing: Vec<String> = Vec::new();
        if self.tools_ok(Some(&mut missing)) {
            ok("Host tools present");
        } else {
            fail(&format!("Missing tools: {}", join(&missing, ", ")));
            info("Fix: install the missing host tools");
        }
        let manifest = self.cache_dir.join(arch::MANIFEST_ASSET);
        let check_asset = |name: &str, p: &Path, label: &str| {
            let sha = manifest_sha(&manifest, name);
            if sha.is_empty() {
                warn(&format!(
                    "{label}: runtime asset manifest not cached (run: uml4t setup)"
                ));
            } else if sha_matches(p, &sha) {
                ok(&format!("{label} checksum matches {}", arch::ASSETS_TAG));
            } else {
                fail(&format!(
                    "{label} missing or checksum mismatch (run: uml4t setup)"
                ));
            }
        };
        check_asset(arch::KERNEL_ASSET, &self.kernel_path(), "kernel");
        check_asset(arch::STUB_ASSET, &self.stub_path(), "stub");
        check_asset(arch::GVPROXY_ASSET, &self.gvproxy_path(), "gvproxy");
        if self.base_ready() {
            ok(&format!("Guest rootfs prepared ({})", arch::BASE_TAG));
        } else {
            fail("Guest rootfs not prepared (run: uml4t setup)");
        }
        if self.base_rootfs().join("usr/local/sbin/poweroff").exists() {
            ok("Guest patches applied (init, login, shutdown helpers)");
        } else {
            fail("Guest patches missing");
        }
        if self
            .base_rootfs()
            .join("usr/local/share/uml4t/vk/uml4t_icd.c")
            .exists()
        {
            ok("Guest Vulkan shim sources installed (alpha)");
        } else {
            warn("Guest Vulkan shim sources missing (run: uml4t setup)");
        }
        if self.base_rootfs().join("usr/sbin/dropbear").exists()
            && self.base_rootfs().join("usr/local/bin/busybox").exists()
        {
            ok("Guest network + SSH support installed");
        } else {
            fail("Guest network/SSH support missing (run: uml4t setup --force)");
        }
        let shadow = read_file(&self.base_rootfs().join("etc/shadow"), None);
        if shadow.contains(&format!("root:{ROOT_HASH}:")) {
            ok("Default guest login configured (root / root)");
        } else {
            warn("Guest root password is not set up");
        }
        let _writable = match std::ffi::CString::new("/proc/self/attr/current") {
            Ok(path) => unsafe { access(path.as_ptr(), W_OK) },
            Err(_) => -1,
        };
        info(&format!("Store: {}", self.root.display()));
    }

    // ---- instances --------------------------------------------------------

    pub fn validate_name(name: &str) -> Result<(), String> {
        if name.is_empty() || name.len() > 40 {
            return Err("name must be 1-40 characters".to_string());
        }
        if name.starts_with('.') || name.starts_with('-') {
            return Err("name cannot start with '.' or '-'".to_string());
        }
        for c in name.chars() {
            let okc = c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-';
            if !okc {
                return Err("name may only use A-Z a-z 0-9 . _ -".to_string());
            }
        }
        Ok(())
    }

    pub fn valid_size(s: &str) -> bool {
        cfg::valid_size(s)
    }

    pub fn exists(&self, name: &str) -> bool {
        self.instance_dir(name).is_dir()
    }

    // ---- paths ------------------------------------------------------------

    pub fn instance_dir(&self, name: &str) -> PathBuf {
        self.instances_dir.join(name)
    }

    /// Host directory shared into the guest when [resources] host_share is on.
    pub fn share_dir(&self, name: &str) -> PathBuf {
        self.instance_dir(name).join("share")
    }

    /// Hostfs root to expose, if sharing is enabled for this config: `on`
    /// always, `auto` only when the directory already exists.
    pub fn host_share(&self, cfg: &Config) -> Option<PathBuf> {
        match cfg.host_share.to_ascii_lowercase().as_str() {
            "on" => Some(self.share_dir(&cfg.name)),
            "auto" => {
                let dir = self.share_dir(&cfg.name);
                if dir.exists() {
                    Some(dir)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    pub fn rootfs_image(&self, name: &str) -> PathBuf {
        self.instance_dir(name).join("rootfs.ext4")
    }

    pub fn data_image(&self, name: &str) -> PathBuf {
        self.instance_dir(name).join("data.ext4")
    }

    pub fn runtime_dir(&self, name: &str) -> PathBuf {
        self.instance_dir(name).join("run")
    }

    pub fn base_rootfs(&self) -> PathBuf {
        self.base_dir.join("rootfs")
    }

    pub fn kernel_path(&self) -> PathBuf {
        self.bin_dir.join(arch::KERNEL_ASSET)
    }

    pub fn stub_path(&self) -> PathBuf {
        self.bin_dir.join(arch::STUB_ASSET)
    }

    pub fn gvproxy_path(&self) -> PathBuf {
        self.bin_dir.join(arch::GVPROXY_ASSET)
    }

    pub fn load(&self, name: &str) -> Result<Config, String> {
        let p = self.instance_dir(name).join("config");
        let mut c = cfg::load(&p)?;
        c.name = name.to_string();
        if c.hostname.is_empty() {
            c.hostname = util::detect_hostname();
        }
        if c.ssh_port == 0 {
            c.ssh_port = util::derive_ssh_port(&c.name);
        }
        if c.dns.is_empty() {
            c.dns = util::host_dns_servers();
        }
        Ok(c)
    }

    pub fn save(&self, c: &Config) -> Result<(), String> {
        let _ = ensure_dir(&self.instance_dir(&c.name));
        let mut fixed = c.clone();
        fixed.name = c.name.clone();
        if fixed.hostname.is_empty() {
            fixed.hostname = util::detect_hostname();
        }
        if fixed.ssh_port == 0 {
            fixed.ssh_port = util::derive_ssh_port(&fixed.name);
        }
        if fixed.created.is_empty() {
            fixed.created = util::now_iso();
        }
        if fixed.dns.is_empty() {
            fixed.dns = util::host_dns_servers();
        }
        cfg::save(&self.instance_dir(&fixed.name).join("config"), &fixed)
            .map_err(|err| format!("cannot write config for {}: {}", fixed.name, err))
    }

    pub fn list(&self) -> Vec<Config> {
        let mut out: Vec<Config> = Vec::new();
        if !self.instances_dir.is_dir() {
            return out;
        }
        let rd = match std::fs::read_dir(&self.instances_dir) {
            Ok(r) => r,
            Err(_) => return out,
        };
        for e in rd.flatten() {
            if !e.path().is_dir() {
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            if let Ok(c) = self.load(&name) {
                out.push(c);
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    pub fn make_images(&self, cfg: &Config) -> Result<(), String> {
        let rootfs = self.rootfs_image(&cfg.name);
        let _ = std::fs::remove_file(&rootfs);
        info(&format!("Creating {} ext4 root disk", cfg.disk_size));
        if let Err(err) = ext4::create_image(
            &rootfs,
            size_bytes(&cfg.disk_size),
            &format!("uml4t-{}", cfg.name),
            Some(&self.base_rootfs()),
        ) {
            let _ = std::fs::remove_file(&rootfs);
            return Err(format!("cannot create ext4 image: {err}"));
        }
        if cfg.data_size != "0" {
            let data = self.data_image(&cfg.name);
            let _ = std::fs::remove_file(&data);
            info(&format!("Creating {} ext4 data disk", cfg.data_size));
            if let Err(err) = ext4::create_image(
                &data,
                size_bytes(&cfg.data_size),
                &format!("uml4t-data-{}", cfg.name),
                None,
            ) {
                let _ = std::fs::remove_file(&data);
                return Err(format!("cannot create ext4 image: {err}"));
            }
        }
        Ok(())
    }

    pub fn create(&self, cfg: &Config) -> Result<(), String> {
        Self::validate_name(&cfg.name)?;
        if self.exists(&cfg.name) {
            return Err(format!("container already exists: {}", cfg.name));
        }
        if !self.base_ready() {
            info("Guest rootfs not found; running setup first");
            self.setup(false, &FetchPolicy::default())?;
        }
        if !Self::valid_size(&cfg.mem) || cfg.mem == "0" {
            return Err(format!("invalid memory size: {}", cfg.mem));
        }
        if !Self::valid_size(&cfg.disk_size) || cfg.disk_size == "0" {
            return Err(format!("invalid disk size: {}", cfg.disk_size));
        }
        if !Self::valid_size(&cfg.data_size) {
            return Err(format!("invalid data disk size: {}", cfg.data_size));
        }
        if size_bytes(&cfg.disk_size) < 256 * 1024 * 1024 {
            return Err(format!("root disk must be at least 256M: {}", cfg.disk_size));
        }
        if cfg.data_size != "0" && size_bytes(&cfg.data_size) < 64 * 1024 * 1024 {
            return Err(format!("data disk must be at least 64M: {}", cfg.data_size));
        }
        if cfg.cpus < 1 || cfg.cpus > 64 {
            return Err("cpus must be between 1 and 64".to_string());
        }
        if cfg.ssh_port < 0 || (cfg.ssh_port != 0 && (cfg.ssh_port < 1024 || cfg.ssh_port > 65535))
        {
            return Err("ssh port must be between 1024 and 65535".to_string());
        }
        let mut fixed = cfg.clone();
        let host = if cfg.hostname.is_empty() {
            util::detect_hostname()
        } else {
            cfg.hostname.clone()
        };
        fixed.hostname = util::sanitize_hostname(&host);
        if fixed.hostname.is_empty() {
            return Err(format!("invalid hostname: {}", cfg.hostname));
        }
        if fixed.ssh_port == 0 {
            fixed.ssh_port = util::derive_ssh_port(&fixed.name);
        }

        if !ensure_dir(&self.instance_dir(&cfg.name)) {
            return Err("cannot create instance directory".to_string());
        }
        let made = (|| -> Result<(), String> {
            self.make_images(&fixed)?;
            self.save(&fixed)
        })();
        if let Err(e) = made {
            let _ = std::fs::remove_dir_all(self.instance_dir(&cfg.name));
            return Err(e);
        }
        Ok(())
    }

    pub fn cleanup_uml_dir(&self, name: &str) {
        let _ = std::fs::remove_dir_all(format!("{}/.uml/uml4t-{name}", getenv_or("HOME", "")));
    }

    pub fn remove(&self, name: &str) -> Result<(), String> {
        if !self.exists(name) {
            return Err(format!("no such container: {name}"));
        }
        runtime::cleanup_orphan_runtime(self, name);
        let _ = std::fs::remove_dir_all(self.instance_dir(name));
        self.cleanup_uml_dir(name);
        Ok(())
    }

    pub fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        Self::validate_name(to)?;
        if !self.exists(from) {
            return Err(format!("no such container: {from}"));
        }
        if self.exists(to) {
            return Err(format!("container already exists: {to}"));
        }
        if let Err(e) = std::fs::rename(self.instance_dir(from), self.instance_dir(to)) {
            return Err(format!("rename failed: {}", errno_text(&e)));
        }
        let mut c = self.load(to)?;
        c.name = to.to_string();
        self.save(&c)?;
        self.cleanup_uml_dir(from);
        Ok(())
    }

    pub fn reset_data(&self, name: &str) -> Result<(), String> {
        let mut c = self.load(name)?;
        let _ = std::fs::remove_file(self.rootfs_image(name));
        let _ = std::fs::remove_file(self.data_image(name));
        let _ = std::fs::remove_file(self.instance_dir(name).join("console.log"));
        self.make_images(&c)?;
        c.created = util::now_iso();
        self.save(&c)
    }

    pub fn kernel_argv(&self, cfg: &Config) -> Vec<String> {
        let mut a: Vec<String> = Vec::new();
        a.push(self.kernel_path().to_string_lossy().into_owned());
        a.push(format!("mem={}", cfg.mem));
        a.push("seccomp=on".to_string());
        a.push(format!("ncpus={}", cfg.cpus));
        a.push(format!(
            "ubd0={}",
            self.rootfs_image(&cfg.name).to_string_lossy()
        ));
        if cfg.data_size != "0" && self.data_image(&cfg.name).exists() {
            a.push(format!(
                "ubd1={}",
                self.data_image(&cfg.name).to_string_lossy()
            ));
        }
        a.push("root=/dev/ubda".to_string());
        a.push("rw".to_string());
        let real_init = if cfg.init.is_empty() {
            "/init"
        } else {
            &cfg.init
        };
        match self.host_share(cfg) {
            Some(share) => {
                // The guest mounts this directory, so make sure it exists
                // first. create_dir_all is idempotent and leaves existing
                // files (such as .uml4t-ready) untouched.
                let _ = std::fs::create_dir_all(&share);
                // A space or comma would split hostfs= on the kernel command
                // line; Supervisor::prepare rejects such a store path.
                a.push(format!("hostfs={}", share.to_string_lossy()));
                a.push("uml4t.host_mount=/mnt/host".to_string());
                a.push("init=/usr/local/sbin/u4t-init".to_string());
                a.push(format!("uml4t.real_init={real_init}"));
            }
            None => a.push(format!("init={real_init}")),
        }
        // The arm64 UML fork takes an external SKAS stub; mainline x86_64 UML
        // embeds it in the kernel image and ignores this parameter.
        if !arch::X86_64 {
            a.push(format!("stub_exe={}", self.stub_path().to_string_lossy()));
        }
        a.push(format!(
            "uml4t.hostname={}",
            if cfg.hostname.is_empty() {
                util::detect_hostname()
            } else {
                cfg.hostname.clone()
            }
        ));
        if cfg.fast_io {
            // Opt-in marker for /init: it tries a noatime remount and puts apt's
            // package cache in tmpfs. Journal-off is deliberately excluded. The
            // UML kernel rejects noatime in rootflags, so it is not passed here.
            a.push("uml4t.fast_io=1".to_string());
        }
        if cfg.network {
            let bess = self.runtime_dir(&cfg.name).join("bess.sock");
            a.push(format!(
                "vec0:transport=bess,dst={},depth=128,gro=1,mac={}",
                bess.to_string_lossy(),
                util::guest_mac(&cfg.name)
            ));
            // gvproxy hardcodes /etc/resolv.conf, which Android does not have.
            // Hand the guest the host's resolvers instead of relying on its DNS.
            let dns = util::host_dns_servers();
            if !dns.is_empty() {
                a.push(format!("uml4t.dns={}", join(&dns, ",")));
            }
        }
        if cfg::display_enabled(cfg) {
            // virtio_uml is a vhost-user client: the kernel connects to the
            // viewer's listening sockets. GPU virtio id is 16, input is 18.
            let gpu = self.runtime_dir(&cfg.name).join("gpu.sock");
            a.push(format!(
                "virtio_uml.device={}:16",
                gpu.to_string_lossy()
            ));
            let input = self.runtime_dir(&cfg.name).join("input.sock");
            a.push(format!(
                "virtio_uml.device={}:18",
                input.to_string_lossy()
            ));
        }
        a.push("panic=-1".to_string());
        a.push("con=null".to_string());
        a.push("con0=fd:0,fd:1".to_string());
        a.push(format!("umid=uml4t-{}", cfg.name));
        // Extra kernel parameters (backend.kernel_args), e.g. seccomp_spin=
        // or block-layer options for controlled experiments. Split on
        // whitespace; the kernel command line has no quoting.
        for arg in cfg.kernel_args.split_whitespace() {
            a.push(arg.to_string());
        }
        a
    }

    pub fn human_image_size(p: &Path) -> String {
        human_size(file_size(p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_store(tag: &str) -> Store {
        let dir = std::env::temp_dir().join(format!("uml4t-store-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Store::from_root(dir)
    }

    #[test]
    fn validate_name_rules() {
        for good in ["dev", "a", "A.b_c-d", "0"] {
            assert!(Store::validate_name(good).is_ok(), "{good}");
        }
        assert!(Store::validate_name(&"x".repeat(40)).is_ok());
        assert_eq!(
            Store::validate_name("").unwrap_err(),
            "name must be 1-40 characters"
        );
        assert_eq!(
            Store::validate_name(&"x".repeat(41)).unwrap_err(),
            "name must be 1-40 characters"
        );
        for bad in [".hidden", "-dash"] {
            assert_eq!(
                Store::validate_name(bad).unwrap_err(),
                "name cannot start with '.' or '-'",
                "{bad}"
            );
        }
        for bad in ["with space", "sl/ash", "ümlaut"] {
            assert_eq!(
                Store::validate_name(bad).unwrap_err(),
                "name may only use A-Z a-z 0-9 . _ -",
                "{bad}"
            );
        }
    }

    #[test]
    fn size_bytes_units() {
        assert_eq!(size_bytes("512M"), 512 * 1024 * 1024);
        assert_eq!(size_bytes("2G"), 2 * 1024 * 1024 * 1024);
        assert_eq!(size_bytes("1T"), 1024 * 1024 * 1024 * 1024);
        assert_eq!(size_bytes("123"), 123);
        assert_eq!(size_bytes("0"), 0);
        assert_eq!(size_bytes(""), 0);
        assert_eq!(size_bytes("512MB"), 512 * 1024 * 1024);
    }

    #[test]
    fn systemd_debs_unique_with_arch_suffix() {
        let arch = if cfg!(target_arch = "x86_64") {
            "amd64"
        } else {
            "arm64"
        };
        assert_eq!(SYSTEMD_DEBS.len(), 6);
        let mut seen = std::collections::HashSet::new();
        for d in SYSTEMD_DEBS {
            assert!(
                d.file.ends_with(&format!("_{arch}.deb")),
                "{} lacks _{arch}.deb",
                d.file
            );
            assert_eq!(d.sha.len(), 64, "{} has a non-sha256 digest", d.file);
            assert!(seen.insert(d.file), "duplicate package {}", d.file);
        }
    }

    #[test]
    fn guest_script_substitutes_reboot_nr() {
        let out = guest_script("syscall(@U4T_REBOOT_NR@) and @U4T_REBOOT_NR@");
        assert!(!out.contains("@U4T_REBOOT_NR@"), "{out}");
        assert_eq!(
            out,
            format!("syscall({0}) and {0}", arch::REBOOT_NR)
        );
        assert_eq!(guest_script("none"), "none");
    }

    #[test]
    fn vk_paths_follow_guest_arch() {
        // The checked-in manifest is the arm64 one, so arm64 expansion is
        // byte-identical to the embedded file.
        assert!(guest_files::VK_ICD_JSON.contains("/usr/lib/aarch64-linux-gnu/"));
        assert_eq!(vk_icd_json(false), guest_files::VK_ICD_JSON);
        assert!(vk_icd_json(true).contains("/usr/lib/x86_64-linux-gnu/libvulkan_uml4t.so"));
        assert!(!vk_icd_json(true).contains("aarch64"));

        assert_eq!(vk_icd_json_name(false), "uml4t_icd.aarch64.json");
        assert_eq!(vk_icd_json_name(true), "uml4t_icd.x86_64.json");

        let arm = vk_install_script(false);
        assert!(!arm.contains("@U4T_VK_"), "{arm}");
        assert!(arm.contains("LIB=/usr/lib/aarch64-linux-gnu/libvulkan_uml4t.so"));
        assert!(arm.contains("JSON=/usr/share/vulkan/icd.d/uml4t_icd.aarch64.json"));
        assert!(arm.contains("$SRC/uml4t_icd.aarch64.json"));

        let x86 = vk_install_script(true);
        assert!(!x86.contains("@U4T_VK_"), "{x86}");
        assert!(x86.contains("LIB=/usr/lib/x86_64-linux-gnu/libvulkan_uml4t.so"));
        assert!(x86.contains("JSON=/usr/share/vulkan/icd.d/uml4t_icd.x86_64.json"));
        assert!(x86.contains("$SRC/uml4t_icd.x86_64.json"));
    }

    #[test]
    fn manifest_sha_parsing() {
        let store = tmp_store("manifest");
        std::fs::create_dir_all(&store.cache_dir).unwrap();
        let m = store.cache_dir.join("SHA256SUMS");
        std::fs::write(
            &m,
            "ABC123  linux-bionic\nDEF456  *./sub/dir/guest-support.tar.gz\ngarbage-line\n789abc  linux-bionic\n",
        )
        .unwrap();
        assert_eq!(manifest_sha(&m, "linux-bionic"), "abc123");
        assert_eq!(manifest_sha(&m, "guest-support.tar.gz"), "def456");
        assert_eq!(manifest_sha(&m, "nope"), "");
        assert_eq!(manifest_sha(&store.cache_dir.join("missing"), "linux-bionic"), "");
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn tools_ok_reports_nothing_missing() {
        let store = tmp_store("tools");
        let mut missing = Vec::new();
        assert!(store.tools_ok(Some(&mut missing)));
        assert!(missing.is_empty(), "missing: {missing:?}");
        assert!(store.tools_ok(None));
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn human_image_size_sparse() {
        let store = tmp_store("size");
        let p = store.root.join("sparse.img");
        let f = std::fs::File::create(&p).unwrap();
        f.set_len(3 * 1024 * 1024).unwrap();
        drop(f);
        assert_eq!(Store::human_image_size(&p), "3.0 MiB");
        assert_eq!(Store::human_image_size(&store.root.join("missing")), "0 B");
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn kernel_argv_defaults_network_on() {
        let store = tmp_store("argv-default");
        let mut c = Config::default();
        c.name = "dev".to_string();
        c.hostname = "sm-x230".to_string();
        c.created = "2026-12-12T00:00:00Z".to_string();
        let a = store.kernel_argv(&c);
        let mut expected = vec![
            store.kernel_path().to_string_lossy().into_owned(),
            "mem=512M".to_string(),
            "seccomp=on".to_string(),
            "ncpus=1".to_string(),
            format!("ubd0={}", store.rootfs_image("dev").display()),
            "root=/dev/ubda".to_string(),
            "rw".to_string(),
            "init=/init".to_string(),
        ];
        if !arch::X86_64 {
            expected.push(format!("stub_exe={}", store.stub_path().display()));
        }
        expected.push("uml4t.hostname=sm-x230".to_string());
        expected.push(format!(
            "vec0:transport=bess,dst={},depth=128,gro=1,mac={}",
            store.runtime_dir("dev").join("bess.sock").display(),
            util::guest_mac("dev")
        ));
        let dns = util::host_dns_servers();
        if !dns.is_empty() {
            expected.push(format!("uml4t.dns={}", dns.join(",")));
        }
        expected.push("panic=-1".to_string());
        expected.push("con=null".to_string());
        expected.push("con0=fd:0,fd:1".to_string());
        expected.push("umid=uml4t-dev".to_string());
        assert_eq!(a, expected);
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn kernel_argv_no_network_fast_io_data_systemd() {
        let store = tmp_store("argv-full");
        std::fs::create_dir_all(store.instance_dir("web")).unwrap();
        std::fs::write(store.data_image("web"), b"").unwrap();
        let mut c = Config::default();
        c.name = "web".to_string();
        c.hostname = "host1".to_string();
        c.mem = "1G".to_string();
        c.cpus = 4;
        c.data_size = "2G".to_string();
        c.network = false;
        c.ssh_port = 2222; // not part of the kernel argv
        c.fast_io = true;
        c.io_cache_mb = 256; // the C++ kernel_argv does not emit io_cache
        c.init = "/sbin/init".to_string();
        let a = store.kernel_argv(&c);
        let mut expected = vec![
            store.kernel_path().to_string_lossy().into_owned(),
            "mem=1G".to_string(),
            "seccomp=on".to_string(),
            "ncpus=4".to_string(),
            format!("ubd0={}", store.rootfs_image("web").display()),
            format!("ubd1={}", store.data_image("web").display()),
            "root=/dev/ubda".to_string(),
            "rw".to_string(),
            "init=/sbin/init".to_string(),
        ];
        if !arch::X86_64 {
            expected.push(format!("stub_exe={}", store.stub_path().display()));
        }
        expected.push("uml4t.hostname=host1".to_string());
        expected.push("uml4t.fast_io=1".to_string());
        expected.push("panic=-1".to_string());
        expected.push("con=null".to_string());
        expected.push("con0=fd:0,fd:1".to_string());
        expected.push("umid=uml4t-web".to_string());
        assert_eq!(a, expected);
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn kernel_argv_host_share_off_is_unchanged() {
        let store = tmp_store("argv-share-off");
        let mut c = Config::default();
        c.name = "dev".to_string();
        c.hostname = "h".to_string();
        c.host_share = "off".to_string();
        let a = store.kernel_argv(&c);
        assert!(a.contains(&"init=/init".to_string()), "{a:?}");
        assert!(!a.iter().any(|x| x.starts_with("hostfs=")), "{a:?}");
        assert!(!a.iter().any(|x| x.starts_with("uml4t.host_mount=")), "{a:?}");
        assert!(!a.iter().any(|x| x.starts_with("uml4t.real_init=")), "{a:?}");
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn kernel_argv_host_share_on() {
        let store = tmp_store("argv-share-on");
        let mut c = Config::default();
        c.name = "dev".to_string();
        c.hostname = "h".to_string();
        c.host_share = "on".to_string();
        let share = store.share_dir("dev");
        let a = store.kernel_argv(&c);
        // kernel_argv creates the share directory for "on", idempotently.
        assert!(share.is_dir(), "share dir not created");
        std::fs::write(share.join(".uml4t-ready"), "x").unwrap();
        let _ = store.kernel_argv(&c);
        assert_eq!(std::fs::read_to_string(share.join(".uml4t-ready")).unwrap(), "x");
        assert!(a.contains(&format!("hostfs={}", share.display())), "{a:?}");
        assert!(a.contains(&"uml4t.host_mount=/mnt/host".to_string()));
        assert!(a.contains(&"init=/usr/local/sbin/u4t-init".to_string()));
        assert!(a.contains(&"uml4t.real_init=/init".to_string()));
        assert!(!a.contains(&"init=/init".to_string()));
        // A custom init is preserved as the real init.
        c.init = "/sbin/init".to_string();
        let a = store.kernel_argv(&c);
        assert!(a.contains(&"uml4t.real_init=/sbin/init".to_string()), "{a:?}");
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn kernel_argv_host_share_auto_needs_the_directory() {
        let store = tmp_store("argv-share-auto");
        let mut c = Config::default();
        c.name = "dev".to_string();
        c.hostname = "h".to_string();
        c.host_share = "auto".to_string();
        let a = store.kernel_argv(&c);
        assert!(!a.iter().any(|x| x.starts_with("hostfs=")), "{a:?}");
        assert!(a.contains(&"init=/init".to_string()));

        std::fs::create_dir_all(store.share_dir("dev")).unwrap();
        let a = store.kernel_argv(&c);
        assert!(a.contains(&format!("hostfs={}", store.share_dir("dev").display())), "{a:?}");
        assert!(a.contains(&"init=/usr/local/sbin/u4t-init".to_string()));
        assert!(a.contains(&"uml4t.real_init=/init".to_string()));
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn kernel_argv_display_off_is_unchanged() {
        let store = tmp_store("argv-display-off");
        let mut c = Config::default();
        c.name = "dev".to_string();
        c.hostname = "h".to_string();
        c.display_mode = "off".to_string();
        let a = store.kernel_argv(&c);
        assert!(!a.iter().any(|x| x.starts_with("virtio_uml.device=")), "{a:?}");
        // Default and explicit "off" produce the same argv.
        let mut d = Config::default();
        d.name = "dev".to_string();
        d.hostname = "h".to_string();
        assert_eq!(a, store.kernel_argv(&d));
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn kernel_argv_display_gpu_adds_virtio_uml_device() {
        let store = tmp_store("argv-display-gpu");
        let mut c = Config::default();
        c.name = "dev".to_string();
        c.hostname = "h".to_string();
        c.display_mode = "gpu".to_string();
        let a = store.kernel_argv(&c);
        let dev = format!(
            "virtio_uml.device={}:16",
            store.runtime_dir("dev").join("gpu.sock").display()
        );
        assert!(a.contains(&dev), "{a:?}");
        let input = format!(
            "virtio_uml.device={}:18",
            store.runtime_dir("dev").join("input.sock").display()
        );
        assert!(a.contains(&input), "{a:?}");
        // The device arguments are kernel parameters of the boot line, placed
        // before the trailing console/umid parameters.
        let pos = a.iter().position(|x| x == &dev).unwrap();
        assert!(a[pos + 1..].contains(&"panic=-1".to_string()));
        let pos = a.iter().position(|x| x == &input).unwrap();
        assert!(a[pos + 1..].contains(&"panic=-1".to_string()));
        // "thin" enables the devices too.
        c.display_mode = "thin".to_string();
        let b = store.kernel_argv(&c);
        assert!(b.contains(&dev));
        assert!(b.contains(&input));
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn kernel_argv_empty_extra_args_leave_argv_unchanged() {
        let store = tmp_store("argv-extra-empty");
        let mut c = Config::default();
        c.name = "dev".to_string();
        c.hostname = "h".to_string();
        let base = store.kernel_argv(&c);
        c.kernel_args = String::new();
        assert_eq!(store.kernel_argv(&c), base);
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn kernel_argv_extra_args_are_appended_in_order() {
        let store = tmp_store("argv-extra-order");
        let mut c = Config::default();
        c.name = "dev".to_string();
        c.hostname = "h".to_string();
        let base = store.kernel_argv(&c);
        c.kernel_args = "seccomp_spin=0 elevator=mq-deadline".to_string();
        let a = store.kernel_argv(&c);
        assert_eq!(&a[..base.len()], &base[..]);
        assert_eq!(
            a[base.len()..].to_vec(),
            vec!["seccomp_spin=0".to_string(), "elevator=mq-deadline".to_string()]
        );
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn kernel_argv_extra_args_ignore_extra_whitespace() {
        let store = tmp_store("argv-extra-ws");
        let mut c = Config::default();
        c.name = "dev".to_string();
        c.hostname = "h".to_string();
        c.kernel_args = "seccomp_spin=0 elevator=mq-deadline".to_string();
        let a = store.kernel_argv(&c);
        c.kernel_args = "  seccomp_spin=0\t\televator=mq-deadline  \n".to_string();
        assert_eq!(store.kernel_argv(&c), a);
        // Whitespace only adds nothing, like the empty string.
        c.kernel_args = " \t ".to_string();
        let mut d = Config::default();
        d.name = "dev".to_string();
        d.hostname = "h".to_string();
        assert_eq!(store.kernel_argv(&c), store.kernel_argv(&d));
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn guest_init_script_has_vk_hook_once_before_getty() {
        let out = guest_init_script();
        let hook = "# --- guest Vulkan shim (alpha)";
        assert_eq!(out.matches(hook).count(), 1, "hook must appear once");
        assert_eq!(out.matches("u4t-vk-install >/run/u4t-vk-install.log").count(), 1);
        // The hook comes before the login banner and the getty section.
        let hook_at = out.find(hook).unwrap();
        assert!(hook_at < out.find("# getty/login, respawned after logout").unwrap());
        // The agetty respawn loop is still the last thing in the script, or
        // "exit" would terminate PID 1 and kill the guest.
        assert!(out
            .trim_end()
            .ends_with("while :; do\n  /sbin/agetty --noclear tty0 xterm-256color\ndone"));
    }

    #[test]
    fn ensure_guest_helpers_writes_share_init_idempotently() {
        let store = tmp_store("helpers");
        let rootfs = store.root.join("rootfs");
        std::fs::create_dir_all(rootfs.join("root")).unwrap();
        ensure_guest_helpers(&rootfs).unwrap();
        let p = rootfs.join("usr/local/sbin/u4t-init");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), guest_files::SHARE_INIT_SCRIPT);
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
        assert!(rootfs.join("init").exists());
        assert_eq!(
            std::fs::read_to_string(rootfs.join("init")).unwrap(),
            guest_init_script()
        );
        assert!(rootfs.join("usr/local/sbin/poweroff").exists());
        assert!(rootfs.join("usr/local/sbin/u4t-net").exists());
        // Running again rewrites the same content.
        ensure_guest_helpers(&rootfs).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), guest_files::SHARE_INIT_SCRIPT);
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn store_paths_layout() {
        let store = tmp_store("paths");
        assert_eq!(store.instance_dir("dev"), store.instances_dir.join("dev"));
        assert_eq!(store.rootfs_image("dev"), store.instances_dir.join("dev/rootfs.ext4"));
        assert_eq!(store.data_image("dev"), store.instances_dir.join("dev/data.ext4"));
        assert_eq!(store.runtime_dir("dev"), store.instances_dir.join("dev/run"));
        assert_eq!(store.share_dir("dev"), store.instances_dir.join("dev/share"));
        assert_eq!(store.base_rootfs(), store.base_dir.join("rootfs"));
        assert_eq!(store.kernel_path(), store.bin_dir.join(arch::KERNEL_ASSET));
        assert_eq!(store.stub_path(), store.bin_dir.join(arch::STUB_ASSET));
        assert_eq!(store.gvproxy_path(), store.bin_dir.join(arch::GVPROXY_ASSET));
        std::fs::remove_dir_all(&store.root).ok();
    }

    // ---- store root / temp dir fallbacks -----------------------------------

    #[test]
    fn store_root_chain_uml4t_home_wins() {
        let writable = |_: &Path| true;
        let (chosen, tried) = store_root_chain(
            Some(Path::new("/custom")),
            Some(Path::new("/home/u")),
            Some(Path::new("/work")),
            Some(Path::new("/opt/bin")),
            &writable,
        );
        assert_eq!(chosen, Some(PathBuf::from("/custom")));
        assert_eq!(tried, vec![PathBuf::from("/custom")]);
    }

    #[test]
    fn store_root_chain_prefers_writable_home() {
        let writable = |p: &Path| p == Path::new("/home/u/.uml4t");
        let (chosen, tried) = store_root_chain(
            None,
            Some(Path::new("/home/u")),
            Some(Path::new("/work")),
            Some(Path::new("/opt/bin")),
            &writable,
        );
        assert_eq!(chosen, Some(PathBuf::from("/home/u/.uml4t")));
        assert_eq!(
            tried,
            vec![
                PathBuf::from("/home/u/.uml4t"),
                PathBuf::from("/work/.uml4t"),
                PathBuf::from("/opt/bin/.uml4t"),
            ]
        );
    }

    #[test]
    fn store_root_chain_unwritable_home_uses_pwd() {
        let writable = |p: &Path| p == Path::new("/work/.uml4t");
        let (chosen, _) = store_root_chain(
            None,
            Some(Path::new("/home/u")),
            Some(Path::new("/work")),
            Some(Path::new("/opt/bin")),
            &writable,
        );
        assert_eq!(chosen, Some(PathBuf::from("/work/.uml4t")));
    }

    #[test]
    fn store_root_chain_falls_back_to_exe_dir() {
        let writable = |p: &Path| p == Path::new("/opt/bin/.uml4t");
        let (chosen, _) = store_root_chain(
            None,
            Some(Path::new("/home/u")),
            Some(Path::new("/work")),
            Some(Path::new("/opt/bin")),
            &writable,
        );
        assert_eq!(chosen, Some(PathBuf::from("/opt/bin/.uml4t")));
    }

    #[test]
    fn store_root_chain_nothing_writable_reports_every_candidate() {
        let writable = |_: &Path| false;
        let (chosen, tried) = store_root_chain(
            None,
            Some(Path::new("/home/u")),
            Some(Path::new("/work")),
            Some(Path::new("/opt/bin")),
            &writable,
        );
        assert_eq!(chosen, None);
        assert_eq!(tried.len(), 3);
    }

    #[test]
    fn store_root_chain_dedupes_equal_bases() {
        let writable = |_: &Path| false;
        let (_, tried) = store_root_chain(
            None,
            Some(Path::new("/same")),
            Some(Path::new("/same")),
            None,
            &writable,
        );
        assert_eq!(tried, vec![PathBuf::from("/same/.uml4t")]);
    }

    #[test]
    fn store_root_chain_without_home_starts_at_pwd() {
        let writable = |_: &Path| true;
        let (chosen, tried) = store_root_chain(
            None,
            None,
            Some(Path::new("/work")),
            Some(Path::new("/opt/bin")),
            &writable,
        );
        assert_eq!(chosen, Some(PathBuf::from("/work/.uml4t")));
        assert_eq!(tried[0], PathBuf::from("/work/.uml4t"));
    }

    #[test]
    fn tmp_dir_prefers_valid_tmpdir() {
        let store = tmp_store("tmpdir-valid");
        let td = std::env::temp_dir().join(format!("uml4t-tmpdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&td);
        std::fs::create_dir_all(&td).unwrap();
        let got = store.tmp_dir_from(Some(&td), None).unwrap();
        assert_eq!(got, td);
        // The store fallback is not created when TMPDIR works.
        assert!(!store.root.join("tmp").exists());
        std::fs::remove_dir_all(&td).ok();
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn tmp_dir_falls_back_to_store_tmp_with_0700() {
        let store = tmp_store("tmpdir-store");
        let bogus = store.root.join("missing-tmpdir");
        let got = store.tmp_dir_from(Some(&bogus), None).unwrap();
        assert_eq!(got, store.root.join("tmp"));
        let mode = std::fs::metadata(&got).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        // Reused on the next call.
        assert_eq!(store.tmp_dir_from(None, None).unwrap(), got);
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn tmp_dir_skips_unwritable_tmpdir() {
        let store = tmp_store("tmpdir-ro");
        let td = std::env::temp_dir().join(format!("uml4t-tmpdir-ro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&td);
        std::fs::create_dir_all(&td).unwrap();
        std::fs::set_permissions(&td, std::fs::Permissions::from_mode(0o500)).unwrap();
        // root ignores permission bits; nothing to assert there.
        if path_writable(&td) {
            std::fs::set_permissions(&td, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::remove_dir_all(&td).ok();
            std::fs::remove_dir_all(&store.root).ok();
            return;
        }
        let got = store.tmp_dir_from(Some(&td), None).unwrap();
        assert_eq!(got, store.root.join("tmp"));
        std::fs::set_permissions(&td, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&td).ok();
        std::fs::remove_dir_all(&store.root).ok();
    }

    #[test]
    fn tmp_dir_falls_back_to_exe_dir() {
        let base = std::env::temp_dir().join(format!("uml4t-tmpdir-exe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let root_file = base.join("store-file");
        std::fs::write(&root_file, b"").unwrap();
        let store = Store::from_root(root_file);
        let exe = base.join("bin");
        std::fs::create_dir_all(&exe).unwrap();
        let got = store.tmp_dir_from(None, Some(&exe)).unwrap();
        assert_eq!(got, exe.join(".uml4t-tmp"));
        assert!(got.is_dir());
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn tmp_dir_error_lists_tried_paths() {
        let base = std::env::temp_dir().join(format!("uml4t-tmpdir-err-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let root_file = base.join("store-file");
        std::fs::write(&root_file, b"").unwrap();
        let store = Store::from_root(root_file);
        let bogus = base.join("bogus-tmpdir");
        let err = store.tmp_dir_from(Some(&bogus), None).unwrap_err();
        assert!(err.contains("no writable temporary directory"), "{err}");
        assert!(err.contains(&bogus.display().to_string()), "{err}");
        assert!(err.contains(&store.root.join("tmp").display().to_string()), "{err}");
        std::fs::remove_dir_all(&base).ok();
    }

    fn append_tar_entry(out: &mut Vec<u8>, name: &str, typeflag: u8, link: &str, payload: &[u8]) {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..108].copy_from_slice(b"0000644\0");
        h[108..116].copy_from_slice(b"0000000\0");
        h[116..124].copy_from_slice(b"0000000\0");
        h[124..136].copy_from_slice(format!("{:011o}\0", payload.len()).as_bytes());
        h[136..148].copy_from_slice(b"00000000000\0");
        h[156] = typeflag;
        h[157..157 + link.len()].copy_from_slice(link.as_bytes());
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        for b in &mut h[148..156] {
            *b = b' ';
        }
        let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        out.extend_from_slice(&h);
        out.extend_from_slice(payload);
        out.resize(out.len() + (512 - payload.len() % 512) % 512, 0);
    }

    #[test]
    fn fix_hardlinks_repairs_broken_symlink() {
        if which("gzip").is_empty() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("uml4t-hardlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Android refuses hardlinks, so build the type '1' entry by hand:
        // a regular file plus a nested hardlink whose link name is root-relative.
        let mut tar = Vec::new();
        append_tar_entry(&mut tar, "usr/bin/coreutils", b'0', "", b"payload");
        append_tar_entry(
            &mut tar,
            "usr/lib/cargo/bin/coreutils/[",
            b'1',
            "usr/bin/coreutils",
            b"",
        );
        tar.extend_from_slice(&[0u8; 1024]);
        let plain = dir.join("a.tar");
        std::fs::write(&plain, &tar).unwrap();
        let archive = dir.join("a.tar.gz");
        let out = std::fs::File::create(&archive).unwrap();
        let st = std::process::Command::new("gzip")
            .arg("-c")
            .arg(&plain)
            .stdout(out)
            .status()
            .unwrap();
        assert!(st.success());

        let rootfs = dir.join("rootfs");
        std::fs::create_dir_all(rootfs.join("usr/bin")).unwrap();
        std::fs::create_dir_all(rootfs.join("usr/lib/cargo/bin/coreutils")).unwrap();
        std::fs::write(rootfs.join("usr/bin/coreutils"), b"payload").unwrap();
        // What targz_extract's hardlink fallback leaves behind on Android.
        std::os::unix::fs::symlink(
            "usr/bin/coreutils",
            rootfs.join("usr/lib/cargo/bin/coreutils/["),
        )
        .unwrap();
        assert!(std::fs::metadata(rootfs.join("usr/lib/cargo/bin/coreutils/[")).is_err());

        fix_hardlinks(&archive, &rootfs).unwrap();
        assert_eq!(
            std::fs::read(rootfs.join("usr/lib/cargo/bin/coreutils/[")).unwrap(),
            b"payload"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "needs network"]
    fn fetch_real_manifest() {
        let dir = std::env::temp_dir().join(format!("uml4t-manifest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join(arch::MANIFEST_ASSET);
        crate::download::http_get_to_file(&asset_url(arch::MANIFEST_ASSET), &dest).unwrap();
        let data = std::fs::read_to_string(&dest).unwrap();
        assert!(data.contains(arch::KERNEL_ASSET), "manifest: {data}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
