// SPDX-License-Identifier: GPL-3.0-or-later
// The XC3 3.0.0 scene-management hook sites, as four-byte words at fixed offsets in `main`.
//
// Every word below was read out of the *patched* ExeFS main
// (Build ID D93B70BCB9347C11C815F29B6F18BDA0C4ACBEF1, UNBURGER IPS applied) and compared
// with the unpatched dump; all eight words are identical in both. A future recomp definition,
// a wrong ExeFS or a patch that moved a site therefore fails the check instead of binding a hook
// to an unrelated instruction. The check is read-only (mem::is_mapped + a word read).
//
// The table is header-only so the runtime and the hermetic tests describe the same facts.
#pragma once

#include <cstdint>

namespace nxrt::games::xc3ns2 {

struct SceneSiteWord {
    uint64_t offset;    // offset in main
    uint32_t word;      // the instruction word at that offset
    const char* name;   // the callback the host binds there / the function it guards
};

// main+0x148d400 is the per-frame loop body (`while (f_710148d400())` in f_7101481500); play
// mode's single frame-boundary hook, not a scene hook. The seven scene sites follow the
// reference order: target creation, timing feedback, scene size, alternate resize, scene-size
// writer, reconstruction output, full-size effects.
inline constexpr SceneSiteWord kSceneSiteWords[] = {
    {0x148d400, 0xd503237f, "frame_update"},                  // pacibsp; f_710148d400 entry
    {0x0fec414, 0x29430d02, "pin_target_creation"},           // ldp w2, w3, [x8, #0x18]
    {0x0fed068, 0x29451103, "disable_timing_feedback"},       // ldp w3, w4, [x8, #0x28]
    {0x0fed098, 0x2a0002a8, "keep_scene_size"},               // orr w8, w21, w0
    {0x0fed180, 0x2d430500, "pin_alternate_resize"},          // ldp s0, s1, [x8, #0x18]
    {0x1079770, 0x396abc08, "write_scene_size[0]"},           // ldrb w8, [x0, #0xaaf]; f_7101079770 entry
    {0x1079774, 0x7100051f, "write_scene_size[1]"},           // cmp w8, #1
    {0x1079778, 0x540002a1, "write_scene_size[2]"},           // b.ne #0x10797cc
    {0x107977c, 0xbd400020, "write_scene_size[3]"},           // ldr s0, [x1]
    {0x10749ac, 0x540007e0, "check_reconstruction_output"},   // b.eq #0x1074aa8
    {0x107a170, 0x39719808, "use_full_size_effects[0]"},      // ldrb w8, [x0, #0xc66]; f_710107a170 entry
    {0x107a174, 0x52800029, "use_full_size_effects[1]"},      // mov w9, #1
    {0x107a178, 0x0a280120, "use_full_size_effects[2]"},      // bic w0, w9, w8, lsl #0
    {0x107a17c, 0xd65f03c0, "use_full_size_effects[3]"},      // ret
};

// Returns the first site whose `read(offset)` word differs from the table, or nullptr. `read`
// must return 0 for an unreadable address (every expected word is nonzero, so that is a
// mismatch). Pure and header-only: the runtime passes a mem::is_mapped + memcpy reader, the
// tests a fixed map.
template <typename Read>
const char* verify_scene_sites(Read read) {
    for (const SceneSiteWord& site : kSceneSiteWords)
        if (read(site.offset) != site.word) return site.name;
    return nullptr;
}

}  // namespace nxrt::games::xc3ns2
