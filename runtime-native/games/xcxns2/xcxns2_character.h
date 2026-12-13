// SPDX-License-Identifier: GPL-3.0-or-later
// The Xenoblade X engine's character bust-scale setter and the runtime preference hook.
//
// Three host callouts are installed. The setter at main+0x340c2c copies the three BustScale
// fractions from x1 into the appearance object at x0+720/724/728 and clamps them. The apply at
// main+0x340d44 receives the appearance provider in x0 and the object in x1; its hook records
// provider+652, the character resource, for the nested setter call. The model update at
// main+0x194a70 carries both the provider and the appearance object, so its hook applies a stored
// party preference to the transient vector when the model is built. The lifted main image emits a
// callout only when sites-main.txt lists that entry, so an older lift keeps its original behaviour
// and no host code runs. The setter hook scales the source fractions by the preference before the
// engine stores them.
//
// The preference provider runs on the guest thread for every appearance apply. It must be
// lock-free, must not allocate or open files, and must not keep the app or source pointer after it
// returns. For a resolved party character the hook computes from the DEF_PcList original, not
// from the live source, so 100 corrects a save-modified value to the game-defined original. With
// no original (the Avatar or an unresolved model) it falls back to the source. Every result is
// derived from the source or the fixed DEF_PcList value, so repeated applies never compound.
#pragma once
#include <cstdint>

namespace nxrt::games::xcxns2 {

// The verified entries in the supported main image (Build ID
// CECD404955035A51747C746CFA652E10D3EBBBB2). The apply receives the appearance provider in x0 and
// the appearance object in x1; it is the only point where the provider and the model are both
// available. Its hook records the provider's character resource for the nested setter hook.
constexpr uint64_t kCharacterBustScaleEntry = 0x7100340c2cull;
constexpr uint64_t kCharacterAppearanceApplyEntry = 0x7100340d44ull;
constexpr uint64_t kCharacterModelUpdateEntry = 0x7100194a70ull;
constexpr uint64_t kCharacterProviderResource = 652;

// Model object fields used by the model-update hook. The model update receives the model
// object in x0, resolves the appearance provider at +16 and the appearance object at +6936, then
// calls the model build f_710033fa20. This is the point that has both sides of the identity and
// the vector the model build consumes.
constexpr uint64_t kCharacterModelProvider = 16;
constexpr uint64_t kCharacterModelApp = 6936;

struct CharacterModelSample {
    uint64_t model = 0;
    uint64_t provider = 0;
    uint64_t app = 0;
    uint16_t resource = 0;
    uint32_t flags700 = 0;
    uint32_t gender736 = 0;
    float bust[3] = {};
    bool valid = false;
};

// Read one model-update observation from guest memory. The addresses must be guest pointers in
// production and ordinary readable buffers in tests. Read-only; no allocation, no lock.
bool character_model_sample(uint64_t model, CharacterModelSample* out);

// Bounded observation of the model path: the first sample of each distinct
// (resource, app+700, app+736) state is logged, up to a fixed cap. Returns true when the sample was
// newly accepted.
bool character_model_probe_observe(const CharacterModelSample& sample);
void character_model_probe_reset();
unsigned character_model_probe_count();

// The appearance object fields the engine writes, in bytes from the object base.
constexpr uint64_t kCharacterAppBustX = 720;
constexpr uint64_t kCharacterAppBustY = 724;
constexpr uint64_t kCharacterAppBustZ = 728;

// The engine's own clamp for the three axes, and the preference range the hook accepts.
constexpr float kCharacterBustMin = 0.70f;
constexpr float kCharacterBustMax = 1.40f;
constexpr int kCharacterBustPercentMin = 70;
constexpr int kCharacterBustPercentMax = 140;

// Returns the preference percentage (70..140) for the appearance object being applied. `app` is
// the appearance object; `source` points to the three floats the engine passed in (which may be
// save-modified). When the provider knows the canonical character, it fills `original` with the
// three DEF_PcList fractions and sets `has_original`. The hook uses those originals for every
// percentage, including 100, so 100 means the game-defined original rather than the live source.
// The provider is called on the guest thread.
using CharacterBustPref = int (*)(uint64_t app, uint64_t source, void* user, float original[3],
                                  bool* has_original);

// Publish a provider. Registration may allocate; the hook path does not. Register once and update
// the provider's own snapshot when a preference changes. A null provider means 100 for every
// character. An older provider record is retained so a guest thread that loaded it can finish the
// call.
void character_set_bust_pref(CharacterBustPref fn, void* user);

// Install the hook when the ExeFS main module has the supported Build ID. Returns false and
// installs nothing for another image. Idempotent.
bool character_install(const char* exefs_dir);

// Remove the hook. Registration stays available for a later install.
void character_uninstall();

// True while the hook is registered in the site registry.
bool character_hook_installed();

// Call counts of the setter and apply hooks. The overlay reads them from the host thread for
// bounded diagnostics; the guest path only increments atomics.
uint64_t character_hook_calls();
uint64_t character_apply_hook_calls();

}  // namespace nxrt::games::xcxns2
