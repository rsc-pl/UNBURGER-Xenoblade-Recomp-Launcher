// SPDX-License-Identifier: GPL-3.0-or-later
// Play mode exit path for a game that names a GamePlay::frame_update site. keyboard_service skips its quit check for
// such a game, so the frame boundary must consume the platform quit flag itself.
#include "test_framework.h"

#ifdef _WIN32
#include <windows.h>
#else
#include "nxrt/win_compat.h"
#endif

#include <cstdio>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <string>
#include <system_error>

#include "nxrt/config.h"
#include "nxrt/game.h"
#include "nxrt/hooks.h"
#include "nxrt/platform.h"
#include "nxrt/play.h"
#include "play/play_game.h"

NXTEST_GROUP(play_quit)

namespace {

namespace platform = nxrt::platform;
namespace play = nxrt::play;

constexpr uint64_t kBase = 0x5B00000000ull;
constexpr uint64_t kUpdate = 0x3c81c8;

// The one table entry the frame boundary needs, supplied the way a game module supplies it.
const play::GamePlay kTestGamePlay = [] {
    play::GamePlay g;
    g.frame_update = kUpdate;
    return g;
}();
const nxrt::game::Info kTestGame = [] {
    nxrt::game::Info i;
    i.id = "test";
    i.main_base = kBase;
    i.play = &kTestGamePlay;
    return i;
}();

constexpr int kInitFailed = 2;
constexpr int kWindowFailed = 3;
constexpr int kStartFailed = 4;
constexpr int kRequestNotConsumed = 5;
constexpr int kSettingsFailed = 6;

// Writes the settings file into a temporary folder instead of the player's configuration directory.
bool use_temp_settings() {
    const auto dir = std::filesystem::temp_directory_path() / "nxrt_play_quit_test";
    std::error_code ec;
    std::filesystem::create_directories(dir, ec);
    const auto path = dir / "controls.ini";
    nxrt::config_set("play", "controls", path.string().c_str());
    std::ofstream f(path, std::ios::trunc);
    f << "[meta]\ndefaults_rev = 3\n";
    f.flush();
    return f.good();
}

// Runs one frame boundary after an exit request and keeps running only when the request was not consumed.
int run_quit_at_frame_boundary() {
    if (!use_temp_settings()) return kSettingsFailed;
    nxrt::config_set("play", "quit_on_close", "true");
    if (!platform::init()) return kInitFailed;
    platform::WindowDesc wd;
    wd.width = 320;
    wd.height = 180;
    wd.hidden = true;
    if (!platform::create_window(wd)) return kWindowFailed;
    nxrt::game::set_current(&kTestGame);
    play::load();
    play::StartOptions o;
    o.window = true;
    o.overlay = false;
    if (!play::start(o)) return kStartFailed;
    platform::request_quit();   // what the F1 Quit game button raises
    ::Ctx c{};
    nx_hook_entry(&c, kBase + kUpdate);
    return kRequestNotConsumed;
}

}  // namespace

NXTEST_CHILD(play_quit_frame_boundary) { return run_quit_at_frame_boundary(); }

NXTEST(quit_request_ends_a_windowed_game_at_its_frame_boundary) {
    char exe[MAX_PATH] = {};
    GetModuleFileNameA(nullptr, exe, MAX_PATH);
#ifdef _WIN32
    // cmd /c strips the outer pair of quotes, so the whole command is wrapped in one more pair.
    const std::string cmd = std::string("\"\"") + exe + "\" --child play_quit_frame_boundary\"";
#else
    const std::string cmd = std::string("\"") + exe + "\" --child play_quit_frame_boundary";
#endif
    const int rc = std::system(cmd.c_str());
    CHECK_MSG(rc == 0, std::string("child returned ") + std::to_string(rc) +
                            " (5: the frame boundary returned, 6: the fixture settings file was not written)");
}
