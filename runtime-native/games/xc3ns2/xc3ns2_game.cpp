// SPDX-License-Identifier: GPL-3.0-or-later
// Xenoblade 3 - Nintendo Switch 2 Edition: play mode's scene management.
//
// XC3 owns its 3D scene: it creates the primary view's targets, sizes them through its own
// dynamic-resolution machine and reconstructs them itself. The runtime must therefore not scale
// that scene a second time. This module pins the scene at the effective [upscale] render_quality
// size through seven hooks, publishes the exact size to the shared renderer
// (gfx::tuning().fixed_scene_w/h; docs/RENDER_RESOLUTION_CONTRACT.md §3) and installs the single
// frame-boundary hook play mode needs. Site offsets and the expected instruction words are in
// xc3ns2_scene_sites.h; a mismatch installs nothing.
#include "xc3ns2_game.h"

#include <algorithm>
#include <atomic>
#include <cstdlib>
#include <cstring>
#include <string>

#include "nxrt/config.h"
#include "nxrt/gfx_tuning.h"
#include "nxrt/hooks.h"
#include "nxrt/log.h"
#include "nxrt/memory.h"
#include "nxrt/nvn_backend.h"
#include "nxrt/render_quality.h"
#include "play_game.h"
#include "play_types.h"
#include "xc3ns2_scene_sites.h"

namespace nxrt::games::xc3ns2 {

namespace {

constexpr const char* kTag = "xc3ns2";

// The primary view's resolution record is selected by the render context. Other views have their
// own sizes, including the fixed-size targets used by the title screen and overlays. Offsets read
// from the 3.0.0 code (same constants as the reference: xc3/sites/sites-main.txt).
constexpr uint64_t kActiveDimensions = 0xb40;
constexpr uint64_t kWidth = 0x18, kHeight = 0x1c, kViewIndex = 0x4c;
constexpr uint64_t kBaseWidth = 0x28, kBaseHeight = 0x2c;
constexpr uint64_t kSecondaryWidth = 0x3c, kSecondaryHeight = 0x40;
constexpr uint64_t kRenderRatio = 0xabc, kRenderPercent = 0xac4, kTimingFeedback = 0xac8;
constexpr uint64_t kRebuildStage = 0xaf8, kRebuildFrames = 0xafc;

SceneSize g_scene;                   // the size the callbacks pin (0, 0: nothing installed)
uint64_t g_rebuild_view = 0;         // the view whose stage machine drives the rebuild
uint32_t g_rebuild_stage = 0;
uint32_t g_hook_ids[7]{};            // inline/entry ids, 0 = unused
bool g_published_scene = false;      // this module wrote gfx::tuning().fixed_scene_*

template <typename T>
T guest_read(uint64_t at) {
    T value{};
    std::memcpy(&value, reinterpret_cast<const void*>(at), sizeof value);
    return value;
}

template <typename T>
void guest_write(uint64_t at, T value) {
    std::memcpy(reinterpret_cast<void*>(at), &value, sizeof value);
}

// A resolution record belongs to the primary view when its view index is 0.
bool primary_dimensions(uint64_t dims) {
    return dims && mem::is_mapped(dims, kViewIndex + sizeof(uint32_t)) && guest_read<uint32_t>(dims + kViewIndex) == 0;
}

uint64_t active_dimensions(uint64_t render) {
    const uint64_t at = render + kActiveDimensions;
    return mem::is_mapped(at, sizeof(uint64_t)) ? guest_read<uint64_t>(at) : 0;
}

// ---- the seven callbacks --------------------------------------------------------------------

// main+0xfec414: target creation. Writes the pinned size into every dimension the guest fills in
// (width/height, the two auxiliary pairs and the pixel counts).
void pin_target_creation(::Ctx* c, uint64_t, void*) {
    const uint64_t dims = c->x[8];
    if (!primary_dimensions(dims)) return;
    guest_write(dims + kWidth, g_scene.width);
    guest_write(dims + kHeight, g_scene.height);
    guest_write(dims + 0x20, g_scene.width);
    guest_write(dims + 0x24, g_scene.height);
    guest_write(dims + kSecondaryWidth, g_scene.width);
    guest_write(dims + kSecondaryHeight, g_scene.height);
    const uint32_t pixels = g_scene.width * g_scene.height;
    guest_write(dims + 0x30, pixels);
    guest_write(dims + 0x44, pixels);
}

// main+0xfed068: timing feedback would make the guest re-evaluate its dynamic resolution against
// the pinned ratio every frame; clear it.
void disable_timing_feedback(::Ctx* c, uint64_t, void*) {
    const uint64_t at = c->x[0] + kTimingFeedback;
    if (primary_dimensions(c->x[8]) && mem::is_mapped(at, 1)) guest_write(at, uint8_t{0});
}

// main+0xfed098: the per-frame scene-size update. Keeps the view's shader ratios in sync with the
// pinned targets and drives the double/triple-buffered rebuild one stage per frame so the
// alternate slot does not stay at the boot-time size.
void keep_scene_size(::Ctx* c, uint64_t, void*) {
    const uint64_t dims = active_dimensions(c->x[19]);
    if (!primary_dimensions(dims)) return;
    // The view's ratio block is reached through the table at [x29 - 0x40] indexed by [x22 + 0x88].
    const uint64_t index = c->x[22] + 0x88;
    const uint64_t table = c->x[29] - 0x40;
    uint64_t view = 0;
    if (mem::is_mapped(index, 4) && mem::is_mapped(table, 8)) {
        const uint64_t slot = guest_read<uint64_t>(table) + 8ull * guest_read<uint32_t>(index);
        const uint32_t base_w = guest_read<uint32_t>(dims + kBaseWidth);
        const uint32_t base_h = guest_read<uint32_t>(dims + kBaseHeight);
        if (base_w && base_h && mem::is_mapped(slot, 8)) {
            view = guest_read<uint64_t>(slot);
            if (mem::is_mapped(view + kRenderRatio, 12)) {
                const float rx = static_cast<float>(g_scene.width) / base_w;
                const float ry = static_cast<float>(g_scene.height) / base_h;
                guest_write(view + kRenderRatio, rx);
                guest_write(view + kRenderRatio + 4, ry);
                const uint32_t px = static_cast<uint32_t>(rx * 100.0f);
                const uint32_t py = static_cast<uint32_t>(ry * 100.0f);
                guest_write(view + kRenderPercent, px | (py << 8));
            }
        }
    }
    const bool size_mismatch = guest_read<uint32_t>(dims + kWidth) != g_scene.width ||
                               guest_read<uint32_t>(dims + kHeight) != g_scene.height ||
                               guest_read<uint32_t>(dims + kSecondaryWidth) != g_scene.width ||
                               guest_read<uint32_t>(dims + kSecondaryHeight) != g_scene.height;
    const bool forced = (c->x[21] & 1) != 0;   // the guest itself asked for a resize this frame
    if (view && mem::is_mapped(view + kRebuildStage, 6)) {
        const uint32_t stage = guest_read<uint32_t>(view + kRebuildStage);
        if (size_mismatch || forced) {
            if (stage == 0) {
                g_rebuild_view = 0;
                g_rebuild_stage = 0;
            } else {
                g_rebuild_view = view;
                g_rebuild_stage = 1;
                guest_write<uint32_t>(view + kRebuildStage, 1);
                guest_write<int16_t>(view + kRebuildFrames, 2);
            }
            c->x[0] = 1;   // the guest rebuilds the scene targets
            return;
        }
        if (g_rebuild_view == view && g_rebuild_stage > 0 && g_rebuild_stage < 3) {
            ++g_rebuild_stage;
            guest_write<uint32_t>(view + kRebuildStage, g_rebuild_stage);
            guest_write<int16_t>(view + kRebuildFrames, static_cast<int16_t>(3 - g_rebuild_stage));
            c->x[0] = 1;
            return;
        }
        if (g_rebuild_view == view) {
            g_rebuild_view = 0;
            g_rebuild_stage = 0;
        }
        // Keep stage idle (4) with one frame left so the ratio evaluator takes its no-op path
        // instead of re-entering dynamic-resolution evaluation against the pinned ratio.
        guest_write<uint32_t>(view + kRebuildStage, 4);
        guest_write<int16_t>(view + kRebuildFrames, 1);
        c->x[0] = 0;
        return;
    }
    c->x[0] = size_mismatch ? 1 : 0;
}

// main+0xfed180: the alternate resize path. The guest's own ratios must not shrink the pinned
// target before reconstruction.
void pin_alternate_resize(::Ctx* c, uint64_t, void*) {
    const uint64_t dims = c->x[8];
    if (!primary_dimensions(dims)) return;
    guest_write(dims + kWidth, g_scene.width);
    guest_write(dims + kHeight, g_scene.height);
    c->v[2].f[0] = 1.0f;
    c->v[3].f[0] = 1.0f;
}

// main+0x1079770: the scene-size writer. The entry hook answers the call and leaves x0 = 1.
int write_scene_size(::Ctx* c, uint64_t, void*) {
    if (!g_scene.width || !g_scene.height) return 0;
    const uint64_t dims = c->x[1] - kWidth;
    if (!primary_dimensions(dims) || c->x[2] != dims + kHeight || c->x[3] != dims + kSecondaryWidth ||
        c->x[4] != dims + kSecondaryHeight)
        return 0;
    guest_write(dims + kWidth, g_scene.width);
    guest_write(dims + kHeight, g_scene.height);
    guest_write(dims + kSecondaryWidth, g_scene.width);
    guest_write(dims + kSecondaryHeight, g_scene.height);
    return 1;
}

// main+0x10749ac: the reconstruction-output check compares the freshly built target against the
// cached scene record. At native resolution they match on the first update while the output is
// still 8x8; clear Z so the guest takes the resize branch.
void check_reconstruction_output(::Ctx* c, uint64_t, void*) {
    if (!c->Z) return;
    const uint64_t target = c->x[19];
    if (!mem::is_mapped(target, 0x40)) return;
    const uint64_t render = guest_read<uint64_t>(target);
    if (!primary_dimensions(active_dimensions(render))) return;
    const uint64_t output_size = guest_read<uint64_t>(target + 8) + 0x1914;
    if (!mem::is_mapped(output_size, 8)) return;
    const uint32_t width = guest_read<uint32_t>(output_size);
    const uint32_t height = guest_read<uint32_t>(output_size + 4);
    if (width > 8 && height > 8 &&
        (width != guest_read<uint32_t>(target + 0x38) || height != guest_read<uint32_t>(target + 0x3c)))
        c->Z = 0;
}

// main+0x107a170: the guest uses this selector for both allocation and rendering. At a fixed
// scene size the half-size path must not allocate half the scene; answer "full size" and return.
int use_full_size_effects(::Ctx* c, uint64_t, void*) {
    c->x[0] = 0;
    return 1;
}

uint32_t read_guest_word(uint64_t at) {
    uint32_t word = 0;
    if (mem::is_mapped(at, sizeof word)) std::memcpy(&word, reinterpret_cast<const void*>(at), sizeof word);
    return word;
}

}  // namespace

SceneSize scene_size_for(int out_w, int out_h, double share) {
    if (out_w <= 0 || out_h <= 0 || !(share > 0.0)) return {};
    // XC3's DLSS network (method 0, up to 2x) rejects inputs below 0.5x output.
    const double s = std::max(share, 0.5);
    int w = fixed_render_dimension(out_w, s);
    int h = fixed_render_dimension(out_h, s);
    if (w <= 0 || h <= 0) return {};
    clamp_xc3_scene(w, h);   // the guest never builds a scene above 1920x1080
    return {static_cast<uint32_t>(w), static_cast<uint32_t>(h)};
}

SceneSize output_size_for_config() {
    const int h = play::render_output_height();
    int w = h * 16 / 9;
    const std::string am = config_get_str("am", "resolution", "");
    const size_t x = am.find_first_of("xX");
    if (x != std::string::npos) {
        const int pw = std::atoi(am.c_str());
        if (pw >= 640 && pw <= 7680) w = pw;
    }
    return {static_cast<uint32_t>(w), static_cast<uint32_t>(h)};
}

const char* verify_guest_sites(uint64_t base) {
    return verify_scene_sites([base](uint64_t offset) { return read_guest_word(base + offset); });
}

bool install_scene_hooks(uint64_t base, SceneSize scene) {
    remove_scene_hooks();
    g_scene = scene;
    if (!g_scene.width || !g_scene.height) {
        NXLOG_W(kTag, "scene: no pinned size, not installing the scene hooks");
        g_scene = {};
        return false;
    }
    if (const char* bad = verify_guest_sites(base)) {
        NXLOG_E(kTag, "scene: main at 0x%llx does not match XC3 3.0.0 (site %s); refusing to install the scene hooks and "
                      "leaving the shared renderer's scaling in charge",
                static_cast<unsigned long long>(base), bad);
        g_scene = {};
        return false;
    }
    g_hook_ids[0] = hook_add_inline(base + 0x0fec414, &pin_target_creation);
    g_hook_ids[1] = hook_add_inline(base + 0x0fed068, &disable_timing_feedback);
    g_hook_ids[2] = hook_add_inline(base + 0x0fed098, &keep_scene_size);
    g_hook_ids[3] = hook_add_inline(base + 0x0fed180, &pin_alternate_resize);
    g_hook_ids[4] = hook_add_entry(base + 0x1079770, &write_scene_size);
    g_hook_ids[5] = hook_add_inline(base + 0x10749ac, &check_reconstruction_output);
    g_hook_ids[6] = hook_add_entry(base + 0x107a170, &use_full_size_effects);
    return true;
}

void remove_scene_hooks() {
    for (uint32_t& id : g_hook_ids) {
        if (id) hook_remove(id);
        id = 0;
    }
    g_rebuild_view = 0;
    g_rebuild_stage = 0;
    g_scene = {};
    if (g_published_scene) {
        gfx::tuning().fixed_scene_width.store(0, std::memory_order_relaxed);
        gfx::tuning().fixed_scene_height.store(0, std::memory_order_relaxed);
        g_published_scene = false;
    }
}

namespace {

void install_render_hooks(uint64_t base, const play::DisplaySettings&, int, int) {
    remove_scene_hooks();
    const SceneSize out = output_size_for_config();
    const std::string key = config_get_str("upscale", "render_quality", "native");
    const RenderQualityMode* quality = render_quality_mode(key.c_str());
    // A share of 0 is the console mode: the game's own dynamic resolution. No pin and no hooks,
    // exactly what a build without them does.
    if (!quality || quality->share <= 0.0) {
        NXLOG_I(kTag, "scene: the game's own dynamic resolution (render_quality=%s), output %ux%u, no scene pin",
                quality ? quality->key : key.c_str(), out.width, out.height);
        nvn::set_game_viewport_info(out.width, out.height, out.width, out.height, false);
        return;
    }
    const SceneSize scene = scene_size_for(static_cast<int>(out.width), static_cast<int>(out.height), quality->share);
    if (quality->share < 0.5)
        NXLOG_W(kTag, "render_quality=%s (%.0f%%) clamped to 50%% (%ux%u) because XC3's DLSS network requires >= 0.5x input",
                quality->key, quality->share * 100.0, scene.width, scene.height);
    // The title's scene and reconstruction stop at 1920x1080. A share above that is not
    // silently rescaled into a larger buffer: report the selection the title cannot honour so
    // the setting is not mistaken for a higher-resolution render.
    {
        const double share = std::max(quality->share, 0.5);
        const int requested_w = fixed_render_dimension(static_cast<int>(out.width), share);
        const int requested_h = fixed_render_dimension(static_cast<int>(out.height), share);
        if (requested_w > 0 && requested_h > 0 &&
            (requested_w != static_cast<int>(scene.width) || requested_h != static_cast<int>(scene.height))) {
            NXLOG_W(kTag, "render_quality=%s requests %dx%d at a %ux%u output, but XC3's scene tops out at %dx%d; "
                          "rendering %ux%u. The fixed presets above the title's limit therefore share this scene size.",
                    quality->key, requested_w, requested_h, out.width, out.height,
                    kXc3SceneMaxWidth, kXc3SceneMaxHeight, scene.width, scene.height);
        }
    }
    if (!install_scene_hooks(base, scene)) return;
    // The shared renderer reads this once, before the first scene texture: leave a scene target of
    // exactly this size at 1x and do not derive the size from the share a second time.
    gfx::tuning().fixed_scene_width.store(static_cast<int>(scene.width), std::memory_order_relaxed);
    gfx::tuning().fixed_scene_height.store(static_cast<int>(scene.height), std::memory_order_relaxed);
    g_published_scene = true;
    nvn::set_game_viewport_info(scene.width, scene.height, out.width, out.height, false);
    NXLOG_I(kTag, "fixed primary scene %ux%u (%s), output %ux%u, hook sites verified against build "
                  "D93B70BCB9347C11C815F29B6F18BDA0C4ACBEF1",
            scene.width, scene.height, quality->key, out.width, out.height);
}

void remove_render_hooks() { remove_scene_hooks(); }

}  // namespace

const play::GamePlay& xc3_game_play() {
    static const play::GamePlay play = [] {
        play::GamePlay p;
        p.frame_update = kFrameUpdate;             // the one frame boundary; play.cpp adds it before install
        p.fixed_render_resolution = true;          // the scene hooks below size the scene; NVN must not
        p.install_render = &install_render_hooks;  // called before the frame-boundary hook
        p.remove = &remove_render_hooks;           // called by play::stop()
        return p;
    }();
    return play;
}

const game::Info& full_info() {
    static const game::Info info = core_info();   // core_info already carries play in a gfx build
    return info;
}

}  // namespace nxrt::games::xc3ns2

void nxrt_register_game_xc3ns2() { nxrt::game::set_current(&nxrt::games::xc3ns2::full_info()); }
