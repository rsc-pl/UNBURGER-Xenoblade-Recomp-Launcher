// SPDX-License-Identifier: GPL-3.0-or-later
// No-frame-hook pointer ownership, end to end with a hidden offscreen window: keyboard_service is
// the only pump, and it must hand the pointer back while the window does not have focus (and while
// an overlay owns it). The camera math is pinned separately by play_mouse_policy.
#include <SDL3/SDL.h>

#include <filesystem>
#include <fstream>
#include <string>

#include "nxrt/config.h"
#include "nxrt/game.h"
#include "nxrt/input.h"
#include "nxrt/input_source.h"
#include "nxrt/kernel.h"
#include "nxrt/platform.h"
#include "nxrt/play.h"
#include "nxrt/tt.h"
#include "play/play_game.h"
#include "test_framework.h"

NXTEST_GROUP(play_mouse_capture)

namespace {

namespace platform = nxrt::platform;
namespace play = nxrt::play;

constexpr uint64_t kBase = 0x5B00000000ull;

const nxrt::game::Info kNoHookGame = [] {
    nxrt::game::Info i;
    i.id = "mouse-capture-test";
    i.main_base = kBase;
    return i;
}();

bool start_windowed() {
    SDL_SetHint(SDL_HINT_VIDEO_DRIVER, "offscreen");
    const auto dir = std::filesystem::temp_directory_path() / "nxrt_play_mouse_capture_test";
    std::error_code ec;
    std::filesystem::create_directories(dir, ec);
    nxrt::config_set("play", "controls", (dir / "controls.ini").string().c_str());
    nxrt::config_set("play", "game_base", "0x5B00000000");
    {
        std::ofstream f(dir / "controls.ini", std::ios::trunc);
        f << "[meta]\ndefaults_rev = 3\n[bindings.all]\n[mouse]\ncamera_capture = 1\nmenu_cursor = 0\n";
    }
    if (!platform::init()) return false;
    platform::WindowDesc d;
    d.width = 640;
    d.height = 360;
    d.hidden = true;
    if (!platform::create_window(d)) return false;
    nxrt::game::set_current(&kNoHookGame);
    play::load();
    play::StartOptions o;
    o.window = true;
    o.overlay = false;
    return play::start(o);
}

void service_tick() { nxrt::kernel::sleep_ns(20 * 1000000ll); }

}  // namespace

NXTEST(the_pointer_is_released_without_focus) {
    REQUIRE(start_windowed());
    // The hidden offscreen window never takes input focus. A pointer left in relative mode by a
    // previous frame must be handed back by the no-hook service.
    REQUIRE(platform::set_relative_mouse(true));
    CHECK(platform::relative_mouse());
    service_tick();
    CHECK(!platform::relative_mouse());

    play::stop();
    platform::destroy_window();
    platform::shutdown();
}

NXTEST(an_external_pointer_owner_is_not_released_by_the_no_hook_service) {
    // The no-hook service owns the pointer for a title that names no frame update, but a boot that
    // claimed it with set_external_mouse_capture (XB2) owns it until it releases. The service must
    // leave relative mode alone instead of comparing its own (false) predicate with it.
    REQUIRE(start_windowed());
    REQUIRE(platform::set_relative_mouse(true));
    play::set_external_mouse_capture(true);
    service_tick();
    CHECK(platform::relative_mouse());

    play::set_external_mouse_capture(false);   // hands the pointer back on the way out
    CHECK(!platform::relative_mouse());
    play::stop();
    platform::destroy_window();
    platform::shutdown();
}

NXTEST(captured_relative_motion_reaches_the_guest_and_grabs_the_pointer) {
    // A scripted run has no window focus; the test tooling marks the run so the same capture rule
    // can be exercised. The relative counts must arrive as the right stick the hid source polls.
    // Keep the test tooling's diagnostics under the task's temporary root, never the repository.
    const auto out = std::filesystem::temp_directory_path() / "nxrt_play_mouse_capture_test" / "testout";
    std::error_code ec;
    std::filesystem::create_directories(out, ec);
    nxrt::config_set("test", "out", out.string().c_str());
    nxrt::config_set("test", "enabled", "true");
    nxrt::tt::init();
    REQUIRE(start_windowed());
    REQUIRE(platform::set_relative_mouse(true));
    (void)nxrt::input::mouse_delta_take();

    service_tick();   // capture is owned by keyboard_service from here
    CHECK(platform::relative_mouse());
    nxrt::input::mouse_delta_add(80.0, 0.0);
    service_tick();

    nxrt::hid::InputSnapshot s;
    auto src = nxrt::hid::input_source();
    REQUIRE(src != nullptr);
    src->poll(s);
    CHECK(s.npad[0].right.x > 30000);   // mouse right -> right stick right
    CHECK(s.npad[0].connected);

    play::stop();
    platform::destroy_window();
    platform::shutdown();
}
