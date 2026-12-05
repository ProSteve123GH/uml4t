#include "util.hpp"

#include <algorithm>
#include <arpa/inet.h>
#include <cctype>
#include <cerrno>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <poll.h>
#include <ifaddrs.h>
#include <net/if.h>
#include <netinet/in.h>
#include <sstream>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>
#include <fcntl.h>

bool g_color = true;
bool g_unicode = true;

static const char* ACCENT = "38;5;81";
static const char* GREEN = "38;5;42";
static const char* RED = "38;5;203";
static const char* YELLOW = "38;5;220";
static const char* MAGENTA = "38;5;213";
static const char* GREY = "38;5;245";

std::string trim(std::string s) {
    size_t a = s.find_first_not_of(" \t\r\n");
    if (a == std::string::npos) return "";
    size_t b = s.find_last_not_of(" \t\r\n");
    return s.substr(a, b - a + 1);
}

std::vector<std::string> split(const std::string& s, char sep) {
    std::vector<std::string> out;
    std::string cur;
    for (char c : s) {
        if (c == sep) { out.push_back(cur); cur.clear(); }
        else cur.push_back(c);
    }
    out.push_back(cur);
    return out;
}

bool starts_with(const std::string& s, const std::string& p) {
    return s.size() >= p.size() && s.compare(0, p.size(), p) == 0;
}

bool ends_with(const std::string& s, const std::string& p) {
    return s.size() >= p.size() && s.compare(s.size() - p.size(), p.size(), p) == 0;
}

std::string join(const std::vector<std::string>& v, const std::string& sep) {
    std::string out;
    for (size_t i = 0; i < v.size(); ++i) {
        if (i) out += sep;
        out += v[i];
    }
    return out;
}

std::string human_size(uint64_t n) {
    const char* units[] = {"B", "KiB", "MiB", "GiB", "TiB"};
    double v = static_cast<double>(n);
    int u = 0;
    while (v >= 1024.0 && u < 4) { v /= 1024.0; ++u; }
    char buf[64];
    if (u == 0) std::snprintf(buf, sizeof(buf), "%.0f %s", v, units[u]);
    else std::snprintf(buf, sizeof(buf), "%.1f %s", v, units[u]);
    return buf;
}

std::string now_iso() {
    std::time_t t = std::time(nullptr);
    std::tm tm{};
    localtime_r(&t, &tm);
    char buf[32];
    std::strftime(buf, sizeof(buf), "%Y-%m-%dT%H:%M:%SZ", &tm);
    return buf;
}

std::string random_hex(size_t bytes) {
    std::string out;
    unsigned char buf[64];
    if (bytes > sizeof(buf)) bytes = sizeof(buf);
    int fd = open("/dev/urandom", O_RDONLY | O_CLOEXEC);
    ssize_t n = fd >= 0 ? read(fd, buf, bytes) : -1;
    if (fd >= 0) close(fd);
    static const char* hx = "0123456789abcdef";
    for (ssize_t i = 0; i < n; ++i) {
        out.push_back(hx[buf[i] >> 4]);
        out.push_back(hx[buf[i] & 15]);
    }
    if (out.empty()) {
        std::srand(static_cast<unsigned>(std::time(nullptr) ^ getpid()));
        for (size_t i = 0; i < bytes * 2; ++i) out.push_back(hx[std::rand() & 15]);
    }
    return out;
}

std::string getenv_or(const char* name, const std::string& fallback) {
    const char* v = std::getenv(name);
    return v && *v ? std::string(v) : fallback;
}

std::string read_file(const fs::path& p, bool* ok) {
    std::ifstream f(p, std::ios::binary);
    if (!f) { if (ok) *ok = false; return ""; }
    std::ostringstream ss;
    ss << f.rdbuf();
    if (ok) *ok = true;
    return ss.str();
}

bool write_file(const fs::path& p, const std::string& data, mode_t mode) {
    int fd = open(p.c_str(), O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, mode);
    if (fd < 0) return false;
    size_t off = 0;
    while (off < data.size()) {
        ssize_t n = write(fd, data.data() + off, data.size() - off);
        if (n <= 0) { close(fd); return false; }
        off += static_cast<size_t>(n);
    }
    if (fchmod(fd, mode) != 0) { close(fd); return false; }
    close(fd);
    return true;
}

bool ensure_dir(const fs::path& p) {
    std::error_code ec;
    fs::create_directories(p, ec);
    return !ec;
}

uint64_t file_size(const fs::path& p) {
    struct stat st{};
    if (stat(p.c_str(), &st) != 0) return 0;
    return static_cast<uint64_t>(st.st_size);
}

std::string which(const std::string& prog) {
    if (prog.find('/') != std::string::npos)
        return access(prog.c_str(), X_OK) == 0 ? prog : "";
    std::string path = getenv_or("PATH");
    for (const std::string& d : split(path, ':')) {
        if (d.empty()) continue;
        std::string cand = d + "/" + prog;
        if (access(cand.c_str(), X_OK) == 0) return cand;
    }
    return "";
}

bool pid_alive(pid_t pid) {
    if (pid <= 0) return false;
    return kill(pid, 0) == 0 || errno == EPERM;
}

bool process_matches(pid_t pid, const std::string& needle) {
    if (!pid_alive(pid)) return false;
    std::string cmd = read_file("/proc/" + std::to_string(pid) + "/cmdline");
    if (cmd.empty()) return true;  // kernel thread / permission oddity
    for (char& c : cmd) if (c == '\0') c = ' ';
    return cmd.find(needle) != std::string::npos;
}

pid_t read_pid(const fs::path& p) {
    std::string s = trim(read_file(p));
    if (s.empty()) return -1;
    try { return static_cast<pid_t>(std::stol(s)); } catch (...) { return -1; }
}

CmdResult run_capture(const std::vector<std::string>& argv, const std::string& spinner) {
    CmdResult r;
    if (argv.empty()) { r.status = 127; return r; }

    int op[2], ep[2];
    if (pipe2(op, O_CLOEXEC) != 0) { r.status = 127; return r; }
    if (pipe2(ep, O_CLOEXEC) != 0) { close(op[0]); close(op[1]); r.status = 127; return r; }

    pid_t pid = fork();
    if (pid < 0) {
        close(op[0]); close(op[1]); close(ep[0]); close(ep[1]);
        r.status = 127;
        return r;
    }
    if (pid == 0) {
        dup2(op[1], STDOUT_FILENO);
        dup2(ep[1], STDERR_FILENO);
        close(op[0]); close(op[1]); close(ep[0]); close(ep[1]);
        std::vector<char*> args;
        args.reserve(argv.size() + 1);
        for (const auto& a : argv) args.push_back(const_cast<char*>(a.c_str()));
        args.push_back(nullptr);
        execvp(args[0], args.data());
        _exit(127);
    }

    close(op[1]); close(ep[1]);
    fcntl(op[0], F_SETFL, fcntl(op[0], F_GETFL) | O_NONBLOCK);
    fcntl(ep[0], F_SETFL, fcntl(ep[0], F_GETFL) | O_NONBLOCK);

    const bool animate = !spinner.empty() && isatty(STDERR_FILENO);
    static const char* frames[] = {"⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"};
    static const char* ascii_frames[] = {"|", "/", "-", "\\"};
    size_t frame = 0;
    auto last = std::chrono::steady_clock::now();

    char buf[8192];
    int open_fds = 2;
    while (open_fds > 0) {
        struct pollfd pfd[2];
        int n = 0;
        if (op[0] >= 0) pfd[n++] = {op[0], POLLIN, 0};
        if (ep[0] >= 0) pfd[n++] = {ep[0], POLLIN, 0};
        int pr = poll(pfd, n, animate ? 80 : 500);
        if (pr > 0) {
            for (int i = 0; i < n; ++i) {
                if (!(pfd[i].revents & (POLLIN | POLLHUP | POLLERR))) continue;
                int fd = pfd[i].fd;
                for (;;) {
                    ssize_t got = read(fd, buf, sizeof(buf));
                    if (got > 0) {
                        if (fd == op[0]) r.out.append(buf, got);
                        else r.err.append(buf, got);
                    } else if (got == 0) {
                        if (fd == op[0]) { close(op[0]); op[0] = -1; }
                        else { close(ep[0]); ep[0] = -1; }
                        --open_fds;
                        break;
                    } else {
                        if (errno == EAGAIN || errno == EWOULDBLOCK) break;
                        if (fd == op[0]) { close(op[0]); op[0] = -1; }
                        else { close(ep[0]); ep[0] = -1; }
                        --open_fds;
                        break;
                    }
                }
            }
        }
        if (animate) {
            auto now = std::chrono::steady_clock::now();
            if (now - last > std::chrono::milliseconds(80)) {
                last = now;
                const char* f = g_unicode ? frames[frame % 10] : ascii_frames[frame % 4];
                ++frame;
                if (g_color)
                    std::fprintf(stderr, "\r\033[2K  \033[%sm%s\033[0m %s",
                                 ACCENT, f, spinner.c_str());
                else
                    std::fprintf(stderr, "\r\033[2K  %s %s", f, spinner.c_str());
                std::fflush(stderr);
            }
        }
    }

    int st = 0;
    while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
    if (animate) std::fprintf(stderr, "\r\033[2K");

    if (WIFEXITED(st)) r.status = WEXITSTATUS(st);
    else if (WIFSIGNALED(st)) r.status = 128 + WTERMSIG(st);
    else r.status = -1;
    return r;
}

int run_inherit(const std::vector<std::string>& argv) {
    if (argv.empty()) return 127;
    pid_t pid = fork();
    if (pid < 0) return 127;
    if (pid == 0) {
        std::vector<char*> args;
        args.reserve(argv.size() + 1);
        for (const auto& a : argv) args.push_back(const_cast<char*>(a.c_str()));
        args.push_back(nullptr);
        execvp(args[0], args.data());
        _exit(127);
    }
    int st = 0;
    while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
    if (WIFEXITED(st)) return WEXITSTATUS(st);
    if (WIFSIGNALED(st)) return 128 + WTERMSIG(st);
    return -1;
}

// ---- device identity -------------------------------------------------------

std::string sanitize_hostname(std::string s) {
    std::string out;
    bool dash = false;
    for (char c : s) {
        unsigned char u = static_cast<unsigned char>(c);
        if (std::isalnum(u) || c == '.') {
            out.push_back(c);
            dash = false;
        } else if (!dash && !out.empty()) {
            out.push_back('-');
            dash = true;
        }
        if (out.size() >= 63) break;
    }
    while (!out.empty() && (out.back() == '-' || out.back() == '.')) out.pop_back();
    while (!out.empty() && (out.front() == '-' || out.front() == '.')) out.erase(out.begin());
    return out;
}

std::string detect_hostname() {
    // Android properties: model first ("SM-X230"), then device codename.
    static const char* props[] = {"ro.product.model", "ro.product.marketname",
                                  "ro.product.device", "net.hostname"};
    for (const char* prop : props) {
        CmdResult r = run_capture({"/system/bin/getprop", prop});
        if (!r.ok()) continue;
        std::string h = sanitize_hostname(trim(r.out));
        if (!h.empty() && h != "localhost") return h;
    }
    char buf[256] = {0};
    if (gethostname(buf, sizeof(buf) - 1) == 0) {
        std::string h = sanitize_hostname(buf);
        if (!h.empty() && h != "localhost") return h;
    }
    return "uml";
}

std::string guest_mac(const std::string& name) {
    (void)name;
    // gvproxy's default configuration reserves 192.168.127.2 for this MAC
    // (DHCPStaticLeases) and forwards the SSH port to that DeviceIP. Matching
    // it keeps DHCP, the static fallback and the SSH forward on the same
    // address. Every container has its own gvproxy/BESS network, so sharing
    // the MAC between isolated guests is harmless.
    return "5a:94:ef:e4:0c:ee";
}

int derive_ssh_port(const std::string& name) {
    // Keep forwarded ports out of the privileged range and away from the
    // common 2222 default. FNV-1a makes the value stable across runs.
    uint64_t h = 14695981039346656037ULL;
    for (unsigned char c : name) {
        h ^= c;
        h *= 1099511628211ULL;
    }
    return 22000 + static_cast<int>(h % 8000);
}

std::string host_lan_ip() {
    struct ifaddrs* ifa = nullptr;
    if (getifaddrs(&ifa) != 0) return "";
    std::string fallback, preferred;
    for (struct ifaddrs* cur = ifa; cur != nullptr; cur = cur->ifa_next) {
        if (cur->ifa_addr == nullptr || cur->ifa_addr->sa_family != AF_INET) continue;
        if (cur->ifa_flags & IFF_LOOPBACK) continue;
        char buf[INET_ADDRSTRLEN] = {};
        auto* sin = reinterpret_cast<struct sockaddr_in*>(cur->ifa_addr);
        if (inet_ntop(AF_INET, &sin->sin_addr, buf, sizeof(buf)) == nullptr) continue;
        std::string ip = buf;
        std::string name = cur->ifa_name != nullptr ? cur->ifa_name : "";
        if (name.rfind("wlan", 0) == 0 || name.rfind("eth", 0) == 0 ||
            name.rfind("en", 0) == 0) {
            preferred = ip;
            break;
        }
        if (fallback.empty()) fallback = ip;
    }
    freeifaddrs(ifa);
    return preferred.empty() ? fallback : preferred;
}

std::vector<std::string> host_dns_servers() {
    std::vector<std::string> out;
    auto add = [&](std::string s) {
        s = trim(s);
        if (s.empty()) return;
        // IPv6 is not plumbed through vec0 yet; only forward IPv4 literals.
        struct in_addr a {};
        if (inet_pton(AF_INET, s.c_str(), &a) != 1) return;
        if (s == "0.0.0.0" || starts_with(s, "127.")) return;
        if (std::find(out.begin(), out.end(), s) == out.end()) out.push_back(s);
    };

    std::vector<std::string> files;
    std::string prefix = getenv_or("PREFIX");
    if (!prefix.empty()) files.push_back(prefix + "/etc/resolv.conf");
    files.push_back("/etc/resolv.conf");
    for (const std::string& path : files) {
        bool found = false;
        std::string data = read_file(path, &found);
        if (!found) continue;
        for (const std::string& raw : split(data, '\n')) {
            std::string line = trim(raw);
            if (!starts_with(line, "nameserver")) continue;
            line = trim(line.substr(std::string("nameserver").size()));
            add(line);
        }
        if (!out.empty()) break;
    }

    // Android normally exposes DNS through netd, not resolv.conf. These
    // properties are empty on many releases, but cost nothing to consult.
    if (out.empty()) {
        for (const char* prop : {"net.dns1", "net.dns2"}) {
            CmdResult r = run_capture({"getprop", prop});
            if (r.ok()) add(trim(r.out));
        }
    }

    // Public fallbacks keep DNS usable even when Android hides its resolver.
    add("8.8.8.8");
    add("8.8.4.4");
    if (out.size() > 3) out.resize(3);
    return out;
}

// ---- styling ---------------------------------------------------------------

std::string col(const std::string& s, const std::string& code) {
    if (!g_color || code.empty()) return s;
    return "\033[" + code + "m" + s + "\033[0m";
}
std::string bold(const std::string& s) { return col(s, "1"); }
std::string dim(const std::string& s) { return col(s, "2"); }
std::string accent(const std::string& s) { return col(s, ACCENT); }
std::string green(const std::string& s) { return col(s, GREEN); }
std::string red(const std::string& s) { return col(s, RED); }
std::string yellow(const std::string& s) { return col(s, YELLOW); }
std::string cyan(const std::string& s) { return col(s, ACCENT); }
std::string magenta(const std::string& s) { return col(s, MAGENTA); }
std::string grey(const std::string& s) { return col(s, GREY); }

static std::string pad_to(const std::string& s, size_t width) {
    if (s.size() >= width) return s;
    return s + std::string(width - s.size(), ' ');
}

void banner(const std::string& subtitle) {
    const std::string title = "UML4T  ·  User-Mode Linux for Termux";
    size_t w = std::max(title.size(), subtitle.size()) + 4;
    std::string top = g_unicode ? "╭" : "+";
    std::string bot = g_unicode ? "╰" : "+";
    std::string hor = g_unicode ? "─" : "-";
    std::string ver = g_unicode ? "│" : "|";
    for (size_t i = 0; i < w; ++i) { top += hor; bot += hor; }
    top += g_unicode ? "╮" : "+";
    bot += g_unicode ? "╯" : "+";
    std::printf(" %s\n", accent(top).c_str());
    std::printf(" %s  %s%s\n", accent(ver).c_str(), bold(title).c_str(),
                std::string(w > title.size() + 2 ? w - title.size() - 2 : 0, ' ').c_str());
    if (!subtitle.empty())
        std::printf(" %s  %s%s\n", accent(ver).c_str(), grey(pad_to(subtitle, w - 2)).c_str(), "");
    std::printf(" %s\n", accent(bot).c_str());
}

void rule(const std::string& title) {
    std::string hor = g_unicode ? "─" : "-";
    if (title.empty()) {
        std::printf("  %s\n", grey(std::string(52, hor[0])).c_str());
        return;
    }
    std::string t = " " + title + " ";
    std::string left = hor + hor;
    std::string right;
    for (int i = 0; i < 46 - static_cast<int>(t.size()); ++i) right += hor;
    std::printf("  %s%s%s\n", accent(left).c_str(), bold(t).c_str(), grey(right).c_str());
}

static std::string sentence(std::string s) {
    for (char& ch : s) {
        if (std::isalpha(static_cast<unsigned char>(ch))) {
            ch = static_cast<char>(std::toupper(static_cast<unsigned char>(ch)));
            break;
        }
    }
    return s;
}

void ok(const std::string& msg) {
    std::printf("  %s %s\n", green(g_unicode ? "✔" : "+").c_str(), sentence(msg).c_str());
}
void fail(const std::string& msg) {
    std::printf("  %s %s\n", red(g_unicode ? "✖" : "x").c_str(), sentence(msg).c_str());
}
void warn(const std::string& msg) {
    std::printf("  %s %s\n", yellow(g_unicode ? "!" : "!").c_str(), sentence(msg).c_str());
}
void info(const std::string& msg) {
    std::printf("  %s %s\n", grey(g_unicode ? "•" : "-").c_str(), sentence(msg).c_str());
}
void bullet(const std::string& msg) {
    std::printf("  %s %s\n", accent(g_unicode ? "➜" : ">").c_str(), sentence(msg).c_str());
}
void kv(const std::string& key, const std::string& value, int key_width) {
    std::printf("  %s %s\n", grey(pad_to(key, key_width)).c_str(), value.c_str());
}
std::string running_badge() {
    return green(g_unicode ? "● running" : "[running]");
}
std::string stopped_badge() {
    return grey(g_unicode ? "○ stopped" : "[stopped]");
}
std::string arrow() { return accent(g_unicode ? "➜" : "->"); }
std::string bullet_glyph() { return accent(g_unicode ? "›" : ">"); }
