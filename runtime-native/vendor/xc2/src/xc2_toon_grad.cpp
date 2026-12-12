// SPDX-License-Identifier: GPL-3.0-or-later
// The four official XC2 toon gradient LUTs, read from the player's own copy of the game.
//
// The tables are xbc1 records inside the bf2 archive: bf2.arh is the arh1 index (XOR-obfuscated radix trie + string
// table giving the full paths, then 24-byte entries with offset/size), bf2.ard holds the records. A record is a
// 0x30-byte xbc1 header followed by a zlib stream (xbc1 version 1, the only version XC2 uses). The inflated payload is
// a Mibl texture: image data first, then a 40-byte footer (magic LBIM) saying 512x256 RGBA8 with mip levels. The image
// data is the console's block-linear layout (gob_blocks_y = 16 for 256 rows, Maxwell GOB byte order) and is untiled
// here with the same tegra tiling library the NVN texture copies use.
//
// Nothing derived from the game is shipped: this runs on the player's machine at start-up and the pixels only ever go
// to a GPU buffer. A missing archive (or a dump of another game version) leaves the feature off with one log line.
#include "xc2_toon_grad.h"

#include <algorithm>
#include <cstring>
#include <fstream>
#include <mutex>
#include <string>
#include <unordered_map>
#include <vector>

#include "nxrt/extras.h"
#include "nxrt/log.h"
#include "nxrt/services.h"
#include "tegra_tiling.h"

// The inflate implementation is already compiled into this DLL by xc2_nav_mesh.cpp (same miniz sources and the same
// feature defines). Include only the declarations here so miniz is not compiled a second time: a duplicate copy would
// define the same external symbols twice in one link unit.
#define MINIZ_NO_STDIO
#define MINIZ_NO_ARCHIVE_APIS
#define MINIZ_NO_ARCHIVE_WRITING_APIS
#define MINIZ_NO_ZLIB_COMPATIBLE_NAMES
#define MINIZ_NO_DEFLATE_APIS
#include "../../third_party/miniz/miniz.h"

namespace xc2::toon_grad {
namespace {

constexpr const char* kTag = "xc2.toon_grad";

constexpr uint32_t kArhMagic = 0x31687261u;   // "arh1" (little-endian)
constexpr uint32_t kArhTrieXor = 0x0C0CACACu;
constexpr uint32_t kGradWidth = 512;
constexpr uint32_t kGradHeight = 256;         // the shader samples a fixed 512x256 table; anything else is refused
constexpr uint32_t kXbc1VersionZlib = 1;
constexpr uint32_t kMiblFormatRgba8 = 37;
constexpr size_t kMiblFooterSize = 40;
constexpr size_t kArhEntrySize = 24;

uint32_t rd32(const uint8_t* p) {
    uint32_t v = 0;
    std::memcpy(&v, p, 4);
    return v;
}
int32_t rdi32(const uint8_t* p) {
    int32_t v = 0;
    std::memcpy(&v, p, 4);
    return v;
}
uint64_t rd64(const uint8_t* p) {
    uint64_t v = 0;
    std::memcpy(&v, p, 8);
    return v;
}

// XOR-decrypt an arh1 table in place: the first byte is XORed with the low byte of the key, the second with the next,
// and so on in groups of four (an unused key byte leaves its column alone).
void xor4(uint8_t* data, size_t size, uint32_t key) {
    const uint8_t pad[4] = {static_cast<uint8_t>(key), static_cast<uint8_t>(key >> 8),
                            static_cast<uint8_t>(key >> 16), static_cast<uint8_t>(key >> 24)};
    for (size_t i = 0; i < size; ++i) {
        if (pad[i & 3u]) data[i] ^= pad[i & 3u];
    }
}

bool read_whole(const std::string& path, std::vector<uint8_t>& out, std::string* err) {
    std::ifstream f(path, std::ios::binary | std::ios::ate);
    if (!f) {
        *err = "cannot open " + path;
        return false;
    }
    const std::streamoff n = f.tellg();
    if (n <= 0) {
        *err = "empty file " + path;
        return false;
    }
    out.resize(static_cast<size_t>(n));
    f.seekg(0, std::ios::beg);
    f.read(reinterpret_cast<char*>(out.data()), n);
    if (!f) {
        *err = "short read " + path;
        return false;
    }
    return true;
}

// Decode the arh1 radix-trie path table: {entry index -> full logical path}. Port of tools/mods/arh_index.py.
std::unordered_map<uint32_t, std::string> decode_arh_paths(const std::vector<uint8_t>& arh) {
    std::unordered_map<uint32_t, std::string> out;
    if (arh.size() < 0x28 || rd32(arh.data()) != kArhMagic) return out;
    const uint32_t str_off = rd32(arh.data() + 0x0C), str_sz = rd32(arh.data() + 0x10);
    const uint32_t trie_off = rd32(arh.data() + 0x14), trie_sz = rd32(arh.data() + 0x18);
    const uint32_t ent_off = rd32(arh.data() + 0x1C), ent_cnt = rd32(arh.data() + 0x20);
    const uint32_t key = rd32(arh.data() + 0x24);
    if (str_off < 0x28 || str_sz < 4 || trie_off < 0x28 || trie_sz < 8 ||
        static_cast<uint64_t>(str_off) + str_sz > arh.size() ||
        static_cast<uint64_t>(trie_off) + trie_sz > arh.size() ||
        static_cast<uint64_t>(ent_off) + static_cast<uint64_t>(ent_cnt) * kArhEntrySize > arh.size()) {
        return out;
    }

    std::vector<uint8_t> str(arh.begin() + str_off, arh.begin() + str_off + str_sz);
    std::vector<uint8_t> trie_bytes(arh.begin() + trie_off, arh.begin() + trie_off + trie_sz);
    xor4(str.data(), str.size(), key ^ kArhTrieXor ^ 0xFFFFFFFFu);
    xor4(trie_bytes.data(), trie_bytes.size(), key ^ kArhTrieXor);

    const size_t nodes = trie_bytes.size() / 8;
    std::vector<int32_t> ta(nodes), tb(nodes);
    for (size_t i = 0; i < nodes; ++i) {
        ta[i] = rdi32(trie_bytes.data() + i * 8);
        tb[i] = rdi32(trie_bytes.data() + i * 8 + 4);
    }

    for (size_t node = 1; node < nodes; ++node) {
        const int32_t a = ta[node], b = tb[node];
        if (b >= 0) continue;
        const int64_t par = -static_cast<int64_t>(b) - 1;
        if (par < 0 || par >= static_cast<int64_t>(nodes)) continue;
        const int32_t pa = ta[static_cast<size_t>(par)];
        if (pa >= 0) continue;
        const int64_t edge = (-static_cast<int64_t>(pa) - 1) ^ static_cast<int64_t>(node);
        if (edge < 0 || edge > 255) continue;

        std::string tail;
        uint32_t idx = 0;
        if (a > 0) {
            size_t p = static_cast<size_t>(a) + 1;
            size_t nul = p;
            while (nul < str.size() && str[nul] != 0) ++nul;
            if (nul < str.size() && nul + 5 <= str.size()) {
                tail.assign(reinterpret_cast<const char*>(str.data()) + p, nul - p);
                idx = rd32(str.data() + nul + 1);
            } else {
                continue;
            }
        } else if (edge == 0 && a < 0) {
            idx = static_cast<uint32_t>(-static_cast<int64_t>(a) - 1);
        } else {
            continue;
        }
        if (idx >= ent_cnt) continue;

        std::string prefix;
        int64_t cur = static_cast<int64_t>(node);
        bool ok = true;
        int steps = 0;
        while (cur > 0) {
            if (++steps > 1024) { ok = false; break; }
            const int32_t cb = tb[static_cast<size_t>(cur)];
            if (cb >= 0) { ok = false; break; }
            const int64_t p = -static_cast<int64_t>(cb) - 1;
            if (p < 0 || p >= static_cast<int64_t>(nodes)) { ok = false; break; }
            const int32_t pa2 = ta[static_cast<size_t>(p)];
            if (pa2 >= 0) { ok = false; break; }
            const int64_t ch = (-static_cast<int64_t>(pa2) - 1) ^ cur;
            if (ch < 0 || ch > 255) { ok = false; break; }
            if (ch != 0) prefix.push_back(static_cast<char>(ch));
            cur = p;
        }
        if (!ok) continue;
        std::reverse(prefix.begin(), prefix.end());
        out.emplace(idx, prefix + tail);
    }
    return out;
}

struct ArhEntry {
    uint64_t offset = 0;
    uint32_t comp = 0;
    uint32_t unc = 0;
};

// The entry table is parallel to the path table, so a path maps to one 24-byte entry (offset, comp, unc, flags, serial).
bool find_entry(const std::vector<uint8_t>& arh, const std::unordered_map<uint32_t, std::string>& paths,
                const char* suffix, ArhEntry* out) {
    const size_t suffix_len = std::strlen(suffix);
    const uint32_t ent_off = rd32(arh.data() + 0x1C);
    for (const auto& kv : paths) {
        const std::string& p = kv.second;
        if (p.size() < suffix_len || p.compare(p.size() - suffix_len, suffix_len, suffix) != 0) continue;
        const uint8_t* e = arh.data() + ent_off + static_cast<size_t>(kv.first) * kArhEntrySize;
        out->offset = rd64(e);
        out->comp = rd32(e + 8);
        out->unc = rd32(e + 12);
        return out->comp > 0 && out->unc > 0 && out->offset > 0;
    }
    return false;
}

// One xbc1 record: seek to it, validate the header, inflate the zlib stream (version 1) into the witex bytes.
bool extract_record(const std::string& ard_path, const ArhEntry& e, std::vector<uint8_t>& out, std::string* err) {
    std::ifstream f(ard_path, std::ios::binary);
    if (!f) {
        *err = "cannot open " + ard_path;
        return false;
    }
    f.seekg(static_cast<std::streamoff>(e.offset), std::ios::beg);
    uint8_t hdr[0x30];
    f.read(reinterpret_cast<char*>(hdr), sizeof hdr);
    if (!f) {
        *err = "short read at archive offset " + std::to_string(e.offset);
        return false;
    }
    if (std::memcmp(hdr, "xbc1", 4) != 0) {
        *err = "no xbc1 magic at archive offset " + std::to_string(e.offset);
        return false;
    }
    const uint32_t version = rd32(hdr + 4);
    const uint32_t unc = rd32(hdr + 8);
    const uint32_t comp = rd32(hdr + 12);
    if (version != kXbc1VersionZlib) {
        *err = "unsupported xbc1 version " + std::to_string(version) + " (only 1 = zlib in this archive)";
        return false;
    }
    if (unc != e.unc || comp != e.comp) {
        *err = "archive index and record header disagree (comp " + std::to_string(comp) + "/" +
               std::to_string(e.comp) + ", unc " + std::to_string(unc) + "/" + std::to_string(e.unc) + ")";
        return false;
    }

    std::vector<uint8_t> packed(comp);
    f.read(reinterpret_cast<char*>(packed.data()), static_cast<std::streamsize>(comp));
    if (!f) {
        *err = "short compressed read at archive offset " + std::to_string(e.offset);
        return false;
    }
    out.resize(unc);
    mz_ulong dst_len = unc;
    const int rc = mz_uncompress(out.data(), &dst_len, packed.data(), comp);
    if (rc != MZ_OK || dst_len != unc) {
        *err = "zlib inflate failed (rc " + std::to_string(rc) + ", got " + std::to_string(dst_len) + "/" +
               std::to_string(unc) + " bytes)";
        return false;
    }
    return true;
}

// The 40-byte footer at the end of a Mibl texture: image size, page size, width, height, depth, view dimension,
// format, mip count, version, magic "LBIM".
bool parse_witex(const std::vector<uint8_t>& witex, uint32_t* width, uint32_t* height, uint32_t* mips) {
    if (witex.size() < kMiblFooterSize) return false;
    const uint8_t* f = witex.data() + witex.size() - kMiblFooterSize;
    if (std::memcmp(f + 36, "LBIM", 4) != 0) return false;
    *width = rd32(f + 8);
    *height = rd32(f + 12);
    const uint32_t depth = rd32(f + 16);
    const uint32_t view = rd32(f + 20);
    const uint32_t format = rd32(f + 24);
    *mips = rd32(f + 28);
    return depth == 1 && view == 1 && format == kMiblFormatRgba8 && *mips >= 1 && *width > 0 && *height > 0;
}

// mip 0 of the image data is block-linear (Swizzle). The tiling library works out the level size and GOB order; the
// XC2 archive uses the original Maxwell byte order (gob_switch2 = false).
bool untile_mip0(const std::vector<uint8_t>& witex, uint32_t width, uint32_t height, std::vector<uint8_t>& out,
                 std::string* err) {
    tegra::TextureDesc d;
    d.width = width;
    d.height = height;
    d.depth = 1;
    d.levels = 1;
    d.layers = 1;
    d.block_w = 1;
    d.block_h = 1;
    d.bytes_per_block = 4;
    d.gob_blocks_y = tegra::default_gob_blocks_y(height);
    d.linear_stride_align = 1;
    d.gob_switch2 = false;
    const tegra::Layout layout = tegra::compute_layout(d);
    if (!layout.valid || layout.levels.empty()) {
        *err = "tiling layout rejected " + std::to_string(width) + "x" + std::to_string(height);
        return false;
    }
    if (layout.levels[0].tiled_size > witex.size()) {
        *err = "texture data truncated (need " + std::to_string(layout.levels[0].tiled_size) + " bytes, have " +
               std::to_string(witex.size()) + ")";
        return false;
    }
    out.resize(static_cast<size_t>(layout.linear_size));
    tegra::untile(d, layout, witex.data(), out.data());
    return true;
}

uint64_t fnv1a64(const std::vector<uint8_t>& data) {
    uint64_t h = 14695981039346656037ull;
    for (const uint8_t b : data) {
        h ^= b;
        h *= 1099511628211ull;
    }
    return h;
}

bool load_all(nxrt::extras::ToonGradTables* tables, std::string* err) {
    const std::string romfs = nxrt::services::romfs_dir();
    if (romfs.empty()) {
        *err = "romfs folder is not configured";
        return false;
    }
    std::vector<uint8_t> arh;
    if (!read_whole(romfs + "/bf2.arh", arh, err)) return false;
    const auto paths = decode_arh_paths(arh);
    if (paths.empty()) {
        *err = "bf2.arh has no decodable path table";
        return false;
    }
    const std::string ard = romfs + "/bf2.ard";
    if (!std::ifstream(ard, std::ios::binary)) {
        *err = "cannot open " + ard;
        return false;
    }

    struct Wanted {
        const char* suffix;
        std::vector<uint8_t>* dst;
        const char* name;
    };
    std::vector<uint8_t> day, night, dlc_day, dlc_night;
    const Wanted wanted[4] = {
        {"monolib/shader/toon_grad.witex", &day, "toon_grad"},
        {"monolib/shader/toon_grad_night.witex", &night, "toon_grad_night"},
        {"monolib/shader/toon_dlc_grad.witex", &dlc_day, "toon_dlc_grad"},
        {"monolib/shader/toon_dlc_grad_night.witex", &dlc_night, "toon_dlc_grad_night"},
    };
    uint32_t width = 0, height = 0;
    for (const Wanted& w : wanted) {
        ArhEntry entry;
        if (!find_entry(arh, paths, w.suffix, &entry)) {
            *err = std::string("archive has no ") + w.suffix;
            return false;
        }
        std::vector<uint8_t> witex, pixels;
        uint32_t tw = 0, th = 0, mips = 0;
        if (!extract_record(ard, entry, witex, err)) {
            *err = std::string(w.name) + ": " + *err;
            return false;
        }
        if (!parse_witex(witex, &tw, &th, &mips)) {
            *err = std::string(w.name) + ": not a 512x256 RGBA8 Mibl texture with mipmaps";
            return false;
        }
        if (tw != kGradWidth || th != kGradHeight) {
            *err = std::string(w.name) + ": unexpected size " + std::to_string(tw) + "x" + std::to_string(th);
            return false;
        }
        if (!untile_mip0(witex, tw, th, pixels, err)) {
            *err = std::string(w.name) + ": " + *err;
            return false;
        }
        if (width == 0) {
            width = tw;
            height = th;
        } else if (tw != width || th != height) {
            *err = std::string(w.name) + ": mixed texture sizes";
            return false;
        }
        NXLOG_I(kTag, "%s: %ux%u %u mips, inflated %zu B, mip0 %zu B fnv=%016llx",
                w.name, tw, th, mips, witex.size(), pixels.size(),
                static_cast<unsigned long long>(fnv1a64(pixels)));
        w.dst->swap(pixels);
    }
    tables->width = width;
    tables->height = height;
    tables->day.swap(day);
    tables->night.swap(night);
    tables->dlc_day.swap(dlc_day);
    tables->dlc_night.swap(dlc_night);
    return true;
}

}  // namespace

void ensure_loaded() {
    static std::once_flag once;
    std::call_once(once, [] {
        nxrt::extras::ToonGradTables tables;
        std::string err;
        if (!load_all(&tables, &err)) {
            NXLOG_I(kTag, "toon gradient LUTs unavailable: %s (the composite keeps the analytic character shading)",
                    err.c_str());
            return;
        }
        nxrt::extras::pbr_set_toon_grad_tables(tables);
        NXLOG_I(kTag, "official toon gradient tables handed to the PBR composite (%ux%u, 4 tables)", tables.width,
                tables.height);
    });
}

}  // namespace xc2::toon_grad
