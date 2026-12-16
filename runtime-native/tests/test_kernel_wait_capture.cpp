// SPDX-License-Identifier: GPL-3.0-or-later
// WaitSynchronization capture evidence: the winning object identity, result and index, deadline,
// signaling operation, notifier and wake/run split. Also checks that a broadcast which does not
// signal a waited object is not reported as the winner and is counted as a spurious wake.
#ifdef _WIN32
#include <windows.h>
#else
#include "nxrt/win_compat.h"
#endif

#include <atomic>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <memory>
#include <string>
#include <thread>
#include <vector>

#include "nxrt/diag.h"
#include "nxrt/dispatch.h"
#include "nxrt/gauge.h"
#include "nxrt/kernel.h"
#include "nxrt/memory.h"
#include "nxrt/services.h"
#include "nxrt/svc.h"
#include "test_framework.h"

NXTEST_GROUP(kernel_wait_capture)

namespace ks = nxrt::kernel;

namespace {

constexpr int64_t kMs = 1000000;

void sleep_ms(int ms) { std::this_thread::sleep_for(std::chrono::milliseconds(ms)); }

void begin_kernel() {
    ks::kernel_reset();
    nxrt::fn_clear();
    nxrt::svc_init();
    nxrt::mem::shutdown();
    nxrt::mem::init();
}

void end_kernel() { ks::kernel_reset(); }

uint32_t new_event(std::shared_ptr<ks::KEvent>& out, bool signaled) {
    out = std::make_shared<ks::KEvent>();
    out->state->signaled = signaled;
    const uint32_t h = ks::handle_add(out);
    CHECK_MSG(h != 0, "handle_add failed");
    return h;
}

int64_t sync_waiters_gauge() {
    for (const auto& kv : nxrt::gauge_read_all())
        if (kv.first == "kernel.waiters_sync") return kv.second;
    return -1;
}

struct WaitOutcome {
    uint32_t rc = 1;
    int32_t index = -2;
    bool got = false;
    ks::WaitCause wc;
    uint32_t thread_handle = 0;
};

// Runs the wait on a host thread adopted as a guest main thread so the trace has a real KThread.
template <class F>
void run_adopted(WaitOutcome& out, std::atomic<bool>& entered, F body) {
    std::thread th([&] {
        const uint32_t h = ks::main_thread_adopt(0x100000);
        out.thread_handle = h;
        nxrt::hitch_note_game_present();
        body(h);
        if (ks::KThread* ct = ks::current_thread()) out.got = ks::last_wait_cause(ct, &out.wc);
        entered = true;
        ks::main_thread_release();
    });
    th.join();
}

bool wait_for_waiters(int want_ms = 1000) {
    const auto limit = std::chrono::steady_clock::now() + std::chrono::milliseconds(want_ms);
    while (std::chrono::steady_clock::now() < limit) {
        if (sync_waiters_gauge() > 0) return true;
        sleep_ms(2);
    }
    return false;
}

}  // namespace

NXTEST(wait_sync_winner_object_and_signal_not_first_handle_or_first_notify) {
    begin_kernel();
    std::shared_ptr<ks::KEvent> event_a, event_b;
    const uint32_t handle_a = new_event(event_a, false);
    const uint32_t handle_b = new_event(event_b, false);
    WaitOutcome out;
    std::atomic<bool> entered{false};
    std::atomic<bool> waiting{true};
    std::thread waiter([&] {
        const uint32_t h = ks::main_thread_adopt(0x100000);
        out.thread_handle = h;
        nxrt::hitch_note_game_present();
        const uint32_t handles[2] = {handle_a, handle_b};
        out.rc = ks::wait_synchronization(handles, 2, -1, &out.index);
        if (ks::KThread* ct = ks::current_thread()) out.got = ks::last_wait_cause(ct, &out.wc);
        entered = true;
        ks::main_thread_release();
    });
    CHECK_MSG(wait_for_waiters(), "waiter did not enter WaitSynchronization");
    sleep_ms(40);
    // First broadcast does not signal either waited object. It must not become the winner.
    ks::notify_waitable_changed(1, 0x7100aaaa00ull);
    sleep_ms(40);
    // The second operation signals object B (index 1), not the first handle A.
    event_b->state->signaled = true;
    ks::notify_waitable_changed(2, 0x7100bbbb00ull);
    waiter.join();
    CHECK_EQ(out.rc, ks::kOk);
    CHECK_EQ(out.index, 1);
    CHECK(out.got);
    CHECK_EQ(out.wc.kind, 4u);
    CHECK_EQ(out.wc.sync_handles, 2u);
    CHECK_EQ(out.wc.sync_index, 1);
    CHECK_EQ(out.wc.sync_result, ks::kOk);
    CHECK_EQ(out.wc.sync_object_handle, static_cast<uint64_t>(handle_b));
    CHECK_EQ(out.wc.sync_object_type, static_cast<uint32_t>(ks::ObjType::Event));
    CHECK_EQ(out.wc.sync_object_generation, event_b->generation);
    CHECK(event_b->generation != event_a->generation);
    CHECK(out.wc.have_signal);
    CHECK_EQ(out.wc.sync_signal_op, 2u);
    CHECK_EQ(out.wc.sync_signal_op_lr, 0x7100bbbb00ull);
    CHECK(out.wc.sync_notify_seq > 0u);
    CHECK(out.wc.sync_notify_thread_id != 0u || out.wc.sync_notify_thread[0] != '\0');
    CHECK(out.wc.sync_spurious_wakes >= 1u);
    CHECK(out.wc.have_wake);
    CHECK(out.wc.wake_to_run_ns <= out.wc.total_ns);
    CHECK(out.wc.reg_to_signal_ns > 0u);
    end_kernel();
}

NXTEST(wait_sync_records_svc_and_service_event_signal_ops) {
    begin_kernel();
    {
        std::shared_ptr<ks::KEvent> event;
        const uint32_t handle = new_event(event, false);
        WaitOutcome out;
        std::atomic<bool> entered{false};
        std::thread waiter([&] {
            const uint32_t h = ks::main_thread_adopt(0x100000);
            out.thread_handle = h;
            nxrt::hitch_note_game_present();
            const uint32_t handles[1] = {handle};
            out.rc = ks::wait_synchronization(handles, 1, -1, &out.index);
            if (ks::KThread* ct = ks::current_thread()) out.got = ks::last_wait_cause(ct, &out.wc);
            entered = true;
            ks::main_thread_release();
        });
        CHECK_MSG(wait_for_waiters(), "waiter did not enter WaitSynchronization");
        sleep_ms(40);
        ::Ctx c{};
        c.x[0] = handle;
        nxrt::svc_dispatch(&c, 0x11);   // SignalEvent
        waiter.join();
        CHECK_EQ(out.rc, ks::kOk);
        CHECK_EQ(out.index, 0);
        CHECK(out.got);
        CHECK(out.wc.have_signal);
        CHECK_EQ(out.wc.sync_signal_op, 4u);
        CHECK_EQ(out.wc.sync_signal_op_lr, 0ull);
        CHECK_EQ(out.wc.sync_object_handle, static_cast<uint64_t>(handle));
        CHECK_EQ(out.wc.sync_object_generation, event->generation);
    }
    {
        nxrt::services::ServiceEvent service_event;
        const uint32_t handle = service_event.new_handle();
        CHECK_MSG(handle != 0, "ServiceEvent handle_add failed");
        WaitOutcome out;
        std::atomic<bool> entered{false};
        std::thread waiter([&] {
            const uint32_t h = ks::main_thread_adopt(0x100000);
            out.thread_handle = h;
            nxrt::hitch_note_game_present();
            const uint32_t handles[1] = {handle};
            out.rc = ks::wait_synchronization(handles, 1, -1, &out.index);
            if (ks::KThread* ct = ks::current_thread()) out.got = ks::last_wait_cause(ct, &out.wc);
            entered = true;
            ks::main_thread_release();
        });
        CHECK_MSG(wait_for_waiters(), "waiter did not enter WaitSynchronization");
        sleep_ms(40);
        service_event.signal();
        waiter.join();
        CHECK_EQ(out.rc, ks::kOk);
        CHECK_EQ(out.index, 0);
        CHECK(out.got);
        CHECK(out.wc.have_signal);
        CHECK_EQ(out.wc.sync_signal_op, 5u);
        CHECK_EQ(out.wc.sync_signal_op_lr, 0ull);
        CHECK_EQ(out.wc.sync_object_handle, static_cast<uint64_t>(handle));
    }
    end_kernel();
}

NXTEST(wait_sync_timeout_records_deadline_and_failure_outcome) {
    begin_kernel();
    std::shared_ptr<ks::KEvent> event;
    const uint32_t handle = new_event(event, false);
    WaitOutcome out;
    std::atomic<bool> entered{false};
    run_adopted(out, entered, [&](uint32_t) {
        const uint32_t handles[1] = {handle};
        out.rc = ks::wait_synchronization(handles, 1, 25 * kMs, &out.index);
    });
    CHECK_EQ(out.rc, ks::kTimedOut);
    CHECK_EQ(out.index, -1);
    CHECK(out.got);
    CHECK_EQ(out.wc.kind, 4u);
    CHECK_EQ(out.wc.sync_result, ks::kTimedOut);
    CHECK_EQ(out.wc.sync_index, -1);
    CHECK_EQ(out.wc.sync_object_handle, 0ull);
    CHECK_EQ(out.wc.sync_object_type, 0u);
    CHECK_EQ(out.wc.sync_object_generation, 0ull);
    CHECK_EQ(out.wc.sync_handles, 1u);
    CHECK_EQ(out.wc.sync_timeout_ns, 25 * kMs);
    CHECK(out.wc.sync_deadline_ns != 0u);
    CHECK(out.wc.have_wake);
    CHECK(out.wc.total_ns >= 20 * kMs);
    end_kernel();
}

NXTEST(wait_sync_cancel_records_actual_failure_result) {
    begin_kernel();
    std::shared_ptr<ks::KEvent> event;
    const uint32_t handle = new_event(event, false);
    WaitOutcome out;
    std::atomic<bool> entered{false};
    std::atomic<bool> cancelled{false};
    std::atomic<uint32_t> adopted{0};
    std::thread waiter([&] {
        const uint32_t h = ks::main_thread_adopt(0x100000);
        adopted.store(h, std::memory_order_release);
        nxrt::hitch_note_game_present();
        const uint32_t handles[1] = {handle};
        out.rc = ks::wait_synchronization(handles, 1, 5000 * kMs, &out.index);
        if (ks::KThread* ct = ks::current_thread()) out.got = ks::last_wait_cause(ct, &out.wc);
        entered = true;
        ks::main_thread_release();
    });
    CHECK_MSG(wait_for_waiters(), "waiter did not enter WaitSynchronization");
    sleep_ms(40);
    CHECK(adopted.load(std::memory_order_acquire) != 0);
    CHECK_EQ(ks::cancel_synchronization(adopted.load(std::memory_order_acquire)), ks::kOk);
    cancelled = true;
    waiter.join();
    CHECK(cancelled.load());
    CHECK_EQ(out.rc, ks::kCancelled);
    CHECK_EQ(out.index, -1);
    CHECK(out.got);
    CHECK_EQ(out.wc.kind, 4u);
    CHECK_EQ(out.wc.sync_result, ks::kCancelled);
    CHECK_EQ(out.wc.sync_index, -1);
    CHECK_EQ(out.wc.sync_object_handle, 0ull);
    CHECK_EQ(out.wc.sync_handles, 1u);
    CHECK(out.wc.sync_timeout_ns == 5000 * kMs);
    CHECK(out.wc.sync_deadline_ns != 0u);
    end_kernel();
}

NXTEST(wait_cause_text_names_winning_identity_deadline_and_signal) {
    ks::WaitCause w;
    w.kind = 4;
    w.have_signal = true;
    w.have_wake = true;
    w.sync_handles = 3;
    w.sync_object_type = static_cast<uint32_t>(ks::ObjType::Event);
    w.sync_object_handle = 0x10012;
    w.sync_object_generation = 12345;
    w.sync_result = ks::kTimedOut;
    w.sync_index = 2;
    w.sync_timeout_ns = 31 * kMs;
    w.sync_deadline_ns = 987654321;
    w.sync_overshoot_ns = 2 * kMs;
    w.sync_signal_op = 2;
    w.sync_signal_op_lr = 0x7100bbbb00ull;
    w.sync_notify_seq = 7;
    w.sync_spurious_wakes = 2;
    w.reg_to_signal_ns = 10 * kMs;
    w.handover_to_wake_ns = 4 * kMs;
    w.wake_to_run_ns = 1 * kMs;
    w.total_ns = 15 * kMs;
    std::snprintf(w.signal_thread, sizeof w.signal_thread, "worker");
    w.signal_thread_id = 44;
    w.sync_notify_thread_id = 44;
    std::snprintf(w.sync_notify_thread, sizeof w.sync_notify_thread, "worker");
    const std::string s = nxrt::format_wait_cause_text(w);
    CHECK(s.find("gen 12345") != std::string::npos);
    CHECK(s.find("deadline 987654321 ns") != std::string::npos);
    CHECK(s.find("result 59905 index 2") != std::string::npos);   // 0xEA01 = 59905
    CHECK(s.find("signal op 2@") != std::string::npos);
    CHECK(s.find("notify seq 7") != std::string::npos);
    CHECK(s.find("spurious 2") != std::string::npos);
    CHECK(s.find("handle 0x10012") != std::string::npos);
    CHECK(s.find("total 15.00 ms") != std::string::npos);
}
