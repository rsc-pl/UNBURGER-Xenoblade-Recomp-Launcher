// SPDX-License-Identifier: GPL-3.0-or-later
// Synthetic tests for the XBX character appearance overlay, its shared [xcx] preference store and
// the provider that feeds the bust-scale setter hook. The fixtures are small hand-built BDAT tables
// in a temporary install directory; no game data, save, mod or guest code is read or written.
#include <algorithm>
#include <array>
#include <chrono>
#include <cmath>
#include <cstdint>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <iterator>
#include <map>
#include <string>
#include <variant>
#include <vector>

#include "test_framework.h"

#include "nxrt/config.h"
#include "nxrt/hooks.h"
#include "xcxns2_character.h"
#include "xcxns2_character_baseline.h"
#include "xcxns2_character_data.h"
#include "xcxns2_character_overlay.h"
#include "xcxns2_play_defaults.h"

NXTEST_GROUP(xcxns2_character_overlay)

namespace {

namespace fs = std::filesystem;
using nxrt::games::xcxns2::CharacterCatalog;
using nxrt::games::xcxns2::murmur3;
using nxrt::games::xcxns2::xxh64;

constexpr uint8_t kTypeU8 = 1;
constexpr uint8_t kTypeU16 = 2;
constexpr uint8_t kTypeU32 = 4;
constexpr uint8_t kTypeString = 7;

struct Cell {
    uint8_t type = kTypeU8;
    std::variant<uint8_t, uint16_t, uint32_t, std::string> value;
};

Cell u8_cell(uint8_t value) { return Cell{kTypeU8, value}; }
Cell u16_cell(uint16_t value) { return Cell{kTypeU16, value}; }
Cell u32_cell(uint32_t value) { return Cell{kTypeU32, value}; }
Cell str_cell(std::string value) { return Cell{kTypeString, std::move(value)}; }

struct Column {
    std::string name;
    std::vector<Cell> cells;
};

struct Table {
    std::string name;
    uint32_t base_id = 0;
    std::vector<Column> columns;

    void add_u8(const char* name, uint8_t value) { add(name, u8_cell(value)); }
    void add_u16(const char* name, uint16_t value) { add(name, u16_cell(value)); }
    void add_u32(const char* name, uint32_t value) { add(name, u32_cell(value)); }
    void add_str(const char* name, std::string value) { add(name, str_cell(std::move(value))); }

private:
    void add(const char* name, Cell cell) {
        for (Column& column : columns) {
            if (column.name == name) {
                column.cells.push_back(std::move(cell));
                return;
            }
        }
        columns.push_back(Column{name, {std::move(cell)}});
    }
};

void append_u32(std::vector<uint8_t>& out, uint32_t value) {
    out.push_back(static_cast<uint8_t>(value));
    out.push_back(static_cast<uint8_t>(value >> 8));
    out.push_back(static_cast<uint8_t>(value >> 16));
    out.push_back(static_cast<uint8_t>(value >> 24));
}

void set_u16(std::vector<uint8_t>& out, std::size_t at, uint16_t value) {
    out[at] = static_cast<uint8_t>(value);
    out[at + 1] = static_cast<uint8_t>(value >> 8);
}

void set_u32(std::vector<uint8_t>& out, std::size_t at, uint32_t value) {
    out[at] = static_cast<uint8_t>(value);
    out[at + 1] = static_cast<uint8_t>(value >> 8);
    out[at + 2] = static_cast<uint8_t>(value >> 16);
    out[at + 3] = static_cast<uint8_t>(value >> 24);
}

std::size_t cell_size(uint8_t type) { return type == kTypeU8 ? 1 : type == kTypeU16 ? 2 : 4; }

uint32_t hash_text(const std::string& text) { return murmur3(text.data(), text.size()); }

std::vector<uint8_t> build_table(const Table& table) {
    std::size_t rows = 0;
    std::size_t row_length = 0;
    for (const Column& column : table.columns) {
        rows = std::max(rows, column.cells.size());
        row_length += cell_size(column.cells.empty() ? kTypeU8 : column.cells[0].type);
    }
    std::vector<uint8_t> pool;
    pool.push_back(0);
    append_u32(pool, hash_text(table.name));
    std::vector<uint16_t> column_name_offsets;
    column_name_offsets.reserve(table.columns.size());
    for (const Column& column : table.columns) {
        column_name_offsets.push_back(static_cast<uint16_t>(pool.size()));
        append_u32(pool, hash_text(column.name));
    }
    const std::size_t columns_size = table.columns.size() * 3;
    const std::size_t row_offset = 48 + columns_size;
    const std::size_t string_offset = row_offset + row_length * rows;
    std::vector<uint8_t> out(string_offset, 0);
    std::memcpy(out.data(), "BDAT", 4);
    set_u32(out, 4, 0x3004);
    set_u32(out, 8, static_cast<uint32_t>(table.columns.size()));
    set_u32(out, 12, static_cast<uint32_t>(rows));
    set_u32(out, 16, table.base_id);
    set_u32(out, 24, 48);
    set_u32(out, 32, static_cast<uint32_t>(row_offset));
    set_u32(out, 36, static_cast<uint32_t>(row_length));
    set_u32(out, 40, static_cast<uint32_t>(string_offset));
    set_u32(out, 44, 0);  // set after the pool is complete

    std::size_t column_at = 48;
    std::size_t offset = 0;
    for (std::size_t index = 0; index < table.columns.size(); ++index) {
        const Column& column = table.columns[index];
        const uint8_t type = column.cells.empty() ? kTypeU8 : column.cells[0].type;
        out[column_at] = type;
        set_u16(out, column_at + 1, column_name_offsets[index]);
        column_at += 3;
        for (std::size_t row = 0; row < column.cells.size(); ++row) {
            const Cell& cell = column.cells[row];
            const std::size_t at = row_offset + row * row_length + offset;
            switch (cell.type) {
                case kTypeU8:
                    out[at] = std::get<uint8_t>(cell.value);
                    break;
                case kTypeU16:
                    set_u16(out, at, std::get<uint16_t>(cell.value));
                    break;
                case kTypeU32:
                    set_u32(out, at, std::get<uint32_t>(cell.value));
                    break;
                case kTypeString: {
                    const std::string& text = std::get<std::string>(cell.value);
                    const uint32_t string_at = static_cast<uint32_t>(pool.size());
                    pool.insert(pool.end(), text.begin(), text.end());
                    pool.push_back(0);
                    set_u32(out, at, string_at);
                    break;
                }
                default:
                    break;
            }
        }
        offset += cell_size(type);
    }
    out.insert(out.end(), pool.begin(), pool.end());
    set_u32(out, 44, static_cast<uint32_t>(pool.size()));
    return out;
}

std::vector<uint8_t> build_bdat(const std::vector<Table>& tables) {
    const std::size_t header = 16;
    const std::size_t list = tables.size() * 4;
    std::vector<uint8_t> out(header + list, 0);
    std::memcpy(out.data(), "BDAT", 4);
    set_u32(out, 4, 0x01001004);
    set_u32(out, 8, static_cast<uint32_t>(tables.size()));
    for (std::size_t index = 0; index < tables.size(); ++index) {
        const std::vector<uint8_t> table = build_table(tables[index]);
        set_u32(out, header + index * 4, static_cast<uint32_t>(out.size()));
        out.insert(out.end(), table.begin(), table.end());
    }
    set_u32(out, 12, static_cast<uint32_t>(out.size()));
    return out;
}

std::vector<uint8_t> wrap_xbc1(const std::vector<uint8_t>& payload) {
    std::vector<uint8_t> out(0x30, 0);
    std::memcpy(out.data(), "xbc1", 4);
    set_u32(out, 4, 0);
    set_u32(out, 8, static_cast<uint32_t>(payload.size()));
    set_u32(out, 12, static_cast<uint32_t>(payload.size()));
    out.insert(out.end(), payload.begin(), payload.end());
    return out;
}

struct ArchiveMember {
    std::string path;
    std::vector<uint8_t> block;
};

void write_archive(const fs::path& romfs, const std::vector<ArchiveMember>& members) {
    constexpr uint32_t kAlignment = 0x10;
    std::vector<uint8_t> index(16, 0);
    std::memcpy(index.data(), "arh2", 4);
    set_u32(index, 4, static_cast<uint32_t>(members.size()));
    set_u32(index, 8, kAlignment);
    std::vector<uint8_t> data;
    for (const ArchiveMember& member : members) {
        std::vector<uint8_t> hash_input = {'/'};
        hash_input.insert(hash_input.end(), member.path.begin(), member.path.end());
        std::vector<uint8_t> entry(16, 0);
        const uint64_t hash = xxh64(hash_input.data(), hash_input.size());
        set_u32(entry, 0, static_cast<uint32_t>(hash));
        set_u32(entry, 4, static_cast<uint32_t>(hash >> 32));
        set_u32(entry, 8, static_cast<uint32_t>(member.block.size()));
        set_u32(entry, 12, static_cast<uint32_t>(member.block.size() - 0x30));
        index.insert(index.end(), entry.begin(), entry.end());
        data.insert(data.end(), member.block.begin(), member.block.end());
        while (data.size() % kAlignment != 0) data.push_back(0);
    }
    fs::create_directories(romfs);
    std::ofstream index_file(romfs / "sts.arh", std::ios::binary);
    index_file.write(reinterpret_cast<const char*>(index.data()),
                     static_cast<std::streamsize>(index.size()));
    std::ofstream data_file(romfs / "sts.ard", std::ios::binary);
    data_file.write(reinterpret_cast<const char*>(data.data()),
                    static_cast<std::streamsize>(data.size()));
}

struct TempInstall {
    fs::path root;

    TempInstall() {
        const auto stamp = std::chrono::steady_clock::now().time_since_epoch().count();
        root = fs::temp_directory_path() /
               ("xcx-character-overlay-" + std::to_string(static_cast<long long>(stamp)));
        fs::create_directories(root);
    }
    ~TempInstall() {
        std::error_code ignored;
        fs::remove_all(root, ignored);
    }

    void write(const fs::path& relative, const std::vector<uint8_t>& bytes) const {
        const fs::path path = root / relative;
        fs::create_directories(path.parent_path());
        std::ofstream file(path, std::ios::binary);
        file.write(reinterpret_cast<const char*>(bytes.data()),
                   static_cast<std::streamsize>(bytes.size()));
    }

    void write_text(const fs::path& relative, const std::string& text) const {
        write(relative, std::vector<uint8_t>(text.begin(), text.end()));
    }

    void write_ini(const std::string& text) const { write_text("nxrt.ini", text); }
    void write_exefs(bool supported) const {
        std::array<uint8_t, 0x60> header{};
        std::memcpy(header.data(), "NSO0", 4);
        if (supported) {
            const uint8_t build_id[20] = {0xCE, 0xCD, 0x40, 0x49, 0x55, 0x03, 0x5A, 0x51, 0x74, 0x7C,
                                          0x74, 0x6C, 0xFA, 0x65, 0x2E, 0x10, 0xD3, 0xEB, 0xBB, 0xB2};
            std::memcpy(header.data() + 0x40, build_id, sizeof build_id);
        }
        write("exefs/main", std::vector<uint8_t>(header.begin(), header.end()));
    }
};

struct CommonFixture {
    std::vector<uint8_t> common;
    std::vector<uint8_t> names_us;
    std::vector<uint8_t> names_jp;
    std::vector<uint8_t> names_unburger;
};

Table pc_table() {
    Table table;
    table.name = "DEF_PcList";
    table.base_id = 0;
    for (uint32_t row = 0; row <= 50; ++row) {
        uint32_t name_ref = 0;
        uint16_t face_id = 0, sex = 0, ui = 0;
        uint8_t scale = 0, bust_x = 0, bust_y = 0, bust_z = 0;
        if (row >= 1 && row <= 22) {
            name_ref = 1000 + row;
            face_id = static_cast<uint16_t>(row);
            ui = static_cast<uint16_t>(2835 + row);
            // The ten technically compatible rows and the excluded cases.
            sex = (row == 6 || row == 7 || row == 8 || row == 11 || row == 12 || row == 13 ||
                   row == 14 || row == 15 || row == 16 || row == 17 || row == 18 || row == 20 ||
                   row == 21)
                      ? 2
                      : 1;
            scale = row == 12 ? 85 : row == 13 ? 87 : row == 14 ? 93 : row == 18 ? 88
                    : row == 20 ? 96 : row == 21 ? 92 : 95;
            bust_x = row == 12 ? 76 : row == 13 ? 85 : row == 14 ? 93 : row == 20 ? 103 : row == 21 ? 92 : 100;
            bust_y = row == 12 ? 78 : bust_x;
            bust_z = row == 12 ? 70 : bust_x;
            if (row == 7) bust_x = bust_y = bust_z = 0;
        } else if (row == 50) {
            name_ref = 1011;  // the same text row as canonical 11
            face_id = 12;
            sex = 2;
            ui = 2854;
            scale = 95;
            bust_x = bust_y = bust_z = 100;
        }
        table.add_u16("Name", static_cast<uint16_t>(name_ref));
        table.add_u16("FaceID", face_id);
        table.add_u16("Sex", sex);
        table.add_u8("Scale", scale);
        table.add_u8("BustScaleX", bust_x);
        table.add_u8("BustScaleY", bust_y);
        table.add_u8("BustScaleZ", bust_z);
        table.add_u16("UI", ui);
    }
    return table;
}

Table npc_table() {
    Table table;
    table.name = "npc_union";
    table.base_id = 0;
    for (uint32_t row = 0; row <= 23; ++row) {
        uint8_t sex = 1;
        uint16_t age = 30;
        uint16_t resource = static_cast<uint16_t>(row);
        std::string chr, mot;
        uint16_t ui = 0;
        if (row == 19) resource = 715;
        if (row == 20) resource = 718;
        if (row == 21) resource = 719;
        if (row == 22) resource = 720;
        if (row == 23) resource = 40;
        if (row >= 1 && row <= 22) {
            ui = 1;
            sex = (row == 6 || row == 7 || row == 8 || row == 11 || row == 12 || row == 13 ||
                   row == 14 || row == 15 || row == 16 || row == 17 || row == 18 || row == 20 ||
                   row == 21)
                      ? 2
                      : 1;
            age = row == 2 ? 0 : row == 12 ? 13 : row == 13 ? 18 : row == 18 ? 19 : 25;
            chr = "pc" + std::to_string(row) + "0000";
            mot = "mot" + std::to_string(row);
            if (row == 6) mot.clear();
            if (row == 8) chr.clear();
        } else if (row == 23) {
            sex = 2;
            age = 65535;
            chr = "pc110000";
            mot = "mot11";
        }
        table.add_u8("sex", sex);
        table.add_u16("age", age);
        table.add_u16("resource", resource);
        table.add_str("PathChr", chr);
        table.add_str("PathMot", mot);
        table.add_u16("UI", ui);
    }
    return table;
}

Table avatar_table() {
    Table table;
    table.name = "MNU_AvatarCharList";
    table.base_id = 0;
    for (uint32_t row = 0; row < 14; ++row) {
        const bool female = row >= 7;
        table.add_u16("ResourceID", static_cast<uint16_t>(58 + row));
        table.add_u8("SexType", female ? 1 : 0);
        table.add_u8("AgeType", 1);
        table.add_u8("ScaleMin", 89);
        table.add_u8("ScaleMax", 106);
        table.add_u8("BustScaleXMin", female ? 70 : 0);
        table.add_u8("BustScaleYMin", female ? 70 : 0);
        table.add_u8("BustScaleZMin", female ? 70 : 0);
        table.add_u8("BustScaleXMax", female ? 140 : 0);
        table.add_u8("BustScaleYMax", female ? 140 : 0);
        table.add_u8("BustScaleZMax", female ? 140 : 0);
    }
    return table;
}

Table names_table(const std::string& prefix) {
    Table table;
    table.name = "DEF_PcList_ms";
    table.base_id = 1000;
    for (uint32_t id = 1000; id <= 1022; ++id) {
        table.add_str("name", prefix + "-" + std::to_string(id));
    }
    return table;
}

CommonFixture make_fixture() {
    CommonFixture fixture;
    fixture.common = build_bdat({pc_table(), npc_table(), avatar_table()});
    fixture.names_us = build_bdat({names_table("US")});
    fixture.names_jp = build_bdat({names_table("JP")});
    fixture.names_unburger = build_bdat({names_table("UB")});
    return fixture;
}

void install_fixture(const TempInstall& install, const CommonFixture& fixture, bool unburger,
                     const std::string& language = "English",
                     const std::string& extra_ini = "") {
    fs::create_directories(install.root / "mods" / "UNBURGER" / "romfs" / "ub");
    install.write("mods/UNBURGER/romfs/ub/common.bdat", fixture.common);
    install.write("mods/UNBURGER/romfs/ub/common_ms.bdat", fixture.names_unburger);
    write_archive(install.root / "romfs",
                  {{"bdat/us/common_ms.bdat", wrap_xbc1(fixture.names_us)},
                   {"bdat/jp/common_ms.bdat", wrap_xbc1(fixture.names_jp)},
                   {"bdat/common.bdat", wrap_xbc1(fixture.common)}});
    std::string ini = "[system]\nlanguage = " + language + "\n\n[mods]\n";
    if (unburger) {
        ini += "order = UNBURGER\n";
    } else {
        ini += "order = \n";
    }
    ini += "disabled = \n";
    ini += "pending_rebuild = \n\n";
    ini += extra_ini;
    install.write_ini(ini);
    install.write_exefs(true);
}

void load_config(const TempInstall& install) {
    nxrt::config_clear();
    nxrt::config_load_file((install.root / "nxrt.ini").string().c_str());
}

void start_surface(const TempInstall& install) {
    nxrt::games::xcxns2::character_uninstall();
    nxrt::hooks_clear();
    nxrt::games::xcxns2::character_customization_shutdown();
    load_config(install);
    CHECK(nxrt::games::xcxns2::character_install((install.root / "exefs").string().c_str()));
    nxrt::games::xcxns2::character_customization_init_at(install.root);
}

void stop_surface() {
    nxrt::games::xcxns2::character_customization_shutdown();
    nxrt::games::xcxns2::character_uninstall();
    nxrt::hooks_clear();
    nxrt::config_clear();
}

std::string read_text(const fs::path& path) {
    std::ifstream file(path, std::ios::binary);
    return std::string(std::istreambuf_iterator<char>(file), std::istreambuf_iterator<char>());
}

std::map<std::string, std::string> list_files(const fs::path& root) {
    std::map<std::string, std::string> files;
    for (const fs::directory_entry& entry : fs::recursive_directory_iterator(root)) {
        if (!entry.is_regular_file()) continue;
        const std::string relative = fs::relative(entry.path(), root).generic_string();
        if (relative == "nxrt.ini") continue;
        files[relative] = read_text(entry.path());
    }
    return files;
}

}  // namespace

NXTEST(the_catalog_reads_effective_names_and_eligibility) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    start_surface(install);
    CharacterCatalog catalog;
    nxrt::games::xcxns2::DataError error;
    CHECK(nxrt::games::xcxns2::load_character_catalog(install.root, &catalog, &error));
    CHECK_EQ(catalog.characters.size(), 22u);
    std::vector<uint32_t> eligible;
    for (const auto& character : catalog.characters) {
        if (character.eligible) eligible.push_back(character.pc_id);
    }
    CHECK(eligible == (std::vector<uint32_t>{11, 12, 13, 14, 15, 16, 17, 18, 20, 21}));
    CHECK(catalog.find(7) != nullptr && !catalog.find(7)->eligible);
    CHECK(catalog.find(8) != nullptr && !catalog.find(8)->eligible);
    CHECK(catalog.find(6) != nullptr && !catalog.find(6)->eligible);
    stop_surface();
}

NXTEST(effective_names_prefer_unburger_then_the_language) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    load_config(install);
    std::map<uint32_t, std::string> names;
    nxrt::games::xcxns2::DataError error;
    CHECK(nxrt::games::xcxns2::load_character_names(install.root, &names, &error));
    CHECK_EQ(names[1011], std::string("UB-1011"));

    install.write_ini("[system]\nlanguage = English\n\n[mods]\norder = \n");
    load_config(install);
    CHECK(nxrt::games::xcxns2::load_character_names(install.root, &names, &error));
    CHECK_EQ(names[1011], std::string("US-1011"));

    install.write_ini("[system]\nlanguage = Japanese\n\n[mods]\norder = \n");
    load_config(install);
    CHECK(nxrt::games::xcxns2::load_character_names(install.root, &names, &error));
    CHECK_EQ(names[1011], std::string("JP-1011"));
    stop_surface();
}

NXTEST(a_missing_or_invalid_language_hides_the_names) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, false, "auto");
    load_config(install);
    std::map<uint32_t, std::string> names;
    nxrt::games::xcxns2::DataError error;
    CHECK(!nxrt::games::xcxns2::load_character_names(install.root, &names, &error));
    CHECK(error.kind == nxrt::games::xcxns2::DataErrorKind::LanguageUnresolved);
    CHECK(names.empty());
    stop_surface();
}

NXTEST(a_pending_or_disabled_unburger_uses_the_language) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    load_config(install);
    std::map<uint32_t, std::string> names;
    nxrt::games::xcxns2::DataError error;
    CHECK(nxrt::games::xcxns2::load_character_names(install.root, &names, &error));
    CHECK_EQ(names[1011], std::string("UB-1011"));

    install.write_ini("[system]\nlanguage = English\n\n[mods]\norder = UNBURGER\ndisabled = UNBURGER\n");
    load_config(install);
    CHECK(nxrt::games::xcxns2::load_character_names(install.root, &names, &error));
    CHECK_EQ(names[1011], std::string("US-1011"));

    install.write_ini("[system]\nlanguage = English\n\n[mods]\norder = UNBURGER\npending_rebuild = UNBURGER\n");
    load_config(install);
    CHECK(nxrt::games::xcxns2::load_character_names(install.root, &names, &error));
    CHECK_EQ(names[1011], std::string("US-1011"));
    stop_surface();
}

NXTEST(a_mod_or_language_change_refreshes_the_overlay_names) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    start_surface(install);
    const auto& table = nxrt::games::xcxns2::character_customization();
    std::array<nxrt::play::GameCharacterRow, 32> rows{};
    auto name_for = [&](int pc_id) -> std::string {
        const unsigned count = table.rows(rows.data(), static_cast<unsigned>(rows.size()));
        for (unsigned i = 0; i < count; ++i) {
            if (rows[i].pc_id == pc_id && rows[i].name) return rows[i].name;
        }
        return {};
    };
    CHECK_EQ(name_for(11), std::string("UB-1011"));

    install.write_ini("[system]\nlanguage = AmericanEnglish\n\n[mods]\norder = \n");
    load_config(install);
    CHECK_EQ(name_for(11), std::string("US-1011"));

    install.write_ini("[system]\nlanguage = Japanese\n\n[mods]\norder = \n");
    load_config(install);
    CHECK_EQ(name_for(11), std::string("JP-1011"));
    stop_surface();
}

NXTEST(the_duplicate_row_maps_to_the_canonical_key) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    start_surface(install);
    CharacterCatalog catalog;
    nxrt::games::xcxns2::DataError error;
    CHECK(nxrt::games::xcxns2::load_character_catalog(install.root, &catalog, &error));
    const auto variant = catalog.variants.find(50);
    CHECK(variant != catalog.variants.end());
    CHECK_EQ(variant->second, 11u);
    CHECK(catalog.find(11) != nullptr);
    CHECK(catalog.find(11)->variant_rows == (std::vector<uint32_t>{50}));
    stop_surface();
}

NXTEST(preferences_use_the_shared_xcx_schema) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true,
                    "English",
                    "# player comment\n[other]\nkeep = 1\n\n[xcx]\nbody_11_bust = 130\nbody_13_bust = 90\n");
    start_surface(install);
    const auto& table = nxrt::games::xcxns2::character_customization();
    CHECK(table.available());
    CHECK(table.set(11, 135));
    CHECK(table.set(13, 95));
    const std::string text = read_text(install.root / "nxrt.ini");
    CHECK(text.find("# player comment") != std::string::npos);
    CHECK(text.find("[other]") != std::string::npos);
    CHECK(text.find("keep = 1") != std::string::npos);
    CHECK(text.find("body_11_bust = 135") != std::string::npos);
    CHECK(text.find("body_13_bust = 95") != std::string::npos);
    CHECK(text.find("body_0_bust") == std::string::npos);
    CHECK(text.find("body_11_scale") == std::string::npos);
    CHECK(text.find("US-") == std::string::npos);
    CHECK(text.find("UB-") == std::string::npos);
    stop_surface();
}

NXTEST(preferences_clamp_to_the_slider_range) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    start_surface(install);
    const auto& table = nxrt::games::xcxns2::character_customization();
    CHECK(table.set(11, 5));
    CHECK(table.set(13, 200));
    const std::string text = read_text(install.root / "nxrt.ini");
    CHECK(text.find("body_11_bust = 70") != std::string::npos);
    CHECK(text.find("body_13_bust = 140") != std::string::npos);
    stop_surface();
}

NXTEST(reset_and_reset_all_write_the_original_percentage) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    start_surface(install);
    const auto& table = nxrt::games::xcxns2::character_customization();
    CHECK(table.set(11, 140));
    CHECK(table.reset(11));
    CHECK(read_text(install.root / "nxrt.ini").find("body_11_bust = 100") != std::string::npos);
    CHECK(table.set(13, 80));
    CHECK(table.reset_all());
    const std::string text = read_text(install.root / "nxrt.ini");
    CHECK(text.find("body_13_bust = 100") != std::string::npos);
    CHECK(text.find("body_avatar_bust = 100") != std::string::npos);
    stop_surface();
}

NXTEST(the_provider_returns_the_original_at_100) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    start_surface(install);
    std::vector<uint32_t> app(0x300 / 4, 0);
    CHECK_EQ(nxrt::games::xcxns2::character_customization_preference(
                 reinterpret_cast<uint64_t>(app.data()), 0),
             100);
    stop_surface();
}

NXTEST(the_provider_is_not_cumulative) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    start_surface(install);
    const auto& table = nxrt::games::xcxns2::character_customization();
    CHECK(table.set(11, 130));
    std::vector<uint32_t> app(0x300 / 4, 0);
    app[700 / 4] = 1u << 4;
    const std::array<float, 3> source = {1.0f, 1.0f, 1.0f};
    const int first = nxrt::games::xcxns2::character_customization_preference(
        reinterpret_cast<uint64_t>(app.data()), reinterpret_cast<uint64_t>(source.data()));
    const int second = nxrt::games::xcxns2::character_customization_preference(
        reinterpret_cast<uint64_t>(app.data()), reinterpret_cast<uint64_t>(source.data()));
    CHECK_EQ(first, 100);   // no party identity: leave the original
    CHECK_EQ(second, 100);
    CHECK_EQ(source[0], 1.0f);
    CHECK_EQ(source[1], 1.0f);
    CHECK_EQ(source[2], 1.0f);
    stop_surface();
}

NXTEST(an_unknown_party_identity_leaves_the_original) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    start_surface(install);
    const auto& table = nxrt::games::xcxns2::character_customization();
    CHECK(table.set(11, 130));
    uint32_t app[0x300 / 4] = {};
    app[700 / 4] = 1u << 4;  // not the Avatar
    const int value = nxrt::games::xcxns2::character_customization_preference(
        reinterpret_cast<uint64_t>(app), 0);
    CHECK_EQ(value, 100);
    stop_surface();
}

int known_identity(uint64_t app, void*) {
    const uint32_t marker = *reinterpret_cast<const uint32_t*>(static_cast<uintptr_t>(app));
    return marker == 11 ? 11 : -1;
}

NXTEST(a_known_identity_applies_the_character_preference) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    start_surface(install);
    const auto& table = nxrt::games::xcxns2::character_customization();
    CHECK(table.set(11, 130));
    nxrt::games::xcxns2::character_customization_set_identity(&known_identity, nullptr);
    std::vector<uint32_t> app(0x300 / 4, 0);
    app[700 / 4] = 1u << 4;
    app[736 / 4] = 1;  // female
    app[0] = 11;
    CHECK_EQ(nxrt::games::xcxns2::character_customization_preference(
                 reinterpret_cast<uint64_t>(app.data()), 0),
             130);
    app[0] = 12;  // no preference for Lin in this store: the default 100 applies
    CHECK_EQ(nxrt::games::xcxns2::character_customization_preference(
                 reinterpret_cast<uint64_t>(app.data()), 0),
             100);
    nxrt::games::xcxns2::character_customization_set_identity(nullptr, nullptr);
    stop_surface();
}

NXTEST(the_provider_resource_resolves_a_party_character) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    start_surface(install);
    const auto& table = nxrt::games::xcxns2::character_customization();
    CHECK(table.set(11, 74));
    CHECK(table.set(12, 124));
    CHECK(table.set(20, 111));
    CHECK(table.set(21, 133));

    std::vector<uint32_t> app(0x300 / 4, 0);
    app[700 / 4] = 1u << 4;  // not the Avatar
    app[736 / 4] = 1;        // female model
    std::vector<uint8_t> provider(0x300, 0);

    const auto with_resource = [&](uint16_t resource) {
        std::memcpy(provider.data() + 652, &resource, sizeof resource);
        nxrt::games::xcxns2::character_customization_note_apply(
            reinterpret_cast<uint64_t>(provider.data()), reinterpret_cast<uint64_t>(app.data()));
        return nxrt::games::xcxns2::character_customization_preference(
            reinterpret_cast<uint64_t>(app.data()), 0);
    };

    CHECK_EQ(with_resource(11), 74);
    CHECK_EQ(with_resource(12), 124);
    CHECK_EQ(with_resource(718), 111);  // pc_id 20, resource 718
    CHECK_EQ(with_resource(719), 133);  // pc_id 21, resource 719
    CHECK_EQ(with_resource(999), 100);  // unknown resource stays unresolved
    CHECK_EQ(with_resource(113), 100);  // the live log's first unresolved value is an NPC resource
    CHECK_EQ(with_resource(715), 100);  // Al is male: the gender guard rejects the match
    CHECK_EQ(with_resource(720), 100);  // Ga Derg is male
    stop_surface();
}

NXTEST(the_baseline_table_matches_the_reference_data_and_records_provenance) {
    const uint8_t reference[23][3] = {
        {0, 0, 0},       {100, 100, 100}, {100, 100, 100}, {100, 100, 100},
        {100, 100, 100}, {100, 100, 100}, {100, 100, 100}, {100, 100, 100},
        {100, 100, 100}, {100, 100, 100}, {100, 100, 100}, {100, 100, 100},
        {76, 78, 70},    {85, 85, 85},    {93, 93, 93},    {100, 100, 100},
        {100, 100, 100}, {100, 100, 100}, {100, 100, 100}, {100, 100, 100},
        {103, 103, 103}, {92, 92, 92},    {100, 100, 100},
    };
    for (uint32_t pc_id = 1; pc_id <= 22; ++pc_id) {
        float got[3] = {};
        CHECK(nxrt::games::xcxns2::character_baseline_for_pc_id(pc_id, got));
        for (int axis = 0; axis < 3; ++axis) {
            CHECK_EQ(got[axis], static_cast<float>(reference[pc_id][axis]) / 100.0f);
        }
    }
    float missing[3] = {};
    CHECK(!nxrt::games::xcxns2::character_baseline_for_pc_id(0, missing));
    CHECK(!nxrt::games::xcxns2::character_baseline_for_pc_id(23, missing));

    // Provenance is recorded, but it is not a table compatibility gate: the table is keyed by
    // canonical pc_id alone and is reused by a future supported executable by default.
    CHECK(std::string(nxrt::games::xcxns2::kCharacterBaselineSourceVersion) == "2.0.0");
    CHECK_EQ(nxrt::games::xcxns2::kCharacterBaselineSourceBuildId.size(), 20u);
}

NXTEST(the_avatar_uses_creation_values_as_baseline) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    start_surface(install);
    const auto& table = nxrt::games::xcxns2::character_customization();
    CHECK(table.set(0, 100));

    std::vector<uint32_t> app(0x300 / 4, 0);
    app[700 / 4] = 0;  // Avatar
    app[736 / 4] = 1;  // female
    const float creation[3] = {0.80f, 0.81f, 0.82f};
    float effective[3] = {};
    bool has_original = true;
    CHECK_EQ(nxrt::games::xcxns2::character_customization_effective(
                 reinterpret_cast<uint64_t>(app.data()),
                 reinterpret_cast<uint64_t>(creation), effective, &has_original),
             100);
    CHECK(!has_original);
    CHECK_EQ(effective[0], 0.80f);
    CHECK_EQ(effective[1], 0.81f);
    CHECK_EQ(effective[2], 0.82f);
    stop_surface();
}

NXTEST(the_provider_uses_def_pclist_originals_including_at_100) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    start_surface(install);
    const auto& table = nxrt::games::xcxns2::character_customization();
    CHECK(table.set(13, 100));  // Celica: DEF_PcList BustScale 85

    std::vector<uint32_t> app(0x300 / 4, 0);
    app[700 / 4] = 1u << 4;  // party
    app[736 / 4] = 1;        // female
    std::vector<uint8_t> provider(0x300, 0);
    const uint16_t resource = 13;
    std::memcpy(provider.data() + 652, &resource, sizeof resource);
    nxrt::games::xcxns2::character_customization_note_apply(
        reinterpret_cast<uint64_t>(provider.data()), reinterpret_cast<uint64_t>(app.data()));

    const float save_modified[3] = {4.0f, 4.0f, 4.0f};
    float effective[3] = {};
    bool has_original = false;
    CHECK_EQ(nxrt::games::xcxns2::character_customization_effective(
                 reinterpret_cast<uint64_t>(app.data()),
                 reinterpret_cast<uint64_t>(save_modified), effective, &has_original),
             100);
    CHECK(has_original);
    CHECK_EQ(effective[0], 0.85f);
    CHECK_EQ(effective[1], 0.85f);
    CHECK_EQ(effective[2], 0.85f);

    // The same source applies twice to the same game-defined original.
    float again[3] = {};
    CHECK_EQ(nxrt::games::xcxns2::character_customization_effective(
                 reinterpret_cast<uint64_t>(app.data()),
                 reinterpret_cast<uint64_t>(save_modified), again, &has_original),
             100);
    CHECK_EQ(again[0], effective[0]);
    CHECK_EQ(again[1], effective[1]);
    CHECK_EQ(again[2], effective[2]);

    CHECK(table.set(13, 120));
    CHECK_EQ(nxrt::games::xcxns2::character_customization_effective(
                 reinterpret_cast<uint64_t>(app.data()),
                 reinterpret_cast<uint64_t>(save_modified), effective, &has_original),
             120);
    CHECK(has_original);
    CHECK(std::fabs(effective[0] - 1.02f) < 1.0e-5f);  // 0.85 * 1.20
    CHECK(std::fabs(effective[1] - 1.02f) < 1.0e-5f);
    CHECK(std::fabs(effective[2] - 1.02f) < 1.0e-5f);

    CHECK(table.reset(13));
    CHECK_EQ(nxrt::games::xcxns2::character_customization_effective(
                 reinterpret_cast<uint64_t>(app.data()),
                 reinterpret_cast<uint64_t>(save_modified), effective, &has_original),
             100);
    CHECK(has_original);
    CHECK_EQ(effective[0], 0.85f);
    CHECK_EQ(effective[1], 0.85f);
    CHECK_EQ(effective[2], 0.85f);
    stop_surface();
}

NXTEST(the_model_update_probe_reads_the_provider_and_app) {
    std::vector<uint8_t> provider(0x300, 0);
    std::vector<uint8_t> app(0x300, 0);
    std::vector<uint8_t> model(0x1b30, 0);
    const uint64_t provider_addr = reinterpret_cast<uint64_t>(provider.data());
    const uint64_t app_addr = reinterpret_cast<uint64_t>(app.data());
    std::memcpy(model.data() + 16, &provider_addr, sizeof provider_addr);
    std::memcpy(model.data() + 6936, &app_addr, sizeof app_addr);
    const uint16_t resource = 113;
    std::memcpy(provider.data() + 652, &resource, sizeof resource);
    const uint32_t flags = 1u << 4;
    const uint32_t gender = 1;
    const float bust[3] = {0.70f, 0.71f, 0.72f};
    std::memcpy(app.data() + 700, &flags, sizeof flags);
    std::memcpy(app.data() + 736, &gender, sizeof gender);
    std::memcpy(app.data() + 720, bust, sizeof bust);

    nxrt::games::xcxns2::CharacterModelSample sample;
    CHECK(nxrt::games::xcxns2::character_model_sample(
        reinterpret_cast<uint64_t>(model.data()), &sample));
    CHECK_EQ(sample.provider, provider_addr);
    CHECK_EQ(sample.app, app_addr);
    CHECK_EQ(sample.resource, 113);
    CHECK_EQ(sample.flags700, flags);
    CHECK_EQ(sample.gender736, 1u);
    CHECK_EQ(sample.bust[0], 0.70f);
    CHECK_EQ(sample.bust[2], 0.72f);

    nxrt::games::xcxns2::character_model_probe_reset();
    CHECK(nxrt::games::xcxns2::character_model_probe_observe(sample));
    CHECK(!nxrt::games::xcxns2::character_model_probe_observe(sample));
    CHECK_EQ(nxrt::games::xcxns2::character_model_probe_count(), 1u);
    sample.flags700 = 0;
    CHECK(nxrt::games::xcxns2::character_model_probe_observe(sample));
    CHECK_EQ(nxrt::games::xcxns2::character_model_probe_count(), 2u);

    nxrt::games::xcxns2::CharacterModelSample empty;
    CHECK(!nxrt::games::xcxns2::character_model_sample(0, &empty));
}

NXTEST(the_model_update_applies_party_baseline_and_resource_aliases) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    start_surface(install);
    const auto& table = nxrt::games::xcxns2::character_customization();
    CHECK(table.set(13, 100));  // Celica 0.85
    CHECK(table.set(20, 140));  // Neil 1.03
    CHECK(table.set(21, 120));  // Liesel 0.92

    const auto apply = [](uint16_t resource, uint32_t flags, uint32_t gender,
                          float source) -> std::array<float, 3> {
        std::vector<uint32_t> app(0x300 / 4, 0);
        app[700 / 4] = flags;
        app[736 / 4] = gender;
        uint32_t bits = 0;
        std::memcpy(&bits, &source, sizeof bits);
        app[720 / 4] = bits;
        app[724 / 4] = bits;
        app[728 / 4] = bits;
        std::vector<uint8_t> provider(0x300, 0);
        std::memcpy(provider.data() + 652, &resource, sizeof resource);
        nxrt::games::xcxns2::CharacterModelSample sample;
        sample.model = reinterpret_cast<uint64_t>(provider.data());
        sample.provider = reinterpret_cast<uint64_t>(provider.data());
        sample.app = reinterpret_cast<uint64_t>(app.data());
        sample.resource = resource;
        sample.flags700 = flags;
        sample.gender736 = gender;
        sample.bust[0] = source;
        sample.bust[1] = source;
        sample.bust[2] = source;
        sample.valid = true;
        nxrt::games::xcxns2::character_customization_apply_model(sample);
        std::array<float, 3> out{};
        std::memcpy(&out[0], app.data() + 720 / 4, sizeof out[0]);
        std::memcpy(&out[1], app.data() + 724 / 4, sizeof out[1]);
        std::memcpy(&out[2], app.data() + 728 / 4, sizeof out[2]);
        return out;
    };

    // 100 percent corrects a save-modified source to the DEF_PcList baseline.
    auto v = apply(13, 1u << 4, 1, 4.0f);
    CHECK_EQ(v[0], 0.85f);
    CHECK_EQ(v[1], 0.85f);
    CHECK_EQ(v[2], 0.85f);

    // Direct pc_id 20 and the npc_union.resource alias 718 both map to pc_id 20.
    v = apply(20, 1u << 4, 1, 4.0f);
    CHECK(std::fabs(v[0] - 1.40f) < 1.0e-6f);
    v = apply(718, 1u << 4, 1, 4.0f);
    CHECK(std::fabs(v[0] - 1.40f) < 1.0e-6f);
    v = apply(719, 1u << 4, 1, 4.0f);
    CHECK(std::fabs(v[0] - 1.104f) < 1.0e-5f);

    // Unknown, variant 40, Avatar and male models are left untouched.
    v = apply(999, 1u << 4, 1, 0.90f);
    CHECK_EQ(v[0], 0.90f);
    v = apply(40, 1u << 4, 1, 0.90f);
    CHECK_EQ(v[0], 0.90f);
    v = apply(13, 0, 1, 0.90f);
    CHECK_EQ(v[0], 0.90f);
    v = apply(13, 1u << 4, 0, 0.90f);
    CHECK_EQ(v[0], 0.90f);
    v = apply(715, 1u << 4, 1, 0.90f);  // pc_id 19 is male/ineligible.
    CHECK_EQ(v[0], 0.90f);

    // A reset re-asserts the baseline.
    CHECK(table.reset(13));
    v = apply(13, 1u << 4, 1, 4.0f);
    CHECK_EQ(v[0], 0.85f);

    std::array<nxrt::play::GameCharacterRow, 32> rows{};
    const unsigned count = table.rows(rows.data(), static_cast<unsigned>(rows.size()));
    bool celica_confirmed = false;
    for (unsigned i = 0; i < count; ++i) {
        if (rows[i].pc_id == 13) {
            celica_confirmed = rows[i].runtime_confirmed && rows[i].bust == 100;
        }
    }
    CHECK(celica_confirmed);
    stop_surface();
}

NXTEST(the_avatar_gender_controls_the_row_and_the_apply) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    start_surface(install);
    const auto& table = nxrt::games::xcxns2::character_customization();
    CHECK(table.set(0, 120));
    CHECK(read_text(install.root / "nxrt.ini").find("body_avatar_bust = 120") != std::string::npos);

    std::vector<uint32_t> app(0x300 / 4, 0);
    app[700 / 4] = 0;  // Avatar flag clear
    app[736 / 4] = 1;  // female
    CHECK_EQ(nxrt::games::xcxns2::character_customization_preference(
                 reinterpret_cast<uint64_t>(app.data()), 0),
             120);
    CHECK_EQ(nxrt::games::xcxns2::character_customization_avatar_gender(), 0);

    std::array<nxrt::play::GameCharacterRow, 32> rows{};
    const unsigned count = table.rows(rows.data(), static_cast<unsigned>(rows.size()));
    bool avatar_row = false;
    for (unsigned i = 0; i < count; ++i) {
        if (rows[i].avatar) avatar_row = true;
    }
    CHECK(avatar_row);

    app[736 / 4] = 0;  // male
    CHECK_EQ(nxrt::games::xcxns2::character_customization_preference(
                 reinterpret_cast<uint64_t>(app.data()), 0),
             100);
    CHECK_EQ(nxrt::games::xcxns2::character_customization_avatar_gender(), 1);
    const unsigned after = table.rows(rows.data(), static_cast<unsigned>(rows.size()));
    for (unsigned i = 0; i < after; ++i) CHECK(!rows[i].avatar);
    stop_surface();
}

NXTEST(a_relation_change_drops_the_avatar_row) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    start_surface(install);
    const auto& table = nxrt::games::xcxns2::character_customization();
    nxrt::games::xcxns2::character_customization_note_avatar_gender(0);
    std::array<nxrt::play::GameCharacterRow, 32> rows{};
    unsigned count = table.rows(rows.data(), static_cast<unsigned>(rows.size()));
    CHECK(count > 0 && rows[0].avatar);
    nxrt::games::xcxns2::character_customization_note_avatar_gender(1);
    count = table.rows(rows.data(), static_cast<unsigned>(rows.size()));
    for (unsigned i = 0; i < count; ++i) CHECK(!rows[i].avatar);
    stop_surface();
}

NXTEST(a_model_rebuild_reapplies_the_same_preference) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    start_surface(install);
    const auto& table = nxrt::games::xcxns2::character_customization();
    CHECK(table.set(0, 133));
    std::vector<uint32_t> first(0x300 / 4, 0);
    std::vector<uint32_t> second(0x300 / 4, 0);
    first[700 / 4] = 0;
    first[736 / 4] = 1;
    second[700 / 4] = 0;
    second[736 / 4] = 1;
    const int a = nxrt::games::xcxns2::character_customization_preference(
        reinterpret_cast<uint64_t>(first.data()), 0);
    const int b = nxrt::games::xcxns2::character_customization_preference(
        reinterpret_cast<uint64_t>(second.data()), 0);
    CHECK_EQ(a, 133);
    CHECK_EQ(b, 133);
    stop_surface();
}

NXTEST(an_unsupported_exe_hides_the_surface) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    nxrt::games::xcxns2::character_uninstall();
    nxrt::hooks_clear();
    nxrt::games::xcxns2::character_customization_shutdown();
    load_config(install);
    install.write_exefs(false);
    CHECK(!nxrt::games::xcxns2::character_install((install.root / "exefs").string().c_str()));
    nxrt::games::xcxns2::character_customization_init_at(install.root);
    CHECK(!nxrt::games::xcxns2::character_customization().available());
    std::array<nxrt::play::GameCharacterRow, 8> rows{};
    CHECK_EQ(nxrt::games::xcxns2::character_customization().rows(rows.data(), 8), 0u);
    stop_surface();
}

NXTEST(a_preference_change_leaves_prepared_identity_untouched) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    install.write_text("build/install-manifest.json", "{\"lift\":\"sentinel\"}\n");
    install.write_text("build/lift/main/c_000d.cpp", "// sentinel\n");
    const auto before = list_files(install.root);
    start_surface(install);
    const auto& table = nxrt::games::xcxns2::character_customization();
    CHECK(table.set(11, 125));
    CHECK(table.reset(11));
    CHECK(table.reset_all());
    const auto after = list_files(install.root);
    CHECK(before == after);
    stop_surface();
}

NXTEST(the_xcx_surface_is_the_only_registered_character_table) {
    nxrt::games::xcxns2::character_customization_shutdown();
    const nxrt::play::GameDefaults& defaults = nxrt::games::xcxns2::play_defaults();
    CHECK(defaults.character_customization != nullptr);
    CHECK(defaults.character_customization == &nxrt::games::xcxns2::character_customization());
    nxrt::play::GameDefaults other;
    CHECK(other.character_customization == nullptr);
    stop_surface();
}

NXTEST(missing_configuration_keeps_the_original) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, false);
    fs::remove(install.root / "nxrt.ini");
    nxrt::config_clear();
    nxrt::games::xcxns2::character_customization_shutdown();
    nxrt::games::xcxns2::character_customization_init_at(install.root);
    CHECK_EQ(nxrt::games::xcxns2::character_customization_preference(0, 0), 100);
    stop_surface();
}

NXTEST(an_invalid_common_table_hides_the_rows) {
    const TempInstall install;
    const CommonFixture fixture = make_fixture();
    install_fixture(install, fixture, true);
    install.write("mods/UNBURGER/romfs/ub/common.bdat", std::vector<uint8_t>{'B', 'D', 'A', 'T', 0, 0, 0, 0});
    start_surface(install);
    std::array<nxrt::play::GameCharacterRow, 8> rows{};
    CHECK_EQ(nxrt::games::xcxns2::character_customization().rows(rows.data(), 8), 0u);
    stop_surface();
}
