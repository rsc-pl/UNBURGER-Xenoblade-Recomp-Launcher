// SPDX-License-Identifier: GPL-3.0-or-later
// Crash handler (declared in nxrt/diag.h): an unhandled-exception filter that writes the "HOST EXCEPTION" report, plus a
// vectored handler that catches stack overflow on a fresh helper thread. Guest traps (0xE0000001 / 0xE0000002) arrive at
// the unhandled filter like any other exception. The layout of the report follows crash_build_report() in diag.h.
// Idea from smo-recomp runtime/core/hostrt.c crash_filter; written here from scratch.
#include "nxrt/diag.h"

#ifdef _WIN32
#include <windows.h>
#else
#include "nxrt/win_compat.h"
#endif

#include <atomic>
#include <cstdarg>
#include <cstdint>
#include <cstdlib>
#include <cstdio>
#include <mutex>
#include <string>
#include <vector>

#include "nxrt/abi.h"
#include "nxrt/config.h"
#include "nxrt/host_path.h"
#include "nxrt/dispatch.h"
#include "nxrt/gauge.h"
#include "nxrt/log.h"
#include "nxrt/symbols.h"
#include "stackwalk.h"

namespace nxrt {
namespace kernel {
// svc_memory.cpp: whether MapPhysicalMemory granted this guest page (diagnostic only).
bool physical_page_granted(uint64_t addr);
}  // namespace kernel

namespace {

constexpr DWORD kTrapCode = 0xE0000001u;
constexpr DWORD kUntranslatedCode = 0xE0000002u;
constexpr DWORD kGuestBreakCode = 0xE0000003u;   // svcBreak / svcReturnFromException (svc_thread.cpp)
constexpr size_t kMaxHostFrames = 32;
constexpr int kMaxGuestFrames = 24;
constexpr DWORD kOverflowWaitMs = 30000;

std::mutex g_install_mu;
bool g_installed = false;
LPTOP_LEVEL_EXCEPTION_FILTER g_prev_filter = nullptr;
void* g_veh = nullptr;

// Options copied at install time and read by the handler.
bool g_path_given = false;  // false: default "<exe>_crash.txt" next to the exe; true with "" : no file
std::string g_path;
bool g_terminate = true;
uint32_t g_exit_code = 4;
void (*g_on_report)(const char*, void*) = nullptr;
void* g_user = nullptr;

thread_local bool g_in_handler = false;        // set while the handler runs ON THIS THREAD: a second exception there terminates.
// Per-thread: a guest abort on the main thread and a simultaneous fault on a render thread must each still write
// their report instead of tripping a shared flag and dying as "second exception" before it is written.
std::atomic<bool> g_overflow_reported{false};   // the vectored handler already reported this stack overflow
std::atomic<uint32_t> g_reports{0};

// Stack overflow: the faulting thread has no stack left, so its record and context are copied into these statics and a
// helper thread builds the report from them.
EXCEPTION_RECORD g_ov_rec{};
CONTEXT g_ov_ctx{};
DWORD g_ov_tid = 0;

#if defined(__clang__) || defined(__GNUC__)
__attribute__((format(printf, 2, 3)))
#endif
void appendf(std::string& out, const char* fmt, ...) {
    char buf[256];
    va_list ap;
    va_start(ap, fmt);
    va_list ap2;
    va_copy(ap2, ap);
    int n = std::vsnprintf(buf, sizeof buf, fmt, ap);
    if (n >= 0 && static_cast<size_t>(n) < sizeof buf) {
        out.append(buf, static_cast<size_t>(n));
    } else if (n > 0) {
        std::string big(static_cast<size_t>(n) + 1, '\0');
        std::vsnprintf(big.data(), big.size(), fmt, ap2);
        out.append(big.data(), static_cast<size_t>(n));
    }
    va_end(ap);
    va_end(ap2);
}

// True when every byte of [addr, addr+n) is committed, readable and not a guard page. Never faults.
bool readable(uint64_t addr, uint64_t n) {
    if (n == 0) return true;
    uint64_t p = addr;
    const uint64_t end = addr + n;
    if (end < addr) return false;
    const DWORD kReadable = PAGE_READONLY | PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READ |
                            PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY;
    while (p < end) {
        MEMORY_BASIC_INFORMATION mbi{};
        if (!VirtualQuery(reinterpret_cast<LPCVOID>(static_cast<uintptr_t>(p)), &mbi, sizeof mbi)) return false;
        if (mbi.State != MEM_COMMIT) return false;
        if (mbi.Protect & (PAGE_GUARD | PAGE_NOACCESS)) return false;
        if (!(mbi.Protect & kReadable)) return false;
        const uint64_t next = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(mbi.BaseAddress)) + mbi.RegionSize;
        if (next <= p) return false;
        p = next;
    }
    return true;
}

// An isolated fallback when the executable path is unavailable (POSIX module_path_utf8 returns
// empty): never resolve a relative diagnostic path against the process working directory.
std::string isolated_report_path() {
    const char* tmp = std::getenv("TMPDIR");
    std::string dir = (tmp && tmp[0] == '/') ? std::string(tmp) : std::string("/tmp");
    while (dir.size() > 1 && dir.back() == '/') dir.pop_back();
    return dir + "/nxrt_" + std::to_string(static_cast<unsigned long>(GetCurrentProcessId())) + "_crash.txt";
}

// <exe path without extension>_crash.txt, or an isolated path when no absolute executable path is known.
std::string default_report_path() {
    std::string p = host::executable_path_utf8();
    const bool absolute = !p.empty() && (p[0] == '/' || p[0] == '\\' || (p.size() > 1 && p[1] == ':'));
    if (!absolute) return isolated_report_path();
    size_t slash = p.find_last_of("\\/");
    size_t dot = p.find_last_of('.');
    if (dot != std::string::npos && (slash == std::string::npos || dot > slash)) p.erase(dot);
    return p + "_crash.txt";
}

bool write_file(const std::string& path, const std::string& text) {
#ifdef _WIN32
    HANDLE h = CreateFileW(host::path_from_utf8(path).c_str(), GENERIC_WRITE, 0, nullptr, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr);
#else
    HANDLE h = CreateFileA(path.c_str(), GENERIC_WRITE, 0, nullptr, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr);
#endif
    if (h == INVALID_HANDLE_VALUE) return false;
    DWORD done = 0;
    BOOL ok = WriteFile(h, text.data(), static_cast<DWORD>(text.size()), &done, nullptr);
    CloseHandle(h);
    return ok && done == text.size();
}

// Builds the whole report text for an exception raised on thread `tid`.
std::string build_report(const EXCEPTION_RECORD* rec, const CONTEXT* cx, DWORD tid) {
    g_reports.fetch_add(1, std::memory_order_relaxed);
    std::string out;
    const uint64_t rip = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(rec->ExceptionAddress));
    const std::vector<ThreadRecord> threads = diag_threads();

    // The faulting thread: its registered name and Ctx. The current thread uses its thread-local Ctx; another thread
    // (stack-overflow helper) uses the Ctx its registry record holds.
    std::string tname = "unregistered";
    bool named = false;
    ::Ctx* gctx = nullptr;
    for (const auto& t : threads) {
        if (t.host_tid != tid) continue;
        if (!named) {
            tname = t.name.empty() ? std::string("(unnamed)") : t.name;
            named = true;
        }
        if (!gctx && t.ctx) gctx = t.ctx;
    }
    if (tid == GetCurrentThreadId()) gctx = diag_thread_ctx();
    if (gctx && !readable(reinterpret_cast<uint64_t>(gctx), sizeof(::Ctx))) gctx = nullptr;

    // Header.
    const char* code_name = nullptr;
    if (rec->ExceptionCode == kTrapCode) code_name = "GUEST TRAP";
    else if (rec->ExceptionCode == kUntranslatedCode) code_name = "UNTRANSLATED INSTRUCTION";
    else if (rec->ExceptionCode == kGuestBreakCode) code_name = "GUEST BREAK (svcBreak)";
    if (code_name) {
        appendf(out, "HOST EXCEPTION 0x%08lX (%s) at host address 0x%llx on thread %s (tid %lu)\n",
                static_cast<unsigned long>(rec->ExceptionCode), code_name, static_cast<unsigned long long>(rip),
                tname.c_str(), static_cast<unsigned long>(tid));
    } else {
        appendf(out, "HOST EXCEPTION 0x%08lX at host address 0x%llx on thread %s (tid %lu)\n",
                static_cast<unsigned long>(rec->ExceptionCode), static_cast<unsigned long long>(rip), tname.c_str(),
                static_cast<unsigned long>(tid));
    }
    appendf(out, "  in %s\n", symbols_describe(rip).c_str());
    if (rec->ExceptionCode == EXCEPTION_ACCESS_VIOLATION && rec->NumberParameters >= 2) {
        const ULONG_PTR kind = rec->ExceptionInformation[0];
        const char* what = kind == 0 ? "reading" : kind == 1 ? "writing" : kind == 8 ? "executing" : "accessing";
        const uint64_t bad = static_cast<uint64_t>(rec->ExceptionInformation[1]);
        appendf(out, "  %s address 0x%llx", what, static_cast<unsigned long long>(bad));
        MEMORY_BASIC_INFORMATION hq{};
        const bool have_q = VirtualQuery(reinterpret_cast<LPCVOID>(static_cast<uintptr_t>(bad)), &hq, sizeof hq) != 0;
        appendf(out, " (MapPhysicalMemory says %s; host: state 0x%lx protect 0x%lx base %p size 0x%llx)\n",
                ::nxrt::kernel::physical_page_granted(bad) ? "granted" : "never granted",
                have_q ? static_cast<unsigned long>(hq.State) : 0ul,
                have_q ? static_cast<unsigned long>(hq.Protect) : 0ul, have_q ? hq.BaseAddress : nullptr,
                have_q ? static_cast<unsigned long long>(hq.RegionSize) : 0ull);
    }

    // Last guest function: the lifted function whose host code contains the faulting instruction.
    if (const uint64_t g = guest_function_of(rip))
        appendf(out, "last guest function entered: f_%llx\n", static_cast<unsigned long long>(g));
    else
        out += "last guest function entered: (unknown: fault address is not inside lifted code)\n";

    // Guest registers.
    if (!gctx) {
        out += "guest registers: (no guest context on this thread)\n";
    } else {
        out += "guest registers:\n";
        for (int n = 0; n <= 30; ++n) {
            out += (n % 3 == 0) ? (n == 0 ? "  " : "\n  ") : "   ";
            appendf(out, "x%-2d %016llx", n, static_cast<unsigned long long>(reg(gctx, n)));
        }
        out += "\n";
        appendf(out, "  sp %016llx   tpidr %016llx   tpidrro %016llx\n", static_cast<unsigned long long>(sp(gctx)),
                static_cast<unsigned long long>(tpidr_el0(gctx)), static_cast<unsigned long long>(tpidrro_el0(gctx)));

        // [debug] dump_ptrs = <bytes>: hex dump the guest memory every register points at. A guest assertion
        // that indexes a table by a value nothing else in the report explains cannot be read back otherwise.
        int64_t dlen = config_get_int("debug", "dump_ptrs", 0);
        if (dlen > 1024) dlen = 1024;
        // [debug] dump_at = 0x<addr>[>N][,0x<addr>[>N]...]: hex dump those guest addresses as well (the address a
        // register points into, or an entry of the table it indexes). ">N" follows the u64 pointer at the address N times
        // first, so a two-level chain (singleton -> object -> table bytes) can be read in one report.
        const std::string at = config_get_str("debug", "dump_at", "");
        for (size_t p = 0; p < at.size() && dlen >= 16;) {
            size_t q = at.find(',', p);
            if (q == std::string::npos) q = at.size();
            const std::string item = at.substr(p, q - p);
            p = q + 1;
            uint64_t a = std::strtoull(item.c_str(), nullptr, 0);
            const size_t arrow = item.find('>');
            const int hops = arrow == std::string::npos ? 0 : std::atoi(item.c_str() + arrow + 1);
            for (int h = 0; h < hops && a; ++h) {
                if (!readable(a, 8)) { a = 0; break; }
                a = *reinterpret_cast<const uint64_t*>(static_cast<uintptr_t>(a));
            }
            if (!a || !readable(a, static_cast<size_t>(dlen))) continue;
            appendf(out, "mem[at 0x%llx%s] (%lld bytes):\n", static_cast<unsigned long long>(a),
                    hops ? " (followed)" : "", static_cast<long long>(dlen));
            for (int64_t off = 0; off + 16 <= dlen; off += 16) {
                appendf(out, "  %04llx:", static_cast<unsigned long long>(off));
                for (int k = 0; k < 16; ++k)
                    appendf(out, " %02x", *reinterpret_cast<const uint8_t*>(static_cast<uintptr_t>(a + off + k)));
                out += "\n";
            }
        }
        for (int n = 0; n <= 30 && dlen >= 16; ++n) {
            const uint64_t v = reg(gctx, n);
            if (v < 0x10000 || (v & 15) || !readable(v, static_cast<size_t>(dlen))) continue;
            appendf(out, "mem[x%d] at 0x%llx (%lld bytes):\n", n, static_cast<unsigned long long>(v), static_cast<long long>(dlen));
            for (int64_t off = 0; off + 16 <= dlen; off += 16) {
                appendf(out, "  %04llx:", static_cast<unsigned long long>(off));
                for (int k = 0; k < 16; ++k)
                    appendf(out, " %02x", *reinterpret_cast<const uint8_t*>(static_cast<uintptr_t>(v + off + k)));
                out += "\n";
            }
        }
    }

    // Guest frame chain: lr of the Ctx, then the return address of every frame reachable through x29.
    if (!gctx) {
        out += "guest frame chain (x29): (none)\n";
    } else {
        appendf(out, "guest frame chain (x29): lr=0x%llx", static_cast<unsigned long long>(lr(gctx)));
        uint64_t f = fp(gctx);
        for (int i = 0; i < kMaxGuestFrames && f && readable(f, 16); ++i) {
            const uint64_t next = *reinterpret_cast<const uint64_t*>(static_cast<uintptr_t>(f));
            const uint64_t ret = *reinterpret_cast<const uint64_t*>(static_cast<uintptr_t>(f + 8));
            if (ret) appendf(out, " <- 0x%llx", static_cast<unsigned long long>(ret));
            if (next <= f) break;  // frames must go up the stack; anything else is a broken chain
            f = next;
        }
        out += "\n";
    }

    // Host call stack, symbolised.
    uint64_t frames[kMaxHostFrames] = {};
    const size_t nframes = detail::capture_stack(cx, frames, kMaxHostFrames);
    out += "host call stack (innermost first):\n";
    if (!nframes) out += "  (none)\n";
    for (size_t i = 0; i < nframes; ++i) appendf(out, "  %s\n", symbols_describe(frames[i]).c_str());

    // Guest call stack: the lifted functions among the host frames, consecutive repeats dropped.
    out += "guest call stack (innermost first):";
    uint64_t last = 0;
    bool any = false;
    for (size_t i = 0; i < nframes; ++i) {
        const uint64_t g = guest_function_of(frames[i]);
        if (!g || g == last) continue;
        out += " ";
        out += symbols_describe_guest(g);   // "subsdk0!movie::MediaDecoder::Stop+0x12", or f_<VA>
        last = g;
        any = true;
    }
    if (!any) out += " (none)";
    out += "\n";

    // Threads of the registry.
    out += "threads:\n";
    if (threads.empty()) out += "  (none)\n";
    for (const auto& t : threads) {
        char lrbuf[32] = "-";
        if (t.ctx && readable(reinterpret_cast<uint64_t>(t.ctx), sizeof(::Ctx)))
            std::snprintf(lrbuf, sizeof lrbuf, "0x%llx", static_cast<unsigned long long>(lr(t.ctx)));
        appendf(out, "  %s tid=%lu guest_tid=%llu lr=%s\n", t.name.empty() ? "(unnamed)" : t.name.c_str(),
                static_cast<unsigned long>(t.host_tid), static_cast<unsigned long long>(t.guest_tid), lrbuf);
    }

    // Recent files, oldest first.
    const std::vector<std::string> files = diag_recent_files();
    out += "last files opened (oldest first):\n";
    if (files.empty()) out += "  (none)\n";
    for (const auto& f : files) appendf(out, "  %s\n", f.c_str());

    // The last 30 s of frame times: what the game was doing before it went wrong.
    out += frame_times_summary(30.0);
    // Registered non-blocking GPU/replay reports (draw_ring, NVN backend state).
    out += diag_extra_reports();
    return out;
}

// Log block, report file, stderr, then the on_report callback. Terminating is the caller's decision.
void emit(const std::string& text) {
    for (size_t pos = 0; pos < text.size();) {
        size_t eol = text.find('\n', pos);
        if (eol == std::string::npos) eol = text.size();
        NXLOG_E("crash", "%.*s", static_cast<int>(eol - pos), text.data() + pos);
        pos = eol + 1;
    }
    log_flush();
    const std::string path = g_path_given ? g_path : default_report_path();
    if (!path.empty()) write_file(path, text);
    std::fwrite(text.data(), 1, text.size(), stderr);
    std::fflush(stderr);
    if (g_on_report) g_on_report(text.c_str(), g_user);
}

[[noreturn]] void second_exception() {
    std::fputs("nxrt: second exception inside the crash handler, terminating\n", stderr);
    std::fflush(stderr);
    TerminateProcess(GetCurrentProcess(), g_exit_code);
    for (;;) Sleep(1000);
}

LONG WINAPI crash_filter(EXCEPTION_POINTERS* ep) {
    if (ep && ep->ExceptionRecord && ep->ExceptionRecord->ExceptionCode == EXCEPTION_STACK_OVERFLOW &&
        g_overflow_reported.exchange(false))
        return EXCEPTION_CONTINUE_SEARCH;  // the vectored handler already wrote this report
    if (g_in_handler) second_exception();
    g_in_handler = true;
    if (!ep || !ep->ExceptionRecord || !ep->ContextRecord) {
        g_in_handler = false;
        return EXCEPTION_CONTINUE_SEARCH;
    }
    emit(build_report(ep->ExceptionRecord, ep->ContextRecord, GetCurrentThreadId()));
    if (g_terminate) TerminateProcess(GetCurrentProcess(), g_exit_code);
    g_in_handler = false;
    return EXCEPTION_CONTINUE_SEARCH;
}

DWORD WINAPI overflow_thread(LPVOID) {
    emit(build_report(&g_ov_rec, &g_ov_ctx, g_ov_tid));
    if (g_terminate) TerminateProcess(GetCurrentProcess(), g_exit_code);
    return 0;
}

LONG WINAPI crash_vectored(EXCEPTION_POINTERS* ep) {
    if (!ep || !ep->ExceptionRecord || !ep->ContextRecord) return EXCEPTION_CONTINUE_SEARCH;
    if (ep->ExceptionRecord->ExceptionCode != EXCEPTION_STACK_OVERFLOW) return EXCEPTION_CONTINUE_SEARCH;
    if (g_in_handler) second_exception();
    g_in_handler = true;
    g_ov_rec = *ep->ExceptionRecord;
    g_ov_ctx = *ep->ContextRecord;
    g_ov_tid = GetCurrentThreadId();
    HANDLE th = CreateThread(nullptr, 0, overflow_thread, nullptr, 0, nullptr);
    if (th) {
        WaitForSingleObject(th, kOverflowWaitMs);
        CloseHandle(th);
        g_overflow_reported = true;
    }
    g_in_handler = false;
    return EXCEPTION_CONTINUE_SEARCH;
}

}  // namespace

void crash_install(const CrashOptions& opt) {
    std::lock_guard<std::mutex> lk(g_install_mu);
    g_path_given = opt.report_path != nullptr;
    g_path = opt.report_path ? opt.report_path : "";
    g_terminate = opt.terminate;
    g_exit_code = opt.exit_code;
    g_on_report = opt.on_report;
    g_user = opt.user;
    if (g_installed) return;
    g_prev_filter = SetUnhandledExceptionFilter(crash_filter);
    ULONG guarantee = 64 * 1024;  // stack reserved for the handlers if the thread overflows
    SetThreadStackGuarantee(&guarantee);
    g_veh = AddVectoredExceptionHandler(0, crash_vectored);
    g_installed = true;
}

void crash_uninstall() {
    std::lock_guard<std::mutex> lk(g_install_mu);
    if (!g_installed) return;
    SetUnhandledExceptionFilter(g_prev_filter);
    if (g_veh) RemoveVectoredExceptionHandler(g_veh);
    g_veh = nullptr;
    g_installed = false;
}

std::string crash_build_report(void* exception_pointers) {
    auto* ep = static_cast<EXCEPTION_POINTERS*>(exception_pointers);
    if (!ep || !ep->ExceptionRecord || !ep->ContextRecord) return "HOST EXCEPTION: no exception information\n";
    return build_report(ep->ExceptionRecord, ep->ContextRecord, GetCurrentThreadId());
}

std::string crash_report_path() { return g_path_given ? g_path : default_report_path(); }

uint32_t crash_exceptions_reported() { return g_reports.load(std::memory_order_relaxed); }

}  // namespace nxrt
