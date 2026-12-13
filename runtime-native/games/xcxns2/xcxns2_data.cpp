// SPDX-License-Identifier: GPL-3.0-or-later
// Xenoblade X Definitive Edition - Switch 2 Edition: identity and file names
// (nxrt/game.h Info).
//
// Pure data, no runtime and no game data. The title and program ids are public; the display
// version is the one the Switch 2 Edition reports. The target tree records the Build ID, the
// module table and the hook sites.
#include "xcxns2_game.h"

namespace nxrt::games::xcxns2 {

namespace {

// Boot defaults the title needs, applied by nxrt::init() only when the ini file and the environment
// do not set the key (game::Info::ini_defaults; include/nxrt/game.h). A player's setting still wins.
// This is the title's only defaults table: xcxns2_core.cpp inherits it and does not install a second
// one, so the windowed boot, the headless shader preparation and any diagnostic boot see the same
// values.
//
// gob_switch1 = 1: the Switch 2 Edition keeps the Switch 1 graphics stack, so its GPU memory keeps
// the Tegra X1 GOB byte order. With the Switch 2 order every block-linear texture row is permuted,
// which scrambles text, UI and colour data. The published XBX native port sets the same key for its
// working 4K path.
//
// front_face_mode = 2: the game uses the upper-left window origin with a negative viewport height,
// so its console winding already matches Vulkan's front face. The runtime default (mode 1) flips the
// face for the upper-left origin and back-face culls the 3D scene; mode 2 never flips.
//
// mirror_capture, snapshot_instances and present_ahead = auto: the title rewrites its dynamic vertex,
// uniform and storage pools from the CPU every frame while the replay reads them. The shared auto
// policy copies a pool only when the device's budget holds it, disables the second per-draw instance
// snapshot while that copy exists, and lets the guest lead only while the copy protects the bytes.
// On a smaller device the guest waits instead of reading live memory.
//
// pipeline_cache_save = true (non-Windows): the automatic default targets the Windows igvk64.dll and
// turns the disk save off on Intel GPUs. On Linux the cache keeps the prepared and prewarmed
// pipelines across runs; an explicit key still wins.
inline constexpr game::IniDefault kIniDefaults[] = {
    {"nvn", "gob_switch1", "1"},
    {"nvn", "front_face_mode", "2"},
    {"nvn", "mirror_capture", "auto"},
    {"nvn", "snapshot_instances", "auto"},
    {"nvn", "present_ahead", "auto"},
#ifndef _WIN32
    {"nvn", "pipeline_cache_save", "true"},
#endif
    {nullptr, nullptr, nullptr},
};

}  // namespace

const game::Info& data_info() {
    static const game::Info info = [] {
        game::Info g;
        g.id = "xcxns2";
        g.title = "Xenoblade Chronicles X: Definitive Edition (Switch 2 Edition)";
        g.product = "Xenoblade X NS2 PC";
        g.short_title = "Xenoblade X";
        // The runtime program id is the base application title; the recompiler config title id is
        // 0400453019AA8001 and is not stored here because the lift configuration owns it.
        g.program_id = 0x0100453019AA8000ull;
        g.version = "2.0.0";
        g.main_base = 0x7100000000ull;
        // The game ships nine text languages (us, jp, fr, ge, it, sp, kr, cn, tw). The runtime maps
        // the regional English, French and Spanish codes to the shipped files. There is no Dutch,
        // Portuguese or Russian text.
        g.languages = (1u << 0) | (1u << 1) | (1u << 2) | (1u << 3) | (1u << 4) | (1u << 5) | (1u << 7) |
                      (1u << 12) | (1u << 13) | (1u << 14) | (1u << 15) | (1u << 16);
        g.platform = game::Platform::Switch2;
        // Provisional until the SDK census confirms the NVN2 driver minor; the same fallback the
        // accepted Switch 2 adapters use.
        g.nvn_api_minor = 30;
        // The Switch 2 Edition paces itself at 60 fps (present interval 1 on a 60 Hz display). The
        // frame limiter uses this as the title's rate; the display services already answer 60 Hz.
        g.present_interval_hz = 60;
        // The 4K HUD is drawn after the 1080p scene is upscaled, so a generated frame must not
        // include it.
        g.frame_gen_hudless_default = true;
        g.ini_defaults = kIniDefaults;
        g.exe_name = "xcx_boot";
        g.setup_exe_name = "xcx_setup";
        g.launcher_ini = "xcxns2_launcher.ini";
        g.game_ini = "nxrt.ini";
        g.shader_pack = "shader_cache/spirv.preload.pack";
        g.save_folder = "XenobladeXNS2RecompPC";
        g.jc2_mouse_default = "";
        return g;
    }();
    return info;
}

}  // namespace nxrt::games::xcxns2

void nxrt_register_game_xcxns2_data() { nxrt::game::set_current(&nxrt::games::xcxns2::data_info()); }
