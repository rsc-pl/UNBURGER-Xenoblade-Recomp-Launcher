// SPDX-License-Identifier: GPL-3.0-or-later
// Xenoblade 3 - Switch 2 Edition, the core part of the game module: the data part
// plus the title facts from main.npdm. Needs the runtime library, not the graphics one.
#include "xc3ns2_game.h"

#include "nxrt/services.h"
#include "xc3ns2_play_defaults.h"

namespace nxrt::games::xc3ns2 {

namespace {

// Boot defaults this title needs, applied by nxrt::init() only when the ini file and the environment do not set the key
// (game::Info::ini_defaults; include/nxrt/game.h). They exist for settings whose wrong value produces a rendering or pacing
// fault, not for preferences, which stay the player's.
//
// present_ahead = auto: with the guest a frame ahead, the guest overwrites frame N+1's buffers while the replay still draws frame N.
// XC3 also binds a dynamic SSBO range in one pool that can exceed the capture chunk limit, so those pages are served from live
// guest memory even with mirror_capture on. The shared capture path must preserve the frame's buffer versions. With
// Info::present_ahead_auto_nvidia_only, this title permits the one-frame lead on NVIDIA and waits (0) on other vendors.
// earlyz_fs = auto: the mask rebuild (nvn_replay.cpp earlyz_mask_plan) must consider XC3's list writers, which are not in the
// eleven XC2 hash prefixes. "auto" matches every fragment shader and the format gate (R32G32_UINT colour target + R32_UINT
// storage image) decides which draws are list writers, instead of a hash list.
// mirror_capture = auto: on when the copies' budget is at least 1536 MiB (a quarter of the card's video memory on a discrete
// GPU; 2048 MiB on a >=16 GiB integrated one through pool_mirror_igpu_mb). Every GPU read of a pooled buffer then reads the
// copy of the bytes as they were at the submission, so a guest CPU that is half a frame ahead cannot put next-frame vertices,
// uniforms or storage into the frame being replayed (the flicker/flash class). Off (the compiled default) on smaller cards.
// snapshot_instances = auto: off while mirror_capture is on, because the instanced vertex streams already read the captured
// copy; on otherwise, where a per-draw snapshot is what keeps an instanced stream from changing under the GPU. The compiled
// default is always on, which under capture copies the same bytes a second time every frame.
// mirror_gfx_storage_writeback = 0: keep what a graphics stage writes into a storage buffer in the capture copy (not written
// back to the pool, and those pages left out of the next capture). XC3 updates particle and effect state from vertex shaders
// in ranges the CPU also writes; with write-back on, stale GPU results overwrite the CPU's next-frame data.
// video_decoder_threads = 2: XC3 decodes 4K video alongside a heavy 3D scene; two workers keep the decode from competing with
// the 3D frame, while the runtime default would start up to eight.
// render_quality = native: sets the title's default scene scale; [upscale] render_quality unset already resolves to native
// (play.cpp hydrate_game3d_from_config), and an explicit key still wins.
// pipeline_cache_save = true (non-Windows): the automatic off targets the Windows igvk64.dll; on Linux keeping the cache save on
// persists prepared/prewarmed pipelines across runs, as the title's own boot does. An explicit key still wins.
inline constexpr game::IniDefault kIniDefaults[] = {
    {"nvn", "present_ahead", "auto"},
    {"nvn", "earlyz_fs", "auto"},
    {"nvn", "mirror_capture", "auto"},
    {"nvn", "snapshot_instances", "auto"},
    {"nvn", "mirror_gfx_storage_writeback", "0"},
    {"media", "video_decoder_threads", "2"},
    {"upscale", "render_quality", "native"},
#ifndef _WIN32
    {"nvn", "pipeline_cache_save", "true"},
#endif
    {nullptr, nullptr, nullptr},
};

// From the dump's main.npdm: process "Application", main thread
// stack 0x100000, priority 44 on core 0, SystemResourceSize 0x6000000 (VAMM path; the XC2 3.0.1
// dump records 0). Save sizes 0x4000000 with 0x4000000 journals. Firmware 20.0.0.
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
        g.ini_defaults = kIniDefaults;
        // On an integrated GPU with >=16 GiB of device-local memory (32/64 GiB shared-memory laptops) the mirror may hold whole
        // pools; 2 GiB lets mirror_capture = auto hold XC3's pools. Explicit GPUs keep the card-derived quarter-of-VRAM budget
        // (nvn_mirror_cap.h), and [nvn] pool_mirror_mb still wins.
        g.pool_mirror_igpu_mb = 2048;
        // [nvn] present_ahead = auto: the one-frame lead is enabled on NVIDIA only; other vendors wait (0). The runtime
        // resolves the value against the device vendor when it first presents.
        g.present_ahead_auto_nvidia_only = true;
        // Play mode's keyboard/mouse scheme (the same shape as Xenoblade 2's default bindings): the shared binding engine,
        // F1 page and settings file live in src/gfx/play; only the table is here.
        g.play_defaults = &play_defaults();
        // Scene management and the one frame boundary (xc3ns2_game.cpp). Built only when the runtime
        // graphics library is part of the configuration: the core-only build (the launcher's tests)
        // stays free of nxrt_gfx.
#if defined(NXRT_XC3_GAME_PLAY)
        g.play = &xc3_game_play();
#endif
        // Same host movie decoder need as XC2: the game's player takes movie::VideoDecoder from
        // its movie module; the host one hands it CPU frames (media/movie_vdec.cpp, dav1d).
        g.movie_video_decoder = true;
        return g;
    }();
    return info;
}

}  // namespace nxrt::games::xc3ns2

void nxrt_register_game_xc3ns2_core() { nxrt::game::set_current(&nxrt::games::xc3ns2::core_info()); }
