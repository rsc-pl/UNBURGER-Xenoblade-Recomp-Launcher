// SPDX-License-Identifier: GPL-3.0-or-later
// xcx_boot: the native Xenoblade X (Switch 2 Edition) boot harness.
//
// It performs the loader sequence the console performs, with the game data the player extracted
// from their own copy:
//   1. map rtld, main, subsdk0 and sdk at the bases the lifter baked into the generated code,
//   2. register each lifted module table with the runtime,
//   3. link the modules (the host linker, or the game's own rtld),
//   4. adopt the host main thread as the guest main thread,
//   5. enter rtld at offset 0 with x0 = 0, x1 = the main thread handle.
//
// The ExeFS is four modules, not the seven the other Xenoblade Switch 2 dumps carry, so this boot
// uses its own table instead of the seven-module one.
//
// The two SDK-level corrections the retail launch needs are armed here at the XBX addresses:
//   * the boot parameter block receives the adopted main thread handle before the thread manager
//     constructor reads it,
//   * VammManager::InitializeIfEnabled runs before the first AllocateAddressRegion.
// The rtld helper at 0x16b0 is also answered in the host; the reference run never reached it.
// Three main-image sites are used: the character appearance setter at main+0x340c2c, the apply at
// main+0x340d44 and the model update at main+0x194a70. All three are verified for this Build ID
// and are gated by its Build ID check. No scene or frame-boundary site is used.
//
// Graphics is optional: `--gfx none` reaches the first SVC/host import without a device,
// `--gfx headless` creates the offscreen Vulkan device and the NVN back end for shader discovery,
// and `--gfx window` adds the SDL window, the device and renderer that present, and play mode
// (overlay, input and pacing) that a person uses. `--prepare-shaders` runs the shared offline
// pipeline preparation on the offscreen device and exits; it needs no ExeFS and does not enter
// the guest.
//
//   xcx_boot --exefs DIR [--link host|rtld] [--gfx none|headless|window] [--prepare-shaders] [--force-prepare] [--programs FILE] [--log FILE]
#ifdef _WIN32
#include <windows.h>
#else
#include "nxrt/win_compat.h"
#endif

#include <atomic>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <memory>
#include <string>

#include "nxrt/config.h"
#include "nxrt/display_plan.h"
#include "nxrt/diag.h"
#include "nxrt/dispatch.h"
#include "nxrt/gfx.h"
#include "nxrt/hooks.h"
#include "nxrt/kernel.h"
#include "nxrt/log.h"
#include "nxrt/memory.h"
#include "nxrt/module.h"
#include "nxrt/nvn.h"
#include "nxrt/nvn_backend.h"
#include "nxrt/nxmodule.h"
#include "nxrt/platform.h"
#include "nxrt/play.h"
#include "nxrt/runtime.h"

#include "xcxns2/xcxns2_character.h"
#include "xcxns2/xcxns2_character_overlay.h"
#include "xcxns2/xcxns2_game.h"
#include "xc2_modules.h"

extern "C" {
#ifndef XC2_RT_DLL
extern const NxModule nxmod_main, nxmod_sdk, nxmod_subsdk0, nxmod_rtld;
extern const uint32_t nxmod_main_abi, nxmod_sdk_abi, nxmod_subsdk0_abi, nxmod_rtld_abi;
#endif
// The XC2-sdk audio and Opus shims are linked but not armed below: their entry points are found by
// export name, and this title's sdk image has not been validated for them.
void xc2_opus301_install();
void xc2_audio301_install();
}

#ifndef XCX_BUILD_STAMP
#define XCX_BUILD_STAMP "dev"
#endif

namespace {

constexpr uint64_t kSdkBase = 0x7500000000ull;
constexpr uint64_t kRtldBase = 0x7700000000ull;

uint32_t g_main_handle = 0;

// The module table: with XC2_RT_DLL the executable owns it and hands it over; without the define
// this is the exe entry and the table below is the one the file always carried. A small range
// wrapper lets the loops read both the same way.
struct ModuleTable {
    const ModEntry* first;
    int count;
    const ModEntry* begin() const { return first; }
    const ModEntry* end() const { return first + count; }
};

#ifdef XC2_RT_DLL
static const ModEntry* g_modules = nullptr;
static int g_module_count = 0;
static ModuleTable module_table() { return ModuleTable{g_modules, g_module_count}; }
#else
// The console loader's order: rtld first (it is the entry), then main, subsdk0, sdk.
const ModEntry kModules[] = {
    {"rtld", &nxmod_rtld, &nxmod_rtld_abi},
    {"main", &nxmod_main, &nxmod_main_abi},
    {"subsdk0", &nxmod_subsdk0, &nxmod_subsdk0_abi},
    {"sdk", &nxmod_sdk, &nxmod_sdk_abi},
};
static ModuleTable module_table() { return ModuleTable{kModules, int(sizeof(kModules) / sizeof(kModules[0]))}; }
#endif

[[noreturn]] void die(const char* fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    std::vfprintf(stderr, fmt, ap);
    std::fputc('\n', stderr);
    nxrt::log_flush();
    std::exit(2);
}

bool file_exists(const std::string& path) {
    const DWORD attributes = GetFileAttributesA(path.c_str());
    return attributes != INVALID_FILE_ATTRIBUTES && !(attributes & FILE_ATTRIBUTE_DIRECTORY);
}

const ModEntry* module_by_name(const char* name) {
    for (const ModEntry& module : module_table()) {
        if (!std::strcmp(module.file, name)) return &module;
    }
    die("the module table has no %s", name);
}

uint64_t module_base(const char* name) { return module_by_name(name)->nx->base; }

// The offline pipeline preparation (`--prepare-shaders`). It needs the offscreen device and the NVN
// back end but no guest code: the shader cache and the pipeline keys are the inputs, so an install
// can be prepared without loading the game. The pass is the shared one the other native titles
// run, and its output is the persisted pipeline cache and prepare.state.
bool run_shader_prepare(bool force, const std::string& programs_file) {
    nxrt::nvn::ShaderPrepareOptions options;
    options.programs_file = programs_file;
    options.only_if_needed = !force;
    options.force = force;
    options.progress = [](uint64_t done, uint64_t total) {
        nxrt::diag_progress();
        static std::atomic<uint64_t> next_log{1000};
        uint64_t mark = next_log.load(std::memory_order_relaxed);
        if ((done >= mark || (total > 0 && done == total)) && next_log.compare_exchange_strong(mark, done + 1000, std::memory_order_relaxed)) {
            NXLOG_I("xcx", "shader prepare: %llu / %llu programs", static_cast<unsigned long long>(done), static_cast<unsigned long long>(total));
            std::fprintf(stderr, "shader prepare: %llu / %llu\n", static_cast<unsigned long long>(done), static_cast<unsigned long long>(total));
        }
        return true;
    };
    nxrt::nvn::ShaderPrepareResult result;
    const bool ok = nxrt::nvn::prepare_shaders(options, &result);
    if (!ok) {
        NXLOG_W("xcx", "shader prepare failed: %s", result.error.c_str());
        std::fprintf(stderr, "shader prepare failed: %s\n", result.error.c_str());
        return false;
    }
    if (result.already_ready) {
        NXLOG_I("xcx", "shader prepare: cache already up to date (%llu programs)", static_cast<unsigned long long>(result.programs));
        std::fprintf(stderr, "shader prepare: already ready (%llu programs)\n", static_cast<unsigned long long>(result.programs));
    } else {
        NXLOG_I("xcx", "shader prepare: %s (%llu/%llu prepared, %llu parts, %.2f s)", result.cancelled ? "cancelled" : "done",
                static_cast<unsigned long long>(result.prepared), static_cast<unsigned long long>(result.programs),
                static_cast<unsigned long long>(result.parts), result.seconds);
        std::fprintf(stderr, "shader prepare: %llu/%llu prepared, %llu missing, %llu failed, %llu parts in %.2f s\n",
                     static_cast<unsigned long long>(result.prepared), static_cast<unsigned long long>(result.programs),
                     static_cast<unsigned long long>(result.missing_shaders), static_cast<unsigned long long>(result.failed),
                     static_cast<unsigned long long>(result.parts), result.seconds);
    }
    return !result.cancelled && result.failed == 0;
}

}  // namespace

#ifdef XC2_RT_DLL
// The exe half owns the module table and hands it over before the entry runs.
extern "C" __declspec(dllexport) void xcx_rt_set_modules(const ModEntry* mods, int count) {
    g_modules = mods;
    g_module_count = count;
}
extern "C" __declspec(dllexport) const char* xcx_rt_build_stamp() { return XCX_BUILD_STAMP; }
extern "C" __declspec(dllexport) int xcx_rt_main(int argc, char** argv) {
#else
int main(int argc, char** argv) {
#endif
    std::string exefs;
    std::string link = "host";
    std::string entry_mode = "rtld";
    std::string gfx_mode = "none";
    std::string programs_file;
    bool prepare_only = false;
    bool force_prepare = false;
    const char* log_path = "xcx_boot.log";
    for (int i = 1; i < argc; ++i) {
        auto arg = [&](const char* name) { return !std::strcmp(argv[i], name) && i + 1 < argc; };
        if (arg("--exefs")) exefs = argv[++i];
        else if (arg("--link")) link = argv[++i];
        else if (arg("--entry")) entry_mode = argv[++i];
        else if (arg("--gfx")) gfx_mode = argv[++i];
        else if (!std::strcmp(argv[i], "--prepare-shaders")) prepare_only = true;
        else if (!std::strcmp(argv[i], "--force-prepare")) force_prepare = true;
        else if (arg("--programs")) programs_file = argv[++i];
        else if (arg("--log")) log_path = argv[++i];
        else die("usage: xcx_boot --exefs DIR [--link host|rtld] [--gfx none|headless|window] [--prepare-shaders] [--force-prepare] [--programs FILE] [--log FILE]");
    }
    // A preparation run reads the shader cache and the recorded pipeline keys, never the guest
    // modules, so it does not need an ExeFS. It is always offscreen: the pass has no window and no
    // presentation.
    if (prepare_only) gfx_mode = "headless";
    if (exefs.empty() && !prepare_only) die("--exefs is required: point it at the ExeFS you extracted from your own copy");
    if (!exefs.empty() && (exefs.back() == '\\' || exefs.back() == '/')) exefs.pop_back();

    nxrt_register_game_xcxns2_core();

    nxrt::InitOptions init;
    init.log_path = log_path;
    if (!nxrt::init(init)) die("runtime start-up failed (address-space layout)");
    nxrt::play::load();

    // The character appearance hook needs the main image the lift was built from. A different
    // Build ID leaves it uninstalled, and the game keeps its original appearance.
    if (!prepare_only && !exefs.empty() &&
        !nxrt::games::xcxns2::character_install(exefs.c_str())) {
        NXLOG_W("boot", "character appearance preferences are inactive: the ExeFS main image is not "
                        "the supported Build ID");
    }
    if (!prepare_only) {
        // The provider has to be registered before the guest reaches the appearance setter. The
        // catalog and [xcx] preferences are loaded here, after nxrt::init() read nxrt.ini.
        nxrt::games::xcxns2::character_customization_init();
    }

    // The NVN front end registers `nvnBootstrapLoader` and the entry-point thunks even when no
    // device is created. The game reaches NVN only through that export, and an unresolved answer
    // would make it call a null function pointer.
    nxrt::nvn::install();

    if (gfx_mode != "none" && gfx_mode != "headless" && gfx_mode != "window")
        die("unknown --gfx value: %s (expected none, headless or window)", gfx_mode.c_str());

    std::unique_ptr<nxrt::gfx::Device> gfx_device;
    std::unique_ptr<nxrt::gfx::Renderer> gfx_renderer;
    bool started_play = false;
    if (gfx_mode != "none") {
        const bool windowed = gfx_mode == "window";
        const nxrt::play::DisplayConfig display = nxrt::play::display();
        std::string error;
        // The window must exist before the Vulkan device so the surface can be created against it,
        // and only a windowed boot presents. A headless boot keeps the offscreen device that shader
        // discovery measures.
        if (windowed) {
            if (!nxrt::platform::init()) die("cannot initialize the window platform");
            nxrt::platform::WindowDesc window_desc;
            window_desc.title = nxrt::game::info().title;
            const bool borderless = display.window_mode == "borderless";
            const bool exclusive = display.window_mode == "exclusive";
            const bool fullscreen = borderless || exclusive;
            int desktop_w = 0, desktop_h = 0;
            nxrt::platform::desktop_size(&desktop_w, &desktop_h);
            const nxrt::display_plan::BootWindow boot = nxrt::display_plan::boot_window_size(
                fullscreen,
                static_cast<int>(nxrt::config_get_int("gfx", "window_width", 0)),
                static_cast<int>(nxrt::config_get_int("gfx", "window_height", 0)),
                display.width, display.height, desktop_w, desktop_h);
            window_desc.width = boot.width;
            window_desc.height = boot.height;
            NXLOG_I("boot", "window %dx%d (%s)", window_desc.width, window_desc.height,
                    display.window_mode.c_str());
            if (!nxrt::platform::create_window(window_desc)) die("cannot create the window");
        }
        nxrt::gfx::DeviceDesc device_desc;
        device_desc.headless = windowed ? 0 : 1;
        gfx_device = nxrt::gfx::Device::create(device_desc, &error);
        if (!gfx_device) die("graphics device: %s", error.c_str());
        nxrt::gfx::RendererDesc renderer_desc;
        const int64_t width = nxrt::config_get_int("gfx", "window_width", 0);
        const int64_t height = nxrt::config_get_int("gfx", "window_height", 0);
        renderer_desc.headless_width =
            (width >= 320 && width <= 7680) ? static_cast<uint32_t>(width) : 1280;
        renderer_desc.headless_height =
            (height >= 240 && height <= 4320) ? static_cast<uint32_t>(height) : 720;
        gfx_renderer = nxrt::gfx::Renderer::create(*gfx_device, renderer_desc, &error);
        if (!gfx_renderer) die("renderer: %s", error.c_str());
        if (windowed) {
            // A fullscreen switch waits for the swapchain to exist, so it runs after the renderer.
            if (display.window_mode == "borderless")
                nxrt::platform::set_fullscreen(nxrt::platform::FullscreenMode::Borderless);
            else if (display.window_mode == "exclusive")
                nxrt::platform::set_fullscreen(nxrt::platform::FullscreenMode::Exclusive);
        }
        nxrt::nvn::BackendDesc backend;
        backend.device = gfx_device.get();
        backend.renderer = gfx_renderer.get();
        // Play mode owns the frame limiter and the aspect policy; the back end shares that one so
        // pacing, the overlay and the present mode all count the same presented frame.
        backend.limiter = nxrt::play::limiter();
        backend.keep_aspect = display.keep_aspect;
        if (!nxrt::nvn::install_backend(backend)) die("NVN back end failed to start (see the log)");
        if (prepare_only) {
            const bool ok = run_shader_prepare(force_prepare, programs_file);
            nxrt::nvn::shutdown_backend();
            gfx_renderer.reset();
            gfx_device.reset();
            nxrt::shutdown();
            return ok ? 0 : 1;
        }
        if (windowed) {
            nxrt::play::StartOptions play_options;
            play_options.device = gfx_device.get();
            play_options.renderer = gfx_renderer.get();
            play_options.window = true;
            play_options.overlay = true;
            // Play mode pumps the window and its input while the guest boots, installs the frame
            // limiter and the F1 overlay, and quits the process when the window is closed.
            if (!nxrt::play::start(play_options)) die("play mode failed to start");
            started_play = true;
        }
    }

    nxrt::config_set("boot", "link", link.c_str());
    nxrt::config_set("boot", "guest_relinks",
                     (link == "host" && entry_mode == "rtld" && !std::getenv("XCX_ADDR")) ? "1" : "0");
    nxrt::config_set("process", "program_id", "0x0100453019AA8000");
    // The launcher, the adapter and the player's ini or environment own the language and the
    // region. The boot does not choose a language, and it supplies the region fallback the retail
    // path uses only when no other layer set a value, so an explicit choice always wins.
    if (!nxrt::config_has("system", "region")) nxrt::config_set("system", "region", "USA");

    for (const ModEntry& module : module_table()) {
        const std::string path = exefs + "/" + module.file;
        if (!file_exists(path)) die("module file not found: %s", path.c_str());
        nxrt::LoadOptions options;
        options.name = module.file;
        options.base = module.nx->base;
        std::string error;
        nxrt::Module* loaded = nxrt::module_load_nso_file(path.c_str(), options, &error);
        if (!loaded) die("cannot load %s: %s", module.file, error.c_str());
        if (loaded->base() != module.nx->base) {
            die("module %s mapped at 0x%llx, lifted for 0x%llx", module.file,
                static_cast<unsigned long long>(loaded->base()),
                static_cast<unsigned long long>(module.nx->base));
        }
        const nxrt::RegResult registered = nxrt::nxmodule_register(loaded, module.nx, *module.abi);
        if (!registered.ok()) die("lifted module %s refused: %s", module.file, registered.message.c_str());
        NXLOG_I("boot", "module %s at 0x%llx", module.file,
                static_cast<unsigned long long>(loaded->base()));
    }

    // The sdk thread manager constructor at sdk+0x150244 reads the main thread handle from the
    // boot parameter block. On the loader path that block's first word is zero, which makes every
    // handle comparison degenerate and can end in nn::diag::AbortImpl. Write the adopted handle at
    // this entry, before the constructor body runs. The block is reached through the pointer at
    // sdk+0xddfbd0.
    nxrt::hook_add_entry(kSdkBase + 0x150244, [](Ctx*, uint64_t, void*) -> int {
        const uint64_t pointer = kSdkBase + 0xddfbd0;
        uint64_t block = 0;
        if (nxrt::mem::is_mapped(pointer, 8))
            std::memcpy(&block, reinterpret_cast<const void*>(static_cast<uintptr_t>(pointer)), 8);
        if (block && nxrt::mem::is_mapped(block, 4)) {
            std::memcpy(reinterpret_cast<void*>(static_cast<uintptr_t>(block)), &g_main_handle, 4);
            static std::atomic<int> logged{0};
            if (logged.fetch_add(1) == 0)
                NXLOG_W("boot", "boot parameter block 0x%llx: main thread handle 0x%x written",
                        static_cast<unsigned long long>(block), g_main_handle);
        }
        return 0;
    }, nullptr);
    // Nothing in this ExeFS calls nn::os::detail::VammManager::InitializeIfEnabled, so the first
    // AllocateAddressRegion finds the address-space allocator at manager+0x40 == null and returns a
    // null region the game then writes. Run the initializer once, immediately before the call,
    // with the same manager; the whole register context is restored afterwards.
    nxrt::hook_add_entry(kSdkBase + 0x14e040, [](Ctx* c, uint64_t, void*) -> int {
        const uint64_t manager = c->x[0];
        uint64_t initialised = 0;
        if (nxrt::mem::is_mapped(manager + 0x40, 8))
            std::memcpy(&initialised,
                        reinterpret_cast<const void*>(static_cast<uintptr_t>(manager + 0x40)), 8);
        if (!initialised) {
            const Ctx saved = *c;
            c->x[0] = manager;
            nxrt::dispatch_call(c, kSdkBase + 0x14de3c);
            *c = saved;
            uint64_t after = 0;
            if (nxrt::mem::is_mapped(manager + 0x40, 8))
                std::memcpy(&after,
                            reinterpret_cast<const void*>(static_cast<uintptr_t>(manager + 0x40)), 8);
            static std::atomic<int> logged{0};
            if (logged.fetch_add(1) == 0)
                NXLOG_W("boot", "VammManager 0x%llx: InitializeIfEnabled called, +0x40 0x%llx -> 0x%llx",
                        static_cast<unsigned long long>(manager),
                        static_cast<unsigned long long>(initialised),
                        static_cast<unsigned long long>(after));
        }
        return 0;
    }, nullptr);
    nxrt::hook_add_entry(kRtldBase + 0x16b0, [](Ctx*, uint64_t, void*) -> int {
        *reinterpret_cast<uint32_t*>(static_cast<uintptr_t>(kRtldBase + 0x3000)) = 1;
        return 1;
    });

    // The XC2-sdk Opus and nn::audio installers are linked but not armed by default: their SDK
    // entry points are found by name, and this sdk image has not been validated for them. The
    // environment switches allow a diagnostic run without a rebuild.
    if (std::getenv("XCX_301_OPUS")) xc2_opus301_install();
    if (std::getenv("XCX_301_AUDIO")) xc2_audio301_install();

    nxrt::module_override_symbol("nvnBootstrapLoader");
    if (!nxrt::module_symbol_overridden("nvnBootstrapLoader")) {
        NXLOG_W("boot", "nvnBootstrapLoader was not forced to the host");
    } else if (const uint64_t definition = nxrt::nxmodule_find_export("nvnBootstrapLoader")) {
        if (nxrt::HleFn handler = nxrt::hle_lookup("nvnBootstrapLoader")) {
            nxrt::fn_register(definition, handler);
        }
    }

    if (link == "host") {
        if (!nxrt::module_link_all()) die("linking the modules failed (see the log)");
    } else {
        nxrt::module_protect_all();
    }

    const uint64_t stack =
        static_cast<uint64_t>(nxrt::config_get_int("boot", "main_stack_kb", 1024)) << 10;
    const uint32_t handle = nxrt::kernel::main_thread_adopt(stack, "main");
    if (!handle) die("cannot create the main thread");
    Ctx* context = nxrt::kernel::current_ctx();
    g_main_handle = handle;

    uint64_t entry = module_base("rtld");
    if (entry_mode == "main") {
        // No nnMain address is verified for this Build ID, and the XC2 nnMain offset belongs to
        // another title. Refuse instead of entering unrelated code.
        die("--entry main needs XBX's nnMain, which is not verified; use the default rtld entry or XCX_ADDR");
    } else if (entry_mode != "rtld") {
        die("unknown --entry value: %s (expected rtld, or XCX_ADDR for an explicit address)",
            entry_mode.c_str());
    }
    if (const char* address = std::getenv("XCX_ADDR")) entry = std::strtoull(address, nullptr, 0);
    if (!nxrt::fn_lookup(entry)) die("the lifted module has no function at 0x%llx",
                                     static_cast<unsigned long long>(entry));
    context->x[0] = 0;
    context->x[1] = handle;
    context->x[2] = 0;
    context->x[3] = 0;
    context->x[30] = 0;
    NXLOG_I("boot", "entering guest at 0x%llx (x1 = main thread handle 0x%x)",
            static_cast<unsigned long long>(entry), handle);
    nxrt::dispatch_call(context, entry);
    NXLOG_I("boot", "the entry function returned (x0 = 0x%llx)",
            static_cast<unsigned long long>(context->x[0]));
    nxrt::kernel::main_thread_release();
    if (started_play) nxrt::play::stop();
    if (gfx_mode != "none") nxrt::nvn::shutdown_backend();
    gfx_renderer.reset();
    gfx_device.reset();
    if (gfx_mode == "window") nxrt::platform::shutdown();
    nxrt::shutdown();
    return static_cast<int>(context->x[0] & 0xff);
}
