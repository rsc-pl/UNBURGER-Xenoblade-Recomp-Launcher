// SPDX-License-Identifier: GPL-3.0-or-later
// Play mode's shared mouse policy: when the pointer is captured, and how relative counts become
// the right-stick camera. Both are pure, so the frame-boundary and no-hook paths can be pinned
// without a window, a compositor or a GPU.
#include <cmath>

#include "nxrt/input.h"
#include "nxrt/play.h"
#include "play/play_engine.h"
#include "play/play_mouse.h"
#include "test_framework.h"

NXTEST_GROUP(play_mouse_policy)

namespace {

using nxrt::play::FrameClock;
using nxrt::play::MouseCameraConfig;
using nxrt::play::MouseCameraOutput;
using nxrt::play::MouseCameraState;
using nxrt::play::MouseCaptureInputs;

MouseCaptureInputs capturing() {
    MouseCaptureInputs in;
    in.window = true;
    in.focused = true;
    in.minimized = false;
    in.overlay_blocks = false;
    in.cursor_wanted = false;
    in.capture_enabled = true;
    in.camera_capture = true;
    in.rebinding = false;
    in.jc2_pointer = false;
    in.playing = true;
    in.external_owner = false;
    return in;
}

bool near(float a, float b, float eps = 0.02f) { return std::fabs(a - b) <= eps; }

}  // namespace

NXTEST(capture_is_wanted_only_in_focused_unobstructed_play) {
    CHECK(nxrt::play::mouse_capture_wanted(capturing()));

    // Every gate that must release the pointer.
    for (int gate = 0; gate < 11; ++gate) {
        MouseCaptureInputs in = capturing();
        switch (gate) {
            case 0: in.window = false; break;
            case 1: in.focused = false; break;
            case 2: in.minimized = true; break;
            case 3: in.overlay_blocks = true; break;
            case 4: in.cursor_wanted = true; break;
            case 5: in.capture_enabled = false; break;
            case 6: in.camera_capture = false; break;
            case 7: in.rebinding = true; break;
            case 8: in.jc2_pointer = true; break;
            case 9: in.playing = false; break;
            default: in.external_owner = true; break;
        }
        CHECK_MSG(!nxrt::play::mouse_capture_wanted(in), "gate " + std::to_string(gate));
    }
}

NXTEST(an_external_pointer_owner_keeps_play_out_of_the_decision) {
    // XB3's boot captures with set_external_mouse_capture and arms the relative mode once, on the
    // edge. Play mode must not act on its own (false) predicate while that claim is held, or it
    // would release the pointer every frame and the camera would never turn. This is the exact
    // regression that removed relative capture from XB3.
    MouseCaptureInputs in = capturing();
    CHECK(nxrt::play::mouse_capture_owned_by_play(in));
    CHECK(nxrt::play::mouse_capture_wanted(in));

    in.external_owner = true;
    CHECK(!nxrt::play::mouse_capture_owned_by_play(in));
    CHECK(!nxrt::play::mouse_capture_wanted(in));
}

NXTEST(camera_uses_relative_counts_and_the_frame_period) {
    const MouseCameraConfig cfg{8.0, false};
    FrameClock clock;
    clock.frames = 1;
    clock.ns = 1000000000ull;

    // 60 Hz reference: eight counts is a full stick.
    {
        MouseCameraState s;
        const MouseCameraOutput o = nxrt::play::mouse_camera_update(s, nxrt::input::MouseDelta{8.0, 0.0, 1}, clock, clock.ns, cfg);
        CHECK(near(o.rx, 1.f));
        CHECK(near(o.ry, 0.f));
    }
    // The same four counts at half the frame rate is the same rotation per second: twice the stick.
    {
        MouseCameraState s;
        s.frame_s = 1.0 / 30.0;
        const MouseCameraOutput o = nxrt::play::mouse_camera_update(s, nxrt::input::MouseDelta{4.0, 0.0, 1}, clock, clock.ns, cfg);
        CHECK(near(o.rx, 1.f));
    }
}

NXTEST(camera_moves_up_and_flips_with_invert_y) {
    FrameClock clock;
    clock.frames = 1;
    clock.ns = 1000000000ull;

    // SDL counts: y is down-positive. Mouse up is a negative dy and must look up (positive stick).
    MouseCameraState s;
    MouseCameraConfig cfg{8.0, false};
    MouseCameraOutput o = nxrt::play::mouse_camera_update(s, nxrt::input::MouseDelta{0.0, -8.0, 1}, clock, clock.ns, cfg);
    CHECK(near(o.ry, 1.f));

    nxrt::play::mouse_camera_reset(s);
    cfg.invert_y = true;
    o = nxrt::play::mouse_camera_update(s, nxrt::input::MouseDelta{0.0, -8.0, 1}, clock, clock.ns, cfg);
    CHECK(near(o.ry, -1.f));
}

NXTEST(camera_keeps_a_fast_flick_and_returns_to_centre) {
    FrameClock clock;
    clock.frames = 1;
    clock.ns = 1000000000ull;
    MouseCameraState s;
    const MouseCameraConfig cfg{8.0, false};
    const MouseCameraOutput first = nxrt::play::mouse_camera_update(s, nxrt::input::MouseDelta{80.0, 0.0, 1}, clock, clock.ns, cfg);
    CHECK(near(first.rx, 1.f));

    // The excess is carried, then the accumulator and the carry decay to zero without a new event.
    for (int i = 1; i < 80; ++i) {
        clock.ns += 5000000ull;
        const MouseCameraOutput o = nxrt::play::mouse_camera_update(s, nxrt::input::MouseDelta{}, clock, clock.ns, cfg);
        if (i == 79) CHECK(near(o.rx, 0.f));
    }
}

NXTEST(mouse_camera_output_reaches_the_engine_right_stick) {
    // The no-hook service writes the camera into Engine::set_aux_sticks; PlaySource already merges
    // the engine output into the pad the guest reads.
    nxrt::play::Engine engine;
    engine.set_aux_sticks(0, 0, 0.5f, -0.5f);
    const nxrt::play::EngineOut out = engine.output(0);
    CHECK(near(out.rx, 0.5f));
    CHECK(near(out.ry, -0.5f));
}
