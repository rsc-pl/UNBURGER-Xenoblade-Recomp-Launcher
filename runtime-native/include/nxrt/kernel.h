// SPDX-License-Identifier: GPL-3.0-or-later
// A small Horizon kernel: result codes, kernel objects and the handle table, guest threads (one Win32 thread per guest thread,
// console core model), and the 19.2 MHz system tick. The SVC dispatcher lives in svc.h, IPC sessions in ipc.h.
// Pattern from SuperMarioWonderRecomp runtime/src/kernel.cpp + kernel_state.h (MIT) and smo-recomp runtime/os/os_threads.c (GPL-3.0).
#pragma once
#include <atomic>
#include <cstdint>
#include <memory>
#include <string>
#include <vector>

#include "nxrt/abi.h"

namespace nxrt::kernel {
// diag/crash.cpp: whether MapPhysicalMemory granted the page (see svc_memory.cpp).
bool physical_page_granted(uint64_t addr);

// ---- result codes (module | description << 9; the low 9 bits are the module, kernel = 1) ----------------------------------
constexpr uint32_t make_result(uint32_t module, uint32_t desc) { return module | (desc << 9); }
// Values from Atmosphere libvapours svc_results.hpp (module 1): description numbers below.
constexpr uint32_t kOk = 0;
constexpr uint32_t kNotImplemented = 0x4201;     // 33: what a kernel answers for an SVC number it does not implement
constexpr uint32_t kInvalidSize = 0xCA01;        // 101
constexpr uint32_t kInvalidAddress = 0xCC01;     // 102
constexpr uint32_t kOutOfResource = 0xCE01;      // 103
constexpr uint32_t kOutOfMemory = 0xD001;        // 104
constexpr uint32_t kOutOfHandles = 0xD201;       // 105
constexpr uint32_t kInvalidMemoryState = 0xD401; // 106 (InvalidCurrentMemory)
constexpr uint32_t kInvalidPermission = 0xD801;  // 108
constexpr uint32_t kInvalidMemoryRegion = 0xDC01;// 110
constexpr uint32_t kInvalidPriority = 0xE001;    // 112
constexpr uint32_t kInvalidCoreId = 0xE201;      // 113
constexpr uint32_t kInvalidHandle = 0xE401;      // 114
constexpr uint32_t kInvalidPointer = 0xE601;     // 115
constexpr uint32_t kInvalidCombination = 0xE801; // 116
constexpr uint32_t kTimedOut = 0xEA01;           // 117
constexpr uint32_t kCancelled = 0xEC01;          // 118
constexpr uint32_t kOutOfRange = 0xEE01;         // 119
constexpr uint32_t kInvalidEnum = 0xF001;        // 120
constexpr uint32_t kNotFound = 0xF201;           // 121
constexpr uint32_t kSessionClosed = 0xF601;      // 123
constexpr uint32_t kInvalidState = 0xFA01;       // 125
constexpr uint32_t kStubService = make_result(0x1D5, 0x5E5);   // 0x0BCBD5: "an nxrt stub service answered": never a real Horizon result

constexpr uint32_t kPseudoCurrentThread = 0xFFFF8000;
constexpr uint32_t kPseudoCurrentProcess = 0xFFFF8001;
constexpr uint32_t kHandleWaitMask = 0x40000000;   // set in a guest mutex word while there are waiters

// ---- objects ---------------------------------------------------------------------------------------------------------------
enum class ObjType { Unknown, Thread, Event, Session, SharedMemory, TransferMemory, Process, Port };

inline uint64_t next_kernel_object_generation() {
    static std::atomic<uint64_t> n{1};
    return n.fetch_add(1, std::memory_order_relaxed);
}

struct KObject {
    const uint64_t generation = next_kernel_object_generation();
    virtual ~KObject() = default;
    virtual ObjType type() const { return ObjType::Unknown; }
    virtual bool signaled() const { return false; }        // for WaitSynchronization
    virtual void consume() {}                              // called on the object WaitSynchronization returned
};

struct EventState {
    bool signaled = false;
};
struct KEvent : KObject {                                  // readable and writable handles share `state`
    std::shared_ptr<EventState> state = std::make_shared<EventState>();
    bool writable = false;
    ObjType type() const override { return ObjType::Event; }
    bool signaled() const override { return state->signaled; }
};

struct KSharedMemory : KObject {
    uint64_t size = 0;
    uint64_t host = 0;           // backing memory (kernel region) the service writes to
    std::string name;
    ObjType type() const override { return ObjType::SharedMemory; }
};

struct KTransferMemory : KObject {
    uint64_t addr = 0, size = 0;
    ObjType type() const override { return ObjType::TransferMemory; }
};

// ---- handle table ------------------------------------------------------------------------------------------------------------
uint32_t handle_add(std::shared_ptr<KObject> o);          // 0 when the table is full; handles start at 0x10000 (Horizon-like opaque values)
std::shared_ptr<KObject> handle_get(uint32_t h);          // resolves kPseudoCurrentThread to the calling guest thread
void handle_close(uint32_t h);
size_t handle_count();
template <class T>
std::shared_ptr<T> handle_as(uint32_t h) { return std::dynamic_pointer_cast<T>(handle_get(h)); }
void handles_reset();                                      // tests

// ---- guest threads ---------------------------------------------------------------------------------------------------------
// Bounded producer-side attribution: one thread's work between two wait-delivery events (a signal or a mutex
// handover). The thread that delivers a traced wait is timed from its previous delivery to the current one.
// Only fixed-size counters are used; the thread itself updates them and the kernel snapshots them under its lock.
struct ProducerCause {
    bool valid = false;                 // an interval was measured since the previous delivery of this thread
    uint32_t svc_calls = 0;
    uint32_t max_svc = 0;               // slowest SVC number in the interval, 0 if none
    uint8_t wait_kind = 0;              // tracked wait of the longest wait: 1 ArbitrateLock, 2 WaitProcessWideKeyAtomic, 3 WaitForAddress, 4 WaitSynchronization
    uint32_t wait_svc = 0;              // longest wait SVC in the interval (SleepThread, WaitSynchronization, ArbitrateLock, WaitProcessWideKeyAtomic, WaitForAddress)
    uint32_t host_waits = 0;            // slow nn::os::LockBusyMutex waits on this thread
    uint64_t wall_ns = 0;               // interval since the previous traced delivery
    uint64_t cpu_ns = 0;                // this thread's CPU time in the interval
    uint64_t blocked_ns = 0;            // wall - cpu (saturating); includes runqueue delay
    uint64_t svc_ns = 0;                // wall time inside SVCs
    uint64_t svc_ipc_ns = 0;            // SendSyncRequest / SendSyncRequestWithUserBuffer / SendAsyncRequestWithUserBuffer
    uint64_t svc_wait_ns = 0;           // the five blocking wait SVCs
    uint64_t svc_other_ns = 0;          // every other SVC (memory, handles, time, ...)
    uint64_t svc_sleep_ns = 0, svc_sync_ns = 0, svc_lock_ns = 0, svc_cv_ns = 0, svc_addr_ns = 0;
    uint64_t max_svc_ns = 0, max_svc_lr = 0, max_svc_lr2 = 0;
    uint64_t wait_ns = 0, wait_lr = 0, wait_lr2 = 0;
    uint64_t wait_peer_lr = 0, wait_peer_id = 0;
    char wait_peer[24] = {};
    // WaitSynchronization dependency identity: the waited object set, the object kind, the result
    // and index, the requested timeout and the overshoot beyond it.
    uint32_t wait_sync_handles = 0;
    uint8_t wait_sync_object = 0;
    int32_t wait_sync_index = -1;
    uint32_t wait_sync_result = 0;
    int64_t wait_sync_timeout_ns = 0;
    uint64_t wait_sync_overshoot_ns = 0;
    uint64_t host_wait_ns = 0, host_max_ns = 0, host_max_lr = 0;
};

struct KThread : KObject {
    uint64_t id = 0;                    // svcGetThreadId value
    uint32_t handle = 0;
    std::string name;
    alignas(16) ::Ctx ctx{};            // guest registers of this thread
    uint64_t tls = 0;                   // TLS region (TPIDRRO_EL0), 0x200 bytes; +0x1F0 holds the thread pointer (nn::os convention)
    uint64_t tp_block = 0;              // static TLS block (TPIDR_EL0 points here)
    uint64_t entry = 0, arg = 0, stack_top = 0;
    int prio = 44;                      // HOS priority 0 (highest) .. 63; applications use 28..59 (nn::os 0..31 = prio - 28)
    int ideal_core = 0;                 // console core 0..2 the thread prefers (-1 none)
    uint64_t core_mask = 1;             // console cores the thread may run on (bit n = core n)
    void* host_handle = nullptr;        // Win32 thread handle (owned by the thread object)
    uint32_t host_tid = 0;
    bool started = false, cancel_sync = false;
    std::atomic<bool> exited{false};    // written under the kernel lock (thread_mark_exited), read under the thread-list lock and elsewhere
    std::atomic<bool> aged{false};      // starvation guard (starvation_guard.cpp): the host leaves this thread ready, so its yields keep the processor
    std::atomic<uint64_t> host_affinity{0};   // the host affinity mask sched_apply (or a starvation boost) last gave the host thread
    std::atomic<int> last_proc{-1};     // host processor the thread was on at its last SVC (svc_dispatch), for the starvation line
    int occ_group = 0;                  // [kernel] occupancy (occupancy.cpp): 0 none, 1 main, 2.. a named game pool; set before the thread starts
    // wait state, protected by the kernel lock (kernel_sync.cpp)
    bool wake = false;
    uint32_t wait_result = 0;
    uint64_t wait_mutex = 0, wait_key = 0, wait_addr = 0;
    uint32_t wait_tag = 0;
    // Causal wait attribution, recorded only while the calling thread is the game's presenting thread (hitch_on_game_present_thread()).
    // All fields are protected by the kernel lock and reset by the next blocking wait of this thread.
    bool wait_trace = false;
    bool wait_mutex_queued = false;
    uint8_t wait_trace_kind = 0;          // 1 ArbitrateLock, 2 WaitProcessWideKeyAtomic, 3 WaitForAddress, 4 WaitSynchronization
    bool wait_have_signal = false, wait_have_handover = false, wait_have_wake = false;
    uint64_t wait_reg_qpc = 0, wait_signal_qpc = 0, wait_handover_qpc = 0, wait_wake_qpc = 0, wait_resume_qpc = 0;
    uint64_t wait_entry_mutex = 0, wait_entry_key = 0, wait_handover_mutex = 0;
    // WaitSynchronization object set and result, captured under the kernel lock.
    uint32_t wait_entry_handles = 0, wait_entry_object_type = 0;
    uint64_t wait_entry_handle = 0;
    uint64_t wait_entry_object_generation = 0;
    int64_t wait_timeout_ns = 0;
    uint64_t wait_sync_deadline_ns = 0;
    int32_t wait_sync_index = -1;
    uint32_t wait_sync_result = 0;
    uint32_t wait_sync_signal_op = 0;
    uint64_t wait_sync_signal_lr = 0;
    uint32_t wait_sync_notify_seq = 0;
    uint32_t wait_sync_spurious = 0;
    uint64_t wait_notify_qpc = 0, wait_notify_tid = 0;
    char wait_notify_thread[24] = {};
    uint32_t wait_signal_count = 0;
    uint64_t wait_signal_lr = 0, wait_signal_tid = 0, wait_handover_lr = 0, wait_handover_tid = 0;
    char wait_signal_thread[24] = {};
    char wait_handover_thread[24] = {};
    uint64_t wait_trace_seq = 0;          // incremented by every registered blocking wait; lets the SVC timer tell a blocked call from a fast return
    ProducerCause wait_signal_prod;       // the signaler's work before this wait's signal
    ProducerCause wait_handover_prod;     // the handover actor's work before this wait's mutex handover
    // Producer-side attribution for this thread once it has delivered a traced wait. The thread updates prod;
    // the other fields are written by that thread under the kernel lock when it signals or hands over a wait.
    bool prod_trace = false;
    uint64_t prod_last_qpc = 0, prod_last_cpu_ns = 0;
    ProducerCause prod;
    void* cv_storage[1] = {nullptr};    // CONDITION_VARIABLE is pointer sized: this thread's own wake-up (kernel_sync.cpp)
    std::weak_ptr<KThread> self;
    ~KThread() override;                // closes host_handle
    ObjType type() const override { return ObjType::Thread; }
    bool signaled() const override { return exited; }
};

struct ThreadParams {
    uint64_t entry = 0, arg = 0, stack_top = 0;
    int prio = 44;
    int core = -2;                       // -2: the process default core (0)
    std::string name;
    uint64_t host_stack_bytes = 0;       // 0: [threads] host_stack_mb (default 64) MiB: lifted code nests deeply
};

// Creates the thread object (TLS region and static TLS block included) without starting it. Returns its handle, 0 on failure.
uint32_t thread_create(const ThreadParams& p);
// Starts the host thread: it registers with diag, applies the console core/priority model, runs entry(arg) through dispatch_call
// with sp = stack_top and exits when the function returns (like svcExitThread).
uint32_t thread_start(uint32_t handle);                    // result code
[[noreturn]] void thread_exit();                           // svcExitThread for the calling guest thread
// Turns the calling host thread into the main guest thread (stack allocated in the kernel region). Returns its handle.
uint32_t main_thread_adopt(uint64_t stack_size, const char* name = "main");
void main_thread_release();                                // the adopted main thread is done: unregisters it from diag and marks it exited
KThread* current_thread();                                 // nullptr on a host thread that is not a guest thread
::Ctx* current_ctx();                                      // current_thread()->ctx or nullptr
std::vector<std::shared_ptr<KThread>> threads();           // every thread ever created and not yet destroyed
bool thread_join(uint32_t handle, uint32_t timeout_ms);    // host-side wait for the thread to finish (tests, shutdown)
void kernel_reset();                                       // tests: join/forget threads, clear handles, sync state (no thread may run guest code)
uint64_t thread_count_running();                           // started and not yet exited
bool thread_set_priority(KThread& t, int hos_prio);       // updates the object and the host thread
int app_core_count();                 // application cores: 3 (Switch 1) or 6 (Switch 2); [sched] app_cores overrides (threads.md)
bool thread_set_core_mask(KThread& t, int ideal_core, uint64_t mask);   // console cores; false when mask has no usable core

// ---- scheduling model (console cores) ----------------------------------------------------------------------------------------
// The console runs the highest-priority ready thread on each of its three application cores. The model gives every console core one host
// processor and maps HOS priorities onto six Windows priority bands. [sched] affinity = soft (default): that processor is the thread's ideal
// processor and its affinity is the whole pool, so a ready thread runs on any idle processor; strict: the affinity is pinned to it.
struct SchedInfo {
    bool active = false;                 // false: fewer usable host processors than console cores, or [sched] console_cores = 0
    bool soft = false;                   // [sched] affinity = soft: affinity `pool`, ideal processor = the core's processor
    int cores = 3;                       // application cores of the console: 3 (Switch 1), 6 (Switch 2)
    uint64_t host_masks[16] = {};        // host processor per console core (the first `cores` are used): the affinity (strict) or ideal processor (soft)
    uint64_t pool = 0;                   // host processors a guest thread may use under soft (and during a starvation boost under strict)
    int slot = -1;                       // processor slot taken (-1: shared / explicit mask)
};
SchedInfo sched_info();                  // initialises on first use
int sched_host_priority(int hos_prio);   // THREAD_PRIORITY_* for a HOS priority under the model (nn::os prio = hos - 28)
// Which console core the calling thread is on right now: the core of its host processor (strict), or its ideal core (soft, or off-model processor).
int sched_current_core();
// Process priority class. [sched] priority_class = auto | high | above_normal | normal (default auto: high when `interactive`, i.e. a person
// is playing in a window, otherwise left alone). The guest threads are pinned and run with Windows' wake-up boost off, so under
// background CPU load a woken thread waits a full scheduler quantum for its processor (debug 180, S10 measurements: 100 to 200 ms
// stalls and half the frame rate with every core busy); a class above the background keeps the hand-overs immediate.
void sched_set_process_priority(bool interactive);
void sched_apply(KThread& t);            // (re)applies affinity + priority of t to its host thread
std::string sync_wait_report();          // the guest threads blocked in WaitForAddress / process-wide keys / mutex hand-overs, with the word each waits on (watchdog dump; never blocks)
void yield_host();                       // the calling thread offers its processor to another ready thread (SwitchToThread), unless the starvation guard aged it
void starvation_guard_start();           // ages guest threads the host leaves ready but never runs (starvation_guard.cpp, [sched] starvation_guard)
void starvation_guard_stop();
uint64_t starvation_boosts();            // boosts given so far
void install_spin_hint();                // WFE / YIELD of the lifted code hand the host processor over (busy_mutex.cpp, [sched] spin_yield)
void install_busy_mutex_hle();           // nn::os::LockBusyMutex as host code that yields while it waits (busy_mutex.cpp, [sched] busy_mutex_hle)
void sched_reset_for_tests();            // forget the slot and re-read the config at the next sched_info()

// ---- time --------------------------------------------------------------------------------------------------------------------
uint64_t system_tick();                  // the console tick (tick_hz()), from QueryPerformanceCounter
constexpr uint64_t kTickHzSwitch1 = 19200000;   // Switch 1 system tick (CNTFRQ_EL0)
constexpr uint64_t kTickHzSwitch2 = 31250000;   // Switch 2 system tick (SDK 20.5 for Switch 2 uses 31.25 MHz)
uint64_t tick_hz();                      // the registered game's platform tick frequency
void sleep_ns(int64_t ns);               // high-resolution sleep; <= 0 yields

// ---- kernel-level synchronisation (the SVC semantics; kernel_sync.cpp) -------------------------------------------------------
// ArbitrateLock / WaitProcessWideKeyAtomic / WaitForAddress ... operate on guest memory words. Exposed for tests and for HLE code.
uint32_t arbitrate_lock(uint32_t owner_handle, uint64_t addr, uint32_t tag);
uint32_t arbitrate_unlock(uint64_t addr, uint64_t caller_lr = 0);
uint32_t wait_process_wide_key(uint64_t mutex, uint64_t key, uint32_t tag, int64_t timeout_ns);
// Causal breakdown of the last blocking wait on a thread (recorded on the presenting thread and on a thread that
// has delivered a traced wait): registration, signal/release, wake and run-again timestamps plus the
// signaler/releaser identity, caller site, mutex state and the bounded producer work summary.
struct WaitCause {
    uint32_t kind = 0;                    // 1 ArbitrateLock, 2 WaitProcessWideKeyAtomic, 3 WaitForAddress, 4 WaitSynchronization
    bool have_signal = false, have_handover = false, have_wake = false, mutex_queued = false;
    uint32_t signal_count = 0;
    uint64_t signal_lr = 0, signal_thread_id = 0, handover_lr = 0, handover_thread_id = 0;
    char signal_thread[24] = {};
    char handover_thread[24] = {};
    uint64_t entry_mutex_word = 0, entry_key_word = 0, handover_mutex_word = 0;
    // WaitSynchronization dependency identity: waited object set, object kind, result index,
    // requested timeout and overshoot, plus the notifier identity.
    uint32_t sync_handles = 0, sync_object_type = 0, sync_result = 0;
    uint64_t sync_object_handle = 0;
    uint64_t sync_object_generation = 0;
    int32_t sync_index = -1;
    int64_t sync_timeout_ns = 0;
    uint64_t sync_deadline_ns = 0;
    uint64_t sync_overshoot_ns = 0;
    uint32_t sync_notify_thread_id = 0;
    char sync_notify_thread[24] = {};
    uint32_t sync_signal_op = 0;          // 1 notify/broadcast, 2 SystemEvent host signal, 3 thread exit, 4 svcSignalEvent, 5 ServiceEvent, 0 unknown
    uint64_t sync_signal_op_lr = 0;
    uint32_t sync_notify_seq = 0;
    uint32_t sync_spurious_wakes = 0;
    bool sync_ambiguous_signal = false;
    uint64_t total_ns = 0;
    uint64_t reg_to_signal_ns = 0, reg_to_handover_ns = 0, signal_to_handover_ns = 0, handover_to_wake_ns = 0, wake_to_run_ns = 0;
    ProducerCause signal_prod;            // bounded work summary of the thread that signalled this wait
    ProducerCause handover_prod;          // bounded work summary of the thread that handed over the mutex
};
bool last_wait_cause(const KThread* t, WaitCause* out);
// Producer-side attribution hooks. producer_trace_active is true on a thread that has delivered a traced wait;
// its SVC dispatcher then calls producer_note_svc for each SVC on that thread, and the busy-mutex HLE calls
// producer_note_host_wait for a contended host lock. Both are fixed-size counter updates on the calling thread.
bool producer_trace_active();
void producer_note_svc(uint32_t number, uint64_t start_ticks, uint64_t end_ticks, uint64_t lr, uint64_t site0, uint64_t site1, uint64_t wait_seq);
void producer_note_host_wait(uint64_t ticks, uint64_t lr);
// Wakes a guest nn::os::SystemEvent from the host: its futex word (a process-wide key at +0x20 of the type) is where
// TimedWaitSystemEvent parks, and the handle alone leaves that waiter asleep.
void signal_system_event(uint64_t ev);
// True while a guest thread is parked on this process-wide key (used to retry a signal a waiter may have missed).
bool any_waiter_on(uint64_t key);
// SystemEventTypes a guest thread parked on (its futex said so): the movie player waits on one of its own, and the library that
// should signal it is the one this port replaces, so deliveries wake them here.
void watch_system_event(uint64_t ev);
void clear_watched_system_events();   // a movie starting: only what parks after it belongs to the player
size_t watched_system_events(uint64_t* out, size_t max);
uint32_t signal_process_wide_key(uint64_t key, int32_t count, uint64_t caller_lr = 0);
uint32_t wait_for_address(uint64_t addr, uint32_t arb_type, int32_t value, int64_t timeout_ns);     // 0 less, 1 dec+less, 2 equal
uint32_t signal_to_address(uint64_t addr, uint32_t signal_type, int32_t value, int32_t count, uint64_t caller_lr = 0);     // 0 signal, 1 +1 if equal, 2 modify by waiting
uint32_t wait_synchronization(const uint32_t* handles, int32_t count, int64_t timeout_ns, int32_t* index_out);
uint32_t cancel_synchronization(uint32_t thread_handle);
// Wake threads blocked in wait_synchronization (call after changing an object's signaled state). signal_op names
// the signalling operation (1 notify/broadcast default, 2 SystemEvent host signal, 3 thread exit, 4 svcSignalEvent,
// 5 ServiceEvent::signal) and signal_lr its caller site.
void notify_waitable_changed(uint32_t signal_op = 0, uint64_t signal_lr = 0);
// A host function that one host thread runs while it is blocked in a kernel wait (WaitSynchronization, mutex, condition variable and address
// waits, and SleepThread longer than 10 ms): its wait is cut into 10 ms slices and fn runs between them, without the kernel lock. The play layer gives the window's thread one,
// so the window keeps working while the game waits on something the player must do (the software keyboard applet). fn null: off.
void set_blocked_hook(uint32_t host_tid, void (*fn)());

}  // namespace nxrt::kernel
