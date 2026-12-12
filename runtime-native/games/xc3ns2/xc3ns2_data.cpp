// SPDX-License-Identifier: GPL-3.0-or-later
// Xenoblade 3 - Switch 2 Edition: identity and file names (nxrt/game.h Info).
// Pure data, no runtime. Facts from the upstream XC3 adapter (SHA-256 a1fbf2da...). No game data
// is opened.
#include "xc3ns2_game.h"

namespace nxrt::games::xc3ns2 {

const game::Info& data_info() {
    static const game::Info info = [] {
        game::Info g;
        g.id = "xc3ns2";
        g.title = "Xenoblade 3 (Switch 2 Edition)";
        g.product = "Xenoblade 3 NS2 PC";
        g.short_title = "Xenoblade 3";
        g.program_id = 0x010074F013262000ull;   // runtime program_id; the recompiler config title_id is 040074F013262001
        g.version = "3.0.0";                     // port version; the recompiler records "NS2 Edition 12.0.0"
        g.main_base = 0x7100000000ull;
        // The languages the game actually ships (bdat/<jp gb fr ge it sp cn kr tw>, menu/font/bf3_<..>.wisty):
        // Japanese, French, German, Italian, Spanish, Chinese, Korean, Taiwanese, British English,
        // Simplified Chinese, Traditional Chinese. There is no American English and no Latin American
        // Spanish; the runtime maps en-US -> en-GB and es-419 -> es (otherwise the menu asks for
        // bf3_us / bf3_es, which do not exist, and renders without a font).
        g.languages = (1u << 0) | (1u << 2) | (1u << 3) | (1u << 4) | (1u << 5) | (1u << 6) | (1u << 7) | (1u << 11) | (1u << 12) |
                      (1u << 15) | (1u << 16);
        g.platform = game::Platform::Switch2;
        g.nvn_api_minor = 30;                  // same provisional value as XC2
        g.present_interval_hz = 0;             // the game Info leaves it off; the INI sets 60
        g.frame_gen_hudless_default = true;    // UI is drawn into the window texture after DLSS evaluation
        g.exe_name = "xc3_boot";               // native target: one ELF, no .exe (native link contract)
        g.setup_exe_name = "xc3_setup";
        g.launcher_ini = "xc3ns2_launcher.ini";
        g.game_ini = "xc3ns2.ini";
        g.shader_pack = "shader_cache.xc3ns2shc";
        g.save_folder = "Xenoblade3NS2RecompPC";
        g.jc2_mouse_default = "";
        return g;
    }();
    return info;
}

}  // namespace nxrt::games::xc3ns2

void nxrt_register_game_xc3ns2_data() { nxrt::game::set_current(&nxrt::games::xc3ns2::data_info()); }
