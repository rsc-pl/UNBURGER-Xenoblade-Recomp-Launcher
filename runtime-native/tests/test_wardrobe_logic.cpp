// SPDX-License-Identifier: GPL-3.0-or-later
// Host unit tests for vendor/xc2/src/xc2_wardrobe_logic.h (no game data or runtime required).
// Adapted from upstream weile10000/xc2-ns2-recomp v0.4.1 xc2/tests/test_wardrobe_logic.cpp
// (tag archive SHA-256 a00c909d5ed59007154d023c371237ee69d2474544a696b4a0f7efb29295a840) to
// the project test framework; the checks are the upstream set, including the variant-order cases.

#include <cstdint>
#include <cstring>
#include <set>
#include <string>
#include <string_view>
#include <utility>

#include "../vendor/xc2/src/xc2_wardrobe_logic.h"
#include "test_framework.h"

NXTEST_GROUP(wardrobe_logic)

using namespace xc2::wardrobe;

namespace {

const Character& character(Kind kind, uint32_t id) {
    const int i = find_character(kind, id);
    CHECK(i >= 0);
    return kCharacters[i < 0 ? 0 : i];
}

}  // namespace

NXTEST(catalog_is_consistent) {
    std::set<std::string> keys;
    std::set<std::pair<int, uint32_t>> ids;
    for (const Character& ch : kCharacters) {
        CHECK(keys.insert(ch.key).second);
        CHECK(ids.insert({static_cast<int>(ch.kind), ch.id}).second);
        CHECK(std::strncmp(ch.key, "wardrobe_", 9) == 0);
        CHECK(ch.outfit_count > 0);
        std::set<std::string> values{kValueGame, kValueClassic};
        for (uint8_t i = 0; i < ch.outfit_count; ++i) {
            const Outfit& o = ch.outfits[i];
            CHECK(values.insert(o.value).second);  // unique per character, never "game" / "classic"
            // Drivers wear accessories, alt variants, or story Model2 (Master Driver Rex); Blades wear Aux Cores, and Poppi wears parts.
            if (ch.kind == Kind::Driver)
                CHECK(o.source == Source::PcEquip || o.source == Source::DriverModel2 ||
                      o.source == Source::PcEquipAlt);
            else if (ch.id >= 1005 && ch.id <= 1007)
                CHECK(o.source == Source::HanaAssist);
            else
                CHECK(o.source == Source::OrbEquip);
        }
    }
    // Pneuma and the Iira cast have no rows.
    CHECK_EQ(find_character(Kind::Blade, 1003), -1);
    CHECK_EQ(find_character(Kind::Blade, 1129), -1);
    CHECK_EQ(find_character(Kind::Driver, 22), -1);
}

NXTEST(pyra_and_mythra_are_separate) {
    const Character& pyra = character(Kind::Blade, 1001);
    const Character& mythra = character(Kind::Blade, 1002);
    CHECK(&pyra != &mythra);
    // Each has its own New Style item (the game uses 17427 for Pyra, 17428 for Mythra).
    const uint8_t p = parse_pick(pyra, "new_style");
    const uint8_t m = parse_pick(mythra, "new_style");
    CHECK_EQ(decide(pyra, p).outfit->item_id, 17427);
    CHECK_EQ(decide(mythra, m).outfit->item_id, 17428);
    // A Pyra-only value means nothing for Mythra.
    CHECK_EQ(parse_pick(mythra, "pro_swimmer"), kPickGame);
    CHECK_EQ(parse_pick(pyra, "radiant_beach"), kPickGame);
}

NXTEST(nia_has_driver_and_blade_rows) {
    const Character& driver = character(Kind::Driver, 2);
    const Character& blade = character(Kind::Blade, 1011);
    CHECK(std::strcmp(driver.key, blade.key) != 0);
    CHECK_EQ(decide(driver, parse_pick(driver, "fancy_sundress")).outfit->item_id, 682);
    CHECK_EQ(decide(blade, parse_pick(blade, "loyal_bellflower")).outfit->item_id, 17422);
}

NXTEST(parse_and_value_round_trip) {
    for (const Character& ch : kCharacters) {
        for (uint8_t pick = 0; pick < option_count(ch); ++pick) CHECK_EQ(parse_pick(ch, pick_value(ch, pick)), pick);
        CHECK_EQ(parse_pick(ch, ""), kPickGame);
        CHECK_EQ(parse_pick(ch, "Pro_Swimmer "), kPickGame);  // typos never change a look
        CHECK(pick_value(ch, 200) == kValueGame);
    }
}

NXTEST(decide_actions) {
    const Character& rex = character(Kind::Driver, 1);
    CHECK(decide(rex, kPickGame).action == Override::Action::Stock);
    CHECK(decide(rex, kPickClassic).action == Override::Action::Classic);
    const Override md = decide(rex, parse_pick(rex, "master_driver"));
    CHECK(md.action == Override::Action::Outfit);
    CHECK(md.outfit->source == Source::DriverModel2);
    CHECK_EQ(md.outfit->item_id, 1);
    const Override o = decide(rex, parse_pick(rex, "cloud_sea_shark"));
    CHECK(o.action == Override::Action::Outfit);
    CHECK_EQ(o.outfit->item_id, 681);
    CHECK(decide(rex, 99).action == Override::Action::Stock);
}

NXTEST(effective_pick_rules) {
    CHECK_EQ(effective_pick(true, false, 3), 3);
    CHECK_EQ(effective_pick(false, false, 3), kPickGame);  // wardrobe off
    CHECK_EQ(effective_pick(true, true, 3), kPickGame);    // Iira
    CHECK_EQ(effective_pick(true, false, kPickClassic), kPickClassic);
}

NXTEST(needs_refresh_rules) {
    CHECK(!needs_refresh(false, kPickGame, false, kPickGame));
    CHECK(!needs_refresh(false, 3, false, 4));          // rows change while off: nothing shows
    CHECK(needs_refresh(false, 3, true, 3));            // turning on shows the pick
    CHECK(needs_refresh(true, 3, false, 3));            // turning off gives the game's choice back
    CHECK(!needs_refresh(false, kPickGame, true, kPickGame));
    CHECK(needs_refresh(true, kPickClassic, true, 2));
    CHECK(!needs_refresh(true, 2, true, 2));
}

NXTEST(variant_order) {
    const Character& c = character(Kind::Blade, 1002);
    constexpr std::string_view a = "bl/bl150201", b = "bl/bl150202";
    const std::string_view only_a[]{a}, only_b[]{b}, both[]{a, b}, reversed[]{b, a};
    const auto first = kPickFirstOutfit + c.outfit_count;
    CHECK_EQ(parse_pick(c, a, Mods{only_a}), first);
    CHECK_EQ(parse_pick(c, b, Mods{only_b}), first);
    CHECK_EQ(parse_pick(c, b, Mods{both}), first + 1);
    CHECK_EQ(parse_pick(c, b, Mods{only_a}), kPickGame);
    CHECK_EQ(parse_pick(c, b, Mods{reversed}), first);
    CHECK(decide(c, parse_pick(c, b, Mods{reversed}), Mods{reversed}).model == b);
}

NXTEST(mod_slots) {
    const Character& mythra = character(Kind::Blade, 1002);
    const std::string_view mods[] = {"bl/bl150201", "bl/bl160201"};
    const Mods m{mods};
    CHECK_EQ(option_count(mythra, m), mythra.outfit_count + kPickFirstOutfit + 2);
    CHECK_EQ(parse_pick(mythra, "bl/bl150201", m), kPickFirstOutfit + mythra.outfit_count);
    CHECK_EQ(parse_pick(mythra, "bl/bl160201", m), kPickFirstOutfit + mythra.outfit_count + 1);
    CHECK_EQ(parse_pick(mythra, "bl/bl170201", m), kPickGame);   // not a slot this launch has
    CHECK_EQ(parse_pick(mythra, "BL/BL150201", m), kPickGame);   // paths are lowered by the discoverer
    for (int j = 0; j < 2; ++j) {  // the row's ini value round-trips to its own pick
        const uint8_t pick = static_cast<uint8_t>(kPickFirstOutfit + mythra.outfit_count + j);
        CHECK_EQ(parse_pick(mythra, pick_value(mythra, pick, m), m), pick);
    }
    const Override o = decide(mythra, static_cast<uint8_t>(kPickFirstOutfit + mythra.outfit_count), m);
    CHECK(o.action == Override::Action::Mod);
    CHECK(o.model == "bl/bl150201");
    // Stock outfits are untouched by a mod slot, and an empty Mods degrades every helper to stock behaviour.
    CHECK(decide(mythra, parse_pick(mythra, "carbon", m), m).action == Override::Action::Outfit);
    CHECK_EQ(option_count(mythra), mythra.outfit_count + kPickFirstOutfit);
    CHECK_EQ(parse_pick(mythra, "bl/bl150201"), kPickGame);
    CHECK_EQ(mod_slot(mythra, m, kPickClassic), -1);
    CHECK_EQ(mod_slot(mythra, m, static_cast<uint8_t>(kPickFirstOutfit + mythra.outfit_count + 2)), -1);
    CHECK(decide(mythra, 200, m).action == Override::Action::Stock);
}

NXTEST(morag_alt_model) {
    CHECK(morag_alt_model(6, true, "pc/pc110601"));
    CHECK(!morag_alt_model(6, false, "pc/pc110601"));
    CHECK(!morag_alt_model(6, true, "pc/pc100601"));
    CHECK(!morag_alt_model(1, true, "pc/pc110601"));
    const Character& morag = character(Kind::Driver, 6);
    const Override hair_up = decide(morag, parse_pick(morag, "obligatory_leave_hair_up"));
    CHECK(hair_up.action == Override::Action::Outfit);
    CHECK(hair_up.outfit->source == Source::PcEquipAlt);
    CHECK_EQ(hair_up.outfit->item_id, 684);
}

NXTEST(aegis_display_blade_id) {
    // PartyChangeRequest always holds Pyra's equipped-blade id (1001) on Rex; resolve to Mythra (1002) only when active.
    CHECK_EQ(resolve_display_blade_id(kRexDriverId, kPyraBladeId, true), kMythraBladeId);
    CHECK_EQ(resolve_display_blade_id(kRexDriverId, kPyraBladeId, false), kPyraBladeId);
    // Other blades on Rex and other drivers are unaffected.
    CHECK_EQ(resolve_display_blade_id(kRexDriverId, 1011, true), 1011);
    CHECK_EQ(resolve_display_blade_id(2, kPyraBladeId, true), kPyraBladeId);
}

NXTEST(dynamic_characters_and_source_models) {
    // Stock story costumes (group 00..14, variant 01..04) resolve directly to kCharacters.
    CHECK_EQ(stock_character_index_for_source_model("bl/bl000201"), find_character(Kind::Blade, 1002));
    CHECK_EQ(stock_character_index_for_source_model("bl/bl110201"), find_character(Kind::Blade, 1002));
    CHECK_EQ(stock_character_index_for_source_model("bl/bl100102"), find_character(Kind::Blade, 1001));  // Mythra-Style Pyra
    CHECK_EQ(stock_character_index_for_source_model("bl/bl000102"), find_character(Kind::Blade, 1001));  // Disguised Pyra
    CHECK_EQ(stock_character_index_for_source_model("bl/bl120403"), find_character(Kind::Blade, 1011));  // Blade Nia dress
    CHECK_EQ(stock_character_index_for_source_model("pc/pc000103"), find_character(Kind::Driver, 1));    // Master Driver Rex
    CHECK_EQ(stock_character_index_for_source_model("pc/pc000301"), find_character(Kind::Driver, 4));    // Tora
    CHECK_EQ(stock_character_index_for_source_model("pc/pc000501"), find_character(Kind::Driver, 3));    // Zeke
    CHECK_EQ(stock_character_index_for_source_model("pc/pc110602"), find_character(Kind::Driver, 6));    // Morag swimsuit alt
    CHECK_EQ(stock_character_index_for_source_model("bl/bl000501"), find_character(Kind::Blade, 1004));  // Dromarch
    CHECK_EQ(stock_character_index_for_source_model("bl/bl000901"), find_character(Kind::Blade, 1010));  // Pandoria
    CHECK_EQ(stock_character_index_for_source_model("bl/bl001001"), find_character(Kind::Blade, 1009));  // Brighid
    CHECK_EQ(stock_character_index_for_source_model("pc/pc000201"), find_character(Kind::Driver, 2));
    // Rare/Iira/DLC Blades (group >= 20) MUST NOT collide with story Blades (e.g. bl300101 / bl500101 != Pyra).
    CHECK_EQ(stock_character_index_for_source_model("bl/bl300101"), -1);
    CHECK_EQ(stock_character_index_for_source_model("bl/bl500101"), -1);
    CHECK_EQ(stock_character_index_for_source_model("bl/bl500201"), -1);
    CHECK_EQ(stock_character_index_for_source_model("bl/bl400101"), -1);
    // Story characters without stock costumes (e.g. Pneuma bl000301, Vandham pc000701) return -1 so they get dynamic rows.
    CHECK_EQ(stock_character_index_for_source_model("bl/bl000301"), -1);
    CHECK_EQ(stock_character_index_for_source_model("pc/pc000701"), -1);

    // Extra character name catalog lookup.
    const ExtraCharacterName* kosmos = find_extra_character_name(Kind::Blade, 1039);
    CHECK(kosmos != nullptr && std::string_view(kosmos->name_en) == "KOS-MOS");
    const ExtraCharacterName* fiora = find_extra_character_name(Kind::Blade, 1107);
    CHECK(fiora != nullptr && std::string_view(fiora->name_en) == "Fiora");
    CHECK(find_extra_character_name(Kind::Blade, 9999) == nullptr);

    // Dynamic pick helpers: 0 = game, 1 + j = mods[j].
    const std::string_view mods[] = {"mod:KOS-MOS Alt", "mod:KOS-MOS Casual"};
    const Mods m{mods};
    CHECK_EQ(parse_dynamic_pick("game", m), kPickGame);
    CHECK_EQ(parse_dynamic_pick("mod:KOS-MOS Alt", m), 1);
    CHECK_EQ(parse_dynamic_pick("mod:KOS-MOS Casual", m), 2);
    CHECK_EQ(parse_dynamic_pick("mod:Unknown", m), kPickGame);
    CHECK(dynamic_pick_value(0, m) == kValueGame);
    CHECK(dynamic_pick_value(1, m) == "mod:KOS-MOS Alt");
    CHECK(dynamic_pick_value(2, m) == "mod:KOS-MOS Casual");
    CHECK_EQ(dynamic_mod_slot(m, 0), -1);
    CHECK_EQ(dynamic_mod_slot(m, 1), 0);
    CHECK_EQ(dynamic_mod_slot(m, 2), 1);
    CHECK_EQ(dynamic_mod_slot(m, 3), -1);

    // A playable "...01" model wins over a "...02" variant.
    CHECK(prefer_dropin_model_path("bl/bl150102", "bl/bl150101"));
    CHECK(!prefer_dropin_model_path("bl/bl150101", "bl/bl150102"));
    CHECK(!prefer_dropin_model_path("bl/bl150101", "bl/bl160101"));
    CHECK(!prefer_dropin_model_path("bl/bl150102", "bl/bl160102"));
}
