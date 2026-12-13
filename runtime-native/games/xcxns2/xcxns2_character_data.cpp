// SPDX-License-Identifier: GPL-3.0-or-later
// Read-only XBX character tables and text. See xcxns2_character_data.h for the contract.
#include "xcxns2_character_data.h"

#include <algorithm>
#include <cstring>
#include <fstream>
#include <limits>
#include <optional>
#include <utility>

#if defined(NXRT_XCX_HAVE_ZSTD)
#include <zstd.h>
#endif

#include "nxrt/config.h"
#include "nxrt/log.h"

namespace nxrt::games::xcxns2 {
namespace {

constexpr const char* kTag = "xcx-char-data";
constexpr uint32_t kBdatFileMagic = 0x01001004u;
constexpr uint32_t kBdatTableMagic = 0x3004u;
constexpr std::size_t kBdatFileHeader = 16;
constexpr std::size_t kBdatTableHeader = 48;
constexpr std::size_t kXbc1Header = 0x30;
constexpr uint64_t kMaxDecoded = 1ull << 30;
constexpr uint64_t kMaxStored = 1ull << 30;
constexpr uint16_t kFemaleSex = 2;

uint8_t read_u8(const uint8_t* data, std::size_t size, std::size_t at) {
    return at < size ? data[at] : 0;
}

bool read_u16(const uint8_t* data, std::size_t size, std::size_t at, uint16_t* out) {
    if (at + 2 > size) return false;
    *out = static_cast<uint16_t>(data[at] | (static_cast<uint16_t>(data[at + 1]) << 8));
    return true;
}

bool read_u32(const uint8_t* data, std::size_t size, std::size_t at, uint32_t* out) {
    if (at + 4 > size) return false;
    *out = static_cast<uint32_t>(data[at]) | (static_cast<uint32_t>(data[at + 1]) << 8) |
           (static_cast<uint32_t>(data[at + 2]) << 16) | (static_cast<uint32_t>(data[at + 3]) << 24);
    return true;
}

bool read_u64(const uint8_t* data, std::size_t size, std::size_t at, uint64_t* out) {
    uint32_t low = 0, high = 0;
    if (!read_u32(data, size, at, &low) || !read_u32(data, size, at + 4, &high)) return false;
    *out = static_cast<uint64_t>(low) | (static_cast<uint64_t>(high) << 32);
    return true;
}

bool read_file(const std::filesystem::path& path, std::vector<uint8_t>* out, DataError* error) {
    std::ifstream file(path, std::ios::binary);
    if (!file) {
        if (error) {
            error->kind = DataErrorKind::Missing;
            error->message = "cannot open " + path.string();
        }
        return false;
    }
    std::error_code ec;
    const std::uintmax_t size = std::filesystem::file_size(path, ec);
    if (ec || size > kMaxDecoded) {
        if (error) {
            error->kind = DataErrorKind::Unreadable;
            error->message = "cannot size " + path.string();
        }
        return false;
    }
    out->assign(static_cast<std::size_t>(size), 0);
    if (size > 0 && !file.read(reinterpret_cast<char*>(out->data()), static_cast<std::streamsize>(size))) {
        if (error) {
            error->kind = DataErrorKind::Unreadable;
            error->message = "cannot read " + path.string();
        }
        return false;
    }
    return true;
}

bool file_exists(const std::filesystem::path& path) {
    std::error_code ec;
    return std::filesystem::is_regular_file(path, ec);
}

struct ArchiveEntry {
    uint64_t offset = 0;
    uint64_t stored_size = 0;
    uint64_t unpacked_size = 0;
};

bool find_archive_entry(const std::vector<uint8_t>& arh, const std::string& path, ArchiveEntry* out) {
    if (arh.size() < kBdatFileHeader || std::memcmp(arh.data(), "arh2", 4) != 0) return false;
    uint32_t count = 0, alignment32 = 0;
    if (!read_u32(arh.data(), arh.size(), 4, &count) ||
        !read_u32(arh.data(), arh.size(), 8, &alignment32)) {
        return false;
    }
    const uint64_t alignment = alignment32;
    if (alignment == 0 || (alignment & (alignment - 1)) != 0) return false;
    if (kBdatFileHeader + static_cast<uint64_t>(count) * 16 > arh.size()) return false;
    const std::string wanted_path = "/" + path;
    const uint64_t wanted = xxh64(wanted_path.data(), wanted_path.size());
    uint64_t offset = 0;
    for (uint32_t index = 0; index < count; ++index) {
        const std::size_t at = kBdatFileHeader + static_cast<std::size_t>(index) * 16;
        uint64_t hash = 0;
        uint32_t stored = 0, unpacked = 0;
        if (!read_u64(arh.data(), arh.size(), at, &hash) ||
            !read_u32(arh.data(), arh.size(), at + 8, &stored) ||
            !read_u32(arh.data(), arh.size(), at + 12, &unpacked)) {
            return false;
        }
        if (hash == wanted) {
            out->offset = offset;
            out->stored_size = stored;
            out->unpacked_size = unpacked;
            return true;
        }
        const uint64_t advanced = offset + stored;
        if (advanced < offset) return false;
        offset = (advanced + alignment - 1) / alignment * alignment;
    }
    return false;
}

bool decode_member(const std::vector<uint8_t>& stored, uint64_t unpacked_size,
                   std::vector<uint8_t>* out, DataError* error) {
    if (stored.size() < 4 || std::memcmp(stored.data(), "xbc1", 4) != 0) {
        if (unpacked_size != 0 && stored.size() != unpacked_size) {
            if (error) {
                error->kind = DataErrorKind::BadData;
                error->message = "stored member size differs from the archive index";
            }
            return false;
        }
        *out = stored;
        return true;
    }
    if (stored.size() < kXbc1Header) {
        if (error) {
            error->kind = DataErrorKind::BadData;
            error->message = "short xbc1 header";
        }
        return false;
    }
    uint32_t kind = 0, decoded_size = 0, packed_size = 0;
    if (!read_u32(stored.data(), stored.size(), 4, &kind) ||
        !read_u32(stored.data(), stored.size(), 8, &decoded_size) ||
        !read_u32(stored.data(), stored.size(), 12, &packed_size) || decoded_size == 0 ||
        decoded_size > kMaxDecoded) {
        if (error) {
            error->kind = DataErrorKind::BadData;
            error->message = "damaged xbc1 header";
        }
        return false;
    }
    const uint64_t end = static_cast<uint64_t>(kXbc1Header) + packed_size;
    if (end > stored.size()) {
        if (error) {
            error->kind = DataErrorKind::BadData;
            error->message = "xbc1 payload is truncated";
        }
        return false;
    }
    const uint8_t* payload = stored.data() + kXbc1Header;
    if (kind == 0) {
        out->assign(payload, payload + packed_size);
    } else if (kind == 3) {
#if defined(NXRT_XCX_HAVE_ZSTD)
        std::vector<uint8_t> decoded(decoded_size);
        const std::size_t produced = ZSTD_decompress(decoded.data(), decoded.size(), payload, packed_size);
        if (ZSTD_isError(produced) || produced != decoded_size) {
            if (error) {
                error->kind = DataErrorKind::BadData;
                error->message = std::string("xbc1 zstd: ") + ZSTD_getErrorName(produced);
            }
            return false;
        }
        *out = std::move(decoded);
#else
        if (error) {
            error->kind = DataErrorKind::Unreadable;
            error->message = "xbc1 zstd member needs the graphics build's zstd decoder";
        }
        return false;
#endif
    } else {
        if (error) {
            error->kind = DataErrorKind::BadData;
            error->message = "unsupported xbc1 type " + std::to_string(kind);
        }
        return false;
    }
    if (out->size() != decoded_size) {
        if (error) {
            error->kind = DataErrorKind::BadData;
            error->message = "xbc1 output size differs from its header";
        }
        return false;
    }
    return true;
}

bool read_archive_member(const std::filesystem::path& romfs, const std::string& path,
                         std::vector<uint8_t>* out, DataError* error) {
    std::vector<uint8_t> index;
    DataError local;
    if (!read_file(romfs / "sts.arh", &index, &local)) {
        // A layout without the archive is not an error here; the caller falls through to the
        // missing-file message.
        error->kind = DataErrorKind::Missing;
        error->message = local.message;
        return false;
    }
    ArchiveEntry entry;
    if (!find_archive_entry(index, path, &entry)) {
        error->kind = DataErrorKind::Missing;
        error->message = path + " is not in sts.arh";
        return false;
    }
    if (entry.stored_size > kMaxStored) {
        error->kind = DataErrorKind::BadData;
        error->message = "archive member is too large";
        return false;
    }
    std::ifstream file(romfs / "sts.ard", std::ios::binary);
    if (!file) {
        error->kind = DataErrorKind::Unreadable;
        error->message = "cannot open sts.ard";
        return false;
    }
    file.seekg(static_cast<std::streamoff>(entry.offset), std::ios::beg);
    std::vector<uint8_t> stored(static_cast<std::size_t>(entry.stored_size));
    if (entry.stored_size > 0 &&
        !file.read(reinterpret_cast<char*>(stored.data()), static_cast<std::streamsize>(stored.size()))) {
        error->kind = DataErrorKind::Unreadable;
        error->message = "cannot read sts.ard";
        return false;
    }
    return decode_member(stored, entry.unpacked_size, out, error);
}

struct ResolvedFile {
    std::vector<uint8_t> bytes;
};

bool resolve_effective_file(const EffectiveCharacterPaths& paths, const std::filesystem::path& loose,
                            const std::vector<std::string>& members, ResolvedFile* out,
                            DataError* error) {
    if (!loose.empty() && file_exists(loose)) {
        return read_file(loose, &out->bytes, error);
    }
    DataError last;
    for (const std::string& member : members) {
        if (read_archive_member(paths.romfs, member, &out->bytes, &last)) return true;
        if (last.kind == DataErrorKind::Unreadable || last.kind == DataErrorKind::BadData) {
            if (error) *error = last;
            return false;
        }
    }
    if (error) {
        error->kind = DataErrorKind::Missing;
        error->message = "no effective file for " + loose.string();
    }
    return false;
}

std::string lower_trim(const std::string& text) {
    std::size_t begin = 0, end = text.size();
    while (begin < end && (text[begin] == ' ' || text[begin] == '\t' || text[begin] == '\r' ||
                           text[begin] == '\n')) {
        ++begin;
    }
    while (end > begin && (text[end - 1] == ' ' || text[end - 1] == '\t' || text[end - 1] == '\r' ||
                           text[end - 1] == '\n')) {
        --end;
    }
    std::string out = text.substr(begin, end - begin);
    for (char& ch : out) {
        if (ch >= 'A' && ch <= 'Z') ch = static_cast<char>(ch - 'A' + 'a');
    }
    return out;
}

std::vector<std::string> split_csv(const std::string& text) {
    std::vector<std::string> out;
    std::size_t begin = 0;
    while (begin <= text.size()) {
        const std::size_t comma = text.find(',', begin);
        const std::size_t end = comma == std::string::npos ? text.size() : comma;
        std::string item = lower_trim(text.substr(begin, end - begin));
        if (!item.empty()) out.push_back(std::move(item));
        if (comma == std::string::npos) break;
        begin = comma + 1;
    }
    return out;
}

bool list_contains(const std::vector<std::string>& list, const std::string& value) {
    return std::find(list.begin(), list.end(), value) != list.end();
}

std::string language_folder(const std::string& slot) {
    const std::string value = lower_trim(slot);
    if (value == "japanese" || value == "ja" || value == "jp") return "jp";
    if (value == "americanenglish" || value == "britishenglish" || value == "english" ||
        value == "en" || value == "en-us" || value == "en-gb") {
        return "us";
    }
    if (value == "french" || value == "canadianfrench" || value == "fr" || value == "fr-ca") return "fr";
    if (value == "german" || value == "de" || value == "ge") return "ge";
    if (value == "italian" || value == "it") return "it";
    if (value == "spanish" || value == "latinamericanspanish" || value == "es" || value == "es-419") {
        return "sp";
    }
    if (value == "korean" || value == "ko" || value == "kr") return "kr";
    if (value == "simplifiedchinese" || value == "chinese" || value == "zh-hans" ||
        value == "zh-cn" || value == "cn") {
        return "cn";
    }
    if (value == "traditionalchinese" || value == "taiwanese" || value == "zh-hant" ||
        value == "zh-tw" || value == "tw") {
        return "tw";
    }
    return {};
}

struct Column {
    uint32_t name_hash = 0;
    uint8_t size = 0;
    bool string = false;
    uint32_t offset = 0;
};

bool column_shape(uint8_t code, uint8_t* size, bool* string) {
    switch (code) {
        case 1:
        case 4:
        case 10:
        case 12:
            *size = 1;
            *string = false;
            return true;
        case 2:
        case 5:
        case 13:
            *size = 2;
            *string = false;
            return true;
        case 3:
        case 6:
        case 8:
        case 9:
            *size = 4;
            *string = false;
            return true;
        case 7:
        case 11:
            *size = 4;
            *string = true;
            return true;
        default:
            return false;
    }
}

class BdatTable {
public:
    bool parse(const uint8_t* data, std::size_t size) {
        data_ = data;
        size_ = size;
        if (size < kBdatTableHeader || std::memcmp(data, "BDAT", 4) != 0) return false;
        uint32_t magic = 0, reserved = 0, columns = 0, rows = 0, base = 0;
        uint32_t column_offset = 0, row_offset = 0, row_length = 0, string_offset = 0, string_length = 0;
        if (!read_u32(data, size, 4, &magic) || magic != kBdatTableMagic ||
            !read_u32(data, size, 20, &reserved) || reserved != 0 ||
            !read_u32(data, size, 8, &columns) || !read_u32(data, size, 12, &rows) ||
            !read_u32(data, size, 16, &base) || !read_u32(data, size, 24, &column_offset) ||
            !read_u32(data, size, 32, &row_offset) || !read_u32(data, size, 36, &row_length) ||
            !read_u32(data, size, 40, &string_offset) || !read_u32(data, size, 44, &string_length)) {
            return false;
        }
        if (columns == 0 || columns > 4096) return false;
        if (static_cast<uint64_t>(column_offset) + static_cast<uint64_t>(columns) * 3 > size) return false;
        if (static_cast<uint64_t>(row_offset) + static_cast<uint64_t>(row_length) * rows > size) return false;
        if (static_cast<uint64_t>(string_offset) + string_length > size || string_length < 9 ||
            data[string_offset] != 0) {
            return false;
        }
        columns_.clear();
        columns_.reserve(columns);
        uint32_t offset = 0;
        for (uint32_t index = 0; index < columns; ++index) {
            const std::size_t at = column_offset + static_cast<std::size_t>(index) * 3;
            uint8_t width = 0;
            bool string = false;
            if (!column_shape(data[at], &width, &string)) return false;
            uint16_t name_offset = 0;
            if (!read_u16(data, size, at + 1, &name_offset) ||
                static_cast<uint64_t>(name_offset) + 4 > string_length) {
                return false;
            }
            uint32_t name_hash = 0;
            if (!read_u32(data, size, string_offset + name_offset, &name_hash)) return false;
            columns_.push_back(Column{name_hash, width, string, offset});
            offset += width;
        }
        if (offset != row_length) return false;
        row_count_ = rows;
        base_id_ = base;
        row_offset_ = row_offset;
        row_length_ = row_length;
        string_offset_ = string_offset;
        string_length_ = string_length;
        // Every string cell must point at a NUL-terminated string inside the pool.
        for (uint32_t row = 0; row < row_count_; ++row) {
            for (const Column& column : columns_) {
                if (!column.string) continue;
                uint32_t value = 0;
                if (!cell_u32(row, column, &value) || value >= string_length_) return false;
                bool terminated = false;
                for (uint32_t at = value; at < string_length_; ++at) {
                    if (data[string_offset_ + at] == 0) {
                        terminated = true;
                        break;
                    }
                }
                if (!terminated) return false;
            }
        }
        return true;
    }

    uint32_t row_count() const { return row_count_; }
    uint32_t row_id(uint32_t row) const { return base_id_ + row; }

    bool has_column(const char* name) const { return find_column(name) != nullptr; }

    bool u8(uint32_t row, const char* name, uint8_t* out) const {
        const Column* column = find_column(name);
        if (!column || column->size != 1) return false;
        const uint8_t* bytes = cell(row, *column);
        if (!bytes) return false;
        *out = bytes[0];
        return true;
    }

    bool u16(uint32_t row, const char* name, uint16_t* out) const {
        const Column* column = find_column(name);
        if (!column || column->size != 2) return false;
        const uint8_t* bytes = cell(row, *column);
        if (!bytes) return false;
        *out = static_cast<uint16_t>(bytes[0] | (static_cast<uint16_t>(bytes[1]) << 8));
        return true;
    }

    bool string(uint32_t row, const char* name, std::string* out) const {
        const Column* column = find_column(name);
        if (!column || !column->string) return false;
        uint32_t value = 0;
        if (!cell_u32(row, *column, &value) || value >= string_length_) return false;
        const std::size_t start = string_offset_ + value;
        std::size_t end = start;
        while (end < string_offset_ + string_length_ && data_[end] != 0) ++end;
        if (end >= string_offset_ + string_length_) return false;
        out->assign(reinterpret_cast<const char*>(data_ + start), end - start);
        return true;
    }

private:
    const Column* find_column(const char* name) const {
        const std::size_t length = std::strlen(name);
        const uint32_t hash = murmur3(name, length);
        for (const Column& column : columns_) {
            if (column.name_hash == hash) return &column;
        }
        return nullptr;
    }

    const uint8_t* cell(uint32_t row, const Column& column) const {
        if (row >= row_count_) return nullptr;
        const uint64_t start = static_cast<uint64_t>(row) * row_length_ + column.offset;
        const uint64_t end = start + column.size;
        if (end > size_ || row_offset_ + end > size_) return nullptr;
        return data_ + row_offset_ + start;
    }

    bool cell_u32(uint32_t row, const Column& column, uint32_t* out) const {
        const uint8_t* bytes = cell(row, column);
        if (!bytes || column.size != 4) return false;
        *out = static_cast<uint32_t>(bytes[0]) | (static_cast<uint32_t>(bytes[1]) << 8) |
               (static_cast<uint32_t>(bytes[2]) << 16) | (static_cast<uint32_t>(bytes[3]) << 24);
        return true;
    }

    const uint8_t* data_ = nullptr;
    std::size_t size_ = 0;
    std::vector<Column> columns_;
    uint32_t row_count_ = 0;
    uint32_t base_id_ = 0;
    uint32_t row_offset_ = 0;
    uint32_t row_length_ = 0;
    uint32_t string_offset_ = 0;
    uint32_t string_length_ = 0;
};

class BdatFile {
public:
    bool parse(std::vector<uint8_t> bytes) {
        bytes_ = std::move(bytes);
        if (bytes_.size() < kBdatFileHeader || std::memcmp(bytes_.data(), "BDAT", 4) != 0) return false;
        uint32_t magic = 0, count = 0, size = 0;
        if (!read_u32(bytes_.data(), bytes_.size(), 4, &magic) || magic != kBdatFileMagic ||
            !read_u32(bytes_.data(), bytes_.size(), 8, &count) ||
            !read_u32(bytes_.data(), bytes_.size(), 12, &size) ||
            size != bytes_.size() || count == 0 ||
            kBdatFileHeader + static_cast<uint64_t>(count) * 4 > bytes_.size()) {
            return false;
        }
        tables_.clear();
        tables_.reserve(count);
        for (uint32_t index = 0; index < count; ++index) {
            uint32_t start = 0;
            uint32_t end = static_cast<uint32_t>(bytes_.size());
            if (!read_u32(bytes_.data(), bytes_.size(), kBdatFileHeader + static_cast<std::size_t>(index) * 4,
                          &start)) {
                return false;
            }
            if (index + 1 < count &&
                !read_u32(bytes_.data(), bytes_.size(),
                          kBdatFileHeader + static_cast<std::size_t>(index + 1) * 4, &end)) {
                return false;
            }
            if (start < kBdatFileHeader + count * 4 || start >= end || end > bytes_.size()) return false;
            if (end - start < kBdatTableHeader || std::memcmp(bytes_.data() + start, "BDAT", 4) != 0) {
                return false;
            }
            uint32_t table_magic = 0, string_offset = 0, string_length = 0;
            if (!read_u32(bytes_.data(), bytes_.size(), start + 4, &table_magic) ||
                table_magic != kBdatTableMagic ||
                !read_u32(bytes_.data(), bytes_.size(), start + 40, &string_offset) ||
                !read_u32(bytes_.data(), bytes_.size(), start + 44, &string_length) ||
                string_length < 9 || static_cast<uint64_t>(string_offset) + string_length > end - start) {
                return false;
            }
            uint32_t name = 0;
            if (!read_u32(bytes_.data(), bytes_.size(), start + string_offset + 1, &name)) return false;
            tables_.push_back(TableRange{name, start, end});
        }
        return true;
    }

    bool table(const char* name, BdatTable* out) const {
        const uint32_t hash = murmur3(name, std::strlen(name));
        for (const TableRange& range : tables_) {
            if (range.name == hash) {
                return out->parse(bytes_.data() + range.start, range.end - range.start);
            }
        }
        return false;
    }

private:
    struct TableRange {
        uint32_t name = 0;
        uint32_t start = 0;
        uint32_t end = 0;
    };

    std::vector<uint8_t> bytes_;
    std::vector<TableRange> tables_;
};

struct PcRow {
    uint32_t row_id = 0;
    uint32_t name_ref = 0;
    uint16_t face_id = 0;
    uint16_t sex = 0;
    uint8_t scale = 0;
    std::array<uint8_t, 3> bust{};
    uint16_t ui = 0;
};

struct NpcRow {
    uint32_t id = 0;
    uint8_t sex = 0;
    uint16_t age = 0;
    uint16_t resource = 0;
    uint16_t ui = 0;
    std::string path_chr;
    std::string path_mot;
};

bool decode_pc_rows(const BdatTable& table, std::vector<PcRow>* out) {
    static const char* const kColumns[] = {"Name", "FaceID", "Sex", "Scale", "BustScaleX",
                                          "BustScaleY", "BustScaleZ", "UI"};
    for (const char* column : kColumns) {
        if (!table.has_column(column)) return false;
    }
    out->clear();
    out->reserve(table.row_count());
    for (uint32_t row = 0; row < table.row_count(); ++row) {
        PcRow value;
        value.row_id = table.row_id(row);
        uint16_t name = 0;
        if (!table.u16(row, "Name", &name) || !table.u16(row, "FaceID", &value.face_id) ||
            !table.u16(row, "Sex", &value.sex) || !table.u8(row, "Scale", &value.scale) ||
            !table.u8(row, "BustScaleX", &value.bust[0]) ||
            !table.u8(row, "BustScaleY", &value.bust[1]) ||
            !table.u8(row, "BustScaleZ", &value.bust[2]) || !table.u16(row, "UI", &value.ui)) {
            return false;
        }
        value.name_ref = name;
        out->push_back(std::move(value));
    }
    return true;
}

bool decode_npc_rows(const BdatTable& table, std::vector<NpcRow>* out) {
    static const char* const kColumns[] = {"sex", "age", "resource", "PathChr", "PathMot", "UI"};
    for (const char* column : kColumns) {
        if (!table.has_column(column)) return false;
    }
    out->clear();
    out->reserve(table.row_count());
    for (uint32_t row = 0; row < table.row_count(); ++row) {
        NpcRow value;
        value.id = table.row_id(row);
        if (!table.u8(row, "sex", &value.sex) || !table.u16(row, "age", &value.age) ||
            !table.u16(row, "resource", &value.resource) || !table.u16(row, "UI", &value.ui) ||
            !table.string(row, "PathChr", &value.path_chr) ||
            !table.string(row, "PathMot", &value.path_mot)) {
            return false;
        }
        out->push_back(std::move(value));
    }
    return true;
}

bool decode_avatar_faces(const BdatTable& table, std::vector<AvatarFaceDefinition>* out) {
    static const char* const kColumns[] = {
        "ResourceID",    "SexType",       "AgeType",       "ScaleMin",      "ScaleMax",
        "BustScaleXMin", "BustScaleYMin", "BustScaleZMin", "BustScaleXMax", "BustScaleYMax",
        "BustScaleZMax"};
    for (const char* column : kColumns) {
        if (!table.has_column(column)) return false;
    }
    out->clear();
    out->reserve(table.row_count());
    for (uint32_t row = 0; row < table.row_count(); ++row) {
        AvatarFaceDefinition value;
        value.face_index = table.row_id(row);
        uint8_t scale_min = 0;
        std::array<uint8_t, 3> bust_min{};
        if (!table.u16(row, "ResourceID", &value.resource_id) ||
            !table.u8(row, "SexType", &value.sex_type) || !table.u8(row, "AgeType", &value.age_type) ||
            !table.u8(row, "ScaleMin", &scale_min) || !table.u8(row, "ScaleMax", &value.scale_max) ||
            !table.u8(row, "BustScaleXMin", &bust_min[0]) ||
            !table.u8(row, "BustScaleYMin", &bust_min[1]) ||
            !table.u8(row, "BustScaleZMin", &bust_min[2]) ||
            !table.u8(row, "BustScaleXMax", &value.bust_max[0]) ||
            !table.u8(row, "BustScaleYMax", &value.bust_max[1]) ||
            !table.u8(row, "BustScaleZMax", &value.bust_max[2])) {
            return false;
        }
        value.native_bust_range =
            value.scale_max > 0 && value.bust_max[0] > 0 && value.bust_max[1] > 0 && value.bust_max[2] > 0;
        out->push_back(value);
    }
    return true;
}

bool blank(const std::string& text) {
    for (char ch : text) {
        if (ch != ' ' && ch != '\t' && ch != '\r' && ch != '\n') return false;
    }
    return true;
}

bool evaluate(const PcRow& pc, const NpcRow* npc) {
    if (pc.ui == 0 || !npc) return false;
    if (pc.sex != npc->sex || npc->sex != kFemaleSex) return false;
    if (pc.scale == 0 || pc.bust[0] == 0 || pc.bust[1] == 0 || pc.bust[2] == 0) return false;
    return !blank(npc->path_chr) && !blank(npc->path_mot);
}

}  // namespace

// Murmur3 (x86 32-bit variant) with seed 0. BDAT stores table and column names as this hash.
uint32_t murmur3(const void* data, std::size_t size) {
    const uint8_t* bytes = static_cast<const uint8_t*>(data);
    uint32_t hash = 0;
    std::size_t index = 0;
    auto rotl = [](uint32_t value, int shift) {
        return static_cast<uint32_t>((value << shift) | (value >> (32 - shift)));
    };
    while (index + 4 <= size) {
        uint32_t value = read_u8(bytes, size, index) | (static_cast<uint32_t>(read_u8(bytes, size, index + 1)) << 8) |
                         (static_cast<uint32_t>(read_u8(bytes, size, index + 2)) << 16) |
                         (static_cast<uint32_t>(read_u8(bytes, size, index + 3)) << 24);
        value *= 0xcc9e2d51u;
        value = rotl(value, 15);
        value *= 0x1b873593u;
        hash ^= value;
        hash = rotl(hash, 13);
        hash = hash * 5u + 0xe6546b64u;
        index += 4;
    }
    uint32_t tail = 0;
    if (index + 2 < size) tail ^= static_cast<uint32_t>(read_u8(bytes, size, index + 2)) << 16;
    if (index + 1 < size) tail ^= static_cast<uint32_t>(read_u8(bytes, size, index + 1)) << 8;
    if (index < size) {
        tail ^= read_u8(bytes, size, index);
        tail *= 0xcc9e2d51u;
        tail = rotl(tail, 15);
        tail *= 0x1b873593u;
        hash ^= tail;
    }
    hash ^= static_cast<uint32_t>(size);
    hash ^= hash >> 16;
    hash *= 0x85ebca6bu;
    hash ^= hash >> 13;
    hash *= 0xc2b2ae35u;
    hash ^= hash >> 16;
    return hash;
}

// xxHash64 with seed 0, the archive's path hash.
uint64_t xxh64(const void* data, std::size_t size) {
    constexpr uint64_t p1 = 0x9E3779B185EBCA87ull;
    constexpr uint64_t p2 = 0xC2B2AE3D27D4EB4Full;
    constexpr uint64_t p3 = 0x165667B19E3779F9ull;
    constexpr uint64_t p4 = 0x85EBCA77C2B2AE63ull;
    constexpr uint64_t p5 = 0x27D4EB2F165667C5ull;
    auto rotl = [](uint64_t value, int shift) {
        return static_cast<uint64_t>((value << shift) | (value >> (64 - shift)));
    };
    auto round = [&](uint64_t acc, uint64_t input) {
        acc += input * p2;
        acc = rotl(acc, 31);
        return acc * p1;
    };
    auto merge = [&](uint64_t hash, uint64_t value) {
        hash ^= round(0, value);
        return hash * p1 + p4;
    };
    const uint8_t* bytes = static_cast<const uint8_t*>(data);
    std::size_t index = 0;
    uint64_t hash = p5;
    if (size >= 32) {
        uint64_t lanes[4] = {p1 + p2, p2, 0, 0 - p1};
        while (index + 32 <= size) {
            for (int lane = 0; lane < 4; ++lane) {
                uint64_t value = 0;
                read_u64(bytes, size, index + static_cast<std::size_t>(lane) * 8, &value);
                lanes[lane] = round(lanes[lane], value);
            }
            index += 32;
        }
        hash = rotl(lanes[0], 1) + rotl(lanes[1], 7) + rotl(lanes[2], 12) + rotl(lanes[3], 18);
        for (uint64_t lane : lanes) hash = merge(hash, lane);
    }
    hash += size;
    while (index + 8 <= size) {
        uint64_t value = 0;
        read_u64(bytes, size, index, &value);
        hash ^= round(0, value);
        hash = rotl(hash, 27) * p1 + p4;
        index += 8;
    }
    if (index + 4 <= size) {
        uint32_t value = read_u8(bytes, size, index) | (static_cast<uint32_t>(read_u8(bytes, size, index + 1)) << 8) |
                         (static_cast<uint32_t>(read_u8(bytes, size, index + 2)) << 16) |
                         (static_cast<uint32_t>(read_u8(bytes, size, index + 3)) << 24);
        hash ^= static_cast<uint64_t>(value) * p1;
        hash = rotl(hash, 23) * p2 + p3;
        index += 4;
    }
    while (index < size) {
        hash ^= static_cast<uint64_t>(read_u8(bytes, size, index)) * p5;
        hash = rotl(hash, 11) * p1;
        ++index;
    }
    hash ^= hash >> 33;
    hash *= p2;
    hash ^= hash >> 29;
    hash *= p3;
    return hash ^ (hash >> 32);
}

const CharacterDefinition* CharacterCatalog::find(uint32_t pc_id) const {
    for (const CharacterDefinition& character : characters) {
        if (character.pc_id == pc_id) return &character;
    }
    return nullptr;
}

uint32_t CharacterCatalog::canonical_pc_id_for_resource(uint16_t resource) const {
    if (resource == 0) return 0;
    const auto found = resources.find(resource);
    return found == resources.end() ? 0 : found->second;
}

bool CharacterCatalog::has_compatible_female_avatar_face() const {
    for (const AvatarFaceDefinition& face : avatar_faces) {
        if (face.sex_type == 1 && face.native_bust_range) return true;
    }
    return false;
}

EffectiveCharacterPaths effective_character_paths(const std::filesystem::path& install_root) {
    EffectiveCharacterPaths paths;
    paths.install_root = install_root;
    const std::string romfs_setting = config_get_str("fs", "romfs", "");
    paths.romfs = romfs_setting.empty() ? install_root / "romfs" : std::filesystem::path(romfs_setting);
    if (!file_exists(paths.romfs / "sts.arh")) {
        const std::filesystem::path dumped = install_root / "nup_dump" / "romfs";
        std::error_code ec;
        if (std::filesystem::is_directory(dumped, ec)) paths.romfs = dumped;
    }
    const std::string mods_setting = config_get_str("fs", "mods", "");
    paths.mods = mods_setting.empty() ? install_root / "mods" : std::filesystem::path(mods_setting);
    paths.language_slot = config_get_str("system", "language", "");
    paths.language_folder = language_folder(paths.language_slot);

    const std::vector<std::string> order = split_csv(config_get_str("mods", "order", ""));
    const std::vector<std::string> disabled = split_csv(config_get_str("mods", "disabled", ""));
    const std::string pending_value = lower_trim(config_get_str("mods", "pending_rebuild", ""));
    bool pending_all = pending_value == "1" || pending_value == "true" || pending_value == "yes";
    const std::vector<std::string> pending = pending_all ? std::vector<std::string>{}
                                                         : split_csv(pending_value);
    paths.unburger_active = list_contains(order, "unburger") &&
                            !list_contains(disabled, "unburger") && !pending_all &&
                            !list_contains(pending, "unburger");
    return paths;
}

bool load_character_catalog(const std::filesystem::path& install_root, CharacterCatalog* out,
                            DataError* error) {
    if (!out) return false;
    *out = CharacterCatalog{};
    if (error) *error = DataError{};
    const EffectiveCharacterPaths paths = effective_character_paths(install_root);
    const std::filesystem::path unburger_common =
        paths.mods / "UNBURGER" / "romfs" / "ub" / "common.bdat";
    ResolvedFile common;
    if (!resolve_effective_file(paths, paths.unburger_active ? unburger_common : std::filesystem::path(),
                                {"bdat/common.bdat", "ub/common.bdat"}, &common, error)) {
        NXLOG_W(kTag, "character data unavailable: %s", error ? error->message.c_str() : "unknown");
        return false;
    }
    BdatFile file;
    if (!file.parse(std::move(common.bytes))) {
        if (error) {
            error->kind = DataErrorKind::BadData;
            error->message = "common.bdat is not a decodable BDAT file";
        }
        return false;
    }
    BdatTable pc_table, npc_table, face_table;
    if (!file.table("DEF_PcList", &pc_table) || !file.table("npc_union", &npc_table)) {
        if (error) {
            error->kind = DataErrorKind::BadData;
            error->message = "common.bdat has no DEF_PcList or npc_union table";
        }
        return false;
    }
    std::vector<PcRow> pc_rows;
    std::vector<NpcRow> npc_rows;
    if (!decode_pc_rows(pc_table, &pc_rows) || !decode_npc_rows(npc_table, &npc_rows)) {
        if (error) {
            error->kind = DataErrorKind::BadData;
            error->message = "common.bdat has a damaged character table";
        }
        return false;
    }
    std::vector<AvatarFaceDefinition> faces;
    if (file.table("MNU_AvatarCharList", &face_table) && !decode_avatar_faces(face_table, &faces)) {
        if (error) {
            error->kind = DataErrorKind::BadData;
            error->message = "MNU_AvatarCharList is damaged";
        }
        return false;
    }
    std::map<uint32_t, const NpcRow*> npc_by_id;
    for (const NpcRow& row : npc_rows) npc_by_id[row.id] = &row;

    std::map<uint32_t, std::vector<const PcRow*>> groups;
    for (const PcRow& row : pc_rows) {
        if (row.ui != 0) groups[row.name_ref].push_back(&row);
    }
    for (auto& [name_ref, rows] : groups) {
        (void)name_ref;
        std::sort(rows.begin(), rows.end(), [](const PcRow* a, const PcRow* b) {
            return a->row_id < b->row_id;
        });
        const PcRow* canonical = nullptr;
        for (const PcRow* row : rows) {
            if (row->row_id >= 1 && row->row_id <= 22) {
                canonical = row;
                break;
            }
        }
        if (!canonical) {
            for (const PcRow* row : rows) out->unresolved_rows.push_back(row->row_id);
            continue;
        }
        CharacterDefinition character;
        character.pc_id = canonical->row_id;
        character.source_row = canonical->row_id;
        character.name_ref = canonical->name_ref;
        character.face_id = canonical->face_id;
        character.sex = canonical->sex;
        character.scale = canonical->scale;
        character.bust = canonical->bust;
        const auto npc = npc_by_id.find(canonical->row_id);
        character.eligible = npc != npc_by_id.end() && evaluate(*canonical, npc->second);
        if (npc != npc_by_id.end()) {
            character.model_chr = npc->second->path_chr;
            character.model_mot = npc->second->path_mot;
        }
        for (const PcRow* row : rows) {
            if (row->row_id != canonical->row_id) {
                character.variant_rows.push_back(row->row_id);
                out->variants[row->row_id] = character.pc_id;
            }
        }
        out->characters.push_back(std::move(character));
    }
    out->resources.clear();
    for (const CharacterDefinition& character : out->characters) {
        // The live provider carries the character id in the observed party path. Keep the direct
        // id as the primary key and the npc_union.resource value as a data-derived alias.
        out->resources[static_cast<uint16_t>(character.pc_id)] = character.pc_id;
        const auto npc = npc_by_id.find(character.pc_id);
        if (npc != npc_by_id.end()) out->resources[npc->second->resource] = character.pc_id;
    }
    std::sort(out->characters.begin(), out->characters.end(),
              [](const CharacterDefinition& a, const CharacterDefinition& b) {
                  return a.pc_id < b.pc_id;
              });
    out->avatar_faces = std::move(faces);
    out->loaded = true;
    return true;
}

bool load_character_names(const std::filesystem::path& install_root,
                          std::map<uint32_t, std::string>* out, DataError* error) {
    if (!out) return false;
    out->clear();
    if (error) *error = DataError{};
    const EffectiveCharacterPaths paths = effective_character_paths(install_root);
    const std::filesystem::path unburger_names =
        paths.mods / "UNBURGER" / "romfs" / "ub" / "common_ms.bdat";
    ResolvedFile names_file;
    const bool unburger_names_present = paths.unburger_active && file_exists(unburger_names);
    if (unburger_names_present) {
        if (!read_file(unburger_names, &names_file.bytes, error)) return false;
    } else {
        if (paths.language_folder.empty()) {
            if (error) {
                error->kind = DataErrorKind::LanguageUnresolved;
                error->message = "[system] language '" + paths.language_slot + "' does not name a shipped text folder";
            }
            return false;
        }
        const std::string member = "bdat/" + paths.language_folder + "/common_ms.bdat";
        if (!resolve_effective_file(paths, std::filesystem::path(), {member, "ub/common_ms.bdat"},
                                    &names_file, error)) {
            return false;
        }
    }
    BdatFile file;
    if (!file.parse(std::move(names_file.bytes))) {
        if (error) {
            error->kind = DataErrorKind::BadData;
            error->message = "common_ms.bdat is not a decodable BDAT file";
        }
        return false;
    }
    BdatTable table;
    if (!file.table("DEF_PcList_ms", &table)) {
        if (error) {
            error->kind = DataErrorKind::BadData;
            error->message = "common_ms.bdat has no DEF_PcList_ms table";
        }
        return false;
    }
    if (!table.has_column("name")) {
        if (error) {
            error->kind = DataErrorKind::BadData;
            error->message = "DEF_PcList_ms has no name column";
        }
        return false;
    }
    for (uint32_t row = 0; row < table.row_count(); ++row) {
        std::string name;
        if (!table.string(row, "name", &name) || name.empty()) continue;
        (*out)[table.row_id(row)] = std::move(name);
    }
    return true;
}

}  // namespace nxrt::games::xcxns2
