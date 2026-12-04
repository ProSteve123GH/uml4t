#pragma once

#include "util.hpp"

#include <string>
#include <vector>

struct ForwardRule {
    std::string name;
    std::string host = "127.0.0.1";
    int host_port = 0;
    int guest_port = 0;
    std::string proto = "tcp";
};

struct Config {
    int schema_version = 2;

    std::string name;
    std::string mem = "512M";
    int cpus = 1;
    std::string disk_size = "2G";
    std::string data_size = "0";
    std::string image = "ubuntu-26.04.1";
    std::string hostname;
    bool network = true;  // vec0 over BESS -> gvproxy userspace NAT/DNS
    int ssh_port = 0;     // host 127.0.0.1 port -> guest :22; 0 = derive
    std::string created;

    // v2 settings. Defaults preserve the 1.x behavior.
    std::string backend = "uml";
    std::string kernel = "auto";
    std::string kernel_args;
    bool fast_io = false;
    unsigned io_cache_mb = 128;

    bool autostart = false;
    int ready_timeout = 60;
    std::string init = "/init";
    std::vector<std::string> env;

    std::vector<std::string> dns;
    std::vector<ForwardRule> forwards;

    std::string log_level = "info";
    std::string log_file = "auto";

    bool migrated = false;  // runtime-only: loaded from a legacy 1.x file
};

namespace cfg {

// Normalize human sizes: 512MB -> 512M, 2GB -> 2G, 1kb -> 1K.
// A bare number gets `fallback_unit` appended (e.g. disk "4" -> "4G").
std::string canonical_size(const std::string& s, const std::string& fallback_unit = "");

// Load either a legacy flat 1.x config or a versioned INI v2 config.
// `migrated` is set when a legacy file was parsed.
Config load(const fs::path& path, bool* migrated = nullptr);

// Serialize and write atomically. Returns false with `err` on failure.
bool save(const fs::path& path, const Config& c, std::string* err = nullptr);

// Human-readable INI text for `config show` / --dry-run.
std::string serialize(const Config& c);

// Stable JSON representation for automation.
std::string to_json(const Config& c);

// Returns a list of validation errors; empty means valid.
std::vector<std::string> validate(const Config& c);

bool valid_size(const std::string& s);

}  // namespace cfg
