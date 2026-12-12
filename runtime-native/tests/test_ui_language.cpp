// SPDX-License-Identifier: GPL-3.0-or-later
// nxrt::ui::language(): controls.ini [fps] menu_lang is the runtime interface language, the host
// locale is the fallback when the key is absent, and the title's [system] language slot never
// selects it. The live consumer is covered by the gfx group xc2_nav_ui_language.
//
// The accessor is called per frame by the navigation overlay, so the cases below also pin the
// cache contract: repeated calls do no filesystem work at all, a changed controls.ini is still
// picked up (live F1 switch), and the host locale is clamped to a language the chrome ships.
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <string>
#include <system_error>
#include <utility>

#include "test_framework.h"

#include "nxrt/config.h"
#include "nxrt/game.h"
#include "nxrt/services.h"
#include "nxrt/ui_language.h"

NXTEST_GROUP(ui_language)

namespace {

namespace fs = std::filesystem;
using nxrt::services::Language;

struct TempDir {
    fs::path path;
    TempDir() = default;
    TempDir(const TempDir&) = delete;
    TempDir& operator=(const TempDir&) = delete;
    TempDir(TempDir&& other) noexcept : path(std::move(other.path)) { other.path.clear(); }
    TempDir& operator=(TempDir&&) = delete;
    ~TempDir() {
        std::error_code ec;
        fs::remove_all(path, ec);
    }
};

// A unique controls.ini per case: the accessor caches per path, so reusing one path across cases in
// a single process would compare against the previous case's stamp.
fs::path fresh_controls(TempDir& dir, const char* name, const std::string& menu_lang) {
    dir.path = fs::temp_directory_path() / name;
    std::error_code ec;
    fs::remove_all(dir.path, ec);
    fs::create_directories(dir.path, ec);
    const fs::path path = dir.path / "controls.ini";
    std::ofstream out(path);
    out << "[fps]\n";
    if (!menu_lang.empty()) out << "menu_lang = " << menu_lang << "\n";
    return path;
}

void pin_host_locale(const char* value) {
#ifdef _WIN32
    (void)value;
#else
    setenv("LC_ALL", value, 1);
    nxrt::ui::invalidate();
#endif
}

}  // namespace

NXTEST(menu_lang_maps_to_zh_and_en) {
    TempDir dir;
    const fs::path controls = fresh_controls(dir, "nxrt_ui_language_zh_en", "en");
    REQUIRE(!controls.empty());
    nxrt::config_set("play", "controls", controls.string().c_str());
    nxrt::ui::invalidate();
    CHECK_EQ(nxrt::ui::configured_code(), std::string("en"));
    CHECK_EQ(nxrt::ui::language(), Language::AmericanEnglish);

    {
        std::ofstream out(controls, std::ios::trunc);
        out << "[fps]\nmenu_lang = zh\n";
    }
    nxrt::ui::invalidate();
    CHECK_EQ(nxrt::ui::configured_code(), std::string("zh"));
    CHECK_EQ(nxrt::ui::language(), Language::SimplifiedChinese);
}

NXTEST(absent_key_uses_host_locale) {
#ifdef _WIN32
    nxtest::skip("the host UI language is the Windows display language, not an environment variable");
    return;
#else
    TempDir dir;
    const fs::path controls = fresh_controls(dir, "nxrt_ui_language_host", "");
    REQUIRE(!controls.empty());
    nxrt::config_set("play", "controls", controls.string().c_str());
    pin_host_locale("en_US.UTF-8");
    CHECK_EQ(nxrt::ui::configured_code(), std::string(""));
    CHECK_EQ(nxrt::ui::language(), Language::AmericanEnglish);
#endif
}

NXTEST(independent_of_game_language_slot) {
    TempDir dir;
    const fs::path controls = fresh_controls(dir, "nxrt_ui_language_slot", "en");
    REQUIRE(!controls.empty());
    nxrt::config_set("play", "controls", controls.string().c_str());
    nxrt::config_set("title", "supported_languages", "Japanese");
    nxrt::config_set("system", "language", "Japanese");
    nxrt::services::profile_reload();
    nxrt::ui::invalidate();

    CHECK_EQ(nxrt::services::profile().language, Language::Japanese);   // the game slot
    CHECK_EQ(nxrt::ui::language(), Language::AmericanEnglish);          // the chrome language
}

// --- cache: repeated calls must not touch the filesystem ---------------------------------------

// The accessor is called from per-frame HUD code, so a read (or even a stat) per call would be
// per-frame file I/O. After the first resolution, thousands of calls must add zero file reads and
// zero metadata checks inside the revalidation window.
NXTEST(repeated_calls_do_no_file_io) {
    nxrt::ui::invalidate();
    nxrt::ui::set_revalidate_ms(2000);   // window long enough that the loop stays inside it
    TempDir dir;
    const fs::path controls = fresh_controls(dir, "nxrt_ui_language_cache", "zh");
    REQUIRE(!controls.empty());
    nxrt::config_set("play", "controls", controls.string().c_str());
    nxrt::ui::invalidate();

    REQUIRE(nxrt::ui::language() == Language::SimplifiedChinese);   // first call fills the cache
    nxrt::ui::reset_cache_stats();
    bool stable = true;
    for (int i = 0; i < 10000; ++i) {
        if (nxrt::ui::language() != Language::SimplifiedChinese) {
            stable = false;
            break;
        }
    }
    CHECK(stable);
    const nxrt::ui::CacheStats st = nxrt::ui::cache_stats();
    CHECK_EQ(st.file_reads, 0ull);
    CHECK_EQ(st.stamp_checks, 0ull);      // not even a metadata query inside the window
    CHECK_EQ(st.hits, 10000ull);
    nxrt::ui::set_revalidate_ms(100);
    nxrt::ui::invalidate();
}

// ... and once the window has elapsed, a metadata check happens - but the ini is not re-read while
// the stamp is unchanged.
NXTEST(stamp_check_does_not_reread_an_unchanged_file) {
    nxrt::ui::invalidate();
    nxrt::ui::set_revalidate_ms(0);   // every call is allowed to check: the worst case
    TempDir dir;
    const fs::path controls = fresh_controls(dir, "nxrt_ui_language_stamp", "en");
    REQUIRE(!controls.empty());
    nxrt::config_set("play", "controls", controls.string().c_str());
    nxrt::ui::invalidate();

    REQUIRE(nxrt::ui::language() == Language::AmericanEnglish);
    nxrt::ui::reset_cache_stats();
    for (int i = 0; i < 100; ++i) CHECK_EQ(nxrt::ui::language(), Language::AmericanEnglish);
    const nxrt::ui::CacheStats st = nxrt::ui::cache_stats();
    CHECK_EQ(st.file_reads, 0ull);            // unchanged stamp: the ini is not opened again
    CHECK_EQ(st.stamp_checks, 100ull);        // one metadata query per call at window 0
    nxrt::ui::set_revalidate_ms(100);
    nxrt::ui::invalidate();
}

// --- live F1 switch: the changed file is picked up without invalidate() ------------------------

// The player changes the menu language in F1, which rewrites controls.ini (save_settings writes a
// temp file and renames it over the target). The next calls past the revalidation window must
// report the new language - no restart, no explicit invalidation, no rebuilt callbacks.
NXTEST(menu_lang_change_is_live_without_invalidate) {
    nxrt::ui::invalidate();
    nxrt::ui::set_revalidate_ms(0);   // no artificial delay in the test
    TempDir dir;
    const fs::path controls = fresh_controls(dir, "nxrt_ui_language_live", "en");
    REQUIRE(!controls.empty());
    nxrt::config_set("play", "controls", controls.string().c_str());
    nxrt::ui::invalidate();

    REQUIRE(nxrt::ui::language() == Language::AmericanEnglish);

    // The rename-over-the-target write play_config.cpp performs.
    const fs::path tmp = controls.string() + ".tmp";
    {
        std::ofstream out(tmp);
        out << "[fps]\nmenu_lang = zh\n";
    }
    std::error_code ec;
    fs::rename(tmp, controls, ec);
    REQUIRE(!ec);
    nxrt::ui::reset_cache_stats();
    CHECK_EQ(nxrt::ui::language(), Language::SimplifiedChinese);   // picked up by the stamp
    CHECK(nxrt::ui::cache_stats().file_reads >= 1ull);             // ... because it was re-read

    // ... and back again, so the cache is not a one-way latch.
    fs::remove(controls);
    {
        std::ofstream out(controls);
        out << "[fps]\nmenu_lang = en\n";
    }
    CHECK_EQ(nxrt::ui::language(), Language::AmericanEnglish);
    nxrt::ui::set_revalidate_ms(100);
    nxrt::ui::invalidate();
}

// invalidate() is the explicit hook: the very next call re-reads, even inside the window.
NXTEST(invalidate_forces_a_revalidation) {
    nxrt::ui::invalidate();
    nxrt::ui::set_revalidate_ms(10000);   // the window would otherwise hide the change
    TempDir dir;
    const fs::path controls = fresh_controls(dir, "nxrt_ui_language_invalidate", "zh");
    REQUIRE(!controls.empty());
    nxrt::config_set("play", "controls", controls.string().c_str());
    nxrt::ui::invalidate();
    REQUIRE(nxrt::ui::language() == Language::SimplifiedChinese);

    {
        std::ofstream out(controls, std::ios::trunc);
        out << "[fps]\nmenu_lang = en\n";
    }
    CHECK_EQ(nxrt::ui::language(), Language::SimplifiedChinese);   // still inside the window
    nxrt::ui::invalidate();
    CHECK_EQ(nxrt::ui::language(), Language::AmericanEnglish);      // the hook wins
    nxrt::ui::set_revalidate_ms(100);
    nxrt::ui::invalidate();
}

// A missing controls.ini is cached as well: no key, host locale, and no stat per frame.
NXTEST(absent_file_is_cached_too) {
    nxrt::ui::invalidate();
    nxrt::ui::set_revalidate_ms(2000);
    TempDir dir;
    dir.path = fs::temp_directory_path() / "nxrt_ui_language_missing";
    std::error_code ec;
    fs::remove_all(dir.path, ec);   // the file must not exist
    nxrt::config_set("play", "controls", (dir.path / "controls.ini").string().c_str());
#ifdef _WIN32
    CHECK_EQ(nxrt::ui::configured_code(), std::string(""));
#else
    pin_host_locale("en_US.UTF-8");
    CHECK_EQ(nxrt::ui::configured_code(), std::string(""));
    CHECK_EQ(nxrt::ui::language(), Language::AmericanEnglish);
    nxrt::ui::reset_cache_stats();
    for (int i = 0; i < 1000; ++i) CHECK_EQ(nxrt::ui::language(), Language::AmericanEnglish);
    CHECK_EQ(nxrt::ui::cache_stats().file_reads, 0ull);
    CHECK_EQ(nxrt::ui::cache_stats().stamp_checks, 0ull);
#endif
    nxrt::ui::set_revalidate_ms(100);
    nxrt::ui::invalidate();
}

// --- host-locale fallback: only languages the chrome ships ------------------------------------

// Unsupported host locales must fall back to English inside language(), not at a consumer's
// default. Russian, Dutch and Brazilian Portuguese are real Switch languages with no chrome table.
// A supported host locale must still pass through unchanged, so the clamp is not a blanket
// "everything but zh/en becomes English".
NXTEST(unsupported_host_locale_falls_back_to_english) {
#ifdef _WIN32
    nxtest::skip("the host UI language is the Windows display language, not an environment variable");
    return;
#else
    TempDir dir;
    const fs::path controls = fresh_controls(dir, "nxrt_ui_language_unsupported", "");
    REQUIRE(!controls.empty());
    nxrt::config_set("play", "controls", controls.string().c_str());

    struct Case {
        const char* lc_all;
        Language want;
    };
    const Case cases[] = {
        {"ru_RU.UTF-8", Language::AmericanEnglish},        // Russian: no chrome table
        {"nl_NL.UTF-8", Language::AmericanEnglish},        // Dutch: no chrome table
        {"pt_BR.UTF-8", Language::AmericanEnglish},        // BrazilianPortuguese: no chrome table
        {"de_DE.UTF-8", Language::German},                 // supported: passes through
        {"fr_FR.UTF-8", Language::French},                 // supported: passes through
        {"ja_JP.UTF-8", Language::Japanese},               // supported: passes through
        {"zh_CN.UTF-8", Language::SimplifiedChinese},      // supported: passes through
        {"en_GB.UTF-8", Language::BritishEnglish},         // an English variant; kNavEn draws it
    };
    for (const Case& c : cases) {
        pin_host_locale(c.lc_all);
        CHECK_EQ(nxrt::ui::language(), c.want);
        CHECK_EQ(nxrt::ui::configured_code(), std::string(""));
    }
    pin_host_locale("en_US.UTF-8");
    nxrt::ui::invalidate();
#endif
}

// An explicit F1 choice is never clamped: [fps] menu_lang always wins over the host locale, and it
// is never overridden by an unsupported host locale.
NXTEST(explicit_menu_lang_beats_unsupported_host) {
#ifndef _WIN32
    TempDir dir;
    const fs::path controls = fresh_controls(dir, "nxrt_ui_language_explicit", "zh");
    REQUIRE(!controls.empty());
    nxrt::config_set("play", "controls", controls.string().c_str());
    pin_host_locale("ru_RU.UTF-8");
    CHECK_EQ(nxrt::ui::configured_code(), std::string("zh"));
    CHECK_EQ(nxrt::ui::language(), Language::SimplifiedChinese);
    pin_host_locale("en_US.UTF-8");
    nxrt::ui::invalidate();
#else
    nxtest::skip("the host UI language is the Windows display language, not an environment variable");
#endif
}

// ---- English terminology ----------------------------------------------------------------------
// The variant is the explicit per-launch contract ([ui] terminology / NXRT_UI_TERMINOLOGY), else the
// effective installed translation, else standard English. It is independent of the menu language
// and of the game's [system] language slot in both directions.

namespace {

// Every input the terminology answer reads, back to the default state for the next case.
void reset_terminology_inputs() {
    nxrt::config_set("ui", "terminology", "");
    nxrt::config_set("fs", "mods", "mods");
    nxrt::config_set("mods", "disabled", "");
    nxrt::config_set("mods", "pending_rebuild", "");
    nxrt::ui::invalidate();
}

std::string as_string(const char* s) { return s ? std::string(s) : std::string(); }

}  // namespace

NXTEST(terminology_follows_effective_installed_translation) {
    TempDir dir;
    const fs::path mods = fs::temp_directory_path() / "nxrt_ui_terminology_mods";
    std::error_code ec;
    fs::remove_all(mods, ec);
    fs::create_directories(mods / "UNBURGER" / "romfs" / "ub", ec);
    REQUIRE(!ec);
    {
        std::ofstream out(mods / "UNBURGER" / "romfs" / "ub" / "common_ms.bdat");
        out << "x";
    }
    nxrt::config_set("fs", "mods", mods.string().c_str());
    nxrt::config_set("ui", "terminology", "");
    nxrt::config_set("mods", "disabled", "");
    nxrt::config_set("mods", "pending_rebuild", "");
    nxrt::ui::invalidate();
    CHECK(nxrt::ui::english_terminology() == nxrt::ui::EnglishTerminology::Unburger);

    // A disabled translation stays installed but is not effective.
    nxrt::config_set("mods", "disabled", "UNBURGER");
    nxrt::ui::invalidate();
    CHECK(nxrt::ui::english_terminology() == nxrt::ui::EnglishTerminology::Standard);

    // A translation selected but not yet applied by Setup is not effective either.
    nxrt::config_set("mods", "disabled", "");
    nxrt::config_set("mods", "pending_rebuild", "UNBURGER");
    nxrt::ui::invalidate();
    CHECK(nxrt::ui::english_terminology() == nxrt::ui::EnglishTerminology::Standard);

    // The whole-set pending flag holds every mod, not only a named folder.
    nxrt::config_set("mods", "pending_rebuild", "1");
    nxrt::ui::invalidate();
    CHECK(nxrt::ui::english_terminology() == nxrt::ui::EnglishTerminology::Standard);

    // Cleared by Setup: the effective translation is visible again.
    nxrt::config_set("mods", "pending_rebuild", "");
    nxrt::ui::invalidate();
    CHECK(nxrt::ui::english_terminology() == nxrt::ui::EnglishTerminology::Unburger);

    // A folder with the right name but no romfs tree applies no files, so it is not the translation.
    TempDir empty;
    empty.path = fs::temp_directory_path() / "nxrt_ui_terminology_empty";
    fs::remove_all(empty.path, ec);
    fs::create_directories(empty.path / "UNBURGER", ec);
    REQUIRE(!ec);
    nxrt::config_set("fs", "mods", empty.path.string().c_str());
    nxrt::ui::invalidate();
    CHECK(nxrt::ui::english_terminology() == nxrt::ui::EnglishTerminology::Standard);

    // The mod folder absent entirely: the stock English install.
    nxrt::config_set("fs", "mods", "");
    nxrt::ui::invalidate();
    CHECK(nxrt::ui::english_terminology() == nxrt::ui::EnglishTerminology::Standard);

    reset_terminology_inputs();
    fs::remove_all(mods, ec);
}

NXTEST(terminology_explicit_contract_beats_detection) {
    reset_terminology_inputs();

    // Forced on with no mod installed (a synthetic fixture for both variants on the same runtime).
    nxrt::config_set("ui", "terminology", "unburger");
    nxrt::ui::invalidate();
    CHECK(nxrt::ui::english_terminology() == nxrt::ui::EnglishTerminology::Unburger);

    // Forced off with the translation installed.
    TempDir dir;
    const fs::path mods = fs::temp_directory_path() / "nxrt_ui_terminology_forced";
    std::error_code ec;
    fs::remove_all(mods, ec);
    fs::create_directories(mods / "UNBURGER" / "romfs", ec);
    REQUIRE(!ec);
    nxrt::config_set("fs", "mods", mods.string().c_str());
    nxrt::config_set("ui", "terminology", "standard");
    nxrt::ui::invalidate();
    CHECK(nxrt::ui::english_terminology() == nxrt::ui::EnglishTerminology::Standard);

    // The environment form is the same contract and wins over the ini key.
#ifndef _WIN32
    nxrt::config_set("ui", "terminology", "standard");
    setenv("NXRT_UI_TERMINOLOGY", "unburger", 1);
    nxrt::ui::invalidate();
    CHECK(nxrt::ui::english_terminology() == nxrt::ui::EnglishTerminology::Unburger);
    unsetenv("NXRT_UI_TERMINOLOGY");
    nxrt::ui::invalidate();
    CHECK(nxrt::ui::english_terminology() == nxrt::ui::EnglishTerminology::Standard);
#endif

    reset_terminology_inputs();
    fs::remove_all(mods, ec);
}

NXTEST(catalog_provides_both_variants_without_touching_stored_values) {
    // The stored identity is the same in both variants; only the text changes.
    const std::string label_key = nxrt::ui::wardrobe_catalog_key("wardrobe_pyra", nullptr);
    const std::string outfit_key = nxrt::ui::wardrobe_catalog_key("wardrobe_pyra", "disguised");
    CHECK_EQ(label_key, std::string("xc2.wardrobe.pyra.label"));
    CHECK_EQ(outfit_key, std::string("xc2.wardrobe.pyra.disguised"));
    CHECK_EQ(nxrt::ui::wardrobe_catalog_key("blade_x", nullptr), std::string(""));
    CHECK_EQ(nxrt::ui::wardrobe_catalog_key("wardrobe_pyra", "mod:anything"),
             std::string("xc2.wardrobe.pyra.mod:anything"));

    nxrt::config_set("ui", "terminology", "standard");
    nxrt::ui::invalidate();
    CHECK_EQ(as_string(nxrt::ui::term_en(label_key.c_str(), "Pyra")), std::string("Pyra"));
    CHECK_EQ(as_string(nxrt::ui::term_en(outfit_key.c_str(), "Disguised")), std::string("Disguised"));
    CHECK_EQ(as_string(nxrt::ui::term_zh(label_key.c_str(), "焰")), std::string("焰"));   // no override: game name

    nxrt::config_set("ui", "terminology", "unburger");
    nxrt::ui::invalidate();
    CHECK_EQ(as_string(nxrt::ui::term_en(label_key.c_str(), "Pyra")), std::string("Homura"));
    CHECK_EQ(as_string(nxrt::ui::term_en(outfit_key.c_str(), "Disguised")),
             std::string("Homura in Eared Poncho"));
    CHECK_EQ(as_string(nxrt::ui::term_en("xc2.wardrobe.pyra.blue_sky", "Blue Sky")),
             std::string("Blue Sky Homura"));
    CHECK_EQ(as_string(nxrt::ui::term_en("xc2.wardrobe.pyra.unknown", "Unknown")), std::string("Unknown"));
    // The extra-character rows use the UNBURGER character table verbatim: the UNBURGER column of
    // docs/CHARACTER_NAMES.md in rsc-pl/Xenoblade-2-Unburger. Row keys follow the stored
    // wardrobe_<key>; the displayed text is the table's UNBURGER column.
    struct ExtraRow {
        const char* key;
        const char* standard;
        const char* unburger;
    };
    const ExtraRow extra_rows[] = {
        {"xc2.wardrobe.roc.label", "Roc", "Suzaku"},
        {"xc2.wardrobe.aegaeon.label", "Aegaeon", "Wadatsumi"},
        {"xc2.wardrobe.godfrey.label", "Godfrey", "Guren"},
        {"xc2.wardrobe.wulfric.label", "Wulfric", "Jikarao"},
        {"xc2.wardrobe.perceval.label", "Perceval", "Vasara"},
        {"xc2.wardrobe.vale.label", "Vale", "Mei"},
        {"xc2.wardrobe.agate.label", "Agate", "Menou"},
        {"xc2.wardrobe.gorg.label", "Gorg", "Yuuou"},
        {"xc2.wardrobe.boreas.label", "Boreas", "Idaten"},
        {"xc2.wardrobe.dagas.label", "Dagas", "Kubira"},
        {"xc2.wardrobe.kasandra.label", "Kasandra", "Kasane"},
        {"xc2.wardrobe.praxis.label", "Praxis", "Mikumari"},
        {"xc2.wardrobe.theory.label", "Theory", "Seori"},
        {"xc2.wardrobe.perun.label", "Perun", "Tokiha"},
        {"xc2.wardrobe.kora.label", "Kora", "Zakuro"},
        {"xc2.wardrobe.ursula.label", "Ursula", "Nanakoori"},
        {"xc2.wardrobe.nim.label", "Nim", "Uka"},
        {"xc2.wardrobe.sheba.label", "Sheba", "Rinne"},
        {"xc2.wardrobe.vess.label", "Vess", "Musubi"},
        {"xc2.wardrobe.adenine.label", "Adenine", "Shiki"},
        {"xc2.wardrobe.electra.label", "Electra", "Raiko"},
        {"xc2.wardrobe.zenobia.label", "Zenobia", "Yaegiri"},
        {"xc2.wardrobe.finch.label", "Finch", "Ibuki"},
        {"xc2.wardrobe.floren.label", "Floren", "Hotaru"},
        {"xc2.wardrobe.kosmos.label", "KOS-MOS", "KOS-MOS Re:"},
        {"xc2.wardrobe.herald.label", "Herald", "Ten'i"},
        {"xc2.wardrobe.dahlia.label", "Dahlia", "Tsuki"},
        {"xc2.wardrobe.sever.label", "Sever", "Zantetsu"},
        {"xc2.wardrobe.akhos.label", "Akhos", "Yoshitsune"},
        {"xc2.wardrobe.patroka.label", "Patroka", "Benkei"},
        {"xc2.wardrobe.mikhail.label", "Mikhail", "Satahiko"},
        {"xc2.wardrobe.obrona.label", "Obrona", "Kamui"},
        {"xc2.wardrobe.perdido.label", "Perdido", "Ragou"},
        {"xc2.wardrobe.cressidus.label", "Cressidus", "Ootsuchi"},
        {"xc2.wardrobe.telos.label", "T-elos", "T-elos Re:"},
        {"xc2.wardrobe.poppibuster.label", "Poppibuster", "Hanabuster"},
        {"xc2.wardrobe.fiora.label", "Fiora", "Fiorung"},
        {"xc2.wardrobe.corvin.label", "Corvin", "Kamuya"},
        {"xc2.wardrobe.crossette.label", "Crossette", "Hibana"},
    };
    for (const ExtraRow& r : extra_rows)
        CHECK_EQ(as_string(nxrt::ui::term_en(r.key, r.standard)), std::string(r.unburger));
    // Names the translation keeps are not rows: the caller's text stays.
    for (const char* key : {"xc2.wardrobe.vandham.label", "xc2.wardrobe.pneuma.label",
                            "xc2.wardrobe.azami.label", "xc2.wardrobe.newt.label",
                            "xc2.wardrobe.shulk.label", "xc2.wardrobe.elma.label"}) {
        CHECK(!nxrt::ui::term_known(key));
    }
    CHECK_EQ(as_string(nxrt::ui::term_en("xc2.wardrobe.vandham.label", "Vandham")), std::string("Vandham"));
    // These two standard labels are unchanged.
    CHECK(!nxrt::ui::term_known("xc2.wardrobe.pyra.new_style"));
    CHECK(!nxrt::ui::term_known("xc2.wardrobe.mythra.new_style"));
    CHECK_EQ(as_string(nxrt::ui::term_en("xc2.wardrobe.pyra.new_style", "New Style")), std::string("New Style"));
    CHECK(!nxrt::ui::term_known("xc2.wardrobe.rex.master_driver"));
    CHECK_EQ(as_string(nxrt::ui::term_en("xc2.wardrobe.rex.master_driver", "Master Driver")),
             std::string("Master Driver"));
    CHECK_EQ(as_string(nxrt::ui::term_en("xc2.nav.ribbon_aegis", "Aegis")),
             std::string("3D Ribbon Color: Heaven's Holy Grail Resonance   [Shift+F3]"));
    CHECK_EQ(as_string(nxrt::ui::term_en("xc2.nav.ribbon_cyan", "Aegis")),
             std::string("3D Ribbon Color: Azure Sky Cyan   [Shift+F3]"));
    const char* standard_desc =
        "Unchanged: the game decides (equipped accessory, Aux Core, Poppi part, or the New Style option). Classic: the "
        "original look. Purely visual: nothing is equipped or removed and the save is not written. Applies in the field "
        "right away; during a battle or cutscene, right after it.";
    const char* shared_desc =
        "Unchanged: the game decides (equipped accessories, Assist Cores, Hana parts, or the New Style option). "
        "Classic: the original look. Purely visual: nothing is equipped or removed and the save is not written. "
        "Applies in the field right away; during a battle or cutscene, right after it.";
    CHECK_EQ(as_string(nxrt::ui::term_en("xc2.wardrobe.desc", standard_desc)), as_string(shared_desc));
    const std::string toggle_en = as_string(nxrt::ui::term_en("xc2.wardrobe.toggle_desc", "Toggle"));
    CHECK(toggle_en.find("Assist Cores") != std::string::npos);
    CHECK(toggle_en.find("Aux Core") == std::string::npos);
    CHECK_EQ(std::string(nxrt::ui::wardrobe_desc_key(standard_desc)), std::string("xc2.wardrobe.desc"));
    CHECK_EQ(std::string(nxrt::ui::wardrobe_desc_key(nullptr)), std::string("xc2.wardrobe.desc"));
    CHECK_EQ(std::string(nxrt::ui::wardrobe_desc_key("A mod's own description")), std::string(""));
    CHECK_EQ(as_string(nxrt::ui::term_en(nxrt::ui::wardrobe_desc_key("A mod's own description"),
                                        "A mod's own description")),
             std::string("A mod's own description"));
    CHECK(nxrt::ui::term_known("xc2.wardrobe.toggle_desc"));
    CHECK(!nxrt::ui::term_known("xc2.wardrobe.not_a_key"));

    // The catalog never rewrites the stored value the F1 row writes back.
    nxrt::config_set("xc2", "wardrobe_pyra", "disguised");
    CHECK_EQ(nxrt::config_get_str("xc2", "wardrobe_pyra", ""), std::string("disguised"));
    nxrt::config_set("ui", "terminology", "standard");
    nxrt::ui::invalidate();
    CHECK_EQ(nxrt::config_get_str("xc2", "wardrobe_pyra", ""), std::string("disguised"));

    reset_terminology_inputs();
}

NXTEST(branding_uses_short_titles_and_no_chronicles) {
    nxrt::game::Info g;
    g.id = "xc2ns2";
    g.short_title = "Xenoblade 2";
    nxrt::game::set_current(&g);
    CHECK_EQ(as_string(nxrt::ui::title_brand_en()), std::string("Xenoblade 2"));
    CHECK_EQ(as_string(nxrt::ui::title_brand_zh()), std::string("异度神剑 2"));

    g.id = "xc3ns2";
    g.short_title = "Xenoblade 3";
    nxrt::game::set_current(&g);
    CHECK_EQ(as_string(nxrt::ui::title_brand_en()), std::string("Xenoblade 3"));
    CHECK_EQ(as_string(nxrt::ui::title_brand_zh()), std::string("异度神剑 3"));

    // XC3 shares the terminology contract but its shared runtime UI has no catalog rows: the
    // lookup keeps the caller's text, so no official name is rewritten by accident.
    nxrt::config_set("ui", "terminology", "unburger");
    nxrt::ui::invalidate();
    CHECK_EQ(as_string(nxrt::ui::term_en("xc3.field.anything", "Unchanged")), std::string("Unchanged"));
    CHECK(!nxrt::ui::term_known("xc3.field.anything"));

    nxrt::game::set_current(nullptr);
    reset_terminology_inputs();
}
