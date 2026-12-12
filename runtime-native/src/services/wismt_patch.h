// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once

#include <cstddef>
#include <cstdint>
#include <string>
#include <vector>

namespace nxrt::svc {

// Parsed header summary of a Xenoblade 2 DRSM (.wismt) stream container.
struct DrsmHeaderInfo {
    uint32_t main_off = 0;
    uint32_t flags = 0;       // StreamHeader.flags: bit 4/5 (0x30) set on Switch 2 (3.0.1), clear on Switch 1
    uint32_t entry_cnt = 0;
    uint32_t entry_off = 0;   // relative to main_off
    uint32_t stream_cnt = 0;
    uint32_t stream_off = 0;  // relative to main_off
    uint32_t idx_spch = 0;
    uint32_t s0_comp = 0;     // stream[0].comp_size (16-byte aligned xbc1 block length)
    uint32_t s0_uncomp = 0;   // stream[0].uncomp_size
    uint32_t s0_off = 0;      // stream[0].offset (absolute file offset)
    uint32_t spch_off = 0;    // entry[idx_spch].offset within decompressed stream[0]
    uint32_t spch_sz = 0;     // entry[idx_spch].size within decompressed stream[0]

    uint64_t prefix_bytes() const { return static_cast<uint64_t>(s0_off) + static_cast<uint64_t>(s0_comp); }
};

inline constexpr bool is_ns1_drsm_flags(uint32_t flags) {
    return (flags & 0x30u) == 0u;
}

// How well the two SPCH tables line up index by index, measured by the uniform/sampler names each
// shader declares (`gSomething` / `U_Something`). The Switch 2 shader of a pair normally declares a few
// extra names (the motion-vector outputs the transplant exists to get back), which is fine; the reverse
// means the two builds do not put the same shader at the same index, and the mod's materials would then
// drive the wrong programs (black model).
struct WismtIfaceCensus {
    uint32_t shader_cnt = 0;     // shaders compared (both SPCH tables hold this many)
    uint32_t stock_only = 0;     // names only the Switch 2 shader declares (expected)
    uint32_t mod_only = 0;       // names only the Switch 1 shader declares (unsafe to transplant)
    uint32_t bad_index = 0;      // first shader index whose sets are not mod subset of stock (0 = none)
    std::string mod_only_names;  // up to 4 of those names, for the log
};

struct WismtTransplantResult {
    std::vector<uint8_t> prefix;  // patched DRSM header + re-wrapped stream[0] (16-byte aligned)
    uint64_t mod_file_skip = 0;   // byte offset in the mod .wismt where stream[1+] begins
    uint32_t shader_count = 0;    // SPCH slct_cnt transplanted from stock Switch 2 .wismt
    WismtIfaceCensus iface{};     // set even when the transplant is refused, so the log can say why
};

// Minimal RFC-1950 (zlib) + RFC-1951 (DEFLATE) inflater. Verifies exact output size and Adler-32.
bool inflate_zlib(const uint8_t* src, size_t src_len, size_t expected_out_len, std::vector<uint8_t>& out);

// Parses the DRSM file header, StreamHeader, StreamEntry[idx_spch], and Stream[0] from the leading bytes of a .wismt.
bool parse_drsm_header(const uint8_t* data, size_t size, DrsmHeaderInfo& out);

// Upgrades a Switch 1 (.wismt with flags & 0x30 == 0) prefix by transplanting the embedded SPCH ('HCPS') shader chunk
// from the matching stock Switch 2 (3.0.1) .wismt prefix. Only succeeds when both containers are valid DRSM, the mod
// is Switch 1 and the stock file is Switch 2. Two layouts are accepted:
//   * equal slct_cnt: the two tables are taken index for index (the classic case); or
//   * mod slct_cnt < stock slct_cnt: the mod dropped whole shaders, and the swap only happens when the mod's programs
//     are an order-preserving subsequence of the stock's, matched by declared names (mod's set a subset of stock's at
//     each mapped index). The stock SPCH body stays byte-intact and only its top-level program table is rewritten to
//     the mod's order and count, so every material keeps pointing at its own (now Switch 2) program.
// `strict` (equal-count case only) refuses the swap when a Switch 1 shader declares a name the Switch 2 shader at the
// same index does not (= the two builds do not agree on the order).
bool transplant_wismt_shaders(const uint8_t* mod_prefix, size_t mod_prefix_size,
                              const uint8_t* stock_prefix, size_t stock_prefix_size,
                              WismtTransplantResult& out, std::string* reason = nullptr,
                              bool strict = true);

// Updates the embedded StreamHeader copy inside an MXMD (.wimdo, offset u32@+0x24) from the patched DRSM prefix
// produced by transplant_wismt_shaders(). XC2 reads Stream[0] sizes and Stream[1..N] offsets from .wimdo before
// decompressing .wismt, so leaving .wimdo stale breaks textures (black models) or skips xbc1 decompression (crash).
bool patch_wimdo_stream_header(std::vector<uint8_t>& wimdo,
                               const uint8_t* patched_wismt_prefix,
                               size_t patched_wismt_prefix_size);

}  // namespace nxrt::svc
