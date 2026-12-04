#pragma once

#include <cstdint>
#include <filesystem>
#include <string>
#include <vector>
#include <sys/types.h>

namespace fs = std::filesystem;

struct CmdResult {
    int status = -1;
    std::string out;
    std::string err;
    bool ok() const { return status == 0; }
};

// ---- global presentation switches -----------------------------------------
extern bool g_color;
extern bool g_unicode;

// ---- strings / misc --------------------------------------------------------
std::string trim(std::string s);
std::vector<std::string> split(const std::string& s, char sep);
bool starts_with(const std::string& s, const std::string& p);
bool ends_with(const std::string& s, const std::string& p);
std::string join(const std::vector<std::string>& v, const std::string& sep);
std::string human_size(uint64_t n);
std::string now_iso();
std::string random_hex(size_t bytes);
std::string getenv_or(const char* name, const std::string& fallback = "");

// Guest hostname: defaults to the Android device model (ro.product.model).
std::string detect_hostname();
std::string sanitize_hostname(std::string s);

// MAC address used by gvproxy's default DHCP static lease (192.168.127.2).
std::string guest_mac(const std::string& name);

// Deterministic host loopback port that gvproxy forwards to guest:22.
int derive_ssh_port(const std::string& name);

// First non-loopback IPv4 address (Wi-Fi / Ethernet) for SSH details.
std::string host_lan_ip();

// Upstream DNS servers to hand to the guest. gvproxy cannot read Android's
// missing /etc/resolv.conf, so the guest is pointed at the host's configured
// resolvers (Termux $PREFIX/etc/resolv.conf) plus public fallbacks.
std::vector<std::string> host_dns_servers();

// ---- files / processes -----------------------------------------------------
std::string read_file(const fs::path& p, bool* ok = nullptr);
bool write_file(const fs::path& p, const std::string& data, mode_t mode = 0644);
bool ensure_dir(const fs::path& p);
uint64_t file_size(const fs::path& p);
std::string which(const std::string& prog);
bool pid_alive(pid_t pid);
bool process_matches(pid_t pid, const std::string& needle);
pid_t read_pid(const fs::path& p);

CmdResult run_capture(const std::vector<std::string>& argv,
                      const std::string& spinner = "");
int run_inherit(const std::vector<std::string>& argv);

// ---- pretty output ---------------------------------------------------------
std::string col(const std::string& s, const std::string& code);
std::string bold(const std::string& s);
std::string dim(const std::string& s);
std::string accent(const std::string& s);
std::string green(const std::string& s);
std::string red(const std::string& s);
std::string yellow(const std::string& s);
std::string cyan(const std::string& s);
std::string magenta(const std::string& s);
std::string grey(const std::string& s);

void banner(const std::string& subtitle);
void rule(const std::string& title = "");
void ok(const std::string& msg);
void fail(const std::string& msg);
void warn(const std::string& msg);
void info(const std::string& msg);
void bullet(const std::string& msg);
void kv(const std::string& key, const std::string& value, int key_width = 14);
std::string running_badge();
std::string stopped_badge();
std::string arrow();
std::string bullet_glyph();
