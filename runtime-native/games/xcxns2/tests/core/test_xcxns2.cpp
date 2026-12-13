// SPDX-License-Identifier: GPL-3.0-or-later
// Synthetic tests for the XBX NS2 identity adapter. No game data is read: the facts asserted here
// are the ones the adapter records, and every input is a generated TitleProfile. They prove the
// adapter's decisions, not a game boot.
#include <cstring>

#include "xcxns2_game.h"
#include "nxrt/game.h"
#include "nxrt/services.h"
#include "test_framework.h"

NXTEST_GROUP(xcxns2)

namespace {

using nxrt::game::Platform;
using nxrt::games::xcxns2::core_info;
using nxrt::games::xcxns2::data_info;

bool str_eq(const char* a, const char* b) { return a != nullptr && b != nullptr && std::strcmp(a, b) == 0; }

// Restores the test process's registered game (test_main registers the core part at start-up).
struct GameGuard {
    const nxrt::game::Info* saved = nxrt::game::current();
    ~GameGuard() { nxrt::game::set_current(saved); }
};

const char* table_value(const nxrt::game::IniDefault* table, const char* section, const char* key) {
    if (!table) return nullptr;
    for (const nxrt::game::IniDefault* d = table; d->section != nullptr; ++d)
        if (std::strcmp(d->section, section) == 0 && std::strcmp(d->key, key) == 0) return d->value;
    return nullptr;
}

bool table_has_key(const nxrt::game::IniDefault* table, const char* section, const char* key) {
    return table_value(table, section, key) != nullptr;
}

}  // namespace

NXTEST(identity_matches_the_recorded_facts) {
    const nxrt::game::Info& g = data_info();
    CHECK(str_eq(g.id, "xcxns2"));
    CHECK(str_eq(g.title, "Xenoblade Chronicles X: Definitive Edition (Switch 2 Edition)"));
    CHECK(str_eq(g.product, "Xenoblade X NS2 PC"));
    CHECK(str_eq(g.short_title, "Xenoblade X"));
    CHECK_EQ(g.program_id, 0x0100453019AA8000ull);
    CHECK(str_eq(g.version, "2.0.0"));
    CHECK_EQ(g.main_base, 0x7100000000ull);
    CHECK(g.platform == Platform::Switch2);
    CHECK_EQ(g.present_interval_hz, 60);
    CHECK(str_eq(g.exe_name, "xcx_boot"));
    CHECK(str_eq(g.game_ini, "nxrt.ini"));
    CHECK(str_eq(g.save_folder, "XenobladeXNS2RecompPC"));
}

NXTEST(languages_cover_the_nine_text_languages) {
    const nxrt::game::Info& g = data_info();
    using nxrt::services::Language;
    auto has = [&](Language l) { return (g.languages & (1u << static_cast<uint32_t>(l))) != 0; };
    CHECK(has(Language::Japanese));
    CHECK(has(Language::AmericanEnglish));
    CHECK(has(Language::French));
    CHECK(has(Language::German));
    CHECK(has(Language::Italian));
    CHECK(has(Language::Spanish));
    CHECK(has(Language::Korean));
    CHECK(has(Language::BritishEnglish));
    CHECK(has(Language::CanadianFrench));
    CHECK(has(Language::LatinAmericanSpanish));
    CHECK(has(Language::SimplifiedChinese));
    CHECK(has(Language::TraditionalChinese));
    CHECK(!has(Language::Dutch));
    CHECK(!has(Language::Portuguese));
    CHECK(!has(Language::Russian));
}

NXTEST(data_carries_the_only_defaults_table) {
    // The boot defaults must reach nxrt::init() through the title facts, and the core part must not
    // replace the table with a second, partial one. This is the single-authority contract: one
    // table in the data part, inherited by the core part.
    const nxrt::game::Info& data = data_info();
    const nxrt::game::Info& core = core_info();
    REQUIRE(data.ini_defaults != nullptr);
    CHECK(core.ini_defaults == data.ini_defaults);
}

NXTEST(boot_defaults_match_the_xcx_render_facts) {
    const nxrt::game::Info& g = core_info();
    REQUIRE(g.ini_defaults != nullptr);
    CHECK(str_eq(table_value(g.ini_defaults, "nvn", "gob_switch1"), "1"));
    CHECK(str_eq(table_value(g.ini_defaults, "nvn", "front_face_mode"), "2"));
    CHECK(str_eq(table_value(g.ini_defaults, "nvn", "mirror_capture"), "auto"));
    CHECK(str_eq(table_value(g.ini_defaults, "nvn", "snapshot_instances"), "auto"));
    CHECK(str_eq(table_value(g.ini_defaults, "nvn", "present_ahead"), "auto"));
#ifndef _WIN32
    CHECK(str_eq(table_value(g.ini_defaults, "nvn", "pipeline_cache_save"), "true"));
#endif
    // The present rate is a title fact, not a second ini row: one authority for the cadence.
    CHECK(!table_has_key(g.ini_defaults, "nvn", "present_interval_hz"));
}

NXTEST(boot_defaults_stay_thin) {
    // A default earns its place only with an XBX-specific fault it prevents. These are the tuning
    // keys of the other titles; none has been verified for this game, so a new one must be added
    // with its own evidence, not carried over.
    const nxrt::game::Info& g = core_info();
    REQUIRE(g.ini_defaults != nullptr);
    static const char* const absent[] = {
        "earlyz_fs", "mirror_gfx_storage_writeback", "acquire_wait", "pool_import_granule_mb",
        "pool_import_chunk_mb", "pool_mirror_mb", "video_decoder_threads",
    };
    for (const char* key : absent) CHECK_MSG(!table_has_key(g.ini_defaults, "nvn", key), key);
    // No duplicated (section, key) row: a later duplicate would shadow the first without warning.
    for (const nxrt::game::IniDefault* a = g.ini_defaults; a->section != nullptr; ++a) {
        int seen = 0;
        for (const nxrt::game::IniDefault* b = g.ini_defaults; b->section != nullptr; ++b)
            if (std::strcmp(a->section, b->section) == 0 && std::strcmp(a->key, b->key) == 0) ++seen;
        CHECK_MSG(seen == 1, a->key);
    }
}

NXTEST(data_identity_alone_has_switch2_and_hudless_defaults) {
    const nxrt::game::Info& g = data_info();
    CHECK(g.platform == Platform::Switch2);
    CHECK_EQ(g.nvn_api_minor, 30);
    CHECK_EQ(g.present_interval_hz, 60);
    CHECK(g.frame_gen_hudless_default);
    CHECK(g.title_defaults == nullptr);   // the data part installs no title facts
}

NXTEST(core_title_defaults_match_the_recorded_npdm) {
    const nxrt::game::Info& g = core_info();
    CHECK(g.title_defaults != nullptr);
    nxrt::services::TitleProfile p;
    g.title_defaults(p);
    CHECK_EQ(p.program_id, data_info().program_id);
    CHECK_EQ(p.name, data_info().title);
    CHECK_EQ(p.display_version, data_info().version);
    CHECK_EQ(p.supported_languages, data_info().languages);
    // control.nacp has not been read: the save sizes stay neutral, not at another title's value.
    CHECK_EQ(p.account_save_size, 0ull);
    CHECK_EQ(p.account_save_journal, 0ull);
    CHECK_EQ(p.device_save_size, 0ull);
    CHECK_EQ(p.device_save_journal, 0ull);
    CHECK_EQ(p.main_thread_stack, 0x100000ull);
    CHECK_EQ(p.main_thread_priority, 44);
    CHECK_EQ(p.main_thread_core, 0);
    CHECK_EQ(p.system_resource_size, 0x6000000ull);   // the VAMM path
    CHECK_EQ(p.firmware, "20.0.0");
    CHECK_EQ(p.user_uid_hi, 0x1ull);
    CHECK_EQ(p.user_uid_lo, 0x5843584e53325263ull);
}

NXTEST(core_inherits_data_and_registers_only_verified_tables) {
    const nxrt::game::Info& core = core_info();
    const nxrt::game::Info& data = data_info();
    CHECK_EQ(core.program_id, data.program_id);
    CHECK(core.platform == data.platform);
    CHECK_EQ(core.languages, data.languages);
    CHECK(core.movie_video_decoder);
    CHECK(core.title_defaults != nullptr);
    CHECK(core.play_defaults != nullptr);
    CHECK(core.ini_defaults == data.ini_defaults);
    // No verified frame boundary, scene site, probe or prompt table for this title.
    CHECK(core.timestep == nullptr);
    CHECK(core.probes == nullptr);
    CHECK(core.play == nullptr);
    CHECK(core.prompts == nullptr);
}

NXTEST(data_and_core_register_the_expected_singleton) {
    GameGuard guard;
    nxrt_register_game_xcxns2_data();
    CHECK(nxrt::game::current() == &data_info());
    nxrt_register_game_xcxns2_core();
    CHECK(nxrt::game::current() == &core_info());
}
