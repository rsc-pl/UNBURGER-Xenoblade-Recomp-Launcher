// SPDX-License-Identifier: GPL-3.0-or-later
// Internal sampling profiler counters for its regression tests.
#pragma once

#include <cstdint>

namespace nxrt::detail {

struct SamplerStats {
    uint64_t attempts = 0;       // SuspendThread calls made on candidate threads
    uint64_t samples = 0;        // samples recorded in the last run
    uint64_t timeouts = 0;       // SuspendThread timeouts
    uint64_t failed = 0;         // other SuspendThread failures
    uint64_t suspend_ns = 0;     // total wall time from SuspendThread through ResumeThread in the last run
    uint64_t max_suspend_ns = 0; // longest single suspend interval in the last run
    double elapsed_s = 0;        // wall time of the last run
};

// Counters for the last prof_sampler_start()/prof_sampler_stop() run. Read after the sampler has stopped.
SamplerStats sampler_stats();

}  // namespace nxrt::detail
