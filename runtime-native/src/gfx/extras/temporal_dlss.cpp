// SPDX-License-Identifier: GPL-3.0-or-later
// NVIDIA DLSS Super Resolution / DLAA (temporal.h), with one implementation per host platform.
//
// Windows: Streamline (MIT headers in third_party/nvidia_streamline) is loaded at run time from
// sl.interposer.dll; its plugins (sl.common.dll, sl.dlss.dll) and nvngx_dlss.dll (NVIDIA RTX SDK
// licence, not bundled: the launcher downloads it) sit next to it in upscalers\streamline\. Nothing
// is linked. Streamline has to see vkCreateInstance / vkCreateDevice / the swapchain calls, so with
// DLSS or DLAA selected at start-up the Vulkan loader functions come from its vkGetInstanceProcAddr
// (streamline_preinit, called by vk_device.cpp before volk is initialised).
//
// Native Linux: the NGX Vulkan SDK is linked statically (libnvsdk_ngx.a, headers from the SDK the
// launcher installs; NXRT_HAVE_NGX_LINUX), and the driver-side runtime library
// libnvidia-ngx-dlss.so* is loaded from [dlss] ngx_dir, upscalers/ngx/, the build-time runtime
// directory, or the executable's ngx folder. Streamline and its DLLs are not used. A build without
// the SDK compiles per-title stubs that report DLSS as unavailable.
//
// Choosing DLSS later in the F1 page takes effect at the next start.
#ifdef _WIN32
#include <windows.h>

#include <atomic>
#include <cctype>
#include <cmath>
#include <cstdio>
#include <string>

#include "extras/dlss_model.h"
#include "extras/framegen.h"
#include "extras/temporal.h"
#include "nxrt/config.h"
#include "nxrt/extras.h"
#include "nxrt/gfx.h"
#include "nxrt/log.h"

#include "../../../third_party/nvidia_streamline/include/sl.h"
#include "../../../third_party/nvidia_streamline/include/sl_consts.h"
#include "../../../third_party/nvidia_streamline/include/sl_dlss.h"
#include "../../../third_party/nvidia_streamline/include/sl_security.h"

#pragma comment(lib, "wintrust.lib")
#pragma comment(lib, "crypt32.lib")

#else   // !_WIN32: Native Linux NVIDIA NGX Vulkan DLSS (when NXRT_HAVE_NGX_LINUX is built), else stubs.
#include "extras/dlss_model.h"
#include "extras/temporal.h"
#include "nxrt/config.h"

#ifdef NXRT_HAVE_NGX_LINUX
#include <algorithm>
#include <atomic>
#include <cctype>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <mutex>
#include <string>
#include <unistd.h>
#include <vector>

#include <nvsdk_ngx.h>
#include <nvsdk_ngx_helpers.h>
#include <nvsdk_ngx_helpers_vk.h>
#include <nvsdk_ngx_vk.h>

#include "nxrt/config.h"
#include "nxrt/gfx.h"
#include "nxrt/log.h"

namespace nxrt::extras {
namespace {

constexpr const char* kTag = "dlss.ngx";
constexpr unsigned long long kNgxAppId = 0x23131313ull;

static_assert(static_cast<uint32_t>(DlssHintPreset::Default) == static_cast<uint32_t>(NVSDK_NGX_DLSS_Hint_Render_Preset_Default));
static_assert(static_cast<uint32_t>(DlssHintPreset::J) == static_cast<uint32_t>(NVSDK_NGX_DLSS_Hint_Render_Preset_J));
static_assert(static_cast<uint32_t>(DlssHintPreset::K) == static_cast<uint32_t>(NVSDK_NGX_DLSS_Hint_Render_Preset_K));
static_assert(static_cast<uint32_t>(DlssHintPreset::L) == static_cast<uint32_t>(NVSDK_NGX_DLSS_Hint_Render_Preset_L));
static_assert(static_cast<uint32_t>(DlssHintPreset::M) == static_cast<uint32_t>(NVSDK_NGX_DLSS_Hint_Render_Preset_M));
static_assert(static_cast<uint32_t>(DlssQualityMode::Performance) == static_cast<uint32_t>(NVSDK_NGX_PerfQuality_Value_MaxPerf));
static_assert(static_cast<uint32_t>(DlssQualityMode::Balanced) == static_cast<uint32_t>(NVSDK_NGX_PerfQuality_Value_Balanced));
static_assert(static_cast<uint32_t>(DlssQualityMode::Quality) == static_cast<uint32_t>(NVSDK_NGX_PerfQuality_Value_MaxQuality));
static_assert(static_cast<uint32_t>(DlssQualityMode::UltraPerformance) == static_cast<uint32_t>(NVSDK_NGX_PerfQuality_Value_UltraPerformance));
static_assert(static_cast<uint32_t>(DlssQualityMode::UltraQuality) == static_cast<uint32_t>(NVSDK_NGX_PerfQuality_Value_UltraQuality));
static_assert(static_cast<uint32_t>(DlssQualityMode::DLAA) == static_cast<uint32_t>(NVSDK_NGX_PerfQuality_Value_DLAA));

std::wstring widen_utf8(const std::string& s) {
    std::wstring out;
    out.reserve(s.size());
    for (unsigned char c : s) out.push_back(static_cast<wchar_t>(c));
    return out;
}

bool dir_has_ngx_dlss(const std::filesystem::path& dir) {
    std::error_code ec;
    if (!std::filesystem::is_directory(dir, ec)) return false;
    for (const auto& entry : std::filesystem::directory_iterator(dir, ec)) {
        const std::string name = entry.path().filename().string();
        if (name.rfind("libnvidia-ngx-dlss.so", 0) == 0) return true;
    }
    return false;
}

std::string ngx_library_version_in(const std::filesystem::path& dir) {
    std::error_code ec;
    if (!std::filesystem::is_directory(dir, ec)) return "unknown";
    for (const auto& entry : std::filesystem::directory_iterator(dir, ec)) {
        const std::string name = entry.path().filename().string();
        if (name.rfind("libnvidia-ngx-dlss.so", 0) != 0) continue;
        const std::string v = dlss_runtime_version_from_name(name);
        if (v != "unknown") return v;
    }
    return "unknown";
}

void ngx_write_status_text(const std::string& text) {
    std::filesystem::path path;
    if (const char* e = std::getenv("NXRT_NGX_STATUS"); e && *e) {
        path = e;
    } else if (const char* ini = std::getenv("NXRT_INI"); ini && *ini) {
        path = std::filesystem::path(ini).parent_path() / "work" / "ngx-status.txt";
    } else {
        return;
    }
    std::error_code ec;
    const std::filesystem::path parent = path.parent_path();
    if (!parent.empty()) std::filesystem::create_directories(parent, ec);
    std::ofstream out(path, std::ios::trunc);
    if (!out) return;
    out << text;
}

// The launcher reads this back to tell "the library is installed" apart from "DLSS is running".
// NXRT_NGX_STATUS is an explicit task/test override; NXRT_INI is always set by the native plan.
void ngx_write_status(const char* state, const std::string& detail) {
    ngx_write_status_text(dlss_status_text(state, detail, nullptr));
}

void ngx_write_status_report(const char* state, const std::string& detail, const DlssModelReport& report) {
    ngx_write_status_text(dlss_status_text(state, detail, &report));
}

std::string ngx_runtime_dir_str() {
    std::string cfg = config_get_str("dlss", "ngx_dir", "");
    if (!cfg.empty()) {
        const std::filesystem::path configured(cfg);
        if (dir_has_ngx_dlss(configured)) {
            std::error_code ec;
            return std::filesystem::weakly_canonical(configured, ec).string();
        }
        NXLOG_W(kTag, "[dlss] ngx_dir '%s' does not contain libnvidia-ngx-dlss.so: using the installation search", cfg.c_str());
    }
    std::vector<std::filesystem::path> candidates;
    char exe_buf[4096] = {};
    const ssize_t n = readlink("/proc/self/exe", exe_buf, sizeof(exe_buf) - 1);
    if (n > 0) {
        std::filesystem::path exe_dir = std::filesystem::path(std::string(exe_buf, static_cast<size_t>(n))).parent_path();
        candidates.push_back(exe_dir.parent_path().parent_path() / "third_party" / "ngx-sdk" / "runtime");
        // The launcher installs the runtime library beside the installation, not in the checkout.
        candidates.push_back(exe_dir.parent_path().parent_path() / "upscalers" / "ngx");
        candidates.push_back(exe_dir / "upscalers" / "ngx");
        candidates.push_back(exe_dir / "ngx");
        candidates.push_back(exe_dir);
    }
    candidates.emplace_back("../third_party/ngx-sdk/runtime");
    candidates.emplace_back("./third_party/ngx-sdk/runtime");
    candidates.emplace_back("../upscalers/ngx");
    candidates.emplace_back("./upscalers/ngx");
    candidates.emplace_back("./ngx");
    if (const char* e = std::getenv("NXRT_NGX_RUNTIME_DIR"); e && *e) candidates.emplace_back(e);
    if (const char* sdk = std::getenv("NXRT_NGX_SDK_DIR"); sdk && *sdk) {
        candidates.push_back(std::filesystem::path(sdk) / "runtime");
    }
#ifdef NXRT_NGX_RUNTIME_DIR
    candidates.emplace_back(NXRT_NGX_RUNTIME_DIR);
#endif
    for (const auto& p : candidates) {
        if (dir_has_ngx_dlss(p)) {
            std::error_code ec;
            return std::filesystem::weakly_canonical(p, ec).string();
        }
    }
    return "../third_party/ngx-sdk/runtime";
}

std::string ngx_data_dir_str() {
    std::error_code ec;
    auto p = std::filesystem::current_path(ec) / "ngx_cache";
    std::filesystem::create_directories(p, ec);
    return p.string();
}

std::mutex g_ngx_model_log_mu;
std::vector<std::string> g_ngx_model_lines;

void ngx_model_log_clear() {
    std::lock_guard<std::mutex> lk(g_ngx_model_log_mu);
    g_ngx_model_lines.clear();
}

std::vector<std::string> ngx_model_log_snapshot() {
    std::lock_guard<std::mutex> lk(g_ngx_model_log_mu);
    return g_ngx_model_lines;
}

void NVSDK_CONV ngx_log_cb(const char* message, NVSDK_NGX_Logging_Level level, NVSDK_NGX_Feature) {
    if (!message || !*message) return;
    DlssRuntimeModelLine parsed;
    if (parse_dlss_runtime_model_line(message, &parsed)) {
        std::lock_guard<std::mutex> lk(g_ngx_model_log_mu);
        if (g_ngx_model_lines.size() < 64) g_ngx_model_lines.emplace_back(message);
    }
    if (config_get_bool("dlss", "verbose", false) || level <= NVSDK_NGX_LOGGING_LEVEL_ON)
        NXLOG_I(kTag, "ngx: %s", message);
}

struct NgxDiscoveryStorage {
    std::wstring data_path;
    std::wstring runtime_path;
    const wchar_t* path_ptrs[1] = {};
    NVSDK_NGX_FeatureCommonInfo common{};
    NVSDK_NGX_FeatureDiscoveryInfo disc{};

    NgxDiscoveryStorage() {
        data_path = widen_utf8(ngx_data_dir_str());
        runtime_path = widen_utf8(ngx_runtime_dir_str());
        path_ptrs[0] = runtime_path.c_str();
        common.PathListInfo.Path = path_ptrs;
        common.PathListInfo.Length = 1;
        common.LoggingInfo.LoggingCallback = ngx_log_cb;
        common.LoggingInfo.MinimumLoggingLevel =
            config_get_bool("dlss", "verbose", false) ? NVSDK_NGX_LOGGING_LEVEL_VERBOSE : NVSDK_NGX_LOGGING_LEVEL_OFF;
        common.LoggingInfo.DisableOtherLoggingSinks = true;
        disc.SDKVersion = NVSDK_NGX_Version_API;
        disc.FeatureID = NVSDK_NGX_Feature_SuperSampling;
        disc.Identifier.IdentifierType = NVSDK_NGX_Application_Identifier_Type_Application_Id;
        disc.Identifier.v.ApplicationId = kNgxAppId;
        disc.ApplicationDataPath = data_path.c_str();
        disc.FeatureInfo = &common;
    }
};

std::atomic<int> g_ngx_preset{-1};
std::atomic<uint32_t> g_ngx_preset_epoch{0};

int parse_ngx_preset(std::string v) {
    return static_cast<int>(parse_dlss_preset_hint(v.c_str()));
}

NVSDK_NGX_DLSS_Hint_Render_Preset ngx_preset_now() {
    int p = g_ngx_preset.load(std::memory_order_acquire);
    if (p < 0) {
        p = parse_ngx_preset(config_get_str("dlss", "preset", "default"));
        int expect = -1;
        g_ngx_preset.compare_exchange_strong(expect, p);
        p = g_ngx_preset.load(std::memory_order_acquire);
    }
    return static_cast<NVSDK_NGX_DLSS_Hint_Render_Preset>(p);
}

DlssHintPreset ngx_requested_hint() {
    return static_cast<DlssHintPreset>(static_cast<uint32_t>(ngx_preset_now()));
}

bool ngx_allow_lm_all_modes() {
    static const bool allow = config_get_bool("dlss", "allow_lm_all_modes", false);
    return allow;
}

bool ngx_per_network_history() {
    static const bool on = config_get_bool("dlss", "per_network_history", false);
    return on;
}

const char* ngx_preset_label(NVSDK_NGX_DLSS_Hint_Render_Preset p) {
    return dlss_preset_label(static_cast<DlssHintPreset>(static_cast<uint32_t>(p)));
}

DlssQualityMode ngx_quality_mode(NVSDK_NGX_PerfQuality_Value q) {
    switch (q) {
        case NVSDK_NGX_PerfQuality_Value_MaxPerf: return DlssQualityMode::Performance;
        case NVSDK_NGX_PerfQuality_Value_Balanced: return DlssQualityMode::Balanced;
        case NVSDK_NGX_PerfQuality_Value_MaxQuality: return DlssQualityMode::Quality;
        case NVSDK_NGX_PerfQuality_Value_UltraPerformance: return DlssQualityMode::UltraPerformance;
        case NVSDK_NGX_PerfQuality_Value_UltraQuality: return DlssQualityMode::UltraQuality;
        case NVSDK_NGX_PerfQuality_Value_DLAA: return DlssQualityMode::DLAA;
        default: return DlssQualityMode::Quality;
    }
}

void ngx_apply_preset_table(NVSDK_NGX_Parameter* params, DlssHintPreset requested, bool allow_lm_all_modes) {
    static const struct {
        NVSDK_NGX_PerfQuality_Value pq;
        const char* parameter;
    } kHints[] = {
        {NVSDK_NGX_PerfQuality_Value_DLAA, NVSDK_NGX_Parameter_DLSS_Hint_Render_Preset_DLAA},
        {NVSDK_NGX_PerfQuality_Value_MaxQuality, NVSDK_NGX_Parameter_DLSS_Hint_Render_Preset_Quality},
        {NVSDK_NGX_PerfQuality_Value_Balanced, NVSDK_NGX_Parameter_DLSS_Hint_Render_Preset_Balanced},
        {NVSDK_NGX_PerfQuality_Value_MaxPerf, NVSDK_NGX_Parameter_DLSS_Hint_Render_Preset_Performance},
        {NVSDK_NGX_PerfQuality_Value_UltraPerformance, NVSDK_NGX_Parameter_DLSS_Hint_Render_Preset_UltraPerformance},
        {NVSDK_NGX_PerfQuality_Value_UltraQuality, NVSDK_NGX_Parameter_DLSS_Hint_Render_Preset_UltraQuality},
    };
    for (const auto& h : kHints) {
        const DlssHintPreset effective = dlss_effective_preset(requested, ngx_quality_mode(h.pq), allow_lm_all_modes);
        NVSDK_NGX_Parameter_SetUI(params, h.parameter, static_cast<unsigned int>(effective));
    }
}

constexpr size_t kMaxNgxSlots = 8;

struct NgxFeatureSlot {
    NVSDK_NGX_Handle* handle = nullptr;
    uint32_t network_id = 0;
    int mode = -1;   // DlssQualityMode value; -1 = unused
    uint32_t out_w = 0, out_h = 0;
    uint32_t min_w = 0, min_h = 0, max_w = 0, max_h = 0;
    int create_flags = 0;
    uint32_t preset_epoch = 0;
    bool initialized_history = false;
    uint64_t last_used = 0;
};

struct NgxRuntimeState {
    std::mutex mu;
    bool tried = false;
    bool started = false;
    VkDevice vk_dev = VK_NULL_HANDLE;
    NVSDK_NGX_Parameter* cap_params = nullptr;
    NVSDK_NGX_Parameter* eval_params = nullptr;
    NgxFeatureSlot slots[kMaxNgxSlots] = {};
    uint64_t slot_serial = 0;
    int last_eval_slot = -1;
    int last_active_mode = -1;
    std::vector<uint32_t> pending_finalize;
    std::string runtime_dir;
    std::string runtime_version = "unknown";
    bool failed = false;
};

NgxRuntimeState& ngx_state() {
    static NgxRuntimeState s;
    return s;
}

DlssModelReport ngx_model_report_locked(const NgxRuntimeState& s) {
    const bool has_mode = s.last_active_mode >= 0 && s.last_active_mode < kDlssQualityModeCount;
    const DlssQualityMode mode = has_mode ? static_cast<DlssQualityMode>(s.last_active_mode) : DlssQualityMode::Quality;
    return dlss_model_report_for(ngx_requested_hint(), has_mode, mode, ngx_allow_lm_all_modes(), s.runtime_version,
                                 ngx_model_log_snapshot());
}

std::atomic<bool> g_ngx_device_ready{false};

class NgxLinuxDlss final : public TemporalBackend {
public:
    explicit NgxLinuxDlss(gfx::Device& dev) : dev_(&dev) {}
    const char* name() const override { return dlaa_ ? "DLAA (NGX)" : "DLSS (NGX)"; }
    void set_dlaa(bool on) { dlaa_ = on; }

    bool evaluate(VkCommandBuffer cb, const TemporalFrame& f) override {
        NgxRuntimeState& s = ngx_state();
        std::lock_guard<std::mutex> lk(s.mu);
        if (s.failed) return false;
        if (!ensure_init(s)) return false;
        drain_finalizations(s);

        // Pick a PerfQuality mode whose dynamic input range covers f.render:
        // for 3840x2160 output, MaxPerf covers [1920x1080..3840x2160], UltraPerformance is fixed [1280x720..1280x720].
        NVSDK_NGX_PerfQuality_Value pq = NVSDK_NGX_PerfQuality_Value_DLAA;
        const double ratio = static_cast<double>(f.out.width) / std::max<double>(1.0, static_cast<double>(f.render.width));
        if (!dlaa_ && ratio >= 1.05) {
            if (ratio >= 2.85) pq = NVSDK_NGX_PerfQuality_Value_UltraPerformance;
            else if (ratio >= 1.78) pq = NVSDK_NGX_PerfQuality_Value_MaxPerf;
            else if (ratio >= 1.56) pq = NVSDK_NGX_PerfQuality_Value_Balanced;
            else pq = NVSDK_NGX_PerfQuality_Value_MaxQuality;
        }
        int flags = NVSDK_NGX_DLSS_Feature_Flags_MVLowRes;
        if (f.is_hdr) flags |= NVSDK_NGX_DLSS_Feature_Flags_IsHDR;
        if (f.auto_exposure) flags |= NVSDK_NGX_DLSS_Feature_Flags_AutoExposure;
        if (f.depth_inverted) flags |= NVSDK_NGX_DLSS_Feature_Flags_DepthInverted;

        const uint32_t epoch = g_ngx_preset_epoch.load(std::memory_order_acquire);
        const int mode = static_cast<int>(ngx_quality_mode(pq));
        const bool per_network = ngx_per_network_history();
        if (per_network) {
            static bool told = false;
            if (!told) {
                told = true;
                NXLOG_I(kTag, "DLSS per-network feature slots enabled ([dlss] per_network_history=1)");
            }
        }
        const uint32_t slot_network = per_network ? f.network_id : 0;
        int sidx = slot_index(s, slot_network, mode);
        if (sidx < 0) {
            sidx = allocate_slot(s, slot_network, mode);
            if (sidx < 0) return false;
        }
        NgxFeatureSlot& slot = s.slots[static_cast<size_t>(sidx)];
        const bool need_create = !slot.handle || slot.out_w != f.out.width || slot.out_h != f.out.height ||
                                 slot.create_flags != flags || slot.preset_epoch != epoch;
        if (need_create) {
            if (!recreate_feature(s, slot, sidx, slot_network, f.render.width, f.render.height, f.out.width, f.out.height, pq, flags, epoch))
                return false;
        }
        // If dynamic resolution momentarily dipped outside this DLSS mode's supported min/max bounds
        // (e.g. 1804x1016 is below 4K Performance's 1920x1080 minimum), fall back to the game's upscaler
        // for this frame without disabling DLSS permanently.
        if (f.render.width < slot.min_w || f.render.height < slot.min_h ||
            f.render.width > slot.max_w || f.render.height > slot.max_h) {
            return false;
        }

        const VkImageSubresourceRange color_sr{VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        NVSDK_NGX_Resource_VK res_color =
            NVSDK_NGX_Create_ImageView_Resource_VK(f.color.view, f.color.image, color_sr, f.color.format, f.color.width, f.color.height, false);
        NVSDK_NGX_Resource_VK res_output =
            NVSDK_NGX_Create_ImageView_Resource_VK(f.output.view, f.output.image, color_sr, f.output.format, f.output.width, f.output.height, true);
        NVSDK_NGX_Resource_VK res_depth =
            NVSDK_NGX_Create_ImageView_Resource_VK(f.depth.view, f.depth.image, color_sr, f.depth.format, f.depth.width, f.depth.height, false);
        NVSDK_NGX_Resource_VK res_mv =
            NVSDK_NGX_Create_ImageView_Resource_VK(f.motion.view, f.motion.image, color_sr, f.motion.format, f.motion.width, f.motion.height, false);

        NVSDK_NGX_VK_DLSS_Eval_Params ep{};
        ep.Feature.pInColor = &res_color;
        ep.Feature.pInOutput = &res_output;
        ep.Feature.InSharpness = 0.0f;
        ep.pInDepth = &res_depth;
        ep.pInMotionVectors = &res_mv;
        ep.InJitterOffsetX = f.jitter_px[0];
        ep.InJitterOffsetY = f.jitter_px[1];
        ep.InRenderSubrectDimensions = {f.render.width, f.render.height};
        ep.InReset = dlss_history_reset(f.reset, slot.initialized_history, s.last_eval_slot == sidx) ? 1 : 0;
        ep.InMVScaleX = f.mv_scale[0];
        ep.InMVScaleY = f.mv_scale[1];
        ep.InPreExposure = f.pre_exposure > 0.0f ? f.pre_exposure : 1.0f;
        ep.InExposureScale = 1.0f;
        ep.InFrameTimeDeltaInMsec = f.frame_ms;

        const NVSDK_NGX_Result er = NGX_VULKAN_EVALUATE_DLSS_EXT(cb, slot.handle, s.eval_params, &ep);
        if (NVSDK_NGX_FAILED(er)) {
            NXLOG_E(kTag, "NGX_VULKAN_EVALUATE_DLSS_EXT failed (0x%x): DLSS off", static_cast<unsigned>(er));
            slot.initialized_history = false;
            s.failed = true;
            return false;
        }
        slot.initialized_history = true;
        slot.last_used = ++s.slot_serial;
        s.last_eval_slot = sidx;
        s.last_active_mode = slot.mode;
        return true;
    }

private:
    int slot_index(const NgxRuntimeState& s, uint32_t network_id, int mode) const {
        for (size_t i = 0; i < kMaxNgxSlots; ++i) {
            const NgxFeatureSlot& slot = s.slots[i];
            if (slot.mode == mode && slot.network_id == network_id && (slot.handle || slot.mode >= 0)) return static_cast<int>(i);
        }
        return -1;
    }

    void release_slot(NgxFeatureSlot& slot, bool wait) {
        if (!slot.handle) {
            slot = NgxFeatureSlot{};
            return;
        }
        if (wait) dev_->wait_idle();
        NVSDK_NGX_VULKAN_ReleaseFeature(slot.handle);
        slot = NgxFeatureSlot{};
    }

    int allocate_slot(NgxRuntimeState& s, uint32_t network_id, int mode) {
        for (size_t i = 0; i < kMaxNgxSlots; ++i) {
            if (s.slots[i].mode < 0 && !s.slots[i].handle) {
                s.slots[i] = NgxFeatureSlot{};
                s.slots[i].network_id = network_id;
                s.slots[i].mode = mode;
                return static_cast<int>(i);
            }
        }
        int victim = -1;
        for (size_t i = 0; i < kMaxNgxSlots; ++i) {
            if (static_cast<int>(i) == s.last_eval_slot) continue;
            if (victim < 0 || s.slots[i].last_used < s.slots[static_cast<size_t>(victim)].last_used) victim = static_cast<int>(i);
        }
        if (victim < 0) {
            for (size_t i = 0; i < kMaxNgxSlots; ++i) {
                if (victim < 0 || s.slots[i].last_used < s.slots[static_cast<size_t>(victim)].last_used) victim = static_cast<int>(i);
            }
        }
        if (victim < 0) return -1;
        const uint32_t old_net = s.slots[static_cast<size_t>(victim)].network_id;
        const int old_mode = s.slots[static_cast<size_t>(victim)].mode;
        release_slot(s.slots[static_cast<size_t>(victim)], true);
        if (s.last_eval_slot == victim) s.last_eval_slot = -1;
        if (s.last_active_mode == old_mode) s.last_active_mode = -1;
        NXLOG_I(kTag, "NGX feature slot evicted for network %u (%s) to make room for network %u (%s)", old_net,
                old_mode >= 0 && old_mode < kDlssQualityModeCount ? dlss_mode_label(static_cast<DlssQualityMode>(old_mode)) : "?",
                network_id, mode >= 0 && mode < kDlssQualityModeCount ? dlss_mode_label(static_cast<DlssQualityMode>(mode)) : "?");
        s.slots[static_cast<size_t>(victim)] = NgxFeatureSlot{};
        s.slots[static_cast<size_t>(victim)].network_id = network_id;
        s.slots[static_cast<size_t>(victim)].mode = mode;
        return victim;
    }

    void drain_finalizations(NgxRuntimeState& s) {
        if (!ngx_per_network_history() || s.pending_finalize.empty()) return;
        std::vector<uint32_t> pending;
        pending.swap(s.pending_finalize);
        bool any = false;
        for (size_t i = 0; i < kMaxNgxSlots; ++i) {
            const NgxFeatureSlot& slot = s.slots[i];
            if (slot.mode < 0 && !slot.handle) continue;
            if (std::find(pending.begin(), pending.end(), slot.network_id) != pending.end()) {
                any = true;
                break;
            }
        }
        if (any) dev_->wait_idle();
        for (size_t i = 0; i < kMaxNgxSlots; ++i) {
            NgxFeatureSlot& slot = s.slots[i];
            if (slot.mode < 0 && !slot.handle) continue;
            if (std::find(pending.begin(), pending.end(), slot.network_id) == pending.end()) continue;
            const uint32_t net = slot.network_id;
            const int mode = slot.mode;
            if (slot.handle) NVSDK_NGX_VULKAN_ReleaseFeature(slot.handle);
            slot = NgxFeatureSlot{};
            if (s.last_eval_slot == static_cast<int>(i)) s.last_eval_slot = -1;
            if (s.last_active_mode == mode) s.last_active_mode = -1;
            NXLOG_I(kTag, "NGX feature slot released for finalized network %u (%s)", net,
                    mode >= 0 && mode < kDlssQualityModeCount ? dlss_mode_label(static_cast<DlssQualityMode>(mode)) : "?");
        }
    }

    bool ensure_init(NgxRuntimeState& s) {
        if (s.started) return true;
        if (s.tried) return false;
        s.tried = true;

        if (dev_->gpu().vendor_id != 0x10DE) {
            NXLOG_I(kTag, "non-NVIDIA GPU (%s, vendor 0x%x): NGX DLSS unavailable, falling back",
                    dev_->gpu().name.c_str(), dev_->gpu().vendor_id);
            ngx_write_status("unsupported", "non-NVIDIA GPU (" + dev_->gpu().name + ")");
            s.failed = true;
            return false;
        }

        const std::string runtime_dir = ngx_runtime_dir_str();
        if (!dir_has_ngx_dlss(runtime_dir)) {
            NXLOG_E(kTag, "NGX DLSS is selected but no libnvidia-ngx-dlss.so is in '%s'; install the native NGX runtime from the launcher",
                    runtime_dir.c_str());
            ngx_write_status("missing_files", runtime_dir);
            s.failed = true;
            return false;
        }
        s.runtime_dir = runtime_dir;
        s.runtime_version = ngx_library_version_in(runtime_dir);

        NgxDiscoveryStorage stor;
        const NVSDK_NGX_Result ir = NVSDK_NGX_VULKAN_Init(
            kNgxAppId, stor.data_path.c_str(), dev_->instance(), dev_->physical(), dev_->device(),
            vkGetInstanceProcAddr, vkGetDeviceProcAddr, &stor.common, NVSDK_NGX_Version_API);
        if (NVSDK_NGX_FAILED(ir)) {
            NXLOG_E(kTag, "NVSDK_NGX_VULKAN_Init failed (0x%x) with runtime dir '%s'",
                    static_cast<unsigned>(ir), runtime_dir.c_str());
            ngx_write_status("driver_failure", "NVSDK_NGX_VULKAN_Init failed");
            s.failed = true;
            return false;
        }
        s.vk_dev = dev_->device();
        const NVSDK_NGX_Result cr = NVSDK_NGX_VULKAN_GetCapabilityParameters(&s.cap_params);
        if (NVSDK_NGX_FAILED(cr) || !s.cap_params) {
            NXLOG_E(kTag, "NVSDK_NGX_VULKAN_GetCapabilityParameters failed (0x%x)", static_cast<unsigned>(cr));
            ngx_write_status("driver_failure", "NVSDK_NGX_VULKAN_GetCapabilityParameters failed");
            s.failed = true;
            return false;
        }
        int dlss_avail = 0;
        NVSDK_NGX_Parameter_GetI(s.cap_params, NVSDK_NGX_Parameter_SuperSampling_Available, &dlss_avail);
        if (!dlss_avail) {
            int needs_drv = 0;
            NVSDK_NGX_Parameter_GetI(s.cap_params, NVSDK_NGX_Parameter_SuperSampling_NeedsUpdatedDriver, &needs_drv);
            NXLOG_E(kTag, "NVIDIA DLSS SuperSampling not available on this device (needs_updated_driver=%d)", needs_drv);
            ngx_write_status("unsupported", needs_drv ? "an updated NVIDIA driver is required"
                                                       : "DLSS Super Resolution is unavailable on this device");
            s.failed = true;
            return false;
        }
        const NVSDK_NGX_Result ar = NVSDK_NGX_VULKAN_AllocateParameters(&s.eval_params);
        if (NVSDK_NGX_FAILED(ar) || !s.eval_params) {
            NXLOG_E(kTag, "NVSDK_NGX_VULKAN_AllocateParameters failed (0x%x)", static_cast<unsigned>(ar));
            ngx_write_status("driver_failure", "NVSDK_NGX_VULKAN_AllocateParameters failed");
            s.failed = true;
            return false;
        }
        s.started = true;
        NXLOG_I(kTag, "NVIDIA NGX Vulkan DLSS initialized natively on Linux (runtime '%s', version %s)", runtime_dir.c_str(), s.runtime_version.c_str());
        ngx_write_status("active", runtime_dir);
        return true;
    }

    bool recreate_feature(NgxRuntimeState& s, NgxFeatureSlot& slot, int sidx, uint32_t network_id, uint32_t iw, uint32_t ih,
                          uint32_t ow, uint32_t oh, NVSDK_NGX_PerfQuality_Value pq, int flags, uint32_t epoch) {
        if (slot.handle) {
            dev_->wait_idle();
            NVSDK_NGX_VULKAN_ReleaseFeature(slot.handle);
            slot.handle = nullptr;
        }
        slot.initialized_history = false;
        const DlssHintPreset requested = ngx_requested_hint();
        const bool allow_lm = ngx_allow_lm_all_modes();
        const DlssQualityMode qmode = ngx_quality_mode(pq);
        const DlssHintPreset effective = dlss_effective_preset(requested, qmode, allow_lm);
        if (allow_lm && (requested == DlssHintPreset::L || requested == DlssHintPreset::M)) {
            static bool told = false;
            if (!told) {
                told = true;
                NXLOG_I(kTag, "DLSS model preset override: L and M apply to Performance and Ultra Performance ([dlss] allow_lm_all_modes=1)");
            }
        }
        ngx_model_log_clear();
        ngx_apply_preset_table(s.eval_params, requested, allow_lm);
        // Query optimal dynamic min/max bounds for this mode so one feature covers all dynamic-res rungs.
        unsigned int opt_w = iw, opt_h = ih, max_w = ow, max_h = oh, min_w = iw, min_h = ih;
        float sharp = 0.0f;
        if (NVSDK_NGX_FAILED(NGX_DLSS_GET_OPTIMAL_SETTINGS(s.cap_params, ow, oh, pq, &opt_w, &opt_h, &max_w, &max_h, &min_w, &min_h, &sharp)) ||
            !opt_w || !opt_h) {
            opt_w = iw; opt_h = ih; min_w = iw; min_h = ih; max_w = ow; max_h = oh;
        }
        if (min_w == 0) min_w = opt_w;
        if (min_h == 0) min_h = opt_h;
        if (max_w == 0) max_w = ow;
        if (max_h == 0) max_h = oh;

        NVSDK_NGX_DLSS_Create_Params cp{};
        cp.Feature.InWidth = std::clamp(iw, min_w, max_w);
        cp.Feature.InHeight = std::clamp(ih, min_h, max_h);
        cp.Feature.InTargetWidth = ow;
        cp.Feature.InTargetHeight = oh;
        cp.Feature.InPerfQualityValue = pq;
        cp.InFeatureCreateFlags = flags;
        cp.InEnableOutputSubrects = false;

        NVSDK_NGX_Result cr = NVSDK_NGX_Result_Fail;
        const bool sub_ok = dev_->submit_once([&](VkCommandBuffer init_cb) {
            cr = NGX_VULKAN_CREATE_DLSS_EXT1(dev_->device(), init_cb, 1, 1, &slot.handle, s.eval_params, &cp);
        });
        if (!sub_ok || NVSDK_NGX_FAILED(cr) || !slot.handle) {
            NXLOG_E(kTag, "NGX_VULKAN_CREATE_DLSS_EXT1 failed (submit=%d, rc=0x%x) for %ux%u -> %ux%u",
                    sub_ok ? 1 : 0, static_cast<unsigned>(cr), iw, ih, ow, oh);
            slot = NgxFeatureSlot{};
            if (s.last_eval_slot == sidx) s.last_eval_slot = -1;
            if (s.last_active_mode == static_cast<int>(qmode)) s.last_active_mode = -1;
            s.failed = true;
            return false;
        }
        slot.network_id = network_id;
        slot.mode = static_cast<int>(qmode);
        slot.out_w = ow;
        slot.out_h = oh;
        slot.min_w = min_w;
        slot.min_h = min_h;
        slot.max_w = max_w;
        slot.max_h = max_h;
        slot.create_flags = flags;
        slot.preset_epoch = epoch;
        slot.initialized_history = false;
        slot.last_used = ++s.slot_serial;
        s.last_active_mode = static_cast<int>(qmode);
        const std::string preset_summary = dlss_feature_log_text(requested, qmode, allow_lm);
        NXLOG_I(kTag, "DLSS SuperResolution feature created: network %u, %ux%u (dynamic %ux%u..%ux%u) -> %ux%u, %s, effective %s, flags 0x%x (HDR=%d, invZ=%d)",
                network_id, cp.Feature.InWidth, cp.Feature.InHeight, min_w, min_h, max_w, max_h, ow, oh, preset_summary.c_str(),
                dlss_preset_label(effective), flags,
                (flags & NVSDK_NGX_DLSS_Feature_Flags_IsHDR) ? 1 : 0,
                (flags & NVSDK_NGX_DLSS_Feature_Flags_DepthInverted) ? 1 : 0);
        ngx_write_status_report("active", s.runtime_dir, ngx_model_report_locked(s));
        return true;
    }

    gfx::Device* dev_;
    bool dlaa_ = false;
};

}  // namespace

void ngx_linux_instance_extensions(std::vector<std::string>& out) {
    NgxDiscoveryStorage stor;
    uint32_t count = 0;
    VkExtensionProperties* props = nullptr;
    const NVSDK_NGX_Result r = NVSDK_NGX_VULKAN_GetFeatureInstanceExtensionRequirements(&stor.disc, &count, &props);
    if (NVSDK_NGX_SUCCEED(r) && props && count > 0) {
        for (uint32_t i = 0; i < count; ++i) out.emplace_back(props[i].extensionName);
        NXLOG_I(kTag, "NGX requested %u Vulkan instance extension(s)", count);
    } else {
        NXLOG_W(kTag, "NVSDK_NGX_VULKAN_GetFeatureInstanceExtensionRequirements returned 0x%x", static_cast<unsigned>(r));
    }
}

void ngx_linux_device_extensions(VkInstance instance, VkPhysicalDevice physical, std::vector<std::string>& out) {
    VkPhysicalDeviceProperties props{};
    vkGetPhysicalDeviceProperties(physical, &props);
    if (props.vendorID != 0x10DE) {
        g_ngx_device_ready.store(false, std::memory_order_release);
        NXLOG_I(kTag, "non-NVIDIA GPU (vendor 0x%x): skipping NGX device extensions", props.vendorID);
        return;
    }
    NgxDiscoveryStorage stor;
    uint32_t count = 0;
    VkExtensionProperties* props_ext = nullptr;
    const NVSDK_NGX_Result r =
        NVSDK_NGX_VULKAN_GetFeatureDeviceExtensionRequirements(instance, physical, &stor.disc, &count, &props_ext);
    if (NVSDK_NGX_SUCCEED(r) && props_ext && count > 0) {
        g_ngx_device_ready.store(true, std::memory_order_release);
        for (uint32_t i = 0; i < count; ++i) out.emplace_back(props_ext[i].extensionName);
        NXLOG_I(kTag, "NGX requested %u Vulkan device extension(s)", count);
    } else if (NVSDK_NGX_SUCCEED(r)) {
        g_ngx_device_ready.store(true, std::memory_order_release);
    } else {
        g_ngx_device_ready.store(false, std::memory_order_release);
        NXLOG_W(kTag, "NVSDK_NGX_VULKAN_GetFeatureDeviceExtensionRequirements returned 0x%x", static_cast<unsigned>(r));
    }
}

PFN_vkGetInstanceProcAddr streamline_preinit() { return nullptr; }
bool streamline_framegen_available() { return false; }
void streamline_check_framegen(VkPhysicalDevice) {}
void streamline_shutdown() {
    NgxRuntimeState& s = ngx_state();
    std::lock_guard<std::mutex> lk(s.mu);
    for (auto& slot : s.slots) {
        if (slot.handle) {
            NVSDK_NGX_VULKAN_ReleaseFeature(slot.handle);
            slot.handle = nullptr;
        }
        slot = NgxFeatureSlot{};
    }
    s.pending_finalize.clear();
    s.last_eval_slot = -1;
    s.last_active_mode = -1;
    if (s.eval_params) {
        NVSDK_NGX_VULKAN_DestroyParameters(s.eval_params);
        s.eval_params = nullptr;
    }
    if (s.cap_params) {
        NVSDK_NGX_VULKAN_DestroyParameters(s.cap_params);
        s.cap_params = nullptr;
    }
    if (s.started && s.vk_dev) {
        NVSDK_NGX_VULKAN_Shutdown1(s.vk_dev);
        s.started = false;
        s.vk_dev = VK_NULL_HANDLE;
    }
}
void* streamline_proc(const char*) { return nullptr; }

bool temporal_dlss_available() {
    std::error_code ec;
    const std::filesystem::path dir = ngx_runtime_dir_str();
    if (!std::filesystem::is_directory(dir, ec)) return false;
    for (const auto& entry : std::filesystem::directory_iterator(dir, ec)) {
        const std::string name = entry.path().filename().string();
        if (name.rfind("libnvidia-ngx-dlss.so", 0) == 0) return true;
    }
    return false;
}

bool temporal_dlss_started() {
    const NgxRuntimeState& s = ngx_state();
    if (s.started) return true;
    if (s.failed) return false;
    return g_ngx_device_ready.load(std::memory_order_acquire) && temporal_dlss_available();
}

void set_dlss_preset_live(const char* preset) {
    const int p = parse_ngx_preset(preset ? preset : "default");
    if (g_ngx_preset.exchange(p, std::memory_order_acq_rel) == p) return;
    const uint32_t epoch = g_ngx_preset_epoch.fetch_add(1, std::memory_order_acq_rel) + 1;
    NXLOG_I(kTag, "DLSS model preset -> %s (live, epoch %u)", ngx_preset_label(static_cast<NVSDK_NGX_DLSS_Hint_Render_Preset>(p)), epoch);
}

std::string dlss_preset_current() { return ngx_preset_label(ngx_preset_now()); }

DlssModelReport dlss_model_report() {
    NgxRuntimeState& s = ngx_state();
    std::lock_guard<std::mutex> lk(s.mu);
    return ngx_model_report_locked(s);
}

void temporal_dlss_network_finalized(uint32_t network_id) {
    if (!network_id || !ngx_per_network_history()) return;
    NgxRuntimeState& s = ngx_state();
    std::lock_guard<std::mutex> lk(s.mu);
    if (!s.started) return;
    if (s.pending_finalize.size() >= 64) return;
    if (std::find(s.pending_finalize.begin(), s.pending_finalize.end(), network_id) == s.pending_finalize.end())
        s.pending_finalize.push_back(network_id);
}

TemporalBackend* temporal_dlss(void* gfx_device, bool dlaa) {
    if (!gfx_device) return nullptr;
    static std::mutex mu;
    static NgxLinuxDlss* inst = nullptr;
    std::lock_guard<std::mutex> lk(mu);
    if (!inst) inst = new NgxLinuxDlss(*static_cast<gfx::Device*>(gfx_device));
    inst->set_dlaa(dlaa);
    return inst;
}

}  // namespace nxrt::extras

#else   // !NXRT_HAVE_NGX_LINUX
namespace nxrt::extras {

void ngx_linux_instance_extensions(std::vector<std::string>&) {}
void ngx_linux_device_extensions(VkInstance, VkPhysicalDevice, std::vector<std::string>&) {}
PFN_vkGetInstanceProcAddr streamline_preinit() { return nullptr; }
bool streamline_framegen_available() { return false; }
void streamline_check_framegen(VkPhysicalDevice) {}
void streamline_shutdown() {}
void* streamline_proc(const char*) { return nullptr; }
bool temporal_dlss_available() { return false; }
bool temporal_dlss_started() { return false; }
void set_dlss_preset_live(const char*) {}
std::string dlss_preset_current() { return dlss_preset_label(parse_dlss_preset_hint(config_get_str("dlss", "preset", "default").c_str())); }
DlssModelReport dlss_model_report() {
    return dlss_model_report_for(parse_dlss_preset_hint(config_get_str("dlss", "preset", "default").c_str()), false,
                                 DlssQualityMode::Quality, false, "unknown", {});
}
void temporal_dlss_network_finalized(uint32_t) {}
TemporalBackend* temporal_dlss(void*, bool) { return nullptr; }

}  // namespace nxrt::extras
#endif  // NXRT_HAVE_NGX_LINUX

#endif  // _WIN32
#ifdef _WIN32
#include <windows.h>

#include <atomic>
#include <cctype>
#include <cmath>
#include <cstdio>
#include <string>

#include "extras/dlss_model.h"
#include "extras/framegen.h"
#include "extras/temporal.h"
#include "nxrt/config.h"
#include "nxrt/extras.h"
#include "nxrt/gfx.h"
#include "nxrt/log.h"

#include "../../../third_party/nvidia_streamline/include/sl.h"
#include "../../../third_party/nvidia_streamline/include/sl_consts.h"
#include "../../../third_party/nvidia_streamline/include/sl_dlss.h"
#include "../../../third_party/nvidia_streamline/include/sl_security.h"

#pragma comment(lib, "wintrust.lib")
#pragma comment(lib, "crypt32.lib")

namespace nxrt::extras {
namespace {

constexpr const char* kTag = "dlss";

std::wstring widen(const std::string& s) {
    if (s.empty()) return {};
    const int n = MultiByteToWideChar(CP_UTF8, 0, s.data(), static_cast<int>(s.size()), nullptr, 0);
    std::wstring w(static_cast<size_t>(n), L'\0');
    MultiByteToWideChar(CP_UTF8, 0, s.data(), static_cast<int>(s.size()), w.data(), n);
    return w;
}
std::string narrow(const std::wstring& w) {
    char buf[1024];
    WideCharToMultiByte(CP_UTF8, 0, w.c_str(), -1, buf, sizeof buf, nullptr, nullptr);
    return buf;
}
bool exists(const std::wstring& p) { return GetFileAttributesW(p.c_str()) != INVALID_FILE_ATTRIBUTES; }

// The folder holding sl.interposer.dll: [upscale] dlss_dll (a folder, or the path of sl.interposer.dll / any file in it); unset: the release
// package's upscalers\streamline\ next to the executable when it holds sl.interposer.dll, else the executable's own folder.
std::wstring sl_dir() {
    std::wstring p = widen(settings().upscale.dlss_dll);
    if (p.empty()) {
        wchar_t buf[MAX_PATH];
        const DWORD n = GetModuleFileNameW(nullptr, buf, MAX_PATH);
        p.assign(buf, n);
        const size_t s = p.find_last_of(L"\\/");
        const std::wstring exe = s == std::wstring::npos ? std::wstring() : p.substr(0, s + 1);
        const std::wstring pkg = exe + L"upscalers\\streamline\\";
        return exists(pkg + L"sl.interposer.dll") ? pkg : exe;
    }
    const DWORD a = GetFileAttributesW(p.c_str());
    if (a != INVALID_FILE_ATTRIBUTES && (a & FILE_ATTRIBUTE_DIRECTORY)) return p.back() == L'\\' || p.back() == L'/' ? p : p + L"\\";
    const size_t s = p.find_last_of(L"\\/");
    return s == std::wstring::npos ? std::wstring() : p.substr(0, s + 1);
}

struct Sl {
    HMODULE mod = nullptr;
    bool started = false;
    bool framegen = false;
    PFun_slInit* init = nullptr;
    PFun_slIsFeatureSupported* supported = nullptr;
    PFun_slGetNewFrameToken* token = nullptr;
    PFun_slSetConstants* constants = nullptr;
    PFun_slSetTagForFrame* tag = nullptr;
    PFun_slEvaluateFeature* evaluate = nullptr;
    PFun_slGetFeatureFunction* feature_fn = nullptr;
    PFun_slDLSSSetOptions* set_options = nullptr;
    PFun_slDLSSGetOptimalSettings* optimal = nullptr;
};
Sl& sl_state() {
    static Sl s;
    return s;
}

void on_log(sl::LogType type, const char* msg) {
    std::string m = msg ? msg : "";
    while (!m.empty() && (m.back() == '\n' || m.back() == '\r')) m.pop_back();
    if (type == sl::LogType::eError) NXLOG_E(kTag, "streamline: %s", m.c_str());
    else if (type == sl::LogType::eWarn) NXLOG_W(kTag, "streamline: %s", m.c_str());
    else if (config_get_bool("dlss", "verbose", false)) NXLOG_I(kTag, "streamline: %s", m.c_str());
}

sl::Resource resource(const TemporalImage& t) {
    sl::Resource r(sl::ResourceType::eTex2d, reinterpret_cast<void*>(t.image), nullptr, reinterpret_cast<void*>(t.view),
                   static_cast<uint32_t>(VK_IMAGE_LAYOUT_GENERAL));
    r.width = t.width;
    r.height = t.height;
    r.nativeFormat = static_cast<uint32_t>(t.format);
    r.mipLevels = 1;
    r.arrayLayers = 1;
    r.flags = 0;
    r.usage = t.usage;
    return r;
}

sl::float4x4 mat(const float* cm) {   // column-major column-vector matrix -> Streamline's row-major row-vector matrix (the same 16 floats)
    sl::float4x4 m;
    for (int i = 0; i < 4; ++i) m.row[i] = sl::float4(cm[i * 4 + 0], cm[i * 4 + 1], cm[i * 4 + 2], cm[i * 4 + 3]);
    return m;
}

// [dlss] preset: default | J | K (any mode) | L (Ultra Performance only) | M (Performance only). Switchable live.
static_assert(static_cast<uint32_t>(DlssHintPreset::Default) == static_cast<uint32_t>(sl::DLSSPreset::eDefault));
static_assert(static_cast<uint32_t>(DlssHintPreset::J) == static_cast<uint32_t>(sl::DLSSPreset::ePresetJ));
static_assert(static_cast<uint32_t>(DlssHintPreset::K) == static_cast<uint32_t>(sl::DLSSPreset::ePresetK));
static_assert(static_cast<uint32_t>(DlssHintPreset::L) == static_cast<uint32_t>(sl::DLSSPreset::ePresetL));
static_assert(static_cast<uint32_t>(DlssHintPreset::M) == static_cast<uint32_t>(sl::DLSSPreset::ePresetM));

std::atomic<int> g_dlss_preset{-1};          // -1: not read yet; else a sl::DLSSPreset value
std::atomic<uint32_t> g_dlss_preset_epoch{0};
std::atomic<int> g_win_active_mode{-1};      // DlssQualityMode of the last feature options, for model reporting
int parse_dlss_preset(std::string v) {
    return static_cast<int>(parse_dlss_preset_hint(v.c_str()));
}
sl::DLSSPreset dlss_preset_now() {
    int p = g_dlss_preset.load(std::memory_order_acquire);
    if (p < 0) {
        p = parse_dlss_preset(config_get_str("dlss", "preset", "default"));
        int expect = -1;
        g_dlss_preset.compare_exchange_strong(expect, p);
        p = g_dlss_preset.load(std::memory_order_acquire);
    }
    return static_cast<sl::DLSSPreset>(p);
}
DlssHintPreset dlss_requested_hint() {
    return static_cast<DlssHintPreset>(static_cast<uint32_t>(dlss_preset_now()));
}
bool dlss_allow_lm_all_modes() {
    static const bool allow = config_get_bool("dlss", "allow_lm_all_modes", false);
    return allow;
}
const char* dlss_preset_label(sl::DLSSPreset p) {
    return dlss_preset_label(static_cast<DlssHintPreset>(static_cast<uint32_t>(p)));
}
DlssQualityMode dlss_mode_quality(sl::DLSSMode m) {
    switch (m) {
        case sl::DLSSMode::eMaxPerformance: return DlssQualityMode::Performance;
        case sl::DLSSMode::eBalanced: return DlssQualityMode::Balanced;
        case sl::DLSSMode::eMaxQuality: return DlssQualityMode::Quality;
        case sl::DLSSMode::eUltraPerformance: return DlssQualityMode::UltraPerformance;
        case sl::DLSSMode::eUltraQuality: return DlssQualityMode::UltraQuality;
        case sl::DLSSMode::eDLAA: return DlssQualityMode::DLAA;
        default: return DlssQualityMode::Quality;
    }
}
// The model a mode actually gets (options()): documented matrix unless [dlss] allow_lm_all_modes is set.
std::string dlss_preset_in_mode(sl::DLSSMode m) {
    const DlssHintPreset requested = dlss_requested_hint();
    const DlssQualityMode mode = dlss_mode_quality(m);
    const DlssHintPreset effective = dlss_effective_preset(requested, mode, dlss_allow_lm_all_modes());
    if (effective != requested)
        return std::string(dlss_preset_label(effective)) + " (requested " + dlss_preset_label(requested) + ", not used in " +
               dlss_mode_label(mode) + ")";
    return dlss_preset_label(effective);
}

// Streamline 2.14.16, sl.common/commonInterface.cpp: slEvaluateFeatureInternal
// changes only a successful evaluation to this warning after checking the budget.
constexpr bool has_dlss_output(sl::Result result) {
    return result == sl::Result::eOk || result == sl::Result::eWarnOutOfVRAM;
}
static_assert(has_dlss_output(sl::Result::eOk));
static_assert(has_dlss_output(sl::Result::eWarnOutOfVRAM));
static_assert(!has_dlss_output(sl::Result::eErrorNGXFailed));
static_assert(!has_dlss_output(sl::Result::eErrorInvalidState));

class Dlss final : public TemporalBackend {
public:
    explicit Dlss(gfx::Device& dev) : dev_(&dev) {}
    const char* name() const override { return dlaa_ ? "DLAA" : "DLSS"; }
    void set_dlaa(bool on) { dlaa_ = on; }

    bool evaluate(VkCommandBuffer cb, const TemporalFrame& f) override {
        Sl& s = sl_state();
        if (failed_) return false;
        // DLSS-G consumes viewport 0 at present; keep SR tags/constants separate.
        const sl::ViewportHandle vp(framegen_dlss() ? 1u : 0u);
        sl::FrameToken* frame = static_cast<sl::FrameToken*>(sl_frame_token());
        if (!frame) return fail("slGetNewFrameToken");
        // The mode: kept while the input size stays in its dynamic range (the game may change its render size per frame), else the one
        // whose scale is nearest the actual ratio and whose range holds the input (DLAA at the same size).
        const bool same_out = f.out.width == last_out_.width && f.out.height == last_out_.height;
        // The colour class is part of the DLSS options: a live HDR/LDR or auto-exposure switch needs new options, not just a new preset.
        const bool same_color = f.is_hdr == last_hdr_ && f.auto_exposure == last_auto_exp_;
        const bool network_changed = have_network_ && f.network_id != last_network_id_;
        have_network_ = true;
        last_network_id_ = f.network_id;
        const uint32_t epoch = g_dlss_preset_epoch.load(std::memory_order_acquire);
        if (epoch != preset_epoch_ && last_mode_ != sl::DLSSMode::eCount && same_out && same_color && in_range(range_, f.render)) {   // [dlss] preset changed live
            preset_epoch_ = epoch;
            if (s.set_options(vp, options(last_mode_, f.out, f.is_hdr, f.auto_exposure)) != sl::Result::eOk) return fail("slDLSSSetOptions");
            NXLOG_I(kTag, "%s: model preset %s (mode %s)", name(), dlss_preset_in_mode(last_mode_).c_str(), mode_name(last_mode_));
        }
        if (!same_out || !same_color || !in_range(range_, f.render)) {
            preset_epoch_ = epoch;
            sl::DLSSMode m = sl::DLSSMode::eDLAA;
            Range rg{f.out.width, f.out.height, f.out.width, f.out.height};
            const double r = static_cast<double>(f.out.width) / static_cast<double>(f.render.width);
            if (!dlaa_ && r >= 1.01) {
                static constexpr struct { sl::DLSSMode m; double scale; } kModes[] = {
                    {sl::DLSSMode::eUltraQuality, 1.3}, {sl::DLSSMode::eMaxQuality, 1.5}, {sl::DLSSMode::eBalanced, 1.0 / 0.58},
                    {sl::DLSSMode::eMaxPerformance, 2.0}, {sl::DLSSMode::eUltraPerformance, 3.0}};
                double best = 1e9;
                bool best_holds = false;
                for (const auto& k : kModes) {
                    Range kr;
                    if (!range_for(s, k.m, f.out, f.is_hdr, f.auto_exposure, &kr)) continue;
                    const bool holds = in_range(kr, f.render);
                    const double d = std::fabs(std::log(r / k.scale));
                    if ((holds && !best_holds) || (holds == best_holds && d < best)) {
                        best = d;
                        best_holds = holds;
                        m = k.m;
                        rg = kr;
                    }
                }
            }
            if ((m != last_mode_ || !same_out || !same_color) && s.set_options(vp, options(m, f.out, f.is_hdr, f.auto_exposure)) != sl::Result::eOk)
                return fail("slDLSSSetOptions");
            if (m != last_mode_ || !same_out || !same_color)
                NXLOG_I(kTag, "%s: mode %s, %ux%u -> %ux%u (input range %ux%u .. %ux%u), %s depth, hdr %d, auto exposure %d, model preset %s", name(),
                        mode_name(m), f.render.width, f.render.height, f.out.width, f.out.height, rg.min_w, rg.min_h, rg.max_w, rg.max_h,
                        f.depth_inverted ? "inverted" : "standard", f.is_hdr ? 1 : 0, f.auto_exposure ? 1 : 0, dlss_preset_in_mode(m).c_str());
            if (!in_range(rg, f.render) && !same_out)
                NXLOG_W(kTag, "%s: input %ux%u is outside every mode's range for %ux%u", name(), f.render.width, f.render.height, f.out.width, f.out.height);
            last_mode_ = m;
            last_out_ = f.out;
            last_hdr_ = f.is_hdr;
            last_auto_exp_ = f.auto_exposure;
            range_ = rg;
            g_win_active_mode.store(static_cast<int>(dlss_mode_quality(m)), std::memory_order_relaxed);
        }
        sl::Constants c;
        c.cameraViewToClip = mat(f.view_to_clip);
        c.clipToCameraView = mat(f.clip_to_view);
        c.clipToLensClip = mat(kIdentity);
        c.clipToPrevClip = mat(f.clip_to_prev_clip);
        c.prevClipToClip = mat(f.prev_clip_to_clip);
        c.jitterOffset = sl::float2(f.jitter_px[0], f.jitter_px[1]);
        c.mvecScale = sl::float2(1.0f, 1.0f);   // the motion vectors are already in UV units ([-1, 1] of the render size)
        c.cameraPinholeOffset = sl::float2(0.0f, 0.0f);
        c.cameraPos = sl::float3(f.cam_pos[0], f.cam_pos[1], f.cam_pos[2]);
        c.cameraUp = sl::float3(f.cam_up[0], f.cam_up[1], f.cam_up[2]);
        c.cameraRight = sl::float3(f.cam_right[0], f.cam_right[1], f.cam_right[2]);
        c.cameraFwd = sl::float3(f.cam_fwd[0], f.cam_fwd[1], f.cam_fwd[2]);
        c.cameraNear = f.near_z;
        c.cameraFar = f.far_z;
        c.cameraFOV = f.fov_y;
        c.cameraAspectRatio = f.aspect;
        c.depthInverted = f.depth_inverted ? sl::Boolean::eTrue : sl::Boolean::eFalse;
        c.cameraMotionIncluded = sl::Boolean::eTrue;
        c.motionVectors3D = sl::Boolean::eFalse;
        c.reset = (f.reset || network_changed) ? sl::Boolean::eTrue : sl::Boolean::eFalse;
        c.motionVectorsJittered = sl::Boolean::eFalse;
        if (s.constants(c, *frame, vp) != sl::Result::eOk) return fail("slSetConstants");
        sl::Resource col = resource(f.color), dep = resource(f.depth), mv = resource(f.motion), out = resource(f.output);
        const sl::Extent in_ext{0, 0, f.render.width, f.render.height}, out_ext{0, 0, f.out.width, f.out.height};
        sl::ResourceTag tags[4] = {sl::ResourceTag(&col, sl::kBufferTypeScalingInputColor, sl::ResourceLifecycle::eValidUntilPresent, &in_ext),
                                   sl::ResourceTag(&dep, sl::kBufferTypeDepth, sl::ResourceLifecycle::eValidUntilPresent, &in_ext),
                                   sl::ResourceTag(&mv, sl::kBufferTypeMotionVectors, sl::ResourceLifecycle::eValidUntilPresent, &in_ext),
                                   sl::ResourceTag(&out, sl::kBufferTypeScalingOutputColor, sl::ResourceLifecycle::eValidUntilPresent, &out_ext)};
        auto* slcb = reinterpret_cast<sl::CommandBuffer*>(cb);
        if (s.tag(*frame, vp, tags, 4, slcb) != sl::Result::eOk) return fail("slSetTagForFrame");
        const sl::BaseStructure* inputs[] = {&vp};
        const sl::Result er = s.evaluate(sl::kFeatureDLSS, *frame, inputs, 1, slcb);
        if (!has_dlss_output(er)) return fail("slEvaluateFeature", static_cast<int>(er));
        if (er == sl::Result::eWarnOutOfVRAM && !budget_warned_) {
            budget_warned_ = true;
            NXLOG_W(kTag, "%s: Streamline VRAM budget exceeded after successful evaluation; keeping output", name());
            if (dev_->features().memory_budget) {
                VkPhysicalDeviceMemoryBudgetPropertiesEXT budget{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MEMORY_BUDGET_PROPERTIES_EXT};
                VkPhysicalDeviceMemoryProperties2 props{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MEMORY_PROPERTIES_2};
                props.pNext = &budget;
                vkGetPhysicalDeviceMemoryProperties2(dev_->physical(), &props);
                for (uint32_t i = 0; i < props.memoryProperties.memoryHeapCount; ++i) {
                    if (!(props.memoryProperties.memoryHeaps[i].flags & VK_MEMORY_HEAP_DEVICE_LOCAL_BIT)) continue;
                    NXLOG_W(kTag, "local heap %u: usage %llu MiB, budget %llu MiB", i,
                            static_cast<unsigned long long>(budget.heapUsage[i] >> 20),
                            static_cast<unsigned long long>(budget.heapBudget[i] >> 20));
                }
            }
        }
        return true;
    }

private:
    struct Range {
        uint32_t min_w = 0, min_h = 0, max_w = 0, max_h = 0;
    };
    static bool in_range(const Range& r, VkExtent2D e) {
        return e.width >= r.min_w && e.height >= r.min_h && e.width <= r.max_w && e.height <= r.max_h && r.max_w;
    }
    static sl::DLSSOptions options(sl::DLSSMode m, VkExtent2D out, bool hdr, bool auto_exposure) {
        sl::DLSSOptions o;
        o.mode = m;
        o.outputWidth = out.width;
        o.outputHeight = out.height;
        o.colorBuffersHDR = hdr ? sl::Boolean::eTrue : sl::Boolean::eFalse;
        o.useAutoExposure = auto_exposure ? sl::Boolean::eTrue : sl::Boolean::eFalse;
        // Every mode is written explicitly; a fresh options object cannot inherit a previous live preset.
        const DlssHintPreset requested = dlss_requested_hint();
        const bool allow_lm = dlss_allow_lm_all_modes();
        auto hint = [&](DlssQualityMode mode) {
            return static_cast<sl::DLSSPreset>(static_cast<uint32_t>(dlss_effective_preset(requested, mode, allow_lm)));
        };
        o.dlaaPreset = hint(DlssQualityMode::DLAA);
        o.qualityPreset = hint(DlssQualityMode::Quality);
        o.balancedPreset = hint(DlssQualityMode::Balanced);
        o.performancePreset = hint(DlssQualityMode::Performance);
        o.ultraPerformancePreset = hint(DlssQualityMode::UltraPerformance);
        o.ultraQualityPreset = hint(DlssQualityMode::UltraQuality);
        return o;
    }
    static bool range_for(Sl& s, sl::DLSSMode m, VkExtent2D out, bool hdr, bool auto_exposure, Range* r) {
        sl::DLSSOptimalSettings os;
        if (!s.optimal || s.optimal(options(m, out, hdr, auto_exposure), os) != sl::Result::eOk || !os.optimalRenderWidth) return false;
        r->min_w = os.renderWidthMin ? os.renderWidthMin : os.optimalRenderWidth;
        r->min_h = os.renderHeightMin ? os.renderHeightMin : os.optimalRenderHeight;
        r->max_w = os.renderWidthMax ? os.renderWidthMax : os.optimalRenderWidth;
        r->max_h = os.renderHeightMax ? os.renderHeightMax : os.optimalRenderHeight;
        return true;
    }
    static const char* mode_name(sl::DLSSMode m) {
        switch (m) {
            case sl::DLSSMode::eMaxPerformance: return "Performance";
            case sl::DLSSMode::eBalanced: return "Balanced";
            case sl::DLSSMode::eMaxQuality: return "Quality";
            case sl::DLSSMode::eUltraPerformance: return "Ultra Performance";
            case sl::DLSSMode::eUltraQuality: return "Ultra Quality";
            case sl::DLSSMode::eDLAA: return "DLAA";
            default: return "?";
        }
    }
    static constexpr float kIdentity[16] = {1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1};
    bool fail(const char* what, int code = -1) {
        NXLOG_E(kTag, "%s failed (%d): DLSS off", what, code);
        failed_ = true;
        return false;
    }
    gfx::Device* dev_;
    bool dlaa_ = false, failed_ = false, budget_warned_ = false;
    bool last_hdr_ = true, last_auto_exp_ = true;
    sl::DLSSMode last_mode_ = sl::DLSSMode::eCount;
    uint32_t preset_epoch_ = 0;
    VkExtent2D last_out_ = {};
    Range range_;
    bool have_network_ = false;
    uint32_t last_network_id_ = 0;
};

}  // namespace

void set_dlss_preset_live(const char* preset) {
    const int p = parse_dlss_preset(preset ? preset : "default");
    if (g_dlss_preset.exchange(p, std::memory_order_acq_rel) == p) return;
    const uint32_t epoch = g_dlss_preset_epoch.fetch_add(1, std::memory_order_acq_rel) + 1;
    NXLOG_I(kTag, "DLSS model preset -> %s (live, epoch %u)", dlss_preset_label(static_cast<sl::DLSSPreset>(p)), epoch);
}
std::string dlss_preset_current() { return dlss_preset_label(dlss_preset_now()); }

DlssModelReport dlss_model_report() {
    const DlssHintPreset requested = dlss_requested_hint();
    const int mode_value = g_win_active_mode.load(std::memory_order_relaxed);
    const bool has_mode = mode_value >= 0 && mode_value < kDlssQualityModeCount;
    const DlssQualityMode mode = has_mode ? static_cast<DlssQualityMode>(mode_value) : DlssQualityMode::Quality;
    const std::string runtime = std::string("Streamline ") + std::to_string(SL_VERSION_MAJOR) + "." + std::to_string(SL_VERSION_MINOR) + "." +
                                std::to_string(SL_VERSION_PATCH);
    return dlss_model_report_for(requested, has_mode, mode, dlss_allow_lm_all_modes(), runtime, {});
}

void temporal_dlss_network_finalized(uint32_t) {}

bool temporal_dlss_available() {
    const std::wstring dir = sl_dir();
    return exists(dir + L"sl.interposer.dll") && exists(dir + L"sl.dlss.dll") && exists(dir + L"nvngx_dlss.dll");
}
bool temporal_dlss_started() { return sl_state().started; }

// The NVN2 DLSS API's host upscaler (src/gfx/nvn/api_dlss_replay.cpp) wants Streamline with [dlss] upscaler = dlss, and with auto when the
// DLLs are there.
static bool nvn_dlss_wants_streamline() {
    std::string u = config_get_str("dlss", "upscaler", "taau");
    for (char& c : u) c = static_cast<char>(std::tolower(static_cast<unsigned char>(c)));
    return u == "dlss" || (u == "auto" && temporal_dlss_available()) || framegen_dlss();
}

void* streamline_proc(const char* name) {
    Sl& s = sl_state();
    return s.started && s.mod ? reinterpret_cast<void*>(GetProcAddress(s.mod, name)) : nullptr;
}

PFN_vkGetInstanceProcAddr streamline_preinit() {
    const UpscaleMode m = settings().upscale.mode;
    if (m != UpscaleMode::Dlss && m != UpscaleMode::Dlaa && !nvn_dlss_wants_streamline()) return nullptr;
    Sl& s = sl_state();
    const std::wstring dir = sl_dir();
    const std::wstring dll = dir + L"sl.interposer.dll";
    if (!exists(dll)) {
        NXLOG_W(kTag, "DLSS selected but %s is missing: put the Streamline DLLs (sl.interposer.dll, sl.common.dll, sl.dlss.dll, nvngx_dlss.dll) there (the "
                      "release package uses upscalers\\streamline) or name their folder in [upscale] dlss_dll", narrow(dll).c_str());
        return nullptr;
    }
    if (!sl::security::verifyEmbeddedSignature(dll.c_str())) {
        NXLOG_E(kTag, "%s has no valid NVIDIA signature: not loaded", narrow(dll).c_str());
        return nullptr;
    }
    s.mod = LoadLibraryW(dll.c_str());
    if (!s.mod) {
        NXLOG_E(kTag, "LoadLibrary(%s) failed (error %lu)", narrow(dll).c_str(), GetLastError());
        return nullptr;
    }
    auto get = [&](const char* n) { return reinterpret_cast<void*>(GetProcAddress(s.mod, n)); };
    s.init = reinterpret_cast<PFun_slInit*>(get("slInit"));
    s.supported = reinterpret_cast<PFun_slIsFeatureSupported*>(get("slIsFeatureSupported"));
    s.token = reinterpret_cast<PFun_slGetNewFrameToken*>(get("slGetNewFrameToken"));
    s.constants = reinterpret_cast<PFun_slSetConstants*>(get("slSetConstants"));
    s.tag = reinterpret_cast<PFun_slSetTagForFrame*>(get("slSetTagForFrame"));
    s.evaluate = reinterpret_cast<PFun_slEvaluateFeature*>(get("slEvaluateFeature"));
    s.feature_fn = reinterpret_cast<PFun_slGetFeatureFunction*>(get("slGetFeatureFunction"));
    auto gipa = reinterpret_cast<PFN_vkGetInstanceProcAddr>(get("vkGetInstanceProcAddr"));
    if (!s.init || !s.supported || !s.token || !s.constants || !s.tag || !s.evaluate || !s.feature_fn || !gipa) {
        NXLOG_E(kTag, "sl.interposer.dll lacks the Streamline API");
        return nullptr;
    }
    static const wchar_t* paths[1];
    static std::wstring plugin_dir;
    plugin_dir = dir;
    paths[0] = plugin_dir.c_str();
    static const sl::Feature features[] = {sl::kFeatureDLSS, sl::kFeatureDLSS_G, sl::kFeatureReflex, sl::kFeaturePCL};
    bool fg = framegen_dlss();
    if (fg && !(exists(dir + L"sl.dlss_g.dll") && exists(dir + L"sl.reflex.dll") && exists(dir + L"sl.pcl.dll") && exists(dir + L"nvngx_dlssg.dll")))
    {
        NXLOG_W(kTag, "DLSS-G off: required frame generation DLLs missing in %s; using ordinary presentation", narrow(dir).c_str());
        fg = false;
    }
    sl::Preferences pref;
    pref.showConsole = false;
    pref.logLevel = config_get_bool("dlss", "verbose", false) ? sl::LogLevel::eVerbose : sl::LogLevel::eDefault;
    pref.pathsToPlugins = paths;
    pref.numPathsToPlugins = 1;
    pref.pathToLogsAndData = nullptr;
    pref.logMessageCallback = &on_log;
    // no over-the-air downloads; the host restores no command buffer state (the replay rebinds everything after the evaluation)
    pref.flags = sl::PreferenceFlags::eDisableCLStateTracking | sl::PreferenceFlags::eUseFrameBasedResourceTagging;
    pref.featuresToLoad = features;
    pref.numFeaturesToLoad = fg ? 4 : 1;
    pref.engine = sl::EngineType::eCustom;
    pref.engineVersion = "1.0";
    pref.projectId = "5a1f0c2e-8f3b-4e61-9d4c-7b2e6a90c3d5";
    pref.renderAPI = sl::RenderAPI::eVulkan;
    const sl::Result r = s.init(pref, sl::kSDKVersion);
    if (r != sl::Result::eOk) {
        NXLOG_E(kTag, "slInit failed (%d): DLSS off", static_cast<int>(r));
        return nullptr;
    }
    s.started = true;
    s.framegen = fg;
    NXLOG_I(kTag, "Streamline %d.%d.%d started from %s: the Vulkan instance and device are created through it", SL_VERSION_MAJOR, SL_VERSION_MINOR,
            SL_VERSION_PATCH, narrow(dir).c_str());
    return gipa;
}

bool streamline_framegen_available() { return sl_state().started && sl_state().framegen; }

void streamline_check_framegen(VkPhysicalDevice physical) {
    Sl& s = sl_state();
    if (!s.started || !s.framegen) return;
    sl::AdapterInfo ai;
    ai.vkPhysicalDevice = reinterpret_cast<void*>(physical);
    const sl::Result r = s.supported(sl::kFeatureDLSS_G, ai);
    if (r == sl::Result::eOk) return;
    NXLOG_W(kTag, "DLSS-G unavailable (slIsFeatureSupported %d)%s: using ordinary presentation", static_cast<int>(r),
            r == sl::Result::eErrorOSDisabledHWS ? "; enable Windows hardware-accelerated GPU scheduling (HAGS) and restart Windows" :
            "; check GPU/driver, Windows HAGS and Streamline logs");
    auto unload = reinterpret_cast<PFun_slSetFeatureLoaded*>(streamline_proc("slSetFeatureLoaded"));
    auto is_loaded = reinterpret_cast<PFun_slIsFeatureLoaded*>(streamline_proc("slIsFeatureLoaded"));
    bool loaded = true;
    if (is_loaded) is_loaded(sl::kFeatureDLSS_G, loaded);
    if (loaded && unload) {
        const sl::Result u = unload(sl::kFeatureDLSS_G, false);
        if (u != sl::Result::eOk) NXLOG_W(kTag, "could not unload unsupported DLSS-G (%d)", static_cast<int>(u));
    }
    s.framegen = false;
}

void streamline_shutdown() {
    Sl& s = sl_state();
    if (!s.started) return;
    auto shutdown = reinterpret_cast<PFun_slShutdown*>(streamline_proc("slShutdown"));
    if (shutdown) {
        const sl::Result r = shutdown();
        if (r != sl::Result::eOk) NXLOG_W(kTag, "slShutdown failed (%d)", static_cast<int>(r));
        else NXLOG_I(kTag, "Streamline shut down");
    }
    s.started = s.framegen = false;
    // Vulkan dispatch pointers still refer into the interposer until instance destruction.
}

TemporalBackend* temporal_dlss(void* gfx_device, bool dlaa) {
    static Dlss* inst = nullptr;
    static bool tried = false;
    Sl& s = sl_state();
    if (!tried && gfx_device) {
        tried = true;
        if (!s.started) {
            NXLOG_W(kTag, "DLSS needs Streamline from the start: choose DLSS or DLAA ([upscale] mode, or [dlss] upscaler for the NVN2 DLSS API) and restart (the DLLs must be in upscalers\\streamline next to the executable or in [upscale] dlss_dll)");
            return nullptr;
        }
        gfx::Device& dev = *static_cast<gfx::Device*>(gfx_device);
        sl::AdapterInfo ai;
        ai.vkPhysicalDevice = reinterpret_cast<void*>(dev.physical());
        const sl::Result sup = s.supported(sl::kFeatureDLSS, ai);
        if (sup != sl::Result::eOk) {
            NXLOG_W(kTag, "DLSS is not supported on this GPU / driver (slIsFeatureSupported %d)", static_cast<int>(sup));
            return nullptr;
        }
        if (s.feature_fn(sl::kFeatureDLSS, "slDLSSSetOptions", reinterpret_cast<void*&>(s.set_options)) != sl::Result::eOk || !s.set_options ||
            s.feature_fn(sl::kFeatureDLSS, "slDLSSGetOptimalSettings", reinterpret_cast<void*&>(s.optimal)) != sl::Result::eOk) {
            NXLOG_E(kTag, "the DLSS plugin functions are missing");
            return nullptr;
        }
        inst = new Dlss(dev);
        NXLOG_I(kTag, "DLSS available");
    }
    if (inst) inst->set_dlaa(dlaa);
    return inst;
}

}  // namespace nxrt::extras
#endif  // _WIN32
