#include "runtime.hpp"
#include "arch.hpp"

#include <algorithm>
#include <cerrno>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fcntl.h>
#include <poll.h>
#include <pty.h>
#include <signal.h>
#include <sys/ioctl.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <termios.h>
#include <unistd.h>

using std::string;
using Clock = std::chrono::steady_clock;

static const size_t LOG_ROTATE = 8 * 1024 * 1024;
static const char* DONE_PREFIX = "__UML4T_DONE_";

// ---------------------------------------------------------------------------
// small helpers
// ---------------------------------------------------------------------------
static bool write_all(int fd, const char* p, size_t n) {
    while (n > 0) {
        ssize_t w = write(fd, p, n);
        if (w > 0) {
            p += w;
            n -= static_cast<size_t>(w);
        } else if (w < 0 && errno == EINTR) {
            continue;
        } else if (w < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            struct pollfd pfd{fd, POLLOUT, 0};
            if (poll(&pfd, 1, 1000) <= 0) return false;
        } else {
            return false;
        }
    }
    return true;
}
static bool write_all(int fd, const string& s) {
    return write_all(fd, s.data(), s.size());
}

static void set_nonblock(int fd) {
    int fl = fcntl(fd, F_GETFL, 0);
    if (fl >= 0) fcntl(fd, F_SETFL, fl | O_NONBLOCK);
}

static int connect_sock(const fs::path& path) {
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) return -1;
    struct sockaddr_un a{};
    a.sun_family = AF_UNIX;
    std::snprintf(a.sun_path, sizeof(a.sun_path), "%s", path.c_str());
    if (connect(fd, reinterpret_cast<sockaddr*>(&a), sizeof(a)) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static volatile sig_atomic_t g_chld = 0, g_term = 0, g_winch = 0;

static void on_chld(int) { g_chld = 1; }
static void on_term(int) { g_term = 1; }
static void on_winch(int) { g_winch = 1; }

static void install_signals() {
    struct sigaction sa{};
    sa.sa_handler = on_chld;
    sa.sa_flags = SA_NOCLDSTOP;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGCHLD, &sa, nullptr);
    sa.sa_handler = on_term;
    sa.sa_flags = 0;
    sigaction(SIGTERM, &sa, nullptr);
    sigaction(SIGINT, &sa, nullptr);
    sigaction(SIGHUP, &sa, nullptr);
    sa.sa_handler = on_winch;
    sigaction(SIGWINCH, &sa, nullptr);
}

static void reset_signals() {
    signal(SIGCHLD, SIG_DFL);
    signal(SIGTERM, SIG_DFL);
    signal(SIGINT, SIG_DFL);
    signal(SIGHUP, SIG_DFL);
    signal(SIGWINCH, SIG_DFL);
    g_chld = 0; g_term = 0; g_winch = 0;
}

RuntimePaths runtime_paths(const Store& store, const string& name) {
    RuntimePaths r;
    r.dir = store.runtime_dir(name);
    r.sock = r.dir / "control.sock";
    r.logfile = store.instance_dir(name) / "console.log";
    r.pidfile = r.dir / "supervisor.pid";
    r.guestpid = r.dir / "guest.pid";
    r.modefile = r.dir / "mode";
    r.bess = r.dir / "bess.sock";
    r.gvproxy_sock = r.dir / "gvproxy.sock";
    r.gvproxy_log = r.dir / "gvproxy.log";
    r.gvproxy_pid = r.dir / "gvproxy.pid";
    r.gvproxy_config = r.dir / "gvproxy.yaml";
    return r;
}

bool runtime_active(const Store& store, const string& name, pid_t* supervisor,
                    pid_t* guest) {
    RuntimePaths r = runtime_paths(store, name);
    pid_t s = read_pid(r.pidfile);
    pid_t g = read_pid(r.guestpid);
    bool s_alive = s > 0 && pid_alive(s) &&
                   (process_matches(s, "uml4t") || process_matches(s, arch::kernel_asset));
    bool g_alive = g > 0 && pid_alive(g) && process_matches(g, arch::kernel_asset);
    if (supervisor) *supervisor = s_alive ? s : -1;
    if (guest) *guest = g_alive ? g : -1;
    return s_alive || g_alive;
}

// ---------------------------------------------------------------------------
// supervisor
// ---------------------------------------------------------------------------
namespace {

struct Client {
    enum Mode { HANDSHAKE, ATTACH, EXEC } mode = HANDSHAKE;
    int fd = -1;
    string hs;
    string acc;
    Clock::time_point deadline{};
};

class Supervisor {
public:
    Supervisor(Store& s, const Config& c, bool fg) : store(s), cfg(c), fg(fg), rp(runtime_paths(s, c.name)) {}
    int run(int ready_fd);

private:
    Store& store;
    Config cfg;
    bool fg;
    RuntimePaths rp;

    int master = -1;
    int listener = -1;
    int logfd = -1;
    pid_t child = -1;
    pid_t gvproxy = -1;
    bool stopping = false;
    bool child_exited = false;
    int child_status = 0;
    bool term_sent = false;
    Clock::time_point stop_deadline{};
    Clock::time_point kill_deadline{};
    bool exec_busy = false;

    struct termios saved_tty {};
    bool raw_tty = false;
    std::vector<Client> clients;

    void prepare();
    void start_gvproxy();
    void stop_gvproxy();
    void loop();
    void cleanup();
    void request_stop();
    void reap();
    void read_master();
    void accept_clients();
    void client_event(Client& c, short revents);
    void handle_handshake(Client& c);
    void handle_command(Client& c, const string& line);
    void broadcast(const string& data);
    void apply_winsize();
};

static string gvproxy_yaml(const Config& cfg, const RuntimePaths& rp, int port) {
    string y;
    y += "listen:\n  - " + string("unix://") + rp.gvproxy_sock.string() + "\n";
    y += "interfaces:\n  bess: " + string("unixpacket://") + rp.bess.string() + "\n";
    y += "stack:\n";
    y += "  subnet: 192.168.127.0/24\n";
    y += "  gatewayIP: 192.168.127.1\n";
    y += "  deviceIP: 192.168.127.2\n";
    y += "  hostIP: 192.168.127.254\n";
    y += "  gatewayMacAddress: 5a:94:ef:e4:0c:dd\n";
    y += "  dns:\n";
    y += "    - name: containers.internal.\n      protected: true\n      records:\n";
    y += "        - name: gateway\n          ip: 192.168.127.1\n";
    y += "        - name: host\n          ip: 192.168.127.254\n";
    y += "    - name: docker.internal.\n      protected: true\n      records:\n";
    y += "        - name: gateway\n          ip: 192.168.127.1\n";
    y += "        - name: host\n          ip: 192.168.127.254\n";
    y += "  dnsSearchDomains:\n    - containers.internal\n    - docker.internal\n";
    y += "  forwards:\n";
    y += "    \"127.0.0.1:" + std::to_string(port) + "\": \"192.168.127.2:22\"\n";
    for (const auto& r : cfg.forwards) {
        y += "    \"" + r.host + ":" + std::to_string(r.host_port) + "\": \"192.168.127.2:" +
             std::to_string(r.guest_port) + "\"\n";
    }
    y += "  nat:\n    \"192.168.127.254\": \"127.0.0.1\"\n";
    y += "  gatewayVirtualIPs:\n    - 192.168.127.254\n";
    y += "  dhcpStaticLeases:\n    \"192.168.127.2\": \"5a:94:ef:e4:0c:ee\"\n";
    return y;
}

void Supervisor::start_gvproxy() {
    if (!cfg.network) return;
    fs::path exe = store.gvproxy_path();
    if (!fs::exists(exe))
        throw std::runtime_error("gvproxy is missing (run: uml4t setup)");

    std::error_code ec;
    for (const fs::path& p : {rp.bess, rp.gvproxy_sock, rp.gvproxy_pid,
                              rp.gvproxy_log, rp.gvproxy_config})
        fs::remove(p, ec);

    int log = open(rp.gvproxy_log.c_str(),
                   O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0600);
    if (log < 0) throw std::runtime_error("cannot open gvproxy log");

    int port = cfg.ssh_port > 0 ? cfg.ssh_port : derive_ssh_port(cfg.name);
    if (rp.bess.string().size() >= 108 || rp.gvproxy_sock.string().size() >= 108)
        throw std::runtime_error("runtime path is too long for gvproxy's Unix sockets: " +
                                 rp.dir.string());
    string api = "unix://" + rp.gvproxy_sock.string();
    string bess = "unixpacket://" + rp.bess.string();

    if (!cfg.forwards.empty() &&
        !write_file(rp.gvproxy_config, gvproxy_yaml(cfg, rp, port), 0600))
        throw std::runtime_error("cannot write gvproxy config: " + rp.gvproxy_config.string());

    pid_t pid = fork();
    if (pid < 0) {
        close(log);
        throw std::runtime_error("cannot fork gvproxy");
    }
    if (pid == 0) {
        setsid();
        // If the supervisor is killed hard, do not leave gvproxy holding the
        // forwarded SSH port or stale BESS socket behind.
        prctl(PR_SET_PDEATHSIG, SIGTERM);
        if (getppid() == 1) _exit(0);
        int nullfd = open("/dev/null", O_RDONLY);
        if (nullfd >= 0) {
            dup2(nullfd, STDIN_FILENO);
            if (nullfd > 2) close(nullfd);
        }
        dup2(log, STDOUT_FILENO);
        dup2(log, STDERR_FILENO);
        if (log > 2) close(log);
        std::vector<string> argv;
        if (cfg.forwards.empty()) {
            argv = {exe.string(), "-listen", api, "-listen-bess", bess,
                    "-ssh-port", std::to_string(port)};
        } else {
            argv = {exe.string(), "-config", rp.gvproxy_config.string()};
        }
        std::vector<char*> av;
        for (auto& s : argv) av.push_back(const_cast<char*>(s.c_str()));
        av.push_back(nullptr);
        execv(av[0], av.data());
        _exit(127);
    }
    close(log);
    gvproxy = pid;
    write_file(rp.gvproxy_pid, std::to_string(pid) + "\n");

    // Wait for gvproxy to publish the BESS socket. Without this the UML
    // kernel can start before the userspace switch is ready.
    auto deadline = Clock::now() + std::chrono::seconds(8);
    while (Clock::now() < deadline) {
        int st = 0;
        pid_t p = waitpid(pid, &st, WNOHANG);
        if (p == pid) {
            gvproxy = -1;
            throw std::runtime_error("gvproxy exited during startup (see " +
                                     rp.gvproxy_log.string() + ")");
        }
        if (fs::exists(rp.bess)) return;
        usleep(100000);
    }
    throw std::runtime_error("gvproxy did not create its BESS socket");
}

static bool pid_is_gvproxy(pid_t pid, const RuntimePaths& rp) {
    if (pid <= 1) return false;
    bool found = false;
    string cmd = read_file("/proc/" + std::to_string(pid) + "/cmdline", &found);
    return found && cmd.find("gvproxy") != string::npos &&
           cmd.find(rp.dir.string()) != string::npos;
}

void Supervisor::stop_gvproxy() {
    pid_t pid = gvproxy;
    if (pid <= 0) {
        // A previous supervisor may have been killed before cleanup. Only
        // signal the recorded PID if it is still our gvproxy, so a reused
        // PID can never take down an unrelated process.
        bool found = false;
        string text = trim(read_file(rp.gvproxy_pid, &found));
        if (found && !text.empty()) {
            pid = static_cast<pid_t>(std::strtol(text.c_str(), nullptr, 10));
            if (!pid_is_gvproxy(pid, rp)) pid = -1;
        } else {
            pid = -1;
        }
    }
    if (pid > 0) {
        kill(pid, SIGTERM);
        for (int i = 0; i < 20; ++i) {
            if (pid == gvproxy) {
                int st = 0;
                pid_t p = waitpid(pid, &st, WNOHANG);
                if (p == pid || (p < 0 && errno == ECHILD)) break;
            } else if (!pid_is_gvproxy(pid, rp)) {
                break;
            }
            usleep(100000);
        }
        if (pid_is_gvproxy(pid, rp)) kill(pid, SIGKILL);
        if (pid == gvproxy) {
            int st = 0;
            waitpid(pid, &st, WNOHANG);
        }
    }
    gvproxy = -1;
    std::error_code ec;
    fs::remove(rp.gvproxy_pid, ec);
}

void Supervisor::prepare() {
    if (runtime_active(store, cfg.name))
        throw std::runtime_error("container is already running");
    if (!ensure_dir(rp.dir)) throw std::runtime_error("cannot create runtime directory");

    std::error_code ec;
    for (const fs::path& p : {rp.sock, rp.pidfile, rp.guestpid, rp.modefile,
                              rp.bess, rp.gvproxy_sock, rp.gvproxy_pid})
        fs::remove(p, ec);
    store.cleanup_uml_dir(cfg.name);

    // rotate a large console log
    if (::file_size(rp.logfile) > LOG_ROTATE) {
        fs::remove(fs::path(rp.logfile) += ".1", ec);
        fs::rename(rp.logfile, fs::path(rp.logfile) += ".1", ec);
    }
    logfd = open(rp.logfile.c_str(), O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0600);
    if (logfd < 0) throw std::runtime_error("cannot open console log");

    listener = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (listener < 0) throw std::runtime_error("cannot create control socket");
    struct sockaddr_un a{};
    a.sun_family = AF_UNIX;
    if (rp.sock.string().size() >= sizeof(a.sun_path))
        throw std::runtime_error("runtime path is too long for a Unix socket: " +
                                 rp.sock.string());
    std::snprintf(a.sun_path, sizeof(a.sun_path), "%s", rp.sock.c_str());
    unlink(rp.sock.c_str());
    if (bind(listener, reinterpret_cast<sockaddr*>(&a), sizeof(a)) != 0)
        throw std::runtime_error("cannot bind control socket");
    chmod(rp.sock.c_str(), 0600);
    if (listen(listener, 16) != 0) throw std::runtime_error("cannot listen on control socket");
    set_nonblock(listener);

    start_gvproxy();
    install_signals();

    int ep[2];
    if (pipe2(ep, O_CLOEXEC) != 0) throw std::runtime_error("pipe failed");

    struct winsize ws{};
    if (fg && isatty(STDIN_FILENO)) ioctl(STDIN_FILENO, TIOCGWINSZ, &ws);

    pid_t pid = forkpty(&master, nullptr, nullptr, (ws.ws_row ? &ws : nullptr));
    if (pid < 0) {
        close(ep[0]);
        close(ep[1]);
        throw std::runtime_error("forkpty failed");
    }
    if (pid == 0) {
        close(ep[0]);
        setenv("TERM", "xterm-256color", 1);
        // UML picks its scratch dir from $TMPDIR/$TMP/$TEMP and otherwise defaults to
        // /dev/shm. Containers commonly mount /dev/shm noexec or far too small, which
        // kills the guest with "PROT_EXEC mmap in /dev/shm...Operation not permitted".
        // Keep scratch inside the store instead.
        std::string gtmp = getenv_or("U4T_GUEST_TMPDIR", store.tmp_dir().string());
        if (ensure_dir(fs::path(gtmp))) setenv("TMPDIR", gtmp.c_str(), 1);
        struct termios t{};
        if (tcgetattr(STDIN_FILENO, &t) == 0) {
            cfmakeraw(&t);
            tcsetattr(STDIN_FILENO, TCSANOW, &t);
        }
        std::vector<string> argv = store.kernel_argv(cfg);
        std::vector<char*> av;
        av.reserve(argv.size() + 1);
        for (auto& s : argv) av.push_back(const_cast<char*>(s.c_str()));
        av.push_back(nullptr);
        execv(av[0], av.data());
        int e = errno;
        ssize_t ignored = write(ep[1], &e, sizeof(e));
        (void)ignored;
        _exit(127);
    }

    close(ep[1]);
    int err = 0;
    ssize_t n = read(ep[0], &err, sizeof(err));
    close(ep[0]);
    if (n == static_cast<ssize_t>(sizeof(err))) {
        kill(pid, SIGKILL);
        int st;
        waitpid(pid, &st, 0);
        throw std::runtime_error("cannot execute UML kernel: " + string(strerror(err)));
    }

    child = pid;
    set_nonblock(master);

    write_file(rp.pidfile, std::to_string(getpid()) + "\n");
    write_file(rp.guestpid, std::to_string(child) + "\n");
    write_file(rp.modefile, fg ? "foreground\n" : "detached\n");

    if (fg) {
        if (tcgetattr(STDIN_FILENO, &saved_tty) != 0)
            throw std::runtime_error("cannot read terminal settings");
        struct termios t = saved_tty;
        cfmakeraw(&t);
        tcsetattr(STDIN_FILENO, TCSANOW, &t);
        raw_tty = true;
        if (ws.ws_row) ioctl(master, TIOCSWINSZ, &ws);
    }
}

void Supervisor::request_stop() {
    if (stopping) return;
    stopping = true;
    stop_deadline = Clock::now() + std::chrono::seconds(20);
    // Interrupt whatever the guest shell is doing, flush, then power off.
    if (master >= 0) write_all(master, "\x03sync; poweroff -f\n");
}

void Supervisor::reap() {
    if (child <= 0) return;
    int st = 0;
    pid_t p = waitpid(child, &st, WNOHANG);
    if (p == child) {
        child_exited = true;
        child_status = st;
    }
}

void Supervisor::broadcast(const string& data) {
    for (auto& c : clients) {
        if (c.fd >= 0 && c.mode == Client::ATTACH) {
            if (!write_all(c.fd, data)) {
                close(c.fd);
                c.fd = -1;
            }
        }
    }
}

static bool find_done_marker(const string& s, size_t* start, size_t* end) {
    const string pre = DONE_PREFIX;
    size_t pos = 0;
    while ((pos = s.find(pre, pos)) != string::npos) {
        size_t i = pos + pre.size();
        size_t d0 = i;
        while (i < s.size() && s[i] >= '0' && s[i] <= '9') ++i;
        if (i > d0 && i + 2 <= s.size() && s[i] == '_' && s[i + 1] == '_') {
            *start = pos;
            *end = i + 2;
            return true;
        }
        pos += pre.size();
    }
    return false;
}

void Supervisor::read_master() {
    if (master < 0) return;
    char buf[8192];
    for (;;) {
        ssize_t n = read(master, buf, sizeof(buf));
        if (n > 0) {
            if (logfd >= 0) write_all(logfd, buf, static_cast<size_t>(n));
            if (fg) write_all(STDOUT_FILENO, buf, static_cast<size_t>(n));
            string chunk(buf, static_cast<size_t>(n));
            broadcast(chunk);
            if (exec_busy) {
                for (auto& c : clients) {
                    if (c.fd < 0 || c.mode != Client::EXEC) continue;
                    c.acc.append(chunk);
                    size_t start = 0, end = 0;
                    if (find_done_marker(c.acc, &start, &end)) {
                        string out = c.acc.substr(0, start);
                        write_all(c.fd, out);
                        close(c.fd);
                        c.fd = -1;
                        exec_busy = false;
                    } else if (c.acc.size() > 8 * 1024 * 1024) {
                        write_all(c.fd, c.acc);
                        write_all(c.fd, "\n[uml4t: output limit reached]\n");
                        close(c.fd);
                        c.fd = -1;
                        exec_busy = false;
                    }
                }
            }
        } else if (n == 0) {
            close(master);
            master = -1;
            break;
        } else {
            if (errno == EINTR) continue;
            if (errno == EAGAIN || errno == EWOULDBLOCK) break;
            close(master);
            master = -1;
            break;
        }
    }
}

void Supervisor::apply_winsize() {
    if (master < 0 || !isatty(STDIN_FILENO)) return;
    struct winsize ws{};
    if (ioctl(STDIN_FILENO, TIOCGWINSZ, &ws) == 0) ioctl(master, TIOCSWINSZ, &ws);
}

void Supervisor::handle_command(Client& c, const string& line) {
    if (starts_with(line, "ATTACH")) {
        c.mode = Client::ATTACH;
        auto parts = split(line, ' ');
        if (parts.size() >= 3 && master >= 0) {
            struct winsize ws{};
            ws.ws_row = static_cast<unsigned short>(std::atoi(parts[1].c_str()));
            ws.ws_col = static_cast<unsigned short>(std::atoi(parts[2].c_str()));
            if (ws.ws_row && ws.ws_col) ioctl(master, TIOCSWINSZ, &ws);
        }
        // Do not replay console.log here: a stale "login:" prompt makes users
        // type into a prompt the guest is no longer showing. Use `logs` for
        // boot history; this client is a live console only.
        write_all(c.fd, "\n\033[38;5;245m[uml4t] attached — Ctrl-D detach · Ctrl-] stop · Ctrl-$ SSH\033[0m\n");
    } else if (starts_with(line, "EXEC ")) {
        if (exec_busy) {
            write_all(c.fd, "err busy\n");
            close(c.fd);
            c.fd = -1;
            return;
        }
        string cmd = line.substr(5);
        for (char& ch : cmd) if (ch == '\n' || ch == '\r') ch = ' ';
        if (cmd.empty() || master < 0) {
            write_all(c.fd, "err empty or guest not ready\n");
            close(c.fd);
            c.fd = -1;
            return;
        }
        string wire = cmd + "; printf '\\n__UML4T_DONE_%s__\\n' $$;\n";
        if (!write_all(master, wire)) {
            write_all(c.fd, "err cannot write to console\n");
            close(c.fd);
            c.fd = -1;
            return;
        }
        exec_busy = true;
        c.mode = Client::EXEC;
        c.deadline = Clock::now() + std::chrono::seconds(60);
    } else if (line == "STOP") {
        write_all(c.fd, "ok\n");
        close(c.fd);
        c.fd = -1;
        request_stop();
    } else if (line == "PING") {
        write_all(c.fd, "pong\n");
        close(c.fd);
        c.fd = -1;
    } else {
        write_all(c.fd, "err unknown command\n");
        close(c.fd);
        c.fd = -1;
    }
}

void Supervisor::handle_handshake(Client& c) {
    char buf[4096];
    for (;;) {
        ssize_t n = read(c.fd, buf, sizeof(buf));
        if (n > 0) {
            c.hs.append(buf, static_cast<size_t>(n));
            size_t nl;
            while (c.fd >= 0 && (nl = c.hs.find('\n')) != string::npos) {
                string line = trim(c.hs.substr(0, nl));
                c.hs.erase(0, nl + 1);
                if (c.mode == Client::HANDSHAKE) handle_command(c, line);
            }
            if (c.fd < 0) return;
            if (c.mode == Client::ATTACH && !c.hs.empty()) {
                for (unsigned char ch : c.hs) {
                    if (ch == 0x04) {
                        close(c.fd);
                        c.fd = -1;
                        return;
                    }
                    if (master >= 0) write_all(master, reinterpret_cast<char*>(&ch), 1);
                }
                c.hs.clear();
            }
        } else if (n == 0) {
            close(c.fd);
            c.fd = -1;
            return;
        } else {
            if (errno == EINTR) continue;
            if (errno == EAGAIN || errno == EWOULDBLOCK) return;
            close(c.fd);
            c.fd = -1;
            return;
        }
    }
}

void Supervisor::client_event(Client& c, short revents) {
    if (c.fd < 0 || !(revents & (POLLIN | POLLHUP | POLLERR))) return;
    if (c.mode == Client::HANDSHAKE) {
        handle_handshake(c);
        return;
    }
    char buf[4096];
    for (;;) {
        ssize_t n = read(c.fd, buf, sizeof(buf));
        if (n > 0) {
            if (c.mode == Client::ATTACH) {
                for (ssize_t i = 0; i < n; ++i) {
                    unsigned char ch = static_cast<unsigned char>(buf[i]);
                    if (ch == 0x04) {
                        close(c.fd);
                        c.fd = -1;
                        return;
                    }
                    if (master >= 0)
                        write_all(master, reinterpret_cast<char*>(&ch), 1);
                }
            }
        } else if (n == 0) {
            close(c.fd);
            c.fd = -1;
            return;
        } else {
            if (errno == EINTR) continue;
            if (errno == EAGAIN || errno == EWOULDBLOCK) return;
            close(c.fd);
            c.fd = -1;
            return;
        }
    }
}

void Supervisor::accept_clients() {
    for (;;) {
        int fd = accept4(listener, nullptr, nullptr, SOCK_NONBLOCK | SOCK_CLOEXEC);
        if (fd < 0) break;
        Client c;
        c.fd = fd;
        clients.push_back(c);
    }
}

void Supervisor::loop() {
    while (true) {
        if (g_chld) {
            g_chld = 0;
            reap();
        }
        if (g_term) {
            g_term = 0;
            request_stop();
        }
        if (g_winch) {
            g_winch = 0;
            if (fg) apply_winsize();
        }
        if (child_exited) {
            // The guest kernel has exited. Hang up the console so attached
            // clients see EOF and the supervisor can tear the instance down;
            // otherwise the pty master keeps the loop alive forever and the
            // instance looks "running" after a guest `poweroff` (stuck).
            if (master >= 0) {
                close(master);
                master = -1;
            }
            for (auto& c : clients) {
                if (c.fd < 0) continue;
                write_all(c.fd, "\r\n[uml4t] guest exited\r\n");
                close(c.fd);
                c.fd = -1;
            }
            if (fg) write_all(STDOUT_FILENO, "\n[uml4t] guest exited\n");
            break;
        }
        if (child_exited && master < 0 && clients.empty()) break;

        auto now = Clock::now();
        if (stopping) {
            if (!term_sent && now > stop_deadline) {
                kill(child, SIGTERM);
                term_sent = true;
                kill_deadline = now + std::chrono::seconds(5);
            } else if (term_sent && now > kill_deadline) {
                kill(child, SIGKILL);
            }
        }
        for (auto& c : clients) {
            if (c.fd >= 0 && c.mode == Client::EXEC && now > c.deadline) {
                write_all(c.fd, "\n[uml4t: exec timed out]\n");
                close(c.fd);
                c.fd = -1;
                exec_busy = false;
            }
        }

        std::vector<struct pollfd> pfds;
        std::vector<int> client_idx;  // parallel to pfds; -1 for internal fds
        int master_i = -1, listener_i = -1, stdin_i = -1;
        if (master >= 0) {
            master_i = static_cast<int>(pfds.size());
            pfds.push_back({master, POLLIN, 0});
            client_idx.push_back(-1);
        }
        if (listener >= 0) {
            listener_i = static_cast<int>(pfds.size());
            pfds.push_back({listener, POLLIN, 0});
            client_idx.push_back(-1);
        }
        if (fg) {
            stdin_i = static_cast<int>(pfds.size());
            pfds.push_back({STDIN_FILENO, POLLIN, 0});
            client_idx.push_back(-1);
        }
        for (size_t i = 0; i < clients.size(); ++i) {
            if (clients[i].fd < 0) continue;
            pfds.push_back({clients[i].fd, POLLIN, 0});
            client_idx.push_back(static_cast<int>(i));
        }

        int pr = poll(pfds.data(), pfds.size(), 100);
        if (pr < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (pr == 0) continue;

        if (master_i >= 0 && (pfds[master_i].revents & (POLLIN | POLLHUP | POLLERR)))
            read_master();
        if (listener_i >= 0 && (pfds[listener_i].revents & POLLIN))
            accept_clients();
        if (stdin_i >= 0 && (pfds[stdin_i].revents & (POLLIN | POLLHUP))) {
            char buf[4096];
            ssize_t n = read(STDIN_FILENO, buf, sizeof(buf));
            if (n > 0) {
                for (ssize_t i = 0; i < n; ++i) {
                    unsigned char ch = static_cast<unsigned char>(buf[i]);
                    if (ch == 0x04) {
                        stdin_i = -1;
                        write_all(STDOUT_FILENO, "\n[uml4t] detached\n");
                    } else if (ch == 0x14) {
                        int port = cfg.ssh_port > 0 ? cfg.ssh_port : derive_ssh_port(cfg.name);
                        string ip = host_lan_ip();
                        if (ip.empty()) ip = "127.0.0.1";
                        char msg[256];
                        std::snprintf(msg, sizeof(msg),
                                      "\n[uml4t] SSH: root@%s:%d -> guest :22 (root/root)"
                                      "  [forward is loopback-only]\n",
                                      ip.c_str(), port);
                        write_all(STDOUT_FILENO, msg);
                    } else if (ch == 0x1d) {
                        request_stop();
                    } else if (master >= 0) {
                        write_all(master, reinterpret_cast<char*>(&ch), 1);
                    }
                }
            } else if (n == 0) {
                request_stop();
            }
        }

        for (size_t k = 0; k < client_idx.size() && k < pfds.size(); ++k) {
            int idx = client_idx[k];
            if (idx < 0 || idx >= static_cast<int>(clients.size())) continue;
            if (clients[idx].fd >= 0)
                client_event(clients[idx], pfds[k].revents);
        }

        clients.erase(std::remove_if(clients.begin(), clients.end(),
                                     [](const Client& c) { return c.fd < 0; }),
                      clients.end());
    }
}

void Supervisor::cleanup() {
    if (raw_tty) {
        tcsetattr(STDIN_FILENO, TCSANOW, &saved_tty);
        raw_tty = false;
    }
    for (auto& c : clients)
        if (c.fd >= 0) close(c.fd);
    clients.clear();
    if (listener >= 0) close(listener);
    listener = -1;
    if (master >= 0) close(master);
    master = -1;
    if (logfd >= 0) close(logfd);
    logfd = -1;
    if (child > 0 && !child_exited) {
        kill(child, SIGTERM);
        for (int i = 0; i < 50; ++i) {
            reap();
            if (child_exited) break;
            usleep(100000);
        }
        if (!child_exited) {
            kill(child, SIGKILL);
            int st;
            waitpid(child, &st, 0);
            child_exited = true;
        }
    }
    stop_gvproxy();
    std::error_code ec;
    fs::remove(rp.sock, ec);
    fs::remove(rp.pidfile, ec);
    fs::remove(rp.guestpid, ec);
    fs::remove(rp.modefile, ec);
    fs::remove(rp.bess, ec);
    fs::remove(rp.gvproxy_sock, ec);
    fs::remove(rp.gvproxy_pid, ec);
    fs::remove(rp.dir, ec);
    reset_signals();
}

int Supervisor::run(int ready_fd) {
    try {
        prepare();
        if (ready_fd >= 0) {
            write_all(ready_fd, "READY\n");
            close(ready_fd);
            ready_fd = -1;
        }
    } catch (const std::exception& e) {
        if (ready_fd >= 0) {
            write_all(ready_fd, string("ERR ") + e.what() + "\n");
            close(ready_fd);
        }
        cleanup();
        if (fg) fail(e.what());
        return 1;
    }
    loop();
    int status = child_status;
    cleanup();
    if (WIFEXITED(status)) return WEXITSTATUS(status);
    if (WIFSIGNALED(status)) return 128 + WTERMSIG(status);
    return 0;
}

// read one line from a pipe with timeout (used for daemon readiness)
static string read_line_timeout(int fd, int ms) {
    string out;
    auto deadline = Clock::now() + std::chrono::milliseconds(ms);
    while (Clock::now() < deadline) {
        struct pollfd p{fd, POLLIN, 0};
        int pr = poll(&p, 1, 100);
        if (pr <= 0) continue;
        char buf[512];
        ssize_t n = read(fd, buf, sizeof(buf));
        if (n <= 0) break;
        out.append(buf, static_cast<size_t>(n));
        if (out.find('\n') != string::npos) break;
    }
    return trim(out);
}

// Stream new console output (the UML kernel boot log) until the guest banner
// appears, a panic is seen, or the timeout expires.
static bool stream_boot_log(const RuntimePaths& rp, uint64_t offset, int seconds) {
    rule("kernel log");
    size_t printed = 0;
    bool ready = false, panic = false;
    auto deadline = Clock::now() + std::chrono::seconds(seconds);
    while (Clock::now() < deadline) {
        string data = read_file(rp.logfile);
        if (data.size() > offset) {
            // Only inspect bytes written by this boot; the logfile is appended
            // across restarts and may contain an older panic/login prompt.
            string fresh = data.substr(offset);
            std::fwrite(fresh.data(), 1, fresh.size(), stdout);
            std::fflush(stdout);
            offset = data.size();
            printed += fresh.size();
            if (fresh.find("default login:") != string::npos) { ready = true; break; }
            if (fresh.find("Kernel panic") != string::npos) { panic = true; break; }
        }
        usleep(120000);
    }
    std::printf("\n");
    if (panic) fail("guest kernel panicked");
    else if (!ready) warn("guest still booting; use: uml4t logs <name> -f");
    else ok("guest booted");
    (void)printed;
    return ready;
}

}  // namespace

// ---------------------------------------------------------------------------
// public entry points
// ---------------------------------------------------------------------------
void cleanup_orphan_runtime(const Store& store, const string& name) {
    RuntimePaths rp = runtime_paths(store, name);
    pid_t pid = read_pid(rp.gvproxy_pid);
    if (pid_is_gvproxy(pid, rp)) {
        kill(pid, SIGTERM);
        for (int i = 0; i < 20 && pid_is_gvproxy(pid, rp); ++i) usleep(100000);
        if (pid_is_gvproxy(pid, rp)) kill(pid, SIGKILL);
    }
    std::error_code ec;
    fs::remove(rp.bess, ec);
    fs::remove(rp.gvproxy_sock, ec);
    fs::remove(rp.gvproxy_pid, ec);
    fs::remove(rp.gvproxy_config, ec);
    fs::remove(rp.sock, ec);
    fs::remove(rp.pidfile, ec);
    fs::remove(rp.guestpid, ec);
    fs::remove(rp.modefile, ec);
}

int run_foreground(Store& store, const Config& cfg) {
    if (!isatty(STDIN_FILENO) || !isatty(STDOUT_FILENO)) {
        fail("run needs an interactive terminal; use 'uml4t start " + cfg.name + "' instead");
        return 1;
    }
    Supervisor sup(store, cfg, true);
    return sup.run(-1);
}

int start_detached(Store& store, const Config& cfg, bool quiet) {
    RuntimePaths rp = runtime_paths(store, cfg.name);
    uint64_t before = ::file_size(rp.logfile);
    int p[2];
    if (pipe2(p, O_CLOEXEC) != 0) {
        fail("pipe failed");
        return 1;
    }
    pid_t pid = fork();
    if (pid < 0) {
        fail("fork failed");
        return 1;
    }
    if (pid == 0) {
        close(p[0]);
        if (setsid() < 0) _exit(1);
        int dn = open("/dev/null", O_RDWR);
        if (dn >= 0) {
            dup2(dn, STDIN_FILENO);
            dup2(dn, STDOUT_FILENO);
            dup2(dn, STDERR_FILENO);
            if (dn > 2) close(dn);
        }
        Supervisor sup(store, cfg, false);
        int rc = sup.run(p[1]);
        _exit(rc);
    }
    close(p[1]);
    string line = read_line_timeout(p[0], 20000);
    close(p[0]);
    if (!starts_with(line, "READY")) {
        fail(line.empty() ? "daemon did not start" : line.substr(4));
        return 1;
    }
    if (!quiet) ok("started " + cfg.name + " (pid " + std::to_string(pid) + ")");
    // Quiet mode is used by `run`, which attaches the live console right away.
    // Streaming the old log there would show a stale login prompt and delay
    // the attach by up to 20 s (systemd never prints our "default login:" tag).
    if (!quiet) stream_boot_log(rp, before, 20);
    if (!quiet && runtime_active(store, cfg.name))
        info("attach with: uml4t console " + cfg.name);
    return 0;
}

void stop_instance(Store& store, const Config& cfg, bool quiet) {
    RuntimePaths rp = runtime_paths(store, cfg.name);
    pid_t sup = -1, guest = -1;
    if (!runtime_active(store, cfg.name, &sup, &guest)) {
        cleanup_orphan_runtime(store, cfg.name);
        if (!quiet) info(cfg.name + " is not running");
        return;
    }
    if (fs::exists(rp.sock)) {
        int fd = connect_sock(rp.sock);
        if (fd >= 0) {
            write_all(fd, "STOP\n");
            char buf[64];
            struct pollfd p{fd, POLLIN, 0};
            if (poll(&p, 1, 2000) > 0) {
                ssize_t n = read(fd, buf, sizeof(buf));
                (void)n;
            }
            close(fd);
        }
    }
    if (!quiet) info("shutting down " + cfg.name + "…");
    for (int i = 0; i < 300; ++i) {
        if (!runtime_active(store, cfg.name)) {
            if (!quiet) ok(cfg.name + " stopped");
            return;
        }
        usleep(100000);
    }
    // The guest did not cooperate: terminate the supervisor and kernel.
    if (!quiet) warn("graceful shutdown timed out; sending signals");
    if (sup > 0) kill(sup, SIGTERM);
    if (guest > 0) kill(guest, SIGTERM);
    for (int i = 0; i < 50; ++i) {
        if (!runtime_active(store, cfg.name)) {
            if (!quiet) ok(cfg.name + " stopped (forced)");
            return;
        }
        usleep(100000);
    }
    if (sup > 0) kill(sup, SIGKILL);
    if (guest > 0) kill(guest, SIGKILL);
    cleanup_orphan_runtime(store, cfg.name);
    std::error_code ec;
    fs::remove(rp.sock, ec);
    fs::remove(rp.pidfile, ec);
    fs::remove(rp.guestpid, ec);
    fs::remove(rp.modefile, ec);
    if (!quiet) ok(cfg.name + " stopped (killed)");
}

int attach_console(Store& store, const Config& cfg) {
    RuntimePaths rp = runtime_paths(store, cfg.name);
    if (!runtime_active(store, cfg.name)) {
        fail(cfg.name + " is not running (use: uml4t start " + cfg.name + ")");
        return 1;
    }
    int fd = connect_sock(rp.sock);
    if (fd < 0) {
        fail("cannot connect to control socket");
        return 1;
    }
    struct winsize ws{};
    if (isatty(STDIN_FILENO)) ioctl(STDIN_FILENO, TIOCGWINSZ, &ws);
    string hs = "ATTACH";
    if (ws.ws_row) hs += " " + std::to_string(ws.ws_row) + " " + std::to_string(ws.ws_col);
    hs += "\n";
    if (!write_all(fd, hs)) {
        close(fd);
        fail("cannot send attach request");
        return 1;
    }

    bool tty = isatty(STDIN_FILENO) && isatty(STDOUT_FILENO);
    // Forward stdin for interactive TTYs and for pipes. The latter makes
    // scripted login/recovery possible: printf 'root\nroot\n' | uml4t console c.
    bool read_stdin = tty || !isatty(STDIN_FILENO);
    struct termios saved{};
    if (tty) {
        tcgetattr(STDIN_FILENO, &saved);
        struct termios t = saved;
        cfmakeraw(&t);
        tcsetattr(STDIN_FILENO, TCSANOW, &t);
    }
    bool done = false;
    while (!done) {
        struct pollfd pfds[2];
        int n = 0;
        pfds[n++] = {fd, POLLIN, 0};
        if (read_stdin) pfds[n++] = {STDIN_FILENO, POLLIN, 0};
        int pr = poll(pfds, n, 200);
        if (pr < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (pr == 0) continue;
        if (pfds[0].revents & (POLLIN | POLLHUP | POLLERR)) {
            char buf[4096];
            ssize_t r = read(fd, buf, sizeof(buf));
            if (r <= 0) break;
            write_all(STDOUT_FILENO, buf, static_cast<size_t>(r));
        }
        if (read_stdin && n > 1 &&
            (pfds[1].revents & (POLLIN | POLLHUP | POLLERR))) {
            char buf[1024];
            ssize_t r = read(STDIN_FILENO, buf, sizeof(buf));
            if (r > 0) {
                for (ssize_t i = 0; i < r; ++i) {
                    unsigned char ch = static_cast<unsigned char>(buf[i]);
                    if (ch == 0x04) {  // Ctrl-D: detach, guest keeps running
                        done = true;
                        break;
                    }
                    if (ch == 0x1d) {  // Ctrl-]: graceful stop via control socket
                        int sfd = connect_sock(rp.sock);
                        if (sfd >= 0) { write_all(sfd, "STOP\n"); close(sfd); }
                        done = true;
                        break;
                    }
                    if (ch == 0x14) {  // Ctrl-$: show SSH forward details
                        int port = cfg.ssh_port > 0 ? cfg.ssh_port : derive_ssh_port(cfg.name);
                        string ip = host_lan_ip();
                        if (ip.empty()) ip = "127.0.0.1";
                        std::printf("\n[uml4t] SSH: root@%s:%d -> guest :22 (root/root)"
                                    "  [forward is loopback-only]\n",
                                    ip.c_str(), port);
                        std::fflush(stdout);
                        continue;
                    }
                    write_all(fd, buf + i, 1);
                }
            } else if (r == 0) {
                done = true;
            }
        }
    }
    if (tty) tcsetattr(STDIN_FILENO, TCSANOW, &saved);
    close(fd);
    std::printf("\n");
    return 0;
}

int exec_in(Store& store, const Config& cfg, const string& command) {
    RuntimePaths rp = runtime_paths(store, cfg.name);
    if (!runtime_active(store, cfg.name)) {
        fail(cfg.name + " is not running");
        return 1;
    }
    int fd = connect_sock(rp.sock);
    if (fd < 0) {
        fail("cannot connect to control socket");
        return 1;
    }
    if (!write_all(fd, "EXEC " + command + "\n")) {
        close(fd);
        fail("cannot send command");
        return 1;
    }
    bool timeout = false;
    auto deadline = Clock::now() + std::chrono::seconds(70);
    while (Clock::now() < deadline) {
        struct pollfd p{fd, POLLIN, 0};
        int pr = poll(&p, 1, 200);
        if (pr <= 0) continue;
        char buf[4096];
        ssize_t n = read(fd, buf, sizeof(buf));
        if (n > 0) {
            write_all(STDOUT_FILENO, buf, static_cast<size_t>(n));
        } else {
            if (n == 0) {
                close(fd);
                return 0;
            }
            break;
        }
    }
    timeout = true;
    close(fd);
    if (timeout) fail("exec timed out");
    return 1;
}
