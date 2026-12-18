// SPDX-License-Identifier: GPL-3.0-or-later
// Pure display layout arithmetic shared by the title boots, play mode and the unit tests: aspect
// classification, the proportional ultrawide base and render sizes, and the boot window request.
#pragma once

#include <algorithm>
#include <cmath>
#include <cstdint>

namespace nxrt::display_plan {

constexpr int kMinWindowWidth = 320;
constexpr int kMinWindowHeight = 240;
constexpr int kDefaultWindowWidth = 1280;
constexpr int kDefaultWindowHeight = 720;
constexpr int kDefaultWindowedMaxHeight = 1440;
constexpr int kUltrawideMaxWidth = 3840;
constexpr int kUltrawideMaxHeight = 2160;
constexpr int kUltrawideMinWidth = 640;
constexpr int kUltrawideMinHeight = 360;
constexpr double kAspectWideThreshold = 1.85;
constexpr double kAspectTallThreshold = 1.72;

struct Size {
    int width = 0;
    int height = 0;
};

// True when the width/height ratio is outside the 16:9 tolerance band (wider than 1.85 or taller than 1.72).
inline bool non_16_9_aspect(int width, int height) {
    if (width <= 0 || height <= 0) return false;
    const double aspect = static_cast<double>(width) / static_cast<double>(height);
    return aspect > kAspectWideThreshold || aspect < kAspectTallThreshold;
}

// The base and output size for a non-16:9 window: proportionally capped at 3840x2160, with the width
// rounded to a multiple of 16 and the height to a multiple of 8 around the requested rectangle.
inline Size ultrawide_base_size(int width, int height) {
    if (width <= 0 || height <= 0) return {};
    double tw = static_cast<double>(width);
    double th = static_cast<double>(height);
    if (tw > static_cast<double>(kUltrawideMaxWidth)) {
        th *= static_cast<double>(kUltrawideMaxWidth) / tw;
        tw = static_cast<double>(kUltrawideMaxWidth);
    }
    if (th > static_cast<double>(kUltrawideMaxHeight)) {
        tw *= static_cast<double>(kUltrawideMaxHeight) / th;
        th = static_cast<double>(kUltrawideMaxHeight);
    }
    return {
        std::clamp((static_cast<int>(std::llround(tw)) + 8) & ~15, kUltrawideMinWidth, kUltrawideMaxWidth),
        std::clamp((static_cast<int>(std::llround(th)) + 4) & ~7, kUltrawideMinHeight, kUltrawideMaxHeight),
    };
}

// The 3D render size for a base size at a render-quality share. The result is aligned to 4 pixels
// and bounded by the base.
inline Size ultrawide_render_size(int base_width, int base_height, double share) {
    if (base_width <= 0 || base_height <= 0 || !(share > 0.0)) return {};
    const int w = std::clamp(
        static_cast<int>(std::llround(static_cast<double>(base_width) * share * 0.25) * 4),
        kUltrawideMinWidth, base_width);
    const int h = std::clamp(
        static_cast<int>(std::llround(static_cast<double>(base_height) * share * 0.25) * 4),
        kUltrawideMinHeight, base_height);
    return {w, h};
}

enum class WindowSizeSource { GfxSetting, ControlsIni, Display, Fallback };

struct BootWindow {
    int width = kDefaultWindowWidth;
    int height = kDefaultWindowHeight;
    WindowSizeSource source = WindowSizeSource::Fallback;
};

// Select the boot window request. Windowed mode prefers an explicit [gfx] window_width/height, then
// controls.ini's width/height, then the primary display mode. Fullscreen ignores both file sizes and
// starts at the display mode. A windowed display size is capped to 1440 lines preserving the display
// aspect ratio. A missing or too small display size falls back to 1280x720.
inline BootWindow boot_window_size(bool fullscreen, int gfx_width, int gfx_height,
                                   int controls_width, int controls_height,
                                   int display_width, int display_height) {
    if (!fullscreen && gfx_width > 0 && gfx_height > 0)
        return {gfx_width, gfx_height, WindowSizeSource::GfxSetting};
    if (!fullscreen && controls_width >= kMinWindowWidth && controls_height >= kMinWindowHeight)
        return {controls_width, controls_height, WindowSizeSource::ControlsIni};
    if (display_width < kMinWindowWidth || display_height < kMinWindowHeight)
        return {kDefaultWindowWidth, kDefaultWindowHeight, WindowSizeSource::Fallback};
    int width = display_width;
    int height = display_height;
    if (!fullscreen && height > kDefaultWindowedMaxHeight) {
        width = (std::max)(kMinWindowWidth,
                           static_cast<int>(static_cast<long long>(width) * kDefaultWindowedMaxHeight / height));
        height = kDefaultWindowedMaxHeight;
    }
    return {width, height, WindowSizeSource::Display};
}

// The active client pixels used for the swapchain and the game's base/render aspect. The window
// system can grant a size different from the request, or change it for fullscreen.
inline Size window_pixel_size(int actual_width, int actual_height, int requested_width, int requested_height) {
    if (actual_width > 0 && actual_height > 0) return {actual_width, actual_height};
    return {requested_width, requested_height};
}

}  // namespace nxrt::display_plan
