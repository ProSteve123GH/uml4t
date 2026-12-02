#pragma once

#include "util.hpp"

#include <string>
#include <vector>

struct Config {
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
};

class Store {
public:
    fs::path root;
    fs::path bin_dir;
    fs::path cache_dir;
    fs::path base_dir;
    fs::path instances_dir;

    Store();

    // setup ------------------------------------------------------------------
    bool base_ready() const;
    bool tools_ok(std::vector<std::string>* missing) const;
    void setup(bool force);
    void doctor() const;

    // instances --------------------------------------------------------------
    bool exists(const std::string& name) const;
    Config load(const std::string& name) const;
    void save(const Config& cfg) const;
    std::vector<Config> list() const;
    void create(const Config& cfg);
    void make_images(const Config& cfg) const;
    void remove(const std::string& name);
    void rename(const std::string& from, const std::string& to);
    void reset_data(const std::string& name);

    // paths ------------------------------------------------------------------
    fs::path instance_dir(const std::string& name) const;
    fs::path rootfs_image(const std::string& name) const;
    fs::path data_image(const std::string& name) const;
    fs::path runtime_dir(const std::string& name) const;
    fs::path kernel_path() const;
    fs::path stub_path() const;
    fs::path gvproxy_path() const;
    fs::path base_rootfs() const;

    std::vector<std::string> kernel_argv(const Config& cfg) const;

    // misc -------------------------------------------------------------------
    void cleanup_uml_dir(const std::string& name) const;
    static void validate_name(const std::string& name);
    static bool valid_size(const std::string& s);
    static std::string human_image_size(const fs::path& p);
};
