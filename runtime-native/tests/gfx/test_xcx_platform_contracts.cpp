// SPDX-License-Identifier: GPL-3.0-or-later
// Xenoblade X play-mode platform contract: the title's factory table against the shared engine and the shared
// mouse-capture predicate. This file links the XCX adapter, so it is compiled only into the XCX test executable.
#include <SDL3/SDL_scancode.h>

#include <string>

#include "nxrt/game.h"
#include "nxrt/input_source.h"
#include "play/play_engine.h"
#include "play/play_mouse.h"
#include "play/play_types.h"
#include "test_framework.h"

#include "../../games/xcxns2/xcxns2_play_defaults.h"

NXTEST_GROUP(xcx_platform_contracts)

NXTEST(xcx_factory_bindings_keep_the_no_hook_menu_context_playable) {
    // Xenoblade X names no frame-update site, so play mode stays in Ctx::Menu. The all-layer table
    // must still move the player, the left click must stay a binding rather than a menu pointer,
    // and the shared capture predicate must remain the only pointer owner.
    struct ScopedGame {
        nxrt::game::Info info;
        const nxrt::game::Info* previous = nxrt::game::current();
        ScopedGame() {
            info.id = "xcxns2";
            info.play_defaults = &nxrt::games::xcxns2::play_defaults();
            nxrt::game::set_current(&info);
        }
        ~ScopedGame() { nxrt::game::set_current(previous); }
    } game;
    REQUIRE(nxrt::play::game_defaults() != nullptr);

    nxrt::play::Settings settings;
    std::string error;
    REQUIRE(nxrt::play::parse_settings(nxrt::play::default_settings_text(), &settings, &error));
    CHECK_EQ(settings.defaults_rev, 4);
    CHECK(!settings.mouse.menu_cursor);

    int menu_rows = 0;
    for (const nxrt::play::Binding& binding : settings.bindings) {
        if (binding.ctx == nxrt::play::Ctx::Menu) ++menu_rows;
    }
    CHECK_EQ(menu_rows, 0);
    const auto act_at = [&](const char* input, nxrt::play::Ctx ctx) {
        nxrt::play::InputId id;
        if (!nxrt::play::parse_input(input, &id)) return nxrt::play::Act::kCount;
        for (const nxrt::play::Binding& binding : settings.bindings) {
            if (binding.ctx == ctx && binding.in == id) return binding.act;
        }
        return nxrt::play::Act::kCount;
    };
    CHECK(act_at("W", nxrt::play::Ctx::All) == nxrt::play::Act::MoveForward);
    CHECK(act_at("A", nxrt::play::Ctx::All) == nxrt::play::Act::MoveLeft);
    CHECK(act_at("Mouse1", nxrt::play::Ctx::All) == nxrt::play::Act::BtnA);
    CHECK(act_at("Space", nxrt::play::Ctx::All) == nxrt::play::Act::BtnX);
    CHECK(act_at("Left Shift", nxrt::play::Ctx::All) == nxrt::play::Act::BtnB);
    CHECK(act_at("WheelUp", nxrt::play::Ctx::All) == nxrt::play::Act::DpadUp);
    CHECK(act_at("A", nxrt::play::Ctx::Menu) == nxrt::play::Act::kCount);

    nxrt::play::Engine engine(settings);
    CHECK_EQ(static_cast<int>(engine.context()), static_cast<int>(nxrt::play::Ctx::Menu));
    engine.key(SDL_SCANCODE_W, true, 0);
    engine.key(SDL_SCANCODE_E, true, 0);
    engine.mouse_button(1, true, 0);
    const nxrt::play::EngineOut out = engine.output(1000000);
    CHECK(out.ly > 0.9f);
    CHECK((out.buttons & nxrt::hid::btn(nxrt::hid::kBtnA)) != 0);

    nxrt::play::MouseCaptureInputs in;
    in.window = in.focused = in.capture_enabled = in.camera_capture = in.playing = true;
    CHECK(nxrt::play::mouse_capture_wanted(in));
    in.external_owner = true;
    CHECK(!nxrt::play::mouse_capture_wanted(in));
    CHECK(!nxrt::play::mouse_capture_owned_by_play(in));
}
