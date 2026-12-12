// SPDX-License-Identifier: GPL-3.0-or-later
// [upscale] render_quality: stored as intent; the scene and output scales are derived from it and the output height at start-up.
#pragma once

#include <algorithm>
#include <cmath>
#include <cstring>

namespace nxrt {

struct RenderQualityMode {
    const char* key;   // the [upscale] render_quality value
    double share;      // the upscaler's input as a share of the output height; 0: the console's own dynamic resolution
};

inline constexpr RenderQualityMode kRenderQualityModes[] = {
    {"native", 1.0}, {"quality", 2.0 / 3.0}, {"balanced", 0.58}, {"performance", 0.5}, {"ultra_performance", 1.0 / 3.0}, {"console", 0.0},
};
inline constexpr int kRenderQualityModeCount = static_cast<int>(sizeof kRenderQualityModes / sizeof kRenderQualityModes[0]);

// The mode named `key`, or null (not set / not known).
inline const RenderQualityMode* render_quality_mode(const char* key) {
    if (!key || !*key) return nullptr;
    for (const RenderQualityMode& m : kRenderQualityModes)
        if (std::strcmp(m.key, key) == 0) return &m;
    return nullptr;
}

// The scene dimensions a fixed-resolution title renders at: the output size times the mode's share, rounded to whole 4-texel groups
// (block-compressed layouts work in 4x4 blocks). A share of 0 (console) or an unknown output gives 0: no fixed size.
inline int fixed_render_dimension(int output, double share) {
    if (output <= 0 || share <= 0.0) return 0;
    return static_cast<int>(std::lround(output * share / 4.0)) * 4;
}

// The largest 3D scene XC3 will build. Its own base is 3840x2160 and compute shader 0794 scales the reconstruction into that, so the
// scene itself tops out at 1920x1080. A pin above it does not fail loudly: the guest keeps its target at 1920x1080 with a half-size
// secondary buffer, the rebuild stage machine restarts every frame, and the picture never becomes valid. Clamps (w, h) in place,
// keeping the aspect, and returns true when it did.
inline constexpr int kXc3SceneMaxWidth = 1920;
inline constexpr int kXc3SceneMaxHeight = 1080;
inline bool clamp_xc3_scene(int& w, int& h) {
    if (w <= 0 || h <= 0) return false;
    if (w <= kXc3SceneMaxWidth && h <= kXc3SceneMaxHeight) return false;
    const double fit = std::min(static_cast<double>(kXc3SceneMaxWidth) / w, static_cast<double>(kXc3SceneMaxHeight) / h);
    w = fixed_render_dimension(static_cast<int>(static_cast<double>(w) * fit), 1.0);
    h = fixed_render_dimension(static_cast<int>(static_cast<double>(h) * fit), 1.0);
    return true;
}

// The scales a mode implies at output height out_h. False for the console mode (no scaling, no lock).
inline bool render_quality_scales(const RenderQualityMode& m, int out_h, double* scene, double* out) {
    if (m.share <= 0.0 || out_h <= 0) return false;
    *scene = out_h * m.share / 720.0;
    *out = out_h / 1080.0;
    return true;
}

}  // namespace nxrt
