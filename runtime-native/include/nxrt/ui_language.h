// SPDX-License-Identifier: GPL-3.0-or-later
// The runtime's own interface language: the language of interface chrome the runtime and its
// upstream-derived overlays draw (F3 navigation banners, F4 destination picker, key hints, menu
// captions). It is deliberately independent of the title's [system] language slot:
//
//   * [system] language selects the game's resources (the BDAT tables the game reads). Under
//     UNBURGER that slot must stay Japanese; game names and terminology therefore stay Japanese,
//     and no caller may use this accessor for game text.
//   * [fps] menu_lang is the F1 overlay setting ("zh" = Simplified Chinese, "en" = English). It
//     only picks the language of the chrome, so a Japanese game slot can still have Chinese or
//     English navigation labels.
//
// Source of truth: controls.ini [fps] menu_lang. When the key is absent the overlay menu language
// is American English on both Linux and Windows, matching the F1 settings menu default. An
// explicit selection is kept, including "zh"; an unrecognized value also uses American English.
// The host display language and the game's language slot never select the overlay language, so no
// caller has to carry a default of its own.
//
// Caching: this accessor is called per frame (the navigation overlay resolves its strings every
// draw). The ini is read once and the result cached together with the file stamp; later calls
// return the cached language without opening the file. The stamp is re-checked at most every
// 100 ms with one metadata query, and only a *changed* stamp re-reads the ini - so an F1
// menu-language change is picked up within that interval, without a restart. invalidate() forces
// the next call to revalidate immediately (tests, or a writer that has just saved the setting).
// No caller ever observes a file read per frame.
//
// Game data is never consulted here: this is a UI preference, not a resource selector.
#pragma once

#include <cstdint>
#include <string>

#include "nxrt/services.h"

namespace nxrt::ui {

// The runtime interface language, as a Switch language id so chrome tables can be indexed exactly
// as the game's own language tables are. It never changes profile().language or any game resource.
// Returns AmericanEnglish unless controls.ini explicitly selects zh (SimplifiedChinese).
services::Language language();

// The normalized F1 setting: "zh", "en", or "" when controls.ini has no [fps] menu_lang or names
// an unsupported value (American English is then used). Diagnostics and tests; language() is the
// accessor callers use.
std::string configured_code();

// Drops the cached answer so the next language()/configured_code() call revalidates controls.ini.
// Call it after writing [fps] menu_lang if the change must be visible sooner than the 100 ms
// revalidation interval. Costs nothing and is safe from any thread.
void invalidate();

// Test/diagnostic hooks. set_revalidate_ms() shortens (or, with 0, removes) the interval in which
// a cached answer is trusted before the file stamp is checked again, so a case can prove the
// invalidation without sleeping. Production never calls it; the default is 100 ms.
void set_revalidate_ms(uint64_t ms);
uint64_t revalidate_ms();

// ---- English terminology -------------------------------------------------------------------------
// The vocabulary an English interface uses for the game's own names. It is not a UI language:
// language() still selects Chinese or English, and this only decides which English words appear.
//   Standard: the official English names (Xenoblade 2: Pyra, Mythra, Brighid, ...).
//   Unburger: the installed UNBURGER translation's names (Homura, Hikari, Kagutsuchi, ...).
//
// Resolution order:
//   1. [ui] terminology, read as the NXRT_UI_TERMINOLOGY environment variable too:
//      "unburger" or "standard". This is the explicit per-launch contract; it never reads the
//      game's [system] language slot, its voice language or an unapplied Setup selection.
//   2. The effective applied translation: a mod folder named UNBURGER under [fs] mods that
//      [mods] disabled and [mods] pending_rebuild do not hold back. Those are the same folders
//      and the same exclusions fs_romfs applies when the game starts, so the variant follows an
//      installed translation and not a temporary choice in Setup. A whole-set pending_rebuild
//      flag ("1", "true", "yes") also holds the answer at Standard until Setup has applied it.
//   3. Standard.
enum class EnglishTerminology : uint8_t { Standard = 0, Unburger };

EnglishTerminology english_terminology();

// The per-title interface catalog. Most keys are stable semantic names ("xc2.nav.ribbon_aegis").
// The Wardrobe helper below builds its keys from the stored character key and outfit value so the
// same row is found in every language; the stored value itself is never translated or written
// back. The title table holds only the strings that differ from the caller's standard text, so a
// lookup in the standard variant returns the caller's string unchanged and an unknown key never
// alters it. term_zh()/term_en() return `fallback` when the key has no override in the active
// variant.
const char* term_zh(const char* key, const char* fallback);
const char* term_en(const char* key, const char* fallback);

// True when the catalog has this key (diagnostics and catalog coverage tests). The key prefix
// selects the title table.
bool term_known(const char* key);

// The catalog key for a Wardrobe row or one of its options. character_key is the stored [xc2] key
// ("wardrobe_pyra") and value the stored outfit value ("disguised") or "game" / "classic"; a null
// value asks for the row's own label. A key with no catalog row - a drop-in mod option, a stock row
// the translation leaves alone, or another title - changes nothing, and its text stays exactly as
// the caller supplied it.
std::string wardrobe_catalog_key(const char* character_key, const char* value);

// The catalog key for a Wardrobe row's description. The title registers one shared description for
// its rows; a row that supplies different text was supplied by a mod and keeps it. An absent
// description counts as the shared one.
const char* wardrobe_desc_key(const char* desc_en);

// The project's short game name for interface branding: "Xenoblade 2" or "Xenoblade 3". The word
// "Chronicles" is not part of project branding. An unregistered title falls back to its registered
// short_title, then "Xenoblade".
const char* title_brand_en();
// The Chinese form of the same name: "异度神剑 2" or "异度神剑 3".
const char* title_brand_zh();

// Cache counters for tests and diagnostics: how many times the ini was actually read
// (file_reads), how many metadata stamp checks ran (stamp_checks) and how many calls were served
// from the cache without touching the filesystem (hits). Monotonic for the life of the process;
// reset_cache_stats() zeroes them (tests only).
struct CacheStats {
    uint64_t file_reads = 0;
    uint64_t stamp_checks = 0;
    uint64_t hits = 0;
};
CacheStats cache_stats();
void reset_cache_stats();

}  // namespace nxrt::ui
