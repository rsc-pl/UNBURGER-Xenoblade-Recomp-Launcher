// SPDX-License-Identifier: GPL-3.0-or-later
// Play mode: the shared mouse policy. Which pointer state play mode asks for, and how relative
// movement becomes right-stick camera deflection for a game that has no frame-update hook.
//
// The capture rule is one predicate so the frame-boundary path and the no-hook service cannot
// disagree: a title without GamePlay::frame_update is pumped by keyboard_service, which owns the
// pointer there. The camera conversion is the scheme the Xenoblade 2 boot used: count the relative
// movement for about one frame, scale it by the measured frame period (60 Hz is the reference),
// invert the vertical axis when configured, and keep a small carry so a fast flick is not clamped
// away. XB1 has no game frame clock of its own, so play.cpp ticks frame_clock() once per present.
#pragma once

#include <algorithm>
#include <cmath>
#include <cstdint>

#include "nxrt/input.h"
#include "nxrt/play.h"

namespace nxrt::play {

struct MouseCaptureInputs {
    bool window = false;
    bool focused = false;
    bool minimized = false;
    bool overlay_blocks = false;   // F1 page or on-screen keyboard
    bool cursor_wanted = false;    // the overlay asked for the pointer
    bool capture_enabled = false;  // [play] capture_mouse
    bool camera_capture = false;   // [mouse] camera_capture, the F1 Mouse row
    bool rebinding = false;        // the page is waiting for the next input
    bool jc2_pointer = false;      // the Joy-Con 2 mouse owns the pointer
    bool playing = false;          // the game is in play (frame-boundary path) or capture is allowed (no-hook path)
    bool external_owner = false;   // another input source owns the pointer
};

// True when play mode should hold the pointer in relative mode.
inline bool mouse_capture_wanted(const MouseCaptureInputs& in) {
    return in.window && in.focused && !in.minimized && !in.overlay_blocks && !in.cursor_wanted && in.capture_enabled &&
           in.camera_capture && !in.rebinding && !in.jc2_pointer && in.playing && !in.external_owner;
}

// True when play mode owns the pointer decision on this tick. A title boot that claimed the pointer
// with set_external_mouse_capture (XB3's LiveInput) owns it until it releases: it arms the mode on an
// edge and does not re-arm, so play mode must not release it just because its own predicate is false
// while the claim is held. The caller applies mouse_capture_wanted only when this is true.
inline bool mouse_capture_owned_by_play(const MouseCaptureInputs& in) { return !in.external_owner; }

struct MouseCameraConfig {
    double stick_scale = 8.0;   // mouse counts for a full right-stick deflection
    bool invert_y = false;
};

struct MouseCameraState {
    double acc_x = 0, acc_y = 0;       // relative counts, with about 10 ms of memory
    double carry_x = 0, carry_y = 0;   // the part of a flick that was past full deflection
    uint64_t last_update_ns = 0;
    uint64_t last_frame = ~0ull;
    uint64_t last_frame_ns = 0;
    double frame_s = 1.0 / 60.0;       // smoothed present period
};

struct MouseCameraOutput {
    float rx = 0, ry = 0;
};

inline void mouse_camera_reset(MouseCameraState& s) {
    s = MouseCameraState{};
}

// Adds one sampled relative movement to the camera state and returns the right stick for this tick.
// `clock` is play::frame_clock(): the no-hook path ticks it once per present, and a clock that has
// not moved yet keeps the 60 Hz reference. The accumulator decays by elapsed time, not by call count,
// so a 5 ms sampler and an 8 ms service tick smooth the same way.
inline MouseCameraOutput mouse_camera_update(MouseCameraState& s, const input::MouseDelta& d, const FrameClock& clock,
                                             uint64_t now_ns, const MouseCameraConfig& cfg) {
    const double dt = s.last_update_ns != 0 && now_ns > s.last_update_ns
                          ? static_cast<double>(now_ns - s.last_update_ns) * 1e-9
                          : 0.005;
    s.last_update_ns = now_ns;
    const double decay = std::pow(0.55, std::clamp(dt, 0.001, 0.25) / 0.005);
    s.acc_x = s.acc_x * decay + d.dx;
    s.acc_y = s.acc_y * decay + d.dy;

    const uint64_t frame = clock.frames;
    const uint64_t frame_ns = clock.ns != 0 ? clock.ns : now_ns;
    if (frame != s.last_frame) {
        if (s.last_frame != ~0ull && s.last_frame_ns != 0 && frame_ns > s.last_frame_ns) {
            const double measured = static_cast<double>(frame_ns - s.last_frame_ns) * 1e-9;
            // Loading stalls and impossible periods are not the frame rate.
            if (measured > 0.002 && measured < 0.2) s.frame_s = s.frame_s * 0.8 + measured * 0.2;
        }
        s.last_frame = frame;
        s.last_frame_ns = frame_ns;
    }
    const double frame_scale = std::clamp(s.frame_s * 60.0, 0.25, 3.0);
    const double full = std::max(1.0, cfg.stick_scale);
    const double dy = cfg.invert_y ? -s.acc_y : s.acc_y;
    const double want_x = s.acc_x * frame_scale / full + s.carry_x;
    const double want_y = -dy * frame_scale / full + s.carry_y;
    const double out_x = std::clamp(want_x, -1.0, 1.0);
    const double out_y = std::clamp(want_y, -1.0, 1.0);
    s.carry_x = std::clamp(want_x - out_x, -2.0, 2.0);
    s.carry_y = std::clamp(want_y - out_y, -2.0, 2.0);
    return {static_cast<float>(out_x), static_cast<float>(out_y)};
}

}  // namespace nxrt::play
