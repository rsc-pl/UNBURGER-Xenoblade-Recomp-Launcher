// SPDX-License-Identifier: GPL-3.0-or-later
// Play mode for Xenoblade 3 (Switch 2 Edition): the adapter's factory table (games/xc3ns2/xc3ns2_play_defaults.h).
//
// Before this table existed the shared binding engine had no bindings for the title: its boot read WASD/IJKL itself and
// every key was hardcoded (no F1 rebinding, no d-pad, no mouse camera). The scenarios here pin what a fresh install gets
// and what an existing controls.ini written by the old boot (defaults_rev = 3, empty [bindings.*]) is migrated to, so a
// later edit to the text or the additions cannot silently remove the scheme again.
#include <SDL3/SDL.h>

#include <filesystem>
#include <fstream>
#include <string>
#include <vector>

#include "nxrt/config.h"
#include "nxrt/game.h"
#include "nxrt/input_source.h"
#include "nxrt/platform.h"
#include "nxrt/play.h"
#include "play/play_engine.h"
#include "play/play_types.h"
#include "test_framework.h"

#include "../../games/xc3ns2/xc3ns2_game.h"
#include "../../games/xc3ns2/xc3ns2_play_defaults.h"

NXTEST_GROUP(play_xc3_defaults)

namespace {

namespace play = nxrt::play;
using play::Act;
using play::Binding;
using play::Ctx;
using play::InputId;
using play::Settings;

// The registered game during one test; restores whatever the executable had before (the gfx tests usually register none).
struct Xc3Game {
    nxrt::game::Info info;
    const nxrt::game::Info* previous = nullptr;
    Xc3Game() {
        previous = nxrt::game::current();
        info.title = "Xenoblade 3 (Switch 2 Edition)";
        info.id = "xc3ns2";
        info.play_defaults = &nxrt::games::xc3ns2::play_defaults();
        nxrt::game::set_current(&info);
    }
    ~Xc3Game() { nxrt::game::set_current(previous); }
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

NXTEST(factory_table_registers_the_shared_binding_scheme) {
    Xc3Game game;
    REQUIRE(nxrt::play::game_defaults() != nullptr);

    Settings s;
    std::string err;
    REQUIRE_PARSE(nxrt::play::default_settings_text(), s, err);

    CHECK_EQ(s.defaults_rev, 4);
    // A fresh file is the whole truth: no migration, and the factory page carries the keys.
    CHECK(!s.migrated);
    CHECK_EQ(bindings_in(s, Ctx::All), 34);
    // movement / camera / face buttons / shoulders / menu buttons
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
    CHECK(act_at(s, "Escape", Ctx::All) == Act::BtnB);   // F1 is the overlay key, so Esc stays cancel
    CHECK(act_at(s, "1", Ctx::All) == Act::BtnY);
    CHECK(act_at(s, "2", Ctx::All) == Act::BtnA);
    CHECK(act_at(s, "3", Ctx::All) == Act::BtnB);
    CHECK(act_at(s, "4", Ctx::All) == Act::BtnX);
    CHECK(act_at(s, "Q", Ctx::All) == Act::BtnZL);
    CHECK(act_at(s, "R", Ctx::All) == Act::BtnZR);
    CHECK(act_at(s, "Tab", Ctx::All) == Act::BtnPlus);
    CHECK(act_at(s, "V", Ctx::All) == Act::BtnMinus);
    CHECK(act_at(s, "M", Ctx::All) == Act::BtnLStick);
    CHECK(act_at(s, "Left Ctrl", Ctx::All) == Act::BtnRStick);
    // d-pad (missing from the old hardcoded map): wheel and Z/C
    CHECK(act_at(s, "WheelUp", Ctx::All) == Act::DpadUp);
    CHECK(act_at(s, "WheelDown", Ctx::All) == Act::DpadDown);
    CHECK(act_at(s, "Z", Ctx::All) == Act::DpadLeft);
    CHECK(act_at(s, "C", Ctx::All) == Act::DpadRight);
    // The mouse is the camera and its buttons are bound: it must not also act as a menu pointer.
    CHECK(!s.mouse.menu_cursor);
}

NXTEST(no_menu_context_binding_shadows_movement) {
    Xc3Game game;
    // XB3 has no per-frame frame_update site, so play mode's context stays Ctx::Menu; a [bindings.menu] entry for A
    // would then shadow [bindings.all] A = move_left for good (the XC2 boot only gets away with it because its prompts
    // module reports the real context). Pin that the XB3 factory table keeps movement in the all layer only.
    const Settings s = nxrt::play::default_settings();
    CHECK_EQ(bindings_in(s, Ctx::Menu), 0);
    CHECK(act_at(s, "A", Ctx::Menu) == Act::kCount);
    CHECK(act_at(s, "A", Ctx::All) == Act::MoveLeft);
}

NXTEST(old_rev3_file_is_migrated_to_the_keyboard_mouse_scheme) {
    Xc3Game game;
    // The shape the first XB3 builds wrote: defaults_rev 3, every [bindings.*] section present but empty, and the mouse
    // still a menu pointer. The empty sections mean "this file is the whole truth", so the factory text alone would leave
    // it keyboard-dead: only the revision-4 additions (and the menu_cursor change) reach it.
    const std::string old =
        "[meta]\ndefaults_rev = 3\n\n[bindings.all]\n\n[bindings.play]\n\n[bindings.alt]\n\n[bindings.map]\n\n"
        "[bindings.menu]\n\n[bindings.inspect]\n\n[mouse]\ncamera_capture = 1\nmenu_cursor = 1\nstick_scale = 8\n";

    Settings s;
    std::string err;
    REQUIRE_PARSE(old, s, err);

    CHECK(s.migrated);
    CHECK_EQ(s.defaults_rev, 4);
    CHECK(!s.mouse.menu_cursor);   // the change from 1 to 0 applies; Mouse1 = btn_a now reaches the engine
    CHECK(s.mouse.camera_capture);
    CHECK_EQ(bindings_in(s, Ctx::All), 34);
    // The additions must stay out of the menu layer: play mode never leaves Ctx::Menu for XB3, and a menu A/D or
    // Wheel binding would shadow the all-layer movement bindings in every scene (a migrated file hit exactly that).
    CHECK_EQ(bindings_in(s, Ctx::Menu), 0);
    CHECK(act_at(s, "W", Ctx::All) == Act::MoveForward);
    CHECK(act_at(s, "Mouse1", Ctx::All) == Act::BtnA);
    CHECK(act_at(s, "Escape", Ctx::All) == Act::BtnB);
    CHECK(act_at(s, "WheelUp", Ctx::All) == Act::DpadUp);
    CHECK(act_at(s, "Z", Ctx::All) == Act::DpadLeft);
    CHECK(act_at(s, "4", Ctx::All) == Act::BtnX);
    CHECK(act_at(s, "Left Ctrl", Ctx::All) == Act::BtnRStick);
}

NXTEST(a_migrated_file_still_moves_in_the_menu_context) {
    Xc3Game game;
    // A revision-4 file carries [bindings.menu] A/D rows for menu navigation, and because XB3 never leaves
    // Ctx::Menu, a migrated file must keep its A/D movement. The engine output is what the boot merges into the
    // pad, so check it there.
    Settings s;
    std::string err;
    REQUIRE_PARSE("[meta]\ndefaults_rev = 3\n[bindings.all]\n[mouse]\nmenu_cursor = 1\n", s, err);
    play::Engine engine(s);
    engine.key(SDL_SCANCODE_A, true, 0);
    engine.key(SDL_SCANCODE_D, true, 0);
    const play::EngineOut out = engine.output(1000000);
    CHECK(out.lx == 0.0f);   // A and D cancel: both reached move_left/move_right, neither became a d-pad press
    CHECK((out.buttons & (nxrt::hid::btn(nxrt::hid::kBtnLeft) | nxrt::hid::btn(nxrt::hid::kBtnRight))) == 0);
}

NXTEST(migration_keeps_a_key_the_player_bound_itself) {
    Xc3Game game;
    // E was BtnA in the factory scheme, but this file binds E to X: the addition for E must not overwrite it.
    const std::string mine = "[meta]\ndefaults_rev = 3\n[bindings.all]\nE = btn_x\n[mouse]\nmenu_cursor = 1\n";
    Settings s;
    std::string err;
    REQUIRE_PARSE(mine, s, err);

    CHECK(s.migrated);
    CHECK(act_at(s, "E", Ctx::All) == Act::BtnX);
    // The rest of the scheme still arrives.
    CHECK(act_at(s, "W", Ctx::All) == Act::MoveForward);
    CHECK(act_at(s, "Mouse1", Ctx::All) == Act::BtnA);
}

NXTEST(engine_output_carries_the_factory_keys) {
    Xc3Game game;
    // The engine starts in the menu context, which is where XB3 stays for its whole run (it names no frame_update site, so
    // the per-frame context detection never runs). The all-layer bindings must still reach the pad.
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

    // Mouse buttons work only because the factory file turns the menu pointer off; with it on, the engine reserves the
    // left click for the pointer and Mouse1 = btn_a would never fire.
    Settings pointer = nxrt::play::default_settings();
    pointer.mouse.menu_cursor = true;
    play::Engine ptr(pointer);
    ptr.mouse_button(1, true, 0);
    CHECK((ptr.output(t).buttons & nxrt::hid::btn(nxrt::hid::kBtnA)) == 0);
}

NXTEST(a_file_at_revision_4_is_not_migrated_again) {
    Xc3Game game;
    const std::string current = "[meta]\ndefaults_rev = 4\n[bindings.all]\nW = move_forward\n";
    Settings s;
    std::string err;
    REQUIRE_PARSE(current, s, err);

    CHECK(!s.migrated);
    CHECK_EQ(s.defaults_rev, 4);
    // The file is the whole truth at rev 4: only what it lists exists.
    CHECK(act_at(s, "W", Ctx::All) == Act::MoveForward);
    CHECK(act_at(s, "E", Ctx::All) == Act::kCount);
    CHECK_EQ(bindings_in(s, Ctx::All), 1);
}

// The XB3 scene pin uses [am] resolution's output height. An empty or unparsable value is the
// console's docked 1080p default, not the window pixel height; the NVN quality state uses the
// same 1080 fallback, so the two cannot disagree on a fresh install whose ini has no [am] key.
NXTEST(output_height_uses_am_resolution_and_falls_back_to_1080) {
    struct ConfigReset {
        ~ConfigReset() { nxrt::config_clear(); }
    } reset;
    Xc3Game game;
    nxrt::config_load_string("[am]\nresolution = 3840x2160\n");
    CHECK_EQ(nxrt::play::render_output_height(), 2160);
    nxrt::games::xc3ns2::SceneSize out = nxrt::games::xc3ns2::output_size_for_config();
    CHECK_EQ(out.width, 3840u);
    CHECK_EQ(out.height, 2160u);

    nxrt::config_load_string("[am]\nresolution = 2560x1440\n");
    CHECK_EQ(nxrt::play::render_output_height(), 1440);
    out = nxrt::games::xc3ns2::output_size_for_config();
    CHECK_EQ(out.width, 2560u);
    CHECK_EQ(out.height, 1440u);

    nxrt::config_load_string("[am]\nresolution =\n");
    CHECK_EQ(nxrt::play::render_output_height(), 1080);
    out = nxrt::games::xc3ns2::output_size_for_config();
    CHECK_EQ(out.width, 1920u);
    CHECK_EQ(out.height, 1080u);

    nxrt::config_clear();
    const auto controls_dir =
        std::filesystem::temp_directory_path() / "nxrt_play_xc3_output_height_test";
    std::error_code controls_ec;
    std::filesystem::create_directories(controls_dir, controls_ec);
    const auto controls_path = controls_dir / "controls.ini";
    nxrt::config_set("play", "controls", controls_path.string().c_str());
    {
        std::ofstream controls(controls_path, std::ios::trunc);
        controls << "[meta]\ndefaults_rev = 3\n[bindings.all]\n";
    }
    // Offscreen video only: this test opens a hidden window and must not attach to a desktop session.
    SDL_SetHint(SDL_HINT_VIDEO_DRIVER, "offscreen");
    REQUIRE(nxrt::platform::init());
    nxrt::platform::WindowDesc wd;
    wd.title = "xc3-output-height";
    wd.width = 1600;
    wd.height = 900;
    wd.hidden = true;
    if (!nxrt::platform::create_window(wd)) {
        nxrt::platform::shutdown();
        ::nxtest::skip("an offscreen SDL window is not available on this host");
        return;
    }
    nxrt::play::StartOptions options;
    options.window = true;
    options.overlay = false;
    if (!nxrt::play::start(options)) {
        nxrt::platform::destroy_window();
        nxrt::platform::shutdown();
        ::nxtest::skip("play mode cannot start without a window on this host");
        return;
    }
    int pw = 0, ph = 0;
    nxrt::platform::pixel_size(&pw, &ph);
    CHECK(pw > 0 && ph > 0);
    // With no `[am] resolution` entry and a live window, the output height is the docked 1080
    // default, not the window's pixel height.
    CHECK_EQ(nxrt::play::render_output_height(), 1080);
    out = nxrt::games::xc3ns2::output_size_for_config();
    CHECK_EQ(out.width, 1920u);
    CHECK_EQ(out.height, 1080u);
    nxrt::play::stop();
    nxrt::platform::destroy_window();
    nxrt::platform::shutdown();
}
