// SPDX-License-Identifier: GPL-3.0-or-later
// Internal shared pieces for the win_compat translation units (not a public header).
#pragma once
#if !defined(_WIN32)

#include "nxrt/win_compat.h"

#include <cstdint>
#include <atomic>
#include <deque>
#include <mutex>
#include <string>

#include <pthread.h>
#include <ucontext.h>

namespace wc {

// ---- last error (thread-local) ---------------------------------------------------------------------------------------
DWORD& last_error_ref();
inline void set_errno_win(DWORD e) { last_error_ref() = e; }

// ---- handles: tagged pointers (kind in the low 4 bits; every handle object is 16-byte aligned) --------------------------
enum HandleKind : uintptr_t {
    kHdNone = 0,
    kHdEvent = 1,
    kHdMutex = 2,
    kHdSemaphore = 3,
    kHdTimer = 4,
    kHdThread = 5,
    kHdFile = 6,
    kHdProcess = 7,   // CreateProcess child (hProcess and hThread are the same object, refcounted)
    kHdSection = 8,   // CreateFileMapping section
    kHdFiber = 9,     // fiber (ucontext)
    kHdSnap = 10,     // CreateToolhelp32Snapshot
    kHdJob = 11,      // CreateJobObject (pid list + KILL_ON_JOB_CLOSE)
};

inline void* Tag(void* ptr, HandleKind kind) {
    return reinterpret_cast<void*>(reinterpret_cast<uintptr_t>(ptr) | kind);
}
template <class T>
inline T* Untag(void* h, HandleKind kind) {
    if (!h) return nullptr;
    uintptr_t v = reinterpret_cast<uintptr_t>(h);
    if ((v & 0xFu) != kind) return nullptr;
    return reinterpret_cast<T*>(v & ~uintptr_t(0xF));
}
inline HandleKind KindOf(void* h) {
    if (!h) return kHdNone;
    return static_cast<HandleKind>(reinterpret_cast<uintptr_t>(h) & 0xFu);
}
inline void* UntagPtr(void* h) { return reinterpret_cast<void*>(reinterpret_cast<uintptr_t>(h) & ~uintptr_t(0xF)); }

// ---- waitable objects (event / mutex / semaphore / timer share one wait core) -----------------------------------------
// One global mutex + cond protects all wait cores; waiters block on the cond until signaled or the deadline passes.
// nxrt's waits are coarse (game-thread pacing), so a shared lock keeps the state machine simple and correct.
struct WaitCore {
    HandleKind kind = kHdNone;
    bool manual_reset = false;   // events
    bool signaled = false;       // events; mutex: held; semaphore: count>0 mirrors count
    long count = 0;              // semaphore
    void* named_sem = nullptr;   // semaphore: sem_t* behind a named object (cross-process, sem_open); null = local count
    std::string sem_posix;       // semaphore: the sem_open name, when this handle created it (so close can sem_unlink)
    bool sem_owner = false;      // semaphore: true when this process made the name
    uint32_t owner_tid = 0;      // mutex owner (abandonment semantics), 0 = free
    // timers
    long long due_100ns = 0;     // absolute monotonic deadline (100 ns units), 0 = not armed
    long long period_100ns = 0;
    std::deque<long long> next_due;   // due instants already materialised by periodic servicing
    bool servicing = false;
};

bool wait_core_satisfy_locked(WaitCore* w);     // test + consume (auto-reset/decrement), caller holds the wait lock
void service_timer_locked(WaitCore* w);         // materialise due instants for periodic timers, locked
long long now_100ns_mono();                     // CLOCK_MONOTONIC in Win32 100 ns units
long long now_ns_mono();                        // CLOCK_MONOTONIC in ns
DWORD wait_any(const HANDLE* hs, DWORD n, DWORD ms);
DWORD wait_all(const HANDLE* hs, DWORD n, DWORD ms);

// ---- process handles in the wait set (the objects live with the process section of win_compat.cpp) ----------------------
// A kHdProcess handle is signaled once its child has exited, and stays signaled while the handle is open; checking it
// reaps a pending child. Both helpers run with the wait lock held, which also protects the process/job tables.
bool process_signaled_locked(void* hproc);

// ---- threads registry -------------------------------------------------------------------------------------------------
struct ThreadObj {
    pthread_t pt{};
    bool has_pt = false;
    uint32_t tid = 0;
    bool created_suspended = false;
    bool resumed = false;
    HANDLE born_ev = nullptr;    // child signals once its tid is registered
    HANDLE resume_ev = nullptr;  // ResumeThread releases a suspended-born child
    uint32_t ideal_proc = 0xFFFFFFFFu;   // SetThreadIdealProcessorEx value (processor number); INVALID = unset
    int win_priority = 0;                // last SetThreadPriority value (Windows scale); GetThreadPriority reports it back
    std::atomic<bool> exited{false};     // ExitThread ran: the thread handle turns signaled, like a Windows one
    DWORD exit_code = 0;
    // Cross-thread sampling (SuspendThread / GetThreadContext / ResumeThread): a dedicated real-time signal parks
    // the target inside its handler with a copy of its ucontext here, until the sampler resumes it. The request id
    // makes a release and the next request distinguishable to the handler: a stale acknowledgement cannot satisfy a
    // newer request, and a handler that outlives its release sees the new id and leaves instead of parking again.
    std::atomic<uint32_t> suspend_count{0};   // Windows suspend counter; the thread is parked only while it is > 0
    std::atomic<uint32_t> suspend_req{0};     // current request id; 0 = running (no active suspend request)
    std::atomic<uint32_t> suspend_ack{0};     // request id whose handler copied the context; older ids are stale
    uint32_t suspend_next = 0;                // request id source, advanced under suspend_mtx
    std::mutex suspend_mtx;                   // serialises control-side request/release transitions; never taken by the handler
    ucontext_t saved_ctx {};
};
ThreadObj* self_thread();                    // TLS: this thread's ThreadObj (created for the main thread on demand)
HANDLE thread_handle(ThreadObj* t);
int suspend_signal_number();                 // real-time signal the Linux suspend handler runs on
// Test seam for the suspend handshake: hold the handler after it acknowledges its request until the hook is
// cleared. The handler remains in the signal frame, so a release and a new request can be raced deterministically.
void suspend_test_hold_after_ack(bool hold);
bool suspend_test_ack_held();
// Thread handles in the wait set: a kHdThread handle is signaled once its thread has run ExitThread.
// Runs with the wait lock held, which is what guards exited/exit_code and wakes the waiters.
bool thread_signaled_locked(void* hthread);

// ---- cross-TU handle and fault helpers -------------------------------------------------------------------------------
// fd of a kHdFile handle (win_compat.cpp), for dup() by file-backed sections; -1 when the handle is not a file.
int file_obj_fd(void* h);
// CloseHandle dispatch arms for handles owned by other TUs; true when handled.
bool close_section_obj(void* h);   // win_compat_mem.cpp
bool close_fiber_obj(void* h);     // win_compat_fiber.cpp
bool close_snapshot_obj(void* h);  // win_compat_sysinfo.cpp
// Write-watch interception (win_compat_mem.cpp), called from the signal layer before the VEH chain: a write to an
// armed (PROT_READ) write-watch page releases the page and records it dirty. true = the fault is resolved.
bool ww_on_fault(uintptr_t addr, bool is_write);
// Releases every armed write-watch page in [addr, addr+len) as a write fault would (dirty bit + real protection), so a
// syscall that writes there (read/pread into a guest buffer) does not fail with EFAULT: the kernel never raises SIGSEGV for
// a copy into user memory, it just refuses it.
void ww_release_range(uintptr_t addr, size_t len);

}  // namespace wc

#endif  // !_WIN32
