// SPDX-License-Identifier: GPL-3.0-or-later
// Display extras (S14): HDR output, upscaling, frame generation and low-latency modes.
//
// Everything here is off by default except HDR "auto" (HDR is used when the display and Windows offer it). The settings are read once at
// start-up from the play-mode settings file (controls.ini, sections [hdr] [upscale] [latency]) with mpr.ini / environment overrides, and
// the live part can be changed from the F1 page. The pieces:
//
//   HDR       the game's scene pipeline is switched to float targets and a tone curve whose shoulder reaches the display's peak; the
//             present step encodes the result as HDR10 (ST 2084) or scRGB. See src/gfx/extras/hdr_*.
//   Upscale   a spatial pass, AMD FSR 1 or NVIDIA Image Scaling, in the present step (any internal resolution below the window size) or on
//             the HDR scene before the game's tone map. Temporal: FSR 3.1 (FidelityFX API, Vulkan DLLs loaded at run time) and DLSS / DLAA
//             (NVIDIA Streamline, loaded at run time) on the HDR scene before the tone map, with motion vectors made from depth and the
// camera matrices and the game's own projection jitter (src/gfx/extras/temporal.h). XeSS stays unavailable.
//   Latency   NVIDIA Reflex (VK_NV_low_latency2) and AMD Anti-Lag 2 (VK_AMD_anti_lag) markers and sleeps around input sampling.
#pragma once
#include <algorithm>
#include <cmath>
#include <cstdint>
#include <string>
#include <vector>

namespace nxrt::extras {

// the game runs dynamic resolution (75..100% of 1280x720) and every step of that ladder makes the
// amdvlk driver die on a barrier a few milliseconds later. The settings object of
// /monolib/shader/lib_nx.ini is found by the fs hook; this clamps its ~0.7 dynamic-resolution floor to 1.0 so the
// ladder cannot scale below 100%. Called once per frame while [upscale] pin_render_scale is on.
void pin_render_scale_tick();

// the game's dynamic resolution sets the size the upscaler is asked to work at, and that size lives in a
// per-frame record of the renderer, not in the ini settings (95.16). These two work on that record: the first is called
// whenever the size handed to the upscaler changes and scans the heap around the ini settings for the (width, height)
// pair; the second, when [upscale] pin_render_size is on, keeps writing the pinned size into the candidates it found.
void note_upscaler_input_size(uint32_t w, uint32_t h);
void pin_render_size_tick();

// ---- settings --------------------------------------------------------------------------------------------------------------------
// Auto: HDR when the display offers it. On: the HDR scene pipeline even without an HDR display. Native: as On, and the levels follow what the game
// declares for an HDR TV on Switch 2 (nn::vi layer content luminance ranges, NVN2 window colour space and HDR metadata).
enum class HdrMode : uint8_t { Off = 0, Auto, On, Native };
enum class HdrFormat : uint8_t { Auto = 0, Hdr10, ScRgb };     // swapchain flavour (Auto: HDR10 when offered, else scRGB)
// Accurate: the game's own picture plus the highlights it really has ([hdr] keep_highlights); Vivid: the picture stretched toward the peak
enum class HdrStyle : uint8_t { Accurate = 0, Vivid };

struct HdrSettings {
    HdrMode mode = HdrMode::Auto;
    HdrFormat format = HdrFormat::Auto;
    double peak_nits = 0;            // 0 = the display's reported peak (1000 when it reports none), else 200..10000
    double paper_white_nits = 0;     // 0 = Windows' SDR content brightness when HDR is on there (203 otherwise), else 80..500
    double highlight_boost = 1.0;    // 0 = the game's SDR look up to its own white, 1 = highlights reach the peak (0 .. 2)
    double ui_white_nits = 0;        // the game UI's white: 0 = paper white, else 80..500 (needs the UI split, [hdr] ui_split)
    bool deband = true;              // hide the 8-bit picture's steps (banding) in HDR with a fine noise
    HdrStyle style = HdrStyle::Accurate;   // live
};

// Nis: NVIDIA Image Scaling v1.0.3 (spatial, any GPU). Fsr3, Dlss, Dlaa: temporal (Dlaa = DLSS at the input size).
enum class UpscaleMode : uint8_t { Off = 0, Fsr1, Fsr3, Dlss, Xess, Nis, Dlaa };
// Temporal quality preset: the input scale per side (native 1, quality 1/1.5, balanced 1/1.7, performance 1/2, ultra performance 1/3); Custom
// keeps scene_scale. The scale only takes effect where the game renders the scene below its output (scene_scale); otherwise the temporal
// upscalers run at the input size (native anti-aliasing).
enum class UpscaleQuality : uint8_t { Native = 0, Quality, Balanced, Performance, UltraPerformance, Custom };
struct UpscaleSettings {
    UpscaleMode mode = UpscaleMode::Off;
    UpscaleQuality quality = UpscaleQuality::Quality;
    double sharpness = 0.8;          // 0 .. 1 (FSR 1 RCAS or the NIS sharpening; 1 = sharpest)
    int scene_scale = 100;           // 25 .. 100: percent of the output size the 3D scene is rendered at (the game's own dynamic-resolution path; HUD and post stay native)
    std::string fsr_dll;             // FidelityFX API DLL for FSR 3 (amd_fidelityfx_loader_vk.dll or amd_fidelityfx_vk.dll; empty: next to the exe)
    std::string dlss_dll;            // folder (or sl.interposer.dll path) of the Streamline + DLSS DLLs (empty: next to the exe)
    std::string xess_dll;            // libxess.dll the player supplies (empty: not used)
    bool frame_generation = false;   // FSR 3 frame interpolation (needs the FSR 3 mode)
};

enum class LatencyMode : uint8_t { Off = 0, Auto, On, Boost };   // Auto: whichever of Reflex / Anti-Lag 2 the GPU has; Boost: Reflex boost
struct LatencySettings {
    LatencyMode mode = LatencyMode::Off;
    int frames_ahead = 1;            // with the mode on: simulation of a frame waits until at most this many earlier frames are still unpresented (0 .. 3; -1 = no wait)
    bool log_timings = false;        // log one line of timings per second
};

// Picture controls applied in the present step (the output pass), on the display-encoded picture: black level, contrast, saturation, then gamma.
// All neutral (1, 1, 0, 1): the present step is left exactly as it is (the pass is skipped).
struct PictureSettings {
    double contrast = 1.0;     // 0.5 .. 1.5, around mid grey (0.5 of the encoded signal)
    double saturation = 1.0;   // 0 .. 2 (0 = grey)
    double black = 0.0;        // -0.5 .. 0.25: below 0 pulls the blacks down (the signal at -black becomes black), above 0 lifts them; white stays
    double gamma = 1.0;        // 0.5 .. 2: mid-tone brightness (signal^(1/gamma)); above 1 brightens
    bool neutral() const { return contrast == 1.0 && saturation == 1.0 && black == 0.0 && gamma == 1.0; }
    // The "vivid" preset's own values (picture_preset below), so the F1 page can badge its button like the neutral
    // one. Compared with a tolerance: these numbers come back from controls.ini as text.
    bool vivid() const {
        const auto close = [](double a, double b) { const double d = a - b; return d < 1e-6 && d > -1e-6; };
        return close(contrast, 1.10) && close(saturation, 1.15) && close(black, -0.03) && close(gamma, 1.0);
    }
};
// The named presets ([picture] preset): "neutral" and "vivid". False for any other name (*out unchanged).
inline bool picture_preset(const std::string& name, PictureSettings* out) {   // inline: the launcher's settings code uses it without nxrt_gfx
    if (name == "neutral" || name == "off" || name.empty()) {
        *out = PictureSettings{};
        return true;
    }
    if (name == "vivid") {   // a modest push against the game's hazy look
        *out = PictureSettings{};
        out->contrast = 1.10;
        out->saturation = 1.15;
        out->black = -0.03;
        return true;
    }
    return false;
}
PictureSettings picture_clamped(PictureSettings p);

struct Settings {
    HdrSettings hdr;
    UpscaleSettings upscale;
    LatencySettings latency;
    PictureSettings picture;
};

// Reads [hdr] [upscale] [latency] from the nxrt configuration (mpr.ini, environment NXRT_HDR_MODE ...). Never fails.
Settings settings_from_config();
// The settings in force (set once by play mode / the boot code from the file; the live fields change from the F1 page).
Settings settings();
void set_settings(const Settings& s);
// Lock-free reads of the live upscale fields (the render thread asks every frame).
UpscaleMode upscale_mode();
float upscale_sharpness();
int upscale_scene_scale();          // percent, 100 = off (a temporal mode with a quality preset other than Custom: the preset's percent)
UpscaleQuality upscale_quality();
bool upscale_temporal();            // the mode is FSR 3, DLSS or DLAA
int quality_percent(UpscaleQuality q);   // the preset's input scale per side in percent (Custom: -1)
// The game's own projection jitter as its TAA code last stored it (NDC units, the previous frame's; pkp_taa.cpp), for the log only.
void temporal_note_game_jitter(float x_ndc, float y_ndc);
// The picture controls in force for the present step (lock-free; the F1 page's sliders change them live before Apply and save).
struct PictureLive {
    float contrast = 1, saturation = 1, black = 0, gamma = 1;
    bool active = false;             // false: all neutral, the present step skips the adjustment
};
PictureLive picture_live();
void set_picture_live(const PictureSettings& p);   // only the live copy; set_settings() also sets it

// ---- HDR runtime state ---------------------------------------------------------------------------------------------------------
enum class OutputKind : uint8_t { Sdr8 = 0, Hdr10, ScRgb };
const char* output_kind_name(OutputKind k);

struct HdrState {
    bool scene_hdr = false;          // the game runs the HDR scene pipeline: float window / post targets, patched tone-map shader and curve
    OutputKind output = OutputKind::Sdr8;   // what the swapchain carries
    float paper_white_nits = 203;
    float peak_nits = 1000;
    float peak_ratio = 1;            // asymptote of the extended shoulder, in paper-white units (1 = the game's own SDR curve)
    bool display_hdr = false;        // Windows reports HDR on for the monitor (informational)
    float display_peak_nits = 0;
    float display_sdr_white_nits = 80;
    // What the game declares about its own output (0 / -1: not declared). Used by HdrMode::Native.
    float game_standard_nits = 0;    // nn::vi::SetLayerNextHdrStandardContentLuminanceRangeMetadata: the SDR-graded (paper white) range's maximum
    float game_extended_nits = 0;    // nn::vi::SetLayerNextHdrExtendedContentLuminanceRangeMetadata: the content's highlight maximum
    int game_color_space = -1;       // nvnWindowBuilderSetColorSpace value (NVN2 enum, raw)
    float game_max_cll = 0, game_max_fall = 0;   // nvnWindow(Builder)SetHdrContentMetadata
    float game_display_max_nits = 0; // nvnWindow(Builder)SetHdrDisplayMetadata maximum luminance
    uint32_t metadata_serial = 0;    // bumped whenever the swapchain's HDR metadata should be sent again
};
// Readable from any thread (a copy of a snapshot behind a lock-free sequence).
HdrState hdr_state();
void hdr_set_state(const HdrState& s);
inline bool hdr_scene_active() { return hdr_state().scene_hdr; }

// Recomputes paper white, peak and the peak ratio from settings() and the display numbers kept in the state (after a live settings change).
// The swapchain's output kind and scene_hdr never change here (they are decided when the renderer is created).
void hdr_refresh_levels();

// The game's declarations (HdrMode::Native). Thread-safe; each call refreshes the levels and the swapchain metadata, and logs the native decision once.
void hdr_note_layer_luminance(bool extended, unsigned min_nits, unsigned max_nits);
// color_space: the NVN2 value (-1 = not set); display: 10 floats (red, green, blue, white x/y, max, min luminance) or null; content: max CLL, max FALL or null.
void hdr_note_window_hdr(int color_space, const float* display, const float* content);
bool hdr_mode_native();

// Resolves the numbers the settings leave at 0 ("auto") against what the display reports.
void hdr_resolve_levels(const HdrSettings& s, bool display_hdr, float display_peak_nits, float display_sdr_white_nits, float* paper, float* peak);

// ---- Experimental PBR & Lighting Enhancement ---------------------------------------------------------------------------------------
// Decoupled into three orthogonal live structs:
//   1) WorldOverrideLive : engine/guest overrides independent of the PBR composite (LOD, CSM, native cloud/sun smoothing).
//   2) PbrLookDevLive    : PBR composite lighting & stylization (presets serialize only this struct).
//   3) PbrDebugLive      : transient inspection, A/B split, and experimental overrides (never saved in look-dev presets).
struct WorldOverrideLive {
    // Off by default: `[pbr] world` (F1 > Graphics) is the master switch; every field below is applied only while one
    // of the booleans is on, so the stock frame is unchanged when the switch is off.
    // LOD & draw distances (5)
    bool lod_enable = false;
    float grass_dist_scale = 1.6f;
    // Retired: world-object LOD is owned by [xc2] draw_distance (xc2_gfx_enhance.cpp). Kept at 1.00 so the old
    // PIXEL_RATIO table patch stays inert; the End-panel slider remains only for A/B debugging above 1.00.
    float world_lod_scale = 1.0f;
    bool shadow_dist_enable = false;
    float shadow_dist_scale = 1.5f;   // always equal to csm_dist_scale (see WorldTuning)

    // Cascaded shadow maps, PCSS contact-hardening & SunShadowMask filter (15)
    bool csm_enable = false;
    bool csm_d32_depth = false;
    bool shadow_soft_filter = false;
    float shadow_soft_radius = 1.75f;
    bool shadow_pcss_enable = false;
    float shadow_pcss_light_size = 1.15f; // 0.2..3.0: angular sun size (contact stays sharp, far penumbra softens)
    float shadow_csm_blend = 0.15f;       // 0.0..0.35: smooth cascade 0->1 & 1->2 transition band
    float shadow_far_fade = 0.18f;        // 0.0..0.40: smooth far-distance fade-out at Cascade 2 edge
    float csm_res_scale = 2.0f;
    float csm_dist_scale = 1.5f;
    float csm_depth_bias = 1.0f;
    float csm_normal_bias = 1.25f;
    float csm_char_dist = 25.0f;
    bool csm_true_sun_angle = false;
    float csm_min_sun_pitch = 18.0f;

    // Native cloud shadows & sun direction smoothing (5)
    bool cloud_shadow_override = false;
    float cloud_shadow_speed = 0.25f;
    float cloud_shadow_strength = 0.60f;
    float cloud_shadow_scale = 1.50f;
    float sun_smooth_time = 1.2f;
};
WorldOverrideLive world_override_live();
void set_world_override_live(const WorldOverrideLive& s, const WorldOverrideLive* before = nullptr);

// The World settings shown in F1, saved as [pbr] grass_distance / shadow_distance / shadow_quality.
// F1, the Graphics Tuner and the hooks all use these ranges, so the panels cannot drift apart.
constexpr float kGrassScaleMin = 0.5f, kGrassScaleMax = 4.0f;
constexpr float kShadowDistMin = 0.5f, kShadowDistMax = 2.5f;
constexpr float kShadowResMin = 1.0f, kShadowResMax = 4.0f;
struct WorldTuning {
    float grass = 1.6f;       // grass_dist_scale
    float shadow = 1.5f;      // csm_dist_scale, mirrored into shadow_dist_scale
    float shadow_res = 2.0f;  // csm_res_scale
};
// NaN and infinities (from the ini or a typed value) fall back to the default; std::clamp would let NaN through.
inline float clamp_grass_scale(float v) { return std::isfinite(v) ? std::clamp(v, kGrassScaleMin, kGrassScaleMax) : WorldTuning{}.grass; }
inline float clamp_shadow_dist(float v) { return std::isfinite(v) ? std::clamp(v, kShadowDistMin, kShadowDistMax) : WorldTuning{}.shadow; }
inline float clamp_shadow_res(float v) { return std::isfinite(v) ? std::clamp(v, kShadowResMin, kShadowResMax) : WorldTuning{}.shadow_res; }
WorldTuning world_tuning();
// Applies live and saves to nxrt.ini; false (with `err`) when the save failed.
bool set_world_tuning(const WorldTuning& t, std::string* err = nullptr);

// Cheap lock-free checks for hot paths.
bool world_lod_enabled();
bool world_csm_enabled();
bool world_csm_d32_enabled();
bool world_cloud_enabled();
bool world_any_override_enabled();
bool pbr_lighting_enabled();
bool pbr_sim_sun_enabled();

struct PbrLookDevLive {
    // Off by default: `[pbr] lighting` (F1 > Graphics) is the master switch.
    bool enabled = false;

    // Indirect lighting, occlusion & temporal denoise (16)
    bool gtao_enable = true;
    float gtao_strength = 0.85f;
    float gtao_radius = 1.2f;
    bool contact_shadows_enable = true;
    bool contact_shadows_full_res = true;
    float contact_shadows_strength = 0.65f;
    float contact_shadows_length = 0.08f;
    bool ssgi_enable = true;
    float ssgi_strength = 1.0f;
    float ssgi_saturation = 1.15f;
    float ssgi_emissive_boost = 0.85f;
    bool ssr_enable = true;
    float ssr_strength = 0.85f;
    float ssr_max_roughness = 0.55f;
    bool temporal_denoise = true;
    bool temporal_motion_vectors = true;

    // Sky IBL, point lights & moon lighting (8)
    bool auto_sun = true;
    bool ibl_enable = true;
    float ibl_strength = 0.85f;
    float wetness = 0.15f;
    bool point_light_pbr_enable = true;
    float point_light_pbr_strength = 0.85f;
    bool moon_enable = true;
    float moon_strength = 0.75f;

    // Atmosphere & 3D Froxel volumetrics (15)
    bool skylight_enable = true;
    float skylight_strength = 0.65f;
    float shadow_contrast = 0.35f;
    bool atmo_enable = true;
    float atmo_strength = 0.45f;
    float atmo_density = 0.65f;
    float atmo_sun_halo = 0.75f;
    float atmo_start_dist = 55.0f;
    float atmo_height_fog = 0.55f;
    bool volumetric_enable = true;
    float volumetric_strength = 0.75f;
    float volumetric_density = 0.55f;
    float volumetric_anisotropy = 0.72f;
    float volumetric_pt_boost = 0.45f;
    float volumetric_height_falloff = 0.035f;

    // World surface micro-detail (5)
    bool world_detail_enable = true;
    float macro_variation = 0.55f;
    float micro_normal_strength = 0.50f;
    float delight_strength = 0.40f;
    float crystal_refract_strength = 0.75f;

    // Character & anime stylization (25): relink_mode defaults off during M1/M2 material & lighting baseline
    bool relink_mode = false;
    float relink_ao_tint = 0.65f;
    float relink_shadow_tint = 0.45f;
    float relink_shadow_sat = 1.18f;
    float relink_terminator_sss = 0.55f;
    float relink_rim_strength = 0.60f;
    float relink_rim_width = 1.0f;
    float relink_rough_floor = 0.38f;
    float relink_metal_boost = 1.40f;
    float relink_black_lift = 0.0f;
    float relink_char_light_couple = 0.75f;
    float toon_protection = 0.75f;
    float char_shadow_weight = 0.70f;
    float char_armor_spec = 1.25f;
    // Official XC2 toon gradient ramp (toon_grad.witex): multiplies character (Mat=2) shading with the game's own table.
    bool toon_grad_enable = false;
    float toon_grad_strength = 0.60f;
    bool toon_grad_dlc = false;          // sample toon_dlc_grad.witex instead (DLC Blades; the per-pixel choice is not in the G-buffer)
    // Character eye shading (4.5d): analytic stand-in for XC3's layered eye stack (iris/sclera/additive/highlight).
    bool eye_enable = true;
    float eye_strength = 1.0f;
    float eye_ssr_strength = 0.15f;   // environment reflection: kept low, it must not flatten the pupil/iris layers
    float eye_depth_strength = 0.60f;
    float eye_lid_strength = 0.50f;
    float eye_sky_strength = 0.20f;
    float eye_layer_strength = 0.70f;
    float eye_highlight_strength = 1.0f;
};
PbrLookDevLive pbr_lookdev_live();
void set_pbr_lookdev_live(const PbrLookDevLive& s, const PbrLookDevLive* before = nullptr);
// Once per frame: apply the `[pbr] lighting` / `[pbr] world` ini switches (written by the F1 > Graphics toggles) to
// the live structs on a value change. Panel edits made between changes are preserved (edge-triggered).
void pbr_sync_toggles();

struct PbrDebugLive {
    int debug_view = 0;   // 0=Final .. 13=Clay, 14=Lights, 15=ShadowMask, 16=PtLight, 17=CSM, 18=Froxel, 19=ToonGrad, 20=EtcFlags, 21=EyeMask
    float split_x = 1.0f;
    // Copy G-Buffer Etc target back from the GPU every ~2 s and publish its histogram in pbr_diag.json (read-only).
    bool flags_hist = false;
    // Experimental overrides (not part of standard look-dev presets)
    bool sim_sun_arc = false;   // off by default: simulated arc keeps moving the sun and makes A/B comparisons unstable
    float sim_sun_azim_offset = 0.0f;
    float sun_azimuth = 0.65f;
    float sun_elevation = 0.70f;
    bool toon_grad_albedo = false;
    float toon_grad_day_override = -1.0f;   // < 0 = follow engine sun weight, 0 = night, 1 = day
};
PbrDebugLive pbr_debug_live();
void set_pbr_debug_live(const PbrDebugLive& s);

// ---- Gen-2 Material Remap, Unified Lighting & Read-Only Pixel Probe (M0/M1/M2 transient state) -----------------------------------
struct PbrMatRule {
    bool enabled = false;
    int flags = 1;                // exact Etc.a byte (world objects: e.g. 1 or 17; characters mat_id==2 are always protected)
    bool match_etc_b = false;     // when true, require exact Etc.b byte
    int etc_b = 0;                // 0..255
    float r0_min = 0.0f;          // inclusive base roughness gate [0, 1]
    float r0_max = 1.0f;
    float m0_min = 0.0f;          // inclusive base metalness gate [0, 1]
    float m0_max = 1.0f;
    float roughness_scale = 1.0f; // r1 = clamp(r0 * scale + bias, roughness_min, roughness_max)
    float roughness_bias = 0.0f;
    float roughness_min = 0.04f;
    float roughness_max = 0.995f;
    float metal_bias = 0.0f;      // reserved for M1+ (0 = unchanged)
    float spec_scale = 1.0f;      // reserved for M1+/M2 (1 = unchanged)
};

struct PbrGen2MaterialLive {
    static constexpr uint32_t kMaxRules = 8;
    bool enabled = false;         // master switch for Gen-2 material remap (off = bit-identical Gen-1)
    bool show_hit_mask = false;   // highlight matching pixels in composite without altering lighting or history
    int highlight_rule = -1;      // -1 = all enabled rules, 0..7 = single rule
    uint32_t version = 0;         // auto-bumped on every edit to invalidate SSR/temporal history
    PbrMatRule rules[kMaxRules] = {};
};
PbrGen2MaterialLive pbr_gen2_material_live();
void set_pbr_gen2_material_live(const PbrGen2MaterialLive& s);

// M2 Unified Lighting Budget (neutral defaults = exact Gen-1 behavior during M0/M1)
struct PbrGen2LightingLive {
    bool enabled = false;
    float pt_diffuse_scale = 0.0f;            // R2 retired (point-light PBR is pure GGX spec; kept for JSON compat)
    float pt_spec_scale = 1.0f;               // 1.0 = Gen-1 GGX specular
    float native_light_dedup_strength = 0.0f; // 0.0 = off; M2 suppresses duplicate native+PBR local light energy
    float night_ambient_floor = 0.0f;         // 0.0 = off; M2 dark-level anchor
    float indoor_outdoor_blend = -1.0f;       // <0 = auto; 0..1 manual override
    // Modern Soft Bloom (5-mip Karis-averaged Jimenez downsample + 9-tap tent upsample; off = zero VRAM/GPU cost)
    bool soft_bloom_enable = false;
    float soft_bloom_strength = 0.30f;        // 0..1.5
    float soft_bloom_threshold = 0.75f;       // 0.2..3.0 linear HDR knee threshold
    float soft_bloom_radius = 0.65f;          // 0.2..1.2 mip scatter weight
    // Source-level scaling of XC2's vanilla Bloom (scales first blur pass after bright-pass extract,
    // preserving temporal history and sun god-rays; 1.0 = bit-exact vanilla, 0.0 = off)
    float vanilla_bloom_scale = 1.0f;         // 0..1.0
};
PbrGen2LightingLive pbr_gen2_lighting_live();
void set_pbr_gen2_lighting_live(const PbrGen2LightingLive& s);
// Lock-free hot-path getter for NVN replay (returns 1.0f when PBR/M2 is off unless NXRT_VANILLA_BLOOM_SCALE is set).
float pbr_vanilla_bloom_scale();

// M3 Stylized Character Sub-Material & Shading (decoupled from relink_mode; off = bit-identical to M2)
struct PbrGen2CharacterLive {
    bool enabled = false;
    bool show_submat_mask = false;    // 5-color diagnostic mask on mat_id==2: Peach=Skin, Blue=Hair, Green=Cloth, Gold=Metal, White=Eye
    float skin_sss_strength = 0.45f;      // 0..1.5
    float skin_shadow_lift = 0.20f;       // 0..1.0
    float hair_spec_strength = 0.55f;     // 0..1.5
    float hair_stability = 0.70f;         // 0..1.0
    float cloth_sheen_strength = 0.35f;   // 0..1.5
    float cloth_shadow_sat = 1.12f;       // 0.8..1.5
    float armor_spec_boost = 1.25f;       // 0.5..2.5
    float shadow_ramp_strength = 0.40f;   // 0..1.2
    float rim_strength = 0.45f;           // 0..1.5
    float rim_width = 0.90f;              // 0.5..2.0
    float contact_shadow_boost = 0.35f;   // 0..1.0
    float skin_ssss_radius = 0.65f;       // 0..1.5: cross-bilateral screen-space skin subsurface diffusion
    float hair_aniso_strand = 0.75f;      // 0..1.5: XC3 horizontal SNN calm base + UV-locked strand shift + backlit glow
    float face_shadow_softness = 0.45f;   // 0..1.0: facial shadow crease softening + warm peach bounce + velvet fuzz
};
PbrGen2CharacterLive pbr_gen2_character_live();
void set_pbr_gen2_character_live(const PbrGen2CharacterLive& s);

// M4 World Atmosphere & Environmental Response (decoupled from relink_mode; off = bit-identical to M3)
struct PbrGen2WorldLive {
    bool enabled = false;
    // Rain & wet surface physical response
    float wetness_override = -1.0f;       // <0 = auto from live native weather; 0..1 = manual wetness override
    float rain_roughness_drop = 0.55f;    // 0..1: compresses upward-facing world roughness (feeds SSR + composite)
    float rain_albedo_darken = 0.25f;     // 0..0.6: porous albedo darkening when wet (stone/wood/earth)
    float rain_puddle_strength = 0.45f;   // 0..1.5: upward-facing wet sheen & sky/SSR reflection boost
    // Distant aerial perspective (horizon-tinted depth haze, night-aware, character-safe)
    float aerial_strength = 0.35f;        // 0..1.5
    float aerial_start_dist = 45.0f;      // 10..200 m
    float aerial_height_falloff = 0.35f;  // 0..1.0
    // Foliage & grass (mat_id==0 / flags&0x04) backlit translucency & harsh-sparkle softening
    float foliage_translucency = 0.45f;   // 0..1.5
    float foliage_softness = 0.35f;       // 0..1.0
    // Water & crystal Fresnel/clarity enhancement (non-character)
    float water_crystal_boost = 0.40f;    // 0..1.5
    // Cloud Sea (fs f55686deaf0d98a0 late-depth surface) volume relief, sun transmittance & 3D volumetric coastal mist
    float cloud_sea_relief = 0.55f;       // 0..1.5: multi-scale cloud crest/trough relief & cool trough depth
    float cloud_sea_transmittance = 0.65f;// 0..1.5: dual-lobe HG forward sun scattering & silver lining
    float cloud_sea_shore_fog = 0.0f;     // 0..1.5: zero-noise 3D volumetric coastal soft-fog spill above live sea level (default off; opt-in)
    // Rock / Cliff world-space triplanar micro-normal & ledge/slope weathering (all maps)
    float rock_triplanar_strength = 0.65f;// 0..1.5: anti-aliased 3-band geological strata/facet/grain micro-normal
    float rock_slope_detail = 0.50f;      // 0..1.5: cliff ledge moss/damp transition & steep strata crevices
    // Grass / Vegetation (0x04 / 0x84) world-space tuft relief, root contact darkening & canopy scatter
    float foliage_depth_detail = 0.65f;   // 0..1.5: anti-aliased grass tuft relief, root AO & tip stratification
};
PbrGen2WorldLive pbr_gen2_world_live();
void set_pbr_gen2_world_live(const PbrGen2WorldLive& s);

struct PbrProbeResult {
    bool valid = false;
    bool pending = false;
    bool stale = false;
    uint32_t request_id = 0;
    uint64_t capture_gen = 0;
    uint32_t scene_w = 0, scene_h = 0;
    uint32_t gbuf_w = 0, gbuf_h = 0;
    uint32_t scene_x = 0, scene_y = 0;
    uint32_t gbuf_x = 0, gbuf_y = 0;
    float qx = 0.0f, qy = 0.0f;
    uint32_t flags = 0;
    uint32_t etc_b = 0;
    uint32_t mat_id = 0;
    float r0 = 0.0f, m0 = 0.0f;
    float r1 = 0.0f, m1 = 0.0f;
    int matched_rule = -1;        // -1 = no match, 0..7 = first matching enabled rule
    float lin_depth = 0.0f;
    float col_rgb[3] = {};
    float nom_xyz[3] = {};
    // R1 4-item linear luminance (Y) energy breakdown: energy_base + indirect + spec + atmo == energy_final
    float energy_base = 0.0f;      // Native deferred scene luminance Y(scene)
    float energy_indirect = 0.0f;  // Occlusion + indirect delta dY (De-light / GTAO / CS / Skylight / SSGI)
    float energy_spec = 0.0f;      // Specular + local light delta dY (IBL / SSR / PointLight / Moon / M2 night)
    float energy_atmo = 0.0f;      // Atmosphere + character stylization delta dY (M4 / Volume / M3 / Eye)
    float energy_final = 0.0f;     // Measured final PBR composite luminance Y(out_color)
    float probe_ao = 1.0f;         // Sampled GTAO factor at probed pixel
    float probe_wet = 0.0f;        // Sampled M4 effective wetness mask at probed pixel
    // T1.1 World context captured alongside the probe readback
    bool env_valid = false;
    uint32_t map_id = 0;
    uint32_t weather_id = 0;
    uint32_t weather_slot = 5;
    int time_hour = 0;
    int time_minute = 0;
    char map_name[48] = {};
    char map_res[16] = {};
    char status[64] = {};
};
uint32_t pbr_probe_request(float qx, float qy);
void pbr_probe_clear();
PbrProbeResult pbr_probe_result();

// ---- T1.2 Single-Frame On-Demand Deep Pick (Draw + Shader + Bound Textures + Blast Radius) ------------------------------------
struct PbrDeepPickTex {
    uint8_t set = 0;
    uint8_t binding = 0;
    uint32_t tex_id = 0;
    uint32_t width = 0;
    uint32_t height = 0;
    uint32_t levels = 1;
    uint64_t content_hash = 0;     // 64-bit FNV-1a over dims/fmt + sample bytes (0 if GPU-only RT)
    uint32_t frame_uses = 0;       // Blast radius: how many draws in the captured frame bound this tex_id
    bool is_rt = false;            // True if GPU-only / no CPU backing mem
    char fmt[24] = {};             // e.g. "BC7", "RGBA8", "RGBA_ASTC_5x4"
};

struct PbrDeepPickDraw {
    uint32_t draw_index = 0;       // 0-based draw sequence in the frame
    uint64_t samples = 0;          // Hardware occlusion query passed samples at (px, py)
    uint8_t pass_kind = 0;         // 0=Other, 1=GBuf, 2=DepthOnly, 3=ForwardBlend, 4=ForwardOpaque, 5=Post/FS
    uint8_t ncolor = 0;
    bool blend_enabled = false;
    bool depth_test = false;
    bool depth_write = false;
    uint32_t rt_w = 0, rt_h = 0;
    uint32_t fs_frame_uses = 0;    // Blast radius: how many draws in the captured frame used this FS hash
    char vs_hash[20] = {};
    char fs_hash[20] = {};
    static constexpr uint32_t kMaxTex = 12;
    uint32_t tex_count = 0;
    PbrDeepPickTex tex[kMaxTex] = {};
};

struct PbrDeepPickResult {
    bool valid = false;
    bool pending = false;
    uint32_t request_id = 0;
    float qx = 0.0f, qy = 0.0f;
    uint32_t total_frame_draws = 0;
    uint32_t queried_draws = 0;
    static constexpr uint32_t kMaxHits = 16;
    uint32_t hit_count = 0;
    PbrDeepPickDraw hits[kMaxHits] = {};
    bool env_valid = false;
    uint32_t map_id = 0;
    uint32_t weather_id = 0;
    uint32_t weather_slot = 5;
    int time_hour = 0;
    int time_minute = 0;
    char map_name[48] = {};
    char map_res[16] = {};
    char status[64] = {};
};

uint32_t pbr_deep_pick_request(float qx, float qy);
void pbr_deep_pick_clear();
PbrDeepPickResult pbr_deep_pick_result();
bool pbr_deep_pick_consume(uint32_t* req_id, float* qx, float* qy);
void pbr_deep_pick_publish(const PbrDeepPickResult& res);

void pbr_set_camera_matrices(const float view[16], const float vp[16]);

struct PbrPointLight {
    float pos_ws[3] = {};
    float radius = 0.0f;
    float color[3] = {};
    float intensity = 0.0f;
};

struct PbrLightSnapshot {
    static constexpr uint32_t kMaxPointLights = 8;
    bool valid = false;
    bool sun_active = false;
    float sun_weight = 0.0f;
    bool has_time_of_day = false;
    float time_of_day = 0.0f;
    bool sun_simulated = false;
    float sun_dir_ws[3] = {0.0f, 1.0f, 0.0f};   // normalized dir pointing TOWARD sun
    float sun_color[3] = {1.0f, 1.0f, 1.0f};
    float sun_intensity = 0.0f;
    float ambient_color[3] = {0.0f, 0.0f, 0.0f};
    float char_dir_ws[3] = {0.0f, 1.0f, 0.0f};  // normalized dir pointing TOWARD character/toon key light
    bool has_secondary_dir = false;
    float sec_dir_ws[3] = {0.0f, 1.0f, 0.0f};
    float sec_color[3] = {0.0f, 0.0f, 0.0f};
    uint32_t total_point_lights = 0;
    uint32_t visible_point_lights = 0;
    uint32_t point_light_count = 0;
    PbrPointLight point_lights[kMaxPointLights] = {};
};
void pbr_set_light_snapshot(const PbrLightSnapshot& snap);
PbrLightSnapshot pbr_light_snapshot();

struct PbrCsmSnapshot {
    bool valid = false;
    uint64_t serial = 0;
    float mat[3][16] = {};   // raw 16 floats each from DrPixlShadowCacheMan + {0x5cb0, 0xc250, 0x127f0}
    float dist[3] = {};      // split distances (+0x5c50, +0xc1f0, +0x12790)
    float bias[3] = {};      // shader depth biases (+0x5c58, +0xc1f8, +0x12798)
    float zdepth[3] = {};    // ortho Z ranges (+0x5c5c, +0xc1fc, +0x1279c)
};
void pbr_set_csm_snapshot(const PbrCsmSnapshot& snap);
PbrCsmSnapshot pbr_csm_snapshot();

struct PbrDiagSnapshot {
    uint64_t gbuf_seen_frames = 0;
    uint64_t gbuf_captured_frames = 0;
    uint64_t tonemap_hits = 0;
    uint64_t eval_frames = 0;
    uint32_t gbuf_w = 0, gbuf_h = 0;
    uint32_t scene_w = 0, scene_h = 0;
    int gbuf_col_fmt = 0, gbuf_etc_fmt = 0, gbuf_nom_fmt = 0;
    int depth_mode = 0;
    int cam_source = 0;   // 0=fallback, 1=ubo, 2=direct
    float cam_p00 = 0, cam_p11 = 0, cam_p22 = 0, cam_p23 = 0;
    uint32_t gbuf_draws = 0;
    uint32_t gbuf_draws_after_cap = 0;
    uint32_t gbuf_tex_ids[4] = {};
    uint32_t scene_tex_id = 0;
    char capture_trigger[32] = {};
    char tonemap_hash[32] = {};
    char last_skip[64] = {};
    // Material flags byte (Etc.a) histogram of one captured G-Buffer, refreshed while PbrDebugLive::flags_hist is on.
    // The game's own model shaders write that byte; the composite reads its low two bits as mat_id and Etc.b as the toon row.
    bool etc_hist_valid = false;
    uint32_t etc_hist_frames = 0;
    uint32_t etc_hist_w = 0, etc_hist_h = 0;
    uint32_t etc_a_hist[256] = {};      // Etc.a, 0..255
    uint32_t etc_b_hist[256] = {};      // Etc.b, 0..255 (the toon-row source)
    uint32_t etc_a7_hist[8] = {};       // Etc.a & 7
    uint32_t etc_matid_hist[4] = {};    // Etc.a & 3, what the composite calls mat_id
    // Joint (Etc.a, Etc.b) counts, largest 64 pairs only: a material bakes its flags byte and its toon row together, so
    // the pair is what identifies a material when one of the two is ambiguous.
    uint32_t etc_pair_count = 0;
    uint32_t etc_pair_a[64] = {};
    uint32_t etc_pair_b[64] = {};
    uint32_t etc_pair_n[64] = {};
    // Bounding box, in readback pixels, of the eight most frequent Etc.a values: the joint table says which values occur,
    // this says where. Their only use is to crop a debug-view-20 screenshot onto the handful of pixels a value owns.
    uint32_t etc_bbox_count = 0;
    uint32_t etc_bbox_a[8] = {};
    uint32_t etc_bbox_x0[8] = {}, etc_bbox_y0[8] = {}, etc_bbox_x1[8] = {}, etc_bbox_y1[8] = {}, etc_bbox_n[8] = {};
};
PbrDiagSnapshot pbr_diag_snapshot();

// ---- XC2 official toon gradient LUTs ---------------------------------------------------------------------------------------------
// Four 512x256 RGBA8 ramps (toon_grad / toon_grad_night / toon_dlc_grad / toon_dlc_grad_night) deswizzled to row-major.
// The game module reads them from the player's own romfs archive at start-up (src/xc2_toon_grad.cpp) and hands them over
// here; the PBR composite uploads them on its next frame. Nothing derived from the game is shipped in this runtime.
struct ToonGradTables {
    uint32_t width = 0, height = 0;
    std::vector<uint8_t> day, night, dlc_day, dlc_night;
};
void pbr_set_toon_grad_tables(const ToonGradTables& tables);
// True once the four tables are uploaded and the composite may sample them (the End page shows this).
bool pbr_toon_grad_available();

void pbr_request_diag_pack();
bool pbr_diag_pack_active();
bool pbr_diag_pack_tick(bool capture_busy, std::string* out_shot_path, std::string* out_done_dir);

// ---- Transient World Time & Weather Debug Control (memory-only, never saved to presets) -----------------------------------------
// Populated on the guest main thread (GameApplet::update) from XC2's native weather queue and time manager; commands are pushed
// from the End debug panel and consumed safely on the guest thread via nxrt::dispatch_call.
enum class WorldEnvCmdKind : uint8_t {
    None = 0,
    SetWeatherSlot,  // arg0 = slot (1..4 map weather slots, 5 = default/clear), fade_sec = transition seconds
    SetWeatherLock,  // arg0 = 1 (freeze auto weather rotation) / 0 (resume auto rotation)
    SetTime,         // arg0 = hour (0..23), arg1 = minute (0..59)
    SetTimeStop,     // arg0 = 1 (freeze clock) / 0 (resume clock)
};

struct WorldEnvDebugCmd {
    WorldEnvCmdKind kind = WorldEnvCmdKind::None;
    int arg0 = 0;
    int arg1 = 0;
    float fade_sec = 0.5f;
};

struct WorldEnvDebugSnapshot {
    bool valid = false;
    uint32_t map_id = 0;
    uint32_t current_slot = 5;        // 1..4 = map weather slot, 5 = default/clear
    uint32_t current_weather_id = 0;  // native FLD_WeatherInfo ID (0 = default/none)
    uint32_t slot_weather_ids[4] = {};
    bool weather_locked = false;      // true when auto weather rotation is frozen
    bool time_stopped = false;        // true when clock progression is frozen
    int hour = 0;
    int minute = 0;
    char map_name[48] = {};
    char map_res[16] = {};
    char last_status[96] = {};
};

void world_env_debug_push_cmd(const WorldEnvDebugCmd& cmd);
bool world_env_debug_pop_cmd(WorldEnvDebugCmd* out);
void world_env_debug_set_snapshot(const WorldEnvDebugSnapshot& snap);
WorldEnvDebugSnapshot world_env_debug_snapshot();

// ---- T2 One-Click Texture Export (PNG) & T3 Hash Texture Hot-Replace Loader ------------------------------------------------------
struct TexExportStatus {
    bool ok = false;
    bool pending = false;
    uint32_t tex_id = 0;
    uint64_t content_hash = 0;
    uint32_t queued_remaining = 0;
    char path[260] = {};
    char message[160] = {};
};
void pbr_request_tex_export(uint32_t tex_id, uint64_t content_hash);
bool pbr_take_tex_export_request(uint32_t* tex_id, uint64_t* content_hash);
void pbr_publish_tex_export_status(const TexExportStatus& st);
TexExportStatus pbr_tex_export_status();

struct TexOverrideStats {
    bool enabled = false;
    uint32_t scanned_files = 0;
    uint32_t scanned_dds = 0;
    uint32_t scanned_png = 0;
    uint32_t pack_count = 0;
    uint32_t loaded_gpu = 0;
    uint32_t active_hits = 0;
    uint32_t generation = 0;
    uint64_t vram_bytes = 0;
    char dir[260] = {};
    char last_msg[160] = {};
};
void pbr_tex_override_set_enabled(bool en);
bool pbr_tex_override_enabled();
void pbr_tex_override_request_reload();
uint32_t pbr_tex_override_reload_seq();
void pbr_publish_tex_override_stats(const TexOverrideStats& st);
TexOverrideStats pbr_tex_override_stats();

// [pbr] workbench: opt-in for the Python workbench launcher and its scene_scan command file bridge.
bool pbr_workbench_enabled();

// ---- T1.5 Single-Frame Scene Scanner & T3 Diagnostic Hash Highlight ---------------------------------------------------------------
inline constexpr uint32_t kPbrSceneScanMaxGroups = 32;

struct SceneScanGroup {
    uint8_t pass_kind = 0;      // 0=GBuf, 1=FwdOpaque, 2=FwdBlend, 3=Post
    uint8_t ncolor = 0;
    bool blend_enabled = false;
    char fs_hash[24] = {};
    uint32_t draw_count = 0;
    uint32_t score = 0;
    uint32_t tex_count = 0;
    PbrDeepPickTex tex[PbrDeepPickDraw::kMaxTex] = {};
};

struct SceneScanResult {
    bool valid = false;
    bool pending = false;
    uint32_t total_draws = 0;
    uint32_t total_groups = 0;
    uint32_t group_count = 0;
    int32_t map_id = -1;
    int32_t weather_id = -1;
    char map_name[64] = {};
    char map_res[24] = {};
    char json_path[260] = {};
    char status[160] = {};
    SceneScanGroup groups[kPbrSceneScanMaxGroups] = {};
};

void pbr_scene_scan_request();
bool pbr_scene_scan_consume();
void pbr_scene_scan_publish(const SceneScanResult& res);
SceneScanResult pbr_scene_scan_result();

struct TexHighlightState {
    bool active = false;
    char fs_hash[24] = {};  // empty = match any FS (single-texture mode); non-empty = match this material group's FS
    uint32_t count = 0;
    uint64_t hashes[PbrDeepPickDraw::kMaxTex] = {};
};

void pbr_tex_highlight_set(uint64_t content_hash);
void pbr_tex_highlight_set_group(const char* fs_hash, const uint64_t* hashes, uint32_t count);
void pbr_tex_highlight_clear();
uint32_t pbr_tex_highlight_seq();
TexHighlightState pbr_tex_highlight_state();
uint64_t pbr_tex_highlight_hash();

}  // namespace nxrt::extras
