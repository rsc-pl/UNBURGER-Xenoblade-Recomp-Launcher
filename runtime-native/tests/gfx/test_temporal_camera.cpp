// SPDX-License-Identifier: GPL-3.0-or-later
// The temporal camera parser and jitter (src/gfx/extras/temporal.cpp) on synthetic camera blocks, without a GPU.
//
// Xenoblade X's G-buffer camera block is row-major and packs view, projection and view-projection together; the runtime's
// shared block is column-major with the view-projection first. Both must be recognised, and only the matching layout may be jittered.
#include <cmath>
#include <cstdint>
#include <cstring>

#include "test_framework.h"

#include "extras/temporal.h"
#include "nvn_temporal_output.h"
#include "nxrt/config.h"
#include "nxrt/game.h"

NXTEST_GROUP(temporal_camera)

namespace {

void set_row_major(float* f, int row, int col, float value) { f[row * 4 + col] = value; }

void use_xcx_game() {
    static nxrt::game::Info game;
    game.id = "xcxns2";
    nxrt::game::set_current(&game);
}

// An XBX camera block: view identity, a standard reversed-Z projection, and view-projection = projection * view.
void make_xcx_camera(uint32_t* words, float jitter_x = 0.0f, float jitter_y = 0.0f) {
    float f[44] = {};

    set_row_major(f, 0, 0, 1.0f);
    set_row_major(f, 1, 1, 1.0f);
    set_row_major(f, 2, 2, 1.0f);

    set_row_major(f + 12, 0, 0, 1.5f);
    set_row_major(f + 12, 1, 1, 1.5f);
    set_row_major(f + 12, 2, 3, 1.0f);
    set_row_major(f + 12, 3, 2, -1.0f);
    set_row_major(f + 12, 0, 2, jitter_x);
    set_row_major(f + 12, 1, 2, jitter_y);

    std::memcpy(f + 28, f + 12, sizeof(float) * 16);
    std::memcpy(words, f, sizeof f);
}

float xcx_value(const uint32_t* words, int index) {
    float f[44];
    std::memcpy(f, words, sizeof f);
    return f[index];
}

}  // namespace

NXTEST(xcx_row_major_camera_is_jittered) {
    use_xcx_game();
    uint32_t words[68] = {};
    make_xcx_camera(words);
    CHECK(xcx_value(words, 12 + 2) == 0.0f);
    CHECK(xcx_value(words, 16 + 2) == 0.0f);
    const float projection_y_before = xcx_value(words, 16 + 1);

    CHECK(nxrt::extras::temporal_jitter_block(words, 44, 1920, 1080, 1));

    const float px = xcx_value(words, 12 + 2);
    const float py = xcx_value(words, 16 + 2);
    CHECK(px != 0.0f);
    CHECK(py != 0.0f);
    CHECK(std::fabs(px) < 1.0f);   // a sub-pixel offset, not a different frustum
    CHECK(std::fabs(py) < 1.0f);
    CHECK(xcx_value(words, 16 + 1) == projection_y_before);   // jitter must not change the projection scale (FOV)
    CHECK(xcx_value(words, 28 + 2) == px);
    CHECK(xcx_value(words, 32 + 2) == py);
}

NXTEST(an_already_jittered_xcx_camera_is_left_alone) {
    use_xcx_game();
    uint32_t words[68] = {};
    make_xcx_camera(words, 0.01f, -0.01f);
    CHECK(!nxrt::extras::temporal_jitter_block(words, 44, 1920, 1080, 1));
    CHECK(xcx_value(words, 12 + 2) == 0.01f);
    CHECK(xcx_value(words, 16 + 2) == -0.01f);
}

NXTEST(a_block_that_is_not_a_camera_is_not_jittered) {
    use_xcx_game();
    uint32_t words[68] = {};
    CHECK(!nxrt::extras::temporal_jitter_block(words, 68, 1920, 1080, 1));
}

NXTEST(temporal_render_extent_is_the_colour_region) {
    uint32_t w = 0, h = 0;
    CHECK(nxrt::extras::temporal_render_extent(3840, 2160, 3840, 2160, &w, &h));
    CHECK(w == 3840 && h == 2160);
    // A DRS-sized depth target is resampled to the fixed colour region, not treated as a crop.
    CHECK(nxrt::extras::temporal_render_extent(3840, 2160, 3608, 2032, &w, &h));
    CHECK(w == 3840 && h == 2160);
    CHECK(nxrt::extras::temporal_render_extent(3840, 2160, 3840, 2032, &w, &h));
    CHECK(w == 3840 && h == 2160);
    CHECK(!nxrt::extras::temporal_render_extent(0, 0, 0, 0, &w, &h));
}

NXTEST(xcx_scene_upscaler_follows_the_dlss_upscaler) {
    use_xcx_game();
    nxrt::extras::Settings settings = nxrt::extras::settings();
    nxrt::config_set("dlss", "upscaler", "dlss");

    settings.upscale.mode = nxrt::extras::UpscaleMode::Off;
    nxrt::extras::set_settings(settings);
    CHECK(nxrt::extras::scene_upscale_mode() == nxrt::extras::UpscaleMode::Dlss);

    // FSR 1 / NIS are the post-present window sharpener and must not hide the selected temporal scene backend.
    settings.upscale.mode = nxrt::extras::UpscaleMode::Fsr1;
    nxrt::extras::set_settings(settings);
    CHECK(nxrt::extras::scene_upscale_mode() == nxrt::extras::UpscaleMode::Dlss);

    // An explicitly selected temporal scene upscaler still wins over the host backend choice.
    settings.upscale.mode = nxrt::extras::UpscaleMode::Dlss;
    nxrt::extras::set_settings(settings);
    nxrt::config_set("dlss", "upscaler", "taau");
    CHECK(nxrt::extras::scene_upscale_mode() == nxrt::extras::UpscaleMode::Dlss);
}

// The post-tonemap compute replacement is Xenoblade X only. A matching compute dispatch in any
// other title must keep that title's own reconstruction path.
NXTEST(only_xenoblade_x_uses_the_post_tonemap_compute_replacement) {
    using nxrt::nvn::be::gpu::temporal_output_compute_enabled_for_current_game;
    using nxrt::nvn::be::gpu::temporal_output_compute_title_supported;

    CHECK(temporal_output_compute_title_supported("xcxns2"));
    for (const char* id : {"xc1de", "xc2ns2", "xc3ns2", ""}) {
        CHECK(!temporal_output_compute_title_supported(id));
    }

    struct ScopedGame {
        nxrt::game::Info info;
        const nxrt::game::Info* previous = nxrt::game::current();
        explicit ScopedGame(const char* id) {
            info.id = id;
            nxrt::game::set_current(&info);
        }
        ~ScopedGame() { nxrt::game::set_current(previous); }
    };

    nxrt::extras::Settings settings = nxrt::extras::settings();
    settings.upscale.mode = nxrt::extras::UpscaleMode::Off;
    nxrt::extras::set_settings(settings);
    nxrt::config_set("dlss", "upscaler", "dlss");
    for (const char* id : {"xc1de", "xc2ns2", "xc3ns2"}) {
        ScopedGame game(id);
        CHECK(!temporal_output_compute_enabled_for_current_game());
        // The scene backend selection stays Off for these titles with no [upscale] mode set.
        CHECK(nxrt::extras::scene_upscale_mode() == nxrt::extras::UpscaleMode::Off);
    }
    {
        ScopedGame game("xcxns2");
        CHECK(temporal_output_compute_enabled_for_current_game());
        CHECK(nxrt::extras::scene_upscale_mode() == nxrt::extras::UpscaleMode::Dlss);
    }
}
