// SPDX-License-Identifier: GPL-3.0-or-later
// Xenoblade 1 Definitive Edition - Switch 2 Edition: the runtime-side game boundary.
//
// The core library registers the title's identity, the launch facts the runtime reads from a
// retail program's NPDM, and the factory keyboard and mouse scheme. No scene table, frame boundary
// or probe is registered: none of those has been verified for this title. The boot body lives in
// the target tree (targets/xc1de/native/xc1_boot.cpp) and is built only together with a lift of the
// player's own ExeFS, so the shared runtime library stays free of any lifted symbol.
#include "xc1de_game.h"
#include "xc1de_play_defaults.h"

#include "nxrt/services.h"

namespace nxrt::games::xc1de {
namespace {

// From the dump's main.npdm. Its META header carries SystemResourceSize 0x6000000, main thread
// stack 0x100000, priority 44 on core 0. Those fields are byte-identical to the XC3 NS2 program's
// NPDM, and the two files differ only at META+0x74 and in the signature, so the same launch facts
// apply. SystemResourceSize 0x6000000 means the SDK takes the VAMM path, not the fixed heap path.
// The save sizes are not taken from this file: they live in the control data, which this build does
// not read, so they stay at the neutral defaults until the installed control data is available.
void title_defaults(services::TitleProfile& p) {
    p.program_id = data_info().program_id;
    p.name = data_info().title;
    p.display_version = data_info().version;
    p.supported_languages = data_info().languages;
    p.main_thread_stack = 0x100000;
    p.main_thread_priority = 44;
    p.main_thread_core = 0;
    p.system_resource_size = 0x6000000;
    p.user_nickname = "Player";
    p.user_uid_hi = 0x0000000000000001ull;
    p.user_uid_lo = 0x58433144454e5332ull;     // "XC1DENS2"
}

}  // namespace

const game::Info& core_info() {
    static const game::Info info = [] {
        game::Info g = data_info();
        g.title_defaults = &title_defaults;
        // Play mode's keyboard and mouse scheme: the shared binding engine, F1 page and settings
        // file live in src/gfx/play; only the table is here.
        g.play_defaults = &play_defaults();
        return g;
    }();
    return info;
}

}  // namespace nxrt::games::xc1de

void nxrt_register_game_xc1de_core() { nxrt::game::set_current(&nxrt::games::xc1de::core_info()); }
