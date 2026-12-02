#pragma once

#include <string>
#include <vector>

namespace cli {

// Global presentation switches parsed before command dispatch.
extern bool json;
extern bool quiet;
extern bool verbose;
extern bool dry_run;

struct Command {
    std::string canonical;
    std::string group;
    std::string aliases;  // space-separated
    std::string summary;
};

const std::vector<Command>& commands();

// Rewrites `a` so a[1] is a canonical command. Handles grouped forms like
// `uml4t instance start <name>` and top-level aliases.
// On failure, returns false and fills `err`.
bool normalize(std::vector<std::string>& a, std::string& err);

// Resolve an alias or canonical name to its canonical command.
std::string resolve(const std::string& token);

// Closest command name for suggestions.
std::string suggest(const std::string& token);

// Compact top-level help and detailed per-command help.
void print_usage();
void print_help(const std::string& canonical);

// Shell completion script for bash, zsh or fish.
std::string completion(const std::string& shell);

// Compact error output (stderr).
void print_error(const std::string& msg, int code = 1);

}  // namespace cli
