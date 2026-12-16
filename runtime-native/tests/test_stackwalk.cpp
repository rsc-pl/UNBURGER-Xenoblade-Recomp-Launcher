// SPDX-License-Identifier: GPL-3.0-or-later
// Tests for the host stack capture used by the freeze watchdog and the sampling profiler.
#include "test_framework.h"

#include "../src/diag/stackwalk.h"

#ifdef _WIN32
#include <windows.h>
#else
#include "nxrt/win_compat.h"
#include <sys/mman.h>
#endif

#include <chrono>
#include <cstdint>
#include <vector>

NXTEST_GROUP(stackwalk)

namespace {

#ifndef _WIN32
struct Mapping {
    void* p = MAP_FAILED;
    ~Mapping() {
        if (p != MAP_FAILED) munmap(p, 8192);
    }
};

// A synthetic frame-pointer chain of `count` records at increasing addresses. The last record's next pointer goes
// backwards, so the walk's order check stops it.
std::vector<uint64_t> make_chain(int count) {
    std::vector<uint64_t> words(static_cast<size_t>(count) * 8, 0);
    const uintptr_t base = reinterpret_cast<uintptr_t>(words.data());
    for (int i = 0; i < count; i++) {
        uint64_t* pair = reinterpret_cast<uint64_t*>(base + static_cast<size_t>(i) * 64);
        pair[0] = i + 1 < count ? base + static_cast<uintptr_t>(i + 1) * 64 : base;
        pair[1] = 0x401000 + static_cast<uint64_t>(i) * 0x10;
    }
    return words;
}
#endif

}  // namespace

NXTEST(walks_a_synthetic_frame_pointer_chain) {
#ifdef _WIN32
    nxtest::skip("frame-pointer chain capture is Linux only");
#else
    constexpr int kFrames = 16;
    std::vector<uint64_t> words = make_chain(kFrames);
    CONTEXT ctx{};
    ctx.Rip = 0x400000;
    ctx.Rbp = reinterpret_cast<uint64_t>(words.data());
    uint64_t frames[32] = {};
    const size_t n = nxrt::detail::capture_stack(&ctx, frames, kFrames);
    CHECK_EQ(n, static_cast<size_t>(kFrames));
    CHECK_EQ(frames[0], static_cast<uint64_t>(0x400000));
    for (int i = 1; i < kFrames; i++)
        CHECK_EQ(frames[i], static_cast<uint64_t>(0x401000 + static_cast<uint64_t>(i - 1) * 0x10));

    // A stale frame pointer ends the walk and keeps the frames already collected.
    ctx.Rbp = 0x10;
    CHECK_EQ(nxrt::detail::capture_stack(&ctx, frames, kFrames), static_cast<size_t>(1));
    CHECK_EQ(frames[0], static_cast<uint64_t>(0x400000));
#endif
}

NXTEST(capture_stays_fast_with_many_mappings) {
#ifdef _WIN32
    nxtest::skip("frame-pointer chain capture is Linux only");
#else
    // Host stacks are outside the runtime's region table. Asking the region kernel layer for readability would read
    // /proc/self/maps for every frame while the sampled thread is suspended. Each separated mapping adds two lines to
    // that file.
    std::vector<Mapping> maps(300);
    for (Mapping& m : maps) {
        m.p = mmap(nullptr, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (m.p != MAP_FAILED) mprotect(m.p, 4096, PROT_NONE);
    }
    constexpr int kFrames = 16;
    constexpr int kReps = 200;
    std::vector<uint64_t> words = make_chain(kFrames);
    CONTEXT ctx{};
    ctx.Rip = 0x400000;
    ctx.Rbp = reinterpret_cast<uint64_t>(words.data());
    uint64_t frames[32] = {};
    const auto t0 = std::chrono::steady_clock::now();
    size_t last = 0;
    for (int i = 0; i < kReps; i++) last = nxrt::detail::capture_stack(&ctx, frames, kFrames);
    const double ms = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count();
    CHECK_EQ(last, static_cast<size_t>(kFrames));
    CHECK_MSG(ms < 300.0, "capture_stack took " + std::to_string(ms) + " ms for " + std::to_string(kReps) + " walks");
#endif
}
