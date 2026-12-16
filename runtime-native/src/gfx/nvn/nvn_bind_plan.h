// SPDX-License-Identifier: GPL-3.0-or-later
// The decisions a mirror_capture bind makes before it touches Vulkan: whether the range fits one
// chunk, which chunk it starts in, and the offset/available pair the caller hands to the binding.
// Pure, so the escape cases are covered by tests instead of by playing the game and reading a counter.
#pragma once

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <vector>

namespace nxrt::nvn {

// Range-access categories used by the standalone binding-policy model below. The live renderer
// uses the chunk and extent helpers without a submission-wide readiness scan.
enum class BindAccess : uint8_t {
    MirrorRead = 0,   // resolved through mirror_capture_bind/resolve_read/resolve_buffer mirror path
    GpuWrite = 1,     // replay writes it from command data only (UpdateUniformBuffer, reports)
    HostSnapshot = 2, // replay reads a small CPU value; the submit scan snapshots it at submit time
};

// What produced a range, for bounded diagnostics and for the tests that pin the classification.
enum class BindOp : uint8_t {
    DrawBind = 0,
    Vertex,
    Index,
    Uniform,
    Storage,
    UniformAsStorage,
    HandleWord,
    Xfb,
    Clear,
    Copy,
    UpdateUniform,
    Report,
    DrawIndirect,
    DispatchIndirect,
    IndexConvert,
    PushConstants,
    CameraUniform,
    ConditionalReport,
    UniformPatch,   // a uniform block copied for scaling, unaligned binding or temporal jitter
    Count
};

inline const char* bind_access_name(BindAccess a) {
    switch (a) {
        case BindAccess::MirrorRead: return "mirror read";
        case BindAccess::GpuWrite: return "gpu write";
        case BindAccess::HostSnapshot: return "host snapshot";
    }
    return "?";
}

inline const char* bind_op_name(BindOp op) {
    switch (op) {
        case BindOp::DrawBind: return "draw bind";
        case BindOp::Vertex: return "vertex";
        case BindOp::Index: return "index";
        case BindOp::Uniform: return "uniform";
        case BindOp::Storage: return "storage";
        case BindOp::UniformAsStorage: return "uniform as storage";
        case BindOp::HandleWord: return "handle word";
        case BindOp::Xfb: return "xfb";
        case BindOp::Clear: return "clear";
        case BindOp::Copy: return "copy";
        case BindOp::UpdateUniform: return "update uniform";
        case BindOp::Report: return "report";
        case BindOp::DrawIndirect: return "draw indirect";
        case BindOp::DispatchIndirect: return "dispatch indirect";
        case BindOp::IndexConvert: return "index conversion";
        case BindOp::PushConstants: return "push constants";
        case BindOp::CameraUniform: return "camera uniform";
        case BindOp::ConditionalReport: return "conditional report";
        case BindOp::UniformPatch: return "uniform patch";
        case BindOp::Count: break;
    }
    return "?";
}

// Why a bind stayed in the pool instead of being served from the copy. The order is the order the
// checks run in; the caller counts each one separately (g_cap_esc), so new values go at the end.
enum class BindEscape : uint8_t {
    None = 0,
    NoPool,     // no pool covered the address, or the size resolved to zero
    TooBig,     // past the page cap, or the range runs past the chunk it starts in
    NoMirror,   // the pool has no copy, or the range runs past its pages
    NoChunk,    // the chunk covering the first page has no buffer yet
};

struct BindPlan {
    BindEscape escape = BindEscape::NoPool;
    uint64_t size = 0;         // the size used: a zero request resolves to what the pool had left
    uint64_t first_page = 0;
    uint64_t last_page = 0;
    size_t chunk = 0;
    uint64_t chunk_lo = 0;
    uint64_t chunk_hi = 0;
    uint64_t offset = 0;       // poff - chunk_lo, the dstOffset of the binding
    uint64_t avail = 0;        // chunk_hi - poff, what is left of the chunk from here
    bool ok() const { return escape == BindEscape::None; }
};

// A zero request means "whatever is available from this address", not "nothing".
inline uint64_t bind_plan_size(uint64_t requested, uint64_t avail) { return requested ? requested : avail; }

// The uniform-block descriptor binds up to one matrix row of slack past the declared block,
// clamped to 64 KiB: the console's flat constant buffer lets a shader read that row. Planning and
// replay use the same normalized extent so the extra row's pages are captured and validated.
inline constexpr uint64_t kUniformBlockSlackBytes = 64;
inline constexpr uint64_t kUniformBlockMaxBytes = 65536;
inline uint64_t uniform_block_plan_size(uint64_t declared) {
    const uint64_t base = declared ? declared : kUniformBlockMaxBytes;
    return base > kUniformBlockMaxBytes - kUniformBlockSlackBytes ? kUniformBlockMaxBytes : base + kUniformBlockSlackBytes;
}

// Write-intent model for storage bindings:
// compute storage is always writable; a graphics storage binding may be read-only when reflection
// says it does not write and the optional read-only override is on.
struct StorageWriteIntent {
    bool gpu_written = false;
    bool write_back = false;
    bool gfx_no_wb = false;
};
inline StorageWriteIntent storage_write_intent(int nvn_stage, bool reflection_written, bool readonly_override, bool gfx_storage_writeback) {
    StorageWriteIntent i;
    i.gpu_written = !(readonly_override && nvn_stage != 5 && !reflection_written);
    i.write_back = i.gpu_written && (gfx_storage_writeback || nvn_stage == 5);
    i.gfx_no_wb = i.gpu_written && !i.write_back;
    return i;
}

// Zero-size write provenance means "the bytes available from this offset"; a write past the pool
// is clamped to the bytes the pool owns. Returns the clamped length (0: nothing to mark).
inline uint64_t normalize_write_extent(uint64_t offset, uint64_t size, uint64_t pool_size) {
    if (!pool_size || offset >= pool_size) return 0;
    const uint64_t avail = pool_size - offset;
    return size ? (size < avail ? size : avail) : avail;
}

// Conditional rendering reads the two counter words the replay's report_counter() consults:
// the 64-bit counter at address and the one at address + 16. A zero address reads nothing.
inline int conditional_report_reads(uint64_t address, uint64_t addr_out[2], uint64_t size_out[2]) {
    if (!address) return 0;
    addr_out[0] = address;
    size_out[0] = sizeof(uint64_t);
    if (address > UINT64_MAX - 16) return 1;
    addr_out[1] = address + 16;
    size_out[1] = sizeof(uint64_t);
    return 2;
}

// A camera uniform upload may be reused only while the address, extent, target shape, frame and
// every source byte match. A new matrix at the same address is a different version.
inline bool camera_uniform_version_matches(uint64_t prev_addr, uint64_t prev_extent, uint32_t prev_w, uint32_t prev_h, uint64_t prev_frame,
                                           const uint8_t* prev_bytes, uint64_t addr, uint64_t extent, uint32_t w, uint32_t h, uint64_t frame,
                                           const uint8_t* bytes) {
    if (!prev_bytes || !bytes || prev_addr != addr || prev_extent != extent || prev_w != w || prev_h != h || prev_frame != frame) return false;
    return extent != 0 && std::memcmp(prev_bytes, bytes, static_cast<size_t>(extent)) == 0;
}

// The chunk a page index starts in. Pages are 4 KiB and a chunk holds one granule, so several pages
// share one chunk; the caller resolves the buffer for this index before asking for the bounds.
inline size_t bind_plan_chunk_of(uint64_t first_page, uint64_t page_bytes, uint64_t granule) {
    return granule ? static_cast<size_t>(first_page * page_bytes / granule) : 0;
}

// [ci * granule, min(pool_bytes, ci * granule + granule + overlap)). `overlap` is zero when the copy
// is off; the capture path passes max(kMirrorCaptureOverlap, import_overlap()) so a binding that
// crosses a stride boundary still lands in one chunk.
inline void bind_chunk_bounds(size_t ci, uint64_t granule, uint64_t pool_bytes, uint64_t overlap,
                              uint64_t* lo, uint64_t* hi) {
    const uint64_t a = static_cast<uint64_t>(ci) * granule;
    const uint64_t b = std::min<uint64_t>(pool_bytes, a + granule + overlap);
    *lo = a;
    *hi = b > a ? b : a;
}

// The whole decision, with the Vulkan calls left to the caller. `has_chunk(first_page)` reports
// whether the chunk that page starts in has a buffer; it is a callable so this stays independent of
// the pool type. The caller has already resolved the address, so a missing pool or an unknown owner
// is its own NoPool and never reaches here.
template <class ChunkFn>
inline BindPlan plan_bind(uint64_t poff, uint64_t requested_size, uint64_t avail, uint64_t pool_bytes,
                          uint64_t npages, uint64_t page_bytes, uint64_t granule, uint64_t overlap,
                          uint64_t max_pages, ChunkFn&& has_chunk) {
    BindPlan p;
    p.size = bind_plan_size(requested_size, avail);
    if (!p.size || !page_bytes) return p;                    // stays NoPool
    p.first_page = poff / page_bytes;
    p.last_page = (poff + p.size - 1) / page_bytes;
    if (p.last_page - p.first_page + 1 > max_pages) { p.escape = BindEscape::TooBig; return p; }
    if (!npages || p.last_page >= npages) { p.escape = BindEscape::NoMirror; return p; }
    if (!has_chunk(p.first_page)) { p.escape = BindEscape::NoChunk; return p; }
    p.chunk = bind_plan_chunk_of(p.first_page, page_bytes, granule);
    bind_chunk_bounds(p.chunk, granule, pool_bytes, overlap, &p.chunk_lo, &p.chunk_hi);
    if (poff < p.chunk_lo || poff + p.size > p.chunk_hi) { p.escape = BindEscape::TooBig; return p; }
    p.offset = poff - p.chunk_lo;
    p.avail = p.chunk_hi - poff;
    p.escape = BindEscape::None;
    return p;
}

// Standalone capture-readiness model used by binding-policy tests. These decisions are not
// wired into the live submission path.
struct CaptureBindRange {
    uint64_t addr = 0;
    uint64_t size = 0;
};

// Why a submission has to run synchronously. FirstUse is only a request for the submit-time capture:
// it becomes a synchronous fallback when that capture cannot complete.
enum class CaptureSyncReason : uint8_t {
    None = 0,
    NoMirrorPool,     // a pool address with no capture mirror
    RangePastPool,    // the bind extends past the pool's bytes
    ZeroSize,         // the bind resolves to no bytes
    PlanEscaped,      // the chunk plan leaves the bind in the live pool
    ChunkMissing,     // the mirror chunk holding the bind has not been created yet
    StableSpanEpoch,  // a stable span was filled in an older mapping generation
    SpanNotReady,     // a tracked span covering the bind has no current copy
    InvalidRetained,  // a page was copied before and is no longer current; a refill is not a first use
    FirstUseCapture,  // pages can be captured from the pool at the submit call
    SpanLost,         // the submit-time capture lost a page of a tracked span
    LargeUncovered,   // a large bind has no ready span
    CaptureRefused,   // the submit-time capture could not complete (refused arm or upload)
    DeferredRead,     // a copy or deferred push constant reads or writes pool memory outside a binding
    LiveGuestRead,    // the replay reads host memory directly and no snapshot can be taken
    ProgramUnlinked,  // a bound program may be relinked before replay and publish stages the plan did not see
    TextureSourceRead, // a referenced mutable texture would read its storage after the submit call
    Count
};

inline const char* capture_sync_reason_name(CaptureSyncReason r) {
    switch (r) {
        case CaptureSyncReason::NoMirrorPool: return "no mirror";
        case CaptureSyncReason::RangePastPool: return "range past pool";
        case CaptureSyncReason::ZeroSize: return "zero size";
        case CaptureSyncReason::PlanEscaped: return "plan escaped";
        case CaptureSyncReason::ChunkMissing: return "chunk missing";
        case CaptureSyncReason::StableSpanEpoch: return "stable span epoch";
        case CaptureSyncReason::SpanNotReady: return "span not ready";
        case CaptureSyncReason::InvalidRetained: return "invalid retained";
        case CaptureSyncReason::FirstUseCapture: return "first use capture";
        case CaptureSyncReason::SpanLost: return "span lost";
        case CaptureSyncReason::LargeUncovered: return "large uncovered";
        case CaptureSyncReason::CaptureRefused: return "capture refused";
        case CaptureSyncReason::DeferredRead: return "deferred read";
        case CaptureSyncReason::LiveGuestRead: return "live guest read";
        case CaptureSyncReason::ProgramUnlinked: return "program unlinked";
        case CaptureSyncReason::TextureSourceRead: return "texture source read";
        case CaptureSyncReason::None:
        case CaptureSyncReason::Count: break;
    }
    return "none";
}

// Whether a submission runs the submit-time bind safety scan. An asynchronous submission can be
// overtaken by the guest's next frame regardless of present_ahead: present_ahead = 0 waits for the
// replay recording, not for the GPU. Only a synchronous submission waits for the GPU and needs no scan.
inline bool capture_bind_scan_active(bool mirror_capture, bool async_submit) {
    return mirror_capture && async_submit;
}

// A first-use capture arm can give up on a busy lock/table within [memory] ww_arm_wait_ms. A synchronous
// submission then waits for the GPU, so reading the live pool is safe; an asynchronous submission has
// already been queued without that wait (PA0's present drains replay, not the GPU), so it must wait for
// the lock and capture instead of serving the bind from the live pool.
inline bool capture_arm_waits_for_busy_lock(bool submission_async, bool busy_lock_refusal) {
    return submission_async && busy_lock_refusal;
}

// Whether a buffer bind in a queued submission may read the pool's live bytes instead of a captured
// copy. A pool without a mirror or a range the chunk plan leaves in the pool must run synchronously.
// A ready span covers its range, including a stable span whose mapping generation is still current:
// the span holds the snapshot of the submission that is queued and a later mapping change makes the
// next submission refill it. Pages that are not valid yet are either stable pages captured at the
// current generation, or a request to capture them from the pool at the submit call. A page that
// already had a copy and lost it (GPU-written, released, lost capture) keeps the synchronous refill.
struct CaptureBindReadiness {
    bool pool = false;              // the address belongs to an imported pool
    bool mirror = false;            // the pool has a capture mirror
    bool span_ready = false;        // a ready large span covers the range at this mapping generation
    bool span_stable_stale = false; // a covering stable span came from an older mapping generation
    bool span_not_ready = false;    // a covering tracked span has no current copy
    bool plan_ok = false;           // the chunk bind plan fits the mirror chunk geometry
    bool chunk_missing = false;     // the mirror chunk the bind lands in has no buffer yet
    bool pages_valid = false;       // every page of the range is current in the capture copy
    bool stable_pages = false;      // every non-valid page is a stable page captured at this generation
    bool capturable_pages = false;  // every non-valid page is a first use or a stable page of an older generation
    bool invalid_retained = false;  // a non-valid page already had a copy and lost it
    bool safe_backing = false;      // the pool's bytes cannot be written by the CPU (device-local/immutable)
};

struct CaptureBindDecision {
    bool needs_sync = false;
    bool request_capture = false;
    CaptureSyncReason reason = CaptureSyncReason::None;
};

inline CaptureBindDecision capture_bind_decision(const CaptureBindReadiness& s) {
    CaptureBindDecision d;
    if (!s.pool) return d;                                  // the dummy buffer, no live guest bytes
    if (!s.mirror) {
        if (s.safe_backing) return d;                       // device-local/immutable bytes cannot change under the queue
        d.needs_sync = true;
        d.reason = CaptureSyncReason::NoMirrorPool;
        return d;
    }
    if (s.span_ready) return d;                             // the span snapshot is current for this submission
    if (s.span_stable_stale) { d.needs_sync = true; d.reason = CaptureSyncReason::StableSpanEpoch; return d; }
    if (s.span_not_ready) { d.needs_sync = true; d.reason = CaptureSyncReason::SpanNotReady; return d; }
    if (!s.plan_ok) { d.needs_sync = true; d.reason = CaptureSyncReason::PlanEscaped; return d; }
    if (s.chunk_missing) { d.needs_sync = true; d.reason = CaptureSyncReason::ChunkMissing; return d; }
    if (s.pages_valid || s.stable_pages) return d;
    if (s.invalid_retained) { d.needs_sync = true; d.reason = CaptureSyncReason::InvalidRetained; return d; }
    if (s.capturable_pages) { d.request_capture = true; d.reason = CaptureSyncReason::FirstUseCapture; return d; }
    d.needs_sync = true;
    d.reason = CaptureSyncReason::InvalidRetained;
    return d;
}

inline bool capture_bind_needs_sync(const CaptureBindReadiness& s) {
    return capture_bind_decision(s).needs_sync;
}

// The submit scan decision for one range with the replay path that will consume it. A write from
// command data or a CPU snapshot taken at submit has no mirror-readiness dependency; only a range
// the replay binds through the pool copy is checked against the mirror.
inline CaptureBindDecision capture_bind_decision_for(const CaptureBindReadiness& s, BindAccess access) {
    if (access != BindAccess::MirrorRead) return CaptureBindDecision{};
    return capture_bind_decision(s);
}

// Diagnostic model for grouping no-mirror ranges by pool identity, flags, range and operation.
// The bounded rolling window can identify recurring signatures without logging every bind.
struct NoMirrorSignature {
    uint64_t pool = 0;        // pool identity: the pool's GPU base
    uint64_t pool_bytes = 0;  // pool size at the observation
    uint64_t offset = 0;      // offset inside the pool
    uint64_t size = 0;        // bound range length
    uint32_t flags = 0;       // pool flags
    BindOp op = BindOp::DrawBind;
    BindAccess access = BindAccess::MirrorRead;
    bool operator==(const NoMirrorSignature& o) const {
        return pool == o.pool && pool_bytes == o.pool_bytes && offset == o.offset && size == o.size &&
               flags == o.flags && op == o.op && access == o.access;
    }
};

struct NoMirrorWindowSummary {
    NoMirrorSignature sig;
    uint64_t count = 0;       // occurrences in the window being closed
    uint64_t total = 0;       // occurrences while the signature stayed in the table
    uint32_t windows = 0;     // consecutive closed windows the signature appeared in, including this one
};

// Fixed-capacity rolling-window histogram of no-mirror bind signatures. Every 10 s window reports
// only its dominant signatures; when the table is full the least frequent entry is evicted, so
// memory and log volume stay bounded regardless of how many ranges fail.
class RollingNoMirrorSignatures {
public:
    explicit RollingNoMirrorSignatures(size_t max_entries = 16) : entries_(std::max<size_t>(1, max_entries)) {}

    void add(const NoMirrorSignature& sig) {
        for (Entry& e : entries_) {
            if (e.used && e.sig == sig) {
                ++e.window_count;
                ++e.total;
                return;
            }
        }
        for (Entry& e : entries_) {
            if (!e.used) {
                e = Entry{};
                e.used = true;
                e.sig = sig;
                e.window_count = 1;
                e.total = 1;
                return;
            }
        }
        size_t victim = 0;
        for (size_t i = 1; i < entries_.size(); ++i) {
            const Entry& a = entries_[i];
            const Entry& b = entries_[victim];
            if (a.window_count < b.window_count ||
                (a.window_count == b.window_count && a.total < b.total))
                victim = i;
        }
        ++evicted_;
        entries_[victim] = Entry{};
        entries_[victim].used = true;
        entries_[victim].sig = sig;
        entries_[victim].window_count = 1;
        entries_[victim].total = 1;
    }

    // Dominant signatures of the open window, sorted by occurrence count. Does not close the window.
    size_t top(size_t max_report, NoMirrorWindowSummary* out) const {
        if (!out || !max_report) return 0;
        std::vector<NoMirrorWindowSummary> tmp;
        tmp.reserve(entries_.size());
        for (const Entry& e : entries_) {
            if (!e.used || !e.window_count) continue;
            NoMirrorWindowSummary r;
            r.sig = e.sig;
            r.count = e.window_count;
            r.total = e.total;
            r.windows = (e.last_seen != 0 && e.last_seen + 1 == window_) ? e.windows + 1 : 1;
            tmp.push_back(r);
        }
        std::sort(tmp.begin(), tmp.end(), [](const NoMirrorWindowSummary& a, const NoMirrorWindowSummary& b) {
            if (a.count != b.count) return a.count > b.count;
            if (a.total != b.total) return a.total > b.total;
            if (a.sig.pool != b.sig.pool) return a.sig.pool < b.sig.pool;
            if (a.sig.offset != b.sig.offset) return a.sig.offset < b.sig.offset;
            if (a.sig.size != b.sig.size) return a.sig.size < b.sig.size;
            if (a.sig.op != b.sig.op) return static_cast<uint8_t>(a.sig.op) < static_cast<uint8_t>(b.sig.op);
            return static_cast<uint8_t>(a.sig.access) < static_cast<uint8_t>(b.sig.access);
        });
        const size_t n = std::min(max_report, tmp.size());
        for (size_t i = 0; i < n; ++i) out[i] = tmp[i];
        return n;
    }

    // Closes the open window: consecutive-window counts advance and the per-window counts reset.
    void end_window() {
        for (Entry& e : entries_) {
            if (!e.used) continue;
            if (e.window_count) {
                e.windows = (e.last_seen != 0 && e.last_seen + 1 == window_) ? e.windows + 1 : 1;
                e.last_seen = window_;
                e.window_count = 0;
            }
        }
        ++window_;
    }

    uint32_t window() const { return window_; }
    uint64_t evicted() const { return evicted_; }
    size_t tracked() const {
        size_t n = 0;
        for (const Entry& e : entries_) n += e.used ? 1 : 0;
        return n;
    }

private:
    struct Entry {
        bool used = false;
        NoMirrorSignature sig;
        uint64_t window_count = 0;
        uint64_t total = 0;
        uint32_t windows = 0;
        uint32_t last_seen = 0;
    };
    std::vector<Entry> entries_;
    uint32_t window_ = 1;
    uint64_t evicted_ = 0;
};

// How the window report names a signature's mirror state: a pool whose lazy mirror appeared is
// creation, while one that stays without a mirror is a persistent failure.
inline const char* no_mirror_mirror_state_name(bool mirror_present, uint32_t windows) {
    if (mirror_present) return "created";
    return windows > 1 ? "absent persistent" : "absent new";
}

// The replay path a bind's access class uses when its submission runs.
inline const char* bind_replay_resolution_name(BindAccess a) {
    switch (a) {
        case BindAccess::MirrorRead: return "mirror bind";
        case BindAccess::GpuWrite: return "command write";
        case BindAccess::HostSnapshot: return "submit snapshot";
    }
    return "?";
}

}  // namespace nxrt::nvn
