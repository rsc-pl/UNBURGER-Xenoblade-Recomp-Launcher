// SPDX-License-Identifier: GPL-3.0-or-later
// The composed-picture screenshot path (screenshot.h): request queue, GPU copy resources, the background PNG worker
// and the folder helper. The present path in the NVN back end records the picture; this file owns everything else.
#include "nxrt/screenshot.h"

#include <volk.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <ctime>
#include <deque>
#include <filesystem>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

#ifdef _WIN32
#include <windows.h>
#include <shellapi.h>
#else
#include <signal.h>
#include <sys/wait.h>
#include <unistd.h>
#endif

#include "nxrt/config.h"
#include "nxrt/gfx.h"
#include "nxrt/host_path.h"
#include "nxrt/log.h"

namespace nxrt::screenshot {

struct Job {
    gfx::Device* dev = nullptr;
    std::string path;
    gfx::Image image;
    gfx::Buffer buffer;
    VkExtent2D extent = {};
    VkFormat format = VK_FORMAT_UNDEFINED;
    VkSemaphore timeline = VK_NULL_HANDLE;
    uint64_t value = 0;
};

namespace {

constexpr const char* kTag = "screenshot";
constexpr size_t kMaxRequests = 8;      // presses waiting for a frame
constexpr int kMaxJobs = 3;             // captures taken but not yet written
constexpr uint64_t kWaitNs = 5000000000ull;

struct Request {
    std::string path;
    std::string reason;
};

std::mutex g_mu;
std::deque<Request> g_requests;
std::string g_dir_override;
bool g_configured = false;
bool g_enabled = true;
std::string g_dir = "screenshots";
Notify g_notify = nullptr;
void* g_notify_user = nullptr;

std::atomic<uint64_t> g_seq{0};
std::atomic<uint64_t> g_requested{0}, g_written{0}, g_failed{0}, g_dropped{0};
std::atomic<int> g_inflight{0};

std::mutex g_wmu;
std::condition_variable g_cv;
std::deque<Job*> g_jobs;
bool g_stopped = false;

// The worker waits on g_cv until a job arrives or the owner asks it to stop. The owner joins it at
// static destruction as a last resort, so a process that leaves without screenshot::shutdown() does
// not terminate on a joinable thread.
struct WorkerOwner {
    std::thread thread;
    bool started = false;
    ~WorkerOwner() {
        {
            std::lock_guard<std::mutex> lk(g_wmu);
            g_stopped = true;
        }
        g_cv.notify_all();
        if (thread.joinable()) thread.join();
    }
};
WorkerOwner g_worker;

void ensure_configured() {
    std::lock_guard<std::mutex> lk(g_mu);
    if (g_configured) return;
    g_configured = true;
    g_enabled = config_get_bool("screenshot", "enabled", true);
    g_dir = config_get_str("screenshot", "dir", "screenshots");
    if (!g_dir_override.empty()) g_dir = g_dir_override;
    if (g_dir.empty()) g_dir = "screenshots";
}

std::string make_name() {
    using namespace std::chrono;
    const auto now = system_clock::now();
    const std::time_t seconds = system_clock::to_time_t(now);
    const long long millis = duration_cast<milliseconds>(now.time_since_epoch()).count() % 1000;
    std::tm tm{};
#ifdef _WIN32
    localtime_s(&tm, &seconds);
#else
    localtime_r(&seconds, &tm);
#endif
    char stamp[32];
    std::strftime(stamp, sizeof stamp, "%Y%m%d_%H%M%S", &tm);
#ifdef _WIN32
    const unsigned long pid = GetCurrentProcessId();
#else
    const unsigned long pid = static_cast<unsigned long>(getpid());
#endif
    char name[128];
    for (int attempt = 0; attempt < 1000; ++attempt) {
        std::snprintf(name, sizeof name, "screenshot_%s_%03lld_%lu_%06llu.png", stamp, millis, pid,
                      static_cast<unsigned long long>(g_seq.fetch_add(1, std::memory_order_relaxed)));
        std::error_code ec;
        if (!std::filesystem::exists(host::path_from_utf8(g_dir) / name, ec)) return name;
    }
    std::snprintf(name, sizeof name, "screenshot_%s_%03lld_%lu_%06llu.png", stamp, millis, pid,
                  static_cast<unsigned long long>(g_seq.fetch_add(1, std::memory_order_relaxed)));
    return name;
}

uint32_t bytes_per_pixel(VkFormat format) {
    switch (format) {
        case VK_FORMAT_B8G8R8A8_UNORM:
        case VK_FORMAT_B8G8R8A8_SRGB:
        case VK_FORMAT_R8G8B8A8_UNORM:
        case VK_FORMAT_R8G8B8A8_SRGB:
            return 4;
        case VK_FORMAT_R16G16B16A16_SFLOAT:
            return 8;
        default:
            return 4;
    }
}

void notify(const char* text, bool ok) {
    Notify fn = nullptr;
    void* user = nullptr;
    {
        std::lock_guard<std::mutex> lk(g_mu);
        fn = g_notify;
        user = g_notify_user;
    }
    if (fn) fn(text, ok, user);
}

// Turns the read-back texels into the 8-bit RGBA layout PNG wants. Only the SDR swapchain formats reach here; the
// HDR path uses the renderer's own swapchain capture (the present path decides that before a job is created).
bool to_rgba8(const Job& job, const uint8_t* raw, size_t bytes, std::vector<uint8_t>* out) {
    const uint32_t bpp = bytes_per_pixel(job.format);
    const size_t pixels = static_cast<size_t>(job.extent.width) * job.extent.height;
    if (pixels == 0 || bytes < pixels * bpp) return false;
    if (bpp != 4) return false;   // only the 8-bit SDR formats are copied by this path
    out->resize(pixels * 4);
    const bool bgra = job.format == VK_FORMAT_B8G8R8A8_UNORM || job.format == VK_FORMAT_B8G8R8A8_SRGB;
    for (size_t i = 0; i < pixels; ++i) {
        const uint8_t* s = raw + i * 4;
        uint8_t* d = out->data() + i * 4;
        d[0] = bgra ? s[2] : s[0];
        d[1] = s[1];
        d[2] = bgra ? s[0] : s[2];
        d[3] = 255;
    }
    return true;
}

void run_job(Job* job) {
    const auto t0 = std::chrono::steady_clock::now();
    bool ok = false;
    if (job->timeline == VK_NULL_HANDLE) {
        NXLOG_E(kTag, "%s: no completion semaphore for the copy, not written", job->path.c_str());
    } else {
        VkSemaphoreWaitInfo wi = {VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO};
        wi.semaphoreCount = 1;
        wi.pSemaphores = &job->timeline;
        wi.pValues = &job->value;
        const VkResult wr = vkWaitSemaphores(job->dev->device(), &wi, kWaitNs);
        if (wr != VK_SUCCESS) {
            NXLOG_E(kTag, "%s: the frame copy did not finish (%d), not written", job->path.c_str(), static_cast<int>(wr));
            job->dev->wait_idle();   // teardown of the read-back buffer must not race the GPU
        } else {
            const uint32_t bpp = bytes_per_pixel(job->format);
            const size_t bytes = static_cast<size_t>(job->extent.width) * job->extent.height * bpp;
            std::vector<uint8_t> rgba;
            job->dev->invalidate_buffer(job->buffer);
            if (to_rgba8(*job, static_cast<const uint8_t*>(job->buffer.mapped), bytes, &rgba)) {
                std::error_code ec;
                const std::filesystem::path path = host::path_from_utf8(job->path);
                if (path.has_parent_path()) std::filesystem::create_directories(path.parent_path(), ec);
                ok = gfx::save_png_rgba(job->path, rgba.data(), job->extent.width, job->extent.height);
                if (ok) {
                    const double ms = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count();
                    NXLOG_I(kTag, "%ux%u PNG written to %s (%.1f ms)", job->extent.width, job->extent.height, job->path.c_str(), ms);
                }
            } else {
                NXLOG_E(kTag, "%s: the read-back frame (%ux%u, %u bytes per pixel) cannot be written as an 8-bit PNG",
                        job->path.c_str(), job->extent.width, job->extent.height, bpp);
            }
        }
    }
    job->dev->destroy_image(job->image);
    job->dev->destroy_buffer(job->buffer);
    delete job;
    if (ok) {
        g_written.fetch_add(1, std::memory_order_relaxed);
        notify("Screenshot saved", true);
    } else {
        g_failed.fetch_add(1, std::memory_order_relaxed);
        notify("Screenshot failed", false);
    }
    g_inflight.fetch_sub(1, std::memory_order_relaxed);
}

void worker_loop() {
    for (;;) {
        Job* job = nullptr;
        {
            std::unique_lock<std::mutex> lk(g_wmu);
            g_cv.wait(lk, [] { return g_stopped || !g_jobs.empty(); });
            if (g_jobs.empty()) return;   // stopped and drained
            job = g_jobs.front();
            g_jobs.pop_front();
        }
        run_job(job);
    }
}

void start_worker() {
    std::lock_guard<std::mutex> lk(g_wmu);
    if (g_worker.started) return;
    g_worker.started = true;
    g_stopped = false;
    g_worker.thread = std::thread(worker_loop);
}

}  // namespace

void init() {
    ensure_configured();
}

bool enabled() {
    ensure_configured();
    return g_enabled;
}

bool request(const char* reason) {
    ensure_configured();
    if (!g_enabled) {
        g_dropped.fetch_add(1, std::memory_order_relaxed);
        NXLOG_W(kTag, "a screenshot was requested, but [screenshot] enabled is off");
        return false;
    }
    start_worker();
    int burst = 1;
    if (const char* b = std::getenv("NXRT_SHOT_BURST")) {
        const int n = std::atoi(b);
        if (n > 0) burst = n;
    }
    int queued_now = 0;
    {
        std::lock_guard<std::mutex> lk(g_mu);
        for (int i = 0; i < burst; ++i) {
            if (g_requests.size() >= kMaxRequests) {
                NXLOG_W(kTag, "screenshot request queue is full (%zu), dropping the rest of this press", kMaxRequests);
                break;
            }
            g_requests.push_back({g_dir + "/" + make_name(), reason ? reason : ""});
            ++queued_now;
        }
    }
    g_requested.fetch_add(static_cast<uint64_t>(queued_now), std::memory_order_relaxed);
    if (queued_now == 0) {
        g_dropped.fetch_add(1, std::memory_order_relaxed);
        return false;
    }
    NXLOG_I(kTag, "%d screenshot(s) requested (%s)", queued_now, reason && reason[0] ? reason : "hotkey");
    return true;
}

bool pending() {
    std::lock_guard<std::mutex> lk(g_mu);
    return !g_requests.empty();
}

int queued() {
    std::lock_guard<std::mutex> lk(g_mu);
    return static_cast<int>(g_requests.size());
}

bool take(std::string* path) {
    std::lock_guard<std::mutex> lk(g_mu);
    if (g_requests.empty()) return false;
    if (path) *path = std::move(g_requests.front().path);
    g_requests.pop_front();
    return true;
}

Job* begin(gfx::Device& dev, VkExtent2D extent, VkFormat format) {
    if (extent.width == 0 || extent.height == 0) return nullptr;
    {
        std::lock_guard<std::mutex> lk(g_wmu);
        if (g_stopped) return nullptr;
    }
    if (g_inflight.load(std::memory_order_relaxed) >= kMaxJobs) return nullptr;
    Request req;
    {
        std::lock_guard<std::mutex> lk(g_mu);
        if (g_requests.empty()) return nullptr;
        req = std::move(g_requests.front());
        g_requests.pop_front();
    }
    // The capture image carries the renderer's colour format, so the present pass pipeline can draw into it.
    gfx::ImageDesc id;
    id.format = format;
    id.width = extent.width;
    id.height = extent.height;
    id.usage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT;
    id.name = "screenshot capture";
    Job* job = new Job();
    job->dev = &dev;
    job->path = std::move(req.path);
    job->extent = extent;
    job->format = format;
    std::string why;
    if (dev.create_image(id, &job->image, &why) != VK_SUCCESS) {
        NXLOG_E(kTag, "cannot create the capture image: %s", why.c_str());
        delete job;
        g_failed.fetch_add(1, std::memory_order_relaxed);
        notify("Screenshot failed", false);
        return nullptr;
    }
    const VkDeviceSize bytes = static_cast<VkDeviceSize>(extent.width) * extent.height * bytes_per_pixel(format);
    if (dev.create_buffer(bytes, VK_BUFFER_USAGE_TRANSFER_DST_BIT, gfx::MemoryUse::Readback, &job->buffer, "screenshot readback") != VK_SUCCESS) {
        NXLOG_E(kTag, "cannot create the %llu-byte read-back buffer", static_cast<unsigned long long>(bytes));
        dev.destroy_image(job->image);
        delete job;
        g_failed.fetch_add(1, std::memory_order_relaxed);
        notify("Screenshot failed", false);
        return nullptr;
    }
    g_inflight.fetch_add(1, std::memory_order_relaxed);
    return job;
}

VkImageView view(const Job& job) { return job.image.view; }
VkExtent2D extent(const Job& job) { return job.extent; }

void record_attachment(VkCommandBuffer cb, const Job& job) {
    VkImageMemoryBarrier2 b = {VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2};
    b.srcStageMask = VK_PIPELINE_STAGE_2_NONE;
    b.srcAccessMask = 0;
    b.dstStageMask = VK_PIPELINE_STAGE_2_COLOR_ATTACHMENT_OUTPUT_BIT;
    b.dstAccessMask = VK_ACCESS_2_COLOR_ATTACHMENT_WRITE_BIT;
    b.oldLayout = VK_IMAGE_LAYOUT_UNDEFINED;
    b.newLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL;
    b.srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
    b.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
    b.image = job.image.image;
    b.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
    VkDependencyInfo di = {VK_STRUCTURE_TYPE_DEPENDENCY_INFO};
    di.imageMemoryBarrierCount = 1;
    di.pImageMemoryBarriers = &b;
    vkCmdPipelineBarrier2(cb, &di);
}

void record_copy(VkCommandBuffer cb, const Job& job) {
    VkImageMemoryBarrier2 to_src = {VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2};
    to_src.srcStageMask = VK_PIPELINE_STAGE_2_COLOR_ATTACHMENT_OUTPUT_BIT;
    to_src.srcAccessMask = VK_ACCESS_2_COLOR_ATTACHMENT_WRITE_BIT;
    to_src.dstStageMask = VK_PIPELINE_STAGE_2_TRANSFER_BIT;
    to_src.dstAccessMask = VK_ACCESS_2_TRANSFER_READ_BIT;
    to_src.oldLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL;
    to_src.newLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;
    to_src.srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
    to_src.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
    to_src.image = job.image.image;
    to_src.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
    VkDependencyInfo di = {VK_STRUCTURE_TYPE_DEPENDENCY_INFO};
    di.imageMemoryBarrierCount = 1;
    di.pImageMemoryBarriers = &to_src;
    vkCmdPipelineBarrier2(cb, &di);

    VkBufferImageCopy2 region = {VK_STRUCTURE_TYPE_BUFFER_IMAGE_COPY_2};
    region.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
    region.imageExtent = {job.extent.width, job.extent.height, 1};
    VkCopyImageToBufferInfo2 ci = {VK_STRUCTURE_TYPE_COPY_IMAGE_TO_BUFFER_INFO_2};
    ci.srcImage = job.image.image;
    ci.srcImageLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;
    ci.dstBuffer = job.buffer.buffer;
    ci.regionCount = 1;
    ci.pRegions = &region;
    vkCmdCopyImageToBuffer2(cb, &ci);

    VkMemoryBarrier2 host = {VK_STRUCTURE_TYPE_MEMORY_BARRIER_2};
    host.srcStageMask = VK_PIPELINE_STAGE_2_TRANSFER_BIT;
    host.srcAccessMask = VK_ACCESS_2_TRANSFER_WRITE_BIT;
    host.dstStageMask = VK_PIPELINE_STAGE_2_HOST_BIT;
    host.dstAccessMask = VK_ACCESS_2_HOST_READ_BIT;
    VkDependencyInfo hdi = {VK_STRUCTURE_TYPE_DEPENDENCY_INFO};
    hdi.memoryBarrierCount = 1;
    hdi.pMemoryBarriers = &host;
    vkCmdPipelineBarrier2(cb, &hdi);
}

void abort(Job* job) {
    if (!job) return;
    job->dev->destroy_image(job->image);
    job->dev->destroy_buffer(job->buffer);
    delete job;
    g_inflight.fetch_sub(1, std::memory_order_relaxed);
}

void commit(Job* job, VkSemaphore timeline, uint64_t value) {
    if (!job) return;
    if (timeline == VK_NULL_HANDLE) {
        abort(job);
        return;
    }
    job->timeline = timeline;
    job->value = value;
    {
        std::lock_guard<std::mutex> lk(g_wmu);
        if (g_stopped) {
            job->dev->destroy_image(job->image);
            job->dev->destroy_buffer(job->buffer);
            delete job;
            g_inflight.fetch_sub(1, std::memory_order_relaxed);
            return;
        }
        g_jobs.push_back(job);
    }
    g_cv.notify_one();
}

std::string directory() {
    ensure_configured();
    std::lock_guard<std::mutex> lk(g_mu);
    return g_dir;
}

void set_directory(std::string dir) {
    std::lock_guard<std::mutex> lk(g_mu);
    g_dir_override = std::move(dir);
    if (!g_dir_override.empty()) g_dir = g_dir_override;
    else if (g_configured) g_dir = config_get_str("screenshot", "dir", "screenshots");
    if (g_dir.empty()) g_dir = "screenshots";
}

bool open_directory() {
    const std::string dir = directory();
    std::error_code ec;
    std::filesystem::create_directories(host::path_from_utf8(dir), ec);
#ifdef _WIN32
    const std::wstring dir_w = host::path_from_utf8(dir).native();
    const HINSTANCE r = ShellExecuteW(nullptr, L"open", dir_w.c_str(), nullptr, nullptr, SW_SHOWNORMAL);
    return reinterpret_cast<intptr_t>(r) > 32;
#else
    const pid_t pid = fork();
    if (pid < 0) return false;
    if (pid == 0) {
        execlp("xdg-open", "xdg-open", dir.c_str(), static_cast<char*>(nullptr));
        _exit(127);
    }
    int status = 0;
    for (int i = 0; i < 60; ++i) {   // give the helper up to three seconds to start and return
        const pid_t r = waitpid(pid, &status, WNOHANG);
        if (r == pid) return WIFEXITED(status) && WEXITSTATUS(status) == 0;
        std::this_thread::sleep_for(std::chrono::milliseconds(50));
    }
    kill(pid, SIGTERM);
    waitpid(pid, &status, 0);
    return false;
#endif
}

void set_notify(Notify fn, void* user) {
    std::lock_guard<std::mutex> lk(g_mu);
    g_notify = fn;
    g_notify_user = user;
}

Stats stats() {
    Stats s;
    s.requested = g_requested.load(std::memory_order_relaxed);
    s.written = g_written.load(std::memory_order_relaxed);
    s.failed = g_failed.load(std::memory_order_relaxed);
    s.dropped = g_dropped.load(std::memory_order_relaxed);
    return s;
}

void shutdown() {
    std::deque<Job*> remaining;
    {
        std::lock_guard<std::mutex> lk(g_wmu);
        remaining.swap(g_jobs);
    }
    for (Job* job : remaining) {
        if (job->timeline && job->dev && !job->dev->device_lost()) {
            VkSemaphoreWaitInfo wi = {VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO};
            wi.semaphoreCount = 1;
            wi.pSemaphores = &job->timeline;
            wi.pValues = &job->value;
            if (vkWaitSemaphores(job->dev->device(), &wi, kWaitNs) != VK_SUCCESS) job->dev->wait_idle();
        }
        if (job->dev) {
            job->dev->destroy_image(job->image);
            job->dev->destroy_buffer(job->buffer);
        }
        delete job;
        g_inflight.fetch_sub(1, std::memory_order_relaxed);
    }
    {
        std::lock_guard<std::mutex> lk(g_mu);
        g_requests.clear();
    }
    {
        std::lock_guard<std::mutex> lk(g_wmu);
        g_stopped = true;
    }
    g_cv.notify_all();
    if (g_worker.thread.joinable()) g_worker.thread.join();
    {
        std::lock_guard<std::mutex> lk(g_wmu);
        g_worker.started = false;
    }
}

}  // namespace nxrt::screenshot
