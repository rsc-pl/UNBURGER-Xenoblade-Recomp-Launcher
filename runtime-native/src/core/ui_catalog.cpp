// SPDX-License-Identifier: GPL-3.0-or-later
// The runtime interface terminology catalog (nxrt/ui_language.h).
//
// One table per title. A row names the key its consumer passes and the UNBURGER English text for
// it; the standard English text stays with the consumer, so the official wording is never
// overwritten and an unknown key changes nothing. A row carries a Chinese override only when the
// interface needs text other than the game's own name; otherwise the caller's Chinese text is
// used as it is.
//
// Only interface strings this project draws itself are here; no game script, BDAT table or complete
// string database is copied. The Wardrobe keys repeat the stored identifiers the consumers already
// own (character key, outfit value) to find the row, but the stored values themselves are never
// translated.
#include "nxrt/ui_language.h"

#include <cstring>
#include <span>

#include "nxrt/game.h"

namespace nxrt::ui {
namespace {

struct CatalogEntry {
    const char* key;          // stable semantic key, "xc2.<surface>.<name>"
    const char* zh;           // Simplified Chinese override, or null for the title table's own text
    const char* unburger_en;  // UNBURGER English, or null when the standard text already applies
};

// Xenoblade 2. Character and outfit keys follow xc2_wardrobe_logic.h: the character key is the F1
// row's config key and the outfit value is what [xc2] wardrobe_<key> stores.
constexpr CatalogEntry kXc2[] = {
    // Character rows: the official English names are Pyra, Mythra, Mòrag, Dromarch, Brighid,
    // Pandoria, Poppi α/QT/QTπ; the translation restores Homura, Hikari, Meleph, Byakko,
    // Kagutsuchi, Saika and Hana JS/JK/JD.
    {"xc2.wardrobe.pyra.label", nullptr, "Homura"},
    {"xc2.wardrobe.mythra.label", nullptr, "Hikari"},
    {"xc2.wardrobe.morag.label", nullptr, "Meleph"},
    {"xc2.wardrobe.dromarch.label", nullptr, "Byakko"},
    {"xc2.wardrobe.brighid.label", nullptr, "Kagutsuchi"},
    {"xc2.wardrobe.pandoria.label", nullptr, "Saika"},
    {"xc2.wardrobe.poppi_a.label", nullptr, "Hana JS"},
    {"xc2.wardrobe.poppi_qt.label", nullptr, "Hana JK"},
    {"xc2.wardrobe.poppi_qtpi.label", nullptr, "Hana JD"},

    // Extra Blades and Drivers. Their rows appear in the Wardrobe only when a drop-in costume for
    // that character is installed, so the row name is still this interface's text. The UNBURGER
    // column of docs/CHARACTER_NAMES.md in rsc-pl/Xenoblade-2-Unburger (commit 3b9bc64,
    // 2026-12-10) is the source; spelling and punctuation are kept as published. Names the
    // translation leaves as they are (Vandham, Pneuma, Azami, Newt, Shulk, Elma, M.O.M.O.) need no
    // row and keep the standard label.
    {"xc2.wardrobe.roc.label", nullptr, "Suzaku"},
    {"xc2.wardrobe.aegaeon.label", nullptr, "Wadatsumi"},
    {"xc2.wardrobe.godfrey.label", nullptr, "Guren"},
    {"xc2.wardrobe.wulfric.label", nullptr, "Jikarao"},
    {"xc2.wardrobe.perceval.label", nullptr, "Vasara"},
    {"xc2.wardrobe.vale.label", nullptr, "Mei"},
    {"xc2.wardrobe.agate.label", nullptr, "Menou"},
    {"xc2.wardrobe.gorg.label", nullptr, "Yuuou"},
    {"xc2.wardrobe.boreas.label", nullptr, "Idaten"},
    {"xc2.wardrobe.dagas.label", nullptr, "Kubira"},
    {"xc2.wardrobe.kasandra.label", nullptr, "Kasane"},
    {"xc2.wardrobe.praxis.label", nullptr, "Mikumari"},
    {"xc2.wardrobe.theory.label", nullptr, "Seori"},
    {"xc2.wardrobe.perun.label", nullptr, "Tokiha"},
    {"xc2.wardrobe.kora.label", nullptr, "Zakuro"},
    {"xc2.wardrobe.ursula.label", nullptr, "Nanakoori"},
    {"xc2.wardrobe.nim.label", nullptr, "Uka"},
    {"xc2.wardrobe.sheba.label", nullptr, "Rinne"},
    {"xc2.wardrobe.vess.label", nullptr, "Musubi"},
    {"xc2.wardrobe.adenine.label", nullptr, "Shiki"},
    {"xc2.wardrobe.electra.label", nullptr, "Raiko"},
    {"xc2.wardrobe.zenobia.label", nullptr, "Yaegiri"},
    {"xc2.wardrobe.finch.label", nullptr, "Ibuki"},
    {"xc2.wardrobe.floren.label", nullptr, "Hotaru"},
    {"xc2.wardrobe.kosmos.label", nullptr, "KOS-MOS Re:"},
    {"xc2.wardrobe.herald.label", nullptr, "Ten'i"},
    {"xc2.wardrobe.dahlia.label", nullptr, "Tsuki"},
    {"xc2.wardrobe.sever.label", nullptr, "Zantetsu"},
    {"xc2.wardrobe.akhos.label", nullptr, "Yoshitsune"},
    {"xc2.wardrobe.patroka.label", nullptr, "Benkei"},
    {"xc2.wardrobe.mikhail.label", nullptr, "Satahiko"},
    {"xc2.wardrobe.obrona.label", nullptr, "Kamui"},
    {"xc2.wardrobe.perdido.label", nullptr, "Ragou"},
    {"xc2.wardrobe.cressidus.label", nullptr, "Ootsuchi"},
    {"xc2.wardrobe.telos.label", nullptr, "T-elos Re:"},
    {"xc2.wardrobe.poppibuster.label", nullptr, "Hanabuster"},
    {"xc2.wardrobe.fiora.label", nullptr, "Fiorung"},
    {"xc2.wardrobe.corvin.label", nullptr, "Kamuya"},
    {"xc2.wardrobe.crossette.label", nullptr, "Hibana"},

    // Driver outfits. The value on the left is the stored [xc2] key; the text on the right is the
    // translation's item name, not a derived romanization.
    {"xc2.wardrobe.rex.prototype_suit", nullptr, "Prototype Suit Rex"},
    {"xc2.wardrobe.rex.cloud_sea_king", nullptr, "Cloud Sea King Suit Rex"},
    {"xc2.wardrobe.rex.cloud_sea_shark", nullptr, "Cloud Sea Shark Suit Rex"},
    {"xc2.wardrobe.nia.candy_stripe", nullptr, "Cherry-Pink Outfit Nia"},
    {"xc2.wardrobe.nia.blood_witch", nullptr, "Shinobi Outfit Nia"},
    {"xc2.wardrobe.nia.fancy_sundress", nullptr, "Stylish Swimsuit Nia"},
    {"xc2.wardrobe.tora.buster_mode", nullptr, "Tora Gyun-Gyun Mode"},
    {"xc2.wardrobe.tora.best_girl_fan", nullptr, "Best Girl Fan Tora"},
    {"xc2.wardrobe.tora.skullface_punk", nullptr, "Tora Woo-Woo Mode"},
    {"xc2.wardrobe.morag.dress_uniform", nullptr, "Dress Uniform Meleph"},
    {"xc2.wardrobe.morag.scarlet_inquisitor", nullptr, "Crimson Dress Meleph"},
    {"xc2.wardrobe.morag.obligatory_leave", nullptr, "Reluctant-Swim Meleph"},
    // The outfit data has one swimsuit name; "(Hair Up)" is this menu's own disambiguator for the
    // second model of that outfit, kept from the standard row.
    {"xc2.wardrobe.morag.obligatory_leave_hair_up", nullptr, "Reluctant-Swim Meleph (Hair Up)"},
    {"xc2.wardrobe.zeke.embercake", nullptr, "Crimson Overlord Zeke"},
    {"xc2.wardrobe.zeke.surfinator", nullptr, "Tropical Overlord Zeke"},
    {"xc2.wardrobe.zeke.shining_justice", nullptr, "Splendid Overlord Zeke"},

    // Blade outfits.
    {"xc2.wardrobe.pyra.disguised", nullptr, "Homura in Eared Poncho"},
    {"xc2.wardrobe.pyra.mythra_style", nullptr, "Hikari-chan-like Homura"},
    {"xc2.wardrobe.pyra.blue_sky", nullptr, "Blue Sky Homura"},
    {"xc2.wardrobe.pyra.pro_swimmer", nullptr, "Rival Swimsuit Homura"},
    {"xc2.wardrobe.mythra.pyra_style", nullptr, "Homura-Style Hikari"},
    {"xc2.wardrobe.mythra.carbon", nullptr, "Lovely Black Hikari"},
    {"xc2.wardrobe.mythra.radiant_beach", nullptr, "Dazzling Swimsuit Hikari"},
    {"xc2.wardrobe.mythra.massive_melee", nullptr, "Multi-Battle Hikari"},
    {"xc2.wardrobe.dromarch.savage", nullptr, "Traditional-Coat Byakko"},
    {"xc2.wardrobe.dromarch.obsidian", nullptr, "Noble Black-Sheen Byakko"},
    {"xc2.wardrobe.brighid.crimson_orchid", nullptr, "Raging Red Kagutsuchi"},
    {"xc2.wardrobe.brighid.jade_orchid", nullptr, "Green-Flame Kagutsuchi"},
    {"xc2.wardrobe.brighid.water_lily", nullptr, "White-Rose Kagutsuchi"},
    {"xc2.wardrobe.pandoria.mermaid_blue", nullptr, "Mermaid-Blue Saika"},
    {"xc2.wardrobe.pandoria.magical_pink", nullptr, "Magical Pink Saika"},
    {"xc2.wardrobe.pandoria.beach_date", nullptr, "Romantic Swimsuit Saika"},
    {"xc2.wardrobe.nia_blade.loyal_bellflower", nullptr, "Campanula Dress Nia"},
    {"xc2.wardrobe.nia_blade.sincere_primrose", nullptr, "Primrose Dress Nia"},
    {"xc2.wardrobe.nia_blade.devoted_marigold", nullptr, "Marguerite Dress Nia"},
    {"xc2.wardrobe.poppi_a.cornflower", nullptr, "Hana JS Blue Custom"},
    {"xc2.wardrobe.poppi_a.swim_lesson", nullptr, "Smooth-Swim Hana JS"},
    {"xc2.wardrobe.poppi_qt.antique_princess", nullptr, "Hana JK Purple Custom"},
    {"xc2.wardrobe.poppi_qtpi.nano_orange", nullptr, "Hana JD Orange Custom"},

    // The shared wardrobe description names the same part: Poppi's part becomes a Hana part, and
    // Aux Cores become Assist Cores. The list is plural to match "Hana parts".
    {"xc2.wardrobe.desc", nullptr,
     "Unchanged: the game decides (equipped accessories, Assist Cores, Hana parts, or the New Style option). Classic: "
     "the original look. Purely visual: nothing is equipped or removed and the save is not written. Applies in the "
     "field right away; during a battle or cutscene, right after it."},

    // The Wardrobe toggle's own description. Only the one term differs from the standard row.
    {"xc2.wardrobe.toggle_desc", nullptr,
     "On: pick each Driver's and Blade's outfit in the rows below; it shows in the field right away (after the "
     "battle or cutscene if one is running). Purely visual: nothing is equipped or removed and the save is not "
     "written. Note: lists late-game party members and story/DLC outfits - only enable if you are okay with "
     "spoilers and early unlocks. Off: outfits follow the game again (accessories, Assist Cores, the New Style "
     "option). Writes [xc2] wardrobe; applies live."},

    // The F3/F4 navigation chrome. The game data (landmarks, areas, NPCs) stays in the game's own
    // language; only the ribbon colour names carry the Aegis wording.
    {"xc2.nav.ribbon_aegis", nullptr,
     "3D Ribbon Color: Heaven's Holy Grail Resonance   [Shift+F3]"},
    {"xc2.nav.ribbon_cyan", nullptr,
     "3D Ribbon Color: Azure Sky Cyan   [Shift+F3]"},
};

// Xenoblade 3. The shared runtime UI exposes no character, class, colony or navigation vocabulary
// of its own: the XC3 boot registers generic controls and graphics rows, and the F1 page draws no
// game names. The empty table is the contract for that title - the terminology state still
// resolves (it is shared by both titles), but there is nothing to rename, so standard English is
// already the translation's interface wording. A future XC3 surface adds its xc3.* rows here.
constexpr std::span<const CatalogEntry> kXc3Catalog{};

// The shared Wardrobe row description the title registers (xc2_wardrobe.cpp, kRowDescEn). It is the
// sentinel that tells that shared text from a description a mod supplied; the text is not drawn from
// here. Keep the wording in step with the vendor file when that file is updated.
constexpr const char* kWardrobeSharedDescEn =
    "Unchanged: the game decides (equipped accessory, Aux Core, Poppi part, or the New Style option). Classic: the "
    "original look. Purely visual: nothing is equipped or removed and the save is not written. Applies in the field "
    "right away; during a battle or cutscene, right after it.";

const CatalogEntry* find_in(std::span<const CatalogEntry> table, const char* key) {
    for (const CatalogEntry& e : table) {
        if (std::strcmp(e.key, key) == 0) return &e;
    }
    return nullptr;
}

const CatalogEntry* find(const char* key) {
    if (!key || !*key) return nullptr;
    if (std::strncmp(key, "xc2.", 4) == 0) return find_in(kXc2, key);
    if (std::strncmp(key, "xc3.", 4) == 0) return find_in(kXc3Catalog, key);
    return nullptr;
}

}  // namespace

const char* term_zh(const char* key, const char* fallback) {
    const CatalogEntry* e = find(key);
    return (e && e->zh) ? e->zh : fallback;
}

const char* term_en(const char* key, const char* fallback) {
    if (english_terminology() != EnglishTerminology::Unburger) return fallback;
    const CatalogEntry* e = find(key);
    return (e && e->unburger_en) ? e->unburger_en : fallback;
}

bool term_known(const char* key) { return find(key) != nullptr; }

std::string wardrobe_catalog_key(const char* character_key, const char* value) {
    const std::string stored = character_key ? character_key : "";
    constexpr const char* kPrefix = "wardrobe_";
    constexpr size_t kPrefixLen = 9;
    if (stored.size() <= kPrefixLen || stored.compare(0, kPrefixLen, kPrefix) != 0) return {};
    std::string key = "xc2.wardrobe.";
    key += stored.substr(kPrefixLen);
    key += '.';
    key += (value && *value) ? value : "label";
    return key;
}

const char* wardrobe_desc_key(const char* desc_en) {
    if (desc_en && *desc_en && std::strcmp(desc_en, kWardrobeSharedDescEn) != 0) return "";
    return "xc2.wardrobe.desc";
}

const char* title_brand_en() {
    const char* id = game::info().id;
    if (id && std::strcmp(id, "xc2ns2") == 0) return "Xenoblade 2";
    if (id && std::strcmp(id, "xc3ns2") == 0) return "Xenoblade 3";
    const char* title = game::info().short_title;
    return (title && *title) ? title : "Xenoblade";
}

const char* title_brand_zh() {
    const char* id = game::info().id;
    if (id && std::strcmp(id, "xc3ns2") == 0) return "异度神剑 3";
    return "异度神剑 2";
}

}  // namespace nxrt::ui
