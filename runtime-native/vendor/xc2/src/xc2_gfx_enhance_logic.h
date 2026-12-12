// SPDX-License-Identifier: GPL-3.0-or-later
// Pure, runtime-independent validation, scaling, and shadow resolution logic for XC2 (3.0.1) graphics enhancements.
// Kept header-only with zero OS/runtime dependencies so both xc2_gfx_enhance.cpp and host unit tests compile it directly.
#pragma once

#include <cmath>
#include <cstdint>

namespace xc2::gfx_enhance {

struct Config {
    bool draw_distance = false;      // [xc2] draw_distance (default off: stock LOD, grass, and NPC culling)
    float lod_dist_mult = 3.0f;      // [xc2] lod_dist_mult (1.0 .. 5.0)
    bool lod_smart_cap = true;       // [xc2] lod_smart_cap (cap far-horizon >360m ScnObjMap LOD bloat)
    bool lod_affect_shadow = false;  // [xc2] lod_affect_shadow (scale shadow cascade map LOD pass)
    float grass_dist_mult = 2.0f;    // [xc2] grass_dist_mult (1.0 .. 3.5)
    int grass_heap_extra_mb = 8;     // [xc2] grass_heap_extra_mb (0 .. 16 MiB, applied at boot when draw_distance=1)
    float npc_dist_mult = 2.0f;      // [xc2] npc_dist_mult (1.0 .. 4.0)
    bool npc_pool_guard = true;      // [xc2] npc_pool_guard (cap distant crowd/entity mult to avoid town pool exhaustion)

    bool shadow_enhance = false;     // [xc2] shadow_enhance (default off: stock CSM & char shadows)
    int shadow_res_mode = 2;         // [xc2] shadow_res_mode (0:Vanilla, 1:All-2048, 2:4096/2048/2048, 3:All-4096)
    int char_shadow_mode = 2;        // [xc2] char_shadow_mode (0:Vanilla, 1:All-2048, 2:Player-4096/Other-2048, 3:All-4096)
    bool shadow_full_res = true;     // [xc2] shadow_full_res (clear env half-res screen shadow downsample flag)
};

enum class NpcPopKind : uint8_t {
    Named = 0,
    Crowd = 1,
    Other = 2,
};

constexpr float kMultEpsilon = 1.001f;
constexpr float kSentinelDist = 1e15f;
constexpr float kSmartLodCapMeters = 360.0f;
constexpr float kMaxGrassLayerMeters = 220.0f;
constexpr float kMaxGrassDenseMeters = 150.0f;
constexpr float kVanillaRingInnerMeters = 30.0f;
constexpr float kStreamMaxMult = 2.5f;
constexpr float kLiveNoHeapMaxGrassMult = 2.0f;
constexpr float kNpcPoolGuardCrowdMax = 1.6f;
constexpr float kNpcPoolGuardOtherMax = 2.0f;

inline float clamp_float(float v, float lo, float hi, float fallback) {
    if (!std::isfinite(v)) return fallback;
    if (v < lo) return lo;
    if (v > hi) return hi;
    return v;
}

inline int clamp_int(int v, int lo, int hi) {
    if (v < lo) return lo;
    if (v > hi) return hi;
    return v;
}

inline Config sanitize_config(Config cfg) {
    cfg.lod_dist_mult = clamp_float(cfg.lod_dist_mult, 1.0f, 5.0f, 3.0f);
    cfg.grass_dist_mult = clamp_float(cfg.grass_dist_mult, 1.0f, 3.5f, 2.0f);
    cfg.grass_heap_extra_mb = clamp_int(cfg.grass_heap_extra_mb, 0, 16);
    cfg.npc_dist_mult = clamp_float(cfg.npc_dist_mult, 1.0f, 4.0f, 2.0f);
    cfg.shadow_res_mode = clamp_int(cfg.shadow_res_mode, 0, 3);
    cfg.char_shadow_mode = clamp_int(cfg.char_shadow_mode, 0, 3);
    return cfg;
}

inline float effective_lod_mult(const Config& cfg) {
    return cfg.draw_distance ? cfg.lod_dist_mult : 1.0f;
}

inline float scale_map_lod_dist(float r, float mult, bool smart_cap) {
    if (mult <= kMultEpsilon || !std::isfinite(r) || r <= 0.0f || r >= kSentinelDist) return r;
    float nv = r * mult;
    if (smart_cap) {
        const float cap = (r > kSmartLodCapMeters) ? r : kSmartLodCapMeters;
        if (nv > cap) nv = cap;
    }
    return nv;
}

inline float scale_map_lod_dist_sq(float r_sq, float mult, bool smart_cap) {
    if (mult <= kMultEpsilon || !std::isfinite(r_sq) || r_sq <= 0.0f || r_sq >= kSentinelDist) return r_sq;
    float nv = r_sq * (mult * mult);
    if (smart_cap) {
        const float cap2 = kSmartLodCapMeters * kSmartLodCapMeters;
        const float lim = (r_sq > cap2) ? r_sq : cap2;
        if (nv > lim) nv = lim;
    }
    return nv;
}

inline float effective_grass_mult(const Config& cfg, bool heap_expanded) {
    if (!cfg.draw_distance) return 1.0f;
    float m = cfg.grass_dist_mult;
    if (!heap_expanded && m > kLiveNoHeapMaxGrassMult) m = kLiveNoHeapMaxGrassMult;
    return m;
}

inline float scale_grass_layer_radius(float vr, float mult) {
    if (mult <= kMultEpsilon || !std::isfinite(vr) || vr <= 0.0f || vr >= 1e6f) return vr;
    float nv = vr * mult;
    if (nv > kMaxGrassLayerMeters) nv = kMaxGrassLayerMeters;
    return nv;
}

inline float scale_grass_dense_radius(float vr, uint32_t mode, float mult) {
    if (mult <= kMultEpsilon || mode == 1u || mode == 2u || !std::isfinite(vr) || vr <= 0.0f || vr >= 1e6f) {
        return vr;
    }
    float nv = vr * mult;
    if (nv > kMaxGrassDenseMeters) nv = kMaxGrassDenseMeters;
    return nv;
}

inline float compute_grass_ring_inner(float outer, float mult) {
    if (mult <= kMultEpsilon || !std::isfinite(outer) || outer <= kVanillaRingInnerMeters) {
        return kVanillaRingInnerMeters;
    }
    float inner = kVanillaRingInnerMeters * mult;
    const float max_in = outer * 0.75f;
    if (inner > max_in) inner = max_in;
    if (inner > kMaxGrassDenseMeters) inner = kMaxGrassDenseMeters;
    if (inner < kVanillaRingInnerMeters) inner = kVanillaRingInnerMeters;
    return inner;
}

inline NpcPopKind classify_npc_pop_rva(uint64_t main_rva) {
    if (main_rva >= 0x67EA20ULL && main_rva <= 0x67EDD8ULL) return NpcPopKind::Named;
    if (main_rva >= 0x687D28ULL && main_rva <= 0x687F58ULL) return NpcPopKind::Crowd;
    return NpcPopKind::Other;
}

inline float effective_npc_mult(const Config& cfg, NpcPopKind kind) {
    if (!cfg.draw_distance) return 1.0f;
    float m = cfg.npc_dist_mult;
    if (cfg.npc_pool_guard && m > kMultEpsilon) {
        if (kind == NpcPopKind::Crowd && m > kNpcPoolGuardCrowdMax) m = kNpcPoolGuardCrowdMax;
        else if (kind == NpcPopKind::Other && m > kNpcPoolGuardOtherMax) m = kNpcPoolGuardOtherMax;
    }
    return m;
}

inline bool is_power_of_two(uint32_t v) {
    return v > 0u && (v & (v - 1u)) == 0u;
}

inline uint32_t target_env_shadow_res(const Config& cfg, int cascade_idx, uint32_t vanilla_res, bool pool_4k_ok) {
    if (!cfg.shadow_enhance || !pool_4k_ok || vanilla_res == 0u) return vanilla_res;
    if (cfg.shadow_res_mode == 1) return 2048u;
    if (cfg.shadow_res_mode == 2) return (cascade_idx == 0) ? 4096u : 2048u;
    if (cfg.shadow_res_mode == 3) return 4096u;
    return vanilla_res;
}

inline float vanilla_char_shadow_res(int orig_idx) {
    static constexpr float kTable[6] = {128.0f, 256.0f, 512.0f, 1024.0f, 1536.0f, 2048.0f};
    if (orig_idx >= 1 && orig_idx <= 6) return kTable[orig_idx - 1];
    return 64.0f;
}

inline float target_char_shadow_res(const Config& cfg, int kind, float vanilla_res) {
    if (!cfg.shadow_enhance) return vanilla_res;
    if (cfg.char_shadow_mode == 1) return 2048.0f;
    if (cfg.char_shadow_mode == 2) return (kind == 1) ? 4096.0f : 2048.0f;
    if (cfg.char_shadow_mode == 3) return 4096.0f;
    return vanilla_res;
}

inline bool should_rebuild_char_shadow(float cur_res, float want_res) {
    return !std::isfinite(cur_res) || cur_res < (want_res - 0.5f) || cur_res > (want_res + 0.5f);
}

}  // namespace xc2::gfx_enhance
