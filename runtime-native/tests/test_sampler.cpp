// SPDX-License-Identifier: GPL-3.0-or-later
// Tests for the sampling profiler and its cross-thread suspend handshake.
#include "test_framework.h"

#include "nxrt/config.h"
#include "nxrt/diag.h"
#ifdef _WIN32
#include <windows.h>
#else
#include "nxrt/win_compat.h"
#include "../src/core/win_compat_internal.h"
#include <pthread.h>
#include <signal.h>
#endif
#include "../src/diag/sampler.h"

#include <atomic>
#include <chrono>
#include <cstdio>
#include <thread>
#include <vector>

NXTEST_GROUP(sampler)

namespace {

using Clock = std::chrono::steady_clock;

bool wait_until(const std::function<bool()>& pred, int ms) {
    const auto end = Clock::now() + std::chrono::milliseconds(ms);
    while (!pred()) {
        if (Clock::now() >= end) return false;
        std::this_thread::yield();
    }
    return true;
}

// A registered worker that runs LCG iterations and publishes progress in the counter. In the Linux handshake
// tests it can keep the suspend signal blocked until the test asks it to unblock, so a late delivery is forced.
struct Target {
    const char* name;
    bool block_signal = false;
    ::Ctx ctx{};
    std::atomic<bool> ready{false};
    std::atomic<bool> stop{false};
    std::atomic<uint64_t> counter{0};
    std::atomic<bool> unblock_requested{false};
    std::atomic<bool> unblocked{false};
    std::thread th;

    explicit Target(const char* n, bool block = false) : name(n), block_signal(block) {}
    ~Target() { join(); }

    void start() {
        th = std::thread([this] { body(); });
        while (!ready.load(std::memory_order_acquire)) std::this_thread::yield();
    }
    void join() {
        stop.store(true, std::memory_order_release);
        if (th.joinable()) th.join();
    }

    void body() {
#ifndef _WIN32
        sigset_t signal_set;
        sigemptyset(&signal_set);
        sigaddset(&signal_set, wc::suspend_signal_number());
        if (block_signal) pthread_sigmask(SIG_BLOCK, &signal_set, nullptr);
#endif
        nxrt::diag_register_thread(name, &ctx, 0);
        ready.store(true, std::memory_order_release);
        uint64_t x = 1;
        while (!stop.load(std::memory_order_relaxed)) {
#ifndef _WIN32
            if (block_signal && unblock_requested.load(std::memory_order_acquire) && !unblocked.load(std::memory_order_acquire)) {
                pthread_sigmask(SIG_UNBLOCK, &signal_set, nullptr);
                unblocked.store(true, std::memory_order_release);
            }
#endif
            for (int i = 0; i < 64; i++) x = x * 1664525ull + 1013904223ull;
            counter.fetch_add(64, std::memory_order_relaxed);
        }
        nxrt::diag_unregister_thread();
        (void)x;
    }
};

struct HandleGuard {
    HANDLE h = nullptr;
    explicit HandleGuard(HANDLE handle) : h(handle) {}
    ~HandleGuard() {
        if (h) CloseHandle(h);
    }
    HANDLE get() const { return h; }
};

HANDLE duplicate_handle_for(const char* name) {
    std::vector<nxrt::ThreadRecord> recs = nxrt::diag_threads_dup();
    HANDLE out = nullptr;
    for (const nxrt::ThreadRecord& r : recs) {
        if (out == nullptr && r.name == name && r.host_handle) {
            DuplicateHandle(GetCurrentProcess(), static_cast<HANDLE>(r.host_handle), GetCurrentProcess(), &out, 0, FALSE,
                            DUPLICATE_SAME_ACCESS);
        }
    }
    nxrt::diag_threads_release(recs);
    return out;
}

}  // namespace

NXTEST(rapid_resume_resuspend_has_no_timeouts) {
#ifdef _WIN32
    nxtest::skip("Linux signal suspension handshake");
#else
    Target target("sampler-rapid");
    target.start();
    HandleGuard handle(duplicate_handle_for(target.name));
    REQUIRE(handle.get() != nullptr);
    constexpr int kCycles = 2000;
    int failures = 0, contexts = 0;
    const auto start = Clock::now();
    for (int i = 0; i < kCycles; i++) {
        if (SuspendThread(handle.get()) == static_cast<DWORD>(-1)) {
            failures++;
            continue;
        }
        CONTEXT tc{};
        if (GetThreadContext(handle.get(), &tc)) contexts++;
        ResumeThread(handle.get());
    }
    const double ms = std::chrono::duration<double, std::milli>(Clock::now() - start).count();
    CHECK_EQ(failures, 0);
    CHECK_EQ(contexts, kCycles);
    CHECK_MSG(ms < 3000.0, "rapid suspend/resume took " + std::to_string(ms) + " ms");
    const uint64_t before = target.counter.load();
    std::this_thread::sleep_for(std::chrono::milliseconds(20));
    CHECK_MSG(target.counter.load() > before, "target did not make progress after rapid suspend/resume");
#endif
}

NXTEST(delayed_handler_exit_accepts_new_request) {
#ifdef _WIN32
    nxtest::skip("Linux signal suspension handshake");
#else
    struct HoldReset {
        ~HoldReset() { wc::suspend_test_hold_after_ack(false); }
    } hold_reset;
    Target target("sampler-delayed");
    target.start();
    HandleGuard handle(duplicate_handle_for(target.name));
    REQUIRE(handle.get() != nullptr);
    wc::ThreadObj* obj = wc::Untag<wc::ThreadObj>(handle.get(), wc::kHdThread);
    REQUIRE(obj != nullptr);

    wc::suspend_test_hold_after_ack(true);
    CHECK_EQ(SuspendThread(handle.get()), 0u);
    CHECK_MSG(wait_until([] { return wc::suspend_test_ack_held(); }, 1000), "handler never reached the hold seam");
    CHECK_EQ(ResumeThread(handle.get()), 1u);
    CHECK_EQ(obj->suspend_req.load(std::memory_order_acquire), 0u);

    std::atomic<bool> started{false};
    std::atomic<bool> done{false};
    std::atomic<DWORD> result{static_cast<DWORD>(-1)};
    std::thread second([&] {
        started.store(true, std::memory_order_release);
        result.store(SuspendThread(handle.get()), std::memory_order_release);
        done.store(true, std::memory_order_release);
    });
    CHECK(wait_until([&] { return started.load(std::memory_order_acquire); }, 1000));
    CHECK_MSG(wait_until([&] { return obj->suspend_req.load(std::memory_order_acquire) != 0; }, 1000),
              "new request was not published");
    std::this_thread::sleep_for(std::chrono::milliseconds(50));
    CHECK_MSG(!done.load(std::memory_order_acquire), "new suspend accepted the old handler's acknowledgement");
    CHECK_MSG(wc::suspend_test_ack_held(), "old handler left its hold early");

    wc::suspend_test_hold_after_ack(false);
    second.join();
    CHECK(done.load(std::memory_order_acquire));
    CHECK_EQ(result.load(std::memory_order_acquire), 0u);
    CONTEXT tc{};
    CHECK(GetThreadContext(handle.get(), &tc));
    CHECK_EQ(ResumeThread(handle.get()), 1u);
    const uint64_t before = target.counter.load();
    std::this_thread::sleep_for(std::chrono::milliseconds(20));
    CHECK_MSG(target.counter.load() > before, "target did not make progress after the delayed handler test");
#endif
}

NXTEST(timeout_cancel_releases_without_parking) {
#ifdef _WIN32
    nxtest::skip("Linux signal suspension handshake");
#else
    Target target("sampler-timeout", true);
    target.start();
    HandleGuard handle(duplicate_handle_for(target.name));
    REQUIRE(handle.get() != nullptr);
    const uint64_t before = target.counter.load();
    const auto start = Clock::now();
    const DWORD r = SuspendThread(handle.get());
    const DWORD err = GetLastError();
    const double ms = std::chrono::duration<double, std::milli>(Clock::now() - start).count();
    CHECK_EQ(r, static_cast<DWORD>(-1));
    CHECK_EQ(err, static_cast<DWORD>(ERROR_TIMEOUT));
    CHECK_MSG(ms >= 1500.0, "timeout returned early at " + std::to_string(ms) + " ms");
    CHECK_MSG(ms < 5000.0, "timeout took " + std::to_string(ms) + " ms");
    CHECK_MSG(target.counter.load() > before, "target was parked after a canceled suspend");
    CONTEXT tc{};
    CHECK(!GetThreadContext(handle.get(), &tc));
    CHECK_EQ(ResumeThread(handle.get()), 0u);
#endif
}

NXTEST(nested_suspend_keeps_thread_parked_until_zero) {
#ifdef _WIN32
    nxtest::skip("Linux signal suspension handshake");
#else
    Target target("sampler-nested");
    target.start();
    HandleGuard handle(duplicate_handle_for(target.name));
    REQUIRE(handle.get() != nullptr);
    CHECK_EQ(SuspendThread(handle.get()), 0u);
    CONTEXT tc{};
    CHECK(GetThreadContext(handle.get(), &tc));
    CHECK_EQ(SuspendThread(handle.get()), 1u);
    CHECK(GetThreadContext(handle.get(), &tc));
    CHECK_EQ(ResumeThread(handle.get()), 2u);
    const uint64_t parked = target.counter.load();
    std::this_thread::sleep_for(std::chrono::milliseconds(20));
    CHECK_MSG(target.counter.load() == parked, "thread ran while one suspend count remained");
    CHECK_EQ(ResumeThread(handle.get()), 1u);
    std::this_thread::sleep_for(std::chrono::milliseconds(20));
    CHECK_MSG(target.counter.load() > parked, "thread did not run after the suspend count reached zero");
    CONTEXT after{};
    CHECK(!GetThreadContext(handle.get(), &after));
#endif
}

NXTEST(exited_thread_suspend_fails_without_timeout) {
#ifdef _WIN32
    nxtest::skip("Linux signal suspension handshake");
#else
    std::atomic<bool> ran{false};
    auto thread_fn = +[](void* arg) -> DWORD {
        *static_cast<std::atomic<bool>*>(arg) = true;
        return 0;
    };
    HANDLE h = CreateThread(nullptr, 0, thread_fn, &ran, 0, nullptr);
    REQUIRE(h != nullptr);
    CHECK_EQ(WaitForSingleObject(h, 2000u), static_cast<DWORD>(WAIT_OBJECT_0));
    CHECK(ran.load(std::memory_order_acquire));
    const auto start = Clock::now();
    const DWORD r = SuspendThread(h);
    const double ms = std::chrono::duration<double, std::milli>(Clock::now() - start).count();
    CHECK_EQ(r, static_cast<DWORD>(-1));
    CHECK_MSG(ms < 500.0, "suspend of an exited thread took " + std::to_string(ms) + " ms");
    CHECK_EQ(ResumeThread(h), 0u);
    CloseHandle(h);
#endif
}

NXTEST(late_signal_after_timeout_does_not_park) {
#ifdef _WIN32
    nxtest::skip("Linux signal suspension handshake");
#else
    Target target("sampler-late", true);
    target.start();
    HandleGuard handle(duplicate_handle_for(target.name));
    REQUIRE(handle.get() != nullptr);
    const auto start = Clock::now();
    CHECK_EQ(SuspendThread(handle.get()), static_cast<DWORD>(-1));
    const double ms = std::chrono::duration<double, std::milli>(Clock::now() - start).count();
    CHECK_MSG(ms >= 1500.0, "timeout returned early at " + std::to_string(ms) + " ms");

    target.unblock_requested.store(true, std::memory_order_release);
    CHECK_MSG(wait_until([&] { return target.unblocked.load(std::memory_order_acquire); }, 2000),
              "target did not unblock the suspend signal");
    std::this_thread::sleep_for(std::chrono::milliseconds(100));
    const uint64_t before = target.counter.load();
    std::this_thread::sleep_for(std::chrono::milliseconds(50));
    CHECK_MSG(target.counter.load() > before, "late signal parked the target after the timeout");
    CONTEXT tc{};
    CHECK(!GetThreadContext(handle.get(), &tc));

    CHECK(SuspendThread(handle.get()) != static_cast<DWORD>(-1));
    CHECK(GetThreadContext(handle.get(), &tc));
    CHECK_EQ(ResumeThread(handle.get()), 1u);
#endif
}

NXTEST(high_frequency_sampling_preserves_target_progress) {
    char tmp[MAX_PATH];
    GetTempPathA(sizeof tmp, tmp);
    const std::string path = std::string(tmp) + "nxrt_sampler_live_" + std::to_string(GetCurrentProcessId()) + ".folded";
    std::remove(path.c_str());
    nxrt::config_set("prof", "sample_hz", "500");
    nxrt::config_set("prof", "sample_out", path.c_str());
    nxrt::config_set("prof", "sample_threads", "sampler-target");

    Target target("sampler-target");
    target.start();
    std::this_thread::sleep_for(std::chrono::milliseconds(100));

    auto measure_control = [&] {
        const auto c0 = Clock::now();
        const uint64_t u0 = target.counter.load();
        std::this_thread::sleep_for(std::chrono::milliseconds(600));
        const auto c1 = Clock::now();
        const uint64_t u1 = target.counter.load();
        const double s = std::chrono::duration<double>(c1 - c0).count();
        return s > 0 ? static_cast<double>(u1 - u0) / s : 0;
    };
    const double control_before = measure_control();

    const auto p_start = Clock::now();
    const uint64_t p0 = target.counter.load();
    nxrt::prof_sampler_start();
    uint64_t last_count = p0;
    auto last_change = p_start;
    double max_gap_ms = 0;
    while (true) {
        std::this_thread::sleep_for(std::chrono::milliseconds(2));
        const auto now = Clock::now();
        const uint64_t cur = target.counter.load();
        if (cur != last_count) {
            last_count = cur;
            last_change = now;
        } else {
            const double gap = std::chrono::duration<double, std::milli>(now - last_change).count();
            if (gap > max_gap_ms) max_gap_ms = gap;
        }
        if (std::chrono::duration<double>(now - p_start).count() >= 1.5) break;
    }
    const auto p_end = Clock::now();
    const uint64_t p1 = target.counter.load();
    nxrt::prof_sampler_stop();
    nxrt::config_set("prof", "sample_hz", "0");
    nxrt::config_set("prof", "sample_threads", "");
    const double control_after = measure_control();
    const double control_rate = (control_before + control_after) * 0.5;

    const double sampled_s = std::chrono::duration<double>(p_end - p_start).count();
    const double sampled_rate = sampled_s > 0 ? static_cast<double>(p1 - p0) / sampled_s : 0;
    const double progress_pct = control_rate > 0 ? sampled_rate * 100.0 / control_rate : 0;
    const double overhead_pct = control_rate > 0 ? (control_rate - sampled_rate) * 100.0 / control_rate : 0;
    const nxrt::detail::SamplerStats st = nxrt::detail::sampler_stats();
    const double achieved_hz = st.elapsed_s > 0 ? static_cast<double>(st.samples) / st.elapsed_s : 0;
    const double avg_suspend_ms = st.attempts ? static_cast<double>(st.suspend_ns) / 1e6 / st.attempts : 0;
    const double max_suspend_ms = static_cast<double>(st.max_suspend_ns) / 1e6;
    std::printf("[metric] sampler: control=%.0f/s target=%.0f/s progress=%.1f%% overhead=%.1f%% "
                "rate=%.0fHz requested=500Hz attempts=%llu samples=%llu timeouts=%llu failed=%llu "
                "avg_suspend=%.3fms max_suspend=%.3fms max_gap=%.1fms\n",
                control_rate, sampled_rate, progress_pct, overhead_pct, achieved_hz,
                static_cast<unsigned long long>(st.attempts), static_cast<unsigned long long>(st.samples),
                static_cast<unsigned long long>(st.timeouts), static_cast<unsigned long long>(st.failed),
                avg_suspend_ms, max_suspend_ms, max_gap_ms);
    std::fflush(stdout);

    CHECK_MSG(st.attempts > 0, "sampler made no suspend attempts");
    CHECK_MSG(st.samples >= 300, "too few samples: " + std::to_string(st.samples));
    CHECK_MSG(achieved_hz >= 250.0, "achieved rate " + std::to_string(achieved_hz) + " Hz is too low");
    CHECK_EQ(st.timeouts, 0u);
    CHECK_EQ(st.failed, 0u);
    CHECK_MSG(progress_pct >= 70.0, "target progress " + std::to_string(progress_pct) + "% is too low");
    CHECK_MSG(max_gap_ms < 200.0, "target stalled for " + std::to_string(max_gap_ms) + " ms");
    CHECK_MSG(avg_suspend_ms < 5.0, "average suspension " + std::to_string(avg_suspend_ms) + " ms is too long");
    CHECK_MSG(max_suspend_ms < 50.0, "maximum suspension " + std::to_string(max_suspend_ms) + " ms is too long");
    std::remove(path.c_str());
}
