// SPDX-License-Identifier: GPL-3.0-or-later
// Pattern from smo-recomp runtime/core/hostrt.c crash_filter (RtlVirtualUnwind loop).
#include "stackwalk.h"

namespace nxrt::detail {

namespace {

#ifdef _WIN32
bool stack_readable(DWORD64 addr, size_t bytes) {
    if (addr < 0x10000 || (addr & 7) != 0) return false;
    MEMORY_BASIC_INFORMATION mbi{};
    if (!VirtualQuery(reinterpret_cast<LPCVOID>(static_cast<uintptr_t>(addr)), &mbi, sizeof mbi)) return false;
    if (mbi.State != MEM_COMMIT) return false;
    if (mbi.Protect & (PAGE_GUARD | PAGE_NOACCESS)) return false;
    const DWORD kReadable = PAGE_READONLY | PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READ |
                            PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY;
    if (!(mbi.Protect & kReadable)) return false;
    const DWORD64 region_end = static_cast<DWORD64>(reinterpret_cast<uintptr_t>(mbi.BaseAddress)) + mbi.RegionSize;
    return addr + bytes <= region_end;
}
#else
// Reads the two words of a frame-pointer record without touching the page directly. A host stack lies outside the
// runtime's region table, so VirtualQuery would fall through to /proc/self/maps on every call, allocate and take the
// region-table lock while the sampled thread is suspended. process_vm_readv answers an unreadable address without a
// fault and without an allocation or the region-table lock.
bool read_frame_pair(DWORD64 rbp, uint64_t* pair) {
    if (rbp < 0x10000 || (rbp & 7) != 0) return false;
    return ReadProcessMemory(GetCurrentProcess(), reinterpret_cast<const void*>(static_cast<uintptr_t>(rbp)), pair,
                             2 * sizeof(uint64_t), nullptr) == 2 * sizeof(uint64_t);
}
#endif

}  // namespace

size_t capture_stack(const CONTEXT* ctx, uint64_t* frames, size_t max) {
    if (!ctx || !frames || max == 0) return 0;
    CONTEXT c = *ctx;
    size_t n = 0;
#ifdef _WIN32
    __try {
        while (n < max && c.Rip) {
            frames[n++] = c.Rip;
            DWORD64 image_base = 0;
            RUNTIME_FUNCTION* rf = RtlLookupFunctionEntry(c.Rip, &image_base, nullptr);
            if (!rf) {  // leaf function without unwind info: the return address is at [rsp]
                if (!stack_readable(c.Rsp, sizeof(DWORD64))) break;
                c.Rip = *reinterpret_cast<DWORD64*>(c.Rsp);
                c.Rsp += 8;
                if (n > 1) break;   // only the first frame may be a leaf; anything else means we lost the chain
                continue;
            }
            if (!stack_readable(c.Rsp, 64)) break;
            void* handler_data = nullptr;
            DWORD64 establisher = 0;
            RtlVirtualUnwind(UNW_FLAG_NHANDLER, image_base, c.Rip, rf, &c, &handler_data, &establisher, nullptr);
        }
    } __except (EXCEPTION_EXECUTE_HANDLER) {
        // Under Wine/Proton, unwinding a thread suspended inside a unix-call transition can fault in ntdll!RtlVirtualUnwind.
    }
#else
    // Linux: walk the frame-pointer chain (rbp -> {next_rbp, return_address}). The runtime keeps frame pointers
    // (see the CMake Linux flags). Each record is read through ReadProcessMemory, so a stale frame pointer stops the
    // walk without a fault and capture stays allocation-free while another thread is suspended.
    uint64_t pair[2];
    bool have_pair = false;
    while (n < max && c.Rip) {
        frames[n++] = c.Rip;
        if (!have_pair && !read_frame_pair(c.Rbp, pair)) break;
        have_pair = false;
        const uint64_t next = pair[0], ret = pair[1];
        if (ret <= 0x10000 || next <= c.Rbp) break;   // corrupted or top-of-stack: stop, keep what we have
        if (!read_frame_pair(next, pair)) break;
        have_pair = true;
        c.Rbp = next;
        c.Rip = ret;
    }
#endif
    return n;
}

}  // namespace nxrt::detail
