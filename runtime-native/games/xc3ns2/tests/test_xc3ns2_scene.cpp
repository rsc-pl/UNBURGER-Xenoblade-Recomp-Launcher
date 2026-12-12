// SPDX-License-Identifier: GPL-3.0-or-later
// Scene management for Xenoblade 3 (Switch 2 Edition): the effective-size arithmetic and the
// fail-predictably site check. No game data is read and no hook callback runs: the "guest" here is
// a host buffer the test fills with the instruction words documented in xc3ns2_scene_sites.h.
#include <cstdint>
#include <cstring>
#include <vector>

#include "nxrt/gfx_tuning.h"
#include "nxrt/hooks.h"
#include "play/play_game.h"

#include "xc3ns2_game.h"
#include "xc3ns2_scene_sites.h"
#include "test_framework.h"

NXTEST_GROUP(play_xc3_scene)

namespace {

using namespace nxrt::games::xc3ns2;

void check_size(SceneSize s, uint32_t w, uint32_t h) {
    CHECK_EQ(s.width, w);
    CHECK_EQ(s.height, h);
}

// The site table as a reader: the expected word for every documented offset, 0 elsewhere.
uint32_t expected_word(uint64_t offset) {
    for (const SceneSiteWord& site : kSceneSiteWords)
        if (site.offset == offset) return site.word;
    return 0;
}

struct HostImage {
    std::vector<uint8_t> bytes;
    explicit HostImage(size_t size) : bytes(size, 0) {}
    uint64_t base() const { return reinterpret_cast<uint64_t>(bytes.data()); }
    void put(uint64_t offset, uint32_t word) { std::memcpy(bytes.data() + offset, &word, sizeof word); }
};

}  // namespace

// The share is of the output width and height, rounded to 4-texel groups, floored at 0.5x for the
// DLSS network, then capped at 1920x1080. Console (0) means "no pin".
NXTEST(scene_math_1080p_2160p_and_720p) {
    check_size(scene_size_for(1920, 1080, 1.0), 1920, 1080);                  // native
    check_size(scene_size_for(1920, 1080, 2.0 / 3.0), 1280, 720);             // quality
    check_size(scene_size_for(1920, 1080, 0.58), 1112, 628);                  // balanced
    check_size(scene_size_for(1920, 1080, 0.5), 960, 540);                    // performance
    check_size(scene_size_for(1920, 1080, 1.0 / 3.0), 960, 540);              // ultra performance: DLSS floor
    check_size(scene_size_for(1920, 1080, 0.0), 0, 0);                        // console: the guest sizes itself

    check_size(scene_size_for(3840, 2160, 1.0), 1920, 1080);                  // native 4K: guest clamp
    check_size(scene_size_for(3840, 2160, 2.0 / 3.0), 1920, 1080);            // quality 4K: 2560x1440 clamped
    check_size(scene_size_for(3840, 2160, 0.5), 1920, 1080);                  // performance 4K
    check_size(scene_size_for(3840, 2160, 1.0 / 3.0), 1920, 1080);            // ultra 4K: 0.5x floor of 4K

    check_size(scene_size_for(1280, 720, 1.0), 1280, 720);                    // native 720p
    check_size(scene_size_for(1280, 720, 0.5), 640, 360);                      // performance 720p
    check_size(scene_size_for(0, 1080, 1.0), 0, 0);                           // no output: nothing to pin
}

NXTEST(site_table_matches_the_patched_3_0_0_main) {
    CHECK(verify_scene_sites(&expected_word) == nullptr);
}

NXTEST(a_moved_site_is_reported_by_name) {
    auto moved = [](uint64_t offset) {
        return offset == 0x107a170 ? uint32_t{0xd65f03c0} : expected_word(offset);   // "ret", not the entry word
    };
    const char* bad = verify_scene_sites(moved);
    CHECK(bad != nullptr);
    CHECK(std::strcmp(bad, "use_full_size_effects[0]") == 0);
}

// An unmapped base must be refused, never dereferenced: the reader treats unreadable bytes as 0.
NXTEST(verify_refuses_unmapped_memory) {
    HostImage page(4096);
    const char* bad = verify_guest_sites(page.base());
    CHECK(bad != nullptr);
    CHECK(std::strcmp(bad, "frame_update") == 0);   // the table's first site
}

// The install is all-or-nothing: a mismatch registers no hook at all and publishes no size.
NXTEST(install_scene_hooks_binds_nothing_on_a_mismatch) {
    HostImage page(4096);
    const uint64_t base = page.base();
    const size_t before = nxrt::hook_count_at(base + 0x0fec414, nxrt::HookKind::Inline);
    nxrt::gfx::tuning().fixed_scene_width.store(0);
    nxrt::gfx::tuning().fixed_scene_height.store(0);
    CHECK(!install_scene_hooks(base, {1920, 1080}));
    CHECK_EQ(nxrt::hook_count_at(base + 0x0fec414, nxrt::HookKind::Inline), before);
    CHECK_EQ(nxrt::hook_count_at(base + 0x1079770, nxrt::HookKind::Entry), 0u);
    CHECK_EQ(nxrt::gfx::tuning().fixed_scene_width.load(), 0);
    CHECK_EQ(nxrt::gfx::tuning().fixed_scene_height.load(), 0);
}

// The core table carries the play table in a graphics build: the boot registers the core part, so the
// play table must be reachable from it, and play mode needs exactly one frame boundary.
NXTEST(core_info_carries_the_play_table_and_one_frame_boundary) {
    const nxrt::game::Info& core = core_info();
    const nxrt::game::Info& full = full_info();
    CHECK(core.play != nullptr);
    CHECK(core.play == full.play);
    CHECK_EQ(core.play->frame_update, kFrameUpdate);
    CHECK(core.play->fixed_render_resolution);
    CHECK(core.play->install_render != nullptr);
    CHECK(core.play->remove != nullptr);
}

// With the eight words in place the seven callbacks are bound at their own addresses (five inline,
// two function entries) and removed again without residue.
NXTEST(install_scene_hooks_binds_the_seven_sites_when_verified) {
    HostImage image(0x148d404);
    for (const SceneSiteWord& site : kSceneSiteWords) image.put(site.offset, site.word);
    const uint64_t base = image.base();
    CHECK(verify_guest_sites(base) == nullptr);
    CHECK(install_scene_hooks(base, {1920, 1080}));
    CHECK_EQ(nxrt::hook_count_at(base + 0x0fec414, nxrt::HookKind::Inline), 1u);
    CHECK_EQ(nxrt::hook_count_at(base + 0x0fed068, nxrt::HookKind::Inline), 1u);
    CHECK_EQ(nxrt::hook_count_at(base + 0x0fed098, nxrt::HookKind::Inline), 1u);
    CHECK_EQ(nxrt::hook_count_at(base + 0x0fed180, nxrt::HookKind::Inline), 1u);
    CHECK_EQ(nxrt::hook_count_at(base + 0x1079770, nxrt::HookKind::Entry), 1u);
    CHECK_EQ(nxrt::hook_count_at(base + 0x10749ac, nxrt::HookKind::Inline), 1u);
    CHECK_EQ(nxrt::hook_count_at(base + 0x107a170, nxrt::HookKind::Entry), 1u);
    remove_scene_hooks();
    CHECK_EQ(nxrt::hook_count_at(base + 0x0fec414, nxrt::HookKind::Inline), 0u);
    CHECK_EQ(nxrt::hook_count_at(base + 0x1079770, nxrt::HookKind::Entry), 0u);
}
