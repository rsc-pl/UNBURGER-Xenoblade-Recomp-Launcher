// SPDX-License-Identifier: GPL-3.0-or-later
// Synthetic tests for the XBX character appearance hook. The tests call the registered entry hook
// through the site registry with a fake Ctx and host-backed guest memory; they read no game data
// and start no guest code.
#include <array>
#include <chrono>
#include <cmath>
#include <cstdint>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <string>

#include "test_framework.h"

#include "nxrt/hooks.h"
#include "xcxns2_character.h"

NXTEST_GROUP(xcxns2_character)

namespace {

using nxrt::games::xcxns2::kCharacterAppBustX;
using nxrt::games::xcxns2::kCharacterAppBustY;
using nxrt::games::xcxns2::kCharacterAppBustZ;
using nxrt::games::xcxns2::kCharacterBustScaleEntry;

constexpr size_t kAppBytes = 0x300;

const uint8_t kSupportedBuildId[20] = {
    0xCE, 0xCD, 0x40, 0x49, 0x55, 0x03, 0x5A, 0x51, 0x74, 0x7C,
    0x74, 0x6C, 0xFA, 0x65, 0x2E, 0x10, 0xD3, 0xEB, 0xBB, 0xB2,
};

// A temporary ExeFS directory with a main NSO0 header. The hook only reads the header, so the rest
// of the file is zero.
struct TempExefs {
    std::filesystem::path dir;

    TempExefs() {
        const auto stamp = std::chrono::steady_clock::now().time_since_epoch().count();
        dir = std::filesystem::temp_directory_path() /
              ("xcxns2-character-" + std::to_string(static_cast<long long>(stamp)));
        std::filesystem::create_directories(dir);
    }
    ~TempExefs() {
        std::error_code ignored;
        std::filesystem::remove_all(dir, ignored);
    }

    void write_main(bool supported) {
        std::array<uint8_t, 0x60> header{};
        std::memcpy(header.data(), "NSO0", 4);
        const uint8_t wrong[20] = {0};
        std::memcpy(header.data() + 0x40, supported ? kSupportedBuildId : wrong, 20);
        std::ofstream file(dir / "main", std::ios::binary);
        file.write(reinterpret_cast<const char*>(header.data()),
                   static_cast<std::streamsize>(header.size()));
    }
};

struct AppMemory {
    std::array<uint8_t, kAppBytes> bytes{};
    std::array<float, 3> source{};

    Ctx context() const {
        Ctx c{};
        c.x[0] = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(bytes.data()));
        c.x[1] = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(source.data()));
        return c;
    }

    float at(size_t offset) const {
        float value = 0.0f;
        std::memcpy(&value, bytes.data() + offset, sizeof value);
        return value;
    }

    void set_at(size_t offset, float value) {
        std::memcpy(bytes.data() + offset, &value, sizeof value);
    }
};

struct PrefState {
    int percent = 100;
};

int pref_provider(uint64_t, uint64_t, void* user, float*, bool* has_original) {
    if (has_original) *has_original = false;
    return static_cast<PrefState*>(user)->percent;
}

bool close(float a, float b) { return std::fabs(a - b) < 1.0e-6f; }

void reset() {
    nxrt::games::xcxns2::character_uninstall();
    nxrt::hooks_clear();
    nxrt::games::xcxns2::character_set_bust_pref(nullptr, nullptr);
}

}  // namespace

NXTEST(contract_address_and_offsets) {
    CHECK_EQ(kCharacterBustScaleEntry, 0x7100340c2cull);
    CHECK_EQ(kCharacterAppBustX, 720u);
    CHECK_EQ(kCharacterAppBustY, 724u);
    CHECK_EQ(kCharacterAppBustZ, 728u);
}

NXTEST(install_rejects_another_build_id) {
    reset();
    TempExefs exefs;
    exefs.write_main(false);
    CHECK(!nxrt::games::xcxns2::character_install(exefs.dir.string().c_str()));
    CHECK(!nxrt::games::xcxns2::character_hook_installed());
    CHECK_EQ(nxrt::hook_count_at(kCharacterBustScaleEntry, nxrt::HookKind::Entry), 0u);
}

NXTEST(install_accepts_supported_build_id) {
    reset();
    TempExefs exefs;
    exefs.write_main(true);
    CHECK(nxrt::games::xcxns2::character_install(exefs.dir.string().c_str()));
    CHECK(nxrt::games::xcxns2::character_hook_installed());
    CHECK_EQ(nxrt::hook_count_at(kCharacterBustScaleEntry, nxrt::HookKind::Entry), 1u);
    // A second install keeps one registration.
    CHECK(nxrt::games::xcxns2::character_install(exefs.dir.string().c_str()));
    CHECK_EQ(nxrt::hook_count_at(kCharacterBustScaleEntry, nxrt::HookKind::Entry), 1u);
}

NXTEST(hundred_percent_leaves_original) {
    reset();
    TempExefs exefs;
    exefs.write_main(true);
    CHECK(nxrt::games::xcxns2::character_install(exefs.dir.string().c_str()));

    PrefState state{100};
    nxrt::games::xcxns2::character_set_bust_pref(pref_provider, &state);
    AppMemory app;
    app.source = {0.85f, 0.93f, 1.03f};
    app.set_at(kCharacterAppBustX, 1.25f);
    app.set_at(kCharacterAppBustY, 1.25f);
    app.set_at(kCharacterAppBustZ, 1.25f);
    Ctx c = app.context();

    CHECK_EQ(nx_hook_entry(&c, kCharacterBustScaleEntry), 0);
    CHECK(close(app.at(kCharacterAppBustX), 1.25f));
    CHECK(close(app.at(kCharacterAppBustY), 1.25f));
    CHECK(close(app.at(kCharacterAppBustZ), 1.25f));
}

NXTEST(null_provider_keeps_original) {
    reset();
    TempExefs exefs;
    exefs.write_main(true);
    CHECK(nxrt::games::xcxns2::character_install(exefs.dir.string().c_str()));
    AppMemory app;
    app.source = {1.1f, 1.2f, 1.3f};
    app.set_at(kCharacterAppBustX, 0.5f);
    Ctx c = app.context();
    CHECK_EQ(nx_hook_entry(&c, kCharacterBustScaleEntry), 0);
    CHECK(close(app.at(kCharacterAppBustX), 0.5f));
}

NXTEST(preference_scales_from_source_without_compounding) {
    reset();
    TempExefs exefs;
    exefs.write_main(true);
    CHECK(nxrt::games::xcxns2::character_install(exefs.dir.string().c_str()));

    PrefState state{110};
    nxrt::games::xcxns2::character_set_bust_pref(pref_provider, &state);
    AppMemory app;
    app.source = {0.85f, 0.93f, 1.03f};
    Ctx c = app.context();

    CHECK_EQ(nx_hook_entry(&c, kCharacterBustScaleEntry), 1);
    CHECK(close(app.at(kCharacterAppBustX), 0.85f * 1.10f));
    CHECK(close(app.at(kCharacterAppBustY), 0.93f * 1.10f));
    CHECK(close(app.at(kCharacterAppBustZ), 1.03f * 1.10f));
    // The hook never writes the source vector.
    CHECK(close(app.source[0], 0.85f));
    CHECK(close(app.source[1], 0.93f));
    CHECK(close(app.source[2], 1.03f));

    // The same source applies again. If the hook used the stored value as its input, the second
    // result would be 0.85 * 1.10 * 1.10.
    CHECK_EQ(nx_hook_entry(&c, kCharacterBustScaleEntry), 1);
    CHECK(close(app.at(kCharacterAppBustX), 0.85f * 1.10f));
    CHECK(close(app.at(kCharacterAppBustY), 0.93f * 1.10f));
    CHECK(close(app.at(kCharacterAppBustZ), 1.03f * 1.10f));
}

NXTEST(preference_change_does_not_reinstall) {
    reset();
    TempExefs exefs;
    exefs.write_main(true);
    CHECK(nxrt::games::xcxns2::character_install(exefs.dir.string().c_str()));

    PrefState state{120};
    nxrt::games::xcxns2::character_set_bust_pref(pref_provider, &state);
    AppMemory app;
    app.source = {0.80f, 1.00f, 1.00f};
    Ctx c = app.context();

    CHECK_EQ(nx_hook_entry(&c, kCharacterBustScaleEntry), 1);
    CHECK(close(app.at(kCharacterAppBustX), 0.80f * 1.20f));
    CHECK(close(app.at(kCharacterAppBustY), 1.00f * 1.20f));
    CHECK(close(app.at(kCharacterAppBustZ), 1.00f * 1.20f));

    state.percent = 130;
    CHECK_EQ(nx_hook_entry(&c, kCharacterBustScaleEntry), 1);
    CHECK(close(app.at(kCharacterAppBustX), 0.80f * 1.30f));
    CHECK(close(app.at(kCharacterAppBustY), 1.00f * 1.30f));
    CHECK(close(app.at(kCharacterAppBustZ), 1.00f * 1.30f));

    CHECK(nxrt::games::xcxns2::character_hook_installed());
    CHECK_EQ(nxrt::hook_count_at(kCharacterBustScaleEntry, nxrt::HookKind::Entry), 1u);
}

NXTEST(clamps_to_engine_envelope) {
    reset();
    TempExefs exefs;
    exefs.write_main(true);
    CHECK(nxrt::games::xcxns2::character_install(exefs.dir.string().c_str()));

    PrefState state{140};
    nxrt::games::xcxns2::character_set_bust_pref(pref_provider, &state);
    AppMemory app;
    app.source = {0.50f, 1.50f, 1.00f};
    Ctx c = app.context();

    CHECK_EQ(nx_hook_entry(&c, kCharacterBustScaleEntry), 1);
    // The engine's own clamp applies to the original first, then to the scaled result.
    CHECK(close(app.at(kCharacterAppBustX), 0.70f * 1.40f));
    CHECK(close(app.at(kCharacterAppBustY), 1.40f));
    CHECK(close(app.at(kCharacterAppBustZ), 1.40f));
}
