// SPDX-License-Identifier: GPL-3.0-or-later
// DDS header parser and texture override pack ordering tests.
// Covers the zero-decode parser in nvn_dds.h and the pure ordering helpers in nvn_tex_override_logic.h.
#include "nvn_dds.h"
#include "nvn_tex_override_logic.h"
#include "nxrt/config.h"
#include "nxrt/extras.h"
#include "test_framework.h"

#include <algorithm>
#include <cstdint>
#include <cstring>
#include <string>
#include <vector>

NXTEST_GROUP(gfx_nvn_dds)

using namespace nxrt::nvn;

namespace {

constexpr uint32_t kDdsFlagCaps = 0x1u;
constexpr uint32_t kDdsFlagHeight = 0x2u;
constexpr uint32_t kDdsFlagWidth = 0x4u;
constexpr uint32_t kDdsFlagPixelFormat = 0x1000u;
constexpr uint32_t kDdsFlagMipMapCount = 0x20000u;
constexpr uint32_t kDdpfFourCc = 0x4u;
constexpr uint32_t kDdpfRgb = 0x40u;

struct DdsSpec {
    uint32_t width = 8;
    uint32_t height = 8;
    uint32_t mip_count = 0;      // written at offset 28 when mip_flag is set
    bool mip_flag = false;
    uint32_t fourcc = 0;
    uint32_t pf_flags = 0;
    uint32_t rgb_bits = 0;
    uint32_t r_mask = 0, g_mask = 0, b_mask = 0, a_mask = 0;
    uint32_t caps2 = 0;
    bool dx10 = false;
    uint32_t dxgi = 0;
    uint32_t res_dim = 3;
    uint32_t misc_flag = 0;
    uint32_t array_size = 1;
    size_t payload_bytes = 0;
};

uint32_t fourcc(char a, char b, char c, char d) {
    return static_cast<uint32_t>(static_cast<uint8_t>(a)) |
           (static_cast<uint32_t>(static_cast<uint8_t>(b)) << 8) |
           (static_cast<uint32_t>(static_cast<uint8_t>(c)) << 16) |
           (static_cast<uint32_t>(static_cast<uint8_t>(d)) << 24);
}

void wr32(std::vector<uint8_t>& b, size_t off, uint32_t v) { std::memcpy(b.data() + off, &v, 4); }

std::vector<uint8_t> make_dds(const DdsSpec& s) {
    const size_t header = s.dx10 ? 148 : 128;
    std::vector<uint8_t> b(header + s.payload_bytes, 0);
    std::memcpy(b.data(), "DDS ", 4);
    wr32(b, 4, 124);
    wr32(b, 8, kDdsFlagCaps | kDdsFlagHeight | kDdsFlagWidth | kDdsFlagPixelFormat | (s.mip_flag ? kDdsFlagMipMapCount : 0u));
    wr32(b, 12, s.height);
    wr32(b, 16, s.width);
    if (s.mip_flag) wr32(b, 28, s.mip_count);
    wr32(b, 76, 32);
    uint32_t pf = s.pf_flags;
    if (s.dx10) {
        pf |= kDdpfFourCc;
    }
    wr32(b, 80, pf);
    wr32(b, 84, s.dx10 ? fourcc('D', 'X', '1', '0') : s.fourcc);
    wr32(b, 88, s.rgb_bits);
    wr32(b, 92, s.r_mask);
    wr32(b, 96, s.g_mask);
    wr32(b, 100, s.b_mask);
    wr32(b, 104, s.a_mask);
    wr32(b, 108, 0x1000);
    wr32(b, 112, s.caps2);
    if (s.dx10) {
        wr32(b, 128, s.dxgi);
        wr32(b, 132, s.res_dim);
        wr32(b, 136, s.misc_flag);
        wr32(b, 140, s.array_size);
        wr32(b, 144, 0);
    }
    return b;
}

DdsSpec dx10_spec(uint32_t dxgi, uint32_t w = 8, uint32_t h = 8, uint32_t mips = 1) {
    DdsSpec s;
    s.width = w;
    s.height = h;
    s.dx10 = true;
    s.dxgi = dxgi;
    s.pf_flags = kDdpfFourCc;
    s.mip_flag = mips > 1;
    s.mip_count = mips;
    // One 4x4 block or 8x8 pixel image at level 0, plus a full chain.
    const bool uncompressed = dxgi == 27 || dxgi == 28 || dxgi == 29 ||
                              dxgi == 87 || dxgi == 90 || dxgi == 91;
    const uint32_t block_bytes = (dxgi == 71 || dxgi == 72 || dxgi == 80 || dxgi == 81) ? 8u : 16u;
    if (!uncompressed) {
        const uint32_t bx = (w + 3) / 4, by = (h + 3) / 4;
        s.payload_bytes = static_cast<size_t>(bx) * by * block_bytes;
        for (uint32_t mw = w >> 1, mh = h >> 1; mw > 0 && mh > 0; mw >>= 1, mh >>= 1) {
            const uint32_t mx = (mw + 3) / 4, my = (mh + 3) / 4;
            s.payload_bytes += static_cast<size_t>(mx) * my * block_bytes;
        }
    } else {
        s.payload_bytes = static_cast<size_t>(w) * h * 4;
    }
    return s;
}

DdsSpec legacy_fourcc(const char* cc) {
    DdsSpec s;
    s.width = 8;
    s.height = 8;
    s.mip_flag = true;
    s.mip_count = 2;
    s.pf_flags = kDdpfFourCc;
    s.fourcc = fourcc(cc[0], cc[1], cc[2], cc[3]);
    s.payload_bytes = 64 + 16;
    return s;
}

DdsSpec rgb_spec(uint32_t r, uint32_t g, uint32_t b, uint32_t a) {
    DdsSpec s;
    s.width = 4;
    s.height = 4;
    s.pf_flags = kDdpfRgb;
    s.rgb_bits = 32;
    s.r_mask = r;
    s.g_mask = g;
    s.b_mask = b;
    s.a_mask = a;
    s.payload_bytes = 4 * 4 * 4;
    return s;
}

std::string parse_error(const std::vector<uint8_t>& bytes, dds::ParsedImage* out) {
    std::string err;
    if (dds::parse_dds(bytes.data(), bytes.size(), out, &err)) return {};
    return err;
}

}  // namespace

NXTEST(accepts_supported_dx10_formats_and_maps_color_space) {
    struct Row {
        uint32_t dxgi;
        VkFormat unorm;
        VkFormat srgb;
        bool has_srgb;
        uint32_t block_dim;
        uint32_t block_bytes;
        const char* name;
    };
    const Row rows[] = {
        {28, VK_FORMAT_R8G8B8A8_UNORM, VK_FORMAT_R8G8B8A8_SRGB, true, 1, 4, "RGBA8"},
        {29, VK_FORMAT_R8G8B8A8_UNORM, VK_FORMAT_R8G8B8A8_SRGB, true, 1, 4, "RGBA8"},
        {87, VK_FORMAT_B8G8R8A8_UNORM, VK_FORMAT_B8G8R8A8_SRGB, true, 1, 4, "BGRA8"},
        {71, VK_FORMAT_BC1_RGBA_UNORM_BLOCK, VK_FORMAT_BC1_RGBA_SRGB_BLOCK, true, 4, 8, "BC1"},
        {72, VK_FORMAT_BC1_RGBA_UNORM_BLOCK, VK_FORMAT_BC1_RGBA_SRGB_BLOCK, true, 4, 8, "BC1"},
        {74, VK_FORMAT_BC2_UNORM_BLOCK, VK_FORMAT_BC2_SRGB_BLOCK, true, 4, 16, "BC2"},
        {77, VK_FORMAT_BC3_UNORM_BLOCK, VK_FORMAT_BC3_SRGB_BLOCK, true, 4, 16, "BC3"},
        {78, VK_FORMAT_BC3_UNORM_BLOCK, VK_FORMAT_BC3_SRGB_BLOCK, true, 4, 16, "BC3"},
        {80, VK_FORMAT_BC4_UNORM_BLOCK, VK_FORMAT_BC4_UNORM_BLOCK, false, 4, 8, "BC4_UNORM"},
        {81, VK_FORMAT_BC4_SNORM_BLOCK, VK_FORMAT_BC4_SNORM_BLOCK, false, 4, 8, "BC4_SNORM"},
        {83, VK_FORMAT_BC5_UNORM_BLOCK, VK_FORMAT_BC5_UNORM_BLOCK, false, 4, 16, "BC5_UNORM"},
        {84, VK_FORMAT_BC5_SNORM_BLOCK, VK_FORMAT_BC5_SNORM_BLOCK, false, 4, 16, "BC5_SNORM"},
        {98, VK_FORMAT_BC7_UNORM_BLOCK, VK_FORMAT_BC7_SRGB_BLOCK, true, 4, 16, "BC7"},
        {99, VK_FORMAT_BC7_UNORM_BLOCK, VK_FORMAT_BC7_SRGB_BLOCK, true, 4, 16, "BC7"},
    };
    for (const Row& r : rows) {
        const DdsSpec s = dx10_spec(r.dxgi, 8, 8, 1);
        const std::vector<uint8_t> bytes = make_dds(s);
        dds::ParsedImage img;
        std::string err;
        CHECK_MSG(dds::parse_dds(bytes.data(), bytes.size(), &img, &err), err);
        CHECK_EQ(static_cast<int>(img.vk_unorm), static_cast<int>(r.unorm));
        CHECK_EQ(static_cast<int>(img.vk_srgb), static_cast<int>(r.srgb));
        CHECK_EQ(img.has_srgb, r.has_srgb);
        CHECK_EQ(img.block_dim, r.block_dim);
        CHECK_EQ(img.block_bytes, r.block_bytes);
        CHECK_EQ(img.width, 8u);
        CHECK_EQ(img.height, 8u);
        CHECK_EQ(std::string(img.fmt_name), std::string(r.name));
        REQUIRE(img.mips.size() == 1);
        CHECK_EQ(img.mips[0].file_offset, 148u);
        CHECK_EQ(img.mips[0].w, 8u);
        CHECK_EQ(img.mips[0].h, 8u);
    }
}

NXTEST(accepts_legacy_fourcc_and_uncompressed_masks) {
    struct LegacyRow {
        const char* cc;
        VkFormat unorm;
        bool has_srgb;
        const char* name;
    };
    const LegacyRow legacy[] = {
        {"DXT1", VK_FORMAT_BC1_RGBA_UNORM_BLOCK, true, "BC1"},
        {"DXT3", VK_FORMAT_BC2_UNORM_BLOCK, true, "BC2"},
        {"DXT5", VK_FORMAT_BC3_UNORM_BLOCK, true, "BC3"},
        {"ATI1", VK_FORMAT_BC4_UNORM_BLOCK, false, "BC4_UNORM"},
        {"ATI2", VK_FORMAT_BC5_UNORM_BLOCK, false, "BC5_UNORM"},
    };
    for (const LegacyRow& r : legacy) {
        DdsSpec s = legacy_fourcc(r.cc);
        s.fourcc = fourcc(r.cc[0], r.cc[1], r.cc[2], r.cc[3]);
        const std::vector<uint8_t> bytes = make_dds(s);
        dds::ParsedImage img;
        std::string err;
        CHECK_MSG(dds::parse_dds(bytes.data(), bytes.size(), &img, &err), err);
        CHECK_EQ(static_cast<int>(img.vk_unorm), static_cast<int>(r.unorm));
        CHECK_EQ(img.has_srgb, r.has_srgb);
        CHECK_EQ(std::string(img.fmt_name), std::string(r.name));
        CHECK_EQ(img.mips.size(), 2u);
    }
    {
        const std::vector<uint8_t> bytes = make_dds(rgb_spec(0x000000ffu, 0x0000ff00u, 0x00ff0000u, 0xff000000u));
        dds::ParsedImage img;
        std::string err;
        CHECK_MSG(dds::parse_dds(bytes.data(), bytes.size(), &img, &err), err);
        CHECK_EQ(static_cast<int>(img.vk_unorm), static_cast<int>(VK_FORMAT_R8G8B8A8_UNORM));
        CHECK_EQ(std::string(img.fmt_name), std::string("RGBA8"));
        CHECK_EQ(img.mips.size(), 1u);
    }
    {
        const std::vector<uint8_t> bytes = make_dds(rgb_spec(0x00ff0000u, 0x0000ff00u, 0x000000ffu, 0));
        dds::ParsedImage img;
        CHECK(dds::parse_dds(bytes.data(), bytes.size(), &img));
        CHECK_EQ(static_cast<int>(img.vk_unorm), static_cast<int>(VK_FORMAT_B8G8R8A8_UNORM));
        CHECK_EQ(std::string(img.fmt_name), std::string("BGRA8"));
    }
}

NXTEST(mip_chain_offsets_sizes_and_clamping) {
    DdsSpec s = dx10_spec(98, 8, 8, 4);
    s.mip_flag = true;
    s.mip_count = 4;
    std::vector<uint8_t> bytes = make_dds(s);
    dds::ParsedImage img;
    std::string err;
    CHECK_MSG(dds::parse_dds(bytes.data(), bytes.size(), &img, &err), err);
    REQUIRE(img.mips.size() == 4);
    const uint32_t expect_w[] = {8, 4, 2, 1};
    const uint32_t expect_h[] = {8, 4, 2, 1};
    size_t off = 148;
    for (size_t i = 0; i < 4; ++i) {
        CHECK_EQ(img.mips[i].w, expect_w[i]);
        CHECK_EQ(img.mips[i].h, expect_h[i]);
        CHECK_EQ(img.mips[i].file_offset, off);
        const size_t bx = (expect_w[i] + 3) / 4, by = (expect_h[i] + 3) / 4;
        CHECK_EQ(img.mips[i].byte_size, bx * by * 16);
        off += img.mips[i].byte_size;
    }

    // Mip count is clamped to the levels the dimensions can hold, and an unset mip flag means one level.
    DdsSpec clamp = dx10_spec(98, 4, 4, 9);
    clamp.mip_flag = true;
    clamp.mip_count = 9;
    clamp.payload_bytes = 16 + 16 + 16;   // 4x4, 2x2, 1x1
    bytes = make_dds(clamp);
    CHECK(dds::parse_dds(bytes.data(), bytes.size(), &img));
    CHECK_EQ(img.mips.size(), 3u);

    DdsSpec noflag = dx10_spec(98, 4, 4, 3);
    noflag.mip_flag = false;
    noflag.mip_count = 3;
    noflag.payload_bytes = 16;
    bytes = make_dds(noflag);
    CHECK(dds::parse_dds(bytes.data(), bytes.size(), &img));
    CHECK_EQ(img.mips.size(), 1u);

    // A truncated tail keeps the complete leading levels, but a truncated level 0 is rejected.
    bytes.resize(148 + 16);
    CHECK(dds::parse_dds(bytes.data(), bytes.size(), &img));
    CHECK_EQ(img.mips.size(), 1u);
    bytes.resize(148 + 8);
    CHECK(!dds::parse_dds(bytes.data(), bytes.size(), &img));
}

NXTEST(rejects_invalid_and_truncated_headers) {
    dds::ParsedImage img;
    std::string err;
    const DdsSpec valid = dx10_spec(98, 8, 8, 1);
    const std::vector<uint8_t> good = make_dds(valid);
    CHECK(dds::parse_dds(good.data(), good.size(), &img));
    CHECK(dds::parse_dds(good.data(), good.size(), &img, &err));

    // Null and undersized buffers.
    CHECK(!dds::parse_dds(nullptr, 0, &img));
    CHECK(!dds::parse_dds(good.data(), 127, &img));
    CHECK_MSG(!parse_error(std::vector<uint8_t>(127, 0), &img).empty(), "small file must fail");

    // Bad magic and header size.
    {
        auto b = good;
        b[0] = 'X';
        CHECK(!dds::parse_dds(b.data(), b.size(), &img));
        b = good;
        wr32(b, 4, 123);
        CHECK(!dds::parse_dds(b.data(), b.size(), &img));
    }
    // Bad pixel format size, zero and oversized dimensions.
    {
        auto b = good;
        wr32(b, 76, 31);
        CHECK(!dds::parse_dds(b.data(), b.size(), &img));
        b = good;
        wr32(b, 16, 0);
        CHECK(!dds::parse_dds(b.data(), b.size(), &img));
        b = good;
        wr32(b, 12, 16385);
        CHECK(!dds::parse_dds(b.data(), b.size(), &img));
    }
    // Cubemap and volume caps.
    {
        auto b = good;
        wr32(b, 112, 0x200u);
        CHECK(!dds::parse_dds(b.data(), b.size(), &img));
        b = good;
        wr32(b, 112, 0x200000u);
        CHECK(!dds::parse_dds(b.data(), b.size(), &img));
    }
    // DX10 checks: short header, wrong resource dimension, cubemap, array, unsupported format.
    {
        auto b = good;
        b.resize(140);
        CHECK(!dds::parse_dds(b.data(), b.size(), &img));
        b = good;
        wr32(b, 132, 2);
        CHECK(!dds::parse_dds(b.data(), b.size(), &img));
        b = good;
        wr32(b, 136, 0x4u);
        CHECK(!dds::parse_dds(b.data(), b.size(), &img));
        b = good;
        wr32(b, 140, 2);
        CHECK(!dds::parse_dds(b.data(), b.size(), &img));
        b = good;
        wr32(b, 128, 9999);
        CHECK(!dds::parse_dds(b.data(), b.size(), &img));
    }
    // Unsupported legacy FourCC and uncompressed channel masks.
    {
        auto b = make_dds(legacy_fourcc("ABCD"));
        CHECK(!dds::parse_dds(b.data(), b.size(), &img));
        b = make_dds(rgb_spec(1, 2, 3, 4));
        CHECK(!dds::parse_dds(b.data(), b.size(), &img));
        DdsSpec nofmt;
        nofmt.width = 4;
        nofmt.height = 4;
        nofmt.payload_bytes = 64;
        b = make_dds(nofmt);
        CHECK(!dds::parse_dds(b.data(), b.size(), &img));
    }
}

NXTEST(pack_metadata_and_order_json_parsers) {
    dds::PackMeta meta;
    dds::parse_pack_meta("{\"name\": \"Rock Pack\", \"enabled\": false, \"priority\": -12}", &meta);
    CHECK_EQ(std::string(meta.name), std::string("Rock Pack"));
    CHECK_EQ(meta.enabled, false);
    CHECK_EQ(meta.priority, -12);
    meta = {};
    dds::parse_pack_meta("{\"name\": \"Escaped \\\"Name\\\"\", \"enabled\": true, \"priority\": 9999999}", &meta);
    CHECK_EQ(std::string(meta.name), std::string("Escaped \"Name\""));
    CHECK_EQ(meta.enabled, true);
    CHECK_EQ(meta.priority, 100000);
    meta = {};
    dds::parse_pack_meta("{\"name\": \"NoBool\"}", &meta);
    CHECK_EQ(meta.enabled, true);
    CHECK_EQ(meta.priority, 0);

    dds::OrderConfig order;
    dds::parse_order_json("{\"order\": [\"top\", \"mid\\\"x\"], \"disabled\": [\"off\", \"old\"]}", &order);
    REQUIRE(order.present);
    REQUIRE(order.order.size() == 2);
    CHECK_EQ(order.order[0], std::string("top"));
    CHECK_EQ(order.order[1], std::string("mid\"x"));
    REQUIRE(order.disabled.size() == 2);
    CHECK_EQ(order.disabled[0], std::string("off"));
    CHECK_EQ(order.disabled[1], std::string("old"));

    dds::OrderConfig empty;
    dds::parse_order_json("", &empty);
    CHECK(!empty.present);
}

NXTEST(override_pack_order_and_candidate_precedence) {
    std::string hex;
    uint64_t hash = 0;
    CHECK(tex_override::parse_hex16_prefix("0123456789abcdef_label.dds", &hash));
    CHECK_EQ(hash, 0x0123456789abcdefull);
    CHECK(tex_override::parse_hex16_prefix("FEDCBA9876543210.png", &hash));
    CHECK_EQ(hash, 0xfedcba9876543210ull);
    CHECK(!tex_override::parse_hex16_prefix("0123456789abcde_short.dds", &hash));
    CHECK(!tex_override::parse_hex16_prefix("0123456789abcdefx.dds", &hash));
    CHECK(!tex_override::parse_hex16_prefix("0123456789abcdeg.dds", &hash));

    std::vector<tex_override::PackSortKey> packs = {
        {"listed_low", 0, 2},
        {"unlisted_high", 20, -1},
        {"listed_top", 0, 0},
        {"unlisted_low_b", 0, -1},
        {"unlisted_low_a", 0, -1},
        {"listed_mid", 0, 1},
    };
    std::sort(packs.begin(), packs.end(), tex_override::pack_loads_before);
    // Unlisted packs load first in ascending priority then name; ordered packs load last with index 0 last.
    const char* expect[] = {"unlisted_low_a", "unlisted_low_b", "unlisted_high", "listed_low", "listed_mid", "listed_top"};
    REQUIRE(packs.size() == 6);
    for (size_t i = 0; i < packs.size(); ++i) CHECK_EQ(packs[i].dir_name, std::string(expect[i]));

    CHECK(tex_override::candidate_replaces(2, false, 1, true));
    CHECK(!tex_override::candidate_replaces(1, false, 2, true));
    CHECK(tex_override::candidate_replaces(3, true, 3, false));
    CHECK(!tex_override::candidate_replaces(3, false, 3, true));
    CHECK(!tex_override::candidate_replaces(3, true, 3, true));
}

NXTEST(texture_override_defaults_off_and_enable_requests_reload) {
    nxrt::config_clear();
    CHECK(!nxrt::extras::pbr_tex_override_enabled());
    CHECK_EQ(nxrt::extras::pbr_tex_override_reload_seq(), 0u);
    const nxrt::extras::TexOverrideStats before = nxrt::extras::pbr_tex_override_stats();
    CHECK(!before.enabled);
    nxrt::extras::pbr_tex_override_set_enabled(true);
    CHECK(nxrt::extras::pbr_tex_override_enabled());
    CHECK(nxrt::extras::pbr_tex_override_reload_seq() > 0u);
    CHECK(nxrt::extras::pbr_tex_override_stats().enabled);
    nxrt::extras::pbr_tex_override_set_enabled(false);
    CHECK(!nxrt::extras::pbr_tex_override_enabled());
    CHECK(!nxrt::extras::pbr_tex_override_stats().enabled);
    nxrt::config_clear();
    CHECK(!nxrt::extras::pbr_workbench_enabled());
}
