#include "runtime.hpp"
#include "arch.hpp"
#include "cli.hpp"
#include "store.hpp"
#include "targz.hpp"
#include "guest_files.inc"

#include <algorithm>
#include <cerrno>
#include <cctype>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <ctime>
#include <fcntl.h>
#include <fstream>
#include <iostream>
#include <signal.h>
#include <string>
#include <sys/stat.h>
#include <unistd.h>
#include <vector>

using std::string;
using std::vector;

static const char* UML4T_VERSION = "1.3.2";

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------
static void usage() {
    cli::print_usage();
}

static uint64_t disk_usage(const fs::path& p);

// Report a mutating command that was suppressed by global --dry-run.
static bool dry_run_skip(const string& action) {
    if (!cli::dry_run) return false;
    info("Dry-run: would " + action);
    return true;
}

static uint64_t parse_size_bytes(const string& s) {
    if (s.empty()) return 0;
    string canonical = cfg::canonical_size(s);
    string digits = canonical;
    uint64_t mult = 1;
    char last = canonical.back();
    if (!std::isdigit(static_cast<unsigned char>(last))) {
        digits = canonical.substr(0, canonical.size() - 1);
        if (last == 'K' || last == 'k') mult = 1024ULL;
        else if (last == 'M' || last == 'm') mult = 1024ULL * 1024;
        else if (last == 'G' || last == 'g') mult = 1024ULL * 1024 * 1024;
        else if (last == 'T' || last == 't') mult = 1024ULL * 1024 * 1024 * 1024;
        else return 0;
    }
    if (digits.empty()) return 0;
    errno = 0;
    char* end = nullptr;
    unsigned long long n = std::strtoull(digits.c_str(), &end, 10);
    if (errno || end == digits.c_str() || *end != '\0') return 0;
    return static_cast<uint64_t>(n) * mult;
}

static string archive_stamp() {
    std::time_t t = std::time(nullptr);
    std::tm tm{};
    localtime_r(&t, &tm);
    char buf[32];
    std::strftime(buf, sizeof(buf), "%Y%m%d-%H%M%S", &tm);
    return buf;
}

static void version() {
    if (cli::json) {
        std::printf("{\"version\":\"%s\",\"kernel\":\"%s 7.2.0-rc4\",\"arch\":\"%s\","
                    "\"base\":\"Ubuntu 26.04.1 LTS\","
                    "\"network\":\"gvproxy BESS + Dropbear sshd\"}\n",
                    UML4T_VERSION, arch::kernel_asset, arch::name);
        return;
    }
    std::printf("uml4t %s (%s)\n", UML4T_VERSION, arch::name);
    std::printf("  kernel: %s 7.2.0-rc4 (%s CI build)\n", arch::kernel_asset,
                arch::x86_64 ? "mainline x86_64 UML" : "downstream arm64 UML port");
    std::printf("  base:   Ubuntu 26.04.1 LTS (%s)\n", arch::name);
    std::printf("  net:    gvproxy BESS userspace stack + Dropbear sshd\n");
}

static void require_instance(Store& store, const string& name) {
    if (!store.exists(name)) throw std::runtime_error("no such container: " + name);
}

static bool live_instance(Store& store, const string& name) {
    if (!runtime_active(store, name)) return false;
    if (!fs::exists(runtime_paths(store, name).sock)) {
        cleanup_orphan_runtime(store, name);
        return false;
    }
    return true;
}

static void ensure_setup(Store& store) {
    if (store.base_ready()) return;
    info("no base image yet; running setup");
    store.setup(false);
}

static bool config_get_value(const Config& c, const string& key, string& out) {
    if (key == "instance.name") out = c.name;
    else if (key == "instance.hostname") out = c.hostname;
    else if (key == "instance.image") out = c.image;
    else if (key == "instance.created") out = c.created;
    else if (key == "resources.memory") out = c.mem;
    else if (key == "resources.cpus") out = std::to_string(c.cpus);
    else if (key == "resources.root_disk") out = c.disk_size;
    else if (key == "resources.data_disk") out = c.data_size;
    else if (key == "backend.type") out = c.backend;
    else if (key == "backend.kernel") out = c.kernel;
    else if (key == "backend.kernel_args") out = c.kernel_args;
    else if (key == "backend.fast_io") out = c.fast_io ? "1" : "0";
    else if (key == "backend.io_cache") out = std::to_string(c.io_cache_mb);
    else if (key == "network.mode") out = c.network ? "gvproxy" : "none";
    else if (key == "network.enabled") out = c.network ? "1" : "0";
    else if (key == "network.ssh_port") out = std::to_string(c.ssh_port);
    else if (key == "network.dns") out = join(c.dns, ",");
    else if (key == "boot.autostart") out = c.autostart ? "1" : "0";
    else if (key == "boot.init") out = c.init;
    else if (key == "boot.env") out = join(c.env, ",");
    else if (key == "boot.ready_timeout") out = std::to_string(c.ready_timeout);
    else if (key == "logging.level") out = c.log_level;
    else if (key == "logging.file") out = c.log_file;
    else if (key == "forward.count") out = std::to_string(c.forwards.size());
    else return false;
    return true;
}

static bool config_set_value(Config& c, const string& key, const string& value,
                             string& err, bool& restart) {
    restart = false;
    if (key == "instance.hostname") c.hostname = sanitize_hostname(value);
    else if (key == "resources.memory") { c.mem = cfg::canonical_size(value, "M"); restart = true; }
    else if (key == "resources.cpus") { c.cpus = std::atoi(value.c_str()); restart = true; }
    else if (key == "resources.root_disk") { c.disk_size = cfg::canonical_size(value, "G"); restart = true; }
    else if (key == "resources.data_disk") { c.data_size = cfg::canonical_size(value, "G"); restart = true; }
    else if (key == "backend.type") { c.backend = value; restart = true; }
    else if (key == "backend.kernel") { c.kernel = value; restart = true; }
    else if (key == "backend.kernel_args") { c.kernel_args = value; restart = true; }
    else if (key == "backend.fast_io") { c.fast_io = (value == "1" || value == "true" || value == "yes"); restart = true; }
    else if (key == "backend.io_cache") { c.io_cache_mb = static_cast<unsigned>(std::atoi(value.c_str())); restart = true; }
    else if (key == "network.mode") {
        if (value == "none" || value == "off") c.network = false;
        else if (value == "gvproxy") c.network = true;
        else { err = "network.mode must be gvproxy or none"; return false; }
        restart = true;
    }
    else if (key == "network.enabled") { c.network = (value == "1" || value == "true" || value == "yes"); restart = true; }
    else if (key == "network.ssh_port") { c.ssh_port = std::atoi(value.c_str()); restart = true; }
    else if (key == "network.dns") { c.dns = split(value, ','); restart = true; }
    else if (key == "boot.autostart") c.autostart = (value == "1" || value == "true" || value == "yes");
    else if (key == "boot.init") { c.init = value; restart = true; }
    else if (key == "boot.env") c.env = split(value, ',');
    else if (key == "boot.ready_timeout") c.ready_timeout = std::atoi(value.c_str());
    else if (key == "logging.level") c.log_level = value;
    else if (key == "logging.file") c.log_file = value;
    else {
        err = "unknown key: " + key;
        return false;
    }
    auto errors = cfg::validate(c);
    if (!errors.empty()) {
        err = errors.front();
        return false;
    }
    return true;
}

static void config_restart_hint(const string& name, bool restart) {
    if (restart)
        info("restart required: uml4t instance restart " + name);
}

static int config_interactive_edit(Config& c) {
    static const char* fields[] = {
        "instance.hostname", "resources.memory", "resources.cpus",
        "resources.root_disk", "resources.data_disk", "backend.fast_io",
        "backend.io_cache", "network.enabled", "network.ssh_port",
        "network.dns", "boot.autostart", "boot.ready_timeout",
        "logging.level"
    };
    for (;;) {
        std::printf("Config · %s\n", c.name.c_str());
        for (size_t i = 0; i < sizeof(fields) / sizeof(fields[0]); ++i) {
            string value;
            config_get_value(c, fields[i], value);
            std::printf("  %2zu. %-24s %s\n", i + 1, fields[i], value.c_str());
        }
        std::printf("  q. save and quit\n");
        std::printf("choice> ");
        std::fflush(stdout);
        string line;
        if (!std::getline(std::cin, line)) return 0;
        line = trim(line);
        if (line == "q" || line == "Q") return 0;
        size_t idx = static_cast<size_t>(std::atoi(line.c_str()));
        if (idx == 0 || idx > sizeof(fields) / sizeof(fields[0])) {
            fail("choose 1-13 or q");
            continue;
        }
        std::printf("new value> ");
        std::fflush(stdout);
        if (!std::getline(std::cin, line)) return 0;
        line = trim(line);
        if (line.empty()) continue;
        string err;
        bool restart = false;
        if (!config_set_value(c, fields[idx - 1], line, err, restart)) {
            fail(err);
            continue;
        }
        config_restart_hint(c.name, restart);
    }
}

static int cmd_config(Store& store, const vector<string>& a) {
    if (a.size() < 3) throw std::runtime_error("config needs a container name");
    const string canonical = a[1];
    const string sub = canonical.substr(std::string("config-").size());
    const string name = a[2];
    require_instance(store, name);
    Config c = store.load(name);
    fs::path path = store.instance_dir(name) / "config";

    if (sub == "show") {
        if (cli::json) std::printf("%s\n", cfg::to_json(c).c_str());
        else std::fputs(cfg::serialize(c).c_str(), stdout);
        return 0;
    }
    if (sub == "get") {
        if (a.size() < 4) throw std::runtime_error("config get needs a key");
        string value;
        if (!config_get_value(c, a[3], value)) {
            fail("unknown key: " + a[3]);
            return 1;
        }
        std::printf("%s\n", value.c_str());
        return 0;
    }
    if (sub == "set") {
        if (a.size() < 5) throw std::runtime_error("config set needs a key and a value");
        string err;
        bool restart = false;
        if (!config_set_value(c, a[3], a[4], err, restart)) {
            fail(err);
            return 1;
        }
        if (dry_run_skip("set " + a[3] + " for " + name)) return 0;
        if (!cfg::save(path, c, &err)) {
            fail(err);
            return 1;
        }
        ok("set " + a[3]);
        config_restart_hint(name, restart);
        return 0;
    }
    if (sub == "reset") {
        if (dry_run_skip("reset configuration of " + name)) return 0;
        Config fresh;
        fresh.name = c.name;
        fresh.hostname = c.hostname;
        fresh.created = c.created;
        string err;
        if (!cfg::save(path, fresh, &err)) {
            fail(err);
            return 1;
        }
        ok("config reset to defaults");
        return 0;
    }
    if (sub == "validate") {
        auto errors = cfg::validate(c);
        if (errors.empty()) { ok("configuration valid"); return 0; }
        for (const auto& e : errors) fail(e);
        return 1;
    }
    if (sub == "migrate") {
        bool migrated = false;
        Config loaded = cfg::load(path, &migrated);
        if (!migrated && loaded.schema_version >= 2) {
            ok("configuration already v2");
            return 0;
        }
        if (dry_run_skip("migrate configuration of " + name)) return 0;
        string err;
        if (!cfg::save(path, loaded, &err)) {
            fail(err);
            return 1;
        }
        ok("migrated to v2");
        return 0;
    }
    if (sub == "edit") {
        if (dry_run_skip("edit configuration of " + name)) return 0;
        bool force_interactive = a.size() >= 4 && a[3] == "--interactive";
        string editor = getenv_or("VISUAL");
        if (editor.empty()) editor = getenv_or("EDITOR");
        if (force_interactive || editor.empty() || !isatty(STDIN_FILENO)) {
            int rc = config_interactive_edit(c);
            string err;
            if (!cfg::save(path, c, &err)) { fail(err); return 1; }
            ok("configuration updated");
            return rc;
        }
        fs::path tmp = path.string() + ".edit." + std::to_string(static_cast<long>(getpid()));
        if (!write_file(tmp, cfg::serialize(c), 0600)) {
            fail("cannot create editor temp file");
            return 1;
        }
        vector<string> cmd;
        for (const auto& part : split(editor, ' ')) if (!part.empty()) cmd.push_back(part);
        cmd.push_back(tmp.string());
        int rc = run_inherit(cmd);
        if (rc != 0) {
            fs::remove(tmp);
            fail("editor exited with status " + std::to_string(rc));
            return 1;
        }
        string err;
        bool edited_migrated = false;
        Config edited = cfg::load(tmp, &edited_migrated);
        auto errors = cfg::validate(edited);
        if (!errors.empty()) {
            fail(errors.front());
            fs::remove(tmp);
            return 1;
        }
        if (!cfg::save(path, edited, &err)) {
            fail(err);
            fs::remove(tmp);
            return 1;
        }
        fs::remove(tmp);
        ok("configuration updated");
        return 0;
    }
    fail("unknown config subcommand: " + sub);
    return 2;
}

static string debugfs_mode(mode_t mode) {
    char buf[32];
    /* debugfs sif wants the full octal mode: 0100755 = regular file, 0755.
     * "010755" would be a FIFO (010000) and wedge systemd readers. */
    std::snprintf(buf, sizeof(buf), "0100%o", static_cast<unsigned>(mode & 0777));
    return buf;
}

static bool debugfs_write_file(const fs::path& img, const string& guest_path,
                               const string& content, mode_t mode, string& err) {
    fs::path tmp = img.string() + ".repair." + std::to_string(static_cast<long>(getpid()));
    if (!write_file(tmp, content, 0600)) {
        err = "cannot create repair temp file";
        return false;
    }
    string rcmd = "rm " + guest_path;
    CmdResult r = run_capture({"debugfs", "-w", "-R", rcmd, img.string()});
    (void)r;  // absent file is fine
    string wcmd = "write " + tmp.string() + " " + guest_path;
    r = run_capture({"debugfs", "-w", "-R", wcmd, img.string()});
    if (!r.ok()) {
        err = trim(r.err.empty() ? r.out : r.err);
        fs::remove(tmp);
        return false;
    }
    string mcmd = "sif " + guest_path + " mode " + debugfs_mode(mode);
    r = run_capture({"debugfs", "-w", "-R", mcmd, img.string()});
    fs::remove(tmp);
    if (!r.ok()) {
        err = trim(r.err.empty() ? r.out : r.err);
        return false;
    }
    return true;
}

static bool debugfs_symlink(const fs::path& img, const string& link_path,
                            const string& target, string& err) {
    CmdResult r = run_capture({"debugfs", "-w", "-R", "rm " + link_path, img.string()});
    (void)r;  // absent link is fine
    r = run_capture({"debugfs", "-w", "-R",
                     "symlink " + link_path + " " + target, img.string()});
    if (!r.ok()) {
        err = trim(r.err.empty() ? r.out : r.err);
        return false;
    }
    return true;
}

static int cmd_repair(Store& store, const vector<string>& a) {
    if (a.size() < 3) throw std::runtime_error("repair needs a container name");
    const string name = a[2];
    require_instance(store, name);
    if (live_instance(store, name))
        throw std::runtime_error(name + " is running; stop it before repair");

    bool do_init = false, do_resolv = false, do_fsck = false, do_systemd = false, do_all = false;
    for (size_t i = 3; i < a.size(); ++i) {
        if (a[i] == "--init") do_init = true;
        else if (a[i] == "--resolv") do_resolv = true;
        else if (a[i] == "--fsck") do_fsck = true;
        else if (a[i] == "--systemd") do_systemd = true;
        else if (a[i] == "--all") do_all = true;
        else throw std::runtime_error("unknown repair option: " + a[i]);
    }
    if (!do_init && !do_resolv && !do_fsck && !do_systemd && !do_all) do_all = true;
    if (do_all) { do_init = true; do_resolv = true; do_fsck = true; }

    if (cli::dry_run) {
        info("[dry-run] would repair " + name + " (init=" + (do_init ? "yes" : "no") +
             ", resolv=" + (do_resolv ? "yes" : "no") + ", fsck=" + (do_fsck ? "yes" : "no") +
             ", systemd=" + (do_systemd ? "yes" : "no") + ")");
        return 0;
    }

    Config c = store.load(name);
    fs::path img = store.rootfs_image(name);
    banner("repair · " + name);
    if (do_fsck) {
        if (which("e2fsck").empty()) warn("e2fsck is missing; skipping filesystem check");
        else {
            CmdResult r = run_capture({"e2fsck", "-fy", img.string()}, "Checking ext4 filesystem");
            if (r.ok()) ok("ext4 filesystem check complete");
            else if (r.status == 1) ok("ext4 filesystem repaired");
            else warn("e2fsck reported problems: " + trim(r.err.empty() ? r.out : r.err));
        }
    }
    if (do_init) {
        string err;
        if (!debugfs_write_file(img, "/init", INIT_SCRIPT, 0755, err)) {
            fail("cannot repair /init: " + err);
            return 1;
        }
        if (!debugfs_write_file(img, "/usr/local/sbin/poweroff", POWEROFF_SCRIPT, 0755, err) ||
            !debugfs_write_file(img, "/usr/local/sbin/reboot", REBOOT_SCRIPT, 0755, err) ||
            !debugfs_write_file(img, "/root/.bashrc", BASHRC_SCRIPT, 0644, err)) {
            fail("cannot repair guest helper scripts: " + err);
            return 1;
        }
        ok("guest init and helpers restored");
    }
    if (do_resolv) {
        string err;
        if (!debugfs_write_file(img, "/etc/resolv.conf", "", 0644, err)) {
            fail("cannot repair /etc/resolv.conf: " + err);
            return 1;
        }
        ok("resolv.conf replaced with a regular file");
    }
    if (do_systemd) {
        string err;
        const char* wants = "/etc/systemd/system/multi-user.target.wants";
        struct UnitFile { const char* path; const char* body; mode_t mode; };
        const UnitFile files[] = {
            {"/usr/local/sbin/u4t-net", NET_SCRIPT, 0755},
            {"/etc/systemd/system/u4t-net.service", NET_UNIT, 0644},
            {"/etc/systemd/system/u4t-dropbear.service", DROPBEAR_UNIT, 0644},
            {"/etc/systemd/system/u4t-docker.service", DOCKER_UNIT, 0644},
        };
        for (const auto& f : files) {
            if (!debugfs_write_file(img, f.path, f.body, f.mode, err)) {
                fail("cannot repair " + string(f.path) + ": " + err);
                return 1;
            }
        }
        const string links[][2] = {
            {string(wants) + "/getty@tty0.service", "/usr/lib/systemd/system/getty@.service"},
            {string(wants) + "/u4t-net.service", "../u4t-net.service"},
            {string(wants) + "/u4t-dropbear.service", "../u4t-dropbear.service"},
            {string(wants) + "/u4t-docker.service", "../u4t-docker.service"},
        };
        for (const auto& l : links) {
            if (!debugfs_symlink(img, l[0], l[1], err)) {
                fail("cannot repair " + l[0] + ": " + err);
                return 1;
            }
        }
        ok("systemd units and tty0 getty restored");
    }
    info("start with: uml4t start " + name);
    return 0;
}

struct ProcStat {
    long utime = 0, stime = 0, rss_pages = 0, starttime = 0;
};

static bool read_proc_stat(pid_t pid, ProcStat& out) {
    bool found = false;
    string data = read_file(fs::path("/proc") / std::to_string(pid) / "stat", &found);
    if (!found) return false;
    auto close = data.rfind(')');
    if (close == string::npos) return false;
    vector<string> f = split(trim(data.substr(close + 1)), ' ');
    // After comm: state(3) ppid(4) ... utime(14) stime(15) ... starttime(22) ... rss(24)
    auto num = [&](size_t n) -> long {
        size_t idx = n - 3;
        return idx < f.size() ? std::atol(f[idx].c_str()) : 0;
    };
    out.utime = num(14);
    out.stime = num(15);
    out.starttime = num(22);
    out.rss_pages = num(24);
    return true;
}

static int cmd_stats(Store& store, const vector<string>& a) {
    if (a.size() < 3) throw std::runtime_error("stats needs a container name");
    Config c = store.load(a[2]);
    pid_t sup = -1, guest = -1;
    bool live = runtime_active(store, c.name, &sup, &guest);
    ProcStat ps;
    if (sup > 0) read_proc_stat(sup, ps);
    long rss_kb = ps.rss_pages * static_cast<long>(sysconf(_SC_PAGESIZE)) / 1024;
    uint64_t root_used = disk_usage(store.rootfs_image(c.name));
    uint64_t data_used = c.data_size != "0" ? disk_usage(store.data_image(c.name)) : 0;

    if (cli::json) {
        std::printf("{\"name\":\"%s\",\"state\":\"%s\",\"cpus\":%d,\"memory\":\"%s\","
                    "\"supervisor\":%d,\"guest\":%d,\"rss_kb\":%ld,"
                    "\"root_used\":%llu,\"data_used\":%llu,\"ssh_port\":%d}\n",
                    c.name.c_str(), live ? "running" : "stopped", c.cpus, c.mem.c_str(),
                    sup, guest, rss_kb,
                    static_cast<unsigned long long>(root_used),
                    static_cast<unsigned long long>(data_used), c.ssh_port);
        return 0;
    }
    banner("stats · " + c.name);
    kv("state", live ? "running" : "stopped");
    kv("supervisor", sup > 0 ? std::to_string(sup) : "-");
    kv("guest", guest > 0 ? std::to_string(guest) : "-");
    kv("memory", c.mem);
    kv("cpus", std::to_string(c.cpus));
    if (live) kv("host RSS", std::to_string(rss_kb) + " KiB");
    kv("root disk", c.disk_size + " (" + human_size(root_used) + " on disk)");
    if (c.data_size != "0") kv("data disk", c.data_size + " (" + human_size(data_used) + " on disk)");
    if (c.network) kv("ssh", "127.0.0.1:" + std::to_string(c.ssh_port));
    return 0;
}

static int cmd_network(Store& store, const vector<string>& a) {
    if (a.size() < 3) throw std::runtime_error("network needs a container name");
    const string canonical = a[1];
    const string sub = canonical.substr(std::string("network-").size());
    const string name = a[2];
    require_instance(store, name);
    Config c = store.load(name);
    fs::path path = store.instance_dir(name) / "config";

    if (sub == "inspect") {
        banner("network · " + c.name);
        kv("backend", c.network ? "gvproxy (BESS / NAT / DHCP)" : "disabled");
        if (!c.network) return 0;
        kv("guest", "192.168.127.2");
        kv("gateway", "192.168.127.1");
        kv("dns", join(c.dns, ","));
        kv("ssh", "127.0.0.1:" + std::to_string(c.ssh_port) + " -> guest :22");
        rule("forwards");
        if (c.forwards.empty()) info("none");
        else for (const auto& r : c.forwards)
            std::printf("  %s:%d -> 192.168.127.2:%d (%s)\n",
                        r.host.c_str(), r.host_port, r.guest_port, r.proto.c_str());
        return 0;
    }

    if (sub == "dns") {
        if (a.size() < 4) throw std::runtime_error("network dns needs at least one server");
        c.dns.clear();
        for (size_t i = 3; i < a.size(); ++i) c.dns.push_back(a[i]);
        if (dry_run_skip("update dns of " + name)) return 0;
        string err;
        if (!cfg::save(path, c, &err)) { fail(err); return 1; }
        ok("dns updated");
        info("restart required: uml4t instance restart " + name);
        return 0;
    }

    if (sub == "forward-add") {
        ForwardRule r;
        if (a.size() >= 4 && a[3].find(':') != string::npos) {
            auto parts = split(a[3], ':');
            if (parts.size() != 2) { fail("use HOST_PORT:GUEST_PORT"); return 1; }
            r.host_port = std::atoi(parts[0].c_str());
            r.guest_port = std::atoi(parts[1].c_str());
        } else {
            for (size_t i = 3; i + 1 < a.size(); ++i) {
                if (a[i] == "--host-port") r.host_port = std::atoi(a[++i].c_str());
                else if (a[i] == "--guest-port") r.guest_port = std::atoi(a[++i].c_str());
                else if (a[i] == "--host") r.host = a[++i];
            }
        }
        if (r.host_port < 1024 || r.host_port > 65535) {
            fail("host port must be 1024-65535 (unprivileged only)");
            return 1;
        }
        if (r.guest_port < 1 || r.guest_port > 65535) {
            fail("guest port must be 1-65535");
            return 1;
        }
        for (const auto& existing : c.forwards)
            if (existing.host == r.host && existing.host_port == r.host_port) {
                fail("host port already forwarded: " + std::to_string(r.host_port));
                return 1;
            }
        if (dry_run_skip("add forward " + std::to_string(r.host_port) +
                         " -> guest :" + std::to_string(r.guest_port) + " for " + name)) return 0;
        r.name = "f" + std::to_string(c.forwards.size() + 1);
        c.forwards.push_back(r);
        string err;
        if (!cfg::save(path, c, &err)) { fail(err); return 1; }
        ok("forward added: " + r.host + ":" + std::to_string(r.host_port) +
           " -> guest :" + std::to_string(r.guest_port));
        info("restart required: uml4t instance restart " + name);
        return 0;
    }

    if (sub == "forward-list") {
        if (c.forwards.empty()) { info("no forwards"); return 0; }
        for (const auto& r : c.forwards)
            std::printf("  %s:%d -> 192.168.127.2:%d (%s)\n",
                        r.host.c_str(), r.host_port, r.guest_port, r.proto.c_str());
        return 0;
    }

    if (sub == "forward-rm") {
        if (a.size() < 4) throw std::runtime_error("network forward rm needs a host port");
        int port = std::atoi(a[3].c_str());
        auto before = c.forwards.size();
        c.forwards.erase(std::remove_if(c.forwards.begin(), c.forwards.end(),
            [&](const ForwardRule& r) { return r.host_port == port; }), c.forwards.end());
        if (c.forwards.size() == before) { fail("no forward on host port " + std::to_string(port)); return 1; }
        if (dry_run_skip("remove forward " + std::to_string(port) + " from " + name)) return 0;
        string err;
        if (!cfg::save(path, c, &err)) { fail(err); return 1; }
        ok("forward removed: " + std::to_string(port));
        info("restart required: uml4t instance restart " + name);
        return 0;
    }

    fail("unknown network subcommand: " + sub);
    return 2;
}

static uint64_t file_blocks(const fs::path& p) {
    struct stat st {};
    if (stat(p.c_str(), &st) != 0) return 0;
    return static_cast<uint64_t>(st.st_blocks) * 512ULL;
}

static uint64_t disk_usage(const fs::path& p) {
    std::error_code ec;
    if (!fs::is_directory(p, ec)) return file_blocks(p);
    uint64_t total = 0;
    for (fs::recursive_directory_iterator it(p, ec), end; it != end; it.increment(ec)) {
        if (ec) break;
        if (it->is_regular_file(ec)) total += file_blocks(it->path());
    }
    return total;
}

static string pad(const string& s, size_t w) {
    if (s.size() >= w) return s;
    return s + string(w - s.size(), ' ');
}

static string pad_colored(const string& plain, const string& colored, size_t w) {
    if (plain.size() >= w) return colored;
    return colored + string(w - plain.size(), ' ');
}



static bool g_create_force_wizard = false;
static bool g_create_no_wizard = false;
static bool g_create_yes = false;
static bool g_create_dry_run = false;
static string g_create_profile;

static void apply_builtin_profile(Config& c, const string& profile) {
    if (profile.empty() || profile == "custom") return;
    if (profile == "default") { c.mem = "512M"; c.cpus = 1; c.disk_size = "2G"; }
    else if (profile == "dev") { c.mem = "1G"; c.cpus = 2; c.disk_size = "4G"; }
    else if (profile == "build") { c.mem = "2G"; c.cpus = 4; c.disk_size = "8G"; }
    else if (profile == "fast-io") { c.mem = "512M"; c.cpus = 1; c.disk_size = "2G"; c.fast_io = true; }
    else if (profile == "minimal") { c.mem = "256M"; c.cpus = 1; c.disk_size = "2G"; c.network = false; }
    else if (profile == "docker") { c.mem = "1G"; c.cpus = 2; c.disk_size = "8G"; }
    else throw std::runtime_error("unknown profile: " + profile);
}

static string prompt_value(const string& label, const string& def) {
    std::printf("%s [%s]: ", label.c_str(), def.c_str());
    std::fflush(stdout);
    string line;
    if (!std::getline(std::cin, line)) return def;
    line = trim(line);
    return line.empty() ? def : line;
}

static bool run_create_wizard(Config& c) {
    std::printf("Create wizard · %s\n", c.name.c_str());
    string profile = prompt_value("profile (default/dev/build/fast-io/minimal/docker/custom)",
                                  g_create_profile.empty() ? "default" : g_create_profile);
    apply_builtin_profile(c, profile);

    auto ask = [&](const string& key, const string& label) {
        string current;
        config_get_value(c, key, current);
        string value = prompt_value(label, current);
        string err;
        bool restart = false;
        if (!config_set_value(c, key, value, err, restart)) {
            fail(err);
            return false;
        }
        return true;
    };

    if (!ask("resources.memory", "memory")) return false;
    if (!ask("resources.cpus", "cpus")) return false;
    if (!ask("resources.root_disk", "root disk (e.g. 4G or bare 4 = GiB)")) return false;
    if (!ask("resources.data_disk", "data disk (0 = none; bare number = GiB)")) return false;
    std::printf("\n  init: 1 = current UML4T /init, 2 = systemd (/sbin/init)\n");
    string init_choice = prompt_value("init (1/2, default 1)", "1");
    c.init = (init_choice == "2") ? "/sbin/init" : "/init";
    if (!ask("instance.hostname", "hostname")) return false;
    if (!ask("network.enabled", "network (1/0)")) return false;
    if (c.network && !ask("network.ssh_port", "ssh port (0 = auto)")) return false;
    if (!ask("backend.fast_io", "fast I/O (1/0)")) return false;

    std::printf("\nSummary:\n");
    std::printf("  memory %s · cpus %d · disk %s · network %s · ssh %d · init %s\n",
                c.mem.c_str(), c.cpus, c.disk_size.c_str(), c.network ? "on" : "off",
                c.ssh_port, c.init.c_str());
    string confirm = prompt_value("create now? (y/N)", "n");
    if (confirm != "y" && confirm != "Y" && confirm != "yes") {
        info("create cancelled");
        return false;
    }
    return true;
}

static bool create_has_flags(const vector<string>& a) {
    for (size_t i = 2; i < a.size(); ++i)
        if (!a[i].empty() && a[i][0] == '-' && a[i] != "--help" && a[i] != "-h") return true;
    return false;
}

static Config parse_create(const vector<string>& a) {
    g_create_force_wizard = false;
    g_create_no_wizard = false;
    g_create_yes = false;
    g_create_dry_run = false;
    g_create_profile.clear();
    Config c;
    c.hostname = detect_hostname();
    for (size_t i = 2; i < a.size(); ++i) {
        const string& x = a[i];
        auto need = [&](const char* what) -> string {
            if (i + 1 >= a.size()) throw std::runtime_error(string("missing value for ") + what);
            return a[++i];
        };
        if (x == "-m" || x == "--mem") c.mem = cfg::canonical_size(need("--mem"), "M");
        else if (x == "-c" || x == "--cpus") c.cpus = std::atoi(need("--cpus").c_str());
        else if (x == "-s" || x == "--disk") c.disk_size = cfg::canonical_size(need("--disk"), "G");
        else if (x == "-d" || x == "--data") c.data_size = cfg::canonical_size(need("--data"), "G");
        else if (x == "--init") {
            string v = need("--init");
            if (v == "systemd" || v == "/sbin/init") c.init = "/sbin/init";
            else if (v == "current" || v == "/init") c.init = "/init";
            else throw std::runtime_error("--init must be 'current' or 'systemd'");
        }
        else if (x == "-H" || x == "--hostname") c.hostname = need("--hostname");
        else if (x == "-p" || x == "--ssh-port") c.ssh_port = std::atoi(need("--ssh-port").c_str());
        else if (x == "--no-network") c.network = false;
        else if (x == "--wizard") g_create_force_wizard = true;
        else if (x == "--no-wizard") g_create_no_wizard = true;
        else if (x == "--yes" || x == "-y") g_create_yes = true;
        else if (x == "--dry-run") g_create_dry_run = true;
        else if (x == "--profile") g_create_profile = need("--profile");
        else if (x == "--fast-io") c.fast_io = true;
        else if (x == "--io-cache") c.io_cache_mb = static_cast<unsigned>(std::atoi(need("--io-cache").c_str()));
        else if (x == "-h" || x == "--help") {
            usage();
            std::exit(0);
        } else if (!x.empty() && x[0] == '-') {
            throw std::runtime_error("unknown create option: " + x);
        } else if (c.name.empty()) {
            c.name = x;
        } else {
            throw std::runtime_error("unexpected argument: " + x);
        }
    }
    if (c.name.empty()) throw std::runtime_error("create needs a name");
    if (c.ssh_port < 0 || (c.ssh_port != 0 &&
                           (c.ssh_port < 1024 || c.ssh_port > 65535)))
        throw std::runtime_error("ssh port must be between 1024 and 65535");
    if (c.ssh_port == 0) c.ssh_port = derive_ssh_port(c.name);
    return c;
}

static bool profile_is_builtin(const string& name) {
    return name == "default" || name == "dev" || name == "build" ||
           name == "fast-io" || name == "minimal" || name == "docker";
}

static Config profile_config(const Store& store, const string& name) {
    Config c;
    c.name = "profile-" + name;
    if (profile_is_builtin(name)) {
        apply_builtin_profile(c, name);
        c.hostname = detect_hostname();
        c.ssh_port = 0;
        c.dns = host_dns_servers();
        return c;
    }
    fs::path p = store.profiles_dir / (name + ".ini");
    if (!fs::exists(p)) throw std::runtime_error("no such profile: " + name);
    return cfg::load(p);
}

static int cmd_profile(Store& store, const vector<string>& a) {
    const string sub = a[1].substr(std::string("profile-").size());

    if (sub == "list") {
        banner("profiles");
        rule("built-in");
        for (const char* n : {"default", "dev", "build", "fast-io", "minimal", "docker"})
            std::printf("  • %s\n", n);
        if (fs::exists(store.profiles_dir)) {
            rule("saved");
            for (const auto& e : fs::directory_iterator(store.profiles_dir)) {
                if (e.path().extension() == ".ini")
                    std::printf("  • %s\n", e.path().stem().c_str());
            }
        }
        return 0;
    }
    if (sub == "show") {
        if (a.size() < 3) throw std::runtime_error("profile show needs a profile name");
        Config c = profile_config(store, a[2]);
        std::fputs(cfg::serialize(c).c_str(), stdout);
        return 0;
    }
    if (sub == "save") {
        if (a.size() < 4) throw std::runtime_error("profile save needs an instance and a profile name");
        Config c = store.load(a[2]);
        if (dry_run_skip("save profile " + a[3] + " from " + a[2])) return 0;
        c.name = "profile-" + a[3];
        fs::path p = store.profiles_dir / (a[3] + ".ini");
        string err;
        if (!cfg::save(p, c, &err)) { fail(err); return 1; }
        ok("saved profile " + a[3]);
        return 0;
    }
    if (sub == "apply") {
        if (a.size() < 4) throw std::runtime_error("profile apply needs an instance and a profile name");
        Config c = store.load(a[2]);
        Config p = profile_config(store, a[3]);
        string old_name = c.name, old_host = c.hostname, old_created = c.created, old_port = std::to_string(c.ssh_port);
        c = p;
        c.name = old_name;
        c.hostname = old_host.empty() ? p.hostname : old_host;
        c.created = old_created;
        c.ssh_port = std::atoi(old_port.c_str());
        string err;
        auto errors = cfg::validate(c);
        if (!errors.empty()) { fail(errors.front()); return 1; }
        if (dry_run_skip("apply profile " + a[3] + " to " + c.name)) return 0;
        if (!cfg::save(store.instance_dir(c.name) / "config", c, &err)) { fail(err); return 1; }
        ok("applied profile " + a[3] + " to " + c.name);
        info("restart required: uml4t instance restart " + c.name);
        return 0;
    }
    if (sub == "delete") {
        if (a.size() < 3) throw std::runtime_error("profile delete needs a profile name");
        fs::path p = store.profiles_dir / (a[2] + ".ini");
        if (!fs::exists(p)) { fail("no such profile: " + a[2]); return 1; }
        if (dry_run_skip("delete profile " + a[2])) return 0;
        std::error_code ec;
        fs::remove(p, ec);
        ok("deleted profile " + a[2]);
        return 0;
    }
    fail("unknown profile subcommand: " + sub);
    return 2;
}

// ---------------------------------------------------------------------------
// commands
// ---------------------------------------------------------------------------
static int cmd_setup(Store& store, const vector<string>& a) {
    bool force = false;
    for (size_t i = 2; i < a.size(); ++i) {
        if (a[i] == "--force") force = true;
        else if (a[i] == "-h" || a[i] == "--help") { usage(); return 0; }
        else throw std::runtime_error("unknown setup option: " + a[i]);
    }
    if (dry_run_skip("download and install runtime assets")) return 0;
    banner("setup · install kernel, stub and guest base");
    store.setup(force);
    rule("installed");
    kv("store", store.root.string());
    kv("kernel", store.kernel_path().string());
    kv("stub", store.stub_path().string());
    kv("gvproxy", store.gvproxy_path().string());
    kv("base rootfs", store.base_rootfs().string());
    kv("base size", human_size(disk_usage(store.base_rootfs())));
    kv("guest login", "root / root");
    kv("guest sshd", "Dropbear on guest :22");
    std::printf("\n");
    bullet("create your first container: " + accent("uml4t create default"));
    bullet("boot it: " + accent("uml4t run default"));
    bullet("ssh in:  " + accent("uml4t ssh default"));
    std::printf("\n");
    return 0;
}

static int cmd_doctor(Store& store, const vector<string>& a) {
    (void)a;
    banner("doctor · environment check");
    store.doctor();
    std::printf("\n");
    return 0;
}

static int cmd_create(Store& store, const vector<string>& a) {
    Config cfg = parse_create(a);
    if (!g_create_profile.empty()) apply_builtin_profile(cfg, g_create_profile);

    bool wizard = g_create_force_wizard ||
                  (!g_create_no_wizard && !g_create_yes && !cli::json && !cli::quiet &&
                   isatty(STDIN_FILENO) && !create_has_flags(a));
    if (wizard && !run_create_wizard(cfg)) return 1;

    if (g_create_dry_run || cli::dry_run) {
        std::fputs(cfg::serialize(cfg).c_str(), stdout);
        return 0;
    }

    ensure_setup(store);
    store.create(cfg);
    banner("create · " + cfg.name);
    string summary = "created (" + cfg.backend + ", " + cfg.mem + " RAM, " +
                     std::to_string(cfg.cpus) + " CPUs, " + cfg.disk_size + " disk";
    if (cfg.network) summary += ", SSH " + std::to_string(cfg.ssh_port);
    summary += ")";
    ok(summary);
    info("next: uml4t start " + cfg.name);
    return 0;
}

static int cmd_list(Store& store, const vector<string>& a) {
    (void)a;
    vector<Config> all = store.list();
    if (cli::json) {
        std::printf("[");
        bool first = true;
        for (const auto& c : all) {
            bool live = runtime_active(store, c.name);
            if (!first) std::printf(",");
            first = false;
            std::printf("{\"name\":\"%s\",\"state\":\"%s\",\"cpus\":%d,\"memory\":\"%s\","
                        "\"root_disk\":\"%s\",\"data_disk\":\"%s\",\"ssh_port\":%d,"
                        "\"created\":\"%s\"}",
                        c.name.c_str(), live ? "running" : "stopped", c.cpus, c.mem.c_str(),
                        c.disk_size.c_str(), c.data_size.c_str(), c.ssh_port,
                        c.created.c_str());
        }
        std::printf("]\n");
        return 0;
    }
    banner("containers · " + std::to_string(all.size()) + " total");

    if (all.empty()) {
        info("no containers yet");
        std::printf("\n");
        bullet("create one: " + accent("uml4t create default"));
        std::printf("\n");
        return 0;
    }

    vector<string> names;
    size_t name_w = 4;
    for (const auto& c : all) {
        names.push_back(c.name);
        name_w = std::max(name_w, c.name.size());
    }

    std::printf("   %s  %s  %s  %s  %s  %s  %s\n",
                bold(pad("NAME", name_w)).c_str(), bold(pad("STATE", 10)).c_str(),
                bold(pad("CPU", 3)).c_str(), bold(pad("RAM", 6)).c_str(),
                bold(pad("DISK", 6)).c_str(), bold(pad("DATA", 6)).c_str(),
                bold("CREATED").c_str());
    rule();
    for (const auto& c : all) {
        pid_t sup = -1;
        bool live = runtime_active(store, c.name, &sup);
        string plain_state = live ? "running" : "stopped";
        string colored_state = live ? running_badge() : stopped_badge();
        std::printf("   %s  %s  %s  %s  %s  %s  %s\n",
                    bold(pad(c.name, name_w)).c_str(),
                    pad_colored(plain_state, colored_state, 10).c_str(),
                    pad(std::to_string(c.cpus), 3).c_str(), pad(c.mem, 6).c_str(),
                    pad(c.disk_size, 6).c_str(),
                    pad(c.data_size == "0" ? "-" : c.data_size, 6).c_str(),
                    dim(c.created.empty() ? "-" : c.created).c_str());
    }
    std::printf("\n");
    info("store: " + store.root.string());
    std::printf("\n");
    return 0;
}

static int cmd_info(Store& store, const vector<string>& a) {
    if (a.size() < 3) throw std::runtime_error("info needs a container name");
    Config c = store.load(a[2]);
    pid_t sup = -1, guest = -1;
    bool live = runtime_active(store, c.name, &sup, &guest);
    if (cli::json) {
        std::printf("{\"name\":\"%s\",\"state\":\"%s\",\"hostname\":\"%s\",\"image\":\"%s\","
                    "\"memory\":\"%s\",\"cpus\":%d,\"root_disk\":\"%s\",\"data_disk\":\"%s\","
                    "\"network\":%s,\"ssh_port\":%d,\"created\":\"%s\",\"supervisor\":%d,"
                    "\"guest\":%d,\"directory\":\"%s\",\"rootfs\":\"%s\"}\n",
                    c.name.c_str(), live ? "running" : "stopped", c.hostname.c_str(),
                    c.image.c_str(), c.mem.c_str(), c.cpus, c.disk_size.c_str(),
                    c.data_size.c_str(), c.network ? "true" : "false", c.ssh_port,
                    c.created.c_str(), sup, guest, store.instance_dir(c.name).string().c_str(),
                    store.rootfs_image(c.name).string().c_str());
        return 0;
    }
    banner("info · " + c.name);
    kv("state", live ? running_badge() : stopped_badge());
    kv("hostname", c.hostname);
    kv("image", c.image);
    kv("memory", c.mem);
    kv("cpus", std::to_string(c.cpus));
    kv("root disk", c.disk_size + "  (" +
                        human_size(disk_usage(store.rootfs_image(c.name))) + " on disk)");
    if (c.data_size != "0")
        kv("data disk", c.data_size + "  (" +
                            human_size(disk_usage(store.data_image(c.name))) + " on disk)");
    else
        kv("data disk", "none");
    kv("network", c.network ? "gvproxy (BESS / NAT / DHCP)" : "disabled");
    if (c.network)
        kv("ssh", "127.0.0.1:" + std::to_string(c.ssh_port) + " -> guest :22 (root/root)");
    kv("created", c.created);
    if (live) {
        if (sup > 0) kv("supervisor pid", std::to_string(sup));
        if (guest > 0) kv("guest pid", std::to_string(guest));
    }
    kv("directory", store.instance_dir(c.name).string());
    kv("rootfs", store.rootfs_image(c.name).string());
    if (c.data_size != "0") kv("data", store.data_image(c.name).string());
    kv("log", (store.instance_dir(c.name) / "console.log").string());
    std::printf("\n");
    return 0;
}

static int cmd_run(Store& store, const vector<string>& a) {
    if (a.size() < 3) throw std::runtime_error("run needs a container name");
    bool background = false;
    for (size_t i = 3; i < a.size(); ++i) {
        if (a[i] == "--background") background = true;
        else throw std::runtime_error("unknown run option: " + a[i]);
    }
    Config c = store.load(a[2]);
    if (live_instance(store, c.name))
        throw std::runtime_error(c.name + " is already running (use: uml4t console " + c.name + ")");
    if (dry_run_skip("boot " + c.name + (background ? " in the background" : " in the foreground"))) return 0;
    ensure_setup(store);
    if (background) {
        banner("run · " + c.name + " · background");
        int rc = start_detached(store, c);
        if (rc != 0) return rc;
        info("attach with: uml4t console " + c.name);
        return 0;
    }
    banner("run · " + c.name + " · attached (Ctrl-D detach · Ctrl-] stop · Ctrl-$ SSH)");
    int rc = start_detached(store, c, true);
    if (rc != 0) return rc;
    rc = attach_console(store, c);
    if (rc != 0) return rc;
    return 0;
}

static int cmd_start(Store& store, const vector<string>& a) {
    if (a.size() < 3) throw std::runtime_error("start needs a container name");
    Config c = store.load(a[2]);
    if (live_instance(store, c.name))
        throw std::runtime_error(c.name + " is already running");
    if (dry_run_skip("start " + c.name)) return 0;
    ensure_setup(store);
    banner("start · " + c.name + " · detached");
    if (c.network)
        kv("ssh", "127.0.0.1:" + std::to_string(c.ssh_port) + " -> guest :22");
    return start_detached(store, c);
}

static int cmd_stop(Store& store, const vector<string>& a) {
    if (a.size() < 3) throw std::runtime_error("stop needs a container name or --all");
    if (a[2] == "--all") {
        banner("stop · all containers");
        vector<Config> all = store.list();
        int stopped = 0;
        for (const auto& c : all) {
            if (!live_instance(store, c.name)) continue;
            if (dry_run_skip("stop " + c.name)) { ++stopped; continue; }
            info("stopping " + c.name);
            stop_instance(store, c, true);
            ok(c.name + " stopped");
            ++stopped;
        }
        if (stopped == 0) info("nothing was running");
        std::printf("\n");
        return 0;
    }
    Config c = store.load(a[2]);
    if (dry_run_skip("stop " + c.name)) return 0;
    banner("stop · " + c.name);
    stop_instance(store, c);
    std::printf("\n");
    return 0;
}

static int cmd_restart(Store& store, const vector<string>& a) {
    if (a.size() < 3) throw std::runtime_error("restart needs a container name");
    Config c = store.load(a[2]);
    if (dry_run_skip("restart " + c.name)) return 0;
    banner("restart · " + c.name);
    stop_instance(store, c, true);
    ensure_setup(store);
    return start_detached(store, c);
}

static int cmd_console(Store& store, const vector<string>& a) {
    if (a.size() < 3) throw std::runtime_error("console needs a container name");
    Config c = store.load(a[2]);
    if (!live_instance(store, c.name))
        throw std::runtime_error(c.name + " is not running (use: uml4t start " + c.name + ")");
    return attach_console(store, c);
}

static int cmd_ssh(Store& store, const vector<string>& a) {
    if (a.size() < 3) throw std::runtime_error("ssh needs a container name");
    Config c = store.load(a[2]);
    if (!c.network)
        throw std::runtime_error(c.name + " was created with --no-network");
    if (!live_instance(store, c.name))
        throw std::runtime_error(c.name + " is not running (use: uml4t start " + c.name + ")");
    int port = c.ssh_port > 0 ? c.ssh_port : derive_ssh_port(c.name);
    string known_hosts = (store.instance_dir(c.name) / "ssh_known_hosts").string();
    if (which("ssh").empty()) {
        fail("OpenSSH client is not installed");
        info("install it with: pkg install -y openssh");
        info("or connect with: ssh -p " + std::to_string(port) + " root@127.0.0.1");
        return 1;
    }
    banner("ssh · " + c.name + " · root@" + c.hostname);
    info("forwarded at 127.0.0.1:" + std::to_string(port) + "  (password: root)");
    vector<string> args = {"ssh", "-p", std::to_string(port),
                           "-o", "StrictHostKeyChecking=accept-new",
                           "-o", "UserKnownHostsFile=" + known_hosts,
                           "root@127.0.0.1"};
    for (size_t i = 3; i < a.size(); ++i) args.push_back(a[i]);
    int rc = run_inherit(args);
    std::printf("\n");
    return rc;
}

static int cmd_exec(Store& store, const vector<string>& a) {
    if (a.size() < 4) throw std::runtime_error("exec needs a container name and a command");
    Config c = store.load(a[2]);
    vector<string> cmd(a.begin() + 3, a.end());
    return exec_in(store, c, join(cmd, " "));
}

static void tail_lines(const string& data, size_t n) {
    if (n == 0) return;
    size_t count = 0;
    size_t pos = data.size();
    while (pos > 0) {
        --pos;
        if (data[pos] == '\n' && ++count > n) {
            ++pos;
            break;
        }
    }
    if (pos >= data.size()) pos = 0;
    std::fwrite(data.data() + pos, 1, data.size() - pos, stdout);
}

static int cmd_logs(Store& store, const vector<string>& a) {
    if (a.size() < 3) throw std::runtime_error("logs needs a container name");
    Config c = store.load(a[2]);
    bool follow = false;
    size_t n = 40;
    for (size_t i = 3; i < a.size(); ++i) {
        if (a[i] == "-f" || a[i] == "--follow") follow = true;
        else if (a[i] == "-n" && i + 1 < a.size()) n = static_cast<size_t>(std::atoi(a[++i].c_str()));
        else throw std::runtime_error("unknown logs option: " + a[i]);
    }
    fs::path log = store.instance_dir(c.name) / "console.log";
    if (!fs::exists(log)) {
        info("no console log for " + c.name + " yet");
        return 1;
    }
    banner("logs · " + c.name);
    tail_lines(read_file(log), n);
    if (!follow) return 0;

    signal(SIGINT, [](int) { _exit(0); });
    int in = open(log.c_str(), O_RDONLY | O_CLOEXEC);
    if (in < 0) return 1;
    lseek(in, 0, SEEK_END);
    std::printf("\n%s\n", dim("[following console.log — Ctrl-C to stop]").c_str());
    for (;;) {
        char buf[4096];
        ssize_t r = read(in, buf, sizeof(buf));
        if (r > 0) {
            std::fwrite(buf, 1, static_cast<size_t>(r), stdout);
            std::fflush(stdout);
        } else {
            usleep(200000);
        }
    }
}

static int cmd_rename(Store& store, const vector<string>& a) {
    if (a.size() < 4) throw std::runtime_error("rename needs old and new names");
    require_instance(store, a[2]);
    Config c = store.load(a[2]);
    if (live_instance(store, c.name))
        throw std::runtime_error("stop " + c.name + " before renaming it");
    if (dry_run_skip("rename " + a[2] + " to " + a[3])) return 0;
    banner("rename · " + a[2] + " → " + a[3]);
    store.rename(a[2], a[3]);
    ok("renamed to " + a[3]);
    return 0;
}

static int cmd_reset(Store& store, const vector<string>& a) {
    if (a.size() < 3) throw std::runtime_error("reset needs a container name");
    bool keep_data = false, force = false;
    for (size_t i = 3; i < a.size(); ++i) {
        if (a[i] == "--keep-data") keep_data = true;
        else if (a[i] == "--force" || a[i] == "-f") force = true;
        else throw std::runtime_error("unknown reset option: " + a[i]);
    }
    Config c = store.load(a[2]);
    if (live_instance(store, c.name)) {
        if (!force)
            throw std::runtime_error(c.name + " is running; stop it or use --force");
        if (!cli::dry_run) stop_instance(store, c, true);
    }
    if (dry_run_skip("reset " + c.name + (keep_data ? " (keeping /data)" : ""))) return 0;
    banner("reset · " + c.name);
    if (!keep_data) {
        warn("this erases the root filesystem" +
             string(c.data_size != "0" ? " and the /data disk" : ""));
    } else {
        warn("this erases the root filesystem (keeping /data)");
    }
    if (keep_data) {
        std::error_code ec;
        fs::remove(store.rootfs_image(c.name), ec);
        Config updated = c;
        updated.data_size = "0";
        store.make_images(updated);
        c.created = now_iso();
        store.save(c);
    } else {
        store.reset_data(c.name);
    }
    std::error_code ec;
    fs::remove(store.instance_dir(c.name) / "ssh_known_hosts", ec);
    ok(c.name + " reset to a clean " + c.image);
    std::printf("\n");
    return 0;
}

static int cmd_rm(Store& store, const vector<string>& a) {
    if (a.size() < 3) throw std::runtime_error("rm needs a container name");
    bool force = false;
    for (size_t i = 3; i < a.size(); ++i) {
        if (a[i] == "--force" || a[i] == "-f") force = true;
        else throw std::runtime_error("unknown rm option: " + a[i]);
    }
    Config c = store.load(a[2]);
    banner("remove · " + c.name);
    if (live_instance(store, c.name)) {
        if (!force)
            throw std::runtime_error(c.name + " is running; stop it or use --force");
        if (!cli::dry_run) stop_instance(store, c, true);
        else info("stopping " + c.name);
    }
    if (dry_run_skip("remove " + c.name)) return 0;
    uint64_t used = disk_usage(store.rootfs_image(c.name)) +
                    disk_usage(store.data_image(c.name));
    store.remove(c.name);
    ok("removed " + c.name + " (freed " + human_size(used) + " on disk)");
    std::printf("\n");
    return 0;
}

// ---------------------------------------------------------------------------
// archives and storage
// ---------------------------------------------------------------------------
static bool stage_copy(const fs::path& src, const fs::path& dst, string& err) {
    if (!fs::exists(src)) { err = "archive is missing " + src.filename().string(); return false; }
    std::error_code ec;
    fs::copy_file(src, dst, fs::copy_options::overwrite_existing, ec);
    if (ec) { err = ec.message(); return false; }
    return true;
}

static int export_archive(Store& store, const string& name, const fs::path& out) {
    Config c = store.load(name);
    if (live_instance(store, name))
        throw std::runtime_error(name + " is running; stop it before export");
    if (dry_run_skip("export " + name + " to " + out.string())) return 0;

    // Stage in the store: containers often mount /tmp small or noexec.
    // U4T_TMPDIR is the explicit operator override; fall back to the old
    // /tmp behaviour if the store scratch dir cannot be created.
    fs::path stage_base = fs::path(getenv_or("U4T_TMPDIR", store.tmp_dir().string()));
    if (!ensure_dir(stage_base)) stage_base = fs::path(getenv_or("TMPDIR", "/tmp"));
    fs::path stage = stage_base /
                     ("u4t-export-" + std::to_string(static_cast<long>(getpid())));
    std::error_code ec;
    fs::remove_all(stage, ec);
    if (!ensure_dir(stage)) throw std::runtime_error("cannot create export staging directory");
    string err;
    if (!stage_copy(store.instance_dir(name) / "config", stage / "config", err) ||
        !stage_copy(store.rootfs_image(name), stage / "rootfs.ext4", err)) {
        fs::remove_all(stage, ec);
        throw std::runtime_error(err);
    }
    bool has_data = c.data_size != "0" && fs::exists(store.data_image(name));
    if (has_data && !stage_copy(store.data_image(name), stage / "data.ext4", err)) {
        fs::remove_all(stage, ec);
        throw std::runtime_error(err);
    }
    if (!ensure_dir(out.parent_path())) {
        fs::remove_all(stage, ec);
        throw std::runtime_error("cannot create archive directory: " + out.parent_path().string());
    }
    vector<string> argv = {"tar", "-czf", out.string(), "-C", stage.string(),
                           "config", "rootfs.ext4"};
    if (has_data) argv.push_back("data.ext4");
    CmdResult r = run_capture(argv, "Writing " + out.filename().string());
    fs::remove_all(stage, ec);
    if (!r.ok()) throw std::runtime_error("tar failed: " + trim(r.err.empty() ? r.out : r.err));
    banner("export · " + name);
    kv("archive", out.string());
    kv("size", human_size(::file_size(out)));
    return 0;
}

static int import_archive(Store& store, const fs::path& archive,
                          const string& override_name, bool force) {
    if (!fs::exists(archive)) throw std::runtime_error("no such archive: " + archive.string());
    // Stage in the store: containers often mount /tmp small or noexec.
    // U4T_TMPDIR is the explicit operator override; fall back to the old
    // /tmp behaviour if the store scratch dir cannot be created.
    fs::path stage_base = fs::path(getenv_or("U4T_TMPDIR", store.tmp_dir().string()));
    if (!ensure_dir(stage_base)) stage_base = fs::path(getenv_or("TMPDIR", "/tmp"));
    fs::path stage = stage_base /
                     ("u4t-import-" + std::to_string(static_cast<long>(getpid())));
    std::error_code ec;
    fs::remove_all(stage, ec);
    if (!ensure_dir(stage)) throw std::runtime_error("cannot create import staging directory");
    string unzip_err;
    if (!targz_extract(archive, stage, &unzip_err)) {
        fs::remove_all(stage, ec);
        throw std::runtime_error(unzip_err.empty() ? "cannot read " + archive.string() : unzip_err);
    }
    Config c = cfg::load(stage / "config");
    if (!override_name.empty()) c.name = override_name;
    Store::validate_name(c.name);
    auto errors = cfg::validate(c);
    if (!errors.empty()) { fs::remove_all(stage, ec); throw std::runtime_error(errors.front()); }
    if (!fs::exists(stage / "rootfs.ext4")) {
        fs::remove_all(stage, ec);
        throw std::runtime_error("archive has no rootfs.ext4");
    }
    if (store.exists(c.name)) {
        if (!force) { fs::remove_all(stage, ec); throw std::runtime_error("container already exists: " + c.name); }
        if (live_instance(store, c.name)) stop_instance(store, c, true);
    }
    if (dry_run_skip("import " + c.name + " from " + archive.string())) {
        fs::remove_all(stage, ec);
        return 0;
    }
    fs::path dst = store.instance_dir(c.name);
    if (!ensure_dir(dst)) { fs::remove_all(stage, ec); throw std::runtime_error("cannot create instance directory"); }
    string err;
    if (!stage_copy(stage / "config", dst / "config", err) ||
        !stage_copy(stage / "rootfs.ext4", dst / "rootfs.ext4", err)) {
        fs::remove_all(stage, ec);
        throw std::runtime_error(err);
    }
    if (fs::exists(stage / "data.ext4") && !stage_copy(stage / "data.ext4", dst / "data.ext4", err)) {
        fs::remove_all(stage, ec);
        throw std::runtime_error(err);
    }
    fs::remove_all(stage, ec);
    store.save(c);
    banner("import · " + c.name);
    kv("archive", archive.string());
    kv("root disk", c.disk_size);
    if (c.data_size != "0") kv("data disk", c.data_size);
    ok("imported " + c.name);
    return 0;
}

static int cmd_archive(Store& store, const vector<string>& a) {
    const string sub = a[1];
    if (sub == "export") {
        if (a.size() < 3) throw std::runtime_error("export needs a container name");
        fs::path out;
        if (a.size() >= 5 && (a[3] == "-o" || a[3] == "--output")) out = a[4];
        else if (a.size() >= 4 && a[3].rfind("-", 0) != 0) out = a[3];
        if (out.empty())
            out = store.root / "exports" / (a[2] + "-" + archive_stamp() + ".tar.gz");
        return export_archive(store, a[2], out);
    }
    if (sub == "backup") {
        if (a.size() < 3) throw std::runtime_error("backup needs a container name");
        fs::path out = store.root / "backups" / (a[2] + "-" + archive_stamp() + ".tar.gz");
        return export_archive(store, a[2], out);
    }
    string override, archive;
    bool force = false;
    if (a.size() >= 3) archive = a[2];
    for (size_t i = 3; i < a.size(); ++i) {
        if ((a[i] == "--name" || a[i] == "-n") && i + 1 < a.size()) override = a[++i];
        else if (a[i] == "--force" || a[i] == "-f") force = true;
        else throw std::runtime_error("unknown option: " + a[i]);
    }
    if ((sub == "import" || sub == "restore") && archive.empty())
        throw std::runtime_error(sub + " needs an archive path");
    if (sub == "import" || sub == "restore") return import_archive(store, archive, override, force);
    throw std::runtime_error("unknown archive command: " + sub);
}

static int cmd_storage(Store& store, const vector<string>& a) {
    const string sub = a[1].substr(std::string("storage-").size());
    if (sub == "usage") {
        vector<Config> all = store.list();
        if (a.size() >= 3) {
            Config c = store.load(a[2]);
            all = {c};
        }
        uint64_t total = 0;
        vector<uint64_t> sizes;
        for (const auto& c : all) {
            uint64_t n = disk_usage(store.rootfs_image(c.name)) +
                         (c.data_size != "0" ? disk_usage(store.data_image(c.name)) : 0);
            sizes.push_back(n);
            total += n;
        }
        if (cli::json) {
            std::printf("{\"store\":\"%s\",\"base_bytes\":%llu,\"total_bytes\":%llu,\"instances\":[",
                        store.root.c_str(),
                        static_cast<unsigned long long>(disk_usage(store.base_rootfs())),
                        static_cast<unsigned long long>(total));
            for (size_t i = 0; i < all.size(); ++i) {
                if (i) std::printf(",");
                std::printf("{\"name\":\"%s\",\"bytes\":%llu}", all[i].name.c_str(),
                            static_cast<unsigned long long>(sizes[i]));
            }
            std::printf("]}\n");
            return 0;
        }
        banner("storage usage");
        kv("store", store.root.string());
        kv("base rootfs", human_size(disk_usage(store.base_rootfs())));
        rule("instances");
        for (size_t i = 0; i < all.size(); ++i)
            std::printf("  %-20s %s\n", all[i].name.c_str(), human_size(sizes[i]).c_str());
        kv("total", human_size(total));
        return 0;
    }
    if (sub == "grow") {
        if (a.size() < 4) throw std::runtime_error("storage grow needs a name and a size");
        Config c = store.load(a[2]);
        const string size = cfg::canonical_size(a[3], "G");
        bool data = false;
        for (size_t i = 4; i < a.size(); ++i) {
            if (a[i] == "--data") data = true;
            else throw std::runtime_error("unknown storage grow option: " + a[i]);
        }
        if (live_instance(store, c.name))
            throw std::runtime_error(c.name + " is running; stop it before growing");
        if (!cfg::valid_size(size) || size == "0")
            throw std::runtime_error("invalid target size: " + size);
        fs::path img = data ? store.data_image(c.name) : store.rootfs_image(c.name);
        if (data && c.data_size == "0") throw std::runtime_error("instance has no data disk");
        uint64_t want = parse_size_bytes(size);
        uint64_t have = ::file_size(img);
        if (want <= have)
            throw std::runtime_error("target size must be larger than " + human_size(have));
        if (which("e2fsck").empty() || which("resize2fs").empty())
            throw std::runtime_error("e2fsck and resize2fs are required to grow a disk");
        if (dry_run_skip("grow " + img.filename().string() + " of " + c.name + " to " + size)) return 0;
        banner("storage grow · " + c.name);
        info("extending image to " + size);
        fs::resize_file(img, want);
        CmdResult fsck = run_capture({"e2fsck", "-fy", img.string()}, "Checking ext4");
        if (!fsck.ok()) throw std::runtime_error("e2fsck failed: " + trim(fsck.err.empty() ? fsck.out : fsck.err));
        CmdResult resize = run_capture({"resize2fs", img.string()}, "Resizing ext4");
        if (!resize.ok()) throw std::runtime_error("resize2fs failed: " + trim(resize.err.empty() ? resize.out : resize.err));
        if (data) c.data_size = size;
        else c.disk_size = size;
        store.save(c);
        ok("disk grown to " + size);
        info("restart with: uml4t instance start " + c.name);
        return 0;
    }
    throw std::runtime_error("unknown storage subcommand: " + sub);
}

// ---------------------------------------------------------------------------
// entry point
// ---------------------------------------------------------------------------
int main(int argc, char** argv) {
    vector<string> args;
    for (int i = 0; i < argc; ++i) args.push_back(argv[i]);

    bool force_color = false;
    for (size_t i = 1; i < args.size(); ++i) {
        if (args[i] == "--no-color") g_color = false;
        else if (args[i] == "--ascii") g_unicode = false;
        else if (args[i] == "--color") force_color = true;
        else if (args[i] == "--json") cli::json = true;
        else if (args[i] == "--quiet") cli::quiet = true;
        else if (args[i] == "--verbose") cli::verbose = true;
        else if (args[i] == "--dry-run") cli::dry_run = true;
    }
    if (!isatty(STDOUT_FILENO) && !force_color) g_color = false;
    if (std::getenv("NO_COLOR")) g_color = false;
    if (std::getenv("TERM") && string(std::getenv("TERM")) == "dumb") g_color = false;

    // Strip global flags so command parsing stays simple.
    vector<string> a;
    a.push_back(args.empty() ? "uml4t" : args[0]);
    for (size_t i = 1; i < args.size(); ++i) {
        if (args[i] == "--no-color" || args[i] == "--ascii" || args[i] == "--color" ||
            args[i] == "--json" || args[i] == "--quiet" || args[i] == "--verbose" ||
            args[i] == "--dry-run")
            continue;
        a.push_back(args[i]);
    }

    if (a.size() < 2) {
        usage();
        return 0;
    }
    const string cmd = a[1];
    if (cmd == "-h" || cmd == "--help" || cmd == "help") {
        if (a.size() >= 3) {
            string key = a[2];
            if (key == "config" || key == "profile" || key == "storage" ||
                key == "backend" || key == "network") {
                if (a.size() >= 4) {
                    if (key == "network" && a[3] == "forward" && a.size() >= 5)
                        key = "network-forward-" + a[4];
                    else
                        key = key + "-" + a[3];
                }
            }
            cli::print_help(cli::resolve(key));
        } else usage();
        return 0;
    }
    if (cmd == "-v" || cmd == "-V" || cmd == "--version" || cmd == "version") {
        version();
        return 0;
    }

    try {
        Store store;
        string err;
        if (!cli::normalize(a, err)) {
            cli::print_error(err, 2);
            return 2;
        }
        const string canonical = a[1];
        if (canonical == "completion") {
            if (a.size() < 3) throw std::runtime_error("completion needs bash, zsh or fish");
            std::fputs(cli::completion(a[2]).c_str(), stdout);
            return 0;
        }
        if (canonical == "__complete") {
            string prefix = a.size() >= 3 ? a[2] : "";
            for (const auto& c : store.list())
                if (starts_with(c.name, prefix)) std::printf("%s\n", c.name.c_str());
            return 0;
        }
        if (canonical == "setup") return cmd_setup(store, a);
        if (canonical == "doctor") return cmd_doctor(store, a);
        if (canonical == "create") return cmd_create(store, a);
        if (canonical == "list") return cmd_list(store, a);
        if (canonical == "info") return cmd_info(store, a);
        if (canonical == "stats") return cmd_stats(store, a);
        if (canonical == "run") return cmd_run(store, a);
        if (canonical == "start") return cmd_start(store, a);
        if (canonical == "stop") return cmd_stop(store, a);
        if (canonical == "restart") return cmd_restart(store, a);
        if (canonical == "console") return cmd_console(store, a);
        if (canonical == "ssh") return cmd_ssh(store, a);
        if (canonical == "exec") return cmd_exec(store, a);
        if (canonical == "logs") return cmd_logs(store, a);
        if (canonical == "rename") return cmd_rename(store, a);
        if (canonical == "reset") return cmd_reset(store, a);
        if (canonical == "repair") return cmd_repair(store, a);
        if (canonical == "export" || canonical == "import" ||
            canonical == "backup" || canonical == "restore") return cmd_archive(store, a);
        if (starts_with(canonical, "storage-")) return cmd_storage(store, a);
        if (canonical == "rm") return cmd_rm(store, a);
        if (starts_with(canonical, "config-")) return cmd_config(store, a);
        if (starts_with(canonical, "network-")) return cmd_network(store, a);
        if (starts_with(canonical, "profile-")) return cmd_profile(store, a);
        if (canonical == "config" || canonical == "profile" || canonical == "network" ||
            canonical == "storage" || canonical == "backend") {
            cli::print_error(canonical + " group is not implemented in this build", 2);
            return 2;
        }
        cli::print_error("unknown command: " + canonical, 2);
        return 2;
    } catch (const std::exception& e) {
        cli::print_error(e.what(), 1);
        return 1;
    }
}
