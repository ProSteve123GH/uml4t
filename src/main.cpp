#include "runtime.hpp"
#include "store.hpp"

#include <algorithm>
#include <cerrno>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fcntl.h>
#include <fstream>
#include <signal.h>
#include <string>
#include <sys/stat.h>
#include <unistd.h>
#include <vector>

using std::string;
using std::vector;

static const char* UML4T_VERSION = "1.1.1";

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------
static void usage() {
    banner("static manager · setup · run · multi-container");
    std::printf(" %s\n", bold("USAGE").c_str());
    std::printf("   uml4t [options] <command> [args]\n\n");

    std::printf(" %s\n", bold("SETUP").c_str());
    std::printf("   %-34s %s\n", "setup [--force]", "fetch kernel, gvproxy, Ubuntu base + guest support");
    std::printf("   %-34s %s\n", "doctor", "check host tools, checksums and patches");
    std::printf("   %-34s %s\n\n", "version", "print version");

    std::printf(" %s\n", bold("CONTAINERS").c_str());
    std::printf("   %-34s %s\n", "create <name> [options]", "make a new persistent container");
    std::printf("   %-34s %s\n", "ls | list | ps", "list containers and their state");
    std::printf("   %-34s %s\n", "info <name>", "configuration, disk usage and paths");
    std::printf("   %-34s %s\n", "rename <old> <new>", "rename a container");
    std::printf("   %-34s %s\n", "reset <name> [--keep-data]", "rebuild rootfs (and data) from base");
    std::printf("   %-34s %s\n\n", "rm <name> [--force]", "delete a container and its disks");

    std::printf(" %s\n", bold("RUNNING").c_str());
    std::printf("   %-34s %s\n", "run <name>", "boot in the foreground (interactive)");
    std::printf("   %-34s %s\n", "start <name>", "boot detached, stream the kernel log");
    std::printf("   %-34s %s\n", "stop <name> | --all", "graceful guest poweroff");
    std::printf("   %-34s %s\n", "restart <name>", "stop then start");
    std::printf("   %-34s %s\n", "console <name>", "attach to a running guest");
    std::printf("   %-34s %s\n", "ssh <name> [cmd...]", "SSH into the guest (root / root)");
    std::printf("   %-34s %s\n", "exec <name> <cmd...>", "run a command through the console");
    std::printf("   %-34s %s\n\n", "logs <name> [-f] [-n N]", "show the console/kernel log");

    std::printf(" %s\n", bold("CREATE OPTIONS").c_str());
    std::printf("   %-34s %s\n", "-m, --mem 512M", "guest RAM (default 512M)");
    std::printf("   %-34s %s\n", "-c, --cpus 1", "guest CPUs (1-64, default 1)");
    std::printf("   %-34s %s\n", "-s, --disk 2G", "root ext4 image size (default 2G)");
    std::printf("   %-34s %s\n", "-d, --data 0", "optional second ext4 mounted at /data");
    std::printf("   %-34s %s\n", "-H, --hostname <name>", "guest hostname (default: device model)");
    std::printf("   %-34s %s\n", "-p, --ssh-port <port>", "host loopback port for guest :22 (auto)");
    std::printf("   %-34s %s\n\n", "--no-network", "boot without vec0/gvproxy networking");

    std::printf(" %s\n", bold("GLOBAL OPTIONS").c_str());
    std::printf("   %-34s %s\n", "-h, --help", "this help");
    std::printf("   %-34s %s\n", "-v, --version", "print version");
    std::printf("   %-34s %s\n", "--no-color", "disable ANSI colors");
    std::printf("   %-34s %s\n\n", "--ascii", "ASCII-only glyphs");

    std::printf(" %s\n", bold("GUEST LOGIN / KEYS").c_str());
    std::printf("   login:           %s   (change with 'passwd')\n", accent("root / root").c_str());
    std::printf("   log out:         %s returns to the login prompt\n", accent("exit").c_str());
    std::printf("   shut down:       %s\n", accent("poweroff -f").c_str());
    std::printf("   foreground run:  %s shuts the guest down\n", accent("Ctrl-]").c_str());
    std::printf("   attached console: %s detaches (guest keeps running)\n\n",
                accent("Ctrl-]").c_str());

    std::printf(" %s\n", dim("store: ~/.uml4t   override with UML4T_HOME=/path").c_str());
    std::printf(" %s\n", dim("kernel: downstream arm64 UML port, see DISCLAIMER.md").c_str());
}

static void version() {
    std::printf("uml4t %s\n", UML4T_VERSION);
    std::printf("  kernel: linux-bionic 7.2.0-rc4 (CI-built downstream arm64 UML port)\n");
    std::printf("  base:   Ubuntu 26.04.1 LTS (arm64)\n");
    std::printf("  net:    gvproxy BESS userspace stack + Dropbear sshd\n");
}

static void require_instance(Store& store, const string& name) {
    if (!store.exists(name)) throw std::runtime_error("no such container: " + name);
}

static void ensure_setup(Store& store) {
    if (store.base_ready()) return;
    info("no base image yet; running setup");
    store.setup(false);
}

static uint64_t disk_usage(const fs::path& p) {
    struct stat st {};
    if (stat(p.c_str(), &st) != 0) return 0;
    return static_cast<uint64_t>(st.st_blocks) * 512ULL;
}

static string pad(const string& s, size_t w) {
    if (s.size() >= w) return s;
    return s + string(w - s.size(), ' ');
}

static string pad_colored(const string& plain, const string& colored, size_t w) {
    if (plain.size() >= w) return colored;
    return colored + string(w - plain.size(), ' ');
}



static Config parse_create(const vector<string>& a) {
    Config c;
    c.hostname = detect_hostname();
    for (size_t i = 2; i < a.size(); ++i) {
        const string& x = a[i];
        auto need = [&](const char* what) -> string {
            if (i + 1 >= a.size()) throw std::runtime_error(string("missing value for ") + what);
            return a[++i];
        };
        if (x == "-m" || x == "--mem") c.mem = need("--mem");
        else if (x == "-c" || x == "--cpus") c.cpus = std::atoi(need("--cpus").c_str());
        else if (x == "-s" || x == "--disk") c.disk_size = need("--disk");
        else if (x == "-d" || x == "--data") c.data_size = need("--data");
        else if (x == "-H" || x == "--hostname") c.hostname = need("--hostname");
        else if (x == "-p" || x == "--ssh-port") c.ssh_port = std::atoi(need("--ssh-port").c_str());
        else if (x == "--no-network") c.network = false;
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
    banner("create · " + cfg.name);
    ensure_setup(store);
    store.create(cfg);
    rule("container");
    kv("name", bold(cfg.name));
    kv("hostname", cfg.hostname.empty() ? detect_hostname() : cfg.hostname);
    kv("memory", cfg.mem);
    kv("cpus", std::to_string(cfg.cpus));
    kv("root disk", cfg.disk_size);
    kv("data disk", cfg.data_size == "0" ? "none" : cfg.data_size);
    kv("network", cfg.network ? "gvproxy (BESS / NAT / DHCP)" : "disabled");
    if (cfg.network) kv("ssh", "127.0.0.1:" + std::to_string(cfg.ssh_port) + " -> guest :22");
    kv("image", cfg.image);
    kv("path", store.instance_dir(cfg.name).string());
    std::printf("\n");
    ok("container created");
    bullet("boot it: " + accent("uml4t run " + cfg.name));
    if (cfg.network) bullet("ssh in: " + accent("uml4t ssh " + cfg.name));
    std::printf("\n");
    return 0;
}

static int cmd_list(Store& store, const vector<string>& a) {
    (void)a;
    vector<Config> all = store.list();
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
    Config c = store.load(a[2]);
    ensure_setup(store);
    if (runtime_active(store, c.name))
        throw std::runtime_error(c.name + " is already running (use: uml4t console " + c.name + ")");
    banner("run · " + c.name + " · foreground");
    kv("hostname", c.hostname);
    kv("memory", c.mem);
    kv("cpus", std::to_string(c.cpus));
    kv("rootfs", store.rootfs_image(c.name).string());
    if (c.data_size != "0") kv("data", store.data_image(c.name).string());
    if (c.network)
        kv("ssh", "127.0.0.1:" + std::to_string(c.ssh_port) + " -> guest :22");
    else
        kv("network", "disabled");
    std::printf("\n");
    int rc = run_foreground(store, c);
    std::printf("\n");
    if (rc == 0) ok(c.name + " powered off");
    else warn(c.name + " exited with status " + std::to_string(rc));
    return rc == 0 ? 0 : 1;
}

static int cmd_start(Store& store, const vector<string>& a) {
    if (a.size() < 3) throw std::runtime_error("start needs a container name");
    Config c = store.load(a[2]);
    ensure_setup(store);
    if (runtime_active(store, c.name))
        throw std::runtime_error(c.name + " is already running");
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
            if (!runtime_active(store, c.name)) continue;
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
    banner("stop · " + c.name);
    stop_instance(store, c);
    std::printf("\n");
    return 0;
}

static int cmd_restart(Store& store, const vector<string>& a) {
    if (a.size() < 3) throw std::runtime_error("restart needs a container name");
    Config c = store.load(a[2]);
    banner("restart · " + c.name);
    stop_instance(store, c, true);
    ensure_setup(store);
    return start_detached(store, c);
}

static int cmd_console(Store& store, const vector<string>& a) {
    if (a.size() < 3) throw std::runtime_error("console needs a container name");
    Config c = store.load(a[2]);
    if (!runtime_active(store, c.name))
        throw std::runtime_error(c.name + " is not running (use: uml4t start " + c.name + ")");
    return attach_console(store, c);
}

static int cmd_ssh(Store& store, const vector<string>& a) {
    if (a.size() < 3) throw std::runtime_error("ssh needs a container name");
    Config c = store.load(a[2]);
    if (!c.network)
        throw std::runtime_error(c.name + " was created with --no-network");
    if (!runtime_active(store, c.name))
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
    if (runtime_active(store, c.name))
        throw std::runtime_error("stop " + c.name + " before renaming it");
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
    if (runtime_active(store, c.name)) {
        if (!force)
            throw std::runtime_error(c.name + " is running; stop it or use --force");
        stop_instance(store, c, true);
    }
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
    if (runtime_active(store, c.name)) {
        if (!force)
            throw std::runtime_error(c.name + " is running; stop it or use --force");
        info("stopping " + c.name);
        stop_instance(store, c, true);
    }
    uint64_t used = disk_usage(store.rootfs_image(c.name)) +
                    disk_usage(store.data_image(c.name));
    store.remove(c.name);
    ok("removed " + c.name + " (freed " + human_size(used) + " on disk)");
    std::printf("\n");
    return 0;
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
    }
    if (!isatty(STDOUT_FILENO) && !force_color) g_color = false;
    if (std::getenv("NO_COLOR")) g_color = false;
    if (std::getenv("TERM") && string(std::getenv("TERM")) == "dumb") g_color = false;

    // strip global flags so command parsing stays simple
    vector<string> a;
    a.push_back(args.empty() ? "uml4t" : args[0]);
    for (size_t i = 1; i < args.size(); ++i) {
        if (args[i] == "--no-color" || args[i] == "--ascii" || args[i] == "--color") continue;
        a.push_back(args[i]);
    }

    if (a.size() < 2) {
        usage();
        return 0;
    }
    const string cmd = a[1];
    if (cmd == "-h" || cmd == "--help" || cmd == "help") {
        usage();
        return 0;
    }
    if (cmd == "-v" || cmd == "--version" || cmd == "version") {
        version();
        return 0;
    }

    try {
        Store store;
        if (cmd == "setup") return cmd_setup(store, a);
        if (cmd == "doctor") return cmd_doctor(store, a);
        if (cmd == "create" || cmd == "new") return cmd_create(store, a);
        if (cmd == "ls" || cmd == "list" || cmd == "ps") return cmd_list(store, a);
        if (cmd == "info" || cmd == "inspect") return cmd_info(store, a);
        if (cmd == "run") return cmd_run(store, a);
        if (cmd == "start") return cmd_start(store, a);
        if (cmd == "stop") return cmd_stop(store, a);
        if (cmd == "restart") return cmd_restart(store, a);
        if (cmd == "console" || cmd == "attach" || cmd == "shell") return cmd_console(store, a);
        if (cmd == "ssh") return cmd_ssh(store, a);
        if (cmd == "exec") return cmd_exec(store, a);
        if (cmd == "logs" || cmd == "log") return cmd_logs(store, a);
        if (cmd == "rename" || cmd == "mv") return cmd_rename(store, a);
        if (cmd == "reset") return cmd_reset(store, a);
        if (cmd == "rm" || cmd == "remove" || cmd == "delete") return cmd_rm(store, a);

        fail("unknown command: " + cmd);
        std::printf("\n");
        info("run 'uml4t help' for the command list");
        return 2;
    } catch (const std::exception& e) {
        std::printf("\n");
        fail(e.what());
        return 1;
    }
}
