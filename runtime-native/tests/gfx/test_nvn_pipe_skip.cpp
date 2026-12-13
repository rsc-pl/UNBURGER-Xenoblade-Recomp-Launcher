// SPDX-License-Identifier: GPL-3.0-or-later
// The [nvn] pipe_skip rule (src/gfx/nvn/nvn_pipe_skip.h): a draw may be skipped while its pipeline compiles only when its
// pass targets are redrawn soon or are the window-shaped main target. A target drawn once and then sampled makes the draw
// build the missing shader parts at the draw, so its first-use output is complete. These cases are pure and do not open a GPU
// device.
#include <cstdint>
#include <cstdio>

#include "nvn_pipe_skip.h"
#include "test_framework.h"

NXTEST_GROUP(gfx_nvn_pipe_skip)

namespace {

using nxrt::nvn::be::gpu::PipeSkip;
using nxrt::nvn::be::gpu::PipeSkipStamp;
using nxrt::nvn::be::gpu::PipeSkipTarget;

PipeSkipTarget target(uint32_t id, uint32_t width, uint32_t height) {
    PipeSkipTarget t;
    t.id = id;
    t.width = width;
    t.height = height;
    return t;
}

PipeSkipTarget main_target(uint32_t id) {
    PipeSkipTarget t = target(id, 1280, 720);
    t.present = true;
    t.target_2d = true;
    return t;
}

}  // namespace

// The configured names map to the four modes; an unknown value keeps the recent default.
NXTEST(mode_strings) {
    CHECK(nxrt::nvn::be::gpu::pipe_skip_mode_from_string("recent") == PipeSkip::Recent);
    CHECK(nxrt::nvn::be::gpu::pipe_skip_mode_from_string("any") == PipeSkip::Any);
    CHECK(nxrt::nvn::be::gpu::pipe_skip_mode_from_string("all") == PipeSkip::All);
    CHECK(nxrt::nvn::be::gpu::pipe_skip_mode_from_string("never") == PipeSkip::Never);
    CHECK(nxrt::nvn::be::gpu::pipe_skip_mode_from_string("off") == PipeSkip::Never);
    CHECK(nxrt::nvn::be::gpu::pipe_skip_mode_from_string("0") == PipeSkip::Never);
    CHECK(nxrt::nvn::be::gpu::pipe_skip_mode_from_string("unexpected") == PipeSkip::Recent);
}

// A main target is a plain 2D image with the window's shape and at least a quarter of its size.
NXTEST(main_target_shape) {
    PipeSkipTarget t = main_target(1);
    CHECK(nxrt::nvn::be::gpu::pipe_skip_main_target(t, 1920, 1080));
    CHECK(nxrt::nvn::be::gpu::pipe_skip_main_target(t, 3840, 2160));    // 1280x720 is a third of 4K
    t.width = 960;
    t.height = 540;
    CHECK(nxrt::nvn::be::gpu::pipe_skip_main_target(t, 3840, 2160));    // exactly a quarter is enough
    t.width = 640;
    CHECK(!nxrt::nvn::be::gpu::pipe_skip_main_target(t, 1920, 1080));   // too small
    t = main_target(1);
    t.layers = 2;
    CHECK(!nxrt::nvn::be::gpu::pipe_skip_main_target(t, 1920, 1080));   // an array is not the main target
    t = main_target(1);
    t.target_2d = false;
    CHECK(!nxrt::nvn::be::gpu::pipe_skip_main_target(t, 1920, 1080));   // a cube or 3D target is not
    t = main_target(1);
    t.present = false;
    CHECK(!nxrt::nvn::be::gpu::pipe_skip_main_target(t, 1920, 1080));   // only the window texture
    PipeSkipTarget offscreen = target(2, 1280, 720);
    offscreen.target_2d = true;
    PipeSkipStamp no_history;
    CHECK(!nxrt::nvn::be::gpu::pipe_skip_may_defer(PipeSkip::Recent, 1920, 1080, 100, &offscreen, &no_history, 1));
}

// A target counts as recent only when it was drawn in one of the two frames before the current one.
NXTEST(recent_stamp_window) {
    PipeSkipStamp stamp;
    CHECK(!nxrt::nvn::be::gpu::pipe_skip_target_recent(stamp, 100));   // never drawn
    stamp.last = 99;
    CHECK(nxrt::nvn::be::gpu::pipe_skip_target_recent(stamp, 100));    // last frame
    stamp.last = 98;
    CHECK(nxrt::nvn::be::gpu::pipe_skip_target_recent(stamp, 100));    // two frames back
    stamp.last = 97;
    CHECK(!nxrt::nvn::be::gpu::pipe_skip_target_recent(stamp, 100));   // three frames back
    stamp.last = 100;
    stamp.prev = 98;
    CHECK(nxrt::nvn::be::gpu::pipe_skip_target_recent(stamp, 100));    // drawn earlier in this frame, then two frames back
    stamp.prev = 97;
    CHECK(!nxrt::nvn::be::gpu::pipe_skip_target_recent(stamp, 100));
}

// Recent (the default): a one-shot target makes the draw build its missing parts now, so first use is complete.
NXTEST(first_use_one_shot_target_is_not_deferred) {
    PipeSkipTarget one_shot = target(7, 512, 512);
    PipeSkipStamp stamp;
    CHECK(!nxrt::nvn::be::gpu::pipe_skip_may_defer(PipeSkip::Recent, 1920, 1080, 100, &one_shot, &stamp, 1));
}

// The window texture is presented every frame, so it may be skipped on its first frame too.
NXTEST(first_use_window_target_may_be_deferred) {
    PipeSkipTarget window = main_target(7);
    PipeSkipStamp stamp;
    CHECK(nxrt::nvn::be::gpu::pipe_skip_may_defer(PipeSkip::Recent, 1920, 1080, 100, &window, &stamp, 1));
}

// Recent: a target drawn again next frame may be skipped while its pipeline compiles.
NXTEST(redrawn_target_may_be_deferred) {
    PipeSkipTarget redrawn = target(7, 512, 512);
    PipeSkipStamp stamp;
    stamp.last = 99;
    CHECK(nxrt::nvn::be::gpu::pipe_skip_may_defer(PipeSkip::Recent, 1920, 1080, 100, &redrawn, &stamp, 1));
}

// Recent: every attachment must qualify, so one one-shot target blocks the skip even beside a redrawn one.
NXTEST(recent_requires_every_attachment) {
    PipeSkipTarget targets[2] = {target(1, 1280, 720), target(2, 512, 512)};
    PipeSkipStamp stamps[2] = {};
    stamps[0].last = 99;
    CHECK(!nxrt::nvn::be::gpu::pipe_skip_may_defer(PipeSkip::Recent, 1920, 1080, 100, targets, stamps, 2));
    stamps[1].last = 99;
    CHECK(nxrt::nvn::be::gpu::pipe_skip_may_defer(PipeSkip::Recent, 1920, 1080, 100, targets, stamps, 2));
}

// Any: one redrawn attachment is enough. All: no history is needed. Never: no draw waits.
NXTEST(any_all_and_never_modes) {
    PipeSkipTarget targets[2] = {target(1, 1280, 720), target(2, 512, 512)};
    PipeSkipStamp stamps[2] = {};
    stamps[0].last = 99;
    CHECK(nxrt::nvn::be::gpu::pipe_skip_may_defer(PipeSkip::Any, 1920, 1080, 100, targets, stamps, 2));
    stamps[0] = {};
    CHECK(!nxrt::nvn::be::gpu::pipe_skip_may_defer(PipeSkip::Any, 1920, 1080, 100, targets, stamps, 2));
    CHECK(nxrt::nvn::be::gpu::pipe_skip_may_defer(PipeSkip::All, 1920, 1080, 100, targets, stamps, 2));
    CHECK(!nxrt::nvn::be::gpu::pipe_skip_may_defer(PipeSkip::Never, 1920, 1080, 100, targets, stamps, 2));
}

// A pass with no attachment cannot be redrawn through this rule: recent builds at the draw, all still skips.
NXTEST(no_attachments) {
    CHECK(!nxrt::nvn::be::gpu::pipe_skip_may_defer(PipeSkip::Recent, 1920, 1080, 100, nullptr, nullptr, 0));
    CHECK(nxrt::nvn::be::gpu::pipe_skip_may_defer(PipeSkip::All, 1920, 1080, 100, nullptr, nullptr, 0));
}
