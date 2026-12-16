// SPDX-License-Identifier: GPL-3.0-or-later
// Bounded render-thread instrumentation helpers. Pure functions and one small enum: no clocks,
// no locks, no per-draw work. The aggregate counters themselves live in nvn_gpu.cpp and are read by the
// hitch log once per presented frame; nothing here logs per draw or per bind.
#pragma once

#include <cstdint>

namespace nxrt::nvn {

// Which call site armed a write-watch run. A slow arm names it once per site, so the one-off
// first-use capture arm is told apart from the per-submission copy batches.
enum class ArmSite : uint8_t {
    FirstUse,      // cap_ensure_slow: the pool-capture first-use copy
    CapturePoll,   // mirror_capture_begin: re-arming pages the CPU wrote in heap pools
    SpanWritten,   // mirror_span_written: a compute shadow wrote the pages
    MirrorFill,    // mirror_fill: a compute binding needs its pages current
    CopyBatch,     // mirror_copy_batches / mirror_end_submit: the next copy batches
    Other,
};

inline const char* arm_site_name(ArmSite site) {
    switch (site) {
        case ArmSite::FirstUse: return "the first-use capture";
        case ArmSite::CapturePoll: return "the capture poll";
        case ArmSite::SpanWritten: return "a compute shadow write";
        case ArmSite::MirrorFill: return "a compute fill";
        case ArmSite::CopyBatch: return "the copy batches";
        case ArmSite::Other: return "another path";
    }
    return "another path";
}

// The part of a thread's wall time that is neither its own CPU time nor runqueue delay (runnable but
// not scheduled): a voluntary blocking wait such as a driver mutex, a futex, an mmap/uffd/pagemap
// ioctl or an image allocation. Saturates at zero when the samples do not line up.
inline uint64_t render_blocked_ns(uint64_t wall_ns, uint64_t cpu_ns, uint64_t runq_ns) {
    const uint64_t known = cpu_ns > UINT64_MAX - runq_ns ? UINT64_MAX : cpu_ns + runq_ns;
    return wall_ns > known ? wall_ns - known : 0;
}

// True when a slow frame was mostly a guest-side presentation gap while the render thread had nothing
// queued: the renderer is not the cost of that frame.
inline bool guest_stall_while_render_idle(uint64_t idle_ns, uint64_t gap_ns, uint64_t frame_ns) {
    if (!frame_ns) return false;
    const uint64_t half = (frame_ns + 1) / 2;
    return idle_ns >= half && gap_ns >= half;
}

// Whether a recorded guest wait [wait_start, wait_end) overlaps the frame interval [frame_start, frame_end).
// The intervals are QPC ticks; a wait that starts or ends exactly on a boundary belongs to one frame only.
inline bool wait_overlaps_frame(uint64_t wait_start, uint64_t wait_end, uint64_t frame_start, uint64_t frame_end) {
    if (wait_end <= wait_start || frame_end <= frame_start) return false;
    return wait_end > frame_start && wait_start < frame_end;
}

// Growth of a cumulative counter between two reads, saturating at zero when a reset or wrap makes the
// later sample smaller. Used by the attribution counters that read one aggregate before and after a scope.
inline uint64_t counter_delta(uint64_t before, uint64_t after) {
    return after >= before ? after - before : 0;
}

// Whether one more pre-uploaded texture fits the per-submission byte budget [nvn] tex_preupload_kb. The
// first texture of a submission always fits (a budget smaller than every texture would stall the stream).
// Checked before the texture's image is made, so an upload deferred to the next submission does not leave
// a created image behind on this one.
inline bool preupload_fits_bytes(uint32_t already, uint64_t bytes, uint64_t storage_size, uint64_t max_bytes) {
    if (already == 0) return true;
    return bytes <= max_bytes && storage_size <= max_bytes - bytes;
}

// Whether a pre-upload candidate fits the per-submission image budget [nvn] tex_preupload_images. Only a
// texture without a GPU image counts against the budget; a texture that already has one can still be
// uploaded. The first new image of a submission always fits. Checked before tex_gpu creates the image,
// so a deferred upload does not leave an image behind.
inline bool preupload_fits_images(uint32_t images, bool makes_image, uint32_t max_images) {
    if (!makes_image) return true;
    if (images == 0) return true;
    return images < max_images;
}

}  // namespace nxrt::nvn
