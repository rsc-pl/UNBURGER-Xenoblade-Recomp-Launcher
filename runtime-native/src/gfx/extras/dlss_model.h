// SPDX-License-Identifier: GPL-3.0-or-later
// DLSS model-hint selection, runtime-line capture and status formatting shared by the native NGX and Windows Streamline
// paths. The preset and quality-mode values match nvsdk_ngx_defs.h and sl_dlss.h; temporal_dlss.cpp checks the numeric
// correspondence with the SDK enums at compile time. Pure and header-only so the rules are tested without a GPU.
#pragma once
#include <algorithm>
#include <cctype>
#include <cstdint>
#include <string>
#include <vector>

namespace nxrt::extras {

enum class DlssHintPreset : uint32_t {
    Default = 0,
    J = 10,
    K = 11,
    L = 12,
    M = 13,
};

enum class DlssQualityMode : uint32_t {
    Performance = 0,
    Balanced = 1,
    Quality = 2,
    UltraPerformance = 3,
    UltraQuality = 4,
    DLAA = 5,
};

constexpr int kDlssQualityModeCount = 6;
constexpr DlssQualityMode kDlssQualityModes[kDlssQualityModeCount] = {
    DlssQualityMode::DLAA,     DlssQualityMode::Quality,         DlssQualityMode::Balanced,
    DlssQualityMode::Performance, DlssQualityMode::UltraPerformance, DlssQualityMode::UltraQuality,
};

inline std::string dlss_trim(const std::string& s) {
    size_t a = 0, b = s.size();
    while (a < b && std::isspace(static_cast<unsigned char>(s[a]))) ++a;
    while (b > a && std::isspace(static_cast<unsigned char>(s[b - 1]))) --b;
    return s.substr(a, b - a);
}

inline std::string dlss_upper(std::string s) {
    for (char& c : s) c = static_cast<char>(std::toupper(static_cast<unsigned char>(c)));
    return s;
}

// "auto" is an alias of the persisted "default"; an unknown value falls back to Default.
inline DlssHintPreset parse_dlss_preset_hint(const char* raw) {
    const std::string v = dlss_upper(dlss_trim(raw ? raw : ""));
    if (v == "J") return DlssHintPreset::J;
    if (v == "K") return DlssHintPreset::K;
    if (v == "L") return DlssHintPreset::L;
    if (v == "M") return DlssHintPreset::M;
    return DlssHintPreset::Default;
}

inline const char* dlss_preset_label(DlssHintPreset p) {
    switch (p) {
        case DlssHintPreset::J: return "J";
        case DlssHintPreset::K: return "K";
        case DlssHintPreset::L: return "L";
        case DlssHintPreset::M: return "M";
        default: return "default";
    }
}

inline const char* dlss_mode_label(DlssQualityMode m) {
    switch (m) {
        case DlssQualityMode::Performance: return "Performance";
        case DlssQualityMode::Balanced: return "Balanced";
        case DlssQualityMode::Quality: return "Quality";
        case DlssQualityMode::UltraPerformance: return "Ultra Performance";
        case DlssQualityMode::UltraQuality: return "Ultra Quality";
        case DlssQualityMode::DLAA: return "DLAA";
        default: return "?";
    }
}

// Documented matrix: J and K apply to every mode; L only to Ultra Performance and M only to Performance.
// The wider project history applied L and M to both Performance and Ultra Performance; allow_lm_all_modes keeps
// that choice behind an explicit switch.
inline DlssHintPreset dlss_effective_preset(DlssHintPreset requested, DlssQualityMode mode, bool allow_lm_all_modes = false) {
    if (requested == DlssHintPreset::J || requested == DlssHintPreset::K || requested == DlssHintPreset::Default)
        return requested;
    if (allow_lm_all_modes)
        return (mode == DlssQualityMode::Performance || mode == DlssQualityMode::UltraPerformance) ? requested
                                                                                                  : DlssHintPreset::Default;
    if (requested == DlssHintPreset::L) return mode == DlssQualityMode::UltraPerformance ? requested : DlssHintPreset::Default;
    if (requested == DlssHintPreset::M) return mode == DlssQualityMode::Performance ? requested : DlssHintPreset::Default;
    return DlssHintPreset::Default;
}

inline std::string dlss_hint_table_text(DlssHintPreset requested, bool allow_lm_all_modes = false) {
    std::string out;
    for (int i = 0; i < kDlssQualityModeCount; ++i) {
        const DlssQualityMode m = kDlssQualityModes[i];
        if (!out.empty()) out += ',';
        out += dlss_mode_label(m);
        out += '=';
        out += dlss_preset_label(dlss_effective_preset(requested, m, allow_lm_all_modes));
    }
    return out;
}

inline std::string dlss_feature_log_text(DlssHintPreset requested, DlssQualityMode mode, bool allow_lm_all_modes = false) {
    return std::string("mode ") + dlss_mode_label(mode) + ", requested " + dlss_preset_label(requested) +
           ", effective " + dlss_preset_label(dlss_effective_preset(requested, mode, allow_lm_all_modes)) +
           ", preset-table " + dlss_hint_table_text(requested, allow_lm_all_modes);
}

inline bool dlss_history_reset(bool explicit_reset, bool initialized_history, bool last_evaluated_this_slot) {
    return explicit_reset || !initialized_history || !last_evaluated_this_slot;
}

// ---- NGX runtime model lines ---------------------------------------------------------------------------------------------------
// Only the strings observed from the pinned 310.9.16 runtime are recognised. A caller must report "unconfirmed" when no
// recognised line was captured; requested and effective hint values are reported separately.
struct DlssRuntimeModelLine {
    std::string kind;
    std::string requested;
    std::string effective;
    std::string overridden;
};

struct DlssRuntimeCapture {
    bool confirmed = false;
    bool conflict = false;
    std::string actual;
    std::string runtime_requested;
    std::string overridden = "unknown";
    std::string reason = "no_runtime_line";
};

inline std::string dlss_token_after(const std::string& line, size_t pos) {
    while (pos < line.size() && std::isspace(static_cast<unsigned char>(line[pos]))) ++pos;
    size_t end = pos;
    while (end < line.size() && !std::isspace(static_cast<unsigned char>(line[end])) && line[end] != ',') ++end;
    return line.substr(pos, end - pos);
}

inline bool dlss_contains(const std::string& line, const char* needle, size_t* at = nullptr) {
    const size_t p = line.find(needle);
    if (p == std::string::npos) return false;
    if (at) *at = p;
    return true;
}

inline bool parse_dlss_runtime_model_line(const std::string& line, DlssRuntimeModelLine* out) {
    if (!out) return false;
    size_t at = 0;
    if (dlss_contains(line, "App hint Preset", &at) && line.find("is not available", at) != std::string::npos) {
        const std::string requested = dlss_token_after(line, at + std::string("App hint Preset").size());
        const size_t tail = line.find("using title default Preset", at);
        if (!requested.empty() && tail != std::string::npos) {
            *out = {"app_hint_unavailable", requested, dlss_token_after(line, tail + std::string("using title default Preset").size()), ""};
            return true;
        }
    }
    if (dlss_contains(line, "Unspecified or Overridden", &at)) {
        const size_t tail = line.find("using title default Preset", at);
        if (tail != std::string::npos) {
            *out = {"unspecified", "", dlss_token_after(line, tail + std::string("using title default Preset").size()), "default"};
            return true;
        }
    }
    if (dlss_contains(line, "Using Default Overriden Preset", &at) ||
        dlss_contains(line, "Using Default Overridden Preset", &at)) {
        const size_t start = line.find("Preset", at) + std::string("Preset").size();
        const std::string value = dlss_token_after(line, start);
        if (!value.empty()) {
            *out = {"default_overridden", "", value, "default"};
            return true;
        }
    }
    if (dlss_contains(line, "Using DRS Overridden Preset", &at)) {
        const size_t start = at + std::string("Using DRS Overridden Preset").size();
        const std::string value = dlss_token_after(line, start);
        if (!value.empty()) {
            *out = {"drs_override", "", value, "drs"};
            return true;
        }
    }
    if (dlss_contains(line, "Using App hint Preset", &at)) {
        const size_t start = at + std::string("Using App hint Preset").size();
        const std::string value = dlss_token_after(line, start);
        if (!value.empty()) {
            *out = {"app_hint", "", value, ""};
            return true;
        }
    }
    if (dlss_contains(line, "Render Preset:", &at)) {
        const std::string value = dlss_token_after(line, at + std::string("Render Preset:").size());
        if (!value.empty()) {
            *out = {"render_preset", "", value, ""};
            return true;
        }
    }
    return false;
}

inline DlssRuntimeCapture summarize_dlss_runtime_capture(const std::vector<std::string>& lines) {
    DlssRuntimeCapture cap;
    std::vector<DlssRuntimeModelLine> entries;
    for (const std::string& line : lines) {
        DlssRuntimeModelLine parsed;
        if (parse_dlss_runtime_model_line(line, &parsed)) entries.push_back(parsed);
    }
    if (entries.empty()) return cap;
    std::string actual = entries.front().effective;
    for (const DlssRuntimeModelLine& e : entries) {
        if (e.effective != actual) {
            cap.conflict = true;
            cap.reason = "conflicting_runtime_lines";
            cap.overridden = "unknown";
            return cap;
        }
        if (e.kind == "app_hint_unavailable") cap.runtime_requested = e.requested;
    }
    cap.confirmed = true;
    cap.actual = actual;
    cap.reason = "ok";
    cap.overridden = "none";
    for (const DlssRuntimeModelLine& e : entries) {
        if (e.kind == "drs_override") cap.overridden = "drs";
        else if ((e.kind == "default_overridden" || e.kind == "unspecified") && cap.overridden != "drs") cap.overridden = "default";
    }
    return cap;
}

struct DlssModelReport {
    std::string requested;
    std::string effective;
    std::string mode;
    std::string runtime;
    std::string actual;
    std::string overridden;
    bool actual_confirmed = false;
};

inline DlssModelReport dlss_model_report_for(DlssHintPreset requested, bool has_mode, DlssQualityMode mode,
                                             bool allow_lm_all_modes, const std::string& runtime,
                                             const std::vector<std::string>& runtime_lines) {
    DlssModelReport r;
    r.requested = dlss_preset_label(requested);
    r.mode = has_mode ? dlss_mode_label(mode) : "";
    r.effective = has_mode ? dlss_preset_label(dlss_effective_preset(requested, mode, allow_lm_all_modes)) : "unknown";
    r.runtime = runtime.empty() ? "unknown" : runtime;
    const DlssRuntimeCapture cap = summarize_dlss_runtime_capture(runtime_lines);
    r.actual = cap.confirmed ? cap.actual : "unconfirmed";
    r.overridden = cap.confirmed ? cap.overridden : "unknown";
    r.actual_confirmed = cap.confirmed;
    return r;
}

inline std::string dlss_status_text(const char* state, const std::string& detail, const DlssModelReport* report) {
    std::string out = std::string("state=") + (state ? state : "") + "\n";
    if (!detail.empty()) out += "detail=" + detail + "\n";
    if (report) {
        if (!report->requested.empty()) out += "requested_model=" + report->requested + "\n";
        if (!report->effective.empty()) out += "effective_model=" + report->effective + "\n";
        if (!report->mode.empty()) out += "mode=" + report->mode + "\n";
        if (!report->runtime.empty()) out += "runtime=" + report->runtime + "\n";
        if (!report->actual.empty()) out += "actual_model=" + report->actual + "\n";
        if (!report->overridden.empty()) out += "overridden=" + report->overridden + "\n";
    }
    return out;
}

inline std::string dlss_runtime_version_from_name(const std::string& filename) {
    const std::string prefix = "libnvidia-ngx-dlss.so.";
    if (filename.rfind(prefix, 0) != 0) return "unknown";
    const std::string v = filename.substr(prefix.size());
    if (v.empty()) return "unknown";
    for (char c : v)
        if (!std::isdigit(static_cast<unsigned char>(c)) && c != '.') return "unknown";
    return v;
}

}  // namespace nxrt::extras
