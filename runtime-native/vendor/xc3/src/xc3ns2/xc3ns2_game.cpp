// SPDX-License-Identifier: GPL-3.0-or-later
// Ficha de Xenoblade Chronicles X (Switch 2 Edition, 2.0.0). main.npdm: "Application", pila 0x100000, prioridad 44,
// núcleo 0, SystemResourceSize 0x6000000 (los mismos valores que el XC2 3.0.1). Tamaños de partida: provisionales.
#include "xc3ns2_game.h"
#include "nxrt/services.h"

namespace nxrt::games::xc3ns2 {

const game::Info& data_info() {
    static const game::Info info = [] {
        game::Info g;
        g.id = "xc3ns2";
        g.title = "Xenoblade Chronicles 3 (Switch 2 Edition)";
        g.product = "Xenoblade Chronicles 3 NS2 PC";
        g.short_title = "Xenoblade 3";
        g.program_id = 0x010074F013262000ull;
        g.version = "3.0.0";
        g.main_base = 0x7100000000ull;
        // Los idiomas que trae el juego (bdat/<jp gb fr ge it sp cn kr tw>, menu/font/bf3_<..>.wisty): sin inglés de EE. UU. ni
        // español latino. El runtime pasa en-US -> en-GB y es-419 -> es; con esos dos el juego pedía bf3_us / bf3_es, que no existen,
        // y el menú quedaba sin fuente (pantalla negra).
        g.languages = (1u << 0) | (1u << 2) | (1u << 3) | (1u << 4) | (1u << 5) | (1u << 6) | (1u << 7) | (1u << 11) | (1u << 12) |
                      (1u << 15) | (1u << 16);
        g.platform = game::Platform::Switch2;
        g.nvn_api_minor = 30;                  // el mismo valor provisional que usa el XC2
        g.present_interval_hz = 0;
        g.frame_gen_hudless_default = true;
        g.exe_name = "xc3_boot";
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

namespace {
void title_defaults(services::TitleProfile& p) {
    p.program_id = data_info().program_id;
    p.name = data_info().title;
    p.display_version = data_info().version;
    p.supported_languages = data_info().languages;
    p.account_save_size = 0x4000000;
    p.account_save_journal = 0x4000000;
    p.device_save_size = 0x4000000;
    p.device_save_journal = 0x4000000;
    p.main_thread_stack = 0x100000;
    p.main_thread_priority = 44;
    p.main_thread_core = 0;
    p.system_resource_size = 0x6000000;
    p.firmware = "20.0.0";
    p.user_nickname = "Player";
    p.user_uid_hi = 0x0000000000000001ull;
    p.user_uid_lo = 0x5843334e53325263ull;     // "XC3NS2Rc"
}
}  // namespace

const game::Info& core_info() {
    static const game::Info info = [] {
        game::Info g = data_info();
        g.title_defaults = &title_defaults;
        g.movie_video_decoder = true;
        return g;
    }();
    return info;
}

}  // namespace nxrt::games::xc3ns2

void nxrt_register_game_xc3ns2_core() { nxrt::game::set_current(&nxrt::games::xc3ns2::core_info()); }
