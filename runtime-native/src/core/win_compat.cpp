// SPDX-License-Identifier: GPL-3.0-or-later
// win_compat core: handles, synchronization, threads, time, codecs, modules, files.
// Memory (win_compat_mem.cpp) and fault handling (win_compat_sig.cpp) live in their own TUs.
#if !defined(_WIN32)
#include "nxrt/win_compat.h"

#include "win_compat_internal.h"

#include <cstdarg>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <ctime>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <fstream>
#include <mutex>
#include <string>
#include <unordered_map>
#include <vector>

#include <cxxabi.h>

#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <link.h>
#include <linux/futex.h>
#include <pthread.h>
#include <sched.h>
#include <semaphore.h>
#include <signal.h>
#include <strings.h>
#include <sys/random.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <sys/uio.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <unistd.h>

extern char** environ;   // the child environment CreateProcessA passes on when lpEnvironment is null

namespace wc {

// ============================================================================
// last error
// ============================================================================
DWORD& last_error_ref() {
    static thread_local DWORD v = ERROR_SUCCESS;
    return v;
}

}  // namespace wc

using namespace wc;

namespace {
// Linux futex on the 32-bit atomic words of the suspend handshake. The signal handler cannot take a mutex or
// allocate, and a target waiting on a futex does not burn CPU while parked. The timeout is relative and null waits
// until the word changes or a signal interrupts the wait.
static_assert(std::atomic<uint32_t>::is_always_lock_free && sizeof(std::atomic<uint32_t>) == sizeof(uint32_t),
              "the suspend handshake needs lock-free 32-bit atomics for futex");
int atomic_futex_wait(std::atomic<uint32_t>& word, uint32_t expected, const timespec* timeout) {
    return static_cast<int>(syscall(SYS_futex, reinterpret_cast<uint32_t*>(&word), FUTEX_WAIT_PRIVATE, expected, timeout, nullptr, 0));
}
void atomic_futex_wake(std::atomic<uint32_t>& word) {
    (void)syscall(SYS_futex, reinterpret_cast<uint32_t*>(&word), FUTEX_WAKE_PRIVATE, 0x7fffffff, nullptr, nullptr, 0);
}
}  // namespace

DWORD GetLastError() { return last_error_ref(); }
void SetLastError(DWORD e) { last_error_ref() = e; }

// ============================================================================
// wait core: event / mutex / semaphore / timer state machine (one shared lock)
// ============================================================================
namespace {
struct WaitState {
    std::mutex m;
    std::condition_variable cv;      // every state change notifies it while m is held
    std::atomic<uint64_t> seq{0};   // bumped on every state change; waiters recheck
};
WaitState& ws() {
    static WaitState s;
    return s;
}
}  // namespace

std::mutex& wait_mtx() { return ws().m; }

namespace {
// Named semaphores (sem_open) keep their count in the POSIX object, so the wait core peeks instead of decrementing.
// Both helpers run with the wait lock held; defined with the semaphore section below.
bool named_sem_available(WaitCore* w);   // count > 0, without consuming
bool named_sem_take(WaitCore* w);        // consume one, false when none
// wchar_t names are the "utf16ish" UTF-32 the test/launcher code hands the W APIs (defined with the module section).
std::string utf16ish_to_utf8_path(const wchar_t* w);

// ---- child processes and jobs ---------------------------------------------------------------------------------------
// CreateProcess is fork + exec; the child's exit status is collected by waitpid the first time anybody looks at the
// handle (wait, GetExitCodeProcess, CloseHandle), which is the same shape as Windows' "process object becomes signaled
// when the process exits". The object is refcounted because tests/close order do not match: test_kernel_sync closes
// hProcess and hThread while the child still runs and only ends it through the job object, so the job's assignment
// holds one reference of its own.
//
// All process/job state lives under the wait lock (ws().m): every mutation happens either in the wait layer or in a
// handle call that the wait layer can race with, and the graphs are tiny. The objects are declared here, next to the
// lock, because the wait set above and ResumeThread both reach into them.
struct JobObj;
struct ProcessObj {
    pid_t pid = -1;
    int refs = 0;          // hProcess + hThread, plus one while assigned to a job
    int resume_wfd = -1;   // CREATE_SUSPENDED: closing this end releases the child's pre-exec read()
    bool exited = false;
    DWORD exit_code = 0;
    JobObj* job = nullptr;
    bool orphan = false;   // every handle is gone but the child is still unreaped: keep the entry to avoid a zombie
    bool self = false;     // OpenProcess(GetCurrentProcessId()): never reaped, liveness probed with kill(pid, 0)
    bool probe = false;    // OpenProcess of a foreign pid: same probe rule, no waitpid
};
struct JobObj {
    bool kill_on_close = false;
    DWORD limit_flags = 0;
    std::vector<ProcessObj*> members;
};

std::unordered_map<pid_t, ProcessObj*>& procs() {
    static std::unordered_map<pid_t, ProcessObj*> m;
    return m;
}

// Windows exit status for a signal death, so callers that compare against NTSTATUS codes see something sensible.
DWORD exit_code_for_status(int st) {
    if (WIFEXITED(st)) return (DWORD)WEXITSTATUS(st);
    if (WIFSIGNALED(st)) {
        switch (WTERMSIG(st)) {
        case SIGSEGV: return 0xC0000005u;   // STATUS_ACCESS_VIOLATION
        case SIGBUS:  return 0xC0000005u;
        case SIGILL:  return 0xC000001Du;   // STATUS_ILLEGAL_INSTRUCTION
        case SIGFPE:  return 0xC0000094u;   // STATUS_INTEGER_DIVIDE_BY_ZERO
        case SIGABRT: return 0x80000003u;   // STATUS_BREAKPOINT (abort() through the crash layer)
        case SIGINT:  return 0xC000013Au;   // STATUS_CONTROL_C_EXIT
        default:      return 0xC0000000u | (DWORD)WTERMSIG(st);
        }
    }
    return 0;
}

// One non-blocking reap attempt. ECHILD means somebody else collected it (nothing else does) - treat it as exited.
void process_reap_locked(ProcessObj* p) {
    if (p->exited || p->self || p->probe) return;
    int st = 0;
    pid_t r = waitpid(p->pid, &st, WNOHANG);
    if (r == p->pid) {
        p->exited = true;
        p->exit_code = exit_code_for_status(st);
        if (p->resume_wfd >= 0) { ::close(p->resume_wfd); p->resume_wfd = -1; }
    } else if (r == -1 && errno == ECHILD) {
        p->exited = true;
        p->exit_code = 0;
    }
}

void process_destroy_locked(ProcessObj* p) {
    if (p->job) {
        auto& v = p->job->members;
        v.erase(std::remove(v.begin(), v.end(), p), v.end());
        p->job = nullptr;
    }
    if (p->resume_wfd >= 0) { ::close(p->resume_wfd); p->resume_wfd = -1; }
    procs().erase(p->pid);
    delete p;
}

// Children whose last handle was closed while they still ran: reap them whenever the table is touched, so the process
// list stays free of zombies without a SIGCHLD handler stealing statuses from explicit waits.
void process_sweep_locked() {
    std::vector<pid_t> dead;
    for (auto& kv : procs())
        if (kv.second->orphan && !kv.second->exited) {
            process_reap_locked(kv.second);
            if (kv.second->exited) dead.push_back(kv.first);
        }
    for (pid_t pid : dead) process_destroy_locked(procs()[pid]);
}

void process_release_locked(ProcessObj* p) {
    if (--p->refs > 0) return;
    if (p->exited || p->self || p->probe) process_destroy_locked(p);
    else p->orphan = true;   // still running: the sweep cleans it up, the job keeps a reference anyway
}

// Liveness of a foreign pid: EPERM means it exists but is not ours to signal.
bool pid_alive_sys(pid_t pid) {
    if (kill(pid, 0) == 0) return true;
    return errno == EPERM;
}

}  // namespace

namespace wc {
// The wait layer's view of a kHdProcess handle (win_compat.cpp's wait set); runs with the wait lock held.
// The ProcessObj helpers it reaches through are internal to this file, so the definition lives here.
bool process_signaled_locked(void* hproc) {
    ProcessObj* p = (ProcessObj*)hproc;
    if (!p) return false;
    if (p->self || p->probe) return p->probe && !pid_alive_sys(p->pid);
    process_reap_locked(p);
    return p->exited;
}
}  // namespace wc

namespace wc {
// Monotonic now in Win32 100 ns units.
long long now_100ns_mono() { return now_ns_mono() / 100; }
}  // namespace wc

// State changes notify the waiters' condition variable (callers hold the wait lock).
static void notify_all_locked() { ws().cv.notify_all(); }

bool wc::wait_core_satisfy_locked(WaitCore* w) {
    switch (w->kind) {
    case kHdEvent:
        if (!w->signaled) return false;
        if (!w->manual_reset) w->signaled = false;
        return true;
    case kHdSemaphore:
        if (w->named_sem) return named_sem_take(w);
        if (w->count <= 0) return false;
        --w->count;
        return true;
    case kHdMutex:
        if (w->owner_tid != 0) return false;
        w->owner_tid = GetCurrentThreadId();
        return true;
    case kHdTimer:
        if (!w->next_due.empty() && w->next_due.front() <= now_100ns_mono()) {
            w->next_due.pop_front();
            return true;
        }
        return false;
    default:
        return false;
    }
}

void wc::service_timer_locked(WaitCore* w) {
    if (w->due_100ns == 0) return;
    long long now = now_100ns_mono();
    while (w->due_100ns <= now) {
        w->next_due.push_back(w->due_100ns);
        if (w->period_100ns > 0) {
            w->due_100ns += w->period_100ns;
        } else {
            w->due_100ns = 0;   // one-shot: armed until its due instant passes, then disarmed
            break;
        }
    }
}

// Wait helper shared by the wait functions: the predicate is evaluated under the wait lock; while it fails the thread
// sleeps on the wait cv until a state change notifies it. A timer has no due-time notification, so next_wake (called
// with the lock held, returning the earliest due time of the waited timers) bounds each sleep.
template <class Pred, class NextWake>
static bool wait_poll(Pred pred, long long timeout_ms, NextWake next_wake) {
    std::unique_lock<std::mutex> lk(ws().m);
    if (pred()) return true;
    using clock = std::chrono::steady_clock;
    const bool infinite = timeout_ms < 0;
    const auto deadline = infinite ? clock::time_point::max() : clock::now() + std::chrono::milliseconds(timeout_ms);
    for (;;) {
        const auto wake_at = std::min(next_wake(), deadline);
        if (wake_at == clock::time_point::max()) { ws().cv.wait(lk, pred); return true; }   // wait(pred) only returns once pred holds
        if (ws().cv.wait_until(lk, wake_at, pred)) return true;
        // wait_until ran the predicate again at the wake time: timers that came due are already served there.
        if (!infinite && clock::now() >= deadline) return false;
    }
}

// The earliest due time among the waited timer handles, as a steady_clock point (max() when no timer is armed).
// Called with the wait lock held; 100 ns monotonic units from service_timer_locked's own now.
std::chrono::steady_clock::time_point earliest_timer_wake(const HANDLE* hs, DWORD n) {
    using clock = std::chrono::steady_clock;
    clock::time_point best = clock::time_point::max();
    for (DWORD i = 0; i < n; ++i) {
        if (KindOf(hs[i]) != kHdTimer) continue;
        WaitCore* w = (WaitCore*)UntagPtr(hs[i]);
        const long long due = !w->next_due.empty() ? w->next_due.front() : w->due_100ns;
        if (due <= 0) continue;
        const auto at = clock::now() + std::chrono::microseconds((due - now_100ns_mono()) / 10);
        if (at < best) best = at;
    }
    return best;
}

DWORD wc::wait_any(const HANDLE* hs, DWORD n, DWORD ms) {
    long long tmo = (ms == INFINITE) ? -1 : (long long)ms;
    for (DWORD i = 0; i < n; ++i) {
        HandleKind k = KindOf(const_cast<HANDLE*>(hs)[i]);
        if (k != kHdEvent && k != kHdMutex && k != kHdSemaphore && k != kHdTimer && k != kHdProcess && k != kHdThread) {
            set_errno_win(ERROR_INVALID_HANDLE);
            return WAIT_FAILED;
        }
    }
    DWORD winner = 0;
    auto pred = [&] {
        for (DWORD i = 0; i < n; ++i) {
            if (KindOf(hs[i]) == kHdProcess) {
                if (process_signaled_locked(UntagPtr(hs[i]))) { winner = i; return true; }
                continue;
            }
            if (KindOf(hs[i]) == kHdThread) {
                if (thread_signaled_locked(UntagPtr(hs[i]))) { winner = i; return true; }
                continue;
            }
            WaitCore* w = (WaitCore*)UntagPtr(hs[i]);
            if (w->kind == kHdTimer) service_timer_locked(w);
            if (wait_core_satisfy_locked(w)) { winner = i; return true; }
        }
        return false;
    };
    if (wait_poll(pred, tmo, [&] { return earliest_timer_wake(hs, n); })) return WAIT_OBJECT_0 + winner;
    return WAIT_TIMEOUT;
}

DWORD wc::wait_all(const HANDLE* hs, DWORD n, DWORD ms) {
    long long tmo = (ms == INFINITE) ? -1 : (long long)ms;
    for (DWORD i = 0; i < n; ++i) {
        HandleKind k = KindOf(const_cast<HANDLE*>(hs)[i]);
        if (k != kHdEvent && k != kHdMutex && k != kHdSemaphore && k != kHdTimer && k != kHdProcess && k != kHdThread) {
            set_errno_win(ERROR_INVALID_HANDLE);
            return WAIT_FAILED;
        }
    }
    // Wait for every core to be satisfiable without consuming, then consume each once (small race window closed by
    // doing both under one lock hold).
    auto pred = [&] {
        for (DWORD i = 0; i < n; ++i) {
            if (KindOf(hs[i]) == kHdProcess || KindOf(hs[i]) == kHdThread) continue;
            WaitCore* w = (WaitCore*)UntagPtr(hs[i]);
            if (w->kind == kHdTimer) service_timer_locked(w);
        }
        bool ok = true;
        for (DWORD i = 0; i < n && ok; ++i) {
            if (KindOf(hs[i]) == kHdProcess) { ok = process_signaled_locked(UntagPtr(hs[i])); break; }
            if (KindOf(hs[i]) == kHdThread) { ok = thread_signaled_locked(UntagPtr(hs[i])); break; }
            WaitCore* w = (WaitCore*)UntagPtr(hs[i]);
            switch (w->kind) {
            case kHdEvent: ok = w->signaled; break;
            case kHdSemaphore: ok = named_sem_available(w) || w->count > 0; break;
            case kHdMutex: ok = w->owner_tid == 0; break;
            case kHdTimer: ok = !w->next_due.empty() && w->next_due.front() <= now_100ns_mono(); break;
            default: ok = false; break;
            }
        }
        if (!ok) return false;
        for (DWORD i = 0; i < n; ++i) {
            if (KindOf(hs[i]) == kHdProcess || KindOf(hs[i]) == kHdThread) continue;   // sticky state: nothing to consume
            WaitCore* w = (WaitCore*)UntagPtr(hs[i]);
            wait_core_satisfy_locked(w);
        }
        return true;
    };
    if (wait_poll(pred, tmo, [&] { return earliest_timer_wake(hs, n); })) return WAIT_OBJECT_0;
    return WAIT_TIMEOUT;
}

static HANDLE alloc_core(HandleKind kind) {
    WaitCore* w = new WaitCore();
    w->kind = kind;
    return Tag(w, kind);
}

// ============================================================================
// events
// ============================================================================
static HANDLE create_event(bool manual, bool initial) {
    HANDLE h = alloc_core(kHdEvent);
    std::lock_guard<std::mutex> lk(ws().m);
    Untag<WaitCore>(h, kHdEvent)->signaled = initial;
    return h;
}
HANDLE CreateEventW(void*, BOOL manual_reset, BOOL initial, const wchar_t*) { return create_event(manual_reset, initial); }
HANDLE CreateEventA(void*, BOOL manual_reset, BOOL initial, const char*) { return create_event(manual_reset, initial); }
BOOL SetEvent(HANDLE h) {
    WaitCore* w = Untag<WaitCore>(h, kHdEvent);
    if (!w) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    { std::lock_guard<std::mutex> lk(ws().m); w->signaled = true; notify_all_locked(); }
    return TRUE;
}
BOOL ResetEvent(HANDLE h) {
    WaitCore* w = Untag<WaitCore>(h, kHdEvent);
    if (!w) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    { std::lock_guard<std::mutex> lk(ws().m); w->signaled = false; notify_all_locked(); }
    return TRUE;
}
BOOL PulseEvent(HANDLE h) {
    WaitCore* w = Untag<WaitCore>(h, kHdEvent);
    if (!w) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    { std::lock_guard<std::mutex> lk(ws().m); w->signaled = true; notify_all_locked(); }
    // Windows semantics: released, then reset before another wait can take it. Close enough for nxrt (unused in hot paths).
    { std::lock_guard<std::mutex> lk(ws().m); w->signaled = false; }
    return TRUE;
}
DWORD WaitForSingleObject(HANDLE h, DWORD ms) { return wait_any(&h, 1, ms); }
DWORD WaitForSingleObjectEx(HANDLE h, DWORD ms, BOOL) { return wait_any(&h, 1, ms); }
DWORD WaitForMultipleObjects(DWORD n, const HANDLE* hs, BOOL all, DWORD ms) {
    if (n == 0 || n > MAXIMUM_WAIT_OBJECTS) { set_errno_win(ERROR_INVALID_PARAMETER); return WAIT_FAILED; }
    if (all) return wc::wait_all(hs, n, ms);
    return wc::wait_any(hs, n, ms);
}

// ============================================================================
// mutexes (Win32 named mutexes: nxrt uses them as cross-module flags; same-process semantics are enough)
// ============================================================================
static HANDLE create_mutex(bool initial) {
    HANDLE h = alloc_core(kHdMutex);
    std::lock_guard<std::mutex> lk(ws().m);
    Untag<WaitCore>(h, kHdMutex)->owner_tid = initial ? GetCurrentThreadId() : 0;
    return h;
}
HANDLE CreateMutexW(void*, BOOL initial, const wchar_t*) { return create_mutex(initial); }
HANDLE CreateMutexA(void*, BOOL initial, const char*) { return create_mutex(initial); }
BOOL ReleaseMutex(HANDLE h) {
    WaitCore* w = Untag<WaitCore>(h, kHdMutex);
    if (!w) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    std::lock_guard<std::mutex> lk(ws().m);
    if (w->owner_tid == 0) { set_errno_win(ERROR_ACCESS_DENIED); return FALSE; }
    w->owner_tid = 0;
    notify_all_locked();
    return TRUE;
}

// ============================================================================
// semaphores
// ============================================================================
// A named semaphore is the one sync object the tests use across processes (the hog children of test_kernel_sync open
// the parent's "Local\..." object), so named semaphores go through sem_open and live in /dev/shm. Unnamed ones keep
// their count in the wait core.
namespace {
// sem_open wants "/<name without slashes>": the Local\/Global\ prefixes are dropped, the rest is reduced to portable
// characters, and a FNV-1a hash of the original name keeps short names that collapse to the same prefix apart.
std::string posix_sem_name(const char* name) {
    const char* p = name;
    if (strncasecmp(p, "Local\\", 6) == 0) p += 6;
    else if (strncasecmp(p, "Global\\", 7) == 0) p += 7;
    unsigned long long h = 1469598103934665603ull;   // FNV-1a-64 over the full original name
    for (const char* q = name; *q; ++q) { h ^= (unsigned char)*q; h *= 1099511628211ull; }
    std::string keep;
    for (; *p && keep.size() < 20; ++p) {
        char c = *p;
        bool ok = (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '_' || c == '.' || c == '-';
        keep.push_back(ok ? c : '_');
    }
    char out[64];
    snprintf(out, sizeof out, "/nxrt_%s_%08llx", keep.c_str(), (unsigned long long)(h & 0xFFFFFFFFull));
    return out;
}

bool named_sem_available(WaitCore* w) {
    if (!w->named_sem) return false;
    sem_t* s = (sem_t*)w->named_sem;
    if (sem_trywait(s) != 0) return false;
    sem_post(s);   // peek without consuming: the consume pass runs under the same lock hold
    return true;
}
bool named_sem_take(WaitCore* w) {
    if (!w->named_sem) return false;
    return sem_trywait((sem_t*)w->named_sem) == 0;
}
// Creator closes remove the name (Windows drops the name with the last handle); other processes only unmap it.
void close_named_sem(WaitCore* w) {
    if (!w->named_sem) return;
    sem_close((sem_t*)w->named_sem);
    w->named_sem = nullptr;
    if (w->sem_owner && !w->sem_posix.empty()) sem_unlink(w->sem_posix.c_str());
}
}  // namespace

static HANDLE create_semaphore(LONG count, LONG max_count, const char* name) {
    if (count < 0 || max_count <= 0 || count > max_count) { set_errno_win(ERROR_INVALID_PARAMETER); return nullptr; }
    sem_t* s = nullptr;
    std::string pname;
    bool owner = false;
    if (name && *name) {
        pname = posix_sem_name(name);
        s = sem_open(pname.c_str(), O_CREAT | O_EXCL, 0600, (unsigned)count);
        if (s == SEM_FAILED && errno == EEXIST)
            s = sem_open(pname.c_str(), 0);   // Windows does not re-initialise an existing named semaphore
        if (s == SEM_FAILED) { set_errno_win(errno == ENOENT ? ERROR_FILE_NOT_FOUND : ERROR_ACCESS_DENIED); return nullptr; }
        owner = true;   // O_CREAT|O_EXCL succeeded: this handle owns the name
    }
    HANDLE h = alloc_core(kHdSemaphore);
    std::lock_guard<std::mutex> lk(ws().m);
    WaitCore* w = Untag<WaitCore>(h, kHdSemaphore);
    w->count = count;
    w->named_sem = s;
    w->sem_posix = s && owner ? pname : std::string();
    w->sem_owner = s && owner;
    return h;
}
HANDLE CreateSemaphoreW(void*, LONG count, LONG max_count, const wchar_t* name) {
    std::string n = name ? utf16ish_to_utf8_path(name) : std::string();
    return create_semaphore(count, max_count, n.empty() ? nullptr : n.c_str());
}
HANDLE CreateSemaphoreA(void* sec, LONG count, LONG max_count, const char* name) {
    return create_semaphore(count, max_count, name);
}
HANDLE OpenSemaphoreA(DWORD, BOOL, const char* name) {
    if (!name || !*name) { set_errno_win(ERROR_INVALID_PARAMETER); return nullptr; }
    std::string pname = posix_sem_name(name);
    sem_t* s = sem_open(pname.c_str(), 0);
    if (s == SEM_FAILED) { set_errno_win(errno == ENOENT ? ERROR_FILE_NOT_FOUND : ERROR_ACCESS_DENIED); return nullptr; }
    HANDLE h = alloc_core(kHdSemaphore);
    std::lock_guard<std::mutex> lk(ws().m);
    WaitCore* w = Untag<WaitCore>(h, kHdSemaphore);
    w->named_sem = s;
    w->sem_posix = pname;
    return h;
}
HANDLE OpenSemaphoreW(DWORD access, BOOL inherit, const wchar_t* name) {
    std::string n = utf16ish_to_utf8_path(name);
    return OpenSemaphoreA(access, inherit, n.c_str());
}
BOOL ReleaseSemaphore(HANDLE h, LONG release, LONG* prev) {
    WaitCore* w = Untag<WaitCore>(h, kHdSemaphore);
    if (!w || release <= 0) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    std::lock_guard<std::mutex> lk(ws().m);
    if (w->named_sem) {
        int v = 0;
        sem_getvalue((sem_t*)w->named_sem, &v);
        if (prev) *prev = (LONG)v;
        for (LONG i = 0; i < release; ++i) sem_post((sem_t*)w->named_sem);
        sem_getvalue((sem_t*)w->named_sem, &v);
        w->count = v > 0 ? v : 0;
    } else {
        if (prev) *prev = (LONG)w->count;
        w->count += release;
    }
    notify_all_locked();
    return TRUE;
}

// ============================================================================
// waitable timers
// ============================================================================
HANDLE CreateWaitableTimerExW(void*, const wchar_t*, DWORD, DWORD) { return alloc_core(kHdTimer); }
HANDLE CreateWaitableTimerW(void*, BOOL, const wchar_t*) { return alloc_core(kHdTimer); }
BOOL SetWaitableTimer(HANDLE h, const LARGE_INTEGER* due, LONG period_us, void*, void*, BOOL) {
    WaitCore* w = Untag<WaitCore>(h, kHdTimer);
    if (!w || !due) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    std::lock_guard<std::mutex> lk(ws().m);
    long long v = due->QuadPart;   // negative: relative 100ns; positive: absolute (systemtime, treated relative here;
                                   // nxrt passes relative due times, matching Wine behaviour for our uses)
    long long due_abs = v < 0 ? now_100ns_mono() - v : now_100ns_mono() + v;
    w->due_100ns = due_abs;
    w->period_100ns = period_us > 0 ? (long long)period_us * 10 : 0;   // period is in microseconds
    w->next_due.clear();
    notify_all_locked();
    return TRUE;
}
BOOL CancelWaitableTimer(HANDLE h) {
    WaitCore* w = Untag<WaitCore>(h, kHdTimer);
    if (!w) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    std::lock_guard<std::mutex> lk(ws().m);
    w->due_100ns = 0;
    w->next_due.clear();
    return TRUE;
}
// SetWaitableTimerEx: the extras (completion callback, IO_STATUS_BLOCK, wake mode) have no Linux equivalent and nxrt
// never passes them; the CREATE_WAITABLE_TIMER_HIGH_RESOLUTION flag was already chosen at creation, and the shim's
// wait service is a condition-variable clock, so the Ex call is the plain one.
BOOL SetWaitableTimerEx(HANDLE h, const LARGE_INTEGER* due, LONG period, void*, void*, void*, LONG) {
    return SetWaitableTimer(h, due, period, nullptr, nullptr, FALSE);
}

// ============================================================================
// CRITICAL_SECTION / SRWLOCK / CONDITION_VARIABLE
// ============================================================================
namespace {
struct CsImpl {
    pthread_mutex_t m;
    uint32_t owner = 0;
    uint32_t depth = 0;
};
struct SrwImpl { pthread_mutex_t m; };
}  // namespace

static pthread_mutex_t* mutex_of(CRITICAL_SECTION* cs) {
    CsImpl* c = static_cast<CsImpl*>(cs->impl);
    if (!c) {
        c = new CsImpl();
        pthread_mutex_init(&c->m, nullptr);
        cs->impl = c;
    }
    return &c->m;
}
void InitializeCriticalSection(CRITICAL_SECTION* cs) { cs->impl = nullptr; mutex_of(cs); }
void InitializeCriticalSectionAndSpinCount(CRITICAL_SECTION* cs, DWORD) { InitializeCriticalSection(cs); }
void DeleteCriticalSection(CRITICAL_SECTION* cs) {
    CsImpl* c = static_cast<CsImpl*>(cs->impl);
    cs->impl = nullptr;
    if (c) { pthread_mutex_destroy(&c->m); delete c; }
}
void EnterCriticalSection(CRITICAL_SECTION* cs) {
    CsImpl* c = static_cast<CsImpl*>(cs->impl);
    uint32_t tid = GetCurrentThreadId();
    if (c->owner == tid) { ++c->depth; pthread_mutex_lock(&c->m); return; }
    pthread_mutex_lock(&c->m);
    c->owner = tid;
    c->depth = 1;
}
BOOL TryEnterCriticalSection(CRITICAL_SECTION* cs) {
    CsImpl* c = static_cast<CsImpl*>(cs->impl);
    uint32_t tid = GetCurrentThreadId();
    if (c->owner == tid) { ++c->depth; return TRUE; }
    if (pthread_mutex_trylock(&c->m) != 0) return FALSE;
    c->owner = tid;
    c->depth = 1;
    return TRUE;
}
void LeaveCriticalSection(CRITICAL_SECTION* cs) {
    CsImpl* c = static_cast<CsImpl*>(cs->impl);
    if (c->depth > 0) --c->depth;
    if (c->depth == 0) c->owner = 0;
    pthread_mutex_unlock(&c->m);
}

static pthread_mutex_t* srw_mutex(SRWLOCK* l) {
    SrwImpl* s = static_cast<SrwImpl*>(l->impl);
    if (!s) {
        s = new SrwImpl();
        pthread_mutexattr_t at;
        pthread_mutexattr_init(&at);
        pthread_mutexattr_settype(&at, PTHREAD_MUTEX_NORMAL);
        pthread_mutex_init(&s->m, &at);
        pthread_mutexattr_destroy(&at);
        l->impl = s;
    }
    return &s->m;
}
void InitializeSRWLock(SRWLOCK* l) { l->impl = nullptr; srw_mutex(l); }
void AcquireSRWLockExclusive(SRWLOCK* l) { pthread_mutex_lock(srw_mutex(l)); }
BOOL TryAcquireSRWLockExclusive(SRWLOCK* l) { return pthread_mutex_trylock(srw_mutex(l)) == 0 ? TRUE : FALSE; }
void ReleaseSRWLockExclusive(SRWLOCK* l) { pthread_mutex_unlock(srw_mutex(l)); }
// Shared modes map onto the exclusive mutex: correctness-preserving, a bit conservative (nxrt's SRW use is short).
void AcquireSRWLockShared(SRWLOCK* l) { pthread_mutex_lock(srw_mutex(l)); }
BOOL TryAcquireSRWLockShared(SRWLOCK* l) { return pthread_mutex_trylock(srw_mutex(l)) == 0 ? TRUE : FALSE; }
void ReleaseSRWLockShared(SRWLOCK* l) { pthread_mutex_unlock(srw_mutex(l)); }

// CONDITION_VARIABLE: the Windows pattern is wait(cv, lock) with Wake called from another thread, typically holding
// the same outer lock. A private pthread mutex + cond gives that without polling: the private lock pairs Wake with
// the wait (seq keeps them ordered) while the outer lock is released around the sleep. The private lock is dropped
// BEFORE the outer lock is retaken: waiters here sleep with the kernel lock held by wakers, so holding both across
// the re-acquire would invert that lock order.
namespace {
struct CvImpl { pthread_mutex_t m; pthread_cond_t cv; uint64_t seq = 0; };
}  // namespace
void InitializeConditionVariable(CONDITION_VARIABLE* cv) {
    CvImpl* c = new CvImpl();
    pthread_mutex_init(&c->m, nullptr);
    pthread_condattr_t at;
    pthread_condattr_init(&at);
    pthread_condattr_setclock(&at, CLOCK_MONOTONIC);   // timed waits use monotonic deadlines
    pthread_cond_init(&c->cv, &at);
    pthread_condattr_destroy(&at);
    cv->impl = c;
}
static BOOL wake_cv(CONDITION_VARIABLE* cv, bool all) {
    if (!cv->impl) return FALSE;   // zero-initialized cv: no thread ever slept on it
    CvImpl* c = static_cast<CvImpl*>(cv->impl);
    pthread_mutex_lock(&c->m);
    c->seq++;
    if (all) pthread_cond_broadcast(&c->cv);
    else pthread_cond_signal(&c->cv);
    pthread_mutex_unlock(&c->m);
    return TRUE;
}
BOOL WakeConditionVariable(CONDITION_VARIABLE* cv) { return wake_cv(cv, false); }
BOOL WakeAllConditionVariable(CONDITION_VARIABLE* cv) { return wake_cv(cv, true); }
static BOOL sleep_cv(CONDITION_VARIABLE* cv, void (*unlock)(), void (*relock)(), DWORD ms) {
    if (!cv->impl) InitializeConditionVariable(cv);   // tolerate the Win32 INIT_CONDITION_VARIABLE zero init
    CvImpl* c = static_cast<CvImpl*>(cv->impl);
    pthread_mutex_lock(&c->m);
    const uint64_t seen = c->seq;
    unlock();
    BOOL ok = TRUE;
    if (ms == INFINITE) {
        while (c->seq == seen) pthread_cond_wait(&c->cv, &c->m);
    } else {
        for (;;) {
            if (c->seq != seen) break;
            struct timespec abst;
            clock_gettime(CLOCK_MONOTONIC, &abst);
            abst.tv_sec += ms / 1000;
            abst.tv_nsec += (long)(ms % 1000) * 1000000L;
            if (abst.tv_nsec >= 1000000000L) { abst.tv_sec++; abst.tv_nsec -= 1000000000L; }
            if (pthread_cond_timedwait(&c->cv, &c->m, &abst) == ETIMEDOUT && c->seq == seen) { ok = FALSE; break; }
        }
    }
    pthread_mutex_unlock(&c->m);
    relock();
    if (!ok) SetLastError(0);   // the timeout return: callers check their own condition, not the last error
    return ok;
}
// Trampolines: SleepConditionVariable* takes unlock/relock callbacks; the context differs per call (CS vs SRW), so we
// stash it in thread-locals that the static trampolines read (one sleep_cv call at a time per thread).
static thread_local CRITICAL_SECTION* tls_cv_cs = nullptr;
static thread_local SRWLOCK* tls_cv_srw = nullptr;
static void do_unlock() { if (tls_cv_cs) LeaveCriticalSection(tls_cv_cs); else if (tls_cv_srw) ReleaseSRWLockExclusive(tls_cv_srw); }
static void do_relock() { if (tls_cv_cs) EnterCriticalSection(tls_cv_cs); else if (tls_cv_srw) AcquireSRWLockExclusive(tls_cv_srw); }
BOOL SleepConditionVariableCS(CONDITION_VARIABLE* cv, CRITICAL_SECTION* cs, DWORD ms) {
    tls_cv_cs = cs;
    BOOL r = sleep_cv(cv, do_unlock, do_relock, ms);
    tls_cv_cs = nullptr;
    return r;
}
BOOL SleepConditionVariableSRW(CONDITION_VARIABLE* cv, SRWLOCK* l, DWORD ms, DWORD) {
    tls_cv_srw = l;
    BOOL r = sleep_cv(cv, do_unlock, do_relock, ms);
    tls_cv_srw = nullptr;
    return r;
}

// ============================================================================
// threads
// ============================================================================
namespace {
std::mutex g_threads_mtx;
std::unordered_map<uint32_t, wc::ThreadObj*> g_threads;
thread_local wc::ThreadObj* tls_self = nullptr;

struct ThreadStartArg {
    wc::ThreadObj* self;
    LPTHREAD_START_ROUTINE fn;
    void* arg;
};

uint32_t gettid_sys() { return (uint32_t)syscall(SYS_gettid); }

void* thread_trampoline(void* p) {
    ThreadStartArg a = *static_cast<ThreadStartArg*>(p);
    free(p);
    tls_self = a.self;
    a.self->tid = gettid_sys();
    {
        std::lock_guard<std::mutex> lk(g_threads_mtx);
        g_threads[a.self->tid] = a.self;
    }
    SetEvent(a.self->born_ev);                          // CreateThread returns only once the tid is known
    if (a.self->created_suspended)
        WaitForSingleObject(a.self->resume_ev, INFINITE);
    a.fn(a.arg);
    ExitThread(0);
    return nullptr;
}
}  // namespace

wc::ThreadObj* wc::self_thread() {
    if (!tls_self) {
        tls_self = new ThreadObj();
        tls_self->pt = pthread_self();
        tls_self->has_pt = true;
        tls_self->tid = gettid_sys();
        std::lock_guard<std::mutex> lk(g_threads_mtx);
        g_threads[tls_self->tid] = tls_self;
    }
    return tls_self;
}
HANDLE wc::thread_handle(ThreadObj* t) { return Tag(t, kHdThread); }

// A thread handle is signaled once its thread has exited, and stays signaled while the handle stays open, so the check
// consumes nothing. Called with the wait lock held (kernel thread_join and the test harnesses wait on thread handles,
// which is why kHdThread is a waitable kind here).
bool wc::thread_signaled_locked(void* hthread) {
    // The wait set passes the handle already untagged (same convention as process_signaled_locked); re-Untagging a raw
    // pointer always fails the kind check, which left thread waits spinning until timeout.
    ThreadObj* t = static_cast<ThreadObj*>(hthread);
    return t && t->exited.load(std::memory_order_acquire);
}

static void mark_thread_exited(ThreadObj* t, DWORD code) {
    if (!t) return;
    {
        std::lock_guard<std::mutex> lk(ws().m);
        t->exited.store(true, std::memory_order_release);
        t->exit_code = code;
        notify_all_locked();
    }
    atomic_futex_wake(t->suspend_ack);   // a SuspendThread waiting for the park wakes and cancels
}

static ThreadObj* resolve_thread(HANDLE h) {
    if (h == GetCurrentThread()) return self_thread();
    if (ThreadObj* t = Untag<ThreadObj>(h, kHdThread)) return t;
    return nullptr;
}

HANDLE CreateThread(void*, SIZE_T stack, LPTHREAD_START_ROUTINE fn, void* arg, DWORD flags, DWORD* tid) {
    if (!fn) { set_errno_win(ERROR_INVALID_PARAMETER); return nullptr; }
    ThreadObj* t = new ThreadObj();
    t->created_suspended = (flags & CREATE_SUSPENDED) != 0;
    t->born_ev = create_event(false, false);
    t->resume_ev = create_event(false, false);
    ThreadStartArg* a = (ThreadStartArg*)malloc(sizeof(ThreadStartArg));
    *a = { t, fn, arg };
    pthread_attr_t at;
    pthread_attr_init(&at);
    pthread_attr_setdetachstate(&at, PTHREAD_CREATE_DETACHED);
    if (stack >= 128 * 1024) pthread_attr_setstacksize(&at, stack < 64 * 1024 ? 64 * 1024 : stack);
    int rc = pthread_create(&t->pt, &at, thread_trampoline, a);
    pthread_attr_destroy(&at);
    if (rc != 0) {
        delete t;
        free(a);
        set_errno_win(ERROR_NOT_ENOUGH_MEMORY);
        return nullptr;
    }
    t->has_pt = true;
    WaitForSingleObject(t->born_ev, INFINITE);   // ensure tid is registered before returning (Windows CreateThread does this)
    if (tid) *tid = t->tid;
    return thread_handle(t);
}

DWORD ResumeThread(HANDLE h) {
    if (KindOf(h) == kHdProcess) {   // CREATE_SUSPENDED child: a byte on the pipe releases its pre-exec read (a bare close would read as EOF = cancelled)
        ProcessObj* p = Untag<ProcessObj>(h, kHdProcess);
        if (!p) { set_errno_win(ERROR_INVALID_HANDLE); return (DWORD)-1; }
        std::lock_guard<std::mutex> lk(ws().m);
        if (p->resume_wfd < 0) return 0;   // already resumed (or never suspended)
        char go = 'g';
        ssize_t ignored = ::write(p->resume_wfd, &go, 1);
        (void)ignored;
        ::close(p->resume_wfd);
        p->resume_wfd = -1;
        return 1;                          // the previous suspend count
    }
    ThreadObj* t = resolve_thread(h);
    if (!t) { set_errno_win(ERROR_INVALID_HANDLE); return (DWORD)-1; }
    std::unique_lock<std::mutex> lk(t->suspend_mtx);
    const uint32_t prev = t->suspend_count.load(std::memory_order_acquire);
    if (prev > 0) {   // release a sampling suspend; the park is only lifted once the count reaches 0
        if (prev == 1) {
            t->suspend_req.store(0, std::memory_order_release);   // the handler's park loop ends
            atomic_futex_wake(t->suspend_req);
        }
        t->suspend_count.store(prev - 1, std::memory_order_release);
        return (DWORD)prev;
    }
    lk.unlock();
    if (t->created_suspended) {
        BOOL first = !t->resumed;
        t->resumed = true;
        SetEvent(t->resume_ev);
        return first ? 1 : 0;
    }
    return 0;   // not suspended
}

// Cross-thread sampling: Windows stops a thread inside the kernel and reads its context there. Linux offers
// nothing equivalent, so the shim stops the thread inside its own address space: a dedicated real-time signal
// parks the target at whatever instruction it was on, with the delivered ucontext copied into the ThreadObj.
// GetThreadContext translates that ucontext into a CONTEXT64, and the next ResumeThread lets the handler return,
// so the thread continues where it was interrupted. A per-request id separates a release from the next request:
// the handler parks while suspend_req still holds its own id, and a late or delayed handler never mistakes a newer
// request for the one it acknowledged. The handler touches only atomics, a futex wait and memcpy, all safe in a
// signal context.
namespace {
int kSigSuspend() { return SIGRTMIN + 2; }   // glibc claims SIGRTMIN and +1 internally; +2 is the first free one.
                                              // SIGRTMIN is a function call in glibc, so no constexpr here.
std::once_flag g_suspend_sig_once;
std::atomic<bool> g_suspend_test_hold{false};
std::atomic<bool> g_suspend_test_held{false};

void suspend_handler(int, siginfo_t*, void* uc) {
    ThreadObj* t = tls_self;
    if (!t) return;
    const uint32_t req = t->suspend_req.load(std::memory_order_acquire);
    if (req == 0 || t->suspend_ack.load(std::memory_order_acquire) == req) return;   // no request, or a duplicate delivery
    std::memcpy(&t->saved_ctx, uc, sizeof(ucontext_t));                            // uc points into the signal frame: copy now
    t->suspend_ack.store(req, std::memory_order_release);
    atomic_futex_wake(t->suspend_ack);
    if (g_suspend_test_hold.load(std::memory_order_acquire)) {                     // test seam for the handshake races
        g_suspend_test_held.store(true, std::memory_order_release);
        while (g_suspend_test_hold.load(std::memory_order_acquire))
            sched_yield();
        g_suspend_test_held.store(false, std::memory_order_release);
    }
    while (t->suspend_req.load(std::memory_order_acquire) == req)
        atomic_futex_wait(t->suspend_req, req, nullptr);
}

void install_suspend_signal() {
    struct sigaction sa {};
    sa.sa_sigaction = suspend_handler;
    sa.sa_flags = SA_SIGINFO | SA_ONSTACK;   // the altstack is installed per thread by the fault layer; SA_ONSTACK is a no-op without one
    sigemptyset(&sa.sa_mask);
    ::sigaction(kSigSuspend(), &sa, nullptr);
}
}  // namespace

int wc::suspend_signal_number() { return kSigSuspend(); }
void wc::suspend_test_hold_after_ack(bool hold) {
    g_suspend_test_held.store(false, std::memory_order_release);
    g_suspend_test_hold.store(hold, std::memory_order_release);
}
bool wc::suspend_test_ack_held() { return g_suspend_test_held.load(std::memory_order_acquire); }

DWORD SuspendThread(HANDLE h) {
    ThreadObj* t = resolve_thread(h);
    if (!t || !t->has_pt) { set_errno_win(ERROR_INVALID_HANDLE); return (DWORD)-1; }
    std::lock_guard<std::mutex> lk(t->suspend_mtx);
    if (t->exited.load(std::memory_order_acquire)) { set_errno_win(ERROR_INVALID_HANDLE); return (DWORD)-1; }
    const uint32_t prev = t->suspend_count.load(std::memory_order_acquire);
    t->suspend_count.store(prev + 1, std::memory_order_release);
    if (prev > 0) return (DWORD)prev;   // already parked: the count is all a nested suspend needs
    std::call_once(g_suspend_sig_once, install_suspend_signal);
    uint32_t req = 0;
    do {
        req = ++t->suspend_next;
    } while (req == 0 || req == t->suspend_ack.load(std::memory_order_acquire));
    t->suspend_req.store(req, std::memory_order_release);
    if (pthread_kill(t->pt, kSigSuspend()) != 0) {
        t->suspend_req.store(0, std::memory_order_release);
        atomic_futex_wake(t->suspend_req);
        t->suspend_count.store(prev, std::memory_order_release);
        set_errno_win(ERROR_INVALID_HANDLE);
        return (DWORD)-1;
    }
    // Wait for the park, bounded: a thread that exits or never takes the signal must not hang the sampler.
    const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(2);
    for (;;) {
        if (t->suspend_ack.load(std::memory_order_acquire) == req) return (DWORD)prev;
        const auto now = std::chrono::steady_clock::now();
        if (t->exited.load(std::memory_order_acquire) || now >= deadline) {
            t->suspend_req.store(0, std::memory_order_release);   // a late-arriving handler must not park
            atomic_futex_wake(t->suspend_req);
            t->suspend_count.store(prev, std::memory_order_release);
            set_errno_win(ERROR_TIMEOUT);
            return (DWORD)-1;
        }
        const int64_t left_ns = std::chrono::duration_cast<std::chrono::nanoseconds>(deadline - now).count();
        const int64_t slice_ns = (std::min)(left_ns, static_cast<int64_t>(20000000));   // check exit within 20 ms
        timespec ts {};
        ts.tv_sec = static_cast<time_t>(slice_ns / 1000000000ll);
        ts.tv_nsec = static_cast<long>(slice_ns % 1000000000ll);
        const uint32_t ack = t->suspend_ack.load(std::memory_order_acquire);
        if (ack == req) continue;
        atomic_futex_wait(t->suspend_ack, ack, &ts);
    }
}

BOOL GetThreadContext(HANDLE h, CONTEXT* ctx) {
    ThreadObj* t = resolve_thread(h);
    if (!t || !ctx) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    // Windows refuses to read a context the caller has no right to inspect; the shim requires the park: without
    // it there is no trustworthy snapshot to hand over.
    const uint32_t req = t->suspend_req.load(std::memory_order_acquire);
    if (t->suspend_count.load(std::memory_order_acquire) == 0 || req == 0 ||
        t->suspend_ack.load(std::memory_order_acquire) != req) {
        set_errno_win(ERROR_ACCESS_DENIED);
        return FALSE;
    }
    const mcontext_t& m = t->saved_ctx.uc_mcontext;
    ctx->Rax = m.gregs[REG_RAX]; ctx->Rcx = m.gregs[REG_RCX]; ctx->Rdx = m.gregs[REG_RDX]; ctx->Rbx = m.gregs[REG_RBX];
    ctx->Rsp = m.gregs[REG_RSP]; ctx->Rbp = m.gregs[REG_RBP]; ctx->Rsi = m.gregs[REG_RSI]; ctx->Rdi = m.gregs[REG_RDI];
    ctx->R8 = m.gregs[REG_R8];   ctx->R9 = m.gregs[REG_R9];   ctx->R10 = m.gregs[REG_R10]; ctx->R11 = m.gregs[REG_R11];
    ctx->R12 = m.gregs[REG_R12]; ctx->R13 = m.gregs[REG_R13]; ctx->R14 = m.gregs[REG_R14]; ctx->R15 = m.gregs[REG_R15];
    ctx->Rip = m.gregs[REG_RIP]; ctx->EFlags = (DWORD)m.gregs[REG_EFL];
    ctx->ContextFlags = CONTEXT_FULL;
    return TRUE;
}

DWORD GetCurrentProcessId() { return (DWORD)getpid(); }

VOID ExitThread(DWORD code) {
    mark_thread_exited(tls_self, code);   // the handle turns signaled for whoever waits on it
    // Detached threads: run TLS destructors via pthread_exit.
    pthread_exit(nullptr);
}

// Windows priorities to Linux: SCHED_OTHER only accepts static priority 0, so levels become per-thread nice values
// on the Windows scale (HIGHEST +2 -> nice -6, LOWEST -7 -> nice +7). TIME_CRITICAL first tries SCHED_FIFO 1 and
// falls back to deep nice when the kernel refuses without CAP_SYS_NICE. The requested level is recorded even when
// the kernel call fails, so GetThreadPriority reflects what the caller asked for (Wine does the same) and the
// failure only surfaces in actual scheduling.
static int win_to_nice(int win) {
    if (win >= THREAD_PRIORITY_TIME_CRITICAL) return -14;
    if (win >= THREAD_PRIORITY_HIGHEST)       return -6;
    if (win >= THREAD_PRIORITY_ABOVE_NORMAL)  return -2;
    if (win >= THREAD_PRIORITY_NORMAL)        return 0;
    if (win >= THREAD_PRIORITY_BELOW_NORMAL)  return 2;    // also THREAD_PRIORITY_ERROR_RETURN (-1)
    if (win >= THREAD_PRIORITY_LOWEST)        return 5;
    return 15;                                             // IDLE (-15) and below
}

BOOL SetThreadPriority(HANDLE h, int prio) {
    ThreadObj* t = resolve_thread(h);
    if (!t) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    bool applied = false;
    if (prio >= THREAD_PRIORITY_TIME_CRITICAL) {
        struct sched_param sp {};
        sp.sched_priority = 1;
        applied = pthread_setschedparam(t->pt, SCHED_FIFO, &sp) == 0;   // needs CAP_SYS_NICE; failure is fine
    }
    if (!applied) {
        const int nicev = win_to_nice(prio);
        errno = 0;
        setpriority(PRIO_PROCESS, (id_t)t->tid, nicev);   // best-effort: lowering nice needs CAP_SYS_NICE
        applied = true;   // the level is still recorded either way
    }
    t->win_priority = prio;
    return applied ? TRUE : FALSE;
}

// GetThreadPriority: the shim keeps the requested Windows level on the ThreadObj and reports it back
// (pthread_getschedparam cannot recover THREAD_PRIORITY_TIME_CRITICAL vs _HIGHEST from the policy alone).
int GetThreadPriority(HANDLE h) {
    ThreadObj* t = resolve_thread(h);
    if (!t) { set_errno_win(ERROR_INVALID_HANDLE); return THREAD_PRIORITY_ERROR_RETURN; }
    return t->win_priority;
}

BOOL SetThreadDescription(HANDLE h, const wchar_t* name) {
    ThreadObj* t = resolve_thread(h);
    if (!t) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    char utf8[16] = { 0 };
    int n = WideCharToMultiByte(CP_UTF8, 0, name, -1, utf8, sizeof utf8 - 1, nullptr, nullptr);
    if (n <= 0) return FALSE;
    pthread_setname_np(t->pt, utf8);   // truncates to 15 chars; Linux cap
    return TRUE;
}

HANDLE GetCurrentThread() { return thread_handle(self_thread()); }
HANDLE GetCurrentProcess() { return Tag((void*)(uintptr_t)0x1234, kHdThread); }   // pseudo-handle, never dereferenced
DWORD GetCurrentThreadId() { return self_thread()->tid; }
BOOL SwitchToThread() { sched_yield(); return TRUE; }
BOOL SetThreadStackGuarantee(DWORD* bytes) { if (bytes) *bytes = 16 * 1024; return TRUE; }

BOOL DuplicateHandle(HANDLE, HANDLE src, HANDLE, HANDLE* out, DWORD, BOOL, DWORD) {
    if (!out) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    *out = src;   // same-process duplicates are the same tagged pointer
    return TRUE;
}

// ============================================================================
// process handles, priority, affinity, CPU time
// ============================================================================
namespace {
// Child process / job objects live further down this namespace; ResumeThread above needs to see the types.
struct JobObj;
struct ProcessObj;

// The pseudo-process handle (GetCurrentProcess) is the only process handle the shim models; OpenProcess hands it out
// for this pid as well. Nothing dereferences it - every user checks is_process_handle first.
bool is_process_handle(HANDLE h) { return h == GetCurrentProcess(); }

std::atomic<DWORD> g_priority_class { NORMAL_PRIORITY_CLASS };

// Process class -> host nice value. Without privileges setpriority just fails and the class stays a stored value,
// which is what GetPriorityClass reports (same as Wine reports the requested class back).
int nice_for_class(DWORD cls) {
    switch (cls) {
    case REALTIME_PRIORITY_CLASS:     return -19;
    case HIGH_PRIORITY_CLASS:         return -10;
    case ABOVE_NORMAL_PRIORITY_CLASS: return -5;
    case BELOW_NORMAL_PRIORITY_CLASS: return 5;
    case IDLE_PRIORITY_CLASS:         return 10;
    default:                          return 0;
    }
}
}  // namespace

namespace {

// /proc/<path> stat parsing: comm carries spaces and parentheses, so everything is read after the last ')'.
// fields[i] is the stat field i+3 (the parser starts at field 3, state).
bool read_stat_fields(const char* path, std::vector<std::string>& fields) {
    FILE* f = fopen(path, "re");
    if (!f) return false;
    char line[4096];
    bool ok = false;
    if (fgets(line, sizeof line, f)) {
        char* close = strrchr(line, ')');
        if (close) {
            ok = true;
            char* save = nullptr;
            for (char* tok = strtok_r(close + 2, " ", &save); tok; tok = strtok_r(nullptr, " ", &save))
                fields.push_back(tok);
        }
    }
    fclose(f);
    return ok;
}

long clk_tck() {
    static long hz = 0;
    if (!hz) { hz = sysconf(_SC_CLK_TCK); if (hz <= 0) hz = 100; }
    return hz;
}

// CPU MHz estimate for cycle-time conversion (diag precision only): first /proc/cpuinfo cpu MHz, then cpufreq.
double cpu_mhz() {
    static double mhz = 0;
    if (mhz > 0) return mhz;
    FILE* f = fopen("/proc/cpuinfo", "re");
    if (f) {
        char line[256];
        while (fgets(line, sizeof line, f)) {
            double v;
            if (sscanf(line, "cpu MHz : %lf", &v) == 1 && v > 0) { mhz = v; break; }
        }
        fclose(f);
    }
    if (mhz <= 0) {
        f = fopen("/sys/devices/system/cpu/cpu0/cpufreq/scaling_max_freq", "re");
        if (f) {
            long khz = 0;
            if (fscanf(f, "%ld", &khz) == 1 && khz > 0) mhz = khz / 1000.0;
            fclose(f);
        }
    }
    if (mhz <= 0) mhz = 1000;
    return mhz;
}

// FILETIME (100 ns since 1601) from a CLOCK_REALTIME timespec; SystemTimeToFileTime's epoch math, direct form.
FILETIME ts_to_filetime(const timespec& ts) {
    const int64_t kEpoch100ns = 116444736000000000ll;   // 1970-01-01 in Windows FILETIME units
    return LLToFileTime(kEpoch100ns + (int64_t)ts.tv_sec * 10000000ll + ts.tv_nsec / 100);
}

void now_realtime(timespec& ts) { clock_gettime(CLOCK_REALTIME, &ts); }
}  // namespace

DWORD GetThreadId(HANDLE h) {
    ThreadObj* t = resolve_thread(h);
    if (!t) { set_errno_win(ERROR_INVALID_HANDLE); return 0; }
    return t->tid;
}

HANDLE OpenThread(DWORD, BOOL, DWORD tid) {
    std::lock_guard<std::mutex> lk(g_threads_mtx);
    auto it = g_threads.find(tid);
    if (it == g_threads.end()) { set_errno_win(ERROR_INVALID_PARAMETER); return nullptr; }
    return thread_handle(it->second);
}

HANDLE OpenProcess(DWORD, BOOL, DWORD pid) {
    std::lock_guard<std::mutex> lk(ws().m);
    process_sweep_locked();
    auto it = procs().find((pid_t)pid);
    if (it != procs().end()) {
        it->second->refs++;
        return Tag(it->second, kHdProcess);
    }
    if (pid == (DWORD)getpid()) {
        ProcessObj* p = new ProcessObj;
        p->pid = (pid_t)pid;
        p->refs = 1;
        p->self = true;
        procs().emplace(p->pid, p);
        return Tag(p, kHdProcess);
    }
    if (!pid_alive_sys((pid_t)pid)) { set_errno_win(ERROR_INVALID_PARAMETER); return nullptr; }
    ProcessObj* p = new ProcessObj;   // foreign pid: probed with kill(pid, 0), never reaped by us
    p->pid = (pid_t)pid;
    p->refs = 1;
    p->probe = true;
    procs().emplace(p->pid, p);
    return Tag(p, kHdProcess);
}

VOID ExitProcess(UINT code) { _exit((int)code); }

BOOL TerminateProcess(HANDLE h, UINT code) {
    if (is_process_handle(h)) _exit((int)code);   // our own process
    ProcessObj* p = Untag<ProcessObj>(h, kHdProcess);
    if (!p) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    std::lock_guard<std::mutex> lk(ws().m);
    if (p->self || p->probe) { set_errno_win(ERROR_ACCESS_DENIED); return FALSE; }   // not our child to end
    process_reap_locked(p);
    if (!p->exited) {
        kill(p->pid, SIGKILL);
        int st = 0;
        while (waitpid(p->pid, &st, 0) == -1 && errno == EINTR) {}
        p->exited = true;
        p->exit_code = (DWORD)code;   // Windows reports the code passed to TerminateProcess
        if (p->resume_wfd >= 0) { ::close(p->resume_wfd); p->resume_wfd = -1; }
    }
    notify_all_locked();
    return TRUE;
}

BOOL GetExitCodeProcess(HANDLE h, DWORD* code) {
    if (!code) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    if (is_process_handle(h)) { *code = (DWORD)STILL_ACTIVE; return TRUE; }   // our own still-running process
    ProcessObj* p = Untag<ProcessObj>(h, kHdProcess);
    if (!p) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    std::lock_guard<std::mutex> lk(ws().m);
    if (p->self) { *code = (DWORD)STILL_ACTIVE; return TRUE; }
    if (p->probe) { *code = pid_alive_sys(p->pid) ? (DWORD)STILL_ACTIVE : p->exit_code; return TRUE; }
    process_reap_locked(p);
    *code = p->exited ? p->exit_code : (DWORD)STILL_ACTIVE;
    return TRUE;
}

BOOL SetPriorityClass(HANDLE proc, DWORD cls) {
    if (!is_process_handle(proc)) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    g_priority_class = cls;
    int n = nice_for_class(cls);
    setpriority(PRIO_PROCESS, 0, n);   // best effort: fails without privileges, GetPriorityClass still reports the class
    std::lock_guard<std::mutex> lk(g_threads_mtx);
    for (auto& kv : g_threads) setpriority(PRIO_PROCESS, (id_t)kv.first, n);
    return TRUE;
}

DWORD GetPriorityClass(HANDLE proc) {
    if (!is_process_handle(proc)) { set_errno_win(ERROR_INVALID_HANDLE); return 0; }
    return g_priority_class;
}

BOOL SetThreadPriorityBoost(HANDLE h, BOOL disable) {
    ThreadObj* t = resolve_thread(h);
    if (!t) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    // Linux has no dynamic priority boost to disable: accepting the request matches sched.cpp expectations.
    (void)disable;
    return TRUE;
}

BOOL SetProcessAffinityUpdate(HANDLE proc, BOOL) {
    if (!is_process_handle(proc)) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    return TRUE;   // no automatic affinity drift to suppress on Linux
}

KAFFINITY SetThreadAffinityMask(HANDLE h, KAFFINITY mask) {
    ThreadObj* t = resolve_thread(h);
    if (!t) { set_errno_win(ERROR_INVALID_HANDLE); return 0; }
    cpu_set_t prev {};
    if (pthread_getaffinity_np(t->pt, sizeof prev, &prev) != 0) { set_errno_win(ERROR_INVALID_PARAMETER); return 0; }
    KAFFINITY prev_mask = 0;
    for (int c = 0; c < CPU_SETSIZE && c < 64; ++c)
        if (CPU_ISSET(c, &prev)) prev_mask |= (KAFFINITY)1 << c;
    if (!mask) { set_errno_win(ERROR_INVALID_PARAMETER); return prev_mask; }
    cpu_set_t set {};
    for (int c = 0; c < CPU_SETSIZE && c < 64; ++c)
        if (mask & ((KAFFINITY)1 << c)) CPU_SET(c, &set);
    if (pthread_setaffinity_np(t->pt, sizeof set, &set) != 0) { set_errno_win(ERROR_INVALID_PARAMETER); return 0; }
    return prev_mask;
}

BOOL GetProcessAffinityMask(HANDLE proc, KAFFINITY* proc_mask, KAFFINITY* system_mask) {
    if (!is_process_handle(proc) || !proc_mask || !system_mask) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    cpu_set_t set {};
    if (sched_getaffinity(0, sizeof set, &set) != 0) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    KAFFINITY m = 0;
    for (int c = 0; c < CPU_SETSIZE && c < 64; ++c)
        if (CPU_ISSET(c, &set)) m |= (KAFFINITY)1 << c;
    *proc_mask = m;
    *system_mask = m;   // no separate system-wide mask is modelled
    return TRUE;
}

BOOL SetThreadIdealProcessorEx(HANDLE h, PROCESSOR_NUMBER* ideal, PROCESSOR_NUMBER* previous) {
    ThreadObj* t = resolve_thread(h);
    if (!t) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    PROCESSOR_NUMBER cur {};
    if (t->ideal_proc != 0xFFFFFFFFu) { cur.Group = 0; cur.Number = (BYTE)t->ideal_proc; }
    if (previous) *previous = cur;
    if (ideal) t->ideal_proc = ideal->Number;
    return TRUE;
}

BOOL GetThreadIdealProcessorEx(HANDLE h, PROCESSOR_NUMBER* ideal) {
    ThreadObj* t = resolve_thread(h);
    if (!t || !ideal) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    if (t->ideal_proc == 0xFFFFFFFFu) { set_errno_win(ERROR_NOT_SUPPORTED); return FALSE; }   // unset: callers fall back
    ideal->Group = 0;
    ideal->Number = (BYTE)t->ideal_proc;
    ideal->Reserved = 0;
    return TRUE;
}

BOOL GetThreadGroupAffinity(HANDLE h, GROUP_AFFINITY* aff) {
    ThreadObj* t = resolve_thread(h);
    if (!t || !aff) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    cpu_set_t set {};
    // A ThreadObj always has a pt once created; the self fallback covers any object the shim never spawned.
    int rc = t->has_pt ? pthread_getaffinity_np(t->pt, sizeof set, &set) : sched_getaffinity(0, sizeof set, &set);
    if (rc != 0) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    KAFFINITY m = 0;
    for (int c = 0; c < CPU_SETSIZE && c < 64; ++c)
        if (CPU_ISSET(c, &set)) m |= (KAFFINITY)1 << c;
    aff->Mask = m;
    aff->Group = 0;
    aff->Reserved[0] = aff->Reserved[1] = aff->Reserved[2] = 0;
    return TRUE;
}

DWORD GetCurrentProcessorNumber() {
    int c = sched_getcpu();
    return c < 0 ? 0 : (DWORD)c;
}

BOOL GetCurrentProcessorNumberEx(PROCESSOR_NUMBER* pn) {
    if (!pn) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    pn->Group = 0;
    pn->Number = (BYTE)GetCurrentProcessorNumber();
    pn->Reserved = 0;
    return TRUE;
}

BOOL QueryThreadCycleTime(HANDLE h, PULONG64 cycles) {
    ThreadObj* t = resolve_thread(h);
    if (!t || !cycles) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    char path[64];
    snprintf(path, sizeof path, "/proc/self/task/%u/stat", t->tid);
    std::vector<std::string> f;
    if (!read_stat_fields(path, f) || f.size() < 13) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    // f[11]=utime, f[12]=stime (stat fields 14 and 15).
    unsigned long long ticks = strtoull(f[11].c_str(), nullptr, 10) + strtoull(f[12].c_str(), nullptr, 10);
    // ticks -> 100 ns units -> cycles at the estimated clock; diag-only, exactness is not required.
    *cycles = (PULONG64)cycles ? (ULONG64)((double)ticks * 10000000.0 / clk_tck() * cpu_mhz() * 1000.0) : 0;
    return TRUE;
}

BOOL GetProcessTimes(HANDLE proc, FILETIME* creation, FILETIME* exit_, FILETIME* kernel, FILETIME* user) {
    if (!is_process_handle(proc)) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    std::vector<std::string> f;
    if (!read_stat_fields("/proc/self/stat", f) || f.size() < 22) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    // f[11]=utime, f[12]=stime, f[19]=starttime (ticks since boot, CLOCK_BOOTTIME base).
    const long long hz = clk_tck();
    if (user) *user = LLToFileTime((long long)strtoull(f[11].c_str(), nullptr, 10) * 10000000ll / hz);
    if (kernel) *kernel = LLToFileTime((long long)strtoull(f[12].c_str(), nullptr, 10) * 10000000ll / hz);
    if (exit_) { exit_->dwLowDateTime = exit_->dwHighDateTime = 0; }   // still running
    if (creation) {
        timespec rt, bt;
        now_realtime(rt);
        clock_gettime(CLOCK_BOOTTIME, &bt);
        long long boot_100ns = FileTimeToLL(ts_to_filetime(rt)) - (long long)bt.tv_sec * 10000000ll - bt.tv_nsec / 100;
        *creation = LLToFileTime(boot_100ns + (long long)strtoull(f[19].c_str(), nullptr, 10) * 10000000ll / hz);
    }
    return TRUE;
}

// /proc/stat's aggregate "cpu " row: user nice system idle iowait irq softirq steal [guest guest_nice], USER_HZ units.
// Windows folds irq/softirq/steal into kernel time and reports idle+iowait as idle.
BOOL GetSystemTimes(FILETIME* idle, FILETIME* kernel, FILETIME* user) {
    std::ifstream in("/proc/stat");
    std::string tag;
    unsigned long long v[10] = {};
    if (!(in >> tag) || tag != "cpu") { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    for (int i = 0; i < 10; ++i) {
        if (!(in >> v[i])) { if (i < 5) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; } break; }
    }
    const long long hz = clk_tck();
    const long long sc = 10000000ll / (hz > 0 ? hz : 100);
    if (user) *user = LLToFileTime((long long)(v[0] + v[1]) * sc);
    if (kernel) *kernel = LLToFileTime((long long)(v[2] + v[6] + v[7]) * sc);
    if (idle) *idle = LLToFileTime((long long)(v[3] + v[4]) * sc);
    return TRUE;
}

// ============================================================================
// process creation: fork + exec
// ============================================================================
// The Windows shape is reproduced where the callers depend on it: the command line is split with the MSVC rules, a
// bare program name is searched in PATH, the parent validates the image and the working directory before forking so
// CreateProcessA can fail synchronously with the same error codes, SetEnvironmentVariableA's effect reaches the child
// (the child inherits the current environ), and CREATE_SUSPENDED holds the child at a pre-exec read() until
// ResumeThread closes the pipe. The status pipe only reports exec failures that the pre-flight could not see.
namespace {
// MSVC command-line rules (what CommandLineToArgvW documents): backslashes are literal, except directly before a
// quote where each pair yields one literal backslash and an odd run escapes the quote itself.
std::vector<std::string> split_cmdline(const char* line) {
    std::vector<std::string> out;
    std::string cur;
    bool in_quotes = false, started = false;
    const char* p = line;
    while (*p) {
        size_t bs = 0;
        while (p[bs] == '\\') ++bs;
        if (p[bs] == '"') {
            cur.append(bs / 2, '\\');
            if (bs & 1) cur.push_back('"');
            else in_quotes = !in_quotes;
            p += bs + 1;
            started = true;
            continue;
        }
        if (bs) { cur.append(bs, '\\'); p += bs; }   // literal run, no quote involved
        if (!*p) break;                              // trailing backslashes
        if (*p == ' ' || *p == '\t') {
            if (in_quotes) { cur.push_back(*p++); started = true; continue; }
            if (started) { out.push_back(cur); cur.clear(); started = false; }
            ++p;
            continue;
        }
        cur.push_back(*p++);
        started = true;
    }
    if (started) out.push_back(cur);
    return out;
}

// The image to exec: an absolute/relative path is used as given, anything else goes through PATH (Windows' rule).
// On failure a Win32 error code lands in `err`.
std::string resolve_exec(const std::string& spec, DWORD& err) {
    struct stat st;
    if (spec.find('/') != std::string::npos) {
        if (stat(spec.c_str(), &st) != 0) {
            err = (errno == ENOENT || errno == ENOTDIR) ? ERROR_FILE_NOT_FOUND : ERROR_PATH_NOT_FOUND;
            return {};
        }
        if (!S_ISREG(st.st_mode)) { err = ERROR_BAD_EXE_FORMAT; return {}; }
        if (access(spec.c_str(), X_OK) != 0) { err = errno == EACCES ? ERROR_ACCESS_DENIED : ERROR_BAD_EXE_FORMAT; return {}; }
        return spec;
    }
    const char* path = getenv("PATH");
    if (!path) path = "/bin:/usr/bin";
    std::string dir;
    const char* q = path;
    while (true) {
        const char* sep = strchr(q, ':');
        dir.assign(q, sep ? sep : q + strlen(q));
        if (!dir.empty()) {
            if (dir.back() != '/') dir.push_back('/');
            dir.append(spec);
            if (stat(dir.c_str(), &st) == 0 && S_ISREG(st.st_mode) && access(dir.c_str(), X_OK) == 0) return dir;
        }
        if (!sep) break;
        q = sep + 1;
    }
    err = ERROR_FILE_NOT_FOUND;
    return {};
}

// lpEnvironment in either layout: a double-NUL-terminated ANSI block, or the CREATE_UNICODE_ENVIRONMENT one (the
// utf16ish wchar_t the W callers use). A null lpEnvironment means "the current environ", which is what lets
// SetEnvironmentVariableA reach the child.
std::vector<std::string> build_env(const void* env, DWORD flags) {
    std::vector<std::string> out;
    if (!env) return out;
    if (flags & CREATE_UNICODE_ENVIRONMENT) {
        const wchar_t* w = (const wchar_t*)env;
        while (*w) {
            std::string s = utf16ish_to_utf8_path(w);
            if (s.empty()) break;
            out.push_back(s);
            size_t n = 0;
            while (w[n]) ++n;
            w += n + 1;
        }
    } else {
        const char* p = (const char*)env;
        while (*p) { out.emplace_back(p); p += strlen(p) + 1; }
    }
    return out;
}

// The pipe message a child sends when execve still fails after the pre-flight checks.
constexpr char kChildExecFail = 'E';

BOOL spawn_process(const std::string& exec_path, std::vector<std::string>& argv, const char* cwd, const char* cwd_c,
                   const std::vector<std::string>& env, DWORD flags, const STARTUPINFOA* si, PROCESS_INFORMATION* pi) {
    // Everything the child needs is built before the fork: after it, the child only runs syscalls.
    std::vector<char*> argvp, envp;
    for (auto& a : argv) argvp.push_back(const_cast<char*>(a.c_str()));
    argvp.push_back(nullptr);
    if (!env.empty()) {
        for (auto& e : env) envp.push_back(const_cast<char*>(e.c_str()));
        envp.push_back(nullptr);
    }
    const char* exec_c = exec_path.c_str();
    char** env_c = envp.empty() ? environ : envp.data();

    int status[2], resume[2];
    if (pipe2(status, O_CLOEXEC) != 0) { set_errno_win(ERROR_NOT_ENOUGH_MEMORY); return FALSE; }
    if ((flags & CREATE_SUSPENDED) && pipe2(resume, O_CLOEXEC) != 0) {
        ::close(status[0]);
        ::close(status[1]);
        set_errno_win(ERROR_NOT_ENOUGH_MEMORY);
        return FALSE;
    }

    // STARTF_USESTDHANDLES hands the child our FileObj descriptors on 0/1/2.
    int std_fds[3] = { -1, -1, -1 };
    bool use_std = si && (si->dwFlags & STARTF_USESTDHANDLES);
    if (use_std) {
        HANDLE hs[3] = { si->hStdInput, si->hStdOutput, si->hStdError };
        for (int i = 0; i < 3; ++i) std_fds[i] = file_obj_fd(hs[i]);
    }
    const BOOL suspended = (flags & CREATE_SUSPENDED) != 0;
    const int nice = nice_for_class(flags & (REALTIME_PRIORITY_CLASS | HIGH_PRIORITY_CLASS | ABOVE_NORMAL_PRIORITY_CLASS |
                                             NORMAL_PRIORITY_CLASS | BELOW_NORMAL_PRIORITY_CLASS | IDLE_PRIORITY_CLASS));
    const BOOL new_group = (flags & CREATE_NEW_PROCESS_GROUP) != 0;

    pid_t pid = fork();
    if (pid < 0) {
        ::close(status[0]);
        ::close(status[1]);
        if (suspended) { ::close(resume[0]); ::close(resume[1]); }
        set_errno_win(ERROR_NOT_ENOUGH_MEMORY);
        return FALSE;
    }
    if (pid == 0) {
        sigset_t clear;
        sigemptyset(&clear);
        pthread_sigmask(SIG_SETMASK, &clear, nullptr);   // the child starts with an unblocked mask
        if (nice) setpriority(PRIO_PROCESS, 0, nice);
        if (cwd_c && chdir(cwd_c) != 0) {
            int e = errno;
            char msg[5] = { kChildExecFail };
            memcpy(msg + 1, &e, sizeof e);
            ssize_t ignored = write(status[1], msg, sizeof msg);
            (void)ignored;
            _exit(127);
        }
        if (use_std)
            for (int i = 0; i < 3; ++i)
                if (std_fds[i] >= 0 && std_fds[i] != i) dup2(std_fds[i], i);
        if (new_group) setpgid(0, 0);
        if (suspended) {
            ::close(resume[1]);   // our copy of the parent's end: without this the read could never see EOF
            char go = 0;
            if (read(resume[0], &go, 1) <= 0) _exit(127);   // cancelled: never run the image
        }
        ::close(status[0]);
        execve(exec_c, argvp.data(), (char**)env_c);
        int e = errno;
        char msg[5] = { kChildExecFail };
        memcpy(msg + 1, &e, sizeof e);
        ssize_t ignored = write(status[1], msg, sizeof msg);
        (void)ignored;
        _exit(127);   // never exit(): atfork handlers would run on a half-created process
    }

    if (new_group) setpgid(pid, pid);   // also from the parent, so it is set even if the child races ahead
    ::close(status[1]);                 // our copy of the write end: while we held it, read() could not see EOF
    if (suspended) ::close(resume[0]);
    int err = 0;
    if (!suspended) {
        // The exec is either finished (EOF: the child's CLOEXEC copy of the write end closed at execve) or broken.
        char msg[5] = {};
        ssize_t n;
        do { n = read(status[0], msg, sizeof msg); } while (n == -1 && errno == EINTR);
        if (n >= (ssize_t)sizeof msg && msg[0] == kChildExecFail) memcpy(&err, msg + 1, sizeof err);
    }
    ::close(status[0]);

    if (err) {
        if (suspended) ::close(resume[1]);
        int st = 0;
        while (waitpid(pid, &st, 0) == -1 && errno == EINTR) {}   // the child is already on its way out
        switch (err) {
        case ENOENT:   set_errno_win(ERROR_FILE_NOT_FOUND); break;
        case ENOTDIR:  set_errno_win(ERROR_PATH_NOT_FOUND); break;
        case EACCES:   set_errno_win(ERROR_ACCESS_DENIED); break;
        case ENOEXEC:  set_errno_win(ERROR_BAD_EXE_FORMAT); break;
        case ENOMEM:   set_errno_win(ERROR_NOT_ENOUGH_MEMORY); break;
        default:       set_errno_win(ERROR_BAD_EXE_FORMAT); break;
        }
        return FALSE;
    }

    std::lock_guard<std::mutex> lk(ws().m);
    process_sweep_locked();
    ProcessObj* p = new ProcessObj;
    p->pid = pid;
    p->refs = 2;   // hProcess and hThread
    p->resume_wfd = suspended ? resume[1] : -1;
    procs().emplace(pid, p);
    pi->hProcess = Tag(p, kHdProcess);
    pi->hThread = Tag(p, kHdProcess);   // one object: its "thread" is the process itself
    pi->dwProcessId = (DWORD)pid;
    pi->dwThreadId = (DWORD)pid;
    return TRUE;
}
}  // namespace

BOOL CreateProcessA(const char* app, char* cmdline, void*, void*, BOOL inherit, DWORD flags, const void* env,
                    const char* cwd, STARTUPINFOA* si, PROCESS_INFORMATION* pi) {
    if (!pi) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    memset(pi, 0, sizeof *pi);
    std::vector<std::string> argv;
    if (cmdline && *cmdline) argv = split_cmdline(cmdline);
    if (argv.empty() && app && *app) argv.push_back(app);
    if (argv.empty()) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    // lpApplicationName picks the image, argv[0] only names it (the way MSVC treats both when they differ).
    std::string spec = (app && *app) ? app : argv[0];
    DWORD err = 0;
    std::string exec_path = resolve_exec(spec, err);
    if (exec_path.empty()) { set_errno_win(err); return FALSE; }
    if (cwd && *cwd) {
        struct stat st;
        if (stat(cwd, &st) != 0) { set_errno_win(errno == ENOENT || errno == ENOTDIR ? ERROR_FILE_NOT_FOUND : ERROR_PATH_NOT_FOUND); return FALSE; }
        if (!S_ISDIR(st.st_mode)) { set_errno_win(ERROR_PATH_NOT_FOUND); return FALSE; }
    }
    std::vector<std::string> envv = build_env(env, flags);
    return spawn_process(exec_path, argv, cwd, cwd && *cwd ? cwd : nullptr, envv, flags, si, pi);
}

BOOL CreateProcessW(const wchar_t* app, wchar_t* cmdline, void* proc_sa, void* thread_sa, BOOL inherit, DWORD flags,
                    const void* env, const wchar_t* cwd, STARTUPINFOW* si, PROCESS_INFORMATION* pi) {
    std::string a = app ? utf16ish_to_utf8_path(app) : std::string();
    std::string c = cmdline ? utf16ish_to_utf8_path(cmdline) : std::string();
    std::string d = cwd ? utf16ish_to_utf8_path(cwd) : std::string();
    STARTUPINFOA sa {};
    if (si) {
        sa.cb = si->cb;
        sa.dwFlags = si->dwFlags;
        sa.wShowWindow = si->wShowWindow;
        sa.hStdInput = si->hStdInput;
        sa.hStdOutput = si->hStdOutput;
        sa.hStdError = si->hStdError;
    }
    // A W command line needs a mutable char buffer for the ANSI path's signature; the split does not modify it.
    std::vector<char> buf(c.begin(), c.end());
    buf.push_back('\0');
    return CreateProcessA(a.empty() ? nullptr : a.c_str(), buf.data(), proc_sa, thread_sa, inherit, flags, env,
                          d.empty() ? nullptr : d.c_str(), si ? &sa : nullptr, pi);
}

// ============================================================================
// job objects
// ============================================================================
HANDLE CreateJobObjectA(void*, const char*) { return Tag(new JobObj, kHdJob); }
HANDLE CreateJobObjectW(void* sec, const wchar_t*) { return CreateJobObjectA(sec, nullptr); }

BOOL SetInformationJobObject(HANDLE job, DWORD info_class, const void* info, DWORD len) {
    JobObj* j = Untag<JobObj>(job, kHdJob);
    if (!j) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    if (info_class != JobObjectExtendedLimitInformation || !info || len < sizeof(JOBOBJECT_EXTENDED_LIMIT_INFORMATION)) {
        set_errno_win(ERROR_BAD_LENGTH);
        return FALSE;
    }
    const auto* lim = (const JOBOBJECT_EXTENDED_LIMIT_INFORMATION*)info;
    std::lock_guard<std::mutex> lk(ws().m);
    j->limit_flags = lim->BasicLimitInformation.LimitFlags;
    j->kill_on_close = (j->limit_flags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE) != 0;
    return TRUE;
}

BOOL QueryInformationJobObject(HANDLE job, DWORD info_class, void* info, DWORD len, DWORD* return_len) {
    JobObj* j = Untag<JobObj>(job, kHdJob);
    if (!j || !info) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    if (info_class != JobObjectExtendedLimitInformation || len < sizeof(JOBOBJECT_EXTENDED_LIMIT_INFORMATION)) {
        set_errno_win(ERROR_BAD_LENGTH);
        return FALSE;
    }
    std::lock_guard<std::mutex> lk(ws().m);
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION out {};
    out.BasicLimitInformation.LimitFlags = j->limit_flags;
    out.BasicLimitInformation.ActiveProcessLimit = (DWORD)j->members.size();
    memcpy(info, &out, sizeof out);
    if (return_len) *return_len = (DWORD)sizeof out;
    return TRUE;
}

BOOL AssignProcessToJobObject(HANDLE job, HANDLE proc) {
    JobObj* j = Untag<JobObj>(job, kHdJob);
    ProcessObj* p = Untag<ProcessObj>(proc, kHdProcess);
    if (!j || !p) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    std::lock_guard<std::mutex> lk(ws().m);
    process_reap_locked(p);
    if (p->exited) { set_errno_win(ERROR_ACCESS_DENIED); return FALSE; }
    if (p->job && p->job != j) { set_errno_win(ERROR_ACCESS_DENIED); return FALSE; }   // already in a job, as on Windows
    if (!p->job) {
        p->job = j;
        j->members.push_back(p);
        p->refs++;   // the job outlives the test's process/thread handles
    }
    return TRUE;
}

namespace {
// Ends every member and releases the job's references; used by both TerminateJobObject and the KILL_ON_JOB_CLOSE close.
void job_end_members_locked(JobObj* j, UINT code, bool kill_members) {
    std::vector<ProcessObj*> members;
    members.swap(j->members);
    for (ProcessObj* p : members) {
        p->job = nullptr;
        if (kill_members && !p->exited && !p->self && !p->probe) {
            kill(p->pid, SIGKILL);
            int st = 0;
            while (waitpid(p->pid, &st, 0) == -1 && errno == EINTR) {}
            p->exited = true;
            p->exit_code = (DWORD)code;
            if (p->resume_wfd >= 0) { ::close(p->resume_wfd); p->resume_wfd = -1; }
        }
        process_release_locked(p);
    }
    notify_all_locked();
}

BOOL terminate_job(HANDLE job, UINT code, bool kill_members) {
    JobObj* j = Untag<JobObj>(job, kHdJob);
    if (!j) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    std::lock_guard<std::mutex> lk(ws().m);
    job_end_members_locked(j, code, kill_members);
    delete j;
    return TRUE;
}

// CloseHandle arm for kHdProcess (refcounted hProcess/hThread pair).
bool close_process_handle(void* h) {
    ProcessObj* p = Untag<ProcessObj>(h, kHdProcess);
    if (!p) return false;
    std::lock_guard<std::mutex> lk(ws().m);
    process_reap_locked(p);
    process_release_locked(p);
    process_sweep_locked();
    return true;
}
bool close_job_obj(void* h) {
    JobObj* j = Untag<JobObj>(h, kHdJob);
    if (!j) return false;
    return terminate_job(h, (UINT)-1, j->kill_on_close) == TRUE;
}
}  // namespace

BOOL TerminateJobObject(HANDLE job, UINT code) { return terminate_job(job, code, true); }

BOOL SetProcessAffinityMask(HANDLE proc, KAFFINITY mask) {
    if (!mask) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    cpu_set_t set {};
    for (int c = 0; c < CPU_SETSIZE && c < 64; ++c)
        if (mask & ((KAFFINITY)1 << c)) CPU_SET(c, &set);
    pid_t pid = 0;   // 0 = this process
    if (is_process_handle(proc)) pid = 0;
    else if (ProcessObj* p = Untag<ProcessObj>(proc, kHdProcess)) pid = p->pid;
    else { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    if (sched_setaffinity(pid, sizeof set, &set) != 0) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    return TRUE;
}

BOOL GetThreadTimes(HANDLE h, FILETIME* creation, FILETIME* exit_, FILETIME* kernel, FILETIME* user) {
    ThreadObj* t = resolve_thread(h);
    if (!t) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    char path[64];
    snprintf(path, sizeof path, "/proc/self/task/%u/stat", t->tid);
    std::vector<std::string> f;
    if (!read_stat_fields(path, f) || f.size() < 22) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    const long long hz = clk_tck();
    if (user) *user = LLToFileTime((long long)strtoull(f[11].c_str(), nullptr, 10) * 10000000ll / hz);
    if (kernel) *kernel = LLToFileTime((long long)strtoull(f[12].c_str(), nullptr, 10) * 10000000ll / hz);
    if (exit_) { exit_->dwLowDateTime = exit_->dwHighDateTime = 0; }
    if (creation) {
        timespec rt, bt;
        now_realtime(rt);
        clock_gettime(CLOCK_BOOTTIME, &bt);
        long long boot_100ns = FileTimeToLL(ts_to_filetime(rt)) - (long long)bt.tv_sec * 10000000ll - bt.tv_nsec / 100;
        *creation = LLToFileTime(boot_100ns + (long long)strtoull(f[19].c_str(), nullptr, 10) * 10000000ll / hz);
    }
    return TRUE;
}

// Non-faulting address-space access: process_vm_readv/writev answer EFAULT instead of raising, and the maps walk
// answers the IsBad* probes (a write probe through vm_writev would corrupt the target).
SIZE_T ReadProcessMemory(HANDLE proc, const void* addr, void* out, SIZE_T size, SIZE_T* read_out) {
    if (!is_process_handle(proc)) { set_errno_win(ERROR_INVALID_HANDLE); return 0; }
    struct iovec local { out, size };
    struct iovec remote { (void*)addr, size };
    ssize_t n = process_vm_readv((pid_t)getpid(), &local, 1, &remote, 1, 0);
    if (read_out) *read_out = n > 0 ? (SIZE_T)n : 0;
    if (n < 0) { set_errno_win(ERROR_INVALID_PARAMETER); return 0; }   // EFAULT: bad range, like Windows reporting FALSE
    return (SIZE_T)n;
}

SIZE_T WriteProcessMemory(HANDLE proc, void* addr, const void* in, SIZE_T size, SIZE_T* written) {
    if (!is_process_handle(proc)) { set_errno_win(ERROR_INVALID_HANDLE); return 0; }
    struct iovec local { (void*)in, size };
    struct iovec remote { addr, size };
    ssize_t n = process_vm_writev((pid_t)getpid(), &local, 1, &remote, 1, 0);
    if (written) *written = n > 0 ? (SIZE_T)n : 0;
    if (n < 0) { set_errno_win(ERROR_INVALID_PARAMETER); return 0; }
    return (SIZE_T)n;
}

namespace {
// Is the whole [addr, addr+size) range covered by mappings with the wanted permissions? (Ranges may span rows.)
bool range_mapped(const void* addr, SIZE_T size, bool want_write) {
    if (!addr) return false;
    uintptr_t lo = (uintptr_t)addr, hi = lo + (size ? size : 1);
    FILE* f = fopen("/proc/self/maps", "re");
    if (!f) return false;
    bool ok = false;
    char line[512];
    while (fgets(line, sizeof line, f)) {
        unsigned long a = 0, b = 0;
        char perms[8] = { 0 };
        if (sscanf(line, "%lx-%lx %7s", &a, &b, perms) != 3) continue;
        if ((uintptr_t)b <= lo || (uintptr_t)a >= hi) continue;
        if (perms[0] != 'r' || (want_write && perms[1] != 'w')) continue;
        if ((uintptr_t)a <= lo) lo = (std::min)(lo, (uintptr_t)b);
        if (lo >= hi) { ok = true; break; }
    }
    fclose(f);
    return ok;
}
}  // namespace

BOOL IsBadReadPtr(const void* addr, SIZE_T size) { return range_mapped(addr, size, false) ? FALSE : TRUE; }
BOOL IsBadWritePtr(void* addr, SIZE_T size) { return range_mapped(addr, size, true) ? FALSE : TRUE; }

// ============================================================================
// timing
// ============================================================================
namespace wc {
long long now_ns_mono() {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long long)ts.tv_sec * 1000000000ll + ts.tv_nsec;
}
}  // namespace wc

BOOL QueryPerformanceCounter(LARGE_INTEGER* out) {
    if (!out) return FALSE;
    out->QuadPart = now_ns_mono();
    return TRUE;
}
BOOL QueryPerformanceFrequency(LARGE_INTEGER* out) {
    if (!out) return FALSE;
    out->QuadPart = 1000000000ll;
    return TRUE;
}
ULONGLONG GetTickCount64() { return (ULONGLONG)(now_ns_mono() / 1000000ll); }
VOID Sleep(DWORD ms) {
    if (ms == 0) { sched_yield(); return; }
    struct timespec ts { ms / 1000, (long)(ms % 1000) * 1000000L };
    while (nanosleep(&ts, &ts) == -1 && errno == EINTR) {}
}
VOID SleepEx(DWORD ms, BOOL) { Sleep(ms); }
BOOL timeBeginPeriod(UINT) { return TRUE; }
BOOL timeEndPeriod(UINT) { return TRUE; }

static void timespec_to_systemtime(const struct timespec& ts, SYSTEMTIME* st, bool local) {
    struct tm tmv;
    if (local) localtime_r(&ts.tv_sec, &tmv);
    else gmtime_r(&ts.tv_sec, &tmv);
    st->wYear = (WORD)(tmv.tm_year + 1900);
    st->wMonth = (WORD)(tmv.tm_mon + 1);
    st->wDayOfWeek = (WORD)tmv.tm_wday;
    st->wDay = (WORD)tmv.tm_mday;
    st->wHour = (WORD)tmv.tm_hour;
    st->wMinute = (WORD)tmv.tm_min;
    st->wSecond = (WORD)tmv.tm_sec;
    st->wMilliseconds = (WORD)(ts.tv_nsec / 1000000);
}
void GetSystemTime(SYSTEMTIME* st) {
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    timespec_to_systemtime(ts, st, false);
}
void GetLocalTime(SYSTEMTIME* st) {
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    timespec_to_systemtime(ts, st, true);
}
static FILETIME timespec_to_filetime(const struct timespec& ts) { return ts_to_filetime(ts); }
void GetSystemTimeAsFileTime(FILETIME* ft) {
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    *ft = timespec_to_filetime(ts);
}
void GetSystemTimePreciseAsFileTime(FILETIME* ft) {
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);   // CLOCK_REALTIME is ns-precise on Linux; this is the precise variant
    *ft = timespec_to_filetime(ts);
}
// days from 1970-01-01 (civil algorithm, Howard Hinnant).
static int64_t days_from_civil(int64_t y, unsigned m, unsigned d) {
    y -= m <= 2;
    const int64_t era = (y >= 0 ? y : y - 399) / 400;
    const unsigned yoe = (unsigned)(y - era * 400);
    const unsigned doy = (153 * (m + (m > 2 ? -3 : 9)) + 2) / 5 + d - 1;
    const unsigned doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    return era * 146097 + (int64_t)doe - 719468;
}
static const int64_t kWinEpochDays = 134777;   // 1601-01-01 from 1970-01-01 in days
BOOL SystemTimeToFileTime(const SYSTEMTIME* st, FILETIME* ft) {
    int64_t days = days_from_civil(st->wYear, st->wMonth, st->wDay);
    int64_t t100 = ((days + kWinEpochDays) * 86400 + st->wHour * 3600 + st->wMinute * 60 + st->wSecond) * 10000000ll +
                   st->wMilliseconds * 10000ll;
    ft->dwLowDateTime = (DWORD)(t100 & 0xFFFFFFFFu);
    ft->dwHighDateTime = (DWORD)(t100 >> 32);
    return TRUE;
}
BOOL FileTimeToSystemTime(const FILETIME* ft, SYSTEMTIME* st) {
    int64_t t100 = ((int64_t)ft->dwHighDateTime << 32) | ft->dwLowDateTime;
    int64_t secs = t100 / 10000000ll;
    st->wMilliseconds = (WORD)((t100 / 10000ll) % 1000);
    st->wSecond = (WORD)((secs / 1) % 60);
    st->wMinute = (WORD)((secs / 60) % 60);
    st->wHour = (WORD)((secs / 3600) % 24);
    int64_t days = secs / 86400 - kWinEpochDays;
    // civil_from_days (inverse of the above).
    days += 719468;
    const int64_t era = (days >= 0 ? days : days - 146096) / 146097;
    const unsigned doe = (unsigned)(days - era * 146097);
    const unsigned yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    const int64_t y = (int64_t)yoe + era * 400;
    const unsigned doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    const unsigned mp = (5 * doy + 2) / 153;
    st->wDay = (WORD)(doy - (153 * mp + 2) / 5 + 1);
    st->wMonth = (WORD)(mp + (mp < 10 ? 3 : -9));
    st->wYear = (WORD)(y + (st->wMonth <= 2));
    struct tm tmv {};
    tmv.tm_year = st->wYear - 1900;
    tmv.tm_mon = st->wMonth - 1;
    tmv.tm_mday = st->wDay;
    time_t tt = timegm(&tmv);
    st->wDayOfWeek = (tt == (time_t)-1) ? 0 : (WORD)(gmtime(&tt)->tm_wday);
    return TRUE;
}
FILETIME LLToFileTime(LONGLONG v) {
    FILETIME ft;
    ft.dwLowDateTime = (DWORD)(v & 0xFFFFFFFFu);
    ft.dwHighDateTime = (DWORD)(v >> 32);
    return ft;
}

// ---- time zones: emulate the Win32 tz APIs on top of the C library (host TZ rules) ------------------------------------
namespace {
std::string wide_key_from_localtime() {
    char buf[512] = { 0 };
    ssize_t n = readlink("/etc/localtime", buf, sizeof buf - 1);
    std::string p;
    if (n > 0) {
        p = buf;
        auto pos = p.find("zoneinfo/");
        if (pos != std::string::npos) p = p.substr(pos + 9);
    }
    if (p.empty()) {
        FILE* f = fopen("/etc/timezone", "r");
        if (f) {
            if (fgets(buf, sizeof buf, f)) p = buf;
            fclose(f);
            while (!p.empty() && (p.back() == '\n' || p.back() == '\r')) p.pop_back();
        }
    }
    return p;
}
// Scan a year for DST transitions using localtime (day coarse, hour fine via bisection), then fill tzi Windows-style.
void scan_year(int year, TIME_ZONE_INFORMATION* tzi) {
    struct tm y0_tm {};
    y0_tm.tm_year = year - 1900;
    y0_tm.tm_mon = 0;
    y0_tm.tm_mday = 1;
    time_t y0 = timegm(&y0_tm);
    auto offset_at = [&](time_t t, int* gmtoff, bool* dst, std::string* abbr) {
        struct tm tmv;
        localtime_r(&t, &tmv);
        *dst = tmv.tm_isdst > 0;
        *gmtoff = (int)tmv.tm_gmtoff;
        char ab[16] = { 0 };
        strftime(ab, sizeof ab, "%Z", &tmv);
        abbr->assign(ab);
    };
    int std_off = 0, dst_off = 0;
    std::string std_name, dst_name;
    {
        int off; bool dst; std::string ab;
        time_t probe = y0 + 12 * 3600;
        offset_at(probe, &off, &dst, &ab);
        std_off = off; std_name = ab;
        dst_off = off; dst_name = ab;
    }
    time_t trans_start = 0, trans_end = 0;
    time_t prev = y0;
    int prev_off = 0; bool prev_dst = false; std::string prev_ab;
    offset_at(prev, &prev_off, &prev_dst, &prev_ab);
    std_off = prev_off; std_name = prev_ab;
    for (time_t t = prev; t < y0 + 366 * 86400; t += 86400) {
        int off; bool dst; std::string ab;
        offset_at(t, &off, &dst, &ab);
        if (off != prev_off) {
            // transition in (prev, t]: bisect to the second.
            time_t lo = prev, hi = t;
            while (hi - lo > 1) {
                time_t mid = lo + (hi - lo) / 2;
                int mo; bool md; std::string ma;
                offset_at(mid, &mo, &md, &ma);
                if (mo == prev_off) lo = mid; else hi = mid;
            }
            int off2; bool dst2; std::string ab2;
            offset_at(hi, &off2, &dst2, &ab2);
            if (dst2) { trans_start = hi; std_off = prev_off; std_name = prev_ab; dst_off = off2; dst_name = ab2; }
            else { trans_end = hi; }
        }
        prev = t;
        prev_off = off; prev_dst = dst; prev_ab = ab;
    }
    tzi->Bias = -std_off / 60;
    tzi->StandardBias = 0;
    tzi->DaylightBias = (dst_off - std_off) / 60;
    auto fill_abbr = [](wchar_t* dst, const std::string& s) {
        int i = 0;
        for (; i < 31 && s[i]; ++i) dst[i] = (wchar_t)(unsigned char)s[i];
        dst[i] = 0;
    };
    fill_abbr(tzi->StandardName, std_name.empty() ? "STD" : std_name);
    fill_abbr(tzi->DaylightName, dst_name.empty() ? "DST" : dst_name);
    auto to_rule = [&](time_t inst, SYSTEMTIME* out) {
        if (inst == 0) { memset(out, 0, sizeof *out); return; }
        struct tm tmv;
        localtime_r(&inst, &tmv);
        out->wYear = 0;   // month-relative recurring rule (Windows convention)
        out->wMonth = (WORD)(tmv.tm_mon + 1);
        out->wDayOfWeek = (WORD)tmv.tm_wday;
        out->wDay = (WORD)((tmv.tm_mday - 1) / 7 + 1);
        out->wHour = (WORD)tmv.tm_hour;
        out->wMinute = (WORD)tmv.tm_min;
        out->wSecond = (WORD)tmv.tm_sec;
        out->wMilliseconds = 0;
    };
    to_rule(trans_start, &tzi->DaylightDate);
    to_rule(trans_end, &tzi->StandardDate);
}
}  // namespace

DWORD GetDynamicTimeZoneInformation(DYNAMIC_TIME_ZONE_INFORMATION* tzi) {
    if (!tzi) return TIME_ZONE_ID_INVALID;
    memset(tzi, 0, sizeof *tzi);
    TIME_ZONE_INFORMATION& base = *reinterpret_cast<TIME_ZONE_INFORMATION*>(tzi);
    time_t nowt = time(nullptr);
    struct tm tmv;
    localtime_r(&nowt, &tmv);
    scan_year(tmv.tm_year + 1900, &base);
    std::string key = wide_key_from_localtime();
    if (key.empty()) key = "UTC";
    for (size_t i = 0; i < key.size() && i < MAX_TIME_ZONE_NAME_LEN - 1; ++i)
        tzi->TimeZoneKeyName[i] = (wchar_t)(unsigned char)key[i];
    tzi->TimeZoneKeyName[std::min<size_t>(key.size(), MAX_TIME_ZONE_NAME_LEN - 1)] = 0;
    return tmv.tm_isdst > 0 ? TIME_ZONE_ID_DAYLIGHT : TIME_ZONE_ID_STANDARD;
}

BOOL GetTimeZoneInformationForYear(WORD year, DYNAMIC_TIME_ZONE_INFORMATION*, TIME_ZONE_INFORMATION* tzi) {
    if (!tzi || year < 1601 || year > 3000) return FALSE;
    memset(tzi, 0, sizeof *tzi);
    scan_year((int)year, tzi);
    return TRUE;
}

// ============================================================================
// modules / dlopen
// ============================================================================
namespace {
std::string utf16ish_to_utf8_path(const wchar_t* w) {
    std::string s;
    if (!w) return s;
    char utf8[4];
    for (const wchar_t* p = w; *p; ++p) {
        uint32_t c = (uint32_t)*p;
        if (c < 0x80) { s.push_back((char)c); continue; }
        // encode UTF-8 from UTF-32
        int n = 0;
        if (c < 0x800) { utf8[n++] = (char)(0xC0 | (c >> 6)); utf8[n++] = (char)(0x80 | (c & 0x3F)); }
        else if (c < 0x10000) { utf8[n++] = (char)(0xE0 | (c >> 12)); utf8[n++] = (char)(0x80 | ((c >> 6) & 0x3F)); utf8[n++] = (char)(0x80 | (c & 0x3F)); }
        else { utf8[n++] = (char)(0xF0 | (c >> 18)); utf8[n++] = (char)(0x80 | ((c >> 12) & 0x3F)); utf8[n++] = (char)(0x80 | ((c >> 6) & 0x3F)); utf8[n++] = (char)(0x80 | (c & 0x3F)); }
        s.append(utf8, n);
    }
    for (char& ch : s) if (ch == '\\') ch = '/';
    return s;
}

// ntdll.dll pseudo-module: starvation_guard.cpp pulls NtQuerySystemInformation through
// GetModuleHandleA("ntdll.dll") + GetProcAddress. The marker object doubles as the HMODULE so it can never be
// confused with a dlopen handle or a load base, and FreeLibrary refuses it.
char g_ntdll_marker[16];
HMODULE ntdll_handle() { return (HMODULE)g_ntdll_marker; }
bool is_ntdll_handle(HMODULE m) { return m == (HMODULE)g_ntdll_marker; }

// kernel32.dll / kernelbase.dll pseudo-module: GetModuleHandleA + GetProcAddress("Sleep") style probes resolve to
// the shim's own implementations. Like ntdll's, the marker object doubles as the HMODULE.
char g_kernel32_marker[16];
HMODULE kernel32_handle() { return (HMODULE)g_kernel32_marker; }
bool is_kernel32_handle(HMODULE m) { return m == (HMODULE)g_kernel32_marker; }

// The load base of the main executable: what (HMODULE) nullptr means. dladdr of any shim function reports it, the
// same reference diag/symbols.cpp uses for its rvas, so module handles, exe_base() and symbol offsets all agree.
void* exe_load_base() {
    static void* cached = [] {
        Dl_info di;
        if (dladdr(reinterpret_cast<const void*>(&QueryPerformanceCounter), &di) && di.dli_fbase)
            return di.dli_fbase;
        return (void*)nullptr;
    }();
    return cached;
}

// Addresses of the shim functions a GetProcAddress on the kernel32 pseudo-module can hand out. Recording them lets
// diag/symbols.cpp name the pseudo-module for a frame instead of attributing a shim implementation to a nearby
// symbol of the exe (Windows reports those addresses inside kernel32.dll/kernelbase.dll, never in the exe's map).
void* shim_fn_addr(const char* name) {
    if (!strcmp(name, "Sleep")) return (void*)&Sleep;
    if (!strcmp(name, "SleepEx")) return (void*)&SleepEx;
    if (!strcmp(name, "GetTickCount64")) return (void*)&GetTickCount64;
    if (!strcmp(name, "QueryPerformanceCounter")) return (void*)&QueryPerformanceCounter;
    if (!strcmp(name, "QueryPerformanceFrequency")) return (void*)&QueryPerformanceFrequency;
    if (!strcmp(name, "GetCurrentThreadId")) return (void*)&GetCurrentThreadId;
    return nullptr;
}
}  // namespace

// Windows module name (lower case) for an address that is one of the shim's own functions, else nullptr.
const char* win_compat_shim_function(uint64_t addr) {
    static const struct { void* fn; const char* name; } kFns[] = {
        {(void*)&Sleep, "Sleep"},
        {(void*)&SleepEx, "SleepEx"},
        {(void*)&GetTickCount64, "GetTickCount64"},
        {(void*)&QueryPerformanceCounter, "QueryPerformanceCounter"},
        {(void*)&QueryPerformanceFrequency, "QueryPerformanceFrequency"},
        {(void*)&GetCurrentThreadId, "GetCurrentThreadId"},
    };
    for (const auto& f : kFns)
        if (addr == (uint64_t)(uintptr_t)f.fn) {
            if (f.name[0] == 'G' || f.name[0] == 'Q') return "kernel32.dll";
            return "kernelbase.dll";   // Windows keeps the Sleep pair in kernelbase
        }
    return nullptr;
}

namespace {

const char* exe_path_cached() {
    static char exe_path[4096];
    static bool have = false;
    if (!have) {
        ssize_t n = readlink("/proc/self/exe", exe_path, sizeof exe_path - 1);
        exe_path[n > 0 ? n : 0] = 0;
        have = true;
    }
    return exe_path;
}
}  // namespace

HMODULE LoadLibraryExW(const wchar_t* name, HANDLE, DWORD) {
    std::string base = utf16ish_to_utf8_path(name);
    if (base.empty()) { set_errno_win(ERROR_INVALID_PARAMETER); return nullptr; }
    std::vector<std::string> tries;
    std::string noext = base;
    auto cut_ext = [&] {
        auto dot = noext.rfind('.');
        auto slash = noext.find_last_of("/\\");
        if (dot != std::string::npos && (slash == std::string::npos || dot > slash)) noext = noext.substr(0, dot);
    };
    cut_ext();
    bool has_dir = base.find('/') != std::string::npos;
    if (has_dir) {
        tries.push_back(base);                              // libfoo.so as given
        tries.push_back(noext + ".so");                     // strip .dll -> .so
        std::string dir = noext.substr(0, noext.find_last_of('/') + 1);
        std::string stem = noext.substr(noext.find_last_of('/') + 1);
        tries.push_back(dir + "lib" + stem + ".so");        // lib prefix variant
    } else {
        tries.push_back("lib" + noext + ".so");
        tries.push_back(noext + ".so");
        tries.push_back("./lib" + noext + ".so");
        tries.push_back("./" + noext + ".so");
        tries.push_back(base);
    }
    for (const std::string& t : tries) {
        void* h = dlopen(t.c_str(), RTLD_NOW | RTLD_GLOBAL);
        if (h) return h;
    }
    set_errno_win(ERROR_MOD_NOT_FOUND);
    return nullptr;
}
HMODULE LoadLibraryW(const wchar_t* name) { return LoadLibraryExW(name, nullptr, 0); }
HMODULE LoadLibraryA(const char* name) {
    int n = MultiByteToWideChar(CP_UTF8, 0, name, -1, nullptr, 0);
    if (n <= 0) return nullptr;
    std::vector<wchar_t> w((size_t)n);
    MultiByteToWideChar(CP_UTF8, 0, name, -1, w.data(), n);
    return LoadLibraryExW(w.data(), nullptr, 0);
}
FARPROC GetProcAddress(HMODULE m, const char* name) {
    if (!m || !name) return nullptr;
    if (is_ntdll_handle(m)) {
        if (strcmp(name, "NtQuerySystemInformation") == 0) return (FARPROC)&NtQuerySystemInformation;
        set_errno_win(ERROR_PROC_NOT_FOUND);
        return nullptr;
    }
    if (is_kernel32_handle(m)) {
        if (void* fn = shim_fn_addr(name)) return (FARPROC)fn;
        set_errno_win(ERROR_PROC_NOT_FOUND);
        return nullptr;
    }
    return (FARPROC)dlsym(m, name);
}
BOOL FreeLibrary(HMODULE m) {
    if (!m) return FALSE;
    if (is_ntdll_handle(m) || is_kernel32_handle(m)) return TRUE;   // pseudo-modules: nothing to unload
    return dlclose(m) == 0 ? TRUE : FALSE;
}
HMODULE GetModuleHandleA(const char* name) {
    // nxrt asks for already-loaded modules (xinput1_3.dll probes): find the loaded object whose base name matches the
    // stem, case-insensitively, ignoring lib prefix and .dll/.so suffix.
    if (!name) return (HMODULE)exe_load_base();   // main executable: its load base, like Windows
    std::string stem = name;
    auto dot = stem.rfind('.');
    if (dot != std::string::npos) stem = stem.substr(0, dot);
    std::transform(stem.begin(), stem.end(), stem.begin(), ::tolower);
    auto slash = stem.find_last_of('/');
    if (slash != std::string::npos) stem = stem.substr(slash + 1);
    if (stem == "ntdll") return ntdll_handle();   // shim-provided pseudo-modules
    if (stem == "kernel32" || stem == "kernelbase") return kernel32_handle();
    struct Walk { std::string stem; void* found = nullptr; };
    Walk walk { stem, nullptr };
    auto cb = +[](struct dl_phdr_info* info, size_t, void* data) -> int {
        Walk* w = (Walk*)data;
        std::string fn = info->dlpi_name ? info->dlpi_name : "";
        std::transform(fn.begin(), fn.end(), fn.begin(), ::tolower);
        auto slash = fn.find_last_of('/');
        std::string base = slash == std::string::npos ? fn : fn.substr(slash + 1);
        if (base.rfind("lib", 0) == 0) base = base.substr(3);
        auto d = base.find('.');
        if (d != std::string::npos) base = base.substr(0, d);
        if (base == w->stem) { w->found = (void*)(uintptr_t)info->dlpi_addr; return 1; }   // stop walking
        return 0;   // keep walking
    };
    dl_iterate_phdr(cb, &walk);
    return (HMODULE)walk.found;
}
HMODULE GetModuleHandleW(const wchar_t* name) {
    std::string s = utf16ish_to_utf8_path(name);
    return GetModuleHandleA(s.c_str());
}
namespace {
// [lo, hi) span of a loaded object's PT_LOAD segments (bias applied).
bool module_range(const struct dl_phdr_info* info, uintptr_t& lo, uintptr_t& hi) {
    lo = ~(uintptr_t)0; hi = 0;
    for (int i = 0; i < info->dlpi_phnum; ++i) {
        const ElfW(Phdr)& ph = info->dlpi_phdr[i];
        if (ph.p_type != PT_LOAD) continue;
        uintptr_t a = (uintptr_t)info->dlpi_addr + (uintptr_t)ph.p_vaddr;
        if (a < lo) lo = a;
        if (a + ph.p_memsz > hi) hi = a + ph.p_memsz;
    }
    return lo < hi;
}
}  // namespace

BOOL GetModuleHandleExA(DWORD flags, const char* name_or_addr, HMODULE* out) {
    if (!out) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    if (flags & GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS) {
        // diag/symbols.cpp: map a host address back to the module that contains it. The handle scheme matches
        // GetModuleHandleA: load base for every object, main executable included.
        uintptr_t addr = (uintptr_t)(const void*)name_or_addr;
        struct Walk { uintptr_t addr; HMODULE found = nullptr; };
        Walk walk { addr, nullptr };
        auto cb = +[](struct dl_phdr_info* info, size_t, void* data) -> int {
            Walk* w = (Walk*)data;
            uintptr_t lo = 0, hi = 0;
            if (!module_range(info, lo, hi) || w->addr < lo || w->addr >= hi) return 0;   // keep walking
            bool main_map = !info->dlpi_name || !*info->dlpi_name;
            w->found = main_map ? (HMODULE)exe_load_base() : (HMODULE)(uintptr_t)info->dlpi_addr;
            return 1;   // stop walking
        };
        dl_iterate_phdr(cb, &walk);
        if (!walk.found) { set_errno_win(ERROR_MOD_NOT_FOUND); return FALSE; }
        *out = walk.found;
        return TRUE;
    }
    HMODULE m = name_or_addr ? GetModuleHandleA(name_or_addr) : (HMODULE)exe_load_base();
    if (!m) { set_errno_win(ERROR_MOD_NOT_FOUND); return FALSE; }
    *out = m;   // UNCHANGED_REFCOUNT: the shim never refcounts modules, so there is nothing to pin back
    return TRUE;
}
BOOL GetModuleHandleExW(DWORD flags, const wchar_t* name_or_addr, HMODULE* out) {
    if (flags & GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS)
        return GetModuleHandleExA(flags, (const char*)name_or_addr, out);
    return GetModuleHandleExA(flags, name_or_addr ? utf16ish_to_utf8_path(name_or_addr).c_str() : nullptr, out);
}
DWORD GetModuleFileNameA(HMODULE m, char* buf, DWORD size) {
    std::string path;
    if (!m || m == (HMODULE)exe_load_base()) path = exe_path_cached();
    else if (is_ntdll_handle(m)) path = "C:\\Windows\\System32\\ntdll.dll";
    else if (is_kernel32_handle(m)) path = "C:\\Windows\\System32\\kernel32.dll";
    else {
        struct Walk { uintptr_t base; const char* name = nullptr; };
        Walk walk { (uintptr_t)(void*)m, nullptr };
        auto cb = +[](struct dl_phdr_info* info, size_t, void* data) -> int {
            Walk* w = (Walk*)data;
            if ((uintptr_t)info->dlpi_addr != w->base) return 0;   // keep walking
            w->name = info->dlpi_name;
            return 1;   // stop walking
        };
        dl_iterate_phdr(cb, &walk);
        path = (walk.name && *walk.name) ? walk.name : exe_path_cached();   // empty name = the main map
    }
    DWORD n = (DWORD)path.size();
    if (n + 1 > size) { set_errno_win(ERROR_MORE_DATA); return size; }
    memcpy(buf, path.c_str(), n + 1);
    return n;
}
DWORD GetModuleFileNameW(HMODULE m, wchar_t* buf, DWORD size) {
    char tmp[4096];
    DWORD n = GetModuleFileNameA(m, tmp, sizeof tmp);
    if (!n) return 0;
    int produced = MultiByteToWideChar(CP_UTF8, 0, tmp, (int)n, buf, (int)size);
    DWORD cap = size ? size - 1 : 0;
    DWORD outn = (DWORD)((int)cap < produced ? (int)cap : produced);
    if (buf && size) buf[outn] = 0;
    if (produced > (int)cap) set_errno_win(ERROR_MORE_DATA);
    return outn;
}

// ============================================================================
// file APIs
// ============================================================================
namespace {
struct FileObj {
    int fd = -1;
    bool is_dir = false;
    DWORD access = 0;
};
int open_flags_for(DWORD access, DWORD share, DWORD disp) {
    int flags = 0;
    bool r = (access & GENERIC_READ) != 0;
    bool w = (access & GENERIC_WRITE) != 0;
    flags = (r && w) ? O_RDWR : w ? O_WRONLY : O_RDONLY;
    switch (disp) {
    case CREATE_NEW: flags |= O_CREAT | O_EXCL; break;
    case CREATE_ALWAYS: flags |= O_CREAT | O_TRUNC; break;
    case OPEN_ALWAYS: flags |= O_CREAT; break;
    case TRUNCATE_EXISTING: flags |= O_TRUNC; break;
    case OPEN_EXISTING: break;
    }
    return flags;
}
HANDLE open_path(const std::string& path, DWORD access, DWORD share, DWORD disp, DWORD flags_attr) {
    int flags = open_flags_for(access, share, disp);
    if (flags_attr & FILE_FLAG_DELETE_ON_CLOSE) {}   // unlink-on-last-close is not emulated; nxrt does not use it
    mode_t mode = 0666;
    int fd = ::open(path.c_str(), flags, mode);
    if (fd < 0 && errno == EISDIR) {
        flags &= ~(O_RDWR | O_WRONLY);
        flags |= O_RDONLY;
        fd = ::open(path.c_str(), flags, mode);
    }
    if (fd < 0) {
        switch (errno) {
        case ENOENT: set_errno_win(ERROR_FILE_NOT_FOUND); break;
        case EEXIST: set_errno_win(ERROR_FILE_EXISTS); break;
        case EACCES: set_errno_win(ERROR_ACCESS_DENIED); break;
        default: set_errno_win(ERROR_BAD_PATHNAME); break;
        }
        return INVALID_HANDLE_VALUE;
    }
    struct stat st;
    bool is_dir = false;
    if (fstat(fd, &st) == 0 && S_ISDIR(st.st_mode)) is_dir = true;
    FileObj* f = new FileObj{ fd, is_dir, access };
    return Tag(f, kHdFile);
}
}  // namespace

HANDLE CreateFileW(const wchar_t* name, DWORD access, DWORD share, void*, DWORD disp, DWORD flags, HANDLE) {
    return open_path(utf16ish_to_utf8_path(name), access, share, disp, flags);
}
HANDLE CreateFileA(const char* name, DWORD access, DWORD share, void*, DWORD disp, DWORD flags, HANDLE) {
    return open_path(name ? name : "", access, share, disp, flags);
}
BOOL ReadFile(HANDLE h, void* buf, DWORD size, DWORD* read_out, OVERLAPPED* ov) {
    FileObj* f = Untag<FileObj>(h, kHdFile);
    if (!f || f->fd < 0) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    if (f->is_dir) { set_errno_win(ERROR_INVALID_FUNCTION); return FALSE; }
    ssize_t n;
    bool released = false;
    // Armed write-watch pages in the buffer are released first: a read into them does not fault, it stops short (a partial
    // count) or fails with EFAULT, and Windows writes through write watch. The romfs reads land straight in guest buffers.
    wc::ww_release_range(reinterpret_cast<uintptr_t>(buf), size);
    do {
        if (ov) {
            off64_t off = (off64_t)((uint64_t)ov->OffsetHigh << 32 | ov->Offset);
            n = ::pread64(f->fd, buf, size, off);
        } else {
            n = ::read(f->fd, buf, size);
        }
        // EFAULT: the buffer holds armed write-watch pages (PROT_READ). Windows writes through write watch; release the
        // pages as written and read again.
        if (n == -1 && errno == EFAULT && !released) {
            released = true;
            wc::ww_release_range(reinterpret_cast<uintptr_t>(buf), size);
            errno = EINTR;
        }
    } while (n == -1 && errno == EINTR);
    DWORD got = n > 0 ? (DWORD)n : 0;
    if (read_out) *read_out = got;
    if (n < 0) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    if (n == 0 && size > 0) { set_errno_win(ERROR_HANDLE_EOF); return FALSE; }   // Wine reports EOF this way
    return TRUE;
}
BOOL WriteFile(HANDLE h, const void* buf, DWORD size, DWORD* written, OVERLAPPED* ov) {
    FileObj* f = Untag<FileObj>(h, kHdFile);
    if (!f || f->fd < 0) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    if (f->is_dir) { set_errno_win(ERROR_INVALID_FUNCTION); return FALSE; }
    const char* p = (const char*)buf;
    DWORD total = 0;
    while (total < size) {
        ssize_t n;
        if (ov) {
            off64_t off = (off64_t)((uint64_t)ov->OffsetHigh << 32 | ov->Offset) + total;
            n = ::pwrite64(f->fd, p + total, size - total, off);
        } else {
            n = ::write(f->fd, p + total, size - total);
        }
        if (n == -1) {
            if (errno == EINTR) continue;
            if (written) *written = total;
            set_errno_win(ERROR_DISK_FULL);
            return FALSE;
        }
        total += (DWORD)n;
    }
    if (written) *written = total;
    return TRUE;
}
BOOL SetFilePointerEx(HANDLE h, LARGE_INTEGER off, LARGE_INTEGER* newoff, DWORD origin) {
    FileObj* f = Untag<FileObj>(h, kHdFile);
    if (!f || f->fd < 0) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    int wh = origin == FILE_BEGIN ? SEEK_SET : origin == FILE_CURRENT ? SEEK_CUR : SEEK_END;
    off_t r = lseek(f->fd, (off_t)off.QuadPart, wh);
    if (r == (off_t)-1) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    if (newoff) newoff->QuadPart = (LONGLONG)r;
    return TRUE;
}
DWORD SetFilePointer(HANDLE h, LONG dist_low, LONG* dist_high, DWORD origin) {
    LARGE_INTEGER off {};
    off.QuadPart = dist_high ? ((LONGLONG)*dist_high << 32 | (uint32_t)dist_low) : (LONGLONG)(LONG)dist_low;
    LARGE_INTEGER cur {};
    if (!SetFilePointerEx(h, off, &cur, origin)) return INVALID_SET_FILE_POINTER;
    if (dist_high) *dist_high = (LONG)(cur.QuadPart >> 32);   // Windows writes the new position's high half back
    return (DWORD)(cur.QuadPart & 0xFFFFFFFFu);
}
BOOL GetFileSizeEx(HANDLE h, LARGE_INTEGER* size) {
    FileObj* f = Untag<FileObj>(h, kHdFile);
    if (!f || f->fd < 0) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    struct stat st;
    if (fstat(f->fd, &st) != 0) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    size->QuadPart = (LONGLONG)st.st_size;
    return TRUE;
}
BOOL DeleteFileW(const wchar_t* name) {
    std::string p = utf16ish_to_utf8_path(name);
    if (unlink(p.c_str()) != 0) { set_errno_win(errno == ENOENT ? ERROR_FILE_NOT_FOUND : ERROR_ACCESS_DENIED); return FALSE; }
    return TRUE;
}
BOOL CreateDirectoryW(const wchar_t* path, void*) {
    std::string p = utf16ish_to_utf8_path(path);
    if (mkdir(p.c_str(), 0777) == 0) return TRUE;
    if (errno == EEXIST) { set_errno_win(ERROR_ALREADY_EXISTS); return FALSE; }
    set_errno_win(ERROR_PATH_NOT_FOUND);
    return FALSE;
}
DWORD GetFileAttributesW(const wchar_t* path) {
    std::string p = utf16ish_to_utf8_path(path);
    struct stat st;
    if (stat(p.c_str(), &st) != 0) { set_errno_win(ERROR_FILE_NOT_FOUND); return INVALID_FILE_ATTRIBUTES; }
    return S_ISDIR(st.st_mode) ? FILE_ATTRIBUTE_DIRECTORY : FILE_ATTRIBUTE_NORMAL;
}
DWORD GetFileAttributesA(const char* path) {
    struct stat st;
    if (!path || stat(path, &st) != 0) { set_errno_win(ERROR_FILE_NOT_FOUND); return INVALID_FILE_ATTRIBUTES; }
    return S_ISDIR(st.st_mode) ? FILE_ATTRIBUTE_DIRECTORY : FILE_ATTRIBUTE_NORMAL;
}
BOOL DeleteFileA(const char* name) {
    if (!name || unlink(name) != 0) { set_errno_win(errno == ENOENT ? ERROR_FILE_NOT_FOUND : ERROR_ACCESS_DENIED); return FALSE; }
    return TRUE;
}
BOOL CreateDirectoryA(const char* path, void*) {
    if (!path) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    if (mkdir(path, 0777) == 0) return TRUE;
    if (errno == EEXIST) { set_errno_win(ERROR_ALREADY_EXISTS); return FALSE; }
    set_errno_win(ERROR_PATH_NOT_FOUND);
    return FALSE;
}
BOOL RemoveDirectoryW(const wchar_t* path) {
    std::string p = utf16ish_to_utf8_path(path);
    if (rmdir(p.c_str()) == 0) return TRUE;
    switch (errno) {
    case ENOENT: set_errno_win(ERROR_FILE_NOT_FOUND); break;
    case ENOTEMPTY: case ENOTDIR: set_errno_win(ERROR_DIR_NOT_EMPTY); break;
    default: set_errno_win(ERROR_ACCESS_DENIED); break;
    }
    return FALSE;
}
namespace {
void stat_to_attr_data(const struct stat& st, WIN32_FILE_ATTRIBUTE_DATA* out) {
    memset(out, 0, sizeof *out);
    out->dwFileAttributes = S_ISDIR(st.st_mode) ? FILE_ATTRIBUTE_DIRECTORY : FILE_ATTRIBUTE_NORMAL;
    if (!(st.st_mode & S_IWUSR)) out->dwFileAttributes |= FILE_ATTRIBUTE_READONLY;
    out->ftCreationTime = ts_to_filetime(st.st_ctim);
    out->ftLastAccessTime = ts_to_filetime(st.st_atim);
    out->ftLastWriteTime = ts_to_filetime(st.st_mtim);
    out->nFileSizeLow = (DWORD)(st.st_size & 0xFFFFFFFFu);
    out->nFileSizeHigh = (DWORD)((uint64_t)st.st_size >> 32);
}
}  // namespace
BOOL GetFileAttributesExW(const wchar_t* path, GET_FILEEX_INFO_LEVELS level, WIN32_FILE_ATTRIBUTE_DATA* out) {
    if (level != GetFileExInfoStandard || !out) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    std::string p = utf16ish_to_utf8_path(path);
    struct stat st;
    if (stat(p.c_str(), &st) != 0) { set_errno_win(ERROR_FILE_NOT_FOUND); return FALSE; }
    stat_to_attr_data(st, out);
    return TRUE;
}
BOOL GetFileAttributesExA(const char* path, GET_FILEEX_INFO_LEVELS level, WIN32_FILE_ATTRIBUTE_DATA* out) {
    if (level != GetFileExInfoStandard || !out || !path) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    struct stat st;
    if (stat(path, &st) != 0) { set_errno_win(ERROR_FILE_NOT_FOUND); return FALSE; }
    stat_to_attr_data(st, out);
    return TRUE;
}
BOOL SetFileAttributesA(const char* path, DWORD attrs) {
    if (!path) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    struct stat st;
    if (stat(path, &st) != 0) { set_errno_win(ERROR_FILE_NOT_FOUND); return FALSE; }
    // Only the read-only bit has a host meaning; the rest (hidden, system, ...) are stored nowhere.
    mode_t keep_exec = st.st_mode & 0111;
    mode_t rw = (attrs & FILE_ATTRIBUTE_READONLY) ? 0444 : 0666;
    if (chmod(path, keep_exec | rw) != 0) { set_errno_win(ERROR_ACCESS_DENIED); return FALSE; }
    return TRUE;
}
BOOL MoveFileExA(const char* from, const char* to, DWORD flags) {
    if (!from || !to) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    if (flags & MOVEFILE_DELAY_UNTIL_REBOOT) { set_errno_win(ERROR_INVALID_FUNCTION); return FALSE; }   // no reboot queue
    struct stat st_to;
    if (!(flags & MOVEFILE_REPLACE_EXISTING) && stat(to, &st_to) == 0) {
        set_errno_win(S_ISDIR(st_to.st_mode) ? ERROR_ACCESS_DENIED : ERROR_FILE_EXISTS);
        return FALSE;
    }
    if (rename(from, to) == 0) return TRUE;   // same-directory renames (the shader-card pattern) never leave the fs
    switch (errno) {
    case ENOENT: set_errno_win(ERROR_FILE_NOT_FOUND); break;
    case EEXIST: case ENOTEMPTY: case EISDIR: set_errno_win(ERROR_DIR_NOT_EMPTY); break;
    default: set_errno_win(ERROR_ACCESS_DENIED); break;
    }
    return FALSE;
}
BOOL MoveFileExW(const wchar_t* from, const wchar_t* to, DWORD flags) {
    return MoveFileExA(utf16ish_to_utf8_path(from).c_str(), utf16ish_to_utf8_path(to).c_str(), flags);
}
// CopyFileA: copy along with the file's permission bits; bFailIfExists maps to O_EXCL.
BOOL CopyFileA(const char* from, const char* to, BOOL fail_if_exists) {
    if (!from || !to) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    struct stat st;
    if (stat(from, &st) != 0) { set_errno_win(errno == ENOENT ? ERROR_FILE_NOT_FOUND : ERROR_ACCESS_DENIED); return FALSE; }
    if (S_ISDIR(st.st_mode)) { set_errno_win(ERROR_ACCESS_DENIED); return FALSE; }
    int in = open(from, O_RDONLY | O_CLOEXEC);
    if (in < 0) { set_errno_win(ERROR_ACCESS_DENIED); return FALSE; }
    int out = open(to, O_WRONLY | O_CREAT | O_CLOEXEC | (fail_if_exists ? O_EXCL : 0), st.st_mode & 07777);
    if (out < 0) {
        close(in);
        set_errno_win(errno == EEXIST ? ERROR_FILE_EXISTS : errno == ENOENT ? ERROR_PATH_NOT_FOUND : ERROR_ACCESS_DENIED);
        return FALSE;
    }
    bool ok = true;
    char buf[65536];
    ssize_t n;
    while ((n = read(in, buf, sizeof buf)) > 0) {
        ssize_t off = 0;
        while (off < n) {
            ssize_t w = write(out, buf + off, (size_t)(n - off));
            if (w <= 0) { ok = false; break; }
            off += w;
        }
        if (!ok) break;
    }
    if (n < 0) ok = false;
    close(in);
    if (close(out) != 0) ok = false;
    if (!ok) { set_errno_win(ERROR_ACCESS_DENIED); return FALSE; }
    return TRUE;
}
BOOL SetEndOfFile(HANDLE h) {
    FileObj* f = Untag<FileObj>(h, kHdFile);
    if (!f || f->fd < 0) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    off_t pos = lseek(f->fd, 0, SEEK_CUR);
    if (pos == (off_t)-1) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    if (ftruncate(f->fd, pos) != 0) { set_errno_win(ERROR_ACCESS_DENIED); return FALSE; }
    return TRUE;
}
BOOL DeviceIoControl(HANDLE h, DWORD ioctl_code, void*, DWORD, void*, DWORD, DWORD* bytes_returned, void*) {
    FileObj* f = Untag<FileObj>(h, kHdFile);
    if (!f || f->fd < 0) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    if (ioctl_code == FSCTL_SET_SPARSE) {
        // Linux files take holes from ftruncate without any hint (ext4/xfs/tmpfs): sparse by default.
        if (bytes_returned) *bytes_returned = 0;
        set_errno_win(ERROR_SUCCESS);
        return TRUE;
    }
    set_errno_win(ERROR_INVALID_FUNCTION);
    return FALSE;
}
BOOL FlushFileBuffers(HANDLE h) {
    FileObj* f = Untag<FileObj>(h, kHdFile);
    if (!f || f->fd < 0) { set_errno_win(ERROR_INVALID_HANDLE); return FALSE; }
    if (fdatasync(f->fd) != 0 && errno != EINVAL) { set_errno_win(ERROR_ACCESS_DENIED); return FALSE; }
    return TRUE;
}
DWORD GetFileType(HANDLE h) {
    FileObj* f = Untag<FileObj>(h, kHdFile);
    if (!f || f->fd < 0) return FILE_TYPE_UNKNOWN;
    struct stat st;
    if (fstat(f->fd, &st) != 0) return FILE_TYPE_UNKNOWN;
    if (S_ISREG(st.st_mode) || S_ISDIR(st.st_mode)) return FILE_TYPE_DISK;
    if (S_ISCHR(st.st_mode)) return FILE_TYPE_CHAR;
    if (S_ISFIFO(st.st_mode) || S_ISSOCK(st.st_mode)) return FILE_TYPE_PIPE;
    return FILE_TYPE_UNKNOWN;
}
namespace {
// Lexical absolute path: cwd when relative, then . and .. folded. No symlink resolution (Windows GetFullPathName
// is lexical too), which also keeps config paths usable before their directories exist.
std::string full_path_lexical(const char* path) {
    std::string p = path ? path : "";
    for (char& ch : p) if (ch == '\\') ch = '/';
    if (p.empty() || p[0] != '/') {
        char cwd[4096];
        p = (getcwd(cwd, sizeof cwd) ? std::string(cwd) : std::string("/")) + "/" + p;
    }
    std::vector<std::string> parts;
    size_t i = 0;
    while (i < p.size()) {
        size_t j = p.find('/', i);
        if (j == std::string::npos) j = p.size();
        std::string seg = p.substr(i, j - i);
        if (seg.empty() || seg == ".") {}
        else if (seg == "..") { if (!parts.empty()) parts.pop_back(); }
        else parts.push_back(seg);
        i = j + 1;
    }
    std::string out;
    for (const std::string& s : parts) { out += "/"; out += s; }
    if (out.empty()) out = "/";
    return out;
}

// UTF-8 -> UTF-32 copy for the W path APIs; returns the length written (excluding NUL).
DWORD utf8_to_wpath(const char* s, wchar_t* buf, DWORD size) {
    DWORD len = (DWORD)strlen(s);
    if (!buf || size == 0) return len;
    int produced = MultiByteToWideChar(CP_UTF8, 0, s, (int)len, buf, (int)(size - 1));
    DWORD outn = produced < 0 ? 0 : (DWORD)(produced < (int)len ? produced : len);
    buf[outn] = 0;
    return outn;
}
}  // namespace
DWORD GetFullPathNameA(const char* path, DWORD buf_size, char* buf, char** file_part) {
    std::string full = full_path_lexical(path);
    DWORD need = (DWORD)full.size();
    if (file_part) {
        size_t base = full.find_last_of('/');
        *file_part = (buf && need + 1 <= buf_size) ? buf + (base == std::string::npos ? 0 : base + 1) : nullptr;
    }
    if (need + 1 > buf_size) { set_errno_win(ERROR_MORE_DATA); return need + 1; }   // Windows reports the needed size
    memcpy(buf, full.c_str(), need + 1);
    return need;
}
DWORD GetFullPathNameW(const wchar_t* path, DWORD buf_size, wchar_t* buf, wchar_t** file_part) {
    std::string u8 = utf16ish_to_utf8_path(path);
    std::vector<char> tmp;
    tmp.resize(full_path_lexical(u8.c_str()).size() + 1);
    DWORD n = GetFullPathNameA(u8.c_str(), (DWORD)tmp.size(), tmp.data(), nullptr);
    DWORD outn = utf8_to_wpath(tmp.data(), buf, buf_size);
    if (file_part) *file_part = nullptr;   // nobody asks for the tail pointer through the W entry point
    (void)n;
    return outn;
}
#ifdef NXRT_WITH_GFX
#include "nxrt/platform.h"
#endif

SHORT GetAsyncKeyState(int vk) {
#ifdef NXRT_WITH_GFX
    // The low bit is Windows' "went down since the last call". The boot host polls down() and tapped() once per
    // presented frame, so the edge is computed here against the previous poll.
    static uint8_t was_down[256] = {};
    const bool cur = nxrt::platform::key_down(vk);
    uint8_t prev = (vk >= 0 && vk < 256) ? was_down[vk] : 0;
    if (vk >= 0 && vk < 256) was_down[vk] = cur ? 1 : 0;
    return static_cast<SHORT>((cur ? 0x8000 : 0) | (cur && !prev ? 1 : 0));
#else
    (void)vk;
    return 0;
#endif
}

HWND GetForegroundWindow() {
#ifdef NXRT_WITH_GFX
    return nxrt::platform::focused() ? static_cast<HWND>(nxrt::platform::native_hwnd()) : nullptr;
#else
    return nullptr;
#endif
}

BOOL GetCursorPos(POINT* pt) {
#ifdef NXRT_WITH_GFX
    if (!pt) return FALSE;
    int x = 0, y = 0;
    if (!nxrt::platform::cursor_client_pos(&x, &y)) return FALSE;
    pt->x = x;
    pt->y = y;
    return TRUE;
#else
    (void)pt;
    return FALSE;
#endif
}

BOOL ScreenToClient(HWND h, POINT* pt) {
    (void)h;
    return pt ? TRUE : FALSE;   // GetCursorPos answers in client coordinates already
}

BOOL GetClientRect(HWND h, RECT* rc) {
#ifdef NXRT_WITH_GFX
    if (!rc) return FALSE;
    int w = 0, hgt = 0;
    if (!nxrt::platform::client_size(&w, &hgt)) return FALSE;
    rc->left = 0;
    rc->top = 0;
    rc->right = w;
    rc->bottom = hgt;
    return TRUE;
#else
    (void)h; (void)rc;
    return FALSE;
#endif
}

DWORD GetTempPathA(DWORD buf_size, char* buf) {
    const char* env = getenv("TMPDIR");
    std::string p = (env && *env) ? env : "/tmp";
    if (p.back() != '/') p += '/';
    DWORD need = (DWORD)p.size();
    if (!buf || buf_size <= need) { set_errno_win(ERROR_INSUFFICIENT_BUFFER); return 0; }
    memcpy(buf, p.c_str(), need + 1);
    return need;
}
DWORD GetTempPathW(DWORD buf_size, wchar_t* buf) {
    char a[MAX_PATH];
    if (!GetTempPathA(sizeof a, a)) return 0;
    return utf8_to_wpath(a, buf, buf_size);
}
DWORD GetTempFileNameA(const char* dir, const char* prefix, UINT seed, char* buf) {
    if (!dir || !buf) { set_errno_win(ERROR_INVALID_PARAMETER); return 0; }
    std::string d = dir;
    if (!d.empty() && d.back() != '/') d += '/';
    char stem[8];
    snprintf(stem, sizeof stem, "%.3s", (prefix && *prefix) ? prefix : "tmp");
    unsigned num = seed ? (seed & 0xFFFFu) : (unsigned)(((uintptr_t)buf * 2654435761u) >> 16) & 0xFFFFu;
    for (unsigned tries = 0; tries <= 0xFFFFu; ++tries) {
        char name[512];
        snprintf(name, sizeof name, "%s%s%04X.tmp", d.c_str(), stem, num);
        int fd = ::open(name, O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC, 0600);
        if (fd >= 0) {
            ::close(fd);
            snprintf(buf, MAX_PATH, "%s", name);   // contract: buf has MAX_PATH room
            return (DWORD)num;
        }
        if (errno != EEXIST && errno != ENAMETOOLONG) { set_errno_win(ERROR_PATH_NOT_FOUND); return 0; }
        num = (num + 1) & 0xFFFFu;
    }
    set_errno_win(ERROR_FILE_NOT_FOUND);
    return 0;
}
FILE* _wfsimple_open(const wchar_t* path, const wchar_t* mode) {
    std::string p = utf16ish_to_utf8_path(path);
    std::string m;
    if (mode) for (const wchar_t* q = mode; *q; ++q) m.push_back((char)*q);
    return fopen(p.c_str(), m.c_str());
}
// The descriptor behind a file handle, used by CreateFileMapping on a real file (win_compat_mem.cpp).
int wc::file_obj_fd(void* h) {
    FileObj* f = Untag<FileObj>(h, kHdFile);
    return f ? f->fd : -1;
}

BOOL CloseHandle(HANDLE h) {
    switch (KindOf(h)) {
    case kHdEvent: case kHdMutex: case kHdSemaphore: case kHdTimer: {
        WaitCore* w = (WaitCore*)UntagPtr(h);
        {
            std::lock_guard<std::mutex> lk(ws().m);
            close_named_sem(w);
        }
        delete w;
        return TRUE;
    }
    case kHdProcess:
        return close_process_handle(h) ? TRUE : FALSE;
    case kHdJob:
        return close_job_obj(h) ? TRUE : FALSE;
    case kHdFile: {
        FileObj* f = Untag<FileObj>(h, kHdFile);
        if (f->fd >= 0) ::close(f->fd);
        delete f;
        return TRUE;
    }
    case kHdSection:
        return close_section_obj(h) ? TRUE : FALSE;
    case kHdFiber:
        return close_fiber_obj(h) ? TRUE : FALSE;
    case kHdSnap:
        return close_snapshot_obj(h) ? TRUE : FALSE;
    case kHdThread: {
        if (h == GetCurrentProcess()) return TRUE;   // pseudo-handle
        ThreadObj* t = Untag<ThreadObj>(h, kHdThread);
        // Do not free: the detached child may still reference its ThreadObj. Intentional small leak, like Wine handles.
        (void)t;
        return TRUE;
    }
    default:
        set_errno_win(ERROR_INVALID_HANDLE);
        return FALSE;
    }
}

// ============================================================================
// misc
// ============================================================================
DWORD FormatMessageA(DWORD, void*, DWORD id, DWORD, char* buf, DWORD size, void*) {
    const char* s = strerror((int)id);
    DWORD n = (DWORD)strlen(s);
    if (!buf || size == 0) return 0;
    if (n > size - 1) n = size - 1;
    memcpy(buf, s, n);
    buf[n] = 0;
    return n;
}

int MultiByteToWideChar(UINT cp, DWORD, const char* mb, int mb_len, wchar_t* wc_out, int wc_len) {
    if (cp != CP_UTF8 && cp != CP_ACP) { set_errno_win(ERROR_INVALID_PARAMETER); return 0; }
    if (!mb) { set_errno_win(ERROR_INVALID_PARAMETER); return 0; }
    auto src_end = mb + (mb_len < 0 ? (int)strlen(mb) + 1 : mb_len);
    const char* p = mb;
    int produced = 0;
    auto emit = [&](uint32_t c) {
        if (wc_out) {
            if (produced < wc_len) wc_out[produced] = (wchar_t)c;
        }
        ++produced;
    };
    while (p < src_end) {
        unsigned char ch = (unsigned char)*p++;
        uint32_t c = ch;
        if (ch >= 0xC0) {
            int extra = (ch >= 0xF0) ? 3 : (ch >= 0xE0) ? 2 : 1;
            c = ch & ((1u << (6 - extra)) - 1);
            for (int i = 0; i < extra && p < src_end; ++i) c = (c << 6) | ((unsigned char)*p++ & 0x3F);
        }
        emit(c);
    }
    if (!wc_out) return produced;                       // required buffer length
    if (wc_len < produced) { set_errno_win(ERROR_INSUFFICIENT_BUFFER); return 0; }
    return produced;
}
int WideCharToMultiByte(UINT cp, DWORD, const wchar_t* wc_src, int wc_len, char* mb, int mb_len, const char*, BOOL*) {
    if (cp != CP_UTF8 && cp != CP_ACP) { set_errno_win(ERROR_INVALID_PARAMETER); return 0; }
    if (!wc_src) { set_errno_win(ERROR_INVALID_PARAMETER); return 0; }
    const wchar_t* p = wc_src;
    const wchar_t* end = wc_src + (wc_len < 0 ? lstrlenW(wc_src) + 1 : wc_len);
    int produced = 0;
    auto emit_bytes = [&](const char* b, int n) {
        if (mb) {
            if (produced + n <= mb_len) memcpy(mb + produced, b, n);
        }
        produced += n;
    };
    while (p < end) {
        uint32_t c = (uint32_t)*p++;
        char b[4];
        int n = 0;
        if (c < 0x80) b[n++] = (char)c;
        else if (c < 0x800) { b[n++] = (char)(0xC0 | (c >> 6)); b[n++] = (char)(0x80 | (c & 0x3F)); }
        else if (c < 0x10000) { b[n++] = (char)(0xE0 | (c >> 12)); b[n++] = (char)(0x80 | ((c >> 6) & 0x3F)); b[n++] = (char)(0x80 | (c & 0x3F)); }
        else { b[n++] = (char)(0xF0 | (c >> 18)); b[n++] = (char)(0x80 | ((c >> 12) & 0x3F)); b[n++] = (char)(0x80 | ((c >> 6) & 0x3F)); b[n++] = (char)(0x80 | (c & 0x3F)); }
        emit_bytes(b, n);
    }
    if (!mb) return produced;
    if (mb_len < produced) { set_errno_win(ERROR_INSUFFICIENT_BUFFER); return 0; }
    return produced;
}

DWORD UnDecorateSymbolName(const char* name, char* out, DWORD max_len, DWORD) {
    if (!name || !out || max_len == 0) return 0;
    if (name[0] == '_' && name[1] == 'Z') {
        int status = 0;
        char* d = abi::__cxa_demangle(name, nullptr, nullptr, &status);
        if (d && status == 0) {
            DWORD n = (DWORD)strlen(d);
            if (n > max_len - 1) n = max_len - 1;
            memcpy(out, d, n);
            out[n] = 0;
            free(d);
            return n;
        }
        if (d) free(d);
    }
    DWORD n = (DWORD)strlen(name);
    if (n > max_len - 1) n = max_len - 1;
    memcpy(out, name, n);
    out[n] = 0;
    return n;
}

BOOL IsDebuggerPresent() {
    static int cached = -1;
    if (cached < 0) {
        cached = 0;
        FILE* f = fopen("/proc/self/status", "r");
        if (f) {
            char line[128];
            while (fgets(line, sizeof line, f)) {
                if (strncmp(line, "TracerPid:", 10) == 0) { cached = atoi(line + 10) != 0; break; }
            }
            fclose(f);
        }
    }
    return cached ? TRUE : FALSE;
}
VOID OutputDebugStringA(const char* s) { if (s) fputs(s, stderr); }
VOID OutputDebugStringW(const wchar_t* s) {
    if (!s) return;
    char buf[1024];
    if (WideCharToMultiByte(CP_UTF8, 0, s, -1, buf, sizeof buf, nullptr, nullptr) > 0) fputs(buf, stderr);
}
VOID DebugBreakFn(void) { __asm__ volatile("int3" ::: "memory"); }

void FlushInstructionCache(HANDLE, const void* addr, SIZE_T size) {
    __builtin___clear_cache((char*)addr, (char*)addr + size);
}

void GetSystemInfo(SYSTEM_INFO* si) {
    static long pagesz = 0;
    if (pagesz == 0) pagesz = sysconf(_SC_PAGESIZE);
    memset(si, 0, sizeof *si);
    si->wProcessorArchitecture = 9;   // PROCESSOR_ARCHITECTURE_AMD64
    si->dwPageSize = (DWORD)pagesz;
    si->lpMinimumApplicationAddress = (void*)0x10000;
    si->lpMaximumApplicationAddress = (void*)0x7FFFFFFFFFFFull;
    si->dwActiveProcessorMask = (DWORD_PTR)-1;
    long hc = sysconf(_SC_NPROCESSORS_ONLN);
    si->dwNumberOfProcessors = (DWORD)(hc > 0 ? hc : 1);
    si->dwProcessorType = 0;
    si->dwAllocationGranularity = 65536;   // keep 64 KiB like Windows: guest code assumes it
    si->wProcessorLevel = 6;
    si->wProcessorRevision = 0;
}

BOOL GlobalMemoryStatusEx(MEMORYSTATUSEX* st) {
    if (!st || st->dwLength != sizeof *st) { set_errno_win(ERROR_INVALID_PARAMETER); return FALSE; }
    FILE* f = fopen("/proc/meminfo", "r");
    unsigned long long total_kb = 0, avail_kb = 0;
    if (f) {
        char line[256];
        while (fgets(line, sizeof line, f)) {
            if (strncmp(line, "MemTotal:", 9) == 0) sscanf(line + 9, "%llu", &total_kb);
            else if (strncmp(line, "MemAvailable:", 13) == 0) sscanf(line + 13, "%llu", &avail_kb);
        }
        fclose(f);
    }
    st->ullTotalPhys = total_kb * 1024ull;
    st->ullAvailPhys = avail_kb * 1024ull;
    st->ullTotalPageFile = st->ullTotalPhys;
    st->ullAvailPageFile = st->ullAvailPhys;
    st->ullTotalVirtual = 0x7FFFFFFFFFFFull;
    st->ullAvailVirtual = 0x7FFFFFFFFFFFull - st->ullTotalPhys;
    st->ullAvailExtendedVirtual = 0;
    st->dwMemoryLoad = st->ullTotalPhys ? (DWORD)((st->ullTotalPhys - st->ullAvailPhys) * 100 / st->ullTotalPhys) : 0;
    return TRUE;
}
BOOL GetPhysicallyInstalledSystemMemory(ULONGLONG* kb) {
    long v = sysconf(_SC_PHYS_PAGES);
    long p = sysconf(_SC_PAGESIZE);
    if (v <= 0 || p <= 0) return FALSE;
    *kb = (ULONGLONG)v * (ULONGLONG)p / 1024ull;
    return TRUE;
}

// ============================================================================
// bcrypt (services/misc.cpp csrng): BCryptGenRandom with BCRYPT_USE_SYSTEM_PREFERRED_RNG -> getrandom(2)
// ============================================================================
NTSTATUS BCryptGenRandom(void*, unsigned char* buffer, ULONG cb_buffer, ULONG) {
    if (!buffer) return (NTSTATUS)0xC0000001;   // STATUS_INVALID_PARAMETER
    // getrandom hands out at most INT_MAX per call and older kernels cap the batch lower; 2 MiB chunks are plenty.
    size_t off = 0;
    while (off < cb_buffer) {
        const size_t want = cb_buffer - off < (2u << 20) ? cb_buffer - off : (2u << 20);
        ssize_t n;
        do {
            n = getrandom(buffer + off, want, 0);
        } while (n < 0 && errno == EINTR);
        if (n <= 0) return (NTSTATUS)0xC0000001;
        off += static_cast<size_t>(n);
    }
    return 0;   // STATUS_SUCCESS
}

#endif  // !_WIN32
