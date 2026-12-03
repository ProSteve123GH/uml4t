#pragma once

#include "util.hpp"

#include <cstddef>
#include <string>

// Native SHA-256 so asset verification does not depend on `sha256sum`.
std::string sha256_bytes(const void* data, size_t len);
std::string sha256_file(const fs::path& path);
