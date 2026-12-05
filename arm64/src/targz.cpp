#include "targz.hpp"

#include <cstdlib>
#include <fstream>
#include <iterator>

extern "C" {
void* tinfl_decompress_mem_to_heap(const void* pSrc_buf, size_t src_buf_len,
                                   size_t* pOut_len, int flags);
}

// ---------------------------------------------------------------------------
// gzip header parsing + tinfl (public-domain miniz) inflate
// ---------------------------------------------------------------------------
std::vector<uint8_t> gunzip(const fs::path& path, std::string* err) {
    std::ifstream in(path, std::ios::binary);
    if (!in) { if (err) *err = "cannot open " + path.string(); return {}; }
    std::vector<uint8_t> data((std::istreambuf_iterator<char>(in)), std::istreambuf_iterator<char>());
    if (data.size() < 18 || data[0] != 0x1f || data[1] != 0x8b || data[2] != 8) {
        if (err) *err = "not a gzip file: " + path.string();
        return {};
    }
    size_t pos = 10;
    uint8_t flg = data[3];
    if (flg & 4) {  // FEXTRA
        if (pos + 2 > data.size()) { if (err) *err = "truncated gzip header"; return {}; }
        size_t xlen = data[pos] | (size_t(data[pos + 1]) << 8);
        pos += 2 + xlen;
    }
    auto skip_z = [&]() {
        while (pos < data.size() && data[pos]) ++pos;
        ++pos;
    };
    if (flg & 8) skip_z();   // FNAME
    if (flg & 16) skip_z();  // FCOMMENT
    if (flg & 2) pos += 2;   // FHCRC
    if (pos > data.size()) { if (err) *err = "truncated gzip header"; return {}; }

    size_t out_len = 0;
    void* heap = tinfl_decompress_mem_to_heap(data.data() + pos, data.size() - pos,
                                              &out_len, 0 /* raw deflate */);
    if (!heap) { if (err) *err = "deflate decompression failed"; return {}; }
    std::vector<uint8_t> out(static_cast<uint8_t*>(heap),
                             static_cast<uint8_t*>(heap) + out_len);
    std::free(heap);

    // Single-member gzip: trailer is CRC32 (4) + ISIZE (4, little-endian).
    if (data.size() >= 8 && out.size() <= UINT32_MAX) {
        size_t t = data.size() - 8;
        uint32_t want = uint32_t(data[t]) | (uint32_t(data[t + 1]) << 8) |
                        (uint32_t(data[t + 2]) << 16) | (uint32_t(data[t + 3]) << 24);
        uint32_t stored_size = uint32_t(data[t + 4]) | (uint32_t(data[t + 5]) << 8) |
                               (uint32_t(data[t + 6]) << 16) | (uint32_t(data[t + 7]) << 24);
        if (stored_size != uint32_t(out.size())) {
            if (err) *err = "gzip size mismatch";
            return {};
        }
        uint32_t crc = 0xffffffff;
        for (uint8_t b : out) {
            crc ^= b;
            for (int i = 0; i < 8; ++i) crc = (crc >> 1) ^ (0xedb88320u & -(crc & 1u));
        }
        crc ^= 0xffffffff;
        if (crc != want) { if (err) *err = "gzip CRC32 mismatch"; return {}; }
    }
    return out;
}

// ---------------------------------------------------------------------------
// tar header parsing
// ---------------------------------------------------------------------------
static uint64_t octal(const char* p, size_t n) {
    uint64_t v = 0;
    for (size_t i = 0; i < n; ++i) {
        if (p[i] < '0' || p[i] > '7') {
            if (p[i] == ' ' || p[i] == '\0') continue;
            break;
        }
        v = v * 8 + uint64_t(p[i] - '0');
    }
    return v;
}

static std::string field(const char* p, size_t n) {
    size_t len = 0;
    while (len < n && p[len]) ++len;
    return std::string(p, len);
}

static std::string safe_name(std::string name) {
    while (!name.empty() && name.front() == '/') name.erase(name.begin());
    std::string out;
    size_t i = 0;
    while (i < name.size()) {
        while (i < name.size() && name[i] == '/') ++i;
        size_t start = i;
        while (i < name.size() && name[i] != '/') ++i;
        std::string part = name.substr(start, i - start);
        if (part.empty() || part == "." || part == "..") continue;
        if (!out.empty()) out += "/";
        out += part;
    }
    return out;
}

static bool load_entries(const std::vector<uint8_t>& raw, std::vector<TarEntry>& out, std::string* err) {
    size_t pos = 0;
    std::string next_name, next_link;
    while (pos + 512 <= raw.size()) {
        const uint8_t* h = raw.data() + pos;
        if (field(reinterpret_cast<const char*>(h + 257), 5) != "ustar" &&
            field(reinterpret_cast<const char*>(h + 257), 5).rfind("ustar", 0) != 0)
            break;
        uint64_t stored = octal(reinterpret_cast<const char*>(h + 148), 8);
        uint64_t sum = 0;
        for (int i = 0; i < 512; ++i) sum += (i >= 148 && i < 156) ? 32 : h[i];
        if (stored != sum) { if (err) *err = "tar header checksum mismatch"; return false; }
        uint64_t size = octal(reinterpret_cast<const char*>(h + 124), 12);
        pos += 512;
        size_t data_len = static_cast<size_t>(size);
        if (pos + data_len > raw.size()) { if (err) *err = "truncated tar entry"; return false; }
        std::string name = field(reinterpret_cast<const char*>(h), 100);
        std::string prefix = field(reinterpret_cast<const char*>(h + 345), 155);
        if (!prefix.empty()) name = prefix + "/" + name;
        TarEntry e;
        e.name = next_name.empty() ? name : next_name;
        e.link = next_link.empty() ? field(reinterpret_cast<const char*>(h + 157), 100) : next_link;
        e.mode = static_cast<uint32_t>(octal(reinterpret_cast<const char*>(h + 100), 8));
        e.type = char(h[156]);
        e.size = size;
        e.offset = pos;
        next_name.clear();
        next_link.clear();
        if (e.type == 'L' || e.type == 'K') {
            std::string value(reinterpret_cast<const char*>(raw.data() + pos));
            if (!value.empty() && value.back() == '\n') value.pop_back();
            while (!value.empty() && value.back() == '\0') value.pop_back();
            if (e.type == 'L') next_name = value; else next_link = value;
        } else if (e.type != 'x' && e.type != 'g') {
            out.push_back(e);
        }
        pos += data_len;
        pos = (pos + 511) & ~size_t(511);
    }
    return true;
}

bool targz_entries(const fs::path& path, std::vector<TarEntry>& out, std::string* err) {
    std::vector<uint8_t> raw = gunzip(path, err);
    if (raw.empty() && err && !err->empty()) return false;
    return load_entries(raw, out, err);
}

bool targz_extract(const fs::path& path, const fs::path& dest, std::string* err) {
    std::vector<uint8_t> raw = gunzip(path, err);
    if (raw.empty() && err && !err->empty()) return false;
    std::vector<TarEntry> entries;
    if (!load_entries(raw, entries, err)) return false;
    for (const auto& e : entries) {
        std::string name = safe_name(e.name);
        if (name.empty()) continue;
        fs::path target = dest / name;
        std::error_code ec;
        if (e.type == '5') {
            ensure_dir(target);
            fs::permissions(target, static_cast<fs::perms>(e.mode & 07777), ec);
            continue;
        }
        ensure_dir(target.parent_path());
        if (e.type == '2') {
            fs::remove(target, ec);
            fs::create_symlink(safe_name(e.link), target, ec);
            if (ec && err) *err = "cannot create symlink " + name + ": " + ec.message();
            continue;
        }
        if (e.type == '1') {
            fs::path src = dest / safe_name(e.link);
            fs::remove(target, ec);
            fs::create_hard_link(src, target, ec);
            if (ec) {
                ec.clear();
                fs::create_symlink(safe_name(e.link), target, ec);
            }
            continue;
        }
        if (e.type != '0' && e.type != '\0') continue;
        std::ofstream f(target, std::ios::binary | std::ios::trunc);
        if (!f) { if (err) *err = "cannot write " + target.string(); return false; }
        f.write(reinterpret_cast<const char*>(raw.data() + e.offset), std::streamsize(e.size));
        f.close();
        fs::permissions(target, static_cast<fs::perms>(e.mode & 07777), ec);
    }
    return true;
}
