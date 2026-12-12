// SPDX-License-Identifier: GPL-3.0-or-later
// Mouse counts -> right-stick deflection, bucketed once per game frame.
//
// The guest adds "right stick * camera speed" to its camera once per frame and has no delta time: the stick is a velocity,
// and the camera integrates it over the frame. A mouse is a displacement. The only way the same mouse movement turns the
// camera the same amount at 30, 60 and 120 fps is to hand the guest the counts that arrived during *its* frame, divided by
// the counts that mean a fully deflected stick:
//
//     stick = counts_this_frame / counts_per_full          (clamped to -1..1, excess carried to the next frames)
//
// That is frame-rate independent by construction: counts/s = counts_this_frame * fps, so
// turn/s = stick * speed * fps = counts/s * speed / counts_per_full, and the total turn for C counts is C / counts_per_full
// frames of full stick at every rate.
//
// It is also phase independent, which is what a per-poll decaying accumulator was not: the value is computed at the frame
// boundary and *held* for the rest of the frame, so wherever the guest reads the shared pad memory in its frame it sees
// the same stick. The earlier `acc += d; out = acc * frame_scale / full; acc *= 0.55` design emitted a decaying spike per
// burst: a 1-count move was 1/8 of a stick in one 5 ms poll and 0.55^k of that k polls later, so the guest saw a magnitude
// that depended on where in the frame it happened to sample (small moves rounded away, fast ones jittered).
//
// The counts are consumed, not decayed: nothing is thrown away, only the excess past full deflection is carried (bounded
// to kCarryFrames frames, so a flick cannot slide on).
#pragma once
#include <algorithm>
#include <cstdint>

namespace nxrt::play {

class MouseCamera {
public:
    struct Output {
        double x = 0.0;   // -1..1, + is right
        double y = 0.0;   // -1..1, + is up (the pad's convention)
    };

    // Relative counts as SDL reports them: +dx right, +dy down. Any number of polls may add before the frame ends.
    void add(double dx, double dy) {
        acc_x_ += dx;
        acc_y_ += dy;
    }

    // Called on every poll with the game's frame counter (nxrt::play::stats().frames, one per Update hook / frame). The
    // first call for a new frame turns everything that arrived since the previous frame into this frame's stick; later
    // calls return it again, so the value is held for the whole frame. `counts_per_full` is the mouse movement that means
    // a fully deflected stick (the [mouse] stick_scale setting, at least 1). `invert_y` flips the vertical axis (mouse up
    // looks down).
    Output sample(uint64_t frame, double counts_per_full, bool invert_y = false) {
        if (!have_frame_ || frame != frame_) {
            have_frame_ = true;
            frame_ = frame;
            const double k = 1.0 / std::max(1.0, counts_per_full);
            const double want_x = acc_x_ * k + carry_x_;
            const double want_y = (invert_y ? acc_y_ : -acc_y_) * k + carry_y_;
            out_x_ = std::clamp(want_x, -1.0, 1.0);
            out_y_ = std::clamp(want_y, -1.0, 1.0);
            carry_x_ = std::clamp(want_x - out_x_, -kCarryFrames, kCarryFrames);
            carry_y_ = std::clamp(want_y - out_y_, -kCarryFrames, kCarryFrames);
            acc_x_ = acc_y_ = 0.0;
        }
        return {out_x_, out_y_};
    }

    // Forget everything (pointer released, or the source is re-armed): the next frame starts from rest.
    void reset() {
        acc_x_ = acc_y_ = 0.0;
        carry_x_ = carry_y_ = 0.0;
        out_x_ = out_y_ = 0.0;
        have_frame_ = false;
        frame_ = 0;
    }

    // Diagnostics / tests.
    double pending_x() const { return acc_x_; }
    double pending_y() const { return acc_y_; }
    double carry_x() const { return carry_x_; }
    double carry_y() const { return carry_y_; }
    bool has_frame() const { return have_frame_; }

private:
    static constexpr double kCarryFrames = 2.0;   // at most two extra frames of full deflection after a flick

    double acc_x_ = 0.0, acc_y_ = 0.0;            // counts that arrived since the last frame
    double carry_x_ = 0.0, carry_y_ = 0.0;        // deflection past full, in stick units
    double out_x_ = 0.0, out_y_ = 0.0;            // what the guest reads until the next frame
    bool have_frame_ = false;
    uint64_t frame_ = 0;
};

}  // namespace nxrt::play
