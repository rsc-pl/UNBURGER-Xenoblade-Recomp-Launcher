// SPDX-License-Identifier: GPL-3.0-or-later
// Play mode for Xenoblade 2 (Switch 2 Edition). The adapter does not register a factory table yet (play mode
// arrives with the boot), so this group pins the current contract: the shared built-in vocabulary and outputs
// drive the engine while the title is registered, and no title table silently appears.
#include <SDL3/SDL_scancode.h>

#include <string>

#include "nxrt/game.h"
#include "nxrt/input_source.h"
#include "play/play_engine.h"
#include "play/play_types.h"
#include "test_framework.h"

NXTEST_GROUP(play_xc2_defaults)

namespace {

namespace play = nxrt::play;
using play::Act;
using play::Binding;
using play::Ctx;
using play::Engine;
using play::InputId;
using play::Output;
using play::Settings;

}  // namespace

NXTEST(the_registered_adapter_is_xenoblade_2) {
    REQUIRE(nxrt::game::current() != nullptr);
    CHECK_EQ(std::string(nxrt::game::info().id), std::string("xc2ns2"));
    CHECK(nxrt::game::info().platform == nxrt::game::Platform::Switch2);
}

NXTEST(the_shared_vocabulary_is_what_the_engine_uses) {
    // The title table is not registered yet; the shared names and outputs are the live contract.
    CHECK(nxrt::play::game_defaults() == nullptr);
    const Settings s = nxrt::play::default_settings();
    CHECK_EQ(s.defaults_rev, 3);            // the runtime's own factory revision
    CHECK(s.bindings.empty());

    CHECK_EQ(std::string(play::act_info(Act::MoveForward).name), std::string("move_forward"));
    CHECK_EQ(std::string(play::act_info(Act::Confirm).name), std::string("confirm"));
    Output confirm;
    REQUIRE(play::parse_output(play::act_info(Act::Confirm).default_out, &confirm));
    CHECK(confirm.buttons == nxrt::hid::btn(nxrt::hid::kBtnA));
}

NXTEST(the_engine_drives_the_pad_from_a_bound_key) {
    Settings s = nxrt::play::default_settings();
    Binding move;
    move.in = play::InputId{play::InKind::Key, SDL_SCANCODE_W};
    move.ctx = Ctx::Play;
    move.act = Act::MoveForward;
    s.bindings.push_back(move);

    Engine e(s);
    e.set_context(Ctx::Play, 1000000);
    e.key(SDL_SCANCODE_W, true, 1100000);
    const play::EngineOut out = e.output(1150000);
    CHECK(out.ly > 0.9f);
    CHECK(out.buttons == 0);
    e.key(SDL_SCANCODE_W, false, 1200000);
}
