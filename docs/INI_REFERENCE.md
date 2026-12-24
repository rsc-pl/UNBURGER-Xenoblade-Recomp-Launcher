# INI reference: Xenoblade recomp runtime (`nxrt.ini`)

**Source of truth:** the upstream `config/keys.tsv` table in the pinned v0.4.0 tree, plus the
keys read by the bundled native runtime, including the world and texture-override keys
implemented from upstream v0.4.1 and keys the upstream table does not list. These upstream paths
name files in the upstream project, not shipped files in this repository.
**Template:** the upstream `config/nxrt.ini.in` template rendered by the setup engine.

This page documents the configuration keys for Xenoblade 1 Definitive Edition, Xenoblade 2,
Xenoblade 3, Xenoblade X Definitive Edition and the shared runtime. Every entry below is
a runtime key read from `nxrt.ini`
(or its environment override). The launcher UI edits only a subset; the rest remain available for
diagnostics and advanced users. Keys that belong only to a title this launcher does not support
are omitted.

Resolution order for most keys is: **environment variable > `nxrt.ini` > compiled default**.
Some keys are read once at start-up and some are live; the key's entry says which where it matters.

A game may also register **per-title boot defaults** between the ini and the compiled default
(see the next section). They are applied only when neither the environment nor `nxrt.ini` has the
key, so the player and the launcher keep the last word.

The `Read by` column names the runtime source: `src/...` is the shared runtime under
`runtime-native/`, and `xc2/src/...` and `xc3/src/...` are the title adapters under
`runtime-native/vendor/`.
A key the pinned upstream table lists for another title appears only when the shared runtime still
parses it, and the column then names the shared implementation. Paths under `runtime-native/` are
relative to this repository.

- **Sections:** 48
- **Key rows:** 416
- **Environment-only rows with no ini section/key:** 4

## Per-title boot defaults (runtime)

`nxrt::game::Info::ini_defaults` (`runtime-native/include/nxrt/game.h`) is a null-terminated
`{section, key, value}` table a title registers. `nxrt::init()` applies it once, after
`config_load_file()` and before the runtime reads those keys, and only when neither the
environment nor `nxrt.ini` sets the key; a player's setting and the launcher's environment always
win. Titles may also set defaults in their boot code. The start-up log names the title and
says the value came from the table, for example
`config: [nvn] present_ahead = auto (default for xc3ns2: the ini and the environment do not set it)`.
Some defaults are `auto`: the runtime resolves them against `pool_mirror`, the capture budget and,
in Xenoblade 3's case, the GPU vendor for the presentation lead, so the logged value is not the
final capture state or lead.
The effective-config dump just before the renderer names the same value `(title-default)`, so a
default an operator sees at start-up is not mistaken for a line in their own `nxrt.ini`; an
explicit file entry still prints `(ini)` (the environment prints `(env)`), and a value read
through `config_set()` (the boot body's fallbacks) prints `(ini)`.

Xenoblade 3 (`runtime-native/games/xc3ns2/xc3ns2_core.cpp`, `kIniDefaults`) registers:

| Section/key | Value | Why |
|---|---|---|
| `[nvn] present_ahead` | `auto` | At the first present, `auto` resolves to `1` on NVIDIA when mirror capture is on (under `auto`, when pool mirroring is on and the capture budget meets the 1536 MiB minimum) and `0` otherwise, including AMD and Intel. With this lead, Xenoblade 3's dynamic storage ranges larger than the capture's 64 MiB bind cap still read live guest memory while the guest runs a frame ahead. An explicit value from `0` to `3` in `nxrt.ini` or the environment still wins. |
| `[nvn] earlyz_fs` | `auto` | The early-z rebuild gate accepts every fragment writer; the format test inside the replay (an `R32G32_UINT` colour target with an `R32_UINT` mask) is the real filter. |
| `[nvn] mirror_capture` | `auto` | On when `pool_mirror` is not `off` and the whole-pool copies fit the card's capture budget (a quarter of the video memory on a discrete GPU; 2048 MiB on a ≥16 GiB integrated one through `pool_mirror_igpu_mb`), 1536 MiB minimum. The copies are what let a GPU read see last submission's bytes while the guest CPU runs half a frame ahead. A card below the minimum, or `pool_mirror = off`, resolves off. |
| `[nvn] snapshot_instances` | `auto` | Off while `mirror_capture` is on (the instanced vertex streams already read the captured copy); on otherwise, where a per-draw snapshot is what keeps an instanced stream from changing under the GPU. `auto` avoids copying the same bytes a second time every frame. |
| `[nvn] mirror_gfx_storage_writeback` | `0` | Keep what a graphics stage writes into a storage buffer in the capture copy instead of writing it back into the pool (and leaving those pages out of the next capture). XC3 particle and effect ranges are also written by the CPU; writing the graphics copy back into the pool overwrote the CPU's next-frame words. |
| `[media] video_decoder_threads` | `2` | XC3's 4K VP9 cutscene decoding runs beside 3D; two workers decode them without taking more of the CPU from the 3D frame (the runtime default is `min(8, max(4, cores/2))`). |
| `[upscale] render_quality` | `native` | Native resolution unless the player selects another value. |
| `[nvn] pipeline_cache_save` | `true` (non-Windows) | Save the pipeline cache between runs. On Windows the runtime retains its platform-specific automatic policy unless the player overrides it. |

The companion one-shot field `Info::pool_mirror_igpu_mb` is used only on an integrated GPU whose
device-local heap is at least 16 GiB (`nvn_mirror_cap.h`, `kIgpuMirrorMinVram`); XC3 registers
`2048` MiB there. An explicit GPU keeps the card-derived quarter-of-VRAM budget, and an explicit
`[nvn] pool_mirror_mb` still wins over both.

Xenoblade 1 Definitive Edition (`runtime-native/games/xc1de/xc1de_data.cpp`, `kIniDefaults`)
registers the following boot defaults:

| Section/key | Value | Purpose |
|---|---|---|
| `[nvn] gob_switch1` | `1` | Uses the Tegra X1 GOB byte order required by the title's textures. |
| `[nvn] earlyz_fs` | `auto` | Recognises light-list writers through the render target and mask formats. |
| `[nvn] mirror_capture` | `auto` | Captures guest pool data when the memory budget permits. |
| `[nvn] snapshot_instances` | `auto` | Avoids duplicating instance data already captured by the pool mirror. |
| `[nvn] present_ahead` | `auto` | Lets the runtime select the presentation lead. |
| `[nvn] mirror_gfx_storage_writeback` | `0` | Keeps graphics storage writes in the captured copy. |
| `[nvn] front_face_mode` | `2` | Preserves the title's front-face convention. |
| `[nvn] pipeline_cache_save` | `true` (non-Windows) | Saves the driver pipeline cache between runs. |

Xenoblade X Definitive Edition (`runtime-native/games/xcxns2/xcxns2_data.cpp`,
`kIniDefaults`) registers the following boot defaults:

| Section/key | Value | Purpose |
|---|---|---|
| `[nvn] gob_switch1` | `1` | Keeps the Tegra X1 GOB byte order the title's textures use. |
| `[nvn] front_face_mode` | `2` | Never flips the face: the title's console winding already matches Vulkan. |
| `[nvn] mirror_capture` | `auto` | Captures guest pool data when the memory budget permits. |
| `[nvn] snapshot_instances` | `auto` | Avoids duplicating instance data already captured by the pool mirror. |
| `[nvn] present_ahead` | `auto` | Lets the runtime select the presentation lead. |
| `[nvn] pipeline_cache_save` | `true` (non-Windows) | Saves the driver pipeline cache between runs. |

## Baseline template (`config/nxrt.ini.in`)

The setup engine creates a new `nxrt.ini` from the upstream v0.4.0 template (`config/nxrt.ini.in`,
installed as `engine/nxrt.ini.in` in the payload). It replaces the placeholders with paths
relative to the install and writes the file only when it does not already exist. The upstream
template sets these baseline values (comments omitted):

```ini
[fs]
exefs = {exefs}
romfs = {romfs}
mods = {mods}
save_dir = save

[aoc]
dir = {dlc}

[nvn]
shader_cache = {shader_cache}
bc7_cache = {bc7_cache}

[log]
; path is left unset

[am]
operation_mode = docked
resolution = 1920x1080

[gfx]
present_mode = fifo

[dlss]
upscaler = taau
frame_gen = 0

[upscale]
render_quality = native
lock_render_size = 1

[hdr]
; mode is left unset

[xc2]
fps = 60

[system]
language = auto

[media]
video_decoder = library
movie_timer_poke = 1
movie_pts_wallclock = 0
```

`[log] path` is intentionally left unset. The runtime resolves the log path in the order
`NXRT_LOG`, then `NXRT_LOG_PATH` or `[log] path`, then the launch plan's `--log` argument; when no
path is supplied it writes `nxrt.log` in the working directory. Leaving `[log] path` unset lets the
launch plan choose a per-session log file.

`[gfx] window_width` and `window_height` are left commented out, and `[hdr] mode` is left unset.
The F1 page edits the window size in `controls.ini` (`[display] width` and `height`) and HDR mode
in `controls.ini` (`[hdr] mode`); setting these keys in `nxrt.ini` or the environment overrides
those page choices.

## Keys by section

### `[xc2]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `fps` | `0` | `NXRT_XC2_FPS` | `xc2/src/xc2_boot.cpp` | Frame rate the game's own limiter is rewritten to: 0 keeps the console's 30 Hz step, 60 doubles the presents and 120 quadruples them. |
| `fps_interval` | `2` | `NXRT_XC2_FPS_INTERVAL` | `xc2/src/xc2_boot.cpp` | Vsyncs per frame the rewrite keeps: 2 is the shipping arrangement at 60 fps. |
| `fps_follow` | `1` | `NXRT_XC2_FPS_FOLLOW` | `xc2/src/xc2_boot.cpp` | Follow the host refresh rate when the limiter is rewritten; 0 keeps the rate from the file. |
| `period_probe` | `0` | `NXRT_XC2_PERIOD_PROBE` | `xc2/src/xc2_boot.cpp` | Debugging: log the guest's vsync period writes. |
| `delta_scan_at` | `0` | `NXRT_XC2_DELTA_SCAN_AT` | `xc2/src/xc2_boot.cpp` | Debugging: at this frame, scan the frame-time deltas and log the outliers. |
| `obj_scan_at` | `0` | `NXRT_XC2_OBJ_SCAN_AT` | `xc2/src/xc2_boot.cpp` | Debugging: at this frame, scan for guest objects pointing outside the mapped ranges. |
| `mouse_capture` | `1` | `NXRT_XC2_MOUSE_CAPTURE` | `xc2/src/xc2_boot.cpp` | Mouse camera: capture the pointer (relative mode, raw counts) while the game has the focus and the F1 page is closed; the counts become right-stick deflection. 0 leaves the pointer to the game, which is what the touch path uses. |
| `mouse_invert_y` | `0` | `NXRT_XC2_MOUSE_INVERT_Y` | `xc2/src/xc2_boot.cpp` | Mouse camera: flip the vertical. The gain is not here: it is `[mouse] stick_scale` in controls.ini, which the F1 page shows as a live slider. |
| `native_res` | `0` | `NXRT_XC2_NATIVE_RES` | `xc2/src/xc2_boot.cpp` | Native 3D resolution override: `0` off, `1` native 100% with DLSS off, `2` DLSS/FSR 1:1 Native AA at `native_w` x `native_h`. |
| `native_w` | `2560` | `NXRT_XC2_NATIVE_W` | `xc2/src/xc2_boot.cpp` | Target 3D render width for `native_res = 2`; the default follows `[am] resolution`, 2560 when that is not set. |
| `native_h` | `1440` | `NXRT_XC2_NATIVE_H` | `xc2/src/xc2_boot.cpp` | Target 3D render height for `native_res = 2`; the default follows `[am] resolution`, 1440 when that is not set. |
| `res_class` | `0` | `NXRT_XC2_RES_CLASS` | `xc2/src/xc2_boot.cpp` | Display mode class: `0` auto, `2` force mode 5 (2560x1440), `1` force mode 1 (3840x2160). |
| `cutscene_fps` | `60 (when fps > 60)` | `NXRT_XC2_CUTSCENE_FPS` | `xc2/src/xc2_boot.cpp` | Cutscene frame-rate cap on retail 3.0.1 when `[xc2] fps > 60`: defaults to `60` (`0` disables cutscene capping). |
| `party_switch` | `false` | `NXRT_XC2_PARTY_SWITCH` | `xc2/src/xc2_party_switch.cpp` | On-the-fly Driver/Blade leader switching (LB+face chords, F1 key bindings, and the LB-hold diamond HUD). Default off (stock input); set `true` or toggle F1 > Gameplay to opt in. Off leaves LB+South free for cheats (e.g. moonjump). While on, a Blade whose place the story takes (Homura and Hikari swap at the ch.2 boss) hands the lead to Rex, and `bf2savefile.sav` is saved and loaded with Rex leading so a save cannot reload into a frozen scene. Turning it off puts Rex back in the lead; save I/O is then stock. |
| `wardrobe` | `false` | `NXRT_XC2_WARDROBE` | `xc2/src/xc2_wardrobe.cpp` | Picks each Driver's and Blade's outfit from the `wardrobe_*` keys below; F1 > Gameplay shows the rows under this toggle. Default off; toggles live. Purely visual: nothing is equipped or removed and the save is not written. A change shows in the field at once, after a running battle or cutscene. Iira stays stock. Off: outfits follow the game again (accessories, Assist Cores, the New Style option). The lists include late-game party members and story/DLC outfits, so enabling it reveals spoilers and early unlocks. |
| `wardrobe_rex` | `game` | `NXRT_XC2_WARDROBE_REX` | `xc2/src/xc2_wardrobe.cpp` | Rex's outfit while `wardrobe` is on: `game` (the game decides), `classic` (Salvager Suit), or `master_driver`, `prototype_suit`, `cloud_sea_king`, `cloud_sea_shark`. An unknown value reads as `game`. |
| `wardrobe_rex_mods` | `empty` | `NXRT_XC2_WARDROBE_REX_MODS` | `xc2/src/xc2_wardrobe.cpp` | Costume model paths an enabled mod supplies for Rex, comma separated (`mods/<folder>/romfs/model/<path>.arc`, `.wimdo`, `.wismt`); each becomes a live `Mod: <folder>` choice after the stock outfits. Empty: no mod slots. |
| `wardrobe_nia` | `game` | `NXRT_XC2_WARDROBE_NIA` | `xc2/src/xc2_wardrobe.cpp` | Nia (Driver)'s outfit while `wardrobe` is on: `game`, `classic`, or `candy_stripe`, `blood_witch`, `fancy_sundress`. An unknown value reads as `game`. |
| `wardrobe_nia_mods` | `empty` | `NXRT_XC2_WARDROBE_NIA_MODS` | `xc2/src/xc2_wardrobe.cpp` | Costume model paths an enabled mod supplies for Nia (Driver), comma separated; each becomes a live `Mod: <folder>` choice. Empty: no mod slots. |
| `wardrobe_tora` | `game` | `NXRT_XC2_WARDROBE_TORA` | `xc2/src/xc2_wardrobe.cpp` | Tora's outfit while `wardrobe` is on: `game`, `classic`, or `buster_mode`, `best_girl_fan`, `skullface_punk`. An unknown value reads as `game`. |
| `wardrobe_tora_mods` | `empty` | `NXRT_XC2_WARDROBE_TORA_MODS` | `xc2/src/xc2_wardrobe.cpp` | Costume model paths an enabled mod supplies for Tora, comma separated; each becomes a live `Mod: <folder>` choice. Empty: no mod slots. |
| `wardrobe_morag` | `game` | `NXRT_XC2_WARDROBE_MORAG` | `xc2/src/xc2_wardrobe.cpp` | Meleph's outfit while `wardrobe` is on: `game`, `classic`, or `dress_uniform`, `scarlet_inquisitor`, `obligatory_leave`, `obligatory_leave_hair_up`. An unknown value reads as `game`. |
| `wardrobe_morag_mods` | `empty` | `NXRT_XC2_WARDROBE_MORAG_MODS` | `xc2/src/xc2_wardrobe.cpp` | Costume model paths an enabled mod supplies for Meleph, comma separated; each becomes a live `Mod: <folder>` choice. Empty: no mod slots. |
| `wardrobe_zeke` | `game` | `NXRT_XC2_WARDROBE_ZEKE` | `xc2/src/xc2_wardrobe.cpp` | Zeke's outfit while `wardrobe` is on: `game`, `classic`, or `embercake`, `surfinator`, `shining_justice`. An unknown value reads as `game`. |
| `wardrobe_zeke_mods` | `empty` | `NXRT_XC2_WARDROBE_ZEKE_MODS` | `xc2/src/xc2_wardrobe.cpp` | Costume model paths an enabled mod supplies for Zeke, comma separated; each becomes a live `Mod: <folder>` choice. Empty: no mod slots. |
| `wardrobe_pyra` | `game` | `NXRT_XC2_WARDROBE_PYRA` | `xc2/src/xc2_wardrobe.cpp` | Homura's outfit while `wardrobe` is on: `game`, `classic`, or `disguised`, `mythra_style`, `blue_sky`, `pro_swimmer`, `new_style`. An unknown value reads as `game`. |
| `wardrobe_pyra_mods` | `empty` | `NXRT_XC2_WARDROBE_PYRA_MODS` | `xc2/src/xc2_wardrobe.cpp` | Costume model paths an enabled mod supplies for Homura, comma separated; each becomes a live `Mod: <folder>` choice. Empty: no mod slots. |
| `wardrobe_mythra` | `game` | `NXRT_XC2_WARDROBE_MYTHRA` | `xc2/src/xc2_wardrobe.cpp` | Hikari's outfit while `wardrobe` is on: `game`, `classic`, or `pyra_style`, `carbon`, `radiant_beach`, `massive_melee`, `new_style`. An unknown value reads as `game`. |
| `wardrobe_mythra_mods` | `empty` | `NXRT_XC2_WARDROBE_MYTHRA_MODS` | `xc2/src/xc2_wardrobe.cpp` | Costume model paths an enabled mod supplies for Hikari, comma separated; each becomes a live `Mod: <folder>` choice. Empty: no mod slots. |
| `wardrobe_dromarch` | `game` | `NXRT_XC2_WARDROBE_DROMARCH` | `xc2/src/xc2_wardrobe.cpp` | Byakko's outfit while `wardrobe` is on: `game`, `classic`, or `savage`, `obsidian`. An unknown value reads as `game`. |
| `wardrobe_dromarch_mods` | `empty` | `NXRT_XC2_WARDROBE_DROMARCH_MODS` | `xc2/src/xc2_wardrobe.cpp` | Costume model paths an enabled mod supplies for Byakko, comma separated; each becomes a live `Mod: <folder>` choice. Empty: no mod slots. |
| `wardrobe_brighid` | `game` | `NXRT_XC2_WARDROBE_BRIGHID` | `xc2/src/xc2_wardrobe.cpp` | Kagutsuchi's outfit while `wardrobe` is on: `game`, `classic`, or `crimson_orchid`, `jade_orchid`, `water_lily`. An unknown value reads as `game`. |
| `wardrobe_brighid_mods` | `empty` | `NXRT_XC2_WARDROBE_BRIGHID_MODS` | `xc2/src/xc2_wardrobe.cpp` | Costume model paths an enabled mod supplies for Kagutsuchi, comma separated; each becomes a live `Mod: <folder>` choice. Empty: no mod slots. |
| `wardrobe_pandoria` | `game` | `NXRT_XC2_WARDROBE_PANDORIA` | `xc2/src/xc2_wardrobe.cpp` | Saika's outfit while `wardrobe` is on: `game`, `classic`, or `mermaid_blue`, `magical_pink`, `beach_date`. An unknown value reads as `game`. |
| `wardrobe_pandoria_mods` | `empty` | `NXRT_XC2_WARDROBE_PANDORIA_MODS` | `xc2/src/xc2_wardrobe.cpp` | Costume model paths an enabled mod supplies for Saika, comma separated; each becomes a live `Mod: <folder>` choice. Empty: no mod slots. |
| `wardrobe_nia_blade` | `game` | `NXRT_XC2_WARDROBE_NIA_BLADE` | `xc2/src/xc2_wardrobe.cpp` | Nia (Blade)'s outfit while `wardrobe` is on: `game`, `classic`, or `loyal_bellflower`, `sincere_primrose`, `devoted_marigold`. An unknown value reads as `game`. |
| `wardrobe_nia_blade_mods` | `empty` | `NXRT_XC2_WARDROBE_NIA_BLADE_MODS` | `xc2/src/xc2_wardrobe.cpp` | Costume model paths an enabled mod supplies for Nia (Blade), comma separated; each becomes a live `Mod: <folder>` choice. Empty: no mod slots. |
| `wardrobe_poppi_a` | `game` | `NXRT_XC2_WARDROBE_POPPI_A` | `xc2/src/xc2_wardrobe.cpp` | Hana JS's outfit while `wardrobe` is on: `game`, `classic`, or `cornflower`, `swim_lesson`. An unknown value reads as `game`. |
| `wardrobe_poppi_a_mods` | `empty` | `NXRT_XC2_WARDROBE_POPPI_A_MODS` | `xc2/src/xc2_wardrobe.cpp` | Costume model paths an enabled mod supplies for Hana JS, comma separated; each becomes a live `Mod: <folder>` choice. Empty: no mod slots. |
| `wardrobe_poppi_qt` | `game` | `NXRT_XC2_WARDROBE_POPPI_QT` | `xc2/src/xc2_wardrobe.cpp` | Hana JK's outfit while `wardrobe` is on: `game`, `classic`, or `antique_princess`. An unknown value reads as `game`. |
| `wardrobe_poppi_qt_mods` | `empty` | `NXRT_XC2_WARDROBE_POPPI_QT_MODS` | `xc2/src/xc2_wardrobe.cpp` | Costume model paths an enabled mod supplies for Hana JK, comma separated; each becomes a live `Mod: <folder>` choice. Empty: no mod slots. |
| `wardrobe_poppi_qtpi` | `game` | `NXRT_XC2_WARDROBE_POPPI_QTPI` | `xc2/src/xc2_wardrobe.cpp` | Hana JD's outfit while `wardrobe` is on: `game`, `classic`, or `nano_orange`. An unknown value reads as `game`. |
| `wardrobe_poppi_qtpi_mods` | `empty` | `NXRT_XC2_WARDROBE_POPPI_QTPI_MODS` | `xc2/src/xc2_wardrobe.cpp` | Costume model paths an enabled mod supplies for Hana JD, comma separated; each becomes a live `Mod: <folder>` choice. Empty: no mod slots. |
| `nav_overlay` | `true` | `NXRT_XC2_NAV_OVERLAY` | `xc2/src/xc2_nav_overlay.cpp` | Enable the read-only 3D quest/objective navigation overlay (3D floating beacons, elevation delta, off-screen edge arrow, and nearest skip-travel landmark hint). Press `F3` in-game to toggle live. |
| `nav_picker` | `true` | `NXRT_XC2_NAV_PICKER` | `xc2/src/xc2_boot.cpp` | Enable the destination picker (Skip Travel): `F4` or `ZL+R3` opens a searchable list of landmarks, NPCs and treasure chests and pins the chosen landmark as the destination. Off: the picker never opens and those inputs reach the game. Applies live. |
| `nav_color` | `aegis` | `NXRT_XC2_NAV_COLOR` | `xc2/src/xc2_nav_overlay.cpp` | 3D navigation ribbon color scheme: `aegis` (Aegis Resonance: Homura crimson -> Hikari gold -> Pneuma emerald slow ethereal flow, default), `crimson` (Xenoblade 3 crimson-red energy trail), `auto` (color-coded by objective type), or `cyan` (Aegis sky-cyan). Press `Shift+F3` in-game to cycle live. |
| `nav_debug` | `false` | `NXRT_XC2_NAV_DEBUG` | `xc2/src/xc2_nav_overlay.cpp` | Show a compact top-left navigation telemetry strip (current map ID, player coordinates, primary target coordinates, and locator/landmark counts). |
| `voice_subtitles` | `true` | `NXRT_XC2_VOICE_SUBTITLES` | `xc2/src/voice/xc2_voice_overlay.cpp` | Enable the native-style real-time party voice visualization overlay (bottom subtitle bar during exploration/post-battle banter and top-left tactical strip during combat). Press `F5` in-game to toggle live. |
| `voice_density` | `full` | `NXRT_XC2_VOICE_DENSITY` | `xc2/src/voice/xc2_voice_overlay.cpp` | Voice subtitle filtering density: `minimal` (story & banter P0 only), `balanced` (P0 + tactical callouts P1), or `full` (P0 + P1 + ambient combat P2, default). |
| `voice_lang` | `zh_hans` | `NXRT_XC2_VOICE_LANG` | `xc2/src/voice/xc2_voice_overlay.cpp` | Language code for external voice subtitle packs, loaded from `voice_subtitles/<lang>.json`. The runtime uses the configured value as the file stem; `zh_hans`/`zh_cn` and `zh_hant`/`zh_tw` are interchangeable file-stem pairs. The launcher normalizes known aliases and imports filenames lowercase; custom codes contain 1-32 ASCII lowercase letters, digits, underscores or hyphens. Only `en`, `ja` and `zh` codes change the overlay's own label language; other codes use the Latin labels. Default `zh_hans`. |
| `voice_debug` | `false` | `NXRT_XC2_VOICE_DEBUG` | `xc2/src/voice/xc2_voice_overlay.cpp` | Log unmapped voice cue events (`[MissingCue]`) to aid building subtitle packs. |
| `voice_max_lines` | `3` | `NXRT_XC2_VOICE_MAX_LINES` | `xc2/src/voice/xc2_voice_overlay.cpp` | Word-wrap budget per subtitle card and bottom dialogue bar (`1..6`, default `3`). Text is wrapped by display width (CJK breaks between characters, Latin at spaces) and the plate grows with the line count; a line that still does not fit is cut with `...`. Raise it to keep longer dialogue instead of shortening the pack text. |
| `frame_boundary` | `true` | `NXRT_XC2_FRAME_BOUNDARY` | `xc2/src/xc2_boot.cpp` | Drive play-mode frame pacing and low-latency markers from retail 3.0.1 `ml::DevGraphNx::renderSyncSys` (`main+0xb8eaa0`) via `play::frame_boundary_tick()`. Default `true`; set `false` to fall back to pacing in the present call. |
| `ultrawide` | `auto` | `NXRT_XC2_ULTRAWIDE` | `xc2/src/xc2_boot.cpp` | Adaptive non-16:9 support (`21:9`, `24:10`, `32:9`, `16:10`): `auto` (default) enables native aspect base/render targets (proportionally capped at `3840x2160`), 3D Hor+ camera aspect (`ScnObjCam`), and 16:9 centered 2D UI whenever the window/display aspect is `> 1.85` or `< 1.72` (16:9 stays unchanged); `off` disables non-16:9 overrides. Toggling this key applies live under a fixed upscaler tier, with a short render-target rebuild. The output size follows the window live while it is `auto`; a fixed output size leaves the window alone and the picture is only scaled to it. `console` dynamic resolution and an explicit `[xc2] native_res` or `[gfx]` scale override need a restart. |
| `draw_distance` | `false` | `NXRT_XC2_DRAW_DISTANCE` | `xc2/src/xc2_gfx_enhance.cpp` | Legacy fallback alias for `[pbr] world`. The runtime reads it only when `[pbr] world` is absent (not set in `nxrt.ini` or the environment); when `[pbr] world` is set, that key decides. Off by default (stock distances). F1 > Graphics and the launcher control `[pbr] world` instead. |
| `lod_dist_mult` | `3.0` | `NXRT_XC2_LOD_DIST_MULT` | `xc2/src/xc2_gfx_enhance.cpp` | Model, prop and `ScnObjMap` LOD distance multiplier while `[pbr] world` is on, or while the legacy `[xc2] draw_distance` fallback is active (`1.0..5.0`). F1 > Graphics offers 1.0x, 1.5x, 2.0x, 3.0x, 4.0x and 5.0x. |
| `lod_smart_cap` | `true` | `NXRT_XC2_LOD_SMART_CAP` | `xc2/src/xc2_gfx_enhance.cpp` | While `[pbr] world` (or the legacy fallback) is on, caps scaled far-horizon (`> 360 m`) `ScnObjMap` LOD thresholds; chunks that were already farther than 360 m keep their stock distance. |
| `lod_affect_shadow` | `false` | `NXRT_XC2_LOD_AFFECT_SHADOW` | `xc2/src/xc2_gfx_enhance.cpp` | Also applies `lod_dist_mult` to the `ScnObjMap` shadow-cascade pass while `[pbr] world` (or the legacy fallback) is on; heavy GPU and CPU cost in towns. |
| `npc_dist_mult` | `1.0` | `NXRT_XC2_NPC_DIST_MULT` | `xc2/src/xc2_gfx_enhance.cpp` | NPC, crowd and `GfObjPop*` spawn and despawn distance multiplier while `[pbr] world` is on, or while the legacy `[xc2] draw_distance` fallback is active (`1.0..4.0`). The default is `1.0` (stock) because scaling field-entity spawn and despawn radii can exhaust the fixed actor pool and keep quest NPCs, Unique Monsters, or quest enemy waves from spawning. |
| `npc_pool_guard` | `true` | `NXRT_XC2_NPC_POOL_GUARD` | `xc2/src/xc2_gfx_enhance.cpp` | When `[xc2] npc_dist_mult` is above `1.0`, keeps field entities at `1.0x`, caps background crowd NPCs at `1.25x`, and lets named NPCs use the full multiplier, so the actor pool is not exhausted. |

#### F1 page rows

The F1 page's Gameplay tab lists these rows. Each row reads and writes the key named beside it, and
a change applies while the game runs. The launcher's In-Game Features page edits the same keys.

| F1 row | Key | In-game control |
|---|---|---|
| `nav_3d` | `nav_overlay` | `F3` cycles beacons and ribbon, beacons only, and off; `Shift+F3` cycles the ribbon colour. |
| `nav_picker` | `nav_picker` | `F4` or `ZL+R3` opens and closes the destination picker. |
| `voice_subs` | `voice_subtitles` | `F5` toggles the subtitles, `Ctrl+F5` opens the history and `Shift+F5` cycles the density. |
| `party_sw` | `party_switch` | Hold `LB` with a face button; the keyboard binds are on the Controls tab. |
| `wardrobe` | `wardrobe` | The outfit rows appear below the toggle. |

The Graphics tab has the `pbr_light` toggle for `[pbr] lighting` and the `pbr_world` toggle for
`[pbr] world`, shown as World LOD, grass and shadows (experimental). While `pbr_world` is on, the
tab shows the grass, shadow, LOD and NPC rows:

| F1 row | Key | In-game control |
|---|---|---|
| `pbr_world` | `[pbr] world` | Master toggle for the world LOD, grass, shadow and NPC overrides. |
| `pbr_grass` | `[pbr] grass_distance` | Grass distance slider, `0.5` to `4.0`; the full distance arrives with the next area load after the switch is turned on. |
| `pbr_shadow_dist` | `[pbr] shadow_distance` | Shadow distance slider, `0.5` to `2.5`. |
| `pbr_shadow_res` | `[pbr] shadow_quality` | Shadow quality choices `1x`, `2x` and `4x` (`1024`, `2048` and `4096`); a value set in between in the Graphics Tuner is shown as is. |
| `draw_lod_mult` | `[xc2] lod_dist_mult` | Model and map LOD multiplier, `1.0x` to `5.0x`. |
| `draw_lod_cap` | `[xc2] lod_smart_cap` | 360 m far-horizon cap, on or off. |
| `draw_lod_shw` | `[xc2] lod_affect_shadow` | Scale shadow-pass geometry LOD, on or off. |
| `draw_npc_mult` | `[xc2] npc_dist_mult` | NPC, crowd and field-entity spawn distance, `1.0x` to `4.0x`. |
| `draw_npc_guard` | `[xc2] npc_pool_guard` | Actor pool guard, on or off. |

### `[account]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `nickname` | `Player` | `NXRT_ACCOUNT_NICKNAME` | `src/services/common.cpp` | Nickname of the local user. |
| `uid` | `the title's` (XC2 `00000000000000015843324e53325263`, XB3 `00000000000000015843334e53325263`, XBX `00000000000000015843584e53325263`) | `NXRT_ACCOUNT_UID` | `src/services/common.cpp` | Local user id as 32 hex digits. Anything that is not 32 hex digits keeps the default. |

### `[album]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `dir` | `album` | `NXRT_ALBUM_DIR` | `src/services/album.cpp` | Folder the game's photos (caps:su SaveScreenShotEx0/1/2) are written to, one PNG per photo named by the local date and time (`YYYY-MM-DD_HH-MM-SS-mmm.png`). A relative path is taken from the exe's folder. Created when the first photo is saved. |

### `[am]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `resolution` | `empty (docked 1920x1080, handheld 1280x720)` | `NXRT_AM_RESOLUTION` | `src/services/am.cpp` | Output size as `WIDTHxHEIGHT`, e.g. `1280x720`. Empty or not parseable: the default for the operation mode. |
| `operation_mode` | `docked` | `NXRT_AM_OPERATION_MODE` | `src/services/common.cpp` | `handheld` sets handheld mode. Any other value is docked. |
| `graphics_scale` | `10` | `NXRT_AM_GRAPHICS_SCALE` | `src/services/am.cpp` | Switch 2 graphics scaling answer (`GetGraphicsScalingParameters`): `10` is scale level 0, the console's full-quality one; `20` and `30` are levels 1 and 2. Pokopia's dynamic resolution tops out at 1920x1080 at level 0 docked, 1728x972 at level 1 and 1664x936 at level 2. |

### `[aoc]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `dir` | `game/dlc` | `NXRT_AOC_DIR` | `src/services/fs.cpp`, `src/services/misc.cpp` | Add-on content root: one folder per title id, each with its own romfs. |

### `[applet]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `swkbd_text` | `unset` | `NXRT_APPLET_SWKBD_TEXT` | `src/services/am.cpp` | When set, the software keyboard applet (a game asking for a name or other text) answers this text at once, without asking anyone (test runs). Unset: the on-screen keyboard asks, or the game's initial text is answered when it is off. |
| `swkbd_prompt` | `true` | `NXRT_APPLET_SWKBD_PROMPT` | `src/gfx/play/play.cpp`, `src/gfx/overlay.cpp`, `src/services/swkbd_prompt.cpp` | The software keyboard asks the player on an on-screen keyboard drawn by the F1 overlay inside the game window (no second window): header and guide text from the game, the text field (masked for passwords, limited to the game's maximum length in characters), OK and Cancel. Typing on the keyboard, clicking its keys with the mouse and walking its key grid with a pad (d-pad or left stick; A types the key, B deletes, Y space, X shift, L/R move the caret, + OK, - cancel; the help line names the buttons by label or by position after `[pad] label_abxy`) all work; Enter answers, Escape cancels. The game waits for the answer and presents no frames meanwhile, so the runtime pumps the window, reads the pads and shows the last frame again with the keyboard on top from the blocked window thread (`kernel::set_blocked_hook`). Needs a game window and the overlay. `false`: never ask, the game's initial text is answered (or `Player`). `force`: also without a window, creating the overlay for it (scripted headless runs). |

### `[audio]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `sink` | `auto` | `NXRT_AUDIO_SINK` | `src/services/audio_sink.cpp` | `auto` plays through XAudio2 on the default output device and falls back to the null sink (no sound, a warning in the log) when XAudio2 or a device is missing. `xaudio2` is the same with an explicit name. `paced` is a simulated device: it drains its queue at the sample rate and reports underruns and queue levels, which is how the renderer's timing is checked on a machine without a sound card. `null` discards everything. Tests install their own sink. |
| `paced_ppm` | `0` | `NXRT_AUDIO_PACED_PPM` | `src/services/audio_paced.cpp` | Clock error of the paced sink in parts per million (positive: the simulated device runs fast). Used to check that the renderer follows a device clock that is not exactly the host's. |
| `wav_dump` | `empty` | `NXRT_AUDIO_WAV_DUMP` | `src/services/audio_sink.cpp`, `src/services/audio_wav.cpp` | Path of a 16-bit PCM WAV file that receives every frame the game sends to the host sink. Empty: no file. See the audio notes below. |
| `volume` | `1.0` | `NXRT_AUDIO_VOLUME` | `src/services/audio_sink.cpp`, `src/services/audio_xaudio2.cpp` | Master volume, from `0.0` (silent) to `1.0`. Values outside that range are clamped. Applied by the XAudio2 sink. The F1 settings menu's Audio page edits the same value in `controls.ini` (`[audio] volume`), which applies when this key and `NXRT_AUDIO_VOLUME` are not set. |
| `device` | `default` | `NXRT_AUDIO_DEVICE` | `src/services/audio_xaudio2.cpp`, `src/services/audio_devices.cpp` | Output device for the XAudio2 sink: `default`, an endpoint id, or part of a device's name. See the audio notes below. The Audio page of the F1 menu writes `[audio] device` in `controls.ini`; it applies when this key is not set, at the next start. |
| `channels` | `2` | `NXRT_AUDIO_CHANNELS` | `src/services/audio.cpp`, `src/services/audren/Integration/HostAudioDevice.cpp` | Channel count the game's audio renderer works with: `6` for 5.1, any other value for stereo. |
| `out_latency_ms` | `30` | `NXRT_AUDIO_OUT_LATENCY_MS` | `src/services/audio_out.cpp` | audout (the PCM output stream): how far ahead of the device's play position a buffer is handed back to the game, in ms (0 to 200). The device then always holds the game's own queue plus this margin, so it never runs dry between two game buffers; more is safer against stalls, less is lower latency. Only applies to a sink with a device clock (XAudio2, `paced`). Read once. |
| `stats_interval` | `10` | `NXRT_AUDIO_STATS_INTERVAL` | `src/services/audio_sink.cpp` | Seconds between the periodic sink stats lines in the log (queue depth average and min..max in ms, underruns, drops, frames/s the game delivered). `0`: off. |
| `mute_unfocused` | `0` | `none (controls.ini only)` | `src/gfx/play/play.cpp`, `src/services/audio_sink.cpp` | `1` silences the game while its window has no focus (the master volume is kept). Live. |

### `[boot]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `main_stack_kb` | `1024` | `NXRT_BOOT_MAIN_STACK_KB` | `xc2/src/xc2_boot.cpp`, `xc3/src/xc3_boot.cpp` | Stack of the game's main thread, in KiB. |
| `guest_relinks` | `set by the boot` (`1` for a host link with the rtld entry) | `none` | `src/loader/module.cpp` | `1` restores the NSO's own values for the guest rtld to relocate every module; `0` keeps the host's linked images. Unset applies the automatic rule (only a DT_RELR rtld needs it). Read during module linking. |

### `[diag]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `watchdog_seconds` | `10` | `NXRT_DIAG_WATCHDOG_SECONDS` | `src/diag/watchdog.cpp` | Freeze threshold in seconds. Zero or negative disables the watchdog. Read only when the start call passes no value. |
| `wait_sites` | `false` | `NXRT_DIAG_WAIT_SITES` | `src/kernel/svc.cpp` | Logs the guest system calls that take at least 20 us: every 10 s the eight call sites with the most time and up to eight of the guest main thread's largest, keyed by thread, SVC number and the first two main-module return addresses. Bounded: at most two return addresses per call from a 12-step frame-pointer walk with a 256 KiB stack guard, one map entry per distinct site seen in the window cleared after each report, and no per-call logging. Off by default; while on, every SVC pays two clock reads and a slow call adds the walk and a locked map update. |
| `freeze_resample_s` | `0` | `NXRT_DIAG_FREEZE_RESAMPLE_S` | `src/diag/watchdog.cpp` | When the watchdog fires, wait this many seconds and dump every thread again if there is still no frame tick (a second sample tells a stalled thread from a busy one). 0 = one dump. The sweep sets 4. |
| `soak_csv` | `empty` | `NXRT_DIAG_SOAK_CSV` | `src/diag/gauge.cpp` | Path of a file that receives one JSON line every `soak_interval_s` seconds for long-session monitoring: working set, private bytes, handles, threads, frame times of the window, and every gauge the runtime registers (live Vulkan objects, NVN objects, cache sizes, kernel tables, audio and movie queues). Empty: off, nothing runs. Read the file with `soak_report.py` (local test script). |
| `soak_interval_s` | `10` | `NXRT_DIAG_SOAK_INTERVAL_S` | `src/diag/gauge.cpp` | Seconds between two lines of the soak file (0.5 or more). |

### `[display]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `monitor` | `auto` | `none (controls.ini only)` | `src/gfx/play/play.cpp`, `src/gfx/platform.cpp` | The display the window lives on: `auto` (where the window opens) or the display's number, 1 for the first in the system's order. Moves the window at once; a fullscreen window goes along. |
| `shader_prewarm` | `1` | `none (controls.ini only)` | `src/gfx/play/play.cpp` | The F1 menu's "Prepare shaders ahead": becomes `[nvn] prewarm` at the start unless that key is set in the ini or the environment. |
| `anisotropy_scope` | `all` | `none (controls.ini only)` | `src/gfx/play/play_config.cpp`, `src/gfx/play/play_display.cpp`, `src/gfx/play/play_ui.cpp` | Anisotropic override scope: `all` (default) or `material`. `material` selects the narrower material-only scope (samplers whose game state already requests anisotropy, leaving reflection cubemaps and blur chains unchanged). The value is parsed and validated when `controls.ini` is loaded, stored in the display tuning, and shown and written by the F1 Graphics page; any other value is rejected. |
| `astc_quality` | `high` | `none (controls.ini only)` | `src/gfx/play/play.cpp` | The F1 menu's "Texture compression quality" (Graphics page, applies on restart): becomes `[gfx] astc_quality` at the start unless that key is set in the ini or the environment. `fast`, `high` or `uncompressed`. |

### `[dlss]`

The Streamline DLLs in the rows below are the Windows/Proton path. On native Linux, `dlss` and
`dlaa` use NVIDIA NGX Vulkan when the runtime was built with the NGX SDK
(`NXRT_HAVE_NGX_LINUX`): the library is `libnvidia-ngx-dlss.so*` from `[dlss] ngx_dir` or the
build-time NGX runtime directory, and the Streamline DLLs are not loaded. `fsr3` runs from the
embedded FidelityFX shaders and needs no DLL. When NGX was not built in, `dlss` falls back to
`taau`.

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `upscaler` | `taau` | `NXRT_DLSS_UPSCALER` | `src/gfx/nvn/api_dlss_replay.cpp`, `src/gfx/extras/temporal.cpp` | The host upscaler behind the game's NVN2 DLSS API (`nvnCommandBufferEvaluateDlss`): `taau` (built in, temporal: the game's jitter, motion vectors, depth, reset and bias mask; no DLL), `bilinear` (the input at its unjittered position, no history), `fsr3` (AMD FSR 3.1, DLLs from `[upscale] fsr_dll`), `dlss` (NVIDIA DLSS through Streamline, DLLs from `[upscale] dlss_dll`; Streamline then starts before the Vulkan instance) or `auto` (`dlss` when Streamline started, else `fsr3` when its DLLs are found, else `taau`). An SDK upscaler that cannot run logs why and `taau` is used. Read at the first evaluation (`dlss`: at start). Xenoblade X finishes its picture in its own compute pass rather than an NVN DLSS call, so for that title `dlss` and `fsr3` also select the backend for that pass; `taau` leaves the title's spatial pass in place. `[upscale] mode = fsr1` or `nis` is the post-present window sharpener and does not override this choice. |
| `ngx_dir` | `empty` | `NXRT_DLSS_NGX_DIR` | `src/gfx/extras/temporal_dlss.cpp` | Native Linux DLSS: the directory holding `libnvidia-ngx-dlss.so*`. Empty means the installation's `upscalers/ngx`, the build-time `third_party/ngx-sdk/runtime`, the executable's `ngx` folder, then the working directory are searched. A configured path without the library logs a warning and the search continues. Read at start. |
| `history_weight` | `12` | `NXRT_DLSS_HISTORY_WEIGHT` | `src/gfx/nvn/api_dlss_replay.cpp` | `taau`: the most sample weight the history keeps (2 to 64): higher is smoother and slower to follow change; a texel landing on an output pixel's centre weighs 1. |
| `jitter_sign` | `0` | `NXRT_DLSS_JITTER_SIGN` | `src/gfx/nvn/api_dlss_replay.cpp` | Debugging: flips the game's jitter (bit 0 x, bit 1 y) before any upscaler sees it. |
| `mv_sign` | `0` | `NXRT_DLSS_MV_SIGN` | `src/gfx/nvn/api_dlss_replay.cpp` | Debugging: flips the game's motion vectors (bit 0 x, bit 1 y). |
| `sharpness` | `0` | `NXRT_DLSS_SHARPNESS` | `src/gfx/nvn/api_dlss_replay.cpp` | `fsr3`: RCAS sharpening, 0 to 1. |
| `preset` | `default` | `NXRT_DLSS_PRESET` | `src/gfx/extras/temporal_dlss.cpp` | DLSS model: `default` (NVIDIA's choice per mode) or `J`, `K`, `L`, `M`. `J` / `K` apply in every mode; `L` / `M` only in Performance and Ultra Performance (elsewhere NVIDIA's default is used: they drew black lines in DLAA). The F1 menu switches it live. |
| `allow_lm_all_modes` | `0` | `NXRT_DLSS_ALLOW_LM_ALL_MODES` | `src/gfx/extras/temporal_dlss.cpp` | `0` (default) keeps the documented preset matrix (`J` / `K` in every mode, `L` only Ultra Performance, `M` only Performance, elsewhere the runtime default). `1` restores the wider historical mapping that applies `L` and `M` in every mode; the first use logs the override. Boolean; read once. |
| `per_network_history` | `0` | `NXRT_DLSS_PER_NETWORK_HISTORY` | `src/gfx/extras/temporal_dlss.cpp` | `0` (default) keeps one global temporal-history slot per quality mode across networks. `1` keeps up to eight bounded slots keyed by network id and quality mode; a network, mode, output size, flag or preset-epoch change recreates its slot, LRU eviction skips the active slot, and a network finalise is queued and drained on the render thread. Boolean; read once; diagnostic gate. |
| `dump_every` | `0` | `NXRT_DLSS_DUMP_EVERY` | `src/gfx/nvn/api_dlss_replay.cpp` | Debugging: evaluation N, 2N,... of a network and the one after each write `dlss_<network>_<evaluation>_in.png` / `_out.png` (input and result, exposed so the input's mean luma shows as 0.18), `_in.bin` (raw rgba16f input), `_mv.bin` (raw rg16f motion vectors) and `_frame.txt` (sizes, jitter, motion vector scale) into the working directory; four pairs at most. `0`: off. |
| `verbose` | `0` | `NXRT_DLSS_VERBOSE` | `src/gfx/extras/temporal_dlss.cpp` | Enable verbose Streamline logging, including informational callbacks in the runtime log. Useful for diagnosing why DLSS-G suppresses interpolation (for example window focus). Applies at the next start. |
| `frame_gen` | `0` | `NXRT_DLSS_FRAME_GEN` | `src/gfx/extras/framegen.cpp` | Frame generation: `0` off; `1` (`dlss`) DLSS Frame Generation through Streamline (also loads Reflex and PCL; needs Windows' hardware-accelerated GPU scheduling, an RTX 40 or newer GPU and the Streamline DLLs of `[upscale] dlss_dll`); `2` DLSS-G loaded but kept off (test aid); `fsr3` FSR 3 frame generation through amd_fidelityfx_vk.dll of the FidelityFX SDK v1.1.4 (its swapchain replaces the renderer's; the device gets 3 more queues). Keep `[latency] mode = off` and vsync off. Applies at the next start. |
| `frame_gen_dll` | `empty` | `NXRT_DLSS_FRAME_GEN_DLL` | `src/gfx/extras/framegen_ffx.cpp` | `frame_gen = fsr3`: path of amd_fidelityfx_vk.dll (v1.1.4). Empty: `upscalers sr3md_fidelityfx_vk.dll` next to the executable, then the executable's folder. |
| `frame_gen_hudless` | `auto` | `NXRT_DLSS_FRAME_GEN_HUDLESS` | `src/gfx/nvn/nvn_framegen.cpp` | Pass the window texture right before the first blended draw after DLSS evaluation as the HUD-less colour buffer for frame generation (`HUDLessColor`). Defaults to on for games whose HUD blends onto the window texture (XC2 NS2) and off otherwise (`0` / `1` overrides). |
| `dump_max` | `8` | `NXRT_DLSS_DUMP_MAX` | `src/gfx/nvn/api_dlss_replay.cpp` | Debugging, `dump_every` only: how many pairs a run may write (`8`). A screen that only appears later in a session (the blade tuning screen) needs a larger cap to be reached. |
| `frame_gen_dump_every` | `0` | `NXRT_DLSS_FRAME_GEN_DUMP_EVERY` | `src/gfx/extras/framegen_ffx.cpp` | Debugging, `frame_gen = fsr3`: every N presented frames (4 at most) writes a real frame, the generated one after it and the next real one as `fg_<frame>_<i>_<real-or-generated>.png` in the working directory (the composition then goes through a callback of ours). |

### `[eh]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `call_what` | `true` | `NXRT_EH_CALL_WHAT` | `src/eh/unwind.cpp` | The uncaught-exception report calls `what()` of exception types derived from `std::exception` (a guest call). `false` prints the type only. |

### `[fatal]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `report_path` | `unset (`<exe path without extension>_fatal.txt`)` | `NXRT_FATAL_REPORT_PATH` | `src/services/logfault.cpp` | Fatal-error report file. Once the key is set, even to empty, its value is used. Empty: no file is written. |
| `terminate` | `true` | `NXRT_FATAL_TERMINATE` | `src/services/logfault.cpp` | `true` ends the process with exit code 5 after a fatal report. `false` returns. |

### `[fps]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `show` | `0` | `none (controls.ini only)` | `src/gfx/play/play.cpp`, `src/gfx/overlay.cpp` | Frame rate counter in a corner of the game window. Off by default. While it is off, the overlay does one atomic read per frame and nothing else. The hotkey (`key`), the Display tab of the F1 page and the launcher's Extras tab can turn it on or off, and the choice is saved. |
| `key` | `F2` | `none (controls.ini only)` | `src/gfx/play/play.cpp` | Keyboard key that shows and hides the counter. The game never receives it, so do not bind the same key to an action. Any SDL scancode name. |
| `corner` | `top_left` | `none (controls.ini only)` | `src/gfx/overlay.cpp` | `top_left`, `top_right`, `bottom_left` or `bottom_right`. |
| `detail` | `1` | `none (controls.ini only)` | `src/gfx/overlay.cpp` | `0` shows the frame rate only, `1` adds the frame time, and `2` also shows the 1% low (the frame rate of the slowest 1% of frames in the last 5 seconds) and the worst frame time in the last half second. The numbers refresh four times a second. |
| `in_screenshots` | `0` | `none (controls.ini only)` | `src/gfx/overlay.cpp` | `0`: a frame being captured (the test tooling's `@shot`, `[nvn] shot_frames`, or the boot screenshots) is drawn without the counter. `1`: the counter appears in the picture. The self-test step `set:fps_in_shots=1` switches it. |
| `menu_lang` | `en` | `none (controls.ini only)` | `src/gfx/play/play_config.cpp`, `src/core/ui_language.cpp` | Language of the in-game overlay menu: `en` (English) or `zh` (Simplified Chinese). The F1 settings page, the Xenoblade 2 navigation chrome, the Graphics Tuner and the detailed counter follow it. When the key is absent the overlay menu uses English. An explicit selection is preserved, including `zh`; loading does not rewrite the file. On save, `zh-hans`, `chinese` and `simplifiedchinese` normalize to canonical `zh`, `en` and `english` normalize to `en`, and an unsupported value uses English. The host display language, `[system] language` and the standalone launcher interface language (including its `[gfx] ui_language` mirror) do not select the overlay menu language. |

### `[screenshot]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `enabled` | `true` | `NXRT_SCREENSHOT_ENABLED` | `src/gfx/screenshot.cpp` | `false` disables the screenshot key and the frame test aid; the F1 page still opens the folder. |
| `dir` | `screenshots` | `NXRT_SCREENSHOT_DIR` | `src/gfx/screenshot.cpp` | Folder for PNG files. Relative paths resolve against the process working directory; absolute paths can select a different location. Created on demand. |
| `key` | `F12` | `NXRT_SCREENSHOT_KEY` | `src/gfx/play/play.cpp` | Keyboard key that saves the composed game picture. Any SDL scancode name; the game never receives it. The F1 page shows the bound key. |
| `frame` | `empty` | `NXRT_SCREENSHOT_FRAME` | `src/gfx/nvn/nvn_present.cpp` | Test aid: capture the composed picture at presented frame N (counted from 1). Not used during normal play. |

### `[fs]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `romfs` | `game/romfs` | `NXRT_FS_ROMFS` | `src/services/common.cpp` | Host folder served as the game's RomFS, relative to the working directory. |
| `save_dir` | `the title's save folder` under `$XDG_DATA_HOME` (XC2 `Xenoblade2NS2RecompPC/save`, XB3 `Xenoblade3NS2RecompPC/save`, XBX `XenobladeXNS2RecompPC/save`) | `NXRT_FS_SAVE_DIR` | `src/services/common.cpp` | Folder for save data. Empty: `$XDG_DATA_HOME/<folder>/save`, falling back to `$HOME/.local/share/<folder>/save`; on Windows `%APPDATA%\<folder>\save`. |
| `exefs` | `empty` | `NXRT_FS_EXEFS` | `src/core/cheats.cpp`, `src/gfx/play/play_ui_about.cpp` | ExeFS folder the runtime reads for the about page and the cheat module lookup. Empty: `./exefs` when it holds `main`, else `game/exefs`. The launch plans also pass `--exefs`. |
| `mods` | `mods` | `NXRT_FS_MODS` | `src/services/fs_romfs.cpp`, `src/core/cheats.cpp` | A folder whose contents overlay the romfs; empty or missing means no mods. |
| `save_backups` | `true` | `NXRT_FS_SAVE_BACKUPS` | `src/services/save_backup.cpp` | Before a save commit changes an account or device save, the save folder as it was (account and device saves with their `.meta` files) is copied to `<save_dir>_backups\<YYYY-MM-DD_HH-MM-SS>\`, laid out exactly like the save folder and named by when that save was made, so restoring is copying one dated folder's contents into the save folder (a `HOW TO RESTORE.txt` sits next to the folders). The backups sit beside the save folder, not in it. A commit that changes nothing copies nothing. A failed backup is logged and the save goes ahead unchanged. F1 > Gameplay toggles it live. |
| `save_backups_recent` | `10` | `NXRT_FS_SAVE_BACKUPS_RECENT` | `src/services/save_backup.cpp` | Backup folders kept: the newest this many (1-1000). |
| `save_backups_days` | `7` | `NXRT_FS_SAVE_BACKUPS_DAYS` | `src/services/save_backup.cpp` | Also kept: the newest backup folder of each of the last this many days that have one (0-1000). |

### `[gfx]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `gpu` | `empty` | `NXRT_GFX_GPU` | `src/gfx/vk_device.cpp` | Vulkan device override: `discrete`, `integrated`, an index from the logged GPU list, or part of the device name. Empty: the discrete GPU with the most video memory, else integrated. A value that matches nothing is logged and the default is used. |
| `validation` | ``true` in debug builds, `false` otherwise` | `NXRT_GFX_VALIDATION` | `src/gfx/vk_device.cpp` | Load VK_LAYER_KHRONOS_validation (with synchronization validation) and count what it reports. Needs the Vulkan SDK; without the layer a warning is logged and the run goes on. |
| `headless` | `false` | `NXRT_GFX_HEADLESS` | `src/gfx/vk_device.cpp`, `src/gfx/scene_runner.cpp` | No window and no surface: rendering goes to offscreen images (screenshots and automated tests). |
| `vma_tex_pool` | `true` | `NXRT_GFX_VMA_TEX_POOL` | `src/gfx/vk_device.cpp` | Dedicated VMA pool for streamed textures: an image that is sampled only (no attachment, storage or transient use), single-sampled and optimally tiled is allocated from its own pool of 64 MiB blocks instead of the default pools, so the scenery textures the game creates and destroys at every area switch do not fragment the memory the render targets live in. An image bigger than one block, or one whose memory type does not fit the pool, falls back to the default pools. `false` puts every image back into the default pools (before/after runs). |
| `hidden` | `false` | `NXRT_GFX_HIDDEN` | `src/gfx/platform.cpp` | Create the window hidden. CTest sets it to 1. |
| `present_mode` | `fifo` | `NXRT_GFX_PRESENT_MODE` | `src/gfx/vk_renderer.cpp` | `fifo`, `fifo_relaxed`, `mailbox` or `immediate`. Wins over `[display] vsync` of controls.ini: set, this key decides, otherwise vsync does. A mode the surface does not offer falls back (mailbox to immediate to fifo). |
| `disallow_fse` | ``false` (AMD: `true`)` | `NXRT_GFX_DISALLOW_FSE` | `src/gfx/vk_renderer.cpp` | No full-screen exclusive presentation: the swap chain stays a windowed one. Off by default on AMD, where the exclusive swap chain with DWM/MPO flickers in full screen. |
| `frames_in_flight` | `2` | `NXRT_GFX_FRAMES_IN_FLIGHT` | `src/gfx/vk_renderer.cpp` | Frames the CPU may record ahead of the GPU, 1 to 3. |
| `swapchain_images` | `0` | `NXRT_GFX_SWAPCHAIN_IMAGES` | `src/gfx/vk_renderer.cpp` | Swapchain images to ask for. `0` (the default) is one more than the surface's minimum, which keeps a composited borderless window from blocking the render thread inside the driver at higher resolutions. `2` asks for exactly the minimum if a spare image costs latency on your setup. |
| `overlay_key` | `F1` | `NXRT_GFX_OVERLAY_KEY` | `src/gfx/overlay.cpp` | SDL scancode name of the key that shows and hides the ImGui overlay. |
| `overlay_pad` | `minus+plus` | `NXRT_GFX_OVERLAY_PAD` | `src/gfx/overlay.cpp` | The pad chord that shows and hides the overlay: Switch buttons (after the player's mapping) joined by `+` (`a b x y l r zl zr plus minus up down left right lstick rstick`), `none` = no chord. The buttons of the press stay away from the game until released. While the overlay is up the pad drives its gamepad navigation (A activate, B back, d-pad or left stick move, L / R switch the menu's tabs) and the game gets no input. |
| `screenshot` | `empty` | `NXRT_GFX_SCREENSHOT` | `src/gfx/scene_runner.cpp` | PNG path: the frame loop writes the presented image of `screenshot_frame` there. |
| `screenshot_frame` | `60` | `NXRT_GFX_SCREENSHOT_FRAME` | `src/gfx/scene_runner.cpp` | Frame number captured when `screenshot` is set. |
| `log_fps` | `false` | `NXRT_GFX_LOG_FPS` | `src/gfx/vk_renderer.cpp` | `1` writes one line a second with the presented frame rate and the GPU time of the present command buffer (output pass, FSR 1). |
| `astc_quality` | ``high` (`fast` with the C++ build of bc7e)` | `NXRT_GFX_ASTC_QUALITY` | `src/gfx/nvn/nvn_texdata.cpp` | How the game's ASTC textures reach this GPU (it cannot sample ASTC). `fast`: transcode to BC7 at the preset `[nvn] bc7_quality` (default 3) and cache it; the default when the transcoder was built without ISPC (bc7e translated to C++, about 3 to 4 times slower; tools/textures/README.md). `high` (default with the ISPC build): the same at first, so nothing waits, then a background pool re-encodes each texture with bc7e preset 5 (`veryslow`; 3 with the C++ build; `[nvn] bc7_quality` when higher) and writes it to `bc7_cache` next to the fast entry; the next start finds it first and the texture is sharper for no frame cost. Fast entries (including the setup tool's BC5 and RGBA8 entries) keep working until a high one exists. `uncompressed`: every ASTC texture is decoded to RGBA8 (4 times the video memory of BC7, 4 to 16 times that of ASTC), the cache is not used, and the log gives the running estimate ("uncompressed ASTC textures so far... MB as RGBA8 (BC7 would be...)"). Applies at the next start; the F1 Graphics page and controls.ini `[display] astc_quality` set it unless this key is set. Sparse (virtual) textures keep their own transcode (`[nvn] sparse_bc7_quality`). |
| `astc_upgrade_threads` | `max(1, min(4, cpus / 6))` | `NXRT_GFX_ASTC_UPGRADE_THREADS` | `src/gfx/nvn/nvn_texup.cpp` | Below-normal-priority threads of the `high` background re-encode. `0` turns the re-encode off (the cache then stays at the fast preset). |
| `astc_upgrade_mb` | `192` | `NXRT_GFX_ASTC_UPGRADE_MB` | `src/gfx/nvn/nvn_texup.cpp` | Memory for the source snapshots of waiting and running re-encodes. A texture that does not fit is left for a later run. |
| `window_width` | `empty (`0`) = the display's own width` | `NXRT_GFX_WINDOW_WIDTH` | `xc2/src/xc2_boot.cpp` | Width of the window created at start. The window is the swapchain, so this is what the player sees; empty or 0 takes the display's size, because the game composes at 2160p docked whatever the window is (`switch2.cpp` `vi_query_buffer_max_resolution`), and a smaller window throws that composite away. |
| `window_height` | `empty (`0`) = the display's own height` | `NXRT_GFX_WINDOW_HEIGHT` | `xc2/src/xc2_boot.cpp` | Height of the window created at start; empty or 0 takes the display's size. |
| `render_scale_min_width` | `0` | `NXRT_GFX_RENDER_SCALE_MIN_WIDTH` | `src/gfx/nvn/nvn_gpu_texture.cpp` | With `[gfx] render_scale`: textures narrower than this keep their size. 0 = every qualifying texture scales. Read at start. |
| `output_scale` | `follows `render_scale`` | `NXRT_GFX_OUTPUT_SCALE` | `src/gfx/nvn/nvn_gpu_texture.cpp` | Scale of the render targets at least `[gfx] output_min_width` wide (the game's output side; in XC2 NS2 the 1920x1080 set the upscaler writes), while narrower targets keep `render_scale`: setting both sets the upscaler's input and output sizes apart. Taller output-side targets (XC2's own 3840x2160 set) are never enlarged past output scale x 1080 lines. With `[upscale] render_quality` set, it is derived from `[am] resolution` instead. |
| `output_min_width` | `1920` | `NXRT_GFX_OUTPUT_MIN_WIDTH` | `src/gfx/nvn/nvn_gpu_texture.cpp` | Width from which a render target counts as the output side and takes `[gfx] output_scale`. |
| `qte_ring_smooth` | `true` | `NXRT_GFX_QTE_RING_SMOOTH` | `xc2/src/xc2_boot.cpp` | Interpolate the shrinking QTE ring (`POL_ring_v2`, shared by Blade Special and Salvaging QTEs) at render rate on top of its 30 Hz logic updates using exact 1-tick PLL-smoothed vertex scaling. `false` leaves the game's 30 Hz ring updates untouched. Read at start. |

### `[hdr]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `mode` | `off` | `NXRT_HDR_MODE` | `src/gfx/extras/extras_state.cpp` | Off by default. The film overlay does not encode HDR10. HDR output: `off`, `auto` (HDR when the display and Windows offer it), `on`, or `native` (as `on`, with the levels the game declares for an HDR TV on Switch 2: the `nn::vi` standard content luminance range is paper white unless `paper_white_nits` is set, the extended range or the NVN2 window content metadata is the content maximum in the swapchain's HDR metadata; NVN2 window colour space and HDR metadata calls are recorded too; one `HDR native:` log line gives the decision). Play mode reads the `[hdr]` section of `controls.ini` instead; this key only applies to code that does not load that file. The environment variable overrides the file in play mode. When the game started with HDR (`auto` or `on`, and the display showed HDR), switching to `off` and back applies live; started with `off`, nothing of HDR is set up (no cost) and turning it on applies at the next start. The F1 menu offers `native` only when the game declares HDR levels (Xenoblade declares none, so there it would change nothing). |
| `format` | `auto` | `NXRT_HDR_FORMAT` | `src/gfx/extras/extras_state.cpp` | Swapchain format: `auto` (HDR10 when offered, else scRGB), `hdr10` or `scrgb`. Same reading rules as `hdr` `mode`. Applies live when the HDR scene was set up at the start. |
| `peak_nits` | `0` | `NXRT_HDR_PEAK_NITS` | `src/gfx/extras/extras_state.cpp` | Peak brightness in nits: `0` takes the display's reported peak (1000 when it reports none), otherwise 200 to 10000. Same reading rules as `hdr` `mode`. Applies live. |
| `paper_white_nits` | `0` | `NXRT_HDR_PAPER_WHITE_NITS` | `src/gfx/extras/extras_state.cpp` | Brightness of SDR white in nits: `0` takes Windows' SDR content brightness when HDR is on there (203 otherwise), otherwise 80 to 500. Same reading rules as `hdr` `mode`. Applies live. |
| `highlight_boost` | `1` | `NXRT_HDR_HIGHLIGHT_BOOST` | `src/gfx/extras/extras_state.cpp` | How far highlights go above the game's own white: 0 keeps the SDR look, 1 lets them reach the peak, 2 is the most. Same reading rules as `hdr` `mode`. Applies live. |
| `ui_white_nits` | `0` | `NXRT_HDR_UI_WHITE_NITS` | `src/gfx/extras/extras_state.cpp`, `src/gfx/nvn/nvn_hdr_ui.cpp` | Brightness of the game's own UI (menus, HUD, subtitles) in nits: `0` matches paper white, otherwise 80 to 500. Works where the UI split (`hdr` `ui_split`) finds the UI; a frame without the copy before the UI boosts the UI with the rest of the picture. Same reading rules as `hdr` `mode`. Applies live (F1 Graphics page, HDR UI brightness). |
| `deband` | `true` | `NXRT_HDR_DEBAND` | `src/gfx/extras/extras_state.cpp`, `src/gfx/nvn/nvn_present.cpp` | Hides the steps (banding) of the game's 8-bit picture once HDR stretches it, in skies, fog and glows: a fine fixed noise of one 8-bit step before the HDR encode, none at pure black or white. HDR output only. Same reading rules as `hdr` `mode`. Applies live (F1 Graphics page, HDR debanding). |
| `ui_split` | `true` | `NXRT_HDR_UI_SPLIT` | `src/gfx/nvn/nvn_hdr_ui.cpp` | Keeps the game's UI out of the HDR highlight expansion: the window texture is copied just before the first blended draw into it (the scene before the UI), and pixels the UI changed stay at paper white. Read from nxrt.ini in play mode too. Off expands the whole picture. Applies at the next start. |
| `keep_highlights` | `true` | `NXRT_HDR_KEEP_HIGHLIGHTS` | `src/gfx/extras/hdr_nvn.cpp`, `src/gfx/nvn/nvn_present.cpp`, `src/gfx/nvn/api_dlss_replay.cpp` | Real HDR for the HDR style `accurate`: the game's tone-map shaders are patched so that above about mid grey, where the game squeezes the sky and lights toward white, brightness follows the scene's own values instead (read live from the game's grading volume); below that the picture is the game's. The upscaler's output and the window are kept as float16, and the output pass fits the result to `peak_nits`. While the output is SDR the shaders run unpatched. Off: HDR stretches the 8-bit picture instead. Applies at the next start. |
| `style` | `accurate` | `NXRT_HDR_STYLE` | `src/gfx/extras/extras_state.cpp`, `src/gfx/nvn/nvn_present.cpp` | The HDR look. `accurate`: the game's own picture plus the brightness its highlights really have (with `keep_highlights`), fitted to `peak_nits`. `vivid`: the picture stretched toward the peak, `highlight_boost` sets how far. Also in the F1 menu (HDR style). Same reading rules as `hdr` `mode`. Applies live. |

### `[hle]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `trace` | `empty` | `NXRT_HLE_TRACE` | `src/core/dispatch.cpp` | Name prefix of the imports to log. Every call of an import whose name starts with it is logged in order (`hle-trace #n name(x0..x3) lr -> result`). Empty: off. Use it to see the order in which the game calls an API during start-up. |
| `trace_limit` | `20000` | `NXRT_HLE_TRACE_LIMIT` | `src/core/dispatch.cpp` | Number of traced calls logged before `hle` `trace` stops logging. |

### `[host]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `handheld` | `auto` | `NXRT_HOST_HANDHELD` | `src/host_device.cpp` | `auto`: a handheld when Steam sets `SteamDeck=1`, or the board's SMBIOS product name is Jupiter or Galileo (Steam Deck LCD / OLED) or its family starts with `Legion Go S`. The board is read from the registry (`HKLM\HARDWARE\DESCRIPTION\System\BIOS`, which Wine fills too), else from `Z:\sys\class\dmi\id` under Wine. Logged as `host: handheld: yes/no (why)`. On a handheld, `[display] render_scale` auto renders at the window's size instead of at least 1920x1080, and `[prompts] style` auto keeps the controller's prompts when the trackpad, touchscreen or on-screen keyboard send mouse or keyboard input. `on` / `off` force it either way (other handhelds: `on`). Read once. |

### `[input]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `jc2_mouse` | `auto` (a title may default it to `off`) | `NXRT_INPUT_JC2_MOUSE` | `src/services/hid.cpp` | Joy-Con 2 mouse from the PC mouse. `off`: the game sees no Joy-Con 2 mouse. `on`: in play the mouse is never captured for the camera and always drives the Joy-Con 2 mouse. `auto`: the Joy-Con 2 mouse is on its surface whenever the camera does not hold the mouse (menus, `capture_mouse = false`, or the camera code yielding it). |
| `jc2_clicks` | `both` | `NXRT_INPUT_JC2_CLICKS` | `src/gfx/play/play.cpp` | Which input makes a mouse click: `both`, `device` (a real mouse) or `mouse` (the pointer only). |

### `[ipc]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `stub_result` | `0xBCBD5` | `NXRT_IPC_STUB_RESULT` | `src/ipc/stub.cpp`, `src/ipc/ipc.cpp` | Result every stub-service command and every unknown command of a real service answers (logged at Warn once per command). `0` answers success with an empty reply (bring-up probe only: the guest then reads zeros and gets no objects). Pokopia does not need it: see IPC_ANSWERS.md. |

### `[kernel]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `wait_stats` | `0` | `NXRT_KERNEL_WAIT_STATS` | `src/kernel/kernel_sync.cpp` | Seconds between log lines of per-thread kernel wait statistics (blocks per wait kind, time blocked, wake latency histogram, the thread's priority and core). `0` is off. |
| `spin_us` | `0` | `NXRT_KERNEL_SPIN_US` | `src/kernel/kernel_sync.cpp` | A guest thread about to sleep in WaitForAddress, ArbitrateLock or WaitProcessWideKeyAtomic first polls its wake flag this many microseconds with the kernel lock released. Off by default: 40 us caught 81 % of the main thread's waits but did not change the frame rate. |
| `lock_spin_us` | `0` | `NXRT_KERNEL_LOCK_SPIN_US` | `src/kernel/kernel_sync.cpp` | Experiment: ArbitrateLock polls the mutex word this many microseconds before it queues as a waiter, and returns (the guest retries) when the owner releases it, so no hand-over to a sleeping thread happens. `0` is off. |
| `thread_log` | `false` | `NXRT_KERNEL_THREAD_LOG` | `src/kernel/thread_diag.cpp` | Diagnostic: every nn::os::CreateThread, SetThreadName, SetThreadCoreMask, GetThreadAvailableCoreMask and GetCurrentCoreNumber call is logged (tag `threads`) with its arguments, the guest thread it made and the caller's guest backtrace. How a game sizes its thread pools. |
| `occupancy` | `0` | `NXRT_KERNEL_OCCUPANCY` | `src/kernel/occupancy.cpp` | Diagnostic, seconds between reports: how many threads of each named game thread pool are not blocked while main is blocked and while it runs (sampled every 250 us), which threads end main's waits and for how long it had waited, and kernel-lock contention. Guest threads take the game's names in the log while it is on. `0` is off. |

### `[latency]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `pace` | `main` (`present` when the title sets `game::Info::present_interval_hz`) | `NXRT_LATENCY_PACE` | `src/gfx/extras/lowlat.cpp`, `src/gfx/play/play.cpp`, `src/gfx/nvn/nvn_present.cpp` | Where the frame limiter waits. `main`: at the game's frame boundary, before the input is sampled. The picture shown was simulated one render time earlier, not one queue depth earlier. `present`: inside the present call. In both modes, a present that no boundary paced still waits in the present call. Read once. |
| `reflex_limiter` | `false` | `NXRT_LATENCY_REFLEX_LIMITER` | `src/gfx/extras/lowlat.cpp`, `src/gfx/play/play.cpp` | `true` keeps the frame limiter's wait at the frame boundary while Reflex is on. By default Reflex's own sleep (minimum interval = the frame cap) paces the frame and the limiter waits only when Reflex is not active. Read once. |
| `vsync_cap` | `true` | `NXRT_LATENCY_VSYNC_CAP` | `src/gfx/play/play.cpp` | With vsync on and no frame cap below the display's refresh rate, the frame limiter holds 0.05% under the refresh rate so the swapchain queue stays empty and the input-to-present delay does not grow with the queue. `false`: no cap, the display alone paces. Read once. |
| `mode` | `off` | `NXRT_LATENCY_MODE` | `src/gfx/extras/extras_state.cpp` | Low latency: `off`, `auto` (whichever of NVIDIA Reflex or AMD Anti-Lag 2 the GPU has), `on` or `boost` (Reflex boost). Play mode reads the `[latency]` section of `controls.ini` instead; the environment variable overrides the file. Applies at the next start. |
| `frames_ahead` | `1` | `NXRT_LATENCY_FRAMES_AHEAD` | `src/gfx/extras/lowlat.cpp` | With the mode on, the simulation of a frame starts only when at most this many earlier frames are still on their way to the screen. -1 to 3 (-1 turns the wait off). Same reading rules as `latency` `mode`. Applies at the next start. |
| `log_timings` | `0` | `NXRT_LATENCY_LOG_TIMINGS` | `src/gfx/extras/extras_state.cpp` | `1` writes one line of Reflex timings to the log every second. Same reading rules as `latency` `mode`. Applies at the next start. |
| `ab_toggle_s` | `0` | `NXRT_LATENCY_AB_TOGGLE_S` | `src/gfx/extras/lowlat.cpp` | Test aid, not a user setting: flips the low-latency mode on and off every N seconds and resets the timing averages, for A/B comparisons. `0`: off. |

### `[log]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `path` | `nxrt.log` | `NXRT_LOG`, `NXRT_LOG_PATH` | `src/diag/log.cpp` | Log file. An empty value writes no file. The runtime checks `NXRT_LOG` first, then `NXRT_LOG_PATH` or `[log] path`, then the launch plan's `--log` argument; when none is set it uses `nxrt.log` in the working directory. |
| `level` | `info` | `NXRT_LOG_LEVEL` | `src/diag/log.cpp` | Lowest level written: `error`, `warn`, `info`, `debug`, `trace`, or `0` to `4`. An unrecognised value keeps the level set in code. |

The runtime writes the first occurrence of each tracked severity, tag and formatted message, then
counts matching repetitions. It emits a cumulative count after 4,096 additional repeats, when an
entry is evicted, or on an explicit flush or shutdown. Up to 1,024 recently seen messages are
tracked. Messages are compared after the normal formatting and 2,000-byte length limit; distinct
messages that differ only past that boundary share a key. This does not impose a total log-size
limit, and the first occurrence keeps its normal line format.

### `[media]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `movie` | `mf` | `NXRT_MEDIA_MOVIE` | `src/media/movie_mf.cpp` | `mf`: the game's `movie::` imports (Extractor, Decoder, MediaData, Buffer) are answered on Windows Media Foundation. `off`: the library compiled into subsdk0 runs (it needs the NVDEC/VIC driver, which does not exist here, so no movie plays). |
| `movie_log` | `false` | `NXRT_MEDIA_MOVIE_LOG` | `src/media/movie_mf.cpp` | One log line per sample read and per input buffer sent to a decoder. Very verbose. |
| `movie_preroll` | `true` | `NXRT_MEDIA_MOVIE_PREROLL` | `src/media/movie_mf.cpp` | When the game has selected every audio and video track of a movie, `SelectTrack` waits (at most 2 s) for the first decoded samples, on the thread that sets the movie up, so the main thread's first `GetSampleTime` does not wait for the decoder to start. |
| `movies` | `host` | `NXRT_MEDIA_MOVIES` | `src/media/movie_vdec.cpp` | Switch 2 titles with `game::Info::movie_video_decoder` (Xenoblade 2 with its DLC movies): `host` decodes AV1 with dav1d into the player's CPU frames; `skip` makes every movie fail to open. Diagnostic only: XC2's player does not recover from a failed open (the screen stays on the next scene's background), so `skip` is not a play option. |
| `movie_lookahead` | `true` | `NXRT_MEDIA_MOVIE_LOOKAHEAD` | `src/media/movie_mf.cpp` | When every selected track reaches its end, the reader is positioned at the start and the first samples are decoded ahead, so `SeekTo(0)` of a looping movie swaps them in at once. |
| `movie_async_close` | `true` | `NXRT_MEDIA_MOVIE_ASYNC_CLOSE` | `src/media/movie_mf.cpp` | The extractor destructor returns at once; a short-lived thread joins the reader thread and releases the Media Foundation objects instead of blocking the caller. |
| `video_decoder` | `library` | `NXRT_MEDIA_VIDEO_DECODER` | `src/media/video_codec.cpp` | `library` decodes VP9/VP8/AV1 on the host, `guest` leaves it to the game's own code, `hle`/`host` replace the library's `movie::VideoDecoder` with the CPU-frame one (experimental: the player must consume CPU frames, which XC2's does not), `off` disables video. |
| `video_decoder_threads` | `0` | `NXRT_MEDIA_VIDEO_DECODER_THREADS` | `src/media/video_codec.cpp` | Decoder worker count (1-16). A nonpositive value selects half the reported hardware threads, with a minimum of four and a maximum of eight. Title defaults may override the generic default. |
| `movie_timer_poke` | `1` | `NXRT_MEDIA_MOVIE_TIMER_POKE` | `src/media/movie_trace.cpp` | Keep the player's timer alive while a movie runs; without it the picture freezes for seconds. |
| `movie_pts_shift_ms` | `0` | `NXRT_MEDIA_MOVIE_PTS_SHIFT_MS` | `src/media/video_codec.cpp` | Audio/video offset handed to the player, in milliseconds. `0`: no offset. Raise it when a device runs far enough behind that the picture leads the sound. |
| `movie_audio` | `1` | `NXRT_MEDIA_MOVIE_AUDIO` | `src/media/movie_adec.cpp` | Decode the film's own audio track on the host. Requires a runtime built with libvorbis (`NXRT_HAVE_VORBIS=1`). |
| `movie_pts_wallclock` | `0` | `NXRT_MEDIA_MOVIE_PTS_WALLCLOCK` | `src/media/video_codec.cpp` | Take movie timestamps from the host clock instead of the game's tick (debugging aid). |
| `hwdec` | `on` | `NXRT_MEDIA_HWDEC` | `src/media/video_ffmpeg.cpp` | Hardware decoding of the movie's VP8/VP9/AV1 through FFmpeg libavcodec's hardware decoder on the GPU (`hwdec_backend` picks which one); off keeps libvpx/dav1d on the CPU. A GPU without the hardware decoder falls back to the CPU decoders on its own. |
| `hwdec_nvdec` | `false` | `NXRT_MEDIA_HWDEC_NVDEC` | `src/media/video_codec.cpp` | Our own nvcuvid backend (`video_nvdec.cpp`) as a last resort after FFmpeg's hwaccel. Off by default: the driver's AV1 parser rejects the one-temporal-unit-per-packet framing and the first packet dies inside `nvcuvid.dll`, and a crash there kills the process, so it must not be what a player falls into. Turn it on only to work on that framing. |
| `hwdec_backend` | `auto` | `NXRT_MEDIA_HWDEC_BACKEND` | `src/media/video_ffmpeg.cpp` | Which hardware decode the film uses: `d3d11va` (the long-standing path), `vulkan` (FFmpeg's Vulkan Video decode) or `cuda` (FFmpeg's NVDEC hwaccel). `auto` walks a ladder per render GPU: NVIDIA `vulkan -> cuda -> d3d11va`, AMD `vulkan -> d3d11va`, everyone else `d3d11va`. A backend that crashes the process is skipped on the next start through `hwdec.guard` beside `nxrt.ini`; delete that file to try from the top again. Every step is FFmpeg's own hwaccel, so packet framing, DPB and vendor quirks stay inside libavcodec, and all of them hand back NV12 through `av_hwframe_transfer_data`; the CPU decoders stay the fallback. |

### `[memory]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `heap_gb` | `6` | `NXRT_MEMORY_HEAP_GB` | `src/mem/memory.cpp` | Heap section reserve in GiB, from 1 to 1024. Out of range: a warning is logged and 6 is used. Read only when `mem::Config.heap_reserve` is 0. |
| `heap_section` | `auto` | `NXRT_MEMORY_HEAP_SECTION` | `src/mem/memory.cpp` | `auto`: the heap is a pagefile-backed section, except under Wine (Proton, SteamOS), where it is private memory: Wine backs sections with shared files and Linux GPU drivers import only anonymous memory, so a section leaves memory pools unimportable and every draw reads the dummy buffer. `1`: always a section. `0`: always private memory (to try the Wine path on Windows). Without a section there are no alias views and no private views: pools import at their own address and `pool_mirror` is off. |
| `app_memory_mb` | ``0` (= 3285, 0xCD500000 bytes)` | `NXRT_MEMORY_APP_MEMORY_MB` | `src/kernel/svc_info.cpp`, `svc_memory.cpp` | Physical memory the process is told it has: GetInfo TotalMemorySize, and the ceiling of SetHeapSize together with the module images and 64 MiB. |
| `limit_gb` | `8` | `NXRT_MEMORY_LIMIT_GB` | `src/diag/memguard.cpp` | Limit in GB for the process's host memory (private commit without the video memory the process has in use: Windows charges that to the commit too). Zero, negative or non-numeric: 8. |
| `ww_span` | `1` | `NXRT_MEMORY_WW_SPAN` | `src/mem/write_watch.cpp` | 1 queries GetWriteWatch once per coalesced span of armed pages; 0 falls back to one query per 64 KiB granule. The span query's RESET also clears the watch bits of the unarmed pages it skips, so a caller that later depends on those pages being reported can miss writes; kept as a diagnostic switch. |
| `poll_ms` | `250` | `NXRT_MEMORY_POLL_MS` | `src/diag/memguard.cpp` | Memory guard poll interval in milliseconds. Zero or negative: 250. |
| `fast_query` | `true` | `NXRT_MEMORY_FAST_QUERY` | `src/mem/memory.cpp` | Answer `is_mapped`, `protect` and the write tracker's arm (`src/mem/write_watch.cpp`) for ranges inside the heap view from a per-page table instead of `VirtualQuery` (which walks every page of the run on a section view). `false` goes back to `VirtualQuery`; for before/after measurements. Read once. |
| `vamm_write_watch` | `true` | `NXRT_MEMORY_VAMM_WRITE_WATCH` | `src/mem/write_watch.cpp` | Write tracking may cover the alias window where MapPhysicalMemory commits pages (nn::os VAMM, XC2 NS2's mesh pools), through each reservation's write-watch record. Off: those pages get no device-local copy. Read at start. |
| `ww_arm_wait_ms` | `2` | `NXRT_MEMORY_WW_ARM_WAIT_MS` | `src/mem/write_watch.cpp` | Maximum wait in milliseconds when arming write-watch ranges requires the region lock or the process-wide region table. If the bound expires, arming is abandoned; `0` waits without a bound. Read once. |

### `[mods]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `order` | `empty` | `NXRT_MODS_ORDER` | `src/services/fs_romfs.cpp` | Mod folders from highest priority to lowest, comma separated (`A,B`). A nameless folder follows alphabetically, and when two mods provide the same file the higher one wins it whole. Keyed on the folder name: renaming a folder resets its position. |
| `disabled` | `empty` | `NXRT_MODS_DISABLED` | `src/services/fs_romfs.cpp` | Mod folders that are not loaded, comma separated. The runtime logs each mod it applied with its replaced/added counts, so a mod that does nothing is visible. |
| `pending_rebuild` | `empty` | `NXRT_MODS_PENDING_REBUILD` | `src/services/fs_romfs.cpp` | Mod folders held off (including their romfs) until Set up rebuilds their M3 code patches or `.text` cheats, comma separated. Cleared by setup after linking. |
| `wismt_strict` | `true` | `NXRT_MODS_WISMT_STRICT` | `src/services/fs_romfs.cpp` | Switch 1 model mods (`.wismt`) get the 3.0.1 shaders of the model they replace, so temporal upscalers keep motion vectors and do not ghost. On: only when the two shader tables line up name for name; a mod that does not keep its own shaders. Off: match on the shader count alone. |
| `wismt_donor` | `empty` | `NXRT_MODS_WISMT_DONOR` | `src/services/fs_romfs.cpp` | Shader graft for a Switch 1 `.wismt` mod from a named donor: comma-separated `<served path>=<donor path>` pairs, case-insensitive. The `wismt_strict` graft then takes the 3.0.1 shaders of the stock `<donor path>` model instead of the same-basename model. Empty: same basename only. |

### `[net]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `offline` | `true` | `NXRT_NET_OFFLINE` | `src/services/network.cpp` | `true`: no connection, no friends and no BCAT data (the start-up log line says so). |

### `[nvn]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `accept_unlinked` | `true` | `NXRT_NVN_ACCEPT_UNLINKED` | `src/gfx/nvn/api_program.cpp` | `nvnProgramSetShaders` returns success for a program whose shader block is missing from the shader cache (the program stays unlinked, its draws are skipped). `false` returns failure, which makes the game rebuild that shader on every bind. Read once. |
| `cmdmem_callback` | `true` | `NXRT_NVN_CMDMEM_CALLBACK` | `src/gfx/nvn/api_cmdbuf.cpp` | A recording that runs out of the command or control memory the game added (the console usage is modelled per record) calls the game's command buffer memory callback, on the recording thread after the NVN call, so the game adds memory itself. `false` never calls it: such lists go in the buffer's overflow ring. Read once. |
| `pool_view` | `true` | `NXRT_NVN_POOL_VIEW` | `src/gfx/nvn/nvn_gpu_pool.cpp` | Import a memory pool for the GPU through a small private view of the heap section instead of the pool's own address in the multi-gigabyte primary view. `false` for before/after runs. Read once. |
| `pool_mirror` | `on` | `NXRT_NVN_POOL_MIRROR` | `src/gfx/nvn/nvn_gpu_pool.cpp` | Also the F1 page's "Faster GPU memory" (`[display] fast_gpu_memory` in controls.ini), which applies when this key is not set. The launcher does not expose `pool_mirror`; its Graphics page exposes `mirror_capture` and `present_ahead` instead. `on` (default): a memory pool that draws read vertices, indices or uniform blocks from gets a device-local copy, so draws stop reading host memory over PCIe. Pages are copied at the start of a submission after a draw wanted them; the CPU's writes are seen by page protection (`src/mem/write_watch.cpp`) and the GPU's by the replay, and a page that changed is read from the pool until it is copied again. A pool whose writes cannot be tracked (outside the heap's primary view, or `pool_view = false`) gets no copy. `off`: draws read the pools in host memory, and `mirror_capture` is off even when set to `on` or `auto`. Read once. |
| `compute_out_lazy` | `true` | `NXRT_NVN_COMPUTE_OUT_LAZY` | `src/gfx/nvn/nvn_gpu_pool.cpp` | Compute results written into the pool copy stay there after their submission, their pages guarded (no access for the CPU): draws read the copy, other GPU readers get them copied back first, and the CPU's first touch (or nvnMemoryPool/BufferInvalidateMappedRange) copies them back on demand; pages the CPU read once go back at the end of every submission. `false`: every result goes back at the end of its submission and before any non-dispatch command. Stats: the `compute out` line every 10 s. |
| `tex_write_watch` | `true` | `NXRT_NVN_TEX_WRITE_WATCH` | `src/gfx/nvn/nvn_gpu_texture.cpp` | A texture in a CPU_UNCACHED memory pool is written by the game without FlushMappedRange (the console's CPU writes are coherent). After its upload its storage pages are made read-only (`src/mem/write_watch.cpp`); at the start of each submission the pages the CPU wrote since count as flushed, and the textures there are uploaded again before their next use. ACNH's glyph cache needs it (new characters drew as nothing). `false`: off. Read once. |
| `pool_mirror_mb` | `from the card` | `NXRT_NVN_POOL_MIRROR_MB` | `src/gfx/nvn/nvn_gpu_pool.cpp`, `nvn_mirror_cap.h` | Most video memory the pool copies may take in all; a pool that would go over it stays in host memory. Not set: a quarter of the largest device-local heap, at most 8192 MiB, and no copies at all under 4 GiB of video memory. A value set here wins (0: no copies). The chosen cap is logged (`nvn.pool: pool copies: cap...`). Read once. |
| `mirror_valid_s` | `60` | `NXRT_NVN_MIRROR_VALID_S` | `src/gfx/nvn/nvn_gpu_pool.cpp` | How long a page of a pool copy may stay valid without being copied again, in seconds (`0` = never release). A valid page is armed, so every write-watch poll scans it: the pages the game uploads once stay armed for the whole session, which makes a long session poll more pages than the working set. A released page costs one copy the next time a draw binds it, so the armed set follows the working set instead of everything ever touched. |
| `fb_debug_hash` | `empty` | `NXRT_NVN_FB_DEBUG_HASH` | `src/gfx/nvn/nvn_replay.cpp` | With `[nvn] fb_debug = 1`: the fragment-shader hash prefix whose sampler bindings are reported ("17cdd28d" is the one used). Empty reports every binding that ends up as a self-sampled attachment, capped at 500 lines. |
| `fb_reuse` | `1` | `NXRT_NVN_FB_REUSE` | `src/gfx/nvn/nvn_replay.cpp` | Reuse the feedback attachment snapshot (`FbClone`) across consecutive self-sampling draws in the same render-target set when no barrier, render-target change, clear, copy, downsample, dispatch, submission boundary, or non-feedback write intervenes. `0` copies on every self-sampling draw. Read once. |
| `feedback_loop_hw` | `true (AMD: false)` | `NXRT_NVN_FEEDBACK_LOOP_HW` | `src/gfx/nvn/nvn_replay.cpp` | Use `VK_EXT_attachment_feedback_loop_layout` when a draw samples its own colour attachment in place (zero-copy self-sampling). Default follows the GPU vendor: on except AMD (`0x1002`), where the snapshot copy is taken instead because in-place self-sampling flickers on RDNA 4 (unstable shadows in the XC3 opening); `fb_reuse` then governs the snapshot reuse. Explicit `true` forces zero-copy on AMD (before/after runs). Read once. |
| `cpu_readable_rt` | `true` | `NXRT_NVN_CPU_READABLE_RT` | `src/gfx/nvn/nvn_gpu_texture.cpp`, `src/gfx/nvn/nvn_replay.cpp` | Keep a CPU-readable colour render target at its NVN size (`attachment_scale` returns 1) and copy it back into the game's pool storage when the submission ends, for games on unified memory that read GPU results without `nvnTextureReadTexels` (XC3's save-slot picture). A target qualifies when it is a 2D single-layer uncompressed block-linear colour target, outside a `CPU_NO_ACCESS` pool, and at most 4 MiB. `false`: such targets may be scaled like any other render target and are not copied back; the 1x1 luminance path is not gated by this key. Read once. |
| `rt_readback_log` | `false` | `NXRT_NVN_RT_READBACK_LOG` | `src/gfx/nvn/nvn_replay.cpp` | Diagnostic for the 1x1 render-target readback: every 600th copy of each target logs the value written into the pool with the lowest and highest seen so far (`rt_cpu_readback: texture... copy N: value (low..., high...)`). Off by default; turning it on only adds log lines. It is the auto-exposure proof: the luminance the game reads must move as the scene brightens or darkens. Read once. |
| `depth_bias_force_unorm` | `false` | `NXRT_NVN_DEPTH_BIAS_FORCE_UNORM` | `src/gfx/vk_device.cpp`, `src/gfx/nvn/nvn_replay.cpp` | Opt-in `VK_EXT_depth_bias_control` (`FORCE_UNORM` representation via `vkCmdSetDepthBias2EXT`) for drivers that scale `D32_SFLOAT` depth bias by fragment exponent. Off by default because forcing `FORCE_UNORM` globally produces shadow-acne bands on RTX 40/50 GPUs. Read once. |
| `pass_barriers` | `tracked` | `NXRT_NVN_PASS_BARRIERS` | `src/gfx/nvn/nvn_replay.cpp`, `nvn_gpu.cpp` | Also the launcher's and the F1 page's "Fewer GPU pipeline waits" (`[display] fewer_gpu_waits` in controls.ini), which applies when this key is not set. `tracked` (default): a render pass that only wrote its attachments ends without a full barrier (the following pass that uses those images gets the barrier it needs), and image layout changes wait only for the stages of the old layout instead of all commands. `full`: a barrier on all commands and all memory after every pass. Read once. |
| `gpuperf_ab` | `0` | `NXRT_NVN_GPUPERF_AB` | `src/gfx/nvn/nvn_replay.cpp` | Measurement only. N > 0: `pool_mirror` and `pass_barriers` are off in even windows of N presents and as set in odd ones, so one run compares both (trace marks `gpuperf.on` / `gpuperf.off`). Read once. |
| `tex_prep` | `true` | `NXRT_NVN_TEX_PREP` | `src/gfx/nvn/nvn_texprep.cpp` | Prepare the upload data of block-compressed textures (hash, BC7 cache read, untile) on worker threads as soon as the game initializes the texture, instead of on the render thread at its first use. A result is used only if no CPU write was reported since and the storage still hashes the same. `false` for before/after runs. Read once. |
| `tex_prep_threads` | `0` | `NXRT_NVN_TEX_PREP_THREADS` | `src/gfx/nvn/nvn_texprep.cpp` | Worker threads for `tex_prep`; 0 selects one worker per six logical hardware threads, clamped to a minimum of two and a maximum of four. |
| `tex_prep_mb` | `512` | `NXRT_NVN_TEX_PREP_MB` | `src/gfx/nvn/nvn_texprep.cpp` | Most data, in MB, that finished or queued background results hold at once. Over it, the oldest unused results are dropped and the render thread prepares those textures itself. |
| `test_throw_every` | `0` | `NXRT_NVN_TEST_THROW_EVERY` | `src/gfx/nvn/nvn_gpu.cpp` | Tests only: every Nth recorded submission and every Nth present throws `std::bad_alloc` on the render thread, to check that a failed render job costs one frame (an empty submission still signals its serial; the present counter is released) and nothing hangs. `0` = off. |
| `tex_prep_min_kb` | `8` | `NXRT_NVN_TEX_PREP_MIN_KB` | `src/gfx/nvn/nvn_texprep.cpp` | Textures with less storage than this are prepared on the render thread (the hand-over costs more than the work). |
| `tex_prep_early_kb` | `64` | `NXRT_NVN_TEX_PREP_EARLY_KB` | `src/gfx/nvn/nvn_texprep.cpp` | Textures with at least this much storage are prepared as soon as they are registered in a texture pool (and, if sparse, after every batch of tile writes); smaller ones only when a command list binds their handle. Default 64 KiB: mid-sized textures are prepared ahead of the frame that first binds them, which spreads a scene-entry or film-return upload burst. |
| `tex_prep_stage_kb` | `1024` | `NXRT_NVN_TEX_PREP_STAGE_KB` | `src/gfx/nvn/nvn_texprep.cpp` | Results of at least this size, in KiB, are copied into an upload buffer by the preparation worker; this serialises host-visible buffer allocation instead of leaving it to the render thread during scene streaming. `0` disables staging (results are never copied by the job). `tex_prep_verify` bypasses staging. Read at start. |
| `tex_prep_log` | `false` | `NXRT_NVN_TEX_PREP_LOG` | `src/gfx/nvn/nvn_gpu_texture.cpp` | One log line per texture upload: format, size, and whether the data came from a background job or was prepared on the render thread, with the time spent. |
| `tex_prep_verify` | `false` | `NXRT_NVN_TEX_PREP_VERIFY` | `src/gfx/nvn/nvn_texprep.cpp` | Test aid: every background result is compared with a fresh preparation on the render thread; a difference is logged as an error and the fresh data is used. |
| `log_first_calls` | `3` | `NXRT_NVN_LOG_FIRST_CALLS` | `src/gfx/nvn/nvn_loader.cpp` | Calls of each unimplemented NVN entry point logged at Info; later calls are counted and logged at Trace. |
| `unknown` | `stub` | `NXRT_NVN_UNKNOWN` | `src/gfx/nvn/nvn_loader.cpp` | Answer to an NVN name that is not in the table: `stub` hands out a logging stub (logged as UNKNOWN NVN PROC), `null` returns null. |
| `shader_cache` | `` | `NXRT_NVN_SHADER_CACHE` | `src/gfx/nvn/nvn_shaders.cpp` | Folder with `<code hash>.spv` and `results.tsv` (translated shaders). Empty: `./shader_cache/spirv`, then `shader_cache/spirv` beside the executable. |
| `shader_pack` | `1` | `NXRT_NVN_SHADER_PACK` | `src/gfx/nvn/nvn_shaders.cpp` | The preload pack `<shader_cache>.preload.pack` (`shader_cache/spirv.preload.pack`, beside the folder): the SPIR-V of the order file's (`[nvn] shader_order`) shaders in one zstd file, read front to back at boot instead of thousands of separate `.spv` files. Under Wine every file open goes through wineserver, and separate reads from a slow card are much slower than one sequential pack. The runtime writes it itself, in the background after a boot preload, when the pack lacks 32 or more of the order file's shaders (or 2%), as `.new`, which replaces the pack at the next start. Entries whose `results.tsv` line changed since (a shader translated again) are read from their `.spv` files. Logged as `nvn: shader pack:...` and `shader preload: done after N s`. `0`: no pack is read or written. Read once. |
| `bc7_cache` | `bc7_cache` | `NXRT_NVN_BC7_CACHE` | `src/gfx/nvn/nvn_texdata.cpp` | Folder of ASTC to BC7 transcodes, keyed by a hash of the source bytes. Empty disables. |
| `bc7_quality` | ``3` (`1` with the C++ build of bc7e)` | `NXRT_NVN_BC7_QUALITY` | `src/gfx/nvn/nvn_texdata.cpp` | bc7e preset 0-6 for the fast transcodes done at run time, and the floor of the high preset (see `[gfx] astc_quality`). The transcoder built without ISPC starts at 1, about 3 times as fast as 3 and within 1.5 dB of it. The setup tool writes the value it was run with (default 3); `--quality 5` pre-builds the high entries. |
| `tex_edit_quality` | `1` | `NXRT_NVN_TEX_EDIT_QUALITY` | `src/gfx/nvn/nvn_tex_edit.cpp` | bc7e preset 0-6 for textures the game module repaints (suit and arm cannon colour). Lower is faster. |
| `pipeline_cache` | `pipeline_cache.bin` | `NXRT_NVN_PIPELINE_CACHE` | `src/gfx/nvn/nvn_pipeline.cpp` | VkPipelineCache file, loaded with the first pipeline and written every 2 s while new pipelines appear (the prewarm's background thread does this, so only with `prewarm` on), and at shutdown. Empty disables. |
| `pipeline_cache_save` | `auto` | `NXRT_NVN_PIPELINE_CACHE_SAVE` | `src/gfx/nvn/nvn_pipeline.cpp` | Whether to persist `VkPipelineCache` to disk via `vkGetPipelineCacheData`. `auto`: on for AMD/NVIDIA and off on Intel (`0x8086`, workaround for an `igvk64.dll` crash while keeping in-memory cache and the driver's own disk cache); `true` / `false` force on or off. |
| `pipeline_keys` | `pipeline_keys.bin` | `NXRT_NVN_PIPELINE_KEYS` | `src/gfx/nvn/nvn_prewarm.cpp`, `src/gfx/nvn/nvn_gpl.cpp` | Key file of the pipeline prewarm: every graphics pipeline created at a draw and every compute pipeline created at a dispatch is appended; the next run builds the recorded pipelines of a program on worker threads when the game sets its shaders, and compute pipelines from boot. Empty disables the prewarm. Pipelines the key file does not know are linked from shader parts instead (`gpl`) and recorded here for the next run. Setup also reads it to prepare the recorded program/raster-state pairs and compute pipelines, and Play seeds its live raster-state set from it (the key-file prepare coverage; see `docs/SETUP_PIPELINE.md`). A title with no `programs.bin` (Xenoblade 1 Definitive Edition) prepares from these recorded pairs alone. |
| `pipe_skip` | `recent` | `NXRT_NVN_PIPE_SKIP` | `src/gfx/nvn/nvn_replay.cpp`, `src/gfx/nvn/nvn_pipe_skip.h` | Which draws may be skipped while their pipeline compiles (`[nvn] gpl` with `gpl_async`). A skipped draw is left out of the recorded frame, so it is safe only for a target drawn again soon. `recent`: a draw may be skipped only when every attached target was drawn in one of the last two presented frames or qualifies as a window texture; a target drawn once and then sampled (a bake, a look-up table, a menu composition) builds its missing parts at the draw, so its first use is complete. `any`: at least one attachment qualifies. `all`: every draw may be skipped, the fully asynchronous path. `never` (`off`, `0`): no draw is skipped by this policy; missing pipeline parts are built synchronously. Read once at the first draw. |
| `prewarm` | `true` | `NXRT_NVN_PREWARM` | `src/gfx/nvn/nvn_prewarm.cpp` | `false` turns the pipeline prewarm (recording and building ahead) off. The pipeline cache file is still used. |
| `prewarm_threads` | `max(1, min(4, cpus / 6))` | `NXRT_NVN_PREWARM_THREADS` | `src/gfx/nvn/nvn_prewarm.cpp` | Worker threads that build recorded pipelines; clamped to 1-8. |
| `gpl` | `true` | `NXRT_NVN_GPL` | `src/gfx/nvn/nvn_gpl.cpp` | Link pipelines from separately compiled parts (VK_EXT_graphics_pipeline_library) when the key file has no pipeline for the draw. The shader parts of a program are compiled on background threads when the game sets its shaders. The draw links them together. Off, or on a GPU/driver without the extension: the whole pipeline is built at the draw. |
| `gpl_threads` | `max(1, min(4, cpus / 6))` | `NXRT_NVN_GPL_THREADS` | `src/gfx/nvn/nvn_gpl.cpp` | Background threads that compile the shader parts; clamped to 1-8. |
| `gpl_lto` | `false` | `NXRT_NVN_GPL_LTO` | `src/gfx/nvn/nvn_gpl.cpp` | Ask the driver to optimise the linked pipeline (costs more at the draw, keeps the optimisation data of every part in memory). For comparisons. |
| `gpl_upgrade` | `whole` | `NXRT_NVN_GPL_UPGRADE` | `src/gfx/nvn/nvn_gpl.cpp` | What replaces a pipeline that was linked from parts. `whole`: a background thread builds the whole pipeline from the same key and the next lookup swaps it in (the linked one is destroyed once the GPU is done with it). `lto`: the same thread links the parts again with link-time optimisation (about half the work; the parts keep their optimisation data). `off`: the linked pipeline stays. |
| `gpl_upgrade_threads` | `1` | `NXRT_NVN_GPL_UPGRADE_THREADS` | `src/gfx/nvn/nvn_gpl.cpp` | Background threads that build the replacements; clamped to 0-4. |
| `gpl_cold` | `true` | `NXRT_NVN_GPL_COLD` | `src/gfx/nvn/nvn_gpl.cpp` | Compile the shader parts of programs the game has set but not yet drawn with. This is a guess, and it avoids waiting at the first draw. `false`: only programs a command buffer was recorded with are compiled, a few frames ahead. About 10 times less compile work, at the cost of a wait of up to one part at the first draw of a new program. |
| `gpl_cold_max` | `16384` | `NXRT_NVN_GPL_COLD_MAX` | `src/gfx/nvn/nvn_gpl.cpp` | Most speculative cold part jobs (programs the game has set but not yet bound) held in the queue; when a new program exceeds this bound the oldest guesses are dropped. `0` leaves the queue unlimited; clamped to 0-1,000,000. Hot parts (a recorded command buffer or a waiting draw) are never dropped; a dropped program's parts are queued again when it is bound, or built at the draw. Read once. |
| `prep_mode` | `balanced` | `NXRT_NVN_PREP_MODE` | `src/gfx/nvn/nvn_gpl.cpp`, `src/gfx/nvn/nvn_prep_mode.h` | Order in which a pipeline worker serves its queues. A waiting draw is always served first and a final link is never held. `balanced`: a recorded command buffer's parts, then the key file's parts, then the parts of a program the game has set but not drawn with (`gpl_cold`). `smooth`: the last group gives way while frames flow and a waiting draw or a recorded command buffer needs a part, so a guess does not compete with the work the next frames need; when nothing urgent is queued it runs as before, and after `prep_starve_ms` one guessed part still runs. The prewarm, the key file parts, the draw-side link and `pipe_skip` are unchanged. The key file and every draw's result are identical; the persisted pipeline cache can hold fewer guessed parts, which a later draw builds if it needs them. The launcher's Graphics page writes it to the selected installation's `nxrt.ini`; the F1 Graphics page reads and writes the same key and applies a change to the running workers immediately. Read at start; a later F1 change applies live. |
| `prep_starve_ms` | `2000` | `NXRT_NVN_PREP_STARVE_MS` | `src/gfx/nvn/nvn_gpl.cpp` | With `prep_mode = smooth`, the longest a guessed part waits while frames flow and a waiting draw or a recorded command buffer needs a part; then one guessed part runs and the wait starts again. `0`: guessed parts wait until the urgent work drains. Clamped 0-60000. Read once. |
| `gpl_ab` | `0` | `NXRT_NVN_GPL_AB` | `src/gfx/nvn/nvn_pipeline.cpp`, `src/gfx/nvn/nvn_gpl.cpp` | Measurement only. N > 0 keeps the linked and the replacement pipeline of every draw and uses one or the other in alternating windows of N presents (log lines "ab: present..."), so one run compares the two. Report: `gplopt_ab_report.py`. |
| `gpl_ab_pause` | `0` | `NXRT_NVN_GPL_AB_PAUSE` | `src/gfx/nvn/nvn_gpl.cpp` | Measurement only. N > 0: the compile threads rest in every other window of N presents. Slows loading (draws wait for parts); not for play. |
| `gpl_pace_ms` | `2` | `NXRT_NVN_GPL_PACE_MS` | `src/gfx/nvn/nvn_gpl.cpp` | After the boot window, a background pipeline worker (prewarm whole pipeline, shader part or upgrade) sleeps this many milliseconds after building each item while a present has happened in the last 1.5 s, giving the guest CPU a scheduling slice. `0` turns pacing off; clamped to 0-100. Ignored during `gpl_ab_pause`. Timing only: the parts, keys and pipeline cache contents are identical with or without it. Read once. |
| `gpl_pace_boot_ms` | `2000` | `NXRT_NVN_GPL_PACE_BOOT_MS` | `src/gfx/nvn/nvn_gpl.cpp` | Milliseconds from the first completed background build (the boot window) before `gpl_pace_ms` applies. During boot and loading (no presents) the workers run unpaced, so the key file's pipelines and parts are still prebuilt quickly. `0` starts pacing at the first present; a negative value is treated as 0. Read once. |
| `compile_priority` | `below` | `NXRT_NVN_COMPILE_PRIORITY` | `src/gfx/nvn/nvn_gpl.cpp` | Thread priority of the threads that build pipelines in the background (the prewarm and the shader-part threads): `below` (below normal), `normal`, `idle` (lowest). |
| `compile_eco` | `true` | `NXRT_NVN_COMPILE_ECO` | `src/gfx/nvn/nvn_gpl.cpp` | Run the threads that build pipelines in the background in Windows efficiency mode (EcoQoS): on a CPU with fast and slow cores they go to the slow ones, so a burst of shader compiles does not take the fast cores from the game. The shader preparation always uses all the speed it can get. |
| `compile_nice` | `0` | `NXRT_NVN_COMPILE_NICE` | `src/gfx/nvn/nvn_gpl.cpp` | Linux only: niceness added once per thread to the pipeline workers (prewarm, shader-part, upgrade and preparation threads, which share the priority hook; clamped 0-19). `0` leaves the scheduler alone; a positive value lowers their priority so the guest keeps a core. Windows uses `compile_priority`/`compile_eco` instead. Timing only, no effect on output. Read once. |
| `compile_note` | `false` | `NXRT_NVN_COMPILE_NOTE` | `src/gfx/overlay.cpp` | Show a small 'Preparing shaders (N left)' note at the bottom of the screen while the background threads still have shader work queued for more than a second and a half; it stays up for one second after the queue empties. Off by default: the progress is in the window title instead (`compile_note_title`); `true` brings the bottom note back. |
| `compile_note_title` | `true` | `NXRT_NVN_COMPILE_NOTE_TITLE` | `src/gfx/overlay.cpp` | Show the shader preparation progress in the window title ('<game title> - Preparing Shaders (N left)') while the background threads still have shader work queued; the title returns to the game's name when the queue empties, and is never changed when there is no window. On by default; `false` turns it off. |
| `prepare_cache` | `true` | `NXRT_NVN_PREPARE_CACHE` | `src/gfx/nvn/nvn_gpl.cpp` | The shader preparation (the boot executable's `--prepare-shaders`, the launcher's Prepare shaders step) keeps what it compiled in the pipeline cache file (`pipeline_cache`; about 700 MB for the whole game). `false` keeps nothing: the preparation then only warms the graphics driver's own disk cache, which holds little of it. A cache file this big is read in one go at start and rewritten only after about 3,000 new pipelines. |
| `prepare_whole_max` | `1024` | `NXRT_NVN_PREPARE_WHOLE_MAX` | `src/gfx/nvn/nvn_gpl.cpp` | Most stream-out or no-fragment pipelines the preparation builds whole in one run; the rest stay for Play's prewarm and count as `whole_missing` in `prepare.state`. `0` disables that pass. |
| `prepare_compute_max` | `32` | `NXRT_NVN_PREPARE_COMPUTE_MAX` | `src/gfx/nvn/nvn_gpl.cpp` | Most recorded compute pipelines the preparation builds in one run, in first-use order; the rest stay for Play's prewarm and count as `compute_missing` in `prepare.state`. `0` disables the compute pass. |
| `spirv_salt` | `empty` | `NXRT_NVN_SPIRV_SALT` | `src/gfx/nvn/nvn_pipeline.cpp`, `src/gfx/nvn/nvn_gpl.cpp` | Measurement only. Adds this text to every shader module as a source-extension string so the driver sees new shaders and compiles them from scratch, as on a player's first run, without touching the driver's cache on disk. Use a new text for every cold run. |
| `robust_ubo` | `true` | `NXRT_NVN_ROBUST_UBO` | `src/gfx/nvn/nvn_pipeline.cpp`, `src/gfx/nvn/nvn_gpl.cpp` | Every translated shader stage reads its uniform buffers with robust access (`VK_EXT_pipeline_robustness`; robustBufferAccess2 where the GPU has it): a read past a block's bound size gives zero, as the console's constant buffers do, instead of reading whatever lies there. Storage buffers, vertex input and images keep the device default. `false` turns it off (to measure its cost). Logged as `uboRobustness` in the device features line. |
| `pool_import_chunk_mb` | `64` | `NXRT_NVN_POOL_IMPORT_CHUNK_MB` | `src/gfx/nvn/nvn_gpu_pool.cpp` | A memory pool larger than one chunk is imported into Vulkan (`VK_EXT_external_memory_host`) in chunks of this many MiB, each with a quarter of it more overlapping the next chunk (a binding up to that long always lies in one chunk), on the render thread the first time a draw, copy or texture touches it; it is not prefetched whole. Rounded up to a multiple of 64. Each import pins its pages and a `vkQueueSubmit2` running beside it waits, so importing a whole large pool up front costs much more than the few MiB a draw reads. A longer range that crosses a chunk boundary gets one more import over the chunks it touches (`nvn.pool:... span import`). Pools no larger than one chunk are imported whole in the background. `0`: every pool is imported whole (before/after runs). Read once. |
| `texture_overflow` | `1` | `NXRT_NVN_TEXTURE_OVERFLOW` | `src/gfx/nvn/api_texture.cpp` | A texture whose storage does not lie inside its memory pool (placed past the pool's end, or at offset -1 when the game's allocator found no room) in a pool the CPU cannot access (`CPU_NO_ACCESS`: render targets, shadow maps, window textures) gets GPU memory of its own: its Vulkan image is the texture, with no bytes in the game's memory (nothing to upload, nothing to read back; the image starts cleared). Texture objects over the same pool and offset share one image (at offset -1 they cannot: that names no storage). Textures in pools the CPU can access and buffer textures (their texels are read from the pool's memory) are still refused (`nvnTextureInitialize:... not host-backed`). The first 16 such textures are logged; gauges `nvn.textures_overflow`, `nvn.textures_overflow.bytes`. `0`: every such texture is refused. Read once. |
| `pool_prefetch` | `true` | `NXRT_NVN_POOL_PREFETCH` | `src/gfx/nvn/nvn_gpu_pool.cpp` | Import a memory pool into Vulkan on a background thread when a buffer is created over it, instead of on the render thread at the first draw. |
| `shot_dir` | `shots` | `NXRT_NVN_SHOT_DIR` | `src/gfx/nvn/nvn_present.cpp` | Folder that `shot_frames` writes to, relative to the working directory. |
| `shot_frames` | `empty` | `NXRT_NVN_SHOT_FRAMES` | `src/gfx/nvn/nvn_present.cpp` | Presented frames to save as PNG, counted from 1: a comma list of numbers and `from:to:step` ranges (e.g. `300,1000:2000:50`). Files are `<shot_dir>/<number, 6 digits>.png`. Lets a run be compared frame by frame with a reference capture. |
| `present_interval_hz` | `the title's` (`30` for XC2 and XB3, `60` for XB1 and XBX, when the ini and environment do not set it) | `NXRT_NVN_PRESENT_INTERVAL_HZ` | `src/gfx/nvn/nvn_present.cpp` | For a game that paces itself by the console's vsync and steps its logic by a fixed amount per frame: the frame limiter holds it to this rate divided by the NVN window's present interval (`nvnWindowSetPresentInterval`; 60 / 2 = 30 fps), on top of `[display] fps_limit`, whatever the host display's refresh rate and vsync. `0` ignores the interval (the game then runs as fast as the limit allows, and too fast). Interval 0 sets no rate. |
| `frame_csv` | `empty` | `NXRT_NVN_FRAME_CSV` | `src/gfx/nvn/nvn_present.cpp` | Frame pacing record: one line per present (number, the time it left the frame limiter, the time its present call returned, the limiter's wait, the game's rate). Time 0 is the log line `frame csv...: its time 0`. Window runs only (a headless run has no limiter). |
| `dump_missing` | `empty` | `NXRT_NVN_DUMP_MISSING` | `src/gfx/nvn/nvn_shaders.cpp` | Folder that receives every shader block the shader cache has no translation for, as `code_<hash>.bin`, `ctrl_<hash>.bin` and `manifest.tsv`, for `spirv_harness --batch`. Empty: off. |
| `ondemand` | `true` | `NXRT_NVN_ONDEMAND` | `src/gfx/nvn/nvn_shaders.cpp` | Translate a missing block while the game runs: on the first miss the block is copied and queued, a worker thread runs the shared harness on it (`--batch... --out... --no-val`), validates the SPIR-V with the same loader Setup uses, and installs `<hash>.spv` plus its `results.tsv` row in the shader cache, so the next launch reads it as a normal cache entry. The first bind of a program left unlinked waits a bounded time for it (see `ondemand_wait_ms`); later binds only retry the map lookup, so geometry reappears without a restart or a new `SetShaders`. Requests are deduplicated per hash; a block the harness cannot translate is reported once and left in `dump_missing`. Off, or with no harness, every miss takes the dump-to-Setup path. |
| `ondemand_harness` | `empty` | `NXRT_NVN_ONDEMAND_HARNESS` | `src/gfx/nvn/nvn_shaders.cpp` | The translator the on-demand service spawns. Empty: `NXRT_NVN_SHADER_HARNESS`, then `NXRT_LAUNCHER_DIR/work/shader-harness/spirv_harness` (the installed native ELF), then `work/shader-harness/umu-harness`. A path that is not a regular file leaves the service off with one warning. The native Play plan sets it when the installed ELF exists. |
| `ondemand_batch` | `64` | `NXRT_NVN_ONDEMAND_BATCH` | `src/gfx/nvn/nvn_shaders.cpp` | Most blocks per harness run (1-64). The worker takes whatever is queued after the coalescing window, so a burst (a whole area whose cache is absent) is drained in a few runs instead of one process start per block, with the same harness and results. |
| `ondemand_jobs` | `hardware/8, 1-4` | `NXRT_NVN_ONDEMAND_JOBS` | `src/gfx/nvn/nvn_shaders.cpp` | Translation threads the harness uses inside one run (`--jobs`, 1-16). Fewer leave more CPU for the guest and the audio sink; the batch then takes longer. |
| `ondemand_coalesce_ms` | `20` | `NXRT_NVN_ONDEMAND_COALESCE_MS` | `src/gfx/nvn/nvn_shaders.cpp` | Time the worker waits for more blocks before starting a batch (0-500 ms). A game thread already waiting for one of them (see `ondemand_wait_ms`) ends the wait at once, so a blocked frame is not delayed; the window only groups background misses into one harness start. |
| `ondemand_queue` | `4096` | `NXRT_NVN_ONDEMAND_QUEUE` | `src/gfx/nvn/nvn_shaders.cpp` | Most blocks queued for translation (1-65536). With the 256 MiB block-byte cap, a new block beyond it is left in `dump_missing` instead of growing the backlog without bound. |
| `ondemand_priority` | `below` | `NXRT_NVN_ONDEMAND_PRIORITY` | `src/gfx/nvn/nvn_shaders.cpp` | Priority of the harness process and its translation threads: `normal`, `below` or `idle`. `below` keeps a translation burst behind the guest, render and audio threads; `normal` fills a cold cache faster on an idle machine. |
| `ondemand_nice` | `10` | `NXRT_NVN_ONDEMAND_NICE` | `src/gfx/nvn/nvn_shaders.cpp` | POSIX nice value added to the on-demand worker thread (0-19; 0 leaves the scheduler alone). Windows uses `ondemand_priority` instead. |
| `ondemand_attempts` | `2` | `NXRT_NVN_ONDEMAND_ATTEMPTS` | `src/gfx/nvn/nvn_shaders.cpp` | Runs per block before it is marked failed and left in `dump_missing` (1-8). Bounded: a block the translator refuses is never retried forever. |
| `ondemand_wait_ms` | `2000` | `NXRT_NVN_ONDEMAND_WAIT_MS` | `src/gfx/nvn/api_program.cpp` | Most milliseconds the first bind of a program missing one of its blocks waits for the translation, once per `SetShaders` (0-30000). The wait is on the render thread but holds no cache lock; a longer translation leaves the draw skipped for now and it appears on a later frame. `0`: never wait. |
| `ondemand_child_ms` | `120000` | `NXRT_NVN_ONDEMAND_CHILD_MS` | `src/gfx/nvn/nvn_shaders.cpp` | Wall limit of one harness run (1-600 s). On expiry the exact process group this run started is SIGKILLed and the block is marked failed. |
| `draw_log_vs` | `empty` | `NXRT_NVN_DRAW_LOG_VS` | `src/gfx/nvn/nvn_replay.cpp` | Debug: comma list of vertex-shader hash prefixes. Every replayed draw with one of them is logged at Info under `nvn.drawlog`: presented frame, vertex count, instance count and the vertex stage's first four uniform blocks. Empty: off. |
| `log_no_vs` | `false` | `NXRT_NVN_LOG_NO_VS` | `src/gfx/nvn/nvn_replay.cpp` | Diagnostic: `1` logs every draw the replay skips because no vertex shader is bound, as `draw-no-vs #n` with the bound program, whether it is linked/relinkable, the stage mask, its missing block hashes and the colour/depth targets (the default logs only the first skip). A traced frame writes the same line once per skipped draw. |
| `draw_bt` | `false` | `NXRT_NVN_DRAW_BT` | `src/gfx/nvn/api_cmd_work.cpp` | Debug: a 6-vertex instanced draw whose instance count changed logs the guest's frame-pointer backtrace (`nvn.drawbt`, 60 lines at most) and publishes the ui2d TextBox being drawn. |
| `trace_frame` | `empty` | `NXRT_NVN_TRACE_FRAME` | `src/gfx/nvn/nvn_replay.cpp` | Presented frame number, or a comma list (`6050` or `6050,9300`). Every draw, clear, copy and dispatch of a traced frame is logged at Info under `nvn.trace`: programs, render targets, sampled textures, blend and depth state. |
| `trace_after_fs` | `empty` | `NXRT_NVN_TRACE_AFTER_FS` | `src/gfx/nvn/nvn_replay.cpp` | Hash prefix of a fragment shader. The frame after the first one that draws with that shader is traced, so the trace follows the scene rather than a frame number (which differs between runs). Only fires after `trace_min_sec`. |
| `trace_min_sec` | `0` | `NXRT_NVN_TRACE_MIN_SEC` | `src/gfx/nvn/nvn_replay.cpp` | Seconds after the first draw before `trace_after_fs` can fire. |
| `trace_sec` | `0` | `NXRT_NVN_TRACE_SEC` | `src/gfx/nvn/nvn_replay.cpp` | Traces the first frame presented this many seconds after the game submits its first frame. `0`: off. |
| `trace_dump_tex` | `empty` | `NXRT_NVN_TRACE_DUMP_TEX` | `src/gfx/nvn/nvn_replay.cpp` | Folder for the textures a traced frame samples: the texture data as prepared for the GPU, and the raw level 0 as the GPU holds it (`gpu_t<id>.bin`), to compare the two. Empty: off. |
| `trace_snap` | `empty` | `NXRT_NVN_TRACE_SNAP` | `src/gfx/nvn/nvn_replay.cpp` | Draw numbers of the traced frame, a comma list (`253,300`). After each of those draws the colour and depth targets are copied to `snap_d<draw>_t<id>_<format>.png`. |
| `trace_snap_fs` | `empty` | `NXRT_NVN_TRACE_SNAP_FS` | `src/gfx/nvn/nvn_replay.cpp` | Comma list of fragment-shader hash prefixes. Every draw of the traced frame whose fragment shader hash starts with one of them is snapped, as `trace_snap` does. |
| `trace_snap_sampled` | `0` | `NXRT_NVN_TRACE_SNAP_SAMPLED` | `src/gfx/nvn/nvn_replay.cpp` | `1`: a snapshot draw also copies the textures that draw samples. |
| `trace_snap_cs` | `empty` | `NXRT_NVN_TRACE_SNAP_CS` | `src/gfx/nvn/nvn_replay.cpp` | Comma list of compute-shader hash prefixes. After every dispatch of the traced frame with one of them, the textures and images it binds are copied to `snap_c<dispatch>_<hash>_t<id>_<format>.png` (float formats also as `.png.bin`, the texel bytes). |
| `trace_tex_events` | `0` | `NXRT_NVN_TRACE_TEX_EVENTS` | `src/gfx/nvn/nvn_texture_registry.cpp` | `1`: logs the life of the 128 x 128 textures with six layers and eight levels at Info under `nvn.tev`: creation, CPU writes, uploads and copies. |
| `async_submit` | `true` | `NXRT_NVN_ASYNC_SUBMIT` | `src/gfx/nvn/nvn_gpu.cpp` | Queue command lists for ordered recording and submission on the render thread without waiting for replay. `false` waits for the queued work to be processed. Read at start. |
| `present_ahead` | `auto` (all four titles; compiled fallback `1`) | `NXRT_NVN_PRESENT_AHEAD` | `src/gfx/nvn/nvn_gpu.cpp` | Maximum queued presents before applying back pressure, from `0` to `3`. `auto` selects `1` when mirror capture is enabled and `0` otherwise; Xenoblade 3 restricts the `auto` lead to NVIDIA, so AMD and Intel keep `0` even when capture is on. An explicit integer is clamped to `0`-`3` and wins. Read at the first present. The launcher's Graphics page exposes this as `settings.present_ahead` (`Auto`, `0`-`3`); the control is restart-required and applies at the next game start. |
| `mirror_capture` | `auto` (all four titles; compiled fallback `off`) | `NXRT_NVN_MIRROR_CAPTURE` | `src/gfx/nvn/nvn_gpu_pool.cpp` | Capture CPU writes to mirrored pool pages in submission order so the renderer can use the captured bytes while the game proceeds. `auto` resolves on only when `[nvn] pool_mirror` is not `off` and the capture budget meets the 1536 MiB minimum (a quarter of video memory on a discrete GPU, at most 8192 MiB, with Xenoblade 3's 2048 MiB integrated override on a ≥16 GiB shared-memory GPU); otherwise off. On NVIDIA cards that meet the budget the shipped defaults therefore resolve to capture on and, where `present_ahead` is `auto`, a lead of `1`; AMD and Intel keep the same budget-based auto (Xenoblade 3's `present_ahead = auto` remains `0` there). An explicit `on` forces capture and can increase memory use, but `pool_mirror = off` still turns it off. Ranges that cannot be served by the mirror fall back to the ordinary pool path; a binding larger than the 64 MiB cap (or crossing a chunk tail) reads live guest memory, so not every resource access is isolated from later guest writes. Read at start. The launcher's Graphics page exposes this as `settings.mirror_capture` (`Auto`, `On`, `Off`); the control is restart-required and applies at the next game start. `pool_mirror` itself is not exposed there. |
| `acquire_wait` | `auto` | `NXRT_NVN_ACQUIRE_WAIT` | `src/gfx/nvn/api_device.cpp` | Whether acquiring a window texture waits for the GPU to finish the frame that last used it: `on`, `off`, or `auto` (off while `[nvn] mirror_capture` is on: each submission then reads the CPU's bytes as they were at its submit call, and the wait only took the game's frame lead away). |
| `mirror_capture_at` | `submit` | `NXRT_NVN_MIRROR_CAPTURE_AT` | `src/gfx/nvn/nvn_gpu_pool.cpp` | With `mirror_capture`: where the CPU's writes are captured. `submit`: on the game thread at the submit call; `replay`: when the render thread replays the submission (cheaper for the game thread, but the GPU can see newer bytes). Read at start. |
| `mirror_gfx_storage_writeback` | `true (XC2 NS2, XC3 NS2, XC1 DE: false)` | `NXRT_NVN_MIRROR_GFX_STORAGE_WRITEBACK` | `src/gfx/nvn/nvn_replay.cpp` | With `mirror_capture`: `true` copies a graphics-stage storage write back into the pool at the end of its submission and leaves those pages out of the next capture. `false` keeps the write in the capture copy: nothing is written back, the CPU's pages are not excluded from the next capture, and the copy is the only place the written bytes live. XC2 NS2, XC3 NS2 and XC1 DE turn it off because their particle and effect ranges are also written by the CPU; the write-back put the old range over the CPU's next-frame words. Read at start. |
| `mirror_gfx_subpage` | `true` | `NXRT_NVN_MIRROR_GFX_SUBPAGE` | `src/gfx/nvn/nvn_gpu_pool.cpp` | When `mirror_gfx_storage_writeback` is off, write back (through the normal capture note and in-flight exclusion) only the unaligned sub-4 KiB head/tail boundary parts of 4 KiB pages of graphics-written storage buffers that overlap a live per-vertex vertex buffer (`kReadVertex`, `divisor == 0`) and have no actively CPU-written interior full page. Neighbouring CPU UBO writes on the same 4 KiB page then copy fresh vertex data instead of stale host memory. Fully CPU-written pages, instanced streams and other buffers are left alone. Read at start. |
| `mirror_cpu_snapshot` | `true` | `NXRT_NVN_MIRROR_CPU_SNAPSHOT` | `src/gfx/nvn/nvn_gpu_pool.cpp` | Pages a mirror copies, and pool reads that have no copy, are snapshotted from game memory at replay into upload memory instead of read by the GPU live. Read at start. |
| `pool_chunk_unviewed` | `false` | `NXRT_NVN_POOL_CHUNK_UNVIEWED` | `src/gfx/nvn/nvn_gpu_pool.cpp` | Big pools without a private view are imported in chunks too: on by default for NVIDIA, and on AMD/Intel when mirror_capture is active (disjoint 32 MiB chunks). Set to false to force whole-pool imports. Read at start. |
| `pool_mirror_shader_code` | `true` | `NXRT_NVN_POOL_MIRROR_SHADER_CODE` | `src/gfx/nvn/nvn_gpu_pool.cpp` | Pools flagged SHADER_CODE get a device-local copy (XC2 NS2 keeps its mesh data in 500-640 MiB SHADER_CODE pools). Read at start. |
| `pool_mirror_vamm` | `true` | `NXRT_NVN_POOL_MIRROR_VAMM` | `src/gfx/nvn/nvn_gpu_pool.cpp` | Pools imported at their own address in the alias window (MapPhysicalMemory pages) get a device-local copy, tracked by `[memory] vamm_write_watch`. Read at start. |
| `pool_prefetch_init` | `true` | `NXRT_NVN_POOL_PREFETCH_INIT` | `src/gfx/nvn/api_memory.cpp` | Every pool the GPU can reach is imported in the background as soon as it is created, not at its first draw. Read at start. |
| `snapshot_instances` | `true (XC2 NS2: auto)` | `NXRT_NVN_SNAPSHOT_INSTANCES` | `src/gfx/nvn/nvn_replay.cpp` | Per-instance vertex streams are snapshotted per draw. `auto`: off while `mirror_capture` is on (the streams already read the captured copy). Read at start. |
| `sync_scope` | `true` | `NXRT_NVN_SYNC_SCOPE` | `src/gfx/nvn/api_device.cpp` | Switch 2: queue fences and window-acquire syncs wait for the queue's own work. `false`: for every queue's newest work (the Switch 1 behaviour) - slower, the safe fallback on NVIDIA. Read at start. |
| `tex_preupload` | `true` | `NXRT_NVN_TEX_PREUPLOAD` | `src/gfx/nvn/nvn_replay.cpp` | Textures whose background preparation finished are uploaded at the start of a submission, outside the render passes. Default on with tex_prep_early_kb = 64: the next scene's textures are uploaded during the film or the previous scene, so the entry frame does not carry the whole burst. Off: it uploads them in bursts during play. Read at start. |
| `tex_prologue` | `true` | `NXRT_NVN_TEX_PROLOGUE` | `src/gfx/nvn/nvn_replay.cpp` | A texture's first upload goes into a command buffer that runs before its submission (Frame::prologue), so the render pass need not end for it. Read at start. |
| `int_tex_as_float` | `0` | `NXRT_NVN_INT_TEX_AS_FLOAT` | `src/gfx/nvn/nvn_gpu_texture.cpp` | Exercise only: an 8/16-bit integer colour format sampled by a float-declared shader binds its integer view instead of the zero dummy, the way the console leaves the bits in the register. Undefined by the Vulkan spec and off by default. |
| `view_reinterpret` | `0` | `NXRT_NVN_VIEW_REINTERPRET` | `src/gfx/nvn/nvn_gpu_texture.cpp` | Opt-in A/B for: when `1`, an 8/16-bit integer colour texture sampled by a float-declared shader creates a Vulkan-legal same-width UNORM view (for example `R8_UNORM` over `R8_UINT`) instead of falling back to the zero dummy view. Off by default. |
| `uint_tex_patch` | `true` | `NXRT_NVN_UINT_TEX_PATCH` | `src/gfx/nvn/nvn_replay.cpp`, `nvn_spirv_patch.cpp` | Default-on runtime rewrite: fragment float samplers bound to unsigned integer colour textures (`R8_UINT` etc.) or the stencil plane of depth-stencil textures (`DEPTH32F_STENCIL8` / `DEPTH24_STENCIL8` in stencil mode) are rewritten to `usampler` with `OpBitcast` back to float and nearest filtering so `floatBitsToInt(...)` reads the exact bits legally on both NVIDIA and AMD without offline cache patching. |
| `trace_snap_per_frame` | `0` | `NXRT_NVN_TRACE_SNAP_PER_FRAME` | `src/gfx/nvn/nvn_replay.cpp` | When `1` (or automatically when `NXRT_TRACE_SPAN > 1`), `trace_snap*` filenames include the frame index `f<frame>_` so multi-frame `F11` burst snapshots never overwrite earlier frames. |
| `debug_labels` | `validation` | `NXRT_NVN_DEBUG_LABELS` | `src/gfx/nvn/nvn_replay.cpp` | Emit `vkCmdBeginDebugUtilsLabelEXT` / `End` markers during command-buffer replay; defaults to on only when Vulkan validation is enabled. |
| `force_split_draws` | `false` | `NXRT_NVN_FORCE_SPLIT_DRAWS` | `src/gfx/nvn/nvn_replay.cpp` | Allow `[nvn] split_draws` command-buffer splitting even when `mirror_capture` is active. |
| `split_us` | `0` | `NXRT_NVN_SPLIT_US` | `src/gfx/nvn/nvn_replay.cpp` | Minimum interval in microseconds between `[nvn] split_draws` flushes; `0` disables interval throttling. |
| `tex_preupload_max` | `12` | `NXRT_NVN_TEX_PREUPLOAD_MAX` | `src/gfx/nvn/nvn_replay.cpp` | Maximum number of background-prepared textures considered for pre-upload per submission when `[nvn] tex_preupload` is enabled (`1..1024`). |
| `tex_preupload_kb` | `4096` | `NXRT_NVN_TEX_PREUPLOAD_KB` | `src/gfx/nvn/nvn_replay.cpp` | Per-submission byte budget in KiB for `[nvn] tex_preupload` uploads (`256..524288`). A texture that does not fit keeps its prepared result and is offered again on a later submission. |
| `auto_prepare` | `true` | `NXRT_NVN_AUTO_PREPARE` | `xc2/src/xc2_boot.cpp`, `xc3/src/xc3_boot.cpp` | Automatically precompile paired `programs.bin` shader parts via `prepare_shaders` at launch when `prepare.state` is missing or stale for the active GPU/driver. |

### `[padmap]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `south`, `east`, `west`, `north`, `left_shoulder`, `right_shoulder`, `left_trigger`, `right_trigger`, `start`, `back`, `left_stick`, `right_stick`, `dpad_up`, `dpad_down`, `dpad_left`, `dpad_right` | `default` | `none (controls.ini only)` | `src/gfx/play/pad_map.cpp` | What each controller button presses on the Switch pad. `default` keeps the built-in layout (`[pad] label_abxy` still decides the face buttons). `none` makes the button do nothing. Or list Switch buttons joined by `+` (`A`, `ZL+L`). Names describe position: `south` is the bottom face button (A on an Xbox pad, cross on a PlayStation pad). Stick directions are not allowed here. A remapped button stops pressing its built-in button. |

### `[pbr]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `force_enable` | `false` | `NXRT_PBR_FORCE_ENABLE` | `src/gfx/extras/extras_state.cpp` | Legacy alias that forces the experimental PBR lighting pipeline on at startup and locks the F1 > Graphics switch for the run. Prefer `[pbr] lighting`; the environment variable does the same. |
| `lighting` | `false` | `NXRT_PBR_FORCE_ENABLE` | `src/gfx/extras/extras_state.cpp` | Master switch for the experimental PBR lighting pipeline (SSGI, SSR, XeGTAO, contact shadows and temporal denoise). Off by default, so the frame follows the stock render path with no PBR pass; every hook is gated on this switch. F1 > Graphics toggles it live and writes this key; the detail sliders, debug views, A/B split and presets stay on the End panel. `NXRT_PBR_FORCE_ENABLE=1` forces it on for a scripted run. |
| `world` | `false` | `NXRT_CSM_FORCE_ENABLE` | `src/gfx/extras/extras_state.cpp` | Master switch for the world-side overrides: model, prop and `ScnObjMap` LOD distance (`[xc2] lod_dist_mult`), optional NPC, crowd and field-entity spawn distance (`[xc2] npc_dist_mult`), multi-ring procedural grass streaming and distance (`[pbr] grass_distance`), cascaded shadow maps with shadow distance and quality (`[pbr] shadow_distance`, `[pbr] shadow_quality`), D32 shadow depth, the SunShadowMask soft filter, PCSS contact-hardening shadows, true sun angle and cloud-shadow shaping. Off by default, so the stock world path is used. F1 > Graphics toggles it live and writes this key, independently of `[pbr] lighting`; the legacy `[xc2] draw_distance` key is read only when this key is absent. `NXRT_CSM_FORCE_ENABLE=1` forces the shadow side on at startup and locks the switch for a scripted run. |
| `grass_distance` | `1.6` | `NXRT_PBR_GRASS_DISTANCE` | `src/gfx/extras/extras_state.cpp`, `xc2/src/xc2_boot.cpp` | Grass and plant draw distance while `[pbr] world` is on (`0.5..4.0`; stock `1.0`). F1 > Graphics shows it under the World switch, and the Graphics Tuner (End panel) edits the same value. Right after the World switch is turned on, the full distance arrives with the next area load. |
| `shadow_distance` | `1.5` | `NXRT_PBR_SHADOW_DISTANCE` | `src/gfx/extras/extras_state.cpp` | Shadow draw distance while `[pbr] world` is on (`0.5..2.5`; stock `1.0`): moves the cascade splits and the shadow cache range together. Farther costs more GPU time. F1 > Graphics and the Graphics Tuner (End panel) edit it. |
| `shadow_quality` | `2` | `NXRT_PBR_SHADOW_QUALITY` | `src/gfx/extras/extras_state.cpp` | Shadow map resolution multiplier while `[pbr] world` is on (`1..4`; `1` is the stock 1024 map, `2` is 2048 and `4` is 4096). F1 > Graphics offers `1x`, `2x` and `4x`; an intermediate value set in the Graphics Tuner is read as is. `NXRT_CSM_FORCE_RES` overrides it at startup. |
| `tex_override` | `false` | `NXRT_PBR_TEX_OVERRIDE` | `src/gfx/extras/extras_state.cpp`, `src/gfx/nvn/nvn_replay.cpp` | Optional texture replacement (T3), off by default. When on, the runtime indexes matching `.dds` and `.png` overrides by 16-hex texture hash and uses them when a matching texture is sampled; enabling it triggers a scan. The End panel's T3 checkbox toggles it live and writes this key, and the Hot Reload button rescans. While off, the runtime scans nothing and applies no overrides. Read once at startup; later changes from the End panel are kept in memory and written back to this key. |
| `tex_override_dir` | `empty` (`<install>/tex_override`) | `NXRT_PBR_TEX_OVERRIDE_DIR` | `src/gfx/nvn/nvn_replay.cpp`, `src/gfx/extras/pbr_overlay.cpp` | Folder searched for texture overrides. Empty uses `<install>/tex_override`: the runtime checks a `tex_override` directory in its working directory first, then the parent of `[fs] save_dir` when that path has one. The legacy `NXRT_TEX_OVERRIDE_DIR` environment variable is still honored when this key and its environment override are empty. A relative path resolves against the runtime working directory. Applies at the next scan or start. |
| `workbench` | `false` | `NXRT_PBR_WORKBENCH` | `src/gfx/extras/extras_state.cpp`, `src/gfx/extras/pbr_overlay.cpp`, `src/gfx/nvn/nvn_replay.cpp` | Enables PBR Workbench discovery and launch from the End panel and the `scene_scan/workbench_cmd.json` command bridge. Off by default; when off the runtime polls no command file and shows no Workbench button. The Workbench launches with the verified managed Python payload, which bundles Pillow and numpy; no user Python installation is required. Read once at start. |

#### Texture override packs

The runtime reads overrides from `[pbr] tex_override_dir` when set, from the legacy
`NXRT_TEX_OVERRIDE_DIR` environment variable when that key and its environment override are empty,
or from the default `<install>/tex_override` folder. A texture override is a loose file or a file
in a pack folder named `<16-hex-hash>*.dds` or `<16-hex-hash>*.png`, where the leading 16 hex
digits are the texture content hash. The runtime reads the root folder and its pack subfolders:

- Root loose files always win over packs.
- `_order.json` optionally lists pack folder names in `order` (the first entry wins conflicts)
  and in `disabled`.
- `pack.json` in a pack folder optionally supplies `name`, `priority` and `enabled` metadata.
  Packs not listed in `_order.json` load in ascending `(priority, folder name)` order, and an
  `enabled = false` pack is skipped unless `_order.json` lists it in `order`.
- At the same layer, a DDS file beats a PNG file.
- Folders whose names start with `.` or end in `_disabled` or `.disabled` are ignored.

DDS files support uncompressed RGBA8 and BGRA8 and the BC1, BC2, BC3, BC4, BC5 and BC7 block
formats, from DX10 headers or the legacy FourCC and 32-bit channel masks. The runtime inherits
sRGB or UNORM from the source texture. PNG files are uploaded as RGBA8 with a full mip chain.
Cubemaps, volume textures, arrays and truncated level-0 data are rejected. With `[pbr] tex_override`
off, the folder is not scanned and no override is applied.

### `[picture]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `preset` | `neutral` | `NXRT_PICTURE_PRESET` | `src/gfx/extras/extras_state.cpp`, `src/gfx/extras/output_pass.cpp` | Colour controls of the present step: `neutral` (all four keys below at their neutral value) or `vivid` (contrast 1.1, saturation 1.15, black -0.03). Fills in the four keys; any of them set next to it wins. Play mode reads the `[picture]` section of `controls.ini` (which keeps the four values, not the preset); a `[picture]` key in `nxrt.ini` or the environment replaces the file's four values. All neutral: the present is exactly the game's picture (the pass is skipped). Works on SDR, HDR and with FSR 1. Applies live (F1 Graphics page, Colour). |
| `contrast` | `1` | `NXRT_PICTURE_CONTRAST` | `src/gfx/extras/extras_state.cpp`, `src/gfx/extras/output_pass.cpp` | 0.5 to 1.5: spreads the display-encoded signal away from mid grey (0.5). Same reading rules as `picture` `preset`. |
| `saturation` | `1` | `NXRT_PICTURE_SATURATION` | `src/gfx/extras/extras_state.cpp`, `src/gfx/extras/output_pass.cpp` | 0 to 2: colour intensity around the Rec. 709 luma (0 = grey). Same reading rules as `picture` `preset`. |
| `black` | `0` | `NXRT_PICTURE_BLACK` | `src/gfx/extras/extras_state.cpp`, `src/gfx/extras/output_pass.cpp` | -0.5 to 0.25: black level. Below 0 the signal at -black becomes black (crushes a lifted, hazy black); above 0 lifts black to this level. White stays. Applied first. Same reading rules as `picture` `preset`. |
| `gamma` | `1` | `NXRT_PICTURE_GAMMA` | `src/gfx/extras/extras_state.cpp`, `src/gfx/extras/output_pass.cpp` | 0.5 to 2: mid-tone brightness, signal^(1/gamma), applied last (above 1 brightens). Black and white stay. In HDR the four controls work on rgb^(1/2.2) of the scene-linear picture. Same reading rules as `picture` `preset`. |

### `[pl]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `font_dir` | `empty` | `NXRT_PL_FONT_DIR` | `src/services/pl.cpp` | Folder searched first for `DejaVuSans.ttf` and the shared font dumps. Empty: the search goes on to `fonts\` next to the exe, then `assets\fonts\` under the working directory, then the exe's folder. |

### `[play]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `controls` | `controls.ini` | `NXRT_PLAY_CONTROLS` | `src/gfx/play/play.cpp` | Settings file of play mode (controls, sensitivity, display); written with the factory settings when missing. |
| `capture_mouse` | `true` | `NXRT_PLAY_CAPTURE_MOUSE` | `src/gfx/play/play.cpp` | Capture the pointer (relative mode) while the game is in play. |
| `pitch_limit_deg` | `0` | `NXRT_PLAY_PITCH_LIMIT_DEG` | `src/gfx/play/play.cpp` | Pitch limit of the mouse aim in degrees; 0 uses the game's tweak value. |
| `quit_on_close` | `true` | `NXRT_PLAY_QUIT_ON_CLOSE` | `src/gfx/play/play.cpp` | Closing the window ends the process. |
| `game_base` | `0x7100000000` | `NXRT_PLAY_GAME_BASE` | `src/gfx/play/play.cpp` | Base of the game's main module (hook addresses). |
| `log_status` | `false` | `NXRT_PLAY_LOG_STATUS` | `src/gfx/play/play.cpp` | One status line per second in the log. |
| `pointer_draw` | `false` | `NXRT_PLAY_POINTER_DRAW` | `src/gfx/play/play.cpp` | Test aid: draws an arrow at the menu pointer into the game's own frame, so a game screenshot shows where the pointer is (the OS cursor is not part of the frame). |
| `selftest` | `empty` | `NXRT_PLAY_SELFTEST` | `src/gfx/play/play_selftest.h` | Window self-test script for the oracles (steps are listed in that header). |
| `late_sample` | `true` | `NXRT_PLAY_LATE_SAMPLE` | `src/gfx/play/play.cpp` | Pump the window's events again right before the first `ProcessInput` of a frame takes the mouse counts, so the aim includes what the mouse did since the frame boundary. |

### `[process]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `entropy_seed` | `0x1234567890ABCDEF` | `NXRT_PROCESS_ENTROPY_SEED` | `src/kernel/svc_info.cpp` | Seed for GetInfo RandomEntropy, subtypes 0 to 3. |
| `system_resource_size` | `the title's` (XC2 `0`, XB3 `0x6000000`, XBX `0x6000000`) | `NXRT_PROCESS_SYSTEM_RESOURCE_SIZE` | `src/kernel/svc_info.cpp` | Value returned by GetInfo SystemResourceSize. Non-zero turns on the SDK's virtual address memory manager. |
| `program_id` | `0` | `NXRT_PROCESS_PROGRAM_ID` | `src/kernel/svc_info.cpp` | Value returned by GetInfo ProgramId. |
| `pid` | `0x51` | `NXRT_PROCESS_PID` | `src/kernel/svc_info.cpp` | Process id returned by GetProcessId. The InitialProcessIdRange query uses the built-in `0x51` and ignores this key. |

### `[prof]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `trace` | `empty` | `NXRT_PROF_TRACE` | `src/diag/ftrace.cpp` | Frame trace file: zones of the render path, slow SVCs and slow HLE calls with their threads and times, flushed once a second. Analyse with `scripts/prof/ftrace_report.py`. Empty: off (one relaxed load per zone). |
| `trace_events` | `6000000` | `NXRT_PROF_TRACE_EVENTS` | `src/diag/ftrace.cpp` | Size of the event array (24 bytes each, allocated when the trace starts); events past it are dropped. |
| `stall_ms` | `0` | `NXRT_PROF_STALL_MS` | `src/diag/ftrace.cpp` | With a trace on: when no frame was presented for this many milliseconds, dump every thread's stack to `<trace>.stacks` (up to four times per stall) and, when the stall ends, the CPU time each thread used in it. Analyse with `scripts/prof/stack_report.py`. |
| `sample_hz` | `0` | `NXRT_PROF_SAMPLE_HZ` | `src/diag/sampler.cpp` | Sampling profiler for machines without a profiler that can run unelevated: that many times a second every registered thread is stopped briefly and its host stack read; each sample is weighted by the CPU cycles the thread used since its last sample. `0` is off (maximum 2000). The result is written at shutdown to `sample_out`. |
| `sample_out` | `prof_samples.folded` | `NXRT_PROF_SAMPLE_OUT` | `src/diag/sampler.cpp` | Folded stacks of the sampling profiler (`label;thread;outermost;...;leaf kilocycles`, one per sample; the label is the scene a test script marked with `@log SCENE start NAME`). `prof_report.py` turns it into tables. |
| `sample_offsets` | `empty` | `NXRT_PROF_SAMPLE_OFFSETS` | `src/diag/sampler.cpp` | Comma-separated symbols whose frames the sampling profiler names `symbol+0x<offset>` (instruction-level hot spots of a few functions). |
| `gpu_passes` | `false` | `NXRT_PROF_GPU_PASSES` | `src/gfx/nvn/nvn_gpu.cpp`, `src/gfx/nvn/nvn_replay.cpp` | With the frame trace on: GPU timestamps between the render passes of every submission. The trace gets one event `gp:<label>` per interval (`gap`: copies, dispatches and barriers between passes, `pass WxH cN:fmt dfmt`: one render pass, with the draw count as argument, `tail`) so the GPU time can be added up per pass kind. Without the frame trace, a summary every 60 submissions names the submission serial range, valid and missing timestamp counts and truncated submissions alongside the averages; a missing timestamp is reported rather than read as a zero-length pass. Costs a pipeline drain per timestamp: for profiling only. `scene_report.py --gpu` prints the table. |

### `[prompts]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `style` | `auto` | `none (controls.ini only)` | ``src/gfx/play/play_config.cpp` (read from `controls.ini`)` | Button icons the game's prompts show. `auto` (the default) shows keyboard and mouse icons until a controller is used, then that controller's icons, and goes back to the keyboard when a key or mouse button is pressed. The other values are `switch` (the game's own icons), `xbox`, `playstation` and `keyboard` (keyboard and mouse). Also accepts `ps`, `ps4`, `ps5`, `dualsense`, `kbm`, `mouse` and `keyboard_mouse`. Stored in `controls.ini` under `[prompts]`, not in `nxrt.ini`. Set it in the launcher (Controls tab) or on the F1 page (Controller tab, Button prompts). Changes apply on the next frame, with no restart. Keyboard icons show the keys the action is bound to: a rebound jump key shows the new key, and a key with no icon of its own gets a plain key icon. Xbox and PlayStation icons follow `[padmap]`. |
| `dir` | `empty` | `NXRT_PROMPTS_DIR` | `src/gfx/play/prompts.cpp` | Folder searched first for `prompt_icons.pak`, the button icon pack. Empty: the search goes on to `prompts` beside the executable, then `assets/prompts` under the working directory, then the executable's folder. |

### `[sched]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `console_cores` | `true` | `NXRT_SCHED_CONSOLE_CORES` | `src/kernel/sched.cpp` | `false` turns off the console core model. |
| `host_cpus` | `empty` | `NXRT_SCHED_HOST_CPUS` | `src/kernel/sched.cpp` | Hexadecimal mask of host processors, intersected with the process affinity. Ignored when no bit matches. Empty: the runtime picks processors itself. |
| `pick` | `auto` | `NXRT_SCHED_PICK` | `src/kernel/sched.cpp` | Which host processors the three console cores use when `host_cpus` is empty. `auto`: the three fastest free physical cores, one set per running nxrt process. `top`: the highest-numbered processors instead. |
| `busy_mutex_hle` | `true` | `NXRT_SCHED_BUSY_MUTEX_HLE` | `src/kernel/busy_mutex.cpp` | `nn::os::LockBusyMutex` runs as host code that gives the processor away while it waits (the SDK's loop is a pure spin and starved the lock holder under the console core model). `false` leaves the SDK code in charge. |
| `priority_class` | `auto` | `NXRT_SCHED_PRIORITY_CLASS` | `src/kernel/sched.cpp` | Process priority class: `auto` (high when play mode has a window, otherwise left alone), `high`, `above_normal`, `normal`. The guest threads are pinned with the wake-up boost off, so under background CPU load a woken thread waits a scheduler quantum. |
| `spin_yield` | `true` | `NXRT_SCHED_SPIN_YIELD` | `src/kernel/busy_mutex.cpp` | The guest's `wfe` (and, every 64th time, `yield`) hand the host processor to another ready thread instead of spinning. `false`: a pause only. |
| `starvation_guard` | `true` | `NXRT_SCHED_STARVATION_GUARD` | `src/kernel/starvation_guard.cpp` | A guest thread that stays ready without running (because other programs keep the host processor busy) is boosted to top priority for 450 ms, and its yields stop handing the processor over. Linux also requires the thread's runqueue delay to grow over the window, so a thread that was merely asleep between frames is not boosted. |
| `starvation_ms` | `100` | `NXRT_SCHED_STARVATION_MS` | `src/kernel/starvation_guard.cpp` | How long a guest thread must stay ready and unscheduled before the guard boosts it. |
| `starvation_poll_ms` | `50` | `NXRT_SCHED_STARVATION_POLL_MS` | `src/kernel/starvation_guard.cpp` | Poll interval of the starvation guard, 10 to 1000 ms. |
| `app_cores` | ``0` (3 on Switch 1, 6 on Switch 2)` | `NXRT_SCHED_APP_CORES` | `src/kernel/thread.cpp`, `svc_info.cpp`, `sched.cpp` | Experiment: the number of cores the process is told it has (GetInfo CoreMask, valid core numbers), 1 to 16. Cores past the host's physical cores get SMT siblings as ideal processors. |
| `core_number_at` | `empty` | `NXRT_SCHED_CORE_NUMBER_AT` | `src/kernel/thread_diag.cpp` | Experiment: `<return address>:<core>` (hex address): nn::os::GetCurrentCoreNumber called from there answers `<core>`. |
| `render_place` | `off` | `NXRT_SCHED_RENDER_PLACE` | `src/kernel/host_place.cpp` | Placement of the render thread (nvn-render): `off` leaves it to Windows; `core5` makes console core 5's processor its ideal one; `apart` also keeps it off main's physical core; a hex mask sets its affinity. Placement is diagnostic; it is not a performance setting. |
| `place_log` | `false` | `NXRT_SCHED_PLACE_LOG` | `src/kernel/host_place.cpp` | Diagnostic: about 30 s in, one line with every registered thread's ideal processor and priority. |

### `[svc]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `unknown_log_limit` | `100` | `NXRT_SVC_UNKNOWN_LOG_LIMIT` | `src/kernel/svc.cpp` | Each unknown SVC number is logged for its first N calls, then every 1000th call. Read on the first unknown SVC. |

### `[system]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `language` | `auto` | `NXRT_SYSTEM_LANGUAGE` | `src/services/common.cpp` | Console language by name, e.g. `Japanese`. `auto` or empty: the player's pick in controls.ini (`[tweaks] language`, set in the launcher), else the host display language. A language the title lacks falls to its nearest sibling (British for American English, and so on), else American English. The log says which language was used and where it came from. |
| `region` | `empty (USA, 1)` | `NXRT_SYSTEM_REGION` | `src/services/common.cpp` | Region by name (`Japan`, `USA`, `Europe`, `Australia`, `HongKongTaiwanKorea`, `China`) or number (Japan 0 to China 5). Empty: USA. |
| `firmware` | `20.0.0` | `NXRT_SYSTEM_FIRMWARE` | `src/services/common.cpp` | Firmware version that `set:sys` GetFirmwareVersion reports. |
| `nickname` | `nxrt` | `NXRT_SYSTEM_NICKNAME` | `src/services/common.cpp` | Console nickname. |

### `[threads]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `host_stack_mb` | `64` | `NXRT_THREADS_HOST_STACK_MB` | `src/kernel/thread.cpp` | Host stack reservation per guest thread, in MiB. Values below 1: 64. |

### `[time]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `zone` | `host` | `NXRT_TIME_ZONE` | `src/services/time.cpp` | `utc` (any case) sets UTC. Any other value uses the host time zone. |

### `[title]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `program_id` | `the title's` (XC2 `0x0100E95004038000`, XB3 `0x010074F013262000`, XB1 `0x0100FF500E34A000`, XBX `0x0100453019AA8000`) | `NXRT_TITLE_PROGRAM_ID` | `src/services/common.cpp` | Title id of the game. `[process] program_id`, when set, overrides it. Also the default for `save_owner_id`. |
| `name` | `the title's name` (XB2 `Xenoblade 2 (Switch 2 Edition)`, XB3 `Xenoblade 3 (Switch 2 Edition)`, XB1 `Xenoblade 1 Definitive Edition (Switch 2 Edition)`, XBX `Xenoblade X Definitive Edition (Switch 2 Edition)`) | `NXRT_TITLE_NAME` | `src/services/common.cpp` | Title name in the control data. |
| `display_version` | `the title's version` (XC2 `0`, XB3 `3.0.0`, XB1 `2.0.0`, XBX `2.0.0`) | `NXRT_TITLE_DISPLAY_VERSION` | `src/services/common.cpp` | Display version string in the control data. |
| `supported_languages` | `empty (the title's language mask: 12 bits for XC2 and XBX, 11 for XB3, 9 for XB1)` | `NXRT_TITLE_SUPPORTED_LANGUAGES` | `src/services/common.cpp` | Comma list of language names (e.g. `AmericanEnglish,Japanese`), or a hex or decimal mask. Empty, or a list that names no language: the default. |
| `save_owner_id` | `the effective program id` | `NXRT_TITLE_SAVE_OWNER_ID` | `src/services/common.cpp` | Owner id of the title's save data. Unset, it follows the program id. |
| `account_save_size` | `4194304` (4 MiB) | `NXRT_TITLE_ACCOUNT_SAVE_SIZE` | `src/services/common.cpp` | Account save data size, in bytes. |
| `account_save_journal` | `4194304` (4 MiB) | `NXRT_TITLE_ACCOUNT_SAVE_JOURNAL` | `src/services/common.cpp` | Account save data journal size, in bytes. |
| `device_save_size` | `4194304 (4 MiB)` | `NXRT_TITLE_DEVICE_SAVE_SIZE` | `src/services/common.cpp` | Device save data size, in bytes. `0`: none. |
| `device_save_journal` | `4194304 (4 MiB)` | `NXRT_TITLE_DEVICE_SAVE_JOURNAL` | `src/services/common.cpp` | Device save data journal size, in bytes. `0`: none. |
| `cache_save_size` | `0` | `NXRT_TITLE_CACHE_SAVE_SIZE` | `src/services/common.cpp` | Cache save data size, in bytes. `0`: none. |
| `cache_save_journal` | `0` | `NXRT_TITLE_CACHE_SAVE_JOURNAL` | `src/services/common.cpp` | Cache save data journal size, in bytes. `0`: none. |
| `main_thread_stack` | `1048576` (0x100000) | `NXRT_TITLE_MAIN_THREAD_STACK` | `src/services/common.cpp` | Main thread stack size, in bytes (main.npdm). |
| `main_thread_priority` | `44` | `NXRT_TITLE_MAIN_THREAD_PRIORITY` | `src/services/common.cpp` | Main thread priority (main.npdm). |
| `main_thread_core` | `0` | `NXRT_TITLE_MAIN_THREAD_CORE` | `src/services/common.cpp` | Main thread processor number (main.npdm). |

### `[ui]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `terminology` | `empty` | `NXRT_UI_TERMINOLOGY` | `src/core/ui_language.cpp` | English interface terminology: `unburger` (`ub`, `unburger-english`) uses the installed translation's names, `standard` (`official`, `stock`, `none`) uses the official English names, and an empty value follows the effective applied UNBURGER translation. Independent of `[system] language`, the voice language and the F1 menu language. Read at start. |

### `[upscale]`

The FidelityFX DLL behaviour in the rows below is the Windows/Proton path. On native Linux, FSR 3
runs from embedded FidelityFX SPIR-V compute shaders and needs no DLL, and `dlss` / `dlaa` use NGX
Vulkan instead of the Streamline DLLs.

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `mode` | `off` | `NXRT_UPSCALE_MODE` | `src/gfx/extras/extras_state.cpp` | Upscaling: `off`, `fsr1` (AMD FSR 1; `spatial` is accepted as well) or `nis` (NVIDIA Image Scaling v1.0.3, any GPU; up to 2x per side, FSR 1 is used beyond that). Both upscale the picture when the render scale is below the window and the HDR scene when `scene_scale` is below 100. Temporal (`src/gfx/extras/temporal.cpp`, on the HDR scene before the tone map, with the scene depth, camera motion vectors made by the runtime and a sub-pixel jitter the runtime adds to the scene camera, see `jitter`): `fsr3` (AMD FSR 3.1 through the FidelityFX API, DLLs from `fsr_dll`), `dlss` (NVIDIA DLSS Super Resolution through Streamline, RTX GPUs, DLLs from `dlss_dll`; applies at the next start) and `dlaa` (DLSS at native size). `xess` is read and kept but runs as `off`. A temporal mode whose DLLs or GPU support are missing logs why and leaves the picture as `off`. Play mode reads the `[upscale]` section of `controls.ini` instead; the environment variable overrides the file. Applies live. |
| `quality` | `quality` | `NXRT_UPSCALE_QUALITY` | `src/gfx/extras/extras_state.cpp` | Render size preset of `fsr3` and `dlss`: `native` (100%, anti-aliasing only), `quality` (67%), `balanced` (59%), `performance` (50%), `ultra_performance` (33%) or `custom` (`scene_scale`). Takes effect only where the scene is rendered below the output size; Pokopia's scene renders at full size, so its temporal modes run at native size. Same reading rules as `upscale` `mode`. |
| `jitter` | `1` | `NXRT_UPSCALE_JITTER` | `src/gfx/extras/temporal.cpp` | With a temporal mode: `1` adds a Halton(2, 3) sub-pixel jitter to every scene camera block whose projection has none (the game's own TAA jitter never reaches its G-buffer camera). The shared column-major camera uses 8 phases; the row-major Xenoblade X camera uses 16. `0` never (debugging: no anti-aliasing gain). Read at start. |
| `jitter_sign` | `0` | `NXRT_UPSCALE_JITTER_SIGN` | `src/gfx/extras/temporal.cpp` | Debugging: flips the sign of the jitter handed to FSR 3 / DLSS (bit 0 x, bit 1 y). Read at the first temporal frame. |
| `sharpness` | `0.8` | `NXRT_UPSCALE_SHARPNESS` | `src/gfx/extras/extras_state.cpp` | FSR 1, NIS or FSR 3 sharpening, 0 to 1 (1 is the sharpest; DLSS has none). Same reading rules as `upscale` `mode`. Applies live. |
| `scene_scale` | `100` | `NXRT_UPSCALE_SCENE_SCALE` | `src/gfx/play/play_display.cpp` | Percent of the output size per side that the 3D scene is rendered at, 25 to 100 (100 = off). The scene goes through the game's own dynamic-resolution path; the HUD and post effects stay at full size. Same reading rules as `upscale` `mode`. Applies live. |
| `fsr_dll` | `empty` | `NXRT_UPSCALE_FSR_DLL` | `src/gfx/extras/extras_state.cpp` | Path of the FidelityFX API DLL for `fsr3`: `amd_fidelityfx_loader_vk.dll` (FidelityFX SDK v2.4.0, 39 KB, with `amd_fidelityfx_upscaler_vk.dll` beside it), the v1.1.4 `amd_fidelityfx_vk.dll`, or `amd_fidelityfx_upscaler_vk.dll` on its own (36 MB; it exports the same `ffx*` entry points, so the loader is optional); empty means the first of these that exists: the loader, then `amd_fidelityfx_vk.dll`, then the upscaler, in `upscalers\\fsr3\\` next to the executable (the release package's folder), then in the executable's own folder. Kept verbatim. Same reading rules as `upscale` `mode`. |
| `dlss_dll` | `empty` | `NXRT_UPSCALE_DLSS_DLL` | `src/gfx/extras/extras_state.cpp` | Folder (or the path of `sl.interposer.dll`) holding the Streamline DLLs for `dlss` / `dlaa`: `sl.interposer.dll`, `sl.common.dll`, `sl.dlss.dll` and `nvngx_dlss.dll` (Streamline v2.14.16 `bin/x64`), empty means `upscalers\streamline\` next to the executable when it holds `sl.interposer.dll` (the release package: the three Streamline DLLs are bundled, `nvngx_dlss.dll` is downloaded from NVIDIA by the launcher), else the executable's own folder. The F1 page lists `dlss` / `dlaa` as available when `sl.interposer.dll`, `sl.dlss.dll` and `nvngx_dlss.dll` are in that folder. `sl.interposer.dll` must carry NVIDIA's signature. Kept verbatim. Same reading rules as `upscale` `mode`. |
| `lock_render_size` | `0` | `NXRT_UPSCALE_LOCK_RENDER_SIZE` | `xc2/src/xc2_boot.cpp` (the render-size hook) | `1` keeps the 3D pass at the top dynamic-resolution rung (1280x720) instead of letting the game drop to 1216x684 / 1120x632 / 1024x576 / 960x540 under load. Sharper and steadier, a little slower in heavy scenes; some metal surfaces may shimmer slightly (known). The launcher's Picture page writes it. Read once, at the first render-target setup. Xenoblade X has no corresponding main-image hook, so this key does not change that title's own dynamic resolution. |
| `render_quality` | `empty` | `NXRT_UPSCALE_RENDER_QUALITY` | `src/gfx/nvn/nvn_gpu_texture.cpp`, `xc2/src/xc2_boot.cpp` | The F1 menu's render quality, stored as intent: `native`, `quality`, `balanced`, `performance`, `ultra_performance` or `console` (`nxrt/render_quality.h`). At start-up the scene and output scales follow from it and `[am] resolution`'s height, and every mode but `console` locks the render size. Empty: `[gfx] render_scale` / `output_scale` and `[upscale] lock_render_size` as set. For Xenoblade X the modes set the scales, but the title's own dynamic resolution is not locked by them. |
| `xess_dll` | `empty` | `NXRT_UPSCALE_XESS_DLL` | `src/gfx/extras/extras_state.cpp` | Location of `libxess.dll` supplied by the player; empty means not used. Kept verbatim. Same reading rules as `upscale` `mode`. |
| `frame_generation` | `0` | `NXRT_UPSCALE_FRAME_GENERATION` | `src/gfx/extras/extras_state.cpp` | `1` turns on FSR 3 frame interpolation (needs the FSR 3 mode, which this game cannot use: no motion vectors). Same reading rules as `upscale` `mode`. |
| `auto_mip_bias` | `1` | `NXRT_UPSCALE_AUTO_MIP_BIAS` | `src/gfx/nvn/api_dlss_replay.cpp`, `src/gfx/nvn/nvn_gpu_texture.cpp` | `1` computes an automatic negative texture LOD bias `log2(render_w / output_w) - 1` (quantized to 0.25 steps, clamped to `-3..0`) while DLSS, FSR 3 or TAAU is active, applied only to material samplers where the game originally requested anisotropy > 1 and linear mips (reflection cubemaps and blur chains stay untouched). `0` disables the automatic bias. Read once. |

### `[vi]`

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `buffer_max_resolution` | `docked 3, handheld 1` | `NXRT_VI_BUFFER_MAX_RESOLUTION` | `src/core/switch2.cpp` | What `nn::vi::QueryDisplayBufferMaxResolution` answers (0 720p, 1 1080p, 2 1440p, 3 2160p). |

### `[xcx]`

Character appearance preferences for Xenoblade X Definitive Edition. The launcher's Character
Customization page and the runtime's F1 Gameplay page read and write the same keys, so a value set
in either place applies to the other. The launcher shows the Avatar row when the effective data
contains a compatible female Avatar face, and offers the named data-eligible party rows; it cannot
read the current save's Avatar face. The runtime applies an Avatar value only to a compatible
female Avatar model and leaves a male or unsupported Avatar unchanged; the F1 page shows its Avatar
row after the runtime observes a compatible female Avatar model. The runtime scales the game's own
bust vector; it does not write the character record or a save, and a key for a character the
effective data does not mark as eligible is ignored.

| Key | Default | Environment | Read by | Meaning |
|---|---|---|---|---|
| `body_avatar_bust` | `100` | `NXRT_XCX_BODY_AVATAR_BUST` | `games/xcxns2/xcxns2_character_overlay.cpp`, `launcher-core/src/character_prefs.rs` | Chest scale of the player's Avatar as a percentage of its creation-value bust vector, 70 to 140. The launcher shows the row when the effective data contains a compatible female Avatar face; the runtime applies the value only to a compatible female Avatar model and leaves a male or unsupported Avatar unchanged. `100` keeps the creation values. A missing or malformed value means 100; a value outside the range is clamped. |
| `body_<pc_id>_bust` | `100` | `NXRT_XCX_BODY_<PC_ID>_BUST` | same | Chest scale of a party character (`pc_id` 1 to 22) as a percentage of the game's `DEF_PcList` bust vector, 70 to 140. `100` re-asserts the game-defined proportions even when the save carries a different value. |

## Environment-only switches (no ini key in `keys.tsv`)

The upstream table contains these rows without a section/key pair; they are environment
variables documented beside the config keys.

| Variable | Read by | Meaning |
|---|---|---|
| `NXRT_MENUMOUSE_LOG` | `src/gfx/play/menu_mouse.cpp` | Menu pointer debugging: `1` logs what the pointer hits and does, `2` also every widget it looks at, `3` also the parts of each button's box. |
| `NXRT_MENUMOUSE_DUMP` | `src/gfx/play/menu_mouse.cpp` | Logs every widget of each older GUI frame (pause screen, options, map) once: type, name, position, size and where the frame's camera puts it. |
| `NXRT_PBR_FLAGS_HIST` | `src/gfx/extras/extras_state.cpp` | Turns on the PBR material-flags histogram at startup, for a headless run that cannot click the End page switch: every ~2 s the G-Buffer `Etc` target is copied back and the `Etc.a` / `Etc.b` distribution is written to `pbr_diag.json`, together with the bounding box of the eight most frequent `Etc.a` values. `1` is on, anything else off. Observes only. |
| `NXRT_PBR_DEBUG_VIEW` | `src/gfx/extras/extras_state.cpp` | Picks a PBR debug view at startup, for a headless run that cannot move the End page slider: `0..20`, default off. For example `20` shows the three readings of the `Etc` flags byte side by side and `5` recolours the frame by `mat_id`. Observes only. |

## Launcher-written values

The launcher (upstream `settings.rs`) writes a baseline and owns these paths:

- `[fs] exefs`, `[fs] romfs`, `[fs] mods`, `[fs] save_dir`
- `[aoc] dir`
- `[nvn] shader_cache`, `[nvn] bc7_cache`
- `[am] operation_mode`, `[am] resolution` (resolution also writes `[gfx] window_width/height`)
- `[gfx] present_mode`
- `[dlss] upscaler`, `[dlss] frame_gen`
- `[upscale] render_quality`, `[upscale] lock_render_size`
- `[xc2] fps`, `[xc2] nav_overlay`, `[xc2] nav_picker`, `[xc2] nav_color`, `[xc2] voice_subtitles`,
  `[xc2] voice_lang`, `[xc2] voice_max_lines`, `[xc2] voice_debug`
- `[system] language`, `[media] video_decoder`, `[media] movie_timer_poke`, `[media] movie_pts_wallclock`

The Graphics page also edits `[nvn] mirror_capture` (`settings.mirror_capture`, `auto`/`on`/`off`)
and `[nvn] present_ahead` (`settings.present_ahead`, `auto`/`0`-`3`). The writer adds a key only
when the player changes it, and both controls are restart-required and apply at the next game
start.

The In-Game Features page also edits the Xenoblade 2 world and texture settings: `[pbr] world`,
`grass_distance`, `shadow_distance`, `shadow_quality`, `tex_override`, `tex_override_dir`,
`workbench`, and `[xc2] lod_dist_mult`, `lod_smart_cap`, `lod_affect_shadow`, `npc_dist_mult`,
`npc_pool_guard`. These controls are restart-required and apply at the next game start. The
legacy `[xc2] draw_distance` fallback is not exposed.

The Character Customization page also writes `[xcx] body_avatar_bust` and `[xcx] body_<pc_id>_bust`
through `character_prefs::write_bust_prefs`, which changes only the edited keys and preserves every
other line of the file.

`controls.ini` is a separate file (display/window/HDR/input) and is never auto-created by the
launcher. The per-control inventory is kept in the launcher's settings model.

### write semantics

`launcher-core/src/config/writer.rs` edits these files as text, not as a parsed model:

- Only the line of a known `section/key` changes. Comments, unknown keys, unknown sections,
 ordering, blank lines, spacing around `=`, trailing comments and quoted values are preserved.
- New keys are appended at the end of their section; a missing section is appended at the end of
 the file. A file's LF or CRLF style and final-newline state are preserved.
- A first write to a missing `nxrt.ini` starts from the same settings-owned baseline subset as
 upstream (`[am]`, `[gfx]`, `[dlss]`, `[upscale]`, `[xc2]`, `[system]`, `[media]`); setup-owned
 `[fs]`, `[aoc]` and `[nvn]` keys are not invented. The writer is atomic (temp file + rename).
- `controls.ini` is written only when it already exists; otherwise the write fails with
 `controls.ini does not exist yet. Start the game once so it creates it.` No file is created.
- Read normalisation matches upstream: `[xc2] fps` 30 → 0 and anything outside 0/90/120 → 60;
 `[xc2] ultrawide` off/0/false → off, else auto; empty `[gfx] present_mode` → fifo;
 `[audio] channels` other than 6 → 2; `voice_lang` aliases map to `zh_hans`/`zh_hant`/`ja`.
- Validation ranges: `[audio] out_latency_ms` 5..200, `launcher.json` `jobs` 0..256.
- `[am] resolution` also writes `[gfx] window_width`/`window_height` (0/0 for auto or an
 unparsable value), and `launcher.json` `lang` mirrors `[gfx] ui_language` (`zh` → `zh`,
 anything else → `auto`).
- `launcher.json` is merged as a JSON object: unknown keys and their JSON types survive.
- `launch.env` upserts `KEY=VALUE` lines and preserves comments, unknown keys, ordering and
 LF/CRLF; keys/values containing newlines or `=` in a key are rejected.
- Play builds `LaunchRequest` from `[xc2] fps`, `[system] language` and `launch.env`; the backend
 exports `NXRT_XC2_FPS`, `NXRT_NVN_PRESENT_INTERVAL_HZ` and `NXRT_SYSTEM_LANGUAGE`.

