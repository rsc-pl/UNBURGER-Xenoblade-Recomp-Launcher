// SPDX-License-Identifier: GPL-3.0-or-later
// Pure, runtime-independent validation and draw-distance scaling logic for XC2 (3.0.1) graphics enhancements.
// Kept header-only with zero OS/runtime dependencies so both xc2_gfx_enhance.cpp and host unit tests compile it directly.
#pragma once

#include <cmath>
#include <cstdint>

namespace xc2::gfx_enhance {

struct Config {
    bool draw_distance = false;      // [pbr] world (with legacy [xc2] draw_distance fallback when [pbr] world is absent)
    float lod_dist_mult = 3.0f;      // [xc2] lod_dist_mult (1.0 .. 5.0)
    bool lod_smart_cap = true;       // [xc2] lod_smart_cap (cap far-horizon >360m ScnObjMap LOD bloat)
    bool lod_affect_shadow = false;  // [xc2] lod_affect_shadow (scale shadow cascade map LOD pass)
    float npc_dist_mult = 1.0f;      // [xc2] npc_dist_mult (1.0 .. 4.0; default 1.0 prevents actor-pool starvation of quest NPCs/enemies/UMs)
    bool npc_pool_guard = true;      // [xc2] npc_pool_guard (keep field entities/enemies at 1.0x and cap crowd at 1.25x to avoid pool exhaustion)
};

enum class NpcPopKind : uint8_t {
    Named = 0,
    Crowd = 1,
    Other = 2,
};

constexpr float kMultEpsilon = 1.001f;
constexpr float kSentinelDist = 1e15f;
constexpr float kSmartLodCapMeters = 360.0f;
constexpr float kMaxGrassDenseMeters = 150.0f;
constexpr float kVanillaRingInnerMeters = 30.0f;
constexpr float kStreamMaxMult = 2.5f;
constexpr float kNpcPoolGuardCrowdMax = 1.25f;
constexpr float kNpcPoolGuardOtherMax = 1.0f;

inline float clamp_float(float v, float lo, float hi, float fallback) {
    if (!std::isfinite(v)) return fallback;
    if (v < lo) return lo;
    if (v > hi) return hi;
    return v;
}

inline Config sanitize_config(Config cfg) {
    cfg.lod_dist_mult = clamp_float(cfg.lod_dist_mult, 1.0f, 5.0f, 3.0f);
    cfg.npc_dist_mult = clamp_float(cfg.npc_dist_mult, 1.0f, 4.0f, 1.0f);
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

inline float combined_grass_dist_scale(bool world_lod_on, float world_grass_scale,
                                       bool draw_distance_on, float draw_grass_mult) {
    const float ws = clamp_float(world_grass_scale, 0.5f, 4.0f, 1.6f);
    const float ds = clamp_float(draw_grass_mult, 1.0f, 3.5f, 2.0f);
    if (world_lod_on && draw_distance_on) return (ws > ds) ? ws : ds;
    if (world_lod_on) return ws;
    if (draw_distance_on) return ds;
    return 1.0f;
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

}  // namespace xc2::gfx_enhance
