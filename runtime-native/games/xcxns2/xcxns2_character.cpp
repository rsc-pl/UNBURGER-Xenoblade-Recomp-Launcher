// SPDX-License-Identifier: GPL-3.0-or-later
// The character bust-scale hooks: the setter at main+0x340c2c, the apply at main+0x340d44 and the
// model update at main+0x194a70. See xcxns2_character.h for the contract.
#include "xcxns2_character.h"

#include <algorithm>
#include <atomic>
#include <cstdint>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <mutex>
#include <new>

#include "nxrt/hooks.h"
#include "nxrt/log.h"
#include "xcxns2_character_overlay.h"

namespace nxrt::games::xcxns2 {
namespace {

constexpr const char* kTag = "xcx-char";

// The published 40-hex prefix of the supported main Build ID. The installed NSO0 header carries it
// at 0x40. This check belongs to the executable hooks and memory layouts, not to the character
// baseline table.
constexpr uint8_t kMainBuildId[20] = {
    0xCE, 0xCD, 0x40, 0x49, 0x55, 0x03, 0x5A, 0x51, 0x74, 0x7C,
    0x74, 0x6C, 0xFA, 0x65, 0x2E, 0x10, 0xD3, 0xEB, 0xBB, 0xB2,
};

struct Provider {
    CharacterBustPref fn = nullptr;
    void* user = nullptr;
};

std::atomic<const Provider*> g_provider{nullptr};
std::atomic<uint32_t> g_hook_id{0};
std::atomic<uint32_t> g_apply_hook_id{0};
std::atomic<uint32_t> g_model_hook_id{0};
std::atomic<bool> g_installed{false};
std::mutex g_install_mutex;

constexpr unsigned kProbeCap = 24;
std::atomic<uint64_t> g_probe_keys[kProbeCap] = {};
std::atomic<unsigned> g_probe_count{0};

bool main_build_id_matches(const char* exefs_dir) {
    if (!exefs_dir || !*exefs_dir) return false;
    const std::filesystem::path path = std::filesystem::path(exefs_dir) / "main";
    std::ifstream file(path, std::ios::binary);
    if (!file) return false;
    uint8_t header[0x60]{};
    file.read(reinterpret_cast<char*>(header), sizeof header);
    if (file.gcount() != static_cast<std::streamsize>(sizeof header)) return false;
    if (std::memcmp(header, "NSO0", 4) != 0) return false;
    return std::memcmp(header + 0x40, kMainBuildId, sizeof kMainBuildId) == 0;
}

float clamp_axis(float value) {
    return std::clamp(value, kCharacterBustMin, kCharacterBustMax);
}

// Entry hook for main+0x340c2c. The original function copies source[0..2] to app+720/724/728 and
// clamps each axis. Handling the call here repeats that write after applying the preference. At
// 100 the hook returns 0 so the lifted function performs the original write, which keeps the
// original values bit-exact.
int bust_scale_entry(Ctx* c, uint64_t, void*) {
    const Provider* provider = g_provider.load(std::memory_order_acquire);
    if (!provider || !provider->fn) return 0;
    const uint64_t app = c->x[0];
    const uint64_t source = c->x[1];
    if (!app || !source) return 0;

    float original[3] = {};
    bool has_original = false;
    int percent = provider->fn(app, source, provider->user, original, &has_original);
    if (percent == 100 && !has_original) return 0;
    percent = std::clamp(percent, kCharacterBustPercentMin, kCharacterBustPercentMax);
    const float scale = static_cast<float>(percent) / 100.0f;

    if (!has_original) {
        std::memcpy(original, reinterpret_cast<const void*>(static_cast<uintptr_t>(source)),
                    sizeof original);
    }
    const uint64_t offsets[3] = {kCharacterAppBustX, kCharacterAppBustY, kCharacterAppBustZ};
    for (int i = 0; i < 3; ++i) {
        const float effective = clamp_axis(clamp_axis(original[i]) * scale);
        uint32_t bits = 0;
        std::memcpy(&bits, &effective, sizeof bits);
        wr32(app + offsets[i], bits);
    }
    return 1;
}

// Entry hook for main+0x340d44, the appearance apply. x0 is the provider, x1 is the appearance
// object. The setter is called later in the same guest call, so the provider resource is recorded
// in thread-local state for the nested setter hook. The hook never handles the function.
int appearance_apply_entry(Ctx* c, uint64_t, void*) {
    character_customization_note_apply(c->x[0], c->x[1]);
    return 0;
}

// Entry hook for main+0x194a70, the model update. x0 is the model object; +16 is the appearance
// provider and +6936 is the appearance object the model build consumes. The hook applies a stored
// party preference to that object's transient bust vector and observes the result; it does not
// touch the character record, a save or any other guest structure.
int model_update_entry(Ctx* c, uint64_t, void*) {
    CharacterModelSample sample;
    if (character_model_sample(c->x[0], &sample)) {
        character_customization_apply_model(sample);
        CharacterModelSample applied;
        if (character_model_sample(c->x[0], &applied)) character_model_probe_observe(applied);
    }
    return 0;
}

}  // namespace

bool character_model_sample(uint64_t model, CharacterModelSample* out) {
    if (!out) return false;
    *out = CharacterModelSample{};
    if (!model) return false;
    auto read = [](uint64_t address, void* target, std::size_t size) {
        if (!address) return false;
        std::memcpy(target, reinterpret_cast<const void*>(static_cast<uintptr_t>(address)), size);
        return true;
    };
    CharacterModelSample value;
    value.model = model;
    if (!read(model + kCharacterModelProvider, &value.provider, sizeof value.provider) ||
        !read(model + kCharacterModelApp, &value.app, sizeof value.app)) {
        return false;
    }
    if (!value.provider || !value.app) return false;
    if (!read(value.provider + kCharacterProviderResource, &value.resource, sizeof value.resource) ||
        !read(value.app + 700, &value.flags700, sizeof value.flags700) ||
        !read(value.app + 736, &value.gender736, sizeof value.gender736) ||
        !read(value.app + 720, &value.bust[0], sizeof value.bust[0]) ||
        !read(value.app + 724, &value.bust[1], sizeof value.bust[1]) ||
        !read(value.app + 728, &value.bust[2], sizeof value.bust[2])) {
        return false;
    }
    value.valid = true;
    *out = value;
    return true;
}

bool character_model_probe_observe(const CharacterModelSample& sample) {
    if (!sample.valid) return false;
    const uint64_t key = (static_cast<uint64_t>(sample.resource) << 48) ^
                         (static_cast<uint64_t>(sample.flags700) << 16) ^
                         static_cast<uint64_t>(sample.gender736) ^ 1ull;
    for (unsigned i = 0; i < kProbeCap; ++i) {
        if (g_probe_keys[i].load(std::memory_order_relaxed) == key) return false;
    }
    for (unsigned i = 0; i < kProbeCap; ++i) {
        uint64_t empty = 0;
        if (g_probe_keys[i].compare_exchange_strong(empty, key, std::memory_order_relaxed)) {
            g_probe_count.fetch_add(1, std::memory_order_relaxed);
            NXLOG_I(kTag,
                    "model probe app=0x%llx provider=0x%llx resource=%u app+700=0x%x "
                    "app+736=%u bust=%.4f/%.4f/%.4f",
                    static_cast<unsigned long long>(sample.app),
                    static_cast<unsigned long long>(sample.provider),
                    static_cast<unsigned>(sample.resource),
                    static_cast<unsigned>(sample.flags700),
                    static_cast<unsigned>(sample.gender736),
                    static_cast<double>(sample.bust[0]), static_cast<double>(sample.bust[1]),
                    static_cast<double>(sample.bust[2]));
            return true;
        }
    }
    return false;
}

void character_model_probe_reset() {
    for (unsigned i = 0; i < kProbeCap; ++i) g_probe_keys[i].store(0, std::memory_order_relaxed);
    g_probe_count.store(0, std::memory_order_relaxed);
}

unsigned character_model_probe_count() {
    return g_probe_count.load(std::memory_order_relaxed);
}

void character_set_bust_pref(CharacterBustPref fn, void* user) {
    if (!fn) {
        g_provider.store(nullptr, std::memory_order_release);
        return;
    }
    // The record is retained after a later registration: a guest thread may already hold the old
    // pointer. Registrations are rare and the records are small.
    const Provider* record = new (std::nothrow) Provider{fn, user};
    if (record) g_provider.store(record, std::memory_order_release);
}

bool character_install(const char* exefs_dir) {
    std::lock_guard<std::mutex> lock(g_install_mutex);
    if (g_installed.load(std::memory_order_acquire)) return true;
    if (!main_build_id_matches(exefs_dir)) {
        NXLOG_W(kTag, "character bust hook not installed: main is not Build ID "
                      "CECD404955035A51747C746CFA652E10D3EBBBB2");
        return false;
    }
    const uint32_t id = nxrt::hook_add_entry(kCharacterBustScaleEntry, bust_scale_entry, nullptr);
    if (id == 0) {
        NXLOG_E(kTag, "character bust hook registration failed at 0x%llx",
                static_cast<unsigned long long>(kCharacterBustScaleEntry));
        return false;
    }
    g_hook_id.store(id, std::memory_order_release);
    const uint32_t apply_id =
        nxrt::hook_add_entry(kCharacterAppearanceApplyEntry, appearance_apply_entry, nullptr);
    if (apply_id == 0) {
        NXLOG_E(kTag, "appearance apply hook registration failed at 0x%llx",
                static_cast<unsigned long long>(kCharacterAppearanceApplyEntry));
    } else {
        g_apply_hook_id.store(apply_id, std::memory_order_release);
    }
    const uint32_t model_id =
        nxrt::hook_add_entry(kCharacterModelUpdateEntry, model_update_entry, nullptr);
    if (model_id == 0) {
        NXLOG_E(kTag, "model-update probe registration failed at 0x%llx",
                static_cast<unsigned long long>(kCharacterModelUpdateEntry));
    } else {
        g_model_hook_id.store(model_id, std::memory_order_release);
    }
    g_installed.store(true, std::memory_order_release);
    NXLOG_I(kTag,
            "character bust hook at 0x%llx, appearance apply hook at 0x%llx, model probe at "
            "0x%llx: app+720/724/728, provider resource at +652, engine clamp %.2f..%.2f",
            static_cast<unsigned long long>(kCharacterBustScaleEntry),
            static_cast<unsigned long long>(kCharacterAppearanceApplyEntry),
            static_cast<unsigned long long>(kCharacterModelUpdateEntry), kCharacterBustMin,
            kCharacterBustMax);
    return true;
}

void character_uninstall() {
    std::lock_guard<std::mutex> lock(g_install_mutex);
    const uint32_t id = g_hook_id.exchange(0, std::memory_order_acq_rel);
    if (id != 0) nxrt::hook_remove(id);
    const uint32_t apply_id = g_apply_hook_id.exchange(0, std::memory_order_acq_rel);
    if (apply_id != 0) nxrt::hook_remove(apply_id);
    const uint32_t model_id = g_model_hook_id.exchange(0, std::memory_order_acq_rel);
    if (model_id != 0) nxrt::hook_remove(model_id);
    g_installed.store(false, std::memory_order_release);
}

bool character_hook_installed() {
    return g_installed.load(std::memory_order_acquire);
}

uint64_t character_hook_calls() {
    const uint32_t id = g_hook_id.load(std::memory_order_acquire);
    return id ? nxrt::hook_calls(id) : 0;
}

uint64_t character_apply_hook_calls() {
    const uint32_t id = g_apply_hook_id.load(std::memory_order_acquire);
    return id ? nxrt::hook_calls(id) : 0;
}

}  // namespace nxrt::games::xcxns2
