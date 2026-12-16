// SPDX-License-Identifier: GPL-3.0-or-later
// DLSS model hints, reporting and shared sampler tuning rules, without a GPU or NGX runtime.
#include <cmath>
#include <string>
#include <vector>

#include "test_framework.h"

#include "extras/dlss_model.h"
#include "extras/temporal.h"
#include "nxrt/gfx_tuning.h"

NXTEST_GROUP(gfx_dlss_model)

using nxrt::extras::DlssHintPreset;
using nxrt::extras::DlssQualityMode;

namespace {

bool near(float a, float b, float eps = 1e-5f) { return std::fabs(a - b) <= eps; }

}  // namespace

NXTEST(preset_parse_and_effective_matrix) {
    using nxrt::extras::parse_dlss_preset_hint;
    CHECK(parse_dlss_preset_hint(nullptr) == DlssHintPreset::Default);
    CHECK(parse_dlss_preset_hint("") == DlssHintPreset::Default);
    CHECK(parse_dlss_preset_hint("auto") == DlssHintPreset::Default);
    CHECK(parse_dlss_preset_hint("AUTO") == DlssHintPreset::Default);
    CHECK(parse_dlss_preset_hint("default") == DlssHintPreset::Default);
    CHECK(parse_dlss_preset_hint(" k ") == DlssHintPreset::K);
    CHECK(parse_dlss_preset_hint("m") == DlssHintPreset::M);
    CHECK(parse_dlss_preset_hint("N") == DlssHintPreset::Default);
    CHECK(parse_dlss_preset_hint("bogus") == DlssHintPreset::Default);
    CHECK_EQ(static_cast<uint32_t>(DlssHintPreset::J), 10u);
    CHECK_EQ(static_cast<uint32_t>(DlssHintPreset::K), 11u);
    CHECK_EQ(static_cast<uint32_t>(DlssHintPreset::L), 12u);
    CHECK_EQ(static_cast<uint32_t>(DlssHintPreset::M), 13u);

    for (int i = 0; i < nxrt::extras::kDlssQualityModeCount; ++i) {
        const DlssQualityMode mode = nxrt::extras::kDlssQualityModes[i];
        CHECK(nxrt::extras::dlss_effective_preset(DlssHintPreset::J, mode) == DlssHintPreset::J);
        CHECK(nxrt::extras::dlss_effective_preset(DlssHintPreset::K, mode) == DlssHintPreset::K);
        CHECK(nxrt::extras::dlss_effective_preset(DlssHintPreset::Default, mode) == DlssHintPreset::Default);
    }
    CHECK(nxrt::extras::dlss_effective_preset(DlssHintPreset::L, DlssQualityMode::UltraPerformance) == DlssHintPreset::L);
    CHECK(nxrt::extras::dlss_effective_preset(DlssHintPreset::L, DlssQualityMode::Performance) == DlssHintPreset::Default);
    CHECK(nxrt::extras::dlss_effective_preset(DlssHintPreset::M, DlssQualityMode::Performance) == DlssHintPreset::M);
    CHECK(nxrt::extras::dlss_effective_preset(DlssHintPreset::M, DlssQualityMode::UltraPerformance) == DlssHintPreset::Default);
    CHECK(nxrt::extras::dlss_effective_preset(DlssHintPreset::M, DlssQualityMode::DLAA) == DlssHintPreset::Default);

    // Explicit wide mapping applies L/M to Performance and Ultra Performance only.
    CHECK(nxrt::extras::dlss_effective_preset(DlssHintPreset::L, DlssQualityMode::Performance, true) == DlssHintPreset::L);
    CHECK(nxrt::extras::dlss_effective_preset(DlssHintPreset::M, DlssQualityMode::UltraPerformance, true) == DlssHintPreset::M);
    CHECK(nxrt::extras::dlss_effective_preset(DlssHintPreset::L, DlssQualityMode::DLAA, true) == DlssHintPreset::Default);

    const std::string table = nxrt::extras::dlss_hint_table_text(DlssHintPreset::L);
    CHECK(table.find("DLAA=default") != std::string::npos);
    CHECK(table.find("Performance=default") != std::string::npos);
    CHECK(table.find("Ultra Performance=L") != std::string::npos);
    CHECK(table.find("Ultra Quality=default") != std::string::npos);
    CHECK_EQ(nxrt::extras::dlss_hint_table_text(DlssHintPreset::J).find("default"), std::string::npos);
    const std::string log = nxrt::extras::dlss_feature_log_text(DlssHintPreset::L, DlssQualityMode::Performance);
    CHECK(log.find("requested L") != std::string::npos);
    CHECK(log.find("effective default") != std::string::npos);
    CHECK(log.find("preset-table") != std::string::npos);
}

NXTEST(history_reset_rules) {
    CHECK(nxrt::extras::dlss_history_reset(false, false, true));
    CHECK(nxrt::extras::dlss_history_reset(false, true, false));
    CHECK(nxrt::extras::dlss_history_reset(true, true, true));
    CHECK(!nxrt::extras::dlss_history_reset(false, true, true));
}

NXTEST(runtime_lines_and_requested_effective_report) {
    using namespace nxrt::extras;
    DlssRuntimeModelLine line;
    REQUIRE(parse_dlss_runtime_model_line("Info: (DLSS) Render Preset: Preset_M", &line));
    CHECK(line.effective == "Preset_M");
    REQUIRE(parse_dlss_runtime_model_line("Info: (DLSS) Using DRS Overridden Preset Preset_L", &line));
    CHECK(line.effective == "Preset_L");
    CHECK(line.overridden == "drs");
    REQUIRE(parse_dlss_runtime_model_line("App hint Preset Preset_L is not available, using title default Preset Preset_K", &line));
    CHECK(line.requested == "Preset_L");
    CHECK(line.effective == "Preset_K");
    REQUIRE(parse_dlss_runtime_model_line("Using Default Overriden Preset Preset_K", &line));
    CHECK(line.overridden == "default");
    CHECK(!parse_dlss_runtime_model_line("some unrelated NGX message", &line));

    DlssRuntimeCapture cap = summarize_dlss_runtime_capture({"Render Preset: Preset_M", "Using App hint Preset Preset_M"});
    CHECK(cap.confirmed);
    CHECK(cap.actual == "Preset_M");
    CHECK(cap.overridden == "none");
    DlssRuntimeCapture none = summarize_dlss_runtime_capture({"nothing here"});
    CHECK(!none.confirmed);
    CHECK(none.reason == "no_runtime_line");
    DlssRuntimeCapture conflict = summarize_dlss_runtime_capture({"Render Preset: Preset_K", "Using DRS Overridden Preset Preset_M"});
    CHECK(!conflict.confirmed);
    CHECK(conflict.reason == "conflicting_runtime_lines");

    const DlssModelReport rep = dlss_model_report_for(DlssHintPreset::L, true, DlssQualityMode::Performance, false, "310.9.16",
                                                       {"Render Preset: Preset_K"});
    CHECK(rep.requested == "L");
    CHECK(rep.effective == "default");
    CHECK(rep.mode == "Performance");
    CHECK(rep.actual == "Preset_K");
    CHECK(rep.actual_confirmed);
    CHECK(rep.runtime == "310.9.16");
    CHECK(rep.overridden == "none");

    const DlssModelReport no_capture = dlss_model_report_for(DlssHintPreset::K, true, DlssQualityMode::Quality, false, "", {});
    CHECK(no_capture.requested == "K");
    CHECK(no_capture.effective == "K");
    CHECK(no_capture.actual == "unconfirmed");
    CHECK(!no_capture.actual_confirmed);
    CHECK(no_capture.overridden == "unknown");
    CHECK(no_capture.runtime == "unknown");

    const DlssModelReport drs = dlss_model_report_for(DlssHintPreset::M, true, DlssQualityMode::Performance, false, "310.9.16",
                                                      {"Using DRS Overridden Preset Preset_K"});
    CHECK(drs.effective == "M");
    CHECK(drs.actual == "Preset_K");
    CHECK(drs.overridden == "drs");

    const std::string status = dlss_status_text("active", "/runtime", &drs);
    CHECK(status.find("state=active\n") == 0);
    CHECK(status.find("detail=/runtime\n") != std::string::npos);
    CHECK(status.find("requested_model=M\n") != std::string::npos);
    CHECK(status.find("effective_model=M\n") != std::string::npos);
    CHECK(status.find("mode=Performance\n") != std::string::npos);
    CHECK(status.find("actual_model=Preset_K\n") != std::string::npos);
    CHECK(dlss_runtime_version_from_name("libnvidia-ngx-dlss.so.310.9.16") == "310.9.16");
    CHECK(dlss_runtime_version_from_name("not-a-library") == "unknown");
}

NXTEST(lod_bias_helper_and_device_clamp) {
    using namespace nxrt::gfx;
    CHECK(near(upscale_mip_bias(3840, 2160, 3840, 2160, UpscaleBackend::Dlss), -1.0f));
    CHECK(near(upscale_mip_bias(1920, 1080, 3840, 2160, UpscaleBackend::Dlss), -2.0f));
    CHECK(near(upscale_mip_bias(1920, 1080, 3840, 2160, UpscaleBackend::Taau), -1.0f));
    CHECK(near(upscale_mip_bias(2560, 1440, 3840, 2160, UpscaleBackend::Dlss), -1.5f));
    CHECK(near(upscale_mip_bias(480, 270, 3840, 2160, UpscaleBackend::Dlss), -3.0f));
    CHECK(near(upscale_mip_bias(1920, 1080, 3840, 2160, UpscaleBackend::Bilinear), 0.0f));
    CHECK(near(upscale_mip_bias(1920, 1080, 3840, 2160, UpscaleBackend::Off), 0.0f));
    CHECK(near(upscale_mip_bias(1920, 1080, 3840, 2160, UpscaleBackend::Dlss, false), 0.0f));
    CHECK(near(upscale_mip_bias(0, 0, 3840, 2160, UpscaleBackend::Dlss), 0.0f));

    bool clamped = false;
    CHECK(near(effective_lod_bias(-2.0f, -3.0f, 0.0f, 2.0f, &clamped), -2.0f));
    CHECK(clamped);
    CHECK(near(effective_lod_bias(-2.0f, -3.0f, 0.0f, 15.0f, &clamped), -5.0f));
    CHECK(!clamped);
    CHECK(near(effective_lod_bias(2.0f, 1.0f, 0.5f, 2.0f, &clamped), 2.0f));
    CHECK(clamped);
    CHECK(near(clamp_lod_bias(-7.0f, 2.0f), -2.0f));
    CHECK(near(clamp_lod_bias(7.0f, 2.0f), 2.0f));
}

NXTEST(temporal_inactive_path_clears_upscale_bias) {
    nxrt::gfx::tuning().upscale_lod_bias.store(-2.0f);
    const VkExtent2D extent{1920, 1080};
    const VkImageView view = VK_NULL_HANDLE;
    const VkImageView out = nxrt::extras::temporal_evaluate_as(nxrt::extras::UpscaleMode::Off, nullptr, VK_NULL_HANDLE, view, view,
                                                               VK_IMAGE_LAYOUT_UNDEFINED, extent, extent, false);
    CHECK(out == VK_NULL_HANDLE);
    CHECK(near(nxrt::gfx::tuning().upscale_lod_bias.load(), 0.0f));
}

NXTEST(anisotropy_scope_and_sampler_rules) {
    using namespace nxrt::gfx;
    CHECK(anisotropy_scope_allows(0, false));
    CHECK(!anisotropy_scope_allows(1, false));
    CHECK(anisotropy_scope_allows(1, true));
    CHECK(near(tuned_anisotropy(1.0f, 16.0f, true, 16.0f, 0), 16.0f));
    CHECK(near(tuned_anisotropy(1.0f, 16.0f, true, 16.0f, 1), 1.0f));
    CHECK(near(tuned_anisotropy(2.0f, 16.0f, true, 16.0f, 1), 16.0f));
    CHECK(near(tuned_anisotropy(16.0f, 4.0f, true, 16.0f, 0), 16.0f));
    CHECK(near(tuned_anisotropy(16.0f, 16.0f, true, 8.0f, 0), 8.0f));
    CHECK(near(tuned_anisotropy(1.0f, 16.0f, false, 16.0f, 0), 1.0f));
}
