// SPDX-License-Identifier: GPL-3.0-or-later
// XBX character appearance preferences and the provider for the bust-scale setter hook. See
// xcxns2_character_overlay.h for the contract.
#include "xcxns2_character_overlay.h"

#include <algorithm>
#include <atomic>
#include <cstdlib>
#include <cstring>
#include <map>
#include <mutex>
#include <new>
#include <string>
#include <utility>
#include <vector>

#include "nxrt/config.h"
#include "nxrt/log.h"
#include "xcxns2_character.h"
#include "xcxns2_character_baseline.h"
#include "xcxns2_character_data.h"

namespace nxrt::games::xcxns2 {
namespace {

constexpr const char* kTag = "xcx-char-pref";
constexpr const char* kSection = "xcx";
constexpr int kMinPercent = 70;
constexpr int kMaxPercent = 140;
constexpr int kOriginalPercent = 100;
constexpr int kPcIdMax = 22;
constexpr int kPcIdCount = kPcIdMax + 1;
constexpr uint64_t kAvatarFlagOffset = 700;   // bit 4 clear: the appearance object is the player's Avatar
constexpr uint64_t kGenderOffset = 736;       // 1 female, 0 male/other (f_7100340d44 writes sex != 1)

struct Snapshot {
    int bust[kPcIdCount] = {};
    float original_bust[kPcIdCount][3] = {};
    bool has_original[kPcIdCount] = {};
    bool eligible[kPcIdCount] = {};
    bool present_bust[kPcIdCount] = {};
    bool avatar_compatible = false;
    std::map<uint16_t, int> resources;  // npc_union.resource -> canonical pc_id
};

struct IdentityRecord {
    CharacterIdentityResolver fn = nullptr;
    void* user = nullptr;
};

struct NameSignature {
    bool unburger = false;
    std::string language;
    std::uintmax_t size = 0;
    std::filesystem::file_time_type updated{};

    bool operator==(const NameSignature& other) const {
        return unburger == other.unburger && language == other.language && size == other.size &&
               updated == other.updated;
    }
};

std::atomic<const Snapshot*> g_snapshot{nullptr};
std::atomic<const IdentityRecord*> g_identity{nullptr};
std::atomic<int> g_avatar_gender{-1};
std::atomic<uint64_t> g_provider_calls{0};
std::atomic<uint64_t> g_resolved{0};
std::atomic<uint64_t> g_unresolved{0};
std::atomic<uint64_t> g_avatar_female{0};
std::atomic<uint64_t> g_avatar_other{0};
std::atomic<uint64_t> g_model_applied{0};
std::atomic<uint32_t> g_seen_pc_mask{0};
std::atomic<uint64_t> g_applied_keys[kPcIdCount] = {};
constexpr uint32_t kNoResource = 0xffffffffu;
std::atomic<uint32_t> g_first_unresolved_resource{kNoResource};
std::atomic<uint32_t> g_first_resolved_resource{kNoResource};
thread_local uint64_t tls_apply_app = 0;
thread_local int tls_apply_pc_id = -1;
std::recursive_mutex g_mu;
std::vector<Snapshot*> g_retired_snapshots;
std::filesystem::path g_install_root;
CharacterCatalog g_catalog;
std::map<uint32_t, std::string> g_names;
NameSignature g_name_signature;
std::vector<play::GameCharacterRow> g_rows;
std::string g_note_zh;
std::string g_note_en;
std::string g_error;
bool g_initialized = false;
bool g_names_loaded = false;

std::string pref_key(int pc_id) {
    if (pc_id == 0) return "body_avatar_bust";
    return "body_" + std::to_string(pc_id) + "_bust";
}

int clamp_percent(int value) { return std::clamp(value, kMinPercent, kMaxPercent); }

bool read_pref(int pc_id, int* value, bool* present) {
    const std::string key = pref_key(pc_id);
    *present = config_has(kSection, key.c_str());
    const int64_t raw = config_get_int(kSection, key.c_str(), kOriginalPercent);
    *value = clamp_percent(static_cast<int>(raw));
    return true;
}

void publish_snapshot() {
    Snapshot* snapshot = new (std::nothrow) Snapshot();
    if (!snapshot) return;
    for (int pc_id = 0; pc_id < kPcIdCount; ++pc_id) {
        read_pref(pc_id, &snapshot->bust[pc_id], &snapshot->present_bust[pc_id]);
        if (pc_id == 0) {
            snapshot->eligible[0] = g_catalog.has_compatible_female_avatar_face();
        } else if (const CharacterDefinition* character = g_catalog.find(static_cast<uint32_t>(pc_id))) {
            snapshot->eligible[pc_id] = character->eligible;
            if (character->eligible) {
                snapshot->has_original[pc_id] =
                    character_baseline_for_pc_id(static_cast<uint32_t>(pc_id),
                                                 snapshot->original_bust[pc_id]);
            }
        }
    }
    snapshot->avatar_compatible = snapshot->eligible[0];
    snapshot->resources.clear();
    for (const auto& [resource, pc_id] : g_catalog.resources) {
        snapshot->resources[resource] = static_cast<int>(pc_id);
    }
    const Snapshot* previous = g_snapshot.exchange(snapshot, std::memory_order_acq_rel);
    if (previous) g_retired_snapshots.push_back(const_cast<Snapshot*>(previous));
}

bool read_guest_u16(uint64_t address, uint16_t* out) {
    if (!address) return false;
    std::memcpy(out, reinterpret_cast<const void*>(static_cast<uintptr_t>(address)), sizeof *out);
    return true;
}

bool read_guest_u32(uint64_t address, uint32_t* out) {
    if (!address) return false;
    std::memcpy(out, reinterpret_cast<const void*>(static_cast<uintptr_t>(address)), sizeof *out);
    return true;
}

int resolve_pc_id(uint64_t app) {
    const IdentityRecord* identity = g_identity.load(std::memory_order_acquire);
    if (identity && identity->fn) {
        const int resolved = identity->fn(app, identity->user);
        return resolved >= 0 && resolved <= kPcIdMax ? resolved : -1;
    }
    // The apply tests the "FaceColor" lookup at 0x7100340dd0 and enters the party branch when it
    // is zero; that branch sets bit 4 of app+700. Bit 4 is therefore clear for the player's
    // Avatar. The apply writes (source != 1) at app+736, so zero is the female Avatar. Both are
    // static facts of this Build ID; the live model still supplies the values.
    uint32_t flags = 0;
    if (!read_guest_u32(app + kAvatarFlagOffset, &flags)) return -1;
    if (((flags >> 4) & 1u) == 0) return 0;
    // A party model carries its character resource in the provider at +652. The apply entry hook
    // records that resource for the nested setter call on the same guest thread. Unknown
    // resources stay unresolved; they never fall back to a name, a FaceID or an allocation order.
    if (tls_apply_app == app && tls_apply_pc_id >= 0 && tls_apply_pc_id <= kPcIdMax) {
        return tls_apply_pc_id;
    }
    return -1;
}

int provider(uint64_t app, uint64_t source, void*, float original[3], bool* has_original) {
    (void)source;
    if (has_original) *has_original = false;
    const Snapshot* snapshot = g_snapshot.load(std::memory_order_acquire);
    if (!snapshot || !app) return kOriginalPercent;
    g_provider_calls.fetch_add(1, std::memory_order_relaxed);
    const int pc_id = resolve_pc_id(app);
    if (pc_id < 0 || pc_id > kPcIdMax) {
        g_unresolved.fetch_add(1, std::memory_order_relaxed);
        return kOriginalPercent;
    }
    g_resolved.fetch_add(1, std::memory_order_relaxed);
    g_seen_pc_mask.fetch_or(1u << pc_id, std::memory_order_relaxed);

    if (pc_id == 0) {
        uint32_t gender = 0;
        if (!read_guest_u32(app + kGenderOffset, &gender)) return kOriginalPercent;
        g_avatar_gender.store(gender == 1 ? 0 : 1, std::memory_order_relaxed);
        if (gender == 1) {
            g_avatar_female.fetch_add(1, std::memory_order_relaxed);
        } else {
            g_avatar_other.fetch_add(1, std::memory_order_relaxed);
        }
        if (gender != 1 || !snapshot->avatar_compatible) return kOriginalPercent;
    } else {
        // Every eligible party row is female; app+736 is 1 for female and 0 for male.
        uint32_t gender = 0;
        if (!read_guest_u32(app + kGenderOffset, &gender)) return kOriginalPercent;
        if (gender != 1) return kOriginalPercent;
    }
    if (!snapshot->eligible[pc_id]) return kOriginalPercent;
    if (original && has_original && snapshot->has_original[pc_id]) {
        for (int axis = 0; axis < 3; ++axis) original[axis] = snapshot->original_bust[pc_id][axis];
        *has_original = true;
    }
    return snapshot->bust[pc_id];
}

std::filesystem::path install_root_from_runtime() {
    if (const char* ini = std::getenv("NXRT_INI"); ini && *ini) {
        return std::filesystem::path(ini).parent_path();
    }
    const std::string configured = config_file_path();
    std::error_code error;
    if (!configured.empty()) {
        const std::filesystem::path absolute = std::filesystem::absolute(configured, error);
        if (!error) return absolute.parent_path();
    }
    const std::filesystem::path current = std::filesystem::current_path(error);
    return error ? std::filesystem::path() : current;
}

NameSignature current_name_signature() {
    NameSignature signature;
    const EffectiveCharacterPaths paths = effective_character_paths(g_install_root);
    signature.unburger = paths.unburger_active;
    signature.language = paths.language_folder;
    std::filesystem::path file;
    if (paths.unburger_active) {
        const std::filesystem::path loose =
            paths.mods / "UNBURGER" / "romfs" / "ub" / "common_ms.bdat";
        std::error_code ec;
        if (std::filesystem::is_regular_file(loose, ec)) file = loose;
    }
    if (file.empty()) file = paths.romfs / "sts.ard";
    std::error_code ec;
    signature.size = std::filesystem::file_size(file, ec);
    if (ec) signature.size = 0;
    signature.updated = std::filesystem::last_write_time(file, ec);
    if (ec) signature.updated = std::filesystem::file_time_type{};
    return signature;
}

void refresh_names() {
    const NameSignature signature = current_name_signature();
    if (g_names_loaded && signature == g_name_signature) return;
    g_name_signature = signature;
    g_names_loaded = true;
    g_names.clear();
    DataError error;
    if (!load_character_names(g_install_root, &g_names, &error)) {
        g_error = error.message.empty() ? "the effective character names could not be read" : error.message;
        NXLOG_W(kTag, "character names unavailable: %s", g_error.c_str());
    } else if (g_names.empty()) {
        g_error = "the effective DEF_PcList_ms table has no names";
    } else {
        g_error.clear();
    }
}

void rebuild_note() {
    const bool party_identity =
        (g_seen_pc_mask.load(std::memory_order_relaxed) & ~1u) != 0;
    g_note_zh =
        "胸部比例保存在 nxrt.ini 的 [xcx] 段，与启动器共用同一组键。队伍角色的修改在运行库看到模型后实时"
        "生效；Avatar 的修改在下一次外观应用时生效。模型尚未被看到时，会在下一次建立时应用。运行库只在"
        "数值变化时写入，不会每帧重复写入。";
    g_note_en =
        "The chest scale is stored in the [xcx] section of nxrt.ini and shared with the launcher. A "
        "party change applies live after the runtime has seen the model; an Avatar change applies at "
        "its next appearance update. A model not seen yet applies at its next build. The runtime "
        "writes only when the value changes, not every frame.";
    if (!party_identity) {
        g_note_zh +=
            " 队伍角色的数值已保存；运行库看到该角色模型后才会应用（行首的 ! 表示尚未看到）。";
        g_note_en +=
            " A party value is stored; it is applied after the runtime has seen that character's "
            "model (the ! marks a row not seen yet).";
    }
    if (g_avatar_gender.load(std::memory_order_relaxed) < 0) {
        g_note_zh += " Avatar 行在运行库看到女性玩家模型后出现。";
        g_note_en += " The Avatar row appears after the runtime sees the player's female model.";
    }
}

bool set_one(int pc_id, int value) {
    if (pc_id < 0 || pc_id > kPcIdMax) {
        g_error = "the character id is outside 0..22";
        return false;
    }
    const int clamped = clamp_percent(value);
    std::string error;
    const std::string key = pref_key(pc_id);
    if (!config_write(kSection, key.c_str(), std::to_string(clamped), &error)) {
        g_error = "could not write " + key + ": " + error;
        NXLOG_W(kTag, "%s", g_error.c_str());
        return false;
    }
    g_error.clear();
    publish_snapshot();
    return true;
}

bool reset_one(int pc_id) { return set_one(pc_id, kOriginalPercent); }

bool customization_available() {
    std::lock_guard<std::recursive_mutex> lock(g_mu);
    if (!g_initialized) character_customization_init();
    return g_initialized && character_hook_installed();
}

unsigned customization_rows(play::GameCharacterRow* out, unsigned capacity) {
    std::lock_guard<std::recursive_mutex> lock(g_mu);
    if (!g_initialized) character_customization_init();
    if (!out || capacity == 0 || !character_hook_installed()) return 0;
    refresh_names();
    rebuild_note();
    static std::atomic<uint64_t> last_logged_calls{0};
    static std::atomic<uint64_t> last_logged_model{0};
    const uint64_t calls = g_provider_calls.load(std::memory_order_relaxed);
    const uint64_t model_calls = g_model_applied.load(std::memory_order_relaxed);
    if (calls != last_logged_calls.load(std::memory_order_relaxed) ||
        model_calls != last_logged_model.load(std::memory_order_relaxed)) {
        last_logged_calls.store(calls, std::memory_order_relaxed);
        last_logged_model.store(model_calls, std::memory_order_relaxed);
        NXLOG_I("xcx-char-diag",
                "provider calls=%llu resolved=%llu unresolved=%llu avatar_female=%llu "
                "avatar_other=%llu model_applied=%llu setter_hook_calls=%llu "
                "apply_hook_calls=%llu",
                static_cast<unsigned long long>(calls),
                static_cast<unsigned long long>(g_resolved.load(std::memory_order_relaxed)),
                static_cast<unsigned long long>(g_unresolved.load(std::memory_order_relaxed)),
                static_cast<unsigned long long>(g_avatar_female.load(std::memory_order_relaxed)),
                static_cast<unsigned long long>(g_avatar_other.load(std::memory_order_relaxed)),
                static_cast<unsigned long long>(g_model_applied.load(std::memory_order_relaxed)),
                static_cast<unsigned long long>(character_hook_calls()),
                static_cast<unsigned long long>(character_apply_hook_calls()));
        const uint32_t first_resolved = g_first_resolved_resource.load(std::memory_order_relaxed);
        const uint32_t first_unresolved =
            g_first_unresolved_resource.load(std::memory_order_relaxed);
        const std::string resolved_text =
            first_resolved == kNoResource ? "none" : std::to_string(first_resolved);
        const std::string unresolved_text =
            first_unresolved == kNoResource ? "none" : std::to_string(first_unresolved);
        NXLOG_I("xcx-char-diag", "first resolved resource=%s first unresolved resource=%s",
                resolved_text.c_str(), unresolved_text.c_str());
    }
    g_rows.clear();
    const Snapshot* snapshot = g_snapshot.load(std::memory_order_acquire);
    if (!snapshot) return 0;

    if (g_avatar_gender.load(std::memory_order_relaxed) == 0 &&
        g_catalog.has_compatible_female_avatar_face()) {
        play::GameCharacterRow row;
        row.pc_id = 0;
        row.name = nullptr;
        row.avatar = true;
        row.eligible = true;
        row.runtime_confirmed = true;
        row.bust = snapshot->bust[0];
        g_rows.push_back(row);
    }
    for (const CharacterDefinition& character : g_catalog.characters) {
        if (!character.eligible) continue;
        const auto name = g_names.find(character.name_ref);
        if (name == g_names.end() || name->second.empty()) continue;
        play::GameCharacterRow row;
        row.pc_id = static_cast<int>(character.pc_id);
        row.name = name->second.c_str();
        row.avatar = false;
        row.eligible = true;
        row.runtime_confirmed =
            (g_seen_pc_mask.load(std::memory_order_relaxed) >> character.pc_id) & 1u;
        row.bust = snapshot->bust[character.pc_id];
        g_rows.push_back(row);
    }
    const unsigned count = static_cast<unsigned>(std::min<std::size_t>(g_rows.size(), capacity));
    for (unsigned index = 0; index < count; ++index) out[index] = g_rows[index];
    return count;
}

bool customization_set(int pc_id, int value) {
    std::lock_guard<std::recursive_mutex> lock(g_mu);
    if (!g_initialized) character_customization_init();
    return set_one(pc_id, value);
}

bool customization_reset(int pc_id) {
    std::lock_guard<std::recursive_mutex> lock(g_mu);
    if (!g_initialized) character_customization_init();
    return reset_one(pc_id);
}

bool customization_reset_all() {
    std::lock_guard<std::recursive_mutex> lock(g_mu);
    if (!g_initialized) character_customization_init();
    const Snapshot* snapshot = g_snapshot.load(std::memory_order_acquire);
    if (!snapshot) return false;
    bool ok = true;
    for (int pc_id = 0; pc_id < kPcIdCount; ++pc_id) {
        const bool wanted = pc_id == 0 || snapshot->eligible[pc_id] || snapshot->present_bust[pc_id];
        if (!wanted) continue;
        ok = set_one(pc_id, kOriginalPercent) && ok;
    }
    publish_snapshot();
    return ok;
}

const char* customization_note_zh() {
    std::lock_guard<std::recursive_mutex> lock(g_mu);
    if (g_note_zh.empty()) rebuild_note();
    return g_note_zh.c_str();
}

const char* customization_note_en() {
    std::lock_guard<std::recursive_mutex> lock(g_mu);
    if (g_note_en.empty()) rebuild_note();
    return g_note_en.c_str();
}

const char* customization_error() { return g_error.c_str(); }

}  // namespace

void character_customization_apply_model(const CharacterModelSample& sample) {
    if (!sample.valid || !sample.app || !sample.provider) return;
    if (((sample.flags700 >> 4) & 1u) == 0) return;  // Avatar is handled by the apply path.
    if (sample.gender736 != 1) return;               // party rows are female in the supported set.
    const Snapshot* snapshot = g_snapshot.load(std::memory_order_acquire);
    if (!snapshot) return;
    const auto found = snapshot->resources.find(sample.resource);
    if (found == snapshot->resources.end()) return;
    const int pc_id = found->second;
    if (pc_id <= 0 || pc_id > kPcIdMax) return;
    if (!snapshot->eligible[pc_id] || !snapshot->has_original[pc_id]) return;
    g_seen_pc_mask.fetch_or(1u << pc_id, std::memory_order_relaxed);

    const int pref = snapshot->bust[pc_id];
    const uint64_t key = (static_cast<uint64_t>(pc_id) << 32) |
                         static_cast<uint32_t>(pref) | 1ull;
    const bool key_seen = g_applied_keys[pc_id].load(std::memory_order_relaxed) == key;

    const float scale =
        static_cast<float>(std::clamp(pref, kMinPercent, kMaxPercent)) / 100.0f;
    const uint64_t offsets[3] = {kCharacterAppBustX, kCharacterAppBustY, kCharacterAppBustZ};
    bool changed = false;
    uint32_t desired[3] = {};
    for (int axis = 0; axis < 3; ++axis) {
        const float effective = std::clamp(
            std::clamp(snapshot->original_bust[pc_id][axis], 0.70f, 1.40f) * scale, 0.70f,
            1.40f);
        std::memcpy(&desired[axis], &effective, sizeof desired[axis]);
        uint32_t current = 0;
        std::memcpy(&current,
                    reinterpret_cast<const void*>(static_cast<uintptr_t>(sample.app + offsets[axis])),
                    sizeof current);
        if (current != desired[axis]) changed = true;
    }
    if (!changed) {
        if (!key_seen) g_applied_keys[pc_id].store(key, std::memory_order_relaxed);
        return;
    }
    for (int axis = 0; axis < 3; ++axis) {
        std::memcpy(reinterpret_cast<void*>(static_cast<uintptr_t>(sample.app + offsets[axis])),
                    &desired[axis], sizeof desired[axis]);
    }
    g_applied_keys[pc_id].store(key, std::memory_order_relaxed);
    g_model_applied.fetch_add(1, std::memory_order_relaxed);
}

void character_customization_note_apply(uint64_t provider, uint64_t app) {
    tls_apply_app = app;
    tls_apply_pc_id = -1;
    if (!provider || !app) return;
    uint16_t resource = 0;
    if (!read_guest_u16(provider + kCharacterProviderResource, &resource)) return;
    const Snapshot* snapshot = g_snapshot.load(std::memory_order_acquire);
    if (!snapshot) return;
    const auto found = snapshot->resources.find(resource);
    if (found != snapshot->resources.end()) {
        tls_apply_pc_id = found->second;
        uint32_t expected = kNoResource;
        g_first_resolved_resource.compare_exchange_strong(expected, resource,
                                                          std::memory_order_relaxed);
    } else if (resource != 0) {
        uint32_t expected = kNoResource;
        g_first_unresolved_resource.compare_exchange_strong(expected, resource,
                                                            std::memory_order_relaxed);
    }
}

CharacterCustomizationCounts character_customization_counts() {
    CharacterCustomizationCounts counts;
    counts.provider_calls = g_provider_calls.load(std::memory_order_relaxed);
    counts.resolved = g_resolved.load(std::memory_order_relaxed);
    counts.unresolved = g_unresolved.load(std::memory_order_relaxed);
    counts.avatar_female = g_avatar_female.load(std::memory_order_relaxed);
    counts.avatar_male_or_unknown = g_avatar_other.load(std::memory_order_relaxed);
    counts.model_applied = g_model_applied.load(std::memory_order_relaxed);
    return counts;
}

const play::GameCharacterCustomization& character_customization() {
    static const play::GameCharacterCustomization table = {
        &customization_available,
        &customization_rows,
        &customization_set,
        &customization_reset,
        &customization_reset_all,
        &customization_note_zh,
        &customization_note_en,
        &customization_error,
    };
    return table;
}

bool character_customization_init() {
    return character_customization_init_at(install_root_from_runtime());
}

bool character_customization_init_at(const std::filesystem::path& install_root) {
    std::lock_guard<std::recursive_mutex> lock(g_mu);
    g_install_root = install_root;
    g_initialized = true;
    g_names_loaded = false;
    g_names.clear();
    g_error.clear();
    g_catalog = CharacterCatalog{};
    DataError error;
    if (!load_character_catalog(g_install_root, &g_catalog, &error)) {
        g_error = error.message.empty() ? "the effective character data could not be read" : error.message;
        NXLOG_W(kTag, "character catalog unavailable: %s", g_error.c_str());
    }
    publish_snapshot();
    rebuild_note();
    character_set_bust_pref(&provider, nullptr);
    NXLOG_I(kTag, "character preferences: %zu catalog rows, %zu avatar faces, hook %s", g_catalog.characters.size(),
            g_catalog.avatar_faces.size(), character_hook_installed() ? "installed" : "not installed");
    return g_catalog.loaded;
}

void character_customization_shutdown() {
    std::lock_guard<std::recursive_mutex> lock(g_mu);
    const uint64_t provider_calls = g_provider_calls.load(std::memory_order_relaxed);
    const uint64_t setter_calls = character_hook_calls();
    const uint64_t apply_calls = character_apply_hook_calls();
    if (provider_calls != 0 || setter_calls != 0 || apply_calls != 0) {
        NXLOG_I("xcx-char-diag",
                "shutdown: provider calls=%llu resolved=%llu unresolved=%llu avatar_female=%llu "
                "avatar_other=%llu model_applied=%llu setter_hook_calls=%llu "
                "apply_hook_calls=%llu",
                static_cast<unsigned long long>(provider_calls),
                static_cast<unsigned long long>(g_resolved.load(std::memory_order_relaxed)),
                static_cast<unsigned long long>(g_unresolved.load(std::memory_order_relaxed)),
                static_cast<unsigned long long>(g_avatar_female.load(std::memory_order_relaxed)),
                static_cast<unsigned long long>(g_avatar_other.load(std::memory_order_relaxed)),
                static_cast<unsigned long long>(g_model_applied.load(std::memory_order_relaxed)),
                static_cast<unsigned long long>(setter_calls),
                static_cast<unsigned long long>(apply_calls));
    }
    character_set_bust_pref(nullptr, nullptr);
    g_identity.store(nullptr, std::memory_order_release);
    const Snapshot* snapshot = g_snapshot.exchange(nullptr, std::memory_order_acq_rel);
    if (snapshot) g_retired_snapshots.push_back(const_cast<Snapshot*>(snapshot));
    g_initialized = false;
    g_names_loaded = false;
    g_catalog = CharacterCatalog{};
    g_names.clear();
    g_rows.clear();
    g_error.clear();
    g_avatar_gender.store(-1, std::memory_order_relaxed);
    g_provider_calls.store(0, std::memory_order_relaxed);
    g_resolved.store(0, std::memory_order_relaxed);
    g_unresolved.store(0, std::memory_order_relaxed);
    g_avatar_female.store(0, std::memory_order_relaxed);
    g_avatar_other.store(0, std::memory_order_relaxed);
    g_model_applied.store(0, std::memory_order_relaxed);
    g_seen_pc_mask.store(0, std::memory_order_relaxed);
    for (unsigned i = 0; i < kPcIdCount; ++i) g_applied_keys[i].store(0, std::memory_order_relaxed);
    g_first_resolved_resource.store(kNoResource, std::memory_order_relaxed);
    g_first_unresolved_resource.store(kNoResource, std::memory_order_relaxed);
    tls_apply_app = 0;
    tls_apply_pc_id = -1;
}

void character_customization_set_identity(CharacterIdentityResolver fn, void* user) {
    if (!fn) {
        g_identity.store(nullptr, std::memory_order_release);
        return;
    }
    const IdentityRecord* record = new (std::nothrow) IdentityRecord{fn, user};
    if (record) g_identity.store(record, std::memory_order_release);
}

int character_customization_preference(uint64_t app, uint64_t source) {
    float original[3] = {};
    bool has_original = false;
    return provider(app, source, nullptr, original, &has_original);
}

int character_customization_effective(uint64_t app, uint64_t source, float out[3],
                                      bool* has_original) {
    float original[3] = {};
    bool has = false;
    const int percent = provider(app, source, nullptr, original, &has);
    if (has_original) *has_original = has;
    if (!out) return percent;
    if (!has && source) {
        std::memcpy(original, reinterpret_cast<const void*>(static_cast<uintptr_t>(source)),
                    sizeof original);
    } else if (!has) {
        return percent;
    }
    const float scale =
        static_cast<float>(std::clamp(percent, kMinPercent, kMaxPercent)) / 100.0f;
    for (int axis = 0; axis < 3; ++axis) {
        out[axis] = std::clamp(std::clamp(original[axis], 0.70f, 1.40f) * scale, 0.70f, 1.40f);
    }
    return percent;
}

int character_customization_avatar_gender() {
    return g_avatar_gender.load(std::memory_order_relaxed);
}

void character_customization_note_avatar_gender(int value) {
    g_avatar_gender.store(value == 0 ? 0 : 1, std::memory_order_relaxed);
}

}  // namespace nxrt::games::xcxns2
