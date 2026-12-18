// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only reader for the XBX data archive and its BDAT tables.
//!
//! Character identity and names come from the game's own tables. `bdat/common.bdat` holds the
//! per-character rows and the avatar face list; `bdat/<language>/common_ms.bdat` holds the text
//! rows. Each file is either a loose RomFS file or a member of `sts.ard`, located through the
//! `sts.arh` index. This module decodes the fields the launcher needs and never writes a file.

use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::Path;

/// File magic of the supported BDAT layout (`0x01001004`).
const FILE_MAGIC: u32 = 0x0100_1004;
/// Table magic of the same layout.
const TABLE_MAGIC: u32 = 0x3004;
const FILE_HEADER: usize = 16;
const TABLE_HEADER: usize = 48;
const XBC1_HEADER: usize = 0x30;
/// A decoded member larger than this is refused instead of allocated.
const MAX_DECODED: u64 = 1 << 30;
/// Largest stored archive member this reader loads.
const MAX_STORED: u64 = 1 << 30;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BdatError {
    /// The bytes are not a BDAT file or an `arh2` archive of the supported layout.
    NotBdat,
    /// A header, offset, column or cell points outside its containing bytes.
    Damaged(String),
}

impl fmt::Display for BdatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BdatError::NotBdat => f.write_str("not a BDAT or arh2 file of the supported layout"),
            BdatError::Damaged(message) => write!(f, "damaged data: {message}"),
        }
    }
}

impl std::error::Error for BdatError {}

/// Murmur3 (x86 32-bit variant) with seed 0. BDAT stores table and column names as this hash.
pub fn murmur3(data: &[u8]) -> u32 {
    let mut hash = 0_u32;
    let mut index = 0;
    while index + 4 <= data.len() {
        let mut k = u32::from_le_bytes([
            data[index],
            data[index + 1],
            data[index + 2],
            data[index + 3],
        ]);
        k = k.wrapping_mul(0xcc9e_2d51);
        k = k.rotate_left(15);
        k = k.wrapping_mul(0x1b87_3593);
        hash ^= k;
        hash = hash.rotate_left(13);
        hash = hash.wrapping_mul(5).wrapping_add(0xe654_6b64);
        index += 4;
    }
    let tail = &data[index..];
    let mut k = 0_u32;
    if tail.len() >= 3 {
        k ^= (tail[2] as u32) << 16;
    }
    if tail.len() >= 2 {
        k ^= (tail[1] as u32) << 8;
    }
    if let Some(&first) = tail.first() {
        k ^= first as u32;
        k = k.wrapping_mul(0xcc9e_2d51);
        k = k.rotate_left(15);
        k = k.wrapping_mul(0x1b87_3593);
        hash ^= k;
    }
    hash ^= data.len() as u32;
    hash ^= hash >> 16;
    hash = hash.wrapping_mul(0x85eb_ca6b);
    hash ^= hash >> 13;
    hash = hash.wrapping_mul(0xc2b2_ae35);
    hash ^= hash >> 16;
    hash
}

/// xxHash64 with seed 0, the archive's path hash.
pub fn xxh64(data: &[u8]) -> u64 {
    const P1: u64 = 0x9E37_79B1_85EB_CA87;
    const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
    const P3: u64 = 0x1656_67B1_9E37_79F9;
    const P4: u64 = 0x85EB_CA77_C2B2_AE63;
    const P5: u64 = 0x27D4_EB2F_1656_67C5;

    fn round(acc: u64, input: u64) -> u64 {
        acc.wrapping_add(input.wrapping_mul(P2))
            .rotate_left(31)
            .wrapping_mul(P1)
    }
    fn merge(hash: u64, value: u64) -> u64 {
        (hash ^ round(0, value)).wrapping_mul(P1).wrapping_add(P4)
    }

    let length = data.len();
    let mut index = 0;
    let mut hash = if length >= 32 {
        let mut lanes = [P1.wrapping_add(P2), P2, 0, 0_u64.wrapping_sub(P1)];
        while index + 32 <= length {
            for (lane, value) in lanes
                .iter_mut()
                .zip(data[index..index + 32].chunks_exact(8))
            {
                *lane = round(
                    *lane,
                    u64::from_le_bytes(value.try_into().expect("8 bytes")),
                );
            }
            index += 32;
        }
        let mut hash = lanes[0]
            .rotate_left(1)
            .wrapping_add(lanes[1].rotate_left(7))
            .wrapping_add(lanes[2].rotate_left(12))
            .wrapping_add(lanes[3].rotate_left(18));
        for lane in lanes {
            hash = merge(hash, lane);
        }
        hash
    } else {
        P5
    };
    hash = hash.wrapping_add(length as u64);
    while index + 8 <= length {
        let value = u64::from_le_bytes(data[index..index + 8].try_into().expect("8 bytes"));
        hash ^= round(0, value);
        hash = hash.rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
        index += 8;
    }
    if index + 4 <= length {
        let value = u32::from_le_bytes(data[index..index + 4].try_into().expect("4 bytes")) as u64;
        hash ^= value.wrapping_mul(P1);
        hash = hash.rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
        index += 4;
    }
    while index < length {
        hash ^= (data[index] as u64).wrapping_mul(P5);
        hash = hash.rotate_left(11).wrapping_mul(P1);
        index += 1;
    }
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(P2);
    hash ^= hash >> 29;
    hash = hash.wrapping_mul(P3);
    hash ^ (hash >> 32)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ColumnShape {
    size: usize,
    string: bool,
}

/// The column type codes of the supported layout. Codes 10 to 13 are narrower aliases of the
/// earlier types.
fn column_shape(code: u8) -> Option<ColumnShape> {
    match code {
        1 | 4 | 10 | 12 => Some(ColumnShape {
            size: 1,
            string: false,
        }),
        2 | 5 | 13 => Some(ColumnShape {
            size: 2,
            string: false,
        }),
        3 | 6 | 8 | 9 => Some(ColumnShape {
            size: 4,
            string: false,
        }),
        7 | 11 => Some(ColumnShape {
            size: 4,
            string: true,
        }),
        _ => None,
    }
}

#[derive(Clone, Debug)]
struct Column {
    name_hash: u32,
    shape: ColumnShape,
    offset: usize,
}

fn read_u8(data: &[u8], at: usize) -> Option<u8> {
    data.get(at).copied()
}

fn read_u16(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

fn read_u32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

/// One decoded table of a [`BdatFile`]. Offsets are relative to the table's bytes.
#[derive(Clone, Debug)]
pub struct BdatTable<'a> {
    data: &'a [u8],
    columns: Vec<Column>,
    row_count: usize,
    base_id: u32,
    row_offset: usize,
    row_length: usize,
    string_offset: usize,
    string_length: usize,
}

impl<'a> BdatTable<'a> {
    fn parse(data: &'a [u8]) -> Result<Self, BdatError> {
        if data.len() < TABLE_HEADER
            || &data[..4] != b"BDAT"
            || read_u32(data, 4) != Some(TABLE_MAGIC)
            || read_u32(data, 20) != Some(0)
        {
            return Err(BdatError::Damaged("table header".into()));
        }
        let column_count =
            read_u32(data, 8).ok_or_else(|| BdatError::Damaged("column count".into()))? as usize;
        let row_count =
            read_u32(data, 12).ok_or_else(|| BdatError::Damaged("row count".into()))? as usize;
        let base_id = read_u32(data, 16).ok_or_else(|| BdatError::Damaged("base row".into()))?;
        let column_offset =
            read_u32(data, 24).ok_or_else(|| BdatError::Damaged("column offset".into()))? as usize;
        let row_offset =
            read_u32(data, 32).ok_or_else(|| BdatError::Damaged("row offset".into()))? as usize;
        let row_length =
            read_u32(data, 36).ok_or_else(|| BdatError::Damaged("row length".into()))? as usize;
        let string_offset =
            read_u32(data, 40).ok_or_else(|| BdatError::Damaged("string offset".into()))? as usize;
        let string_length =
            read_u32(data, 44).ok_or_else(|| BdatError::Damaged("string length".into()))? as usize;

        if column_count == 0 || column_count > 4096 {
            return Err(BdatError::Damaged("column count is out of range".into()));
        }
        if column_offset
            .checked_add(column_count * 3)
            .is_none_or(|end| end > data.len())
        {
            return Err(BdatError::Damaged("column list is out of range".into()));
        }
        if row_offset
            .checked_add(
                row_length
                    .checked_mul(row_count)
                    .ok_or_else(|| BdatError::Damaged("row list".into()))?,
            )
            .is_none_or(|end| end > data.len())
        {
            return Err(BdatError::Damaged("row list is out of range".into()));
        }
        if string_offset
            .checked_add(string_length)
            .is_none_or(|end| end > data.len())
            || string_length < 9
            || read_u8(data, string_offset) != Some(0)
        {
            return Err(BdatError::Damaged("string pool is out of range".into()));
        }

        let mut columns = Vec::with_capacity(column_count);
        let mut offset = 0;
        for index in 0..column_count {
            let at = column_offset + index * 3;
            let shape = column_shape(read_u8(data, at).unwrap_or(0))
                .ok_or_else(|| BdatError::Damaged("unknown column type".into()))?;
            let name_offset = read_u16(data, at + 1).unwrap_or(0) as usize;
            if name_offset + 4 > string_length {
                return Err(BdatError::Damaged("column name is out of range".into()));
            }
            let name_hash = read_u32(data, string_offset + name_offset)
                .ok_or_else(|| BdatError::Damaged("column name".into()))?;
            columns.push(Column {
                name_hash,
                shape,
                offset,
            });
            offset += shape.size;
        }
        if offset != row_length {
            return Err(BdatError::Damaged(
                "column sizes do not match the row length".into(),
            ));
        }

        let table = Self {
            data,
            columns,
            row_count,
            base_id,
            row_offset,
            row_length,
            string_offset,
            string_length,
        };
        // Every string cell must point at a NUL-terminated string inside the pool.
        for row in 0..table.row_count {
            for column in table.columns.iter().filter(|column| column.shape.string) {
                let value = table
                    .u32_at(row, column)
                    .ok_or_else(|| BdatError::Damaged("string cell".into()))?
                    as usize;
                if value >= table.string_length
                    || !table.data
                        [table.string_offset + value..table.string_offset + table.string_length]
                        .contains(&0)
                {
                    return Err(BdatError::Damaged(
                        "string cell points outside the pool".into(),
                    ));
                }
            }
        }
        Ok(table)
    }

    pub fn row_count(&self) -> usize {
        self.row_count
    }

    pub fn base_id(&self) -> u32 {
        self.base_id
    }

    pub fn row_id(&self, row: usize) -> Option<u32> {
        (row < self.row_count).then(|| self.base_id.wrapping_add(row as u32))
    }

    fn column(&self, name: &str) -> Option<&Column> {
        let hash = murmur3(name.as_bytes());
        self.columns.iter().find(|column| column.name_hash == hash)
    }

    /// True when the table carries a column with this plain name.
    pub fn has_column(&self, name: &str) -> bool {
        self.column(name).is_some()
    }

    /// The u8 cell of a named column, or `None` when the column is missing, is another type or is
    /// outside the row.
    pub fn u8(&self, row: usize, name: &str) -> Option<u8> {
        let column = self.column(name)?;
        (column.shape.size == 1)
            .then(|| self.u8_at(row, column))
            .flatten()
    }

    /// The u16 cell of a named column.
    pub fn u16(&self, row: usize, name: &str) -> Option<u16> {
        let column = self.column(name)?;
        (column.shape.size == 2)
            .then(|| self.u16_at(row, column))
            .flatten()
    }

    /// The string cell of a named column.
    pub fn string(&self, row: usize, name: &str) -> Option<&str> {
        let column = self.column(name)?;
        self.str_at(row, column)
    }

    fn cell(&self, row: usize, column: &Column) -> Option<&[u8]> {
        if row >= self.row_count {
            return None;
        }
        let start = row
            .checked_mul(self.row_length)?
            .checked_add(column.offset)?;
        let end = start.checked_add(column.shape.size)?;
        self.data
            .get(self.row_offset.checked_add(start)?..self.row_offset.checked_add(end)?)
    }

    fn u8_at(&self, row: usize, column: &Column) -> Option<u8> {
        read_u8(self.cell(row, column)?, 0)
    }

    fn u16_at(&self, row: usize, column: &Column) -> Option<u16> {
        read_u16(self.cell(row, column)?, 0)
    }

    fn u32_at(&self, row: usize, column: &Column) -> Option<u32> {
        read_u32(self.cell(row, column)?, 0)
    }

    fn str_at(&self, row: usize, column: &Column) -> Option<&str> {
        if !column.shape.string {
            return None;
        }
        let value = self.u32_at(row, column)? as usize;
        if value >= self.string_length {
            return None;
        }
        let start = self.string_offset.checked_add(value)?;
        let end = self.data[start..self.string_offset + self.string_length]
            .iter()
            .position(|byte| *byte == 0)?
            + start;
        std::str::from_utf8(&self.data[start..end]).ok()
    }
}

/// A parsed BDAT file. The table list is validated on parse; a table is decoded when requested.
#[derive(Clone, Debug)]
pub struct BdatFile {
    data: Vec<u8>,
    tables: Vec<(u32, Range<usize>)>,
}

impl BdatFile {
    pub fn parse(data: Vec<u8>) -> Result<Self, BdatError> {
        if data.len() < FILE_HEADER
            || data.len() > u32::MAX as usize
            || &data[..4] != b"BDAT"
            || read_u32(&data, 4) != Some(FILE_MAGIC)
            || read_u32(&data, 12) != Some(data.len() as u32)
        {
            return Err(BdatError::NotBdat);
        }
        let count = read_u32(&data, 8).ok_or(BdatError::NotBdat)? as usize;
        if count == 0
            || FILE_HEADER
                .checked_add(count * 4)
                .is_none_or(|end| end > data.len())
        {
            return Err(BdatError::Damaged("table list is out of range".into()));
        }
        let mut tables = Vec::with_capacity(count);
        for index in 0..count {
            let start = read_u32(&data, FILE_HEADER + index * 4)
                .ok_or_else(|| BdatError::Damaged("table offset".into()))?
                as usize;
            let end = if index + 1 < count {
                read_u32(&data, FILE_HEADER + (index + 1) * 4)
                    .ok_or_else(|| BdatError::Damaged("table end".into()))? as usize
            } else {
                data.len()
            };
            if start < FILE_HEADER + count * 4 || start >= end || end > data.len() {
                return Err(BdatError::Damaged("table range".into()));
            }
            let table = &data[start..end];
            if table.len() < TABLE_HEADER
                || &table[..4] != b"BDAT"
                || read_u32(table, 4) != Some(TABLE_MAGIC)
            {
                return Err(BdatError::Damaged("table header".into()));
            }
            let string_offset = read_u32(table, 40)
                .ok_or_else(|| BdatError::Damaged("table string offset".into()))?
                as usize;
            let string_length = read_u32(table, 44)
                .ok_or_else(|| BdatError::Damaged("table string length".into()))?
                as usize;
            if string_length < 9
                || string_offset
                    .checked_add(string_length)
                    .is_none_or(|end| end > table.len())
            {
                return Err(BdatError::Damaged("table string pool".into()));
            }
            let name = read_u32(table, string_offset + 1)
                .ok_or_else(|| BdatError::Damaged("table name".into()))?;
            tables.push((name, start..end));
        }
        Ok(Self { data, tables })
    }

    pub fn table(&self, name: &str) -> Option<BdatTable<'_>> {
        self.table_by_hash(murmur3(name.as_bytes()))
    }

    pub fn table_by_hash(&self, hash: u32) -> Option<BdatTable<'_>> {
        let (_, range) = self.tables.iter().find(|(name, _)| *name == hash)?;
        BdatTable::parse(&self.data[range.clone()]).ok()
    }
}

/// One member of the `sts.ard` archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArchiveEntry {
    /// Byte offset in `sts.ard`.
    pub offset: u64,
    /// Bytes stored at that offset.
    pub stored_size: u64,
    /// Size after unpacking; zero means the member is stored as it is.
    pub unpacked_size: u64,
}

/// Locate a member by its logical path (`bdat/common.bdat`) in the `arh2` index.
pub fn find_archive_entry(arh: &[u8], path: &str) -> Result<Option<ArchiveEntry>, BdatError> {
    if arh.len() < FILE_HEADER || &arh[..4] != b"arh2" {
        return Err(BdatError::NotBdat);
    }
    let count = read_u32(arh, 4).ok_or(BdatError::NotBdat)? as usize;
    let alignment = read_u32(arh, 8).ok_or(BdatError::NotBdat)? as u64;
    if alignment == 0 || !alignment.is_power_of_two() {
        return Err(BdatError::Damaged("archive alignment".into()));
    }
    if FILE_HEADER
        .checked_add(count * 16)
        .is_none_or(|end| end > arh.len())
    {
        return Err(BdatError::Damaged("archive entry list".into()));
    }
    let wanted = xxh64(format!("/{path}").as_bytes());
    let mut offset = 0_u64;
    for index in 0..count {
        let at = FILE_HEADER + index * 16;
        let hash = u64::from_le_bytes(
            arh[at..at + 8]
                .try_into()
                .map_err(|_| BdatError::Damaged("archive hash".into()))?,
        );
        let stored_size = read_u32(arh, at + 8).ok_or(BdatError::NotBdat)? as u64;
        let unpacked_size = read_u32(arh, at + 12).ok_or(BdatError::NotBdat)? as u64;
        if hash == wanted {
            return Ok(Some(ArchiveEntry {
                offset,
                stored_size,
                unpacked_size,
            }));
        }
        offset = offset
            .checked_add(stored_size)
            .map(|value| value.div_ceil(alignment) * alignment)
            .ok_or_else(|| BdatError::Damaged("archive offset overflow".into()))?;
    }
    Ok(None)
}

/// Read a logical member from `<romfs>/sts.arh` and `<romfs>/sts.ard`. Returns `Ok(None)` when the
/// member is absent; a missing archive is also `Ok(None)` so a layout without one is not an error.
pub fn read_archive_member(romfs: &Path, path: &str) -> Result<Option<Vec<u8>>, BdatError> {
    let index_path = romfs.join("sts.arh");
    let index = match fs::read(&index_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(BdatError::Damaged(format!(
                "cannot read {}: {error}",
                index_path.display()
            )))
        }
    };
    let Some(entry) = find_archive_entry(&index, path)? else {
        return Ok(None);
    };
    let stored = read_stored(&romfs.join("sts.ard"), &entry)?;
    decode_member(stored, entry.unpacked_size).map(Some)
}

fn read_stored(path: &Path, entry: &ArchiveEntry) -> Result<Vec<u8>, BdatError> {
    if entry.stored_size > MAX_STORED {
        return Err(BdatError::Damaged("archive member is too large".into()));
    }
    let mut file = File::open(path)
        .map_err(|error| BdatError::Damaged(format!("cannot open {}: {error}", path.display())))?;
    file.seek(SeekFrom::Start(entry.offset))
        .map_err(|error| BdatError::Damaged(format!("cannot seek {}: {error}", path.display())))?;
    let mut buffer = vec![0_u8; entry.stored_size as usize];
    file.read_exact(&mut buffer)
        .map_err(|error| BdatError::Damaged(format!("cannot read {}: {error}", path.display())))?;
    Ok(buffer)
}

fn decode_member(stored: Vec<u8>, unpacked_size: u64) -> Result<Vec<u8>, BdatError> {
    if stored.len() < 4 || &stored[..4] != b"xbc1" {
        if unpacked_size != 0 && stored.len() as u64 != unpacked_size {
            return Err(BdatError::Damaged(
                "stored member size differs from the archive index".into(),
            ));
        }
        return Ok(stored);
    }
    decode_xbc1(&stored)
}

/// Decode an `xbc1` member whose payload is stored raw, zlib-compressed or zstd-compressed. The
/// header carries the exact decoded size, so a stream that expands beyond it is refused instead
/// of being buffered. This is the one decompressor the archive reader and the mod validator share.
pub fn decode_xbc1(bytes: &[u8]) -> Result<Vec<u8>, BdatError> {
    if bytes.len() < XBC1_HEADER || &bytes[..4] != b"xbc1" {
        return Err(BdatError::Damaged("short xbc1 header".into()));
    }
    let kind = read_u32(bytes, 4).ok_or_else(|| BdatError::Damaged("xbc1 type".into()))?;
    let decoded_size =
        read_u32(bytes, 8).ok_or_else(|| BdatError::Damaged("xbc1 size".into()))? as u64;
    let packed_size =
        read_u32(bytes, 12).ok_or_else(|| BdatError::Damaged("xbc1 packed size".into()))? as u64;
    if decoded_size == 0 || decoded_size > MAX_DECODED {
        return Err(BdatError::Damaged(
            "xbc1 decoded size is out of range".into(),
        ));
    }
    let end = (XBC1_HEADER as u64)
        .checked_add(packed_size)
        .ok_or_else(|| BdatError::Damaged("xbc1 packed size overflow".into()))?;
    if end > bytes.len() as u64 {
        return Err(BdatError::Damaged("xbc1 payload is truncated".into()));
    }
    let payload = &bytes[XBC1_HEADER..end as usize];
    let limit = decoded_size.saturating_add(1);
    let mut out = Vec::new();
    match kind {
        0 => out.extend_from_slice(payload),
        1 => {
            flate2::read::ZlibDecoder::new(payload)
                .take(limit)
                .read_to_end(&mut out)
                .map_err(|error| BdatError::Damaged(format!("xbc1 zlib: {error}")))?;
        }
        3 => {
            zstd::stream::read::Decoder::new(payload)
                .map_err(|error| BdatError::Damaged(format!("xbc1 zstd: {error}")))?
                .take(limit)
                .read_to_end(&mut out)
                .map_err(|error| BdatError::Damaged(format!("xbc1 zstd: {error}")))?;
        }
        other => return Err(BdatError::Damaged(format!("unsupported xbc1 type {other}"))),
    }
    if out.len() as u64 != decoded_size {
        return Err(BdatError::Damaged(
            "xbc1 output size differs from its header".into(),
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_match_the_reference_vectors() {
        assert_eq!(xxh64(b""), 0xef46_db37_51d8_e999);
        assert_eq!(murmur3(b"test"), 0xba6b_d213);
        // The Switch 2 reference port's hash for the common data file in sts.arh.
        assert_eq!(xxh64(b"/bdat/common.bdat"), 0x4fec_95d4_1839_ad42);
    }
}
