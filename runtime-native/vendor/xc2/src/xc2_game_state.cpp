// SPDX-License-Identifier: GPL-3.0-or-later
// Shared XC2 3.0.1 game-state probes (moved out of xc2_party_switch.cpp unchanged).

#include "xc2_game_state.h"

#include <atomic>

#include "nxrt/dispatch.h"

namespace xc2::game {
namespace {
std::atomic<uint64_t> g_main_base{0};
}  // namespace

void set_main_base(uint64_t base) {
    g_main_base.store(base, std::memory_order_relaxed);
}

uint64_t main_base() {
    return g_main_base.load(std::memory_order_relaxed);
}

bool is_event_active() {
    const uint64_t mb = main_base();
    if (!mb) return false;
    const uint64_t ev = deref_ptr(mb + 0x11a8db8ull);  // kEventSingleton
    uint32_t flags = 0;
    return ev && read_guest(ev + 0x78ull, flags) && (flags & 2u) != 0;  // GfGameEvent::isEvent()
}

bool game_mode_bit(int bit) {
    const uint64_t mb = main_base();
    if (!mb) return false;
    const uint64_t mode_obj = deref_ptr(mb + 0x11a9000ull + 2968ull);
    uint8_t active = 0;
    uint32_t mask = 0;
    if (!mode_obj || !read_guest(mode_obj + 0x4000ull + 224ull, active) || active != 1u) return false;
    return read_guest(mode_obj + 0x4000ull + 200ull, mask) && (mask & (1u << bit)) != 0;
}

FieldState field_state() {
    FieldState s;
    const uint64_t mb = main_base();
    if (game_mode_bit(kModeBitMercAssault)) {
        s.block = FieldBlock::MercAssault;
        return s;
    }

    // 1. GameMain state is active and not paused/transitioning (same check as GameMain::update 0x7100399420).
    const uint64_t game_state = deref_ptr(mb + 0x11a9000ull + 2944ull);
    if (!game_state || !nxrt::mem::is_mapped(game_state, 128)) {
        s.block = FieldBlock::NoGameState;
        return s;
    }
    read_guest(game_state + 72ull, s.state_active);
    read_guest(game_state + 97ull, s.state_paused);
    if (s.state_active != 1u || (s.state_paused & 1u) != 0) {
        s.block = FieldBlock::GameStatePaused;
        return s;
    }

    // 2. Skip during cutscenes/events.
    if (is_event_active()) {
        s.block = FieldBlock::Event;
        return s;
    }

    // 3. Party-change task manager is alive and unlocked (same fields as 0x7100641460).
    const uint64_t mgr = deref_ptr(mb + 0x11a9000ull + 2984ull);
    if (!mgr || !nxrt::mem::is_mapped(mgr, 6224)) {
        s.block = FieldBlock::PartyMgrMissing;
        return s;
    }
    uint8_t locked = 0;
    read_guest(mgr + 0x1840ull, locked);
    if (locked == 1u) s.block = FieldBlock::PartyMgrLocked;
    return s;
}

uint64_t queued_party_tasks() {
    const uint64_t mgr = deref_ptr(main_base() + 0x11a9000ull + 2984ull);
    uint64_t queued = 0;
    if (mgr) read_guest(mgr + 6184ull, queued);
    return queued;
}

uint64_t request_buffer_below_sp(const ::Ctx* c) {
    const uint64_t req = (c->x[31] & ~0xfull) - 0x280ull;
    return nxrt::mem::is_mapped(req, 0x280) ? req : 0;
}

void fill_party_request(::Ctx* c, uint64_t req) {
    const uint64_t mb = main_base();
    std::memset(reinterpret_cast<void*>(req), 0, kPartyRequestBytes);
    c->x[0] = req;
    nxrt::dispatch_call(c, mb + 0x2e77e0ull);  // PartyChangeRequest::ctor
    c->x[0] = req;
    nxrt::dispatch_call(c, mb + 0x319500ull);  // PartyChangeRequest::fillFromCurrentParty
}

GameMode query_game_mode(::Ctx* c) {
    GameMode m;
    const uint64_t mb = main_base();
    nxrt::dispatch_call(c, mb + 0x305bc0ull);  // isIra()
    m.ira = (c->x[0] & 1ull) != 0;
    nxrt::dispatch_call(c, mb + 0x012fe0ull);  // getBattlePcNum()
    m.in_battle = static_cast<uint32_t>(c->x[0]) != 0u;
    return m;
}

bool is_mythra_active_on_rex(::Ctx* c) {
    const uint64_t mb = main_base();
    if (!c || !mb) return false;
    nxrt::dispatch_call(c, mb + 0x27cb70ull);  // isMythraActive (save_data + 0x10ae7d)
    if ((c->x[0] & 1ull) == 0) return false;
    c->x[0] = 1002u;
    nxrt::dispatch_call(c, mb + 0x283e90ull);  // getBladeSlot(1002) -> 3 when Mythra is equipped on Rex
    return static_cast<int32_t>(c->x[0]) == 3;
}

}  // namespace xc2::game
