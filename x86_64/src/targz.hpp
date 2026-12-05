#pragma once

#include "util.hpp"

#include <cstdint>
#include <string>
#include <vector>

struct TarEntry {
    std::string name;
    std::string link;
    uint32_t mode = 0644;
    char type = '0';
    uint64_t size = 0;
    size_t offset = 0;  // byte offset of payload in the decompressed stream
};

// Native gzip (DEFLATE) decompression. Returns the uncompressed byte stream.
std::vector<uint8_t> gunzip(const fs::path& path, std::string* err);

// Read tar entries from a .tar.gz without invoking `tar`.
bool targz_entries(const fs::path& path, std::vector<TarEntry>& out, std::string* err);

// Extract regular files, directories and symlinks into dest. Hardlinks are
// replaced with symlinks (Android blocks hardlinks). Unsafe paths are rejected.
bool targz_extract(const fs::path& path, const fs::path& dest, std::string* err);
