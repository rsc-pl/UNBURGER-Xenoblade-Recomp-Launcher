// SPDX-License-Identifier: GPL-3.0-or-later
// Play mode for Xenoblade 1 Definitive Edition (Switch 2 Edition): the adapter's factory table
// (games/xc1de/xc1de_play_defaults.h).
//
// Before this table existed the shared binding engine had no bindings for the title: a fresh
// controls.ini was written with empty [bindings.*] sections and the keyboard did nothing until the
// player assigned every key by hand. The scenarios here pin what a fresh install gets, what a
// partial file written by the earlier build (defaults_rev 3, empty [bindings.*]) is migrated to,
// and that a key the player bound is never overwritten.
#include <SDL3/SDL_scancode.h>

#include <string>

#include "nxrt/game.h"
#include "nxrt/input_source.h"
#include "play/play_engine.h"
#include "play/play_types.h"
#include "test_framework.h"

#include "../../games/xc1de/xc1de_play_defaults.h"

NXTEST_GROUP(play_xc1_defaults)

namespace {

namespace play = nxrt::play;
using play::Act;
using play::Binding;
using play::Ctx;
using play::InputId;
using play::Settings;

// The registered game during one test; restores whatever the executable had before.
struct Xc1Game {
    nxrt::game::Info info;
    const nxrt::game::Info* previous = nullptr;
    Xc1Game() {
        previous = nxrt::game::current();
        info.title = "Xenoblade 1 Definitive Edition (Switch 2 Edition)";
        info.id = "xc1de";
        info.play_defaults = &nxrt::games::xc1de::play_defaults();
        nxrt::game::set_current(&info);
    }
    ~Xc1Game() { nxrt::game::set_current(previous); }
};

// The action bound to `input` in `ctx` (first match), or Act::kCount when there is none.
Act act_at(const Settings& s, const char* input, Ctx ctx) {
    InputId id;
    if (!play::parse_input(input, &id)) return Act::kCount;
    for (const Binding& b : s.bindings) {
        if (b.ctx == ctx && b.in == id) return b.act;
    }
    return Act::kCount;
}

int bindings_in(const Settings& s, Ctx ctx) {
    int n = 0;
    for (const Binding& b : s.bindings) {
        if (b.ctx == ctx) ++n;
    }
    return n;
}

#define REQUIRE_PARSE(text, settings, err)                                            \
    do {                                                                              \
        if (!play::parse_settings((text), &(settings), &(err))) {                      \
            ::nxtest::fail(__FILE__, __LINE__, "parse_settings", (err));               \
            return;                                                                   \
        }                                                                             \
    } while (0)

}  // namespace

NXTEST(factory_table_registers_the_shared_keyboard_scheme) {
    Xc1Game game;
    REQUIRE(nxrt::play::game_defaults() != nullptr);

    Settings s;
    std::string err;
    REQUIRE_PARSE(nxrt::play::default_settings_text(), s, err);

    CHECK_EQ(s.defaults_rev, 4);
    CHECK(!s.migrated);
    CHECK_EQ(bindings_in(s, Ctx::All), 34);
    CHECK(act_at(s, "W", Ctx::All) == Act::MoveForward);
    CHECK(act_at(s, "S", Ctx::All) == Act::MoveBack);
    CHECK(act_at(s, "A", Ctx::All) == Act::MoveLeft);
    CHECK(act_at(s, "D", Ctx::All) == Act::MoveRight);
    CHECK(act_at(s, "Up", Ctx::All) == Act::MoveForward);
    CHECK(act_at(s, "I", Ctx::All) == Act::LookUp);
    CHECK(act_at(s, "J", Ctx::All) == Act::LookLeft);
    CHECK(act_at(s, "E", Ctx::All) == Act::BtnA);
    CHECK(act_at(s, "Mouse1", Ctx::All) == Act::BtnA);
    CHECK(act_at(s, "Return", Ctx::All) == Act::BtnA);
    CHECK(act_at(s, "Space", Ctx::All) == Act::BtnB);
    CHECK(act_at(s, "Escape", Ctx::All) == Act::BtnB);
    CHECK(act_at(s, "1", Ctx::All) == Act::BtnY);
    CHECK(act_at(s, "2", Ctx::All) == Act::BtnA);
    CHECK(act_at(s, "3", Ctx::All) == Act::BtnB);
    CHECK(act_at(s, "4", Ctx::All) == Act::BtnX);
    CHECK(act_at(s, "Q", Ctx::All) == Act::BtnZL);
    CHECK(act_at(s, "R", Ctx::All) == Act::BtnZR);
    CHECK(act_at(s, "G", Ctx::All) == Act::BtnL);
    CHECK(act_at(s, "F", Ctx::All) == Act::BtnR);
    CHECK(act_at(s, "Tab", Ctx::All) == Act::BtnPlus);
    CHECK(act_at(s, "V", Ctx::All) == Act::BtnMinus);
    CHECK(act_at(s, "M", Ctx::All) == Act::BtnLStick);
    CHECK(act_at(s, "Left Ctrl", Ctx::All) == Act::BtnRStick);
    CHECK(act_at(s, "WheelUp", Ctx::All) == Act::DpadUp);
    CHECK(act_at(s, "WheelDown", Ctx::All) == Act::DpadDown);
    CHECK(act_at(s, "Z", Ctx::All) == Act::DpadLeft);
    CHECK(act_at(s, "C", Ctx::All) == Act::DpadRight);
    // The mouse buttons are bound, so the mouse must not also act as a menu pointer.
    CHECK(!s.mouse.menu_cursor);
}

NXTEST(no_menu_context_binding_shadows_movement) {
    Xc1Game game;
    // The title names no frame-update hook, so play mode's context stays Ctx::Menu. A
    // [bindings.menu] entry for A or D would shadow [bindings.all] movement for the whole run.
    const Settings s = nxrt::play::default_settings();
    CHECK_EQ(bindings_in(s, Ctx::Menu), 0);
    CHECK(act_at(s, "A", Ctx::Menu) == Act::kCount);
    CHECK(act_at(s, "A", Ctx::All) == Act::MoveLeft);
}

NXTEST(partial_rev3_file_is_migrated_to_the_keyboard_scheme) {
    Xc1Game game;
    // The shape the earlier build wrote: defaults_rev 3, every [bindings.*] section present but
    // empty, so the factory text alone would leave the file keyboard-dead. Only the revision-4
    // additions reach it.
    const std::string old =
        "[meta]\ndefaults_rev = 3\n\n[bindings.all]\n\n[bindings.play]\n\n[bindings.alt]\n\n"
        "[bindings.map]\n\n[bindings.menu]\n\n[bindings.inspect]\n\n[mouse]\nmenu_cursor = 1\n";

    Settings s;
    std::string err;
    REQUIRE_PARSE(old, s, err);

    CHECK(s.migrated);
    CHECK_EQ(s.defaults_rev, 4);
    CHECK(!s.mouse.menu_cursor);
    CHECK_EQ(bindings_in(s, Ctx::All), 34);
    CHECK_EQ(bindings_in(s, Ctx::Menu), 0);
    CHECK(act_at(s, "W", Ctx::All) == Act::MoveForward);
    CHECK(act_at(s, "Mouse1", Ctx::All) == Act::BtnA);
    CHECK(act_at(s, "Escape", Ctx::All) == Act::BtnB);
    CHECK(act_at(s, "WheelUp", Ctx::All) == Act::DpadUp);
    CHECK(act_at(s, "Z", Ctx::All) == Act::DpadLeft);
    CHECK(act_at(s, "4", Ctx::All) == Act::BtnX);
    CHECK(act_at(s, "Left Ctrl", Ctx::All) == Act::BtnRStick);
}

NXTEST(migration_keeps_a_key_the_player_bound_itself) {
    Xc1Game game;
    // E was BtnA in the factory scheme, but this file binds E to X: the addition must not
    // overwrite it. The rest of the scheme still arrives.
    const std::string mine = "[meta]\ndefaults_rev = 3\n[bindings.all]\nE = btn_x\n[mouse]\nmenu_cursor = 1\n";
    Settings s;
    std::string err;
    REQUIRE_PARSE(mine, s, err);

    CHECK(s.migrated);
    CHECK(act_at(s, "E", Ctx::All) == Act::BtnX);
    CHECK(act_at(s, "W", Ctx::All) == Act::MoveForward);
    CHECK(act_at(s, "Mouse1", Ctx::All) == Act::BtnA);
}

NXTEST(engine_output_carries_the_factory_keys_in_the_menu_context) {
    Xc1Game game;
    // The engine starts in the menu context, which is where the title stays for its whole run.
    // The all-layer bindings must still reach the pad.
    play::Engine engine(nxrt::play::default_settings());
    CHECK_EQ(static_cast<int>(engine.context()), static_cast<int>(Ctx::Menu));

    constexpr uint64_t t = 1000000;
    engine.key(SDL_SCANCODE_W, true, 0);          // move forward -> left stick up
    engine.key(SDL_SCANCODE_E, true, 0);          // A
    engine.mouse_button(1, true, 0);              // A (the left click is bound; menu_cursor is off)
    engine.key(SDL_SCANCODE_I, true, 0);          // look up -> right stick up
    engine.wheel(1, 0);                           // d-pad up
    engine.key(SDL_SCANCODE_Z, true, 0);          // d-pad left
    const play::EngineOut out = engine.output(t);

    CHECK((out.buttons & nxrt::hid::btn(nxrt::hid::kBtnA)) != 0);
    CHECK((out.buttons & nxrt::hid::btn(nxrt::hid::kBtnUp)) != 0);
    CHECK((out.buttons & nxrt::hid::btn(nxrt::hid::kBtnLeft)) != 0);
    CHECK(out.ly > 0.9f);
    CHECK(out.ry > 0.9f);

    Settings pointer = nxrt::play::default_settings();
    pointer.mouse.menu_cursor = true;
    play::Engine ptr(pointer);
    ptr.mouse_button(1, true, 0);
    CHECK((ptr.output(t).buttons & nxrt::hid::btn(nxrt::hid::kBtnA)) == 0);
}

NXTEST(a_file_at_revision_4_is_not_migrated_again) {
    Xc1Game game;
    const std::string current = "[meta]\ndefaults_rev = 4\n[bindings.all]\nW = move_forward\n";
    Settings s;
    std::string err;
    REQUIRE_PARSE(current, s, err);

    CHECK(!s.migrated);
    CHECK_EQ(s.defaults_rev, 4);
    CHECK(act_at(s, "W", Ctx::All) == Act::MoveForward);
    CHECK(act_at(s, "E", Ctx::All) == Act::kCount);
    CHECK_EQ(bindings_in(s, Ctx::All), 1);
}
