#pragma once

#include "store.hpp"

struct RuntimePaths {
    fs::path dir;
    fs::path sock;
    fs::path logfile;
    fs::path pidfile;
    fs::path guestpid;
    fs::path modefile;
};

RuntimePaths runtime_paths(const Store& store, const std::string& name);
bool runtime_active(const Store& store, const std::string& name,
                    pid_t* supervisor = nullptr, pid_t* guest = nullptr);

int run_foreground(Store& store, const Config& cfg);
int start_detached(Store& store, const Config& cfg);
void stop_instance(Store& store, const Config& cfg, bool quiet = false);
int attach_console(Store& store, const Config& cfg);
int exec_in(Store& store, const Config& cfg, const std::string& command);
