#pragma once

#include "store.hpp"

struct RuntimePaths {
    fs::path dir;
    fs::path sock;
    fs::path logfile;
    fs::path pidfile;
    fs::path guestpid;
    fs::path modefile;
    fs::path bess;
    fs::path gvproxy_sock;
    fs::path gvproxy_log;
    fs::path gvproxy_pid;
    fs::path gvproxy_config;
};

RuntimePaths runtime_paths(const Store& store, const std::string& name);
bool runtime_active(const Store& store, const std::string& name,
                    pid_t* supervisor = nullptr, pid_t* guest = nullptr);

// Remove sockets/pidfiles left by a dead supervisor and stop a recorded
// gvproxy that survived it.
void cleanup_orphan_runtime(const Store& store, const std::string& name);

int run_foreground(Store& store, const Config& cfg);
int start_detached(Store& store, const Config& cfg, bool quiet = false);
void stop_instance(Store& store, const Config& cfg, bool quiet = false);
int attach_console(Store& store, const Config& cfg);
int exec_in(Store& store, const Config& cfg, const std::string& command);
