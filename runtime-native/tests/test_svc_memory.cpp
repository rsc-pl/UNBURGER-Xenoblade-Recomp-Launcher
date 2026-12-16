// SPDX-License-Identifier: GPL-3.0-or-later
// Memory SVC group (src/kernel/svc_memory.cpp), driven through nxrt::svc_dispatch with a local Ctx.
#include "test_framework.h"

#include "nxrt/abi.h"
#include "nxrt/kernel.h"
#include "nxrt/memory.h"
#include "nxrt/svc.h"
#include "nxrt/write_watch.h"

#ifdef _WIN32
#include <windows.h>
#else
#include "nxrt/win_compat.h"
#endif

#include <atomic>
#include <chrono>
#include <cstdint>
#include <cstring>
#include <memory>
#include <thread>
#include <vector>

NXTEST_GROUP(svc_memory)

namespace nxrt {
void svc_memory_reset_for_tests();  // src/kernel/svc_memory.cpp: releases alias windows and the MapMemory list
}
namespace nxrt::mem::ww {
struct Region;
void test_region_lock(Region* r);    // test hook in src/mem/write_watch.cpp
void test_region_unlock(Region* r);
}
void nxrt_test_ww_table_lock();      // test hooks in src/core/win_compat_mem.cpp
void nxrt_test_ww_table_unlock();

namespace {

namespace mem = nxrt::mem;
namespace kernel = nxrt::kernel;

constexpr uint64_t kPg = 0x1000;
constexpr uint64_t kMiB = 0x100000;
constexpr uint32_t kRcCa01 = 0xCA01, kRcCc01 = 0xCC01, kRcD001 = 0xD001, kRcD401 = 0xD401, kRcD801 = 0xD801, kRcE401 = 0xE401;
constexpr uint32_t kTypeFree = 0x00, kTypeHeap = 0x05, kTypeStack = 0x0B, kTypeTransfer = 0x0D, kTypeAlias = 0x0E;

// Output of the SVC: w0 result and x1.
struct Call {
    uint32_t rc;
    uint64_t x1;
};

// Runs one SVC through the dispatcher. x0..x3 are the inputs in ABI order.
Call svc(uint32_t num, uint64_t x0 = 0, uint64_t x1 = 0, uint64_t x2 = 0, uint64_t x3 = 0) {
    ::Ctx c{};
    c.x[0] = x0;
    c.x[1] = x1;
    c.x[2] = x2;
    c.x[3] = x3;
    nxrt::svc_dispatch(&c, num);
    return Call{static_cast<uint32_t>(c.x[0]), c.x[1]};
}

// MemoryInfo as QueryMemory writes it (0x28 bytes).
struct MemInfo {
    uint64_t base;
    uint64_t size;
    uint32_t type;
    uint32_t attr;
    uint32_t perm;
    uint32_t ipc;
    uint32_t dev;
    uint32_t pad;
};
static_assert(sizeof(MemInfo) == 0x28, "MemoryInfo is 0x28 bytes");

MemInfo query(uint64_t addr) {
    MemInfo mi{};
    svc(0x06, reinterpret_cast<uint64_t>(&mi), 0, addr);
    return mi;
}

// The access itself lives in a non-inlined callee: clang-cl's SEH only models faults at call sites (without
// -fasync-exceptions), so a plain store inside the __try block would not reliably reach the handler.
// A write probe stores back the byte it read, so the contents are unchanged.
__declspec(noinline) void access_byte(uint64_t addr, bool write) {
    if (write) {
        volatile uint8_t* p = reinterpret_cast<volatile uint8_t*>(addr);
        const uint8_t old = *p;
        *p = old;
    } else {
        volatile uint8_t v = *reinterpret_cast<volatile uint8_t*>(addr);
        (void)v;
    }
}

// 1 when one byte at addr can be read (write = false) or written (write = true), 0 when it raises an access violation.
__declspec(noinline) int touch(uint64_t addr, bool write) {
    int ok = 1;
#ifdef _WIN32
    __try {
        access_byte(addr, write);
    } __except (EXCEPTION_EXECUTE_HANDLER) {
        ok = 0;
    }
#else
    NX_TRY {
        access_byte(addr, write);
    } NX_SEH_CATCH(ok = 0);
#endif
    return ok;
}

uint32_t* word_at(uint64_t addr) { return reinterpret_cast<uint32_t*>(addr); }

// Each case starts from a fresh memory module, a fresh handle table and fresh SVC state.
void setup() {
    nxrt::svc_memory_reset_for_tests();
    mem::shutdown();
    CHECK(mem::init());
    nxrt::svc_init();
    kernel::handles_reset();
}

void teardown() {
    nxrt::svc_memory_reset_for_tests();
    mem::shutdown();
}

}  // namespace

NXTEST(heap_is_zero_before_first_set) {
    setup();
    CHECK_EQ(nxrt::svc_current_heap_size(), 0ull);
    teardown();
}

NXTEST(set_heap_size_grow_keeps_contents) {
    setup();
    Call r = svc(0x01, 0, 2 * kMiB);
    CHECK_EQ(r.rc, 0u);
    CHECK_EQ(r.x1, mem::kHeapBase);
    CHECK_EQ(nxrt::svc_current_heap_size(), 2 * kMiB);
    *word_at(mem::kHeapBase) = 0x11223344u;
    *word_at(mem::kHeapBase + 2 * kMiB - 4) = 0x55667788u;

    r = svc(0x01, 0, 6 * kMiB);
    CHECK_EQ(r.rc, 0u);
    CHECK_EQ(r.x1, mem::kHeapBase);
    CHECK_EQ(nxrt::svc_current_heap_size(), 6 * kMiB);
    CHECK_EQ(*word_at(mem::kHeapBase), 0x11223344u);
    CHECK_EQ(*word_at(mem::kHeapBase + 2 * kMiB - 4), 0x55667788u);
    *word_at(mem::kHeapBase + 6 * kMiB - 4) = 0x99AABBCCu;
    CHECK_EQ(*word_at(mem::kHeapBase + 6 * kMiB - 4), 0x99AABBCCu);
    teardown();
}

NXTEST(set_heap_size_shrink_makes_tail_inaccessible) {
    setup();
    CHECK_EQ(svc(0x01, 0, 6 * kMiB).rc, 0u);
    *word_at(mem::kHeapBase + 5 * kMiB) = 0xABCDu;
    CHECK_EQ(touch(mem::kHeapBase + 5 * kMiB, false), 1);

    Call r = svc(0x01, 0, 2 * kMiB);
    CHECK_EQ(r.rc, 0u);
    CHECK_EQ(nxrt::svc_current_heap_size(), 2 * kMiB);
    CHECK_EQ(touch(mem::kHeapBase + 5 * kMiB, false), 0);  // the tail is decommitted
    CHECK_EQ(touch(mem::kHeapBase, true), 1);              // the kept part still works

    // Growing again commits the tail afresh.
    CHECK_EQ(svc(0x01, 0, 4 * kMiB).rc, 0u);
    CHECK_EQ(touch(mem::kHeapBase + 3 * kMiB, true), 1);
    teardown();
}

NXTEST(set_heap_size_misaligned_gives_0xCA01) {
    setup();
    CHECK_EQ(svc(0x01, 0, 0x200001).rc, kRcCa01);
    CHECK_EQ(svc(0x01, 0, kMiB).rc, kRcCa01);
    CHECK_EQ(nxrt::svc_current_heap_size(), 0ull);
    CHECK(!mem::heap_exists());
    teardown();
}

NXTEST(set_heap_size_too_large_gives_0xD001) {
    setup();
    // past the heap region: refused on every platform (Switch 1 also refuses anything over 4 GiB; Switch 2 heaps are several GiB)
    CHECK_EQ(svc(0x01, 0, mem::kHeapMax + 0x200000ull).rc, kRcD001);
    CHECK_EQ(nxrt::svc_current_heap_size(), 0ull);
    teardown();
}

NXTEST(query_memory_heap_and_gap) {
    setup();
    CHECK_EQ(svc(0x01, 0, 2 * kMiB).rc, 0u);
    MemInfo mi{};
    Call r = svc(0x06, reinterpret_cast<uint64_t>(&mi), 0, mem::kHeapBase + 4 * kPg);
    CHECK_EQ(r.rc, 0u);
    CHECK_EQ(r.x1, 0ull);
    CHECK_EQ(mi.base, mem::kHeapBase);
    CHECK_EQ(mi.size, 2 * kMiB);
    CHECK_EQ(mi.type, kTypeHeap);
    CHECK_EQ(mi.perm, 3u);
    CHECK_EQ(mi.attr, 0u);
    CHECK_EQ(mi.ipc, 0u);
    CHECK_EQ(mi.dev, 0u);

    // Past the end of the heap is a free gap that starts right after it.
    mi = query(mem::kHeapBase + 3 * kMiB);
    CHECK_EQ(mi.base, mem::kHeapBase + 2 * kMiB);
    CHECK_EQ(mi.type, kTypeFree);
    CHECK_EQ(mi.perm, 0u);
    teardown();
}

NXTEST(set_permission_read_only_then_fault) {
    setup();
    CHECK_EQ(svc(0x01, 0, 2 * kMiB).rc, 0u);
    const uint64_t base = mem::kHeapBase;
    *word_at(base) = 0x1234u;
    CHECK_EQ(touch(base, true), 1);

    CHECK_EQ(svc(0x02, base, kPg, 1).rc, 0u);  // r--
    CHECK_EQ(query(base).perm, 1u);
    CHECK_EQ(touch(base, false), 1);
    CHECK_EQ(touch(base, true), 0);  // a write now faults
    CHECK_EQ(*word_at(base), 0x1234u);

    CHECK_EQ(svc(0x02, base, kPg, 3).rc, 0u);  // rw- again
    CHECK_EQ(touch(base, true), 1);
    teardown();
}

NXTEST(set_permission_errors) {
    setup();
    CHECK_EQ(svc(0x01, 0, 2 * kMiB).rc, 0u);
    const uint64_t base = mem::kHeapBase;
    CHECK_EQ(svc(0x02, base + 1, kPg, 3).rc, kRcCc01);    // misaligned address
    CHECK_EQ(svc(0x02, base, 0, 3).rc, kRcCa01);          // zero size
    CHECK_EQ(svc(0x02, base, 0x800, 3).rc, kRcCa01);      // misaligned size
    CHECK_EQ(svc(0x02, base, kPg, 4).rc, kRcD801);        // execute only
    CHECK_EQ(svc(0x02, base, kPg, 2).rc, kRcD801);        // write only
    CHECK_EQ(svc(0x02, mem::kHeapBase + 4 * kMiB, kPg, 1).rc, kRcD401);  // beyond the committed heap
    CHECK_EQ(svc(0x02, mem::kMainBase, kPg, 3).rc, kRcD401);             // not heap or stack memory
    teardown();
}

NXTEST(set_memory_attribute_mask_checks) {
    setup();
    CHECK_EQ(svc(0x01, 0, 2 * kMiB).rc, 0u);
    const uint64_t base = mem::kHeapBase;
    CHECK_EQ(svc(0x03, base, kPg, 8, 8).rc, 0u);
    CHECK_EQ(svc(0x03, base, kPg, 8, 0).rc, 0u);
    CHECK_EQ(svc(0x03, base, kPg, 1, 0).rc, 0xE801u);      // unsupported bit: InvalidCombination (mesosphere)
    CHECK_EQ(svc(0x03, base, kPg, 8, 1).rc, 0xE801u);      // value outside the mask
    CHECK_EQ(svc(0x03, base, kPg, 16, 0).rc, 0xE801u);     // PermissionLocked can only be set
    CHECK_EQ(svc(0x03, base, kPg, 16, 16).rc, kRcD401);    // ... and only on module .data/.bss, not heap
    CHECK_EQ(svc(0x03, base + 1, kPg, 8, 8).rc, kRcCc01);
    CHECK_EQ(svc(0x03, base, 0, 8, 8).rc, kRcCa01);
    teardown();
}

NXTEST(map_unmap_round_trip) {
    setup();
    CHECK_EQ(svc(0x01, 0, 2 * kMiB).rc, 0u);
    const uint64_t src = mem::kHeapBase;
    const uint64_t dst = mem::kStackBase + 0x10000;
    for (uint32_t i = 0; i < 16; i++) word_at(src)[i] = 0xA0000000u + i;

    Call r = svc(0x04, dst, src, 2 * kPg);
    CHECK_EQ(r.rc, 0u);
    CHECK_EQ(word_at(dst)[0], 0xA0000000u);
    CHECK_EQ(word_at(dst)[15], 0xA000000Fu);
    CHECK_EQ(touch(src, false), 0);  // the source is no-access while mapped
    CHECK_EQ(touch(dst, true), 1);
    word_at(dst)[1] = 0x77777777u;
    CHECK_EQ(query(dst).type, kTypeStack);
    CHECK_EQ(query(dst).perm, 3u);

    r = svc(0x05, dst, src, 2 * kPg);
    CHECK_EQ(r.rc, 0u);
    CHECK_EQ(touch(src, true), 1);
    CHECK_EQ(word_at(src)[0], 0xA0000000u);
    CHECK_EQ(word_at(src)[1], 0x77777777u);  // the write through dst came back
    CHECK_EQ(touch(dst, false), 0);          // the destination is decommitted again
    CHECK_EQ(query(src).type, kTypeHeap);
    CHECK_EQ(query(dst).type, kTypeFree);
    teardown();
}

// A module's static buffer (state CodeData) mapped as a stack and unmapped again is CodeData afterwards, not heap, and can be mapped again
// (UnmapMemory used to write heap state over any source).
NXTEST(unmap_restores_code_data_source) {
    setup();
    CHECK_EQ(svc(0x01, 0, 2 * kMiB).rc, 0u);
    const uint64_t src = mem::kHeapBase + kMiB;
    const uint64_t dst = mem::kStackBase + 0x40000;
    mem::vm_set(src, 2 * kPg, mem::kMemCodeData, 3);
    CHECK_EQ(query(src).type, uint32_t(mem::kMemCodeData));
    CHECK_EQ(svc(0x04, dst, src, 2 * kPg).rc, 0u);
    CHECK_EQ(svc(0x05, dst, src, 2 * kPg).rc, 0u);
    CHECK_EQ(query(src).type, uint32_t(mem::kMemCodeData));
    CHECK_EQ(query(src).perm, 3u);
    CHECK_EQ(touch(src, true), 1);
    CHECK_EQ(svc(0x04, dst, src, 2 * kPg).rc, 0u);   // the same buffer again (a thread made a second time)
    CHECK_EQ(svc(0x05, dst, src, 2 * kPg).rc, 0u);
    CHECK_EQ(query(src).type, uint32_t(mem::kMemCodeData));
    teardown();
}

NXTEST(map_memory_errors) {
    setup();
    CHECK_EQ(svc(0x01, 0, 2 * kMiB).rc, 0u);
    const uint64_t src = mem::kHeapBase;
    const uint64_t dst = mem::kStackBase;
    CHECK_EQ(svc(0x04, mem::kHeapBase + kMiB, src, kPg).rc, kRcD401);            // destination not in the stack region
    CHECK_EQ(svc(0x04, dst, mem::kStackBase, kPg).rc, kRcD401);                  // source not in the heap
    CHECK_EQ(svc(0x04, dst, mem::kHeapBase + 4 * kMiB, kPg).rc, kRcD401);        // source beyond the heap
    CHECK_EQ(svc(0x04, mem::kStackBase + mem::kStackSize, src, kPg).rc, kRcD401);  // destination past the stack region
    CHECK_EQ(svc(0x04, dst + 1, src, kPg).rc, kRcCc01);
    CHECK_EQ(svc(0x04, dst, src, 0).rc, kRcCa01);
    CHECK_EQ(svc(0x04, dst, src, 0x800).rc, kRcCa01);
    CHECK_EQ(query(dst).type, kTypeFree);       // nothing was mapped by the failed calls
    CHECK_EQ(touch(src, true), 1);
    teardown();
}

NXTEST(map_partial_unmap_and_unknown_pair) {
    setup();
    CHECK_EQ(svc(0x01, 0, 2 * kMiB).rc, 0u);
    const uint64_t src = mem::kHeapBase;
    const uint64_t dst = mem::kStackBase + 0x20000;
    CHECK_EQ(svc(0x04, dst, src, 2 * kPg).rc, 0u);

    // No mapping of this pair: an unknown pair, and a middle piece that is neither a prefix nor a suffix.
    CHECK_EQ(svc(0x05, mem::kStackBase + 0x80000, mem::kHeapBase + 0x10000, kPg).rc, kRcD401);
    CHECK_EQ(svc(0x05, dst + kPg, src, kPg).rc, kRcD401);

    // The last page first (suffix), then the first page (prefix). The record shrinks each time.
    CHECK_EQ(svc(0x05, dst + kPg, src + kPg, kPg).rc, 0u);
    CHECK_EQ(touch(src + kPg, true), 1);
    CHECK_EQ(touch(src, false), 0);  // the first page is still mapped
    CHECK_EQ(svc(0x05, dst, src, kPg).rc, 0u);
    CHECK_EQ(touch(src, true), 1);
    CHECK_EQ(svc(0x05, dst, src, kPg).rc, kRcD401);  // already unmapped
    teardown();
}

NXTEST(shared_memory_create_map_unmap_keeps_content) {
    setup();
    Call r = svc(0x50, 0, 0x2000, 3, 3);  // x1 size, w2 owner perm, w3 remote perm
    CHECK_EQ(r.rc, 0u);
    const uint32_t h = static_cast<uint32_t>(r.x1);
    CHECK(h != 0);
    auto s = kernel::handle_as<kernel::KSharedMemory>(h);
    REQUIRE(s != nullptr);
    CHECK_EQ(s->size, 0x2000ull);
    uint32_t* host = reinterpret_cast<uint32_t*>(s->host);
    host[0] = 0xCAFE0001u;
    host[1024] = 0x1111u;  // offset 0x1000

    const uint64_t addr = mem::kAliasBase + 0x10000;
    r = svc(0x13, h, addr, 0x2000, 3);
    CHECK_EQ(r.rc, 0u);
    CHECK_EQ(word_at(addr)[0], 0xCAFE0001u);  // the guest sees what the service wrote
    CHECK_EQ(word_at(addr)[1024], 0x1111u);
    word_at(addr)[1025] = 0x2222u;            // the guest writes
    CHECK_EQ(query(addr).type, 0x06u);

    r = svc(0x14, h, addr, 0x2000);
    CHECK_EQ(r.rc, 0u);
    CHECK_EQ(touch(addr, false), 0);          // the view is gone again
    CHECK_EQ(s->host, reinterpret_cast<uint64_t>(host));
    CHECK_EQ(host[1025], 0x2222u);            // the guest's write is in the object
    CHECK_EQ(host[0], 0xCAFE0001u);
    teardown();
}

NXTEST(create_shared_memory_zero_size) {
    setup();
    CHECK_EQ(svc(0x50, 0, 0, 3, 3).rc, kRcCa01);
    teardown();
}

NXTEST(transfer_memory_create_map_unmap) {
    setup();
    CHECK_EQ(svc(0x01, 0, 2 * kMiB).rc, 0u);
    const uint64_t owner = mem::kHeapBase + 0x1000;
    word_at(owner)[0] = 0xD00D0001u;

    Call r = svc(0x15, 0, owner, 0x1000, 3);  // x1 addr, x2 size, w3 perm
    CHECK_EQ(r.rc, 0u);
    const uint32_t h = static_cast<uint32_t>(r.x1);
    CHECK(h != 0);

    const uint64_t addr = mem::kAliasBase + 0x20000;
    r = svc(0x51, h, addr, 0x1000, 3);
    CHECK_EQ(r.rc, 0u);
    CHECK_EQ(word_at(addr)[0], 0xD00D0001u);
    CHECK_EQ(touch(addr, true), 1);
    CHECK_EQ(query(addr).type, kTypeTransfer);

    word_at(addr)[1] = 0xFEEDu;
    r = svc(0x52, h, addr, 0x1000);
    CHECK_EQ(r.rc, 0u);
    CHECK_EQ(word_at(owner)[1], 0xFEEDu);  // copied back to the owner
    CHECK_EQ(word_at(owner)[0], 0xD00D0001u);
    CHECK_EQ(touch(addr, false), 0);
    teardown();
}

NXTEST(invalid_handles_and_unmapped_views) {
    setup();
    const uint64_t addr = mem::kAliasBase + 0x10000;
    CHECK_EQ(svc(0x13, 0xDEAD, addr, 0x1000, 3).rc, kRcE401);
    CHECK_EQ(svc(0x14, 0xDEAD, addr, 0x1000).rc, kRcE401);
    CHECK_EQ(svc(0x51, 0xDEAD, addr, 0x1000, 3).rc, kRcE401);

    // A transfer-memory handle is not a shared-memory handle.
    Call r = svc(0x15, 0, mem::kHeapBase, 0x1000, 3);
    CHECK_EQ(r.rc, 0u);
    const uint32_t th = static_cast<uint32_t>(r.x1);
    CHECK_EQ(svc(0x13, th, addr, 0x1000, 3).rc, kRcE401);
    CHECK_EQ(svc(0x52, th, addr, 0x1000).rc, kRcD401);  // never mapped
    teardown();
}

NXTEST(map_physical_memory_commit_write_unmap) {
    setup();
    const uint64_t addr = mem::kAliasBase + 0x40000;
    CHECK_EQ(svc(0x2C, addr, 0x2000).rc, 0u);
    *word_at(addr) = 0x5A5Au;
    *word_at(addr + kPg) = 0xA5A5u;
    CHECK_EQ(*word_at(addr), 0x5A5Au);
    CHECK_EQ(*word_at(addr + kPg), 0xA5A5u);
    MemInfo mi = query(addr);
    CHECK_EQ(mi.type, kTypeAlias);
    CHECK_EQ(mi.size, 0x2000ull);

    CHECK_EQ(svc(0x2C, addr, 0x2000).rc, 0u);       // a fully mapped range maps again as a no-op (mesosphere; nn::os VAMM relies on it)
    CHECK_EQ(*word_at(addr), 0x5A5Au);             // and keeps its contents
    CHECK_EQ(svc(0x2D, addr, 0x2000).rc, 0u);
    CHECK_EQ(touch(addr, false), 0);

    CHECK_EQ(svc(0x2C, addr, 0x2000).rc, 0u);  // the range can be mapped again after the unmap
    CHECK_EQ(svc(0x2D, addr, 0x2000).rc, 0u);
    teardown();
}

// An unmap of 4 MiB or more releases the host reservations on a background thread (a whole pool's ~10k VirtualFree calls stalled the
// game's thread for ~70 ms); a map of the same range right after must still succeed: it waits for the pending releases.
NXTEST(map_physical_memory_large_unmap_maps_again) {
    setup();
    const uint64_t addr = mem::kAliasBase + 0x400000;
    const uint64_t size = 8 * kMiB;
    CHECK_EQ(svc(0x2C, addr, size).rc, 0u);
    *word_at(addr + size - kPg) = 0x1234u;
    CHECK_EQ(svc(0x2D, addr, size).rc, 0u);
    CHECK_EQ(query(addr).type, kTypeFree);          // free for the guest at once, whatever the host still holds
    CHECK_EQ(svc(0x2C, addr, size).rc, 0u);         // mapped again: the deferred releases are done first
    CHECK_EQ(*word_at(addr + size - kPg), 0u);      // fresh pages read as zero
    CHECK_EQ(svc(0x2D, addr, size).rc, 0u);
    teardown();
}

NXTEST(map_physical_memory_errors) {
    setup();
    const uint64_t addr = mem::kAliasBase + 0x40000;
    CHECK_EQ(svc(0x2C, addr + 1, kPg).rc, kRcCc01);
    CHECK_EQ(svc(0x2C, addr, 0).rc, kRcCa01);
    CHECK_EQ(svc(0x2C, addr, 0x800).rc, kRcCa01);
    CHECK_EQ(svc(0x2C, mem::kHeapBase, kPg).rc, kRcD401);  // outside the alias region
    CHECK_EQ(svc(0x2D, addr, kPg).rc, 0u);                 // never mapped: unmap releases only mapped pages, here none
    teardown();
}

// A large-span extension arms the union of an already armed prefix and a newly committed tail. The
// write-watch region must accept that second call: the pool code re-arms the whole tracked range.
NXTEST(vamm_write_watch_extends_an_armed_range) {
    setup();
    const uint64_t addr = mem::alias_base() + 0x2000000;
    const uint64_t span = 102404 * 1024;
    const uint64_t extended = 102904 * 1024;
    CHECK_EQ(svc(0x2C, addr, extended).rc, 0u);
    nxrt::mem::ww::Region* r = nxrt::mem::ww::region_create(addr, extended);
    REQUIRE(r != nullptr);
    CHECK(nxrt::mem::ww::arm(r, 0, span / kPg));
    CHECK(nxrt::mem::ww::arm(r, 0, extended / kPg));
    *word_at(addr + span) = 0xA5A5A5A5u;
    std::vector<uint64_t> written;
    nxrt::mem::ww::take_written(r, written);
    CHECK(!written.empty());
    nxrt::mem::ww::region_destroy(r);
    teardown();
}

// The same extension when the tail is not committed (the pool maps its pages lazily): arm must
// refuse the union rather than claim pages the CPU cannot write. This is the boundary the large-span
// fill has to handle without retrying the whole range every submission.
NXTEST(vamm_write_watch_refuses_an_uncommitted_extension) {
    setup();
    const uint64_t addr = mem::alias_base() + 0x3000000;
    const uint64_t span = 102404 * 1024;
    const uint64_t extended = 102904 * 1024;
    CHECK_EQ(svc(0x2C, addr, span).rc, 0u);
    nxrt::mem::ww::Region* r = nxrt::mem::ww::region_create(addr, extended);
    REQUIRE(r != nullptr);
    CHECK(nxrt::mem::ww::arm(r, 0, span / kPg));
    CHECK(!nxrt::mem::ww::arm(r, 0, extended / kPg));
    nxrt::mem::ww::region_destroy(r);
    teardown();
}

// A moved large bind can end 500 KiB past the tracked range while that tail is not committed yet.
// arm_stable keeps the tail unwatched (the CPU cannot write it), the prefix stays tracked, and a later
// MapPhysicalMemory of the tail bumps the mapping epoch: the next fill must re-evaluate it.
NXTEST(vamm_write_watch_accepts_an_uncommitted_tail_as_stable) {
    setup();
    const uint64_t addr = mem::alias_base() + 0x3000000;
    const uint64_t span = 102404 * 1024;
    const uint64_t extended = 102904 * 1024;
    CHECK_EQ(svc(0x2C, addr, span).rc, 0u);
    nxrt::mem::ww::Region* r = nxrt::mem::ww::region_create(addr, extended);
    REQUIRE(r != nullptr);
    std::vector<uint64_t> stable_pages, unreadable;
    uint64_t refused = 0;
    CHECK(nxrt::mem::ww::arm_stable(r, 0, span / kPg, &stable_pages, &unreadable, &refused));
    CHECK(stable_pages.empty());
    CHECK(nxrt::mem::ww::arm_stable(r, 0, extended / kPg, &stable_pages, &unreadable, &refused));
    CHECK(!stable_pages.empty());
    CHECK(!unreadable.empty());
    CHECK_EQ(refused, UINT64_MAX);
    *word_at(addr + kPg) = 0x5A5A5A5Au;   // the committed prefix is still tracked
    std::vector<uint64_t> written;
    nxrt::mem::ww::take_written(r, written);
    CHECK(!written.empty());
    const uint64_t epoch = nxrt::mem::ww::map_epoch();
    CHECK_EQ(svc(0x2C, addr + span, extended - span).rc, 0u);   // the tail is committed now
    CHECK(nxrt::mem::ww::map_epoch() != epoch);
    CHECK(nxrt::mem::ww::arm_stable(r, 0, extended / kPg, &stable_pages, &unreadable, &refused));
    CHECK(stable_pages.empty());
    CHECK(unreadable.empty());
    nxrt::mem::ww::region_destroy(r);
    teardown();
}

// The large-span code indexes the tracker from the pool base. A guest-absolute page index puts the run
// outside the region; arm_stable refuses it without a page to report, which is the UINT64_MAX line the
// old moved-union path produced.
NXTEST(vamm_write_watch_rejects_a_guest_absolute_page_index) {
    setup();
    const uint64_t addr = mem::alias_base() + 0x3000000;
    const uint64_t span = 102404 * 1024;
    CHECK_EQ(svc(0x2C, addr, span).rc, 0u);
    nxrt::mem::ww::Region* r = nxrt::mem::ww::region_create(addr, span);
    REQUIRE(r != nullptr);
    std::vector<uint64_t> stable_pages, unreadable;
    uint64_t refused = 0;
    CHECK(!nxrt::mem::ww::arm_stable(r, addr / kPg, span / kPg, &stable_pages, &unreadable, &refused));
    CHECK(stable_pages.empty());
    CHECK(unreadable.empty());
    CHECK_EQ(refused, UINT64_MAX);
    nxrt::mem::ww::region_destroy(r);
    teardown();
}

// A first-use arm asks for the process-wide region table, and every mapping call of the guest takes the same table (once per
// 64 KiB granule). The arm must not become a frame-long queue behind that churn: it gives up after [memory] ww_arm_wait_ms,
// leaves the run as it found it and counts the skip, and the owner then reads the pool for that bind. Arming must work again
// once the table is quiet.
// A refused first-use arm changes no tracking bits: a page the CPU cannot write (no access) leaves the
// whole run unarmed and invalid, so a later bind cannot trust an armed page without its copy.
NXTEST(vamm_arm_refusal_leaves_no_valid_bits) {
    setup();
    const uint64_t addr = mem::alias_base() + 0x6000000;
    const uint64_t span = 2 * kPg;
    CHECK_EQ(svc(0x2C, addr, span).rc, 0u);
    CHECK(mem::protect(addr + kPg, kPg, mem::Prot::None));   // no access on the second page
    nxrt::mem::ww::Region* r = nxrt::mem::ww::region_create(addr, span);
    REQUIRE(r != nullptr);
    CHECK(!nxrt::mem::ww::arm(r, 0, span / kPg));
    CHECK(!nxrt::mem::ww::all_armed(r, 0, span / kPg));
    CHECK(!nxrt::mem::ww::page_valid(r, 0));
    CHECK(!nxrt::mem::ww::page_valid(r, 1));
    nxrt::mem::ww::region_destroy(r);
    teardown();
}

// arm_stable arms pages one by one after the whole-range arm fails. A later refusal must roll back the
// pages it had just armed, otherwise a later small bind sees page_valid and skips the copy (stale bytes).
NXTEST(vamm_arm_stable_rolls_back_newly_armed_pages_on_refusal) {
    setup();
    const uint64_t addr = mem::alias_base() + 0x6100000;
    const uint64_t span = 3 * kPg;
    CHECK_EQ(svc(0x2C, addr, span).rc, 0u);
    CHECK(mem::protect(addr + kPg, kPg, mem::Prot::None));   // page 1 cannot be tracked while it is no-access
    nxrt::mem::ww::Region* r = nxrt::mem::ww::region_create(addr, span);
    REQUIRE(r != nullptr);
    std::vector<uint64_t> stable_pages, unreadable;
    uint64_t refused = 0;
    CHECK(!nxrt::mem::ww::arm_stable(r, 0, span / kPg, &stable_pages, &unreadable, &refused));
    CHECK_EQ(refused, 1ull);
    CHECK(stable_pages.empty());
    CHECK(unreadable.empty());
    CHECK(!nxrt::mem::ww::page_valid(r, 0));
    CHECK(!nxrt::mem::ww::page_valid(r, 1));
    CHECK(!nxrt::mem::ww::page_valid(r, 2));
    CHECK(mem::protect(addr + kPg, kPg, mem::Prot::RW));
    CHECK(nxrt::mem::ww::arm_stable(r, 0, span / kPg, &stable_pages, &unreadable, &refused));
    CHECK(nxrt::mem::ww::all_valid(r, 0, span / kPg));
    nxrt::mem::ww::region_destroy(r);
    teardown();
}

NXTEST(vamm_arm_is_bounded_while_the_region_table_churns) {
    setup();
    const uint64_t addr = mem::alias_base() + 0x5000000;
    const uint64_t span = 64 * kPg;
    CHECK_EQ(svc(0x2C, addr, span).rc, 0u);
    nxrt::mem::ww::Region* r = nxrt::mem::ww::region_create(addr, span);
    REQUIRE(r != nullptr);
    std::atomic<bool> stop{false};
    std::thread t([&] {   // one region-table acquisition per reservation and per release, as a pool map does it
        while (!stop.load()) {
            void* p = VirtualAlloc(nullptr, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
            if (p) VirtualFree(p, 0, MEM_RELEASE);
        }
    });
    const auto t0 = std::chrono::steady_clock::now();
    uint64_t armed = 0;
    for (int i = 0; i < 200; ++i) {
        const bool was_armed = nxrt::mem::ww::all_armed(r, 0, span / kPg);
        if (nxrt::mem::ww::arm(r, 0, span / kPg)) {
            ++armed;
        } else {   // gave up: nothing of the run is armed that was not armed before
            CHECK_EQ(nxrt::mem::ww::all_armed(r, 0, span / kPg), was_armed);
        }
    }
    const double ms = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count();
    stop.store(true);
    t.join();
    CHECK(armed > 0);
    CHECK(ms < 2000.0);   // 200 arms of 64 pages; an unbounded queue was 23-44 ms for a single page on this host
    CHECK(nxrt::mem::ww::arm(r, 0, span / kPg));
    *word_at(addr + kPg) = 0xA5A5A5A5u;
    std::vector<uint64_t> written;
    nxrt::mem::ww::take_written(r, written);
    CHECK(!written.empty());
    nxrt::mem::ww::region_destroy(r);
    teardown();
}

// The bounded arm gives up on the region lock and the process-wide region table after
// [memory] ww_arm_wait_ms (default 2), counts one busy skip, and leaves no bit or armed range set.
NXTEST(vamm_arm_region_lock_timeout_leaves_nothing_armed) {
    setup();
    const uint64_t addr = mem::alias_base() + 0x7000000;
    const uint64_t span = 2 * kPg;
    CHECK_EQ(svc(0x2C, addr, span).rc, 0u);
    nxrt::mem::ww::Region* r = nxrt::mem::ww::region_create(addr, span);
    REQUIRE(r != nullptr);
    nxrt::mem::ww::test_region_lock(r);
    const uint64_t busy0 = nxrt::mem::ww::arm_busy_skips();
    const auto t0 = std::chrono::steady_clock::now();
    const bool ok = nxrt::mem::ww::arm(r, 0, span / kPg);
    const double ms = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count();
    nxrt::mem::ww::test_region_unlock(r);
    CHECK(!ok);
    CHECK(ms >= 1.0 && ms < 500.0);
    CHECK_EQ(nxrt::mem::ww::arm_busy_skips(), busy0 + 1);
    CHECK(!nxrt::mem::ww::all_armed(r, 0, span / kPg));
    CHECK(!nxrt::mem::ww::all_valid(r, 0, span / kPg));
    CHECK(!nxrt::mem::ww::page_valid(r, 0));
    CHECK(nxrt::mem::ww::arm(r, 0, span / kPg));   // works again once the lock is free
    CHECK(nxrt::mem::ww::all_valid(r, 0, span / kPg));
    nxrt::mem::ww::region_destroy(r);
    teardown();
}

// An asynchronous submission cannot fall back to the live pool when the bounded arm gives up on a busy
// lock: arm_blocking waits for the lock without the [memory] ww_arm_wait_ms bound, does not count a
// busy skip, and arms the whole run once the lock is free. A page that cannot be protected still fails
// without waiting for an unrelated timeout.
NXTEST(vamm_arm_blocking_waits_for_the_region_lock_and_arms) {
    setup();
    const uint64_t addr = mem::alias_base() + 0x7300000;
    const uint64_t span = 2 * kPg;
    CHECK_EQ(svc(0x2C, addr, span).rc, 0u);
    nxrt::mem::ww::Region* r = nxrt::mem::ww::region_create(addr, span);
    REQUIRE(r != nullptr);
    nxrt::mem::ww::test_region_lock(r);
    const uint64_t busy0 = nxrt::mem::ww::arm_busy_skips();
    bool ok = false;
    const auto t0 = std::chrono::steady_clock::now();
    std::thread waiter([&] { ok = nxrt::mem::ww::arm_blocking(r, 0, span / kPg); });
    std::this_thread::sleep_for(std::chrono::milliseconds(20));
    nxrt::mem::ww::test_region_unlock(r);
    waiter.join();
    const double ms = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count();
    CHECK(ok);
    CHECK(ms >= 10.0);
    CHECK_EQ(nxrt::mem::ww::arm_busy_skips(), busy0);
    CHECK(nxrt::mem::ww::all_armed(r, 0, span / kPg));
    CHECK(nxrt::mem::ww::all_valid(r, 0, span / kPg));
    CHECK(mem::protect(addr + kPg, kPg, mem::Prot::None));
    nxrt::mem::ww::invalidate(r, 0, span / kPg);
    CHECK(!nxrt::mem::ww::arm_blocking(r, 0, span / kPg));
    CHECK(!nxrt::mem::ww::all_armed(r, 0, span / kPg));
    CHECK(!nxrt::mem::ww::page_valid(r, 0));
    nxrt::mem::ww::region_destroy(r);
    teardown();
}

// arm_blocking has no wait bound: a waiter blocked on the process-wide region table arms once the
// table is released, counts no busy skip and makes the pages valid; a page that cannot be protected
// still fails without waiting for an unrelated timeout.
NXTEST(vamm_arm_blocking_waits_for_the_table_lock_and_arms) {
    setup();
    const uint64_t addr = mem::alias_base() + 0x7400000;
    const uint64_t span = 2 * kPg;
    CHECK_EQ(svc(0x2C, addr, span).rc, 0u);
    nxrt::mem::ww::Region* r = nxrt::mem::ww::region_create(addr, span);
    REQUIRE(r != nullptr);
    nxrt_test_ww_table_lock();
    const uint64_t busy0 = nxrt::mem::ww::arm_busy_skips();
    std::atomic<bool> done{false};
    bool ok = false;
    const auto t0 = std::chrono::steady_clock::now();
    std::thread waiter([&] { ok = nxrt::mem::ww::arm_blocking(r, 0, span / kPg); done = true; });
    std::this_thread::sleep_for(std::chrono::milliseconds(20));
    CHECK(!done.load());
    nxrt_test_ww_table_unlock();
    waiter.join();
    const double ms = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count();
    CHECK(ok);
    CHECK(ms >= 10.0);
    CHECK_EQ(nxrt::mem::ww::arm_busy_skips(), busy0);
    CHECK(nxrt::mem::ww::all_armed(r, 0, span / kPg));
    CHECK(nxrt::mem::ww::all_valid(r, 0, span / kPg));
    *word_at(addr + kPg) = 0x5A5A5A5Au;
    std::vector<uint64_t> written;
    nxrt::mem::ww::take_written(r, written);
    CHECK(!written.empty());
    CHECK(mem::protect(addr + kPg, kPg, mem::Prot::None));
    nxrt::mem::ww::invalidate(r, 0, span / kPg);
    CHECK(!nxrt::mem::ww::arm_blocking(r, 0, span / kPg));
    CHECK(!nxrt::mem::ww::page_valid(r, 0));
    nxrt::mem::ww::region_destroy(r);
    teardown();
}

// The asynchronous first-use path (bounded arm cancelled on a busy lock, then arm_blocking) makes
// progress under continuing contention: the bounded attempt leaves nothing armed, the blocking
// retry waits through the holder and arms the whole run once it is free.
NXTEST(vamm_arm_blocking_progresses_after_a_bounded_cancel) {
    setup();
    const uint64_t addr = mem::alias_base() + 0x7500000;
    const uint64_t span = 4 * kPg;
    CHECK_EQ(svc(0x2C, addr, span).rc, 0u);
    nxrt::mem::ww::Region* r = nxrt::mem::ww::region_create(addr, span);
    REQUIRE(r != nullptr);
    nxrt::mem::ww::test_region_lock(r);
    const uint64_t busy0 = nxrt::mem::ww::arm_busy_skips();
    CHECK(!nxrt::mem::ww::arm(r, 0, span / kPg));
    CHECK_EQ(nxrt::mem::ww::arm_busy_skips(), busy0 + 1);
    CHECK(!nxrt::mem::ww::all_armed(r, 0, span / kPg));
    std::atomic<bool> done{false};
    bool ok = false;
    std::thread waiter([&] {
        ok = nxrt::mem::ww::arm_blocking(r, 0, span / kPg);
        done = true;
    });
    std::this_thread::sleep_for(std::chrono::milliseconds(20));
    CHECK(!done.load());
    nxrt::mem::ww::test_region_unlock(r);
    waiter.join();
    CHECK(ok);
    CHECK_EQ(nxrt::mem::ww::arm_busy_skips(), busy0 + 1);   // arm_blocking does not count a busy skip
    CHECK(nxrt::mem::ww::all_valid(r, 0, span / kPg));
    // Progress under repeated short contention on the region lock.
    std::atomic<bool> stop{false};
    std::atomic<int> rounds{0};
    std::thread churn([&] {
        while (!stop.load()) {
            nxrt::mem::ww::test_region_lock(r);
            std::this_thread::sleep_for(std::chrono::microseconds(100));
            nxrt::mem::ww::test_region_unlock(r);
            ++rounds;
        }
    });
    for (int i = 0; i < 500 && rounds.load() == 0; ++i) std::this_thread::sleep_for(std::chrono::milliseconds(1));
    CHECK(rounds.load() > 0);
    nxrt::mem::ww::invalidate(r, 0, span / kPg);
    CHECK(nxrt::mem::ww::arm_blocking(r, 0, span / kPg));
    stop = true;
    churn.join();
    CHECK(rounds.load() > 0);
    CHECK(nxrt::mem::ww::all_armed(r, 0, span / kPg));
    CHECK(nxrt::mem::ww::all_valid(r, 0, span / kPg));
    nxrt::mem::ww::region_destroy(r);
    teardown();
}

NXTEST(vamm_arm_table_lock_timeout_leaves_nothing_armed) {
    setup();
    const uint64_t addr = mem::alias_base() + 0x7100000;
    const uint64_t span = 2 * kPg;
    CHECK_EQ(svc(0x2C, addr, span).rc, 0u);
    nxrt::mem::ww::Region* r = nxrt::mem::ww::region_create(addr, span);
    REQUIRE(r != nullptr);
    nxrt_test_ww_table_lock();
    const uint64_t busy0 = nxrt::mem::ww::arm_busy_skips();
    const auto t0 = std::chrono::steady_clock::now();
    const bool ok = nxrt::mem::ww::arm(r, 0, span / kPg);
    const double ms = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count();
    nxrt_test_ww_table_unlock();
    CHECK(!ok);
    CHECK(ms >= 1.0 && ms < 500.0);
    CHECK_EQ(nxrt::mem::ww::arm_busy_skips(), busy0 + 1);
    CHECK(!nxrt::mem::ww::all_armed(r, 0, span / kPg));
    CHECK(!nxrt::mem::ww::all_valid(r, 0, span / kPg));
    CHECK(!nxrt::mem::ww::page_valid(r, 0));
    CHECK(nxrt::mem::ww::arm(r, 0, span / kPg));
    nxrt::mem::ww::region_destroy(r);
    teardown();
}

// arm_stable after a busy whole-range refusal must not pay one timeout per page: it stops at the
// first page, rolls back anything newly armed, and reports that page.
NXTEST(vamm_arm_stable_busy_refusal_does_not_probe_every_page) {
    setup();
    const uint64_t addr = mem::alias_base() + 0x7200000;
    const uint64_t span = 64 * kPg;
    CHECK_EQ(svc(0x2C, addr, span).rc, 0u);
    nxrt::mem::ww::Region* r = nxrt::mem::ww::region_create(addr, span);
    REQUIRE(r != nullptr);
    nxrt::mem::ww::test_region_lock(r);
    const uint64_t busy0 = nxrt::mem::ww::arm_busy_skips();
    std::vector<uint64_t> stable_pages, unreadable;
    uint64_t refused = 0;
    const auto t0 = std::chrono::steady_clock::now();
    const bool ok = nxrt::mem::ww::arm_stable(r, 0, span / kPg, &stable_pages, &unreadable, &refused);
    const double ms = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count();
    nxrt::mem::ww::test_region_unlock(r);
    CHECK(!ok);
    CHECK(ms < 100.0);                       // a bounded number of 2 ms timeouts, not 64 of them
    CHECK_EQ(refused, 0ull);
    CHECK(stable_pages.empty());
    CHECK(unreadable.empty());
    const uint64_t busy_after = nxrt::mem::ww::arm_busy_skips();
    CHECK(busy_after > busy0 && busy_after <= busy0 + 2);
    CHECK(!nxrt::mem::ww::all_armed(r, 0, span / kPg));
    CHECK(!nxrt::mem::ww::all_valid(r, 0, span / kPg));
    CHECK(nxrt::mem::ww::arm_stable(r, 0, span / kPg, &stable_pages, &unreadable, &refused));
    CHECK_EQ(refused, UINT64_MAX);
    CHECK(nxrt::mem::ww::all_valid(r, 0, span / kPg));
    nxrt::mem::ww::region_destroy(r);
    teardown();
}

NXTEST(flush_calls_return_zero) {
    setup();
    CHECK_EQ(svc(0x2A).rc, 0u);
    CHECK_EQ(svc(0x2B, mem::kHeapBase, kPg).rc, 0u);
    teardown();
}

NXTEST(svc_call_count_counts_memory_calls) {
    setup();
    const uint64_t before = nxrt::svc_call_count(0x01);
    CHECK_EQ(svc(0x01, 0, 2 * kMiB).rc, 0u);
    CHECK_EQ(svc(0x01, 0, 4 * kMiB).rc, 0u);
    CHECK_EQ(nxrt::svc_call_count(0x01) - before, 2ull);
    teardown();
}
