// Lightweight DDS (DX9 FourCC + DX10 extended) zero-decode parser and texture pack metadata reader
// for T3 hash texture hot-replace. Zero external dependencies.
#pragma once

#include <vulkan/vulkan.h>

#include <algorithm>
#include <cctype>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <string>
#include <vector>

namespace nxrt::nvn::dds {

struct MipSlice {
    uint32_t w = 0;
    uint32_t h = 0;
    size_t file_offset = 0;
    size_t byte_size = 0;
};

struct ParsedImage {
    VkFormat vk_unorm = VK_FORMAT_UNDEFINED;
    VkFormat vk_srgb = VK_FORMAT_UNDEFINED;
    bool has_srgb = false;
    uint32_t width = 0;
    uint32_t height = 0;
    uint32_t block_dim = 1;    // 4 for BCn, 1 for uncompressed
    uint32_t block_bytes = 4;  // 8 or 16 for BCn, 4 for RGBA8/BGRA8
    const char* fmt_name = "unknown";
    std::vector<MipSlice> mips;
};

namespace detail {

inline uint32_t rd32(const uint8_t* p, size_t off) {
    uint32_t v = 0;
    std::memcpy(&v, p + off, 4);
    return v;
}

inline constexpr uint32_t fourcc(char a, char b, char c, char d) {
    return static_cast<uint32_t>(static_cast<uint8_t>(a)) |
           (static_cast<uint32_t>(static_cast<uint8_t>(b)) << 8) |
           (static_cast<uint32_t>(static_cast<uint8_t>(c)) << 16) |
           (static_cast<uint32_t>(static_cast<uint8_t>(d)) << 24);
}

inline uint32_t max_mip_count(uint32_t w, uint32_t h) {
    uint32_t m = std::max(w, h);
    uint32_t levels = 1;
    while (m > 1) {
        m >>= 1;
        ++levels;
    }
    return levels;
}

inline bool map_dxgi_format(uint32_t dxgi, ParsedImage* out) {
    switch (dxgi) {
        // RGBA8
        case 27:  // R8G8B8A8_TYPELESS
        case 28:  // R8G8B8A8_UNORM
        case 29:  // R8G8B8A8_UNORM_SRGB
            out->vk_unorm = VK_FORMAT_R8G8B8A8_UNORM;
            out->vk_srgb = VK_FORMAT_R8G8B8A8_SRGB;
            out->has_srgb = true;
            out->block_dim = 1;
            out->block_bytes = 4;
            out->fmt_name = "RGBA8";
            return true;
        // BGRA8
        case 87:  // B8G8R8A8_UNORM
        case 90:  // B8G8R8A8_TYPELESS
        case 91:  // B8G8R8A8_UNORM_SRGB
            out->vk_unorm = VK_FORMAT_B8G8R8A8_UNORM;
            out->vk_srgb = VK_FORMAT_B8G8R8A8_SRGB;
            out->has_srgb = true;
            out->block_dim = 1;
            out->block_bytes = 4;
            out->fmt_name = "BGRA8";
            return true;
        // BC1 (DXT1)
        case 70:  // BC1_TYPELESS
        case 71:  // BC1_UNORM
        case 72:  // BC1_UNORM_SRGB
            out->vk_unorm = VK_FORMAT_BC1_RGBA_UNORM_BLOCK;
            out->vk_srgb = VK_FORMAT_BC1_RGBA_SRGB_BLOCK;
            out->has_srgb = true;
            out->block_dim = 4;
            out->block_bytes = 8;
            out->fmt_name = "BC1";
            return true;
        // BC2 (DXT3)
        case 73:  // BC2_TYPELESS
        case 74:  // BC2_UNORM
        case 75:  // BC2_UNORM_SRGB
            out->vk_unorm = VK_FORMAT_BC2_UNORM_BLOCK;
            out->vk_srgb = VK_FORMAT_BC2_SRGB_BLOCK;
            out->has_srgb = true;
            out->block_dim = 4;
            out->block_bytes = 16;
            out->fmt_name = "BC2";
            return true;
        // BC3 (DXT5)
        case 76:  // BC3_TYPELESS
        case 77:  // BC3_UNORM
        case 78:  // BC3_UNORM_SRGB
            out->vk_unorm = VK_FORMAT_BC3_UNORM_BLOCK;
            out->vk_srgb = VK_FORMAT_BC3_SRGB_BLOCK;
            out->has_srgb = true;
            out->block_dim = 4;
            out->block_bytes = 16;
            out->fmt_name = "BC3";
            return true;
        // BC4 (ATI1 / single-channel)
        case 79:  // BC4_TYPELESS
        case 80:  // BC4_UNORM
            out->vk_unorm = VK_FORMAT_BC4_UNORM_BLOCK;
            out->vk_srgb = VK_FORMAT_BC4_UNORM_BLOCK;
            out->has_srgb = false;
            out->block_dim = 4;
            out->block_bytes = 8;
            out->fmt_name = "BC4_UNORM";
            return true;
        case 81:  // BC4_SNORM
            out->vk_unorm = VK_FORMAT_BC4_SNORM_BLOCK;
            out->vk_srgb = VK_FORMAT_BC4_SNORM_BLOCK;
            out->has_srgb = false;
            out->block_dim = 4;
            out->block_bytes = 8;
            out->fmt_name = "BC4_SNORM";
            return true;
        // BC5 (ATI2 / RG normal / 2-channel)
        case 82:  // BC5_TYPELESS
        case 83:  // BC5_UNORM
            out->vk_unorm = VK_FORMAT_BC5_UNORM_BLOCK;
            out->vk_srgb = VK_FORMAT_BC5_UNORM_BLOCK;
            out->has_srgb = false;
            out->block_dim = 4;
            out->block_bytes = 16;
            out->fmt_name = "BC5_UNORM";
            return true;
        case 84:  // BC5_SNORM
            out->vk_unorm = VK_FORMAT_BC5_SNORM_BLOCK;
            out->vk_srgb = VK_FORMAT_BC5_SNORM_BLOCK;
            out->has_srgb = false;
            out->block_dim = 4;
            out->block_bytes = 16;
            out->fmt_name = "BC5_SNORM";
            return true;
        // BC7 (high-quality RGBA)
        case 97:  // BC7_TYPELESS
        case 98:  // BC7_UNORM
        case 99:  // BC7_UNORM_SRGB
            out->vk_unorm = VK_FORMAT_BC7_UNORM_BLOCK;
            out->vk_srgb = VK_FORMAT_BC7_SRGB_BLOCK;
            out->has_srgb = true;
            out->block_dim = 4;
            out->block_bytes = 16;
            out->fmt_name = "BC7";
            return true;
        default:
            return false;
    }
}

}  // namespace detail

inline bool parse_dds(const uint8_t* data, size_t size, ParsedImage* out, std::string* err = nullptr) {
    using namespace detail;
    auto fail = [&](const char* msg) {
        if (err) *err = msg;
        return false;
    };
    if (!data || !out || size < 128) return fail("file too small (<128 bytes)");
    if (rd32(data, 0) != fourcc('D', 'D', 'S', ' ')) return fail("missing DDS magic");
    if (rd32(data, 4) != 124) return fail("invalid DDS_HEADER dwSize (expected 124)");

    const uint32_t flags = rd32(data, 8);
    const uint32_t height = rd32(data, 12);
    const uint32_t width = rd32(data, 16);
    const uint32_t mip_raw = (flags & 0x20000u) ? rd32(data, 28) : 1u;  // DDSD_MIPMAPCOUNT
    const uint32_t pf_size = rd32(data, 76);
    const uint32_t pf_flags = rd32(data, 80);
    const uint32_t pf_fourcc = rd32(data, 84);
    const uint32_t pf_rgb_bits = rd32(data, 88);
    const uint32_t pf_r_mask = rd32(data, 92);
    const uint32_t pf_g_mask = rd32(data, 96);
    const uint32_t pf_b_mask = rd32(data, 100);
    const uint32_t pf_a_mask = rd32(data, 104);
    const uint32_t caps2 = rd32(data, 112);

    if (pf_size != 32) return fail("invalid DDS_PIXELFORMAT dwSize");
    if (width == 0 || height == 0 || width > 16384 || height > 16384) return fail("invalid dimensions");
    if (caps2 & 0x00000200u) return fail("cubemap DDS not supported");
    if (caps2 & 0x00200000u) return fail("volume 3D DDS not supported");

    ParsedImage img{};
    img.width = width;
    img.height = height;
    size_t data_off = 128;

    constexpr uint32_t kDdpfFourCC = 0x4u;
    constexpr uint32_t kDdpfRgb = 0x40u;

    if (pf_flags & kDdpfFourCC) {
        if (pf_fourcc == fourcc('D', 'X', '1', '0')) {
            if (size < 148) return fail("truncated DDS DX10 header");
            const uint32_t dxgi = rd32(data, 128);
            const uint32_t res_dim = rd32(data, 132);
            const uint32_t misc_flag = rd32(data, 136);
            const uint32_t arr_size = rd32(data, 140);
            if (res_dim != 3u) return fail("DX10 resourceDimension is not TEXTURE2D");
            if (misc_flag & 0x4u) return fail("DX10 cubemap not supported");
            if (arr_size > 1u) return fail("DX10 texture arrays not supported");
            if (!map_dxgi_format(dxgi, &img)) return fail("unsupported DXGI format in DX10 DDS");
            data_off = 148;
        } else if (pf_fourcc == fourcc('D', 'X', 'T', '1')) {
            map_dxgi_format(71, &img);
        } else if (pf_fourcc == fourcc('D', 'X', 'T', '3')) {
            map_dxgi_format(74, &img);
        } else if (pf_fourcc == fourcc('D', 'X', 'T', '5')) {
            map_dxgi_format(77, &img);
        } else if (pf_fourcc == fourcc('A', 'T', 'I', '1') || pf_fourcc == fourcc('B', 'C', '4', 'U')) {
            map_dxgi_format(80, &img);
        } else if (pf_fourcc == fourcc('B', 'C', '4', 'S')) {
            map_dxgi_format(81, &img);
        } else if (pf_fourcc == fourcc('A', 'T', 'I', '2') || pf_fourcc == fourcc('B', 'C', '5', 'U')) {
            map_dxgi_format(83, &img);
        } else if (pf_fourcc == fourcc('B', 'C', '5', 'S')) {
            map_dxgi_format(84, &img);
        } else {
            return fail("unsupported legacy DDS FourCC");
        }
    } else if ((pf_flags & kDdpfRgb) && pf_rgb_bits == 32) {
        if (pf_r_mask == 0x000000ffu && pf_g_mask == 0x0000ff00u && pf_b_mask == 0x00ff0000u &&
            (pf_a_mask == 0xff000000u || pf_a_mask == 0u)) {
            map_dxgi_format(28, &img);
        } else if (pf_b_mask == 0x000000ffu && pf_g_mask == 0x0000ff00u && pf_r_mask == 0x00ff0000u &&
                   (pf_a_mask == 0xff000000u || pf_a_mask == 0u)) {
            map_dxgi_format(87, &img);
        } else {
            return fail("unsupported 32-bit uncompressed DDS channel masks");
        }
    } else {
        return fail("unsupported DDS pixel format");
    }

    const uint32_t max_mips = max_mip_count(width, height);
    const uint32_t want_mips = std::clamp(mip_raw == 0 ? 1u : mip_raw, 1u, max_mips);
    img.mips.reserve(want_mips);

    size_t cur = data_off;
    uint32_t mw = width;
    uint32_t mh = height;
    for (uint32_t l = 0; l < want_mips; ++l) {
        size_t bytes = 0;
        if (img.block_dim > 1) {
            const size_t bx = (static_cast<size_t>(mw) + img.block_dim - 1) / img.block_dim;
            const size_t by = (static_cast<size_t>(mh) + img.block_dim - 1) / img.block_dim;
            bytes = bx * by * img.block_bytes;
        } else {
            bytes = static_cast<size_t>(mw) * mh * img.block_bytes;
        }
        if (bytes == 0 || cur > size || bytes > size - cur) {
            if (l == 0) return fail("DDS mip 0 payload truncated");
            break;  // keep complete leading mip levels if tail is truncated
        }
        img.mips.push_back({mw, mh, cur, bytes});
        cur += bytes;
        mw = std::max(1u, mw >> 1);
        mh = std::max(1u, mh >> 1);
    }

    if (img.mips.empty()) return fail("DDS contains no valid mip levels");
    *out = std::move(img);
    return true;
}

// Lightweight pack.json metadata parser (supports "enabled": bool, "priority": int, "name": string).
struct PackMeta {
    bool enabled = true;
    int priority = 0;
    std::string name;
};

inline void parse_pack_meta(const std::string& json_text, PackMeta* out) {
    if (!out || json_text.empty()) return;
    auto find_key_value = [&](const char* key) -> size_t {
        const std::string needle = std::string("\"") + key + "\"";
        size_t pos = json_text.find(needle);
        while (pos != std::string::npos) {
            size_t p = pos + needle.size();
            while (p < json_text.size() && std::isspace(static_cast<unsigned char>(json_text[p]))) ++p;
            if (p < json_text.size() && json_text[p] == ':') {
                ++p;
                while (p < json_text.size() && std::isspace(static_cast<unsigned char>(json_text[p]))) ++p;
                return p;
            }
            pos = json_text.find(needle, pos + 1);
        }
        return std::string::npos;
    };

    if (size_t p = find_key_value("enabled"); p != std::string::npos) {
        if (json_text.compare(p, 5, "false") == 0) out->enabled = false;
        else if (json_text.compare(p, 4, "true") == 0) out->enabled = true;
    }
    if (size_t p = find_key_value("priority"); p != std::string::npos) {
        char* end = nullptr;
        long v = std::strtol(json_text.c_str() + p, &end, 10);
        if (end && end != json_text.c_str() + p) {
            out->priority = static_cast<int>(std::clamp<long>(v, -100000, 100000));
        }
    }
    if (size_t p = find_key_value("name"); p != std::string::npos && p < json_text.size() && json_text[p] == '"') {
        ++p;
        std::string val;
        while (p < json_text.size() && json_text[p] != '"') {
            if (json_text[p] == '\\' && p + 1 < json_text.size()) ++p;
            val.push_back(json_text[p++]);
        }
        if (!val.empty()) out->name = std::move(val);
    }
}

// Lightweight _order.json parser (supports "order": ["top_pack", ...], "disabled": ["off_pack", ...]).
// Index 0 in "order" is highest priority (MO2 / Mods convention: top of list wins conflicts).
struct OrderConfig {
    bool present = false;
    std::vector<std::string> order;
    std::vector<std::string> disabled;
};

inline void parse_order_json(const std::string& json_text, OrderConfig* out) {
    if (!out || json_text.empty()) return;
    out->present = true;
    out->order.clear();
    out->disabled.clear();

    auto parse_string_array = [&](const char* key, std::vector<std::string>* dst) {
        const std::string needle = std::string("\"") + key + "\"";
        size_t pos = json_text.find(needle);
        while (pos != std::string::npos) {
            size_t p = pos + needle.size();
            while (p < json_text.size() && std::isspace(static_cast<unsigned char>(json_text[p]))) ++p;
            if (p < json_text.size() && json_text[p] == ':') {
                ++p;
                while (p < json_text.size() && std::isspace(static_cast<unsigned char>(json_text[p]))) ++p;
                if (p < json_text.size() && json_text[p] == '[') {
                    ++p;
                    while (p < json_text.size()) {
                        while (p < json_text.size() &&
                               (std::isspace(static_cast<unsigned char>(json_text[p])) || json_text[p] == ',')) {
                            ++p;
                        }
                        if (p >= json_text.size() || json_text[p] == ']') break;
                        if (json_text[p] != '"') {
                            // Skip unexpected token until next delimiter.
                            while (p < json_text.size() && json_text[p] != ',' && json_text[p] != ']') ++p;
                            continue;
                        }
                        ++p;
                        std::string item;
                        while (p < json_text.size() && json_text[p] != '"') {
                            if (json_text[p] == '\\' && p + 1 < json_text.size()) {
                                ++p;
                                switch (json_text[p]) {
                                    case '"': item.push_back('"'); break;
                                    case '\\': item.push_back('\\'); break;
                                    case '/': item.push_back('/'); break;
                                    case 'n': item.push_back('\n'); break;
                                    case 'r': item.push_back('\r'); break;
                                    case 't': item.push_back('\t'); break;
                                    default: item.push_back(json_text[p]); break;
                                }
                                ++p;
                            } else {
                                item.push_back(json_text[p++]);
                            }
                        }
                        if (p < json_text.size() && json_text[p] == '"') ++p;
                        if (!item.empty()) dst->push_back(std::move(item));
                    }
                    return;
                }
            }
            pos = json_text.find(needle, pos + 1);
        }
    };

    parse_string_array("order", &out->order);
    parse_string_array("disabled", &out->disabled);
}

}  // namespace nxrt::nvn::dds
