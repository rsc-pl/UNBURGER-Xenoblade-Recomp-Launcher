// SPDX-License-Identifier: GPL-3.0-or-later
// The [nvn] prep_mode rule (src/gfx/nvn/nvn_prep_mode.h): which background pipeline queue a worker serves next. A
// waiting draw is always first and a final link is never held. In smooth mode the parts of a program the game has set
// but not drawn with give way to those of a waiting draw and of a recorded command buffer while frames flow, and one
// guessed part still runs per prep_starve_ms. These cases are pure and do not open a GPU device.
#include <cstdint>
#include <cstdio>

#include "nvn_prep_mode.h"
#include "test_framework.h"

NXTEST_GROUP(gfx_nvn_prep_mode)

namespace {
using nxrt::nvn::be::gpu::PrepChoice;
using nxrt::nvn::be::gpu::PrepMode;
using nxrt::nvn::be::gpu::PrepWork;
using nxrt::nvn::be::gpu::prep_choose;
using nxrt::nvn::be::gpu::prep_mode_from_string;
using nxrt::nvn::be::gpu::prep_work_is_speculative;
using nxrt::nvn::be::gpu::prep_work_may_run;

// A small model of the worker selection and the hold timer, so a mode switch can be exercised without a device.
// `set_mode` mirrors prep_mode_set: a switch touches no queue and does not reset the hold timer.
struct PrepSim {
    int sync = 0, imminent = 0, keyfile = 0, cold = 0;
    PrepMode mode = PrepMode::Balanced;
    int64_t held_since = 0;
    int64_t starve_ms = 2000;

    void set_mode(PrepMode next) { mode = next; }
    PrepChoice pick(int64_t now) {
        const bool sync_q = sync > 0, imm_q = imminent > 0, key_q = keyfile > 0, cold_q = cold > 0;
        const int64_t held = held_since ? now - held_since : 0;
        const PrepChoice choice = prep_choose(mode, true, sync_q, imm_q, key_q, cold_q, held, starve_ms);
        const bool cold_waiting = cold_q && (sync_q || imm_q);   // frames always flow in this model
        if (!cold_waiting) held_since = 0;
        else if (mode == PrepMode::Smooth) {
            if (held_since == 0) held_since = now;
            else if (choice == PrepChoice::ColdParts && starve_ms > 0 && held >= starve_ms) held_since = now;
        }
        return choice;
    }
    bool take(PrepChoice choice) {
        switch (choice) {
            case PrepChoice::SyncDep: if (sync) { --sync; return true; } break;
            case PrepChoice::Imminent: if (imminent) { --imminent; return true; } break;
            case PrepChoice::KeyfileParts: if (keyfile) { --keyfile; return true; } break;
            case PrepChoice::ColdParts: if (cold) { --cold; return true; } break;
            case PrepChoice::None: break;
        }
        return false;
    }
    int total() const { return sync + imminent + keyfile + cold; }
};
}  // namespace

// The configured names map to the two modes; anything else keeps the balanced default.
NXTEST(mode_strings) {
    CHECK(prep_mode_from_string("smooth") == PrepMode::Smooth);
    CHECK(prep_mode_from_string("balanced") == PrepMode::Balanced);
    CHECK(prep_mode_from_string("") == PrepMode::Balanced);
    CHECK(prep_mode_from_string("unexpected") == PrepMode::Balanced);
}

// Only translation and GPL creation of an unbound program are speculative. A final link and a sync dependency are
// on the draw's critical path.
NXTEST(only_translation_and_gpl_creation_are_speculative) {
    CHECK(prep_work_is_speculative(PrepWork::Translation));
    CHECK(prep_work_is_speculative(PrepWork::GplPart));
    CHECK(!prep_work_is_speculative(PrepWork::FinalLink));
    CHECK(!prep_work_is_speculative(PrepWork::SyncDep));
    // Neither a final link nor a sync dependency is ever held, in any mode and at any held time.
    for (PrepMode m : {PrepMode::Balanced, PrepMode::Smooth}) {
        for (PrepWork w : {PrepWork::FinalLink, PrepWork::SyncDep})
            CHECK(prep_work_may_run(m, w, true, true, 0, 2000));
    }
}

// Smooth holds a guessed part only while frames flow and an urgent part is pending; the starvation bound lets one run.
NXTEST(smooth_holds_speculation_until_the_bound) {
    CHECK(!prep_work_may_run(PrepMode::Smooth, PrepWork::GplPart, true, true, 0, 2000));
    CHECK(!prep_work_may_run(PrepMode::Smooth, PrepWork::GplPart, true, true, 1999, 2000));
    CHECK(prep_work_may_run(PrepMode::Smooth, PrepWork::GplPart, true, true, 2000, 2000));
    CHECK(prep_work_may_run(PrepMode::Smooth, PrepWork::GplPart, true, false, 0, 2000));   // nothing urgent: run
    CHECK(prep_work_may_run(PrepMode::Smooth, PrepWork::GplPart, false, true, 0, 2000));   // loading: run
    CHECK(prep_work_may_run(PrepMode::Balanced, PrepWork::GplPart, true, true, 0, 2000));
}

// A zero bound means the guessed lane waits until the urgent work drains instead of catching up on a timer.
NXTEST(zero_bound_waits_for_the_urgent_queue_to_drain) {
    CHECK(!prep_work_may_run(PrepMode::Smooth, PrepWork::GplPart, true, true, 60000, 0));
    CHECK(prep_work_may_run(PrepMode::Smooth, PrepWork::GplPart, true, false, 60000, 0));
}

// A synthetic 10 s of frames with imminent work always pending: the guessed lane still gets one part per 2 s window,
// so a guess is slowed but never starved. This mirrors the hold timer in nvn_gpl.cpp.
NXTEST(synthetic_guess_makes_bounded_progress) {
    int64_t held_since = 0;
    int guessed = 0;
    for (int now = 100; now <= 10000; now += 100) {
        const int64_t held = held_since ? now - held_since : 0;
        const PrepChoice c = prep_choose(PrepMode::Smooth, true, false, true, false, true, held, 2000);
        if (held_since == 0) held_since = now;
        if (c == PrepChoice::ColdParts) {
            ++guessed;
            held_since = now;
        }
    }
    CHECK(guessed == 4);   // 2.1 s, 4.1 s, 6.1 s, 8.1 s
}

// A waiting draw is served before everything else, including a guessed part whose bound has passed.
NXTEST(waiting_draw_is_always_first) {
    CHECK(prep_choose(PrepMode::Smooth, true, true, true, true, true, 60000, 2000) == PrepChoice::SyncDep);
    CHECK(prep_choose(PrepMode::Balanced, true, true, true, true, true, 0, 2000) == PrepChoice::SyncDep);
}

// An imminent part (a recorded command buffer) is served before a guessed part that is still inside its bound.
NXTEST(imminent_part_before_guessed_part) {
    CHECK(prep_choose(PrepMode::Smooth, true, false, true, false, true, 500, 2000) == PrepChoice::Imminent);
    CHECK(prep_choose(PrepMode::Smooth, true, false, true, true, true, 500, 2000) == PrepChoice::Imminent);
}

// At the bound one guessed part runs ahead of an imminent one, then the window starts again.
NXTEST(bound_lets_one_guessed_part_run) {
    CHECK(prep_choose(PrepMode::Smooth, true, false, true, false, true, 2000, 2000) == PrepChoice::ColdParts);
    CHECK(prep_choose(PrepMode::Smooth, true, false, false, true, true, 0, 2000) == PrepChoice::KeyfileParts);
    CHECK(prep_choose(PrepMode::Smooth, true, false, false, true, false, 0, 2000) == PrepChoice::KeyfileParts);
    CHECK(prep_choose(PrepMode::Smooth, true, false, false, false, true, 0, 2000) == PrepChoice::ColdParts);
}

// The key-file parts keep their place before the guessed parts, and balanced keeps the existing order.
NXTEST(keyfile_parts_before_guessed_parts) {
    CHECK(prep_choose(PrepMode::Balanced, true, false, false, true, true, 0, 2000) == PrepChoice::KeyfileParts);
    CHECK(prep_choose(PrepMode::Balanced, true, false, true, true, true, 0, 2000) == PrepChoice::Imminent);
    CHECK(prep_choose(PrepMode::Smooth, false, false, false, true, true, 0, 2000) == PrepChoice::KeyfileParts);
}

// Nothing queued: the worker waits. No mode makes an empty queue produce a choice.
NXTEST(nothing_queued) {
    CHECK(prep_choose(PrepMode::Balanced, true, false, false, false, false, 0, 2000) == PrepChoice::None);
    CHECK(prep_choose(PrepMode::Smooth, true, false, false, false, false, 0, 2000) == PrepChoice::None);
}

// A switch in the middle of a backlog keeps every queue item and its order; the loop drains all of it.
NXTEST(mode_switch_mid_queue_keeps_every_job) {
    PrepSim s;
    s.sync = 2;
    s.imminent = 4;
    s.keyfile = 3;
    s.cold = 7;
    const int total = s.total();
    int64_t now = 100;
    int done = 0;
    for (int i = 0; i < 100 && s.total() > 0; ++i) {
        if (i == 3) s.set_mode(PrepMode::Smooth);
        if (i == 7) s.set_mode(PrepMode::Balanced);
        if (i == 11) s.set_mode(PrepMode::Smooth);
        now += 100;
        if (s.take(s.pick(now))) ++done;
    }
    CHECK(done == total);
    CHECK(s.total() == 0);
}

// A switch away and back does not start a fresh starvation window: the guessed part waits for the time the
// conditions have actually held, not from the last toggle. A waiting draw and an imminent part stay first.
NXTEST(starvation_bound_survives_a_mode_switch) {
    PrepSim s;
    s.imminent = 100;
    s.cold = 1;
    s.set_mode(PrepMode::Smooth);
    CHECK(s.pick(200) == PrepChoice::Imminent);       // the window starts here
    CHECK(s.take(PrepChoice::Imminent));
    CHECK(s.pick(2199) == PrepChoice::Imminent);      // 1999 ms: the guessed part is still held
    CHECK(s.take(PrepChoice::Imminent));
    s.set_mode(PrepMode::Balanced);
    s.set_mode(PrepMode::Smooth);                     // a switch must not move the deadline
    CHECK(s.pick(2200) == PrepChoice::ColdParts);     // the original 2 s bound releases the guess
    CHECK(s.take(PrepChoice::ColdParts));
    CHECK(s.cold == 0);
}

// Adversarial toggling every 50 ms must not reset the deadline. The first guessed part still arrives within
// the bound measured from the first Smooth wait, both guesses are served, and the immediate work keeps moving.
NXTEST(adversarial_switching_cannot_postpone_the_guess) {
    PrepSim s;
    s.imminent = 1000;
    s.cold = 2;
    s.set_mode(PrepMode::Smooth);
    int64_t now = 0;
    int64_t first_cold = -1;
    int cold_done = 0;
    for (int i = 0; i < 120 && s.cold > 0; ++i) {
        now += 50;
        s.set_mode((i & 1) ? PrepMode::Balanced : PrepMode::Smooth);
        const PrepChoice choice = s.pick(now);
        if (choice == PrepChoice::ColdParts) {
            if (first_cold < 0) first_cold = now;
            ++cold_done;
        }
        s.take(choice);
    }
    CHECK(cold_done == 2);
    CHECK(first_cold >= 2000);                        // the window started 50 ms in
    CHECK(first_cold <= 2100);
    CHECK(s.cold == 0);
}

// Rapid toggling is safe: every queued job is still served once, and the queues end empty.
NXTEST(rapid_mode_switches_keep_the_queues) {
    PrepSim s;
    s.imminent = 20;
    s.cold = 5;
    int done = 0;
    int64_t now = 0;
    for (int i = 0; i < 40; ++i) {
        now += 50;
        s.set_mode((i & 1) ? PrepMode::Smooth : PrepMode::Balanced);
        if (s.take(s.pick(now))) ++done;
    }
    CHECK(done == 25);
    CHECK(s.total() == 0);
}
