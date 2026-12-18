// SPDX-License-Identifier: GPL-3.0-or-later
// Unit tests for repeated-line suppression and counting in nxrt/log.h (src/diag/log.cpp).
#include "test_framework.h"

#include "nxrt/config.h"
#include "nxrt/log.h"

#ifdef _WIN32
#include <windows.h>
#else
#include "nxrt/win_compat.h"
#endif

#include <cstdint>
#include <cstdio>
#include <cstring>
#include <string>
#include <thread>
#include <vector>

NXTEST_GROUP(log_repeat)

using namespace nxrt;

namespace {

struct Capture {
    std::vector<std::string> lines;
    std::vector<LogLevel> levels;
};

void capture_sink(LogLevel l, const char* line, void* user) {
    auto* c = static_cast<Capture*>(user);
    c->lines.emplace_back(line);
    c->levels.push_back(l);
}

struct SinkGuard {
    explicit SinkGuard(Capture* c) { log_set_sink(capture_sink, c); }
    ~SinkGuard() { log_set_sink(nullptr, nullptr); }
};

void clear_env() {
    _putenv_s("NXRT_LOG", "");
    _putenv_s("NXRT_LOG_LEVEL", "");
    _putenv_s("NXRT_LOG_PATH", "");
}

// Log to nothing but the sink: no file, no stderr, empty config.
void quiet_init(LogLevel lvl = LogLevel::Info) {
    clear_env();
    config_clear();
    LogOptions o;
    o.path = "";
    o.level = lvl;
    o.to_stderr = false;
    o.keep_previous = false;
    log_init(o);
}

bool contains(const std::string& s, const char* needle) { return s.find(needle) != std::string::npos; }

int count_containing(const std::vector<std::string>& lines, const char* needle) {
    int n = 0;
    for (const auto& l : lines)
        if (contains(l, needle)) n++;
    return n;
}

}  // namespace

NXTEST(repeat_suppresses_identical_and_flushes_summary) {
    Capture cap;
    SinkGuard sg(&cap);
    quiet_init(LogLevel::Info);
    log_set_thread_name("main");
    for (int i = 0; i < 5; ++i) logf(LogLevel::Info, "am", "error applet: game error %u", 2162u);
    REQUIRE(cap.lines.size() == 1);
    CHECK(contains(cap.lines[0], "main] am: error applet: game error 2162"));
    CHECK_EQ(log_count(LogLevel::Info), 1u);

    log_flush();
    REQUIRE(cap.lines.size() == 2);
    CHECK(contains(cap.lines[0], "am: error applet: game error 2162"));
    CHECK(contains(cap.lines[1], " log: repeated 4 times: am: error applet: game error 2162"));
    CHECK(cap.lines[1][0] == '[');
    CHECK(cap.levels[1] == LogLevel::Info);
    CHECK_EQ(log_count(LogLevel::Info), 2u);

    // A flush without new suppressed occurrences writes nothing.
    log_flush();
    CHECK_EQ(cap.lines.size(), 2u);

    // The summary count is cumulative over the first occurrence for that line.
    logf(LogLevel::Info, "am", "error applet: game error %u", 2162u);
    log_flush();
    REQUIRE(cap.lines.size() == 3);
    CHECK(contains(cap.lines[2], "log: repeated 5 times: am: error applet: game error 2162"));
    CHECK_EQ(log_count(LogLevel::Info), 3u);
    log_set_thread_name("");
}

NXTEST(repeat_keeps_distinct_contexts_separate) {
    Capture cap;
    SinkGuard sg(&cap);
    quiet_init(LogLevel::Info);
    logf(LogLevel::Info, "svc", "same text");
    logf(LogLevel::Info, "other", "same text");
    logf(LogLevel::Error, "svc", "same text");
    logf(LogLevel::Info, "svc", "same text");  // only this one repeats
    REQUIRE(cap.lines.size() == 3);
    CHECK(contains(cap.lines[0], "svc: same text"));
    CHECK(contains(cap.lines[1], "other: same text"));
    CHECK(contains(cap.lines[2], "svc: same text"));
    CHECK(cap.levels[2] == LogLevel::Error);
    log_flush();
    REQUIRE(cap.lines.size() == 4);
    CHECK(contains(cap.lines[3], "log: repeated 1 times: svc: same text"));
    CHECK(cap.levels[3] == LogLevel::Info);
    CHECK_EQ(count_containing(cap.lines, "other: same text"), 1);
    int error_lines = 0;
    for (LogLevel level : cap.levels)
        if (level == LogLevel::Error) error_lines++;
    CHECK_EQ(error_lines, 1);
}

NXTEST(repeat_preserves_first_occurrence_order_in_summaries) {
    Capture cap;
    SinkGuard sg(&cap);
    quiet_init(LogLevel::Info);
    logf(LogLevel::Info, "svc", "alpha");
    logf(LogLevel::Info, "svc", "beta");
    logf(LogLevel::Info, "svc", "alpha");
    logf(LogLevel::Error, "svc", "gamma");
    logf(LogLevel::Info, "svc", "beta");
    logf(LogLevel::Info, "svc", "alpha");
    REQUIRE(cap.lines.size() == 3);
    CHECK(contains(cap.lines[0], "svc: alpha"));
    CHECK(contains(cap.lines[1], "svc: beta"));
    CHECK(contains(cap.lines[2], "svc: gamma"));
    log_flush();
    REQUIRE(cap.lines.size() == 5);
    CHECK(contains(cap.lines[3], "log: repeated 2 times: svc: alpha"));
    CHECK(contains(cap.lines[4], "log: repeated 1 times: svc: beta"));
}

NXTEST(repeat_reports_periodically_without_flush) {
    Capture cap;
    SinkGuard sg(&cap);
    quiet_init(LogLevel::Warn);
    for (int i = 0; i < 4099; ++i) logf(LogLevel::Warn, "loop", "same warning");
    // First occurrence plus the summary at 4096 suppressed occurrences; two remain pending.
    REQUIRE(cap.lines.size() == 2);
    CHECK(contains(cap.lines[0], "loop: same warning"));
    CHECK(contains(cap.lines[1], "log: repeated 4096 times: loop: same warning"));
    CHECK(cap.levels[1] == LogLevel::Warn);
    log_flush();
    REQUIRE(cap.lines.size() == 3);
    CHECK(contains(cap.lines[2], "log: repeated 4098 times: loop: same warning"));
}

NXTEST(repeat_counts_identical_lines_across_threads) {
    Capture cap;
    SinkGuard sg(&cap);
    quiet_init(LogLevel::Info);
    constexpr int kThreads = 4;
    constexpr int kPerThread = 1000;
    std::vector<std::thread> threads;
    for (int t = 0; t < kThreads; ++t) {
        threads.emplace_back([] {
            for (int i = 0; i < kPerThread; ++i) logf(LogLevel::Info, "parallel", "same line");
        });
    }
    for (auto& t : threads) t.join();
    REQUIRE(cap.lines.size() == 1);
    CHECK(contains(cap.lines[0], "parallel: same line"));
    log_flush();
    REQUIRE(cap.lines.size() == 2);
    CHECK(contains(cap.lines[1], "log: repeated 3999 times: parallel: same line"));
}

NXTEST(repeat_bounds_tracked_lines_without_suppressing_distinct_ones) {
    Capture cap;
    SinkGuard sg(&cap);
    quiet_init(LogLevel::Info);
    // One repeated message with unreported repeats, then enough distinct lines to force eviction
    // of the least recently seen entry from the bounded table.
    for (int i = 0; i < 6; ++i) logf(LogLevel::Info, "evict", "repeat me");
    for (int i = 0; i < 1024; ++i) {
        char msg[32];
        std::snprintf(msg, sizeof msg, "distinct-%04d", i);
        logf(LogLevel::Info, "uniq", "%s", msg);
    }
    // Evicted while pending: its count is reported rather than lost.
    CHECK_EQ(count_containing(cap.lines, "log: repeated 5 times: evict: repeat me"), 1);
    // Every distinct line survived exactly once.
    for (int i = 0; i < 1024; ++i) {
        char msg[48];
        std::snprintf(msg, sizeof msg, "uniq: distinct-%04d", i);
        CHECK_EQ(count_containing(cap.lines, msg), 1);
    }
    // The most recently seen line is still tracked and still collapses.
    logf(LogLevel::Info, "uniq", "distinct-%04d", 1023);
    logf(LogLevel::Info, "uniq", "distinct-%04d", 1023);
    log_flush();
    CHECK_EQ(count_containing(cap.lines, "log: repeated 2 times: uniq: distinct-1023"), 1);
}

NXTEST(repeat_shutdown_reports_pending_summary) {
    Capture cap;
    SinkGuard sg(&cap);
    quiet_init(LogLevel::Info);
    logf(LogLevel::Info, "end", "final line");
    logf(LogLevel::Info, "end", "final line");
    logf(LogLevel::Info, "end", "final line");
    REQUIRE(cap.lines.size() == 1);
    log_shutdown();
    REQUIRE(cap.lines.size() == 2);
    CHECK(contains(cap.lines[1], "log: repeated 2 times: end: final line"));
}
