// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once
#include "../../../include/nxrt/extras.h"
#include <algorithm>
#include <charconv>
#include <cmath>
#include <filesystem>
#include <fstream>
#include <iomanip>
#include <limits>
#include <locale>
#include <map>
#include <string>
#include <string_view>
#include <type_traits>

namespace nxrt::extras {

// The local format includes the master switch. A portable style omits only that switch.
template <class Settings, class Visitor>
void visit_lookdev(Settings& s, Visitor field) {
    field("enabled", s.enabled);
    field("gtao_enable", s.gtao_enable);
    field("gtao_strength", s.gtao_strength, 0.0f, 2.0f);
    field("gtao_radius", s.gtao_radius, 0.2f, 4.0f);
    field("contact_shadows_enable", s.contact_shadows_enable);
    field("contact_shadows_full_res", s.contact_shadows_full_res);
    field("contact_shadows_strength", s.contact_shadows_strength, 0.0f, 1.0f);
    field("contact_shadows_length", s.contact_shadows_length, 0.02f, 0.25f);
    field("ssgi_enable", s.ssgi_enable);
    field("ssgi_strength", s.ssgi_strength, 0.0f, 3.0f);
    field("ssgi_saturation", s.ssgi_saturation, 0.0f, 2.0f);
    field("ssgi_emissive_boost", s.ssgi_emissive_boost, 0.0f, 2.5f);
    field("ssr_enable", s.ssr_enable);
    field("ssr_strength", s.ssr_strength, 0.0f, 2.0f);
    field("ssr_max_roughness", s.ssr_max_roughness, 0.10f, 0.95f);
    field("temporal_denoise", s.temporal_denoise);
    field("temporal_motion_vectors", s.temporal_motion_vectors);
    field("auto_sun", s.auto_sun);
    field("ibl_enable", s.ibl_enable);
    field("ibl_strength", s.ibl_strength, 0.0f, 2.5f);
    field("wetness", s.wetness, 0.0f, 1.0f);
    field("point_light_pbr_enable", s.point_light_pbr_enable);
    field("point_light_pbr_strength", s.point_light_pbr_strength, 0.0f, 2.5f);
    field("moon_enable", s.moon_enable);
    field("moon_strength", s.moon_strength, 0.0f, 2.0f);
    field("skylight_enable", s.skylight_enable);
    field("skylight_strength", s.skylight_strength, 0.0f, 2.0f);
    field("shadow_contrast", s.shadow_contrast, 0.0f, 1.0f);
    field("atmo_enable", s.atmo_enable);
    field("atmo_strength", s.atmo_strength, 0.0f, 1.5f);
    field("atmo_density", s.atmo_density, 0.05f, 3.0f);
    field("atmo_sun_halo", s.atmo_sun_halo, 0.0f, 2.5f);
    field("atmo_start_dist", s.atmo_start_dist, 10.0f, 200.0f);
    field("atmo_height_fog", s.atmo_height_fog, 0.0f, 2.0f);
    field("volumetric_enable", s.volumetric_enable);
    field("volumetric_strength", s.volumetric_strength, 0.0f, 2.0f);
    field("volumetric_density", s.volumetric_density, 0.05f, 2.0f);
    field("volumetric_anisotropy", s.volumetric_anisotropy, 0.10f, 0.92f);
    field("volumetric_pt_boost", s.volumetric_pt_boost, 0.0f, 2.5f);
    field("volumetric_height_falloff", s.volumetric_height_falloff, 0.0f, 0.15f);
    field("world_detail_enable", s.world_detail_enable);
    field("macro_variation", s.macro_variation, 0.0f, 1.5f);
    field("micro_normal_strength", s.micro_normal_strength, 0.0f, 1.5f);
    field("delight_strength", s.delight_strength, 0.0f, 1.0f);
    field("crystal_refract_strength", s.crystal_refract_strength, 0.0f, 1.5f);
    field("relink_mode", s.relink_mode);
    field("relink_ao_tint", s.relink_ao_tint, 0.0f, 1.0f);
    field("relink_shadow_tint", s.relink_shadow_tint, 0.0f, 1.0f);
    field("relink_shadow_sat", s.relink_shadow_sat, 0.8f, 1.6f);
    field("relink_terminator_sss", s.relink_terminator_sss, 0.0f, 1.5f);
    field("relink_rim_strength", s.relink_rim_strength, 0.0f, 1.5f);
    field("relink_rim_width", s.relink_rim_width, 0.5f, 4.0f);
    field("relink_rough_floor", s.relink_rough_floor, 0.04f, 0.75f);
    field("relink_metal_boost", s.relink_metal_boost, 0.5f, 2.5f);
    field("relink_black_lift", s.relink_black_lift, 0.0f, 0.01f);
    field("relink_char_light_couple", s.relink_char_light_couple, 0.0f, 1.5f);
    field("toon_protection", s.toon_protection, 0.0f, 1.0f);
    field("char_shadow_weight", s.char_shadow_weight, 0.0f, 1.0f);
    field("char_armor_spec", s.char_armor_spec, 0.5f, 2.0f);
    field("toon_grad_enable", s.toon_grad_enable);
    field("toon_grad_strength", s.toon_grad_strength, 0.0f, 1.0f);
    field("toon_grad_dlc", s.toon_grad_dlc);
    field("eye_enable", s.eye_enable);
    field("eye_strength", s.eye_strength, 0.0f, 1.5f);
    field("eye_ssr_strength", s.eye_ssr_strength, 0.0f, 2.0f);
    field("eye_depth_strength", s.eye_depth_strength, 0.0f, 2.0f);
    field("eye_lid_strength", s.eye_lid_strength, 0.0f, 2.0f);
    field("eye_sky_strength", s.eye_sky_strength, 0.0f, 2.0f);
    field("eye_layer_strength", s.eye_layer_strength, 0.0f, 2.0f);
    field("eye_highlight_strength", s.eye_highlight_strength, 0.0f, 2.0f);
}

inline PbrLookDevLive clamped_lookdev(PbrLookDevLive s) {
    visit_lookdev(s, [](const char*, auto& v, auto... limits) {
        if constexpr (sizeof...(limits)) v = std::clamp(v, limits...);
    });
    return s;
}

// Accept only the flat, scalar JSON emitted here. No implicit defaults, unknown keys or duplicates.
inline bool parse_preset(std::string_view text, PbrLookDevLive& out, bool* portable = nullptr) {
    auto skip = [&] { text.remove_prefix(std::min(text.size(), text.find_first_not_of(" \n\r\t"))); };
    auto take = [&](char c) {
        skip();
        if (text.empty() || text.front() != c) return false;
        text.remove_prefix(1);
        return true;
    };
    std::map<std::string_view, std::string_view> values;
    if (!take('{')) return false;
    do {
        if (!take('"')) return false;
        const auto end = text.find('"');
        if (end == text.npos) return false;
        const auto key = text.substr(0, end);
        text.remove_prefix(end + 1);
        if (!take(':')) return false;
        skip();
        const auto n = text.find_first_of(",} \n\r\t");
        if (!n || n == text.npos || !values.emplace(key, text.substr(0, n)).second) return false;
        text.remove_prefix(n);
    } while (take(','));
    if (!take('}')) return false;
    skip();
    if (!text.empty()) return false;
    const bool style = !values.count("enabled");
    PbrLookDevLive next = out;
    bool ok = true;
    visit_lookdev(next, [&](std::string_view key, auto& v, auto... limits) {
        if (!ok || (style && key == "enabled")) return;
        auto it = values.find(key);
        if (it == values.end()) { ok = false; return; }
        auto token = it->second;
        if constexpr (sizeof...(limits)) {
            auto digits = token;
            if (digits.front() == '-') digits.remove_prefix(1);
            if (digits.empty() || digits.front() < '0' || digits.front() > '9' ||
                (digits.size() > 1 && digits.front() == '0' && digits[1] >= '0' && digits[1] <= '9') ||
                digits.back() == '.' || digits.find(".e") != digits.npos || digits.find(".E") != digits.npos) {
                ok = false;
                return;
            }
            const auto endp = token.data() + token.size();
            const auto result = std::from_chars(token.data(), endp, v);
            ok = result.ec == std::errc{} && result.ptr == endp && std::isfinite(v) && v == std::clamp(v, limits...);
        } else {
            ok = token == "true" || token == "false";
            v = token == "true";
        }
        values.erase(it);
    });
    if (!ok || !values.empty()) return false;
    out = next;
    if (portable) *portable = style;
    return true;
}

inline bool read_preset_file(const std::filesystem::path& path, PbrLookDevLive& out, bool* portable = nullptr) {
    std::ifstream input(path, std::ios::binary | std::ios::ate);
    const auto size = input.tellg();
    if (size <= 0 || size > 65536) return false;
    std::string text(static_cast<size_t>(size), '\0');
    input.seekg(0);
    return input.read(text.data(), size) && parse_preset(text, out, portable);
}

inline bool write_preset_file(const std::filesystem::path& path, const PbrLookDevLive& s, bool portable = false) {
    std::error_code ec;
    std::filesystem::create_directories(path.parent_path(), ec);
    if (ec) return false;
    auto tmp = path;
    tmp += ".tmp";
    std::ofstream file(tmp, std::ios::binary | std::ios::trunc);
    if (!file) return false;
    file.imbue(std::locale::classic());
    file << std::boolalpha << std::setprecision(std::numeric_limits<float>::max_digits10) << "{\n";
    bool first = true;
    visit_lookdev(s, [&](std::string_view key, auto v, auto... limits) {
        if (portable && key == "enabled") return;
        if constexpr (sizeof...(limits)) {
            if (!std::isfinite(v) || v != std::clamp(v, limits...)) file.setstate(std::ios::failbit);
        }
        if (!first) file << ",\n";
        first = false;
        file << "  \"" << key << "\": " << v;
    });
    file << "\n}\n";
    file.close();
    if (!file) return false;
    std::filesystem::rename(tmp, path, ec);
    return !ec;  // Never unlink the last good preset on a failed replacement.
}

}  // namespace nxrt::extras
