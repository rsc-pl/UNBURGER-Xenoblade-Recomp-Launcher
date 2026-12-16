// SPDX-License-Identifier: GPL-3.0-or-later
// [nvn] prep_mode: the order in which the background pipeline lanes run.
//
// A draw can be held back by four kinds of work:
//
//   translation    a missing shader block is translated to SPIR-V and a shader module is created   (background or at the draw)
//   GPL part       the driver compiles a pre-raster or fragment part                                (background or at the draw)
//   final link     the four parts are linked into the pipeline                                      (always at the draw)
//   sync dep       the draw waits for a part that is being built                                    (always at the draw)
//
// Only the translation and GPL creation of a program the game has set but not yet drawn with are a guess. The pipeline
// key file, the whole-pipeline prewarm and the parts a waiting draw or a recorded command buffer needs are not. With
// prep_mode = balanced every lane runs in its usual order and the worker pacing decides how much CPU each item may
// take. With prep_mode = smooth a guessed part gives way to the parts of a waiting draw and of a recorded command
// buffer while frames flow. After prep_starve_ms one guessed part still runs, so the guess makes progress. The final
// link and the sync dependency are never delayed by this policy.
#pragma once

#include <cstdint>
#include <string_view>

namespace nxrt::nvn::be::gpu {

enum class PrepMode : uint8_t { Balanced, Smooth };

inline PrepMode prep_mode_from_string(std::string_view value) {
    if (value == "smooth") return PrepMode::Smooth;
    return PrepMode::Balanced;               // "balanced", empty and unknown
}

enum class PrepWork : uint8_t { Translation, GplPart, FinalLink, SyncDep };

// Translation and GPL creation of an unbound program are the only speculative work. A final link and a sync
// dependency are on the draw's critical path and are never held.
inline bool prep_work_is_speculative(PrepWork work) {
    return work == PrepWork::Translation || work == PrepWork::GplPart;
}

// True when `work` may start now. `urgent_pending`: a waiting draw or a recorded command buffer needs a part.
// `held_ms`: how long the speculative lanes have been held back by frames flowing with urgent work pending.
// `starve_ms` 0 disables the forced catch-up: speculative work then waits until the urgent work drains.
inline bool prep_work_may_run(PrepMode mode, PrepWork work, bool frames_flowing, bool urgent_pending, int64_t held_ms, int64_t starve_ms) {
    if (!prep_work_is_speculative(work)) return true;
    if (mode != PrepMode::Smooth) return true;
    if (!frames_flowing || !urgent_pending) return true;
    if (starve_ms <= 0) return false;
    return held_ms >= starve_ms;
}

enum class PrepChoice : uint8_t { None, SyncDep, Imminent, KeyfileParts, ColdParts };

// The next queue a worker should take an item from. `sync_queued`: a draw is waiting for a part. `imminent_queued`:
// a program a command buffer was recorded with needs a part. `keyfile_queued`: the pipeline key file's parts.
// `cold_queued`: parts of a program the game has set but not yet drawn with.
inline PrepChoice prep_choose(PrepMode mode, bool frames_flowing, bool sync_queued, bool imminent_queued, bool keyfile_queued, bool cold_queued,
                              int64_t held_ms, int64_t starve_ms) {
    if (sync_queued) return PrepChoice::SyncDep;
    const bool cold_may = cold_queued && prep_work_may_run(mode, PrepWork::GplPart, frames_flowing, imminent_queued, held_ms, starve_ms);
    // The bounded catch-up lets one guessed part run ahead of an imminent one. It never goes ahead of a waiting draw.
    if (cold_may && mode == PrepMode::Smooth && frames_flowing && imminent_queued && starve_ms > 0 && held_ms >= starve_ms) return PrepChoice::ColdParts;
    if (imminent_queued) return PrepChoice::Imminent;
    if (keyfile_queued) return PrepChoice::KeyfileParts;
    if (cold_may) return PrepChoice::ColdParts;
    return PrepChoice::None;
}

}  // namespace nxrt::nvn::be::gpu
