// SPDX-License-Identifier: GPL-3.0-or-later
// Canonical per-character BustScale baseline for Xenoblade X Definitive Edition,
// Switch 2 Edition 2.0.0, main Build ID CECD404955035A51747C746CFA652E10D3EBBBB2.
//
// The values are the DEF_PcList BustScaleX/Y/Z percentages taken once from the audited game data.
// They are a checked-in constant so the runtime never reads BDAT to obtain them. 100 percent means
// these values, even when a save carries a different value. The table is keyed by the canonical
// pc_id alone; rows 1..22 are the playable party roster. The Avatar (pc_id 0) has no DEF_PcList row
// and is intentionally absent.
//
// The source version and Build ID below are provenance, not a compatibility gate. Character
// proportions are game-level data. A future supported executable reuses this table unless the
// audited data shows that the original character data changed. Executable hook and memory-layout
// checks remain separate and still require the supported Build ID.
#pragma once
#include <array>
#include <cstdint>

namespace nxrt::games::xcxns2 {

constexpr char kCharacterBaselineSourceVersion[] = "2.0.0";
constexpr std::array<uint8_t, 20> kCharacterBaselineSourceBuildId = {
    0xCE, 0xCD, 0x40, 0x49, 0x55, 0x03, 0x5A, 0x51, 0x74, 0x7C,
    0x74, 0x6C, 0xFA, 0x65, 0x2E, 0x10, 0xD3, 0xEB, 0xBB, 0xB2,
};

struct CharacterBaseline {
    uint8_t pc_id;
    std::array<uint8_t, 3> bust;
};

// Audited DEF_PcList BustScaleX/Y/Z percentages for the party rows.
constexpr CharacterBaseline kCharacterBaselines[] = {
    {1, {100, 100, 100}},  {2, {100, 100, 100}},  {3, {100, 100, 100}},
    {4, {100, 100, 100}},  {5, {100, 100, 100}},  {6, {100, 100, 100}},
    {7, {100, 100, 100}},  {8, {100, 100, 100}},  {9, {100, 100, 100}},
    {10, {100, 100, 100}}, {11, {100, 100, 100}}, {12, {76, 78, 70}},
    {13, {85, 85, 85}},    {14, {93, 93, 93}},    {15, {100, 100, 100}},
    {16, {100, 100, 100}}, {17, {100, 100, 100}}, {18, {100, 100, 100}},
    {19, {100, 100, 100}}, {20, {103, 103, 103}}, {21, {92, 92, 92}},
    {22, {100, 100, 100}},
};

inline const CharacterBaseline* character_baseline_entry(uint32_t pc_id) {
    for (const CharacterBaseline& entry : kCharacterBaselines) {
        if (entry.pc_id == pc_id) return &entry;
    }
    return nullptr;
}

// Fills the three DEF_PcList fractions for a canonical pc_id. Returns false for the Avatar and
// for an unknown id; those callers use their creation values or leave the model unchanged.
inline bool character_baseline_for_pc_id(uint32_t pc_id, float out[3]) {
    const CharacterBaseline* entry = character_baseline_entry(pc_id);
    if (!entry || !out) return false;
    for (int axis = 0; axis < 3; ++axis) {
        out[axis] = static_cast<float>(entry->bust[axis]) / 100.0f;
    }
    return true;
}

}  // namespace nxrt::games::xcxns2
