// SPDX-License-Identifier: GPL-3.0-or-later
// Resolution and display layout contract (include/nxrt/display_plan.h, play preview, platform primary
// display size): the supported 16:9, 16:10, 21:9, 24:10 and 32:9 outputs, the boot window request for
// windowed and fullscreen starts, the active pixel size, and the primary display query. The checks use
// no GPU, window or title module.
#include <SDL3/SDL_video.h>

#include <string>

#include "nxrt/display_plan.h"
#include "nxrt/platform.h"
#include "play/play_types.h"
#include "test_framework.h"

NXTEST_GROUP(resolution_plan)

namespace {

using nxrt::display_plan::BootWindow;
using nxrt::display_plan::Size;
using nxrt::display_plan::WindowSizeSource;

bool same_size(const Size& size, int width, int height) {
    return size.width == width && size.height == height;
}

}  // namespace

NXTEST(aspect_band_matches_the_supported_non_16_9_modes) {
    const int wide_cases[][2] = {
        {1920, 1080}, {2560, 1440}, {3840, 2160},   // 16:9 stays on the 16:9 path
    };
    for (const auto& c : wide_cases) {
        CHECK_MSG(!nxrt::display_plan::non_16_9_aspect(c[0], c[1]), std::to_string(c[0]) + "x" + std::to_string(c[1]));
    }
    const int adapted_cases[][2] = {
        {1920, 1200}, {2560, 1600},                 // 16:10
        {2560, 1080}, {3440, 1440},                 // 21:9
        {3840, 1600},                               // 24:10
        {5120, 1440},                               // 32:9
        {1280, 1024},                               // 5:4
        {3840, 1080},                               // 32:9 console cap
    };
    for (const auto& c : adapted_cases) {
        CHECK_MSG(nxrt::display_plan::non_16_9_aspect(c[0], c[1]), std::to_string(c[0]) + "x" + std::to_string(c[1]));
    }
    // The band boundary is exclusive on both sides, matching the shared renderer's 1.72..1.85 check.
    CHECK(!nxrt::display_plan::non_16_9_aspect(3440, 2000));   // exactly 1.72
    CHECK(nxrt::display_plan::non_16_9_aspect(3440, 2001));    // below 1.72
    CHECK(!nxrt::display_plan::non_16_9_aspect(3400, 1838));   // 1.8498, inside the band
    CHECK(nxrt::display_plan::non_16_9_aspect(3400, 1837));    // 1.8508, above 1.85
    CHECK(!nxrt::display_plan::non_16_9_aspect(0, 1080));
    CHECK(!nxrt::display_plan::non_16_9_aspect(1920, 0));
}

NXTEST(ultrawide_base_sizes_preserve_the_supported_ratios) {
    struct Case {
        int in_w, in_h;
        int out_w, out_h;
    };
    const Case cases[] = {
        {3440, 1440, 3440, 1440},   // 21:9
        {2560, 1080, 2560, 1080},   // 21:9
        {5120, 1440, 3840, 1080},   // 32:9, proportionally capped
        {3840, 1600, 3840, 1600},   // 24:10
        {2560, 1600, 2560, 1600},   // 16:10
        {1920, 1200, 1920, 1200},   // 16:10
        {3840, 2160, 3840, 2160},   // 4K
        {3430, 1344, 3424, 1344},   // compositor-constrained 3440x1440 window
        {7680, 2160, 3840, 1080},   // very wide input, capped by width
    };
    for (const Case& c : cases) {
        const Size got = nxrt::display_plan::ultrawide_base_size(c.in_w, c.in_h);
        CHECK_MSG(same_size(got, c.out_w, c.out_h),
                  std::to_string(c.in_w) + "x" + std::to_string(c.in_h) + " -> " +
                      std::to_string(got.width) + "x" + std::to_string(got.height));
    }
    CHECK(same_size(nxrt::display_plan::ultrawide_base_size(0, 1440), 0, 0));
    CHECK(same_size(nxrt::display_plan::ultrawide_base_size(3440, 0), 0, 0));
    CHECK(same_size(nxrt::display_plan::ultrawide_base_size(-3440, 1440), 0, 0));
}

NXTEST(ultrawide_render_sizes_follow_the_quality_share) {
    struct Case {
        int base_w, base_h;
        double share;
        int out_w, out_h;
    };
    const Case cases[] = {
        {3440, 1440, 1.0, 3440, 1440},                 // native
        {3440, 1440, 2.0 / 3.0, 2292, 960},            // quality, 4-pixel aligned width
        {3440, 1440, 0.5, 1720, 720},                  // performance
        {3840, 1080, 1.0 / 3.0, 1280, 360},            // ultra performance on 32:9
        {2560, 1080, 0.58, 1484, 628},                 // balanced, rounded to 4 pixels
        {640, 360, 0.25, 640, 360},                    // the minimum bounds
    };
    for (const Case& c : cases) {
        const Size got = nxrt::display_plan::ultrawide_render_size(c.base_w, c.base_h, c.share);
        CHECK_MSG(same_size(got, c.out_w, c.out_h),
                  std::to_string(c.base_w) + "x" + std::to_string(c.base_h) + " share " +
                      std::to_string(c.share) + " -> " + std::to_string(got.width) + "x" + std::to_string(got.height));
    }
    CHECK(same_size(nxrt::display_plan::ultrawide_render_size(3440, 1440, 0.0), 0, 0));
    CHECK(same_size(nxrt::display_plan::ultrawide_render_size(3440, 1440, -0.5), 0, 0));
    CHECK(same_size(nxrt::display_plan::ultrawide_render_size(0, 1440, 1.0), 0, 0));
}

NXTEST(boot_window_selection_covers_windowed_and_fullscreen_starts) {
    struct Case {
        bool fullscreen;
        int gfx_w, gfx_h;
        int controls_w, controls_h;
        int display_w, display_h;
        int out_w, out_h;
        WindowSizeSource source;
    };
    const Case cases[] = {
        // Windowed auto: the launcher writes 0/0 and controls.ini has no size, so the display mode decides.
        {false, 0, 0, 0, 0, 3440, 1440, 3440, 1440, WindowSizeSource::Display},
        // Explicit launcher resolution and its [gfx] window size.
        {false, 3440, 1440, 0, 0, 3440, 1440, 3440, 1440, WindowSizeSource::GfxSetting},
        {false, 2560, 1080, 0, 0, 3440, 1440, 2560, 1080, WindowSizeSource::GfxSetting},
        {false, 5120, 1440, 0, 0, 3440, 1440, 5120, 1440, WindowSizeSource::GfxSetting},
        // controls.ini's window size is the next choice when [gfx] has no pair.
        {false, 0, 1080, 1920, 1200, 2560, 1440, 1920, 1200, WindowSizeSource::ControlsIni},
        {false, 0, 0, 2560, 1600, 3440, 1440, 2560, 1600, WindowSizeSource::ControlsIni},
        // Fullscreen starts at the display mode and ignores both file sizes.
        {true, 1920, 1080, 1280, 720, 3440, 1440, 3440, 1440, WindowSizeSource::Display},
        {true, 0, 0, 0, 0, 5120, 1440, 5120, 1440, WindowSizeSource::Display},
        // Auto windowed sizes cap at 1440 lines preserving the display aspect.
        {false, 0, 0, 0, 0, 3840, 2160, 2560, 1440, WindowSizeSource::Display},
        {false, 0, 0, 0, 0, 2560, 1600, 2304, 1440, WindowSizeSource::Display},
        {false, 0, 0, 0, 0, 5120, 1440, 5120, 1440, WindowSizeSource::Display},
        // No usable display: fall back to 1280x720.
        {false, 0, 0, 0, 0, 0, 0, 1280, 720, WindowSizeSource::Fallback},
        {false, 0, 0, 0, 0, 100, 100, 1280, 720, WindowSizeSource::Fallback},
        {true, 0, 0, 0, 0, 0, 0, 1280, 720, WindowSizeSource::Fallback},
    };
    for (const Case& c : cases) {
        const BootWindow got = nxrt::display_plan::boot_window_size(
            c.fullscreen, c.gfx_w, c.gfx_h, c.controls_w, c.controls_h, c.display_w, c.display_h);
        CHECK_MSG(got.width == c.out_w && got.height == c.out_h && got.source == c.source,
                  "fullscreen " + std::to_string(c.fullscreen ? 1 : 0) + " display " +
                      std::to_string(c.display_w) + "x" + std::to_string(c.display_h) + " -> " +
                      std::to_string(got.width) + "x" + std::to_string(got.height));
    }
}

NXTEST(ultrawide_boot_intent_matches_the_reference_3440x1440_case) {
    // A 3440x1440 auto-display window is the non-16:9 case from the release log: mode 2 at
    // 3440x1440 base, native quality 3440x1440; a 16:9 window stays on the console path.
    CHECK(nxrt::display_plan::non_16_9_aspect(3440, 1440));
    const Size base = nxrt::display_plan::ultrawide_base_size(3440, 1440);
    CHECK(same_size(base, 3440, 1440));
    CHECK(same_size(nxrt::display_plan::ultrawide_render_size(base.width, base.height, 1.0), 3440, 1440));
    CHECK(!nxrt::display_plan::non_16_9_aspect(1920, 1080));
    CHECK(!nxrt::display_plan::non_16_9_aspect(2560, 1440));
    CHECK(!nxrt::display_plan::non_16_9_aspect(3840, 2160));
}

NXTEST(active_pixel_size_replaces_a_constrained_window_request) {
    CHECK(same_size(nxrt::display_plan::window_pixel_size(3430, 1344, 3440, 1440), 3430, 1344));
    CHECK(same_size(nxrt::display_plan::window_pixel_size(3440, 1440, 3440, 1440), 3440, 1440));
    CHECK(same_size(nxrt::display_plan::window_pixel_size(0, 0, 3440, 1440), 3440, 1440));
    CHECK(same_size(nxrt::display_plan::window_pixel_size(3430, 0, 3440, 1440), 3440, 1440));
}

NXTEST(preview_output_resolution_matches_the_shared_layout) {
    struct Case {
        const char* out_res;
        const char* ultrawide;
        int out_w, out_h;
    };
    const Case cases[] = {
        {"1920x1080", "auto", 1920, 1080},
        {"2560x1440", "auto", 2560, 1440},
        {"3840x2160", "auto", 3840, 2160},
        {"1920x1200", "auto", 1920, 1200},
        {"2560x1600", "auto", 2560, 1600},
        {"2560x1080", "auto", 2560, 1080},
        {"3440x1440", "auto", 3440, 1440},
        {"3840x1600", "auto", 3840, 1600},
        {"5120x1440", "auto", 3840, 1080},
        // Ultrawide off keeps the 16:9 picture inside the selected output rectangle.
        {"3440x1440", "off", 2560, 1440},
        {"2560x1600", "off", 2560, 1440},
        {"5120x1440", "off", 2560, 1440},
    };
    for (const Case& c : cases) {
        int w = 0, h = 0;
        nxrt::play::resolve_preview_output_size(c.out_res, c.ultrawide, &w, &h);
        CHECK_MSG(w == c.out_w && h == c.out_h,
                  std::string(c.out_res) + " " + c.ultrawide + " -> " + std::to_string(w) + "x" + std::to_string(h));
    }
}

NXTEST(desktop_size_matches_the_primary_display_mode) {
    REQUIRE(nxrt::platform::init());
    int display_count = 0;
    SDL_DisplayID* ids = SDL_GetDisplays(&display_count);
    SDL_DisplayID primary = SDL_GetPrimaryDisplay();
    if (!primary && ids && display_count > 0) primary = ids[0];
    const SDL_DisplayMode* mode = primary ? SDL_GetDesktopDisplayMode(primary) : nullptr;
    int w = -1, h = -1;
    const bool ok = nxrt::platform::desktop_size(&w, &h);
    if (mode && mode->w > 0 && mode->h > 0) {
        CHECK(ok);
        CHECK_EQ(w, mode->w);
        CHECK_EQ(h, mode->h);
    } else {
        CHECK(!ok);
        CHECK_EQ(w, 0);
        CHECK_EQ(h, 0);
    }
    if (ids) SDL_free(ids);
    nxrt::platform::shutdown();
    int after_w = -1, after_h = -1;
    CHECK(!nxrt::platform::desktop_size(&after_w, &after_h));
    CHECK_EQ(after_w, 0);
    CHECK_EQ(after_h, 0);
}
