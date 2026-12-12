// SPDX-License-Identifier: GPL-3.0-or-later
#include "test_framework.h"
#include "project_root.h"

#ifndef _WIN32
#include "nxrt/win_compat.h"   // _putenv_s and the CRT helpers the mechanical <windows.h> rewrite routes here
#include <sys/personality.h>
#include <sys/prctl.h>
#include <unistd.h>
#include <malloc.h>   // mallopt, M_ARENA_MAX, M_MMAP_MAX, M_TRIM_THRESHOLD
#ifndef ADDR_NO_RANDOMIZE
#define ADDR_NO_RANDOMIZE 0x00400000
#endif
#endif

#include <cstdlib>
#include <cstring>
#include <set>

#ifdef NXRT_TEST_GAME_REGISTER
void NXRT_TEST_GAME_REGISTER(); // the test game (CMakeLists.txt NXRT_TEST_GAME): the tests run with its tables registered
#endif

namespace nxtest {
std::vector<Case>& cases() {
    static std::vector<Case> v;
    return v;
}
std::vector<Child>& children() {
    static std::vector<Child> v;
    return v;
}
static thread_local int t_failures = 0;
static thread_local bool t_skipped = false;
void fail(const char* file, int line, const char* expr, const std::string& detail) {
    std::printf("    FAILED %s:%d: %s %s\n", file, line, expr, detail.c_str());
    std::fflush(stdout);
    t_failures++;
}
void skip(const char* why) {
    std::printf("    SKIP: %s\n", why);
    t_skipped = true;
}
}  // namespace nxtest

static int run_all(int argc, char** argv);
#ifndef _WIN32
static void run_on_low_stack(int (*body)(int, char**), int argc, char** argv, int& ran, int& rc);
#endif

int main(int argc, char** argv) {
#ifndef _WIN32
    // The 39-bit hipc buffer descriptors (src/ipc/hipc.cpp kMaxAddr) demand that stack AND heap buffers stay
    // below 2^39. Windows gets this from /HIGHENTROPYVA:NO on nxrt_tests; on Linux the kernel randomizes the
    // brk heap up to ~32 GiB, and with ASLR on, every run re-places it somewhere new - full-ASLR kernels put
    // it near 0x7... routinely. So re-exec once with ADDR_NO_RANDOMIZE: the same image then loads with a
    // deterministic low heap (~0x1f000000, right after the non-PIE bss) and a low main stack. The guard env
    // var stops the exec from looping; re-exec happens before any runtime state exists, so nothing is lost.
    if (!getenv("NXRT_TESTS_NOASLR")) {
        _putenv_s("NXRT_TESTS_NOASLR", "1");
        if (personality(ADDR_NO_RANDOMIZE) >= 0) {
            prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);   // execv of our own image stays allowed under yama
            execv("/proc/self/exe", argv);
        }
        // execv only returns on failure; fall through and run with whatever layout we got.
    }
    // The 39-bit hipc descriptors need every buffer the tests hand them below 2^39, stack and heap alike.
    // The stack side is run_on_low_stack below; the heap side is malloc's. Linux maps the process mmap region
    // just under the highest guest reservation, so malloc's mmap'd chunks (large or aligned allocations and
    // every secondary arena heap) land around 0x72..., above the line. Disable malloc's own mmap and keep a
    // single arena, so every allocation comes from the main brk heap (~0x1f000000 for this non-PIE binary).
    // Both settings must be in place before any allocation can open a secondary arena, hence before the
    // low-stack thread below is created - not inside run_all, which already runs on that thread.
    mallopt(M_ARENA_MAX, 1);        // no per-thread arenas (their heaps are always mmap'd)
    mallopt(M_MMAP_MAX, 0);         // ... and no mmap'd chunks of any size
    mallopt(M_TRIM_THRESHOLD, -1);  // ... so shrinking the heap back cannot force a remap cycle
    // Run the whole body (test loop and child modes alike) on a thread with an explicitly low-mapped stack,
    // see run_on_low_stack below; only if that setup fails does the body run on the main thread.
    int ran = 0, rc = 0;
    run_on_low_stack(run_all, argc, argv, ran, rc);
    if (ran) return rc;
#endif
    return run_all(argc, argv);
}

#ifndef _WIN32
#include <pthread.h>
#include <sys/mman.h>
#include <malloc.h>   // mallopt, M_MMAP_MAX, M_TRIM_THRESHOLD

#ifndef MAP_FIXED_NOREPLACE
#define MAP_FIXED_NOREPLACE 0x01000000
#endif

// hipc descriptors encode buffer addresses in 39-bit fields (kMaxAddr, src/ipc/hipc.cpp), and the svc tests pass
// their stack buffers straight into those descriptors. Upstream keeps them in range on Windows with
// /HIGHENTROPYVA:NO on nxrt_tests, which places the process stack low; Linux has no such switch - thread stacks
// are always mapped near 0x7fff..., above 2^39. So run the test body on a thread whose stack is mapped below
// 2^39 instead. The address 0x900000000 is below kMaxAddr and clear of every fixed guest VA base
// (include/nxrt/memory.h, lowest kAliasBase 0x2000000000) as well as of the non-PIE exe and its brk heap, so
// MAP_FIXED_NOREPLACE either lands exactly there or fails without disturbing anything. The 1 MiB PROT_NONE
// guard below the stack makes recursive overflow fault into it, as the stack-overflow detection expects; if
// the fixed mapping fails, fall back to a default-stack thread (39-bit-dependent tests then fail as before).
constexpr uintptr_t kStackHint = 0x900000000ull;
constexpr size_t kGuard = 1ull << 20;
constexpr size_t kStack = 8ull << 20;

struct RunArgs {
    int (*body)(int, char**);
    int argc;
    char** argv;
    int rc;
};

void* run_body(void* p) {
    RunArgs* a = static_cast<RunArgs*>(p);
    a->rc = a->body(a->argc, a->argv);
    return nullptr;
}

// Sets ran=1 and rc to the body's exit code when the thread worked; ran stays 0 when setup failed.
void run_on_low_stack(int (*body)(int, char**), int argc, char** argv, int& ran, int& rc) {
    void* region = mmap(reinterpret_cast<void*>(kStackHint), kGuard + kStack, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE | MAP_FIXED_NOREPLACE, -1, 0);
    if (region == MAP_FAILED)
        region = mmap(nullptr, kGuard + kStack, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    if (region == MAP_FAILED) return;
    if (mprotect(region, kGuard, PROT_NONE) != 0) return;
    pthread_attr_t attr;
    if (pthread_attr_init(&attr) != 0) return;
    if (pthread_attr_setstack(&attr, static_cast<char*>(region) + kGuard, kStack) != 0) {
        pthread_attr_destroy(&attr);
        return;
    }
    RunArgs args { body, argc, argv, 0 };
    pthread_t th;
    if (pthread_create(&th, &attr, run_body, &args) != 0) {
        pthread_attr_destroy(&attr);
        return;
    }
    pthread_attr_destroy(&attr);
    pthread_join(th, nullptr);
    ran = 1;
    rc = args.rc;
}
#endif

static int run_all(int argc, char** argv) {
    using namespace nxtest;
    std::setvbuf(stdout, nullptr, _IONBF, 0);
#ifndef _WIN32
    // The 39-bit hipc descriptors need every buffer the tests hand them below 2^39, stack (run_on_low_stack) and
    // heap alike. The guest VA reservations from kAliasBase up to kHeapBase+12GiB sit above that line, and Linux
    // places the process mmap region just under the highest reservation, so malloc's mmap'd chunks (large or
    // aligned allocations, secondary arenas) land around 0x72... Disabling malloc's own mmap makes every
    // allocation come from the main brk arena, which for this non-PIE binary ends at ~0x1f000000, far below
    // 2^39. Mallopt must run before the first big allocation, so it goes at the head of the test body.
    mallopt(M_MMAP_MAX, 0);        // no mmap'd chunks of any size
    mallopt(M_TRIM_THRESHOLD, -1);  // ... so shrinking the heap back cannot force a remap cycle
#endif
#ifdef NXRT_TEST_GAME_REGISTER
    NXRT_TEST_GAME_REGISTER();
#endif
    // The runtime opens its shader cache only from [nvn] shader_cache / NXRT_NVN_SHADER_CACHE (no work-folder fallback),
    // so the test process points it at the game's cache unless the environment already sets it.
    if (!std::getenv("NXRT_NVN_SHADER_CACHE") && !project_root().empty()) _putenv_s("NXRT_NVN_SHADER_CACHE", project_path("work/shader_cache/spirv").c_str());
    if (argc >= 2 && !std::strcmp(argv[1], "--list")) {
        std::set<std::string> groups;
        for (auto& c : cases()) groups.insert(c.group);
        for (auto& g : groups) std::printf("%s\n", g.c_str());
        return 0;
    }
    if (argc >= 3 && !std::strcmp(argv[1], "--child")) {
        for (auto& c : children())
            if (!std::strcmp(c.name, argv[2])) return c.fn(argc - 3, argv + 3);
        std::fprintf(stderr, "no child mode %s\n", argv[2]);
        return 90;
    }
    const char* want = argc >= 2 ? argv[1] : "--all";
    bool all = !std::strcmp(want, "--all");
    int passed = 0, failed = 0, skipped = 0, ran = 0;
    for (auto& c : cases()) {
        std::string full = std::string(c.group) + "." + c.name;
        if (!all && full != want && std::strcmp(c.group, want) != 0) continue;
        ran++;
        t_failures = 0;
        t_skipped = false;
        std::printf("[ RUN  ] %s\n", full.c_str());
        c.fn();
        if (t_failures) {
            failed++;
            std::printf("[ FAIL ] %s (%d check(s) failed)\n", full.c_str(), t_failures);
        } else if (t_skipped) {
            skipped++;
            std::printf("[ SKIP ] %s\n", full.c_str());
        } else {
            passed++;
            std::printf("[  OK  ] %s\n", full.c_str());
        }
    }
    if (!ran) {
        std::printf("no test matches '%s'\n", want);
        return 2;
    }
    std::printf("SUMMARY %s: %d passed, %d failed, %d skipped (of %d)\n", want, passed, failed, skipped, ran);
    return failed ? 1 : 0;
}
