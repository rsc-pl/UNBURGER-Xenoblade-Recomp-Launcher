// SPDX-License-Identifier: GPL-3.0-or-later
// The runtime's own interface language (nxrt/ui_language.h): controls.ini [fps] menu_lang, the F1
// overlay setting, else the host display language. It never reads or changes the title's
// [system] language slot, so UNBURGER's required Japanese slot no longer forces Japanese chrome.
//
// The accessor runs in per-frame HUD code (the navigation overlay resolves its strings every draw),
// so the answer is cached: the ini is read once, then served from memory while a metadata stamp
// (last-write time, inode-change time, size and attributes) is unchanged. The stamp is re-checked
// at most every kRevalidateMsDefault, so a menu-language change stays live without a content read
// per frame. invalidate() forces the next call to revalidate at once.
#include "nxrt/ui_language.h"

#include <algorithm>
#include <cctype>
#include <chrono>
#include <cstdint>
#include <filesystem>
#include <mutex>
#include <string>
#include <system_error>
#include <vector>

#include "nxrt/config.h"

#ifdef _WIN32
#include <windows.h>
#else
#include "nxrt/win_compat.h"
#endif

namespace nxrt::ui {
namespace {

// How long a cached answer is trusted before the file stamp is looked at again. One metadata
// query per 100 ms is negligible; the ini itself is only read when the stamp actually changes.
constexpr uint64_t kRevalidateMsDefault = 100;

struct Stamp {
    bool valid = false;        // the controls file existed
    uint64_t modified = 0;     // last-write time, 100 ns units since 1601
    uint64_t changed = 0;      // inode-change time (ctime; on Windows the creation time)
    uint64_t size = 0;
    uint32_t attrs = 0;
};

struct Snapshot {
    std::string code;          // normalized [fps] menu_lang: "en", "zh" or ""
    services::Language language = services::Language::AmericanEnglish;
    EnglishTerminology terminology = EnglishTerminology::Standard;
};

std::mutex g_mu;
bool g_have = false;
std::string g_controls;        // [play] controls as it was when the cache was filled
Snapshot g_answer;
Stamp g_stamp;
uint64_t g_checked_ms = 0;     // steady clock of the last validation
uint64_t g_revalidate_ms = kRevalidateMsDefault;   // tests shorten this through set_revalidate_ms()
CacheStats g_stats;

std::string lower_trim(std::string s) {
    while (!s.empty() && std::isspace(static_cast<unsigned char>(s.front()))) s.erase(s.begin());
    while (!s.empty() && std::isspace(static_cast<unsigned char>(s.back()))) s.pop_back();
    for (char& c : s) c = static_cast<char>(std::tolower(static_cast<unsigned char>(c)));
    return s;
}

uint64_t steady_ms() {
    using namespace std::chrono;
    return static_cast<uint64_t>(duration_cast<milliseconds>(steady_clock::now().time_since_epoch()).count());
}

uint64_t filetime_100ns(const FILETIME& ft) {
    return (static_cast<uint64_t>(ft.dwHighDateTime) << 32) | static_cast<uint64_t>(ft.dwLowDateTime);
}

std::string controls_path() { return config_get_str("play", "controls", "controls.ini"); }

bool full_path(const std::string& rel, std::string& out) {
    char buf[MAX_PATH];
    if (!GetFullPathNameA(rel.c_str(), MAX_PATH, buf, nullptr)) return false;
    out.assign(buf);
    return true;
}

// The controls file's identity without reading a byte of it. A missing file is a state worth
// caching too: an absent controls.ini must not turn into one stat per frame either.
Stamp stamp_of(const std::string& full) {
    Stamp s;
    if (full.empty()) return s;
    WIN32_FILE_ATTRIBUTE_DATA d{};
    if (!GetFileAttributesExA(full.c_str(), GetFileExInfoStandard, &d)) return s;
    s.valid = true;
    s.modified = filetime_100ns(d.ftLastWriteTime);
    s.changed = filetime_100ns(d.ftCreationTime);
    s.size = (static_cast<uint64_t>(d.nFileSizeHigh) << 32) | d.nFileSizeLow;
    s.attrs = d.dwFileAttributes;
    return s;
}

bool same(const Stamp& a, const Stamp& b) {
    return a.valid == b.valid && a.modified == b.modified && a.changed == b.changed && a.size == b.size &&
           a.attrs == b.attrs;
}

// controls.ini [fps] menu_lang, normalized to "en" / "zh", or "" when the key is absent or names
// something the F1 menu does not offer. The file is the same one play_config.cpp reads and writes;
// reading it here keeps the accessor usable before (and independently of) the play settings load.
std::string read_menu_lang(const std::string& full) {
    char buf[32] = {};
    GetPrivateProfileStringA("fps", "menu_lang", "", buf, sizeof buf, full.c_str());
    const std::string v = lower_trim(buf);
    if (v == "en" || v == "english") return "en";
    if (v == "zh" || v == "zh-hans" || v == "chinese" || v == "simplifiedchinese") return "zh";
    return {};
}

// A comma-separated [mods] list, trimmed exactly as fs_romfs reads it. The same text decides which
// folders that code applies, so the terminology answer follows the files the game actually sees.
std::vector<std::string> config_name_list(const char* key) {
    std::vector<std::string> out;
    const std::string s = config_get_str("mods", key, "");
    size_t i = 0;
    while (i < s.size()) {
        const size_t comma = s.find(',', i);
        const size_t end = comma == std::string::npos ? s.size() : comma;
        const std::string item = s.substr(i, end - i);
        const size_t a = item.find_first_not_of(" \t");
        const size_t b = item.find_last_not_of(" \t");
        if (a != std::string::npos) out.push_back(item.substr(a, b - a + 1));
        i = end + 1;
    }
    return out;
}

bool name_is(const std::string& a, const char* b) {
    size_t i = 0;
    for (; i < a.size() && b[i]; ++i) {
        if (std::tolower(static_cast<unsigned char>(a[i])) != std::tolower(static_cast<unsigned char>(b[i]))) return false;
    }
    return i == a.size() && b[i] == '\0';
}

bool list_holds(const std::vector<std::string>& list, const char* name) {
    return std::any_of(list.begin(), list.end(), [name](const std::string& v) { return name_is(v, name); });
}

// The launcher can also write a whole-set flag instead of a name list; while it is set, Setup has
// not rebuilt any pending code patch yet and nothing selected there is effective.
bool pending_all() {
    const std::string v = lower_trim(config_get_str("mods", "pending_rebuild", ""));
    return v == "1" || v == "true" || v == "yes";
}

bool has_dir(const std::filesystem::path& p, std::error_code& ec) {
    return std::filesystem::is_directory(p, ec) && !ec;
}

// Whether a mod folder supplies a romfs tree in one of the layouts fs_romfs accepts. A folder with
// the right name but no files would be skipped by that code, so it does not select terminology.
bool has_romfs(const std::filesystem::path& mod) {
    std::error_code ec;
    if (has_dir(mod / "romfs", ec)) return true;
    for (const char* base : {"atmosphere/contents", "contents"}) {
        const std::filesystem::path dir = mod / base;
        if (!has_dir(dir, ec)) continue;
        for (std::filesystem::directory_iterator it(dir, ec), end; !ec && it != end; it.increment(ec)) {
            if (!it->is_directory(ec)) continue;
            if (has_dir(it->path() / "romfs", ec)) return true;
        }
        ec.clear();
    }
    // A single <16-hex title id>/romfs folder carries no extra semantics for this check.
    for (std::filesystem::directory_iterator it(mod, ec), end; !ec && it != end; it.increment(ec)) {
        if (!it->is_directory(ec)) continue;
        if (has_dir(it->path() / "romfs", ec)) return true;
    }
    return false;
}

// The effective applied translation at this launch: the UNBURGER mod folder is present, enabled and
// has files to apply. [mods] disabled and [mods] pending_rebuild are the two states in which
// fs_romfs leaves a folder out; pending_rebuild is how the launcher holds a just-selected mod until
// Setup has rebuilt the code patches, so terminology cannot move ahead of the applied state. The
// whole-set pending_rebuild value ("1") holds every mod, not only one named folder.
bool unburger_effective() {
    const std::string dir_s = config_get_str("fs", "mods", "mods");
    if (dir_s.empty()) return false;
    std::error_code ec;
    const std::filesystem::path dir(dir_s);
    if (!has_dir(dir, ec)) return false;
    if (pending_all()) return false;
    if (list_holds(config_name_list("disabled"), "UNBURGER")) return false;
    if (list_holds(config_name_list("pending_rebuild"), "UNBURGER")) return false;
    for (std::filesystem::directory_iterator it(dir, ec), end; !ec && it != end; it.increment(ec)) {
        if (!it->is_directory(ec)) continue;
        std::string name;
#ifdef _WIN32
        const std::wstring wname = it->path().filename().wstring();
        name.assign(wname.begin(), wname.end());   // the mod folder names are ASCII
#else
        name = it->path().filename().string();
#endif
        if (name_is(name, "UNBURGER") && has_romfs(it->path())) return true;
    }
    return false;
}

EnglishTerminology detect_terminology() {
    const std::string forced = lower_trim(config_get_str("ui", "terminology", ""));
    if (forced == "unburger" || forced == "ub" || forced == "unburger-english") return EnglishTerminology::Unburger;
    if (forced == "standard" || forced == "official" || forced == "stock" || forced == "none")
        return EnglishTerminology::Standard;
    return unburger_effective() ? EnglishTerminology::Unburger : EnglishTerminology::Standard;
}

// The languages the chrome tables actually ship (the NavStrings tables in the upstream overlay).
// Everything else - Dutch, Portuguese, Brazilian Portuguese, Russian, any future id - resolves to
// American English here, so no consumer needs a default of its own and the accessor never hands
// out a language it cannot draw.
services::Language clamp_chrome(services::Language l) {
    using L = services::Language;
    switch (l) {
    case L::Japanese:
    case L::SimplifiedChinese:
    case L::TraditionalChinese:
    case L::Chinese:              // generic Chinese: the chrome draws it with the traditional table
    case L::Taiwanese:
    case L::Korean:
    case L::French:
    case L::CanadianFrench:
    case L::German:
    case L::Italian:
    case L::Spanish:
    case L::LatinAmericanSpanish:
    case L::AmericanEnglish:
    case L::BritishEnglish:       // an English variant the chrome draws with kNavEn
        return l;
    default:
        return L::AmericanEnglish;
    }
}

// Fills the cache from the file (one open) and records the stamp it was read at. Caller holds g_mu.
void rebuild(const std::string& controls, const std::string& full) {
    g_controls = controls;
    g_answer.code = full.empty() ? std::string() : read_menu_lang(full);
    if (g_answer.code == "en")
        g_answer.language = services::Language::AmericanEnglish;
    else if (g_answer.code == "zh")
        g_answer.language = services::Language::SimplifiedChinese;
    else
        g_answer.language = clamp_chrome(services::host_language());   // unset: the OS language, never the game slot
    g_answer.terminology = detect_terminology();                       // independent of menu_lang and the game slot
    g_stamp = stamp_of(full);
    g_checked_ms = steady_ms();
    g_have = true;
    ++g_stats.file_reads;
}

// The cached answer, revalidated at most once per g_revalidate_ms. Caller holds g_mu.
//
// The hot path (every per-frame caller in the common case) is a clock read and a comparison, then
// the cached answer: no config lookup, no getcwd, no metadata query, no file open. Only when the
// revalidation window has elapsed does the code look at [play] controls and the file stamp, and
// only a *changed* stamp re-reads the ini. A menu-language change (or a controls.ini path change)
// is therefore visible within g_revalidate_ms, without a read per frame.
const Snapshot& current() {
    const uint64_t now = steady_ms();
    if (g_have && now - g_checked_ms < g_revalidate_ms) {
        ++g_stats.hits;
        return g_answer;
    }
    std::string full;
    const std::string controls = controls_path();
    full_path(controls, full);
    if (!g_have || controls != g_controls) {
        rebuild(controls, full);   // first use, or [play] controls now names another file
        return g_answer;
    }
    ++g_stats.stamp_checks;
    if (!same(stamp_of(full), g_stamp)) {
        rebuild(controls, full);   // changed: the only path that opens the file again
    } else {
        g_checked_ms = now;
        ++g_stats.hits;
    }
    return g_answer;
}

}  // namespace

std::string configured_code() {
    std::lock_guard<std::mutex> g(g_mu);
    return current().code;
}

services::Language language() {
    std::lock_guard<std::mutex> g(g_mu);
    return current().language;
}

EnglishTerminology english_terminology() {
    std::lock_guard<std::mutex> g(g_mu);
    return current().terminology;
}

void invalidate() {
    std::lock_guard<std::mutex> g(g_mu);
    g_have = false;
    g_checked_ms = 0;
}

CacheStats cache_stats() {
    std::lock_guard<std::mutex> g(g_mu);
    return g_stats;
}

void reset_cache_stats() {
    std::lock_guard<std::mutex> g(g_mu);
    g_stats = CacheStats{};
}

void set_revalidate_ms(uint64_t ms) {
    std::lock_guard<std::mutex> g(g_mu);
    g_revalidate_ms = ms;
}

uint64_t revalidate_ms() {
    std::lock_guard<std::mutex> g(g_mu);
    return g_revalidate_ms;
}

}  // namespace nxrt::ui
