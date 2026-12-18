// SPDX-License-Identifier: GPL-3.0-or-later
// Settings and runtime state of the display extras (include/nxrt/extras.h).
#include "nxrt/extras.h"
#include "live_snapshot.h"

#include <algorithm>
#include <atomic>
#include <cctype>
#include <cstdio>
#include <deque>
#include <mutex>
#include <utility>

#include "nxrt/config.h"
#include "nxrt/log.h"
#include "extras/hdr_math.h"

namespace nxrt::extras {
namespace {

std::string lower(std::string s) {
    for (char& c : s) c = static_cast<char>(std::tolower(static_cast<unsigned char>(c)));
    return s;
}

std::mutex g_mu;
Settings g_settings;
bool g_settings_set = false;
std::atomic<int> g_upscale_mode{-1};          // -1: not read yet
std::atomic<float> g_upscale_sharp{0.8f};
std::atomic<int> g_scene_scale{100};
std::atomic<int> g_upscale_quality{static_cast<int>(UpscaleQuality::Quality)};
std::atomic<float> g_pic_contrast{1.0f}, g_pic_saturation{1.0f}, g_pic_black{0.0f}, g_pic_gamma{1.0f};
std::atomic<bool> g_pic_active{false};

std::mutex g_hdr_mu;
std::atomic<uint64_t> g_seq{0};
HdrState g_state;

}  // namespace

const char* output_kind_name(OutputKind k) {
    switch (k) {
        case OutputKind::Sdr8: return "sdr8";
        case OutputKind::Hdr10: return "hdr10";
        case OutputKind::ScRgb: return "scrgb";
    }
    return "?";
}

Settings settings_from_config() {
    Settings s;
    // Off by default since 0.1.4: the film overlay does not go through the HDR10 encode yet, so on a display Windows reports as
// HDR every cutscene's frame came out green (2026-11-21). HDR is one key away - [hdr] mode = auto, or the launcher's video
// page - and the 3D scene renders in HDR once it is on.
const std::string hm = lower(config_get_str("hdr", "mode", "off"));
    s.hdr.mode = hm == "off" || hm == "0" || hm == "false" ? HdrMode::Off : hm == "on" || hm == "1" || hm == "true" ? HdrMode::On : hm == "native" ? HdrMode::Native : HdrMode::Auto;
    const std::string hf = lower(config_get_str("hdr", "format", "auto"));
    s.hdr.format = hf == "hdr10" ? HdrFormat::Hdr10 : hf == "scrgb" ? HdrFormat::ScRgb : HdrFormat::Auto;
    s.hdr.peak_nits = std::clamp(config_get_double("hdr", "peak_nits", 0.0), 0.0, 10000.0);
    if (s.hdr.peak_nits != 0 && s.hdr.peak_nits < 200) s.hdr.peak_nits = 200;
    s.hdr.paper_white_nits = std::clamp(config_get_double("hdr", "paper_white_nits", 0.0), 0.0, 500.0);
    if (s.hdr.paper_white_nits != 0 && s.hdr.paper_white_nits < 80) s.hdr.paper_white_nits = 80;
    s.hdr.highlight_boost = std::clamp(config_get_double("hdr", "highlight_boost", 1.0), 0.0, 2.0);
    s.hdr.ui_white_nits = std::clamp(config_get_double("hdr", "ui_white_nits", 0.0), 0.0, 500.0);
    if (s.hdr.ui_white_nits != 0 && s.hdr.ui_white_nits < 80) s.hdr.ui_white_nits = 80;
    s.hdr.deband = config_get_bool("hdr", "deband", true);
    s.hdr.style = lower(config_get_str("hdr", "style", "accurate")) == "vivid" ? HdrStyle::Vivid : HdrStyle::Accurate;

    const std::string um = lower(config_get_str("upscale", "mode", "off"));
    s.upscale.mode = um == "fsr1" || um == "spatial" ? UpscaleMode::Fsr1 : um == "fsr3" ? UpscaleMode::Fsr3 : um == "dlss" ? UpscaleMode::Dlss : um == "xess" ? UpscaleMode::Xess : um == "nis" ? UpscaleMode::Nis : um == "dlaa" ? UpscaleMode::Dlaa : UpscaleMode::Off;
    const std::string uq = lower(config_get_str("upscale", "quality", "quality"));
    s.upscale.quality = uq == "native" || uq == "nativeaa" || uq == "aa" ? UpscaleQuality::Native : uq == "balanced" ? UpscaleQuality::Balanced
                      : uq == "performance" ? UpscaleQuality::Performance : uq == "ultra_performance" || uq == "ultraperformance" ? UpscaleQuality::UltraPerformance
                      : uq == "custom" ? UpscaleQuality::Custom : UpscaleQuality::Quality;
    s.upscale.sharpness = std::clamp(config_get_double("upscale", "sharpness", 0.8), 0.0, 1.0);
    s.upscale.scene_scale = static_cast<int>(std::clamp<int64_t>(config_get_int("upscale", "scene_scale", 100), 25, 100));
    s.upscale.fsr_dll = config_get_str("upscale", "fsr_dll", "");
    s.upscale.dlss_dll = config_get_str("upscale", "dlss_dll", "");
    s.upscale.xess_dll = config_get_str("upscale", "xess_dll", "");
    s.upscale.frame_generation = config_get_bool("upscale", "frame_generation", false);

    const std::string lm = lower(config_get_str("latency", "mode", "off"));
    s.latency.mode = lm == "auto" ? LatencyMode::Auto : lm == "on" || lm == "1" || lm == "true" ? LatencyMode::On : lm == "boost" ? LatencyMode::Boost : LatencyMode::Off;
    s.latency.frames_ahead = static_cast<int>(std::clamp<int64_t>(config_get_int("latency", "frames_ahead", 1), -1, 3));
    s.latency.log_timings = config_get_bool("latency", "log_timings", false);

    // [picture]: a preset first, then any single key set next to it wins over the preset's value
    PictureSettings pic;
    picture_preset(lower(config_get_str("picture", "preset", "neutral")), &pic);
    pic.contrast = config_get_double("picture", "contrast", pic.contrast);
    pic.saturation = config_get_double("picture", "saturation", pic.saturation);
    pic.black = config_get_double("picture", "black", pic.black);
    pic.gamma = config_get_double("picture", "gamma", pic.gamma);
    s.picture = picture_clamped(pic);
    return s;
}

Settings settings() {
    std::lock_guard<std::mutex> lk(g_mu);
    if (!g_settings_set) {
        g_settings = settings_from_config();
        g_settings_set = true;
        g_upscale_mode.store(static_cast<int>(g_settings.upscale.mode));
        g_upscale_sharp.store(static_cast<float>(g_settings.upscale.sharpness));
        g_scene_scale.store(g_settings.upscale.scene_scale);
        g_upscale_quality.store(static_cast<int>(g_settings.upscale.quality));
        set_picture_live(g_settings.picture);
    }
    return g_settings;
}

void set_settings(const Settings& s) {
    std::lock_guard<std::mutex> lk(g_mu);
    g_settings = s;
    g_settings_set = true;
    g_upscale_mode.store(static_cast<int>(s.upscale.mode));
    g_upscale_sharp.store(static_cast<float>(s.upscale.sharpness));
    g_scene_scale.store(s.upscale.scene_scale);
    g_upscale_quality.store(static_cast<int>(s.upscale.quality));
    set_picture_live(s.picture);
}

PictureSettings picture_clamped(PictureSettings p) {
    p.contrast = std::clamp(p.contrast, 0.5, 1.5);
    p.saturation = std::clamp(p.saturation, 0.0, 2.0);
    p.black = std::clamp(p.black, -0.5, 0.25);
    p.gamma = std::clamp(p.gamma, 0.5, 2.0);
    return p;
}

void set_picture_live(const PictureSettings& in) {
    const PictureSettings p = picture_clamped(in);
    g_pic_contrast.store(static_cast<float>(p.contrast), std::memory_order_relaxed);
    g_pic_saturation.store(static_cast<float>(p.saturation), std::memory_order_relaxed);
    g_pic_black.store(static_cast<float>(p.black), std::memory_order_relaxed);
    g_pic_gamma.store(static_cast<float>(p.gamma), std::memory_order_relaxed);
    g_pic_active.store(!p.neutral(), std::memory_order_release);
}

PictureLive picture_live() {
    upscale_mode();      // reads the settings once
    PictureLive l;
    l.active = g_pic_active.load(std::memory_order_acquire);
    if (!l.active) return l;
    l.contrast = g_pic_contrast.load(std::memory_order_relaxed);
    l.saturation = g_pic_saturation.load(std::memory_order_relaxed);
    l.black = g_pic_black.load(std::memory_order_relaxed);
    l.gamma = g_pic_gamma.load(std::memory_order_relaxed);
    return l;
}

UpscaleMode upscale_mode() {
    int m = g_upscale_mode.load(std::memory_order_relaxed);
    if (m < 0) {
        settings();
        m = g_upscale_mode.load(std::memory_order_relaxed);
    }
    return static_cast<UpscaleMode>(m);
}

float upscale_sharpness() { return g_upscale_sharp.load(std::memory_order_relaxed); }

int upscale_scene_scale() {
    upscale_mode();      // reads the settings once
    if (upscale_mode() == UpscaleMode::Dlaa) return 100;
    if (upscale_temporal()) {
        const int pct = quality_percent(upscale_quality());
        if (pct > 0) return pct;
    }
    return g_scene_scale.load(std::memory_order_relaxed);
}

UpscaleQuality upscale_quality() {
    upscale_mode();
    return static_cast<UpscaleQuality>(g_upscale_quality.load(std::memory_order_relaxed));
}

bool upscale_temporal() {
    const UpscaleMode m = upscale_mode();
    return m == UpscaleMode::Fsr3 || m == UpscaleMode::Dlss || m == UpscaleMode::Dlaa;
}

int quality_percent(UpscaleQuality q) {
    switch (q) {
        case UpscaleQuality::Native: return 100;
        case UpscaleQuality::Quality: return 67;            // 1 / 1.5
        case UpscaleQuality::Balanced: return 59;           // 1 / 1.7
        case UpscaleQuality::Performance: return 50;        // 1 / 2
        case UpscaleQuality::UltraPerformance: return 33;   // 1 / 3
        case UpscaleQuality::Custom: return -1;
    }
    return -1;
}

HdrState hdr_state() {
    return live_snapshot<g_state, g_hdr_mu, g_seq>();
}

void hdr_set_state(const HdrState& s) {
    std::lock_guard lock(g_hdr_mu);
    g_state = s;
    g_seq.fetch_add(1, std::memory_order_release);
}

void hdr_refresh_levels() {
    HdrState hs = hdr_state();
    if (!hs.scene_hdr) return;
    const Settings es = settings();
    hdr_resolve_levels(es.hdr, hs.display_hdr, hs.display_peak_nits, hs.display_sdr_white_nits, &hs.paper_white_nits, &hs.peak_nits);
    if (es.hdr.mode == HdrMode::Native && es.hdr.paper_white_nits <= 0 && hs.game_standard_nits >= 80.0f) {
        // the game's SDR-graded range is what a Switch 2 shows at the TV's paper white; [hdr] paper_white_nits, when set, still wins
        hs.paper_white_nits = std::clamp(hs.game_standard_nits, 80.0f, 500.0f);
        hs.peak_nits = std::max(hs.peak_nits, hs.paper_white_nits);
    }
    hs.peak_ratio = hs.output == OutputKind::Sdr8 ? 1.0f : peak_ratio(hs.peak_nits, hs.paper_white_nits, static_cast<float>(es.hdr.highlight_boost));
    hdr_set_state(hs);
}

bool hdr_mode_native() { return settings().hdr.mode == HdrMode::Native; }

namespace {
std::mutex g_note_mu;
std::string g_native_logged;

const char* output_format_name(OutputKind k) {
    return k == OutputKind::Hdr10 ? "A2B10G10R10" : k == OutputKind::ScRgb ? "R16G16B16A16_SFLOAT" : "B8G8R8A8 (SDR)";
}
const char* output_space_name(OutputKind k) {
    return k == OutputKind::Hdr10 ? "HDR10_ST2084" : k == OutputKind::ScRgb ? "EXTENDED_SRGB_LINEAR" : "SRGB_NONLINEAR";
}

// After a declaration: levels, a metadata resend, and the one decision line (again only when what it says changes).
void after_note() {
    hdr_refresh_levels();
    if (!hdr_mode_native()) return;
    const HdrState hs = hdr_state();
    char line[512];
    std::snprintf(line, sizeof line,
                  "HDR native: game path on (vi layer luminance standard %.0f, extended %.0f nits; NVN window colour space %d, content max %.0f), "
                  "format %s, colour space %s, peak %.0f nits, paper white %.0f nits",
                  hs.game_standard_nits, hs.game_extended_nits, hs.game_color_space, hs.game_max_cll, output_format_name(hs.output),
                  output_space_name(hs.output), hs.peak_nits, hs.paper_white_nits);
    if (hs.game_standard_nits <= 0 || hs.game_extended_nits <= 0) return;   // both layer ranges arrive back to back: one line for the pair
    if (g_native_logged == line) return;
    g_native_logged = line;
    NXLOG_I("hdr", "%s", line);
}
}  // namespace

void hdr_note_layer_luminance(bool extended, unsigned min_nits, unsigned max_nits) {
    std::lock_guard<std::mutex> lk(g_note_mu);
    HdrState hs = hdr_state();
    float& slot = extended ? hs.game_extended_nits : hs.game_standard_nits;
    const float v = static_cast<float>(max_nits);
    (void)min_nits;
    if (slot == v) return;
    slot = v;
    hs.metadata_serial++;
    hdr_set_state(hs);
    after_note();
}

void hdr_note_window_hdr(int color_space, const float* display, const float* content) {
    std::lock_guard<std::mutex> lk(g_note_mu);
    HdrState hs = hdr_state();
    if (color_space >= 0) hs.game_color_space = color_space;
    if (display) hs.game_display_max_nits = display[8];
    if (content) {
        hs.game_max_cll = content[0];
        hs.game_max_fall = content[1];
    }
    hs.metadata_serial++;
    hdr_set_state(hs);
    NXLOG_I("hdr", "NVN window HDR from the game: colour space %d, display max %.0f nits, content max CLL %.0f / FALL %.0f nits", hs.game_color_space,
            hs.game_display_max_nits, hs.game_max_cll, hs.game_max_fall);
    after_note();
}

void hdr_resolve_levels(const HdrSettings& s, bool display_hdr, float display_peak_nits, float display_sdr_white_nits, float* paper, float* peak) {
    float pw = static_cast<float>(s.paper_white_nits);
    if (pw <= 0) pw = display_hdr && display_sdr_white_nits >= 80.0f ? std::clamp(display_sdr_white_nits, 80.0f, 500.0f) : 203.0f;
    float pk = static_cast<float>(s.peak_nits);
    if (pk <= 0) pk = display_peak_nits >= 200.0f ? std::min(display_peak_nits, 10000.0f) : 1000.0f;
    pk = std::max(pk, pw);
    if (paper) *paper = pw;
    if (peak) *peak = pk;
}

namespace {
std::once_flag g_pbr_init_once;

std::mutex g_world_ovr_mu;
std::atomic<uint64_t> g_world_ovr_seq{0};
WorldOverrideLive g_world_override_live;

std::mutex g_lookdev_mu;
std::atomic<uint64_t> g_lookdev_seq{0};
PbrLookDevLive g_pbr_lookdev_live;

std::mutex g_pbr_dbg_mu;
std::atomic<uint64_t> g_pbr_dbg_seq{0};
PbrDebugLive g_pbr_debug_live;

// Fast-path flags mirrored from the live structs; published under the struct's mutex so they always match it.
constexpr uint8_t kWorldFlagLod        = 1u << 0;
constexpr uint8_t kWorldFlagCsm        = 1u << 1;
constexpr uint8_t kWorldFlagCsmD32     = 1u << 2;
constexpr uint8_t kWorldFlagCloud      = 1u << 3;
constexpr uint8_t kWorldFlagShadowDist = 1u << 4;
constexpr uint8_t kWorldFlagAny        = 1u << 5;

std::atomic<bool> g_pbr_inited{false};
std::atomic<uint8_t> g_world_flags_fast{0};
std::atomic<bool> g_pbr_lighting_fast{false};
std::atomic<bool> g_pbr_sim_sun_fast{false};
std::atomic<bool> g_pbr_workbench_fast{false};

void publish_world_fast(const WorldOverrideLive& w) {
    uint8_t f = 0;
    if (w.lod_enable) f |= kWorldFlagLod;
    if (w.csm_enable) f |= kWorldFlagCsm;
    if (w.csm_d32_depth) f |= kWorldFlagCsmD32;
    if (w.cloud_shadow_override) f |= kWorldFlagCloud;
    if (w.shadow_dist_enable) f |= kWorldFlagShadowDist;
    if (f != 0 || w.shadow_soft_filter || w.shadow_pcss_enable || w.csm_true_sun_angle) f |= kWorldFlagAny;
    g_world_flags_fast.store(f, std::memory_order_relaxed);
}

void publish_lookdev_fast(const PbrLookDevLive& s) {
    g_pbr_lighting_fast.store(s.enabled, std::memory_order_relaxed);
}

void publish_debug_fast(const PbrDebugLive& s) {
    g_pbr_sim_sun_fast.store(s.sim_sun_arc, std::memory_order_relaxed);
}

std::mutex g_pbr_gen2_mat_mu;
std::atomic<uint64_t> g_pbr_gen2_mat_seq{0};
PbrGen2MaterialLive g_pbr_gen2_mat_live;

std::mutex g_pbr_gen2_light_mu;
std::atomic<uint64_t> g_pbr_gen2_light_seq{0};
PbrGen2LightingLive g_pbr_gen2_light_live;
std::atomic<float> g_pbr_vanilla_bloom_env{-1.0f};      // >= 0 when NXRT_VANILLA_BLOOM_SCALE forces an override
std::atomic<float> g_pbr_vanilla_bloom_m2{1.0f};        // effective M2 scale when M2 is enabled (1.0 when M2 is off)

std::mutex g_pbr_gen2_char_mu;
std::atomic<uint64_t> g_pbr_gen2_char_seq{0};
PbrGen2CharacterLive g_pbr_gen2_char_live;
std::mutex g_pbr_gen2_world_mu;
std::atomic<uint64_t> g_pbr_gen2_world_seq{0};
PbrGen2WorldLive g_pbr_gen2_world_live;

// Master-switch sync for the F1 > Graphics toggles (`[pbr] lighting`, `[pbr] world`). -1 = not applied yet, so the
// first frame always applies the value read from nxrt.ini. Edge-triggered: a value change from the panel is kept until
// the ini switch itself changes again.
int g_sync_lighting_last = -1;
int g_sync_world_last = -1;
bool g_sync_lighting_env_locked = false;
bool g_sync_world_env_locked = false;

void apply_world_master(WorldOverrideLive& w, bool on) {
    w.lod_enable = on;
    w.shadow_dist_enable = on;
    w.csm_enable = on;
    w.csm_d32_depth = on;
    w.shadow_soft_filter = on;
    w.shadow_pcss_enable = on;
    w.csm_true_sun_angle = on;
    w.cloud_shadow_override = on;
}

WorldTuning clamped_tuning(WorldTuning t) {
    t.grass = clamp_grass_scale(t.grass);
    t.shadow = clamp_shadow_dist(t.shadow);
    t.shadow_res = clamp_shadow_res(t.shadow_res);
    return t;
}

// One shadow distance drives both the cascade splits and the shadow cache range.
void apply_tuning(WorldOverrideLive& w, const WorldTuning& t) {
    w.grass_dist_scale = t.grass;
    w.csm_dist_scale = t.shadow;
    w.shadow_dist_scale = t.shadow;
    w.csm_res_scale = t.shadow_res;
}

void apply_gen2_recommended_defaults(PbrGen2MaterialLive& mat, PbrGen2LightingLive& lt,
                                     PbrGen2CharacterLive& ch, PbrGen2WorldLive& wd) {
    mat = PbrGen2MaterialLive{};
    mat.enabled = true;
    mat.highlight_rule = -1;
    // Rule 0: Metal (e.g. Port railings: flags=1, B=0, r0~0.435, m0~0.094)
    mat.rules[0].enabled = true;
    mat.rules[0].flags = 1;
    mat.rules[0].match_etc_b = true;
    mat.rules[0].etc_b = 0;
    mat.rules[0].r0_min = 0.20f;
    mat.rules[0].r0_max = 0.56f;
    mat.rules[0].m0_min = 0.04f;
    mat.rules[0].m0_max = 1.00f;
    mat.rules[0].roughness_scale = 0.65f;
    mat.rules[0].roughness_bias = -0.04f;
    mat.rules[0].metal_bias = 0.65f;
    mat.rules[0].spec_scale = 1.35f;
    // Rule 1: Wood (e.g. Torigoth bridge: flags=1, B=0, r0~0.702, m0~0.000)
    mat.rules[1].enabled = true;
    mat.rules[1].flags = 1;
    mat.rules[1].match_etc_b = true;
    mat.rules[1].etc_b = 0;
    mat.rules[1].r0_min = 0.58f;
    mat.rules[1].r0_max = 0.78f;
    mat.rules[1].m0_min = 0.00f;
    mat.rules[1].m0_max = 0.04f;
    mat.rules[1].roughness_scale = 1.00f;
    mat.rules[1].roughness_bias = -0.24f;
    mat.rules[1].metal_bias = 0.00f;
    mat.rules[1].spec_scale = 1.35f;
    // Rule 2: Stone (e.g. Torigoth walls: flags=1, B=0, r0~0.878, m0~0.000)
    mat.rules[2].enabled = true;
    mat.rules[2].flags = 1;
    mat.rules[2].match_etc_b = true;
    mat.rules[2].etc_b = 0;
    mat.rules[2].r0_min = 0.80f;
    mat.rules[2].r0_max = 1.00f;
    mat.rules[2].m0_min = 0.00f;
    mat.rules[2].m0_max = 0.04f;
    mat.rules[2].roughness_scale = 1.00f;
    mat.rules[2].roughness_bias = 0.05f;
    mat.rules[2].metal_bias = 0.00f;
    mat.rules[2].spec_scale = 0.60f;

    lt = PbrGen2LightingLive{};
    lt.enabled = true;
    lt.pt_diffuse_scale = 0.0f;
    lt.pt_spec_scale = 1.20f;
    lt.native_light_dedup_strength = 0.65f;
    lt.night_ambient_floor = 0.25f;
    lt.indoor_outdoor_blend = -1.0f;
    lt.soft_bloom_enable = true;
    lt.soft_bloom_strength = 0.30f;
    lt.soft_bloom_threshold = 0.75f;
    lt.soft_bloom_radius = 0.65f;
    lt.vanilla_bloom_scale = 0.15f;

    ch = PbrGen2CharacterLive{};
    ch.enabled = true;

    wd = PbrGen2WorldLive{};
    wd.enabled = true;
}

void init_pbr_live_once() {
    const char* pbr_env = std::getenv("NXRT_PBR_FORCE_ENABLE");
    const bool force_on = config_get_bool("pbr", "force_enable", false);
    g_pbr_workbench_fast.store(config_get_bool("pbr", "workbench", false), std::memory_order_relaxed);
    const char* gen2_env = std::getenv("NXRT_PBR_GEN2");
    bool want_gen2 = config_get_bool("pbr", "gen2", false);
    if (gen2_env && gen2_env[0]) {
        const std::string v = lower(gen2_env);
        want_gen2 = !(v == "0" || v == "false" || v == "off");
    }
    const char* csm_env = std::getenv("NXRT_CSM_FORCE_ENABLE");
    const bool force_csm = csm_env && csm_env[0] && csm_env[0] != '0';
    const char* csm_res_env = std::getenv("NXRT_CSM_FORCE_RES");
    const float force_csm_res = csm_res_env ? clamp_shadow_res(static_cast<float>(std::atof(csm_res_env))) : 0.0f;
    const char* relink_env = std::getenv("NXRT_PBR_FORCE_RELINK");
    const bool force_relink = relink_env && relink_env[0] && relink_env[0] != '0';
    // Headless capture overrides (`NXRT_PBR_FLAGS_HIST`, `NXRT_PBR_DEBUG_VIEW`, `NXRT_PBR_EYE`, ...)
    // for observation without the End page.
    const char* hist_env = std::getenv("NXRT_PBR_FLAGS_HIST");
    const bool force_hist = hist_env && hist_env[0] && hist_env[0] != '0';
    const char* view_env = std::getenv("NXRT_PBR_DEBUG_VIEW");
    const char* eye_env = std::getenv("NXRT_PBR_EYE");
    const char* eye_str_env = std::getenv("NXRT_PBR_EYE_STR");

    {
        std::lock_guard<std::mutex> lk(g_world_ovr_mu);
        WorldTuning t;
        t.grass = static_cast<float>(config_get_double("pbr", "grass_distance", t.grass));
        t.shadow = static_cast<float>(config_get_double("pbr", "shadow_distance", t.shadow));
        t.shadow_res = static_cast<float>(config_get_double("pbr", "shadow_quality", t.shadow_res));
        apply_tuning(g_world_override_live, clamped_tuning(t));
        if (force_csm) g_world_override_live.csm_enable = true;
        if (force_csm_res >= 1.0f) g_world_override_live.csm_res_scale = force_csm_res;
    }
    {
        std::lock_guard<std::mutex> lk(g_lookdev_mu);
        if (pbr_env && pbr_env[0]) {
            const std::string v = lower(pbr_env);
            g_pbr_lookdev_live.enabled = !(v == "0" || v == "false" || v == "off");
        } else if (force_on) {
            g_pbr_lookdev_live.enabled = true;
        }
        if (force_relink) g_pbr_lookdev_live.relink_mode = true;
        if (eye_env && eye_env[0]) {
            const std::string v = lower(eye_env);
            g_pbr_lookdev_live.eye_enable = !(v == "0" || v == "false" || v == "off");
        }
        if (eye_str_env && eye_str_env[0]) {
            g_pbr_lookdev_live.eye_strength = std::clamp(static_cast<float>(std::atof(eye_str_env)), 0.0f, 1.5f);
        }
    }
    if (const char* vbs_env = std::getenv("NXRT_VANILLA_BLOOM_SCALE"); vbs_env && vbs_env[0]) {
        const float v = static_cast<float>(std::atof(vbs_env));
        if (std::isfinite(v)) g_pbr_vanilla_bloom_env.store(std::clamp(v, 0.0f, 1.0f), std::memory_order_relaxed);
    }
    {
        std::lock_guard<std::mutex> lk(g_pbr_dbg_mu);
        if (force_hist) g_pbr_debug_live.flags_hist = true;
        if (view_env && view_env[0]) {
            g_pbr_debug_live.debug_view = std::clamp(static_cast<int>(std::atoi(view_env)), 0, 21);
        }
    }
    if (want_gen2) {
        PbrGen2MaterialLive mat;
        PbrGen2LightingLive lt;
        PbrGen2CharacterLive ch;
        PbrGen2WorldLive wd;
        apply_gen2_recommended_defaults(mat, lt, ch, wd);
        {
            std::lock_guard<std::mutex> lk(g_pbr_gen2_mat_mu);
            mat.version = g_pbr_gen2_mat_live.version + 1u;
            g_pbr_gen2_mat_live = mat;
            g_pbr_gen2_mat_seq.fetch_add(1, std::memory_order_release);
        }
        {
            std::lock_guard<std::mutex> lk(g_pbr_gen2_light_mu);
            g_pbr_gen2_light_live = lt;
            g_pbr_vanilla_bloom_m2.store(lt.enabled ? std::clamp(lt.vanilla_bloom_scale, 0.0f, 1.0f) : 1.0f, std::memory_order_relaxed);
            g_pbr_gen2_light_seq.fetch_add(1, std::memory_order_release);
        }
        {
            std::lock_guard<std::mutex> lk(g_pbr_gen2_char_mu);
            g_pbr_gen2_char_live = ch;
            g_pbr_gen2_char_seq.fetch_add(1, std::memory_order_release);
        }
        {
            std::lock_guard<std::mutex> lk(g_pbr_gen2_world_mu);
            g_pbr_gen2_world_live = wd;
            g_pbr_gen2_world_seq.fetch_add(1, std::memory_order_release);
        }
    }
    // A headless run sets these through the environment; then the F1 switches must not fight them.
    g_sync_lighting_env_locked = (pbr_env && pbr_env[0]) || force_on;
    g_sync_world_env_locked = (csm_env && csm_env[0]) || force_csm;
    publish_world_fast(g_world_override_live);
    publish_lookdev_fast(g_pbr_lookdev_live);
    publish_debug_fast(g_pbr_debug_live);
    g_pbr_inited.store(true, std::memory_order_release);
}

inline void ensure_pbr_init() {
    if (!g_pbr_inited.load(std::memory_order_acquire)) {
        std::call_once(g_pbr_init_once, init_pbr_live_once);
    }
}
}  // namespace

WorldOverrideLive world_override_live() {
    ensure_pbr_init();
    return live_snapshot<g_world_override_live, g_world_ovr_mu, g_world_ovr_seq>();
}

void set_world_override_live(const WorldOverrideLive& s, const WorldOverrideLive* before) {
    ensure_pbr_init();
    std::lock_guard lock(g_world_ovr_mu);
    auto next = s;
    if (before) {
        if (s.lod_enable == before->lod_enable) next.lod_enable = g_world_override_live.lod_enable;
        if (s.shadow_dist_enable == before->shadow_dist_enable) next.shadow_dist_enable = g_world_override_live.shadow_dist_enable;
        if (s.csm_enable == before->csm_enable) next.csm_enable = g_world_override_live.csm_enable;
        if (s.csm_d32_depth == before->csm_d32_depth) next.csm_d32_depth = g_world_override_live.csm_d32_depth;
        if (s.shadow_soft_filter == before->shadow_soft_filter) next.shadow_soft_filter = g_world_override_live.shadow_soft_filter;
        if (s.shadow_pcss_enable == before->shadow_pcss_enable) next.shadow_pcss_enable = g_world_override_live.shadow_pcss_enable;
        if (s.csm_true_sun_angle == before->csm_true_sun_angle) next.csm_true_sun_angle = g_world_override_live.csm_true_sun_angle;
        if (s.cloud_shadow_override == before->cloud_shadow_override) next.cloud_shadow_override = g_world_override_live.cloud_shadow_override;
    }
    g_world_override_live = next;
    publish_world_fast(next);
    g_world_ovr_seq.fetch_add(1, std::memory_order_release);
}

WorldTuning world_tuning() {
    const WorldOverrideLive w = world_override_live();
    WorldTuning t;
    t.grass = w.grass_dist_scale;
    t.shadow = w.csm_dist_scale;
    t.shadow_res = w.csm_res_scale;
    return t;
}

bool set_world_tuning(const WorldTuning& in, std::string* err) {
    ensure_pbr_init();
    const WorldTuning t = clamped_tuning(in);
    {
        std::lock_guard lock(g_world_ovr_mu);
        apply_tuning(g_world_override_live, t);
        publish_world_fast(g_world_override_live);
        g_world_ovr_seq.fetch_add(1, std::memory_order_release);
    }
    auto fmt = [](float v) {
        char buf[16];
        std::snprintf(buf, sizeof buf, "%.2f", v);
        return std::string(buf);
    };
    return config_write_keys("pbr", {{"grass_distance", fmt(t.grass)},
                                     {"shadow_distance", fmt(t.shadow)},
                                     {"shadow_quality", fmt(t.shadow_res)}}, err);
}

namespace {
bool world_flag(uint8_t flag) {
    ensure_pbr_init();
    return (g_world_flags_fast.load(std::memory_order_relaxed) & flag) != 0;
}
}  // namespace

bool world_lod_enabled() { return world_flag(kWorldFlagLod); }
bool world_csm_enabled() { return world_flag(kWorldFlagCsm); }
bool world_csm_d32_enabled() { return world_flag(kWorldFlagCsmD32); }
bool world_cloud_enabled() { return world_flag(kWorldFlagCloud); }
bool world_any_override_enabled() { return world_flag(kWorldFlagAny); }

bool pbr_lighting_enabled() {
    ensure_pbr_init();
    return g_pbr_lighting_fast.load(std::memory_order_relaxed);
}

bool pbr_sim_sun_enabled() {
    ensure_pbr_init();
    return g_pbr_sim_sun_fast.load(std::memory_order_relaxed);
}

bool pbr_workbench_enabled() {
    ensure_pbr_init();
    return g_pbr_workbench_fast.load(std::memory_order_relaxed);
}

PbrLookDevLive pbr_lookdev_live() {
    ensure_pbr_init();
    return live_snapshot<g_pbr_lookdev_live, g_lookdev_mu, g_lookdev_seq>();
}

void set_pbr_lookdev_live(const PbrLookDevLive& s, const PbrLookDevLive* before) {
    ensure_pbr_init();
    std::lock_guard lock(g_lookdev_mu);
    auto next = s;
    if (before) {
        if (s.enabled == before->enabled) next.enabled = g_pbr_lookdev_live.enabled;
    }
    g_pbr_lookdev_live = next;
    publish_lookdev_fast(next);
    g_lookdev_seq.fetch_add(1, std::memory_order_release);
}

PbrDebugLive pbr_debug_live() {
    ensure_pbr_init();
    return live_snapshot<g_pbr_debug_live, g_pbr_dbg_mu, g_pbr_dbg_seq>();
}

void set_pbr_debug_live(const PbrDebugLive& s) {
    ensure_pbr_init();
    std::lock_guard lock(g_pbr_dbg_mu);
    g_pbr_debug_live = s;
    publish_debug_fast(s);
    g_pbr_dbg_seq.fetch_add(1, std::memory_order_release);
}

PbrGen2MaterialLive pbr_gen2_material_live() {
    std::call_once(g_pbr_init_once, init_pbr_live_once);
    return live_snapshot<g_pbr_gen2_mat_live, g_pbr_gen2_mat_mu, g_pbr_gen2_mat_seq>();
}

void set_pbr_gen2_material_live(const PbrGen2MaterialLive& s) {
    std::call_once(g_pbr_init_once, init_pbr_live_once);
    std::lock_guard lock(g_pbr_gen2_mat_mu);
    PbrGen2MaterialLive next = s;
    next.version = g_pbr_gen2_mat_live.version + 1u;
    g_pbr_gen2_mat_live = next;
    g_pbr_gen2_mat_seq.fetch_add(1, std::memory_order_release);
}

PbrGen2LightingLive pbr_gen2_lighting_live() {
    std::call_once(g_pbr_init_once, init_pbr_live_once);
    return live_snapshot<g_pbr_gen2_light_live, g_pbr_gen2_light_mu, g_pbr_gen2_light_seq>();
}

void set_pbr_gen2_lighting_live(const PbrGen2LightingLive& s) {
    std::call_once(g_pbr_init_once, init_pbr_live_once);
    std::lock_guard lock(g_pbr_gen2_light_mu);
    g_pbr_gen2_light_live = s;
    const float sc = (s.enabled && std::isfinite(s.vanilla_bloom_scale)) ? std::clamp(s.vanilla_bloom_scale, 0.0f, 1.0f) : 1.0f;
    g_pbr_vanilla_bloom_m2.store(sc, std::memory_order_relaxed);
    g_pbr_gen2_light_seq.fetch_add(1, std::memory_order_release);
}

float pbr_vanilla_bloom_scale() {
    ensure_pbr_init();
    const float env_v = g_pbr_vanilla_bloom_env.load(std::memory_order_relaxed);
    if (env_v >= 0.0f) return env_v;
    if (!g_pbr_lighting_fast.load(std::memory_order_relaxed)) return 1.0f;
    return g_pbr_vanilla_bloom_m2.load(std::memory_order_relaxed);
}

PbrGen2CharacterLive pbr_gen2_character_live() {
    std::call_once(g_pbr_init_once, init_pbr_live_once);
    return live_snapshot<g_pbr_gen2_char_live, g_pbr_gen2_char_mu, g_pbr_gen2_char_seq>();
}

void set_pbr_gen2_character_live(const PbrGen2CharacterLive& s) {
    std::call_once(g_pbr_init_once, init_pbr_live_once);
    std::lock_guard lock(g_pbr_gen2_char_mu);
    g_pbr_gen2_char_live = s;
    g_pbr_gen2_char_seq.fetch_add(1, std::memory_order_release);
}

PbrGen2WorldLive pbr_gen2_world_live() {
    std::call_once(g_pbr_init_once, init_pbr_live_once);
    return live_snapshot<g_pbr_gen2_world_live, g_pbr_gen2_world_mu, g_pbr_gen2_world_seq>();
}

void set_pbr_gen2_world_live(const PbrGen2WorldLive& s) {
    std::call_once(g_pbr_init_once, init_pbr_live_once);
    std::lock_guard lock(g_pbr_gen2_world_mu);
    g_pbr_gen2_world_live = s;
    g_pbr_gen2_world_seq.fetch_add(1, std::memory_order_release);
}

void pbr_sync_toggles() {
    static std::mutex sync_mu;   // called from more than one thread
    std::lock_guard sync(sync_mu);
    ensure_pbr_init();
    if (!g_sync_lighting_env_locked) {
        const bool want = config_get_bool("pbr", "lighting", false);
        const int v = want ? 1 : 0;
        if (v != g_sync_lighting_last) {
            g_sync_lighting_last = v;
            std::lock_guard lock(g_lookdev_mu);
            g_pbr_lookdev_live.enabled = want;
            publish_lookdev_fast(g_pbr_lookdev_live);
            g_lookdev_seq.fetch_add(1, std::memory_order_release);
        }
    }
    if (!g_sync_world_env_locked) {
        const bool want = config_get_bool("pbr", "world", false);
        const int v = want ? 1 : 0;
        if (v != g_sync_world_last) {
            g_sync_world_last = v;
            std::lock_guard lock(g_world_ovr_mu);
            apply_world_master(g_world_override_live, want);
            publish_world_fast(g_world_override_live);
            g_world_ovr_seq.fetch_add(1, std::memory_order_release);
        }
    }
}

namespace {
std::mutex g_world_env_dbg_mu;
WorldEnvDebugSnapshot g_world_env_dbg_snap{};
constexpr size_t kWorldEnvCmdCap = 16;
WorldEnvDebugCmd g_world_env_cmd_ring[kWorldEnvCmdCap] = {};
size_t g_world_env_cmd_head = 0;
size_t g_world_env_cmd_tail = 0;
size_t g_world_env_cmd_count = 0;
}  // namespace

void world_env_debug_push_cmd(const WorldEnvDebugCmd& cmd) {
    if (cmd.kind == WorldEnvCmdKind::None) return;
    std::lock_guard lock(g_world_env_dbg_mu);
    if (g_world_env_cmd_count >= kWorldEnvCmdCap) {
        g_world_env_cmd_head = (g_world_env_cmd_head + 1) % kWorldEnvCmdCap;
        --g_world_env_cmd_count;
    }
    g_world_env_cmd_ring[g_world_env_cmd_tail] = cmd;
    g_world_env_cmd_tail = (g_world_env_cmd_tail + 1) % kWorldEnvCmdCap;
    ++g_world_env_cmd_count;
}

bool world_env_debug_pop_cmd(WorldEnvDebugCmd* out) {
    if (!out) return false;
    std::lock_guard lock(g_world_env_dbg_mu);
    if (g_world_env_cmd_count == 0) return false;
    *out = g_world_env_cmd_ring[g_world_env_cmd_head];
    g_world_env_cmd_head = (g_world_env_cmd_head + 1) % kWorldEnvCmdCap;
    --g_world_env_cmd_count;
    return true;
}

void world_env_debug_set_snapshot(const WorldEnvDebugSnapshot& snap) {
    std::lock_guard lock(g_world_env_dbg_mu);
    g_world_env_dbg_snap = snap;
}

WorldEnvDebugSnapshot world_env_debug_snapshot() {
    std::lock_guard lock(g_world_env_dbg_mu);
    return g_world_env_dbg_snap;
}

namespace {
std::mutex g_dpick_mu;
std::atomic<bool> g_dpick_has_req{false};
uint32_t g_dpick_next_id = 1;
uint32_t g_dpick_req_id = 0;
float g_dpick_req_qx = 0.0f;
float g_dpick_req_qy = 0.0f;
PbrDeepPickResult g_dpick_res{};
}  // namespace

uint32_t pbr_deep_pick_request(float qx, float qy) {
    std::lock_guard lock(g_dpick_mu);
    const uint32_t id = g_dpick_next_id++;
    g_dpick_req_id = id;
    g_dpick_req_qx = std::clamp(qx, 0.0f, 0.99999f);
    g_dpick_req_qy = std::clamp(qy, 0.0f, 0.99999f);
    g_dpick_res.pending = true;
    g_dpick_res.request_id = id;
    g_dpick_res.qx = g_dpick_req_qx;
    g_dpick_res.qy = g_dpick_req_qy;
    std::snprintf(g_dpick_res.status, sizeof g_dpick_res.status, "queued");
    g_dpick_has_req.store(true, std::memory_order_release);
    return id;
}

void pbr_deep_pick_clear() {
    std::lock_guard lock(g_dpick_mu);
    g_dpick_has_req.store(false, std::memory_order_release);
    g_dpick_res = {};
}

PbrDeepPickResult pbr_deep_pick_result() {
    std::lock_guard lock(g_dpick_mu);
    return g_dpick_res;
}

bool pbr_deep_pick_consume(uint32_t* req_id, float* qx, float* qy) {
    if (!g_dpick_has_req.load(std::memory_order_acquire)) return false;
    std::lock_guard lock(g_dpick_mu);
    if (!g_dpick_has_req.load(std::memory_order_relaxed)) return false;
    g_dpick_has_req.store(false, std::memory_order_release);
    if (req_id) *req_id = g_dpick_req_id;
    if (qx) *qx = g_dpick_req_qx;
    if (qy) *qy = g_dpick_req_qy;
    return true;
}

void pbr_deep_pick_publish(const PbrDeepPickResult& res) {
    std::lock_guard lock(g_dpick_mu);
    if (g_dpick_res.request_id != 0 && res.request_id != g_dpick_res.request_id) return;
    g_dpick_res = res;
    g_dpick_res.pending = false;
}

namespace {
std::mutex g_tex_exp_mu;
std::atomic<bool> g_tex_exp_has_req{false};
std::deque<std::pair<uint32_t, uint64_t>> g_tex_exp_queue;
TexExportStatus g_tex_exp_status{};

std::mutex g_tex_ovr_mu;
std::atomic<bool> g_tex_ovr_en{false};
std::atomic<uint32_t> g_tex_ovr_reload_seq{0};
TexOverrideStats g_tex_ovr_stats{};
std::once_flag g_tex_ovr_init_once;

void init_tex_override_once() {
    const bool en = config_get_bool("pbr", "tex_override", false);
    g_tex_ovr_en.store(en, std::memory_order_release);
    g_tex_ovr_reload_seq.store(en ? 1u : 0u, std::memory_order_release);
}

void ensure_tex_override_init() {
    std::call_once(g_tex_ovr_init_once, init_tex_override_once);
}

std::mutex g_sscan_mu;
std::atomic<bool> g_sscan_req{false};
SceneScanResult g_sscan_res{};
std::mutex g_tex_hl_mu;
std::atomic<uint32_t> g_tex_hl_seq{0};
TexHighlightState g_tex_hl_state{};
std::atomic<uint64_t> g_tex_hl_hash{0};
}  // namespace

void pbr_request_tex_export(uint32_t tex_id, uint64_t content_hash) {
    std::lock_guard lock(g_tex_exp_mu);
    bool dup = false;
    for (const auto& kv : g_tex_exp_queue) {
        if (kv.first == tex_id) { dup = true; break; }
    }
    if (!dup && g_tex_exp_queue.size() < 64) {
        g_tex_exp_queue.emplace_back(tex_id, content_hash);
    }
    if (!g_tex_exp_status.pending) {
        g_tex_exp_status = {};
        g_tex_exp_status.pending = true;
        g_tex_exp_status.tex_id = tex_id;
        g_tex_exp_status.content_hash = content_hash;
        std::snprintf(g_tex_exp_status.message, sizeof g_tex_exp_status.message, "export queued...");
    }
    g_tex_exp_status.queued_remaining = static_cast<uint32_t>(g_tex_exp_queue.size());
    g_tex_exp_has_req.store(!g_tex_exp_queue.empty(), std::memory_order_release);
}

bool pbr_take_tex_export_request(uint32_t* tex_id, uint64_t* content_hash) {
    if (!g_tex_exp_has_req.load(std::memory_order_acquire)) return false;
    std::lock_guard lock(g_tex_exp_mu);
    if (g_tex_exp_queue.empty()) {
        g_tex_exp_has_req.store(false, std::memory_order_release);
        return false;
    }
    const auto item = g_tex_exp_queue.front();
    g_tex_exp_queue.pop_front();
    g_tex_exp_has_req.store(!g_tex_exp_queue.empty(), std::memory_order_release);
    g_tex_exp_status.queued_remaining = static_cast<uint32_t>(g_tex_exp_queue.size());
    if (tex_id) *tex_id = item.first;
    if (content_hash) *content_hash = item.second;
    return true;
}

void pbr_publish_tex_export_status(const TexExportStatus& st) {
    std::lock_guard lock(g_tex_exp_mu);
    g_tex_exp_status = st;
    g_tex_exp_status.queued_remaining = static_cast<uint32_t>(g_tex_exp_queue.size());
    if (!g_tex_exp_queue.empty()) {
        g_tex_exp_status.pending = true;
    }
}

TexExportStatus pbr_tex_export_status() {
    std::lock_guard lock(g_tex_exp_mu);
    return g_tex_exp_status;
}

void pbr_tex_override_set_enabled(bool en) {
    ensure_tex_override_init();
    const bool was = g_tex_ovr_en.exchange(en, std::memory_order_acq_rel);
    const char* value = en ? "true" : "false";
    config_set("pbr", "tex_override", value);
    std::string err;
    config_write("pbr", "tex_override", value, &err);
    if (en && !was) g_tex_ovr_reload_seq.fetch_add(1, std::memory_order_release);
}

bool pbr_tex_override_enabled() {
    ensure_tex_override_init();
    return g_tex_ovr_en.load(std::memory_order_acquire);
}

void pbr_tex_override_request_reload() {
    ensure_tex_override_init();
    g_tex_ovr_reload_seq.fetch_add(1, std::memory_order_release);
}

uint32_t pbr_tex_override_reload_seq() {
    ensure_tex_override_init();
    return g_tex_ovr_reload_seq.load(std::memory_order_acquire);
}

void pbr_publish_tex_override_stats(const TexOverrideStats& st) {
    std::lock_guard lock(g_tex_ovr_mu);
    g_tex_ovr_stats = st;
}

TexOverrideStats pbr_tex_override_stats() {
    ensure_tex_override_init();
    std::lock_guard lock(g_tex_ovr_mu);
    TexOverrideStats st = g_tex_ovr_stats;
    st.enabled = g_tex_ovr_en.load(std::memory_order_acquire);
    return st;
}

void pbr_scene_scan_request() {
    std::lock_guard lock(g_sscan_mu);
    g_sscan_res.pending = true;
    std::snprintf(g_sscan_res.status, sizeof g_sscan_res.status, "scanning next frame...");
    g_sscan_req.store(true, std::memory_order_release);
}

bool pbr_scene_scan_consume() {
    return g_sscan_req.exchange(false, std::memory_order_acq_rel);
}

void pbr_scene_scan_publish(const SceneScanResult& res) {
    std::lock_guard lock(g_sscan_mu);
    g_sscan_res = res;
}

SceneScanResult pbr_scene_scan_result() {
    std::lock_guard lock(g_sscan_mu);
    return g_sscan_res;
}

void pbr_tex_highlight_set(uint64_t content_hash) {
    std::lock_guard lock(g_tex_hl_mu);
    g_tex_hl_state = {};
    if (content_hash != 0) {
        g_tex_hl_state.active = true;
        g_tex_hl_state.count = 1;
        g_tex_hl_state.hashes[0] = content_hash;
    }
    g_tex_hl_hash.store(content_hash, std::memory_order_release);
    g_tex_hl_seq.fetch_add(1, std::memory_order_release);
}

void pbr_tex_highlight_set_group(const char* fs_hash, const uint64_t* hashes, uint32_t count) {
    std::lock_guard lock(g_tex_hl_mu);
    g_tex_hl_state = {};
    const uint32_t n = std::min<uint32_t>(count, PbrDeepPickDraw::kMaxTex);
    uint32_t out_n = 0;
    for (uint32_t i = 0; i < n; ++i) {
        if (hashes && hashes[i] != 0) {
            bool dup = false;
            for (uint32_t j = 0; j < out_n; ++j) {
                if (g_tex_hl_state.hashes[j] == hashes[i]) { dup = true; break; }
            }
            if (!dup) g_tex_hl_state.hashes[out_n++] = hashes[i];
        }
    }
    if (out_n > 0) {
        g_tex_hl_state.active = true;
        g_tex_hl_state.count = out_n;
        if (fs_hash && fs_hash[0]) {
            std::snprintf(g_tex_hl_state.fs_hash, sizeof g_tex_hl_state.fs_hash, "%s", fs_hash);
        }
    }
    g_tex_hl_hash.store(0ull, std::memory_order_release);
    g_tex_hl_seq.fetch_add(1, std::memory_order_release);
}

void pbr_tex_highlight_clear() {
    std::lock_guard lock(g_tex_hl_mu);
    g_tex_hl_state = {};
    g_tex_hl_hash.store(0ull, std::memory_order_release);
    g_tex_hl_seq.fetch_add(1, std::memory_order_release);
}

uint32_t pbr_tex_highlight_seq() {
    return g_tex_hl_seq.load(std::memory_order_acquire);
}

TexHighlightState pbr_tex_highlight_state() {
    std::lock_guard lock(g_tex_hl_mu);
    return g_tex_hl_state;
}

uint64_t pbr_tex_highlight_hash() {
    return g_tex_hl_hash.load(std::memory_order_acquire);
}

}  // namespace nxrt::extras
