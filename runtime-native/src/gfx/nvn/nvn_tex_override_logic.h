// SPDX-License-Identifier: GPL-3.0-or-later
// Pure helpers for T3 texture override pack discovery and ordering.
#pragma once

#include <cstdint>
#include <string>

namespace nxrt::nvn::tex_override {

// Filename stem: 16 hexadecimal digits, optionally followed by '_', '-' or '.' and a label.
inline bool parse_hex16_prefix(const std::string& stem, uint64_t* out) {
    if (stem.size() < 16 || !out) return false;
    uint64_t v = 0;
    for (int i = 0; i < 16; ++i) {
        const unsigned char c = static_cast<unsigned char>(stem[i]);
        uint64_t d = 0;
        if (c >= '0' && c <= '9') d = c - '0';
        else if (c >= 'a' && c <= 'f') d = 10 + (c - 'a');
        else if (c >= 'A' && c <= 'F') d = 10 + (c - 'A');
        else return false;
        v = (v << 4) | d;
    }
    if (stem.size() > 16 && stem[16] != '_' && stem[16] != '-' && stem[16] != '.') return false;
    *out = v;
    return true;
}

// Pack load order: unlisted packs load first in ascending (priority, folder name) order. Packs listed
// in _order.json load after them in reverse index order, so index 0 loads last and wins conflicts.
struct PackSortKey {
    std::string dir_name;
    int priority = 0;
    int order_idx = -1;   // >= 0 when listed in _order.json; 0 is the highest priority
};

inline bool pack_loads_before(const PackSortKey& a, const PackSortKey& b) {
    const bool a_ord = a.order_idx >= 0;
    const bool b_ord = b.order_idx >= 0;
    if (a_ord != b_ord) return !a_ord;
    if (a_ord) return a.order_idx > b.order_idx;
    if (a.priority != b.priority) return a.priority < b.priority;
    return a.dir_name < b.dir_name;
}

// Within a pack layer, a higher layer replaces a lower one and DDS replaces PNG at the same layer.
inline bool candidate_replaces(int new_layer, bool new_dds, int cur_layer, bool cur_dds) {
    return new_layer > cur_layer || (new_layer == cur_layer && new_dds && !cur_dds);
}

}  // namespace nxrt::nvn::tex_override
