// SPDX-License-Identifier: GPL-3.0-or-later
// The ImGui overlay: toggle key through the input queue, which events it consumes, relative mouse released while it is shown and
// restored when hidden, extra panels, the configured toggle key.
#include <SDL3/SDL.h>

#include <cstdlib>
#include <filesystem>
#include <string>
#include <vector>

#include <imgui.h>

#include "gfx_test_util.h"
#include "nxrt/overlay.h"
NXTEST_GROUP(gfx_overlay)

using namespace gfxtest;

namespace {

struct Rig {
    std::unique_ptr<Device> dev;
    std::unique_ptr<Renderer> rend;
    FrameLimiter limiter;
    std::unique_ptr<Overlay> overlay;
    bool window = false;

    bool make(bool with_window) {
        window = with_window;
        if (window) {
            if (!platform::init()) return false;
            platform::WindowDesc wd;
            wd.hidden = true;
            if (!platform::create_window(wd)) return false;
        }
        DeviceDesc dd;
        dd.validation = 1;
        dd.headless = 1;
        dev = Device::create(dd);
        if (!dev) return false;
        RendererDesc rd;
        rd.headless_width = 800;
        rd.headless_height = 450;
        rend = Renderer::create(*dev, rd);
        if (!rend) return false;
        Overlay::Context oc;
        oc.device = dev.get();
        oc.renderer = rend.get();
        oc.limiter = &limiter;
        oc.has_window = window;
        overlay = Overlay::create(oc);
        if (!overlay) return false;
        overlay->install_on_renderer();
        return true;
    }

    // One frame: the overlay draws inside end_frame when visible.
    void frame() {
        FrameInfo fi;
        if (!rend->begin_frame(&fi)) return;
        VkClearColorValue clear = {{0.1f, 0.1f, 0.1f, 1.f}};
        VkImageSubresourceRange rng = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        (void)clear; (void)rng;
        VkRenderingAttachmentInfo att = {VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO};
        att.imageView = fi.view;
        att.imageLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL;
        att.loadOp = VK_ATTACHMENT_LOAD_OP_CLEAR;
        att.storeOp = VK_ATTACHMENT_STORE_OP_STORE;
        att.clearValue.color = clear;
        VkRenderingInfo ri = {VK_STRUCTURE_TYPE_RENDERING_INFO};
        ri.renderArea = {{0, 0}, fi.extent};
        ri.layerCount = 1;
        ri.colorAttachmentCount = 1;
        ri.pColorAttachments = &att;
        vkCmdBeginRendering(fi.cmd, &ri);
        vkCmdEndRendering(fi.cmd);
        rend->end_frame();
    }

    ~Rig() {
        overlay.reset();
        rend.reset();
        dev.reset();
        if (window) {
            platform::destroy_window();
            platform::shutdown();
        }
    }
};

input::Event key(int scancode, bool down, bool repeat = false) {
    input::Event e;
    e.type = down ? input::EventType::KeyDown : input::EventType::KeyUp;
    e.flags = repeat ? input::kFlagRepeat : 0;
    e.u.key.scancode = scancode;
    return e;
}

input::Event motion(float x, float y) {
    input::Event e;
    e.type = input::EventType::MouseMotion;
    e.u.motion.x = x;
    e.u.motion.y = y;
    return e;
}

}  // namespace

NXTEST(toggle_key_through_the_input_queue) {
    Rig rig;
    REQUIRE(rig.make(false));
    Overlay& o = *rig.overlay;
    CHECK_EQ(o.toggle_scancode(), static_cast<int>(SDL_SCANCODE_F1));
    CHECK(!o.visible());
    CHECK(!o.wants_input());
    CHECK(!o.handle_event(key(SDL_SCANCODE_A, true)));          // hidden: nothing consumed
    CHECK(!o.handle_event(motion(30, 30)));
    CHECK(o.handle_event(key(SDL_SCANCODE_F1, true)));          // the toggle key is consumed
    CHECK(o.visible());
    CHECK(o.handle_event(key(SDL_SCANCODE_F1, true, true)));    // auto-repeat: consumed, no second toggle
    CHECK(o.visible());
    CHECK(o.handle_event(key(SDL_SCANCODE_F1, false)));         // release: consumed too
    CHECK(o.visible());
    CHECK(o.handle_event(key(SDL_SCANCODE_F1, true)));
    CHECK(!o.visible());
    // the same through the real queue
    input::queue_clear();
    input::queue_push(key(SDL_SCANCODE_F1, true));
    input::Event e;
    while (input::queue_pop(&e)) o.handle_event(e);
    CHECK(o.visible());
    rig.frame();
    CHECK(o.frames_drawn() >= 1);
}

NXTEST(mouse_is_wanted_only_over_the_menu) {
    // ImGui decides hover while it builds a frame: the pointer position goes in with the event, the answer is there after the next
    // drawn frame (wants_mouse), and button events are consumed on that state.
    Rig rig;
    REQUIRE(rig.make(false));
    Overlay& o = *rig.overlay;
    // build_ui lays panels out at (16,16). Without one the only window is Diagnostics, folded at the top right, so the test
    // gives itself a panel to hover (the panel spans x 16..776 at 800 px wide; the outside point below is 780).
    o.add_panel("mouse test panel", [] {});
    o.set_visible(true);
    for (int i = 0; i < 3; ++i) rig.frame();    // ImGui learns where its window is
    o.handle_event(motion(100, 60));
    rig.frame();
    std::printf("    pointer over the menu: wants_mouse %d\n", o.wants_mouse());
    CHECK(o.wants_mouse());
    input::Event click;
    click.type = input::EventType::MouseButtonDown;
    click.u.button = {1, 1, 100.f, 60.f};
    CHECK(o.handle_event(click));               // a click on the menu is the menu's
    click.type = input::EventType::MouseButtonUp;
    CHECK(o.handle_event(click));
    o.handle_event(motion(780, 430));           // bottom right corner: nothing there
    for (int i = 0; i < 4; ++i) rig.frame();    // ImGui trickles queued mouse events in, one change per frame
    std::printf("    pointer outside the menu: wants_mouse %d\n", o.wants_mouse());
    CHECK(!o.wants_mouse());
    click.type = input::EventType::MouseButtonDown;
    click.u.button = {1, 1, 780.f, 430.f};
    CHECK(!o.handle_event(click));              // the game gets it
    click.type = input::EventType::MouseButtonUp;
    CHECK(!o.handle_event(click));
    for (int i = 0; i < 3; ++i) rig.frame();
    input::Event w;
    w.type = input::EventType::MouseWheel;
    w.u.wheel.dy = 1.f;
    CHECK(!o.handle_event(w));
    o.set_visible(false);
    CHECK(!o.wants_mouse());
    CHECK(!o.handle_event(motion(100, 60)));    // hidden: nothing is consumed
}

NXTEST(relative_mouse_is_released_while_shown_and_restored_when_hidden) {
    Rig rig;
    REQUIRE(rig.make(true));
    Overlay& o = *rig.overlay;
    REQUIRE(platform::set_relative_mouse(true));
    CHECK(platform::relative_mouse());
    o.set_visible(true);
    CHECK(!platform::relative_mouse());      // the menu needs the pointer
    o.set_visible(false);
    CHECK(platform::relative_mouse());       // and the game gets raw aim back
    // a game that was not in relative mode stays out of it
    platform::set_relative_mouse(false);
    o.set_visible(true);
    o.set_visible(false);
    CHECK(!platform::relative_mouse());
}

NXTEST(extra_panels_run_only_while_the_overlay_is_visible) {
    Rig rig;
    REQUIRE(rig.make(false));
    Overlay& o = *rig.overlay;
    int runs = 0;
    o.add_panel("extra panel", [&] { ++runs; });
    rig.frame();
    rig.frame();
    CHECK_EQ(runs, 0);
    o.set_visible(true);
    rig.frame();
    rig.frame();
    CHECK_EQ(runs, 2);
    o.set_visible(false);
    rig.frame();
    CHECK_EQ(runs, 2);
    CHECK_EQ(rig.dev->validation_stats().errors, 0ull);
    CHECK_EQ(rig.dev->validation_stats().warnings, 0ull);
}

NXTEST(configured_toggle_key) {
    _putenv_s("NXRT_GFX_OVERLAY_KEY", "F9");
    Rig rig;
    const bool ok = rig.make(false);
    _putenv_s("NXRT_GFX_OVERLAY_KEY", "");
    REQUIRE(ok);
    Overlay& o = *rig.overlay;
    CHECK_EQ(o.toggle_scancode(), static_cast<int>(SDL_SCANCODE_F9));
    CHECK(!o.handle_event(key(SDL_SCANCODE_F1, true)));
    CHECK(!o.visible());
    CHECK(o.handle_event(key(SDL_SCANCODE_F9, true)));
    CHECK(o.visible());
    o.set_toggle_scancode(SDL_SCANCODE_GRAVE);
    CHECK(o.handle_event(key(SDL_SCANCODE_GRAVE, true)));
    CHECK(!o.visible());
}

NXTEST(picker_switch_controls_input_capture) {
    // The destination picker has its own persistent switch. While it is off, the hotkey path must not open a window and
    // the game must keep every input; turning it off while open must close the window instead of leaving an invisible
    // modal that still blocks the game.
    Rig rig;
    REQUIRE(rig.make(false));
    Overlay& o = *rig.overlay;
    CHECK(o.picker_enabled());

    o.set_picker_enabled(false);
    CHECK(!o.picker_enabled());
    o.toggle_picker();
    CHECK(!o.picker_open());
    CHECK(!o.blocks_game());
    CHECK(!o.wants_text_input());
    CHECK(!o.handle_event(key(SDL_SCANCODE_ESCAPE, true)));

    o.set_picker_enabled(true);
    o.toggle_picker();
    CHECK(o.picker_open());
    CHECK(o.blocks_game());
    CHECK(o.wants_text_input());
    CHECK(o.handle_event(key(SDL_SCANCODE_ESCAPE, true)));
    CHECK(!o.picker_open());
    CHECK(!o.blocks_game());
    CHECK(!o.wants_text_input());

    o.toggle_picker();
    CHECK(o.picker_open());
    o.set_picker_enabled(false);
    CHECK(!o.picker_open());
    CHECK(!o.blocks_game());
    CHECK(!o.wants_text_input());
}

NXTEST(menu_changes_are_applied_between_frames) {
    // The menu cannot recreate the swapchain in the middle of a frame; apply_pending() does it before the next one.
    Rig rig;
    REQUIRE(rig.make(false));
    Overlay& o = *rig.overlay;
    o.set_visible(true);
    rig.frame();
    const uint64_t creates = rig.rend->stats().swapchain_creates;
    o.apply_pending();   // nothing pending: nothing happens
    CHECK_EQ(rig.rend->stats().swapchain_creates, creates);
    CHECK_EQ(rig.dev->validation_stats().errors, 0ull);
}

// ---- Overlay font coverage ---------------------------------------------------------------
// The F1 menu and the on-screen keyboard draw UTF-8 strings that mix English, Chinese, Japanese, Korean and HUD
// marks (U+25CB/U+25CF/U+25C6/U+2605/U+2715). These tests keep the conversion lossless, prove the bundled face is
// found in both install layouts, and probe the merged ImGui atlas for one glyph of every script without a game.

namespace {

struct TempFontDir {
    std::filesystem::path path;
    TempFontDir() {
        std::error_code ec;
        path = std::filesystem::temp_directory_path() /
               ("nxrt-overlay-font-" + std::to_string(reinterpret_cast<uintptr_t>(this)));
        std::filesystem::remove_all(path, ec);
        std::filesystem::create_directories(path, ec);
    }
    ~TempFontDir() {
        std::error_code ec;
        std::filesystem::remove_all(path, ec);
    }
};

struct EnvValue {
    std::string key;
    std::string old;
    bool had = false;
    EnvValue(const char* k, const char* v) : key(k) {
        if (const char* o = std::getenv(k); o) {
            had = true;
            old = o;
        }
        _putenv_s(k, v);
    }
    ~EnvValue() { _putenv_s(key.c_str(), had ? old.c_str() : ""); }
};

std::filesystem::path repo_font_assets() {
    // NXRT_GFX_TEST_DATA_DIR points at <runtime-native>/tests/data/gfx; the fonts sit in <runtime-native>/assets/fonts.
    return std::filesystem::path(NXRT_GFX_TEST_DATA_DIR).parent_path().parent_path().parent_path() / "assets" / "fonts";
}

bool font_has_string(Overlay& o, const char* text, std::string* missing) {
    for (char32_t c : overlay_utf8_to_u32(text)) {
        if (!o.font_has_glyph(static_cast<uint32_t>(c))) {
            if (missing) *missing = "U+" + std::to_string(static_cast<uint32_t>(c));
            return false;
        }
    }
    return true;
}

const char* const kLanguageSamples[] = {
    "Xenoblade 2  ·  Settings",
    "异度神剑 2  ·  系统设置",
    "異度神劍 2  ·  系統設定",
    "ゼノブレイド2  設定",
    "● Applies live / ● 修改后实时生效",
    "南侧确认 (A / ✕)   東側確認 (B / ○)",
    "한글 메뉴 설정",
};

}  // namespace

NXTEST(utf8_roundtrip_keeps_menu_strings_intact) {
    for (const char* s : kLanguageSamples) {
        const std::u32string cps = overlay_utf8_to_u32(s);
        CHECK_EQ(overlay_u32_to_utf8(cps), std::string(s));
        REQUIRE(!cps.empty());
    }
    // A malformed byte becomes U+FFFD, never a dropped or overlong sequence.
    const std::u32string bad = overlay_utf8_to_u32("\xFF");
    REQUIRE(bad.size() == 1);
    CHECK_EQ(static_cast<uint32_t>(bad[0]), 0xFFFDu);
}

NXTEST(font_discovery_covers_package_payload_and_checkout_layouts) {
    TempFontDir tmp;
    const std::filesystem::path install = tmp.path / "install";
    std::error_code ec;
    std::filesystem::create_directories(install, ec);
    REQUIRE(!ec);
    const std::string name = "SourceHanSansSC-Regular.otf";
    const std::vector<std::string> paths = overlay_font_search_paths(install.string(), install.string(), name);

    const auto contains = [&](const std::filesystem::path& p) {
        return std::find(paths.begin(), paths.end(), p.string()) != paths.end();
    };
    // Proton / release package: fonts/ beside xc2_boot.exe.
    CHECK(contains(install / "fonts" / name));
    // Native install after the launcher moved the payload under app/: <root>/app/fonts.
    CHECK(contains(install / "app" / "fonts" / name));
    // A checkout run: assets/fonts under the repository root.
    CHECK(contains(install / "assets" / "fonts" / name));

    // The loader picks the first existing candidate; each layout must be discoverable on its own.
    for (const char* layout : {"fonts", "app/fonts", "assets/fonts"}) {
        std::filesystem::remove_all(tmp.path, ec);
        const std::filesystem::path font = install / layout / name;
        std::filesystem::create_directories(font.parent_path(), ec);
        std::filesystem::copy_file(repo_font_assets() / name, font, std::filesystem::copy_options::overwrite_existing, ec);
        REQUIRE(!ec);
        const std::vector<std::string> candidates = overlay_font_search_paths(install.string(), install.string(), name);
        std::string found;
        for (const std::string& candidate : candidates) {
            if (std::filesystem::exists(candidate, ec) && !ec) { found = candidate; break; }
        }
        CHECK_EQ(found, font.string());
    }
}

NXTEST(font_atlas_covers_cjk_scripts_and_hud_symbols) {
    const std::filesystem::path assets = repo_font_assets();
    const std::filesystem::path cjk = assets / "SourceHanSansSC-Regular.otf";
    const std::filesystem::path symbols = assets / "DejaVuSans.ttf";
    REQUIRE(std::filesystem::exists(cjk));
    REQUIRE(std::filesystem::exists(symbols));

    // Force the bundled face even though this machine may have a system CJK font, and point the override at the
    // repository copy so the test does not depend on /usr/share/fonts. NXRT_OVERLAY_FONT_BUNDLED is the same switch
    // a player uses when reporting broken text.
    EnvValue font_env("NXRT_OVERLAY_FONT", cjk.string().c_str());
    EnvValue force_env("NXRT_OVERLAY_FONT_BUNDLED", "1");
    Rig rig;
    REQUIRE(rig.make(false));
    Overlay& o = *rig.overlay;
    CHECK(!o.font_primary_path().empty());
    // NXRT_OVERLAY_FONT pins the primary face, so this run proves the repository's bundled face itself (not a system
    // font) covers the scripts; U+2715 below then has to come from the merged DejaVuSans.ttf beside it.
    CHECK_EQ(std::filesystem::path(o.font_primary_path()).filename().string(), std::string("SourceHanSansSC-Regular.otf"));

    // Script probes: Hangul syllable, Hiragana, a common CJK ideograph, plus the punctuation and HUD marks the
    // English and Chinese labels use. U+2715 is absent from Source Han Sans SC and comes from the merged symbol face.
    const uint32_t probes[] = {0x41u,   0xB7u,   0xD7u,   0x2013u, 0x2192u, 0x25C6u, 0x25CBu, 0x25CFu,
                               0x2605u, 0x2715u, 0xFF0Cu, 0xFF1Au, 0xFF1Fu, 0xAC00u, 0x3042u, 0x76F4u,
                               0x528Du, 0x8A2Du};
    for (uint32_t cp : probes) {
        char name[16];
        std::snprintf(name, sizeof name, "U+%04X", cp);
        CHECK_MSG(o.font_has_glyph(cp), name);
    }

    // Synthetic language switch: the same strings the menu draws in EN/ZH (simplified and traditional)/JA/KO plus the
    // symbol-only status lines. Drawing a frame is the render path; every code point must resolve in the merged atlas.
    o.add_panel("overlay fonts", [] {
        for (const char* s : kLanguageSamples) ImGui::TextUnformatted(s);
    });
    o.set_visible(true);
    rig.frame();
    CHECK(o.frames_drawn() > 0);
    for (const char* s : kLanguageSamples) {
        std::string missing;
        CHECK_MSG(font_has_string(o, s, &missing), std::string(s) + " missing " + missing);
    }
    CHECK_EQ(rig.dev->validation_stats().errors, 0ull);
}
