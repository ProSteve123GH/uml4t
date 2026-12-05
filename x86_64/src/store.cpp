#include "store.hpp"
#include "arch.hpp"
#include "runtime.hpp"
#include "sha256.hpp"
#include "targz.hpp"

#include <algorithm>
#include <cctype>
#include <cstdio>
#include <cstdlib>
#include <fstream>
#include <sstream>
#include <set>
#include <stdexcept>
#include <utility>
#include <sys/stat.h>
#include <unistd.h>

// Generated from patches/guest/* by tools/embed-patches.sh at build time.
#include "guest_files.inc"

using std::string;
using std::vector;

static void verify_rootfs(const fs::path& root);

static const char* BASE_TAG = arch::base_tag;

// Real systemd for `create --init systemd`, pinned from Ubuntu 26.04.1.
// Prefer the arch-specific runtime-assets release; fall back to the distro
// pool (Ubuntu ports for arm64, the main archive for amd64).
struct SystemdDeb { const char* file; const char* sha; };
#if UML4T_ARCH_X86_64
static const SystemdDeb SYSTEMD_DEBS[] = {
    {"libsystemd0_262.1-1ubuntu1_amd64.deb",
     "d7d6224f59da52b0bf3b912cd3afc134d8f52dc4659634ea0cc7c64eb948c841"},
    {"libudev1_262.1-1ubuntu1_amd64.deb",
     "4e9851a3657b6321238e70725f4d3e8f8c17c1608c401d2500b39ed7fe3bdc05"},
    {"libsystemd-shared_262.1-1ubuntu1_amd64.deb",
     "4acc432f767d5b63e483d1d4df4a9423195bc669235f5182e831dd75375cd083"},
    {"systemd_262.1-1ubuntu1_amd64.deb",
     "88fc938515b9217f91d0d3c20530aac88caec0c8dbd76bf8aff5ec2185969032"},
    {"systemd-sysv_262.1-1ubuntu1_amd64.deb",
     "6957f8b7eb97848f7bb76d47eadd6eaf480ee7b46f252020c034681df3332812"},
    {"udev_262.1-1ubuntu1_amd64.deb",
     "61b9dfe0feb595b998814b5aeeebd76cffdbb958e3442d66c5fac6251c8e7d63"},
};
#else
static const SystemdDeb SYSTEMD_DEBS[] = {
    {"libsystemd0_262.1-1ubuntu1_arm64.deb",
     "631e26b1af7d052f84f3a0940b6e160aa63f95254c7872bd814108a67db87fb9"},
    {"libudev1_262.1-1ubuntu1_arm64.deb",
     "dc692ecd825bf33e76ee329d95ad1c5ade23cec021e354681aeecdcda1183382"},
    {"libsystemd-shared_262.1-1ubuntu1_arm64.deb",
     "4cd27ce66a3feaea31067d619482e5edb80073461c1086f2da03c24765b50729"},
    {"systemd_262.1-1ubuntu1_arm64.deb",
     "a78e03139805e0576de44a777f4095967ee82155ba3621ac96013cb07e82370b"},
    {"systemd-sysv_262.1-1ubuntu1_arm64.deb",
     "f5e5443bc1b26cc83d3b17ddc353835e7bb115eddeda7cfd529156665cde5dc2"},
    {"udev_262.1-1ubuntu1_arm64.deb",
     "3b529b473f1dfd26faa22e5cff8eceea93706723108ccaa6c6ebbc55c05dedde"},
};
#endif

// Kernel, loader, rootfs mirror, userspace network stack and guest support
// files live in their own per-arch GitHub release. That keeps the normal
// "latest" release small and lets the payload be replaced independently.
// A SHA256SUMS asset in the same release is the manifest for all of them.
static const char* ASSETS_TAG = arch::assets_tag;
static const char* ASSETS_BASE = arch::assets_base;
static const char* MANIFEST_ASSET = arch::manifest_asset;
static const char* KERNEL_ASSET = arch::kernel_asset;
static const char* STUB_ASSET = arch::stub_asset;
static const char* GVPROXY_ASSET = arch::gvproxy_asset;
static const char* UBUNTU_ASSET = arch::ubuntu_asset;
static const char* SUPPORT_ASSET = arch::support_asset;

// Default guest credential: root / root. The guest is a single-user dev
// environment; change it inside with `passwd`. See DISCLAIMER.md.
static const char* ROOT_HASH =
    "$6$uml4t$dNwsXH/J2B8pdOh3LYCyps88udFd4CqOJCrPw8WkBe9NsxKWMjKAyenEfolPFi9cKdVYndeMdXL37PP7XAQjj/";

static uint64_t size_bytes(const string& s) {
    string canonical = cfg::canonical_size(s);
    uint64_t mult = 1;
    char last = canonical.empty() ? '\0' : canonical.back();
    if (last == 'K' || last == 'M' || last == 'G' || last == 'T') {
        if (last == 'K') mult = 1024ULL;
        else if (last == 'M') mult = 1024ULL * 1024;
        else if (last == 'G') mult = 1024ULL * 1024 * 1024;
        else mult = 1024ULL * 1024 * 1024 * 1024;
        canonical.pop_back();
    }
    if (canonical.empty()) return 0;
    return strtoull(canonical.c_str(), nullptr, 10) * mult;
}

static string sha256_of(const fs::path& p) {
    return sha256_file(p);
}

static bool sha_matches(const fs::path& p, const string& expected) {
    if (!fs::exists(p)) return false;
    string got = sha256_of(p);
    return got.size() == expected.size() &&
           std::equal(got.begin(), got.end(), expected.begin(), [](char a, char b) {
               return std::tolower((unsigned char)a) == std::tolower((unsigned char)b);
           });
}

// Some hosts resolve github.com to a hijacked address that cannot serve the
// release assets. Pin the real GitHub IPs with curl --resolve first, then fall
// back to the read-only GitHubProxy transport, and only then to plain DNS.
// GitHubProxy is never trusted for integrity - every asset is still verified
// against SHA256SUMS before it is accepted.
//
// Environment overrides:
//   U4T_PIN_IPS=none       disable IP pinning (order: proxy, then direct DNS)
//   U4T_GITHUB_IPS=ip,...  frontend IPs (github.com, api and codeload)
//   U4T_ASSET_IPS=ip,...   CDN IPs (raw, objects and release-assets)
//   U4T_PROXY_BASE         proxy prefix (default https://githubproxy.cc/)
//                          set to "none" to disable the fallback
//   U4T_FORCE_PROXY=1      skip pinning and direct DNS, use the proxy only
static const char* const GITHUB_FRONTENDS[] = {
    "github.com", "api.github.com", "codeload.github.com"};
static const char* const GITHUB_CDN[] = {
    "raw.githubusercontent.com", "objects.githubusercontent.com",
    "release-assets.githubusercontent.com"};
static const char* const DEFAULT_GITHUB_IPS[] = {
    "140.82.112.3", "140.82.113.3", "140.82.114.3", "140.82.116.3",
    "140.82.121.3"};
static const char* const DEFAULT_ASSET_IPS[] = {
    "185.199.108.133", "185.199.109.133", "185.199.110.133",
    "185.199.111.133"};

struct FetchCandidate {
    string url;
    vector<string> extra_args;
    string hint;      // named in the warning that tries this candidate
    string tried_ip;  // non-empty when this candidate pins an IP
};

static vector<string> env_ips(const string& value, const char* const* defaults,
                              size_t count) {
    vector<string> ips;
    if (value.empty()) {
        for (size_t i = 0; i < count; ++i) ips.push_back(defaults[i]);
        return ips;
    }
    for (const string& raw : split(value, ',')) {
        string ip = trim(raw);
        if (ip.empty()) continue;
        if (std::find(ips.begin(), ips.end(), ip) == ips.end()) ips.push_back(ip);
    }
    return ips;
}

static bool github_url(const string& url) {
    for (const char* h : GITHUB_FRONTENDS)
        if (url.rfind(string("https://") + h + "/", 0) == 0) return true;
    for (const char* h : GITHUB_CDN)
        if (url.rfind(string("https://") + h + "/", 0) == 0) return true;
    return false;
}

static vector<FetchCandidate> fetch_candidates(const string& url) {
    const string base = getenv_or("U4T_PROXY_BASE", "https://githubproxy.cc/");
    const bool gh = github_url(url);
    const string proxied = (gh && base != "none") ? base + url : "";
    vector<FetchCandidate> out;
    if (getenv_or("U4T_FORCE_PROXY", "") == "1") {
        if (proxied.empty())
            throw std::runtime_error("U4T_FORCE_PROXY=1 needs a GitHub URL and proxy");
        out.push_back({proxied, {}, "GitHub proxy", ""});
        return out;
    }
    if (gh && getenv_or("U4T_PIN_IPS", "") != "none") {
        vector<string> fe = env_ips(getenv_or("U4T_GITHUB_IPS", ""),
                                    DEFAULT_GITHUB_IPS,
                                    sizeof(DEFAULT_GITHUB_IPS) / sizeof(DEFAULT_GITHUB_IPS[0]));
        vector<string> cdn = env_ips(getenv_or("U4T_ASSET_IPS", ""),
                                     DEFAULT_ASSET_IPS,
                                     sizeof(DEFAULT_ASSET_IPS) / sizeof(DEFAULT_ASSET_IPS[0]));
        // Every frontend with the first CDN IP, then the first frontend with
        // each remaining CDN IP: eight attempts cover all frontend/CDN IPs.
        vector<std::pair<size_t, size_t>> pairs;
        for (size_t i = 0; i < fe.size(); ++i) pairs.push_back({i, 0});
        for (size_t j = 1; j < cdn.size(); ++j) pairs.push_back({0, j});
        for (const auto& p : pairs) {
            if (out.size() >= 8) break;
            vector<string> args = {"-4", "--connect-timeout", "10"};
            for (const char* h : GITHUB_FRONTENDS) {
                args.push_back("--resolve");
                args.push_back(string(h) + ":443:" + fe[p.first]);
            }
            for (const char* h : GITHUB_CDN) {
                args.push_back("--resolve");
                args.push_back(string(h) + ":443:" + cdn[p.second]);
            }
            out.push_back({url, args, "GitHub IP " + fe[p.first], fe[p.first]});
        }
    }
    if (!proxied.empty()) out.push_back({proxied, {}, "GitHub proxy", ""});
    out.push_back({url, {}, "direct DNS", ""});
    return out;
}

static bool is_proxied(const string& url) {
    const string base = getenv_or("U4T_PROXY_BASE", "https://githubproxy.cc/");
    return base != "none" && url.rfind(base, 0) == 0;
}

static int curl_fetch(const string& url, const fs::path& part, bool quiet,
                      const vector<string>& extra_args) {
    // The proxy can reset HTTP/2 streams on large assets; HTTP/1.1 plus
    // --retry-all-errors makes a 35 MB download complete reliably. Detect the
    // flag so older curl builds keep working.
    static const bool retry_all = [] {
        CmdResult r = run_capture({"curl", "--help", "all"});
        return r.out.find("--retry-all-errors") != string::npos;
    }();
    vector<string> args = {"curl", "-fL", "--retry", "3"};
    if (retry_all) args.push_back("--retry-all-errors");
    if (is_proxied(url)) args.push_back("--http1.1");
    args.insert(args.end(), extra_args.begin(), extra_args.end());
    args.push_back(quiet ? "-sS" : "--progress-bar");
    args.push_back("-o");
    args.push_back(part.string());
    args.push_back(url);
    return run_inherit(args);
}

static void download(const string& url, const fs::path& dest, const string& sha,
                     const string& label) {
    if (sha_matches(dest, sha)) {
        info(label + " already cached");
        return;
    }
    fs::path part = dest;
    part += ".part";
    std::error_code ec;
    fs::remove(part, ec);
    info(label + " downloading…");
    vector<FetchCandidate> candidates = fetch_candidates(url);
    int rc = -1;
    bool good = false;
    for (size_t i = 0; i < candidates.size(); ++i) {
        const FetchCandidate& c = candidates[i];
        fs::remove(part, ec);
        int r = curl_fetch(c.url, part, i > 0, c.extra_args);
        rc = r;
        good = r == 0 && sha_matches(part, sha);
        if (good) break;
        if (i + 1 < candidates.size()) {
            string tried = c.tried_ip.empty() ? "" : " (GitHub IP " + c.tried_ip + ")";
            warn(label + (r != 0 ? ": download failed" : ": checksum mismatch") + tried +
                 "; trying " + candidates[i + 1].hint);
        }
    }
    if (!good) {
        fs::remove(part, ec);
        throw std::runtime_error((rc != 0 ? "download failed: " : "checksum mismatch: ") + label);
    }
    fs::rename(part, dest, ec);
    if (ec) throw std::runtime_error("cannot store " + dest.string());
    ok(label + " verified");
}

static string asset_url(const string& name) {
    return string(ASSETS_BASE) + name;
}

// Refresh SHA256SUMS from the runtime-assets release. If the network is down
// but an earlier manifest is cached, keep using it so an installed setup can
// still be repaired and verified offline.
static bool manifest_ok(const fs::path& p) {
    std::ifstream f(p);
    string line;
    while (std::getline(f, line)) {
        if (line.size() < 66) continue;
        bool hash = true;
        for (size_t i = 0; i < 64; ++i)
            if (!std::isxdigit((unsigned char)line[i])) { hash = false; break; }
        if (hash) return true;
    }
    return false;
}

static void refresh_manifest(const fs::path& dest) {
    fs::path part = dest;
    part += ".part";
    std::error_code ec;
    fs::remove(part, ec);
    vector<FetchCandidate> candidates = fetch_candidates(asset_url(MANIFEST_ASSET));
    bool good = false;
    for (size_t i = 0; i < candidates.size(); ++i) {
        const FetchCandidate& c = candidates[i];
        fs::remove(part, ec);
        int rc = curl_fetch(c.url, part, i > 0, c.extra_args);
        good = rc == 0 && manifest_ok(part);
        if (good) break;
        if (i + 1 < candidates.size()) {
            string tried = c.tried_ip.empty() ? "" : " (GitHub IP " + c.tried_ip + ")";
            warn("manifest source failed" + tried + "; trying " + candidates[i + 1].hint);
        }
    }
    if (good) {
        fs::rename(part, dest, ec);
        if (ec) throw std::runtime_error("cannot store runtime asset manifest");
        return;
    }
    fs::remove(part, ec);
    if (fs::exists(dest)) {
        warn("cannot refresh runtime asset manifest; using cached copy");
        return;
    }
    throw std::runtime_error(
        "cannot download the runtime asset manifest from the " +
        string(ASSETS_TAG) + " release");
}

static string manifest_sha(const fs::path& manifest, const string& name) {
    bool found = false;
    string data = read_file(manifest, &found);
    if (!found) return "";
    for (const string& raw : split(data, '\n')) {
        std::istringstream in(trim(raw));
        string sha, file;
        if (!(in >> sha >> file)) continue;
        if (!file.empty() && file[0] == '*') file.erase(0, 1);
        auto slash = file.find_last_of('/');
        if (slash != string::npos) file = file.substr(slash + 1);
        if (file == name) {
            std::transform(sha.begin(), sha.end(), sha.begin(),
                           [](unsigned char c) { return std::tolower(c); });
            return sha;
        }
    }
    return "";
}

static void download_asset(const fs::path& manifest, const string& name,
                           const fs::path& dest, const string& label) {
    string sha = manifest_sha(manifest, name);
    if (sha.empty())
        throw std::runtime_error("runtime asset manifest has no entry for " + name);
    download(asset_url(name), dest, sha, label);
}

static void fix_hardlinks(const fs::path& tar_path, const fs::path& rootfs) {
    std::vector<TarEntry> entries;
    string err;
    if (!targz_entries(tar_path, entries, &err))
        throw std::runtime_error("cannot list Ubuntu tarball: " + err);
    int made = 0;
    for (const auto& e : entries) {
        if (e.type != '1') continue;
        string path = e.name, target = e.link;
        if (path.empty() || target.empty()) continue;
        if (path.front() == '/') path.erase(0, 1);
        if (target.front() == '/') target.erase(0, 1);
        fs::path dst = rootfs / path;
        std::error_code ec;
        ensure_dir(dst.parent_path());
        fs::remove(dst, ec);
        // Keep the replacement link relative so it resolves inside the rootfs
        // both on the host and after mke2fs copies it into the guest image.
        fs::path parent_rel = fs::relative(dst.parent_path(), rootfs, ec);
        if (ec) throw std::runtime_error("cannot resolve " + path);
        std::string up;
        if (parent_rel != ".") {
            for (const auto& part : parent_rel) {
                (void)part;
                up += "../";
            }
        }
        fs::create_symlink(up + target, dst, ec);
        if (ec) throw std::runtime_error("cannot create symlink for " + path);
        ++made;
    }
    if (made == 0) throw std::runtime_error("no hardlink entries found in Ubuntu tarball");
    info("replaced " + std::to_string(made) + " blocked hardlinks with symlinks");
}

// The Ubuntu base image ships root with a locked password ("*"). Replace it
// with the documented default so the respawning getty/login is usable.
static bool set_root_password(const fs::path& rootfs) {
    fs::path shadow = rootfs / "etc/shadow";
    bool found = false;
    string data = read_file(shadow, &found);
    if (!found) return false;
    string line = string("root:") + ROOT_HASH + ":20691:0:99999:7:::";
    vector<string> lines = split(data, '\n');
    bool replaced = false;
    for (string& l : lines) {
        if (starts_with(l, "root:")) {
            l = line;
            replaced = true;
        }
    }
    string out = join(lines, "\n");
    if (!replaced) out = line + "\n" + out;
    return write_file(shadow, out, 0600);
}

// The minimal Ubuntu base has no iproute2, DHCP client or sshd. The
// guest-support archive (built in CI from pinned Ubuntu packages) adds a
// static BusyBox plus Dropbear and its small library dependencies.
static void install_guest_support(const fs::path& rootfs, const fs::path& tar) {
    CmdResult x = run_capture({"tar", "-xzf", tar.string(), "-C", rootfs.string(),
                               "--no-same-owner"},
                              "Installing guest network/SSH support");
    if (!x.ok()) throw std::runtime_error("cannot extract guest support: " + trim(x.err));
    const fs::path required[] = {
        rootfs / "usr/local/bin/busybox",
        rootfs / "usr/sbin/dropbear",
        rootfs / "usr/bin/dropbearkey",
        rootfs / "usr/local/sbin/ip",
    };
    for (const fs::path& p : required) {
        if (!fs::exists(p))
            throw std::runtime_error("guest support archive is missing " + p.string());
    }
}

// The shutdown helpers use a raw reboot syscall number, which differs between
// arm64 (142) and x86_64 (169). Both variants share one embedded source with a
// placeholder so the generated guest files stay identical for arm64 installs.
static string guest_script(const char* body) {
    const string token = "@U4T_REBOOT_NR@";
    string out(body);
    for (size_t p = out.find(token); p != string::npos;
         p = out.find(token, p + string(arch::reboot_nr).size()))
        out.replace(p, token.size(), arch::reboot_nr);
    return out;
}

// Quote a path for use as a single word in a /bin/sh -c command line.
static string sh_quote(const string& s) {
    string q = "'";
    for (char c : s) {
        if (c == '\'') q += "'\\''";
        else q += c;
    }
    q += "'";
    return q;
}

static void install_systemd(const fs::path& cache, const fs::path& rootfs) {
    for (const auto& d : SYSTEMD_DEBS) {
        fs::path deb = cache / d.file;
        try {
            download(string(ASSETS_BASE) + d.file, deb, d.sha,
                     string("systemd component ") + d.file);
        } catch (...) {
            download(string(arch::systemd_fallback) + d.file, deb, d.sha,
                     string("systemd component ") + d.file);
        }
        // dpkg-deb -x spawns its own tar without -C, which resolves archive
        // paths against that tar's working directory. Feed the fsys tarfile
        // stream to our own tar with an explicit destination instead.
        string cmd = "dpkg-deb --fsys-tarfile " + sh_quote(deb.string()) +
                     " | tar -x --no-same-owner -C " + sh_quote(rootfs.string());
        CmdResult x = run_capture({"/bin/sh", "-c", cmd},
                                  "Installing " + string(d.file));
        if (!x.ok())
            throw std::runtime_error("cannot extract " + string(d.file) + ": " + trim(x.err));
    }
}

Store::Store() {
    string home = getenv_or("HOME");
    if (home.empty()) throw std::runtime_error("HOME is not set");
    root = getenv_or("UML4T_HOME", home + "/.uml4t");
    bin_dir = root / "bin";
    cache_dir = root / "cache";
    base_dir = root / "base";
    instances_dir = root / "instances";
    profiles_dir = root / "profiles";
}

fs::path Store::base_rootfs() const { return base_dir / "rootfs"; }
fs::path Store::kernel_path() const { return bin_dir / KERNEL_ASSET; }
fs::path Store::stub_path() const { return bin_dir / STUB_ASSET; }
fs::path Store::gvproxy_path() const { return bin_dir / GVPROXY_ASSET; }
// Keep UML scratch and archive staging on the store's real filesystem:
// /dev/shm is frequently noexec in containers and /tmp can be tiny.
fs::path Store::tmp_dir() const { return root / "tmp"; }

bool Store::base_ready() const {
    return trim(read_file(base_dir / "rootfs" / ".uml4t-ready")) == BASE_TAG;
}

bool Store::tools_ok(std::vector<string>* missing) const {
    std::vector<string> need = {"curl", "tar", "gzip", "mke2fs", "sha256sum", "dpkg-deb"};
    for (const string& t : need) {
        if (which(t).empty()) {
            if (missing) missing->push_back(t);
        }
    }
    return !missing || missing->empty();
}

void Store::setup(bool force) {
    std::vector<string> missing;
    if (!tools_ok(&missing)) {
        for (const string& m : missing) fail("missing dependency: " + m);
        throw std::runtime_error(
            "install dependencies: pkg install -y curl tar gzip e2fsprogs coreutils (Termux) or apt install -y curl tar gzip e2fsprogs coreutils (Debian/Ubuntu)");
    }
    // Create the store-local scratch dir so guests never need /dev/shm.
    for (const fs::path& d : {root, bin_dir, cache_dir, base_dir, instances_dir, profiles_dir, tmp_dir()}) {
        if (!ensure_dir(d)) throw std::runtime_error("cannot create " + d.string());
    }

    fs::path manifest = cache_dir / MANIFEST_ASSET;
    info("refreshing runtime asset manifest (" + string(ASSETS_TAG) + ")…");
    refresh_manifest(manifest);

    fs::path kernel = kernel_path();
    fs::path stub = stub_path();
    fs::path gvproxy = gvproxy_path();
    download_asset(manifest, KERNEL_ASSET, kernel,
                   string("UML kernel 7.2.0-rc4 (") + arch::name +
                       (arch::x86_64 ? ", mainline CI build)" : ", custom CI build)"));
    download_asset(manifest, STUB_ASSET, stub, "loader stub");
    download_asset(manifest, GVPROXY_ASSET, gvproxy, "gvproxy userspace network stack");
    if (chmod(kernel.c_str(), 0755) != 0 || chmod(stub.c_str(), 0755) != 0 ||
        chmod(gvproxy.c_str(), 0755) != 0)
        throw std::runtime_error("cannot mark kernel/stub/gvproxy executable");

    fs::path tar_path = cache_dir / UBUNTU_ASSET;
    fs::path support_tar = cache_dir / SUPPORT_ASSET;
    download_asset(manifest, UBUNTU_ASSET, tar_path,
                   string("Ubuntu 26.04.1 base (") + arch::name + " mirror)");
    download_asset(manifest, SUPPORT_ASSET, support_tar,
                   "guest BusyBox + Dropbear support");

    if (base_ready() && !force) {
        ok("guest rootfs already prepared");
        return;
    }

    fs::path tmp = base_dir / "rootfs.tmp";
    std::error_code ec;
    fs::remove_all(tmp, ec);
    if (ec)
        throw std::runtime_error("cannot clean " + tmp.string() + ": " + ec.message());
    ensure_dir(tmp);

    info("extracting Ubuntu base…");
    CmdResult x = run_capture({"tar", "-xzf", tar_path.string(), "-C", tmp.string(),
                               "--no-same-owner"},
                              "Extracting Ubuntu 26.04.1");
    // A non-zero exit here is expected: Android blocks hardlinks.
    if (!x.ok() && x.err.find("Cannot hard link") == string::npos)
        throw std::runtime_error("tar failed: " + trim(x.err));

    fix_hardlinks(tar_path, tmp);
    install_guest_support(tmp, support_tar);
    install_systemd(cache_dir, tmp);

    // Apply the guest-side patches.
    if (!write_file(tmp / "init", INIT_SCRIPT, 0755))
        throw std::runtime_error("cannot write guest /init");
    ensure_dir(tmp / "usr/local/sbin");
    if (!write_file(tmp / "usr/local/sbin/poweroff", guest_script(POWEROFF_SCRIPT), 0755) ||
        !write_file(tmp / "usr/local/sbin/reboot", guest_script(REBOOT_SCRIPT), 0755))
        throw std::runtime_error("cannot write guest shutdown helpers");
    if (!write_file(tmp / "root/.bashrc", BASHRC_SCRIPT, 0644))
        throw std::runtime_error("cannot write guest /root/.bashrc");

    // systemd units for guests created with `create --init systemd`.
    if (!write_file(tmp / "usr/local/sbin/u4t-net", NET_SCRIPT, 0755))
        throw std::runtime_error("cannot write guest network helper");
    ensure_dir(tmp / "etc/systemd/system/multi-user.target.wants");
    struct Unit { const char* name; const char* body; };
    const Unit units[] = {
        {"u4t-net.service", NET_UNIT},
        {"u4t-dropbear.service", DROPBEAR_UNIT},
        {"u4t-docker.service", DOCKER_UNIT},
    };
    for (const auto& u : units) {
        fs::path dest = tmp / "etc/systemd/system" / u.name;
        if (!write_file(dest, u.body, 0644))
            throw std::runtime_error(string("cannot write ") + u.name);
        fs::path link = tmp / "etc/systemd/system/multi-user.target.wants" / u.name;
        std::error_code link_ec;
        fs::remove(link, link_ec);
        fs::create_symlink("../" + string(u.name), link, link_ec);
    }
    // UML's console is tty0; stock Ubuntu only enables getty@tty1.
    {
        fs::path link = tmp / "etc/systemd/system/multi-user.target.wants/getty@tty0.service";
        std::error_code link_ec;
        fs::remove(link, link_ec);
        fs::create_symlink("/usr/lib/systemd/system/getty@.service", link, link_ec);
    }
    if (!set_root_password(tmp))
        throw std::runtime_error("cannot set the default guest password");
    write_file(tmp / "etc/issue",
               "Ubuntu 26.04.1 LTS (UML4T) \\n \\l\n\n", 0644);
    write_file(tmp / ".uml4t-ready", string(BASE_TAG) + "\n", 0644);

    run_capture({"chmod", "-R", "go+rX", tmp.string()});

    verify_rootfs(tmp);

    if (!fs::exists(tmp / "bin/bash") || !fs::exists(tmp / "usr/bin/coreutils") ||
        !fs::exists(tmp / "init") || !fs::exists(tmp / "sbin/init"))
        throw std::runtime_error("extracted rootfs is incomplete");

    fs::path final = base_rootfs();
    fs::remove_all(final, ec);
    fs::rename(tmp, final, ec);
    if (ec) throw std::runtime_error("cannot activate guest rootfs");
    ok("guest rootfs ready: Ubuntu 26.04.1 LTS");
}

void Store::doctor() const {
    rule("doctor");
    std::vector<string> missing;
    bool deps = tools_ok(&missing);
    if (deps) ok("host tools present");
    else {
        fail("missing tools: " + join(missing, ", "));
        info("fix: pkg install -y curl tar gzip e2fsprogs coreutils (Termux) or apt install -y curl tar gzip e2fsprogs coreutils (Debian/Ubuntu)");
    }
    fs::path manifest = cache_dir / MANIFEST_ASSET;
    auto check_asset = [&](const char* name, const fs::path& p, const char* label) {
        string sha = manifest_sha(manifest, name);
        if (sha.empty()) {
            warn(string(label) + ": runtime asset manifest not cached (run: uml4t setup)");
        } else if (sha_matches(p, sha)) {
            ok(string(label) + " checksum matches " + ASSETS_TAG);
        } else {
            fail(string(label) + " missing or checksum mismatch (run: uml4t setup)");
        }
    };
    check_asset(KERNEL_ASSET, kernel_path(), "kernel");
    check_asset(STUB_ASSET, stub_path(), "stub");
    check_asset(GVPROXY_ASSET, gvproxy_path(), "gvproxy");
    if (base_ready()) ok("guest rootfs prepared (" + string(BASE_TAG) + ")");
    else fail("guest rootfs not prepared (run: uml4t setup)");
    if (fs::exists(base_rootfs() / "usr/local/sbin/poweroff"))
        ok("guest patches applied (init, login, shutdown helpers)");
    else fail("guest patches missing");
    if (fs::exists(base_rootfs() / "usr/sbin/dropbear") &&
        fs::exists(base_rootfs() / "usr/local/bin/busybox"))
        ok("guest network + SSH support installed");
    else fail("guest network/SSH support missing (run: uml4t setup --force)");
    string shadow = read_file(base_rootfs() / "etc/shadow");
    if (shadow.find(string("root:") + ROOT_HASH + ":") != string::npos)
        ok("default guest login configured (root / root)");
    else warn("guest root password is not set up");
    CmdResult mh = run_capture({"mke2fs", "-h"});
    std::string help = mh.out + mh.err;
    if (help.find("-d root-directory") != string::npos)
        ok("mke2fs supports offline population (-d)");
    else warn("mke2fs may not support -d; ext4 image creation can fail");
    CmdResult sec = run_capture({"sh", "-c", "test -w /proc/self/attr/current"});
    (void)sec;
    info("store: " + root.string());
}

void Store::validate_name(const string& name) {
    if (name.empty() || name.size() > 40)
        throw std::runtime_error("name must be 1-40 characters");
    if (name[0] == '.' || name[0] == '-')
        throw std::runtime_error("name cannot start with '.' or '-'");
    for (char c : name) {
        bool okc = (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
                   (c >= '0' && c <= '9') || c == '.' || c == '_' || c == '-';
        if (!okc) throw std::runtime_error("name may only use A-Z a-z 0-9 . _ -");
    }
}

bool Store::valid_size(const string& s) {
    return cfg::valid_size(s);
}

bool Store::exists(const string& name) const {
    return fs::is_directory(instance_dir(name));
}

fs::path Store::instance_dir(const string& name) const {
    return instances_dir / name;
}
fs::path Store::rootfs_image(const string& name) const {
    return instance_dir(name) / "rootfs.ext4";
}
fs::path Store::data_image(const string& name) const {
    return instance_dir(name) / "data.ext4";
}
fs::path Store::runtime_dir(const string& name) const {
    return instance_dir(name) / "run";
}

Config Store::load(const string& name) const {
    fs::path p = instance_dir(name) / "config";
    Config c = cfg::load(p);
    c.name = name;
    if (c.hostname.empty()) c.hostname = detect_hostname();
    if (c.ssh_port == 0) c.ssh_port = derive_ssh_port(c.name);
    if (c.dns.empty()) c.dns = host_dns_servers();
    return c;
}

void Store::save(const Config& c) const {
    ensure_dir(instance_dir(c.name));
    Config fixed = c;
    fixed.name = c.name;
    if (fixed.hostname.empty()) fixed.hostname = detect_hostname();
    if (fixed.ssh_port == 0) fixed.ssh_port = derive_ssh_port(fixed.name);
    if (fixed.created.empty()) fixed.created = now_iso();
    if (fixed.dns.empty()) fixed.dns = host_dns_servers();
    string err;
    if (!cfg::save(instance_dir(fixed.name) / "config", fixed, &err))
        throw std::runtime_error("cannot write config for " + fixed.name + ": " + err);
}

std::vector<Config> Store::list() const {
    std::vector<Config> out;
    std::error_code ec;
    if (!fs::is_directory(instances_dir, ec)) return out;
    for (const auto& e : fs::directory_iterator(instances_dir, ec)) {
        if (!e.is_directory()) continue;
        try {
            out.push_back(load(e.path().filename().string()));
        } catch (...) {
        }
    }
    std::sort(out.begin(), out.end(),
              [](const Config& a, const Config& b) { return a.name < b.name; });
    return out;
}

// A rootfs copied from the other architecture, or one whose symlinks were
// flattened by an old mke2fs, boots into "Exec format error" / "No init found"
// instead of telling the user what is wrong. Reject it before writing an image.
static void verify_rootfs(const fs::path& root) {
    const unsigned want = arch::x86_64 ? 0x3e : 0xb7;  // EM_X86_64 / EM_AARCH64
    auto machine = [](const fs::path& p, unsigned* out) {
        std::ifstream f(p, std::ios::binary);
        unsigned char h[20] = {0};
        if (!f.read((char*)h, sizeof h)) return false;
        if (h[0] != 0x7f || h[1] != 'E' || h[2] != 'L' || h[3] != 'F') return false;
        *out = (unsigned)h[18] | ((unsigned)h[19] << 8);
        return true;
    };
    const char* bins[] = {"usr/bin/dash", "usr/lib/systemd/systemd",
                          "usr/local/bin/busybox"};
    for (const char* rel : bins) {
        unsigned m = 0;
        if (!machine(root / rel, &m) || m != want)
            throw std::runtime_error(string("rootfs has a wrong-architecture ") + rel +
                                     "; remove ~/.uml4t/base and rerun setup");
    }
    for (const char* rel : {"bin/sh", "sbin", "lib", "usr/sbin/init"}) {
        std::error_code ec;
        if (!fs::is_symlink(root / rel, ec))
            throw std::runtime_error(string("rootfs lost symlink ") + rel +
                                     "; remove ~/.uml4t/base and rerun setup");
    }
    std::error_code ec;
    auto perms = fs::status(root / "init", ec).permissions();
    if (ec || (perms & fs::perms::owner_exec) == fs::perms::none)
        throw std::runtime_error("guest /init is not executable; rerun setup");
}

// mke2fs -d normally preserves symlinks and modes, but an older e2fsprogs on
// the host can flatten them into plain files. Rewrite the paths PID 1 depends
// on directly in the image, so first boot cannot fail with "Exec format error"
// or "No init found" even when the host's mke2fs mishandled them.
static void debugfs_cmd(const fs::path& img, const string& cmd) {
    CmdResult r = run_capture({"debugfs", "-w", "-R", cmd, img.string()});
    if (!r.ok()) warn("image fix failed (" + cmd + "): " + trim(r.err.empty() ? r.out : r.err));
}

static void image_write(const fs::path& img, const string& path, const string& body,
                        unsigned mode) {
    fs::path tmp = img.string() + ".u4tfix." + std::to_string((long)getpid());
    if (!write_file(tmp, body, 0600)) {
        warn("cannot stage image file " + path);
        return;
    }
    debugfs_cmd(img, "rm " + path);
    debugfs_cmd(img, "write " + tmp.string() + " " + path);
    char m[16];
    std::snprintf(m, sizeof(m), "0100%o", mode & 0777u);
    debugfs_cmd(img, "sif " + path + " mode " + m);
    fs::remove(tmp);
}

static void image_symlink(const fs::path& img, const string& path, const string& target) {
    debugfs_cmd(img, "rm " + path);
    debugfs_cmd(img, "symlink " + path + " " + target);
}

static void fix_image_init(const fs::path& img) {
    image_write(img, "/init", INIT_SCRIPT, 0755);
    image_write(img, "/usr/local/sbin/poweroff", guest_script(POWEROFF_SCRIPT), 0755);
    image_write(img, "/usr/local/sbin/reboot", guest_script(REBOOT_SCRIPT), 0755);
    image_symlink(img, "/bin", "usr/bin");
    image_symlink(img, "/usr/bin/sh", "dash");
    image_symlink(img, "/sbin", "usr/sbin");
    image_symlink(img, "/lib", "usr/lib");
    image_symlink(img, "/usr/sbin/init", "/usr/lib/systemd/systemd");
}

void Store::make_images(const Config& cfg) const {
    verify_rootfs(base_rootfs());
    fs::path rootfs = rootfs_image(cfg.name);
    std::error_code ec;
    fs::remove(rootfs, ec);
    CmdResult r = run_capture({"mke2fs", "-q", "-t", "ext4", "-F",
                               "-L", "uml4t-" + cfg.name,
                               "-E", "root_owner=0:0",
                               "-d", base_rootfs().string(),
                               rootfs.string(), cfg.disk_size},
                              "Creating " + cfg.disk_size + " ext4 root disk");
    if (!r.ok()) {
        fs::remove(rootfs, ec);
        throw std::runtime_error("mke2fs failed:\n" + trim(r.err));
    }
    fix_image_init(rootfs);
    if (cfg.data_size != "0") {
        fs::path data = data_image(cfg.name);
        fs::remove(data, ec);
        CmdResult d = run_capture({"mke2fs", "-q", "-t", "ext4", "-F",
                                   "-L", "uml4t-data-" + cfg.name,
                                   data.string(), cfg.data_size},
                                  "Creating " + cfg.data_size + " ext4 data disk");
        if (!d.ok()) {
            fs::remove(data, ec);
            throw std::runtime_error("mke2fs (data) failed:\n" + trim(d.err));
        }
    }
}

void Store::create(const Config& cfg) {
    validate_name(cfg.name);
    if (exists(cfg.name)) throw std::runtime_error("container already exists: " + cfg.name);
    if (!base_ready()) {
        info("guest rootfs not found; running setup first");
        setup(false);
    }
    if (!valid_size(cfg.mem) || cfg.mem == "0")
        throw std::runtime_error("invalid memory size: " + cfg.mem);
    if (!valid_size(cfg.disk_size) || cfg.disk_size == "0")
        throw std::runtime_error("invalid disk size: " + cfg.disk_size);
    if (!valid_size(cfg.data_size))
        throw std::runtime_error("invalid data disk size: " + cfg.data_size);
    if (size_bytes(cfg.disk_size) < 256ULL * 1024 * 1024)
        throw std::runtime_error("root disk must be at least 256M: " + cfg.disk_size);
    if (cfg.data_size != "0" && size_bytes(cfg.data_size) < 64ULL * 1024 * 1024)
        throw std::runtime_error("data disk must be at least 64M: " + cfg.data_size);
    if (cfg.cpus < 1 || cfg.cpus > 64)
        throw std::runtime_error("cpus must be between 1 and 64");
    if (cfg.ssh_port < 0 || (cfg.ssh_port != 0 &&
                             (cfg.ssh_port < 1024 || cfg.ssh_port > 65535)))
        throw std::runtime_error("ssh port must be between 1024 and 65535");
    Config fixed = cfg;
    fixed.hostname = sanitize_hostname(cfg.hostname.empty() ? detect_hostname() : cfg.hostname);
    if (fixed.hostname.empty())
        throw std::runtime_error("invalid hostname: " + cfg.hostname);
    if (fixed.ssh_port == 0) fixed.ssh_port = derive_ssh_port(fixed.name);

    if (!ensure_dir(instance_dir(cfg.name)))
        throw std::runtime_error("cannot create instance directory");
    try {
        make_images(fixed);
        save(fixed);
    } catch (...) {
        std::error_code ec;
        fs::remove_all(instance_dir(cfg.name), ec);
        throw;
    }
}

void Store::cleanup_uml_dir(const string& name) const {
    std::error_code ec;
    fs::remove_all(getenv_or("HOME") + "/.uml/uml4t-" + name, ec);
}

void Store::remove(const string& name) {
    if (!exists(name)) throw std::runtime_error("no such container: " + name);
    cleanup_orphan_runtime(*this, name);
    std::error_code ec;
    fs::remove_all(instance_dir(name), ec);
    cleanup_uml_dir(name);
}

void Store::rename(const string& from, const string& to) {
    validate_name(to);
    if (!exists(from)) throw std::runtime_error("no such container: " + from);
    if (exists(to)) throw std::runtime_error("container already exists: " + to);
    std::error_code ec;
    fs::rename(instance_dir(from), instance_dir(to), ec);
    if (ec) throw std::runtime_error("rename failed: " + ec.message());
    Config c = load(to);
    c.name = to;
    save(c);
    cleanup_uml_dir(from);
}

void Store::reset_data(const string& name) {
    Config c = load(name);
    std::error_code ec;
    fs::remove(rootfs_image(name), ec);
    fs::remove(data_image(name), ec);
    fs::remove(instance_dir(name) / "console.log", ec);
    make_images(c);
    c.created = now_iso();
    save(c);
}

std::vector<std::string> Store::kernel_argv(const Config& cfg) const {
    std::vector<std::string> a;
    a.push_back(kernel_path().string());
    a.push_back("mem=" + cfg.mem);
    a.push_back("seccomp=on");
    a.push_back("ncpus=" + std::to_string(cfg.cpus));
    a.push_back("ubd0=" + rootfs_image(cfg.name).string());
    if (cfg.data_size != "0" && fs::exists(data_image(cfg.name)))
        a.push_back("ubd1=" + data_image(cfg.name).string());
    a.push_back("root=/dev/ubda");
    a.push_back("rw");
    a.push_back("init=" + (cfg.init.empty() ? string("/init") : cfg.init));
    // The arm64 UML fork takes an external SKAS stub; mainline x86_64 UML
    // embeds it in the kernel image and ignores this parameter.
    if (!arch::x86_64) a.push_back("stub_exe=" + stub_path().string());
    a.push_back("uml4t.hostname=" + (cfg.hostname.empty() ? detect_hostname() : cfg.hostname));
    if (cfg.fast_io) {
        // Opt-in marker for /init: it tries a noatime remount and puts apt's
        // package cache in tmpfs. Journal-off is deliberately excluded. The
        // UML kernel rejects noatime in rootflags, so it is not passed here.
        a.push_back("uml4t.fast_io=1");
    }
    if (cfg.network) {
        fs::path bess = runtime_dir(cfg.name) / "bess.sock";
        a.push_back("vec0:transport=bess,dst=" + bess.string() +
                    ",depth=128,gro=1,mac=" + guest_mac(cfg.name));
        // gvproxy hardcodes /etc/resolv.conf, which Android does not have.
        // Hand the guest the host's resolvers instead of relying on its DNS.
        std::vector<std::string> dns = host_dns_servers();
        if (!dns.empty()) a.push_back("uml4t.dns=" + join(dns, ","));
    }
    a.push_back("panic=-1");
    a.push_back("con=null");
    a.push_back("con0=fd:0,fd:1");
    a.push_back("umid=uml4t-" + cfg.name);
    return a;
}

std::string Store::human_image_size(const fs::path& p) {
    return human_size(::file_size(p));
}
