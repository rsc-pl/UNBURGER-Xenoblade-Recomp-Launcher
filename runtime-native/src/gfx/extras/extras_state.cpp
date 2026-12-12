// SPDX-License-Identifier: GPL-3.0-or-later
// Settings and runtime state of the display extras (include/nxrt/extras.h).
#include "nxrt/extras.h"

#include <algorithm>
#include <atomic>
#include <cctype>
#include <cstdio>
#include <mutex>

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

// The state is a handful of floats read by the render thread, the guest threads (hooks) and the UI. A seqlock keeps readers lock-free
// and consistent without a mutex on the hot path.
std::atomic<uint32_t> g_seq{0};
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
    for (;;) {
        const uint32_t a = g_seq.load(std::memory_order_acquire);
        if (a & 1u) continue;
        const HdrState copy = g_state;
        std::atomic_thread_fence(std::memory_order_acquire);
        if (g_seq.load(std::memory_order_relaxed) == a) return copy;
    }
}

void hdr_set_state(const HdrState& s) {
    std::lock_guard<std::mutex> lk(g_mu);   // one writer at a time
    const uint32_t a = g_seq.load(std::memory_order_relaxed);
    g_seq.store(a + 1, std::memory_order_relaxed);
    std::atomic_thread_fence(std::memory_order_release);
    g_state = s;
    g_seq.store(a + 2, std::memory_order_release);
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
std::atomic<uint32_t> g_world_ovr_seq{0};
WorldOverrideLive g_world_override_live;

std::mutex g_lookdev_mu;
std::atomic<uint32_t> g_lookdev_seq{0};
PbrLookDevLive g_pbr_lookdev_live;

std::mutex g_pbr_dbg_mu;
std::atomic<uint32_t> g_pbr_dbg_seq{0};
PbrDebugLive g_pbr_debug_live;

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
    w.csm_true_sun_angle = on;
    w.cloud_shadow_override = on;
}

template <typename T>
T seqlock_read(const std::atomic<uint32_t>& seq, const T& src) {
    for (;;) {
        const uint32_t a = seq.load(std::memory_order_acquire);
        if (a & 1u) continue;
        T copy = src;
        std::atomic_thread_fence(std::memory_order_acquire);
        if (seq.load(std::memory_order_relaxed) == a) return copy;
    }
}

template <typename T>
void seqlock_write(std::mutex& mu, std::atomic<uint32_t>& seq, T& dst, const T& val) {
    std::lock_guard<std::mutex> lk(mu);
    const uint32_t a = seq.load(std::memory_order_relaxed);
    seq.store(a + 1, std::memory_order_relaxed);
    std::atomic_thread_fence(std::memory_order_release);
    dst = val;
    seq.store(a + 2, std::memory_order_release);
}

void init_pbr_live_once() {
    const char* pbr_env = std::getenv("NXRT_PBR_FORCE_ENABLE");
    const bool force_on = config_get_bool("pbr", "force_enable", false);
    const char* csm_env = std::getenv("NXRT_CSM_FORCE_ENABLE");
    const bool force_csm = csm_env && csm_env[0] && csm_env[0] != '0';
    const char* csm_res_env = std::getenv("NXRT_CSM_FORCE_RES");
    const float force_csm_res = csm_res_env ? std::clamp(static_cast<float>(std::atof(csm_res_env)), 1.0f, 4.0f) : 0.0f;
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
    {
        std::lock_guard<std::mutex> lk(g_pbr_dbg_mu);
        if (force_hist) g_pbr_debug_live.flags_hist = true;
        if (view_env && view_env[0]) {
            g_pbr_debug_live.debug_view = std::clamp(static_cast<int>(std::atoi(view_env)), 0, 21);
        }
    }
    // A headless run sets these through the environment; then the F1 switches must not fight them.
    g_sync_lighting_env_locked = (pbr_env && pbr_env[0]) || force_on;
    g_sync_world_env_locked = (csm_env && csm_env[0]) || force_csm;
}
}  // namespace

WorldOverrideLive world_override_live() {
    std::call_once(g_pbr_init_once, init_pbr_live_once);
    return seqlock_read(g_world_ovr_seq, g_world_override_live);
}

void set_world_override_live(const WorldOverrideLive& s) {
    std::call_once(g_pbr_init_once, init_pbr_live_once);
    seqlock_write(g_world_ovr_mu, g_world_ovr_seq, g_world_override_live, s);
}

PbrLookDevLive pbr_lookdev_live() {
    std::call_once(g_pbr_init_once, init_pbr_live_once);
    return seqlock_read(g_lookdev_seq, g_pbr_lookdev_live);
}

void set_pbr_lookdev_live(const PbrLookDevLive& s) {
    std::call_once(g_pbr_init_once, init_pbr_live_once);
    seqlock_write(g_lookdev_mu, g_lookdev_seq, g_pbr_lookdev_live, s);
}

PbrDebugLive pbr_debug_live() {
    std::call_once(g_pbr_init_once, init_pbr_live_once);
    return seqlock_read(g_pbr_dbg_seq, g_pbr_debug_live);
}

void set_pbr_debug_live(const PbrDebugLive& s) {
    std::call_once(g_pbr_init_once, init_pbr_live_once);
    seqlock_write(g_pbr_dbg_mu, g_pbr_dbg_seq, g_pbr_debug_live, s);
}

void pbr_sync_toggles() {
    std::call_once(g_pbr_init_once, init_pbr_live_once);
    if (!g_sync_lighting_env_locked) {
        const bool want = config_get_bool("pbr", "lighting", false);
        const int v = want ? 1 : 0;
        if (v != g_sync_lighting_last) {
            g_sync_lighting_last = v;
            PbrLookDevLive s = seqlock_read(g_lookdev_seq, g_pbr_lookdev_live);
            s.enabled = want;
            seqlock_write(g_lookdev_mu, g_lookdev_seq, g_pbr_lookdev_live, s);
        }
    }
    if (!g_sync_world_env_locked) {
        const bool want = config_get_bool("pbr", "world", false);
        const int v = want ? 1 : 0;
        if (v != g_sync_world_last) {
            g_sync_world_last = v;
            WorldOverrideLive w = seqlock_read(g_world_ovr_seq, g_world_override_live);
            apply_world_master(w, want);
            seqlock_write(g_world_ovr_mu, g_world_ovr_seq, g_world_override_live, w);
        }
    }
}

}  // namespace nxrt::extras
