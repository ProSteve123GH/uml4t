#include "store.hpp"

#include <algorithm>
#include <cctype>
#include <cstdlib>
#include <fstream>
#include <set>
#include <stdexcept>
#include <sys/stat.h>

// Generated from patches/guest/* by tools/embed-patches.sh at build time.
#include "guest_files.inc"

using std::string;
using std::vector;

static const char* BASE_TAG = "ubuntu-26.04.1";
static const char* KERNEL_URL =
    "https://github.com/michaelamoetoevsky/uml4termux/releases/download/v0.5.0/linux-bionic";
static const char* KERNEL_SHA =
    "6970ada592e49c03f90e1b422ffb38ea0ceced9d9d1de1c5120542126a426c02";
static const char* STUB_URL =
    "https://github.com/michaelamoetoevsky/uml4termux/releases/download/v0.5.0/stub_exe";
static const char* STUB_SHA =
    "731c48d5bf42ef25e26625af6a02627a5d658bf9f67d6f7fc443d6d644d6e52e";
static const char* UBUNTU_URL =
    "https://cdimage.ubuntu.com/ubuntu-base/releases/26.04/release/"
    "ubuntu-base-26.04.1-base-arm64.tar.gz";
static const char* UBUNTU_SHA =
    "5a1906794ced63a71a8119c3f211ef5f0bbe0a243001b4bbd41fdf80c5b219fd";

// Default guest credential: root / root. The guest is a single-user dev
// environment; change it inside with `passwd`. See DISCLAIMER.md.
static const char* ROOT_HASH =
    "$6$uml4t$dNwsXH/J2B8pdOh3LYCyps88udFd4CqOJCrPw8WkBe9NsxKWMjKAyenEfolPFi9cKdVYndeMdXL37PP7XAQjj/";

static string sha256_of(const fs::path& p) {
    CmdResult r = run_capture({"sha256sum", p.string()});
    if (!r.ok()) return "";
    std::string s = trim(r.out);
    auto sp = s.find_first_of(" \t");
    return sp == string::npos ? s : s.substr(0, sp);
}

static bool sha_matches(const fs::path& p, const string& expected) {
    if (!fs::exists(p)) return false;
    string got = sha256_of(p);
    return got.size() == expected.size() &&
           std::equal(got.begin(), got.end(), expected.begin(), [](char a, char b) {
               return std::tolower((unsigned char)a) == std::tolower((unsigned char)b);
           });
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
    int rc = run_inherit({"curl", "-fL", "--retry", "3", "--progress-bar",
                          "-o", part.string(), url});
    if (rc != 0) {
        fs::remove(part, ec);
        throw std::runtime_error("download failed: " + label);
    }
    if (!sha_matches(part, sha)) {
        fs::remove(part, ec);
        throw std::runtime_error("checksum mismatch: " + label);
    }
    fs::rename(part, dest, ec);
    if (ec) throw std::runtime_error("cannot store " + dest.string());
    ok(label + " verified");
}

static void fix_hardlinks(const fs::path& tar_path, const fs::path& rootfs) {
    CmdResult r = run_capture({"tar", "-tvzf", tar_path.string()},
                              "Resolving hardlinks (Android blocks them)");
    if (!r.ok()) throw std::runtime_error("cannot list Ubuntu tarball");
    int made = 0;
    for (const string& line : split(r.out, '\n')) {
        auto pos = line.find(" link to ");
        if (pos == string::npos) continue;
        string left = line.substr(0, pos);
        string target = trim(line.substr(pos + 9));
        auto sp = left.find_last_of(' ');
        if (sp == string::npos) continue;
        string path = trim(left.substr(sp + 1));
        if (path.empty() || target.empty()) continue;
        fs::path dst = rootfs / path;
        std::error_code ec;
        ensure_dir(dst.parent_path());
        fs::remove(dst, ec);
        fs::create_symlink("/" + target, dst, ec);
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

Store::Store() {
    string home = getenv_or("HOME");
    if (home.empty()) throw std::runtime_error("HOME is not set");
    root = getenv_or("UML4T_HOME", home + "/.uml4t");
    bin_dir = root / "bin";
    cache_dir = root / "cache";
    base_dir = root / "base";
    instances_dir = root / "instances";
}

fs::path Store::base_rootfs() const { return base_dir / "rootfs"; }
fs::path Store::kernel_path() const { return bin_dir / "linux-bionic"; }
fs::path Store::stub_path() const { return bin_dir / "stub_exe"; }

bool Store::base_ready() const {
    return trim(read_file(base_dir / "rootfs" / ".uml4t-ready")) == BASE_TAG;
}

bool Store::tools_ok(std::vector<string>* missing) const {
    std::vector<string> need = {"curl", "tar", "gzip", "cpio", "mke2fs", "sha256sum"};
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
            "install dependencies: pkg install -y curl tar gzip cpio e2fsprogs coreutils");
    }
    for (const fs::path& d : {root, bin_dir, cache_dir, base_dir, instances_dir}) {
        if (!ensure_dir(d)) throw std::runtime_error("cannot create " + d.string());
    }

    fs::path kernel = kernel_path();
    fs::path stub = stub_path();
    download(KERNEL_URL, kernel, KERNEL_SHA, "UML kernel 7.2.0-rc4 (arm64)");
    download(STUB_URL, stub, STUB_SHA, "loader stub");
    if (chmod(kernel.c_str(), 0755) != 0 || chmod(stub.c_str(), 0755) != 0)
        throw std::runtime_error("cannot mark kernel/stub executable");

    fs::path tar_path = cache_dir / "ubuntu-base-26.04.1-arm64.tar.gz";
    download(UBUNTU_URL, tar_path, UBUNTU_SHA, "Ubuntu 26.04.1 base (arm64)");

    if (base_ready() && !force) {
        ok("guest rootfs already prepared");
        return;
    }

    fs::path tmp = base_dir / "rootfs.tmp";
    std::error_code ec;
    fs::remove_all(tmp, ec);
    ensure_dir(tmp);

    info("extracting Ubuntu base…");
    CmdResult x = run_capture({"tar", "-xzf", tar_path.string(), "-C", tmp.string(),
                               "--no-same-owner"},
                              "Extracting Ubuntu 26.04.1");
    // A non-zero exit here is expected: Android blocks hardlinks.
    if (!x.ok() && x.err.find("Cannot hard link") == string::npos)
        throw std::runtime_error("tar failed: " + trim(x.err));

    fix_hardlinks(tar_path, tmp);

    // Apply the guest-side patches.
    if (!write_file(tmp / "init", INIT_SCRIPT, 0755))
        throw std::runtime_error("cannot write guest /init");
    ensure_dir(tmp / "usr/local/sbin");
    if (!write_file(tmp / "usr/local/sbin/poweroff", POWEROFF_SCRIPT, 0755) ||
        !write_file(tmp / "usr/local/sbin/reboot", REBOOT_SCRIPT, 0755))
        throw std::runtime_error("cannot write guest shutdown helpers");
    if (!write_file(tmp / "root/.bashrc", BASHRC_SCRIPT, 0644))
        throw std::runtime_error("cannot write guest /root/.bashrc");
    if (!set_root_password(tmp))
        throw std::runtime_error("cannot set the default guest password");
    write_file(tmp / "etc/issue",
               "Ubuntu 26.04.1 LTS (UML4T) \\n \\l\n\n", 0644);
    write_file(tmp / ".uml4t-ready", string(BASE_TAG) + "\n", 0644);

    run_capture({"chmod", "-R", "go+rX", tmp.string()});

    if (!fs::exists(tmp / "bin/bash") || !fs::exists(tmp / "usr/bin/coreutils") ||
        !fs::exists(tmp / "init"))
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
        info("fix: pkg install -y curl tar gzip cpio e2fsprogs coreutils");
    }
    if (sha_matches(kernel_path(), KERNEL_SHA)) ok("kernel checksum matches release");
    else fail("kernel missing or checksum mismatch (run: uml4t setup)");
    if (sha_matches(stub_path(), STUB_SHA)) ok("stub checksum matches release");
    else fail("stub missing or checksum mismatch (run: uml4t setup)");
    if (base_ready()) ok("guest rootfs prepared (" + string(BASE_TAG) + ")");
    else fail("guest rootfs not prepared (run: uml4t setup)");
    if (fs::exists(base_rootfs() / "usr/local/sbin/poweroff"))
        ok("guest patches applied (init, login, shutdown helpers)");
    else fail("guest patches missing");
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
    if (s.empty()) return false;
    size_t digits = s.size();
    char last = s.back();
    if (last == 'K' || last == 'k' || last == 'M' || last == 'm' || last == 'G' ||
        last == 'g' || last == 'T' || last == 't')
        digits = s.size() - 1;
    if (digits == 0) return false;
    for (size_t i = 0; i < digits; ++i)
        if (s[i] < '0' || s[i] > '9') return false;
    return true;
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
    Config c;
    c.name = name;
    fs::path p = instance_dir(name) / "config";
    bool found = false;
    string data = read_file(p, &found);
    if (!found) throw std::runtime_error("no such container: " + name);
    for (const string& raw : split(data, '\n')) {
        string line = trim(raw);
        if (line.empty() || line[0] == '#') continue;
        auto eq = line.find('=');
        if (eq == string::npos) continue;
        string k = trim(line.substr(0, eq));
        string v = trim(line.substr(eq + 1));
        if (k == "name") c.name = v;
        else if (k == "mem") c.mem = v;
        else if (k == "cpus") c.cpus = std::max(1, std::atoi(v.c_str()));
        else if (k == "disk_size") c.disk_size = v;
        else if (k == "data_size") c.data_size = v;
        else if (k == "image") c.image = v;
        else if (k == "hostname") c.hostname = v;
        else if (k == "created") c.created = v;
    }
    if (c.hostname.empty()) c.hostname = detect_hostname();
    return c;
}

void Store::save(const Config& cfg) const {
    ensure_dir(instance_dir(cfg.name));
    string data;
    data += "name=" + cfg.name + "\n";
    data += "mem=" + cfg.mem + "\n";
    data += "cpus=" + std::to_string(cfg.cpus) + "\n";
    data += "disk_size=" + cfg.disk_size + "\n";
    data += "data_size=" + cfg.data_size + "\n";
    data += "image=" + cfg.image + "\n";
    data += "hostname=" + (cfg.hostname.empty() ? detect_hostname() : cfg.hostname) + "\n";
    data += "created=" + (cfg.created.empty() ? now_iso() : cfg.created) + "\n";
    if (!write_file(instance_dir(cfg.name) / "config", data, 0644))
        throw std::runtime_error("cannot write config for " + cfg.name);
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

void Store::make_images(const Config& cfg) const {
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
    if (cfg.cpus < 1 || cfg.cpus > 64)
        throw std::runtime_error("cpus must be between 1 and 64");
    Config fixed = cfg;
    fixed.hostname = sanitize_hostname(cfg.hostname.empty() ? detect_hostname() : cfg.hostname);
    if (fixed.hostname.empty())
        throw std::runtime_error("invalid hostname: " + cfg.hostname);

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
    a.push_back("init=/init");
    a.push_back("stub_exe=" + stub_path().string());
    a.push_back("uml4t.hostname=" + (cfg.hostname.empty() ? detect_hostname() : cfg.hostname));
    a.push_back("panic=-1");
    a.push_back("con=null");
    a.push_back("con0=fd:0,fd:1");
    a.push_back("umid=uml4t-" + cfg.name);
    return a;
}

std::string Store::human_image_size(const fs::path& p) {
    return human_size(::file_size(p));
}
