// SPDX-License-Identifier: GPL-3.0-or-later
// Composed-picture screenshots (nxrt/screenshot.h): the present path copies the game's own final picture, not the
// window image, at the picture's resolution. The test renders a small pattern source into a smaller renderer frame with
// a different colour, asks for a screenshot and checks the written PNG: its size is the source's, its pixels are the
// source's, and the second request gets its own file.
#include <volk.h>

#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <chrono>
#include <filesystem>
#include <memory>
#include <string>
#include <thread>
#include <vector>

#include "nvn_present_pass.h"
#include "nxrt/gfx.h"
#include "nxrt/screenshot.h"
#include "test_framework.h"

NXTEST_GROUP(gfx_screenshot)

using namespace nxrt;
using namespace nxrt::gfx;
using nxrt::nvn::be::PresentPass;

namespace {

constexpr uint32_t kSrcW = 64, kSrcH = 48;   // the "game output"; the renderer below is smaller
constexpr uint32_t kWinW = 32, kWinH = 24;   // the "window"

std::vector<uint8_t> pattern() {
    std::vector<uint8_t> px(static_cast<size_t>(kSrcW) * kSrcH * 4);
    for (uint32_t y = 0; y < kSrcH; ++y)
        for (uint32_t x = 0; x < kSrcW; ++x) {
            uint8_t* p = &px[(static_cast<size_t>(y) * kSrcW + x) * 4];
            p[0] = static_cast<uint8_t>((x * 255) / (kSrcW - 1));
            p[1] = static_cast<uint8_t>((y * 255) / (kSrcH - 1));
            p[2] = static_cast<uint8_t>(((x ^ y) & 1) ? 200 : 20);
            p[3] = 255;
        }
    return px;
}

std::vector<uint8_t> solid(uint8_t r, uint8_t g, uint8_t b) {
    std::vector<uint8_t> px(static_cast<size_t>(kSrcW) * kSrcH * 4);
    for (size_t i = 0; i < px.size(); i += 4) {
        px[i] = r;
        px[i + 1] = g;
        px[i + 2] = b;
        px[i + 3] = 255;
    }
    return px;
}

bool make_source(Device& dev, const std::vector<uint8_t>& px, Image* out) {
    ImageDesc id;
    id.format = VK_FORMAT_R8G8B8A8_UNORM;
    id.width = kSrcW;
    id.height = kSrcH;
    id.usage = VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT;
    id.name = "screenshot test source";
    std::string why;
    if (dev.create_image(id, out, &why) != VK_SUCCESS) {
        std::printf("    source image: %s\n", why.c_str());
        return false;
    }
    Buffer stage;
    if (dev.create_buffer(px.size(), VK_BUFFER_USAGE_TRANSFER_SRC_BIT, MemoryUse::Upload, &stage, "screenshot test staging") != VK_SUCCESS) return false;
    std::memcpy(stage.mapped, px.data(), px.size());
    dev.flush_buffer(stage);
    const bool ok = dev.submit_once([&](VkCommandBuffer cmd) {
        VkImageMemoryBarrier2 b = {VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2};
        b.srcStageMask = VK_PIPELINE_STAGE_2_NONE;
        b.dstStageMask = VK_PIPELINE_STAGE_2_TRANSFER_BIT;
        b.dstAccessMask = VK_ACCESS_2_TRANSFER_WRITE_BIT;
        b.oldLayout = VK_IMAGE_LAYOUT_UNDEFINED;
        b.newLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
        b.srcQueueFamilyIndex = b.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
        b.image = out->image;
        b.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        VkDependencyInfo di = {VK_STRUCTURE_TYPE_DEPENDENCY_INFO};
        di.imageMemoryBarrierCount = 1;
        di.pImageMemoryBarriers = &b;
        vkCmdPipelineBarrier2(cmd, &di);
        VkBufferImageCopy2 region = {VK_STRUCTURE_TYPE_BUFFER_IMAGE_COPY_2};
        region.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
        region.imageExtent = {kSrcW, kSrcH, 1};
        VkCopyBufferToImageInfo2 ci = {VK_STRUCTURE_TYPE_COPY_BUFFER_TO_IMAGE_INFO_2};
        ci.srcBuffer = stage.buffer;
        ci.dstImage = out->image;
        ci.dstImageLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
        ci.regionCount = 1;
        ci.pRegions = &region;
        vkCmdCopyBufferToImage2(cmd, &ci);
        b.srcStageMask = VK_PIPELINE_STAGE_2_TRANSFER_BIT;
        b.srcAccessMask = VK_ACCESS_2_TRANSFER_WRITE_BIT;
        b.dstStageMask = VK_PIPELINE_STAGE_2_FRAGMENT_SHADER_BIT;
        b.dstAccessMask = VK_ACCESS_2_SHADER_SAMPLED_READ_BIT;
        b.oldLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
        b.newLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL;
        vkCmdPipelineBarrier2(cmd, &di);
    });
    dev.destroy_buffer(stage);
    return ok;
}

VkSemaphore make_timeline(Device& dev) {
    VkSemaphoreTypeCreateInfo tci = {VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO};
    tci.semaphoreType = VK_SEMAPHORE_TYPE_TIMELINE;
    VkSemaphoreCreateInfo sci = {VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO, &tci};
    VkSemaphore sem = VK_NULL_HANDLE;
    if (vkCreateSemaphore(dev.device(), &sci, nullptr, &sem) != VK_SUCCESS) return VK_NULL_HANDLE;
    return sem;
}

bool png_matches(const std::vector<uint8_t>& got, const std::vector<uint8_t>& want, uint32_t w, uint32_t h) {
    if (got.size() != static_cast<size_t>(w) * h * 4) return false;
    // The engine presents 1:1 here (nearest), so the copy is exact; allow one step for a driver's fixed-point filter.
    size_t over = 0;
    for (size_t i = 0; i < got.size(); ++i) {
        if (std::abs(static_cast<int>(got[i]) - static_cast<int>(want[i])) > 1) ++over;
    }
    return over == 0;
}

std::vector<std::string> pngs_in(const std::string& dir) {
    std::vector<std::string> out;
    std::error_code ec;
    for (const auto& e : std::filesystem::directory_iterator(dir, ec))
        if (e.is_regular_file() && e.path().extension() == ".png") out.push_back(e.path().string());
    return out;
}

struct Rig {
    std::unique_ptr<Device> dev;
    std::unique_ptr<Renderer> rend;
    PresentPass pass;
};

bool make_rig(Rig& r) {
    DeviceDesc dd;
    dd.validation = 1;
    dd.headless = 1;
    std::string err;
    r.dev = Device::create(dd, &err);
    if (!r.dev) {
        std::printf("    device: %s\n", err.c_str());
        return false;
    }
    RendererDesc rd;
    rd.headless_width = kWinW;
    rd.headless_height = kWinH;
    r.rend = Renderer::create(*r.dev, rd, &err);
    if (!r.rend) {
        std::printf("    renderer: %s\n", err.c_str());
        return false;
    }
    if (!r.pass.init(*r.dev, r.rend->format())) return false;
    return true;
}

// One presented frame: a solid colour into the renderer frame (the "window"), the pattern into the screenshot job.
bool capture_frame(Rig& r, Image& pattern_src, Image& red_src, VkSemaphore timeline, uint64_t value) {
    screenshot::Job* job = screenshot::begin(*r.dev, {kSrcW, kSrcH}, r.rend->format());
    if (!job) return false;
    FrameInfo fi;
    if (!r.rend->begin_frame(&fi)) return false;
    r.pass.record(fi.cmd, fi.view, fi.extent, red_src.view, VkExtent2D{kSrcW, kSrcH}, nullptr, false);
    screenshot::record_attachment(fi.cmd, *job);
    r.pass.record(fi.cmd, screenshot::view(*job), screenshot::extent(*job), pattern_src.view, VkExtent2D{kSrcW, kSrcH}, nullptr, false);
    screenshot::record_copy(fi.cmd, *job);
    Renderer::SubmitPrefix pre;
    pre.timeline = timeline;
    pre.value = value;
    r.rend->end_frame(&pre);
    screenshot::commit(job, timeline, value);
    return true;
}

bool wait_for_file(const std::string& dir, size_t want, std::string* path, int timeout_ms = 10000) {
    for (int i = 0; i < timeout_ms / 10; ++i) {
        const std::vector<std::string> files = pngs_in(dir);
        if (files.size() >= want) {
            *path = files.back();
            return true;
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(10));
    }
    return false;
}

}  // namespace

NXTEST(composed_picture_is_saved_at_the_source_resolution_and_not_the_window) {
    const std::string dir = "shot_test_out";
    std::error_code ec;
    std::filesystem::remove_all(dir, ec);
    std::filesystem::create_directories(dir, ec);
    screenshot::set_directory(dir);
    screenshot::init();

    Rig r;
    REQUIRE(make_rig(r));
    REQUIRE(r.dev->features().timeline_semaphore);
    const std::vector<uint8_t> want = pattern();
    Image pattern_src, red_src;
    REQUIRE(make_source(*r.dev, want, &pattern_src));
    REQUIRE(make_source(*r.dev, solid(230, 20, 20), &red_src));
    VkSemaphore timeline = make_timeline(*r.dev);
    REQUIRE(timeline != VK_NULL_HANDLE);

    REQUIRE(screenshot::request("test"));
    CHECK_EQ(screenshot::queued(), 1);
    CHECK(capture_frame(r, pattern_src, red_src, timeline, 1));
    std::string path;
    REQUIRE(wait_for_file(dir, 1, &path));
    std::vector<uint8_t> px;
    uint32_t w = 0, h = 0;
    REQUIRE(load_png_rgba(path, &px, &w, &h));
    std::printf("    saved %ux%u (source %ux%u, window %ux%u), %s\n", w, h, kSrcW, kSrcH, kWinW, kWinH, path.c_str());
    CHECK_EQ(w, kSrcW);     // never the window size and never an upscale
    CHECK_EQ(h, kSrcH);
    CHECK(png_matches(px, want, w, h));   // the game picture, not the red window frame

    // A second press gets its own file and does not overwrite the first. The worker is allowed to finish between the
    // two so the bounded job queue never holds more than one capture in this test.
    std::filesystem::remove_all(dir, ec);
    std::filesystem::create_directories(dir, ec);
    REQUIRE(screenshot::request("test"));
    REQUIRE(capture_frame(r, pattern_src, red_src, timeline, 2));
    REQUIRE(wait_for_file(dir, 1, &path));
    REQUIRE(screenshot::request("test"));
    REQUIRE(capture_frame(r, pattern_src, red_src, timeline, 3));
    REQUIRE(wait_for_file(dir, 2, &path));
    CHECK_EQ(pngs_in(dir).size(), 2u);

    const screenshot::Stats st = screenshot::stats();
    std::printf("    requested %llu, written %llu, failed %llu, dropped %llu\n", static_cast<unsigned long long>(st.requested),
                static_cast<unsigned long long>(st.written), static_cast<unsigned long long>(st.failed), static_cast<unsigned long long>(st.dropped));
    CHECK(st.written >= 3);
    CHECK_EQ(st.failed, 0ull);

    r.rend->wait_idle();
    r.dev->wait_idle();
    vkDestroySemaphore(r.dev->device(), timeline, nullptr);
    r.dev->destroy_image(pattern_src);
    r.dev->destroy_image(red_src);
    r.pass.shutdown();
    r.rend.reset();
    CHECK_EQ(r.dev->validation_stats().errors, 0ull);
    CHECK_EQ(r.dev->memory_stats().allocations, 0ull);
    r.dev.reset();
    screenshot::shutdown();
    std::filesystem::remove_all(dir, ec);
}
