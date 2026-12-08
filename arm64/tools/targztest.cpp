// Standalone test for targz.cpp / sha256.cpp.
#include "../src/targz.hpp"
#include "../src/sha256.hpp"
#include <cstdio>
#include <string>

int main(int argc, char** argv) {
    if (argc < 2) { std::printf("usage: targztest <archive> [--extract dest]\n"); return 2; }
    fs::path p = argv[1];
    std::string sha = sha256_file(p);
    std::printf("sha256: %s\n", sha.c_str());
    std::string gunzip_err;
    std::vector<uint8_t> raw = gunzip(p, &gunzip_err);
    std::printf("gunzip: size=%zu err=%s\n", raw.size(), gunzip_err.c_str());
    std::vector<TarEntry> entries;
    std::string err;
    if (!targz_entries(p, entries, &err)) {
        std::printf("targz_entries error: %s\n", err.c_str());
        return 1;
    }
    std::printf("entries: %zu\n", entries.size());
    size_t shown = 0;
    for (const auto& e : entries) {
        if (shown < 8)
            std::printf("  %s type=%c mode=%o size=%llu offset=%zu\n",
                        e.name.c_str(), e.type, e.mode,
                        static_cast<unsigned long long>(e.size), e.offset);
        ++shown;
    }
    if (argc >= 4 && std::string(argv[2]) == "--extract") {
        if (!targz_extract(p, argv[3], &err)) {
            std::printf("targz_extract error: %s\n", err.c_str());
            return 1;
        }
        std::printf("extract ok\n");
    }
    return 0;
}
