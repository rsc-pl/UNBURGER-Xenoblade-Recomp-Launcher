// SPDX-License-Identifier: GPL-3.0-or-later
// Explicit submission outcomes, fault-injection boundaries, emission accounting and host coherence
// diagnostics used by the submission transaction tests. The state transitions are pure so tests can
// check them without a device; the production implementation lives in nvn_gpu.cpp, nvn_replay.cpp,
// nvn_gpu_pool.cpp and vk_device.cpp.
#pragma once

#include <atomic>
#include <cstdint>
#include <functional>
#include <memory>
#include <new>

namespace nxrt::nvn::be {
struct Sync;
}

namespace nxrt::nvn::be::gpu {

enum class SubmitState : uint8_t {
    Reserved = 0,      // job and bookkeeping allocated, no serial assigned yet
    Queued,            // serial, fences and ownership record committed together
    Recorded,          // replay finished recording its command buffer(s)
    Submitted,         // the queue accepted the command buffer(s) of the submission
    Retired,           // the GPU timeline passed the serial and the submission succeeded
    FailedCancelled,   // terminal failure; cleanup signal (if any) is not content success
};

inline const char* submit_state_name(SubmitState s) {
    switch (s) {
        case SubmitState::Reserved: return "reserved";
        case SubmitState::Queued: return "queued";
        case SubmitState::Recorded: return "recorded";
        case SubmitState::Submitted: return "submitted";
        case SubmitState::Retired: return "retired";
        case SubmitState::FailedCancelled: return "failed-cancelled";
    }
    return "?";
}

inline bool submit_state_is_terminal(SubmitState s) {
    return s == SubmitState::Retired || s == SubmitState::FailedCancelled;
}

inline bool submit_state_is_failure(SubmitState s) { return s == SubmitState::FailedCancelled; }

// A submission moves forward through the explicit stages; any live stage may fail to the terminal
// FailedCancelled state. A retired or failed submission never transitions again.
inline bool submit_state_transition_allowed(SubmitState from, SubmitState to) {
    if (from == SubmitState::FailedCancelled || from == SubmitState::Retired) return false;
    if (to == SubmitState::FailedCancelled) return true;
    switch (from) {
        case SubmitState::Reserved: return to == SubmitState::Queued;
        case SubmitState::Queued: return to == SubmitState::Recorded;
        case SubmitState::Recorded: return to == SubmitState::Submitted;
        case SubmitState::Submitted: return to == SubmitState::Retired;
        default: return false;
    }
}

// Per-submission outcome shared by the admitting thread, the render thread and the retirement path.
struct SubmitOutcome {
    std::atomic<SubmitState> state{SubmitState::Reserved};
    std::atomic<int32_t> error{0};
    std::atomic<uint64_t> serial{0};
    std::atomic<uint64_t> generation{0};
    std::atomic<uint32_t> split_parts{0};
    std::atomic<uint32_t> submitted_parts{0};
    std::atomic<bool> cleanup_signal{false};   // a cleanup signal was emitted for a failed submission
    std::atomic<bool> content_lost{false};

    bool transition(SubmitState to) {
        SubmitState cur = state.load(std::memory_order_acquire);
        for (;;) {
            if (cur == to) return true;
            if (!submit_state_transition_allowed(cur, to)) return false;
            if (state.compare_exchange_weak(cur, to, std::memory_order_acq_rel, std::memory_order_acquire)) return true;
        }
    }
    bool fail(int32_t err) {
        SubmitState cur = state.load(std::memory_order_acquire);
        // Publish the first cause before FailedCancelled is visible. Cleanup or a later
        // wait error must not replace the error that actually cancelled the submission.
        if (submit_state_is_terminal(cur)) return false;
        int32_t empty = 0;
        error.compare_exchange_strong(empty, err, std::memory_order_acq_rel, std::memory_order_acquire);
        while (!submit_state_is_terminal(cur)) {
            if (state.compare_exchange_weak(cur, SubmitState::FailedCancelled,
                                            std::memory_order_acq_rel, std::memory_order_acquire)) return true;
        }
        return false;
    }
    SubmitState get() const { return state.load(std::memory_order_acquire); }
    bool failed() const { return get() == SubmitState::FailedCancelled; }
    // Content success exists only after a successful retirement, never from a cleanup signal.
    bool content_ok() const { return get() == SubmitState::Retired && !content_lost.load(std::memory_order_acquire); }
};

// Physical retirement and content success are separate. A failed outcome alone is not
// completion. Idle coverage must refer only to closed, previously issued work.
inline bool physical_release_ready(uint64_t serial, uint64_t recording, uint64_t completed,
                                   uint64_t idle_through, bool device_lost) {
    if (recording && serial >= recording) return false;
    return device_lost || serial <= completed || serial <= idle_through;
}

// Monotonic fence arming: an older recording never lowers a newer serial already armed on the sync.
template <class SerialAtomic, class ArmedAtomic>
inline void transaction_arm_sync(SerialAtomic* serial, ArmedAtomic* armed, uint64_t value) {
    if (!serial || !armed || !value) return;
    uint64_t cur = serial->load(std::memory_order_relaxed);
    while (cur < value && !serial->compare_exchange_weak(cur, value, std::memory_order_release, std::memory_order_relaxed)) {}
    if (armed->load(std::memory_order_relaxed) != true) armed->store(true, std::memory_order_release);
}

// ---- fault injection (tests only; disabled by default) ---------------------------------------------------------------
enum class FaultPoint : uint8_t {
    AdmissionAllocate = 0,     // job/bookkeeping allocation before dirty state or a serial is consumed
    EnqueueAllocate,           // queue node allocation after the scan, before a serial is assigned
    CaptureAllocate,           // an allocation inside mirror_capture_take
    CaptureArena,              // a capture arena allocation boundary
    CapturePoll,               // write-watch poll boundary
    CaptureArm,                // first-use arm boundary
    RecordStart,               // before replay recording starts
    RecordThrowAfterSplit,     // recording throws after at least one split part was submitted
    SubmitQueue,               // ordinary vkQueueSubmit2 returns the configured result
    SplitSubmitQueue,          // split_flush vkQueueSubmit2 returns the configured result
    PresentSubmit,             // merged present submit returns the configured result
    Retirement,                // retirement path sees the configured result
    OptionalPrepass,           // early-Z pre-pass lookup fails; the required draw keeps its own order
    RequiredPipelineLookup,    // required draw pipeline lookup returns null once; the next draw retries
    PipelineBuild,             // one pipeline creation returns null; the next lookup retries the cached-null entry
    SplitPostSubmitAllocate,   // split_flush allocation or begin fails after a successful queue submit
    ProducerReadbackAllocate,  // producer readback buffer allocation fails
    ProducerDependencyWait,    // exact split-token wait returns the configured result
    CommitAllocate,            // admission record/outcome/ledger pre-insert allocation fails before serial commit
    HoldRetirement,            // keep completed work in the retirement queue
    Count
};

constexpr int32_t kFaultThrow = 0x7fff0001;   // arm value that makes an allocation boundary throw std::bad_alloc

void replay_cancel_current();
bool replay_is_cancelled();
void defer_commit(uint64_t serial, std::function<void()> fn);
void test_arm_fault(FaultPoint p, int32_t code, int32_t count = 1);
void test_clear_faults();
int32_t test_fault_take(FaultPoint p, int32_t default_code = 0);

inline void transaction_fault_point(FaultPoint p, int32_t default_code = 0) {
    if (test_fault_take(p, default_code) == kFaultThrow) throw std::bad_alloc();
}

struct SubmissionStats {
    uint64_t reserved = 0, queued = 0, recorded = 0, submitted = 0, retired = 0, failed_cancelled = 0;
    uint64_t rejected_reentry = 0, rejected_depth = 0, rejected_alloc = 0;
    uint64_t split_flushed = 0, split_failed = 0;
    uint64_t split_token_waits = 0;   // exact acceptance-token waits for one split part (no device idle)
    uint64_t merged_presents = 0, merged_present_failed = 0;
    uint64_t readback_commits = 0, readback_suppressed = 0;
    uint64_t serial_holes = 0;
    uint64_t failed_serial_waits = 0;
};
SubmissionStats submission_stats();
void reset_submission_stats_for_test();

// Bind a live fence observer to the durable result of its ticket. The sync keeps a strong
// reference to the outcome, so a guest can still observe the real result after telemetry history
// rolls over. Serial 0 or a ticket that was never admitted leaves the fence unbound.
void bind_sync_outcome(nxrt::nvn::be::Sync* sync, uint64_t serial);

// Query the retained outcome of one serial (bounded history of recent serials).
bool submission_outcome_for_serial(uint64_t serial, SubmitState* state, int32_t* error);
bool submission_serial_failed(uint64_t serial);
bool submission_serial_succeeded(uint64_t serial);
uint64_t last_failed_serial();
void submission_note_readback_suppressed_for_test();

// ---- required draw emission accounting (nvn_replay.cpp) ---------------------------------------------------------------
struct EmissionStats {
    uint64_t guest_requests = 0;          // every draw operation the guest recorded
    uint64_t eligible = 0;                // requests that passed begin_draw
    uint64_t emitted_required = 0;        // required vkCmdDraw* commands emitted
    uint64_t emitted_prepass = 0;         // optional depth-prepass commands emitted
    uint64_t culls = 0;                   // intentional zero-work decisions
    uint64_t failures = 0;                // unsupported or failed commands
    uint64_t ordinary_requests = 0, ordinary_emitted = 0;
    uint64_t converted_requests = 0, converted_emitted = 0;
    uint64_t quad_split_requests = 0, quad_split_emitted = 0;
    uint64_t indirect_requests = 0, indirect_emitted = 0;
    uint64_t converted_indirect_commands = 0;
    uint64_t xfb_requests = 0, xfb_emitted = 0;
    uint64_t multi_command_ops = 0;
};
EmissionStats emission_stats();
void emission_reset_for_test();

// Test-only inspection of one capture: how many captured runs and failed pages it holds.
size_t mirror_capture_test_run_count(const std::shared_ptr<void>& cap);
size_t mirror_capture_test_lost_count(const std::shared_ptr<void>& cap);

// ---- host memory coherence diagnostics (vk_device.cpp) ----------------------------------------------------------------
struct HostCoherenceStats {
    uint64_t flush_calls = 0, flush_failures = 0;
    uint64_t invalidate_calls = 0, invalidate_failures = 0;
    uint64_t noncoherent_buffer_allocs = 0, coherent_buffer_allocs = 0;
    uint64_t import_types_rejected_noncoherent = 0;
    uint64_t import_types_accepted_coherent = 0;
    uint64_t dummy_flushes = 0, dummy_flush_failures = 0;
};
HostCoherenceStats host_coherence_stats();
void host_coherence_reset_for_test();
void host_coherence_note_import_type(bool coherent);
void host_coherence_note_dummy_flush(bool ok);

// Pure helper for external host-pointer imports: prefer a HOST_VISIBLE|HOST_COHERENT type from
// `memory_type_bits`; return false (and whether a visible but non-coherent type existed) when none is coherent.
inline bool select_coherent_host_import_type(uint32_t memory_type_bits, const uint32_t* type_flags, uint32_t type_count,
                                             uint32_t* out_type, bool* visible_noncoherent) {
    // Vulkan VkMemoryPropertyFlagBits: HOST_VISIBLE = 0x2, HOST_COHERENT = 0x4.
    constexpr uint32_t kHostVisible = 0x2u, kHostCoherent = 0x4u;
    if (visible_noncoherent) *visible_noncoherent = false;
    if (!type_flags || !out_type) return false;
    for (uint32_t t = 0; t < type_count && t < 32; ++t) {
        if (!(memory_type_bits & (1u << t))) continue;
        const uint32_t flags = type_flags[t];
        if (!(flags & kHostVisible)) continue;
        if (flags & kHostCoherent) {
            *out_type = t;
            return true;
        }
        if (visible_noncoherent) *visible_noncoherent = true;
    }
    return false;
}

}  // namespace nxrt::nvn::be::gpu
