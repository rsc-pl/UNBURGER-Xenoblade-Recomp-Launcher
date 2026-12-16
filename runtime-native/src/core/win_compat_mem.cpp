// SPDX-License-Identifier: GPL-3.0-or-later
// win_compat memory layer: VirtualAlloc/VirtualFree/VirtualProtect/VirtualQuery on top of mmap, backed by an
// in-process region table. /proc/self/maps walks are far too slow for the heap's VirtualQuery-heavy paths
// (mem/heap.cpp probes per allocation), so every reserved/committed span we create is tracked here.
//
// Model: reservations map the full span PROT_NONE + MAP_NORESERVE (Windows commits lazily too); MEM_COMMIT flips
// pages to the requested protect with mprotect. Rows in the table are sorted, disjoint and merged where identical,
// which lets VirtualQuery answer from memory instead of the kernel.
#if !defined(_WIN32)
#include "nxrt/win_compat.h"

#include "win_compat_internal.h"
#include "nxrt/memory.h"   // kAliasBase/kAliasSize, kSysResBase/kKernelBase: the windows this table owns outright

#include <algorithm>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <map>
#include <memory>
#include <mutex>
#include <chrono>
#include <thread>
#include <string>
#include <vector>

#include <fcntl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>
#include <sys/ioctl.h>
#include <linux/fs.h>
#include <linux/userfaultfd.h>

#ifndef MAP_FIXED_NOREPLACE
#define MAP_FIXED_NOREPLACE 0x100000
#endif

using namespace wc;   // set_errno_win and friends from win_compat_internal.h

namespace {

constexpr size_t kPageSize = 4096;          // Windows page size: guest code assumes 4 KiB even if the host differs
constexpr size_t kGranularity = 65536;      // system allocation granularity

inline size_t align_up(size_t v, size_t a) { return (v + a - 1) & ~(a - 1); }
inline size_t align_down(size_t v, size_t a) { return v & ~(a - 1); }
inline bool is_aligned(size_t v, size_t a) { return (v & (a - 1)) == 0; }

DWORD prot_to_mmap(DWORD win_prot) {
    switch (win_prot & 0xFFu) {
    case PAGE_NOACCESS:   return PROT_NONE;
    case PAGE_READONLY:   return PROT_READ;
    case PAGE_READWRITE:
    case PAGE_WRITECOPY:  return PROT_READ | PROT_WRITE;
    case PAGE_EXECUTE:    return PROT_EXEC;
    case PAGE_EXECUTE_READ: return PROT_READ | PROT_EXEC;
    case PAGE_EXECUTE_READWRITE:
    case PAGE_EXECUTE_WRITECOPY: return PROT_READ | PROT_WRITE | PROT_EXEC;
    default:              return PROT_READ | PROT_WRITE;
    }
}

// A section handle (CreateFileMapping). Declared here because Region rows point back at their section: on Windows a
// commit through ANY view commits the section's pages and every other view shows them, so the shim has to know which
// section a MEM_MAPPED row belongs to. See map_view and propagate_section_commit_locked.
struct SectionObj {
    int fd = -1;            // the backing store: a memfd for pagefile-backed sections
    bool owns_fd = false;   // close() it on CloseHandle
    size_t size = 0;
    DWORD protect = PAGE_READWRITE;
    bool reserve = false;   // SEC_RESERVE: views start uncommitted (the guest commits them through a view)
    std::vector<uint64_t> commit;   // SEC_RESERVE only: one bit per kPageSize, set once any view commits the page
    int views = 0;          // live MapViewOfFile views: the object outlives CloseHandle while views remain
    bool closed = false;    // CloseHandle already ran; delete once the last view goes
};

// SEC_RESERVE commit bitmap of a section (page index is off / kPageSize).
bool sec_committed(const SectionObj& s, uint64_t off) {
    const uint64_t page = off / kPageSize;
    const size_t w = static_cast<size_t>(page >> 6);
    return w < s.commit.size() && ((s.commit[w] >> (page & 63)) & 1ull);
}
void sec_commit_set(SectionObj& s, uint64_t off) {
    const uint64_t page = off / kPageSize;
    const size_t w = static_cast<size_t>(page >> 6);
    if (w < s.commit.size()) s.commit[w] |= uint64_t{1} << (page & 63);
}

// Defined below with the views: make every view of a section show the committed range accessible.
struct RegionTable;
void propagate_section_commit_locked(RegionTable& t, SectionObj* s, uint64_t off_lo, uint64_t off_hi);

// One tracked span: sorted, disjoint rows. A row covers one allocation's contiguous run with uniform state/protect.
struct Region {
    uintptr_t base;              // page-aligned
    size_t size;                 // page-aligned
    uintptr_t alloc_base;        // the VirtualAlloc reservation this row belongs to
    DWORD state;                 // MEM_RESERVE, or MEM_RESERVE|MEM_COMMIT (commit always sits inside a reservation)
    DWORD protect;               // last PAGE_* applied to committed pages
    DWORD type = MEM_PRIVATE;    // MEM_PRIVATE / MEM_MAPPED (VirtualQuery Type)
    bool ww = false;             // write-watch armed: committed pages are mapped PROT_READ and a write faults (ww_on_fault)
    SectionObj* sec = nullptr;   // MEM_MAPPED rows of a section: the section they view...
    uint64_t sec_off = 0;        // ...and the section offset of the row's first byte
};

struct RegionTable {
    std::mutex m;
    std::vector<Region> rows;   // sorted by base

    size_t lower_bound(uintptr_t addr) const {
        size_t lo = 0, hi = rows.size();
        while (lo < hi) {
            size_t mid = (lo + hi) / 2;
            if (rows[mid].base < addr) lo = mid + 1; else hi = mid;
        }
        return lo;
    }
};

RegionTable& table() {
    static RegionTable t;
    return t;
}

Region* find_row_locked(RegionTable& t, uintptr_t addr) {
    size_t i = t.lower_bound(addr);
    if (i > 0 && t.rows[i - 1].base + t.rows[i - 1].size > addr) return &t.rows[i - 1];
    if (i < t.rows.size() && t.rows[i].base == addr) return &t.rows[i];
    return nullptr;
}

// Is [want, want + size) covered by consecutive rows of one reservation? The write tracker's arm and release split a
// reservation into per-page rows (mem/write_watch.cpp), so a range usually spans several; Windows accepts those, but
// refuses a range that touches unreserved pages or crosses into another allocation.
bool span_locked(const RegionTable& t, uintptr_t want, size_t size, uintptr_t alloc_base) {
    uintptr_t end = want + size, cur = want;
    size_t i = t.lower_bound(want);
    if (i > 0 && t.rows[i - 1].base + t.rows[i - 1].size > want) --i;   // the row containing want may start before it
    for (; i < t.rows.size() && cur < end; ++i) {
        const Region& r = t.rows[i];
        if (r.alloc_base != alloc_base || r.base > cur) break;
        if (r.base + r.size > cur) cur = r.base + r.size;
    }
    return cur >= end;
}

bool overlaps_any_locked(const RegionTable& t, uintptr_t addr, size_t size) {
    uintptr_t end = addr + size;
    size_t i = t.lower_bound(addr);
    if (i > 0 && t.rows[i - 1].base + t.rows[i - 1].size > addr) return true;
    return i < t.rows.size() && t.rows[i].base < end;
}

// Insert a row keeping sort order (no merge).
void insert_row_locked(RegionTable& t, const Region& r) {
    size_t i = t.lower_bound(r.base);
    t.rows.insert(t.rows.begin() + (long)i, r);
}

// Split rows so that [addr, addr+size) starts and ends on row boundaries. Caller holds the lock.
void split_rows_locked(RegionTable& t, uintptr_t addr, size_t size) {
    uintptr_t end = addr + size;
    size_t start = t.lower_bound(addr);
    // The row containing addr may start before it: lower_bound points just past it, so step back one row.
    if (start > 0 && t.rows[start - 1].base + t.rows[start - 1].size > addr) --start;
    for (size_t i = start; i < t.rows.size();) {
        Region& r = t.rows[i];
        uintptr_t rend = r.base + r.size;
        if (r.base >= end) break;
        if (rend <= addr) { ++i; continue; }
        bool left = r.base < addr;
        bool right = rend > end;
        if (left && right) {
            Region mid { addr, end - addr, r.alloc_base, r.state, r.protect, r.type, r.ww, r.sec, r.sec_off + (addr - r.base) };
            Region tail { end, rend - end, r.alloc_base, r.state, r.protect, r.type, r.ww, r.sec, r.sec_off + (end - r.base) };
            r.size = addr - r.base;
            t.rows.insert(t.rows.begin() + (long)i + 1, { mid, tail });
            break;
        }
        if (left) {
            Region tail { addr, rend - addr, r.alloc_base, r.state, r.protect, r.type, r.ww, r.sec, r.sec_off + (addr - r.base) };
            r.size = addr - r.base;
            t.rows.insert(t.rows.begin() + (long)i + 1, tail);
            continue;   // the inserted row may also extend past end
        }
        if (right) {
            Region tail { end, rend - end, r.alloc_base, r.state, r.protect, r.type, r.ww, r.sec, r.sec_off + (end - r.base) };
            r.size = end - r.base;
            t.rows.insert(t.rows.begin() + (long)i + 1, tail);
            break;
        }
        ++i;   // row fully inside [addr,end)
    }
}

void merge_at_locked(RegionTable& t, size_t i) {
    if (i + 1 >= t.rows.size()) return;
    Region& a = t.rows[i];
    Region& b = t.rows[i + 1];
    if (a.base + a.size == b.base && a.state == b.state && a.protect == b.protect && a.alloc_base == b.alloc_base &&
        a.type == b.type && a.ww == b.ww &&
        (!a.sec || (a.sec == b.sec && a.sec_off + a.size == b.sec_off))) {   // section rows only merge when contiguous in the section too
        a.size += b.size;
        t.rows.erase(t.rows.begin() + (long)i + 1);
    }
}

// ---- write-watch records (MEM_WRITE_WATCH reservations; svc_memory.cpp + mem/write_watch.cpp) --------------------------
// One record per write-watch reservation. dirty: one bit per 4 KiB page, set when the CPU wrote the page while it was
// armed (PROT_READ). The dirty bit doubles as the per-page "released" flag: a write fault on a page whose bit is
// already set is not ours. GetWriteWatch / ResetWriteWatch consume and re-arm.
struct WWRecord {
    uintptr_t base = 0;
    size_t size = 0;
    std::vector<uint64_t> dirty;   // (size / kPageSize) bits
    bool uffd = false;             // tracked by the kernel (UffdTracker): rows are never armed PROT_READ

    bool get(size_t page) const { return (dirty[page >> 6] >> (page & 63)) & 1u; }
    void set(size_t page, bool on) {
        uint64_t bit = 1ull << (page & 63);
        if (on) dirty[page >> 6] |= bit; else dirty[page >> 6] &= ~bit;
    }
};

std::map<uintptr_t, WWRecord>& ww_map() {
    static std::map<uintptr_t, WWRecord> m;
    return m;
}

// Set/clear the dirty bits of the pages covered by [lo, hi). Caller holds the region-table lock.
void ww_dirty_range(WWRecord& rec, uintptr_t lo, uintptr_t hi, bool on) {
    if (hi <= rec.base || lo >= rec.base + rec.size) return;
    size_t p0 = (std::max(lo, rec.base) - rec.base) / kPageSize;
    size_t p1 = (std::min(hi, rec.base + rec.size) - rec.base) / kPageSize;
    for (size_t p = p0; p < p1; ++p) rec.set(p, on);
}

// The record of the reservation holding addr, if any. Caller holds the region-table lock.
WWRecord* ww_record_for(uintptr_t addr) {
    auto it = ww_map().upper_bound(addr);
    if (it == ww_map().begin()) return nullptr;
    --it;
    if (addr >= it->second.base && addr < it->second.base + it->second.size) return &it->second;
    return nullptr;
}

// ---- kernel-side write tracking (Linux 6.7+: userfaultfd async write-protect + PAGEMAP_SCAN) ------------------------------
// What Wine uses for GetWriteWatch. Write-watch reservations are registered for asynchronous write-protection: the CPU writes
// at full speed, the kernel only notes which pages were written, and PAGEMAP_SCAN reads (and re-protects) them. Nothing faults
// to user space, so the VAMM pools' steady writes no longer cost a SIGSEGV + mprotect each (which stalled the game in ~15 s).
// Falls back to the PROT_READ + fault scheme when the kernel lacks it. NXRT_WW_UFFD=0 forces the fallback.
struct UffdTracker {
    int uffd = -1, pagemap = -1;
    bool on = false;
    UffdTracker() {
        const char* e = std::getenv("NXRT_WW_UFFD");
        if (e && *e == '0') return;
        uffd = static_cast<int>(syscall(SYS_userfaultfd, O_CLOEXEC | O_NONBLOCK | UFFD_USER_MODE_ONLY));
        if (uffd < 0) return;
        uffdio_api api {};
        api.api = UFFD_API;
        api.features = UFFD_FEATURE_WP_ASYNC | UFFD_FEATURE_WP_UNPOPULATED | UFFD_FEATURE_WP_HUGETLBFS_SHMEM;
        if (ioctl(uffd, UFFDIO_API, &api) != 0) {
            close(uffd);
            uffd = static_cast<int>(syscall(SYS_userfaultfd, O_CLOEXEC | O_NONBLOCK | UFFD_USER_MODE_ONLY));
            if (uffd < 0) return;
            api = {};
            api.api = UFFD_API;
            api.features = UFFD_FEATURE_WP_ASYNC | UFFD_FEATURE_WP_UNPOPULATED;
            if (ioctl(uffd, UFFDIO_API, &api) != 0) { close(uffd); uffd = -1; return; }
        }
        pagemap = open("/proc/self/pagemap", O_RDONLY | O_CLOEXEC);
        on = pagemap >= 0;
        std::fprintf(stderr, "win_compat: write watch through %s\n", on ? "userfaultfd async write-protect + PAGEMAP_SCAN" : "page protection");
    }
    bool add(uintptr_t base, size_t size) const {
        if (!on) return false;
        uffdio_register reg {};
        reg.range.start = base;
        reg.range.len = size;
        reg.mode = UFFDIO_REGISTER_MODE_WP;
        return ioctl(uffd, UFFDIO_REGISTER, &reg) == 0;
    }
    // Written pages of [lo, hi): calls f(page_lo, page_hi) per run. reset: write-protect them again (the next write is recorded anew).
    template <class F> bool scan(uintptr_t lo, uintptr_t hi, bool reset, F&& f) const {
        if (!on || lo >= hi) return false;
        page_region regs[256];
        uintptr_t at = lo;
        while (at < hi) {
            pm_scan_arg a {};
            a.size = sizeof(a);
            a.flags = reset ? (PM_SCAN_WP_MATCHING | PM_SCAN_CHECK_WPASYNC) : PM_SCAN_CHECK_WPASYNC;
            a.start = at;
            a.end = hi;
            a.vec = reinterpret_cast<uintptr_t>(regs);
            a.vec_len = 256;
            a.category_mask = PAGE_IS_WRITTEN;
            a.return_mask = PAGE_IS_WRITTEN;
            const long n = ioctl(pagemap, PAGEMAP_SCAN, &a);
            if (n < 0) return false;
            for (long i = 0; i < n; ++i) f(static_cast<uintptr_t>(regs[i].start), static_cast<uintptr_t>(regs[i].end));
            if (a.walk_end <= at || a.walk_end >= hi) break;
            at = a.walk_end;
        }
        return true;
    }
};
const UffdTracker& uffd_ww() {
    static const UffdTracker t;
    return t;
}

void merge_around_locked(RegionTable& t, uintptr_t addr) {
    size_t i = t.lower_bound(addr);
    if (i > 0) {
        merge_at_locked(t, i - 1);
        if (i < t.rows.size() && t.rows[i].base == addr) merge_at_locked(t, i - 1);
    }
}

}  // namespace

// Test hooks (declared by the tests): hold the region table mutex so the bounded arm timeout is
// driven deterministically instead of through background mapping churn.
void nxrt_test_ww_table_lock() { table().m.lock(); }
void nxrt_test_ww_table_unlock() { table().m.unlock(); }

// ============================================================================
// VirtualAlloc / VirtualFree
// ============================================================================
void* VirtualAlloc(void* addr, SIZE_T size, DWORD alloc_type, DWORD protect) {
    RegionTable& t = table();
    if (size == 0) { set_errno_win(ERROR_INVALID_PARAMETER); return nullptr; }
    if (addr && !is_aligned((uintptr_t)addr, kPageSize)) { set_errno_win(ERROR_INVALID_ADDRESS); return nullptr; }
    size = align_up(size, kPageSize);
    uintptr_t want = addr ? (uintptr_t)addr : 0;

    if (alloc_type == MEM_RESET) {
        std::lock_guard<std::mutex> lk(t.m);
        if (Region* r = find_row_locked(t, want); r && (r->state & MEM_COMMIT)) {
            madvise((void*)want, size, MADV_DONTNEED);
            // Contents are gone, so nothing the CPU wrote survives: the watch bits go with them.
            if (WWRecord* rec = ww_record_for(r->alloc_base)) ww_dirty_range(*rec, want, want + size, false);
        }
        return addr;
    }
    if (!(alloc_type & (MEM_COMMIT | MEM_RESERVE))) { set_errno_win(ERROR_INVALID_PARAMETER); return nullptr; }

    const bool guard = (protect & PAGE_GUARD) != 0;
    const bool watch = (alloc_type & MEM_WRITE_WATCH) != 0;
    int mmap_prot = guard ? PROT_NONE : prot_to_mmap(protect);

    std::lock_guard<std::mutex> lk(t.m);
    uintptr_t base;
    if (alloc_type & MEM_RESERVE) {
        if (want && overlaps_any_locked(t, want, size)) { set_errno_win(ERROR_INVALID_ADDRESS); return nullptr; }
        int flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE;
        void* p = want ? mmap((void*)want, size, PROT_NONE, flags | MAP_FIXED_NOREPLACE, -1, 0)
                       : mmap(nullptr, size, PROT_NONE, flags, -1, 0);
        if (p == MAP_FAILED) { set_errno_win(ERROR_NOT_ENOUGH_MEMORY); return nullptr; }
        base = (uintptr_t)p;
        insert_row_locked(t, Region { base, size, base, MEM_RESERVE, protect | (watch ? PAGE_WRITE_WATCH : 0),
                                      MEM_PRIVATE, watch });
        if (watch) {
            WWRecord rec;
            rec.base = base;
            rec.size = size;
            rec.dirty.assign(size / kPageSize / 64 + 1, 0);
            rec.uffd = uffd_ww().add(base, size);
            ww_map()[base] = std::move(rec);
        }
        if (!(alloc_type & MEM_COMMIT)) return (void*)base;
    } else {
        if (!want) { set_errno_win(ERROR_INVALID_ADDRESS); return nullptr; }
        Region* r = find_row_locked(t, want);
        if (!r || r->base + r->size < want + size) { set_errno_win(ERROR_INVALID_ADDRESS); return nullptr; }
        base = want;
    }
    want = base;   // MEM_RESERVE | MEM_COMMIT with a NULL hint: the reservation picked the address, commit it there

    // A write-watch record spans the whole reservation, so create it before the rows are carved up: svc_memory.cpp
    // reserves 64 KiB granules with MEM_WRITE_WATCH and commits them separately.
    if (watch) {
        if (Region* first = find_row_locked(t, want)) {
            const uintptr_t ab = first->alloc_base;
            if (!ww_map().count(ab)) {
                size_t rend = first->base + first->size;
                for (size_t k = t.lower_bound(ab); k < t.rows.size() && t.rows[k].alloc_base == ab; ++k)
                    rend = std::max(rend, t.rows[k].base + t.rows[k].size);
                WWRecord rec;
                rec.base = ab;
                rec.size = rend - ab;
                rec.dirty.assign(rec.size / kPageSize / 64 + 1, 0);
                rec.uffd = uffd_ww().add(ab, rec.size);
                ww_map()[ab] = std::move(rec);
            }
        }
    }

    // Commit: carve [want, want+size) out of the reservation rows and mprotect it live. Write-watch rows go in
    // armed (PROT_READ): the first write to each page faults, ww_on_fault releases it and records the dirty bit.
    split_rows_locked(t, want, size);
    std::vector<std::pair<SectionObj*, std::pair<uint64_t, uint64_t>>> sec_commits;   // section + [sec_off range)
    for (size_t i = t.lower_bound(want); i < t.rows.size();) {
        Region& r = t.rows[i];
        if (r.base >= want + size) break;
        if (r.base + r.size <= want) { ++i; continue; }
        if (watch) r.ww = true;   // MEM_WRITE_WATCH commit onto an existing reservation arms the row too
        const WWRecord* wr = r.ww ? ww_record_for(r.alloc_base) : nullptr;
        const int row_prot = (r.ww && !(wr && wr->uffd)) ? PROT_READ : mmap_prot;
        if (mprotect((void*)r.base, r.size, row_prot) != 0) {
            set_errno_win(ERROR_NOT_ENOUGH_MEMORY);
            return nullptr;
        }
        r.state |= MEM_COMMIT;
        r.protect = protect | (r.ww ? PAGE_WRITE_WATCH : 0);
        if (r.sec && !r.ww) sec_commits.emplace_back(r.sec, std::make_pair(r.sec_off, r.sec_off + r.size));
        merge_at_locked(t, i);
        ++i;
    }
    // Windows commits the SECTION, not the view: record the commit in its bitmap and open the same pages in every
    // other live view (the heap's alias views are exactly this case).
    for (auto& [sec, range] : sec_commits) {
        for (uint64_t o = range.first; o < range.second; o += kPageSize) sec_commit_set(*sec, o);
        propagate_section_commit_locked(t, sec, range.first, range.second);
    }
    return (void*)base;
}

BOOL VirtualFree(void* addr, SIZE_T size, DWORD free_type) {
    RegionTable& t = table();
    if (free_type != MEM_DECOMMIT && free_type != MEM_RELEASE) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    if (free_type == MEM_DECOMMIT) {
        if (!addr || size == 0 || !is_aligned((uintptr_t)addr, kPageSize)) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
        size = align_up(size, kPageSize);
        uintptr_t want = (uintptr_t)addr, end = want + size;
        std::lock_guard<std::mutex> lk(t.m);
        Region* r = find_row_locked(t, want);
        if (!r || !span_locked(t, want, size, r->alloc_base)) { set_errno_win(ERROR_INVALID_ADDRESS); return FALSE; }
        split_rows_locked(t, want, size);
        for (size_t i = t.lower_bound(want); i < t.rows.size();) {
            Region& rr = t.rows[i];
            if (rr.base >= end) break;
            if (rr.base + rr.size <= want) { ++i; continue; }
            // Windows keeps the mapping but drops contents and access: zero-fill + PROT_NONE is the equivalent.
            // The zero-fill is done in place, on the same physical pages: pages the GPU imported (VK_EXT_external_memory_host,
            // pinned by the driver) must stay the pages the CPU sees after the next commit. MADV_DONTNEED handed the CPU fresh
            // pages while the GPU kept the old ones - stale/missing textures, and device loss once the driver dropped them
            // NXRT_DECOMMIT_DONTNEED=1 brings the old behaviour back for comparison.
            if (rr.state & MEM_COMMIT) {
                static const bool dontneed = [] { const char* e = std::getenv("NXRT_DECOMMIT_DONTNEED"); return e && *e == '1'; }();
                if (dontneed) {
                    madvise((void*)rr.base, rr.size, MADV_DONTNEED);
                } else if (mprotect((void*)rr.base, rr.size, PROT_READ | PROT_WRITE) == 0) {
                    std::memset((void*)rr.base, 0, rr.size);
                } else {
                    madvise((void*)rr.base, rr.size, MADV_DONTNEED);
                }
                mprotect((void*)rr.base, rr.size, PROT_NONE);
                // No contents, no writes to report; the row stays armed for the next commit.
                if (rr.ww) {
                    if (WWRecord* rec = ww_record_for(rr.alloc_base)) ww_dirty_range(*rec, rr.base, rr.base + rr.size, false);
                }
            }
            rr.state &= ~MEM_COMMIT;
            merge_at_locked(t, i);
            ++i;
        }
        merge_around_locked(t, want);
        return TRUE;
    }
    if (free_type == MEM_RELEASE) {
        if (!addr || size != 0) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
        uintptr_t want = (uintptr_t)addr;
        std::lock_guard<std::mutex> lk(t.m);
        Region* r = find_row_locked(t, want);
        if (!r || r->alloc_base != want) { set_errno_win(ERROR_INVALID_ADDRESS); return FALSE; }
        // The reservation spans every consecutive row sharing alloc_base.
        uintptr_t end = r->base;
        size_t i = t.lower_bound(want);
        while (i < t.rows.size() && t.rows[i].alloc_base == want) { end = t.rows[i].base + t.rows[i].size; ++i; }
        if (munmap((void*)want, end - want) != 0) { set_errno_win(ERROR_INVALID_ADDRESS); return FALSE; }
        t.rows.erase(t.rows.begin() + (long)t.lower_bound(want), t.rows.begin() + (long)i);
        ww_map().erase(want);   // the watch record belongs to the reservation
        return TRUE;
    }
    set_errno_win(ERROR_INVALID_PARAMETER);
    return FALSE;
}

BOOL VirtualProtect(void* addr, SIZE_T size, DWORD new_prot, DWORD* old_prot) {
    RegionTable& t = table();
    if (!addr || size == 0) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    uintptr_t want = (uintptr_t)addr;
    size = align_up(want + size, kPageSize) - align_down(want, kPageSize);
    want = align_down(want, kPageSize);
    const bool guard = (new_prot & PAGE_GUARD) != 0;
    int mmap_prot = guard ? PROT_NONE : prot_to_mmap(new_prot);
    std::lock_guard<std::mutex> lk(t.m);
    Region* r = find_row_locked(t, want);
    if (!r || !span_locked(t, want, size, r->alloc_base)) { set_errno_win(ERROR_INVALID_ADDRESS); return FALSE; }
    if (old_prot) *old_prot = r->protect;
    split_rows_locked(t, want, size);
    for (size_t i = t.lower_bound(want); i < t.rows.size();) {
        Region& rr = t.rows[i];
        if (rr.base >= want + size) break;
        if (rr.base + rr.size <= want) { ++i; continue; }
        if (rr.state & MEM_COMMIT) {
            if (mprotect((void*)rr.base, rr.size, mmap_prot) != 0) { set_errno_win(ERROR_INVALID_ADDRESS); return FALSE; }
        }
        // A protection change is the caller taking the pages over: write-watch no longer arms them, and Windows
        // stops reporting pages it did not fault on. Deviation: the requested protection is applied exactly, so
        // an arm through VirtualProtect (mem/write_watch.cpp) is not re-armed by us.
        if (rr.ww) {
            rr.ww = false;
            if (WWRecord* rec = ww_record_for(rr.alloc_base)) ww_dirty_range(*rec, rr.base, rr.base + rr.size, false);
        }
        rr.protect = new_prot;
        merge_at_locked(t, i);
        ++i;
    }
    merge_around_locked(t, want);
    return TRUE;
}

// Table miss: the kernel may still map the address - the executable, libc and the host stack were never
// VirtualAlloc'ed and live outside the table, and Windows' VirtualQuery describes those too (guest SVC argument
// validators answer "mapped" for test buffers that sit on the host stack). Only reached on the miss path, so the
// heap's VirtualQuery-heavy probing stays on the table.
bool query_self_maps(uintptr_t want, MEMORY_BASIC_INFORMATION* mbi) {
    int fd = ::open("/proc/self/maps", O_RDONLY | O_CLOEXEC);
    if (fd < 0) return false;
    char buf[4096];
    std::string all;
    ssize_t n;
    while ((n = ::read(fd, buf, sizeof buf)) > 0) all.append(buf, static_cast<size_t>(n));
    ::close(fd);
    for (size_t pos = 0; pos < all.size();) {
        size_t eol = all.find('\n', pos);
        if (eol == std::string::npos) eol = all.size();
        char lo_s[32], hi_s[32], perms[8];
        if (sscanf(all.c_str() + pos, "%31[0-9a-f]-%31[0-9a-f] %7s", lo_s, hi_s, perms) == 3) {
            const uintptr_t lo = strtoull(lo_s, nullptr, 16), hi = strtoull(hi_s, nullptr, 16);
            if (lo <= want && want < hi) {
                mbi->BaseAddress = reinterpret_cast<void*>(lo);
                mbi->AllocationBase = reinterpret_cast<void*>(lo);
                mbi->AllocationProtect = 0x04;
                mbi->RegionSize = hi - lo;
                mbi->State = MEM_COMMIT;
                const bool r = perms[0] == 'r', w = perms[1] == 'w', x = perms[2] == 'x';
                mbi->Protect = !r && !w && !x ? PAGE_NOACCESS
                           : x && w ? PAGE_EXECUTE_READWRITE
                           : x      ? PAGE_EXECUTE_READ
                           : w      ? PAGE_READWRITE
                                    : PAGE_READONLY;
                mbi->Type = MEM_PRIVATE;
                return true;
            }
        }
        pos = eol + 1;
    }
    return false;
}

// VirtualQuery walks the region table; MEM_FREE gaps report the next free block rounded to the Windows 64 KiB
// granularity, which is what heap.cpp's hole-finding expects.
SIZE_T VirtualQuery(LPCVOID addr, MEMORY_BASIC_INFORMATION* mbi, SIZE_T len) {
    if (!addr || !mbi || len < sizeof(MEMORY_BASIC_INFORMATION)) { set_errno_win(ERROR_INVALID_PARAMETER); return 0; }
    uintptr_t want = (uintptr_t)addr;
    if (want > 0x7FFFFFFFFFFFull) { set_errno_win(ERROR_INVALID_ADDRESS); return 0; }
    RegionTable& t = table();
    std::lock_guard<std::mutex> lk(t.m);
    memset(mbi, 0, sizeof *mbi);
    Region* r = find_row_locked(t, want);
    if (r) {
        mbi->BaseAddress = (void*)r->base;
        mbi->AllocationBase = (void*)r->alloc_base;
        mbi->AllocationProtect = 0x04;   // reservations start RW in our model
        mbi->RegionSize = r->size;
        // Windows reports exactly one of MEM_COMMIT / MEM_RESERVE (a committed row reads as MEM_COMMIT even though it
        // sits inside a reservation); the table keeps MEM_RESERVE|MEM_COMMIT internally, so map it down here.
        mbi->State = (r->state & MEM_COMMIT) ? MEM_COMMIT : (r->state & MEM_RESERVE);
        mbi->Protect = r->protect;   // carries PAGE_WRITE_WATCH while the row is armed
        mbi->Type = r->type;
        return sizeof *mbi;
    }
    // Guest VA windows the runtime owns exclusively: every host mapping inside them goes through this table, so a miss
    // there really is free memory and /proc/self/maps cannot know anything the table does not. This is the hot path -
    // VAMM probes ~196k alias granules while it maps its address region, and asking the kernel each time cost 12k
    // /proc reads in 20 s of boot.
    const bool owned_window = (want >= nxrt::mem::kAliasBase && want - nxrt::mem::kAliasBase < nxrt::mem::kAliasSize) ||
                              (want >= nxrt::mem::kSysResBase && want - nxrt::mem::kSysResBase < nxrt::mem::kSysResSize);
    // free gap: from want up to the next row (or the address-space top), rounded to granularity. Outside those windows,
    // check whether the kernel maps this address outside the table (exe, libc, host stack) - Windows reports those too.
    if (!owned_window && query_self_maps(want, mbi)) return sizeof *mbi;
    uintptr_t gap_start = align_down(want, kPageSize);
    size_t i = t.lower_bound(gap_start);
    uintptr_t gap_end = i < t.rows.size() ? t.rows[i].base : 0x7FFFFFFFFFFFull;
    if (gap_end <= gap_start) { set_errno_win(ERROR_INVALID_ADDRESS); return 0; }
    uintptr_t probe = align_up(gap_start, kGranularity);
    if (probe > gap_start && probe < gap_end) gap_start = probe;
    mbi->BaseAddress = (void*)gap_start;
    mbi->AllocationBase = nullptr;
    mbi->AllocationProtect = 0;
    mbi->RegionSize = align_down(gap_end - gap_start, kGranularity) ? align_down(gap_end - gap_start, kGranularity) : gap_end - gap_start;
    mbi->State = MEM_FREE;   // 0
    mbi->Protect = 0;
    mbi->Type = 0;
    return sizeof *mbi;
}

// ============================================================================
// write watch API (mem/write_watch.cpp)
// ============================================================================
namespace {

// Mark dirty bits across [a, b) for every overlapping WWRecord (handles coalesced multi-granule PAGEMAP_SCAN spans).
void ww_mark_records_locked(uintptr_t a, uintptr_t b, bool dirty) {
    if (a >= b) return;
    auto it = ww_map().upper_bound(a);
    if (it != ww_map().begin()) --it;
    for (; it != ww_map().end() && it->second.base < b; ++it) {
        WWRecord& rec = it->second;
        if (b <= rec.base || a >= rec.base + rec.size) continue;
        ww_dirty_range(rec, std::max(a, rec.base), std::min(b, rec.base + rec.size), dirty);
    }
}

// Re-arm the committed write-watch rows of [lo, hi): back to PROT_READ with their recorded protection and the
// dirty bits of the range cleared, so the next write to each page faults again and is recorded. Caller holds the lock.
void ww_rearm_locked(RegionTable& t, uintptr_t lo, uintptr_t hi) {
    size_t i = t.lower_bound(lo);
    if (i > 0 && t.rows[i - 1].base + t.rows[i - 1].size > lo) --i;
    uintptr_t uffd_lo = 0, uffd_hi = 0;
    auto flush_uffd = [&]() {
        if (uffd_lo < uffd_hi) {
            uffd_ww().scan(uffd_lo, uffd_hi, true, [](uintptr_t, uintptr_t) {});
            uffd_lo = uffd_hi = 0;
        }
    };
    for (; i < t.rows.size(); ++i) {
        Region& r = t.rows[i];
        if (r.base >= hi) break;
        if (r.base + r.size <= lo) continue;
        if (r.ww && (r.state & MEM_COMMIT)) {
            const uintptr_t rl = std::max(lo, r.base);
            const uintptr_t rh = std::min(hi, r.base + r.size);
            if (rl < rh) {
                WWRecord* wr = ww_record_for(r.alloc_base);
                if (wr && wr->uffd) {
                    if (uffd_lo < uffd_hi && rl == uffd_hi) {
                        uffd_hi = rh;
                    } else {
                        flush_uffd();
                        uffd_lo = rl;
                        uffd_hi = rh;
                    }
                } else {
                    flush_uffd();
                    const int real = prot_to_mmap(r.protect);
                    const int armed = real & ~PROT_WRITE;
                    mprotect((void*)rl, rh - rl, armed);
                }
                if (WWRecord* rec = wr) {
                    ww_dirty_range(*rec, rl, rh, false);
                }
            }
        } else {
            flush_uffd();
        }
    }
    flush_uffd();
}

// Kernel-tracked records: fold the pages the kernel saw written in [lo, hi) into the dirty bits (committed rows only).
void ww_sync_locked(RegionTable& t, uintptr_t lo, uintptr_t hi) {
    if (!uffd_ww().on) return;
    size_t i = t.lower_bound(lo);
    if (i > 0 && t.rows[i - 1].base + t.rows[i - 1].size > lo) --i;
    uintptr_t uffd_lo = 0, uffd_hi = 0;
    auto flush_uffd = [&]() {
        if (uffd_lo < uffd_hi) {
            uffd_ww().scan(uffd_lo, uffd_hi, false,
                           [](uintptr_t a, uintptr_t b) { ww_mark_records_locked(a, b, true); });
            uffd_lo = uffd_hi = 0;
        }
    };
    for (; i < t.rows.size(); ++i) {
        Region& r = t.rows[i];
        if (r.base >= hi) break;
        if (r.base + r.size <= lo) continue;
        if (!r.ww || !(r.state & MEM_COMMIT)) { flush_uffd(); continue; }
        WWRecord* rec = ww_record_for(r.alloc_base);
        if (!rec || !rec->uffd) { flush_uffd(); continue; }
        const uintptr_t rl = std::max(lo, r.base);
        const uintptr_t rh = std::min(hi, r.base + r.size);
        if (rl < rh) {
            if (uffd_lo < uffd_hi && rl == uffd_hi) {
                uffd_hi = rh;
            } else {
                flush_uffd();
                uffd_lo = rl;
                uffd_hi = rh;
            }
        }
    }
    flush_uffd();
}

// Dirty pages of the records overlapping [lo, hi), oldest first, at most `cap` of them; reports how many exist.
size_t ww_collect_locked(uintptr_t lo, uintptr_t hi, void** out, size_t cap) {
    size_t found = 0;
    auto it = ww_map().upper_bound(lo);
    if (it != ww_map().begin()) --it;
    for (; it != ww_map().end() && it->second.base < hi; ++it) {
        WWRecord& rec = it->second;
        if (hi <= rec.base || lo >= rec.base + rec.size) continue;
        const size_t p0 = (std::max(lo, rec.base) - rec.base) / kPageSize;
        const size_t p1 = (std::min(hi, rec.base + rec.size) - rec.base) / kPageSize;
        for (size_t p = p0; p < p1; ++p) {
            if (!rec.get(p)) continue;
            if (out && found < cap) out[found] = reinterpret_cast<void*>(rec.base + p * kPageSize);
            ++found;
        }
    }
    return found;
}

}  // namespace

// Windows returns the watch resolution in granularity; on x64 it is the page size, which is also the unit of the
// addresses handed out, and mem/write_watch.cpp indexes pages by (addr - region base) / 4096.
SIZE_T GetWriteWatch(ULONG reset_flag, void* base_addr, SIZE_T region_size, void** addresses, ULONG_PTR* count_elements, ULONG* granularity) {
    if (!base_addr || !count_elements || region_size == 0) { set_errno_win(ERROR_INVALID_PARAMETER); return 1; }
    RegionTable& t = table();
    const uintptr_t lo = align_down((uintptr_t)base_addr, kPageSize);
    const uintptr_t hi = align_up(lo + region_size, kPageSize);
    std::lock_guard<std::mutex> lk(t.m);
    if (granularity) *granularity = (ULONG)kPageSize;
    const size_t want = *count_elements;
    // Fast single-pass kernel path when resetting: coalesce contiguous uffd rows and scan+rearm in ONE PAGEMAP_SCAN ioctl,
    // avoiding both the second PAGEMAP_SCAN pass and the per-page bitmap walks.
    if (uffd_ww().on && (reset_flag & WRITE_WATCH_FLAG_RESET) && want > 0 && addresses) {
        size_t i = t.lower_bound(lo);
        if (i > 0 && t.rows[i - 1].base + t.rows[i - 1].size > lo) --i;
        bool all_uffd = true;
        bool any_ww = false;
        std::vector<std::pair<uintptr_t, uintptr_t>> spans;
        for (; i < t.rows.size(); ++i) {
            Region& r = t.rows[i];
            if (r.base >= hi) break;
            if (r.base + r.size <= lo) continue;
            if (!r.ww || !(r.state & MEM_COMMIT)) continue;
            WWRecord* rec = ww_record_for(r.alloc_base);
            if (!rec || !rec->uffd) { all_uffd = false; break; }
            any_ww = true;
            const uintptr_t rl = std::max(lo, r.base);
            const uintptr_t rh = std::min(hi, r.base + r.size);
            if (rl < rh) {
                if (!spans.empty() && spans.back().second == rl) spans.back().second = rh;
                else spans.emplace_back(rl, rh);
            }
        }
        if (all_uffd && any_ww) {
            // Check if any pre-existing software dirty bits exist in [lo, hi); if not, we can stream directly from PAGEMAP_SCAN!
            size_t pre = ww_collect_locked(lo, hi, addresses, want);
            if (pre == 0) {
                size_t out_n = 0;
                bool overflow = false;
                for (const auto& sp : spans) {
                    if (overflow) break;
                    uffd_ww().scan(sp.first, sp.second, /*reset=*/true, [&](uintptr_t a, uintptr_t b) {
                        for (uintptr_t p = a; p < b; p += kPageSize) {
                            if (out_n < want) {
                                addresses[out_n++] = reinterpret_cast<void*>(p);
                            } else {
                                // Overflow: record remaining dirty pages in software bitmap so next call returns them.
                                ww_mark_records_locked(p, b, true);
                                overflow = true;
                                break;
                            }
                        }
                    });
                }
                *count_elements = out_n;
                return 0;
            }
        }
    }
    ww_sync_locked(t, lo, hi);
    if (ww_collect_locked(lo, hi, nullptr, 0) == 0 && !ww_record_for(lo)) {
        set_errno_win(ERROR_INVALID_PARAMETER);   // not a write-watched range: the caller falls back to its own tracking
        return 1;
    }
    const size_t found = ww_collect_locked(lo, hi, addresses, want);
    const size_t returned = found < want ? found : want;
    *count_elements = returned;   // the caller re-reads the region if the buffer filled up
    if (reset_flag & WRITE_WATCH_FLAG_RESET) {
        // Only reset pages actually returned to the caller; pages past addresses[returned - 1]
        // must stay dirty for the caller's next GetWriteWatch iteration.
        if (found <= want) {
            ww_rearm_locked(t, lo, hi);
        } else if (returned > 0) {
            ww_rearm_locked(t, lo, reinterpret_cast<uintptr_t>(addresses[returned - 1]) + kPageSize);
        }
    }
    return 0;
}

// Deviation from Windows: ResetWriteWatch does not decommit the pages (their contents survive), it re-arms them,
// which is what mem/write_watch.cpp needs: after arm() the next write must fault.
SIZE_T ResetWriteWatch(void* base_addr, SIZE_T region_size) {
    if (!base_addr || region_size == 0) { set_errno_win(ERROR_INVALID_PARAMETER); return 1; }
    RegionTable& t = table();
    const uintptr_t lo = align_down((uintptr_t)base_addr, kPageSize);
    const uintptr_t hi = align_up(lo + region_size, kPageSize);
    std::lock_guard<std::mutex> lk(t.m);
    if (ww_collect_locked(lo, hi, nullptr, 0) == 0 && !ww_record_for(lo)) { set_errno_win(ERROR_INVALID_PARAMETER); return 1; }
    ww_rearm_locked(t, lo, hi);
    return 0;
}

// What ResetWriteWatch does, plus the check mem/write_watch.cpp's arm() used to make with one VirtualQuery per
// mapping run, in a single acquisition of the region table. MapPhysicalMemory takes that table once per 64 KiB
// granule, and each of those acquisitions inserts or erases a row of the table's sorted vector (one row per granule
// of every pool, so each insert moves a large part of it), so asking twice left a first-use arming of one 4 KiB page
// in that queue for tens of milliseconds. wait_ms bounds the queueing. On a timeout nothing has changed: the caller
// reads the pool for that bind, which is always current, and retries on a later submission.
int ww_arm_kernel(void* base, SIZE_T size, int armed, int wait_ms) {
    if (!base || size == 0) return 1;
    RegionTable& t = table();
    const uintptr_t lo = align_down((uintptr_t)base, kPageSize);
    const uintptr_t hi = align_up(lo + size, kPageSize);
    std::unique_lock<std::mutex> lk(t.m, std::defer_lock);
    if (!lk.try_lock()) {
        if (wait_ms <= 0) {
            lk.lock();
        } else {
            const auto until = std::chrono::steady_clock::now() + std::chrono::milliseconds(wait_ms);
            for (int i = 0;; ++i) {
                if (lk.try_lock()) break;
                if (std::chrono::steady_clock::now() >= until) return 2;
                if (i < 16) YieldProcessor();
                else if (i < 128) std::this_thread::yield();
                else std::this_thread::sleep_for(std::chrono::microseconds(20));
            }
        }
    }
    // Only a page the CPU can write is worth arming: an uncommitted (or free) page takes no write watch, a page another
    // view shows (a MapSharedMemory / MapTransferMemory view of heap pages) is not ours to take, and a reservation that is
    // not write-watched has no record to re-arm (ResetWriteWatch refused those too).
    for (uintptr_t at = lo; at < hi;) {
        Region* r = find_row_locked(t, at);
        if (!r || !(r->state & MEM_COMMIT) || r->type != MEM_PRIVATE) return 1;
        if (r->protect & PAGE_GUARD) return 1;
        const DWORD pr = r->protect & 0xffu;
        if (pr != PAGE_READWRITE && pr != PAGE_EXECUTE_READWRITE && !(armed && pr == PAGE_READONLY)) return 1;
        if (!ww_record_for(r->base)) return 1;
        at = r->base + r->size;
    }
    ww_rearm_locked(t, lo, hi);
    return 0;
}

// The signal layer calls this for a write fault before the vectored-handler chain. An armed write-watch page is
// mapped PROT_READ, so the first write to it lands here: record the page dirty, give it its real protection and let
// the instruction run again. The dirty bit doubles as the released flag, so a second write to the page is not ours.
namespace wc {
void ww_release_range(uintptr_t addr, size_t len) {
    if (!len) return;
    RegionTable& t = table();
    std::lock_guard<std::mutex> lk(t.m);
    const uintptr_t lo = align_down(addr, kPageSize), hi = align_up(addr + len, kPageSize);
    for (uintptr_t p = lo; p < hi;) {
        Region* r = find_row_locked(t, p);
        if (!r) { p += kPageSize; continue; }
        const uintptr_t rend = std::min<uintptr_t>(hi, r->base + r->size);
        if (r->ww && (r->state & MEM_COMMIT)) {
            if (WWRecord* rec = ww_record_for(r->alloc_base)) {
                for (uintptr_t q = p; q < rend; q += kPageSize) {
                    const size_t page = (q - rec->base) / kPageSize;
                    if (page * kPageSize < rec->size && !rec->get(page)) {
                        rec->set(page, true);
                        mprotect(reinterpret_cast<void*>(q), kPageSize, prot_to_mmap(r->protect));
                    }
                }
            }
        }
        p = rend > p ? rend : p + kPageSize;
    }
}

bool ww_on_fault(uintptr_t addr, bool is_write) {
    if (!is_write) return false;
    RegionTable& t = table();
    // Wait for the table instead of giving up at once: another thread holds it for a moment on every VirtualAlloc/Query/Free,
    // and the VAMM maps and unmaps physical memory thousands of times a second. Giving up left a write to an armed page
    // unhandled; the same fault came back until the vectored chain stopped after 16 and the process died (the crash that
    // had MapPhysicalMemory's MEM_WRITE_WATCH taken out). Bounded, so a fault taken while this thread itself
    // holds the table still falls through instead of deadlocking.
    std::unique_lock<std::mutex> lk(t.m, std::defer_lock);
    for (int spin = 0; !lk.try_lock(); ++spin) {
        if (spin >= 20000) return false;   // ~200 ms
        if (spin < 64) std::this_thread::yield();
        else std::this_thread::sleep_for(std::chrono::microseconds(10));
    }
    Region* r = find_row_locked(t, addr);
    if (!r || !r->ww || !(r->state & MEM_COMMIT)) return false;
    WWRecord* rec = ww_record_for(r->alloc_base);
    if (!rec) return false;
    const size_t page = (addr - rec->base) / kPageSize;
    if (page * kPageSize >= rec->size) return false;
    // Already marked written: a second thread faulted on the same page before the first one released it (or the protection
    // was re-armed under the bit). The page is ours either way: give it its protection and let the write run again.
    rec->set(page, true);
    if (mprotect(reinterpret_cast<void*>(align_down(addr, kPageSize)), kPageSize, prot_to_mmap(r->protect)) != 0) return false;
    return true;
}
}  // namespace wc

// ============================================================================
// sections: CreateFileMapping / MapViewOfFile (mem/memory.cpp heap + alias views)
// ============================================================================
namespace {

// A memfd is the pagefile-backed section: an anonymous file the kernel keeps as long as a fd or a mapping lives.
int make_memfd(const char* name) {
    long fd = -1;
#if defined(__NR_memfd_create)
    fd = syscall(__NR_memfd_create, name, MFD_CLOEXEC);
#endif
    if (fd < 0) {                       // no memfd_create: an unlinked file in /dev/shm behaves the same
        char tmpl[] = "/dev/shm/xc2-sec-XXXXXX";
        fd = mkstemp(tmpl);
        if (fd >= 0) unlink(tmpl);
    }
    return (int)fd;
}

HANDLE create_file_mapping(HANDLE file, DWORD protect, DWORD max_high, DWORD max_low) {
    const DWORD page_prot = protect & 0xFFu;
    const uint64_t want = (uint64_t(max_high) << 32) | uint64_t(max_low);
    auto s = std::make_unique<SectionObj>();
    s->protect = page_prot;
    s->reserve = (protect & SEC_RESERVE) != 0;

    if (file == INVALID_HANDLE_VALUE) {
        if (want == 0) { set_errno_win(ERROR_INVALID_PARAMETER); return nullptr; }
        s->fd = make_memfd("xc2-section");
        if (s->fd < 0) { set_errno_win(ERROR_NOT_ENOUGH_MEMORY); return nullptr; }
        s->owns_fd = true;
        if (ftruncate(s->fd, (off_t)want) != 0) { close(s->fd); set_errno_win(ERROR_NOT_ENOUGH_MEMORY); return nullptr; }
        s->size = (size_t)want;
    } else {
        const int src = file_obj_fd(file);
        if (src < 0) { set_errno_win(ERROR_INVALID_HANDLE); return nullptr; }
        struct stat st {};
        if (fstat(src, &st) != 0) { set_errno_win(ERROR_INVALID_PARAMETER); return nullptr; }
        if (want == 0) s->size = (size_t)st.st_size;
        else s->size = (size_t)want;
        const int fd = dup(src);       // the section keeps its own descriptor: closing the file handle must not close it
        if (fd < 0) { set_errno_win(ERROR_NOT_ENOUGH_MEMORY); return nullptr; }
        s->fd = fd;
        s->owns_fd = true;
    }
    if (s->reserve)   // one commit bit per page: Windows remembers the commit in the section, not in the view
        s->commit.assign((s->size / kPageSize + 63) / 64, 0);
    return Tag(s.release(), kHdSection);
}

void* map_view(HANDLE section, DWORD access, DWORD off_high, DWORD off_low, SIZE_T count, void* addr) {
    SectionObj* s = Untag<SectionObj>(section, kHdSection);
    if (!s || s->fd < 0) { set_errno_win(ERROR_INVALID_HANDLE); return nullptr; }
    const uint64_t off = (uint64_t(off_high) << 32) | uint64_t(off_low);
    if (off & (kPageSize - 1)) { set_errno_win(ERROR_INVALID_PARAMETER); return nullptr; }
    if (count == 0) count = (SIZE_T)(s->size - off);   // 0 means "the rest of the section"
    if (count == 0 || off + count > s->size) { set_errno_win(ERROR_INVALID_PARAMETER); return nullptr; }

    int prot = PROT_READ;
    if (access == FILE_MAP_COPY || (access & (FILE_MAP_WRITE | FILE_MAP_ALL_ACCESS))) prot = PROT_READ | PROT_WRITE;
    const int view_prot = prot;             // what a committed page in this view gets (s->reserve reuses prot below)
    if (s->reserve) prot = PROT_NONE;   // Windows leaves the pages MEM_RESERVE: a touch faults until the guest commits
    int flags = (access == FILE_MAP_COPY ? MAP_PRIVATE : MAP_SHARED) | MAP_NORESERVE;
    const int map_prot = s->reserve ? PROT_NONE : prot;

    uintptr_t base;
    if (addr) {
        const uintptr_t want = (uintptr_t)addr;
        if (!is_aligned(want, kPageSize)) { set_errno_win(ERROR_INVALID_ADDRESS); return nullptr; }
        void* p = mmap((void*)want, count, map_prot, flags | MAP_FIXED_NOREPLACE, s->fd, (off_t)off);
        if (p == MAP_FAILED) { set_errno_win(ERROR_INVALID_ADDRESS); return nullptr; }
        base = (uintptr_t)p;
    } else {
        void* p = mmap(nullptr, count, map_prot, flags, s->fd, (off_t)off);
        if (p == MAP_FAILED) { set_errno_win(ERROR_NOT_ENOUGH_MEMORY); return nullptr; }
        base = (uintptr_t)p;
    }

    // A SEC_RESERVE section carries its own commit state: pages another view committed show here already committed
    // (Windows: the commit belongs to the section). Map the whole view PROT_NONE first, then open the committed runs.
    RegionTable& t = table();
    {
        std::lock_guard<std::mutex> lk(t.m);
        ++s->views;
        if (!s->reserve) {
            insert_row_locked(t, Region { base, (size_t)count, base, MEM_RESERVE | MEM_COMMIT, s->protect & 0xFFu,
                                          MEM_MAPPED, false, s, off });
        } else {
            const DWORD rw = (access == FILE_MAP_COPY || (access & (FILE_MAP_WRITE | FILE_MAP_ALL_ACCESS)))
                                 ? PAGE_READWRITE : PAGE_READONLY;
            for (uint64_t p = off; p < off + count;) {
                uint64_t run = p;
                const bool on = sec_committed(*s, p);
                while (p < off + count && sec_committed(*s, p) == on) p += kPageSize;
                const uint64_t at = base + (run - off);
                const size_t len = (size_t)(p - run);
                if (on && mprotect((void*)at, len, view_prot) != 0) {   // best-effort: keep the row RESERVE if the kernel says no
                    insert_row_locked(t, Region { at, len, base, MEM_RESERVE, PAGE_NOACCESS, MEM_MAPPED, false, s, run });
                    continue;
                }
                insert_row_locked(t, Region { at, len, base, on ? DWORD(MEM_RESERVE | MEM_COMMIT) : DWORD(MEM_RESERVE),
                                              on ? rw : DWORD(PAGE_NOACCESS), MEM_MAPPED, false, s, run });
            }
        }
    }
    return (void*)base;
}

// Every live view of a section must show [off_lo, off_hi) as committed: mprotect its pages and split the rows.
// Caller holds the region-table lock. The commit itself (the host pages of the initiating view) is the caller's job.
void propagate_section_commit_locked(RegionTable& t, SectionObj* s, uint64_t off_lo, uint64_t off_hi) {
    const DWORD rw = s->protect & 0xFFu;
    for (size_t i = 0; i < t.rows.size(); ++i) {
        Region& r = t.rows[i];
        if (r.sec != s) continue;
        const uint64_t r_lo = r.sec_off, r_hi = r.sec_off + r.size;
        if (r_hi <= off_lo || r_lo >= off_hi) continue;
        const uint64_t lo = std::max(r_lo, off_lo), hi = std::min(r_hi, off_hi);
        if ((lo > r_lo || hi < r_hi) && r.state == (MEM_RESERVE | MEM_COMMIT) && r.protect == rw) continue;  // already open
        split_rows_locked(t, r.base + (lo - r_lo), (size_t)(hi - lo));
        // Re-fetch: split_rows_locked moved rows around. Find the row holding lo again.
        size_t j = t.lower_bound(r.base + (lo - r_lo));
        if (j > 0 && t.rows[j - 1].base + t.rows[j - 1].size > r.base + (lo - r_lo)) --j;
        Region& m = t.rows[j];
        if (mprotect((void*)m.base, m.size, prot_to_mmap(rw)) == 0) {
            m.state |= MEM_COMMIT;
            m.protect = rw;
        }
        merge_at_locked(t, j);
        if (j > 0) merge_at_locked(t, j - 1);
        i = j;   // continue scanning after the merged row
    }
}

}  // namespace

HANDLE CreateFileMappingA(HANDLE file, void*, DWORD protect, DWORD max_high, DWORD max_low, const char*) {
    return create_file_mapping(file, protect, max_high, max_low);
}

HANDLE CreateFileMappingW(HANDLE file, void*, DWORD protect, DWORD max_high, DWORD max_low, const wchar_t*) {
    return create_file_mapping(file, protect, max_high, max_low);
}

void* MapViewOfFile(HANDLE section, DWORD access, DWORD off_high, DWORD off_low, SIZE_T count) {
    return map_view(section, access, off_high, off_low, count, nullptr);
}

void* MapViewOfFileEx(HANDLE section, DWORD access, DWORD off_high, DWORD off_low, SIZE_T count, void* addr) {
    return map_view(section, access, off_high, off_low, count, addr);
}

// A view is an allocation of its own in the region table, so unmap the whole consecutive run that shares its base.
BOOL UnmapViewOfFile(const void* addr) {
    if (!addr) { set_errno_win(ERROR_INVALID_ADDRESS); return FALSE; }
    RegionTable& t = table();
    const uintptr_t want = (uintptr_t)addr;
    std::lock_guard<std::mutex> lk(t.m);
    Region* r = find_row_locked(t, want);
    if (!r || r->alloc_base != want) { set_errno_win(ERROR_INVALID_ADDRESS); return FALSE; }
    uintptr_t end = r->base;
    size_t i = t.lower_bound(want);
    std::vector<SectionObj*> secs;
    while (i < t.rows.size() && t.rows[i].alloc_base == want) {
        end = t.rows[i].base + t.rows[i].size;
        if (SectionObj* s = t.rows[i].sec) {
            if (std::find(secs.begin(), secs.end(), s) == secs.end()) secs.push_back(s);
        }
        ++i;
    }
    if (munmap((void*)want, end - want) != 0) { set_errno_win(ERROR_INVALID_ADDRESS); return FALSE; }
    t.rows.erase(t.rows.begin() + (long)t.lower_bound(want), t.rows.begin() + (long)i);
    // The view is gone: a section CloseHandle'd while views were live can finally die here.
    for (SectionObj* s : secs) {
        if (--s->views <= 0 && s->closed) {
            if (s->owns_fd && s->fd >= 0) close(s->fd);
            delete s;
        }
    }
    return TRUE;
}

BOOL FlushViewOfFile(const void* addr, SIZE_T len) {
    if (!addr) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    RegionTable& t = table();
    const uintptr_t want = (uintptr_t)addr;
    std::lock_guard<std::mutex> lk(t.m);
    Region* r = find_row_locked(t, want);
    if (!r) { set_errno_win(ERROR_INVALID_ADDRESS); return FALSE; }
    const size_t span = len ? std::min<size_t>(len, r->base + r->size - want) : r->base + r->size - want;
    return msync((void*)want, span, MS_SYNC) == 0 ? TRUE : FALSE;
}

// CloseHandle dispatch (win_compat.cpp): a section owns its descriptor; views of it stay mapped, like Windows.
// Declared in win_compat_internal.h inside namespace wc, so the definition lives there too.
namespace wc {
bool close_section_obj(void* h) {
    SectionObj* s = Untag<SectionObj>(h, kHdSection);
    if (!s) return false;
    // Views stay mapped after CloseHandle, like Windows, so the object has to outlive the handle while any remain:
    // the last UnmapViewOfFile does the delete.
    s->closed = true;
    if (s->views <= 0) {
        if (s->owns_fd && s->fd >= 0) close(s->fd);
        delete s;
    }
    return true;
}
}  // namespace wc

#endif  // !_WIN32

// Whether write watch runs on the kernel tracker (native GetWriteWatch on Windows, userfaultfd on Linux).
#ifndef _WIN32
bool nxrt_ww_fast() { return uffd_ww().on; }
#else
bool nxrt_ww_fast() { return true; }
#endif
