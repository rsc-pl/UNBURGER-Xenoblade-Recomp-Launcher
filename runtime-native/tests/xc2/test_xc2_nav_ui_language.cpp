// SPDX-License-Identifier: GPL-3.0-or-later
// The patched production XC2 navigation overlay: its own interface chrome must follow the independent runtime UI
// language (controls.ini [fps] menu_lang) while the title's [system] language slot stays Japanese (the UNBURGER
// requirement), and it must follow an F1 change live, without a rebuild or a restart. The game's own text (map,
// sub-area, landmark, NPC and chest names from BDAT) is never touched by this path.
//
// This compiles the generated production copy of the upstream file, so a patch that no longer applies, no longer
// routes through nxrt::ui::language(), or re-caches the table fails here instead of silently regressing in game.
// Three CTest entries run the group in fresh processes: F1 zh, F1 en, and an unset key with an English host locale.
#include <chrono>
#include <cstdint>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <string>
#include <system_error>

#include "test_framework.h"

#include "nxrt/config.h"
#include "nxrt/services.h"
#include "nxrt/ui_language.h"
#include "xc2_nav_overlay.h"

NXTEST_GROUP(xc2_nav_ui_language)

namespace {

namespace fs = std::filesystem;
using nxrt::services::Language;

struct TempDir {
    fs::path path;
    ~TempDir() {
        std::error_code ec;
        fs::remove_all(path, ec);
    }
};

bool contains(const std::string& haystack, const char* needle) {
    return haystack.find(needle) != std::string::npos;
}

// --- Japanese chrome that must never appear when the F1 overlay language is zh or en (UNBURGER's slot is Japanese,
// so the slot must not select the chrome). ---
bool has_japanese_chrome(const nxrt::gfx::PickerStrings& s) {
    // Needles unique to the Japanese table ("宝箱" alone also appears in the Chinese one).
    return contains(s.title, "目的地選択") || contains(s.search_hint, "宝箱を検索") ||
           contains(s.tab_switch_hint, "切替") || contains(s.footer_hint, "閉じる") ||
           contains(s.active_pin_prefix, "カスタム案内") || contains(s.status_unopened, "未開封");
}

// --- Chrome that must never appear either way: the language comes from the F1 selection, not an English hardcode. ---
bool has_wrong_language_for(const std::string& want, const nxrt::gfx::PickerStrings& s) {
    if (want == "zh") return contains(s.title, "3D Navigation Target");
    if (want == "en") return contains(s.title, "3D 导航目标选择");
    return false;
}

// Writes a fresh controls.ini; `menu_lang` is omitted when empty (the host-locale case).
void write_controls(const fs::path& controls, const std::string& menu_lang) {
    std::ofstream out(controls, std::ios::trunc);
    REQUIRE(out.good());
    if (!menu_lang.empty()) out << "[fps]\nmenu_lang = " << menu_lang << "\n";
}

// The explicit per-launch contract, set here so the case is deterministic whether or not the CTest
// environment already exports it.
void set_terminology_env(const char* value) {
#ifdef _WIN32
    _putenv_s("NXRT_UI_TERMINOLOGY", value);
#else
    if (value && *value)
        setenv("NXRT_UI_TERMINOLOGY", value, 1);
    else
        unsetenv("NXRT_UI_TERMINOLOGY");
#endif
}

// The UNBURGER configuration: Japanese game slot (the required resource language), which must not select chrome.
void set_japanese_game_slot() {
    nxrt::config_set("title", "supported_languages", "Japanese");
    nxrt::config_set("system", "language", "Japanese");
    nxrt::services::profile_reload();
}

}  // namespace

NXTEST(chrome_follows_f1_not_game_slot) {
    // Three CTest entries set this (zh / en / host); a bare `nxrt_xc2_nav_tests --all` has no single language to pin,
    // so the case skips there instead of failing (the other two cases in this group still run).
    const char* want_env = std::getenv("NXRT_NAV_TEST_LANG");
    if (!want_env || !*want_env) {
        nxtest::skip("NXRT_NAV_TEST_LANG is set by the three CTest entries (xc2_nav_ui_language_zh/en/host)");
        return;
    }
    const std::string want = want_env;
    REQUIRE(want == "zh" || want == "en" || want == "host" || want == "unburger");
#ifdef _WIN32
    if (want == "host") {
        // GetUserDefaultUILanguage is the real Windows UI language there; the Linux shim reads LC_ALL, which the CTest
        // environment can pin. The zh/en cases are deterministic on both.
        nxtest::skip("the host UI language is the Windows display language");
        return;
    }
#endif
    const bool unburger = want == "unburger";

    TempDir tmp;
    tmp.path = fs::temp_directory_path() /
               ("nxrt_xc2_nav_" + want + "_" +
                std::to_string(std::chrono::steady_clock::now().time_since_epoch().count()));
    std::error_code ec;
    fs::create_directories(tmp.path, ec);
    REQUIRE(!ec);

    const fs::path controls = tmp.path / "controls.ini";
    write_controls(controls, unburger ? "en" : (want == "host" ? "" : want));
    nxrt::config_set("play", "controls", controls.string().c_str());
    // No installed translation unless this case asks for one: the variant must come from the
    // explicit contract, not from whatever folder the test process happens to run in.
    nxrt::config_set("fs", "mods", "");
    nxrt::config_set("ui", "terminology", "");
    nxrt::config_set("mods", "disabled", "");
    nxrt::config_set("mods", "pending_rebuild", "");
    set_terminology_env(unburger ? "unburger" : "");
    nxrt::ui::invalidate();   // the cache is process-wide; this case pins a new controls.ini
    set_japanese_game_slot();
    CHECK_EQ(nxrt::services::profile().language, Language::Japanese);   // the game slot stays Japanese

    if (want == "zh") {
        CHECK_EQ(nxrt::ui::configured_code(), std::string("zh"));
        CHECK_EQ(nxrt::ui::language(), Language::SimplifiedChinese);
    } else if (want == "en" || unburger) {
        CHECK_EQ(nxrt::ui::configured_code(), std::string("en"));
        CHECK_EQ(nxrt::ui::language(), Language::AmericanEnglish);
    } else {
        CHECK_EQ(nxrt::ui::configured_code(), std::string(""));
        CHECK_EQ(nxrt::ui::language(), Language::AmericanEnglish);   // LC_ALL=en_US.UTF-8
    }

    // The live consumer: make_picker_callbacks() copies nav_strings() into the F4 picker strings.
    const nxrt::gfx::PickerCallbacks cb = xc2::nav::make_picker_callbacks();
    if (want == "zh") {
        CHECK(contains(cb.strings.title, "3D 导航目标选择"));
        CHECK(contains(cb.strings.search_hint, "输入关键词"));
        CHECK(contains(cb.strings.tab_chests, "宝箱"));
    } else {
        CHECK(contains(cb.strings.title, "3D Navigation Target"));
        CHECK(contains(cb.strings.search_hint, "Search landmarks"));
        CHECK(contains(cb.strings.tab_chests, "Chests"));
    }
    if (unburger) {
        // The shared contract and the two navigation names that carry the game term. The overlay
        // chrome stays English; only the game's own name for the Aegis changes, and the game data
        // behind the picker items is never touched.
        CHECK(nxrt::ui::english_terminology() == nxrt::ui::EnglishTerminology::Unburger);
        CHECK_EQ(std::string(nxrt::ui::term_en("xc2.nav.ribbon_aegis", "3D Ribbon Color: Aegis Resonance   [Shift+F3]")),
                 std::string("3D Ribbon Color: Heaven's Holy Grail Resonance   [Shift+F3]"));
        CHECK_EQ(std::string(nxrt::ui::term_en("xc2.nav.ribbon_cyan", "3D Ribbon Color: Aegis Cyan   [Shift+F3]")),
                 std::string("3D Ribbon Color: Azure Sky Cyan   [Shift+F3]"));
    } else {
        CHECK(nxrt::ui::english_terminology() == nxrt::ui::EnglishTerminology::Standard);
    }
    // Not the game slot's language, and not the other F1 language: the chrome is neither Japanese nor a hard-coded
    // English fallback.
    CHECK(!has_japanese_chrome(cb.strings));
    CHECK(!has_wrong_language_for(want == "host" ? "en" : want, cb.strings));
    CHECK_EQ(nxrt::services::profile().language, Language::Japanese);   // still Japanese after the chrome was resolved
}

// F1 is selectable live: switching controls.ini [fps] menu_lang while the game slot stays Japanese must reach the
// picker chrome, including the strings of callbacks that were built earlier (the overlay refreshes them per draw).
NXTEST(chrome_follows_f1_live_switch) {
    // The accessor caches for up to 100 ms in production; here the window is 0 so the file-stamp
    // path is what proves the F1 switch, with no sleep and no explicit invalidate between writes.
    nxrt::ui::set_revalidate_ms(0);
    nxrt::ui::invalidate();
    TempDir tmp;
    tmp.path = fs::temp_directory_path() /
               ("nxrt_xc2_nav_live_" +
                std::to_string(std::chrono::steady_clock::now().time_since_epoch().count()));
    std::error_code ec;
    fs::create_directories(tmp.path, ec);
    REQUIRE(!ec);
    const fs::path controls = tmp.path / "controls.ini";

    nxrt::config_set("play", "controls", controls.string().c_str());
    set_japanese_game_slot();

    write_controls(controls, "en");
    nxrt::gfx::PickerCallbacks cb = xc2::nav::make_picker_callbacks();
    CHECK(contains(cb.strings.title, "3D Navigation Target"));
    CHECK(!has_japanese_chrome(cb.strings));

    // The player picks Chinese in F1 (controls.ini is rewritten, exactly as play mode does when the menu language
    // changes). The already-built callbacks must follow through refresh_strings, without being rebuilt.
    write_controls(controls, "zh");
    CHECK_EQ(nxrt::ui::language(), Language::SimplifiedChinese);
    REQUIRE(static_cast<bool>(cb.refresh_strings));
    cb.refresh_strings(cb.strings);
    CHECK(contains(cb.strings.title, "3D 导航目标选择"));
    CHECK(contains(cb.strings.search_hint, "输入关键词"));
    CHECK(!contains(cb.strings.title, "3D Navigation Target"));
    CHECK(!has_japanese_chrome(cb.strings));

    // ... and back, so the refresh is not a one-way latch.
    write_controls(controls, "en");
    cb.refresh_strings(cb.strings);
    CHECK(contains(cb.strings.title, "3D Navigation Target"));
    CHECK(!has_japanese_chrome(cb.strings));

    // The game slot was Japanese throughout and is never a chrome input.
    CHECK_EQ(nxrt::services::profile().language, Language::Japanese);
    CHECK_EQ(nxrt::ui::language(), Language::AmericanEnglish);
    nxrt::ui::set_revalidate_ms(100);
    nxrt::ui::invalidate();
}

// The fix must work with the mod absent: no UNBURGER install, no mods folder, no [system] language line at all. The
// chrome still follows F1, and the game slot is whatever the title ships (American English here) - the two are
// independent in both directions.
NXTEST(chrome_follows_f1_without_mod) {
    nxrt::ui::set_revalidate_ms(0);
    nxrt::ui::invalidate();
    TempDir tmp;
    tmp.path = fs::temp_directory_path() /
               ("nxrt_xc2_nav_nomod_" +
                std::to_string(std::chrono::steady_clock::now().time_since_epoch().count()));
    std::error_code ec;
    fs::create_directories(tmp.path, ec);
    REQUIRE(!ec);
    const fs::path controls = tmp.path / "controls.ini";

    nxrt::config_set("play", "controls", controls.string().c_str());
    nxrt::config_set("fs", "mods", "");                    // no mod overlay
    nxrt::config_set("title", "supported_languages", "AmericanEnglish,Japanese");
    nxrt::config_set("system", "language", "AmericanEnglish");   // the stock English install, no UNBURGER Japanese slot
    nxrt::services::profile_reload();
    CHECK_EQ(nxrt::services::profile().language, Language::AmericanEnglish);

    write_controls(controls, "zh");                        // F1 says Chinese although the game runs in English
    REQUIRE(nxrt::ui::language() == Language::SimplifiedChinese);
    nxrt::gfx::PickerCallbacks cb = xc2::nav::make_picker_callbacks();
    CHECK(contains(cb.strings.title, "3D 导航目标选择"));
    CHECK(!contains(cb.strings.title, "3D Navigation Target"));   // not the game language
    CHECK_EQ(nxrt::services::profile().language, Language::AmericanEnglish);   // game language untouched

    write_controls(controls, "en");                        // ... and the other way: English chrome, Japanese slot
    nxrt::config_set("system", "language", "Japanese");
    nxrt::services::profile_reload();
    REQUIRE(nxrt::services::profile().language == Language::Japanese);
    cb.refresh_strings(cb.strings);
    CHECK(contains(cb.strings.title, "3D Navigation Target"));
    CHECK(!has_japanese_chrome(cb.strings));
    nxrt::ui::set_revalidate_ms(100);
    nxrt::ui::invalidate();
}
