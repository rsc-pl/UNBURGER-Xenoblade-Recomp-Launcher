// SPDX-License-Identifier: GPL-3.0-or-later
// Shared XC2 3.0.1 game-state probes and guest memory helpers used by the party switch and the wardrobe.
#pragma once

#include <cstddef>
#include <cstdint>
#include <cstring>

#include "nxrt/abi.h"
#include "nxrt/memory.h"

namespace xc2::game {

template <typename T>
bool read_guest(uint64_t addr, T& out) {
    if (!addr || !nxrt::mem::is_mapped(addr, sizeof(T))) return false;
    std::memcpy(&out, reinterpret_cast<const void*>(addr), sizeof(T));
    return true;
}

template <typename T>
bool write_guest(uint64_t addr, const T& val) {
    if (!addr || !nxrt::mem::is_mapped(addr, sizeof(T))) return false;
    std::memcpy(reinterpret_cast<void*>(addr), &val, sizeof(T));
    return true;
}

inline uint64_t deref_ptr(uint64_t addr) {
    uint64_t p = 0;
    return read_guest(addr, p) ? p : 0;
}

inline uint64_t deref_ptr2(uint64_t slot_ptr_addr) {
    return deref_ptr(deref_ptr(slot_ptr_addr));
}

void set_main_base(uint64_t main_base);
uint64_t main_base();

// GfGameEvent::isEvent(): a cutscene or event is running.
bool is_event_active();

// The game's own mode mask (f_71003d0950): bit n is set while the mode byte is 1. Bits 0/1 are on during battles;
// bit 9 is on while the party is in a Mercenary Assault.
constexpr int kModeBitMercAssault = 9;
bool game_mode_bit(int bit);

// Why the field cannot take a party change right now (checked in this order, Mercenary Assault first).
enum class FieldBlock { None, MercAssault, NoGameState, GameStatePaused, Event, PartyMgrMissing, PartyMgrLocked };
struct FieldState {
    FieldBlock block = FieldBlock::None;
    uint8_t state_active = 0;  // GameMain state bytes, for the log line of NoGameState / GameStatePaused
    uint8_t state_paused = 0;
};
FieldState field_state();

// Party-change tasks still queued in the party manager.
uint64_t queued_party_tasks();

// A PartyChangeRequest-sized buffer just below the guest stack pointer; 0 when that memory is not mapped.
uint64_t request_buffer_below_sp(const ::Ctx* c);

// Builds a PartyChangeRequest at `req` (0x240 bytes) from the current party: slot i (20 bytes) holds the Driver id at +0
// and three u16 Blade ids at +8.
constexpr size_t kPartyRequestBytes = 0x240;
void fill_party_request(::Ctx* c, uint64_t req);

struct GameMode {
    bool ira = false;
    bool in_battle = false;
};
GameMode query_game_mode(::Ctx* c);

// True when Mythra (CHR_Bl 1002) is the currently active Aegis form on Rex (isMythraActive && getBladeSlot(1002) == 3).
bool is_mythra_active_on_rex(::Ctx* c);

}  // namespace xc2::game
