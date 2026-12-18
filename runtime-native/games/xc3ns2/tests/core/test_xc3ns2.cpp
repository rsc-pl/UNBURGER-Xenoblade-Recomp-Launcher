// SPDX-License-Identifier: GPL-3.0-or-later
// Synthetic tests for the XC3 NS2 adapter (runtime-native/games/xc3ns2/). No game data is read:
// the facts asserted here are the ones the adapter records, and every input is a
// generated TitleProfile. They prove the adapter's decisions, not a game boot.
#include <cstring>

#include "xc3ns2_game.h"
#include "nxrt/game.h"
#include "nxrt/services.h"
#include "test_framework.h"

NXTEST_GROUP(xc3ns2)

namespace {

using nxrt::game::Platform;
using nxrt::games::xc3ns2::core_info;
using nxrt::games::xc3ns2::data_info;

bool str_eq(const char* a, const char* b) { return a != nullptr && b != nullptr && std::strcmp(a, b) == 0; }

// Restores the test process's registered game (test_main registers the core part at start-up).
struct GameGuard {
    const nxrt::game::Info* saved = nxrt::game::current();
    ~GameGuard() { nxrt::game::set_current(saved); }
};

}  // namespace

NXTEST(identity_matches_the_adapter_facts) {
    const nxrt::game::Info& g = data_info();
    CHECK(str_eq(g.id, "xc3ns2"));
    CHECK(str_eq(g.title, "Xenoblade 3 (Switch 2 Edition)"));
    CHECK(str_eq(g.product, "Xenoblade 3 NS2 PC"));
    CHECK(str_eq(g.short_title, "Xenoblade 3"));
    CHECK_EQ(g.program_id, 0x010074F013262000ull);
    CHECK(str_eq(g.version, "3.0.0"));
    CHECK_EQ(g.main_base, 0x7100000000ull);
    CHECK(g.platform == Platform::Switch2);
}

NXTEST(languages_exclude_american_english_and_latin_american_spanish) {
    const nxrt::game::Info& g = data_info();
    using nxrt::services::Language;
    auto has = [&](Language l) { return (g.languages & (1u << static_cast<uint32_t>(l))) != 0; };
    CHECK(!has(Language::AmericanEnglish));       // the game ships no en-US; the runtime maps it to en-GB
    CHECK(!has(Language::LatinAmericanSpanish));   // nor es-419; mapped to es
    CHECK(has(Language::Japanese));
    CHECK(has(Language::French));
    CHECK(has(Language::German));
    CHECK(has(Language::Italian));
    CHECK(has(Language::Spanish));
    CHECK(has(Language::Chinese));
    CHECK(has(Language::Korean));
    CHECK(has(Language::Taiwanese));
    CHECK(has(Language::BritishEnglish));
    CHECK(has(Language::SimplifiedChinese));
    CHECK(has(Language::TraditionalChinese));
    CHECK(!has(Language::Dutch));
    CHECK(!has(Language::Portuguese));
    CHECK(!has(Language::Russian));
}

NXTEST(file_names_and_native_executable) {
    const nxrt::game::Info& g = data_info();
    CHECK(str_eq(g.exe_name, "xc3_boot"));          // native target: no .exe
    CHECK(str_eq(g.setup_exe_name, "xc3_setup"));
    CHECK(str_eq(g.launcher_ini, "xc3ns2_launcher.ini"));
    CHECK(str_eq(g.game_ini, "xc3ns2.ini"));
    CHECK(str_eq(g.shader_pack, "shader_cache.xc3ns2shc"));
    CHECK(str_eq(g.save_folder, "Xenoblade3NS2RecompPC"));
    CHECK(str_eq(g.jc2_mouse_default, ""));
}

NXTEST(data_identity_alone_has_switch2_and_hudless_defaults) {
    const nxrt::game::Info& g = data_info();
    CHECK(g.platform == Platform::Switch2);
    CHECK_EQ(g.nvn_api_minor, 30);
    CHECK_EQ(g.present_interval_hz, 0);
    CHECK(g.frame_gen_hudless_default);
    CHECK(g.title_defaults == nullptr);   // the data part installs no title facts
}

NXTEST(core_title_defaults_match_main_npdm) {
    const nxrt::game::Info& g = core_info();
    CHECK(g.title_defaults != nullptr);
    nxrt::services::TitleProfile p;
    g.title_defaults(p);
    CHECK_EQ(p.program_id, data_info().program_id);
    CHECK_EQ(p.name, data_info().title);
    CHECK_EQ(p.display_version, data_info().version);
    CHECK_EQ(p.supported_languages, data_info().languages);
    CHECK_EQ(p.account_save_size, 0x4000000ull);
    CHECK_EQ(p.account_save_journal, 0x4000000ull);
    CHECK_EQ(p.device_save_size, 0x4000000ull);
    CHECK_EQ(p.device_save_journal, 0x4000000ull);
    CHECK_EQ(p.main_thread_stack, 0x100000ull);
    CHECK_EQ(p.main_thread_priority, 44);
    CHECK_EQ(p.main_thread_core, 0);
    CHECK_EQ(p.system_resource_size, 0x6000000ull);   // VAMM path, unlike XC2 3.0.1 (0)
    CHECK_EQ(p.firmware, "20.0.0");
    CHECK_EQ(p.user_uid_hi, 0x1ull);
    CHECK_EQ(p.user_uid_lo, 0x5843334e53325263ull);
}

NXTEST(core_boot_ini_defaults_cover_the_fault_settings) {
    // The title's boot defaults (game::Info::ini_defaults): applied by nxrt::init() only when the ini file and environment leave
    // the key unset, so a player's setting always wins. They exist for values whose absence produced a rendering or pacing fault,
    // not for preferences, so each one is asserted here.
    const nxrt::game::Info& g = core_info();
    CHECK(g.ini_defaults != nullptr);
    auto find = [&](const char* section, const char* key) -> const char* {
        for (const nxrt::game::IniDefault* d = g.ini_defaults; d->section; ++d)
            if (!std::strcmp(d->section, section) && !std::strcmp(d->key, key)) return d->value;
        return nullptr;
    };
    CHECK(str_eq(find("nvn", "present_ahead"), "auto"));      // NVIDIA leads by one frame; other vendors wait for the present
    CHECK(g.present_ahead_auto_nvidia_only);                  // the title permits the lead only on NVIDIA (the live-read race)
    CHECK(str_eq(find("nvn", "earlyz_fs"), "auto"));          // every fragment shader: the format gate selects the list writers
    CHECK(str_eq(find("nvn", "mirror_capture"), "auto"));     // whole-pool copies when the card's budget holds them
    CHECK(str_eq(find("nvn", "snapshot_instances"), "auto")); // the instanced streams already read the captured copy
    CHECK(str_eq(find("nvn", "mirror_gfx_storage_writeback"), "0")); // effect state stays in the capture copy
    CHECK(str_eq(find("media", "video_decoder_threads"), "2")); // four decoder threads do not take the replay thread's cores
    CHECK(str_eq(find("upscale", "render_quality"), "native")); // the scene at the output size, not the 720p base
#ifndef _WIN32
    CHECK(str_eq(find("nvn", "pipeline_cache_save"), "true"));  // Linux Mesa: keep prepared/prewarmed pipelines across runs
#endif
    CHECK_EQ(g.pool_mirror_igpu_mb, 2048u);                    // whole-pool copies on a >=16 GiB shared-memory GPU
}

NXTEST(core_inherits_data_and_enables_the_host_movie_decoder) {
    const nxrt::game::Info& core = core_info();
    const nxrt::game::Info& data = data_info();
    CHECK_EQ(core.program_id, data.program_id);
    CHECK(core.platform == data.platform);
    CHECK_EQ(core.languages, data.languages);
    CHECK(core.movie_video_decoder);
    CHECK(str_eq(core.exe_name, "xc3_boot"));
}

NXTEST(data_and_core_register_the_expected_singleton) {
    GameGuard guard;
    nxrt_register_game_xc3ns2_data();
    CHECK(nxrt::game::current() == &data_info());
    nxrt_register_game_xc3ns2_core();
    CHECK(nxrt::game::current() == &core_info());
}
