#pragma once

#include "config.hpp"
#include "util.hpp"

#include <string>
#include <vector>

class Store {
public:
    fs::path root;
    fs::path bin_dir;
    fs::path cache_dir;
    fs::path base_dir;
    fs::path instances_dir;
    fs::path profiles_dir;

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
    // Scratch inside the store: containers often mount /dev/shm noexec or
    // tiny, and $TMPDIR may point at an equally unusable /tmp.
    fs::path tmp_dir() const;

    std::vector<std::string> kernel_argv(const Config& cfg) const;

    // misc -------------------------------------------------------------------
    void cleanup_uml_dir(const std::string& name) const;
    static void validate_name(const std::string& name);
    static bool valid_size(const std::string& s);
    static std::string human_image_size(const fs::path& p);
};
