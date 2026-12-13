// SPDX-License-Identifier: GPL-3.0-or-later
// Play mode without a GamePlay::frame_update site: the keyboard service is the only pump, and it
// must publish controller state as well as keyboard events. No hardware and no GPU: an SDL virtual
// gamepad drives the real platform -> play -> hid source path.
#include <SDL3/SDL.h>

#include <chrono>
#include <cstdint>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <string>
#include <thread>

#include "nxrt/config.h"
#include "nxrt/game.h"
#include "nxrt/input.h"
#include "nxrt/input_source.h"
#include "nxrt/kernel.h"
#include "nxrt/platform.h"
#include "nxrt/play.h"
#include "play/play_game.h"
#include "test_framework.h"

NXTEST_GROUP(play_input_no_hook)

namespace {

namespace hid = nxrt::hid;
namespace platform = nxrt::platform;
namespace play = nxrt::play;

constexpr uint64_t kBase = 0x5B00000000ull;

// A title with no GamePlay table at all: play mode has no frame-boundary hook to poll the pads from.
const nxrt::game::Info kNoHookGame = [] {
    nxrt::game::Info i;
    i.id = "no-hook-test";
    i.main_base = kBase;
    return i;
}();

bool setup() {
    // Offscreen video only: this test never opens a window and must not attach to a desktop session.
    SDL_SetHint(SDL_HINT_VIDEO_DRIVER, "offscreen");
    const auto dir = std::filesystem::temp_directory_path() / "nxrt_play_input_no_hook_test";
    std::error_code ec;
    std::filesystem::create_directories(dir, ec);
    nxrt::config_set("play", "controls", (dir / "controls.ini").string().c_str());
    nxrt::config_set("play", "game_base", "0x5B00000000");
    {
        std::ofstream f(dir / "controls.ini", std::ios::trunc);
        f << "[meta]\ndefaults_rev = 3\n[bindings.all]\n";
    }
    if (!platform::init()) return false;
    nxrt::game::set_current(&kNoHookGame);
    play::load();
    play::StartOptions o;
    o.overlay = false;
    o.window = false;
    return play::start(o);
}

// One service tick on the thread that started play mode: SleepThread runs the blocked hook, which
// is keyboard_service. Searching for a pad uses the same path, so pad discovery is covered too.
void service_tick() { nxrt::kernel::sleep_ns(20 * 1000000ll); }

bool listed(SDL_JoystickID id) {
    nxrt::input::GamepadInfo info[16];
    const size_t n = nxrt::input::gamepad_list(info, 16);
    for (size_t i = 0; i < n; ++i) {
        if (info[i].id == static_cast<uint32_t>(id)) return true;
    }
    return false;
}

bool wait_listed(SDL_JoystickID id, bool want) {
    for (int i = 0; i < 50; ++i) {
        service_tick();
        if (listed(id) == want) return true;
    }
    return listed(id) == want;
}

hid::InputSnapshot sample() {
    service_tick();
    hid::InputSnapshot s;
    auto src = hid::input_source();
    if (src) src->poll(s);
    return s;
}

struct VirtualPad {
    SDL_JoystickID id = 0;
    SDL_Joystick* joy = nullptr;

    bool attach() {
        SDL_VirtualJoystickDesc d;
        SDL_INIT_INTERFACE(&d);
        d.type = SDL_JOYSTICK_TYPE_GAMEPAD;
        d.naxes = SDL_GAMEPAD_AXIS_COUNT;
        d.nbuttons = SDL_GAMEPAD_BUTTON_COUNT;
        d.nhats = 0;
        d.vendor_id = 0x045E;
        d.product_id = 0x028E;
        d.name = "nxrt no-hook virtual pad";
        id = SDL_AttachVirtualJoystick(&d);
        if (!id) return false;
        joy = SDL_OpenJoystick(id);
        return joy != nullptr;
    }
    void detach() {
        if (joy) SDL_CloseJoystick(joy);
        joy = nullptr;
        if (id) SDL_DetachVirtualJoystick(id);
        id = 0;
    }
    void set_button(SDL_GamepadButton b, bool down) { SDL_SetJoystickVirtualButton(joy, static_cast<int>(b), down); }
    void set_axis(SDL_GamepadAxis a, int v) { SDL_SetJoystickVirtualAxis(joy, static_cast<int>(a), static_cast<Sint16>(v)); }
    void release_all() {
        for (int b = 0; b < SDL_GAMEPAD_BUTTON_COUNT; ++b) set_button(static_cast<SDL_GamepadButton>(b), false);
        for (int a = 0; a < SDL_GAMEPAD_AXIS_COUNT; ++a) set_axis(static_cast<SDL_GamepadAxis>(a), 0);
        set_axis(SDL_GAMEPAD_AXIS_LEFT_TRIGGER, -32768);
        set_axis(SDL_GAMEPAD_AXIS_RIGHT_TRIGGER, -32768);
    }
};

}  // namespace

NXTEST(controller_reaches_the_hid_source_without_a_frame_boundary) {
    REQUIRE(setup());
    VirtualPad pad;
    REQUIRE(pad.attach());
    REQUIRE(wait_listed(pad.id, true));
    pad.release_all();

    // Buttons: the default maps by position, so the bottom button is Switch B and the right one Switch A.
    pad.set_button(SDL_GAMEPAD_BUTTON_SOUTH, true);
    hid::InputSnapshot s = sample();
    CHECK((s.npad[0].buttons & hid::btn(hid::kBtnB)) != 0);
    pad.set_button(SDL_GAMEPAD_BUTTON_SOUTH, false);
    s = sample();
    CHECK((s.npad[0].buttons & hid::btn(hid::kBtnB)) == 0);

    // Left stick, right stick and a trigger.
    pad.set_axis(SDL_GAMEPAD_AXIS_LEFTX, 32767);
    pad.set_axis(SDL_GAMEPAD_AXIS_RIGHTY, -32767);
    pad.set_axis(SDL_GAMEPAD_AXIS_RIGHT_TRIGGER, 32767);
    s = sample();
    CHECK(s.npad[0].left.x > 30000);
    CHECK(s.npad[0].right.y > 30000);
    CHECK((s.npad[0].buttons & hid::btn(hid::kBtnZR)) != 0);

    // Reconnect: SDL gives a re-attached pad a new instance id. The service must follow the new id.
    pad.release_all();
    const SDL_JoystickID old_id = pad.id;
    pad.detach();
    REQUIRE(wait_listed(old_id, false));
    REQUIRE(pad.attach());
    REQUIRE(wait_listed(pad.id, true));
    pad.set_button(SDL_GAMEPAD_BUTTON_EAST, true);
    s = sample();
    CHECK((s.npad[0].buttons & hid::btn(hid::kBtnA)) != 0);

    pad.release_all();
    pad.detach();
    play::stop();
    platform::shutdown();
}
