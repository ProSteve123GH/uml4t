#include "cli.hpp"
#include "arch.hpp"
#include "util.hpp"

#include <algorithm>
#include <cstdio>
#include <cstring>

namespace cli {

bool json = false;
bool quiet = false;
bool verbose = false;
bool dry_run = false;

namespace {

std::vector<std::string> words(const std::string& s) {
    std::vector<std::string> out;
    size_t i = 0;
    while (i < s.size()) {
        while (i < s.size() && s[i] == ' ') ++i;
        size_t start = i;
        while (i < s.size() && s[i] != ' ') ++i;
        if (i > start) out.push_back(s.substr(start, i - start));
    }
    return out;
}

size_t edit_distance(const std::string& a, const std::string& b) {
    std::vector<size_t> prev(b.size() + 1), cur(b.size() + 1);
    for (size_t j = 0; j <= b.size(); ++j) prev[j] = j;
    for (size_t i = 1; i <= a.size(); ++i) {
        cur[0] = i;
        for (size_t j = 1; j <= b.size(); ++j) {
            size_t cost = a[i - 1] == b[j - 1] ? 0 : 1;
            cur[j] = std::min(std::min(cur[j - 1] + 1, prev[j] + 1), prev[j - 1] + cost);
        }
        prev.swap(cur);
    }
    return prev[b.size()];
}

bool is_group(const std::string& s) {
    static const char* groups[] = {
        "system", "instance", "config", "profile", "network", "storage", "backend"};
    for (const char* g : groups) if (s == g) return true;
    return false;
}

std::string help_for(const std::string& c) {
    if (c == "setup") return
        "Usage: uml4t setup [--force]\n"
        "Download and verify runtime assets, then prepare the Ubuntu base rootfs.\n"
        "  --force   rebuild the base even when it is already prepared\n";
    if (c == "doctor") return
        "Usage: uml4t doctor\n"
        "Check store paths, asset checksums, guest patches and host prerequisites.\n";
    if (c == "completion") return
        "Usage: uml4t completion bash|zsh|fish\n"
        "Print a shell completion script to stdout.\n";
    if (c == "version") return
        "Usage: uml4t version\n"
        "Print the manager version and runtime summary.\n";
    if (c == "create") return
        "Usage: uml4t create <name> [options]\n"
        "Create a persistent container from the prepared base rootfs.\n"
        "  -m, --mem <size>       guest RAM (default 512M)\n"
        "  -c, --cpus <n>         guest CPUs, 1-64 (default 1)\n"
        "  -s, --disk <size>      root ext4 image size (default 2G)\n"
        "  -d, --data <size>      optional second ext4 image at /data\n"
        "      --init <mode>      'current' (UML4T /init) or 'systemd' (/sbin/init)\n"
        "  -H, --hostname <name>  guest hostname (default: device model)\n"
        "  -p, --ssh-port <port>  host loopback port for guest SSH\n"
        "      --no-network      boot without gvproxy networking\n"
        "      --profile <name>  start from a built-in or saved profile\n"
        "      --fast-io         opt-in: noatime + apt cache in tmpfs\n"
        "      --io-cache <mb>   host block cache hint (8-4096, default 128)\n"
        "      --wizard          force the interactive create wizard\n"
        "      --no-wizard       skip the wizard even on a terminal\n"
        "  -y, --yes             accept wizard defaults without prompting\n";
    if (c == "list") return
        "Usage: uml4t instance list\n"
        "List containers with state, resources, disk usage and creation time.\n";
    if (c == "info") return
        "Usage: uml4t instance info <name>\n"
        "Show configuration, paths, runtime state and disk usage for one container.\n";
    if (c == "stats") return
        "Usage: uml4t instance stats <name>\n"
        "Show runtime state, host RSS, disk usage and SSH port. Use --json for automation.\n";
    if (c == "run") return
        "Usage: uml4t instance run <name> [--background]\n"
        "Boot and attach: Ctrl-D detaches, Ctrl-] stops, Ctrl-$ shows SSH.\n"
        "With --background, boot detached and return; attach with `uml4t console <name>`.\n";
    if (c == "start") return
        "Usage: uml4t instance start <name>\n"
        "Boot detached. Attach with `console`, `ssh` or watch `logs -f`.\n";
    if (c == "stop") return
        "Usage: uml4t instance stop <name> | --all\n"
        "Request a clean guest poweroff. Add --force to kill a stuck guest.\n";
    if (c == "restart") return
        "Usage: uml4t instance restart <name>\n"
        "Stop, then start a container.\n";
    if (c == "console") return
        "Usage: uml4t instance console <name>\n"
        "Attach: Ctrl-D detaches, Ctrl-] stops the guest, Ctrl-$ shows SSH details.\n";
    if (c == "ssh") return
        "Usage: uml4t instance ssh <name> [cmd...]\n"
        "Open an SSH session through the manager-created host loopback port.\n";
    if (c == "exec") return
        "Usage: uml4t instance exec <name> <command...>\n"
        "Run a command through the guest console. The guest must be logged in.\n";
    if (c == "logs") return
        "Usage: uml4t instance logs <name> [-f] [-n N]\n"
        "Show the console log; -f follows it and -n limits tail lines.\n";
    if (c == "rename") return
        "Usage: uml4t instance rename <old> <new>\n"
        "Rename a container and update its config and runtime paths.\n";
    if (c == "reset") return
        "Usage: uml4t instance reset <name> [--keep-data] [--force]\n"
        "Rebuild rootfs (and by default data) from the base rootfs.\n";
    if (c == "repair") return
        "Usage: uml4t instance repair <name> [--init] [--resolv] [--fsck] [--systemd] [--all]\n"
        "Repair an existing ext4 image in place. Default is --all.\n"
        "  --init     restore /init and guest helper scripts\n"
        "  --resolv   replace a dangling /etc/resolv.conf symlink\n"
        "  --fsck     run e2fsck -fy on the root disk\n"
        "  --systemd  restore systemd units and the tty0 getty enablement\n";
    if (c == "rm") return
        "Usage: uml4t instance rm <name> [--force]\n"
        "Stop and delete a container, its disks and runtime state.\n";
    if (c == "network-inspect") return
        "Usage: uml4t network inspect <name>\n"
        "Show guest IP, gateway, DNS, SSH port and port forwards.\n";
    if (c == "network-dns") return
        "Usage: uml4t network dns <name> <server>...\n"
        "Set the DNS servers written to guest /etc/resolv.conf.\n";
    if (c == "network-forward-add") return
        "Usage: uml4t network forward add <name> HOST_PORT:GUEST_PORT\n"
        "       uml4t network forward add <name> --host-port 8080 --guest-port 80\n"
        "Expose a guest TCP service on an unprivileged host loopback port.\n";
    if (c == "network-forward-list") return
        "Usage: uml4t network forward list <name>\n"
        "List configured host-to-guest forwards.\n";
    if (c == "network-forward-rm") return
        "Usage: uml4t network forward rm <name> HOST_PORT\n"
        "Remove a port forward by host port.\n";
    if (c == "config-show") return
        "Usage: uml4t config show <name>\n"
        "Print the instance configuration as versioned INI, or JSON with --json.\n";
    if (c == "config-edit") return
        "Usage: uml4t config edit <name> [--interactive]\n"
        "Edit with $VISUAL/$EDITOR, or use the interactive menu.\n";
    if (c == "config-get") return
        "Usage: uml4t config get <name> <key>\n"
        "Read one setting, e.g. resources.memory.\n";
    if (c == "config-set") return
        "Usage: uml4t config set <name> <key> <value>\n"
        "Change one setting and validate it. Restart-required keys are reported.\n";
    if (c == "config-reset") return
        "Usage: uml4t config reset <name>\n"
        "Reset to defaults while keeping name, hostname and created time.\n";
    if (c == "config-validate") return
        "Usage: uml4t config validate <name>\n"
        "Validate the instance configuration without changing it.\n";
    if (c == "config-migrate") return
        "Usage: uml4t config migrate <name>\n"
        "Rewrite a legacy 1.x config as versioned INI v2.\n";
    if (c == "profile-list") return
        "Usage: uml4t profile list\n"
        "List built-in and saved profiles.\n";
    if (c == "profile-show") return
        "Usage: uml4t profile show <profile>\n"
        "Print the effective configuration of a profile.\n";
    if (c == "profile-save") return
        "Usage: uml4t profile save <instance> <profile>\n"
        "Save an instance's settings as a reusable profile.\n";
    if (c == "profile-apply") return
        "Usage: uml4t profile apply <instance> <profile>\n"
        "Apply a profile while preserving instance name, hostname and port.\n";
    if (c == "profile-delete") return
        "Usage: uml4t profile delete <profile>\n"
        "Delete a saved profile.\n";
    if (c == "export" || c == "backup") return
        "Usage: uml4t instance " + c + " <name> [archive.tar.gz]\n"
        "Write a tar.gz containing the config and ext4 disks.\n"
        "With no archive path, writes under ~/.uml4t/exports or ~/.uml4t/backups.\n";
    if (c == "import" || c == "restore") return
        "Usage: uml4t instance " + c + " <archive.tar.gz> [--name <new>] [--force]\n"
        "Restore an instance from an export or backup archive.\n";
    if (c == "storage-usage") return
        "Usage: uml4t storage usage [name]\n"
        "Show store, base rootfs and per-instance disk usage. Use --json for automation.\n";
    if (c == "storage-grow") return
        "Usage: uml4t storage grow <name> <size> [--data]\n"
        "Grow a stopped instance's root ext4 image (or --data for /data).\n"
        "Example: uml4t storage grow dev 8G\n";
    if (c == "config" || c == "profile" || c == "network" || c == "storage" || c == "backend")
        return "Usage: uml4t " + c + " <subcommand>\n"
               "Run `uml4t help " + c + "-<subcommand>` for details.\n";
    return "Usage: uml4t " + c + "\n";
}

}  // namespace

const std::vector<Command>& commands() {
    static const std::vector<Command> table = {
        {"setup",    "system",   "",            "fetch and verify runtime assets"},
        {"doctor",   "system",   "",            "check store and runtime health"},
        {"version",  "system",   "-v -V",       "print version"},
        {"completion","system",  "",            "generate shell completion"},
        {"__complete","system",  "",            "internal completion helper"},
        {"create",   "instance", "new",         "create a container"},
        {"list",     "instance", "ls ps",       "list containers"},
        {"info",     "instance", "inspect",     "inspect a container"},
        {"stats",    "instance", "",            "runtime and storage statistics"},
        {"run",      "instance", "",            "boot in the foreground"},
        {"start",    "instance", "",            "boot detached"},
        {"stop",     "instance", "",            "stop a container"},
        {"restart",  "instance", "",            "restart a container"},
        {"console",  "instance", "attach shell", "attach to the console"},
        {"ssh",      "instance", "",            "SSH into a container"},
        {"exec",     "instance", "",            "run a command in a container"},
        {"logs",     "instance", "log",         "show the console log"},
        {"rename",   "instance", "mv",          "rename a container"},
        {"reset",    "instance", "",            "rebuild a rootfs"},
        {"repair",   "instance", "",            "repair guest init and ext4 problems"},
        {"rm",       "instance", "remove delete", "delete a container"},
        {"export",   "instance", "",            "export an instance as tar.gz"},
        {"import",   "instance", "",            "import an instance from tar.gz"},
        {"backup",   "instance", "",            "create a timestamped backup"},
        {"restore",  "instance", "",            "restore from a backup archive"},
        {"config-show",    "config", "show",              "show configuration"},
        {"config-edit",    "config", "edit",              "edit configuration"},
        {"config-get",     "config", "get",               "read one setting"},
        {"config-set",     "config", "set",               "change one setting"},
        {"config-reset",   "config", "reset",             "reset configuration"},
        {"config-validate","config", "validate",          "validate configuration"},
        {"config-migrate", "config", "migrate",           "migrate legacy config"},
        {"config",   "config",   "",            "configuration management"},
        {"profile-list",  "profile", "list",  "list profiles"},
        {"profile-show",  "profile", "show",  "show a profile"},
        {"profile-save",  "profile", "save",  "save an instance as a profile"},
        {"profile-apply", "profile", "apply", "apply a profile to an instance"},
        {"profile-delete","profile", "delete","delete a saved profile"},
        {"profile",  "profile",  "",            "profiles and presets"},
        {"network-inspect",    "network", "inspect", "inspect guest networking"},
        {"network-dns",        "network", "dns",     "set guest DNS servers"},
        {"network-forward-add", "network", "add",    "add a host-to-guest forward"},
        {"network-forward-list","network", "list",   "list port forwards"},
        {"network-forward-rm", "network", "rm",      "remove a port forward"},
        {"network",  "network",  "",            "network inspection and forwards"},
        {"storage-usage", "storage", "usage",   "show store and instance disk usage"},
        {"storage-grow",  "storage", "grow",    "grow an ext4 disk image"},
        {"storage",  "storage",  "",            "storage management"},
        {"backend",  "backend",  "",            "execution backend selection (planned)"},
    };
    return table;
}

std::string resolve(const std::string& token) {
    for (const auto& c : commands()) {
        if (token == c.canonical) return c.canonical;
        for (const auto& alias : words(c.aliases))
            if (token == alias) return c.canonical;
    }
    return "";
}

std::string suggest(const std::string& token) {
    std::string best;
    size_t best_d = 100;
    for (const auto& c : commands()) {
        size_t d = edit_distance(token, c.canonical);
        if (d < best_d) {
            best_d = d;
            best = c.canonical;
        }
        for (const auto& alias : words(c.aliases)) {
            d = edit_distance(token, alias);
            if (d < best_d) {
                best_d = d;
                best = c.canonical;
            }
        }
    }
    if (best.empty() || best_d > 3) return "";
    return best;
}

bool normalize(std::vector<std::string>& a, std::string& err) {
    if (a.size() < 2) {
        err = "no command given";
        return false;
    }

    if (a[1] == "help") {
        if (a.size() < 3) return true;  // main prints top-level usage
        std::string target = resolve(a[2]);
        if (target.empty()) {
            std::string s = suggest(a[2]);
            err = "unknown command '" + a[2] + "'";
            if (!s.empty()) err += "\ndid you mean: " + s + "?";
            return false;
        }
        a = {a[0], "help", target};
        return true;
    }

    if (is_group(a[1])) {
        std::string group = a[1];
        if (a.size() < 3) {
            err = "group '" + group + "' needs a subcommand";
            return false;
        }
        if (group == "network" && a[2] == "forward" && a.size() >= 4) {
            std::string nested = "network-forward-" + a[3];
            bool found = false;
            for (const auto& c : commands()) {
                if (c.canonical == nested) { nested = c.canonical; found = true; break; }
            }
            if (found) {
                std::vector<std::string> out;
                out.push_back(a[0]);
                out.push_back(nested);
                for (size_t i = 4; i < a.size(); ++i) out.push_back(a[i]);
                a = out;
                return true;
            }
            err = "unknown network forward command '" + a[3] + "'";
            return false;
        }

        std::string sub;
        for (const auto& c : commands()) {
            if (c.group != group) continue;
            if (a[2] == c.canonical) { sub = c.canonical; break; }
            for (const auto& alias : words(c.aliases))
                if (a[2] == alias) { sub = c.canonical; break; }
            if (!sub.empty()) break;
        }
        if (sub.empty()) {
            std::string s;
            size_t best_d = 100;
            for (const auto& c : commands()) {
                if (c.group != group) continue;
                size_t d = edit_distance(a[2], c.canonical);
                if (d < best_d) {
                    best_d = d;
                    s = c.canonical;
                }
            }
            err = "unknown command '" + group + " " + a[2] + "'";
            if (!s.empty() && best_d <= 3) err += "\ndid you mean: " + group + " " + s + "?";
            return false;
        }
        std::vector<std::string> out;
        out.push_back(a[0]);
        out.push_back(sub);
        for (size_t i = 3; i < a.size(); ++i) out.push_back(a[i]);
        a = out;
        return true;
    }

    std::string canonical = resolve(a[1]);
    if (canonical.empty()) {
        std::string s = suggest(a[1]);
        err = "unknown command '" + a[1] + "'";
        if (!s.empty()) err += "\ndid you mean: " + s + "?";
        return false;
    }
    a[1] = canonical;
    return true;
}

void print_usage() {
    static const char* logo = R"ART( ___  ___  _____ ______   ___      ___   ___  _________   
|\  \|\  \|\   _ \  _   \|\  \    |\  \ |\  \|\___   ___\ 
\ \  \\\  \ \  \\\__\ \  \ \  \   \ \  \\_\  \|___ \  \_| 
 \ \  \\\  \ \  \\|__| \  \ \  \   \ \______  \   \ \  \  
  \ \  \\\  \ \  \    \ \  \ \  \___\|_____|\  \   \ \  \ 
   \ \_______\ \__\    \ \__\ \_______\    \ \__\   \ \__\
    \|_______|\|__|     \|__|\|_______|     \|__|    \|__|
)ART";
    std::printf("%s\n", accent(logo).c_str());
    banner("static manager · setup · run · multi-container");

    std::printf(" %s\n", bold("USAGE").c_str());
    std::printf("   uml4t [global flags] <command> [args]\n\n");

    std::printf(" %s\n", bold("SETUP").c_str());
    std::printf("   %-42s %s\n", "setup [--force]", "fetch kernel, gvproxy, Ubuntu base + guest support");
    std::printf("   %-42s %s\n", "doctor", "check host tools, asset checksums and patches");
    std::printf("   %-42s %s\n\n", "version", "print version and provenance");

    std::printf(" %s\n", bold("CONTAINERS").c_str());
    std::printf("   %-42s %s\n", "create <name> [options]", "make a new persistent container");
    std::printf("   %-42s %s\n", "ls | list | ps", "list containers and their state");
    std::printf("   %-42s %s\n", "info <name>", "configuration, disk usage and paths");
    std::printf("   %-42s %s\n", "stats <name>", "runtime stats, RSS and disks (--json)");
    std::printf("   %-42s %s\n", "rename <old> <new>", "rename a container");
    std::printf("   %-42s %s\n", "reset <name> [--keep-data]", "rebuild rootfs (and data) from base");
    std::printf("   %-42s %s\n", "repair <name> [--init] [--resolv]", "repair guest init, resolv.conf or ext4");
    std::printf("   %-42s %s\n\n", "rm <name> [--force]", "delete a container and its disks");

    std::printf(" %s\n", bold("RUNNING").c_str());
    std::printf("   %-42s %s\n", "run <name> [--background]", "boot and attach, or detach with --background");
    std::printf("   %-42s %s\n", "start <name>", "boot detached, stream the kernel log");
    std::printf("   %-42s %s\n", "stop <name> | --all", "graceful guest poweroff");
    std::printf("   %-42s %s\n", "restart <name>", "stop then start");
    std::printf("   %-42s %s\n", "console <name>", "attach to a running guest");
    std::printf("   %-42s %s\n", "ssh <name> [cmd...]", "SSH into the guest (root / root)");
    std::printf("   %-42s %s\n", "exec <name> <cmd...>", "run a command through the console");
    std::printf("   %-42s %s\n\n", "logs <name> [-f] [-n N]", "show the console/kernel log");

    std::printf(" %s\n", bold("EXTENDED").c_str());
    std::printf("   %-42s %s\n", "export <name> [file]", "archive config + ext4 disks as tar.gz");
    std::printf("   %-42s %s\n", "import <file> [--name x] [--force]", "restore an instance from an archive");
    std::printf("   %-42s %s\n", "backup <name>", "timestamped copy under ~/.uml4t/backups");
    std::printf("   %-42s %s\n", "restore <file> [--name x]", "restore from a backup archive");
    std::printf("   %-42s %s\n", "storage usage [name]", "store, base and per-instance disk usage");
    std::printf("   %-42s %s\n", "storage grow <name> <size>", "grow a stopped ext4 disk (--data for /data)");
    std::printf("   %-42s %s\n", "config <show|get|set|reset|...>", "read or change instance settings");
    std::printf("   %-42s %s\n", "profile <list|show|save|apply|delete>", "built-in and saved presets");
    std::printf("   %-42s %s\n", "network <inspect|dns|forward ...>", "guest networking and host forwards");
    std::printf("   %-42s %s\n\n", "completion bash|zsh|fish", "print a shell completion script");

    std::printf(" %s\n", bold("CREATE OPTIONS").c_str());
    std::printf("   %-42s %s\n", "-m, --mem 512M", "guest RAM (default 512M)");
    std::printf("   %-42s %s\n", "-c, --cpus 1", "guest CPUs (1-64, default 1)");
    std::printf("   %-42s %s\n", "-s, --disk 2G", "root ext4 image size (default 2G)");
    std::printf("   %-42s %s\n", "-d, --data 0", "optional second ext4 mounted at /data");
    std::printf("   %-42s %s\n", "-H, --hostname <name>", "guest hostname (default: device model)");
    std::printf("   %-42s %s\n", "-p, --ssh-port <port>", "host loopback port forwarded to guest :22");
    std::printf("   %-42s %s\n", "--no-network", "boot without vec0/gvproxy networking");
    std::printf("   %-42s %s\n", "--init <current|systemd>", "guest init implementation (default: current)");
    std::printf("   %-42s %s\n", "--fast-io", "opt-in noatime + apt cache in tmpfs");
    std::printf("   %-42s %s\n", "--io-cache <mb>", "host block cache hint (8-4096, default 128)");
    std::printf("   %-42s %s\n", "--profile <name>", "start from a built-in or saved profile");
    std::printf("   %-42s %s\n\n", "--wizard | --no-wizard", "force or skip the interactive create wizard");

    std::printf(" %s\n", bold("GLOBAL OPTIONS").c_str());
    std::printf("   %-42s %s\n", "-h, --help", "this help (or `help <command>`)");
    std::printf("   %-42s %s\n", "-v, --version", "print version");
    std::printf("   %-42s %s\n", "--json", "machine-readable output");
    std::printf("   %-42s %s\n", "--quiet", "minimal output");
    std::printf("   %-42s %s\n", "--verbose", "verbose output");
    std::printf("   %-42s %s\n", "--dry-run", "show actions without changing anything");
    std::printf("   %-42s %s\n", "--color", "force ANSI colors");
    std::printf("   %-42s %s\n", "--no-color", "disable ANSI colors");
    std::printf("   %-42s %s\n\n", "--ascii", "ASCII-only glyphs");

    std::printf(" %s\n", bold("GUEST LOGIN / KEYS").c_str());
    std::printf("   login:           %s   (change with 'passwd')\n", accent("root / root").c_str());
    std::printf("   log out:         %s returns to the login prompt\n", accent("exit").c_str());
    std::printf("   shut down:       %s\n", accent("poweroff -f").c_str());
    std::printf("   detach console:  %s (guest keeps running)\n", accent("Ctrl-D").c_str());
    std::printf("   stop guest:      %s from the console\n", accent("Ctrl-]").c_str());
    std::printf("   ssh details:     %s from the console\n\n", accent("Ctrl-$").c_str());

    std::printf(" %s\n", dim("store: ~/.uml4t   override with UML4T_HOME=/path").c_str());
    std::printf(" %s\n", dim(std::string("kernel: ") +
                              (arch::x86_64 ? "mainline x86_64 UML" : "downstream arm64 UML port") +
                              ", see DISCLAIMER.md").c_str());
}

void print_help(const std::string& canonical) {
    std::printf("%s\n", help_for(canonical).c_str());
}

void print_error(const std::string& msg, int code) {
    if (json) {
        std::string escaped;
        for (char ch : msg) {
            if (ch == '"') escaped += "\\\"";
            else if (ch == '\\') escaped += "\\\\";
            else if (ch == '\n') escaped += "\\n";
            else if (ch == '\r') escaped += "\\r";
            else escaped += ch;
        }
        std::fprintf(stderr, "{\"error\":\"%s\",\"code\":%d}\n", escaped.c_str(), code);
        return;
    }
    std::fprintf(stderr, "Error: %s\n", msg.c_str());
}

std::string completion(const std::string& shell) {
    std::string all;
    for (const auto& c : commands()) {
        if (c.canonical.rfind("__", 0) == 0) continue;
        all += c.canonical + " ";
        for (const auto& alias : words(c.aliases)) all += alias + " ";
    }
    all += "--help --version --verbose --json --quiet --dry-run --no-color --ascii";
    if (shell == "bash") {
        return "_uml4t_complete() {\n"
               "  local cur=\"${COMP_WORDS[COMP_CWORD]}\"\n"
               "  COMPREPLY=( $(compgen -W \"" + all + "\" -- \"$cur\") )\n"
               "}\n"
               "complete -F _uml4t_complete uml4t\n";
    }
    if (shell == "zsh") {
        return "#compdef uml4t\n"
               "_uml4t_complete() {\n"
               "  compadd " + all + "\n"
               "}\n"
               "compdef _uml4t_complete uml4t\n";
    }
    if (shell == "fish") {
        std::string out = "complete -c uml4t -f\n";
        for (const auto& w : words(all))
            out += "complete -c uml4t -n '__fish_use_subcommand' -a '" + w + "'\n";
        return out;
    }
    return "# unsupported shell: " + shell + "\n";
}

}  // namespace cli
