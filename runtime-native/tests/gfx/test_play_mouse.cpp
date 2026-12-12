// SPDX-License-Identifier: GPL-3.0-or-later
// The shared mouse -> right-stick conversion (src/gfx/play/play_mouse_cam.h). These are the properties the XB2/XB3
// external input source relies on: a mouse count is a displacement, the stick is a per-frame velocity, and the guest
// samples the shared pad memory once per frame at a phase we do not control.
#include "test_framework.h"

#include <cmath>
#include <cstdint>

#include "play/play_mouse_cam.h"

NXTEST_GROUP(play_mouse)

namespace {

using nxrt::play::MouseCamera;

bool near(double a, double b, double eps = 1e-9) { return std::fabs(a - b) <= eps; }

}  // namespace

// One count is a quarter of a stick at counts_per_full = 4, not a decaying spike: a later poll in the same frame and the
// first poll of the next frame must not change it to some fraction of that.
NXTEST(single_count_is_delivered_once) {
    MouseCamera m;
    m.add(1.0, 0.0);
    for (int poll = 0; poll < 8; ++poll) {   // eight 5 ms polls inside frame 100
        const MouseCamera::Output o = m.sample(100, 4.0);
        CHECK(near(o.x, 0.25));
        CHECK(near(o.y, 0.0));
    }
    CHECK(near(m.sample(101, 4.0).x, 0.0));   // consumed once
    CHECK(near(m.sample(101, 4.0).x, 0.0));
    CHECK(near(m.pending_x(), 0.0));
}

// The old accumulator held ~10 ms of memory, so a slow move (1 count per 60 Hz frame) was visible for one poll and decayed
// to ~2 % before the guest's next read. With per-frame bucketing every frame carries the count the mouse made in it.
NXTEST(slow_continuous_move_never_drops_to_zero) {
    MouseCamera m;
    for (int frame = 0; frame < 120; ++frame) {
        for (int poll = 0; poll < 4; ++poll) m.add(poll == 0 ? 1.0 : 0.0, 0.0);   // one count in each frame
        const MouseCamera::Output o = m.sample(static_cast<uint64_t>(frame), 8.0);
        CHECK(o.x > 0.0);
        CHECK(near(o.x, 0.125));
    }
}

// Sub-count motion (a slow, high-DPI mouse) is kept as a fraction and added up exactly; nothing is rounded to zero.
NXTEST(fractional_counts_accumulate) {
    MouseCamera m;
    double sum = 0.0;
    for (int frame = 0; frame < 40; ++frame) {
        m.add(0.1, 0.0);
        const MouseCamera::Output o = m.sample(static_cast<uint64_t>(frame), 1.0);
        CHECK(near(o.x, 0.1, 1e-12));
        sum += o.x;
    }
    CHECK(near(sum, 4.0, 1e-9));
}

// The counts the game gets back (stick * counts_per_full) are the counts the mouse made, over a run where nothing is
// clamped: the conversion loses no motion.
NXTEST(counts_are_conserved) {
    MouseCamera m;
    const double full = 8.0;
    const double counts[] = {3, 1, 0, 7, 2, 5, 4, 0, 6, 2, 1, 8, 3, 0, 2, 4};
    double fed = 0.0, got = 0.0;
    for (int frame = 0; frame < 16; ++frame) {
        m.add(counts[frame], 0.0);
        fed += counts[frame];
        got += m.sample(static_cast<uint64_t>(frame), full).x * full;
    }
    CHECK(near(got, fed, 1e-9));
}

// A flick past full deflection is handed out over the next frames instead of being clamped away.
NXTEST(large_flick_is_spread_over_frames) {
    MouseCamera m;
    const double full = 8.0;
    m.add(20.0, 0.0);   // 2.5 frames of full stick
    const double out[] = {m.sample(0, full).x, m.sample(1, full).x, m.sample(2, full).x, m.sample(3, full).x};
    CHECK(near(out[0], 1.0));
    CHECK(near(out[1], 1.0));
    CHECK(near(out[2], 0.5));
    CHECK(near(out[3], 0.0));
    CHECK(near((out[0] + out[1] + out[2]) * full, 20.0));
}

// ... but only for two frames: a huge flick must not keep the camera sliding on.
NXTEST(carry_is_bounded) {
    MouseCamera m;
    m.add(1000.0, 0.0);
    CHECK(near(m.sample(0, 8.0).x, 1.0));
    CHECK(near(m.sample(1, 8.0).x, 1.0));
    CHECK(near(m.sample(2, 8.0).x, 1.0));
    CHECK(near(m.sample(3, 8.0).x, 0.0));
    CHECK(near(m.sample(4, 8.0).x, 0.0));
}

// The value the guest reads does not depend on where in the frame it reads the pad.
// Counts that arrived since the previous frame are turned into the deflection at the first poll of the new frame, and
// every later poll of that frame returns exactly the same value.
NXTEST(sample_is_held_for_the_whole_frame) {
    MouseCamera m;
    m.add(5.0, 0.0);   // the frame's motion, before this frame's first poll
    for (int poll = 0; poll < 8; ++poll) CHECK(near(m.sample(7, 8.0).x, 0.625));   // 5 / 8, every poll
}

// A frame's value is fixed when the frame opens: counts that arrive after that first poll belong to the next frame
// (in production the SDL pump runs at the frame boundary, before the guest reads the pad).
NXTEST(counts_after_the_first_poll_go_to_the_next_frame) {
    MouseCamera m;
    CHECK(near(m.sample(7, 8.0).x, 0.0));   // frame 7 opened with nothing pending
    m.add(5.0, 0.0);                        // arrived later in frame 7
    CHECK(near(m.sample(7, 8.0).x, 0.0));   // frame 7's value was already published
    CHECK(near(m.sample(8, 8.0).x, 0.625)); // delivered by the next frame
}

// Opposite directions on consecutive frames give opposite sticks of the same size (no direction-dependent decay).
NXTEST(reversal_is_symmetric) {
    MouseCamera m;
    m.add(4.0, 0.0);
    const double right = m.sample(0, 8.0).x;
    m.add(-4.0, 0.0);
    const double left = m.sample(1, 8.0).x;
    CHECK(near(right, 0.5));
    CHECK(near(left, -0.5));
    CHECK(near(right, -left));
}

// The two axes are independent: a diagonal move is not a rotation of the counts.
NXTEST(diagonal_axes_are_independent) {
    MouseCamera m;
    m.add(4.0, 8.0);   // SDL: +y is down
    const MouseCamera::Output o = m.sample(0, 8.0);
    CHECK(near(o.x, 0.5));
    CHECK(near(o.y, -1.0));   // pad +y is up: a downward mouse move looks down
}

NXTEST(invert_y_flips_only_the_vertical) {
    MouseCamera m;
    m.add(4.0, 8.0);
    const MouseCamera::Output o = m.sample(0, 8.0, /*invert_y=*/true);
    CHECK(near(o.x, 0.5));
    CHECK(near(o.y, 1.0));
}

// No input is no stick, on every frame, and nothing creeps out of the carry.
NXTEST(zero_stays_zero) {
    MouseCamera m;
    for (uint64_t frame = 0; frame < 200; ++frame) {
        const MouseCamera::Output o = m.sample(frame, 8.0);
        CHECK(near(o.x, 0.0));
        CHECK(near(o.y, 0.0));
    }
    CHECK(near(m.pending_x(), 0.0));
    CHECK(near(m.pending_y(), 0.0));
}

// The same mouse speed turns the camera the same amount at any frame rate: the counts arriving in a frame scale with the
// frame length, so the summed stick over a second is the same. (30/60/120 fps, 48 counts/s for one second; below the
// carry ceiling so nothing is clamped.)
NXTEST(frame_rate_independence) {
    MouseCamera m;
    const double full = 8.0;
    double totals[3] = {};
    const double rates[3] = {30.0, 60.0, 120.0};
    for (int r = 0; r < 3; ++r) {
        m.reset();
        const double counts_per_frame = 48.0 / rates[r];
        const int frames = static_cast<int>(rates[r]);
        double sum = 0.0;
        for (int frame = 0; frame < frames; ++frame) {
            m.add(counts_per_frame, 0.0);
            sum += m.sample(static_cast<uint64_t>(frame), full).x;
        }
        totals[r] = sum;
    }
    CHECK(near(totals[0], 6.0, 1e-9));   // 48 counts/s / 8 counts per full stick = 6 full-stick frames per second
    CHECK(near(totals[1], totals[0], 1e-9));
    CHECK(near(totals[2], totals[0], 1e-9));
}

// Releasing the pointer must not leave a deflection or pending counts behind.
NXTEST(reset_forgets_pending_motion) {
    MouseCamera m;
    m.add(100.0, 50.0);
    (void)m.sample(0, 8.0);
    m.reset();
    CHECK(near(m.pending_x(), 0.0));
    CHECK(near(m.pending_y(), 0.0));
    CHECK(near(m.sample(1, 8.0).x, 0.0));
    CHECK(near(m.sample(1, 8.0).y, 0.0));
    CHECK(near(m.sample(2, 8.0).x, 0.0));
}

// The live F1 slider may change counts_per_full between frames; the pending counts are rescaled, not dropped.
NXTEST(stick_scale_change_keeps_pending_counts) {
    MouseCamera m;
    m.add(4.0, 0.0);
    CHECK(near(m.sample(0, 8.0).x, 0.5));
    m.add(4.0, 0.0);
    CHECK(near(m.sample(1, 4.0).x, 1.0));   // 4 counts at the new full scale
}
