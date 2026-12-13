// SPDX-License-Identifier: GPL-3.0-or-later
// Xenoblade 1 Definitive Edition - Switch 2 Edition: identity and file names (nxrt/game.h Info).
//
// Pure data, no runtime and no game data. Every value below is a public or recorded fact: the
// title ids come from the reference target description, the Build ID from the installed `main`
// NSO0 header, and the version from the Switch 2 display version the game itself enforces.
// This data module claims no entry point, scene site or hook; the target tree records those.
#include "xc1de_game.h"

namespace nxrt::games::xc1de {

namespace {

// Boot defaults the title needs, applied by nxrt::init() only when the ini file and the environment do not set the key
// (game::Info::ini_defaults; include/nxrt/game.h). A player's setting still wins.
//
// gob_switch1 = 1: the Switch 2 Edition runs the Switch 1 graphics stack (NVN 3.5.0, Maxwell shaders), so its GPU memory
// keeps the Tegra X1 GOB byte order. With the Switch 2 (T239) order every 64-byte GOB row is permuted, which scrambles
// text, UI and colour-ramp data; a 16x16x16 colour LUT comes out green and turns the scene cyan. The title supplies no
// per-texture hint, so this is a title-wide default. XC2 and XC3 set the same key in their boot bodies; here it lives with
// the title facts so the windowed boot, the headless shader preparation and any diagnostic boot all get it.
//
// The remaining defaults preserve rendering correctness: the title updates vertex and uniform pools from the CPU
// every frame while the replay reads them, and its
// deferred lighting registers lights in a storage-image mask from fragment shaders whose hashes are not the XC2 set.
//   earlyz_fs = auto: rebuild that registration mask after every XB1 list writer (the format gate still limits it to the
//     R32G32_UINT list and R32_UINT mask); without it the eleven XC2 hashes match no XB1 writer and the mask is left as
//     the rejected fragments wrote it, which drops lights over ground and faces.
//   mirror_capture = auto: snapshot the pool pages the guest CPU writes so a GPU read in the frame sees the bytes of that
//     frame, not the next frame's overwrite (dynamic terrain and skinned face/body streams).
//   snapshot_instances = auto: with capture on, the captured copy already carries the instance stream; off avoids the
//     second copy per draw.
//   present_ahead = auto: let the runtime choose the replay lead.
//   mirror_gfx_storage_writeback = 0: keep what a graphics stage writes into a storage buffer in the capture copy instead
//     of writing it back over the CPU's next-frame words.
//   front_face_mode = 2: the runtime default 1 flips the front face because the upper-left window origin flips the
//     viewport. XB1's one-sided terrain and some character G-buffer geometry are authored for the no-flip convention,
//     so mode 1 back-face culls the road and parts of the party. XC2 and XC3's production launch plans already export
//     the same no-flip value.
//   pipeline_cache_save = true (non-Windows): the automatic default targets the Windows igvk64.dll and turns the disk save
//     off on Intel GPUs. On Linux the cache keeps the prepared and prewarmed pipelines across runs, as for the other
//     native titles; an explicit key still wins.
inline constexpr game::IniDefault kIniDefaults[] = {
    {"nvn", "gob_switch1", "1"},
    {"nvn", "earlyz_fs", "auto"},
    {"nvn", "mirror_capture", "auto"},
    {"nvn", "snapshot_instances", "auto"},
    {"nvn", "present_ahead", "auto"},
    {"nvn", "mirror_gfx_storage_writeback", "0"},
    {"nvn", "front_face_mode", "2"},
#ifndef _WIN32
    {"nvn", "pipeline_cache_save", "true"},
#endif
    {nullptr, nullptr, nullptr},
};

}  // namespace

const game::Info& data_info() {
    static const game::Info info = [] {
        game::Info g;
        g.id = "xc1de";
        g.title = "Xenoblade 1 Definitive Edition (Switch 2 Edition)";
        g.product = "Xenoblade 1 Definitive Edition NS2 PC";
        g.short_title = "Xenoblade 1";
        // The runtime program id is the base application title; the recompiler config title id is
        // 0400FF500E34A001 and is not stored here because the lift configuration owns it.
        g.program_id = 0x0100FF500E34A000ull;
        g.version = "2.0.0";
        g.main_base = 0x7100000000ull;
        // The Switch 2 Edition ships Japanese, British English, French, German, Italian, Spanish,
        // Korean, Simplified Chinese and Traditional Chinese (Nintendo's store listing). It has no
        // American English, Canadian French or Latin American Spanish, so those bits stay clear and
        // the runtime maps en-US -> en-GB and es-419 -> es.
        g.languages = (1u << 0) | (1u << 2) | (1u << 3) | (1u << 4) | (1u << 5) | (1u << 7) |
                      (1u << 12) | (1u << 15) | (1u << 16);
        g.platform = game::Platform::Switch2;
        g.nvn_api_minor = 30;
        // The Switch 2 Edition is a 60 fps title. It caps itself at 60 with a real-time timer and advances its
        // logic by measured real time, not by a fixed per-frame step, so the console's 60 Hz display is its own
        // cadence. This rate is what the frame limiter holds the window to (the display services already answer
        // 60 Hz by their own default); at 30 the game renders half as often while its clock keeps real time. An
        // ini or environment key still wins.
        g.present_interval_hz = 60;
        g.frame_gen_hudless_default = true;
        g.ini_defaults = kIniDefaults;
        g.exe_name = "xc1_boot";
        g.setup_exe_name = "xc1_setup";
        g.launcher_ini = "xc1de_launcher.ini";
        g.game_ini = "xc1de.ini";
        g.shader_pack = "shader_cache.xc1deshc";
        g.save_folder = "Xenoblade1NS2RecompPC";
        g.jc2_mouse_default = "";
        return g;
    }();
    return info;
}

}  // namespace nxrt::games::xc1de

void nxrt_register_game_xc1de_data() { nxrt::game::set_current(&nxrt::games::xc1de::data_info()); }
