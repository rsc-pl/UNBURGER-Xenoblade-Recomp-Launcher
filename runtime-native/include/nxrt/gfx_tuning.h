// SPDX-License-Identifier: GPL-3.0-or-later
// Display tuning that the NVN back end reads on the render thread (S10): texture filtering overrides. Play mode writes them
// from the settings page; the sampler cache includes them in its key, so a change takes effect on the next draw without a restart.
#pragma once
#include <algorithm>
#include <atomic>
#include <cmath>
#include <cstdint>

namespace nxrt::gfx {

// Process-wide snapshot of the physical GPU chosen by Device::create(), kept header-light (no Vulkan headers)
// so media/FFmpeg (nxrt) can read it without depending on nxrt_gfx (issues #63/#87).
struct RenderGpuInfo {
    int vulkan_index = -1;       // index in vkEnumeratePhysicalDevices (-1 before Device::create)
    uint32_t vendor_id = 0;      // PCI vendor ID (0x10DE NVIDIA, 0x1002 AMD, 0x8086 Intel)
    char name[256] = {};
};
void note_render_gpu_info(int index, uint32_t vendor_id, const char* name);
RenderGpuInfo render_gpu_info();
// Asynchronously prewarm the FFmpeg hardware video device (Vulkan Video / D3D11VA) once gfx::Device::create() has finished,
// avoiding both the #42 driver-init race at t=0.001s and the ~100 ms cold-start hitch on the first cutscene.
void prewarm_hwdec_async();

struct Tuning {
    std::atomic<int> anisotropy{0};        // 0 = what the game's samplers ask for; 2, 4, 8, 16 = at least this much on every filtering sampler
    std::atomic<float> lod_bias{0.0f};     // added to the LOD bias of every sampler (negative = sharper)
    std::atomic<float> upscale_lod_bias{0.0f};   // automatic negative mip bias from temporal upscaler (material samplers only)
    std::atomic<int> anisotropy_scope{0};   // 0 = every filtering sampler; 1 = samplers whose game state asks for anisotropy (material only)
    std::atomic<float> render_scale{0.0f};  // the NVN back end's resolution scale from the game's play settings ([display] render_scale); 0 = not set
    std::atomic<bool> game_handles_render_quality{false};   // true when the game module implements [upscale] render_quality in-engine; NVN stays 1.0x
    // The exact 3D scene size a fixed-resolution game renders at, in the guest's own pixels (0 = not published). A game module sets it
    // (with GamePlay::fixed_render_resolution) before the first scene texture is used; the live render-quality state reads it at
    // initialization and on every live change. It takes precedence
    // over the size derived from [upscale] render_quality, so a title whose own clamp differs from the plain share (XC3's 1920x1080 cap,
    // 0.5x DLSS floor) still tells the renderer the size it actually builds and NVN does not scale that scene a second time.
    std::atomic<int> fixed_scene_width{0};
    std::atomic<int> fixed_scene_height{0};
    // A game's live scale on some floats of one fragment shader's uniform block (Pokopia: the fog strength on its height-fog pass). When the
    // scale is not 1, that block is bound from a copy in the upload ring with the chosen floats multiplied; the game's memory is left alone.
    std::atomic<uint64_t> ufs_hash{0};     // the fragment shader's hash (its 16 hex digits as a number); 0 = off
    std::atomic<int> ufs_block{-1};        // the uniform block (NVN index, the N of fp_cN)
    std::atomic<uint32_t> ufs_mask{0};     // bit i: the float at byte offset 4 * i of the block
    std::atomic<float> ufs_scale{1.0f};
};

Tuning& tuning();                          // process-wide

// Shared temporal-upscaler mip bias: log2(in_w / out_w) plus the reconstruction filter's step (0 for TAAU, -1 for
// DLSS/FSR3), quantised to 0.25 and clamped to [-3, 0]. Bilinear, disabled and invalid inputs give 0.
enum class UpscaleBackend : uint8_t { Off = 0, Taau, Fsr3, Dlss, Bilinear };

inline float upscale_mip_bias(int in_w, int in_h, int out_w, int out_h, UpscaleBackend backend, bool auto_mip_bias = true) {
    if (!auto_mip_bias || (backend != UpscaleBackend::Taau && backend != UpscaleBackend::Fsr3 && backend != UpscaleBackend::Dlss))
        return 0.0f;
    if (in_w <= 0 || in_h <= 0 || out_w <= 0 || out_h <= 0) return 0.0f;
    const float extra = backend == UpscaleBackend::Taau ? 0.0f : -1.0f;
    const float raw = std::log2(static_cast<float>(in_w) / static_cast<float>(out_w)) + extra;
    const float q = std::round(raw * 4.0f) * 0.25f;
    return std::max(-3.0f, std::min(0.0f, q));
}

inline float clamp_lod_bias(float value, float device_limit) {
    const float limit = std::isfinite(device_limit) ? std::fabs(device_limit) : 0.0f;
    return std::max(-limit, std::min(limit, value));
}

inline float effective_lod_bias(float manual, float auto_bias, float game_bias, float device_limit, bool* clamped = nullptr) {
    const float total = game_bias + manual + auto_bias;
    const float effective = clamp_lod_bias(total, device_limit);
    if (clamped) *clamped = std::fabs(effective - total) > 1e-6f;
    return effective;
}

inline bool anisotropy_scope_allows(int scope, bool game_anisotropy) {
    return scope != 1 || game_anisotropy;
}

inline float tuned_anisotropy(float game_value, float override_value, bool device_supports, float device_limit, int scope) {
    if (!device_supports || override_value <= 1.0f || !anisotropy_scope_allows(scope, game_value > 1.0f)) return game_value;
    const float chosen = std::max(game_value, override_value);
    const float limit = std::isfinite(device_limit) && device_limit > 0.0f ? device_limit : chosen;
    return std::min(chosen, limit);
}

}  // namespace nxrt::gfx
