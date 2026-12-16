// SPDX-License-Identifier: GPL-3.0-or-later
// win_compat system-information layer: NtQuerySystemInformation(SystemProcessInformation), processor topology,
// PSAPI memory counters, toolhelp thread snapshots, locale, registry and environment lookups. Everything is read
// from /proc and /sys; only the record layouts the codebase actually dereferences are filled (kernel/starvation_guard.cpp
// static_asserts the Nt records, kernel/sched.cpp walks the topology entries, diag/* read the counters).
#if !defined(_WIN32)
#include "nxrt/win_compat.h"

#include "win_compat_internal.h"

#include <algorithm>
#include <cctype>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <memory>
#include <sstream>
#include <string>
#include <vector>

#include <dirent.h>
#include <sys/stat.h>
#include <unistd.h>

using namespace wc;

namespace {

// /proc stat lines carry a comm that can contain spaces and ')': parse from the last ')'.
// after() returns the whitespace-separated fields that follow comm, in order.
std::vector<std::string> stat_fields(const char* path) {
    std::ifstream in(path);
    std::string line;
    std::getline(in, line);
    const size_t close = line.rfind(')');
    if (close == std::string::npos) return {};
    std::istringstream rest(line.substr(close + 1));
    std::vector<std::string> f;
    for (std::string tok; rest >> tok;) f.push_back(std::move(tok));
    return f;   // f[0] is the state char
}

// SYSTEM_THREAD_INFORMATION (x64, layout starvation_guard.cpp asserts): 0x50 bytes.
struct NtThread {
    LARGE_INTEGER kernel_time, user_time, create_time;
    ULONG wait_time;                 // Linux: cumulative runqueue delay, ms (schedstat); UINT32_MAX when unavailable
    PVOID start_address;
    PVOID unique_process, unique_thread;
    LONG priority, base_priority;
    ULONG context_switches, thread_state, wait_reason;
};
static_assert(sizeof(NtThread) == 0x50, "SYSTEM_THREAD_INFORMATION");

// SYSTEM_PROCESS_INFORMATION (x64): 0x100 header, then the thread array. Offsets the caller reads: UserTime 0x28,
// KernelTime 0x30, ImageName.Length 0x38 (UNICODE_STRING, Buffer 0x40), UniqueProcessId 0x50, NextEntryOffset 0x00,
// NumberOfThreads 0x04.
constexpr size_t kProcHeader = 0x100;
constexpr size_t kOffNext = 0x00, kOffNthreads = 0x04, kOffUserTime = 0x28, kOffKernelTime = 0x30,
                 kOffImgLen = 0x38, kOffImgBuf = 0x40, kOffPid = 0x50;

std::string read_comm(int pid) {
    char p[64];
    std::snprintf(p, sizeof p, "/proc/%d/comm", pid);
    std::ifstream in(p);
    std::string s;
    std::getline(in, s);
    return s;
}

// The processes to report: every readable pid, ours first (starvation_guard looks for its own record and then the others).
std::vector<int> all_pids() {
    std::vector<int> self, other;
    DIR* d = opendir("/proc");
    if (!d) return {};
    const int mypid = (int)getpid();
    while (dirent* e = readdir(d)) {
        if (!std::isdigit((unsigned char)e->d_name[0])) continue;
        const int pid = atoi(e->d_name);
        if (pid <= 0) continue;
        (pid == mypid ? self : other).push_back(pid);
    }
    closedir(d);
    std::sort(self.begin(), self.end());
    std::sort(other.begin(), other.end());
    self.insert(self.end(), other.begin(), other.end());
    return self;
}

std::vector<int> task_tids(int pid) {
    std::vector<int> tids;
    char p[64];
    std::snprintf(p, sizeof p, "/proc/%d/task", pid);
    DIR* d = opendir(p);
    if (!d) return tids;
    while (dirent* e = readdir(d)) {
        if (!std::isdigit((unsigned char)e->d_name[0])) continue;
        tids.push_back(atoi(e->d_name));
    }
    closedir(d);
    std::sort(tids.begin(), tids.end());
    return tids;
}

int ctxt_switches(int pid, int tid) {
    char p[64];
    std::snprintf(p, sizeof p, "/proc/%d/task/%d/status", pid, tid);
    std::ifstream in(p);
    int total = 0;
    for (std::string line; std::getline(in, line);)
        if (line.rfind("voluntary_ctxt_switches:", 0) == 0 || line.rfind("nonvoluntary_ctxt_switches:", 0) == 0)
            total += atoi(line.c_str() + line.find(':') + 1);
    return total;
}

// The thread's cumulative runqueue delay in ms (schedstat field 2, ns), or UINT32_MAX when the kernel does not export
// schedstat. The starvation guard reads it through SYSTEM_THREAD_INFORMATION::WaitTime: a thread that was sampled
// ready but spent the window asleep must not look like one that waited for a processor.
constexpr ULONG kRunDelayUnknown = 0xffffffffu;
ULONG run_delay_ms(int pid, int tid) {
    char p[80];
    std::snprintf(p, sizeof p, "/proc/%d/task/%d/schedstat", pid, tid);
    std::ifstream in(p);
    uint64_t run_ns = 0, wait_ns = 0, slices = 0;
    if (!(in >> run_ns >> wait_ns >> slices)) return kRunDelayUnknown;
    return static_cast<ULONG>(std::min<uint64_t>(wait_ns / 1000000ull, kRunDelayUnknown - 1));
}

// One process record block: header + (own process only) the thread array + the image name as wchar_t codepoints
// (the caller reads the ImageName buffer as wchar_t and takes Length / sizeof(wchar_t) characters).
struct ProcBlock {
    int pid = 0;
    std::vector<NtThread> threads;   // empty for foreign processes: their threads are never dereferenced
    uint64_t user_100ns = 0, kernel_100ns = 0;
    std::wstring name;
    size_t size() const { return kProcHeader + threads.size() * sizeof(NtThread) + (name.size() + 1) * sizeof(wchar_t); }
};

std::vector<ProcBlock> snapshot_processes() {
    std::vector<ProcBlock> out;
    for (int pid : all_pids()) {
        ProcBlock pb;
        pb.pid = pid;
        const bool mine = pid == (int)getpid();
        char p[64];
        if (mine) {
            // Real per-thread accounting for our process: starvation_guard decides boosts from kernel/user time,
            // context switches and the ready state of each of our threads.
            for (int tid : task_tids(pid)) {
                std::snprintf(p, sizeof p, "/proc/%d/task/%d/stat", pid, tid);
                const std::vector<std::string> f = stat_fields(p);
                NtThread t {};
                if (f.size() >= 15) {   // f[11]=utime f[12]=stime f[14]=prio (state is f[0])
                    t.user_time.QuadPart = (LONGLONG)atoll(f[11].c_str()) * 100000;
                    t.kernel_time.QuadPart = (LONGLONG)atoll(f[12].c_str()) * 100000;
                    pb.user_100ns += (uint64_t)t.user_time.QuadPart;
                    pb.kernel_100ns += (uint64_t)t.kernel_time.QuadPart;
                    t.priority = t.base_priority = 9;   // Windows base priorities; the callers do not read these
                    // Only R is runnable on Linux. D is uninterruptible sleep, not a standby thread waiting for a
                    // processor, so it maps to Wait (the Windows Standby state has no Linux equivalent).
                    t.thread_state = f[0] == "R" ? 1 /*Ready*/ : 2 /*Wait*/;
                }
                t.context_switches = (ULONG)ctxt_switches(pid, tid);
                t.wait_time = run_delay_ms(pid, tid);
                t.unique_process = reinterpret_cast<PVOID>((uintptr_t)pid);
                t.unique_thread = reinterpret_cast<PVOID>((uintptr_t)tid);   // host tid, matching the watchdog lookups
                pb.threads.push_back(t);
            }
        } else {
            std::snprintf(p, sizeof p, "/proc/%d/stat", pid);
            const std::vector<std::string> f = stat_fields(p);
            if (f.size() >= 15) {
                pb.user_100ns = (uint64_t)atoll(f[11].c_str()) * 100000;
                pb.kernel_100ns = (uint64_t)atoll(f[12].c_str()) * 100000;
            }
            pb.threads.resize(task_tids(pid).size());   // count only; the array is emitted as filler
        }
        std::string comm = read_comm(pid);
        for (char ch : comm) pb.name.push_back((wchar_t)(unsigned char)ch);   // comm is ASCII in practice; wchar_t is UTF-32 here
        out.push_back(std::move(pb));
    }
    return out;
}

// ---- processor topology -----------------------------------------------------------------------------------------------
// A core is read from /sys/.../cpuN/topology/thread_siblings_list ("0,8" or "0-3"); its EfficiencyClass comes from
// the cpufreq ceiling so a hybrid CPU sorts performance cores first, like Intel's Windows reporting.
struct CoreInfo {
    uint64_t mask = 0;
    long max_khz = 0;
};

std::vector<CoreInfo> topology_cores() {
    std::vector<CoreInfo> cores(256);   // indexed by the lowest sibling cpu id
    std::vector<char> seen(256, 0);
    for (int cpu = 0; cpu < 256; ++cpu) {
        char p[128];
        std::snprintf(p, sizeof p, "/sys/devices/system/cpu/cpu%d/topology/thread_siblings_list", cpu);
        std::ifstream in(p);
        if (!in) continue;
        std::string list;
        std::getline(in, list);
        // split on ',', each token may be "n" or "a-b"
        uint64_t mask = 0;
        size_t pos = 0;
        while (pos < list.size()) {
            const size_t comma = list.find(',', pos);
            const std::string tok = list.substr(pos, comma == std::string::npos ? comma : comma - pos);
            const size_t dash = tok.find('-');
            if (dash == std::string::npos) {
                const int c = atoi(tok.c_str());
                if (c >= 0 && c < 64) mask |= 1ull << c;
            } else {
                const int a = atoi(tok.c_str()), b = atoi(tok.c_str() + dash + 1);
                for (int c = a; c <= b && c < 64; ++c) mask |= 1ull << c;
            }
            pos = comma == std::string::npos ? list.size() : comma + 1;
        }
        if (!mask) continue;
        const int low = __builtin_ctzll(mask);
        if (seen[cpu]) continue;
        for (int c = low; c < 64; ++c) if (mask >> c & 1) seen[c] = 1;
        CoreInfo ci;
        ci.mask = mask;
        std::snprintf(p, sizeof p, "/sys/devices/system/cpu/cpu%d/cpufreq/scaling_max_freq", low);
        if (std::ifstream f(p); f) {
            std::string s;
            std::getline(f, s);
            ci.max_khz = atol(s.c_str());
        }
        cores[low] = ci;
        seen[low] = 1;
    }
    std::vector<CoreInfo> out;
    for (const CoreInfo& c : cores) if (c.mask) out.push_back(c);
    return out;
}

constexpr DWORD kCoreEntrySize = 8 + 8 + sizeof(GROUP_AFFINITY);   // Relationship+Size, GroupCount..Reserved, one mask

}  // namespace

// ============================================================================
// NtQuerySystemInformation (kernel/starvation_guard.cpp via the ntdll pseudo-module)
// ============================================================================
// Only class 5 (SystemProcessInformation) is modelled. Success returns >= 0; the caller treats a negative NTSTATUS
// as "failed" and retries with *return_len bytes when it is the buffer being too small.
LONG NtQuerySystemInformation(ULONG info_class, void* buf, ULONG len, PULONG return_len) {
    if (info_class != SystemProcessInformation) {
        set_errno_win(ERROR_INVALID_PARAMETER);
        return (LONG)0xC0000003;   // STATUS_INVALID_INFO_CLASS
    }
    const std::vector<ProcBlock> procs = snapshot_processes();
    size_t need = 0;
    for (const ProcBlock& pb : procs) need += pb.size();
    if (return_len) *return_len = (ULONG)need;
    if (!buf || len < need) {
        set_errno_win(ERROR_MORE_DATA);
        return (LONG)0xC0000004;   // STATUS_INFO_LENGTH_MISMATCH
    }

    uint8_t* out = reinterpret_cast<uint8_t*>(buf);
    for (size_t i = 0; i < procs.size(); ++i) {
        const ProcBlock& pb = procs[i];
        uint8_t* rec = out;
        const ULONG next = i + 1 < procs.size() ? (ULONG)pb.size() : 0;   // last record: 0 ends the walk
        std::memset(rec, 0, pb.size());
        std::memcpy(rec + kOffNext, &next, 4);
        const ULONG nthr = (ULONG)pb.threads.size();
        std::memcpy(rec + kOffNthreads, &nthr, 4);
        std::memcpy(rec + kOffUserTime, &pb.user_100ns, 8);
        std::memcpy(rec + kOffKernelTime, &pb.kernel_100ns, 8);
        const uint64_t pid64 = (uint64_t)pb.pid;
        std::memcpy(rec + kOffPid, &pid64, 8);
        wchar_t* name_buf = reinterpret_cast<wchar_t*>(rec + kProcHeader + pb.threads.size() * sizeof(NtThread));
        const USHORT name_bytes = (USHORT)(pb.name.size() * sizeof(wchar_t));
        std::memcpy(rec + kOffImgLen, &name_bytes, 2);
        const uint64_t bufptr = (uint64_t)(uintptr_t)name_buf;
        std::memcpy(rec + kOffImgBuf, &bufptr, 8);
        std::memcpy(name_buf, pb.name.data(), pb.name.size() * sizeof(wchar_t));
        name_buf[pb.name.size()] = 0;
        if (pb.pid == (int)getpid())
            std::memcpy(rec + kProcHeader, pb.threads.data(), pb.threads.size() * sizeof(NtThread));
        out += pb.size();
    }
    set_errno_win(ERROR_SUCCESS);
    return 0;   // STATUS_SUCCESS
}

// ============================================================================
// processor topology (kernel/sched.cpp, kernel/host_place.cpp)
// ============================================================================
WORD GetActiveProcessorCount(WORD group) {
    if (group != 0 && group != ALL_PROCESSOR_GROUPS) return 0;   // the shim models a single group
    cpu_set_t set {};
    if (sched_getaffinity(0, sizeof set, &set) != 0) return 0;
    int n = CPU_COUNT(&set);
    return (WORD)(n > 0xFFFF ? 0xFFFF : n);
}

BOOL GetLogicalProcessorInformationEx(LOGICAL_PROCESSOR_RELATIONSHIP relationship, PSYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX buf, DWORD* len) {
    if (!len) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    const std::vector<CoreInfo> cores = topology_cores();
    const bool want_cores = relationship == RelationProcessorCore || relationship == RelationAll;
    const bool want_group = relationship == RelationGroup || relationship == RelationAll;
    KAFFINITY all_mask = 0;
    int active_cpus = 0;
    for (const CoreInfo& c : cores) {
        all_mask |= c.mask;
        active_cpus += __builtin_popcountll(c.mask);
    }
    // EfficiencyClass ranks the cpufreq ceilings: distinct values, 0 = slowest; uniform (or unreadable) = all 0.
    std::vector<long> khz;
    for (const CoreInfo& c : cores) if (c.max_khz) khz.push_back(c.max_khz);
    std::sort(khz.begin(), khz.end());
    khz.erase(std::unique(khz.begin(), khz.end()), khz.end());

    const size_t group_size = 8 + sizeof(GROUP_RELATIONSHIP);
    size_t need = 0;
    if (want_cores) need += cores.size() * kCoreEntrySize;
    if (want_group) need += (group_size + 7) & ~(size_t)7;
    if (!buf) { *len = (DWORD)need; set_errno_win(ERROR_SUCCESS); return TRUE; }
    if (*len < need) { *len = (DWORD)need; set_errno_win(ERROR_INSUFFICIENT_BUFFER); return FALSE; }

    uint8_t* out = reinterpret_cast<uint8_t*>(buf);
    size_t off = 0;
    if (want_cores) {
        for (const CoreInfo& c : cores) {
            auto* e = reinterpret_cast<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX*>(out + off);
            std::memset(e, 0, kCoreEntrySize);
            e->Relationship = RelationProcessorCore;
            e->Size = kCoreEntrySize;
            e->Processor.GroupCount = 1;
            long rank = 0;
            for (size_t k = 0; k < khz.size(); ++k) if (khz[k] == c.max_khz) { rank = (long)k; break; }
            e->Processor.EfficiencyClass = (BYTE)(rank > 255 ? 255 : rank);
            e->Processor.GroupMask[0].Mask = c.mask;
            e->Processor.GroupMask[0].Group = 0;
            off += kCoreEntrySize;
        }
    }
    if (want_group) {
        auto* e = reinterpret_cast<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX*>(out + off);
        std::memset(e, 0, group_size);
        e->Relationship = RelationGroup;
        e->Size = (DWORD)((group_size + 7) & ~(size_t)7);
        e->Group.MaximumGroupCount = 1;
        e->Group.ActiveGroupCount = 1;
        e->Group.GroupInfo[0].MaximumProcessorCount = 64;
        e->Group.GroupInfo[0].ActiveProcessorCount = (WORD)active_cpus;
        e->Group.GroupInfo[0].GroupMask = all_mask;
        off += (group_size + 7) & ~(size_t)7;
    }
    *len = (DWORD)off;
    set_errno_win(ERROR_SUCCESS);
    return TRUE;
}

// ============================================================================
// PSAPI (diag/memguard.cpp, gfx/overlay.cpp)
// ============================================================================
namespace {
uint64_t read_status_kb(const char* key) {   // /proc/self/status fields in kB
    std::ifstream in("/proc/self/status");
    const size_t klen = strlen(key);
    for (std::string line; std::getline(in, line);)
        if (line.rfind(key, 0) == 0 && line.size() > klen && line[klen] == ':')
            return (uint64_t)atoll(line.c_str() + klen + 1) * 1024ull;
    return 0;
}

uint64_t private_commit_bytes() {   // Private_Dirty + Swap: what Windows counts as the private commit (PagefileUsage)
    std::ifstream in("/proc/self/smaps_rollup");
    uint64_t total = 0;
    for (std::string line; std::getline(in, line);)
        if (line.rfind("Private_Dirty:", 0) == 0 || line.rfind("Swap:", 0) == 0)
            total += (uint64_t)atoll(line.c_str() + line.find(':') + 1) * 1024ull;
    if (total) return total;
    return read_status_kb("Rss");   // old kernels without smaps_rollup
}
}  // namespace

BOOL GetProcessMemoryInfo(HANDLE proc, PROCESS_MEMORY_COUNTERS* counters, DWORD size) {
    if (!counters || size < sizeof(PROCESS_MEMORY_COUNTERS)) { set_errno_win(ERROR_BAD_LENGTH); return FALSE; }
    std::memset(counters, 0, size);
    const std::vector<std::string> f = stat_fields("/proc/self/stat");
    counters->cb = size;
    if (f.size() >= 12) {   // f[7]=minflt f[9]=majflt
        counters->PageFaultCount = (DWORD)atol(f[7].c_str()) + (DWORD)atol(f[9].c_str());
    }
    const uint64_t ws = read_status_kb("VmRSS"), peak_ws = read_status_kb("VmHWM"), priv = private_commit_bytes();
    counters->WorkingSetSize = (SIZE_T)ws;
    counters->PeakWorkingSetSize = (SIZE_T)peak_ws;
    counters->PagefileUsage = counters->PeakPagefileUsage = (SIZE_T)priv;
    if (size >= sizeof(PROCESS_MEMORY_COUNTERS_EX))
        reinterpret_cast<PROCESS_MEMORY_COUNTERS_EX*>(counters)->PrivateUsage = (SIZE_T)priv;
    (void)proc;   // only this process is modelled
    set_errno_win(ERROR_SUCCESS);
    return TRUE;
}

BOOL GetProcessHandleCount(HANDLE proc, DWORD* count) {
    if (!count) { set_errno_win(ERROR_INVALID_POINTER); return FALSE; }
    DWORD n = 0;
    DIR* d = opendir("/proc/self/fd");
    if (d) {
        while (dirent* e = readdir(d))
            if (std::isdigit((unsigned char)e->d_name[0])) ++n;
        closedir(d);
    }
    *count = n;
    (void)proc;
    set_errno_win(ERROR_SUCCESS);
    return TRUE;
}

// ============================================================================
// toolhelp snapshots (diag/gauge.cpp counts our threads)
// ============================================================================
namespace {
struct SnapObj {
    std::vector<DWORD> tids;   // TH32CS_SNAPTHREAD of this process
    size_t idx = 0;
};
}  // namespace

HANDLE CreateToolhelp32Snapshot(DWORD flags, DWORD) {
    if (!(flags & TH32CS_SNAPTHREAD)) { set_errno_win(ERROR_INVALID_PARAMETER); return INVALID_HANDLE_VALUE; }
    auto s = std::make_unique<SnapObj>();
    char p[64];
    std::snprintf(p, sizeof p, "/proc/%d/task", (int)getpid());
    DIR* d = opendir(p);
    if (d) {
        while (dirent* e = readdir(d))
            if (std::isdigit((unsigned char)e->d_name[0])) s->tids.push_back((DWORD)atoi(e->d_name));
        closedir(d);
    }
    set_errno_win(ERROR_SUCCESS);
    return Tag(s.release(), kHdSnap);
}

namespace {
BOOL thread32(SnapObj* s, THREADENTRY32* entry) {
    if (!s || !entry || entry->dwSize != sizeof(THREADENTRY32) || s->idx >= s->tids.size()) {
        set_errno_win(s && s->idx >= s->tids.size() ? ERROR_NO_MORE_FILES : ERROR_BAD_LENGTH);
        return FALSE;
    }
    entry->cntUsage = 0;
    entry->th32ThreadID = s->tids[s->idx++];
    entry->th32OwnerProcessID = (DWORD)getpid();
    entry->tpBasePri = 9;
    entry->tpDeltaPri = 0;
    entry->dwFlags = 0;
    set_errno_win(ERROR_SUCCESS);
    return TRUE;
}
}  // namespace

BOOL Thread32First(HANDLE snap, THREADENTRY32* entry) {
    SnapObj* s = Untag<SnapObj>(snap, kHdSnap);
    if (!s) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    s->idx = 0;
    return thread32(s, entry);
}

BOOL Thread32Next(HANDLE snap, THREADENTRY32* entry) {
    return thread32(Untag<SnapObj>(snap, kHdSnap), entry);
}

bool wc::close_snapshot_obj(void* h) {
    SnapObj* s = Untag<SnapObj>(h, kHdSnap);
    if (!s) return false;
    delete s;
    return true;
}

// ============================================================================
// locale (services/common.cpp picks the game language from it)
// ============================================================================
namespace {
LANGID locale_langid() {
    const char* v = getenv("LC_ALL");
    if (!v || !*v) v = getenv("LC_MESSAGES");
    if (!v || !*v) v = getenv("LANG");
    if (!v || !*v || !strcmp(v, "C") || !strcmp(v, "POSIX")) return MAKELANGID(LANG_ENGLISH, SUBLANG_ENGLISH_US);
    std::string s = v;
    if (size_t dot = s.find('.'); dot != std::string::npos) s = s.substr(0, dot);
    if (size_t at = s.find('@'); at != std::string::npos) s = s.substr(0, at);
    std::string lang = s, country;
    if (size_t us = s.find('_'); us != std::string::npos) {
        lang = s.substr(0, us);
        country = s.substr(us + 1);
    }
    std::transform(lang.begin(), lang.end(), lang.begin(), (int (*)(int))tolower);
    std::transform(country.begin(), country.end(), country.begin(), (int (*)(int))toupper);
    if (lang == "en") {
        if (country == "GB") return MAKELANGID(LANG_ENGLISH, SUBLANG_ENGLISH_UK);
        if (country == "CA") return MAKELANGID(LANG_ENGLISH, SUBLANG_ENGLISH_CAN);
        return MAKELANGID(LANG_ENGLISH, SUBLANG_ENGLISH_US);
    }
    if (lang == "es") {
        if (country.empty() || country == "ES") return MAKELANGID(LANG_SPANISH, SUBLANG_SPANISH_MODERN);
        return MAKELANGID(LANG_SPANISH, SUBLANG_SPANISH);
    }
    if (lang == "fr") return MAKELANGID(LANG_FRENCH, country == "CA" ? SUBLANG_FRENCH_CANADIAN : SUBLANG_FRENCH);
    if (lang == "pt") return MAKELANGID(LANG_PORTUGUESE, country == "BR" ? SUBLANG_PORTUGUESE_BRAZILIAN : SUBLANG_PORTUGUESE);
    if (lang == "ja") return MAKELANGID(LANG_JAPANESE, 1);
    if (lang == "de") return MAKELANGID(LANG_GERMAN, 1);
    if (lang == "zh") {
        if (country == "TW") return MAKELANGID(LANG_CHINESE, SUBLANG_CHINESE_TRADITIONAL);
        if (country == "HK") return MAKELANGID(LANG_CHINESE, SUBLANG_CHINESE_HONGKONG);
        return MAKELANGID(LANG_CHINESE, SUBLANG_CHINESE_SIMPLIFIED);
    }
    return MAKELANGID(LANG_ENGLISH, SUBLANG_ENGLISH_US);
}
}  // namespace

LANGID GetUserDefaultUILanguage() { return locale_langid(); }
LANGID GetUserDefaultLangID() { return locale_langid(); }
LANGID GetSystemDefaultLangID() { return locale_langid(); }

// ============================================================================
// registry (kernel/host_device.cpp reads the BIOS strings; Linux has no such key)
// ============================================================================
LONG RegGetValueA(HKEY, const char*, const char*, DWORD, DWORD* type, void* data, DWORD* size) {
    if (type) *type = 0;
    if (data && size) std::memset(data, 0, *size);
    set_errno_win(ERROR_FILE_NOT_FOUND);
    return (LONG)ERROR_FILE_NOT_FOUND;
}

LONG RegGetValueW(HKEY key, const wchar_t* subkey, const wchar_t* value, DWORD flags, DWORD* type, void* data, DWORD* size) {
    return RegGetValueA(key, subkey ? "(w)" : nullptr, value ? "(w)" : nullptr, flags, type, data, size);
}

// ============================================================================
// environment + ini (services/common.cpp reads [tweaks] language from an ini file)
// ============================================================================
DWORD GetEnvironmentVariableA(const char* name, char* buf, DWORD size) {
    if (!name) { set_errno_win(ERROR_INVALID_PARAMETER); return 0; }
    const char* v = getenv(name);
    if (!v) { set_errno_win(ERROR_ENVVAR_NOT_FOUND); return 0; }
    const DWORD n = (DWORD)strlen(v);
    if (!buf || size == 0) { set_errno_win(ERROR_MORE_DATA); return n + 1; }
    if (n + 1 > size) { set_errno_win(ERROR_MORE_DATA); return n + 1; }   // Windows: required size, no truncation
    memcpy(buf, v, n + 1);
    set_errno_win(ERROR_SUCCESS);
    return n;
}

namespace {
// wchar_t here is UTF-32 (the utf16ish convention of win_compat.cpp): decode UTF-8 to code points.
std::wstring utf8_to_wstr(const char* s) {
    std::wstring w;
    const uint8_t* p = reinterpret_cast<const uint8_t*>(s);
    while (*p) {
        uint32_t c = *p++;
        int extra = c >= 0xF0 ? 3 : c >= 0xE0 ? 2 : c >= 0xC0 ? 1 : 0;
        if (extra) c &= (1u << (6 - extra)) - 1;
        while (extra-- && *p) c = (c << 6) | (*p++ & 0x3F);
        w.push_back((wchar_t)c);
    }
    return w;
}
}  // namespace

DWORD GetEnvironmentVariableW(const wchar_t* name, wchar_t* buf, DWORD size) {
    if (!name) { set_errno_win(ERROR_INVALID_PARAMETER); return 0; }
    std::string key;
    for (const wchar_t* p = name; *p; ++p) key.push_back((char)*p);   // env keys are ASCII in practice
    const char* v = getenv(key.c_str());
    if (!v) { set_errno_win(ERROR_ENVVAR_NOT_FOUND); return 0; }
    const std::wstring w = utf8_to_wstr(v);
    if (!buf || size == 0) { set_errno_win(ERROR_MORE_DATA); return (DWORD)w.size() + 1; }
    if (w.size() + 1 > size) { set_errno_win(ERROR_MORE_DATA); return (DWORD)w.size() + 1; }
    memcpy(buf, w.data(), (w.size() + 1) * sizeof(wchar_t));
    set_errno_win(ERROR_SUCCESS);
    return (DWORD)w.size();
}

BOOL SetEnvironmentVariableA(const char* name, const char* value) {
    if (!name || !*name) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    if (!value || !*value) { unsetenv(name); set_errno_win(ERROR_SUCCESS); return TRUE; }   // an empty value removes the variable
    if (setenv(name, value, 1) != 0) { set_errno_win(ERROR_NOT_ENOUGH_MEMORY); return FALSE; }
    set_errno_win(ERROR_SUCCESS);
    return TRUE;
}

// The key is decoded like GetEnvironmentVariableW's (env keys are ASCII in practice); the value is UTF-32 utf16ish.
BOOL SetEnvironmentVariableW(const wchar_t* name, const wchar_t* value) {
    if (!name || !*name) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    std::string key;
    for (const wchar_t* p = name; *p; ++p) key.push_back((char)*p);
    if (!value || !*value) return SetEnvironmentVariableA(key.c_str(), nullptr);
    std::string v;
    for (const wchar_t* p = value; *p; ++p) v.push_back((char)*p);
    return SetEnvironmentVariableA(key.c_str(), v.c_str());
}

// A small INI reader: [section], key = value, ';' and '#' comments. Enough for the config loader's ini path.
DWORD GetPrivateProfileStringA(const char* section, const char* key, const char* def, char* buf, DWORD size, const char* path) {
    const std::string fallback = def ? def : "";
    std::string value;
    bool found = false;
    if (section && path) {
        std::ifstream in(path);
        std::string cur;
        for (std::string line; std::getline(in, line);) {
            size_t b = line.find_first_not_of(" \t");
            if (b == std::string::npos) continue;
            if (line[b] == ';' || line[b] == '#') continue;
            if (line[b] == '[') {
                const size_t e = line.find(']', b);
                cur = line.substr(b + 1, e == std::string::npos ? std::string::npos : e - b - 1);
                continue;
            }
            if (cur != section || !key) continue;
            const size_t eq = line.find('=', b);
            if (eq == std::string::npos) continue;
            std::string k = line.substr(b, eq - b);
            const size_t ke = k.find_last_not_of(" \t");
            if (ke != std::string::npos) k.erase(ke + 1);
            if (k != key) continue;
            value = line.substr(eq + 1);
            const size_t vb = value.find_first_not_of(" \t");
            value = vb == std::string::npos ? "" : value.substr(vb);
            const size_t ve = value.find_last_not_of(" \t\r");
            if (ve != std::string::npos) value.erase(ve + 1);
            found = true;
            break;
        }
    }
    const std::string& out_s = found ? value : fallback;
    if (!buf || size == 0) return 0;
    const DWORD n = (DWORD)std::min<size_t>(out_s.size(), size - 1);
    memcpy(buf, out_s.data(), n);
    buf[n] = 0;
    return n;
}

UINT GetGuiResources(HANDLE proc, DWORD) {
    (void)proc;   // no GDI/USER objects on this platform
    return 0;
}

#endif  // !_WIN32
