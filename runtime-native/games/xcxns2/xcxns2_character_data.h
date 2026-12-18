// SPDX-License-Identifier: GPL-3.0-or-later
// Read-only access to the XBX character tables and the effective text table.
//
// Identity is the game's pc_id: 0 is the player's Avatar and 1..22 are the playable party rows of
// DEF_PcList. The display name is DEF_PcList.Name -> DEF_PcList_ms.name from the effective text:
// the enabled UNBURGER loose file first, otherwise the game's sts.ard member for the active
// [system] language. The reader never writes a file and never uses a built-in name table.
//
// The same lookup and precedence as the launcher's xcx_character module apply here, so the
// launcher page and the F1 overlay show the same bytes for the same effective files.
#pragma once
#include <array>
#include <cstddef>
#include <cstdint>
#include <filesystem>
#include <map>
#include <string>
#include <vector>

namespace nxrt::games::xcxns2 {

// One canonical character. `pc_id` 1..22 is a playable party row; the Avatar is not in this list.
struct CharacterDefinition {
    uint32_t pc_id = 0;
    uint32_t source_row = 0;          // the canonical DEF_PcList row
    uint32_t name_ref = 0;            // DEF_PcList.Name, a text row id
    uint16_t face_id = 0;
    uint16_t sex = 0;
    uint8_t scale = 0;
    std::array<uint8_t, 3> bust{};
    bool eligible = false;
    std::vector<uint32_t> variant_rows;  // alternate rows that resolve to this pc_id
    std::string model_chr;
    std::string model_mot;
};

// One player or NPC face row of MNU_AvatarCharList.
struct AvatarFaceDefinition {
    uint32_t face_index = 0;
    uint16_t resource_id = 0;
    uint8_t sex_type = 0;   // 0 male, 1 female
    uint8_t age_type = 0;
    uint8_t scale_max = 0;
    std::array<uint8_t, 3> bust_max{};
    bool native_bust_range = false;
};

struct CharacterCatalog {
    bool loaded = false;
    std::vector<CharacterDefinition> characters;  // canonical rows, sorted by pc_id
    std::vector<AvatarFaceDefinition> avatar_faces;
    std::map<uint32_t, uint32_t> variants;         // DEF_PcList row -> canonical pc_id
    // Character resource -> canonical pc_id. The direct pc_id is the live party key; the
    // npc_union.resource value is a data-derived alias (715/718/719/720 for 19..22).
    std::map<uint16_t, uint32_t> resources;
    std::vector<uint32_t> unresolved_rows;

    const CharacterDefinition* find(uint32_t pc_id) const;
    // Resolve the character resource the appearance provider carries. Returns 0 when the resource
    // is not a canonical party row; the Avatar is not in this map.
    uint32_t canonical_pc_id_for_resource(uint16_t resource) const;
    // True when at least one player face is female and carries a non-zero bust range. The Avatar row
    // is only offered when the runtime reports a female player model and this is true.
    bool has_compatible_female_avatar_face() const;
};

enum class DataErrorKind {
    None,
    Missing,
    Unreadable,
    BadData,
    LanguageUnresolved,
};

struct DataError {
    DataErrorKind kind = DataErrorKind::None;
    std::string message;

    explicit operator bool() const { return kind != DataErrorKind::None; }
};

// The paths and effective state one load uses.
struct EffectiveCharacterPaths {
    std::filesystem::path install_root;
    std::filesystem::path romfs;
    std::filesystem::path mods;
    bool unburger_active = false;
    std::string language_slot;
    std::string language_folder;
};

// Resolve the install root, RomFS view, mods folder, UNBURGER state and the active text folder from
// the runtime configuration. A missing [fs] key falls back to the install root's own folders; a
// RomFS without sts.arh falls back to <root>/nup_dump/romfs, as the launcher does.
EffectiveCharacterPaths effective_character_paths(const std::filesystem::path& install_root);

// Decode DEF_PcList, npc_union and MNU_AvatarCharList from the effective common.bdat. This is the
// eligibility and identity half; it does not read the text table.
bool load_character_catalog(const std::filesystem::path& install_root, CharacterCatalog* out,
                            DataError* error);

// Decode DEF_PcList_ms from the effective text file. The map is text row id -> name. An absent or
// empty row is not inserted; a missing table or an unresolved language is an error.
bool load_character_names(const std::filesystem::path& install_root,
                          std::map<uint32_t, std::string>* out, DataError* error);

// Hash helpers used by the supported BDAT format, exposed for the synthetic fixtures.
uint32_t murmur3(const void* data, std::size_t size);
uint64_t xxh64(const void* data, std::size_t size);

}  // namespace nxrt::games::xcxns2
