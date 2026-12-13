// SPDX-License-Identifier: GPL-3.0-or-later
// Xenoblade X Definitive Edition - Switch 2 Edition: the runtime-side game boundary.
//
// The core library registers the title's identity, the launch facts the runtime reads from a retail
// program's NPDM, and the factory keyboard and mouse scheme. It inherits the defaults table from
// the data part and installs no second one. No scene table, frame boundary, probe or prompt table is
// registered: none has been verified for this title. The boot body lives in the target tree and is
// built only together with a lift of the player's own ExeFS, so the shared runtime library stays
// free of any lifted symbol.
#include "xcxns2_game.h"
#include "xcxns2_play_defaults.h"

#include "nxrt/services.h"

namespace nxrt::games::xcxns2 {
namespace {

// The NPDM values recorded for this target: process "Application", main thread stack 0x100000,
// priority 44 on core 0, SystemResourceSize 0x6000000 (the SDK takes the VAMM path). The save
// sizes stay at the neutral defaults because control.nacp has not been read; the installed dump is
// the authority for them and the runtime creates a save only from a real size. The firmware string
// is the one the reference port records; the installed sdk strings are the authority for it.
void title_defaults(services::TitleProfile& p) {
    p.program_id = data_info().program_id;
    p.name = data_info().title;
    p.display_version = data_info().version;
    p.supported_languages = data_info().languages;
    p.main_thread_stack = 0x100000;
    p.main_thread_priority = 44;
    p.main_thread_core = 0;
    p.system_resource_size = 0x6000000;
    p.firmware = "20.0.0";
    p.user_nickname = "Player";
    p.user_uid_hi = 0x0000000000000001ull;
    p.user_uid_lo = 0x5843584e53325263ull;     // "XCXNS2Rc"
}

}  // namespace

const game::Info& core_info() {
    static const game::Info info = [] {
        game::Info g = data_info();
        g.title_defaults = &title_defaults;
        // The game's 4K movies are VP9. The flag keeps the host audio decoder installed and leaves
        // the library's nn::codec VP9 path available; [media] movies = skip then fails the open
        // instead of leaving the player waiting for a picture.
        g.movie_video_decoder = true;
        // Play mode's keyboard and mouse scheme: the shared binding engine, F1 page and settings
        // file live in src/gfx/play; only the table is here.
        g.play_defaults = &play_defaults();
        return g;
    }();
    return info;
}

}  // namespace nxrt::games::xcxns2

void nxrt_register_game_xcxns2_core() { nxrt::game::set_current(&nxrt::games::xcxns2::core_info()); }
void nxrt_register_game_xcxns2() { nxrt::game::set_current(&nxrt::games::xcxns2::core_info()); }
