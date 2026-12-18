// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once

#include <atomic>
#include <cstdint>
#include <mutex>
#include <type_traits>

namespace nxrt::extras {

// Source has static storage. The generation is only a cache key. All accesses to the
// shared object, including refreshes of the per-thread copy, hold the same mutex.
template <auto& Source, auto& Mutex, auto& Generation>
auto live_snapshot() {
    static thread_local uint64_t seen = UINT64_MAX;
    static thread_local std::remove_reference_t<decltype(Source)> cached{};
    if (seen != Generation.load(std::memory_order_acquire)) {
        std::lock_guard lock(Mutex);
        cached = Source;
        seen = Generation.load(std::memory_order_relaxed);
    }
    return cached;
}

struct CaptureStatus {
    bool attempted = false;
    bool valid = false;
    bool begin() {
        if (attempted) return false;
        attempted = true;
        return true;
    }
};

struct PendingReadback {
    uint64_t serial = 0;
    bool retire(uint64_t completed) {
        if (!serial || completed < serial) return false;
        serial = 0;
        return true;
    }
};

}  // namespace nxrt::extras
