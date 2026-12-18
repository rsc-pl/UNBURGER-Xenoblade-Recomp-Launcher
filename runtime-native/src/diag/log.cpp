// SPDX-License-Identifier: GPL-3.0-or-later
#include "nxrt/log.h"

#include "nxrt/config.h"
#include "nxrt/host_path.h"

#ifdef _WIN32
#include <windows.h>
#else
#include "nxrt/win_compat.h"
#endif

#include <algorithm>
#include <atomic>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <iterator>
#include <list>
#include <mutex>
#include <string>
#include <unordered_map>
#include <utility>
#include <vector>

namespace nxrt {
namespace {

constexpr size_t kMaxMessage = 2000;     // longer messages are cut to this many bytes and get "..."
constexpr size_t kFormatBuffer = 4096;   // vsnprintf target; anything longer is cut anyway
constexpr unsigned kFlushEvery = 100;    // lines between flushes for Info and below
constexpr size_t kMaxTrackedRepeats = 1024;   // most recently seen level/tag/message keys kept for repetition counting
constexpr uint64_t kRepeatReportEvery = 4096; // additional suppressed occurrences per key between cumulative summaries
constexpr char kLevelLetters[] = "EWIDT";
constexpr int kLevelCount = 5;

// One lock (g_mu) guards the file, counters, sink and time base. g_level and g_inited are atomics so the
// level check on the hot path takes no lock. Config is read only before g_mu is taken (see resolve()).
std::recursive_mutex g_mu;   // recursive so a sink that logs does not deadlock
std::atomic<int> g_level{static_cast<int>(LogLevel::Info)};
std::atomic<bool> g_inited{false};
std::FILE* g_file = nullptr;
std::string g_path;          // path of the open file; empty when none
LogSink g_sink = nullptr;
void* g_sink_user = nullptr;
bool g_to_stderr = true;
bool g_stderr_all = false;
uint64_t g_counts[kLevelCount] = {};
unsigned g_since_flush = 0;
long long g_freq = 1;
long long g_t0 = 0;         // QueryPerformanceCounter at log_init

// Repeated-line tracking: the first occurrence of each key is written normally; later occurrences
// with the same level, tag and formatted, truncated message are counted and share the key across
// threads. A cumulative summary for the entry is written after 4096 additional suppressed
// occurrences, when an entry with pending repeats is evicted, or on flush or shutdown
// (reinitialising clears the table without flushing pending summaries). The table keeps up
// to 1024 recently seen keys.
// Messages are compared after newline replacement and the 2000-byte truncation limit, so distinct
// long messages that differ only past that limit share a key. There is no wall-clock reporting
// period and no total log-file size limit.
struct RepeatEntry {
    std::string key;
    std::string tag;
    std::string msg;
    int level = 0;
    uint64_t sequence = 0;
    uint64_t suppressed = 0;   // identical lines not written after the first
    uint64_t reported = 0;     // suppressed lines already included in a summary line
};
std::list<RepeatEntry> g_repeats;   // most recently seen at the front
std::unordered_map<std::string, std::list<RepeatEntry>::iterator> g_repeat_index;
uint64_t g_repeat_sequence = 0;

thread_local char t_name[64] = {};

struct Resolved {
    std::string path;
    LogLevel level;
    bool to_stderr;
    bool stderr_all;
    bool keep_previous;
};

// Final settings: env > [log] config keys > options. Reads config, so it must be called without g_mu held.
Resolved resolve(const LogOptions& opt) {
    Resolved r{};
    r.path = opt.path ? opt.path : "nxrt.log";
    r.level = opt.level;
    r.to_stderr = opt.to_stderr;
    r.stderr_all = opt.stderr_all;
    r.keep_previous = opt.keep_previous;
    std::string log_env;
    if (host::getenv_utf8("NXRT_LOG", &log_env)) {
        r.path = log_env;
    } else if (config_has("log", "path")) {
        r.path = config_get_str("log", "path");
    }
    if (const char* e = std::getenv("NXRT_LOG_LEVEL")) {
        r.level = log_parse_level(e, r.level);
    } else if (config_has("log", "level")) {
        std::string lv = config_get_str("log", "level");
        r.level = log_parse_level(lv.c_str(), r.level);
    }
    return r;
}

// Moves an existing file to <path>.prev, replacing any older .prev.
void rotate_previous(const std::string& path) {
    std::FILE* old = host::fopen_utf8(path, "rb");
    if (!old) return;
    std::fclose(old);
    std::string prev = path + ".prev";
    host::remove_utf8(prev);
    host::rename_utf8(path, prev);
}

// Applies resolved settings: closes the old file, resets counters, opens the new file.
void apply(const Resolved& r, bool only_if_uninit) {
    std::lock_guard<std::recursive_mutex> g(g_mu);
    if (only_if_uninit && g_inited.load(std::memory_order_acquire)) return;
    if (g_file) {
        std::fclose(g_file);
        g_file = nullptr;
    }
    g_path.clear();
    g_level.store(static_cast<int>(r.level), std::memory_order_relaxed);
    g_to_stderr = r.to_stderr;
    g_stderr_all = r.stderr_all;
    std::memset(g_counts, 0, sizeof g_counts);
    g_since_flush = 0;
    g_repeats.clear();
    g_repeat_index.clear();
    g_repeat_sequence = 0;

    LARGE_INTEGER freq{}, now{};
    QueryPerformanceFrequency(&freq);
    QueryPerformanceCounter(&now);
    g_freq = freq.QuadPart > 0 ? freq.QuadPart : 1;
    g_t0 = now.QuadPart;

    if (!r.path.empty()) {
        if (r.keep_previous) rotate_previous(r.path);
        if (std::FILE* f = host::fopen_utf8(r.path, "w")) {
            g_file = f;
            g_path = r.path;
        } else {
            std::fprintf(stderr, "nxrt: cannot open log file '%s'\n", r.path.c_str());
        }
    }
    g_inited.store(true, std::memory_order_release);
}

double seconds_since_init_locked() {
    LARGE_INTEGER now{};
    QueryPerformanceCounter(&now);
    return static_cast<double>(now.QuadPart - g_t0) / static_cast<double>(g_freq);
}

std::string repeat_key(int li, const char* tag, const std::string& msg) {
    const char* t = tag ? tag : "";
    std::string key;
    key.reserve(msg.size() + std::strlen(t) + 3);
    key.push_back(static_cast<char>(li));
    key.push_back('\0');
    key += t;
    key.push_back('\0');
    key += msg;
    return key;
}

std::string repeat_summary_text(const RepeatEntry& e) {
    std::string text = "repeated " + std::to_string(e.suppressed) + " times: ";
    if (!e.tag.empty()) {
        text += e.tag;
        text += ": ";
    }
    text += e.msg;
    return text;
}

// Caller holds g_mu. Builds the full prefix for the emitting thread and writes one line to every
// active destination (file, stderr mirror, test sink).
void emit_line_locked(int li, const char* tag, const std::string& msg) {
    char prefix[256];
    std::snprintf(prefix, sizeof prefix, "[%10.6f %c t%lu %s] ", seconds_since_init_locked(), kLevelLetters[li],
                  static_cast<unsigned long>(GetCurrentThreadId()), t_name[0] ? t_name : "-");
    std::string line;
    line.reserve(256 + msg.size());
    line = prefix;
    line += tag ? tag : "";
    line += ": ";
    line += msg;

    g_counts[li]++;
    if (g_file) {
        std::fwrite(line.data(), 1, line.size(), g_file);
        std::fputc('\n', g_file);
        if (li <= static_cast<int>(LogLevel::Warn) || ++g_since_flush >= kFlushEvery) {
            std::fflush(g_file);
            g_since_flush = 0;
        }
    }
    if (g_to_stderr && (g_stderr_all || li <= static_cast<int>(LogLevel::Warn))) {
        std::fprintf(stderr, "%s\n", line.c_str());
    }
    if (g_sink) g_sink(static_cast<LogLevel>(li), line.c_str(), g_sink_user);
}

struct RepeatSummary {
    int level;
    uint64_t sequence;
    std::string text;
};

std::vector<RepeatSummary> pending_repeat_summaries_locked() {
    std::vector<RepeatSummary> out;
    for (RepeatEntry& e : g_repeats) {
        if (e.suppressed <= e.reported) continue;
        out.push_back({e.level, e.sequence, repeat_summary_text(e)});
        e.reported = e.suppressed;
    }
    std::sort(out.begin(), out.end(), [](const RepeatSummary& a, const RepeatSummary& b) {
        return a.sequence < b.sequence;
    });
    return out;
}

void flush_repeat_summaries_locked() {
    std::vector<RepeatSummary> summaries = pending_repeat_summaries_locked();
    for (const RepeatSummary& s : summaries) emit_line_locked(s.level, "log", s.text);
}

}  // namespace

void log_init(const LogOptions& opt) {
    Resolved r = resolve(opt);  // config reads happen before the log lock is taken
    apply(r, false);
}

// Emits pending repeat summaries, clears tracking, then flushes and closes the file.
void log_shutdown() {
    std::lock_guard<std::recursive_mutex> g(g_mu);
    flush_repeat_summaries_locked();
    g_repeats.clear();
    g_repeat_index.clear();
    g_repeat_sequence = 0;
    if (g_file) {
        std::fflush(g_file);
        std::fclose(g_file);
        g_file = nullptr;
    }
    g_path.clear();
    // g_inited stays set: later logf calls do not re-open anything until log_init is called again.
}

void log_flush() {
    std::lock_guard<std::recursive_mutex> g(g_mu);
    flush_repeat_summaries_locked();
    if (g_file) std::fflush(g_file);
}

void log_set_level(LogLevel l) { g_level.store(static_cast<int>(l), std::memory_order_relaxed); }

LogLevel log_level() { return static_cast<LogLevel>(g_level.load(std::memory_order_relaxed)); }

bool log_enabled(LogLevel l) { return static_cast<int>(l) <= g_level.load(std::memory_order_relaxed); }

const char* log_path() {
    std::lock_guard<std::recursive_mutex> g(g_mu);
    return g_path.c_str();  // valid until the next log_init or log_shutdown
}

void log_set_thread_name(const char* name) { std::snprintf(t_name, sizeof t_name, "%s", name ? name : ""); }

const char* log_thread_name() { return t_name; }

static std::string trimmed_lower(const char* s) {
    std::string v = s;
    size_t b = v.find_first_not_of(" \t\r\n");
    size_t e = v.find_last_not_of(" \t\r\n");
    v = (b == std::string::npos) ? std::string() : v.substr(b, e - b + 1);
    for (char& c : v)
        if (c >= 'A' && c <= 'Z') c = static_cast<char>(c - 'A' + 'a');
    return v;
}

LogLevel log_parse_level(const char* s, LogLevel fallback) {
    if (!s) return fallback;
    std::string v = trimmed_lower(s);
    if (v == "error") return LogLevel::Error;
    if (v == "warn") return LogLevel::Warn;
    if (v == "info") return LogLevel::Info;
    if (v == "debug") return LogLevel::Debug;
    if (v == "trace") return LogLevel::Trace;
    if (v.size() == 1 && v[0] >= '0' && v[0] <= '4') return static_cast<LogLevel>(v[0] - '0');
    return fallback;
}

const char* log_level_name(LogLevel l) {
    switch (l) {
        case LogLevel::Error: return "error";
        case LogLevel::Warn: return "warn";
        case LogLevel::Info: return "info";
        case LogLevel::Debug: return "debug";
        case LogLevel::Trace: return "trace";
    }
    return "?";
}

uint64_t log_count(LogLevel l) {
    int i = static_cast<int>(l);
    if (i < 0 || i >= kLevelCount) return 0;
    std::lock_guard<std::recursive_mutex> g(g_mu);
    return g_counts[i];
}

void log_set_sink(LogSink sink, void* user) {
    std::lock_guard<std::recursive_mutex> g(g_mu);
    g_sink = sink;
    g_sink_user = user;
}

void logv(LogLevel l, const char* tag, const char* fmt, va_list ap) {
    if (!g_inited.load(std::memory_order_acquire)) {
        Resolved r = resolve(LogOptions{});  // first use: defaults, plus env and config
        apply(r, true);
    }
    const int li = static_cast<int>(l);
    if (li < 0 || li >= kLevelCount) return;
    if (li > g_level.load(std::memory_order_relaxed)) return;  // filtered: not counted, not written

    char body[kFormatBuffer];
    body[0] = '\0';
    std::vsnprintf(body, sizeof body, fmt ? fmt : "", ap);
    std::string msg = body;
    for (char& c : msg)
        if (c == '\n' || c == '\r') c = ' ';
    if (msg.size() > kMaxMessage) {
        size_t cut = kMaxMessage;
        while (cut > 0 && (static_cast<unsigned char>(msg[cut]) & 0xC0) == 0x80) --cut;  // do not split UTF-8
        msg.resize(cut);
        msg += "...";
    }

    std::lock_guard<std::recursive_mutex> g(g_mu);
    // Repetition is keyed by level, tag and the formatted message after newline replacement and truncation.
    const std::string key = repeat_key(li, tag, msg);
    auto found = g_repeat_index.find(key);
    if (found != g_repeat_index.end()) {
        auto entry_it = found->second;
        if (entry_it != g_repeats.begin()) g_repeats.splice(g_repeats.begin(), g_repeats, entry_it);
        RepeatEntry& entry = *entry_it;
        entry.suppressed++;
        if (entry.suppressed - entry.reported >= kRepeatReportEvery) {
            const int level = entry.level;
            std::string summary = repeat_summary_text(entry);
            entry.reported = entry.suppressed;
            emit_line_locked(level, "log", summary);
        }
        return;
    }

    std::string evicted_summary;
    int evicted_level = 0;
    if (g_repeats.size() >= kMaxTrackedRepeats) {
        auto last = std::prev(g_repeats.end());
        if (last->suppressed > last->reported) {
            evicted_level = last->level;
            evicted_summary = repeat_summary_text(*last);
        }
        g_repeat_index.erase(last->key);
        g_repeats.erase(last);
    }
    RepeatEntry entry;
    entry.key = key;
    entry.tag = tag ? tag : "";
    entry.msg = msg;
    entry.level = li;
    entry.sequence = ++g_repeat_sequence;
    g_repeats.push_front(std::move(entry));
    g_repeat_index.emplace(g_repeats.front().key, g_repeats.begin());
    if (!evicted_summary.empty()) emit_line_locked(evicted_level, "log", evicted_summary);
    emit_line_locked(li, tag, msg);
}

void logf(LogLevel l, const char* tag, const char* fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    logv(l, tag, fmt, ap);
    va_end(ap);
}

}  // namespace nxrt
