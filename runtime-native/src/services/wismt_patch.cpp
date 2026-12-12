// SPDX-License-Identifier: GPL-3.0-or-later
#include "wismt_patch.h"

#include <algorithm>
#include <array>
#include <cstring>
#include <set>
#include <string>

namespace nxrt::svc {
namespace {

constexpr uint32_t kDrsmVersion = 10001u;
constexpr uint32_t kStreamHeaderVersion = 0x1001u;
constexpr uint32_t kMaxStream0Uncomp = 64u * 1024u * 1024u;  // 64 MiB sanity bound
constexpr size_t kXbc1HeaderSize = 0x30;

inline uint16_t rd16(const uint8_t* p) {
    return static_cast<uint16_t>(p[0]) | (static_cast<uint16_t>(p[1]) << 8);
}

inline uint32_t rd32(const uint8_t* p) {
    return static_cast<uint32_t>(p[0]) | (static_cast<uint32_t>(p[1]) << 8) |
           (static_cast<uint32_t>(p[2]) << 16) | (static_cast<uint32_t>(p[3]) << 24);
}

inline uint64_t rd64(const uint8_t* p) {
    return static_cast<uint64_t>(rd32(p)) | (static_cast<uint64_t>(rd32(p + 4)) << 32);
}

inline void wr32(uint8_t* p, uint32_t v) {
    p[0] = static_cast<uint8_t>(v & 0xFFu);
    p[1] = static_cast<uint8_t>((v >> 8) & 0xFFu);
    p[2] = static_cast<uint8_t>((v >> 16) & 0xFFu);
    p[3] = static_cast<uint8_t>((v >> 24) & 0xFFu);
}

inline void wr64(uint8_t* p, uint64_t v) {
    for (int i = 0; i < 8; ++i) p[i] = static_cast<uint8_t>((v >> (8 * i)) & 0xFFu);
}

inline uint32_t adler32_bytes(const uint8_t* data, size_t len) {
    constexpr uint32_t kMod = 65521u;
    uint32_t a = 1u, b = 0u;
    size_t i = 0;
    while (i < len) {
        const size_t chunk = std::min<size_t>(len - i, 5552u);
        for (size_t j = 0; j < chunk; ++j) {
            a += data[i + j];
            b += a;
        }
        a %= kMod;
        b %= kMod;
        i += chunk;
    }
    return (b << 16) | a;
}

// ---- RFC-1951 DEFLATE bit reader & canonical Huffman decoder --------------------------------------------------------

struct BitReader {
    const uint8_t* data = nullptr;
    size_t size = 0;
    size_t pos = 0;
    uint32_t buf = 0;
    int bits = 0;

    bool read_bits(int n, uint32_t& out) {
        while (bits < n) {
            if (pos >= size) return false;
            buf |= static_cast<uint32_t>(data[pos++]) << bits;
            bits += 8;
        }
        out = buf & ((1u << n) - 1u);
        buf >>= n;
        bits -= n;
        return true;
    }

    void align_byte() {
        const int drop = bits & 7;
        buf >>= drop;
        bits -= drop;
    }

    bool read_aligned_u16(uint16_t& out) {
        uint32_t v = 0;
        if (!read_bits(16, v)) return false;
        out = static_cast<uint16_t>(v);
        return true;
    }

    bool copy_aligned_bytes(size_t n, std::vector<uint8_t>& dst) {
        // Drain any whole bytes already buffered in `buf`.
        while (n > 0 && bits >= 8) {
            dst.push_back(static_cast<uint8_t>(buf & 0xFFu));
            buf >>= 8;
            bits -= 8;
            --n;
        }
        if (n > size - pos) return false;
        dst.insert(dst.end(), data + pos, data + pos + n);
        pos += n;
        return true;
    }
};

struct HuffTable {
    static constexpr int kMaxBits = 15;
    std::array<uint16_t, kMaxBits + 1> count{};
    std::array<uint16_t, 288> sym{};

    bool build(const uint8_t* lens, int num_syms) {
        count.fill(0);
        for (int i = 0; i < num_syms; ++i) {
            if (lens[i] > kMaxBits) return false;
            count[lens[i]]++;
        }
        if (count[0] == num_syms) return true;  // empty table (e.g., unused distance alphabet)

        // Check Kraft inequality (reject oversubscribed trees).
        int left = 1;
        for (int len = 1; len <= kMaxBits; ++len) {
            left <<= 1;
            left -= count[len];
            if (left < 0) return false;
        }

        std::array<uint16_t, kMaxBits + 1> offs{};
        for (int len = 1; len < kMaxBits; ++len) {
            offs[len + 1] = static_cast<uint16_t>(offs[len] + count[len]);
        }
        for (int i = 0; i < num_syms; ++i) {
            if (lens[i] != 0) {
                sym[offs[lens[i]]++] = static_cast<uint16_t>(i);
            }
        }
        return true;
    }

    bool decode(BitReader& br, uint16_t& out) const {
        int code = 0;
        int first = 0;
        int index = 0;
        for (int len = 1; len <= kMaxBits; ++len) {
            uint32_t bit = 0;
            if (!br.read_bits(1, bit)) return false;
            code = (code << 1) | static_cast<int>(bit);
            const int cnt = count[len];
            if (code - cnt < first) {
                out = sym[index + (code - first)];
                return true;
            }
            index += cnt;
            first = (first + cnt) << 1;
        }
        return false;
    }
};

bool build_fixed_tables(HuffTable& litlen, HuffTable& dist) {
    uint8_t ll[288];
    for (int i = 0; i <= 143; ++i) ll[i] = 8;
    for (int i = 144; i <= 255; ++i) ll[i] = 9;
    for (int i = 256; i <= 279; ++i) ll[i] = 7;
    for (int i = 280; i <= 287; ++i) ll[i] = 8;
    uint8_t dl[30];
    std::fill(std::begin(dl), std::end(dl), uint8_t{5});
    return litlen.build(ll, 288) && dist.build(dl, 30);
}

bool build_dynamic_tables(BitReader& br, HuffTable& litlen, HuffTable& dist) {
    uint32_t hlit_r = 0, hdist_r = 0, hclen_r = 0;
    if (!br.read_bits(5, hlit_r) || !br.read_bits(5, hdist_r) || !br.read_bits(4, hclen_r)) return false;
    const int hlit = static_cast<int>(hlit_r) + 257;
    const int hdist = static_cast<int>(hdist_r) + 1;
    const int hclen = static_cast<int>(hclen_r) + 4;
    if (hlit > 286 || hdist > 30) return false;

    static constexpr int kOrder[19] = {16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15};
    uint8_t cl_lens[19]{};
    for (int i = 0; i < hclen; ++i) {
        uint32_t v = 0;
        if (!br.read_bits(3, v)) return false;
        cl_lens[kOrder[i]] = static_cast<uint8_t>(v);
    }
    HuffTable cl_tab;
    if (!cl_tab.build(cl_lens, 19)) return false;

    uint8_t lens[286 + 30]{};
    int idx = 0;
    const int total = hlit + hdist;
    while (idx < total) {
        uint16_t sym = 0;
        if (!cl_tab.decode(br, sym)) return false;
        if (sym < 16) {
            lens[idx++] = static_cast<uint8_t>(sym);
        } else {
            uint8_t val = 0;
            uint32_t rep = 0;
            if (sym == 16) {
                if (idx == 0 || !br.read_bits(2, rep)) return false;
                val = lens[idx - 1];
                rep += 3;
            } else if (sym == 17) {
                if (!br.read_bits(3, rep)) return false;
                rep += 3;
            } else if (sym == 18) {
                if (!br.read_bits(7, rep)) return false;
                rep += 11;
            } else {
                return false;
            }
            if (idx + static_cast<int>(rep) > total) return false;
            while (rep-- > 0) lens[idx++] = val;
        }
    }
    return litlen.build(lens, hlit) && dist.build(lens + hlit, hdist);
}

bool decode_huffman_block(BitReader& br, const HuffTable& litlen, const HuffTable& dist,
                          size_t expected_out_len, std::vector<uint8_t>& out) {
    static constexpr uint16_t kLenBase[29] = {
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31,
        35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258
    };
    static constexpr uint8_t kLenExtra[29] = {
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2,
        3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0
    };
    static constexpr uint16_t kDistBase[30] = {
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193,
        257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577
    };
    static constexpr uint8_t kDistExtra[30] = {
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6,
        7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13
    };

    for (;;) {
        uint16_t sym = 0;
        if (!litlen.decode(br, sym)) return false;
        if (sym < 256) {
            if (out.size() >= expected_out_len) return false;
            out.push_back(static_cast<uint8_t>(sym));
        } else if (sym == 256) {
            return true;
        } else {
            const int li = static_cast<int>(sym) - 257;
            if (li < 0 || li >= 29) return false;
            uint32_t extra = 0;
            if (kLenExtra[li] > 0 && !br.read_bits(kLenExtra[li], extra)) return false;
            const size_t match_len = static_cast<size_t>(kLenBase[li]) + extra;

            uint16_t dsym = 0;
            if (!dist.decode(br, dsym) || dsym >= 30) return false;
            uint32_t dextra = 0;
            if (kDistExtra[dsym] > 0 && !br.read_bits(kDistExtra[dsym], dextra)) return false;
            const size_t match_dist = static_cast<size_t>(kDistBase[dsym]) + dextra;

            if (match_dist == 0 || match_dist > out.size() || match_len > expected_out_len - out.size()) {
                return false;
            }
            size_t src_idx = out.size() - match_dist;
            for (size_t i = 0; i < match_len; ++i) {
                out.push_back(out[src_idx + i]);
            }
        }
    }
}

// ---- xbc1 inflate & stored-zlib re-wrap helpers ---------------------------------------------------------------------

bool inflate_xbc1_stream0(const uint8_t* block, size_t block_len, uint32_t expected_uncomp,
                          std::vector<uint8_t>& out, std::array<uint8_t, 28>* out_name = nullptr) {
    if (block_len < kXbc1HeaderSize || std::memcmp(block, "xbc1", 4) != 0) return false;
    const uint32_t ver = rd32(block + 0x04);
    const uint32_t unc = rd32(block + 0x08);
    const uint32_t cmp = rd32(block + 0x0C);
    if (ver != 1u || unc != expected_uncomp || cmp == 0u) return false;
    if (kXbc1HeaderSize + static_cast<size_t>(cmp) > block_len) return false;
    if (out_name) std::memcpy(out_name->data(), block + 0x14, out_name->size());
    return inflate_zlib(block + kXbc1HeaderSize, cmp, unc, out);
}

// Wraps `raw` as an xbc1 header + RFC-1950 stored-zlib stream (level 0), padded with zeros to a 16-byte boundary.
std::vector<uint8_t> wrap_stored_xbc1_aligned16(const std::vector<uint8_t>& raw,
                                                const std::array<uint8_t, 28>& name_field) {
    const size_t blocks = raw.empty() ? 1u : ((raw.size() + 65534u) / 65535u);
    const size_t z_size = 2u + blocks * 5u + raw.size() + 4u;
    const size_t total = kXbc1HeaderSize + z_size;
    const size_t aligned = (total + 15u) & ~size_t{15u};

    std::vector<uint8_t> out(aligned, 0);
    std::memcpy(out.data(), "xbc1", 4);
    wr32(out.data() + 0x04, 1u);
    wr32(out.data() + 0x08, static_cast<uint32_t>(raw.size()));
    wr32(out.data() + 0x0C, static_cast<uint32_t>(z_size));
    wr32(out.data() + 0x10, 0u);  // hash = 0 (accepted by XC2 loader)
    std::memcpy(out.data() + 0x14, name_field.data(), name_field.size());

    size_t wp = kXbc1HeaderSize;
    out[wp++] = 0x78u;
    out[wp++] = 0x01u;

    size_t rp = 0;
    for (size_t bi = 0; bi < blocks; ++bi) {
        const uint16_t blen = static_cast<uint16_t>(std::min<size_t>(65535u, raw.size() - rp));
        const uint16_t nlen = static_cast<uint16_t>(~blen);
        out[wp++] = (bi + 1u == blocks) ? 0x01u : 0x00u;
        out[wp++] = static_cast<uint8_t>(blen & 0xFFu);
        out[wp++] = static_cast<uint8_t>(blen >> 8);
        out[wp++] = static_cast<uint8_t>(nlen & 0xFFu);
        out[wp++] = static_cast<uint8_t>(nlen >> 8);
        if (blen > 0) {
            std::memcpy(out.data() + wp, raw.data() + rp, blen);
            wp += blen;
            rp += blen;
        }
    }

    const uint32_t adler = adler32_bytes(raw.data(), raw.size());
    out[wp++] = static_cast<uint8_t>((adler >> 24) & 0xFFu);
    out[wp++] = static_cast<uint8_t>((adler >> 16) & 0xFFu);
    out[wp++] = static_cast<uint8_t>((adler >> 8) & 0xFFu);
    out[wp++] = static_cast<uint8_t>(adler & 0xFFu);
    return out;
}

bool parse_spch_slct_count(const uint8_t* data, size_t size, uint32_t& out_count) {
    if (size < 0x10 || std::memcmp(data, "HCPS", 4) != 0) return false;
    out_count = rd32(data + 0x0C);
    return out_count > 0u;
}

// The uniforms, vertex attributes, and samplers one shader program declares, read out of the program's own bytes:
// the game names them `gSomething` / `vSomething` / `U_Something` / `s<digits>` and stores the names as plain
// strings. Including vertex attributes (`vTex1`, etc.) and samplers (`s0`..`s15`) distinguishes shader variants
// that share identical uniforms (e.g. `Skin_TS` with `vTex1` vs without).
void collect_declared_names(const uint8_t* p, size_t size, std::set<std::string>& out) {
    auto is_ident = [](uint8_t c) {
        return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '_';
    };
    for (size_t i = 0; i < size;) {
        const bool prev_ident = (i > 0) && is_ident(p[i - 1]);
        const bool g_name = !prev_ident && p[i] == 'g' && i + 1 < size && p[i + 1] >= 'A' && p[i + 1] <= 'Z';
        const bool v_name = !prev_ident && p[i] == 'v' && i + 1 < size && p[i + 1] >= 'A' && p[i + 1] <= 'Z';
        const bool u_name = !prev_ident && p[i] == 'U' && i + 1 < size && p[i + 1] == '_';
        const bool s_name = !prev_ident && p[i] == 's' && i + 1 < size && p[i + 1] >= '0' && p[i + 1] <= '9';
        if (!g_name && !v_name && !u_name && !s_name) {
            ++i;
            continue;
        }
        size_t j = i;
        while (j < size && is_ident(p[j])) ++j;
        if (s_name) {
            bool all_digits = true;
            for (size_t k = i + 1; k < j; ++k) {
                if (p[k] < '0' || p[k] > '9') { all_digits = false; break; }
            }
            if (all_digits && j - i <= 3) out.insert(std::string(reinterpret_cast<const char*>(p + i), j - i));
        } else if (j - i >= 3) {
            out.insert(std::string(reinterpret_cast<const char*>(p + i), j - i));
        }
        i = j > i ? j : i + 1;
    }
}

// Fills names[i] with the declared uniform/sampler names of SPCH program i. The programs sit behind a top-level
// u64 offset table (at SPCH+0x08, offsets relative to SPCH+0x18), one SLCT record each; the first program whose
// range cannot be read ends the enumeration, leaving the rest empty (the callers then count nothing further).
void enumerate_spch_names(const uint8_t* spch, uint32_t sz, uint32_t cnt, std::vector<std::set<std::string>>& names) {
    names.assign(cnt, {});
    if (sz < 0x30u) return;
    const uint32_t tbl = rd32(spch + 0x08);
    const uint64_t base = rd32(spch + 0x18);
    // The program POOL ends at u32@+0x1C past the base (verified against the game's loader fields); beyond it
    // sit the shader-binary arena and the const region, whose bytes would otherwise be mistaken for uniform
    // names of the last program.
    uint64_t pool_end = base + rd32(spch + 0x1C);
    if (pool_end <= base || pool_end > sz) pool_end = sz;
    for (uint32_t i = 0; i < cnt; ++i) {
        const uint64_t p = static_cast<uint64_t>(tbl) + 8ull * i;
        if (p + 8 > sz) return;
        const uint64_t off = base + rd64(spch + p);
        const uint64_t nx = static_cast<uint64_t>(tbl) + 8ull * (i + 1);
        const uint64_t end = (i + 1 < cnt && nx + 8 <= sz) ? base + rd64(spch + nx) : pool_end;
        if (off >= end || end > sz) return;
        collect_declared_names(spch + off, static_cast<size_t>(end - off), names[i]);
    }
}

// Walks both SPCH shader tables (which already matched on slct_cnt) and counts, per shader index, the declared
// names that only one side has. `io.shader_cnt` must hold the count to walk; anything the walk cannot read
// leaves the census as far as it got, which the log reports as such.
void census_spch_iface(const uint8_t* mod_s0, const DrsmHeaderInfo& mi, const uint8_t* stock_s0,
                       const DrsmHeaderInfo& si, WismtIfaceCensus& io) {
    std::vector<std::set<std::string>> mn, sn;
    enumerate_spch_names(mod_s0 + mi.spch_off, mi.spch_sz, io.shader_cnt, mn);
    enumerate_spch_names(stock_s0 + si.spch_off, si.spch_sz, io.shader_cnt, sn);
    for (uint32_t i = 0; i < io.shader_cnt; ++i) {
        uint32_t here = 0;
        for (const std::string& n : mn[i]) {
            if (sn[i].count(n)) continue;
            ++here;
            ++io.mod_only;
            if (io.mod_only_names.size() < 96) {
                if (!io.mod_only_names.empty()) io.mod_only_names += ',';
                io.mod_only_names += n;
            }
        }
        for (const std::string& n : sn[i]) {
            if (!mn[i].count(n)) ++io.stock_only;
        }
        if (here && io.bad_index == 0) io.bad_index = i + 1;  // 1-based; 0 means every index lined up
    }
}

// Finds a strictly increasing map mod[j] -> stock[k] where every mod program's declared names are a subset of the
// mapped stock program's, so the mod is an order-preserving subsequence of the stock table (it dropped whole
// shaders). Every mod program must carry at least one name to match on; an unnamed one cannot be placed safely.
bool align_spch_subsequence(const std::vector<std::set<std::string>>& mn, const std::vector<std::set<std::string>>& sn,
                            std::vector<uint32_t>& map, uint32_t& at, std::string& why) {
    map.clear();
    map.reserve(mn.size());
    size_t start = 0;
    for (size_t j = 0; j < mn.size(); ++j) {
        if (mn[j].empty()) { at = static_cast<uint32_t>(j); why = "it declares no uniforms to match on"; return false; }
        bool found = false;
        for (size_t k = start; k < sn.size(); ++k) {
            if (std::includes(sn[k].begin(), sn[k].end(), mn[j].begin(), mn[j].end())) {
                map.push_back(static_cast<uint32_t>(k));
                start = k + 1;
                found = true;
                break;
            }
        }
        if (!found) { at = static_cast<uint32_t>(j); why = "no 3.0.1 program at or after it declares the same uniforms"; return false; }
    }
    return true;
}

// Fallback when a modder re-exported shaders in a different order than 3.0.1: match each mod program j to the
// stock program k whose declared names are the tightest superset of mn[j] (fewest extra names, preferring an
// unclaimed stock program so swapped shaders with identical signatures stay 1-to-1, then closest index). Refuses
// if any mod program has no superset in stock.
bool align_spch_best_match(const std::vector<std::set<std::string>>& mod_names,
                           const std::vector<std::set<std::string>>& stock_names,
                           std::vector<uint32_t>& slot_map, uint32_t& bad_slot, std::string& reason) {
    slot_map.clear();
    slot_map.reserve(mod_names.size());
    std::vector<bool> used(stock_names.size(), false);
    for (size_t mod_idx = 0; mod_idx < mod_names.size(); ++mod_idx) {
        if (mod_names[mod_idx].empty()) {
            bad_slot = static_cast<uint32_t>(mod_idx);
            reason = "it declares no uniforms to match on";
            return false;
        }
        size_t best_stock_idx = stock_names.size();
        size_t best_extra_count = ~size_t{0};
        bool best_used = true;
        size_t best_index_dist = ~size_t{0};
        auto better = [&](size_t extra_count, bool is_used, size_t index_dist) {
            if (extra_count != best_extra_count) return extra_count < best_extra_count;
            if (is_used != best_used) return !is_used;
            return index_dist < best_index_dist;
        };
        for (size_t stock_idx = 0; stock_idx < stock_names.size(); ++stock_idx) {
            if (!std::includes(stock_names[stock_idx].begin(), stock_names[stock_idx].end(),
                               mod_names[mod_idx].begin(), mod_names[mod_idx].end())) {
                continue;
            }
            const size_t extra_count = stock_names[stock_idx].size() - mod_names[mod_idx].size();
            const size_t index_dist = (stock_idx >= mod_idx) ? (stock_idx - mod_idx) : (mod_idx - stock_idx);
            if (better(extra_count, used[stock_idx], index_dist)) {
                best_stock_idx = stock_idx;
                best_extra_count = extra_count;
                best_used = used[stock_idx];
                best_index_dist = index_dist;
            }
        }
        if (best_stock_idx == stock_names.size()) {
            // Pass 2: Switch 1.0 -> 3.0.1 renamed the toon-rim UBO (`U_Toon` / `gMatRim` / `gRimInf` -> `U_Toon2`)
            // on some volumetric-rim shaders. Accept a stock program that declares `U_Toon2` and every other
            // uniform, vertex attribute, and sampler of the mod shader.
            for (size_t stock_idx = 0; stock_idx < stock_names.size(); ++stock_idx) {
                if (!stock_names[stock_idx].count("U_Toon2")) continue;
                bool compatible = true;
                size_t matched_count = 0;
                for (const std::string& symbol : mod_names[mod_idx]) {
                    if (stock_names[stock_idx].count(symbol)) {
                        ++matched_count;
                    } else if (symbol != "U_Toon" && symbol != "gMatRim" && symbol != "gRimInf") {
                        compatible = false;
                        break;
                    }
                }
                if (!compatible) continue;
                const size_t extra_count = stock_names[stock_idx].size() - matched_count;
                const size_t index_dist = (stock_idx >= mod_idx) ? (stock_idx - mod_idx) : (mod_idx - stock_idx);
                if (better(extra_count, used[stock_idx], index_dist)) {
                    best_stock_idx = stock_idx;
                    best_extra_count = extra_count;
                    best_used = used[stock_idx];
                    best_index_dist = index_dist;
                }
            }
        }
        if (best_stock_idx == stock_names.size()) {
            bad_slot = static_cast<uint32_t>(mod_idx);
            reason = "no 3.0.1 program declares all of its uniforms/attributes/samplers";
            return false;
        }
        used[best_stock_idx] = true;
        slot_map.push_back(static_cast<uint32_t>(best_stock_idx));
    }
    return true;
}

}  // namespace

bool inflate_zlib(const uint8_t* src, size_t src_len, size_t expected_out_len, std::vector<uint8_t>& out) {
    out.clear();
    if (!src || src_len < 6u) return false;
    const uint8_t cmf = src[0];
    const uint8_t flg = src[1];
    if ((cmf & 0x0Fu) != 8u || (cmf >> 4) > 7u) return false;
    if (((static_cast<uint16_t>(cmf) << 8) | flg) % 31u != 0u) return false;
    if ((flg & 0x20u) != 0u) return false;  // preset dictionary not used in xbc1

    out.reserve(expected_out_len);
    BitReader br{src + 2, src_len - 2, 0, 0, 0};

    uint32_t bfinal = 0;
    do {
        uint32_t btype = 0;
        if (!br.read_bits(1, bfinal) || !br.read_bits(2, btype)) return false;
        if (btype == 0u) {
            br.align_byte();
            uint16_t len = 0, nlen = 0;
            if (!br.read_aligned_u16(len) || !br.read_aligned_u16(nlen)) return false;
            if (static_cast<uint16_t>(len ^ 0xFFFFu) != nlen) return false;
            if (len > expected_out_len - out.size()) return false;
            if (!br.copy_aligned_bytes(len, out)) return false;
        } else if (btype == 1u) {
            HuffTable ll, dl;
            if (!build_fixed_tables(ll, dl) || !decode_huffman_block(br, ll, dl, expected_out_len, out)) return false;
        } else if (btype == 2u) {
            HuffTable ll, dl;
            if (!build_dynamic_tables(br, ll, dl) || !decode_huffman_block(br, ll, dl, expected_out_len, out)) {
                return false;
            }
        } else {
            return false;
        }
    } while (bfinal == 0u);

    if (out.size() != expected_out_len) return false;

    // Verify 4-byte big-endian Adler-32 trailer.
    br.align_byte();
    uint32_t b0 = 0, b1 = 0, b2 = 0, b3 = 0;
    if (!br.read_bits(8, b0) || !br.read_bits(8, b1) || !br.read_bits(8, b2) || !br.read_bits(8, b3)) return false;
    const uint32_t want_adler = (b0 << 24) | (b1 << 16) | (b2 << 8) | b3;
    return adler32_bytes(out.data(), out.size()) == want_adler;
}

bool parse_drsm_header(const uint8_t* data, size_t size, DrsmHeaderInfo& out) {
    out = {};
    if (!data || size < 0x40 || std::memcmp(data, "DRSM", 4) != 0) return false;
    if (rd32(data + 0x04) != kDrsmVersion) return false;

    const uint32_t main_off = rd32(data + 0x0C);
    if (main_off < 0x10u || static_cast<uint64_t>(main_off) + 0x24ull > size) return false;

    const uint8_t* sh = data + main_off;
    if (rd32(sh + 0x00) != kStreamHeaderVersion) return false;

    const uint32_t flags = rd32(sh + 0x04);
    const uint32_t entry_cnt = rd32(sh + 0x08);
    const uint32_t entry_off = rd32(sh + 0x0C);
    const uint32_t stream_cnt = rd32(sh + 0x10);
    const uint32_t stream_off = rd32(sh + 0x14);
    const uint32_t idx_spch = rd32(sh + 0x1C);

    if (stream_cnt == 0u || entry_cnt == 0u || idx_spch >= entry_cnt) return false;
    const uint64_t entries_abs = static_cast<uint64_t>(main_off) + entry_off;
    const uint64_t entries_end = entries_abs + static_cast<uint64_t>(entry_cnt) * 20ull;
    const uint64_t streams_abs = static_cast<uint64_t>(main_off) + stream_off;
    const uint64_t streams_end = streams_abs + static_cast<uint64_t>(stream_cnt) * 12ull;
    if (entries_end > size || streams_end > size) return false;

    const uint8_t* s0 = data + streams_abs;
    const uint32_t s0_comp = rd32(s0 + 0x00);
    const uint32_t s0_uncomp = rd32(s0 + 0x04);
    const uint32_t s0_off = rd32(s0 + 0x08);
    if (s0_off < entries_end || s0_off < streams_end) return false;
    if (s0_comp < kXbc1HeaderSize || s0_uncomp == 0u || s0_uncomp > kMaxStream0Uncomp) return false;

    const uint8_t* spch_ent = data + entries_abs + static_cast<size_t>(idx_spch) * 20u;
    const uint32_t spch_off = rd32(spch_ent + 0x00);
    const uint32_t spch_sz = rd32(spch_ent + 0x04);
    const uint16_t spch_stream_idx = rd16(spch_ent + 0x08);
    if (spch_stream_idx != 0u || spch_sz < 0x10u) return false;
    if (static_cast<uint64_t>(spch_off) + spch_sz > s0_uncomp) return false;

    out.main_off = main_off;
    out.flags = flags;
    out.entry_cnt = entry_cnt;
    out.entry_off = entry_off;
    out.stream_cnt = stream_cnt;
    out.stream_off = stream_off;
    out.idx_spch = idx_spch;
    out.s0_comp = s0_comp;
    out.s0_uncomp = s0_uncomp;
    out.s0_off = s0_off;
    out.spch_off = spch_off;
    out.spch_sz = spch_sz;
    return true;
}

bool transplant_wismt_shaders(const uint8_t* mod_prefix, size_t mod_prefix_size,
                              const uint8_t* stock_prefix, size_t stock_prefix_size,
                              WismtTransplantResult& out, std::string* reason, bool strict) {
    auto fail = [&](std::string msg) {
        if (reason) *reason = std::move(msg);
        return false;
    };

    DrsmHeaderInfo mi{}, si{};
    if (!parse_drsm_header(mod_prefix, mod_prefix_size, mi)) return fail("invalid mod DRSM header");
    if (!parse_drsm_header(stock_prefix, stock_prefix_size, si)) return fail("invalid stock DRSM header");
    if (!is_ns1_drsm_flags(mi.flags)) return fail("mod is already Switch 2 format");
    if (is_ns1_drsm_flags(si.flags)) return fail("stock archive entry is not Switch 2 format");
    if (mi.prefix_bytes() > mod_prefix_size) return fail("mod prefix truncated");
    if (si.prefix_bytes() > stock_prefix_size) return fail("stock prefix truncated");

    std::vector<uint8_t> mod_s0, stock_s0;
    std::array<uint8_t, 28> xbc1_name{};
    if (!inflate_xbc1_stream0(mod_prefix + mi.s0_off, mi.s0_comp, mi.s0_uncomp, mod_s0, &xbc1_name)) {
        return fail("failed to inflate mod stream[0]");
    }
    if (!inflate_xbc1_stream0(stock_prefix + si.s0_off, si.s0_comp, si.s0_uncomp, stock_s0)) {
        return fail("failed to inflate stock stream[0]");
    }

    uint32_t mod_slct = 0, stock_slct = 0;
    if (!parse_spch_slct_count(mod_s0.data() + mi.spch_off, mi.spch_sz, mod_slct)) {
        return fail("invalid mod SPCH chunk");
    }
    if (!parse_spch_slct_count(stock_s0.data() + si.spch_off, si.spch_sz, stock_slct)) {
        return fail("invalid stock SPCH chunk");
    }
    // `table_map` is empty for the equal-count case (keep stock's program table as-is); otherwise it gives, per mod
    // program slot j, the stock slot whose program to wire there. A mod that declares MORE programs than 3.0.1 has
    // can never be a subsequence and is refused outright.
    std::vector<uint32_t> table_map;
    if (mod_slct == stock_slct) {
        out.shader_count = stock_slct;
        out.iface.shader_cnt = stock_slct;
        // The counts agreeing is not the same as the tables agreeing: index i of the Switch 1 SPCH has to be the
        // same program as index i of the 3.0.1 one, or the mod's materials end up driving the wrong shaders.
        census_spch_iface(mod_s0.data(), mi, stock_s0.data(), si, out.iface);
        if (strict && out.iface.mod_only != 0) {
            // Equal count, but the mod's shaders are permuted/reordered: try per-program best-match before refusing.
            std::vector<std::set<std::string>> mn, sn;
            enumerate_spch_names(mod_s0.data() + mi.spch_off, mi.spch_sz, mod_slct, mn);
            enumerate_spch_names(stock_s0.data() + si.spch_off, si.spch_sz, stock_slct, sn);
            uint32_t at = 0;
            std::string why;
            if (!align_spch_best_match(mn, sn, table_map, at, why)) {
                return fail("shader " + std::to_string(out.iface.bad_index ? out.iface.bad_index - 1 : 0) +
                            " of the mod declares names the 3.0.1 file does not at that index (" +
                            out.iface.mod_only_names + ")");
            }
            out.iface.mod_only = 0;
            out.iface.stock_only = 0;
            for (uint32_t j = 0; j < mod_slct; ++j) {
                for (const std::string& n : sn[table_map[j]]) {
                    if (!mn[j].count(n)) ++out.iface.stock_only;
                }
            }
        }
    } else if (mod_slct > stock_slct) {
        out.iface.shader_cnt = stock_slct;
        return fail("mod declares more shaders (" + std::to_string(mod_slct) + ") than the 3.0.1 file (" +
                    std::to_string(stock_slct) + ")");
    } else {
        // The mod dropped whole shaders. Prefer an order-preserving subsequence; if a modder reordered shaders,
        // fall back to tightest per-program best-match.
        std::vector<std::set<std::string>> mn, sn;
        enumerate_spch_names(mod_s0.data() + mi.spch_off, mi.spch_sz, mod_slct, mn);
        enumerate_spch_names(stock_s0.data() + si.spch_off, si.spch_sz, stock_slct, sn);
        uint32_t at = 0;
        std::string why;
        out.iface.shader_cnt = mod_slct;
        if (!align_spch_subsequence(mn, sn, table_map, at, why) &&
            !align_spch_best_match(mn, sn, table_map, at, why)) {
            return fail("mod shader " + std::to_string(at) + " of " + std::to_string(mod_slct) + " (" +
                        std::to_string(stock_slct) + " in the 3.0.1 file) does not line up: " + why);
        }
        out.shader_count = mod_slct;
        for (uint32_t j = 0; j < mod_slct; ++j) {  // names the 3.0.1 program adds over the mod's, for the log
            for (const std::string& n : sn[table_map[j]]) {
                if (!mn[j].count(n)) ++out.iface.stock_only;
            }
        }
    }

    // Byte-intact stock SPCH + rewritten program row table is the ONLY safe graft shape: verified against the
    // lifted loader (Ghidra, 2026-12-03): slot i is the blob at SPCH + u32@+0x18 + row_i, programs are
    // enumerated from the row table (rows may alias/permute freely), and each blob's shader-binary arena
    // selector (SLCT+0x28, into the arena that follows the pool at SPCH + u32@+0x28) and const-slice selector
    // (SLCT+0x30/+0x34, into the region at SPCH + u32@+0x20) are ABSOLUTE inside the SPCH. Physically moving
    // programs without re-laying those regions breaks the NVN program load, the whole shader-set build fails,
    // and the model renders black (measured). So: stock's SPCH moves in byte-intact; only the rows and
    // slct_cnt change to the mod's slot order.
    // (A row-table "identity" variant: mod slots [0..n) keep stock programs [0..n) instead of the name-subsequence
    // successors, was tried in-game 2026-12-03 and rendered darker; the successor map below is the served rule.)

    // Preserve 4096-byte alignment of subsequent stream[0] entries if the mod's SPCH slot was 4096-byte aligned.
    uint32_t new_spch_slot_sz = si.spch_sz;
    if ((mi.spch_sz & 0xFFFu) == 0u && (new_spch_slot_sz & 0xFFFu) != 0u) {
        new_spch_slot_sz = (new_spch_slot_sz + 0xFFFu) & ~0xFFFu;
    }

    const size_t mod_spch_end = static_cast<size_t>(mi.spch_off) + mi.spch_sz;
    const size_t tail_after_spch = mod_s0.size() - mod_spch_end;
    const uint64_t new_s0_uncomp64 = static_cast<uint64_t>(mi.spch_off) + new_spch_slot_sz + tail_after_spch;
    if (new_s0_uncomp64 > kMaxStream0Uncomp) return fail("transplanted stream[0] exceeds size bound");

    std::vector<uint8_t> new_s0;
    new_s0.reserve(static_cast<size_t>(new_s0_uncomp64));
    new_s0.insert(new_s0.end(), mod_s0.begin(), mod_s0.begin() + mi.spch_off);
    new_s0.insert(new_s0.end(), stock_s0.begin() + si.spch_off, stock_s0.begin() + si.spch_off + si.spch_sz);
    if (!table_map.empty()) {
        const uint8_t* ssp = stock_s0.data() + si.spch_off;  // read the original stock offsets
        uint8_t* nsp = new_s0.data() + mi.spch_off;
        const uint32_t tbl = rd32(ssp + 0x08);
        const uint64_t last_slot = static_cast<uint64_t>(tbl) + 8ull * (stock_slct - 1);
        if (last_slot + 8 > si.spch_sz) return fail("SPCH program table out of range");
        wr32(nsp + 0x0C, mod_slct);
        for (uint32_t j = 0; j < mod_slct; ++j) {
            const uint64_t v = rd64(ssp + tbl + 8ull * table_map[j]);
            wr64(nsp + tbl + 8ull * j, v & 0xFFFFFFFFull);  // row = {u32 blob_off, u16 id, u16 flags}: keep the low
                                                            // 32 only; the wismt model path ignores id/flags, and
                                                            // stock slots past the mod's count go unreferenced.
        }
    }
    if (new_spch_slot_sz > si.spch_sz) {
        new_s0.insert(new_s0.end(), new_spch_slot_sz - si.spch_sz, 0u);
    }
    new_s0.insert(new_s0.end(), mod_s0.begin() + mod_spch_end, mod_s0.end());

    const std::vector<uint8_t> wrapped_s0 = wrap_stored_xbc1_aligned16(new_s0, xbc1_name);
    if (wrapped_s0.size() > 0xFFFFFFFFull) return fail("wrapped stream[0] overflow");
    const uint32_t new_s0_comp = static_cast<uint32_t>(wrapped_s0.size());

    // Build patched header + new stream[0].
    std::vector<uint8_t> patched;
    patched.reserve(mi.s0_off + wrapped_s0.size());
    patched.insert(patched.end(), mod_prefix, mod_prefix + mi.s0_off);

    // 1. Upgrade StreamHeader.flags bits 4..5 (0x30) from stock Switch 2.
    const uint32_t new_flags = (mi.flags & ~0x30u) | (si.flags & 0x30u);
    wr32(patched.data() + mi.main_off + 0x04, new_flags);

    // 2. Patch StreamEntry table (SPCH size and subsequent stream[0] entry offsets).
    const int64_t delta_uncomp = static_cast<int64_t>(new_spch_slot_sz) - static_cast<int64_t>(mi.spch_sz);
    const size_t entries_abs = static_cast<size_t>(mi.main_off) + mi.entry_off;
    wr32(patched.data() + entries_abs + static_cast<size_t>(mi.idx_spch) * 20u + 0x04,
         si.spch_sz);
    for (uint32_t i = 0; i < mi.entry_cnt; ++i) {
        if (i == mi.idx_spch) continue;
        uint8_t* ep = patched.data() + entries_abs + static_cast<size_t>(i) * 20u;
        if (rd16(ep + 0x08) != 0u) continue;
        const uint32_t eoff = rd32(ep + 0x00);
        if (eoff >= mod_spch_end) {
            const int64_t shifted = static_cast<int64_t>(eoff) + delta_uncomp;
            if (shifted < 0 || shifted > 0xFFFFFFFFll) return fail("stream[0] entry offset overflow");
            wr32(ep + 0x00, static_cast<uint32_t>(shifted));
        }
    }

    // 3. Patch Stream table (stream[0] sizes and stream[1..N-1] offsets).
    const size_t streams_abs = static_cast<size_t>(mi.main_off) + mi.stream_off;
    wr32(patched.data() + streams_abs + 0x00, new_s0_comp);
    wr32(patched.data() + streams_abs + 0x04, static_cast<uint32_t>(new_s0.size()));

    const uint64_t old_s0_end = mi.prefix_bytes();
    const int64_t delta_comp = static_cast<int64_t>(new_s0_comp) - static_cast<int64_t>(mi.s0_comp);
    for (uint32_t j = 1; j < mi.stream_cnt; ++j) {
        uint8_t* sp = patched.data() + streams_abs + static_cast<size_t>(j) * 12u;
        const uint32_t soff = rd32(sp + 0x08);
        if (soff >= old_s0_end) {
            const int64_t shifted = static_cast<int64_t>(soff) + delta_comp;
            if (shifted < 0 || shifted > 0xFFFFFFFFll) return fail("stream offset overflow");
            wr32(sp + 0x08, static_cast<uint32_t>(shifted));
        }
    }

    patched.insert(patched.end(), wrapped_s0.begin(), wrapped_s0.end());

    out.prefix = std::move(patched);
    out.mod_file_skip = old_s0_end;
    return true;
}

bool patch_wimdo_stream_header(std::vector<uint8_t>& wimdo,
                               const uint8_t* patched_wismt_prefix,
                               size_t patched_wismt_prefix_size) {
    if (wimdo.size() < 0x40 || !patched_wismt_prefix) return false;
    if (std::memcmp(wimdo.data(), "DMXM", 4) != 0) return false;

    DrsmHeaderInfo pi{};
    if (!parse_drsm_header(patched_wismt_prefix, patched_wismt_prefix_size, pi)) return false;

    const uint32_t mx_sh_off = rd32(wimdo.data() + 0x24);
    if (mx_sh_off == 0) return false;
    const uint64_t ent_end = static_cast<uint64_t>(pi.entry_off) + static_cast<uint64_t>(pi.entry_cnt) * 20ull;
    const uint64_t str_end = static_cast<uint64_t>(pi.stream_off) + static_cast<uint64_t>(pi.stream_cnt) * 12ull;
    const uint64_t copy_len = std::max(ent_end, str_end);
    if (copy_len < 0x40) return false;
    if (static_cast<uint64_t>(mx_sh_off) + copy_len > wimdo.size()) return false;
    if (static_cast<uint64_t>(pi.main_off) + copy_len > patched_wismt_prefix_size) return false;

    const uint8_t* dst_sh = wimdo.data() + mx_sh_off;
    if (rd32(dst_sh + 0x00) != kStreamHeaderVersion) return false;
    if (rd32(dst_sh + 0x08) != pi.entry_cnt || rd32(dst_sh + 0x10) != pi.stream_cnt) return false;

    std::memcpy(wimdo.data() + mx_sh_off, patched_wismt_prefix + pi.main_off, static_cast<size_t>(copy_len));
    return true;
}

}  // namespace nxrt::svc
