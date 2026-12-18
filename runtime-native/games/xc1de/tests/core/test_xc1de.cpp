// SPDX-License-Identifier: GPL-3.0-or-later
// Synthetic tests for the XB1 DE identity adapter. No game data is read: the facts asserted here
// are the ones the adapter records. The play-mode table is registered; the scene, probe and
// prompt tables stay absent until each is verified for this title.
#include <cstdlib>
#include <cstring>
#include <string>

#ifdef _WIN32
#include <windows.h>
#else
#include "nxrt/win_compat.h"
#endif

#include "xc1de_game.h"
#include "nxrt/config.h"
#include "nxrt/game.h"
#include "nxrt/services.h"
#include "test_framework.h"

NXTEST_GROUP(xc1de)

namespace {

using nxrt::game::Platform;
using nxrt::games::xc1de::core_info;
using nxrt::games::xc1de::data_info;

bool str_eq(const char* a, const char* b) {
    return a != nullptr && b != nullptr && std::strcmp(a, b) == 0;
}

}  // namespace

NXTEST(identity_matches_the_recorded_facts) {
    const nxrt::game::Info& g = data_info();
    CHECK(str_eq(g.id, "xc1de"));
    CHECK(str_eq(g.title, "Xenoblade 1 Definitive Edition (Switch 2 Edition)"));
    CHECK(str_eq(g.product, "Xenoblade 1 Definitive Edition NS2 PC"));
    CHECK(str_eq(g.short_title, "Xenoblade 1"));
    CHECK_EQ(g.program_id, 0x0100FF500E34A000ull);
    CHECK(str_eq(g.version, "2.0.0"));
    CHECK_EQ(g.main_base, 0x7100000000ull);
    CHECK(g.platform == Platform::Switch2);
    // The Switch 2 Edition's own rate. The frame limiter holds the window at 60; the guest keeps
    // its measured real-time step (the timestep table in
    // core_registers_identity_and_play_defaults stays null).
    CHECK_EQ(g.present_interval_hz, 60);
    CHECK(str_eq(g.exe_name, "xc1_boot"));
    CHECK(str_eq(g.save_folder, "Xenoblade1NS2RecompPC"));
}

NXTEST(boot_defaults_keep_the_switch1_gob_order) {
    // The Switch 2 Edition runs the Switch 1 graphics stack, so block-linear textures keep the
    // Tegra X1 GOB byte order. The default must reach nxrt::init() through the title facts, not
    // only one boot body, and a player's ini or environment key must still be able to win.
    const nxrt::game::Info& g = core_info();
    REQUIRE(g.ini_defaults != nullptr);
    bool found = false;
    for (const nxrt::game::IniDefault* d = g.ini_defaults; d->section != nullptr; ++d) {
        if (str_eq(d->section, "nvn") && str_eq(d->key, "gob_switch1")) {
            found = true;
            CHECK(str_eq(d->value, "1"));
        }
    }
    CHECK(found);
}

NXTEST(boot_defaults_match_the_working_xb1_port) {
    // The title boots with the same coherency, light-list and raster configuration as the working
    // XC1DE port: the guest CPU rewrites dynamic pools while the replay reads them, its light-list
    // writers are not the XC2 shader set, and its one-sided terrain needs the no-flip front face.
    // Each value must be a title default, not a hard-coded runtime global, so a player's ini or
    // environment key still wins.
    struct Expected {
        const char* key;
        const char* value;
    };
    const Expected expected[] = {
        {"earlyz_fs", "auto"},
        {"mirror_capture", "auto"},
        {"snapshot_instances", "auto"},
        {"present_ahead", "auto"},
        {"mirror_gfx_storage_writeback", "0"},
        {"front_face_mode", "2"},
    };
    const nxrt::game::Info& g = core_info();
    REQUIRE(g.ini_defaults != nullptr);
    for (const Expected& e : expected) {
        bool found = false;
        for (const nxrt::game::IniDefault* d = g.ini_defaults; d->section != nullptr; ++d) {
            if (str_eq(d->section, "nvn") && str_eq(d->key, e.key)) {
                found = true;
                CHECK_MSG(str_eq(d->value, e.value), e.key);
            }
        }
        CHECK_MSG(found, e.key);
    }
}

NXTEST(core_registers_identity_and_play_defaults) {
    const nxrt::game::Info& g = core_info();
    CHECK_EQ(g.program_id, 0x0100FF500E34A000ull);
    // No frame-step sites: the title's own real-time step stays, so raising the present rate to
    // 60 changes how often frames are shown, not how fast the game runs.
    CHECK(g.timestep == nullptr);
    CHECK(g.probes == nullptr);
    CHECK(g.play == nullptr);
    CHECK(g.play_defaults != nullptr);   // the keyboard/mouse table; its content is checked by play_xc1_defaults
    CHECK(g.prompts == nullptr);
    CHECK(g.title_defaults != nullptr);
}

NXTEST(title_defaults_set_the_enforced_display_version) {
    const nxrt::game::Info& g = core_info();
    REQUIRE(g.title_defaults != nullptr);
    nxrt::services::TitleProfile profile;
    g.title_defaults(profile);
    CHECK(profile.display_version == "2.0.0");
    CHECK_EQ(profile.program_id, 0x0100FF500E34A000ull);

    // Without config or environment overrides the service profile answers the title's 2.0.0.
    std::string saved;
    const char* previous = std::getenv("NXRT_TITLE_DISPLAY_VERSION");
    if (previous) saved = previous;
    _putenv_s("NXRT_TITLE_DISPLAY_VERSION", "");
    nxrt::config_clear();
    nxrt::services::profile_reload();
    CHECK(nxrt::services::profile().display_version == "2.0.0");

    // An environment value from another title's base set replaces the title default because the
    // config layer resolves NXRT_TITLE_DISPLAY_VERSION above the title defaults. That makes
    // GetDisplayVersion disagree with the add-on's dlcver.bin ("2.0.0") and raises 2162-0102.
    _putenv_s("NXRT_TITLE_DISPLAY_VERSION", "3.0.1");
    nxrt::services::profile_reload();
    CHECK(nxrt::services::profile().display_version == "3.0.1");

    _putenv_s("NXRT_TITLE_DISPLAY_VERSION", saved.c_str());
    nxrt::config_clear();
    nxrt::services::profile_reload();
    CHECK(nxrt::services::profile().display_version == (saved.empty() ? "2.0.0" : saved));
}

NXTEST(languages_cover_the_definitive_edition_set) {
    const nxrt::game::Info& g = data_info();
    using nxrt::services::Language;
    auto has = [&](Language l) { return (g.languages & (1u << static_cast<uint32_t>(l))) != 0; };
    CHECK(has(Language::Japanese));
    CHECK(has(Language::BritishEnglish));
    CHECK(has(Language::French));
    CHECK(has(Language::German));
    CHECK(has(Language::Italian));
    CHECK(has(Language::Spanish));
    CHECK(has(Language::Korean));
    CHECK(has(Language::SimplifiedChinese));
    CHECK(has(Language::TraditionalChinese));
    CHECK(!has(Language::AmericanEnglish));
    CHECK(!has(Language::CanadianFrench));
    CHECK(!has(Language::LatinAmericanSpanish));
}
