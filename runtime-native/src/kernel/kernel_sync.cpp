// SPDX-License-Identifier: GPL-3.0-or-later
// Kernel-level synchronisation with the semantics of the Horizon SVCs: ArbitrateLock/Unlock (guest mutex words),
// WaitProcessWideKeyAtomic/SignalProcessWideKey (condition variables), WaitForAddress/SignalToAddress, WaitSynchronization and
// CancelSynchronization. The recompiled SDK's nn::os mutexes and condition variables sit on these.
// Logic ported from SuperMarioWonderRecomp runtime/src/kernel.cpp (MIT, Copyright (c) 2026 BelmanteGu; see THIRD_PARTY_NOTICES.md),
// reworked: one SRWLOCK kernel lock, a condition variable per thread, waiters woken in priority order, a pending
// CancelSynchronization is remembered until the next wait.
#ifdef _WIN32
#include <windows.h>
#else
#include "nxrt/win_compat.h"
#endif

#include <algorithm>
#include <cstdio>
#include <ctime>
#include <functional>
#include <mutex>
#include <string>
#include <atomic>
#include <thread>
#include <unordered_map>
#include <vector>

#include "kernel_internal.h"
#include "nxrt/config.h"
#include "nxrt/gauge.h"
#include "nxrt/kernel.h"
#include "nxrt/log.h"

namespace nxrt::kernel {
namespace detail {

SRWLOCK g_k = SRWLOCK_INIT;

namespace {
ProducerCause producer_snapshot_locked(KThread& me);
int64_t qpc_now();
std::vector<KThread*> g_sync_waiters;    // in WaitSynchronization: woken by any change of waitable state
std::vector<KThread*> g_mutex_waiters;   // waiting for a guest mutex word to be handed over
std::vector<KThread*> g_cv_waiters;      // waiting on a process-wide key
std::vector<KThread*> g_addr_waiters;    // WaitForAddress

// Per-waiter WaitSynchronization trace state, protected by the kernel lock. Notification metadata
// is recorded per waited object so the winner's object and signaling operation decide the cause,
// not the first handle in the list and not the first broadcast that wakes the waiter.
constexpr int kMaxWaitObjects = 0x40;
constexpr size_t kMaxTracedSyncWaiters = 64;
struct SyncWaitTrace {
    KThread* owner = nullptr;
    int32_t count = 0;
    const KObject* objs[kMaxWaitObjects] = {};
    uint32_t handles[kMaxWaitObjects] = {};
    uint64_t generations[kMaxWaitObjects] = {};
    uint8_t types[kMaxWaitObjects] = {};
    bool signaled[kMaxWaitObjects] = {};
    bool notified[kMaxWaitObjects] = {};
    uint32_t notify_op[kMaxWaitObjects] = {};
    uint64_t notify_tid[kMaxWaitObjects] = {};
    uint64_t notify_lr[kMaxWaitObjects] = {};
    uint64_t notify_qpc[kMaxWaitObjects] = {};
    uint32_t notify_seq[kMaxWaitObjects] = {};
    char notify_thread[kMaxWaitObjects][24] = {};
};
SyncWaitTrace* g_sync_traces[kMaxTracedSyncWaiters] = {};
uint64_t g_sync_notify_seq = 0;   // g_k held

void set_sync_trace_locked(SyncWaitTrace* trace, bool add) {
    if (!trace || !trace->owner) return;
    if (add) {
        for (size_t i = 0; i < kMaxTracedSyncWaiters; ++i) {
            if (!g_sync_traces[i]) { g_sync_traces[i] = trace; return; }
            if (g_sync_traces[i] == trace) return;
        }
        return;
    }
    for (size_t i = 0; i < kMaxTracedSyncWaiters; ++i)
        if (g_sync_traces[i] == trace) g_sync_traces[i] = nullptr;
}

// Record the actual signalling operation and notifier for every waited object that transitioned
// to signaled. Per-object metadata lets the waiter copy the winner's identity in finish().
void note_waitable_transition_locked(KThread& me, uint32_t op, uint64_t lr) {
    const uint64_t seq = ++g_sync_notify_seq;
    const uint64_t nq = static_cast<uint64_t>(qpc_now());
    const uint32_t op_code = op ? op : 1;
    for (size_t s = 0; s < kMaxTracedSyncWaiters; ++s) {
        SyncWaitTrace* trace = g_sync_traces[s];
        if (!trace) continue;
        for (int32_t i = 0; i < trace->count; ++i) {
            const KObject* o = trace->objs[i];
            if (!o) continue;
            const bool now = o->signaled();
            if (now && !trace->signaled[i]) {
                trace->signaled[i] = true;
                trace->notified[i] = true;
                trace->notify_op[i] = op_code;
                trace->notify_tid[i] = me.id;
                trace->notify_lr[i] = lr;
                trace->notify_qpc[i] = nq;
                trace->notify_seq[i] = static_cast<uint32_t>(seq);
                std::snprintf(trace->notify_thread[i], sizeof trace->notify_thread[i], "%.23s",
                              me.name.empty() ? "?" : me.name.c_str());
                if (trace->owner != &me) {
                    trace->notify_tid[i] = me.id;
                    if (KThread* t = trace->owner; t && t->wait_trace && !t->wait_have_signal) {
                        t->wait_signal_prod = producer_snapshot_locked(me);
                    }
                }
            }
        }
    }
}

struct Guard {
    Guard() {
        if (!g_occ_on) AcquireSRWLockExclusive(&g_k);
        else if (!TryAcquireSRWLockExclusive(&g_k)) occ_lock_contended();   // [kernel] occupancy: counts g_k contention
    }
    ~Guard() { ReleaseSRWLockExclusive(&g_k); }
};

void remove_from(std::vector<KThread*>& v, KThread* t) { v.erase(std::remove(v.begin(), v.end(), t), v.end()); }

uint32_t load32(uint64_t a) { return __atomic_load_n(reinterpret_cast<uint32_t*>(a), __ATOMIC_SEQ_CST); }
void store32(uint64_t a, uint32_t v) { __atomic_store_n(reinterpret_cast<uint32_t*>(a), v, __ATOMIC_SEQ_CST); }
bool cas32(uint64_t a, uint32_t expected, uint32_t v) {
    return __atomic_compare_exchange_n(reinterpret_cast<uint32_t*>(a), &expected, v, false, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST);
}

// The calling guest thread, or a per-host-thread stand-in (tests and host threads that call kernel functions directly).
KThread& self() {
    if (KThread* t = current_thread()) return *t;
    static thread_local KThread host;
    return host;
}

// Highest priority (lowest number) first, FIFO among equals: the order in which Horizon hands a mutex over or signals a key.
KThread* pick_best(std::vector<KThread*>& v, uint64_t KThread::*field, uint64_t value) {
    KThread* best = nullptr;
    for (KThread* t : v)
        if (t->*field == value && (!best || t->prio < best->prio)) best = t;
    return best;
}

void trace_signal_locked(KThread& t, uint32_t count, uint64_t caller_lr);
void trace_handover_locked(KThread& t, uint64_t mutex_word, uint64_t caller_lr, bool queued);

// Hands the mutex word at addr to its best waiter (or clears it). g_k held.
void unlock_mutex(uint64_t addr, uint64_t caller_lr = 0) {
    KThread* next = pick_best(g_mutex_waiters, &KThread::wait_mutex, addr);
    if (!next) {
        store32(addr, 0);
        return;
    }
    int more = 0;
    for (KThread* t : g_mutex_waiters)
        if (t != next && t->wait_mutex == addr) more++;
    remove_from(g_mutex_waiters, next);
    const uint32_t word = next->wait_tag | (more ? kHandleWaitMask : 0);
    store32(addr, word);
    if (next->wait_trace) trace_handover_locked(*next, word, caller_lr, next->wait_trace_kind == 2);
    wake_thread(*next);
}

// Monotonic nanoseconds from the registered console's tick frequency, split so the multiplication cannot overflow.
int64_t now_ns() {
    const uint64_t t = system_tick();
    const uint64_t hz = tick_hz();
    return static_cast<int64_t>((t / hz) * 1000000000ull + (t % hz) * 1000000000ull / hz);
}

// set_blocked_hook: the host thread that runs a hook while it is blocked in a kernel wait, and the hook.
std::atomic<DWORD> g_blocked_tid{0};
std::atomic<void (*)()> g_blocked_fn{nullptr};

int64_t qpc_now() {
    LARGE_INTEGER c;
    QueryPerformanceCounter(&c);
    return c.QuadPart;
}
int64_t qpc_hz() {
    static const int64_t hz = [] { LARGE_INTEGER f; QueryPerformanceFrequency(&f); return f.QuadPart; }();
    return hz;
}
uint64_t ticks_to_ns(uint64_t ticks) {
    return ticks ? static_cast<uint64_t>(static_cast<double>(ticks) * 1e9 / static_cast<double>(qpc_hz())) : 0;
}

// The calling thread's own CPU time, for producer-side attribution. Same source as the renderer's split.
uint64_t producer_cpu_ns() {
#ifdef _WIN32
    FILETIME created{}, exited{}, kernel{}, user{};
    if (!GetThreadTimes(GetCurrentThread(), &created, &exited, &kernel, &user)) return 0;
    const uint64_t k = (static_cast<uint64_t>(kernel.dwHighDateTime) << 32) | kernel.dwLowDateTime;
    const uint64_t u = (static_cast<uint64_t>(user.dwHighDateTime) << 32) | user.dwLowDateTime;
    return (k + u) * 100ull;
#else
    timespec ts{};
    if (clock_gettime(CLOCK_THREAD_CPUTIME_ID, &ts) != 0) return 0;
    return static_cast<uint64_t>(ts.tv_sec) * 1000000000ull + static_cast<uint64_t>(ts.tv_nsec);
#endif
}

thread_local bool t_producer_active = false;

// Snapshot the calling thread's work since its previous traced wait delivery, then start the next interval.
// Called under the kernel lock on the thread that signals or hands over the mutex.
ProducerCause producer_snapshot_locked(KThread& me) {
    ProducerCause out;
    const uint64_t now = static_cast<uint64_t>(qpc_now());
    const uint64_t cpu = producer_cpu_ns();
    if (!me.prod_trace) {
        me.prod_trace = true;
        me.prod_last_qpc = now;
        me.prod_last_cpu_ns = cpu;
        me.prod = ProducerCause{};
        if (current_thread() == &me) t_producer_active = true;
        return out;             // first delivery only sets the baseline; the next one measures the interval
    }
    const uint64_t wall = now >= me.prod_last_qpc ? ticks_to_ns(now - me.prod_last_qpc) : 0;
    const uint64_t cpu_d = cpu >= me.prod_last_cpu_ns ? cpu - me.prod_last_cpu_ns : 0;
    out = me.prod;
    out.valid = true;
    out.wall_ns = wall;
    out.cpu_ns = cpu_d;
    out.blocked_ns = wall > cpu_d ? wall - cpu_d : 0;
    me.prod = ProducerCause{};
    me.prod_last_qpc = now;
    me.prod_last_cpu_ns = cpu;
    if (current_thread() == &me) t_producer_active = true;
    return out;
}

void trace_reset_locked(KThread& t) {
    t.wait_trace = false;
    t.wait_mutex_queued = false;
    t.wait_trace_kind = 0;
    t.wait_have_signal = t.wait_have_handover = t.wait_have_wake = false;
    t.wait_reg_qpc = t.wait_signal_qpc = t.wait_handover_qpc = t.wait_wake_qpc = t.wait_resume_qpc = 0;
    t.wait_entry_mutex = t.wait_entry_key = t.wait_handover_mutex = 0;
    t.wait_signal_count = 0;
    t.wait_signal_lr = t.wait_signal_tid = t.wait_handover_lr = t.wait_handover_tid = 0;
    t.wait_signal_thread[0] = t.wait_handover_thread[0] = '\0';
    t.wait_signal_prod = ProducerCause{};
    t.wait_handover_prod = ProducerCause{};
    t.wait_entry_handles = 0;
    t.wait_entry_object_type = 0;
    t.wait_entry_handle = 0;
    t.wait_entry_object_generation = 0;
    t.wait_timeout_ns = 0;
    t.wait_sync_deadline_ns = 0;
    t.wait_sync_index = -1;
    t.wait_sync_result = 0;
    t.wait_sync_signal_op = 0;
    t.wait_sync_signal_lr = 0;
    t.wait_sync_notify_seq = 0;
    t.wait_sync_spurious = 0;
    t.wait_notify_qpc = 0;
    t.wait_notify_tid = 0;
    t.wait_notify_thread[0] = '\0';
}

// Registration of a blocking wait: bounded causal attribution on the presenting thread and on threads that
// have already delivered a traced wait (so a producer's own waits can be attributed when it later signals).
void trace_begin_locked(KThread& t, uint8_t kind, uint64_t t_entry, uint64_t mutex_word, uint64_t key_word) {
    ++t.wait_trace_seq;
    if (!hitch_on_game_present_thread() && !t.prod_trace) {
        if (t.wait_trace) {
            t.wait_trace = false;
            t.wait_trace_kind = 0;
        }
        return;
    }
    trace_reset_locked(t);
    t.wait_trace = true;
    t.wait_trace_kind = kind;
    t.wait_reg_qpc = t_entry ? t_entry : static_cast<uint64_t>(qpc_now());
    t.wait_entry_mutex = mutex_word;
    t.wait_entry_key = key_word;
}
void trace_signal_locked(KThread& t, uint32_t count, uint64_t caller_lr) {
    if (!t.wait_trace) return;
    KThread& me = self();
    t.wait_have_signal = true;
    t.wait_signal_qpc = static_cast<uint64_t>(qpc_now());
    t.wait_signal_count = count;
    t.wait_signal_lr = caller_lr;
    t.wait_signal_tid = me.id;
    std::snprintf(t.wait_signal_thread, sizeof t.wait_signal_thread, "%.23s", me.name.empty() ? "?" : me.name.c_str());
    if (&me != &t) t.wait_signal_prod = producer_snapshot_locked(me);
}
void trace_handover_locked(KThread& t, uint64_t mutex_word, uint64_t caller_lr, bool queued) {
    if (!t.wait_trace) return;
    KThread& me = self();
    t.wait_have_handover = true;
    t.wait_handover_qpc = static_cast<uint64_t>(qpc_now());
    t.wait_handover_mutex = mutex_word;
    t.wait_handover_lr = caller_lr;
    t.wait_handover_tid = me.id;
    t.wait_mutex_queued = queued;
    std::snprintf(t.wait_handover_thread, sizeof t.wait_handover_thread, "%.23s", me.name.empty() ? "?" : me.name.c_str());
    if (&me != &t) t.wait_handover_prod = producer_snapshot_locked(me);
}

// [kernel] wait_stats = <seconds> (env NXRT_KERNEL_WAIT_STATS, default 0 = off): per guest thread, how often it blocked in WaitForAddress,
// ArbitrateLock and WaitProcessWideKeyAtomic, for how long, and the wake latency (wake_thread to the thread running again with the kernel
// lock: the host's wake-up plus the lock), logged every <seconds>. Counted under g_k.
struct WaitStats {
    std::string name;
    int prio = 0, ideal = 0;
    uint64_t mask = 0;
    uint64_t waits[3] = {}, blocked[3] = {};           // per kind: blocks, QPC ticks blocked
    uint64_t woken = 0, spun = 0, lat_sum = 0, lat_max = 0, hist[8] = {};
};
constexpr int64_t kLatBoundsUs[7] = {5, 10, 20, 50, 100, 200, 500};
std::atomic<std::unordered_map<const KThread*, WaitStats>*> g_stats{nullptr};
std::unordered_map<const KThread*, int64_t> g_woken_at;   // g_k held; only while wait_stats is on

// [kernel] spin_us (env NXRT_KERNEL_SPIN_US, default 0 = off): a thread about to sleep in one of those waits first polls its wake flag
// this long with g_k released, so a signal that comes within it reaches the thread without the host's sleep and wake-up.
struct WaitTuning {
    int64_t hz = 1, spin = 0, stats_s = 0, lock_spin = 0;
};
void stats_report_loop(int64_t seconds);
const WaitTuning& wait_tuning() {      // first called before g_k is taken (config reads log)
    static const WaitTuning w = [] {
        WaitTuning v;
        LARGE_INTEGER f;
        QueryPerformanceFrequency(&f);
        v.hz = f.QuadPart;
        const int64_t us = config_get_int("kernel", "spin_us", 0);
        v.spin = us > 0 ? us * v.hz / 1000000 : 0;
        v.stats_s = config_get_int("kernel", "wait_stats", 0);
        // [kernel] lock_spin_us (experiment): ArbitrateLock first polls the mutex word this long without the kernel lock and
        // returns (the guest retries its compare-and-swap) when the owner has released it, before it queues as a waiter. A queued waiter is
        // handed the mutex and owns it until the host wakes it (5-10 us), so contended locks convoy; a spinner never makes that hand-over.
        const int64_t lus = config_get_int("kernel", "lock_spin_us", 0);
        v.lock_spin = lus > 0 ? lus * v.hz / 1000000 : 0;
        if (v.lock_spin) NXLOG_I("kernel", "ArbitrateLock polls the mutex word %lld us before queueing ([kernel] lock_spin_us)", static_cast<long long>(lus));
        if (v.spin) NXLOG_I("kernel", "waits spin %lld us before sleeping ([kernel] spin_us)", static_cast<long long>(us));
        if (v.stats_s > 0) {
            g_stats.store(new std::unordered_map<const KThread*, WaitStats>, std::memory_order_release);
            std::thread(stats_report_loop, v.stats_s).detach();
        }
        return v;
    }();
    return w;
}

void stats_report_loop(int64_t seconds) {
    const double us_per_tick = 1e6 / static_cast<double>(wait_tuning().hz);
    for (;;) {
        Sleep(static_cast<DWORD>(seconds * 1000));
        std::unordered_map<const KThread*, WaitStats> snap;
        AcquireSRWLockExclusive(&g_k);
        snap.swap(*g_stats.load(std::memory_order_acquire));
        ReleaseSRWLockExclusive(&g_k);
        std::vector<const WaitStats*> rows;
        for (auto& kv : snap) rows.push_back(&kv.second);
        std::sort(rows.begin(), rows.end(), [](const WaitStats* a, const WaitStats* b) {
            return a->blocked[0] + a->blocked[1] + a->blocked[2] > b->blocked[0] + b->blocked[1] + b->blocked[2];
        });
        for (const WaitStats* s : rows) {
            const uint64_t n = s->waits[0] + s->waits[1] + s->waits[2];
            if (!n) continue;
            char hist[160];
            int len = 0;
            for (int i = 0; i < 8 && s->woken; i++)
                len += std::snprintf(hist + len, sizeof hist - len, "%s%s%lld %.0f%%", i ? ", " : "", i < 7 ? "<" : ">=",
                                     static_cast<long long>(kLatBoundsUs[i < 7 ? i : 6]), 100.0 * s->hist[i] / s->woken);
            NXLOG_I("kernel", "waits in %llds: %s (prio %d, core %d of %llx) blocked %llu times %.1f ms (address %llu %.1f ms, mutex %llu %.1f ms, cv %llu %.1f ms), "
                    "spin caught %llu; woken %llu, wake latency mean %.1f us max %.0f us (us: %s)", static_cast<long long>(seconds), s->name.c_str(), s->prio,
                    s->ideal, static_cast<unsigned long long>(s->mask),
                    static_cast<unsigned long long>(n), (s->blocked[0] + s->blocked[1] + s->blocked[2]) * us_per_tick / 1000.0,
                    static_cast<unsigned long long>(s->waits[0]), s->blocked[0] * us_per_tick / 1000.0, static_cast<unsigned long long>(s->waits[1]),
                    s->blocked[1] * us_per_tick / 1000.0, static_cast<unsigned long long>(s->waits[2]), s->blocked[2] * us_per_tick / 1000.0,
                    static_cast<unsigned long long>(s->spun), static_cast<unsigned long long>(s->woken),
                    s->woken ? s->lat_sum * us_per_tick / static_cast<double>(s->woken) : 0.0, s->lat_max * us_per_tick, s->woken ? hist : "-");
        }
    }
}

}  // namespace

// One sleep on t's condition variable (g_k held, released while sleeping). On the thread set_blocked_hook names it sleeps 10 ms at most and,
// when that runs out, calls the hook with g_k released. Every caller loops and re-checks its condition, so a wake that comes while the hook
// runs is not lost.
void sleep_locked(KThread& t, DWORD ms) {
    void (*fn)() = g_blocked_fn.load(std::memory_order_acquire);
    if (fn && GetCurrentThreadId() == g_blocked_tid.load(std::memory_order_relaxed)) {
        if (!SleepConditionVariableSRW(thread_cv(t), &g_k, std::min<DWORD>(ms, 10), 0)) {
            ReleaseSRWLockExclusive(&g_k);
            fn();
            AcquireSRWLockExclusive(&g_k);
        }
        return;
    }
    SleepConditionVariableSRW(thread_cv(t), &g_k, ms, 0);
}

// Waits (g_k held, released while sleeping) until t.wake or the timeout; false on timeout.
bool block_on_wake(KThread& t, int64_t timeout_ns, int kind) {
    const int64_t until = timeout_ns < 0 ? 0 : now_ns() + timeout_ns;
    if (t.wake) {
        if (t.wait_trace) {
            const uint64_t now = static_cast<uint64_t>(qpc_now());
            if (!t.wait_have_wake) { t.wait_have_wake = true; t.wait_wake_qpc = now; }
            if (!t.wait_resume_qpc) t.wait_resume_qpc = now;
        }
        return true;
    }
    const WaitTuning& wt = wait_tuning();
    auto* stats = g_stats.load(std::memory_order_relaxed);
    const int64_t t0 = stats || wt.spin ? qpc_now() : 0;
    bool spun = false, slept = false;
    if (g_occ_on) occ_block(t, kind);
    if (wt.spin && timeout_ns != 0) {
        int64_t end = t0 + wt.spin;
        if (timeout_ns > 0 && timeout_ns < 1000000000) end = std::min(end, t0 + timeout_ns * wt.hz / 1000000000);
        ReleaseSRWLockExclusive(&g_k);
        while (!__atomic_load_n(&t.wake, __ATOMIC_ACQUIRE) && qpc_now() < end) YieldProcessor();
        AcquireSRWLockExclusive(&g_k);
        spun = t.wake;
    }
    auto done = [&](bool ok) {
        if (g_occ_on) occ_unblock(t);
        if (t.wait_trace && !t.wait_resume_qpc) t.wait_resume_qpc = static_cast<uint64_t>(qpc_now());
        if (stats) {
            const int64_t now = qpc_now();
            WaitStats& s = (*stats)[&t];
            if (s.name.empty()) s.name = t.name;
            s.prio = t.prio, s.ideal = t.ideal_core, s.mask = t.core_mask;
            s.waits[kind]++;
            s.blocked[kind] += static_cast<uint64_t>(now - t0);
            s.spun += spun;
            auto w = g_woken_at.find(&t);
            if (ok && slept && w != g_woken_at.end()) {
                const uint64_t lat = static_cast<uint64_t>(std::max<int64_t>(0, now - w->second));
                const double us = static_cast<double>(lat) * 1e6 / static_cast<double>(wt.hz);
                int b = 0;
                while (b < 7 && us >= static_cast<double>(kLatBoundsUs[b])) b++;
                s.woken++, s.lat_sum += lat, s.lat_max = std::max(s.lat_max, lat), s.hist[b]++;
            }
            if (w != g_woken_at.end()) g_woken_at.erase(w);
        }
        return ok;
    };
    while (!t.wake) {
        DWORD ms = INFINITE;
        if (timeout_ns >= 0) {
            int64_t rem = until - now_ns();
            if (rem <= 0) return done(false);
            int64_t m = (rem + 999999) / 1000000;
            ms = static_cast<DWORD>(m > 0x7FFFFFFE ? 0x7FFFFFFE : m);
        }
        sleep_locked(t, ms);
        slept = true;
    }
    return done(true);
}

void wake_thread(KThread& t, uint32_t result) {
    if (t.wait_trace && !t.wait_have_wake) {
        t.wait_have_wake = true;
        t.wait_wake_qpc = static_cast<uint64_t>(qpc_now());
    }
    __atomic_store_n(&t.wake, true, __ATOMIC_RELEASE);     // read without g_k by a thread spinning in block_on_wake
    t.wait_result = result;
    if (g_stats.load(std::memory_order_relaxed)) g_woken_at[&t] = qpc_now();
    if (g_occ_on && t.occ_group == 1) occ_main_woken();
    WakeConditionVariable(thread_cv(t));
}

void thread_mark_exited(KThread& t) {
    Guard g;
    t.exited = true;
    KThread& me = self();
    note_waitable_transition_locked(me, 3, 0);
    for (KThread* w : g_sync_waiters) WakeConditionVariable(thread_cv(*w));
}

void sync_reset() {
    Guard g;
    g_sync_waiters.clear();
    g_mutex_waiters.clear();
    g_cv_waiters.clear();
    g_addr_waiters.clear();
}

}  // namespace detail

using namespace detail;

std::string sync_wait_report() {
    // Called from the watchdog thread while the process may be frozen: never block on the kernel lock.
    if (!TryAcquireSRWLockExclusive(&g_k)) return "kernel sync report: the kernel lock is held (a thread is inside a sync call)\n";
    struct Release { ~Release() { ReleaseSRWLockExclusive(&g_k); } } release;
    std::string out = "kernel sync waiters:\n";
    char b[256];
    auto list = [&](const char* kind, const std::vector<KThread*>& v, uint64_t KThread::*field) {
        int dumped = 0;
        for (KThread* t : v) {
            const uint64_t a = t->*field;
            // For a condition-variable wait the mutex word says who holds it (the owner's tag): that is the other half of the deadlock.
            std::snprintf(b, sizeof b, "  %-18s %s (guest %llu) address 0x%llx value 0x%08x tag 0x%x wake %d mutex 0x%llx = 0x%08x\n", kind,
                          t->name.c_str(), static_cast<unsigned long long>(t->id), static_cast<unsigned long long>(a), a ? load32(a) : 0u, t->wait_tag,
                          t->wake ? 1 : 0, static_cast<unsigned long long>(t->wait_mutex), t->wait_mutex ? load32(t->wait_mutex) : 0u);
            out += b;
            // What the waiter is parked on: a SystemEvent has its type byte at +0x28 and its key at +0x20, so 0x60 bytes from
            // the key - 0x20 show the handle and any vtable the object carries (a name is not enough: this game waits on objects
            // of its own as well as on ours).
            if (a && dumped < 4 && (a & 3) == 0) {
                ++dumped;
                for (int row = 0; row < 4; ++row) {
                    const uint64_t base = a - 0x20 + static_cast<uint64_t>(row) * 16;
                    char hex[3 * 16 + 1] = {};
                    char asc[17] = {};
                    for (int i = 0; i < 16; ++i) {
                        const uint8_t byte = *reinterpret_cast<const uint8_t*>(static_cast<uintptr_t>(base + static_cast<uint64_t>(i)));
                        std::snprintf(hex + i * 3, 4, "%02x ", byte);
                        asc[i] = byte >= 32 && byte < 127 ? static_cast<char>(byte) : '.';
                    }
                    std::snprintf(b, sizeof b, "      %llx-20+%02x  %s %s\n", static_cast<unsigned long long>(a), row * 16, hex, asc);
                    out += b;
                }
            }
        }
    };
    list("WaitForAddress", g_addr_waiters, &KThread::wait_addr);
    list("process-wide key", g_cv_waiters, &KThread::wait_key);
    list("mutex hand-over", g_mutex_waiters, &KThread::wait_mutex);
    std::snprintf(b, sizeof b, "  WaitSynchronization waiters: %zu\n", g_sync_waiters.size());
    out += b;
    return out;
}

bool last_wait_cause(const KThread* t, WaitCause* out) {
    if (!out) return false;
    *out = WaitCause{};
    if (!t) return false;
    Guard g;
    if (!t->wait_trace || !t->wait_trace_kind) return false;
    WaitCause w;
    w.kind = t->wait_trace_kind;
    w.have_signal = t->wait_have_signal;
    w.have_handover = t->wait_have_handover;
    w.have_wake = t->wait_have_wake;
    w.mutex_queued = t->wait_mutex_queued;
    w.signal_count = t->wait_signal_count;
    w.signal_lr = t->wait_signal_lr;
    w.signal_thread_id = t->wait_signal_tid;
    w.handover_lr = t->wait_handover_lr;
    w.handover_thread_id = t->wait_handover_tid;
    std::snprintf(w.signal_thread, sizeof w.signal_thread, "%s", t->wait_signal_thread);
    std::snprintf(w.handover_thread, sizeof w.handover_thread, "%s", t->wait_handover_thread);
    w.entry_mutex_word = t->wait_entry_mutex;
    w.entry_key_word = t->wait_entry_key;
    w.handover_mutex_word = t->wait_handover_mutex;
    w.signal_prod = t->wait_signal_prod;
    w.handover_prod = t->wait_handover_prod;
    w.sync_handles = t->wait_entry_handles;
    w.sync_object_type = t->wait_entry_object_type;
    w.sync_object_handle = t->wait_entry_handle;
    w.sync_object_generation = t->wait_entry_object_generation;
    w.sync_timeout_ns = t->wait_timeout_ns;
    w.sync_deadline_ns = t->wait_sync_deadline_ns;
    w.sync_index = t->wait_sync_index;
    w.sync_result = t->wait_sync_result;
    w.sync_notify_thread_id = static_cast<uint32_t>(t->wait_notify_tid);
    std::snprintf(w.sync_notify_thread, sizeof w.sync_notify_thread, "%s", t->wait_notify_thread);
    w.sync_signal_op = t->wait_sync_signal_op;
    w.sync_signal_op_lr = t->wait_sync_signal_lr;
    w.sync_notify_seq = t->wait_sync_notify_seq;
    w.sync_spurious_wakes = t->wait_sync_spurious;
    w.sync_ambiguous_signal = false;
    auto delta = [](uint64_t a, uint64_t b) -> uint64_t { return a > b ? ticks_to_ns(a - b) : 0; };
    const uint64_t resume = t->wait_resume_qpc ? t->wait_resume_qpc : static_cast<uint64_t>(qpc_now());
    w.total_ns = delta(resume, t->wait_reg_qpc);
    if (w.have_signal) w.reg_to_signal_ns = delta(t->wait_signal_qpc, t->wait_reg_qpc);
    if (w.have_handover) w.reg_to_handover_ns = delta(t->wait_handover_qpc, t->wait_reg_qpc);
    if (w.have_signal && w.have_handover) w.signal_to_handover_ns = delta(t->wait_handover_qpc, t->wait_signal_qpc);
    const uint64_t event_qpc = w.have_handover ? t->wait_handover_qpc : (w.have_signal ? t->wait_signal_qpc : t->wait_reg_qpc);
    if (w.have_wake) w.handover_to_wake_ns = delta(t->wait_wake_qpc, event_qpc);
    if (w.have_wake && t->wait_resume_qpc) w.wake_to_run_ns = delta(t->wait_resume_qpc, t->wait_wake_qpc);
    if (w.kind == 4 && w.sync_timeout_ns > 0 && w.total_ns > static_cast<uint64_t>(w.sync_timeout_ns))
        w.sync_overshoot_ns = w.total_ns - static_cast<uint64_t>(w.sync_timeout_ns);
    *out = w;
    return true;
}

bool producer_trace_active() { return t_producer_active; }

void producer_note_svc(uint32_t number, uint64_t start_ticks, uint64_t end_ticks, uint64_t lr, uint64_t site0, uint64_t site1, uint64_t wait_seq) {
    if (!t_producer_active) return;
    KThread* t = current_thread();
    if (!t || !t->prod_trace) return;
    const uint64_t ns = end_ticks > start_ticks ? ticks_to_ns(end_ticks - start_ticks) : 0;
    ProducerCause& p = t->prod;
    ++p.svc_calls;
    p.svc_ns += ns;
    const bool ipc = number >= 0x21 && number <= 0x23;
    const bool wait = number == 0x0B || number == 0x18 || number == 0x1A || number == 0x1C || number == 0x34;
    if (ipc) p.svc_ipc_ns += ns;
    else if (wait) {
        p.svc_wait_ns += ns;
        if (number == 0x0B) p.svc_sleep_ns += ns;
        else if (number == 0x18) p.svc_sync_ns += ns;
        else if (number == 0x1A) p.svc_lock_ns += ns;
        else if (number == 0x1C) p.svc_cv_ns += ns;
        else p.svc_addr_ns += ns;
    } else p.svc_other_ns += ns;
    if (ns > p.max_svc_ns) {
        p.max_svc_ns = ns;
        p.max_svc = number;
        p.max_svc_lr = site0 ? site0 : lr;
        p.max_svc_lr2 = site1;
    }
    if (wait && ns > p.wait_ns) {
        p.wait_ns = ns;
        p.wait_svc = number;
        p.wait_lr = site0 ? site0 : lr;
        p.wait_lr2 = site1;
        p.wait_kind = 0;
        p.wait_peer_lr = 0;
        p.wait_peer_id = 0;
        p.wait_peer[0] = '\0';
        p.wait_sync_handles = 0;
        p.wait_sync_object = 0;
        p.wait_sync_index = -1;
        p.wait_sync_result = 0;
        p.wait_sync_timeout_ns = 0;
        p.wait_sync_overshoot_ns = 0;
        if (number == 0x18 || number == 0x1A || number == 0x1C || number == 0x34) {
            WaitCause wc;
            if (t->wait_trace_seq != wait_seq && last_wait_cause(t, &wc) && wc.kind) {
                p.wait_kind = wc.kind;
                if (wc.have_handover) {
                    p.wait_peer_lr = wc.handover_lr;
                    p.wait_peer_id = wc.handover_thread_id;
                    std::snprintf(p.wait_peer, sizeof p.wait_peer, "%s", wc.handover_thread);
                } else if (wc.have_signal) {
                    p.wait_peer_lr = wc.signal_lr;
                    p.wait_peer_id = wc.signal_thread_id;
                    std::snprintf(p.wait_peer, sizeof p.wait_peer, "%s", wc.signal_thread);
                }
                p.wait_sync_handles = wc.sync_handles;
                p.wait_sync_object = static_cast<uint8_t>(wc.sync_object_type);
                p.wait_sync_index = wc.sync_index;
                p.wait_sync_result = wc.sync_result;
                p.wait_sync_timeout_ns = wc.sync_timeout_ns;
                p.wait_sync_overshoot_ns = wc.sync_overshoot_ns;
            }
        }
    }
}

void producer_note_host_wait(uint64_t ticks, uint64_t lr) {
    if (!t_producer_active) return;
    KThread* t = current_thread();
    if (!t || !t->prod_trace) return;
    const uint64_t ns = ticks_to_ns(ticks);
    if (!ns) return;
    ProducerCause& p = t->prod;
    ++p.host_waits;
    p.host_wait_ns += ns;
    if (ns > p.host_max_ns) {
        p.host_max_ns = ns;
        p.host_max_lr = lr;
    }
}

uint32_t arbitrate_lock(uint32_t owner, uint64_t addr, uint32_t tag) {
    if (addr & 3) return kInvalidAddress;
    const WaitTuning& wt = wait_tuning();
    const uint64_t t_entry = (hitch_on_game_present_thread() || producer_trace_active()) ? static_cast<uint64_t>(qpc_now()) : 0;
    if (wt.lock_spin) {
        const int64_t end = qpc_now() + wt.lock_spin;
        for (uint32_t i = 0; load32(addr) == (owner | kHandleWaitMask); i++) {
            if ((i & 15) == 15 && qpc_now() >= end) break;
            YieldProcessor();
        }
    }
    Guard g;
    KThread& me = self();
    if (load32(addr) != (owner | kHandleWaitMask)) return kOk;      // the owner already released it: the caller retries in guest code
    trace_begin_locked(me, 1, t_entry, load32(addr), 0);
    me.wake = false;
    me.wait_mutex = addr;
    me.wait_tag = tag;
    g_mutex_waiters.push_back(&me);
    block_on_wake(me, -1, 1);
    return me.wait_result;
}

uint32_t arbitrate_unlock(uint64_t addr, uint64_t caller_lr) {
    if (addr & 3) return kInvalidAddress;
    Guard g;
    unlock_mutex(addr, caller_lr);
    return kOk;
}

uint32_t wait_process_wide_key(uint64_t mutex, uint64_t key, uint32_t tag, int64_t timeout_ns) {
    if (mutex & 3 || key & 3) return kInvalidAddress;
    const uint64_t t_entry = (hitch_on_game_present_thread() || producer_trace_active()) ? static_cast<uint64_t>(qpc_now()) : 0;
    wait_tuning();
    Guard g;
    KThread& me = self();
    // Like Horizon: the condition variable's "has waiters" word is written BEFORE the mutex is released. The SDK's Signal/Broadcast
    // read that word in guest code and skip the SVC when it is 0; the other order lost wake-ups (Wonder: a thread took the freed mutex,
    // posted, saw 0, and the waiter then slept forever).
    trace_begin_locked(me, 2, t_entry, load32(mutex), load32(key));
    me.wake = false;
    me.wait_mutex = mutex;
    me.wait_key = key;
    me.wait_tag = tag;
    me.wait_result = 0;
    g_cv_waiters.push_back(&me);
    store32(key, 1);
    unlock_mutex(mutex);
    if (timeout_ns == 0 || !block_on_wake(me, timeout_ns, 2)) {
        // Timed out (not handed the mutex): leave the condition variable or the mutex queue a signal moved us to, return without
        // the mutex (the SDK re-locks it itself: TimedWait -> InternalCriticalSection::Enter).
        remove_from(g_cv_waiters, &me);
        remove_from(g_mutex_waiters, &me);
        bool others = std::any_of(g_cv_waiters.begin(), g_cv_waiters.end(), [&](KThread* t) { return t->wait_key == key; });
        if (!others) store32(key, 0);
        if (me.wait_trace && !me.wait_resume_qpc) me.wait_resume_qpc = static_cast<uint64_t>(qpc_now());
        return kTimedOut;
    }
    return me.wait_result;
}

namespace {
std::mutex g_watch_mu;
std::vector<uint64_t> g_watch;
}  // namespace

void watch_system_event(uint64_t ev) {
    if (!ev) return;
    std::lock_guard<std::mutex> lk(g_watch_mu);
    if (g_watch.size() < 8 && std::find(g_watch.begin(), g_watch.end(), ev) == g_watch.end()) g_watch.push_back(ev);
}

void clear_watched_system_events() {
    std::lock_guard<std::mutex> lk(g_watch_mu);
    g_watch.clear();
}

size_t watched_system_events(uint64_t* out, size_t max) {
    std::lock_guard<std::mutex> lk(g_watch_mu);
    const size_t n = std::min(max, g_watch.size());
    std::copy(g_watch.begin(), g_watch.begin() + static_cast<ptrdiff_t>(n), out);
    return n;
}

bool any_waiter_on(uint64_t key) {
    Guard g;
    return std::any_of(g_cv_waiters.begin(), g_cv_waiters.end(), [&](KThread* t) { return t->wait_key == key; });
}

void signal_system_event(uint64_t ev) {
    if (!ev) return;
    // +0x20 is the futex word of nn::os::SystemEventType: waiters park on it, so signal there as the console does. The handle
    // covers the callers that wait on the readable handle instead (services attach host events that way).
    // The type byte at +0x28 picks manual (0) or auto (1) clear; both keep the signalled word at +0x10 and park waiters on the
    // process-wide key at +0x20 - read off the lifted nn::os::SignalSystemEvent (sdk 0x75000866f8): it locks +0x1C, sets the low
    // byte of +0x10 when that is 0, then wakes +0x20. A wake without that byte leaves the waiter sleeping again (measured: the
    // movie player stayed parked on its own key for 10 s while every signal arrived).
    if (!(*reinterpret_cast<const uint8_t*>(static_cast<uintptr_t>(ev + 0x10))))
        *reinterpret_cast<uint8_t*>(static_cast<uintptr_t>(ev + 0x10)) = 1;
    {
        static std::atomic<uint64_t> n{0};
        const uint64_t k = n.fetch_add(1);
        if (k < 8 || k % 600 == 0) NXLOG_I("kernel", "signal_system_event 0x%llx: futex 0x%llx (call %llu)", static_cast<unsigned long long>(ev),
                                          static_cast<unsigned long long>(ev + 0x20), static_cast<unsigned long long>(k));
    }
    // The SDK signals under the event's critical section at +0x1C, which makes check-and-sleep atomic against a signal. We are
    // outside guest code, so a signal that lands between the waiter's check and its sleep is lost: set the word and wake again
    // while a waiter is still parked there (a bounded retry, not a spin).
    for (int attempt = 0; attempt < 4 && any_waiter_on(ev + 0x20); ++attempt) {
        *reinterpret_cast<uint8_t*>(static_cast<uintptr_t>(ev + 0x10)) = 1;
        signal_process_wide_key(ev + 0x20, 1);
        if (attempt + 1 < 4) SwitchToThread();
    }
    const uint32_t h = *reinterpret_cast<const uint32_t*>(static_cast<uintptr_t>(ev));
    if (h) {
        auto k = handle_as<KEvent>(h);
        if (k) {
            k->state->signaled = true;
            notify_waitable_changed(2, 0);
        }
    }
}

uint32_t signal_process_wide_key(uint64_t key, int32_t count, uint64_t caller_lr) {
    if (key & 3) return kInvalidAddress;
    Guard g;
    int n = 0;
    while (count <= 0 || n < count) {
        KThread* t = pick_best(g_cv_waiters, &KThread::wait_key, key);
        if (!t) break;
        remove_from(g_cv_waiters, t);
        n++;
        if (t->wait_trace) trace_signal_locked(*t, count > 0 ? static_cast<uint32_t>(count) : 0, caller_lr);
        // Try to give it the mutex right away.
        for (;;) {
            uint32_t v = load32(t->wait_mutex);
            if (v == 0) {
                if (!cas32(t->wait_mutex, 0, t->wait_tag)) continue;
                if (t->wait_trace) t->wait_handover_mutex = t->wait_tag;
                wake_thread(*t);
                break;
            }
            if (!(v & kHandleWaitMask) && !cas32(t->wait_mutex, v, v | kHandleWaitMask)) continue;
            if (t->wait_trace) t->wait_mutex_queued = true;
            g_mutex_waiters.push_back(t);
            break;
        }
    }
    bool others = std::any_of(g_cv_waiters.begin(), g_cv_waiters.end(), [&](KThread* t) { return t->wait_key == key; });
    if (!others) store32(key, 0);
    return kOk;
}

uint32_t wait_for_address(uint64_t addr, uint32_t type, int32_t value, int64_t timeout_ns) {
    if (addr & 3) return kInvalidAddress;
    if (type > 2) return kInvalidEnum;
    const uint64_t t_entry = (hitch_on_game_present_thread() || producer_trace_active()) ? static_cast<uint64_t>(qpc_now()) : 0;
    wait_tuning();
    Guard g;
    KThread& me = self();
    int32_t cur = static_cast<int32_t>(load32(addr));
    switch (type) {
        case 0:  // WaitIfLessThan
            if (!(cur < value)) return kInvalidState;
            break;
        case 1:  // DecrementAndWaitIfLessThan: one atomic step, as the kernel's exclusive load/store loop (guest threads change the word
                 // with their own atomics without the kernel lock; a plain load and store lost their updates)
            for (;;) {
                if (!(cur < value)) return kInvalidState;
                if (cas32(addr, static_cast<uint32_t>(cur), static_cast<uint32_t>(cur) - 1u)) break;
                cur = static_cast<int32_t>(load32(addr));
            }
            break;
        case 2:  // WaitIfEqual
            if (cur != value) return kInvalidState;
            break;
    }
    if (timeout_ns == 0) return kTimedOut;
    trace_begin_locked(me, 3, t_entry, load32(addr), 0);
    me.wake = false;
    me.wait_addr = addr;
    me.wait_result = 0;
    g_addr_waiters.push_back(&me);
    if (!block_on_wake(me, timeout_ns)) {
        remove_from(g_addr_waiters, &me);
        if (me.wait_trace && !me.wait_resume_qpc) me.wait_resume_qpc = static_cast<uint64_t>(qpc_now());
        return kTimedOut;
    }
    return me.wait_result;
}

uint32_t signal_to_address(uint64_t addr, uint32_t type, int32_t value, int32_t count, uint64_t caller_lr) {
    if (addr & 3) return kInvalidAddress;
    if (type > 2) return kInvalidEnum;
    Guard g;
    int waiters = static_cast<int>(std::count_if(g_addr_waiters.begin(), g_addr_waiters.end(), [&](KThread* t) { return t->wait_addr == addr; }));
    switch (type) {
        case 0:  // Signal
            break;
        case 1:  // SignalAndIncrementIfEqual
            if (!cas32(addr, static_cast<uint32_t>(value), static_cast<uint32_t>(value + 1))) return kInvalidState;
            break;
        case 2: {  // SignalAndModifyByWaitingCountIfEqual
            int32_t updated;
            if (count <= 0)
                updated = waiters ? value - 2 : value + 1;
            else if (waiters)
                updated = waiters <= count ? value - 1 : value;
            else
                updated = value + 1;
            if (!cas32(addr, static_cast<uint32_t>(value), static_cast<uint32_t>(updated))) return kInvalidState;
            break;
        }
    }
    int n = 0;
    while (count <= 0 || n < count) {
        KThread* t = pick_best(g_addr_waiters, &KThread::wait_addr, addr);
        if (!t) break;
        remove_from(g_addr_waiters, t);
        if (t->wait_trace) trace_signal_locked(*t, count > 0 ? static_cast<uint32_t>(count) : 0, caller_lr);
        wake_thread(*t);
        n++;
    }
    return kOk;
}

uint32_t wait_synchronization(const uint32_t* handles, int32_t count, int64_t timeout_ns, int32_t* index_out) {
    if (count < 0 || count > 0x40) return kOutOfRange;
    std::vector<std::shared_ptr<KObject>> objs;
    for (int i = 0; i < count; i++) {
        auto o = handle_get(handles[i]);
        if (!o) {
            if (index_out) *index_out = -1;
            return kInvalidHandle;
        }
        objs.push_back(std::move(o));
    }
    auto ready = [&]() -> int {
        for (int i = 0; i < count; i++)
            if (objs[i]->signaled()) return i;
        return -1;
    };
    const int64_t until = timeout_ns <= 0 ? 0 : now_ns() + timeout_ns;
    const bool trace_req = hitch_on_game_present_thread() || producer_trace_active();
    const uint64_t t_entry = trace_req ? static_cast<uint64_t>(qpc_now()) : 0;
    Guard g;
    KThread& me = self();
    SyncWaitTrace trace;
    trace.owner = &me;
    trace.count = count;
    for (int i = 0; i < count; ++i) {
        trace.objs[i] = objs[i].get();
        trace.handles[i] = handles[i];
        trace.generations[i] = objs[i]->generation;
        trace.types[i] = static_cast<uint8_t>(objs[i]->type());
        trace.signaled[i] = objs[i]->signaled();
    }
    bool trace_started = false;
    uint32_t spurious = 0;
    auto finish = [&](uint32_t result, int32_t index) -> uint32_t {
        if (trace_started) {
            me.wait_sync_spurious = spurious;
            if (index >= 0 && index < count) {
                me.wait_entry_handle = trace.handles[index];
                me.wait_entry_object_type = trace.types[index];
                me.wait_entry_object_generation = trace.generations[index];
                if (trace.notified[index]) {
                    me.wait_have_signal = true;
                    me.wait_signal_qpc = trace.notify_qpc[index];
                    me.wait_signal_count = 1;
                    me.wait_signal_lr = trace.notify_lr[index];
                    me.wait_signal_tid = trace.notify_tid[index];
                    std::snprintf(me.wait_signal_thread, sizeof me.wait_signal_thread, "%.23s", trace.notify_thread[index]);
                    me.wait_sync_signal_op = trace.notify_op[index];
                    me.wait_sync_signal_lr = trace.notify_lr[index];
                    me.wait_sync_notify_seq = trace.notify_seq[index];
                    me.wait_notify_qpc = trace.notify_qpc[index];
                    me.wait_notify_tid = trace.notify_tid[index];
                    std::snprintf(me.wait_notify_thread, sizeof me.wait_notify_thread, "%.23s", trace.notify_thread[index]);
                }
            } else {
                me.wait_entry_handle = 0;
                me.wait_entry_object_type = 0;
                me.wait_entry_object_generation = 0;
            }
        } else if (trace_req && index >= 0 && index < count) {
            me.wait_entry_handle = handles[index];
            me.wait_entry_object_type = static_cast<uint32_t>(objs[index]->type());
            me.wait_entry_object_generation = objs[index]->generation;
        }
        me.wait_sync_result = result;
        me.wait_sync_index = index;
        if (me.wait_trace && !me.wait_resume_qpc) me.wait_resume_qpc = static_cast<uint64_t>(qpc_now());
        if (index_out) *index_out = index;
        return result;
    };
    g_sync_waiters.push_back(&me);
    struct Leave {
        KThread* t;
        SyncWaitTrace* trace;
        ~Leave() {
            set_sync_trace_locked(trace, false);
            remove_from(g_sync_waiters, t);
        }
    } leave{&me, &trace};
    bool have_slept = false;
    for (;;) {
        if (me.cancel_sync) {
            me.cancel_sync = false;
            return finish(kCancelled, -1);
        }
        int i = ready();
        if (i >= 0) {
            objs[i]->consume();
            return finish(kOk, i);
        }
        if (timeout_ns == 0) return finish(kTimedOut, -1);
        DWORD ms = INFINITE;
        if (timeout_ns > 0) {
            int64_t rem = until - now_ns();
            if (rem <= 0) return finish(kTimedOut, -1);
            int64_t m = (rem + 999999) / 1000000;
            ms = static_cast<DWORD>(m > 0x7FFFFFFE ? 0x7FFFFFFE : m);
        }
        if (trace_started && have_slept) {
            ++spurious;
            have_slept = false;
        }
        if (t_entry && !trace_started) {
            trace_begin_locked(me, 4, t_entry, 0, 0);
            me.wait_entry_handles = static_cast<uint32_t>(count);
            me.wait_timeout_ns = timeout_ns;
            me.wait_sync_deadline_ns = timeout_ns > 0 ? static_cast<uint64_t>(until) : 0;
            if (me.wait_trace) set_sync_trace_locked(&trace, true);
            trace_started = true;
        }
        sleep_locked(me, ms);
        have_slept = true;
        if (trace_started) {
            me.wait_have_wake = true;
            me.wait_wake_qpc = static_cast<uint64_t>(qpc_now());
        }
    }
}
namespace detail {
void (*blocked_hook_here())() {
    void (*fn)() = g_blocked_fn.load(std::memory_order_acquire);
    return fn && GetCurrentThreadId() == g_blocked_tid.load(std::memory_order_relaxed) ? fn : nullptr;
}
}  // namespace detail

void set_blocked_hook(uint32_t host_tid, void (*fn)()) {
    g_blocked_tid.store(host_tid, std::memory_order_relaxed);
    g_blocked_fn.store(fn, std::memory_order_release);
}

uint32_t cancel_synchronization(uint32_t thread_handle) {
    auto t = handle_as<KThread>(thread_handle);
    if (!t) return kInvalidHandle;
    Guard g;
    t->cancel_sync = true;
    if (std::find(g_sync_waiters.begin(), g_sync_waiters.end(), t.get()) != g_sync_waiters.end()) WakeConditionVariable(thread_cv(*t));
    return kOk;
}

void notify_waitable_changed(uint32_t signal_op, uint64_t signal_lr) {
    Guard g;
    KThread& me = self();
    note_waitable_transition_locked(me, signal_op, signal_lr);
    for (KThread* t : g_sync_waiters) {
        WakeConditionVariable(thread_cv(*t));
    }
}
// ---- gauges (include/nxrt/gauge.h): wait-queue lengths ----
namespace {
// Removes its gauge when the file's statics are torn down (declared after the wait queues, so it goes first).
struct GaugeHook {
    const char* name;
    GaugeHook(const char* n, std::function<int64_t()> f) : name(n) { nxrt::gauge_register(n, std::move(f)); }
    ~GaugeHook() { nxrt::gauge_unregister(name); }
};

// Length of one wait queue under the kernel lock. The sampler never waits for the kernel lock: -1 while a thread holds it.
int64_t queue_len(const std::vector<KThread*>& v) {
    if (!TryAcquireSRWLockExclusive(&g_k)) return -1;
    const int64_t n = static_cast<int64_t>(v.size());
    ReleaseSRWLockExclusive(&g_k);
    return n;
}

GaugeHook gauge_wait_sync("kernel.waiters_sync", [] { return queue_len(g_sync_waiters); });
GaugeHook gauge_wait_mutex("kernel.waiters_mutex", [] { return queue_len(g_mutex_waiters); });
GaugeHook gauge_wait_cv("kernel.waiters_cv", [] { return queue_len(g_cv_waiters); });
GaugeHook gauge_wait_addr("kernel.waiters_addr", [] { return queue_len(g_addr_waiters); });
}  // namespace

}  // namespace nxrt::kernel