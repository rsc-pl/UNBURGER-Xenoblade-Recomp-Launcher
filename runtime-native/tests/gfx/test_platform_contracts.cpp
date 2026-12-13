// SPDX-License-Identifier: GPL-3.0-or-later
// Shared platform contracts: title defaults, pointer ownership, camera smoothing, screenshot
// requests and the native target/adapter inventory. The behaviour checks are pure C++ and use no
// window, GPU or game data. The inventory checks read the target descriptors and adapter sources,
// so a title that is only half wired fails here.
#include <algorithm>
#include <cctype>
#include <cmath>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <iterator>
#include <set>
#include <string>
#include <vector>

#ifdef _WIN32
#include <process.h>
#else
#include <unistd.h>
#endif

#include "nxrt/config.h"
#include "nxrt/game.h"
#include "nxrt/input.h"
#include "nxrt/input_source.h"
#include "nxrt/play.h"
#include "nxrt/screenshot.h"
#include "play/play_engine.h"
#include "play/play_mouse.h"
#include "play/play_types.h"
#include "test_framework.h"

#include <SDL3/SDL_scancode.h>

#include "../../games/xcxns2/xcxns2_play_defaults.h"

NXTEST_GROUP(platform_contracts)

namespace {

namespace fs = std::filesystem;
using nxrt::play::FrameClock;
using nxrt::play::MouseCameraConfig;
using nxrt::play::MouseCameraOutput;
using nxrt::play::MouseCameraState;
using nxrt::play::MouseCaptureInputs;

fs::path repository_root() {
    // CMake lists every test source with its absolute path, so __FILE__ names the checkout.
    const fs::path file(__FILE__);
    return file.parent_path().parent_path().parent_path().parent_path();
}

bool set_environment(const char* name, const char* value) {
#ifdef _WIN32
    return _putenv_s(name, value) == 0;
#else
    return setenv(name, value, 1) == 0;
#endif
}

bool clear_environment(const char* name) {
#ifdef _WIN32
    return _putenv_s(name, "") == 0;
#else
    return unsetenv(name) == 0;
#endif
}

// The runtime log defaults to nxrt.log in the working directory. A direct test run can therefore
// leave a log in the repository root, which must never hold generated files. Point it at an
// isolated directory named after the process unless the caller already supplied a path.
struct TaskLog {
    fs::path path;
    TaskLog() {
        if (const char* existing = std::getenv("NXRT_LOG"); existing && *existing) return;
        std::error_code ec;
#ifdef _WIN32
        const std::string pid = std::to_string(_getpid());
#else
        const std::string pid = std::to_string(getpid());
#endif
        const fs::path base = fs::temp_directory_path(ec);
        if (ec) {
            set_environment("NXRT_LOG", "");   // no file is better than a log in the checkout
            return;
        }
        const fs::path dir = base / "nxrt_platform_contracts_logs" / pid;
        fs::create_directories(dir, ec);
        path = dir / "nxrt.log";
        set_environment("NXRT_LOG", path.string().c_str());
    }
};

[[maybe_unused]] const bool g_log_configured = [] {
    static const TaskLog log;
    return !log.path.empty();
}();

// The string value of a JSON key, tolerant of spaces around the colon.
std::string json_string(const std::string& text, const std::string& key, size_t from = 0) {
    const size_t k = text.find(key, from);
    if (k == std::string::npos) return {};
    const size_t colon = text.find(':', k + key.size());
    if (colon == std::string::npos) return {};
    const size_t begin = text.find('"', colon + 1);
    if (begin == std::string::npos) return {};
    const size_t end = text.find('"', begin + 1);
    if (end == std::string::npos) return {};
    return text.substr(begin + 1, end - begin - 1);
}

std::string read_file(const fs::path& path) {
    std::ifstream file(path, std::ios::binary);
    return std::string(std::istreambuf_iterator<char>(file), std::istreambuf_iterator<char>());
}

bool tree_contains(const fs::path& dir, const std::string& needle) {
    std::error_code ec;
    for (fs::recursive_directory_iterator it(dir, ec), end; it != end && !ec; it.increment(ec)) {
        if (!it->is_regular_file(ec)) continue;
        const std::string text = read_file(it->path());
        if (text.find(needle) != std::string::npos) return true;
    }
    return false;
}

bool near(float a, float b, float eps = 0.01f) { return std::fabs(a - b) <= eps; }

MouseCaptureInputs capture_inputs(unsigned bits) {
    MouseCaptureInputs in;
    in.window = (bits & (1u << 0)) != 0;
    in.focused = (bits & (1u << 1)) != 0;
    in.minimized = (bits & (1u << 2)) != 0;
    in.overlay_blocks = (bits & (1u << 3)) != 0;
    in.cursor_wanted = (bits & (1u << 4)) != 0;
    in.capture_enabled = (bits & (1u << 5)) != 0;
    in.camera_capture = (bits & (1u << 6)) != 0;
    in.rebinding = (bits & (1u << 7)) != 0;
    in.jc2_pointer = (bits & (1u << 8)) != 0;
    in.playing = (bits & (1u << 9)) != 0;
    in.external_owner = (bits & (1u << 10)) != 0;
    return in;
}

}  // namespace

NXTEST(title_defaults_lose_to_the_ini_and_the_environment) {
    // The loop in nxrt::init: a title default is applied only when neither the file nor the
    // environment sets the key, and the effective source says which layer won.
    nxrt::config_clear();
    clear_environment("NXRT_NVN_FRONT_FACE_MODE");
    nxrt::config_load_string("[nvn]\nfront_face_mode = 1\n");

    if (!nxrt::config_has("nvn", "front_face_mode")) nxrt::config_set_title_default("nvn", "front_face_mode", "2");
    if (!nxrt::config_has("nvn", "gob_switch1")) nxrt::config_set_title_default("nvn", "gob_switch1", "1");

    CHECK_EQ(nxrt::config_get_int("nvn", "front_face_mode", -1), 1);
    CHECK_EQ(std::string(nxrt::config_source("nvn", "front_face_mode")), std::string("ini"));
    CHECK_EQ(nxrt::config_get_int("nvn", "gob_switch1", -1), 1);
    CHECK_EQ(std::string(nxrt::config_source("nvn", "gob_switch1")), std::string("title-default"));

    REQUIRE(set_environment("NXRT_NVN_FRONT_FACE_MODE", "3"));
    CHECK_EQ(nxrt::config_get_int("nvn", "front_face_mode", -1), 3);
    CHECK_EQ(std::string(nxrt::config_source("nvn", "front_face_mode")), std::string("env"));
    CHECK(clear_environment("NXRT_NVN_FRONT_FACE_MODE"));
    CHECK_EQ(nxrt::config_get_int("nvn", "front_face_mode", -1), 1);

    // A player's later write, like the F1 page's, replaces the title record and its origin.
    nxrt::config_set("nvn", "gob_switch1", "0");
    CHECK_EQ(nxrt::config_get_int("nvn", "gob_switch1", -1), 0);
    CHECK_EQ(std::string(nxrt::config_source("nvn", "gob_switch1")), std::string("ini"));

    // A second title in the same process cannot inherit the first title's key: loading the file
    // clears the previous title layer.
    nxrt::config_load_string("[media]\nvideo_decoder_threads = 4\n");
    CHECK(!nxrt::config_has("nvn", "gob_switch1"));
    CHECK_EQ(std::string(nxrt::config_source("nvn", "gob_switch1")), std::string("default"));
    nxrt::config_clear();
}

NXTEST(capture_predicate_has_one_answer_for_every_input_combination) {
    // Every combination of the eleven gates, including the external-owner claim. A new gate or a
    // condition added to one path must update this table, which keeps the frame-boundary and
    // no-hook paths on one predicate.
    for (unsigned bits = 0; bits < (1u << 11); ++bits) {
        const MouseCaptureInputs in = capture_inputs(bits);
        const bool expected = !in.external_owner && in.window && in.focused && !in.minimized && !in.overlay_blocks &&
                              !in.cursor_wanted && in.capture_enabled && in.camera_capture && !in.rebinding &&
                              !in.jc2_pointer && in.playing;
        CHECK_MSG(nxrt::play::mouse_capture_wanted(in) == expected, "bits " + std::to_string(bits));
        CHECK_MSG(nxrt::play::mouse_capture_owned_by_play(in) == !in.external_owner, "bits " + std::to_string(bits));
    }
}

NXTEST(camera_counts_are_scaled_by_the_measured_frame_period) {
    // Eight counts is a full stick at the 60 Hz reference. The same count at half or double the
    // measured frame period moves half or double, so a title that presents at another cadence
    // keeps the same rotation per second. The measured period is clamped at both extremes.
    FrameClock clock;
    clock.frames = 1;
    clock.ns = 1000000000ull;
    const MouseCameraConfig cfg{8.0, false};
    struct Case {
        double period;
        double counts;
        float expected;
    };
    const Case cases[] = {
        {1.0 / 30.0, 4.0, 1.0f},
        {1.0 / 60.0, 8.0, 1.0f},
        {1.0 / 120.0, 8.0, 0.5f},
        {1.0 / 1000.0, 8.0, 0.25f},
        {1.0, 8.0, 1.0f},
    };
    for (const Case& c : cases) {
        MouseCameraState state;
        state.frame_s = c.period;
        const MouseCameraOutput out =
            nxrt::play::mouse_camera_update(state, nxrt::input::MouseDelta{c.counts, 0.0, 1}, clock, clock.ns, cfg);
        CHECK_MSG(near(out.rx, c.expected), "period " + std::to_string(c.period) + " rx " + std::to_string(out.rx));
    }
}

NXTEST(screenshot_requests_share_one_bounded_queue) {
    // The F12 key and a test hook reach the same queue. The request names a path under the
    // configured directory and the present path takes one request per frame.
    const fs::path dir = fs::temp_directory_path() / "nxrt_platform_contracts_shots";
    std::error_code ec;
    fs::remove_all(dir, ec);
    fs::create_directories(dir, ec);
    clear_environment("NXRT_SHOT_BURST");
    nxrt::config_set("screenshot", "dir", dir.string().c_str());
    nxrt::config_set("screenshot", "enabled", "true");

    nxrt::screenshot::init();
    CHECK(nxrt::screenshot::enabled());
    std::string path;
    CHECK(nxrt::screenshot::request("contract"));
    CHECK(nxrt::screenshot::pending());
    CHECK_EQ(nxrt::screenshot::queued(), 1);
    CHECK(nxrt::screenshot::take(&path));
    CHECK(path.rfind(dir.string(), 0) == 0);
    CHECK(path.size() > 4 && path.substr(path.size() - 4) == ".png");
    CHECK(!nxrt::screenshot::take(&path));

    for (int i = 0; i < 8; ++i) CHECK(nxrt::screenshot::request("contract"));
    CHECK_EQ(nxrt::screenshot::queued(), 8);
    CHECK(!nxrt::screenshot::request("contract"));
    while (nxrt::screenshot::take(&path)) {
    }
    CHECK_EQ(nxrt::screenshot::queued(), 0);
}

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

    MouseCaptureInputs in;
    in.window = in.focused = in.capture_enabled = in.camera_capture = in.playing = true;
    CHECK(nxrt::play::mouse_capture_wanted(in));
    in.external_owner = true;
    CHECK(!nxrt::play::mouse_capture_wanted(in));
    CHECK(!nxrt::play::mouse_capture_owned_by_play(in));
}

NXTEST(every_adapter_defaults_table_is_terminated_complete_and_attached) {
    // A terminator that is missing sends nxrt::init past the end of the table; a duplicate key
    // lets one row silently shadow another; a table that is never attached is dead data. Each
    // adapter's table is checked here rather than trusting the values to be reachable.
    const fs::path games = repository_root() / "runtime-native" / "games";
    int tables = 0;
    std::error_code ec;
    for (fs::directory_iterator game(games, ec), game_end; game != game_end && !ec; game.increment(ec)) {
        if (!game->is_directory(ec)) continue;
        for (fs::directory_iterator file(game->path(), ec), file_end; file != file_end && !ec; file.increment(ec)) {
            if (!file->is_regular_file(ec) || file->path().extension() != ".cpp") continue;
            const std::string text = read_file(file->path());
            const size_t begin = text.find("kIniDefaults[] = {");
            if (begin == std::string::npos) continue;
            ++tables;
            const size_t end = text.find("};", begin);
            CHECK_MSG(end != std::string::npos, file->path().string() + ": unterminated table");
            if (end == std::string::npos) continue;
            const std::string body = text.substr(begin, end - begin);
            CHECK_MSG(body.find("{nullptr, nullptr, nullptr}") != std::string::npos,
                      file->path().string() + ": no null terminator");

            std::set<std::string> keys;
            for (size_t at = 0; (at = body.find('{', at)) != std::string::npos;) {
                size_t p = at + 1;
                while (p < body.size() && std::isspace(static_cast<unsigned char>(body[p]))) ++p;
                if (p >= body.size() || body[p] != '"') {   // the terminator or a nested value
                    at = p;
                    continue;
                }
                std::string values[3];
                bool ok = true;
                for (std::string& value : values) {
                    const size_t open = body.find('"', p);
                    const size_t close = open == std::string::npos ? std::string::npos : body.find('"', open + 1);
                    if (open == std::string::npos || close == std::string::npos) {
                        ok = false;
                        break;
                    }
                    value = body.substr(open + 1, close - open - 1);
                    p = close + 1;
                }
                CHECK_MSG(ok, file->path().string() + ": unreadable table row");
                if (!ok) break;
                CHECK_MSG(!values[0].empty() && !values[1].empty() && !values[2].empty(),
                          file->path().string() + ": empty section, key or value");
                const std::string id = values[0] + '\x1f' + values[1];
                CHECK_MSG(keys.insert(id).second,
                          file->path().string() + ": duplicate " + values[0] + "/" + values[1]);
                at = p;
            }
        }
    }
    CHECK_EQ(tables, 3);   // Xenoblade 1, Xenoblade 3 and Xenoblade X register a table

    const char* with_table[] = {"xc1de", "xc3ns2", "xcxns2"};
    for (const char* id : with_table) {
        CHECK_MSG(tree_contains(games / id, "g.ini_defaults = kIniDefaults;"),
                  std::string(id) + " defines a defaults table but never attaches it");
    }
}

NXTEST(only_xb2_registers_the_voice_subtitle_toggle) {
    // The in-game F1 overlay draws only the live toggles a title registers and skips an empty
    // group. Party voice subtitles belong to the Xenoblade 2 runtime, so its boot source is the
    // only adapter that may name the key; every other target must not inherit the control.
    const fs::path root = repository_root();
    const fs::path xc2 = root / "runtime-native" / "vendor" / "xc2" / "src" / "xc2_boot.cpp";
    CHECK_MSG(fs::is_regular_file(xc2), "the XB2 boot source is missing");
    const std::string xc2_text = read_file(xc2);
    CHECK_MSG(xc2_text.find("\"voice_subtitles\"") != std::string::npos,
              "the XB2 adapter does not register the voice-subtitle key");
    for (const char* id : {"xc1de", "xc3ns2", "xcxns2"}) {
        CHECK_MSG(!tree_contains(root / "runtime-native" / "games" / id, "voice_subtitles"),
                  std::string(id) + " must not register an XB2 voice control");
    }
}

NXTEST(each_target_descriptor_matches_one_game_adapter) {
    // A target descriptor without an adapter, an adapter without a descriptor, or a duplicated
    // executable leaves one shipped title unlaunchable. The fourth title is not named here; the
    // set of descriptors must simply agree with the set of adapter modules.
    const fs::path root = repository_root();
    const fs::path targets_dir = root / "runtime-native" / "targets";
    std::vector<fs::path> descriptors;
    std::error_code ec;
    for (fs::directory_iterator it(targets_dir, ec), end; it != end && !ec; it.increment(ec)) {
        const fs::path descriptor = it->path() / "target.json";
        if (it->is_directory(ec) && fs::is_regular_file(descriptor, ec)) descriptors.push_back(descriptor);
    }
    CHECK_EQ(descriptors.size(), static_cast<size_t>(4));

    std::set<std::string> ids;
    std::set<std::string> executables;
    for (const fs::path& descriptor : descriptors) {
        const std::string text = read_file(descriptor);
        REQUIRE(!text.empty());
        const std::string id = json_string(text, "\"id\"");
        const size_t linux_at = text.find("\"linux_target\"");
        REQUIRE(linux_at != std::string::npos);
        const std::string executable = json_string(text, "\"executable\"", linux_at);
        const std::string builder = json_string(text, "\"builder\"", linux_at);

        CHECK_MSG(!id.empty(), descriptor.string());
        CHECK_MSG(ids.insert(id).second, "duplicate target id " + id);
        CHECK_MSG(!executable.empty() && executables.insert(executable).second, "duplicate executable " + executable);
        CHECK_EQ(json_string(text, "\"schema\""), std::string("nxrt.game_target/1"));
        CHECK_EQ(json_string(text, "\"platform\""), std::string("Switch2"));
        CHECK_MSG(fs::is_regular_file(root / builder, ec), "missing builder for " + id + ": " + builder);

        const fs::path adapter = root / "runtime-native" / "games" / id;
        CHECK_MSG(fs::is_directory(adapter, ec), "no game adapter for target " + id);
        CHECK_MSG(fs::is_regular_file(adapter / "CMakeLists.txt", ec), "adapter " + id + " has no CMakeLists");
        CHECK_MSG(tree_contains(adapter, "nxrt_register_game_" + id + "_core"), "adapter " + id + " has no core registration");
        CHECK_MSG(tree_contains(adapter, "g.id = \"" + id + "\""), "adapter " + id + " registers a different id");
    }

    CHECK_EQ(ids.count("xc1de"), static_cast<size_t>(1));
    CHECK_EQ(ids.count("xc2ns2"), static_cast<size_t>(1));
    CHECK_EQ(ids.count("xc3ns2"), static_cast<size_t>(1));
    CHECK_EQ(ids.size(), static_cast<size_t>(4));
}

NXTEST(each_target_declares_an_isolated_native_build) {
    const fs::path root = repository_root();
    const fs::path shared = root / "runtime-native" / "targets" / "shared";
    CHECK(fs::is_regular_file(shared / "prepare_runtime_build.sh"));
    CHECK(fs::is_regular_file(shared / "runtime_freshness.sh"));
    CHECK(fs::is_regular_file(shared / "codegen_signature.sh"));

    int checked = 0;
    std::error_code ec;
    for (fs::directory_iterator it(root / "runtime-native" / "targets", ec), end; it != end && !ec; it.increment(ec)) {
        const fs::path descriptor_file = it->path() / "target.json";
        if (!it->is_directory(ec) || !fs::is_regular_file(descriptor_file, ec)) continue;
        ++checked;
        const std::string text = read_file(descriptor_file);
        CHECK(!text.empty());
        const size_t linux_at = text.find("\"linux_target\"");
        CHECK(linux_at != std::string::npos);
        CHECK_EQ(json_string(text, "\"target\"", linux_at), std::string("x86_64-unknown-linux-gnu"));
        if (text.find("\"manifest\"") != std::string::npos) {
            const size_t isolated = text.find("\"target_isolated\"");
            CHECK(isolated != std::string::npos);
            const size_t value = text.find("true", isolated);
            CHECK(value != std::string::npos && value < isolated + 32);
        }
    }
    CHECK_EQ(checked, 4);
}
