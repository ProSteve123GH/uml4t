#include "config.hpp"

#include <algorithm>
#include <cerrno>
#include <cctype>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <map>
#include <utility>

#include <fcntl.h>
#include <unistd.h>

namespace cfg {
namespace {

using Pair = std::pair<std::string, std::string>;

std::string lower(std::string s) {
    for (char& ch : s) ch = static_cast<char>(std::tolower(static_cast<unsigned char>(ch)));
    return s;
}

std::vector<std::string> csv(const std::string& s) {
    std::vector<std::string> out;
    for (auto& item : split(s, ',')) {
        std::string v = trim(item);
        if (!v.empty()) out.push_back(v);
    }
    return out;
}

bool truthy(const std::string& s) {
    std::string v = lower(trim(s));
    return v == "1" || v == "true" || v == "yes" || v == "on";
}

int to_int(const std::string& s, int fallback) {
    if (trim(s).empty()) return fallback;
    char* end = nullptr;
    long v = std::strtol(trim(s).c_str(), &end, 10);
    if (!end || *end != '\0' || v < -2147483648L || v > 2147483647L) return fallback;
    return static_cast<int>(v);
}

unsigned to_uint(const std::string& s, unsigned fallback) {
    int v = to_int(s, -1);
    return v < 0 ? fallback : static_cast<unsigned>(v);
}

bool safe_name(const std::string& s) {
    if (s.empty() || s.size() > 63) return false;
    for (char ch : s) {
        unsigned char u = static_cast<unsigned char>(ch);
        if (std::isalnum(u) || ch == '-' || ch == '_' || ch == '.') continue;
        return false;
    }
    return true;
}

std::string join_csv(const std::vector<std::string>& v) {
    return join(v, ",");
}

std::string json_escape(const std::string& s) {
    std::string out;
    for (char ch : s) {
        if (ch == '"') out += "\\\"";
        else if (ch == '\\') out += "\\\\";
        else if (ch == '\n') out += "\\n";
        else if (ch == '\r') out += "\\r";
        else if (ch == '\t') out += "\\t";
        else out += ch;
    }
    return out;
}

std::string json_array(const std::vector<std::string>& v) {
    std::string out = "[";
    for (size_t i = 0; i < v.size(); ++i) {
        if (i) out += ",";
        out += "\"" + json_escape(v[i]) + "\"";
    }
    out += "]";
    return out;
}

void write_kv(std::string& out, const std::string& key, const std::string& value) {
    out += key + "=" + value + "\n";
}

void write_section(std::string& out, const std::string& name) {
    out += "[" + name + "]\n";
}

bool atomic_write(const fs::path& path, const std::string& data, std::string* err) {
    std::error_code ec;
    fs::path parent = path.parent_path();
    if (!parent.empty() && !fs::exists(parent, ec)) {
        if (!fs::create_directories(parent, ec)) {
            if (err) *err = "cannot create config directory: " + parent.string();
            return false;
        }
    }

    std::string tmp = path.string() + ".tmp." + std::to_string(static_cast<long>(getpid()));
    int fd = open(tmp.c_str(), O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
    if (fd < 0) {
        if (err) *err = "cannot open temp config: " + std::string(std::strerror(errno));
        return false;
    }

    size_t off = 0;
    while (off < data.size()) {
        ssize_t n = write(fd, data.data() + off, data.size() - off);
        if (n < 0) {
            if (errno == EINTR) continue;
            std::string e = std::strerror(errno);
            close(fd);
            unlink(tmp.c_str());
            if (err) *err = "cannot write temp config: " + e;
            return false;
        }
        off += static_cast<size_t>(n);
    }
    if (fsync(fd) != 0) {
        // Some Android filesystems reject fsync on this path; the rename is
        // still atomic, so treat this as non-fatal.
    }
    if (close(fd) != 0) {
        unlink(tmp.c_str());
        if (err) *err = "cannot close temp config";
        return false;
    }

    if (rename(tmp.c_str(), path.c_str()) != 0) {
        std::string e = std::strerror(errno);
        unlink(tmp.c_str());
        if (err) *err = "cannot replace config: " + e;
        return false;
    }

    if (!parent.empty()) {
        int dfd = open(parent.c_str(), O_RDONLY | O_DIRECTORY | O_CLOEXEC);
        if (dfd >= 0) {
            fsync(dfd);
            close(dfd);
        }
    }
    return true;
}

}  // namespace

std::string canonical_size(const std::string& s, const std::string& fallback_unit) {
    std::string out = s;
    if (out.size() >= 2) {
        char unit = static_cast<char>(std::toupper(static_cast<unsigned char>(out[out.size() - 2])));
        char b = static_cast<char>(std::toupper(static_cast<unsigned char>(out.back())));
        if (b == 'B' && (unit == 'K' || unit == 'M' || unit == 'G' || unit == 'T'))
            out.pop_back();  // KB/MB/GB/TB -> K/M/G/T
    }
    if (!out.empty()) {
        char last = static_cast<char>(std::toupper(static_cast<unsigned char>(out.back())));
        if (last == 'K' || last == 'M' || last == 'G' || last == 'T')
            out.back() = last;
        else if (!fallback_unit.empty() && out != "0") {
            bool digits = true;
            for (char ch : out)
                if (ch < '0' || ch > '9') { digits = false; break; }
            if (digits) out += fallback_unit;
        }
    }
    return out;
}

bool valid_size(const std::string& s) {
    if (s.empty()) return false;
    const std::string canonical = canonical_size(s);
    size_t digits = canonical.size();
    char last = canonical.back();
    if (last == 'K' || last == 'M' || last == 'G' || last == 'T')
        digits = canonical.size() - 1;
    if (digits == 0) return false;
    for (size_t i = 0; i < digits; ++i)
        if (canonical[i] < '0' || canonical[i] > '9') return false;
    return true;
}

Config load(const fs::path& path, bool* migrated) {
    if (migrated) *migrated = false;
    bool found = false;
    std::string data = read_file(path, &found);
    if (!found) throw std::runtime_error("no such container config: " + path.string());

    Config c;
    std::map<std::string, std::string> flat;
    std::map<std::string, std::string> keyed;
    std::vector<Pair> forward_sections;

    std::string section;
    bool saw_section = false;
    for (const std::string& raw : split(data, '\n')) {
        std::string line = trim(raw);
        if (line.empty() || line[0] == '#' || line[0] == ';') continue;
        if (line.front() == '[' && line.back() == ']') {
            section = trim(line.substr(1, line.size() - 2));
            saw_section = true;
            continue;
        }
        auto eq = line.find('=');
        if (eq == std::string::npos) continue;
        std::string key = trim(line.substr(0, eq));
        std::string value = trim(line.substr(eq + 1));
        if (key.empty()) continue;
        if (section.empty()) {
            flat[key] = value;
        } else if (starts_with(section, "forward.")) {
            forward_sections.push_back({section, key + "=" + value});
        } else {
            keyed[section + "." + key] = value;
        }
    }

    auto fget = [&](const std::string& key, const std::string& fallback = "") {
        auto it = flat.find(key);
        return it == flat.end() ? fallback : it->second;
    };
    auto sget = [&](const std::string& key, const std::string& fallback = "") {
        auto it = keyed.find(key);
        return it == keyed.end() ? fallback : it->second;
    };

    int version = to_int(fget("schema_version", sget("instance.schema_version")), 1);
    bool legacy = !saw_section && version < 2;

    if (legacy) {
        c.schema_version = 1;
        c.migrated = true;
        if (migrated) *migrated = true;
        c.name = fget("name", c.name);
        c.mem = fget("mem", c.mem);
        c.cpus = std::max(1, to_int(fget("cpus"), c.cpus));
        c.disk_size = fget("disk_size", c.disk_size);
        c.data_size = fget("data_size", c.data_size);
        c.image = fget("image", c.image);
        c.hostname = fget("hostname", c.hostname);
        std::string net = lower(fget("network", "1"));
        c.network = !(net == "0" || net == "false" || net == "off");
        c.ssh_port = to_int(fget("ssh_port"), 0);
        c.created = fget("created", c.created);
        return c;
    }

    c.schema_version = version > 0 ? version : 2;
    c.name = sget("instance.name", fget("name", c.name));
    c.hostname = sget("instance.hostname", fget("hostname", c.hostname));
    c.image = sget("instance.image", fget("image", c.image));
    c.created = sget("instance.created", fget("created", c.created));

    c.mem = sget("resources.memory", sget("resources.mem", fget("mem", c.mem)));
    c.cpus = std::max(1, to_int(sget("resources.cpus", fget("cpus")), c.cpus));
    c.disk_size = sget("resources.root_disk", sget("resources.disk_size", fget("disk_size", c.disk_size)));
    c.data_size = sget("resources.data_disk", sget("resources.data_size", fget("data_size", c.data_size)));

    c.backend = sget("backend.type", c.backend);
    c.kernel = sget("backend.kernel", c.kernel);
    c.kernel_args = sget("backend.kernel_args", c.kernel_args);
    c.fast_io = truthy(sget("backend.fast_io", "0"));
    c.io_cache_mb = to_uint(sget("backend.io_cache", "128"), 128);

    std::string mode = sget("network.mode", "gvproxy");
    std::string enabled = sget("network.enabled", fget("network", "1"));
    c.network = !(lower(enabled) == "0" || lower(enabled) == "false" || lower(enabled) == "off");
    if (lower(mode) == "none" || lower(mode) == "off") c.network = false;
    c.ssh_port = to_int(sget("network.ssh_port", fget("ssh_port")), 0);
    c.dns = csv(sget("network.dns", join_csv(host_dns_servers())));

    c.autostart = truthy(sget("boot.autostart", "0"));
    c.ready_timeout = to_int(sget("boot.ready_timeout", "60"), 60);
    c.init = sget("boot.init", c.init);
    c.env = csv(sget("boot.env", ""));

    c.log_level = sget("logging.level", c.log_level);
    c.log_file = sget("logging.file", c.log_file);

    std::string active_section;
    ForwardRule rule;
    bool have_rule = false;
    auto push_rule = [&]() {
        if (!have_rule) return;
        if (rule.name.empty()) rule.name = "f" + std::to_string(c.forwards.size() + 1);
        c.forwards.push_back(rule);
        rule = ForwardRule{};
        have_rule = false;
    };
    for (const auto& item : forward_sections) {
        if (item.first != active_section) {
            push_rule();
            active_section = item.first;
            rule.name = active_section.substr(std::string("forward.").size());
            have_rule = true;
        }
        auto eq = item.second.find('=');
        if (eq == std::string::npos) continue;
        std::string key = trim(item.second.substr(0, eq));
        std::string value = trim(item.second.substr(eq + 1));
        if (key == "host") rule.host = value;
        else if (key == "host_port") rule.host_port = to_int(value, 0);
        else if (key == "guest_port") rule.guest_port = to_int(value, 0);
        else if (key == "proto") rule.proto = lower(value);
    }
    push_rule();

    return c;
}

std::string serialize(const Config& c) {
    std::string out;
    write_kv(out, "schema_version", "2");

    write_section(out, "instance");
    write_kv(out, "name", c.name);
    write_kv(out, "hostname", c.hostname);
    write_kv(out, "image", c.image);
    write_kv(out, "created", c.created);
    out += "\n";

    write_section(out, "resources");
    write_kv(out, "memory", c.mem);
    write_kv(out, "cpus", std::to_string(c.cpus));
    write_kv(out, "root_disk", c.disk_size);
    write_kv(out, "data_disk", c.data_size);
    out += "\n";

    write_section(out, "backend");
    write_kv(out, "type", c.backend);
    write_kv(out, "kernel", c.kernel);
    write_kv(out, "kernel_args", c.kernel_args);
    write_kv(out, "fast_io", c.fast_io ? "1" : "0");
    write_kv(out, "io_cache", std::to_string(c.io_cache_mb));
    out += "\n";

    write_section(out, "network");
    write_kv(out, "mode", c.network ? "gvproxy" : "none");
    write_kv(out, "enabled", c.network ? "1" : "0");
    write_kv(out, "ssh_port", std::to_string(c.ssh_port));
    write_kv(out, "dns", join_csv(c.dns));
    out += "\n";

    for (const auto& r : c.forwards) {
        write_section(out, "forward." + (r.name.empty() ? "rule" : r.name));
        write_kv(out, "host", r.host);
        write_kv(out, "host_port", std::to_string(r.host_port));
        write_kv(out, "guest_port", std::to_string(r.guest_port));
        write_kv(out, "proto", r.proto);
        out += "\n";
    }

    write_section(out, "boot");
    write_kv(out, "autostart", c.autostart ? "1" : "0");
    write_kv(out, "init", c.init);
    write_kv(out, "env", join_csv(c.env));
    write_kv(out, "ready_timeout", std::to_string(c.ready_timeout));
    out += "\n";

    write_section(out, "logging");
    write_kv(out, "level", c.log_level);
    write_kv(out, "file", c.log_file);
    return out;
}

std::string to_json(const Config& c) {
    std::string out;
    out += "{\"schema_version\":" + std::to_string(c.schema_version);
    out += ",\"name\":\"" + json_escape(c.name) + "\"";
    out += ",\"hostname\":\"" + json_escape(c.hostname) + "\"";
    out += ",\"image\":\"" + json_escape(c.image) + "\"";
    out += ",\"created\":\"" + json_escape(c.created) + "\"";
    out += ",\"memory\":\"" + json_escape(c.mem) + "\"";
    out += ",\"cpus\":" + std::to_string(c.cpus);
    out += ",\"root_disk\":\"" + json_escape(c.disk_size) + "\"";
    out += ",\"data_disk\":\"" + json_escape(c.data_size) + "\"";
    out += ",\"backend\":\"" + json_escape(c.backend) + "\"";
    out += ",\"kernel\":\"" + json_escape(c.kernel) + "\"";
    out += ",\"kernel_args\":\"" + json_escape(c.kernel_args) + "\"";
    out += ",\"fast_io\":" + std::string(c.fast_io ? "true" : "false");
    out += ",\"io_cache_mb\":" + std::to_string(c.io_cache_mb);
    out += ",\"network\":" + std::string(c.network ? "true" : "false");
    out += ",\"ssh_port\":" + std::to_string(c.ssh_port);
    out += ",\"dns\":" + json_array(c.dns);
    out += ",\"autostart\":" + std::string(c.autostart ? "true" : "false");
    out += ",\"init\":\"" + json_escape(c.init) + "\"";
    out += ",\"env\":" + json_array(c.env);
    out += ",\"ready_timeout\":" + std::to_string(c.ready_timeout);
    out += ",\"log_level\":\"" + json_escape(c.log_level) + "\"";
    out += ",\"log_file\":\"" + json_escape(c.log_file) + "\"";
    out += ",\"forwards\":[";
    for (size_t i = 0; i < c.forwards.size(); ++i) {
        const auto& r = c.forwards[i];
        if (i) out += ",";
        out += "{\"name\":\"" + json_escape(r.name) + "\"";
        out += ",\"host\":\"" + json_escape(r.host) + "\"";
        out += ",\"host_port\":" + std::to_string(r.host_port);
        out += ",\"guest_port\":" + std::to_string(r.guest_port);
        out += ",\"proto\":\"" + json_escape(r.proto) + "\"}";
    }
    out += "]}";
    return out;
}

bool save(const fs::path& path, const Config& c, std::string* err) {
    return atomic_write(path, serialize(c), err);
}

std::vector<std::string> validate(const Config& c) {
    std::vector<std::string> errors;
    if (!safe_name(c.name)) errors.push_back("instance name must be 1-63 safe characters");
    if (!valid_size(c.mem) || c.mem == "0") errors.push_back("invalid memory size: " + c.mem);
    if (!valid_size(c.disk_size) || c.disk_size == "0") errors.push_back("invalid root disk size: " + c.disk_size);
    if (!valid_size(c.data_size)) errors.push_back("invalid data disk size: " + c.data_size);
    if (c.cpus < 1 || c.cpus > 64) errors.push_back("cpus must be between 1 and 64");
    if (c.ssh_port < 0 || (c.ssh_port != 0 && (c.ssh_port < 1024 || c.ssh_port > 65535)))
        errors.push_back("ssh port must be between 1024 and 65535 or 0 for auto");
    if (c.backend != "uml") errors.push_back("backend '" + c.backend + "' is not available yet");
    if (c.io_cache_mb < 8 || c.io_cache_mb > 4096)
        errors.push_back("io_cache must be between 8 and 4096 MB");
    if (c.ready_timeout < 1 || c.ready_timeout > 3600)
        errors.push_back("ready_timeout must be between 1 and 3600 seconds");
    if (!c.init.empty() && c.init[0] != '/') errors.push_back("boot.init must be an absolute path");
    for (size_t i = 0; i < c.forwards.size(); ++i) {
        const auto& r = c.forwards[i];
        std::string prefix = "forward[" + std::to_string(i + 1) + "]: ";
        if (r.host.empty()) errors.push_back(prefix + "host is empty");
        if (r.host_port < 1024 || r.host_port > 65535)
            errors.push_back(prefix + "host_port must be 1024-65535 (unprivileged only)");
        if (r.guest_port < 1 || r.guest_port > 65535)
            errors.push_back(prefix + "guest_port must be 1-65535");
        if (r.proto != "tcp") errors.push_back(prefix + "only tcp is supported");
    }
    return errors;
}

}  // namespace cfg
