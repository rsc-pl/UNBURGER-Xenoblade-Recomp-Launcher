// SPDX-License-Identifier: GPL-3.0-or-later
// XBX character appearance preferences: the shared [xcx] nxrt.ini store, the runtime provider for
// the bust-scale setter hook, and the row source for the F1 Gameplay tab.
//
// The store and the hook are deliberately separate. The UI resolves names and eligibility from the
// effective data, writes the shared [xcx] bust key (`body_avatar_bust` or `body_<pc_id>_bust`), and
// publishes an immutable snapshot. The provider runs on the guest thread, reads only that snapshot
// and the appearance object, and returns 100 when it cannot identify the model. It never opens a
// file, allocates or takes a lock, and it never keeps the app or source pointer.
#pragma once
#include <cstdint>
#include <filesystem>

#include "play/play_types.h"
#include "xcxns2_character.h"

namespace nxrt::games::xcxns2 {

// Returns pc_id for the appearance object, or -1 when the identity is unknown. The callback runs on
// the guest thread and must obey the same lock-free and no-allocation rules as the provider. It is
// the test seam; the shipped identity source is the appearance provider's character resource,
// recorded by the apply entry hook.
using CharacterIdentityResolver = int (*)(uint64_t app, void* user);

const play::GameCharacterCustomization& character_customization();

// Load the catalog, read the preferences and register the provider. The boot calls this after
// character_install(); the overlay calls it lazily. Idempotent for the same install root.
bool character_customization_init();
bool character_customization_init_at(const std::filesystem::path& install_root);
void character_customization_shutdown();

// Test and future-identity seam. A null resolver removes it. The record is retained after a
// replacement so a guest thread that loaded it can finish the call.
void character_customization_set_identity(CharacterIdentityResolver fn, void* user);

// Record the provider of one appearance apply and its character resource. The entry hook at
// main+0x340d44 calls this on the guest thread before the nested setter hook runs. It writes only
// thread-local state; it does not allocate, open a file or take a lock.
void character_customization_note_apply(uint64_t provider, uint64_t app);

// Apply the preference for a party model observed at the model-update entry. This is the path
// party models actually take. It resolves the sample resource, requires an eligible female party
// row, and writes only the transient app+720/724/728 vector from the baseline table. Unknown
// resources, the Avatar and ineligible rows are left untouched. The applied-state table prevents
// per-frame rewrites.
void character_customization_apply_model(const CharacterModelSample& sample);

// The value the setter hook receives for one appearance apply. Exposed so the synthetic tests can
// call the exact provider path without dispatching guest code.
int character_customization_preference(uint64_t app, uint64_t source);

// The effective three-axis vector the hook writes. For a resolved party character this starts
// from the DEF_PcList original and returns has_original=true, including at 100 percent. With no
// original (the Avatar or an unresolved model) it falls back to the source floats. Exposed for the
// synthetic tests; the guest hook uses the same provider decision.
int character_customization_effective(uint64_t app, uint64_t source, float out[3],
                                      bool* has_original);

// Bounded observation counters. They are read by the overlay on the host thread and by the
// synthetic tests; the guest path only increments atomics.
struct CharacterCustomizationCounts {
    uint64_t provider_calls = 0;
    uint64_t resolved = 0;
    uint64_t unresolved = 0;
    uint64_t avatar_female = 0;
    uint64_t avatar_male_or_unknown = 0;
    uint64_t model_applied = 0;
};
CharacterCustomizationCounts character_customization_counts();

// -1 unknown, 0 female, 1 male/other. Set by the hook when it sees the player's avatar apply.
int character_customization_avatar_gender();
void character_customization_note_avatar_gender(int value);

}  // namespace nxrt::games::xcxns2
