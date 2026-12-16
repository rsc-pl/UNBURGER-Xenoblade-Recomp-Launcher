// SPDX-License-Identifier: GPL-3.0-or-later
// Bounded render instrumentation: the pure decisions the aggregate counters and the hitch-line
// classification use (include/nxrt/render_stats.h). The counters themselves need a running GPU; these
// tests keep the names, the wall/CPU/runqueue split and the guest-stall threshold from drifting.
#include <cstdint>

#include "nxrt/render_stats.h"
#include "test_framework.h"

NXTEST_GROUP(gfx_nvn_render_instrumentation)

using namespace nxrt::nvn;

NXTEST(arm_sites_have_a_stable_name) {
    // The slow-arm diagnostic prints the site, so every value the production paths pass has a name.
    CHECK(arm_site_name(ArmSite::FirstUse) != nullptr);
    CHECK(arm_site_name(ArmSite::CapturePoll) != nullptr);
    CHECK(arm_site_name(ArmSite::SpanWritten) != nullptr);
    CHECK(arm_site_name(ArmSite::MirrorFill) != nullptr);
    CHECK(arm_site_name(ArmSite::CopyBatch) != nullptr);
    CHECK(arm_site_name(ArmSite::Other) != nullptr);
}

NXTEST(blocked_time_is_wall_minus_cpu_and_runqueue) {
    // 50 ms wall, 6 ms of CPU and 4 ms runnable: 40 ms blocked (a driver mutex, futex or allocation).
    CHECK_EQ(render_blocked_ns(50 * 1000000ull, 6 * 1000000ull, 4 * 1000000ull), 40 * 1000000ull);
    // A fully accounted interval has no blocked time.
    CHECK_EQ(render_blocked_ns(10, 6, 4), 0ull);
    // Samples that do not line up never underflow.
    CHECK_EQ(render_blocked_ns(1, 0, 2), 0ull);
    CHECK_EQ(render_blocked_ns(0, 5, 5), 0ull);
    // Saturation, not a wrapped difference, when CPU plus runqueue exceeds the wall time.
    CHECK_EQ(render_blocked_ns(100, UINT64_MAX - 10, 100), 0ull);
}

NXTEST(guest_stall_needs_an_idle_render_thread_and_a_guest_gap) {
    const uint64_t frame = 60 * 1000000ull;
    CHECK(guest_stall_while_render_idle(54 * 1000000ull, 60 * 1000000ull, frame));   // signature 2 in the PA0 log
    CHECK(!guest_stall_while_render_idle(0, 60 * 1000000ull, frame));                 // renderer busy
    CHECK(!guest_stall_while_render_idle(54 * 1000000ull, 0, frame));                 // no guest gap
    CHECK(guest_stall_while_render_idle(frame / 2, frame / 2, frame));                // exactly half is enough
    CHECK(!guest_stall_while_render_idle(frame / 2 - 1, frame, frame));
    CHECK(!guest_stall_while_render_idle(0, 0, 0));                                  // no frame time, no claim
}

NXTEST(wait_overlaps_frame_matches_only_the_interval) {
    const uint64_t frame0 = 1000, frame1 = 2000;
    CHECK(wait_overlaps_frame(1200, 1800, frame0, frame1));      // fully inside
    CHECK(wait_overlaps_frame(500, 1200, frame0, frame1));       // started before, ends inside
    CHECK(wait_overlaps_frame(1800, 2500, frame0, frame1));      // starts inside, ends after
    CHECK(wait_overlaps_frame(500, 2500, frame0, frame1));       // covers the frame
    CHECK(wait_overlaps_frame(999, 1001, frame0, frame1));       // 1 tick into the frame
    CHECK(wait_overlaps_frame(1999, 2001, frame0, frame1));      // 1 tick before its end
    CHECK(!wait_overlaps_frame(2000, 2500, frame0, frame1));     // starts on the end boundary
    CHECK(!wait_overlaps_frame(500, 1000, frame0, frame1));      // ends on the start boundary
    CHECK(!wait_overlaps_frame(0, 1000, frame0, frame1));        // entirely before
    CHECK(!wait_overlaps_frame(2000, 3000, frame0, frame1));     // entirely after
    CHECK(!wait_overlaps_frame(1500, 1500, frame0, frame1));     // empty wait
    CHECK(!wait_overlaps_frame(1200, 1800, frame1, frame0));     // empty or reversed frame
}

NXTEST(counter_delta_saturates_on_a_decrease) {
    CHECK_EQ(counter_delta(10, 25), 15ull);
    CHECK_EQ(counter_delta(25, 25), 0ull);
    CHECK_EQ(counter_delta(25, 10), 0ull);       // reset or wrap: no forged growth
    CHECK_EQ(counter_delta(0, 0), 0ull);
    CHECK_EQ(counter_delta(0, UINT64_MAX), UINT64_MAX);
}

NXTEST(preupload_byte_budget_keeps_the_first_texture_and_the_tail) {
    // The first texture of a submission is always uploaded, even when it alone exceeds the budget.
    CHECK(preupload_fits_bytes(0, 0, 10 * 1024 * 1024, 4 * 1024 * 1024));
    // A later one only when it fits what is left. 1 MiB used of 4 MiB: 3 MiB more fits, one byte more does not.
    CHECK(preupload_fits_bytes(1, 1 * 1024 * 1024, 3 * 1024 * 1024, 4 * 1024 * 1024));
    CHECK(!preupload_fits_bytes(1, 1 * 1024 * 1024, 3 * 1024 * 1024 + 1, 4 * 1024 * 1024));
    // An exact fit is allowed, and an exhausted budget admits nothing more.
    CHECK(preupload_fits_bytes(1, 0, 4 * 1024 * 1024, 4 * 1024 * 1024));
    CHECK(!preupload_fits_bytes(2, 4 * 1024 * 1024, 1, 4 * 1024 * 1024));
    // No overflow when the usage and the size are both large.
    CHECK(!preupload_fits_bytes(1, UINT64_MAX - 1, 8, UINT64_MAX));
}

NXTEST(preupload_image_budget_counts_only_new_images) {
    // The first new image of a submission always fits, including a configured zero limit.
    CHECK(preupload_fits_images(0, true, 4));
    CHECK(preupload_fits_images(0, true, 0));
    // The limit bounds new images only; a texture that already has an image does not use the budget.
    CHECK(preupload_fits_images(3, true, 4));
    CHECK(!preupload_fits_images(4, true, 4));
    CHECK(preupload_fits_images(4, false, 4));
    CHECK(preupload_fits_images(64, false, 1));
    // After the first image, an exhausted budget admits no further new image.
    CHECK(!preupload_fits_images(1, true, 1));
}
