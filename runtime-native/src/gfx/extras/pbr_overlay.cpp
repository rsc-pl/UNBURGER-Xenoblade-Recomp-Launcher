// SPDX-License-Identifier: GPL-3.0-or-later
// Standalone translucent UE-style enhancement & PBR tuning overlay (End hotkey) with 5-Tab adaptive cards.
#include "extras/pbr_overlay.h"

#include <imgui.h>
#include <imgui_internal.h>

#include <algorithm>
#include <cctype>
#include <chrono>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <ctime>
#include <filesystem>
#include <fstream>
#include <mutex>
#include <sstream>
#include <string>
#include <vector>

#include "nxrt/config.h"
#include "nxrt/extras.h"
#include "nxrt/log.h"
#include "nxrt/win_compat.h"

namespace nxrt::extras {
namespace {

constexpr const char* kTag = "pbr-ui";

// ---- External JSON presets & hot-reload (PbrLookDevLive only) ----------------------------------------------------------------------
std::filesystem::path default_presets_dir() {
    static const std::filesystem::path dir = [] {
        const std::string save_dir = config_get_str("fs", "save_dir", "");
        if (!save_dir.empty()) {
            std::error_code ec;
            std::filesystem::path parent = std::filesystem::path(save_dir).parent_path();
            if (!parent.empty() && std::filesystem::exists(parent, ec)) {
                return parent / "pbr_presets";
            }
        }
        return std::filesystem::path("pbr_presets");
    }();
    return dir;
}

std::filesystem::path dir_config_path() {
    return default_presets_dir() / "preset_dir.txt";
}

std::string trim_copy(const std::string& in) {
    size_t a = 0;
    while (a < in.size() && std::isspace(static_cast<unsigned char>(in[a]))) ++a;
    size_t b = in.size();
    while (b > a && std::isspace(static_cast<unsigned char>(in[b - 1]))) --b;
    return in.substr(a, b - a);
}

std::string sanitize_preset_name(const char* raw) {
    if (!raw) return {};
    std::string s = trim_copy(raw);
    if (s.size() > 5 && s.compare(s.size() - 5, 5, ".json") == 0) s.resize(s.size() - 5);
    std::string clean;
    for (unsigned char uc : s) {
        if (std::isalnum(uc) || uc == '_' || uc == '-' || uc >= 0x80) clean.push_back(static_cast<char>(uc));
    }
    return clean;
}

bool parse_json_bool(const std::string& json, const char* key, bool& out) {
    const std::string pat = std::string("\"") + key + "\"";
    size_t pos = json.find(pat);
    if (pos == std::string::npos) return false;
    pos = json.find(':', pos + pat.size());
    if (pos == std::string::npos) return false;
    ++pos;
    while (pos < json.size() && std::isspace(static_cast<unsigned char>(json[pos]))) ++pos;
    if (json.compare(pos, 4, "true") == 0) { out = true; return true; }
    if (json.compare(pos, 5, "false") == 0) { out = false; return true; }
    return false;
}

bool parse_json_float(const std::string& json, const char* key, float& out) {
    const std::string pat = std::string("\"") + key + "\"";
    size_t pos = json.find(pat);
    if (pos == std::string::npos) return false;
    pos = json.find(':', pos + pat.size());
    if (pos == std::string::npos) return false;
    ++pos;
    char* endp = nullptr;
    float v = std::strtof(json.c_str() + pos, &endp);
    if (endp == json.c_str() + pos) return false;
    out = v;
    return true;
}

WorldOverrideLive clamped_world(WorldOverrideLive s) {
    s.grass_dist_scale = std::clamp(s.grass_dist_scale, 0.5f, 4.0f);
    s.world_lod_scale = std::clamp(s.world_lod_scale, 1.0f, 4.0f);
    s.shadow_dist_scale = std::clamp(s.shadow_dist_scale, 0.5f, 2.5f);
    s.shadow_soft_radius = std::clamp(s.shadow_soft_radius, 0.5f, 4.0f);
    s.csm_res_scale = std::clamp(s.csm_res_scale, 1.0f, 4.0f);
    s.csm_dist_scale = std::clamp(s.csm_dist_scale, 1.0f, 2.5f);
    s.csm_depth_bias = std::clamp(s.csm_depth_bias, 0.25f, 3.0f);
    s.csm_normal_bias = std::clamp(s.csm_normal_bias, 0.0f, 4.0f);
    s.csm_char_dist = std::clamp(s.csm_char_dist, 10.0f, 100.0f);
    s.csm_min_sun_pitch = std::clamp(s.csm_min_sun_pitch, 10.0f, 75.0f);
    s.cloud_shadow_speed = std::clamp(s.cloud_shadow_speed, 0.0f, 2.0f);
    s.cloud_shadow_strength = std::clamp(s.cloud_shadow_strength, 0.0f, 1.5f);
    s.cloud_shadow_scale = std::clamp(s.cloud_shadow_scale, 0.5f, 3.0f);
    s.sun_smooth_time = std::clamp(s.sun_smooth_time, 0.0f, 4.0f);
    return s;
}

PbrLookDevLive clamped_lookdev(PbrLookDevLive s) {
    s.gtao_strength = std::clamp(s.gtao_strength, 0.0f, 2.0f);
    s.gtao_radius = std::clamp(s.gtao_radius, 0.2f, 4.0f);
    s.contact_shadows_strength = std::clamp(s.contact_shadows_strength, 0.0f, 1.0f);
    s.contact_shadows_length = std::clamp(s.contact_shadows_length, 0.02f, 0.25f);
    s.ssgi_strength = std::clamp(s.ssgi_strength, 0.0f, 3.0f);
    s.ssgi_saturation = std::clamp(s.ssgi_saturation, 0.0f, 2.0f);
    s.ssgi_emissive_boost = std::clamp(s.ssgi_emissive_boost, 0.0f, 2.5f);
    s.ssr_strength = std::clamp(s.ssr_strength, 0.0f, 2.0f);
    s.ssr_max_roughness = std::clamp(s.ssr_max_roughness, 0.10f, 0.95f);
    s.ibl_strength = std::clamp(s.ibl_strength, 0.0f, 2.5f);
    s.wetness = std::clamp(s.wetness, 0.0f, 1.0f);
    s.point_light_pbr_strength = std::clamp(s.point_light_pbr_strength, 0.0f, 2.5f);
    s.moon_strength = std::clamp(s.moon_strength, 0.0f, 2.0f);
    s.skylight_strength = std::clamp(s.skylight_strength, 0.0f, 2.0f);
    s.shadow_contrast = std::clamp(s.shadow_contrast, 0.0f, 1.0f);
    s.atmo_strength = std::clamp(s.atmo_strength, 0.0f, 1.5f);
    s.atmo_density = std::clamp(s.atmo_density, 0.05f, 3.0f);
    s.atmo_sun_halo = std::clamp(s.atmo_sun_halo, 0.0f, 2.5f);
    s.atmo_start_dist = std::clamp(s.atmo_start_dist, 10.0f, 200.0f);
    s.atmo_height_fog = std::clamp(s.atmo_height_fog, 0.0f, 2.0f);
    s.volumetric_strength = std::clamp(s.volumetric_strength, 0.0f, 2.0f);
    s.volumetric_density = std::clamp(s.volumetric_density, 0.05f, 2.0f);
    s.volumetric_anisotropy = std::clamp(s.volumetric_anisotropy, 0.10f, 0.92f);
    s.volumetric_pt_boost = std::clamp(s.volumetric_pt_boost, 0.0f, 2.5f);
    s.volumetric_height_falloff = std::clamp(s.volumetric_height_falloff, 0.0f, 0.15f);
    s.macro_variation = std::clamp(s.macro_variation, 0.0f, 1.5f);
    s.micro_normal_strength = std::clamp(s.micro_normal_strength, 0.0f, 1.5f);
    s.delight_strength = std::clamp(s.delight_strength, 0.0f, 1.0f);
    s.crystal_refract_strength = std::clamp(s.crystal_refract_strength, 0.0f, 1.5f);
    s.relink_ao_tint = std::clamp(s.relink_ao_tint, 0.0f, 1.0f);
    s.relink_shadow_tint = std::clamp(s.relink_shadow_tint, 0.0f, 1.0f);
    s.relink_shadow_sat = std::clamp(s.relink_shadow_sat, 0.8f, 1.6f);
    s.relink_terminator_sss = std::clamp(s.relink_terminator_sss, 0.0f, 1.5f);
    s.relink_rim_strength = std::clamp(s.relink_rim_strength, 0.0f, 1.5f);
    s.relink_rim_width = std::clamp(s.relink_rim_width, 0.5f, 4.0f);
    s.relink_rough_floor = std::clamp(s.relink_rough_floor, 0.04f, 0.75f);
    s.relink_metal_boost = std::clamp(s.relink_metal_boost, 0.5f, 2.5f);
    s.relink_black_lift = std::clamp(s.relink_black_lift, 0.0f, 0.01f);
    s.relink_char_light_couple = std::clamp(s.relink_char_light_couple, 0.0f, 1.5f);
    s.toon_protection = std::clamp(s.toon_protection, 0.0f, 1.0f);
    s.char_shadow_weight = std::clamp(s.char_shadow_weight, 0.0f, 1.0f);
    s.char_armor_spec = std::clamp(s.char_armor_spec, 0.5f, 2.0f);
    s.toon_grad_strength = std::clamp(s.toon_grad_strength, 0.0f, 1.0f);
    s.eye_strength = std::clamp(s.eye_strength, 0.0f, 1.5f);
    s.eye_ssr_strength = std::clamp(s.eye_ssr_strength, 0.0f, 2.0f);
    s.eye_depth_strength = std::clamp(s.eye_depth_strength, 0.0f, 2.0f);
    s.eye_lid_strength = std::clamp(s.eye_lid_strength, 0.0f, 2.0f);
    s.eye_sky_strength = std::clamp(s.eye_sky_strength, 0.0f, 2.0f);
    s.eye_layer_strength = std::clamp(s.eye_layer_strength, 0.0f, 2.0f);
    s.eye_highlight_strength = std::clamp(s.eye_highlight_strength, 0.0f, 2.0f);
    return s;
}

PbrDebugLive clamped_debug(PbrDebugLive s) {
    s.debug_view = std::clamp(s.debug_view, 0, 21);
    s.split_x = std::clamp(s.split_x, 0.0f, 1.0f);
    s.sim_sun_azim_offset = std::clamp(s.sim_sun_azim_offset, -180.0f, 180.0f);
    s.sun_azimuth = std::clamp(s.sun_azimuth, 0.0f, 6.2832f);
    s.sun_elevation = std::clamp(s.sun_elevation, 0.05f, 1.50f);
    s.toon_grad_day_override = std::clamp(s.toon_grad_day_override, -1.0f, 1.0f);
    return s;
}

// Look-dev presets serialize ONLY PbrLookDevLive (no legacy compat, no debug state, no WorldOverrideLive).
bool read_preset_file(const std::filesystem::path& path, PbrLookDevLive& out) {
    std::ifstream ifs(path, std::ios::binary);
    if (!ifs) return false;
    std::ostringstream ss;
    ss << ifs.rdbuf();
    const std::string text = ss.str();
    if (text.empty()) return false;

    PbrLookDevLive tmp = out;
    bool any = false;
    any |= parse_json_bool(text, "enabled", tmp.enabled);
    any |= parse_json_bool(text, "gtao_enable", tmp.gtao_enable);
    any |= parse_json_float(text, "gtao_strength", tmp.gtao_strength);
    any |= parse_json_float(text, "gtao_radius", tmp.gtao_radius);
    any |= parse_json_bool(text, "contact_shadows_enable", tmp.contact_shadows_enable);
    any |= parse_json_bool(text, "contact_shadows_full_res", tmp.contact_shadows_full_res);
    any |= parse_json_float(text, "contact_shadows_strength", tmp.contact_shadows_strength);
    any |= parse_json_float(text, "contact_shadows_length", tmp.contact_shadows_length);
    any |= parse_json_bool(text, "ssgi_enable", tmp.ssgi_enable);
    any |= parse_json_float(text, "ssgi_strength", tmp.ssgi_strength);
    any |= parse_json_float(text, "ssgi_saturation", tmp.ssgi_saturation);
    any |= parse_json_float(text, "ssgi_emissive_boost", tmp.ssgi_emissive_boost);
    any |= parse_json_bool(text, "ssr_enable", tmp.ssr_enable);
    any |= parse_json_float(text, "ssr_strength", tmp.ssr_strength);
    any |= parse_json_float(text, "ssr_max_roughness", tmp.ssr_max_roughness);
    any |= parse_json_bool(text, "temporal_denoise", tmp.temporal_denoise);
    any |= parse_json_bool(text, "temporal_motion_vectors", tmp.temporal_motion_vectors);
    any |= parse_json_bool(text, "auto_sun", tmp.auto_sun);
    any |= parse_json_bool(text, "ibl_enable", tmp.ibl_enable);
    any |= parse_json_float(text, "ibl_strength", tmp.ibl_strength);
    any |= parse_json_float(text, "wetness", tmp.wetness);
    any |= parse_json_bool(text, "point_light_pbr_enable", tmp.point_light_pbr_enable);
    any |= parse_json_float(text, "point_light_pbr_strength", tmp.point_light_pbr_strength);
    any |= parse_json_bool(text, "moon_enable", tmp.moon_enable);
    any |= parse_json_float(text, "moon_strength", tmp.moon_strength);
    any |= parse_json_bool(text, "skylight_enable", tmp.skylight_enable);
    any |= parse_json_float(text, "skylight_strength", tmp.skylight_strength);
    any |= parse_json_float(text, "shadow_contrast", tmp.shadow_contrast);
    any |= parse_json_bool(text, "atmo_enable", tmp.atmo_enable);
    any |= parse_json_float(text, "atmo_strength", tmp.atmo_strength);
    any |= parse_json_float(text, "atmo_density", tmp.atmo_density);
    any |= parse_json_float(text, "atmo_sun_halo", tmp.atmo_sun_halo);
    any |= parse_json_float(text, "atmo_start_dist", tmp.atmo_start_dist);
    any |= parse_json_float(text, "atmo_height_fog", tmp.atmo_height_fog);
    any |= parse_json_bool(text, "volumetric_enable", tmp.volumetric_enable);
    any |= parse_json_float(text, "volumetric_strength", tmp.volumetric_strength);
    any |= parse_json_float(text, "volumetric_density", tmp.volumetric_density);
    any |= parse_json_float(text, "volumetric_anisotropy", tmp.volumetric_anisotropy);
    any |= parse_json_float(text, "volumetric_pt_boost", tmp.volumetric_pt_boost);
    any |= parse_json_float(text, "volumetric_height_falloff", tmp.volumetric_height_falloff);
    any |= parse_json_bool(text, "world_detail_enable", tmp.world_detail_enable);
    any |= parse_json_float(text, "macro_variation", tmp.macro_variation);
    any |= parse_json_float(text, "micro_normal_strength", tmp.micro_normal_strength);
    any |= parse_json_float(text, "delight_strength", tmp.delight_strength);
    any |= parse_json_float(text, "crystal_refract_strength", tmp.crystal_refract_strength);
    any |= parse_json_bool(text, "relink_mode", tmp.relink_mode);
    any |= parse_json_float(text, "relink_ao_tint", tmp.relink_ao_tint);
    any |= parse_json_float(text, "relink_shadow_tint", tmp.relink_shadow_tint);
    any |= parse_json_float(text, "relink_shadow_sat", tmp.relink_shadow_sat);
    any |= parse_json_float(text, "relink_terminator_sss", tmp.relink_terminator_sss);
    any |= parse_json_float(text, "relink_rim_strength", tmp.relink_rim_strength);
    any |= parse_json_float(text, "relink_rim_width", tmp.relink_rim_width);
    any |= parse_json_float(text, "relink_rough_floor", tmp.relink_rough_floor);
    any |= parse_json_float(text, "relink_metal_boost", tmp.relink_metal_boost);
    any |= parse_json_float(text, "relink_black_lift", tmp.relink_black_lift);
    any |= parse_json_float(text, "relink_char_light_couple", tmp.relink_char_light_couple);
    any |= parse_json_float(text, "toon_protection", tmp.toon_protection);
    any |= parse_json_float(text, "char_shadow_weight", tmp.char_shadow_weight);
    any |= parse_json_float(text, "char_armor_spec", tmp.char_armor_spec);
    any |= parse_json_bool(text, "toon_grad_enable", tmp.toon_grad_enable);
    any |= parse_json_float(text, "toon_grad_strength", tmp.toon_grad_strength);
    any |= parse_json_bool(text, "toon_grad_dlc", tmp.toon_grad_dlc);
    any |= parse_json_bool(text, "eye_enable", tmp.eye_enable);
    any |= parse_json_float(text, "eye_strength", tmp.eye_strength);
    any |= parse_json_float(text, "eye_ssr_strength", tmp.eye_ssr_strength);
    any |= parse_json_float(text, "eye_depth_strength", tmp.eye_depth_strength);
    any |= parse_json_float(text, "eye_lid_strength", tmp.eye_lid_strength);
    any |= parse_json_float(text, "eye_sky_strength", tmp.eye_sky_strength);
    any |= parse_json_float(text, "eye_layer_strength", tmp.eye_layer_strength);
    any |= parse_json_float(text, "eye_highlight_strength", tmp.eye_highlight_strength);
    if (!any) return false;
    out = clamped_lookdev(tmp);
    return true;
}

bool write_preset_file(const std::filesystem::path& path, const PbrLookDevLive& s) {
    std::error_code ec;
    std::filesystem::create_directories(path.parent_path(), ec);
    const std::filesystem::path tmp = path.string() + ".tmp";
    FILE* f = std::fopen(tmp.string().c_str(), "w");
    if (!f) return false;
    std::fprintf(f,
        "{\n"
        "  \"enabled\": %s,\n"
        "  \"gtao_enable\": %s,\n"
        "  \"gtao_strength\": %.3f,\n"
        "  \"gtao_radius\": %.3f,\n"
        "  \"contact_shadows_enable\": %s,\n"
        "  \"contact_shadows_full_res\": %s,\n"
        "  \"contact_shadows_strength\": %.3f,\n"
        "  \"contact_shadows_length\": %.3f,\n"
        "  \"ssgi_enable\": %s,\n"
        "  \"ssgi_strength\": %.3f,\n"
        "  \"ssgi_saturation\": %.3f,\n"
        "  \"ssgi_emissive_boost\": %.3f,\n"
        "  \"ssr_enable\": %s,\n"
        "  \"ssr_strength\": %.3f,\n"
        "  \"ssr_max_roughness\": %.3f,\n"
        "  \"temporal_denoise\": %s,\n"
        "  \"temporal_motion_vectors\": %s,\n"
        "  \"auto_sun\": %s,\n"
        "  \"ibl_enable\": %s,\n"
        "  \"ibl_strength\": %.3f,\n"
        "  \"wetness\": %.3f,\n"
        "  \"point_light_pbr_enable\": %s,\n"
        "  \"point_light_pbr_strength\": %.3f,\n"
        "  \"moon_enable\": %s,\n"
        "  \"moon_strength\": %.3f,\n"
        "  \"skylight_enable\": %s,\n"
        "  \"skylight_strength\": %.3f,\n"
        "  \"shadow_contrast\": %.3f,\n"
        "  \"atmo_enable\": %s,\n"
        "  \"atmo_strength\": %.3f,\n"
        "  \"atmo_density\": %.3f,\n"
        "  \"atmo_sun_halo\": %.3f,\n"
        "  \"atmo_start_dist\": %.1f,\n"
        "  \"atmo_height_fog\": %.3f,\n"
        "  \"volumetric_enable\": %s,\n"
        "  \"volumetric_strength\": %.3f,\n"
        "  \"volumetric_density\": %.3f,\n"
        "  \"volumetric_anisotropy\": %.3f,\n"
        "  \"volumetric_pt_boost\": %.3f,\n"
        "  \"volumetric_height_falloff\": %.4f,\n"
        "  \"world_detail_enable\": %s,\n"
        "  \"macro_variation\": %.3f,\n"
        "  \"micro_normal_strength\": %.3f,\n"
        "  \"delight_strength\": %.3f,\n"
        "  \"crystal_refract_strength\": %.3f,\n"
        "  \"relink_mode\": %s,\n"
        "  \"relink_ao_tint\": %.3f,\n"
        "  \"relink_shadow_tint\": %.3f,\n"
        "  \"relink_shadow_sat\": %.3f,\n"
        "  \"relink_terminator_sss\": %.3f,\n"
        "  \"relink_rim_strength\": %.3f,\n"
        "  \"relink_rim_width\": %.3f,\n"
        "  \"relink_rough_floor\": %.3f,\n"
        "  \"relink_metal_boost\": %.3f,\n"
        "  \"relink_black_lift\": %.4f,\n"
        "  \"relink_char_light_couple\": %.3f,\n"
        "  \"toon_protection\": %.3f,\n"
        "  \"char_shadow_weight\": %.3f,\n"
        "  \"char_armor_spec\": %.3f,\n"
        "  \"toon_grad_enable\": %s,\n"
        "  \"toon_grad_strength\": %.3f,\n"
        "  \"toon_grad_dlc\": %s,\n"
        "  \"eye_enable\": %s,\n"
        "  \"eye_strength\": %.3f,\n"
        "  \"eye_ssr_strength\": %.3f,\n"
        "  \"eye_depth_strength\": %.3f,\n"
        "  \"eye_lid_strength\": %.3f,\n"
        "  \"eye_sky_strength\": %.3f,\n"
        "  \"eye_layer_strength\": %.3f,\n"
        "  \"eye_highlight_strength\": %.3f\n"
        "}\n",
        s.enabled ? "true" : "false",
        s.gtao_enable ? "true" : "false", s.gtao_strength, s.gtao_radius,
        s.contact_shadows_enable ? "true" : "false", s.contact_shadows_full_res ? "true" : "false",
        s.contact_shadows_strength, s.contact_shadows_length,
        s.ssgi_enable ? "true" : "false", s.ssgi_strength, s.ssgi_saturation, s.ssgi_emissive_boost,
        s.ssr_enable ? "true" : "false", s.ssr_strength, s.ssr_max_roughness,
        s.temporal_denoise ? "true" : "false", s.temporal_motion_vectors ? "true" : "false",
        s.auto_sun ? "true" : "false",
        s.ibl_enable ? "true" : "false", s.ibl_strength, s.wetness,
        s.point_light_pbr_enable ? "true" : "false", s.point_light_pbr_strength,
        s.moon_enable ? "true" : "false", s.moon_strength,
        s.skylight_enable ? "true" : "false", s.skylight_strength, s.shadow_contrast,
        s.atmo_enable ? "true" : "false", s.atmo_strength, s.atmo_density, s.atmo_sun_halo,
        s.atmo_start_dist, s.atmo_height_fog,
        s.volumetric_enable ? "true" : "false", s.volumetric_strength, s.volumetric_density,
        s.volumetric_anisotropy, s.volumetric_pt_boost, s.volumetric_height_falloff,
        s.world_detail_enable ? "true" : "false", s.macro_variation, s.micro_normal_strength,
        s.delight_strength, s.crystal_refract_strength,
        s.relink_mode ? "true" : "false", s.relink_ao_tint, s.relink_shadow_tint, s.relink_shadow_sat,
        s.relink_terminator_sss, s.relink_rim_strength, s.relink_rim_width,
        s.relink_rough_floor, s.relink_metal_boost, s.relink_black_lift, s.relink_char_light_couple,
        s.toon_protection, s.char_shadow_weight, s.char_armor_spec,
        s.toon_grad_enable ? "true" : "false", s.toon_grad_strength, s.toon_grad_dlc ? "true" : "false",
        s.eye_enable ? "true" : "false", s.eye_strength,
        s.eye_ssr_strength, s.eye_depth_strength, s.eye_lid_strength, s.eye_sky_strength,
        s.eye_layer_strength, s.eye_highlight_strength);
    std::fclose(f);
    std::filesystem::rename(tmp, path, ec);
    if (ec) {
        std::filesystem::remove(path, ec);
        std::filesystem::rename(tmp, path, ec);
    }
    return !ec;
}

struct PresetState {
    std::mutex mu;
    bool dir_inited = false;
    std::filesystem::path current_dir;
    char dir_buf[260] = {};
    bool have_mtime = false;
    std::filesystem::file_time_type last_mtime{};
    std::chrono::steady_clock::time_point last_poll{};
    std::string status_msg;
    bool status_err = false;
    std::vector<std::string> cached_files;
    double last_scan_s = -1e9;
    float bg_alpha = 0.72f;
    char save_name[64] = "my_preset";
};

PresetState& pst() {
    static PresetState s;
    return s;
}

void ensure_dir_init(PresetState& ps) {
    if (ps.dir_inited) return;
    ps.dir_inited = true;
    ps.current_dir = default_presets_dir();
    std::ifstream ifs(dir_config_path());
    if (ifs) {
        std::string line;
        if (std::getline(ifs, line)) {
            line = trim_copy(line);
            if (!line.empty()) ps.current_dir = std::filesystem::path(line);
        }
    }
    std::snprintf(ps.dir_buf, sizeof ps.dir_buf, "%s", ps.current_dir.string().c_str());
}

std::filesystem::path get_current_presets_dir() {
    PresetState& ps = pst();
    std::lock_guard<std::mutex> lk(ps.mu);
    ensure_dir_init(ps);
    return ps.current_dir;
}

void set_current_presets_dir(const std::filesystem::path& p) {
    PresetState& ps = pst();
    {
        std::lock_guard<std::mutex> lk(ps.mu);
        ps.dir_inited = true;
        ps.current_dir = p;
        ps.have_mtime = false;
        std::snprintf(ps.dir_buf, sizeof ps.dir_buf, "%s", p.string().c_str());
    }
    std::error_code ec;
    std::filesystem::create_directories(p, ec);
    std::filesystem::create_directories(dir_config_path().parent_path(), ec);
    std::ofstream ofs(dir_config_path(), std::ios::trunc);
    if (ofs) ofs << p.string() << "\n";
}

std::filesystem::path active_preset_path() {
    return get_current_presets_dir() / "active.json";
}

void sync_active_json(const PbrLookDevLive& s) {
    const std::filesystem::path p = active_preset_path();
    if (write_preset_file(p, s)) {
        std::error_code ec;
        auto mt = std::filesystem::last_write_time(p, ec);
        if (!ec) {
            std::lock_guard<std::mutex> lk(pst().mu);
            pst().last_mtime = mt;
            pst().have_mtime = true;
        }
    }
}

void refresh_preset_list(bool force) {
    const double now_s = ImGui::GetTime();
    PresetState& ps = pst();
    if (!force && now_s - ps.last_scan_s < 1.5) return;
    ps.last_scan_s = now_s;
    ps.cached_files.clear();
    std::error_code ec;
    const std::filesystem::path dir = get_current_presets_dir();
    if (!std::filesystem::exists(dir, ec)) return;
    for (const auto& entry : std::filesystem::directory_iterator(dir, ec)) {
        if (!entry.is_regular_file(ec)) continue;
        const std::filesystem::path fp = entry.path();
        if (fp.extension() != ".json") continue;
        const std::string stem = fp.stem().string();
        if (stem == "active") continue;
        ps.cached_files.push_back(stem);
    }
    std::sort(ps.cached_files.begin(), ps.cached_files.end());
}

PbrLookDevLive make_vivid_preset() {
    PbrLookDevLive s;
    s.enabled = true;
    s.relink_mode = false;
    s.auto_sun = true;
    s.ibl_enable = true;
    s.ibl_strength = 1.25f;
    s.wetness = 0.25f;
    s.skylight_enable = true;
    s.skylight_strength = 0.90f;
    s.shadow_contrast = 0.50f;
    s.atmo_enable = true;
    s.atmo_strength = 0.48f;
    s.atmo_density = 0.75f;
    s.atmo_sun_halo = 0.95f;
    s.atmo_start_dist = 60.0f;
    s.ssgi_enable = true;
    s.ssgi_strength = 1.65f;
    s.ssgi_saturation = 1.30f;
    s.ssr_enable = true;
    s.ssr_strength = 1.25f;
    s.ssr_max_roughness = 0.65f;
    s.gtao_enable = true;
    s.gtao_strength = 1.05f;
    s.gtao_radius = 1.50f;
    s.contact_shadows_enable = true;
    s.contact_shadows_strength = 0.75f;
    s.toon_protection = 0.75f;
    return s;
}

PbrLookDevLive make_soft_preset() {
    PbrLookDevLive s;
    s.enabled = true;
    s.relink_mode = false;
    s.auto_sun = true;
    s.ibl_enable = true;
    s.ibl_strength = 0.70f;
    s.wetness = 0.10f;
    s.skylight_enable = true;
    s.skylight_strength = 0.50f;
    s.shadow_contrast = 0.25f;
    s.atmo_enable = true;
    s.atmo_strength = 0.35f;
    s.atmo_density = 0.55f;
    s.atmo_sun_halo = 0.60f;
    s.ssgi_enable = true;
    s.ssgi_strength = 0.90f;
    s.ssgi_saturation = 1.05f;
    s.ssr_enable = true;
    s.ssr_strength = 0.70f;
    s.ssr_max_roughness = 0.45f;
    s.gtao_enable = true;
    s.gtao_strength = 0.75f;
    s.gtao_radius = 1.10f;
    s.contact_shadows_enable = true;
    s.contact_shadows_strength = 0.55f;
    s.toon_protection = 0.85f;
    return s;
}

PbrLookDevLive make_relink_preset() {
    PbrLookDevLive s;
    s.enabled = true;
    s.relink_mode = true;
    s.auto_sun = true;
    s.gtao_enable = true;
    s.gtao_strength = 0.45f;
    s.gtao_radius = 0.75f;
    s.contact_shadows_enable = true;
    s.contact_shadows_strength = 0.45f;
    s.contact_shadows_length = 0.06f;
    s.toon_protection = 0.85f;
    s.ssgi_enable = true;
    s.ssgi_strength = 0.60f;
    s.ssgi_saturation = 1.15f;
    s.ssr_enable = true;
    s.ssr_strength = 0.75f;
    s.ssr_max_roughness = 0.45f;
    s.ibl_enable = true;
    s.ibl_strength = 0.85f;
    s.wetness = 0.0f;
    s.skylight_enable = true;
    s.skylight_strength = 0.35f;
    s.shadow_contrast = 0.15f;
    s.atmo_enable = true;
    s.atmo_strength = 0.22f;
    s.atmo_density = 0.65f;
    s.atmo_sun_halo = 0.55f;
    s.atmo_start_dist = 70.0f;
    s.relink_ao_tint = 0.65f;
    s.relink_shadow_tint = 0.45f;
    s.relink_shadow_sat = 1.18f;
    s.relink_terminator_sss = 0.55f;
    s.relink_rim_strength = 0.60f;
    s.relink_rim_width = 2.0f;
    s.relink_rough_floor = 0.38f;
    s.relink_metal_boost = 1.40f;
    s.relink_black_lift = 0.0f;
    s.relink_char_light_couple = 0.75f;
    return s;
}

PbrLookDevLive make_relink_daylight_preset() {
    PbrLookDevLive s = make_relink_preset();
    s.gtao_strength = 0.40f;
    s.ssgi_strength = 0.70f;
    s.ssgi_saturation = 1.20f;
    s.ibl_strength = 0.95f;
    s.atmo_strength = 0.32f;
    s.atmo_sun_halo = 0.75f;
    s.relink_ao_tint = 0.75f;
    s.relink_shadow_tint = 0.55f;
    s.relink_shadow_sat = 1.24f;
    s.relink_terminator_sss = 0.68f;
    s.relink_rim_strength = 0.78f;
    s.relink_black_lift = 0.001f;
    return s;
}

// ---- Unified translucent widgets & glass cards -------------------------------------------------------------------------------------
float ui_scale() {
    return std::max(0.75f, ImGui::GetFontSize() / 16.0f);
}

bool ue_pill(const char* id, bool* v) {
    const float s = ui_scale();
    ImGui::PushID(id);
    const float sw_w = 34.0f * s;
    const float sw_h = 17.0f * s;
    const float row_h = std::max(ImGui::GetFrameHeight(), sw_h + 2.0f * s);
    const ImVec2 btn_p = ImGui::GetCursorScreenPos();
    ImGui::InvisibleButton("##pill", ImVec2(sw_w, row_h));
    const bool clicked = ImGui::IsItemClicked(0);
    const bool hovered = ImGui::IsItemHovered();
    if (clicked) *v = !*v;

    ImDrawList* dl = ImGui::GetWindowDrawList();
    const ImVec2 sw_pos(btn_p.x, btn_p.y + (row_h - sw_h) * 0.5f);
    const ImU32 track_col = *v
        ? (hovered ? IM_COL32(68, 214, 248, 240) : IM_COL32(42, 186, 224, 225))
        : (hovered ? IM_COL32(62, 72, 90, 220) : IM_COL32(42, 48, 62, 200));
    dl->AddRectFilled(sw_pos, ImVec2(sw_pos.x + sw_w, sw_pos.y + sw_h), track_col, sw_h * 0.5f);
    dl->AddRect(sw_pos, ImVec2(sw_pos.x + sw_w, sw_pos.y + sw_h), IM_COL32(150, 210, 235, 70), sw_h * 0.5f, 0, 1.0f);
    const float r = (sw_h - 4.0f * s) * 0.5f;
    const float kx = *v ? (sw_pos.x + sw_w - r - 2.0f * s) : (sw_pos.x + r + 2.0f * s);
    const float ky = sw_pos.y + sw_h * 0.5f;
    dl->AddCircleFilled(ImVec2(kx, ky), r, IM_COL32(245, 249, 255, 245));
    ImGui::PopID();
    return clicked;
}

bool ue_toggle(const char* id, const char* label, bool* v) {
    const float s = ui_scale();
    ImGui::PushID(id);
    const float orig_x = ImGui::GetCursorPosX();
    const float full_w = ImGui::GetContentRegionAvail().x;
    const float sw_w = 34.0f * s;

    ImGui::AlignTextToFramePadding();
    ImGui::TextUnformatted(label);
    ImGui::SameLine(0.0f, 0.0f);
    ImGui::SetCursorPosX(orig_x + full_w - sw_w);
    const bool clicked = ue_pill("##p", v);
    ImGui::PopID();
    return clicked;
}

bool ue_slider(const char* id, const char* label, float* v, float vmin, float vmax, float vdef, const char* fmt) {
    const float s = ui_scale();
    ImGui::PushID(id);
    const float orig_x = ImGui::GetCursorPosX();
    const float full_w = ImGui::GetContentRegionAvail().x;
    const float label_w = std::min(148.0f * s, full_w * 0.48f);
    const float slider_w = std::max(80.0f * s, full_w - label_w - 6.0f * s);

    ImGui::AlignTextToFramePadding();
    ImGui::TextUnformatted(label);
    ImGui::SameLine(0.0f, 0.0f);
    ImGui::SetCursorPosX(orig_x + full_w - slider_w);
    ImGui::SetNextItemWidth(slider_w);

    ImGui::PushStyleVar(ImGuiStyleVar_FrameRounding, 4.0f * s);
    ImGui::PushStyleVar(ImGuiStyleVar_GrabRounding, 4.0f * s);
    ImGui::PushStyleVar(ImGuiStyleVar_GrabMinSize, 10.0f * s);
    ImGui::PushStyleColor(ImGuiCol_FrameBg, ImVec4(0.11f, 0.15f, 0.22f, 0.85f));
    ImGui::PushStyleColor(ImGuiCol_FrameBgHovered, ImVec4(0.15f, 0.21f, 0.30f, 0.92f));
    ImGui::PushStyleColor(ImGuiCol_FrameBgActive, ImVec4(0.18f, 0.25f, 0.36f, 0.96f));
    ImGui::PushStyleColor(ImGuiCol_SliderGrab, ImVec4(0.30f, 0.78f, 0.96f, 0.95f));
    ImGui::PushStyleColor(ImGuiCol_SliderGrabActive, ImVec4(0.50f, 0.88f, 1.00f, 1.00f));

    bool changed = ImGui::SliderFloat("##s", v, vmin, vmax, fmt, ImGuiSliderFlags_AlwaysClamp);
    if (vmax > vmin && !ImGui::GetCurrentContext()->ActiveIdIsJustActivated) {
        const ImVec2 rmin = ImGui::GetItemRectMin();
        const ImVec2 rmax = ImGui::GetItemRectMax();
        const float t = std::clamp((*v - vmin) / (vmax - vmin), 0.0f, 1.0f);
        if (t > 0.01f) {
            ImGui::GetWindowDrawList()->AddRectFilled(
                ImVec2(rmin.x + 1.0f, rmax.y - 2.5f * s),
                ImVec2(rmin.x + (rmax.x - rmin.x - 2.0f) * t, rmax.y - 1.0f),
                IM_COL32(72, 200, 245, 190), 1.5f);
        }
    }
    if (ImGui::IsItemHovered() && ImGui::IsMouseClicked(ImGuiMouseButton_Right)) {
        *v = vdef;
        changed = true;
    }
    if (ImGui::IsItemHovered(ImGuiHoveredFlags_DelayShort)) {
        ImGui::SetTooltip("默认: %.2f | 右键恢复默认 · Ctrl+点击直接输入", vdef);
    }

    ImGui::PopStyleColor(5);
    ImGui::PopStyleVar(3);
    ImGui::PopID();
    return changed;
}

// Translucent card container. Always pair with ue_card_end() regardless of return value.
bool ue_card_begin(const char* id, const char* title, const char* subtitle, bool* toggle, bool* changed, float bg_alpha) {
    const float s = ui_scale();
    const float card_a = std::clamp(bg_alpha * 0.62f + 0.14f, 0.22f, 0.88f);
    ImGui::PushStyleVar(ImGuiStyleVar_ChildRounding, 7.0f * s);
    ImGui::PushStyleVar(ImGuiStyleVar_WindowPadding, ImVec2(10.0f * s, 7.0f * s));
    ImGui::PushStyleColor(ImGuiCol_ChildBg, ImVec4(0.055f, 0.085f, 0.135f, card_a));
    ImGui::PushStyleColor(ImGuiCol_Border, ImVec4(0.32f, 0.74f, 0.94f, (toggle && !*toggle) ? 0.16f : 0.34f));

    ImGui::BeginChild(id, ImVec2(0.0f, 0.0f),
                      ImGuiChildFlags_Borders | ImGuiChildFlags_AutoResizeY,
                      ImGuiWindowFlags_NoScrollbar | ImGuiWindowFlags_NoScrollWithMouse);

    const float orig_x = ImGui::GetCursorPosX();
    const float full_w = ImGui::GetContentRegionAvail().x;
    const bool active = (!toggle || *toggle);
    ImGui::AlignTextToFramePadding();
    ImGui::TextColored(active ? ImVec4(0.68f, 0.90f, 1.0f, 1.0f) : ImVec4(0.60f, 0.66f, 0.75f, 0.85f), "%s", title);

    if (toggle) {
        const float sw_w = 34.0f * s;
        ImGui::SameLine(0.0f, 0.0f);
        ImGui::SetCursorPosX(orig_x + full_w - sw_w);
        if (ue_pill("##card_sw", toggle) && changed) *changed = true;
    }

    const bool open_body = (!toggle || *toggle);
    if (open_body && subtitle && subtitle[0]) {
        ImGui::TextDisabled("%s", subtitle);
    }
    if (open_body) {
        ImGui::Separator();
    }
    return open_body;
}

void ue_card_end() {
    ImGui::EndChild();
    ImGui::PopStyleColor(2);
    ImGui::PopStyleVar(2);
    ImGui::Spacing();
}

// Adaptive 1-column / 2-column grid for cards inside a scrollable tab pane.
struct CardGrid {
    bool two_col = false;
    int col = 0;

    void begin(float s) {
        two_col = ImGui::GetContentRegionAvail().x >= 720.0f * s;
        col = 0;
        if (two_col) {
            ImGui::BeginTable("##card_grid", 2, ImGuiTableFlags_SizingStretchSame);
        }
    }
    void next() {
        if (!two_col) return;
        ImGui::TableNextColumn();
        ++col;
    }
    void end() {
        if (two_col) ImGui::EndTable();
    }
};

// ---- 5 Tabs ------------------------------------------------------------------------------------------------------------------------
void draw_tab_overview(PbrLookDevLive& look, bool& look_chg, PresetState& ps, float s, float alpha) {
    CardGrid grid;
    grid.begin(s);

    // Card 1: Built-in Look-Dev presets
    grid.next();
    if (ue_card_begin("##c_builtin", "内置画风预设 (Look-Dev)", "只切换 PBR 光影与角色画风，不改动世界 LOD / CSM / 调试态", nullptr, nullptr, alpha)) {
        const float pbw = (ImGui::GetContentRegionAvail().x - 12.0f * s) / 3.0f;
        if (ImGui::Button("标准默认", ImVec2(pbw, 0))) {
            PbrLookDevLive def;
            def.enabled = true;
            look = def;
            look_chg = true;
            ps.status_err = false;
            ps.status_msg = "已切回默认画风参数";
        }
        ImGui::SameLine();
        if (ImGui::Button("通透光影+", ImVec2(pbw, 0))) {
            look = make_vivid_preset();
            look_chg = true;
            ps.status_err = false;
            ps.status_msg = "已应用「通透光影+」";
        }
        ImGui::SameLine();
        if (ImGui::Button("柔和写实", ImVec2(pbw, 0))) {
            look = make_soft_preset();
            look_chg = true;
            ps.status_err = false;
            ps.status_msg = "已应用「柔和写实」";
        }
        const float rbw = (ImGui::GetContentRegionAvail().x - 6.0f * s) / 2.0f;
        if (ImGui::Button("Relink 二次元", ImVec2(rbw, 0))) {
            look = make_relink_preset();
            look_chg = true;
            ps.status_err = false;
            ps.status_msg = "已应用「Relink 二次元」风格化预设";
        }
        ImGui::SameLine();
        if (ImGui::Button("Relink 清透日光", ImVec2(rbw, 0))) {
            look = make_relink_daylight_preset();
            look_chg = true;
            ps.status_err = false;
            ps.status_msg = "已应用「Relink 清透日光」预设";
        }
    }
    ue_card_end();

    // Card 2: External JSON presets & hot-reload
    grid.next();
    if (ue_card_begin("##c_json", "外置 JSON 预设与热重载", "仅序列化 PbrLookDevLive 画风字段", nullptr, nullptr, alpha)) {
        get_current_presets_dir();
        ImGui::TextDisabled("预设文件夹：");
        const float btn_apply_w = 46.0f * s;
        const float btn_def_w = 46.0f * s;
        ImGui::SetNextItemWidth(std::max(100.0f * s, ImGui::GetContentRegionAvail().x - btn_apply_w - btn_def_w - 12.0f * s));
        const bool enter_dir = ImGui::InputText("##preset_dir", ps.dir_buf, sizeof ps.dir_buf, ImGuiInputTextFlags_EnterReturnsTrue);
        ImGui::SameLine();
        if ((ImGui::Button("应用##dir", ImVec2(btn_apply_w, 0)) || enter_dir)) {
            const std::string trimmed = trim_copy(ps.dir_buf);
            if (!trimmed.empty()) {
                set_current_presets_dir(std::filesystem::path(trimmed));
                refresh_preset_list(true);
                ps.status_err = false;
                ps.status_msg = "已切换预设目录: " + trimmed;
            }
        }
        ImGui::SameLine();
        if (ImGui::Button("默认##dir", ImVec2(btn_def_w, 0))) {
            set_current_presets_dir(default_presets_dir());
            refresh_preset_list(true);
            ps.status_err = false;
            ps.status_msg = "已恢复默认预设目录";
        }

        const float btn_sl_w = 48.0f * s;
        ImGui::SetNextItemWidth(std::max(90.0f * s, ImGui::GetContentRegionAvail().x - btn_sl_w * 2.0f - 12.0f * s));
        ImGui::InputTextWithHint("##preset_name", "预设名 (如 gormott_day)", ps.save_name, sizeof ps.save_name);
        ImGui::SameLine();
        if (ImGui::Button("保存##p", ImVec2(btn_sl_w, 0))) {
            const std::string clean = sanitize_preset_name(ps.save_name);
            if (clean.empty()) {
                ps.status_err = true;
                ps.status_msg = "请输入有效预设名称";
            } else {
                const std::filesystem::path dst = get_current_presets_dir() / (clean + ".json");
                if (write_preset_file(dst, look)) {
                    std::snprintf(ps.save_name, sizeof ps.save_name, "%s", clean.c_str());
                    ps.status_err = false;
                    ps.status_msg = "已保存 " + clean + ".json";
                    refresh_preset_list(true);
                } else {
                    ps.status_err = true;
                    ps.status_msg = "保存失败: " + dst.string();
                }
            }
        }
        ImGui::SameLine();
        if (ImGui::Button("加载##p", ImVec2(btn_sl_w, 0))) {
            const std::string clean = sanitize_preset_name(ps.save_name);
            if (clean.empty()) {
                ps.status_err = true;
                ps.status_msg = "请输入或点选要加载的预设名";
            } else {
                const std::filesystem::path src = get_current_presets_dir() / (clean + ".json");
                PbrLookDevLive loaded = look;
                if (read_preset_file(src, loaded)) {
                    look = loaded;
                    look_chg = true;
                    ps.status_err = false;
                    ps.status_msg = "已加载 " + clean + ".json";
                } else {
                    ps.status_err = true;
                    ps.status_msg = "找不到或读取失败: " + clean + ".json";
                }
            }
        }

        refresh_preset_list(false);
        ImGui::AlignTextToFramePadding();
        ImGui::TextDisabled("目录内预设 (%zu)：", ps.cached_files.size());
        ImGui::SameLine();
        if (ImGui::SmallButton("刷新目录")) refresh_preset_list(true);

        if (ps.cached_files.empty()) {
            ImGui::TextDisabled("  (当前文件夹暂无 .json 预设，输入名称点「保存」即可)");
        } else {
            const float avail_x = ImGui::GetCursorPosX() + ImGui::GetContentRegionAvail().x;
            for (size_t i = 0; i < ps.cached_files.size(); ++i) {
                const std::string& name = ps.cached_files[i];
                if (i > 0) {
                    const float next_w = ImGui::CalcTextSize(name.c_str()).x + ImGui::GetStyle().FramePadding.x * 2.0f + 8.0f * s;
                    if (ImGui::GetItemRectMax().x - ImGui::GetWindowPos().x + ImGui::GetScrollX() + next_w < avail_x) {
                        ImGui::SameLine();
                    }
                }
                if (ImGui::SmallButton(name.c_str())) {
                    PbrLookDevLive loaded = look;
                    if (read_preset_file(get_current_presets_dir() / (name + ".json"), loaded)) {
                        look = loaded;
                        look_chg = true;
                        std::snprintf(ps.save_name, sizeof ps.save_name, "%s", name.c_str());
                        ps.status_err = false;
                        ps.status_msg = "已加载 " + name + ".json";
                    }
                }
            }
        }

        if (ImGui::Button("导出当前到 active.json (供外部热编辑)", ImVec2(-1.0f, 0))) {
            sync_active_json(look);
            ps.status_err = false;
            ps.status_msg = "已写入 active.json (修改即实时生效)";
        }

        if (!ps.status_msg.empty()) {
            ImGui::TextColored(ps.status_err ? ImVec4(1.0f, 0.55f, 0.35f, 1.0f) : ImVec4(0.45f, 0.88f, 1.0f, 1.0f),
                               "%s", ps.status_msg.c_str());
        }
    }
    ue_card_end();

    // Card 3: Live engine light telemetry (read-only)
    grid.next();
    if (ue_card_begin("##c_light_tel", "引擎实景光源状态 (只读)", nullptr, nullptr, nullptr, alpha)) {
        const PbrLightSnapshot ls = pbr_light_snapshot();
        if (ls.valid) {
            const float horiz = std::hypot(ls.sun_dir_ws[0], ls.sun_dir_ws[2]);
            const float pitch = std::atan2(ls.sun_dir_ws[1], horiz) * 57.2957795f;
            const float azim = std::atan2(ls.sun_dir_ws[2], ls.sun_dir_ws[0]) * 57.2957795f;
            const char* sun_label = ls.sun_simulated
                ? (ls.sun_active ? "模拟昼夜太阳" : "模拟昼夜月亮")
                : (ls.sun_active ? "太阳/主光" : "无直射太阳(洞穴/室内)");
            if (ls.has_time_of_day) {
                const int tod_mins = static_cast<int>(ls.time_of_day * 1440.0f) % 1440;
                ImGui::TextColored(ls.sun_active ? ImVec4(1.0f, 0.88f, 0.45f, 1.0f) : ImVec4(0.62f, 0.72f, 0.90f, 1.0f),
                                   "%s (%02d:%02d) | 仰角 %.0f° 方位 %.0f°",
                                   sun_label, tod_mins / 60, tod_mins % 60, pitch, azim);
            } else {
                ImGui::TextColored(ls.sun_active ? ImVec4(1.0f, 0.88f, 0.45f, 1.0f) : ImVec4(0.62f, 0.72f, 0.90f, 1.0f),
                                   "%s | 仰角 %.0f° 方位 %.0f°", sun_label, pitch, azim);
            }
            ImGui::TextDisabled("主光 RGB(%.2f,%.2f,%.2f)×%.2f (直射 %.0f%%) | 环境 RGB(%.2f,%.2f,%.2f)",
                                ls.sun_color[0], ls.sun_color[1], ls.sun_color[2], ls.sun_intensity,
                                ls.sun_weight * 100.0f,
                                ls.ambient_color[0], ls.ambient_color[1], ls.ambient_color[2]);
            ImGui::TextDisabled("动态点光源: Top %u / 可见 %u / 总计 %u%s",
                                ls.point_light_count, ls.visible_point_lights, ls.total_point_lights,
                                ls.has_secondary_dir ? " | 含副方向光" : "");
            if (ls.has_secondary_dir) {
                const float sec_horiz = std::hypot(ls.sec_dir_ws[0], ls.sec_dir_ws[2]);
                const float sec_pitch = std::atan2(ls.sec_dir_ws[1], sec_horiz) * 57.2957795f;
                const float sec_azim = std::atan2(ls.sec_dir_ws[2], ls.sec_dir_ws[0]) * 57.2957795f;
                ImGui::TextDisabled("副方向光: 仰角 %.0f° 方位 %.0f° | RGB(%.2f,%.2f,%.2f)",
                                    sec_pitch, sec_azim, ls.sec_color[0], ls.sec_color[1], ls.sec_color[2]);
            }
        } else {
            ImGui::TextDisabled("等待主渲染帧采样引擎光源...");
        }
    }
    ue_card_end();

    grid.end();
}

void draw_tab_lighting(PbrLookDevLive& look, bool& look_chg, float s, float alpha) {
    CardGrid grid;
    grid.begin(s);

    // Card 1: Sky IBL, wetness, Point lights & Night moon
    grid.next();
    if (ue_card_begin("##c_ibl", "Sky IBL · 点光源 · 月光", "环境反射与局部补光", nullptr, nullptr, alpha)) {
        if (ue_toggle("auto_sun", "自动追踪引擎太阳与天空方向", &look.auto_sun)) look_chg = true;
        if (ue_toggle("ibl_on", "Sky IBL 天光高光", &look.ibl_enable)) look_chg = true;
        if (look.ibl_enable) {
            if (ue_slider("ibl_str", "天光反射强度", &look.ibl_strength, 0.0f, 2.5f, 0.85f, "%.2f")) look_chg = true;
            if (ue_slider("wetness", "路面/岩石湿润度", &look.wetness, 0.0f, 1.0f, 0.15f, "%.2f")) look_chg = true;
        }
        if (ue_toggle("pt_pbr_on", "动态点光源 PBR (Top-8)", &look.point_light_pbr_enable)) look_chg = true;
        if (look.point_light_pbr_enable) {
            if (ue_slider("pt_pbr_str", "点光源 PBR 强度", &look.point_light_pbr_strength, 0.0f, 2.5f, 0.85f, "%.2f")) look_chg = true;
        }
        if (ue_toggle("moon_on", "野外夜间月光 (火把优先)", &look.moon_enable)) look_chg = true;
        if (look.moon_enable) {
            if (ue_slider("moon_str", "月光与月影强度", &look.moon_strength, 0.0f, 2.0f, 0.75f, "%.2f")) look_chg = true;
        }
    }
    ue_card_end();

    // Card 2: SSGI (including emissive bounce boost moved from World Detail)
    grid.next();
    if (ue_card_begin("##c_ssgi", "SSGI 全局光照 (间接光反弹)", "1-bounce 屏幕空间间接漫反射", &look.ssgi_enable, &look_chg, alpha)) {
        if (ue_slider("ssgi_str", "间接光强度", &look.ssgi_strength, 0.0f, 3.0f, 1.0f, "%.2f")) look_chg = true;
        if (ue_slider("ssgi_sat", "反光色彩饱和度", &look.ssgi_saturation, 0.0f, 2.0f, 1.15f, "%.2f")) look_chg = true;
        if (ue_slider("ssgi_em", "自发光反弹提权 (荧光/灯/水晶)", &look.ssgi_emissive_boost, 0.0f, 2.50f, 0.85f, "%.2f")) look_chg = true;
    }
    ue_card_end();

    // Card 3: SSR
    grid.next();
    if (ue_card_begin("##c_ssr", "SSR 屏幕空间反射", "水面/金属/潮湿表面实时反射", &look.ssr_enable, &look_chg, alpha)) {
        if (ue_slider("ssr_str", "反射强度", &look.ssr_strength, 0.0f, 2.0f, 0.85f, "%.2f")) look_chg = true;
        if (ue_slider("ssr_r", "最大粗糙度阈值", &look.ssr_max_roughness, 0.10f, 0.95f, 0.55f, "%.2f")) look_chg = true;
    }
    ue_card_end();

    // Card 4: XeGTAO
    grid.next();
    if (ue_card_begin("##c_gtao", "XeGTAO 环境光遮蔽", "几何缝隙与接触暗部遮蔽", &look.gtao_enable, &look_chg, alpha)) {
        if (ue_slider("gtao_str", "AO 压暗强度", &look.gtao_strength, 0.0f, 2.0f, 0.85f, "%.2f")) look_chg = true;
        if (ue_slider("gtao_rad", "采样半径", &look.gtao_radius, 0.2f, 4.0f, 1.2f, "%.1f m")) look_chg = true;
    }
    ue_card_end();

    // Card 5: Contact Shadows (no test sun sliders here anymore)
    grid.next();
    if (ue_card_begin("##c_cs", "屏幕空间接触阴影", "近距微阴影；测试太阳角已移至「诊断与实验」", &look.contact_shadows_enable, &look_chg, alpha)) {
        if (ue_toggle("cs_full_res", "全分辨率接触阴影 (关闭则半分辨率)", &look.contact_shadows_full_res)) look_chg = true;
        if (ue_slider("cs_str", "阴影强度", &look.contact_shadows_strength, 0.0f, 1.0f, 0.65f, "%.2f")) look_chg = true;
        if (ue_slider("cs_len", "射线步进长度", &look.contact_shadows_length, 0.02f, 0.25f, 0.08f, "%.2f")) look_chg = true;
    }
    ue_card_end();

    // Card 6: Skylighting & Atmospheric Scattering (including height fog moved from World Detail)
    grid.next();
    if (ue_card_begin("##c_atmo", "Skylighting & 大气散射", "天光立体反差、空气透视与高度雾", nullptr, nullptr, alpha)) {
        if (ue_toggle("sky_on", "Skylighting 反差", &look.skylight_enable)) look_chg = true;
        if (look.skylight_enable) {
            if (ue_slider("sky_str", "天光立体反差强度", &look.skylight_strength, 0.0f, 2.0f, 0.65f, "%.2f")) look_chg = true;
            if (ue_slider("shd_con", "暗部微对比度", &look.shadow_contrast, 0.0f, 1.0f, 0.35f, "%.2f")) look_chg = true;
        }
        if (ue_toggle("atmo_on", "大气散射与高度雾", &look.atmo_enable)) look_chg = true;
        if (look.atmo_enable) {
            if (ue_slider("atmo_str", "散射混合强度", &look.atmo_strength, 0.0f, 1.5f, 0.45f, "%.2f")) look_chg = true;
            if (ue_slider("atmo_den", "空气雾浓度", &look.atmo_density, 0.05f, 3.0f, 0.65f, "%.2f")) look_chg = true;
            if (ue_slider("atmo_start", "起雾起始距离", &look.atmo_start_dist, 10.0f, 200.0f, 55.0f, "%.0f m")) look_chg = true;
            if (ue_slider("atmo_halo", "太阳 Mie 光晕", &look.atmo_sun_halo, 0.0f, 2.5f, 0.75f, "%.2f")) look_chg = true;
            if (ue_slider("atmo_hfog", "世界高度雾增益", &look.atmo_height_fog, 0.0f, 2.00f, 0.55f, "%.2f")) look_chg = true;
        }
    }
    ue_card_end();

    // Card 7: 3D Froxel Volumetrics
    grid.next();
    if (ue_card_begin("##c_vol", "真 3D 体积光柱 (Froxel)", "160×90×64 视锥体体积散射", &look.volumetric_enable, &look_chg, alpha)) {
        if (ue_slider("vol_str", "体积光柱强度", &look.volumetric_strength, 0.0f, 2.0f, 0.75f, "%.2f")) look_chg = true;
        if (ue_slider("vol_den", "散射介质密度", &look.volumetric_density, 0.05f, 2.0f, 0.55f, "%.2f")) look_chg = true;
        if (ue_slider("vol_g", "前向各向异性 (Mie g)", &look.volumetric_anisotropy, 0.10f, 0.92f, 0.72f, "%.2f")) look_chg = true;
        if (ue_slider("vol_pt", "点光源体积光晕", &look.volumetric_pt_boost, 0.0f, 2.5f, 0.45f, "%.2f")) look_chg = true;
        if (ue_slider("vol_h", "低谷高度衰减率", &look.volumetric_height_falloff, 0.0f, 0.15f, 0.035f, "%.3f")) look_chg = true;
    }
    ue_card_end();

    // Card 8: Temporal Denoise
    grid.next();
    if (ue_card_begin("##c_temp", "时域降噪 (Temporal)", "GI/SSR 跨帧累积与方差钳位", &look.temporal_denoise, &look_chg, alpha)) {
        if (ue_toggle("temp_mv", "动态运动矢量重投影 (gtVelocity)", &look.temporal_motion_vectors)) look_chg = true;
    }
    ue_card_end();

    // Card 9: World Micro-Detail (purified)
    grid.next();
    if (ue_card_begin("##c_wd", "大世界表面微观质感", "地形破平铺、15m 微法线、去烘焙死光与水晶折射", &look.world_detail_enable, &look_chg, alpha)) {
        if (ue_slider("wd_macro", "地形宏观噪声 (破平铺)", &look.macro_variation, 0.0f, 1.50f, 0.55f, "%.2f")) look_chg = true;
        if (ue_slider("wd_micro", "15m 程序化微法线 (石/墙)", &look.micro_normal_strength, 0.0f, 1.50f, 0.50f, "%.2f")) look_chg = true;
        if (ue_slider("wd_delight", "温和去烘焙死光", &look.delight_strength, 0.0f, 1.00f, 0.40f, "%.2f")) look_chg = true;
        if (ue_slider("wd_crystal", "核心水晶菲涅尔微折射", &look.crystal_refract_strength, 0.0f, 1.50f, 0.75f, "%.2f")) look_chg = true;
    }
    ue_card_end();

    grid.end();
}

void draw_tab_character(PbrLookDevLive& look, bool& look_chg, float s, float alpha) {
    CardGrid grid;
    grid.begin(s);

    // Card 1: Relink Stylization
    grid.next();
    if (ue_card_begin("##c_relink", "Relink 二次元风格化", "厚涂冷阴影、暖交界线 SSS 与脆金属合成", &look.relink_mode, &look_chg, alpha)) {
        if (ue_slider("rl_ao_tint", "Tinted GTAO 冷色偏", &look.relink_ao_tint, 0.0f, 1.0f, 0.65f, "%.2f")) look_chg = true;
        if (ue_slider("rl_sh_tint", "暗部天光色相偏移", &look.relink_shadow_tint, 0.0f, 1.0f, 0.45f, "%.2f")) look_chg = true;
        if (ue_slider("rl_sh_sat", "暗部饱和度补偿", &look.relink_shadow_sat, 0.80f, 1.60f, 1.18f, "%.2f")) look_chg = true;
        if (ue_slider("rl_term_sss", "角色交界线暖 SSS", &look.relink_terminator_sss, 0.0f, 1.50f, 0.55f, "%.2f")) look_chg = true;
        if (ue_slider("rl_rim_str", "角色深度边缘光强度", &look.relink_rim_strength, 0.0f, 1.50f, 0.60f, "%.2f")) look_chg = true;
        if (ue_slider("rl_rim_w", "边缘光基准宽度", &look.relink_rim_width, 0.5f, 4.0f, 2.0f, "%.1f px")) look_chg = true;
        if (ue_slider("rl_rough_fl", "非金属粗糙度下限", &look.relink_rough_floor, 0.04f, 0.75f, 0.38f, "%.2f")) look_chg = true;
        if (ue_slider("rl_metal", "脆金属镜面/IBL 增益", &look.relink_metal_boost, 0.50f, 2.50f, 1.40f, "%.2f")) look_chg = true;
        if (ue_slider("rl_black", "插画空气感黑位抬升", &look.relink_black_lift, 0.0f, 0.010f, 0.0f, "%.4f")) look_chg = true;
        if (ue_slider("rl_char_cpl", "角色光影环境融入", &look.relink_char_light_couple, 0.0f, 1.50f, 0.75f, "%.2f")) look_chg = true;
    }
    ue_card_end();

    // Card 2: Base Character Protection (independent of relink_mode)
    grid.next();
    if (ue_card_begin("##c_char_base", "角色基础保护与材质权重", "无论是否启用 Relink 均对角色 (MatID=2) 生效", nullptr, nullptr, alpha)) {
        if (ue_slider("toon_prot", "面部/肤色卡通保护", &look.toon_protection, 0.0f, 1.0f, 0.75f, "%.2f")) look_chg = true;
        if (ue_slider("char_shw_w", "角色服饰/脚底接触影权重", &look.char_shadow_weight, 0.0f, 1.0f, 0.70f, "%.2f")) look_chg = true;
        if (ue_slider("char_arm_sp", "角色金属护甲/武器高光增益", &look.char_armor_spec, 0.5f, 2.0f, 1.25f, "%.2fx")) look_chg = true;
    }
    ue_card_end();

    // Card 3: Official ToonGrad
    grid.next();
    if (ue_card_begin("##c_toongrad", "官方卡通渐变 (XC2 ToonGrad)", "采样玩家 romfs 内的 512×256 日/夜渐变表", &look.toon_grad_enable, &look_chg, alpha)) {
        if (pbr_toon_grad_available()) {
            ImGui::TextDisabled("状态：已加载官方 toon_grad 四表");
        } else {
            ImGui::TextDisabled("状态：未加载（romfs 无可解析的 bf2 归档）");
        }
        if (ue_slider("tg_str", "渐变强度 (替换手搓二分)", &look.toon_grad_strength, 0.0f, 1.0f, 0.60f, "%.2f")) look_chg = true;
        if (ue_toggle("tg_dlc", "使用 DLC 渐变表 (toon_dlc_grad)", &look.toon_grad_dlc)) look_chg = true;
        ImGui::TextDisabled("昼夜覆盖与实验反照率乘算位于「诊断与实验」Tab");
    }
    ue_card_end();

    // Card 4: Eye Shading 4.5d
    grid.next();
    if (ue_card_begin("##c_eye", "角色眼部着色 4.5d (XC3 近似)", "命中条件: toon 行 == 1 且 MatID == 2 (视图 21)", &look.eye_enable, &look_chg, alpha)) {
        if (ue_slider("eye_str", "眼部总强度", &look.eye_strength, 0.0f, 1.5f, 1.0f, "%.2f")) look_chg = true;
        if (ue_slider("eye_layer", "瞳孔 / 虹膜层次 (limbal)", &look.eye_layer_strength, 0.0f, 2.0f, 0.70f, "%.2f")) look_chg = true;
        if (ue_slider("eye_hl", "高光强度 (catchlight)", &look.eye_highlight_strength, 0.0f, 2.0f, 1.00f, "%.2f")) look_chg = true;
        if (ue_slider("eye_ssr", "环境反射 (低值防发灰)", &look.eye_ssr_strength, 0.0f, 2.0f, 0.15f, "%.2f")) look_chg = true;
        if (ue_slider("eye_sky", "天空反光", &look.eye_sky_strength, 0.0f, 2.0f, 0.20f, "%.2f")) look_chg = true;
        if (ue_slider("eye_depth", "虹膜折射 / limbal 边缘", &look.eye_depth_strength, 0.0f, 2.0f, 0.60f, "%.2f")) look_chg = true;
        if (ue_slider("eye_lid", "眼睑阴影 / 眼白暖 SSS", &look.eye_lid_strength, 0.0f, 2.0f, 0.50f, "%.2f")) look_chg = true;
    }
    ue_card_end();

    grid.end();
}

void draw_tab_world(WorldOverrideLive& world, bool& world_chg, float s, float alpha) {
    ImGui::TextColored(ImVec4(0.45f, 0.88f, 1.0f, 1.0f), "独立于 PBR 总开关，全局生效（WorldOverrideLive — 不随画风预设覆盖）");
    ImGui::Spacing();

    CardGrid grid;
    grid.begin(s);

    // Card 1: LOD & Shadow Distance
    grid.next();
    if (ue_card_begin("##c_lod", "世界 LOD 与植被视距", "实时修改 MPF 草地与阴影剔除距离（地图/模型 LOD 已由 [xc2] draw_distance 接管）", &world.lod_enable, &world_chg, alpha)) {
        if (ue_slider("grass_dist", "草地/植被视距", &world.grass_dist_scale, 0.50f, 4.00f, 1.60f, "%.2fx")) world_chg = true;
        if (ue_slider("world_lod", "地图/模型 LOD 距离（退役）", &world.world_lod_scale, 1.00f, 4.00f, 1.00f, "%.2fx")) world_chg = true;
        if (ue_toggle("shd_dist_on", "阴影缓存距离调节", &world.shadow_dist_enable)) world_chg = true;
        if (world.shadow_dist_enable) {
            if (ue_slider("shd_dist", "阴影距离倍率", &world.shadow_dist_scale, 0.50f, 2.50f, 1.00f, "%.2fx")) world_chg = true;
        }
    }
    ue_card_end();

    // Card 2: CSM Cascaded Shadows
    grid.next();
    if (ue_card_begin("##c_csm", "级联阴影 CSM 与软滤波", "2x=2048² / 4x=4096² · 人物聚焦建议 20–30 m", &world.csm_enable, &world_chg, alpha)) {
        if (ue_slider("csm_res", "Shadow Map 分辨率倍率", &world.csm_res_scale, 1.0f, 4.0f, 2.0f, "%.1fx")) world_chg = true;
        if (ue_toggle("csm_d32", "32-bit 浮点阴影深度 (D16→D32)", &world.csm_d32_depth)) world_chg = true;
        if (ue_toggle("shw_soft_on", "SunShadowMask 双边软阴影滤波", &world.shadow_soft_filter)) world_chg = true;
        if (world.shadow_soft_filter) {
            if (ue_slider("shw_soft_rad", "软阴影滤波半径", &world.shadow_soft_radius, 0.5f, 4.0f, 1.75f, "%.2f px")) world_chg = true;
        }
        if (ue_slider("csm_char", "角色阴影聚焦距离", &world.csm_char_dist, 10.0f, 100.0f, 25.0f, "%.0f m")) world_chg = true;
        if (ue_toggle("csm_true_sun", "真实太阳阴影角度 (早晚长影)", &world.csm_true_sun_angle)) world_chg = true;
        if (world.csm_true_sun_angle) {
            if (ue_slider("csm_min_pitch", "阴影最低仰角 (越小影越长)", &world.csm_min_sun_pitch, 10.0f, 75.0f, 18.0f, "%.0f°")) world_chg = true;
        }
        if (ue_slider("csm_dist", "场景级联切换距离", &world.csm_dist_scale, 1.00f, 2.50f, 1.50f, "%.2fx")) world_chg = true;
        if (ue_slider("csm_dbias", "Depth Bias 倍率", &world.csm_depth_bias, 0.25f, 3.00f, 1.00f, "%.2fx")) world_chg = true;
        if (ue_slider("csm_nbias", "Slope/Normal 偏移 Bias", &world.csm_normal_bias, 0.00f, 4.00f, 1.25f, "%.2f")) world_chg = true;
    }
    ue_card_end();

    // Card 3: Native Cloud Shadows & Sun Smooth Time
    grid.next();
    if (ue_card_begin("##c_cloud", "原生云影与昼夜平滑", "控制引擎原生云影及太阳方向平滑时间", nullptr, nullptr, alpha)) {
        if (ue_toggle("cloud_shw_ovr", "自然化云影流速与柔化", &world.cloud_shadow_override)) world_chg = true;
        if (world.cloud_shadow_override) {
            if (ue_slider("cloud_shw_spd", "云影飘动速度倍率", &world.cloud_shadow_speed, 0.0f, 2.0f, 0.25f, "%.2fx")) world_chg = true;
            if (ue_slider("cloud_shw_str", "云影压暗浓度倍率", &world.cloud_shadow_strength, 0.0f, 1.5f, 0.60f, "%.2fx")) world_chg = true;
            if (ue_slider("cloud_shw_scl", "云影云团尺度倍率", &world.cloud_shadow_scale, 0.5f, 3.0f, 1.50f, "%.2fx")) world_chg = true;
        }
        if (ue_slider("sun_smooth_time", "太阳/云影平滑时间", &world.sun_smooth_time, 0.0f, 4.0f, 1.2f, "%.2f s")) world_chg = true;
    }
    ue_card_end();

    grid.end();
}

void draw_tab_debug(PbrDebugLive& dbg, bool& dbg_chg, const PbrDiagSnapshot& diag, float s, float alpha) {
    static constexpr const char* kDbgItems[] = {
        "0  最终合成 (Final)",
        "1  Albedo 漫反射 (t8)",
        "2  视空间法线 (t10)",
        "3  粗糙度 (1 - Gloss)",
        "4  金属度 (t9.R)",
        "5  材质分类 (MatID)",
        "6  XeGTAO 遮蔽",
        "7  屏幕接触阴影",
        "8  线性深度",
        "9  SSGI 间接反弹光",
        "10 SSR 屏幕反射",
        "11 Sky IBL + 探针色卡",
        "12 大气散射与空气透视",
        "13 灰模校准 (Clay)",
        "14 全光源诊断 (Lights)",
        "15 阴影遮罩 (ShadowMask)",
        "16 点光源 PBR 贡献 (PtLight PBR)",
        "17 CSM 3D 对齐 (CSM Align)",
        "18 体积光柱 (Volumetric Froxel)",
        "19 官方卡通渐变 (ToonGrad)",
        "20 材质 flags 三合一 (Etc.a / &7 / toon 行)",
        "21 眼睛识别 (Eye mask)"
    };

    CardGrid grid;
    grid.begin(s);

    // Card 1: Debug View & 20-Layer Diag Pack
    grid.next();
    if (ue_card_begin("##c_dbg_view", "调试切片视图与诊断导图", "所有调试与实验项均不写入画风预设", nullptr, nullptr, alpha)) {
        const float orig_x = ImGui::GetCursorPosX();
        const float full_w = ImGui::GetContentRegionAvail().x;
        const float label_w = std::min(110.0f * s, full_w * 0.38f);
        const float combo_w = std::max(100.0f * s, full_w - label_w - 6.0f * s);
        ImGui::AlignTextToFramePadding();
        ImGui::TextUnformatted("切片视图");
        ImGui::SameLine(0.0f, 0.0f);
        ImGui::SetCursorPosX(orig_x + full_w - combo_w);
        ImGui::SetNextItemWidth(combo_w);
        if (ImGui::Combo("##dbg_view", &dbg.debug_view, kDbgItems, IM_ARRAYSIZE(kDbgItems))) {
            dbg_chg = true;
        }

        if (ImGui::Button("一键导出 20 层全量诊断图包 [Shift+F12]", ImVec2(-1.0f, 0.0f))) {
            pbr_request_diag_pack();
        }
        std::string done_dir;
        if (!pbr_diag_pack_tick(false, nullptr, &done_dir) && !done_dir.empty()) {
            ImGui::TextDisabled("最近导出: %s", done_dir.c_str());
        }
    }
    ue_card_end();

    // Card 2: Material Flags Histogram
    grid.next();
    if (ue_card_begin("##c_flags_hist", "材质 flags 诊断 (Etc.a 直方图)", "只读回读统计写 pbr_diag.json，不改画面", &dbg.flags_hist, &dbg_chg, alpha)) {
        if (!diag.etc_hist_valid) {
            ImGui::TextDisabled("等待样本（打开后约 1–2 秒刷新，需 G-Buffer 已捕获）");
        } else {
            const double total = (diag.etc_hist_w && diag.etc_hist_h)
                ? static_cast<double>(diag.etc_hist_w) * static_cast<double>(diag.etc_hist_h)
                : 1.0;
            ImGui::Text("%ux%u 第 %u 帧样本", diag.etc_hist_w, diag.etc_hist_h, diag.etc_hist_frames);
            ImGui::Text("flags&3: 0=%.1f%% 1=%.1f%% 2=%.1f%% 3=%.1f%%",
                        100.0 * diag.etc_matid_hist[0] / total, 100.0 * diag.etc_matid_hist[1] / total,
                        100.0 * diag.etc_matid_hist[2] / total, 100.0 * diag.etc_matid_hist[3] / total);
            ImGui::Text("flags&7: %.1f/%.1f/%.1f/%.1f/%.1f/%.1f/%.1f/%.1f%%",
                        100.0 * diag.etc_a7_hist[0] / total, 100.0 * diag.etc_a7_hist[1] / total,
                        100.0 * diag.etc_a7_hist[2] / total, 100.0 * diag.etc_a7_hist[3] / total,
                        100.0 * diag.etc_a7_hist[4] / total, 100.0 * diag.etc_a7_hist[5] / total,
                        100.0 * diag.etc_a7_hist[6] / total, 100.0 * diag.etc_a7_hist[7] / total);
            if (diag.etc_pair_count > 0) {
                ImGui::Text("最多一对: flags=0x%02X / toon 行 %u (%.1f%%)",
                            diag.etc_pair_a[0], diag.etc_pair_b[0], 100.0 * diag.etc_pair_n[0] / total);
            }
        }
    }
    ue_card_end();

    // Card 3: Experimental Overrides
    grid.next();
    if (ue_card_begin("##c_exp", "实验性覆写 (仅调试对比)", "太阳轨迹、手动测试角与 ToonGrad 日夜/反照率覆写", nullptr, nullptr, alpha)) {
        if (ue_toggle("sim_sun_arc", "模拟真实昼夜太阳轨迹 (按时钟东升西落)", &dbg.sim_sun_arc)) dbg_chg = true;
        if (dbg.sim_sun_arc) {
            if (ue_slider("sim_sun_azim", "太阳轨迹方位偏移", &dbg.sim_sun_azim_offset, -180.0f, 180.0f, 0.0f, "%.0f°")) dbg_chg = true;
        }
        ImGui::Separator();
        ImGui::TextDisabled("手动测试太阳角 (仅关闭「自动追踪引擎太阳」时生效):");
        if (ue_slider("cs_az", "测试太阳方位角", &dbg.sun_azimuth, 0.0f, 6.28f, 0.65f, "%.2f")) dbg_chg = true;
        if (ue_slider("cs_el", "测试太阳仰角", &dbg.sun_elevation, 0.05f, 1.50f, 0.70f, "%.2f")) dbg_chg = true;
        ImGui::Separator();
        if (ue_toggle("tg_albedo", "ToonGrad 官方位置：只乘反照率 (实验)", &dbg.toon_grad_albedo)) dbg_chg = true;
        if (ue_slider("tg_dayw", "ToonGrad 日/夜表覆盖 (-1 = 跟随太阳)", &dbg.toon_grad_day_override, -1.0f, 1.0f, -1.0f, "%.2f")) dbg_chg = true;
    }
    ue_card_end();

    grid.end();
}

}  // namespace

void pbr_overlay_tick_hotreload() {
    PresetState& ps = pst();
    const auto now = std::chrono::steady_clock::now();
    {
        std::lock_guard<std::mutex> lk(ps.mu);
        if (ps.last_poll.time_since_epoch().count() != 0 &&
            std::chrono::duration_cast<std::chrono::milliseconds>(now - ps.last_poll).count() < 500) {
            return;
        }
        ps.last_poll = now;
    }

    const std::filesystem::path p = active_preset_path();
    std::error_code ec;
    if (!std::filesystem::exists(p, ec)) return;
    const auto mt = std::filesystem::last_write_time(p, ec);
    if (ec) return;

    bool should_load = false;
    {
        std::lock_guard<std::mutex> lk(ps.mu);
        if (!ps.have_mtime || mt != ps.last_mtime) {
            ps.last_mtime = mt;
            ps.have_mtime = true;
            should_load = true;
        }
    }
    if (!should_load) return;

    PbrLookDevLive cur = pbr_lookdev_live();
    if (read_preset_file(p, cur)) {
        set_pbr_lookdev_live(cur);
        NXLOG_I(kTag, "hot-reloaded LookDev preset from %s", p.string().c_str());
    }
}

void pbr_overlay_draw(bool* open, uint32_t viewport_w, uint32_t viewport_h, float fps) {
    if (open && !*open) return;

    const float s = ui_scale();
    const float W = static_cast<float>(std::max(1u, viewport_w));
    const float H = static_cast<float>(std::max(1u, viewport_h));
    const float win_w = std::clamp(W * 0.24f, 380.0f * s, 460.0f * s);
    const float win_h = std::min(H - 48.0f * s, 840.0f * s);

    ImGui::SetNextWindowPos(ImVec2(W - win_w - 16.0f * s, 24.0f * s), ImGuiCond_FirstUseEver);
    ImGui::SetNextWindowSize(ImVec2(win_w, win_h), ImGuiCond_FirstUseEver);
    ImGui::SetNextWindowSizeConstraints(ImVec2(340.0f * s, 280.0f * s), ImVec2(980.0f * s, H - 24.0f * s));

    PresetState& ps = pst();
    ImGui::PushStyleVar(ImGuiStyleVar_WindowRounding, 9.0f * s);
    ImGui::PushStyleVar(ImGuiStyleVar_WindowPadding, ImVec2(11.0f * s, 9.0f * s));
    ImGui::PushStyleVar(ImGuiStyleVar_ItemSpacing, ImVec2(6.0f * s, 5.0f * s));
    ImGui::PushStyleVar(ImGuiStyleVar_FramePadding, ImVec2(6.0f * s, 3.0f * s));
    ImGui::PushStyleColor(ImGuiCol_WindowBg, ImVec4(0.030f, 0.048f, 0.080f, ps.bg_alpha));
    ImGui::PushStyleColor(ImGuiCol_Border, ImVec4(0.34f, 0.78f, 0.98f, 0.42f));
    ImGui::PushStyleColor(ImGuiCol_TitleBg, ImVec4(0.045f, 0.075f, 0.125f, std::min(0.95f, ps.bg_alpha + 0.15f)));
    ImGui::PushStyleColor(ImGuiCol_TitleBgActive, ImVec4(0.055f, 0.105f, 0.175f, std::min(0.96f, ps.bg_alpha + 0.18f)));
    ImGui::PushStyleColor(ImGuiCol_Tab, ImVec4(0.07f, 0.13f, 0.21f, 0.72f));
    ImGui::PushStyleColor(ImGuiCol_TabHovered, ImVec4(0.16f, 0.34f, 0.50f, 0.88f));
    ImGui::PushStyleColor(ImGuiCol_TabSelected, ImVec4(0.18f, 0.42f, 0.62f, 0.94f));
    ImGui::PushStyleColor(ImGuiCol_Button, ImVec4(0.12f, 0.21f, 0.32f, 0.78f));
    ImGui::PushStyleColor(ImGuiCol_ButtonHovered, ImVec4(0.20f, 0.40f, 0.58f, 0.90f));
    ImGui::PushStyleColor(ImGuiCol_ButtonActive, ImVec4(0.26f, 0.54f, 0.76f, 0.95f));
    ImGui::PushStyleColor(ImGuiCol_CheckMark, ImVec4(0.35f, 0.85f, 1.0f, 1.0f));

    bool keep_open = open ? *open : true;
    const ImGuiWindowFlags wflags = ImGuiWindowFlags_NoSavedSettings | ImGuiWindowFlags_NoCollapse;
    if (ImGui::Begin("画面增强与实时调光  [End]###pbr_tuner_overlay", &keep_open, wflags)) {
        PbrLookDevLive look = pbr_lookdev_live();
        WorldOverrideLive world = world_override_live();
        PbrDebugLive dbg = pbr_debug_live();
        const PbrDiagSnapshot diag = pbr_diag_snapshot();
        bool look_chg = false;
        bool world_chg = false;
        bool dbg_chg = false;

        // Compact top bar line 1: runtime status + panel alpha
        const char* cam_name = diag.cam_source == 2 ? "GfInfo" : diag.cam_source == 1 ? "UBO" : "Fallback";
        ImGui::AlignTextToFramePadding();
        ImGui::TextColored(look.enabled ? ImVec4(0.35f, 0.92f, 0.75f, 1.0f) : ImVec4(0.65f, 0.68f, 0.74f, 1.0f),
                           "%s", look.enabled ? "● 运行" : "○ 暂停");
        ImGui::SameLine();
        ImGui::TextDisabled("| %ux%u | %.0ffps | %s",
                            diag.scene_w ? diag.scene_w : viewport_w,
                            diag.scene_h ? diag.scene_h : viewport_h,
                            fps, cam_name);
        {
            const float aw = 78.0f * s;
            ImGui::SameLine(0.0f, 0.0f);
            ImGui::SetCursorPosX(ImGui::GetCursorPosX() + std::max(0.0f, ImGui::GetContentRegionAvail().x - aw));
            ImGui::SetNextItemWidth(aw);
            ImGui::SliderFloat("##bg_a", &ps.bg_alpha, 0.25f, 0.95f, "透明 %.2f", ImGuiSliderFlags_AlwaysClamp);
        }

        // Compact top bar line 2: PBR master toggle + quick A/B split
        if (ue_toggle("m_enable", "PBR 渲染管线总开关", &look.enabled)) look_chg = true;
        {
            const float avail = ImGui::GetContentRegionAvail().x;
            const float bw = 58.0f * s;
            if (ImGui::Button("原版 0%", ImVec2(bw, 0))) { dbg.split_x = 0.0f; dbg_chg = true; }
            ImGui::SameLine();
            if (ImGui::Button("对半 50%", ImVec2(bw, 0))) { dbg.split_x = 0.5f; dbg_chg = true; }
            ImGui::SameLine();
            if (ImGui::Button("增强 100%", ImVec2(bw, 0))) { dbg.split_x = 1.0f; dbg_chg = true; }
            ImGui::SameLine();
            const float sl_w = std::max(60.0f * s, avail - bw * 3.0f - 18.0f * s);
            ImGui::SetNextItemWidth(sl_w);
            if (ImGui::SliderFloat("##split_top", &dbg.split_x, 0.0f, 1.0f, "A/B %.2f", ImGuiSliderFlags_AlwaysClamp)) {
                dbg_chg = true;
            }
        }

        ImGui::Spacing();
        const float footer_h = ImGui::GetFrameHeightWithSpacing() + 4.0f * s;
        if (ImGui::BeginTabBar("##end_tabs", ImGuiTabBarFlags_None)) {
            auto tab_body = [&](const char* id, auto&& fn) {
                if (ImGui::BeginChild(id, ImVec2(0.0f, -footer_h), ImGuiChildFlags_None)) {
                    fn();
                }
                ImGui::EndChild();
                ImGui::EndTabItem();
            };

            if (ImGui::BeginTabItem("概览与预设")) {
                tab_body("##pane_ov", [&] { draw_tab_overview(look, look_chg, ps, s, ps.bg_alpha); });
            }
            if (ImGui::BeginTabItem("光影与大气")) {
                tab_body("##pane_lt", [&] { draw_tab_lighting(look, look_chg, s, ps.bg_alpha); });
            }
            if (ImGui::BeginTabItem("角色与二次元")) {
                tab_body("##pane_ch", [&] { draw_tab_character(look, look_chg, s, ps.bg_alpha); });
            }
            if (ImGui::BeginTabItem("世界与阴影")) {
                tab_body("##pane_wd", [&] { draw_tab_world(world, world_chg, s, ps.bg_alpha); });
            }
            if (ImGui::BeginTabItem("诊断与实验")) {
                tab_body("##pane_db", [&] { draw_tab_debug(dbg, dbg_chg, diag, s, ps.bg_alpha); });
            }
            ImGui::EndTabBar();
        }

        ImGui::Separator();
        ImGui::TextDisabled("拖拽加宽自动双列 · 右键滑块重置 · Ctrl+点击输数字 · End 收起");

        if (look_chg) set_pbr_lookdev_live(clamped_lookdev(look));
        if (world_chg) set_world_override_live(clamped_world(world));
        if (dbg_chg) set_pbr_debug_live(clamped_debug(dbg));
    }
    ImGui::End();

    ImGui::PopStyleColor(11);
    ImGui::PopStyleVar(4);

    if (open) *open = keep_open;
}

namespace {

struct DiagPackStep {
    const char* filename;
    int view;
    float split_x;
};

constexpr DiagPackStep kDiagPackSteps[] = {
    {"00_vanilla.png", 0, 0.0f},
    {"01_final.png", 0, 1.0f},
    {"02_albedo.png", 1, 1.0f},
    {"03_normal.png", 2, 1.0f},
    {"04_roughness.png", 3, 1.0f},
    {"05_metalness.png", 4, 1.0f},
    {"06_matid.png", 5, 1.0f},
    {"07_gtao.png", 6, 1.0f},
    {"08_contact_shadow.png", 7, 1.0f},
    {"09_linear_depth.png", 8, 1.0f},
    {"10_ssgi.png", 9, 1.0f},
    {"11_ssr.png", 10, 1.0f},
    {"12_sky_ibl.png", 11, 1.0f},
    {"13_atmo.png", 12, 1.0f},
    {"14_clay.png", 13, 1.0f},
    {"15_lights.png", 14, 1.0f},
    {"16_shadow_mask.png", 15, 1.0f},
    {"17_ptlight_pbr.png", 16, 1.0f},
    {"18_csm_align.png", 17, 1.0f},
    {"19_volumetric.png", 18, 1.0f},
};

struct DiagPackState {
    std::mutex mu;
    bool pending_start = false;
    bool active = false;
    bool armed = false;
    int step = 0;
    std::filesystem::path out_dir;
    bool saved_enabled = true;
    PbrDebugLive saved_dbg{};
    std::string last_done_dir;
};

DiagPackState& dp_state() {
    static DiagPackState s;
    return s;
}

std::string json_escape_str(const char* raw) {
    if (!raw) return "";
    std::string out;
    for (const char* p = raw; *p; ++p) {
        const unsigned char ch = static_cast<unsigned char>(*p);
        if (ch == '"' || ch == '\\') {
            out.push_back('\\');
            out.push_back(static_cast<char>(ch));
        } else if (ch >= 0x20 && ch < 0x7f) {
            out.push_back(static_cast<char>(ch));
        }
    }
    return out;
}

void write_diag_pack_meta(const std::filesystem::path& dir, const char* ts_str,
                          const PbrLookDevLive& cfg, const WorldOverrideLive& wcfg,
                          const PbrDebugLive& dbg, const PbrLightSnapshot& ls,
                          const PbrDiagSnapshot& diag) {
    const std::filesystem::path p = dir / "meta.json";
    FILE* f = std::fopen(p.string().c_str(), "w");
    if (!f) return;
    const uint32_t n_pts = (std::min)(ls.point_light_count, PbrLightSnapshot::kMaxPointLights);
    std::fprintf(f,
        "{\n"
        "  \"timestamp\": \"%s\",\n"
        "  \"lookdev\": {\n"
        "    \"enabled\": %s,\n"
        "    \"relink_mode\": %s,\n"
        "    \"relink_char_light_couple\": %.3f,\n"
        "    \"toon_protection\": %.3f,\n"
        "    \"char_shadow_weight\": %.3f,\n"
        "    \"char_armor_spec\": %.3f,\n"
        "    \"gtao_strength\": %.3f,\n"
        "    \"contact_shadows_full_res\": %s,\n"
        "    \"contact_shadows_strength\": %.3f,\n"
        "    \"ssgi_strength\": %.3f,\n"
        "    \"ssr_strength\": %.3f,\n"
        "    \"ibl_strength\": %.3f,\n"
        "    \"skylight_strength\": %.3f,\n"
        "    \"shadow_contrast\": %.3f,\n"
        "    \"point_light_pbr_strength\": %.3f,\n"
        "    \"moon_enable\": %s,\n"
        "    \"moon_strength\": %.3f,\n"
        "    \"world_detail_enable\": %s,\n"
        "    \"temporal_motion_vectors\": %s,\n"
        "    \"macro_variation\": %.3f,\n"
        "    \"micro_normal_strength\": %.3f,\n"
        "    \"delight_strength\": %.3f,\n"
        "    \"ssgi_emissive_boost\": %.3f,\n"
        "    \"atmo_height_fog\": %.3f,\n"
        "    \"crystal_refract_strength\": %.3f,\n"
        "    \"volumetric_enable\": %s,\n"
        "    \"volumetric_strength\": %.3f,\n"
        "    \"volumetric_density\": %.3f,\n"
        "    \"volumetric_anisotropy\": %.3f,\n"
        "    \"volumetric_pt_boost\": %.3f,\n"
        "    \"volumetric_height_falloff\": %.4f,\n"
        "    \"toon_grad_enable\": %s,\n"
        "    \"toon_grad_strength\": %.3f,\n"
        "    \"toon_grad_dlc\": %s,\n"
        "    \"eye_enable\": %s,\n"
        "    \"eye_strength\": %.3f\n"
        "  },\n"
        "  \"world_override\": {\n"
        "    \"lod_enable\": %s,\n"
        "    \"grass_dist_scale\": %.2f,\n"
        "    \"world_lod_scale\": %.2f,\n"
        "    \"csm_enable\": %s,\n"
        "    \"csm_d32_depth\": %s,\n"
        "    \"shadow_soft_filter\": %s,\n"
        "    \"shadow_soft_radius\": %.2f,\n"
        "    \"csm_res_scale\": %.2f,\n"
        "    \"csm_char_dist\": %.1f,\n"
        "    \"csm_true_sun_angle\": %s,\n"
        "    \"csm_min_sun_pitch\": %.1f,\n"
        "    \"sun_smooth_time\": %.2f,\n"
        "    \"cloud_shadow_override\": %s,\n"
        "    \"cloud_shadow_speed\": %.2f,\n"
        "    \"cloud_shadow_strength\": %.2f,\n"
        "    \"cloud_shadow_scale\": %.2f\n"
        "  },\n"
        "  \"debug\": {\n"
        "    \"debug_view\": %d,\n"
        "    \"split_x\": %.3f,\n"
        "    \"sim_sun_arc\": %s,\n"
        "    \"sim_sun_azim_offset\": %.1f,\n"
        "    \"toon_grad_albedo\": %s,\n"
        "    \"toon_grad_day_override\": %.3f\n"
        "  },\n"
        "  \"light_snapshot\": {\n"
        "    \"valid\": %s,\n"
        "    \"sun_active\": %s,\n"
        "    \"sun_weight\": %.3f,\n"
        "    \"has_time_of_day\": %s,\n"
        "    \"time_of_day\": %.4f,\n"
        "    \"sun_simulated\": %s,\n"
        "    \"sun_dir_ws\": [%.4f, %.4f, %.4f],\n"
        "    \"sun_color\": [%.3f, %.3f, %.3f],\n"
        "    \"sun_intensity\": %.3f,\n"
        "    \"ambient_color\": [%.3f, %.3f, %.3f],\n"
        "    \"char_dir_ws\": [%.4f, %.4f, %.4f],\n"
        "    \"has_secondary_dir\": %s,\n"
        "    \"sec_dir_ws\": [%.4f, %.4f, %.4f],\n"
        "    \"sec_color\": [%.3f, %.3f, %.3f],\n"
        "    \"total_point_lights\": %u,\n"
        "    \"visible_point_lights\": %u,\n"
        "    \"point_light_count\": %u,\n"
        "    \"point_lights\": [\n",
        ts_str,
        cfg.enabled ? "true" : "false",
        cfg.relink_mode ? "true" : "false", cfg.relink_char_light_couple,
        cfg.toon_protection, cfg.char_shadow_weight, cfg.char_armor_spec,
        cfg.gtao_strength, cfg.contact_shadows_full_res ? "true" : "false", cfg.contact_shadows_strength,
        cfg.ssgi_strength, cfg.ssr_strength, cfg.ibl_strength, cfg.skylight_strength,
        cfg.shadow_contrast, cfg.point_light_pbr_strength,
        cfg.moon_enable ? "true" : "false", cfg.moon_strength,
        cfg.world_detail_enable ? "true" : "false",
        cfg.temporal_motion_vectors ? "true" : "false",
        cfg.macro_variation, cfg.micro_normal_strength, cfg.delight_strength,
        cfg.ssgi_emissive_boost, cfg.atmo_height_fog, cfg.crystal_refract_strength,
        cfg.volumetric_enable ? "true" : "false",
        cfg.volumetric_strength, cfg.volumetric_density, cfg.volumetric_anisotropy,
        cfg.volumetric_pt_boost, cfg.volumetric_height_falloff,
        cfg.toon_grad_enable ? "true" : "false", cfg.toon_grad_strength, cfg.toon_grad_dlc ? "true" : "false",
        cfg.eye_enable ? "true" : "false", cfg.eye_strength,
        wcfg.lod_enable ? "true" : "false", wcfg.grass_dist_scale, wcfg.world_lod_scale,
        wcfg.csm_enable ? "true" : "false", wcfg.csm_d32_depth ? "true" : "false",
        wcfg.shadow_soft_filter ? "true" : "false", wcfg.shadow_soft_radius,
        wcfg.csm_res_scale, wcfg.csm_char_dist,
        wcfg.csm_true_sun_angle ? "true" : "false", wcfg.csm_min_sun_pitch,
        wcfg.sun_smooth_time,
        wcfg.cloud_shadow_override ? "true" : "false",
        wcfg.cloud_shadow_speed, wcfg.cloud_shadow_strength, wcfg.cloud_shadow_scale,
        dbg.debug_view, dbg.split_x, dbg.sim_sun_arc ? "true" : "false", dbg.sim_sun_azim_offset,
        dbg.toon_grad_albedo ? "true" : "false", dbg.toon_grad_day_override,
        ls.valid ? "true" : "false", ls.sun_active ? "true" : "false", ls.sun_weight,
        ls.has_time_of_day ? "true" : "false", ls.time_of_day,
        ls.sun_simulated ? "true" : "false",
        ls.sun_dir_ws[0], ls.sun_dir_ws[1], ls.sun_dir_ws[2],
        ls.sun_color[0], ls.sun_color[1], ls.sun_color[2], ls.sun_intensity,
        ls.ambient_color[0], ls.ambient_color[1], ls.ambient_color[2],
        ls.char_dir_ws[0], ls.char_dir_ws[1], ls.char_dir_ws[2],
        ls.has_secondary_dir ? "true" : "false",
        ls.sec_dir_ws[0], ls.sec_dir_ws[1], ls.sec_dir_ws[2],
        ls.sec_color[0], ls.sec_color[1], ls.sec_color[2],
        ls.total_point_lights, ls.visible_point_lights, n_pts);
    for (uint32_t i = 0; i < n_pts; ++i) {
        const auto& pt = ls.point_lights[i];
        std::fprintf(f,
            "      {\"pos_ws\": [%.3f, %.3f, %.3f], \"radius\": %.2f, \"color\": [%.3f, %.3f, %.3f], \"intensity\": %.3f}%s\n",
            pt.pos_ws[0], pt.pos_ws[1], pt.pos_ws[2], pt.radius,
            pt.color[0], pt.color[1], pt.color[2], pt.intensity,
            (i + 1 < n_pts) ? "," : "");
    }
    std::fprintf(f,
        "    ]\n"
        "  },\n"
        "  \"diag_snapshot\": {\n"
        "    \"scene_w\": %u,\n"
        "    \"scene_h\": %u,\n"
        "    \"gbuf_w\": %u,\n"
        "    \"gbuf_h\": %u,\n"
        "    \"cam_source\": %d,\n"
        "    \"capture_trigger\": \"%s\",\n"
        "    \"tonemap_hash\": \"%s\",\n"
        "    \"last_skip\": \"%s\"\n"
        "  }\n"
        "}\n",
        diag.scene_w, diag.scene_h, diag.gbuf_w, diag.gbuf_h, diag.cam_source,
        json_escape_str(diag.capture_trigger).c_str(),
        json_escape_str(diag.tonemap_hash).c_str(),
        json_escape_str(diag.last_skip).c_str());
    std::fclose(f);
}

}  // namespace

void pbr_request_diag_pack() {
    DiagPackState& dp = dp_state();
    std::lock_guard<std::mutex> lk(dp.mu);
    if (!dp.active) dp.pending_start = true;
}

bool pbr_diag_pack_active() {
    DiagPackState& dp = dp_state();
    std::lock_guard<std::mutex> lk(dp.mu);
    return dp.active || dp.pending_start;
}

bool pbr_diag_pack_tick(bool capture_busy, std::string* out_shot_path, std::string* out_done_dir) {
    DiagPackState& dp = dp_state();
    std::lock_guard<std::mutex> lk(dp.mu);
    if (!dp.active && !dp.pending_start) {
        if (out_done_dir && !dp.last_done_dir.empty()) *out_done_dir = dp.last_done_dir;
        return false;
    }
    if (capture_busy) return true;

    if (!dp.active && dp.pending_start) {
        dp.pending_start = false;
        dp.active = true;
        dp.armed = true;
        dp.step = 0;

        PbrLookDevLive look = pbr_lookdev_live();
        dp.saved_enabled = look.enabled;
        dp.saved_dbg = pbr_debug_live();

        const std::time_t t = std::time(nullptr);
        std::tm tmv{};
        localtime_s(&tmv, &t);
        char ts[32];
        std::snprintf(ts, sizeof ts, "%04d%02d%02d-%02d%02d%02d",
                      tmv.tm_year + 1900, tmv.tm_mon + 1, tmv.tm_mday,
                      tmv.tm_hour, tmv.tm_min, tmv.tm_sec);
        dp.out_dir = std::filesystem::path("shots_pbr") / ts;
        std::error_code ec;
        std::filesystem::create_directories(dp.out_dir, ec);

        write_diag_pack_meta(dp.out_dir, ts, look, world_override_live(), dp.saved_dbg,
                             pbr_light_snapshot(), pbr_diag_snapshot());

        if (!look.enabled) {
            look.enabled = true;
            set_pbr_lookdev_live(look);
        }
        PbrDebugLive step_dbg = dp.saved_dbg;
        step_dbg.debug_view = kDiagPackSteps[0].view;
        step_dbg.split_x = kDiagPackSteps[0].split_x;
        set_pbr_debug_live(step_dbg);
        return true;
    }

    if (dp.active && dp.armed) {
        constexpr int kCount = static_cast<int>(sizeof(kDiagPackSteps) / sizeof(kDiagPackSteps[0]));
        if (out_shot_path && dp.step >= 0 && dp.step < kCount) {
            *out_shot_path = (dp.out_dir / kDiagPackSteps[dp.step].filename).string();
        }
        ++dp.step;
        if (dp.step < kCount) {
            PbrDebugLive step_dbg = dp.saved_dbg;
            step_dbg.debug_view = kDiagPackSteps[dp.step].view;
            step_dbg.split_x = kDiagPackSteps[dp.step].split_x;
            set_pbr_debug_live(step_dbg);
        } else {
            if (!dp.saved_enabled) {
                PbrLookDevLive look = pbr_lookdev_live();
                look.enabled = false;
                set_pbr_lookdev_live(look);
            }
            set_pbr_debug_live(dp.saved_dbg);
            dp.active = false;
            dp.armed = false;
            dp.last_done_dir = dp.out_dir.string();
            if (out_done_dir) *out_done_dir = dp.last_done_dir;
            NXLOG_I("pbr-pack", "diagnostic pack exported (%d layers + meta.json) -> %s",
                    kCount, dp.last_done_dir.c_str());
        }
        return true;
    }
    return false;
}

}  // namespace nxrt::extras
