// SPDX-License-Identifier: GPL-3.0-or-later
// Screenshots of the composed game picture (screenshot.h). One module serves every title: the NVN present path hands
// it the window texture that the game has finished drawing (its own HUD and UI included, after the game's temporal
// upscaler and post chain), and it copies that picture at its own resolution, before the window scale, into a lossless
// PNG. The copy and the PNG encode run off the presenting thread.
//
// The file is written under [screenshot] dir (NXRT_SCREENSHOT_DIR), default "screenshots" beside the process working
// directory, which the launcher sets to the installation root.
#pragma once
#include <volk.h>

#include <cstdint>
#include <string>

namespace nxrt {
namespace gfx {
class Device;
}
}

namespace nxrt::screenshot {

// ---- requests ----------------------------------------------------------------------------------------------------------
// Queues a capture of a later composed frame. `reason` names the trigger in the log ("F12", a test hook). Returns false
// when the module is disabled or the bounded request queue is full; the caller reports that as a real failure.
bool request(const char* reason = nullptr);
bool pending();                  // a request is waiting for the next presented frame
int queued();                    // requests waiting (not yet taken by a present)
bool enabled();
// Pops one waiting request path. The HDR present path uses this to hand the path to the renderer's swapchain capture,
// which already decodes the HDR picture. Returns false when nothing is waiting.
bool take(std::string* path);

// ---- the GPU half, recorded by the present path ---------------------------------------------------------------
// A capture of one frame. begin() takes one pending request and allocates the offscreen image and the readback buffer.
// The caller draws the picture into the image (it must match the renderer's colour format) and then calls record_copy().
// The frame's own submission runs the copy; commit() hands the job to the worker once that submission is on the GPU.
struct Job;
Job* begin(gfx::Device& dev, VkExtent2D extent, VkFormat format);
VkImageView view(const Job& job);
VkExtent2D extent(const Job& job);
void record_attachment(VkCommandBuffer cb, const Job& job);   // UNDEFINED -> COLOR_ATTACHMENT_OPTIMAL
void record_copy(VkCommandBuffer cb, const Job& job);         // COLOR_ATTACHMENT -> TRANSFER_SRC, copy, host barrier
void abort(Job* job);                                         // free without writing (the frame was never submitted)
// `timeline` reaches `value` when the submission that contains the copy is done. A null semaphore means the copy
// cannot be observed: the job is aborted rather than read early.
void commit(Job* job, VkSemaphore timeline, uint64_t value);

// ---- storage and user-facing pieces -----------------------------------------------------------------------------
// The directory screenshots are written to, created on demand.
std::string directory();
void set_directory(std::string dir);      // empty restores the configured default
// Opens the directory in the desktop file manager. Returns false when no helper could be started.
bool open_directory();

// A short success or failure notice, delivered on the worker thread after the write attempt. Used by the overlay.
using Notify = void (*)(const char* text, bool ok, void* user);
void set_notify(Notify fn, void* user);

// Called when play mode starts (reads the configuration) and before the device is destroyed (joins the worker).
void init();
void shutdown();

struct Stats {
    uint64_t requested = 0, written = 0, failed = 0, dropped = 0;
};
Stats stats();

}  // namespace nxrt::screenshot
