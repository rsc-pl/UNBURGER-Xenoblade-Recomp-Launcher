// SPDX-License-Identifier: GPL-3.0-or-later
//! Static shader census for the RomFS archive.
//!
//! The upstream `extract_embedded.py` walk that [`super::archive_shaders`] drives validates a
//! record with zlib only, so every record compressed as raw **zstd** is silently dropped. On the
//! Xenoblade 3 3.0.0 archive that hides code/control blocks that are not in the manifest,
//! including geometry and compute stages. It also only understands one of the three layouts the
//! archive actually uses. This module is the launcher-owned half of the shared extraction
//! infrastructure: it edits nothing upstream and spawns no process. It scans the player's own
//! archive for `xbc1` records, decompresses zlib, zstd or stored payloads, walks the NVN2
//! code/control layouts, and writes a deterministic block directory that
//! `build_cache.py --blocks` already knows how to translate.
//!
//! Identity is `sha1(code)[..16]`, the same digest the native runtime uses
//! (`runtime-native/src/gfx/nvn/nvn_shaders.cpp`), so a block staged here is the block the game
//! asks for.
//!
//! Layouts handled (all validated against the retail archive and the runtime cache):
//! * a contiguous control run followed by the code array at the 0x1000 boundary (`bf3.ard` group
//!   records), each code padded to 0x100;
//! * ARC/Firehawk packs (`cmn_assets.wipac`, ...) whose control record names its own code offset
//!   in `u32 @ +0x30` (0xe0, 0xf8 or 0x170); the field is the 0xd8 next-control distance on a
//!   plain group record, so only a delta above `CONTROL_SIZE` is an explicit code offset;
//! * `HCPS` shader packs (`.wishp`) with one shared code array at the base named by `word[8]`
//!   (byte 0x20) and a contiguous control table named by `word[10]` (byte 0x28);
//! * `NDSR` payloads whose 16-byte entries name the code offset; the payload's own index owns the
//!   layout, so the generic walk never treats its controls as a contiguous run;
//! * `cmp\0zlib`/`cmp\0zstd` compressed substreams inside an ARC/Firehawk record: the inner
//!   `BlShaderArchive` is inflated and walked with the same layouts (the retail `bf3.ard` keeps
//!   most Melnath shader blocks there);
//! * nested `xbc1` streams inside a decoded payload (`.wismt`, `.wipac`, ...), three levels deep.
//!
//! One install can serve more than one RomFS archive: the base `bf3.ard` plus the add-on archives
//! the runtime mounts as `/dlc<NN>/`. The census therefore inventories every archive the install
//! actually carries ([`sources_for`]) and writes one combined, hash-sorted manifest with a
//! provenance column. Identity stays `sha1(code)[..16]`, so a block that appears in several
//! archives is staged once and the already-translated `.spv` is reused.
//!
//! Every candidate must pass the graphic-shader plausibility check (the first word is an SPH whose
//! type/version/stage match the control); compute shaders have no SPH and are always admitted.
//! That check is what keeps a misaligned candidate from staging garbage.
//!
//! Zero game data is embedded: everything is derived at runtime from the player's archive.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Bump when the scan layout or the manifest columns change.
///
/// v5: decode `cmp\0zlib`/`cmp\0zstd` Firehawk substreams and prefer the `+0xd8` code distance.
/// v6: inventory the base archive plus the served DLC archives into one manifest and append the
/// `sources` provenance column.
/// v7: inventory the XB1 RomFS shader sources and scan a raw `HCPS`/`NDSR` file at offset 0
/// (XB1 keeps its `.wishp` packs and map payloads outside a single `.ard`).
pub const CENSUS_VERSION: u32 = 7;

const XBC1: &[u8; 4] = b"xbc1";
const XBC1_HEADER: usize = 0x30;
const CONTROL_MAGIC: [u8; 4] = [0x34, 0x12, 0x76, 0x98];
const CONTROL_ID: u32 = 201;
const CONTROL_SIZE: usize = 0xd8;
const NDSR_MAGIC: &[u8; 4] = b"NDSR";
const PACK_MAGIC: &[u8; 4] = b"HCPS";
/// Standalone selector table: an `HCPS` container's two tables without the header (XB1 `main`).
const SLCT_MAGIC: &[u8; 4] = b"SLCT";
/// XB1 Maxwell code blocks open with one of these two words; graphics code keeps its SPH at +0x30.
const CODE_MAGIC_GRAPHICS: [u8; 4] = [0x78, 0x56, 0x34, 0x12];
const CODE_MAGIC_COMPUTE: [u8; 4] = [0x79, 0x56, 0x34, 0x12];
/// The NVN1 control section is 0x880 bytes; shorter sections are padded for the translator.
const NVN1_CONTROL_SIZE: usize = 0x880;
/// Byte offset of an NVN1 control's own length (padded to 8 bytes in the container).
const NVN1_CONTROL_LENGTH: usize = 0x20;
/// Byte offset of the NVN1 code length inside its control section.
const NVN1_CODE_SIZE: usize = 0x704;
/// Byte offset of the SPH word in a Maxwell graphics code block.
const NVN1_SPH: usize = 0x30;
/// Firehawk compressed substream (`cmp\0` + 4-byte codec + two `u32` sizes + payload).
const CMP_MAGIC: &[u8; 4] = b"cmp\0";
/// `cmp\0` magic (4), codec name (4), compressed size (4), decoded size (4).
const CMP_HEADER: usize = 16;
/// `u32` in a pack header: byte offset of the shared code array.
const PACK_CODE_BASE: usize = 0x20;
/// `u32` in a pack header: byte offset of the control table.
const PACK_CONTROL_BASE: usize = 0x28;
/// `u32` in a control record: byte delta to its own code (ARC/Firehawk packs).
const CONTROL_CODE_DELTA: usize = 0x30;
/// `u32` pair just past a control record: the Firehawk code distance is `(f0 + f1 + 7) & ~7`.
const CONTROL_DISTANCE: usize = 0xd8;
/// Smallest code distance a Firehawk control may name (the smallest real code offset seen).
const MIN_CODE_DISTANCE: usize = 0xe0;
/// Largest code delta a control may claim for itself. `0xd8` is the next-control distance, not an
/// offset, so a real delta must be strictly larger.
const MAX_CODE_DELTA: usize = 0x2000;

/// Largest decompressed payload the scanner will materialise. The retail archive has nothing
/// above this; a larger declared size is treated as a bad header instead of an allocation.
const MAX_DECODED: usize = 1 << 30;
/// Largest code block a candidate may claim (`0x100000` bytes).
const MAX_CODE: usize = 0x10_0000;
/// Structural gaps smaller than this keep controls in the same run (covers the 0x30-byte gap in
/// `shd_post.wishp`).
const RUN_GAP: usize = 0x100;
/// How many nested `xbc1` levels are opened.
const MAX_DEPTH: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Vertex,
    Fragment,
    Geometry,
    TessControl,
    TessEval,
    Compute,
}

impl Stage {
    pub fn name(self) -> &'static str {
        match self {
            Stage::Vertex => "vertex",
            Stage::Fragment => "fragment",
            Stage::Geometry => "geometry",
            Stage::TessControl => "tess_control",
            Stage::TessEval => "tess_eval",
            Stage::Compute => "compute",
        }
    }

    fn from_raw(raw: u16) -> Option<Self> {
        Some(match raw {
            0 => Stage::Vertex,
            1 => Stage::Fragment,
            2 => Stage::Geometry,
            3 => Stage::TessControl,
            4 => Stage::TessEval,
            5 => Stage::Compute,
            _ => return None,
        })
    }

    /// ShaderType field of the SPH: vertex 1, tess 2/3, geometry 4, pixel 5.
    fn sph_type(self) -> Option<u32> {
        Some(match self {
            Stage::Vertex => 1,
            Stage::TessControl => 2,
            Stage::TessEval => 3,
            Stage::Geometry => 4,
            Stage::Fragment => 5,
            Stage::Compute => return None,
        })
    }
}

/// One distinct NVN2 code/control block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub hash: String,
    pub stage: Stage,
    pub code: Vec<u8>,
    pub ctrl: Vec<u8>,
    /// Archives this block was found in, in inventory order (`bf3.ard`, `dlc04/bf3_dlc04.ard`).
    /// Empty for a single [`scan_archive`] call, which does not know a layout.
    pub sources: Vec<String>,
}

/// A code/control variant a later archive had for a hash whose translation another archive
/// already defines. The first source (base, then DLC in path order) wins; the rest are recorded
/// instead of being silently overwritten.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Collision {
    pub hash: String,
    pub stage: Stage,
    pub kept: String,
    pub dropped: String,
}

/// What the scan saw, for logging and the verified-coverage marker.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScanSummary {
    pub xbc1_records: usize,
    pub decoded: usize,
    pub blocks: usize,
    /// Decoded payloads that start with `HCPS` (`.wishp` shader packs).
    pub pack_records: usize,
    /// Blocks found in those packs, before dedup.
    pub wishp_blocks: usize,
    pub bad_record: usize,
    pub stages: BTreeMap<String, usize>,
    /// Hash collisions across sources, kept out of the stamp (the file `collisions.tsv` holds the
    /// detail) and reported by the Setup log.
    #[serde(skip)]
    pub collisions: Vec<Collision>,
}

impl ScanSummary {
    fn tally(&mut self, blocks: &[Block]) {
        for block in blocks {
            *self
                .stages
                .entry(block.stage.name().to_string())
                .or_insert(0) += 1;
        }
    }
}

/// Read the archive once and collect every shader block it contains.
///
/// The scan is streaming: the archive is multi-GB, so only fixed-size windows are resident. Each
/// `xbc1` occurrence is decoded independently and its payload walked recursively, which also
/// reaches raw-nested records a directory walk would miss. The result is deduplicated and returned
/// in a deterministic (hash-ascending) order so two runs write byte-identical output.
pub fn scan_archive(archive: &Path) -> Result<(Vec<Block>, ScanSummary), String> {
    let mut file = File::open(archive)
        .map_err(|error| format!("cannot open {}: {error}", archive.display()))?;
    let archive_len = file
        .metadata()
        .map_err(|error| format!("cannot stat {}: {error}", archive.display()))?
        .len();
    let mut summary = ScanSummary::default();
    let mut blocks: BTreeMap<String, Block> = BTreeMap::new();

    // A raw `HCPS` pack (`.wishp`) or an `NDSR` payload is its own container, not an `xbc1`
    // record. XB1 keeps both outside an archive, so scan the file in full before the streaming
    // `xbc1` pass; the full read is bounded by those small containers, never a multi-GB archive.
    let mut header = [0_u8; 4];
    let header_len = file.read(&mut header).unwrap_or(0);
    file.seek(SeekFrom::Start(0))
        .map_err(|error| format!("cannot rewind {}: {error}", archive.display()))?;
    if header_len == 4 && (&header == PACK_MAGIC || &header == NDSR_MAGIC || &header == SLCT_MAGIC)
    {
        let mut data = Vec::new();
        file.read_to_end(&mut data)
            .map_err(|error| format!("cannot read {}: {error}", archive.display()))?;
        summary.decoded += 1;
        if data.starts_with(PACK_MAGIC) {
            summary.pack_records += 1;
            summary.wishp_blocks += pack_blocks(&data).len();
        }
        for block in scan_buffer(&data, 0) {
            blocks.entry(block.hash.clone()).or_insert(block);
        }
    }

    for offset in scan_offsets(&mut file)? {
        summary.xbc1_records += 1;
        let Some(decoded) = decode_record(&mut file, offset, archive_len) else {
            summary.bad_record += 1;
            continue;
        };
        summary.decoded += 1;
        if decoded.starts_with(PACK_MAGIC) {
            summary.pack_records += 1;
            summary.wishp_blocks += pack_blocks(&decoded).len();
        }
        for block in scan_buffer(&decoded, 1) {
            blocks.entry(block.hash.clone()).or_insert(block);
        }
    }

    let blocks: Vec<Block> = blocks.into_values().collect();
    summary.blocks = blocks.len();
    summary.tally(&blocks);
    Ok((blocks, summary))
}

/// Scan every source and merge the blocks by runtime identity.
///
/// The aggregate counters (`xbc1_records`, `decoded`, ...) are sums over all archives; `blocks`
/// and `stages` describe the merged set. A hash whose code bytes differ between archives is a
/// real identity collision and fails the census instead of staging one variant as another. A hash
/// with identical code but a different control record keeps the first source's control (the
/// translation the cache can hold) and records the variant in `summary.collisions`.
pub fn scan_sources(sources: &[CensusSource]) -> Result<(Vec<Block>, ScanSummary), String> {
    let mut summary = ScanSummary::default();
    let mut merged: BTreeMap<String, Block> = BTreeMap::new();
    for source in sources {
        let (blocks, part) = scan_archive(&source.path)?;
        summary.xbc1_records += part.xbc1_records;
        summary.decoded += part.decoded;
        summary.pack_records += part.pack_records;
        summary.wishp_blocks += part.wishp_blocks;
        summary.bad_record += part.bad_record;
        for mut block in blocks {
            if let Some(kept) = merged.get_mut(&block.hash) {
                if kept.code != block.code || kept.stage != block.stage {
                    return Err(format!(
                        "census identity collision: {} names different code in {} and {}",
                        block.hash,
                        kept.sources.first().map(String::as_str).unwrap_or("?"),
                        source.label
                    ));
                }
                if kept.ctrl != block.ctrl {
                    summary.collisions.push(Collision {
                        hash: block.hash.clone(),
                        stage: block.stage,
                        kept: kept.sources.first().cloned().unwrap_or_default(),
                        dropped: source.label.clone(),
                    });
                }
                if !kept.sources.contains(&source.label) {
                    kept.sources.push(source.label.clone());
                }
            } else {
                block.sources = vec![source.label.clone()];
                merged.insert(block.hash.clone(), block);
            }
        }
    }
    let blocks: Vec<Block> = merged.into_values().collect();
    summary.blocks = blocks.len();
    summary.stages.clear();
    summary.tally(&blocks);
    Ok((blocks, summary))
}

/// All file offsets where `xbc1` appears, found with a streaming window that keeps only the three
/// trailing bytes (a four-byte needle cannot start inside the carry, so no match is duplicated and
/// none straddling a window boundary is lost).
fn scan_offsets(file: &mut File) -> Result<Vec<u64>, String> {
    const WINDOW: usize = 8 * 1024 * 1024;
    let mut buffer = vec![0_u8; WINDOW + 4];
    let mut carry = 0usize;
    let mut base = 0u64;
    let mut offsets = Vec::new();
    loop {
        let read = file
            .read(&mut buffer[carry..])
            .map_err(|error| format!("cannot read the archive: {error}"))?;
        if read == 0 {
            break;
        }
        let filled = carry + read;
        let mut cursor = 0;
        while let Some(relative) = find(&buffer[cursor..filled], XBC1) {
            let at = cursor + relative;
            offsets.push(base + at as u64);
            cursor = at + 1;
        }
        if filled <= 3 {
            break;
        }
        let mut retained = [0_u8; 3];
        retained.copy_from_slice(&buffer[filled - 3..filled]);
        buffer[..3].copy_from_slice(&retained);
        base += (filled - 3) as u64;
        carry = 3;
    }
    Ok(offsets)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    memchr::memmem::find(haystack, needle)
}

/// Decode one `xbc1` record at `offset`. Returns `None` when the header, stored size or payload is
/// not usable.
fn decode_record(file: &mut File, offset: u64, archive_len: u64) -> Option<Vec<u8>> {
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut header = [0_u8; XBC1_HEADER];
    file.read_exact(&mut header).ok()?;
    if &header[..4] != XBC1 {
        return None;
    }
    let kind = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    let decoded_size = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
    let stored_size = u32::from_le_bytes([header[12], header[13], header[14], header[15]]) as usize;
    let end = offset
        .saturating_add(XBC1_HEADER as u64)
        .saturating_add(stored_size as u64);
    if stored_size == 0 || decoded_size == 0 || decoded_size > MAX_DECODED || end > archive_len {
        return None;
    }
    let mut payload = vec![0_u8; stored_size];
    file.seek(SeekFrom::Start(offset + XBC1_HEADER as u64))
        .ok()?;
    file.read_exact(&mut payload).ok()?;
    inflate(kind, &payload, decoded_size)
}

/// Decode an `xbc1` record that is already in memory at `offset`.
fn inflate_at(buffer: &[u8], offset: usize) -> Option<Vec<u8>> {
    if offset + XBC1_HEADER > buffer.len() || &buffer[offset..offset + 4] != XBC1 {
        return None;
    }
    let field = |at: usize| {
        u32::from_le_bytes([
            buffer[offset + at],
            buffer[offset + at + 1],
            buffer[offset + at + 2],
            buffer[offset + at + 3],
        ])
    };
    let kind = field(4);
    let decoded_size = field(8) as usize;
    let stored_size = field(12) as usize;
    if stored_size == 0
        || decoded_size == 0
        || decoded_size > MAX_DECODED
        || offset + XBC1_HEADER + stored_size > buffer.len()
    {
        return None;
    }
    let payload = &buffer[offset + XBC1_HEADER..offset + XBC1_HEADER + stored_size];
    inflate(kind, payload, decoded_size)
}

fn inflate(kind: u32, payload: &[u8], expected: usize) -> Option<Vec<u8>> {
    if expected == 0 || expected > MAX_DECODED {
        return None;
    }
    let mut out = Vec::with_capacity(expected.min(32 * 1024 * 1024));
    // Read at most one byte past the declared size: enough to prove the stream matches it, and a
    // bound on a crafted/zip-bomb stream so a bad header cannot allocate without limit.
    let limit = (expected as u64).saturating_add(1);
    match kind {
        0 => {
            if payload.len() < expected {
                return None;
            }
            out.extend_from_slice(&payload[..expected]);
        }
        1 => {
            flate2::read::ZlibDecoder::new(payload)
                .take(limit)
                .read_to_end(&mut out)
                .ok()?;
        }
        3 => {
            zstd::stream::read::Decoder::new(payload)
                .ok()?
                .take(limit)
                .read_to_end(&mut out)
                .ok()?;
        }
        _ => return None,
    }
    (out.len() == expected).then_some(out)
}

/// Decode one Firehawk `cmp\0` substream at `at`. Returns `None` when the header, codec, declared
/// sizes or payload bounds do not form a valid stream. A literal `cmp\0` in ordinary data almost
/// never carries a `zlib`/`zstd` codec and a payload that fits, so it is ignored, not guessed at.
fn inflate_cmp(data: &[u8], at: usize) -> Option<Vec<u8>> {
    let body = at.checked_add(CMP_HEADER)?;
    if body > data.len() || &data[at..at + 4] != CMP_MAGIC {
        return None;
    }
    let codec = &data[at + 4..at + 8];
    let compressed = read_u32(data, at + 8) as usize;
    let decoded = read_u32(data, at + 12) as usize;
    if compressed == 0 || decoded == 0 || decoded > MAX_DECODED {
        return None;
    }
    let end = body.checked_add(compressed)?;
    if end > data.len() {
        return None;
    }
    let kind = if codec == b"zlib" {
        1
    } else if codec == b"zstd" {
        3
    } else {
        return None;
    };
    inflate(kind, &data[body..end], decoded)
}

/// A block and every nested `xbc1`/`cmp\0` stream inside it, three levels down.
fn scan_buffer(data: &[u8], depth: usize) -> Vec<Block> {
    // HCPS/SLCT containers occur both at offset 0 (`.wishp` packs) and embedded in a decoded
    // map/model payload. Both layouts are walked here; the generic NVN2 record scan below only
    // sees controls whose id is 201, so an NVN1 container is not double-counted.
    let mut out = container_blocks(data);
    out.extend(payload_blocks(data));
    if depth < MAX_DEPTH {
        let mut cursor = 0;
        while let Some(relative) = find(&data[cursor..], XBC1) {
            let at = cursor + relative;
            if let Some(inner) = inflate_at(data, at) {
                out.extend(scan_buffer(&inner, depth + 1));
            }
            cursor = at + 4;
        }
        // Firehawk records keep the interesting `BlShaderArchive` in a compressed substream. The
        // decoded stream is walked exactly like a decoded record, so the ARC/contiguous rules
        // inside it apply unchanged.
        let mut cursor = 0;
        while let Some(relative) = find(&data[cursor..], CMP_MAGIC) {
            let at = cursor + relative;
            if let Some(inner) = inflate_cmp(data, at) {
                out.extend(scan_buffer(&inner, depth + 1));
            }
            cursor = at + 4;
        }
    }
    out
}

/// Every shader block in an `HCPS` pack or `SLCT` selector table, wherever the container sits in
/// the payload. XB1 stores its Maxwell shader packs this way; XB3 embeds the same `HCPS` layout in
/// its archives.
fn container_blocks(data: &[u8]) -> Vec<Block> {
    let mut out = Vec::new();
    let mut cursor = 0;
    while let Some(relative) = find(&data[cursor..], PACK_MAGIC) {
        let at = cursor + relative;
        hcps_blocks(data, at, &mut out);
        cursor = at + 4;
    }
    let mut cursor = 0;
    while let Some(relative) = find(&data[cursor..], SLCT_MAGIC) {
        let at = cursor + relative;
        slct_blocks(data, at, &mut out);
        cursor = at + 4;
    }
    out
}

/// `HCPS`: word 8 names the code offset, 9 the code size, 10 the control offset and 11 the control
/// size, all from the container start. A first control id of 201 selects the NVN2 pack layout; the
/// XB1 Maxwell packs use the NVN1 control sections.
fn hcps_blocks(data: &[u8], at: usize, out: &mut Vec<Block>) {
    if at + 48 > data.len() {
        return;
    }
    let word = |index: usize| read_u32(data, at + 4 * index) as usize;
    let code_at = at.saturating_add(word(8));
    let code_size = word(9);
    let control_at = at.saturating_add(word(10));
    let control_size = word(11);
    if code_size == 0
        || control_size == 0
        || code_at.saturating_add(code_size) > data.len()
        || control_at.saturating_add(control_size) > data.len()
    {
        return;
    }
    let control_end = control_at + control_size;
    let code_end = code_at + code_size;
    let Ok(controls) = controls_in(data, control_at, control_end) else {
        return;
    };
    let nvn2 = controls
        .first()
        .is_some_and(|&control| read_u32(data, control + 4) == CONTROL_ID);
    if nvn2 {
        let mut position = code_at;
        for control in controls {
            let size = read_u32(data, control + 0x44) as usize;
            if size == 0 || size > MAX_CODE || position + size > code_end {
                break;
            }
            push_candidate(data, position, size, control, out);
            position += (size + 0xff) & !0xff;
        }
    } else {
        nvn1_walk(data, control_at, control_end, code_at, code_end, out);
    }
}

/// `SLCT`: words 10/11 are the control offset/size and 12/13 the code offset/size, from the
/// selector start. The selector carries the same NVN1 sections as an `HCPS` pack.
fn slct_blocks(data: &[u8], at: usize, out: &mut Vec<Block>) {
    if at + 72 > data.len() {
        return;
    }
    let control_at = read_u32(data, at + 40) as usize;
    let control_size = read_u32(data, at + 44) as usize;
    let code_at = read_u32(data, at + 48) as usize;
    let code_size = read_u32(data, at + 52) as usize;
    if control_at < 72
        || code_at < 72
        || control_size == 0
        || code_size == 0
        || at.saturating_add(control_at + control_size) > data.len()
        || at.saturating_add(code_at + code_size) > data.len()
    {
        return;
    }
    nvn1_walk(
        data,
        at + control_at,
        at + control_at + control_size,
        at + code_at,
        at + code_at + code_size,
        out,
    );
}

/// Every control section in a range whose magic and id match. Used for the NVN2 pack layout.
fn controls_in(data: &[u8], start: usize, end: usize) -> Result<Vec<usize>, ()> {
    if start >= end || end > data.len() {
        return Err(());
    }
    let mut controls = Vec::new();
    let mut cursor = start;
    while let Some(relative) = find(&data[cursor..end], &CONTROL_MAGIC) {
        let at = cursor + relative;
        if at + CONTROL_SIZE <= end
            && u32::from_le_bytes([data[at + 4], data[at + 5], data[at + 6], data[at + 7]])
                == CONTROL_ID
        {
            controls.push(at);
        }
        cursor = at + 4;
    }
    Ok(controls)
}

/// Walk the NVN1 (Maxwell) control/code pair of an `HCPS` or `SLCT` table.
///
/// Each control carries its own padded length at +0x20; the code region holds that section's code
/// in the same order. The code is a code-magic word plus, for graphics stages, an SPH at +0x30.
/// The section length at +0x704 is the code length and +0x700 is the constant offset, which must
/// stay inside it. A blob that does not open with a code magic ends the walk instead of being
/// guessed at.
fn nvn1_walk(
    data: &[u8],
    control_at: usize,
    control_end: usize,
    code_at: usize,
    code_end: usize,
    out: &mut Vec<Block>,
) {
    let mut control = control_at;
    let mut position = code_at;
    while control < control_end {
        if control + NVN1_CODE_SIZE + 8 > control_end {
            return;
        }
        let length = read_u32(data, control + NVN1_CONTROL_LENGTH) as usize;
        let const_offset = read_u32(data, control + NVN1_CODE_SIZE - 4) as usize;
        let code_length = read_u32(data, control + NVN1_CODE_SIZE) as usize;
        if data[control..control + 4] != CONTROL_MAGIC
            || !(0x760..=NVN1_CONTROL_SIZE).contains(&length)
            || control + length > control_end
            || code_length == 0
            || const_offset > code_length
            || position + code_length > code_end
            || !is_nvn1_code(&data[position..])
        {
            return;
        }
        let code = &data[position..position + code_length];
        let Some(bytes) = data.get(control..control + length) else {
            return;
        };
        let mut control_bytes = vec![0_u8; NVN1_CONTROL_SIZE];
        let copied = bytes.len().min(NVN1_CONTROL_SIZE);
        control_bytes[..copied].copy_from_slice(&bytes[..copied]);
        if let Some(stage) = nvn1_stage(code) {
            out.push(Block {
                hash: sha1_16(code),
                stage,
                code: code.to_vec(),
                ctrl: control_bytes,
                sources: Vec::new(),
            });
        }
        control += (length + 7) & !7;
        let next = position + code_length;
        position += if is_nvn1_code(data.get(next..).unwrap_or_default()) {
            code_length
        } else {
            (code_length + 0xff) & !0xff
        };
    }
}

fn is_nvn1_code(data: &[u8]) -> bool {
    data.starts_with(&CODE_MAGIC_GRAPHICS) || data.starts_with(&CODE_MAGIC_COMPUTE)
}

/// `vs`, `gs`, `ps` or `cs` from a Maxwell code block. Maxwell graphics code has a 0x30-byte
/// header before its SPH word; compute code has no SPH.
fn nvn1_stage(code: &[u8]) -> Option<Stage> {
    if code.len() < 4 {
        return None;
    }
    if code.starts_with(&CODE_MAGIC_COMPUTE) {
        return Some(Stage::Compute);
    }
    if !code.starts_with(&CODE_MAGIC_GRAPHICS) || code.len() < NVN1_SPH + 4 {
        return None;
    }
    match (read_u32(code, NVN1_SPH) >> 10) & 0xf {
        1 => Some(Stage::Vertex),
        4 => Some(Stage::Geometry),
        5 => Some(Stage::Fragment),
        _ => None,
    }
}

/// Every plausible block in one decoded payload.
fn payload_blocks(data: &[u8]) -> Vec<Block> {
    let mut controls = Vec::new();
    let mut cursor = 0;
    while let Some(relative) = find(&data[cursor..], &CONTROL_MAGIC) {
        let at = cursor + relative;
        if at + CONTROL_SIZE <= data.len()
            && u32::from_le_bytes([data[at + 4], data[at + 5], data[at + 6], data[at + 7]])
                == CONTROL_ID
        {
            controls.push(at);
        }
        cursor = at + 4;
    }
    if controls.is_empty() {
        return Vec::new();
    }

    let mut blocks = Vec::new();

    // `.wishp` shader packs keep one shared code array instead of a per-run array.
    if data.starts_with(PACK_MAGIC) {
        pack_blocks_at(data, &controls, &mut blocks);
        return blocks;
    }

    // `NDSR` payloads carry their own 16-byte index (`control`, `flags`, `code_offset`,
    // `size << 4`) and that index is authoritative. The generic layouts below must not see the
    // payload: an NDSR control writes `0` at `+0x30` (so a run fallback would stage the metadata
    // after the control array), and the next entry sits exactly `CONTROL_SIZE + 8` away, which the
    // Firehawk `+0xd8` probe would read as a code offset. Handling the payload here avoids that;
    // the branch returns like the `.wishp` layout.
    if data.starts_with(NDSR_MAGIC) {
        let low = controls[0];
        let high = controls[controls.len() - 1] + CONTROL_SIZE;
        let mut index = 0;
        while index + 16 <= data.len() {
            let control = read_u32(data, index) as usize;
            let code_offset = read_u32(data, index + 8) as usize;
            let field = read_u32(data, index + 12) as usize;
            let size = field >> 4;
            if (low..high).contains(&control)
                && code_offset > 0
                && code_offset < low
                && size > 0
                && code_offset + size <= data.len()
            {
                push_candidate(data, code_offset, size, control, &mut blocks);
            }
            index += 4;
        }
        return blocks;
    }

    // ARC/Firehawk packs name their own code offset. A Firehawk control keeps the real distance in
    // the `f0`/`f1` pair just past the control (`(f0 + f1 + 7) & ~7`); legacy ARC records put a
    // plain byte delta at `+0x30`. A plain group record writes the 0xd8 next-control distance at
    // `+0x30`, which is not an offset, so in every case `explicit` stays `None` for a non-ARC row.
    let explicit: Vec<Option<usize>> = controls
        .iter()
        .map(|&control| {
            if control + CONTROL_DISTANCE + 8 <= data.len() {
                let f0 = read_u32(data, control + CONTROL_DISTANCE) as usize;
                let f1 = read_u32(data, control + CONTROL_DISTANCE + 4) as usize;
                let distance = (f0.wrapping_add(f1).wrapping_add(7)) & !7;
                if (MIN_CODE_DISTANCE..=MAX_CODE_DELTA).contains(&distance) {
                    return Some(distance);
                }
            }
            if control + CONTROL_CODE_DELTA + 4 > data.len() {
                return None;
            }
            let delta = read_u32(data, control + CONTROL_CODE_DELTA) as usize;
            (delta > CONTROL_SIZE && delta <= MAX_CODE_DELTA).then_some(delta)
        })
        .collect();
    for (index, &control) in controls.iter().enumerate() {
        let Some(delta) = explicit[index] else {
            continue;
        };
        let size = read_u32(data, control + 0x44) as usize;
        if size == 0 || size > MAX_CODE {
            continue;
        }
        if control + delta + size <= data.len() {
            push_candidate(data, control + delta, size, control, &mut blocks);
        }
    }

    // Contiguous (or near-contiguous) controls form a run: the code array starts at the 0x1000
    // boundary after the last control, including a one-control record. A control with an explicit
    // offset already staged its code and always breaks the run.
    let mut run_start = 0;
    while run_start < controls.len() {
        if explicit[run_start].is_some() {
            run_start += 1;
            continue;
        }
        let mut run_end = run_start + 1;
        while run_end < controls.len()
            && explicit[run_end].is_none()
            && controls[run_end] < controls[run_end - 1] + CONTROL_SIZE + RUN_GAP
        {
            run_end += 1;
        }
        let run = &controls[run_start..run_end];
        if !run.is_empty() {
            let mut position = (run[run.len() - 1] + CONTROL_SIZE + 0xfff) & !0xfff;
            if position < data.len() {
                for &control in run {
                    let size = read_u32(data, control + 0x44) as usize;
                    if size == 0 || position + size > data.len() {
                        break;
                    }
                    push_candidate(data, position, size, control, &mut blocks);
                    position += (size + 0xff) & !0xff;
                }
            }
        }
        run_start = run_end;
    }

    blocks
}

/// The `HCPS` shader-pack layout: one shared code array at the base named by the header, and every
/// control's code at the previous one rounded up to 0x100.
fn pack_blocks(data: &[u8]) -> Vec<Block> {
    if data.len() < PACK_CONTROL_BASE + 4 {
        return Vec::new();
    }
    let mut controls = Vec::new();
    let mut cursor = 0;
    while let Some(relative) = find(&data[cursor..], &CONTROL_MAGIC) {
        let at = cursor + relative;
        if at + CONTROL_SIZE <= data.len()
            && u32::from_le_bytes([data[at + 4], data[at + 5], data[at + 6], data[at + 7]])
                == CONTROL_ID
        {
            controls.push(at);
        }
        cursor = at + 4;
    }
    let mut blocks = Vec::new();
    pack_blocks_at(data, &controls, &mut blocks);
    blocks
}

fn pack_blocks_at(data: &[u8], controls: &[usize], blocks: &mut Vec<Block>) {
    let code_base = read_u32(data, PACK_CODE_BASE) as usize;
    if code_base == 0 || code_base >= data.len() || controls.is_empty() {
        return;
    }
    let mut position = code_base;
    for &control in controls {
        let size = read_u32(data, control + 0x44) as usize;
        if size == 0 || size > MAX_CODE || position + size > data.len() {
            break;
        }
        push_candidate(data, position, size, control, blocks);
        position += (size + 0xff) & !0xff;
    }
}

fn push_candidate(
    data: &[u8],
    code_offset: usize,
    size: usize,
    control: usize,
    out: &mut Vec<Block>,
) {
    if code_offset + size > data.len() || control + CONTROL_SIZE > data.len() {
        return;
    }
    let code = &data[code_offset..code_offset + size];
    let ctrl = &data[control..control + CONTROL_SIZE];
    let Some(stage) = Stage::from_raw(read_u16(ctrl, 0x56)) else {
        return;
    };
    if !plausible(code, ctrl, stage) {
        return;
    }
    out.push(Block {
        hash: sha1_16(code),
        stage,
        code: code.to_vec(),
        ctrl: ctrl.to_vec(),
        sources: Vec::new(),
    });
}

/// A graphic shader begins with its SPH word: SphType (2 for fragment, 1 otherwise), version 4 and
/// the stage's ShaderType. A misaligned candidate almost never satisfies all three. Compute
/// shaders have no SPH and are admitted unconditionally; the translator rejects a wrong candidate
/// later and it lands in `unresolved.tsv` instead of the cache.
fn plausible(code: &[u8], ctrl: &[u8], stage: Stage) -> bool {
    let Some(shader_type) = stage.sph_type() else {
        return true;
    };
    if code.len() < 0x50 {
        return false;
    }
    let word = read_u32(code, 0);
    let sph_type = if stage == Stage::Fragment { 2 } else { 1 };
    (word & 0x1f) == sph_type
        && ((word >> 5) & 0x1f) == 4
        && ((word >> 10) & 0xf) == shader_type
        && read_u16(ctrl, 0x56) as u32 == stage as u32
}

/// The stage a control record names, when its code agrees with that record.
///
/// Upstream `extract_embedded.py` takes `ctrl[0x56]` as the stage and never checks the code's SPH
/// word. A misaligned candidate is therefore translated under the wrong execution model: the
/// resulting module can carry a fragment instruction such as `gl_FragCoord` inside a vertex
/// entry point, which the driver's compiler may fault on. The census already applies this check
/// while scanning; this entry point lets the orchestrator apply the same rule to the blocks the
/// archive walk installs directly.
pub fn verified_stage(code: &[u8], ctrl: &[u8]) -> Option<Stage> {
    let stage = Stage::from_raw(read_u16(ctrl, 0x56))?;
    plausible(code, ctrl, stage).then_some(stage)
}

fn read_u16(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([data[at], data[at + 1]])
}

fn read_u32(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}

/// `sha1(code)[..16]`, hex. The digest must be SHA-1 to match
/// `runtime-native/src/gfx/nvn/nvn_shaders.cpp`.
pub fn sha1_16(data: &[u8]) -> String {
    let digest = sha1(data);
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Minimal SHA-1 (FIPS 180-1). The workspace has no `sha1` crate and `sha2` is the wrong digest.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut message = Vec::with_capacity(data.len() + 72);
    message.extend_from_slice(data);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in message.chunks_exact(64) {
        let mut w = [0_u32; 80];
        for (index, word) in chunk.chunks_exact(4).enumerate() {
            w[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..80 {
            w[index] = (w[index - 3] ^ w[index - 8] ^ w[index - 14] ^ w[index - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (index, word) in w.iter().enumerate() {
            let (f, k) = match index {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0_u8; 20];
    for (index, word) in h.iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// One RomFS archive the census inventories.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CensusSource {
    /// Stable label written to the manifest provenance column, relative to the RomFS root:
    /// `bf3.ard` for the base archive and `dlc04/bf3_dlc04.ard` for an add-on archive.
    pub label: String,
    pub path: PathBuf,
}

impl CensusSource {
    /// A source labelled by its file name. Used by the single-archive entry points.
    pub fn archive(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let label = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("archive")
            .to_string();
        Self { label, path }
    }
}

/// Identity of one archive in the census stamp. Size and mtime are enough: the archive is
/// multi-GB and the census is invalidated (not reused) whenever either changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceStamp {
    pub label: String,
    pub size: u64,
    pub mtime: u64,
}

/// Persistent census: a stable directory of `code_<hash>.bin`, `ctrl_<hash>.bin` and a
/// `manifest.tsv` in the exact columns `build_cache.py --blocks` reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CensusStamp {
    pub version: u32,
    /// The base archive's size/mtime; kept so a human can read the stamp without the source list.
    pub archive_size: u64,
    pub archive_mtime: u64,
    /// Every archive this census covers, in inventory order. Empty in a stamp written before the
    /// multi-archive inventory, which makes it stale (correctly forcing one rescan).
    #[serde(default)]
    pub sources: Vec<SourceStamp>,
    /// Blocks the manifest currently lists: verified coverage only.
    pub blocks: usize,
    /// Blocks the translator rejected; runtime on-demand work, listed in `unresolved.tsv`.
    pub unresolved: usize,
    pub stages: BTreeMap<String, usize>,
}

#[derive(Clone, Debug)]
pub struct Census {
    pub dir: PathBuf,
    pub summary: ScanSummary,
    pub reused: bool,
}

pub fn stamp_path(dir: &Path) -> PathBuf {
    dir.join("census.json")
}

pub fn manifest_path(dir: &Path) -> PathBuf {
    dir.join("manifest.tsv")
}

/// Blocks the translator rejected, kept out of the manifest so a later run does not retry them
/// forever. They remain runtime on-demand work; this file is the explicit record.
pub fn unresolved_path(dir: &Path) -> PathBuf {
    dir.join("unresolved.tsv")
}

/// Variant collisions between sources: a hash the first source already defines whose control
/// record differs in a later source. The first source's translation is the one the cache can
/// hold (identity is the code hash), so this file exists to keep the choice auditable.
pub fn collisions_path(dir: &Path) -> PathBuf {
    dir.join("collisions.tsv")
}

fn archive_mtime(metadata: &fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn source_identity(source: &CensusSource) -> Result<SourceStamp, String> {
    let metadata = fs::metadata(&source.path)
        .map_err(|error| format!("cannot stat {}: {error}", source.path.display()))?;
    Ok(SourceStamp {
        label: source.label.clone(),
        size: metadata.len(),
        mtime: archive_mtime(&metadata),
    })
}

/// The archives the served RomFS carries: the profile archive plus each `<root>/dlc*/` directory's
/// add-on archive. The runtime opens these as `rom /dlc<NN>/bf3_dlc<NN>.ard` (the runtime log
/// shows exactly that), so the base RomFS root, not the `[aoc]` mount, is the layout to inventory.
///
/// The add-on name must be the base archive's stem plus `_` (`bf3` → `bf3_dlc01.ard`); nothing is
/// guessed from a title id and no archive is copied or re-extracted. A RomFS without add-on
/// directories yields the base archive alone.
pub fn sources_for_base_archive(base: &Path) -> Vec<CensusSource> {
    let mut sources = vec![CensusSource::archive(base)];
    let Some(root) = base.parent() else {
        return sources;
    };
    let Some(stem) = base.file_stem().and_then(|name| name.to_str()) else {
        return sources;
    };
    let prefix = format!("{stem}_");
    let mut addons: Vec<CensusSource> = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return sources;
    };
    for entry in entries.flatten() {
        let directory = entry.file_name().to_string_lossy().into_owned();
        if !directory.starts_with("dlc") || !entry.path().is_dir() {
            continue;
        }
        let Ok(files) = fs::read_dir(entry.path()) else {
            continue;
        };
        for file in files.flatten() {
            let name = file.file_name().to_string_lossy().into_owned();
            let Some(archive_stem) = name.strip_suffix(".ard") else {
                continue;
            };
            if !archive_stem.starts_with(&prefix) {
                continue;
            }
            let path = file.path();
            if !path.is_file() {
                continue;
            }
            addons.push(CensusSource {
                label: format!("{directory}/{name}"),
                path,
            });
        }
    }
    addons.sort_by(|left, right| left.path.cmp(&right.path));
    for addon in addons {
        if sources
            .iter()
            .any(|known| same_file(&known.path, &addon.path))
        {
            continue;
        }
        sources.push(addon);
    }
    sources
}

/// Resolve the XB1 RomFS shader sources.
///
/// XB1 DE has no single `.ard` archive: the static shader data lives in the `HCPS` `.wishp`
/// packs, in `xbc1`-wrapped map/model payloads (`.wismt`, `.wimdo`, `.wismda`, `.wismhd`,
/// `.wilay`) and in an `NDSR` `.pck` when the dump carries one. Every file is read in place;
/// nothing is copied, extracted or written beside the RomFS.
pub fn sources_for_xb1(romfs: &Path) -> Result<Vec<CensusSource>, String> {
    if !romfs.is_dir() {
        return Err(format!(
            "the XB1 RomFS root {} does not exist",
            romfs.display()
        ));
    }
    let mut sources = Vec::new();
    let mut stack = vec![romfs.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|error| format!("cannot read {}: {error}", dir.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(path);
                continue;
            }
            if !file_type.is_file() || !is_xb1_shader_source(&path) {
                continue;
            }
            let label = path
                .strip_prefix(romfs)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            sources.push(CensusSource { label, path });
        }
    }
    sources.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(sources)
}

/// Whether an XB1 RomFS file is a container this scanner can inventory. `.pck` is normally the
/// audio bank (`AKPKX`); only an `NDSR` shader pack or the literal `ndsr.pck` qualifies.
fn is_xb1_shader_source(path: &Path) -> bool {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match extension.as_str() {
        "wishp" | "wismt" | "wimdo" | "wismda" | "wismhd" | "wilay" => true,
        "pck" => {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("ndsr.pck"))
                || file_starts_with(path, NDSR_MAGIC)
                || file_starts_with(path, XBC1)
        }
        _ => false,
    }
}

/// Read the first four bytes without keeping the file open.
fn file_starts_with(path: &Path, magic: &[u8; 4]) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut header = [0_u8; 4];
    file.read_exact(&mut header).is_ok() && &header == magic
}

/// Opt-in switch for the full XB1 RomFS inventory. The default Setup pass reads the global
/// `.wishp` packs and an `NDSR` pack only: the per-model/map carriers duplicate the same blocks
/// (thousands of control collisions) and cost a ten-minute first scan on the retail image.
pub const XB1_FULL_CENSUS_ENV: &str = "XC2_XB1_FULL_SHADER_CENSUS";

/// The XB1 source set the Setup pass and its resume gate use. `XC2_XB1_FULL_SHADER_CENSUS=1`
/// switches from the global packs to every named carrier ([`sources_for_xb1`]).
pub fn sources_for_xb1_setup(romfs: &Path) -> Result<Vec<CensusSource>, String> {
    let mut sources = sources_for_xb1(romfs)?;
    if std::env::var_os(XB1_FULL_CENSUS_ENV).is_none() {
        sources.retain(|source| is_global_pack(&source.path));
    }
    Ok(sources)
}

/// A global shader pack: the `.wishp` set or an `NDSR` pack. Per-model and per-map carriers are
/// opened only by the full inventory.
fn is_global_pack(path: &Path) -> bool {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    extension == "wishp" || (extension == "pck" && is_xb1_shader_source(path))
}

/// Resolve the base profile archive for `game` and inventory its served DLC archives.
pub fn sources_for(
    game: crate::game::GameKind,
    install_root: &Path,
) -> Result<Vec<CensusSource>, String> {
    let layout = super::archive_shaders::ArchiveShaderLayout::resolve_for(game, install_root)?;
    if game == crate::game::GameKind::Xc1 {
        return sources_for_xb1_setup(&layout.install_root.join("romfs"));
    }
    Ok(sources_for_base_archive(&layout.archive))
}

/// Whether two paths name the same file (a symlink or a hard link must not double-count a source).
#[cfg(unix)]
fn same_file(left: &Path, right: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(left), fs::metadata(right)) {
        (Ok(left), Ok(right)) => left.dev() == right.dev() && left.ino() == right.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_file(left: &Path, right: &Path) -> bool {
    fs::canonicalize(left).ok() == fs::canonicalize(right).ok()
}

fn read_stamp(path: &Path) -> Option<CensusStamp> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn stamp_matches(dir: &Path, sources: &[SourceStamp]) -> bool {
    let Some(stamp) = read_stamp(&stamp_path(dir)) else {
        return false;
    };
    stamp.version == CENSUS_VERSION
        && !sources.is_empty()
        && stamp.sources == sources
        && manifest_path(dir).is_file()
}

/// True when `dir` already holds a census for exactly this archive and the current layout version.
/// Cheap (one `stat` + a small JSON read); used by the Setup resume gate so a stale or missing
/// census forces one shaders run instead of being silently skipped.
pub fn is_current(archive: &Path, dir: &Path) -> bool {
    is_current_sources(&[CensusSource::archive(archive)], dir)
}

/// Multi-archive form of [`is_current`]: every source's size and mtime and the layout version must
/// match. Adding, removing or replacing any DLC archive therefore forces a rescan.
pub fn is_current_sources(sources: &[CensusSource], dir: &Path) -> bool {
    let Ok(identities) = sources
        .iter()
        .map(source_identity)
        .collect::<Result<Vec<_>, _>>()
    else {
        return false;
    };
    stamp_matches(dir, &identities)
}

/// Scan one archive into `dir`, reusing a previous census when the archive identity and version
/// match. Deterministic: `manifest.tsv` is sorted by hash and it is only rewritten on a miss.
pub fn ensure_census(archive: &Path, dir: &Path) -> Result<Census, String> {
    ensure_census_sources(&[CensusSource::archive(archive)], dir)
}

/// Scan every source into one combined census directory.
///
/// Blocks are merged by `sha1(code)[..16]`, the runtime identity, so a block present in the base
/// archive and in an add-on archive is staged (and translated) once. The first source in inventory
/// order (base, then add-on archives sorted by path) defines the translation; a later source with
/// the same code and a different control record is recorded in `collisions.tsv` rather than
/// silently replacing it.
pub fn ensure_census_sources(sources: &[CensusSource], dir: &Path) -> Result<Census, String> {
    if sources.is_empty() {
        return Err("the census needs at least one archive".into());
    }
    fs::create_dir_all(dir).map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    let identities = sources
        .iter()
        .map(source_identity)
        .collect::<Result<Vec<_>, _>>()?;
    if stamp_matches(dir, &identities) {
        let stamp = read_stamp(&stamp_path(dir)).expect("stamp_matches read the stamp");
        return Ok(Census {
            dir: dir.to_path_buf(),
            summary: ScanSummary {
                blocks: stamp.blocks,
                stages: stamp.stages,
                ..ScanSummary::default()
            },
            reused: true,
        });
    }

    let (blocks, summary) = scan_sources(sources)?;
    write_blocks(dir, &blocks)?;
    write_collisions(dir, &summary.collisions)?;
    // A new manifest describes these archives, so an older rejection list must not keep a block
    // out of the retry set forever.
    let _ = fs::remove_file(unresolved_path(dir));
    write_stamp(dir, &identities, summary.blocks, 0, &summary.stages)?;
    Ok(Census {
        dir: dir.to_path_buf(),
        summary,
        reused: false,
    })
}

fn write_stamp(
    dir: &Path,
    sources: &[SourceStamp],
    blocks: usize,
    unresolved: usize,
    stages: &BTreeMap<String, usize>,
) -> Result<(), String> {
    let stamp = CensusStamp {
        version: CENSUS_VERSION,
        archive_size: sources.first().map(|source| source.size).unwrap_or(0),
        archive_mtime: sources.first().map(|source| source.mtime).unwrap_or(0),
        sources: sources.to_vec(),
        blocks,
        unresolved,
        stages: stages.clone(),
    };
    let text = serde_json::to_string_pretty(&stamp)
        .map_err(|error| format!("cannot serialize the census stamp: {error}"))?;
    fs::write(stamp_path(dir), text)
        .map_err(|error| format!("cannot write the census stamp: {error}"))
}

fn write_collisions(dir: &Path, collisions: &[Collision]) -> Result<(), String> {
    let path = collisions_path(dir);
    if collisions.is_empty() {
        let _ = fs::remove_file(path);
        return Ok(());
    }
    let temporary = dir.join("collisions.tsv.tmp");
    let mut text = String::from("code_sha1_16\tstage\tkept\tdropped\n");
    for collision in collisions {
        text.push_str(&format!(
            "{}\t{}\t{}\t{}\n",
            collision.hash,
            collision.stage.name(),
            collision.kept,
            collision.dropped
        ));
    }
    fs::write(&temporary, text)
        .map_err(|error| format!("cannot write {}: {error}", temporary.display()))?;
    fs::rename(&temporary, &path)
        .map_err(|error| format!("cannot replace {}: {error}", path.display()))
}

fn write_blocks(dir: &Path, blocks: &[Block]) -> Result<(), String> {
    let manifest = manifest_path(dir);
    let temporary = dir.join("manifest.tsv.tmp");
    let mut out = File::create(&temporary)
        .map_err(|error| format!("cannot create {}: {error}", temporary.display()))?;
    writeln!(
        out,
        "id\tstage\tcode_off\tcode_size\tctrl_off\tctrl_size\tprogram_start\tprogram_bytes\tconst_off\tconst_size\tcode_sha1_16\tcode_file\tctrl_file\tsources"
    )
    .map_err(|error| error.to_string())?;
    for block in blocks {
        let code_file = format!("code_{}.bin", block.hash);
        let ctrl_file = format!("ctrl_{}.bin", block.hash);
        let code_path = dir.join(&code_file);
        if !code_path.is_file() {
            fs::write(&code_path, &block.code)
                .map_err(|error| format!("cannot write {}: {error}", code_path.display()))?;
        }
        let ctrl_path = dir.join(&ctrl_file);
        if !ctrl_path.is_file() {
            fs::write(&ctrl_path, &block.ctrl)
                .map_err(|error| format!("cannot write {}: {error}", ctrl_path.display()))?;
        }
        let program_bytes = read_u32(&block.ctrl, 0x38);
        let const_size = read_u32(&block.ctrl, 0x3c);
        let const_off = read_u32(&block.ctrl, 0x40);
        writeln!(
            out,
            "run_{hash}\t{stage}\t0x0\t{size:#x}\t0x0\t0xd8\t0x0\t{program:#x}\t{const_off:#x}\t{const_size:#x}\t{hash}\t{code}\t{ctrlfile}\t{sources}",
            hash = block.hash,
            stage = block.stage.name(),
            size = block.code.len(),
            program = program_bytes,
            const_off = const_off,
            const_size = const_size,
            code = code_file,
            ctrlfile = ctrl_file,
            sources = block.sources.join(","),
        )
        .map_err(|error| error.to_string())?;
    }
    out.flush().map_err(|error| error.to_string())?;
    drop(out);
    fs::rename(&temporary, &manifest)
        .map_err(|error| format!("cannot replace {}: {error}", manifest.display()))?;
    Ok(())
}

/// The hashes the manifest lists, in manifest order.
fn manifest_hashes(dir: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(manifest_path(dir)) else {
        return Vec::new();
    };
    let mut lines = text.lines();
    let Some(header) = lines.next() else {
        return Vec::new();
    };
    let columns: Vec<&str> = header.split('\t').collect();
    let Some(at) = columns.iter().position(|column| *column == "code_sha1_16") else {
        return Vec::new();
    };
    lines
        .filter(|line| !line.is_empty())
        .filter_map(|line| line.split('\t').nth(at))
        .map(str::to_string)
        .collect()
}

/// Hashes moved out of the manifest after the translator rejected them. They are no longer Setup
/// work: the runtime translates them on demand, and a bump of [`CENSUS_VERSION`] retries them.
fn unresolved_hashes(dir: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(unresolved_path(dir)) else {
        return Vec::new();
    };
    text.lines()
        .skip(1)
        .filter_map(|line| line.split('\t').next())
        .filter(|hash| !hash.is_empty())
        .map(str::to_string)
        .collect()
}

/// Hashes in the census whose `.spv` the cache does not have yet, excluding the ones the harness
/// already rejected. Empty means the cache covers every block Setup can produce.
pub fn pending(dir: &Path, cache: &Path) -> Vec<String> {
    let rejected = unresolved_hashes(dir);
    manifest_hashes(dir)
        .into_iter()
        .filter(|hash| !rejected.contains(hash))
        .filter(|hash| !cache.join(format!("{hash}.spv")).is_file())
        .collect()
}

/// Number of distinct blocks the manifest currently describes.
pub fn count(dir: &Path) -> usize {
    manifest_hashes(dir).len()
}

/// Move the blocks the translator could not produce out of the manifest and record them in
/// `unresolved.tsv`. Returns the moved hashes.
///
/// The manifest then describes **verified** coverage only: every row has a `.spv`, so the Setup
/// resume gate stops retrying a candidate the harness rejected. The unresolved rows stay visible
/// as runtime on-demand work instead of being silently claimed.
pub fn prune_unverified(dir: &Path, cache: &Path) -> Result<Vec<String>, String> {
    let text = fs::read_to_string(manifest_path(dir))
        .map_err(|error| format!("cannot read the census manifest: {error}"))?;
    let mut lines = text.lines();
    let Some(header) = lines.next() else {
        return Ok(Vec::new());
    };
    let columns: Vec<&str> = header.split('\t').collect();
    let Some(hash_at) = columns.iter().position(|column| *column == "code_sha1_16") else {
        return Err("the census manifest has no code_sha1_16 column".into());
    };

    let already = unresolved_hashes(dir);
    let mut verified = vec![header.to_string()];
    let mut unresolved = vec!["code_sha1_16\tstage".to_string()];
    let mut moved = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some(hash) = line.split('\t').nth(hash_at) else {
            continue;
        };
        if cache.join(format!("{hash}.spv")).is_file() {
            verified.push(line.to_string());
        } else {
            let stage = line.split('\t').nth(1).unwrap_or("unknown");
            unresolved.push(format!("{hash}\t{stage}"));
            if !already.iter().any(|old| old == hash) {
                moved.push(hash.to_string());
            }
        }
    }
    if moved.is_empty() && unresolved.len() == 1 {
        return Ok(moved);
    }

    let temporary = dir.join("manifest.tsv.tmp");
    fs::write(&temporary, verified.join("\n") + "\n")
        .map_err(|error| format!("cannot write {}: {error}", temporary.display()))?;
    fs::rename(&temporary, manifest_path(dir))
        .map_err(|error| format!("cannot replace the census manifest: {error}"))?;
    fs::write(unresolved_path(dir), unresolved.join("\n") + "\n")
        .map_err(|error| format!("cannot write the unresolved list: {error}"))?;

    // Update the stamp to record what this census now covers.
    if let Some(stamp) = read_stamp(&stamp_path(dir)) {
        let _ = write_stamp(
            dir,
            &stamp.sources,
            verified.len().saturating_sub(1),
            unresolved.len().saturating_sub(1),
            &stamp.stages,
        );
    }
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::ZlibEncoder;
    use flate2::Compression;

    fn control(stage: u16, size: u32) -> Vec<u8> {
        let mut ctrl = vec![0_u8; CONTROL_SIZE];
        ctrl[0..4].copy_from_slice(&CONTROL_MAGIC);
        ctrl[4..8].copy_from_slice(&CONTROL_ID.to_le_bytes());
        ctrl[0x44..0x48].copy_from_slice(&size.to_le_bytes());
        ctrl[0x56..0x58].copy_from_slice(&stage.to_le_bytes());
        ctrl
    }

    /// A valid graphic SPH for the stage (compute has no SPH).
    fn sph(stage: u16) -> [u8; 4] {
        let (sph_type, shader_type) = match stage {
            1 => (2u32, 5u32),
            2 => (1, 4),
            3 => (1, 2),
            4 => (1, 3),
            _ => (1, 1),
        };
        let word = sph_type | (4 << 5) | (shader_type << 10);
        word.to_le_bytes()
    }

    /// Build one inline payload: a contiguous control run at the start, then the 0x1000-aligned
    /// code array, each code padded to 0x100.
    fn inline_payload(entries: &[(u16, Vec<u8>)]) -> Vec<u8> {
        let controls: Vec<Vec<u8>> = entries
            .iter()
            .map(|(stage, code)| control(*stage, code.len() as u32))
            .collect();
        let control_bytes: Vec<u8> = controls.concat();
        let code_start = (control_bytes.len() + 0xfff) & !0xfff;
        let mut data = vec![0_u8; code_start];
        data[..control_bytes.len()].copy_from_slice(&control_bytes);
        let mut position = code_start;
        for (_, code) in entries {
            if data.len() < position + code.len() {
                data.resize(position + code.len(), 0);
            }
            data[position..position + code.len()].copy_from_slice(code);
            position += (code.len() + 0xff) & !0xff;
        }
        data
    }

    /// Like [`inline_payload`], but with an explicit control record per code (collision fixtures).
    fn payload_with(entries: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
        let control_bytes: Vec<u8> = entries
            .iter()
            .flat_map(|(ctrl, _)| ctrl.iter().copied())
            .collect();
        let code_start = (control_bytes.len() + 0xfff) & !0xfff;
        let mut data = vec![0_u8; code_start];
        data[..control_bytes.len()].copy_from_slice(&control_bytes);
        let mut position = code_start;
        for (_, code) in entries {
            if data.len() < position + code.len() {
                data.resize(position + code.len(), 0);
            }
            data[position..position + code.len()].copy_from_slice(code);
            position += (code.len() + 0xff) & !0xff;
        }
        data
    }

    fn graphic(stage: u16, marker: u8) -> Vec<u8> {
        let mut code = sph(stage).to_vec();
        code.resize(0x60, marker);
        code
    }

    fn xbc1(decoded: &[u8], zstd: bool) -> Vec<u8> {
        let payload = if zstd {
            zstd::stream::encode_all(decoded, 0).unwrap()
        } else {
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(decoded).unwrap();
            encoder.finish().unwrap()
        };
        let mut out = vec![0_u8; XBC1_HEADER];
        out[..4].copy_from_slice(XBC1);
        out[4..8].copy_from_slice(&(if zstd { 3u32 } else { 1 }).to_le_bytes());
        out[8..12].copy_from_slice(&(decoded.len() as u32).to_le_bytes());
        out[12..16].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }

    /// A Firehawk `cmp\0` substream: magic, codec, compressed size, decoded size, payload.
    fn cmp_stream(decoded: &[u8], zstd: bool) -> Vec<u8> {
        let payload = if zstd {
            zstd::stream::encode_all(decoded, 0).unwrap()
        } else {
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(decoded).unwrap();
            encoder.finish().unwrap()
        };
        let mut out = Vec::with_capacity(CMP_HEADER + payload.len());
        out.extend_from_slice(CMP_MAGIC);
        out.extend_from_slice(if zstd { b"zstd" } else { b"zlib" });
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(decoded.len() as u32).to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }

    /// One Firehawk control with the real code distance in its `+0xd8` pair (f0 = 0xe0, f1 = 0),
    /// followed by the code at `0xe0`.
    fn firehawk_payload(stage: u16, code: &[u8]) -> Vec<u8> {
        let mut data = control(stage, code.len() as u32);
        data.extend_from_slice(&0xe0u32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(code);
        data
    }

    /// An ARC/Firehawk record whose `BlShaderArchive` is carried by the given `cmp` stream.
    fn arc_record(cmp: &[u8]) -> Vec<u8> {
        let mut out = b"ARC\0".to_vec();
        out.extend_from_slice(cmp);
        out
    }

    #[test]
    fn sha1_matches_known_vectors() {
        assert_eq!(sha1_16(b""), "da39a3ee5e6b4b0d");
        assert_eq!(sha1_16(b"abc"), "a9993e364706816a");
    }

    #[test]
    fn scans_zlib_and_zstd_records_and_dedups() {
        assert_eq!(&CONTROL_MAGIC, &[0x34, 0x12, 0x76, 0x98]);
        let dir = std::env::temp_dir().join(format!("xc2-census-scan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("bf3.ard");

        let program = inline_payload(&[(0, graphic(0, 1)), (1, graphic(1, 9))]);
        let only_fragment = inline_payload(&[(1, graphic(1, 7))]);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&xbc1(&program, false));
        bytes.extend_from_slice(&xbc1(&only_fragment, true));
        // A second zlib copy of the same program blocks must dedup.
        bytes.extend_from_slice(&xbc1(&program, false));
        fs::write(&archive, &bytes).unwrap();

        let (blocks, summary) = scan_archive(&archive).unwrap();
        assert_eq!(summary.xbc1_records, 3);
        assert_eq!(summary.decoded, 3);
        assert_eq!(blocks.len(), 3);
        assert_eq!(summary.stages.get("vertex"), Some(&1));
        assert_eq!(summary.stages.get("fragment"), Some(&2));
        assert!(blocks.iter().any(|block| block.stage == Stage::Vertex));
        assert!(blocks.iter().any(|block| block.stage == Stage::Fragment));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn walks_pack_controls_and_rejects_a_wrong_sph() {
        assert_eq!(PACK_MAGIC, b"HCPS");
        let dir = std::env::temp_dir().join(format!("xc2-census-wishp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("bf3.ard");

        // A pack: header, controls at 0x100, one shared code array at 0x400.
        let entries: Vec<(u16, Vec<u8>)> = vec![
            (0, graphic(0, 1)),
            (2, graphic(2, 4)),
            (5, vec![0x86, 0x04, 0x0f, 0x02, 6, 6, 6]),
        ];
        let mut payload = vec![0_u8; 0x400];
        payload[..4].copy_from_slice(PACK_MAGIC);
        payload[PACK_CODE_BASE..PACK_CODE_BASE + 4].copy_from_slice(&0x400u32.to_le_bytes());
        payload[PACK_CONTROL_BASE..PACK_CONTROL_BASE + 4].copy_from_slice(&0x100u32.to_le_bytes());
        let mut position = 0x400;
        for (index, (stage, code)) in entries.iter().enumerate() {
            let at = 0x100 + index * CONTROL_SIZE;
            let ctrl = control(*stage, code.len() as u32);
            payload[at..at + CONTROL_SIZE].copy_from_slice(&ctrl);
            if payload.len() < position + code.len() {
                payload.resize(position + code.len(), 0);
            }
            payload[position..position + code.len()].copy_from_slice(code);
            position += (code.len() + 0xff) & !0xff;
        }
        fs::write(&archive, xbc1(&payload, true)).unwrap();

        let (blocks, summary) = scan_archive(&archive).unwrap();
        assert_eq!(summary.pack_records, 1);
        assert_eq!(summary.wishp_blocks, 3);
        assert_eq!(summary.blocks, 3);
        assert_eq!(summary.stages.get("vertex"), Some(&1));
        assert_eq!(summary.stages.get("geometry"), Some(&1));
        assert_eq!(summary.stages.get("compute"), Some(&1));
        let geometry = blocks
            .iter()
            .find(|block| block.stage == Stage::Geometry)
            .unwrap();
        assert_eq!(geometry.code.len(), 0x60);
        assert_eq!(&geometry.code[..4], &sph(2));

        // A control whose graph code does not carry the stage's SPH is not a block.
        let bogus = inline_payload(&[(0, graphic(0, 1)), (2, vec![0u8; 0x60])]);
        let bogus_archive = dir.join("bogus.ard");
        fs::write(&bogus_archive, xbc1(&bogus, false)).unwrap();
        let (bogus_blocks, _) = scan_archive(&bogus_archive).unwrap();
        assert!(!bogus_blocks
            .iter()
            .any(|block| block.stage == Stage::Geometry));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scans_a_raw_wishp_pack_that_is_not_wrapped_in_xbc1() {
        let dir = std::env::temp_dir().join(format!("xc2-census-raw-pack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let pack = dir.join("shd_menu.wishp");

        let code = graphic(1, 5);
        let mut payload = vec![0_u8; 0x400];
        payload[..4].copy_from_slice(PACK_MAGIC);
        payload[PACK_CODE_BASE..PACK_CODE_BASE + 4].copy_from_slice(&0x400u32.to_le_bytes());
        payload[PACK_CONTROL_BASE..PACK_CONTROL_BASE + 4].copy_from_slice(&0x100u32.to_le_bytes());
        payload[0x100..0x100 + CONTROL_SIZE].copy_from_slice(&control(1, code.len() as u32));
        if payload.len() < 0x400 + code.len() {
            payload.resize(0x400 + code.len(), 0);
        }
        payload[0x400..0x400 + code.len()].copy_from_slice(&code);
        fs::write(&pack, &payload).unwrap();

        let (blocks, summary) = scan_archive(&pack).unwrap();
        assert_eq!(summary.pack_records, 1);
        assert_eq!(summary.wishp_blocks, 1);
        assert_eq!(summary.blocks, 1);
        assert_eq!(blocks[0].stage, Stage::Fragment);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scans_nvn1_hcps_and_slct_containers() {
        let dir = std::env::temp_dir().join(format!("xc2-census-nvn1-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // A Maxwell graphics block: code magic, then the SPH at +0x30 (vertex).
        let mut code = vec![0_u8; 0x80];
        code[..4].copy_from_slice(&[0x78, 0x56, 0x34, 0x12]);
        let sph: u32 = 1 | (4 << 5) | (1 << 10);
        code[0x30..0x34].copy_from_slice(&sph.to_le_bytes());

        // HCPS: code at 0x900, control at 0x100, each control 0x760 bytes with its own length at
        // +0x20 and the code length at +0x704.
        let code_at = 0x900usize;
        let mut pack = vec![0_u8; code_at + code.len()];
        pack[..4].copy_from_slice(PACK_MAGIC);
        pack[0x20..0x24].copy_from_slice(&(code_at as u32).to_le_bytes());
        pack[0x24..0x28].copy_from_slice(&(code.len() as u32).to_le_bytes());
        pack[0x28..0x2c].copy_from_slice(&0x100u32.to_le_bytes());
        pack[0x2c..0x30].copy_from_slice(&0x760u32.to_le_bytes());
        pack[0x100..0x104].copy_from_slice(&CONTROL_MAGIC);
        pack[0x104..0x108].copy_from_slice(&1u32.to_le_bytes());
        pack[0x120..0x124].copy_from_slice(&0x760u32.to_le_bytes());
        pack[0x804..0x808].copy_from_slice(&(code.len() as u32).to_le_bytes());
        pack[code_at..code_at + code.len()].copy_from_slice(&code);
        let hcps = dir.join("shd_nvn1.wishp");
        fs::write(&hcps, &pack).unwrap();
        let (blocks, summary) = scan_archive(&hcps).unwrap();
        assert_eq!(summary.blocks, 1, "{summary:?}");
        assert_eq!(blocks[0].stage, Stage::Vertex);
        assert_eq!(blocks[0].ctrl.len(), NVN1_CONTROL_SIZE);
        assert_eq!(blocks[0].hash, sha1_16(&code));

        // SLCT: the same two tables without the HCPS header, offsets at +40..+56.
        let control_at = 0x48usize;
        let control_size = 0x760usize;
        let code_at = control_at + control_size;
        let mut slct = vec![0_u8; code_at + code.len()];
        slct[..4].copy_from_slice(SLCT_MAGIC);
        slct[40..44].copy_from_slice(&(control_at as u32).to_le_bytes());
        slct[44..48].copy_from_slice(&(control_size as u32).to_le_bytes());
        slct[48..52].copy_from_slice(&(code_at as u32).to_le_bytes());
        slct[52..56].copy_from_slice(&(code.len() as u32).to_le_bytes());
        let c = control_at;
        slct[c..c + 4].copy_from_slice(&CONTROL_MAGIC);
        slct[c + 4..c + 8].copy_from_slice(&1u32.to_le_bytes());
        slct[c + 0x20..c + 0x24].copy_from_slice(&(control_size as u32).to_le_bytes());
        slct[c + 0x704..c + 0x708].copy_from_slice(&(code.len() as u32).to_le_bytes());
        slct[code_at..code_at + code.len()].copy_from_slice(&code);
        let selector = dir.join("main");
        fs::write(&selector, &slct).unwrap();
        let (blocks, summary) = scan_archive(&selector).unwrap();
        assert_eq!(summary.blocks, 1, "{summary:?}");
        assert_eq!(blocks[0].stage, Stage::Vertex);

        // The default Setup pass reads the global packs; the full inventory also opens models.
        assert!(is_global_pack(&hcps));
        assert!(!is_global_pack(Path::new("/romfs/chr/en/en010101.wismt")));
        assert!(is_global_pack(Path::new("/romfs/sound/ndsr.pck")));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn inventories_the_xb1_romfs_sources_and_ignores_the_audio_bank() {
        let root = std::env::temp_dir().join(format!("xc2-census-xb1-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let romfs = root.join("romfs");
        for dir in ["monolib/shader", "map", "chr", "menu", "sound", "eff"] {
            fs::create_dir_all(romfs.join(dir)).unwrap();
        }
        let pack = romfs.join("monolib/shader/shd_menu.wishp");
        let code = graphic(1, 5);
        let mut payload = vec![0_u8; 0x400];
        payload[..4].copy_from_slice(PACK_MAGIC);
        payload[PACK_CODE_BASE..PACK_CODE_BASE + 4].copy_from_slice(&0x400u32.to_le_bytes());
        payload[PACK_CONTROL_BASE..PACK_CONTROL_BASE + 4].copy_from_slice(&0x100u32.to_le_bytes());
        payload[0x100..0x100 + CONTROL_SIZE].copy_from_slice(&control(1, code.len() as u32));
        payload.resize(0x400 + code.len(), 0);
        payload[0x400..0x400 + code.len()].copy_from_slice(&code);
        fs::write(&pack, &payload).unwrap();

        let map_code = graphic(0, 8);
        let map_payload = inline_payload(&[(0, map_code)]);
        fs::write(romfs.join("map/ma0101.wismda"), xbc1(&map_payload, false)).unwrap();
        fs::write(romfs.join("chr/en010101.wismt"), xbc1(&map_payload, true)).unwrap();
        fs::write(romfs.join("chr/en010101.wimdo"), b"DMXM").unwrap();
        fs::write(romfs.join("menu/menu.wilay"), b"LAHD").unwrap();
        fs::write(romfs.join("map/ma0101.wismhd"), b"DMSM").unwrap();
        fs::write(romfs.join("sound/en.pck"), b"AKPKX").unwrap();
        fs::write(romfs.join("eff/unrelated.bin"), b"\0\0\0\0").unwrap();

        let sources = sources_for_xb1(&romfs).unwrap();
        let labels: Vec<&str> = sources.iter().map(|source| source.label.as_str()).collect();
        assert!(labels.contains(&"monolib/shader/shd_menu.wishp"));
        assert!(labels.contains(&"map/ma0101.wismda"));
        assert!(labels.contains(&"chr/en010101.wismt"));
        assert!(labels.contains(&"chr/en010101.wimdo"));
        assert!(labels.contains(&"menu/menu.wilay"));
        assert!(labels.contains(&"map/ma0101.wismhd"));
        assert!(!labels.contains(&"sound/en.pck"));
        assert!(!labels.contains(&"eff/unrelated.bin"));

        let (blocks, summary) = scan_sources(&sources).unwrap();
        assert_eq!(summary.pack_records, 1);
        assert!(summary.blocks >= 2, "{summary:?}");
        assert!(blocks.iter().any(|block| block.stage == Stage::Fragment));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reads_an_arc_control_code_delta_and_ignores_the_next_control_distance() {
        let dir = std::env::temp_dir().join(format!("xc2-census-arc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("bf3.ard");

        let code = graphic(0, 3);
        let mut ctrl = control(0, code.len() as u32);
        ctrl[CONTROL_CODE_DELTA..CONTROL_CODE_DELTA + 4].copy_from_slice(&0xe0u32.to_le_bytes());
        let mut payload = vec![0_u8; 0xe0 + code.len()];
        payload[..CONTROL_SIZE].copy_from_slice(&ctrl);
        payload[0xe0..0xe0 + code.len()].copy_from_slice(&code);
        fs::write(&archive, xbc1(&payload, true)).unwrap();

        let (blocks, summary) = scan_archive(&archive).unwrap();
        assert_eq!(summary.blocks, 1);
        assert_eq!(blocks[0].stage, Stage::Vertex);
        assert_eq!(&blocks[0].code, &code);

        // 0xd8 is the next-control distance, never a code offset.
        let mut plain = control(0, code.len() as u32);
        plain[CONTROL_CODE_DELTA..CONTROL_CODE_DELTA + 4].copy_from_slice(&0xd8u32.to_le_bytes());
        let mut payload = vec![0_u8; 0xe0 + code.len()];
        payload[..CONTROL_SIZE].copy_from_slice(&plain);
        payload[0xe0..0xe0 + code.len()].copy_from_slice(&code);
        let plain_archive = dir.join("plain.ard");
        fs::write(&plain_archive, xbc1(&payload, true)).unwrap();
        let (plain_blocks, _) = scan_archive(&plain_archive).unwrap();
        assert!(plain_blocks.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scans_arc_cmp_zlib_and_zstd_substreams() {
        for zstd in [false, true] {
            let dir = std::env::temp_dir().join(format!(
                "xc2-census-cmp-{}-{}",
                if zstd { "zstd" } else { "zlib" },
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let archive = dir.join("bf3.ard");

            let code = graphic(1, 0x2a);
            let inner = firehawk_payload(1, &code);
            let record = arc_record(&cmp_stream(&inner, zstd));
            fs::write(&archive, xbc1(&record, false)).unwrap();

            let (blocks, summary) = scan_archive(&archive).unwrap();
            assert_eq!(summary.blocks, 1, "zstd={zstd}");
            assert_eq!(blocks[0].stage, Stage::Fragment, "zstd={zstd}");
            assert_eq!(blocks[0].code, code, "zstd={zstd}");
            assert_eq!(blocks[0].hash, sha1_16(&code), "zstd={zstd}");

            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn ignores_cmp_headers_with_bogus_sizes_and_unknown_codecs() {
        let dir = std::env::temp_dir().join(format!("xc2-census-cmp-bad-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let header = |codec: &[u8; 4], compressed: u32, decoded: u32| {
            let mut cmp = Vec::new();
            cmp.extend_from_slice(CMP_MAGIC);
            cmp.extend_from_slice(codec);
            cmp.extend_from_slice(&compressed.to_le_bytes());
            cmp.extend_from_slice(&decoded.to_le_bytes());
            cmp
        };

        // Compressed size past the end of the record.
        let mut past_end = header(b"zlib", 0xffff_ffff, 0x1000);
        past_end.extend_from_slice(&[0u8; 32]);
        let past_archive = dir.join("past-end.ard");
        fs::write(&past_archive, xbc1(&arc_record(&past_end), false)).unwrap();
        let (blocks, summary) = scan_archive(&past_archive).unwrap();
        assert_eq!(summary.blocks, 0);
        assert!(blocks.is_empty());

        // Decoded size above MAX_DECODED is rejected before any allocation.
        let mut huge = header(b"zstd", 8, u32::MAX);
        huge.extend_from_slice(&[0u8; 8]);
        let huge_archive = dir.join("huge.ard");
        fs::write(&huge_archive, xbc1(&arc_record(&huge), false)).unwrap();
        assert_eq!(scan_archive(&huge_archive).unwrap().0.len(), 0);

        // Zero sizes.
        for (compressed, decoded) in [(0u32, 0x1000u32), (8, 0)] {
            let mut zero = header(b"zlib", compressed, decoded);
            zero.extend_from_slice(&[0u8; 8]);
            let zero_archive = dir.join(format!("zero-{compressed}-{decoded}.ard"));
            fs::write(&zero_archive, xbc1(&arc_record(&zero), false)).unwrap();
            assert_eq!(scan_archive(&zero_archive).unwrap().0.len(), 0);
        }

        // Unknown codec.
        let mut unknown = header(b"junk", 8, 0x1000);
        unknown.extend_from_slice(&[0u8; 8]);
        let unknown_archive = dir.join("unknown.ard");
        fs::write(&unknown_archive, xbc1(&arc_record(&unknown), false)).unwrap();
        assert_eq!(scan_archive(&unknown_archive).unwrap().0.len(), 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignores_a_literal_cmp_marker_that_is_not_a_stream() {
        let dir = std::env::temp_dir().join(format!("xc2-census-cmp-lit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("bf3.ard");

        let code = graphic(0, 7);
        let mut payload = inline_payload(&[(0, code.clone())]);
        // A literal `cmp\0` with a non-codec continuation inside the record padding.
        let at = 0x200;
        payload[at..at + 4].copy_from_slice(CMP_MAGIC);
        payload[at + 4..at + 8].copy_from_slice(b"junk");
        payload[at + 8..at + 12].copy_from_slice(&8u32.to_le_bytes());
        payload[at + 12..at + 16].copy_from_slice(&8u32.to_le_bytes());
        fs::write(&archive, xbc1(&payload, false)).unwrap();

        let (blocks, summary) = scan_archive(&archive).unwrap();
        assert_eq!(summary.blocks, 1);
        assert_eq!(blocks[0].code, code);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prefers_the_firehawk_distance_over_the_arc_delta() {
        let dir = std::env::temp_dir().join(format!("xc2-census-cmp-pref-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("bf3.ard");

        let code = graphic(0, 0x11);
        let wrong = graphic(0, 0x22);
        let mut ctrl = control(0, code.len() as u32);
        // A real-looking `+0x30` delta that must lose to the Firehawk pair.
        ctrl[CONTROL_CODE_DELTA..CONTROL_CODE_DELTA + 4].copy_from_slice(&0x100u32.to_le_bytes());
        let mut payload = ctrl;
        // f0 = 0x170, f1 = 0 -> distance 0x170.
        payload.extend_from_slice(&0x170u32.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        payload.resize(0x170 + code.len(), 0);
        payload[0x100..0x100 + wrong.len()].copy_from_slice(&wrong);
        payload[0x170..0x170 + code.len()].copy_from_slice(&code);
        fs::write(&archive, xbc1(&payload, true)).unwrap();

        let (blocks, summary) = scan_archive(&archive).unwrap();
        assert_eq!(summary.blocks, 1);
        assert_eq!(blocks[0].hash, sha1_16(&code));
        assert_ne!(blocks[0].hash, sha1_16(&wrong));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_ndsr_index_owns_the_payload_and_the_generic_layouts_do_not_run() {
        let first = {
            let mut code = vec![0_u8; 0x60];
            code[..4].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
            code
        };
        let second = {
            let mut code = vec![0_u8; 0x80];
            code[..4].copy_from_slice(&[0xfe, 0xed, 0xfa, 0xce]);
            code
        };
        let mut payload = vec![0_u8; 0x2100];
        payload[..4].copy_from_slice(NDSR_MAGIC);
        // Two compute controls, the NDSR stride (`CONTROL_SIZE + 8`).
        payload[0x1000..0x10d8].copy_from_slice(&control(5, first.len() as u32));
        payload[0x10e0..0x11b8].copy_from_slice(&control(5, second.len() as u32));
        // The v6 `+0xd8` probe would read this pair as a 0xe0 code distance (the next record).
        payload[0x10d8..0x10dc].copy_from_slice(&0xe0u32.to_le_bytes());
        payload[0x10dc..0x10e0].copy_from_slice(&0u32.to_le_bytes());
        // The payload's own index: control, flags, code offset, size << 4.
        payload[0x30..0x34].copy_from_slice(&0x1000u32.to_le_bytes());
        payload[0x38..0x3c].copy_from_slice(&0x200u32.to_le_bytes());
        payload[0x3c..0x40].copy_from_slice(&((first.len() as u32) << 4).to_le_bytes());
        payload[0x40..0x44].copy_from_slice(&0x10e0u32.to_le_bytes());
        payload[0x48..0x4c].copy_from_slice(&0x300u32.to_le_bytes());
        payload[0x4c..0x50].copy_from_slice(&((second.len() as u32) << 4).to_le_bytes());
        payload[0x200..0x200 + first.len()].copy_from_slice(&first);
        payload[0x300..0x300 + second.len()].copy_from_slice(&second);
        // The contiguous-run fallback would start here; these bytes are metadata, not SASS.
        for (index, byte) in payload[0x2000..0x2060].iter_mut().enumerate() {
            *byte = 0x80 | (index as u8 & 0x7f);
        }

        let blocks = payload_blocks(&payload);
        let hashes: Vec<&str> = blocks.iter().map(|block| block.hash.as_str()).collect();
        let first_hash = sha1_16(&first);
        let second_hash = sha1_16(&second);
        assert_eq!(blocks.len(), 2, "the NDSR index names exactly two blocks");
        assert!(hashes.contains(&first_hash.as_str()));
        assert!(hashes.contains(&second_hash.as_str()));
        // Neither the next control record (the old +0xd8 misread) nor the post-run metadata is
        // staged as a compute candidate.
        let next_record = sha1_16(&payload[0x10e0..0x10e0 + first.len()]);
        let metadata = sha1_16(&payload[0x2000..0x2060]);
        assert!(!hashes.contains(&next_record.as_str()));
        assert!(!hashes.contains(&metadata.as_str()));
    }

    #[test]
    fn ensure_census_writes_deterministic_manifest_and_reuses_stamp() {
        let dir = std::env::temp_dir().join(format!("xc2-census-store-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("bf3.ard");
        let payload = inline_payload(&[(0, graphic(0, 5)), (1, graphic(1, 5))]);
        fs::write(&archive, xbc1(&payload, false)).unwrap();

        let census = ensure_census(&archive, &dir.join("census")).unwrap();
        assert!(!census.reused);
        assert_eq!(census.summary.blocks, 2);
        assert!(is_current(&archive, &census.dir));
        let first = fs::read_to_string(manifest_path(&census.dir)).unwrap();
        assert!(first.contains("code_sha1_16"));
        assert!(first.contains("program_bytes"));

        let again = ensure_census(&archive, &dir.join("census")).unwrap();
        assert!(again.reused);
        let second = fs::read_to_string(manifest_path(&census.dir)).unwrap();
        assert_eq!(first, second);

        let cache = dir.join("cache");
        assert_eq!(pending(&census.dir, &cache).len(), 2);
        fs::create_dir_all(&cache).unwrap();
        let hashes = manifest_hashes(&census.dir);
        fs::write(cache.join(format!("{}.spv", hashes[0])), b"spv").unwrap();
        assert_eq!(pending(&census.dir, &cache).len(), 1);

        // Only a block the translator produced stays in the verified manifest, and it stops being
        // pending work from then on.
        let moved = prune_unverified(&census.dir, &cache).unwrap();
        assert_eq!(moved, vec![hashes[1].clone()]);
        assert!(pending(&census.dir, &cache).is_empty());
        let unresolved = fs::read_to_string(unresolved_path(&census.dir)).unwrap();
        assert!(unresolved.contains(&hashes[1]));
        let manifest = fs::read_to_string(manifest_path(&census.dir)).unwrap();
        assert!(!manifest.contains(&hashes[1]));
        assert!(prune_unverified(&census.dir, &cache).unwrap().is_empty());

        // A grown archive invalidates the stamp, and the rescan clears the old rejection list so
        // the blocked hash is retried instead of being skipped forever.
        let mut grown = fs::read(&archive).unwrap();
        grown.push(0);
        fs::write(&archive, &grown).unwrap();
        assert!(!is_current(&archive, &census.dir));
        assert!(ensure_census(&archive, &census.dir).unwrap().summary.blocks >= 2);
        assert!(!unresolved_path(&census.dir).exists());
        assert_eq!(pending(&census.dir, &cache).len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_scan_keeps_the_pair_its_code_verifies_whatever_the_record_order() {
        let root = std::env::temp_dir().join(format!("xc2-census-order-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let archive = root.join("bf3.ard");
        let code = graphic(0, 0x44);
        let valid = control(0, code.len() as u32);
        let mut wrong = control(1, code.len() as u32);
        wrong[0x3c..0x40].copy_from_slice(&0x10u32.to_le_bytes());
        let valid_payload = payload_with(&[(valid.clone(), code.clone())]);
        let wrong_payload = payload_with(&[(wrong, code.clone())]);
        let mut manifests = Vec::new();

        for round in 0..8 {
            let mut bytes = Vec::new();
            if round % 2 == 0 {
                bytes.extend_from_slice(&xbc1(&wrong_payload, false));
                bytes.extend_from_slice(&xbc1(&valid_payload, true));
            } else {
                bytes.extend_from_slice(&xbc1(&valid_payload, true));
                bytes.extend_from_slice(&xbc1(&wrong_payload, false));
            }
            fs::write(&archive, &bytes).unwrap();

            let (blocks, summary) = scan_archive(&archive).unwrap();
            assert_eq!(summary.blocks, 1, "round {round}");
            assert_eq!(summary.stages.get("vertex"), Some(&1), "round {round}");
            assert_eq!(blocks[0].hash, sha1_16(&code), "round {round}");
            assert_eq!(blocks[0].stage, Stage::Vertex, "round {round}");
            assert_eq!(blocks[0].ctrl, valid, "round {round}");

            let census = ensure_census(&archive, &root.join(format!("census-{round}"))).unwrap();
            assert_eq!(census.summary.blocks, 1, "round {round}");
            manifests.push(fs::read_to_string(manifest_path(&census.dir)).unwrap());
        }

        for manifest in &manifests[1..] {
            assert_eq!(manifest, &manifests[0]);
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn combined_sources_merge_by_hash_and_track_every_archive() {
        let root = std::env::temp_dir().join(format!("xc2-census-sources-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let romfs = root.join("romfs");
        let dlc02 = romfs.join("dlc02");
        fs::create_dir_all(&dlc02).unwrap();

        let shared = graphic(0, 7);
        let base_only = graphic(1, 8);
        let dlc_only = graphic(2, 9);
        let base = romfs.join("bf3.ard");
        fs::write(
            &base,
            xbc1(
                &inline_payload(&[(0, shared.clone()), (1, base_only.clone())]),
                false,
            ),
        )
        .unwrap();
        let addon = dlc02.join("bf3_dlc02.ard");
        fs::write(
            &addon,
            xbc1(
                &inline_payload(&[(0, shared.clone()), (2, dlc_only.clone())]),
                true,
            ),
        )
        .unwrap();

        let sources = sources_for_base_archive(&base);
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].label, "bf3.ard");
        assert_eq!(sources[1].label, "dlc02/bf3_dlc02.ard");

        let dir = root.join("census");
        let census = ensure_census_sources(&sources, &dir).unwrap();
        assert!(!census.reused);
        assert_eq!(census.summary.blocks, 3);
        assert_eq!(census.summary.stages.get("fragment"), Some(&1));
        assert_eq!(census.summary.stages.get("geometry"), Some(&1));
        assert_eq!(census.summary.stages.get("vertex"), Some(&1));
        assert!(is_current_sources(&sources, &dir));
        assert!(ensure_census_sources(&sources, &dir).unwrap().reused);

        let manifest = fs::read_to_string(manifest_path(&dir)).unwrap();
        // The shared block is staged once and names both archives; the DLC-only block names one.
        let shared_row = manifest
            .lines()
            .find(|line| line.contains(&sha1_16(&shared)))
            .unwrap();
        assert!(shared_row.ends_with("bf3.ard,dlc02/bf3_dlc02.ard"));
        let dlc_row = manifest
            .lines()
            .find(|line| line.contains(&sha1_16(&dlc_only)))
            .unwrap();
        assert!(dlc_row.ends_with("dlc02/bf3_dlc02.ard"));

        // Adding a DLC archive invalidates the stamp and includes its block on the rescan.
        let dlc03 = romfs.join("dlc03");
        fs::create_dir_all(&dlc03).unwrap();
        let added = graphic(0, 10);
        fs::write(
            dlc03.join("bf3_dlc03.ard"),
            xbc1(&inline_payload(&[(0, added)]), false),
        )
        .unwrap();
        let grown = sources_for_base_archive(&base);
        assert_eq!(grown.len(), 3);
        assert!(!is_current_sources(&grown, &dir));
        let rescan = ensure_census_sources(&grown, &dir).unwrap();
        assert!(!rescan.reused);
        assert_eq!(rescan.summary.blocks, 4);

        // Removing it invalidates again and returns to the two-archive set.
        fs::remove_dir_all(&dlc03).unwrap();
        assert!(!is_current_sources(&sources, &dir));
        let back = ensure_census_sources(&sources, &dir).unwrap();
        assert_eq!(back.summary.blocks, 3);

        // A RomFS without add-on directories inventories the base archive alone.
        let plain = romfs.join("dlc-empty");
        fs::create_dir_all(&plain).unwrap();
        let no_dlc = sources_for_base_archive(&romfs.join("bf3.ard"));
        assert_eq!(no_dlc.len(), 2); // dlc02 is still there; the empty directory adds nothing
        assert!(no_dlc
            .iter()
            .all(|source| source.label != "dlc-empty/bf3.ard"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_control_variant_is_recorded_not_silently_overwritten() {
        let root =
            std::env::temp_dir().join(format!("xc2-census-collision-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let romfs = root.join("romfs");
        let dlc01 = romfs.join("dlc01");
        fs::create_dir_all(&dlc01).unwrap();

        let code = graphic(0, 0x21);
        let mut variant = control(0, code.len() as u32);
        variant[0x3c..0x40].copy_from_slice(&0x20u32.to_le_bytes());
        let base = romfs.join("bf3.ard");
        fs::write(
            &base,
            xbc1(
                &payload_with(&[(control(0, code.len() as u32), code.clone())]),
                false,
            ),
        )
        .unwrap();
        fs::write(
            dlc01.join("bf3_dlc01.ard"),
            xbc1(&payload_with(&[(variant, code.clone())]), false),
        )
        .unwrap();

        let sources = sources_for_base_archive(&base);
        let dir = root.join("census");
        let census = ensure_census_sources(&sources, &dir).unwrap();
        assert_eq!(census.summary.blocks, 1);
        assert_eq!(census.summary.collisions.len(), 1);
        let collision = &census.summary.collisions[0];
        assert_eq!(collision.hash, sha1_16(&code));
        assert_eq!(collision.kept, "bf3.ard");
        assert_eq!(collision.dropped, "dlc01/bf3_dlc01.ard");

        let collisions = fs::read_to_string(collisions_path(&dir)).unwrap();
        assert!(collisions.contains(&sha1_16(&code)));
        assert!(collisions.contains("kept"));
        // The base control record is the one staged.
        let kept = fs::read(dir.join(format!("ctrl_{}.bin", sha1_16(&code)))).unwrap();
        assert_eq!(kept, control(0, code.len() as u32));

        let _ = fs::remove_dir_all(&root);
    }

    // ---- intra-archive control-variant inventory ----------------------------------------------------------
    //
    // `scan_archive` keeps one block per `sha1(code)[..16]` *before* `scan_sources` compares sources, so a second
    // control record for the same code inside one archive is dropped without a trace. These helpers re-walk an
    // archive and keep every occurrence, so the discarded variants can be counted and grouped by the control fields
    // that actually change what the translator sees. Test-only: the production path stays untouched.

    #[derive(Clone, Debug)]
    struct Occurrence {
        source: String,
        ctrl: Vec<u8>,
    }

    #[derive(Clone, Debug)]
    struct HashGroup {
        code: Vec<u8>,
        stage: Stage,
        occurrences: Vec<Occurrence>,
    }

    /// The semantic fields `read_control` / the harness read out of a control record. Two control records with the
    /// same signature translate the same even when their other bytes differ (the per-copy hash at +0x20..+0x2f is
    /// the obvious one). Everything else that differs is reported separately as an unknown/ignored delta.
    fn control_signature(ctrl: &[u8]) -> String {
        if ctrl.len() < 0xd8 {
            return "short".into();
        }
        let u32_at = |at: usize| read_u32(ctrl, at);
        let u16_at = |at: usize| read_u16(ctrl, at);
        if u32_at(0) == u32::from_le_bytes(CONTROL_MAGIC) && u32_at(4) == 201 {
            let stage = u16_at(0x56);
            let local = if stage == 5 {
                format!("{},{},{}", u32_at(0x58), u32_at(0x5c), u32_at(0x60))
            } else if stage == 3 {
                format!(
                    "tcs:{:#x},{:#x},{:#x}",
                    u32_at(0x58),
                    u32_at(0x5c),
                    u32_at(0x64)
                )
            } else if stage == 4 {
                format!(
                    "tes:{:#x},{:#x},{:#x}",
                    u32_at(0x58),
                    u32_at(0x5c),
                    u32_at(0x64)
                )
            } else if stage == 2 {
                format!("gs:{:#x}", u32_at(0x58))
            } else {
                "gfx".into()
            };
            format!(
                "nvn2;stage={stage};prog={:#x};const={:#x}/{:#x};code={:#x};shared={:#x};local={local};c0=u{}s{}t{}i{}p{}t{}",
                u32_at(0x38),
                u32_at(0x3c),
                u32_at(0x40),
                u32_at(0x44),
                u32_at(0x50),
                ctrl[0xb1],
                ctrl[0xb2],
                ctrl[0xb3],
                ctrl[0xb6],
                ctrl[0xa9],
                u16_at(0xba)
            )
        } else {
            format!(
                "nvn1;prog={:#x};const={:#x}/{:#x};code={:#x};start={:#x};local={},{},{};shared={:#x}",
                u32_at(0x6f8),
                u32_at(0x6fc),
                u32_at(0x700),
                u32_at(0x704),
                u32_at(0x708),
                u32_at(0x748),
                u32_at(0x74c),
                u32_at(0x750),
                u32_at(0x754)
            )
        }
    }

    /// Byte offsets where two control records of the same code differ (capped, for the summary).
    fn differing_offsets(a: &[u8], b: &[u8]) -> Vec<usize> {
        let len = a.len().min(b.len());
        let mut out: Vec<usize> = (0..len).filter(|&i| a[i] != b[i]).collect();
        if a.len() != b.len() {
            out.push(len); // length mismatch marker
        }
        out
    }

    /// A full archive walk that keeps every occurrence of every code hash (no identity dedup).
    fn scan_archive_occurrences(
        archive: &Path,
        label: &str,
        groups: &mut BTreeMap<String, HashGroup>,
        summary: &mut ScanSummary,
    ) -> Result<(), String> {
        let mut file = File::open(archive)
            .map_err(|error| format!("cannot open {}: {error}", archive.display()))?;
        let archive_len = file
            .metadata()
            .map_err(|error| format!("cannot stat {}: {error}", archive.display()))?
            .len();
        for offset in scan_offsets(&mut file)? {
            summary.xbc1_records += 1;
            let Some(decoded) = decode_record(&mut file, offset, archive_len) else {
                summary.bad_record += 1;
                continue;
            };
            summary.decoded += 1;
            if decoded.starts_with(PACK_MAGIC) {
                summary.pack_records += 1;
                summary.wishp_blocks += pack_blocks(&decoded).len();
            }
            for block in scan_buffer(&decoded, 1) {
                let entry = groups
                    .entry(block.hash.clone())
                    .or_insert_with(|| HashGroup {
                        code: block.code.clone(),
                        stage: block.stage,
                        occurrences: Vec::new(),
                    });
                // Identity must only merge identical code (the production code fails hard otherwise).
                assert_eq!(
                    entry.code, block.code,
                    "sha1 identity collision for {}",
                    block.hash
                );
                assert_eq!(
                    entry.stage, block.stage,
                    "stage collision for {}",
                    block.hash
                );
                entry.occurrences.push(Occurrence {
                    source: label.to_string(),
                    ctrl: block.ctrl,
                });
            }
        }
        summary.blocks = groups.len();
        Ok(())
    }

    #[test]
    fn intra_archive_control_variants_are_counted_not_dropped() {
        // Two records inside ONE archive: the same code, two control records whose constant-data window differs.
        // The production `scan_archive` keeps one row; the diagnostic walk keeps both occurrences.
        let root = std::env::temp_dir().join(format!("xc2-census-intra-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let archive = root.join("bf3.ard");

        let code = graphic(0, 0x31);
        let mut variant = control(0, code.len() as u32);
        variant[0x3c..0x40].copy_from_slice(&0x10u32.to_le_bytes());
        variant[0x40..0x44].copy_from_slice(&0x50u32.to_le_bytes());
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&xbc1(
            &payload_with(&[(control(0, code.len() as u32), code.clone())]),
            false,
        ));
        bytes.extend_from_slice(&xbc1(
            &payload_with(&[(variant.clone(), code.clone())]),
            true,
        ));
        fs::write(&archive, &bytes).unwrap();

        // The production walk collapses both to one block.
        let (deduped, _) = scan_archive(&archive).unwrap();
        assert_eq!(deduped.len(), 1);

        let mut groups = BTreeMap::new();
        let mut summary = ScanSummary::default();
        scan_archive_occurrences(&archive, "bf3.ard", &mut groups, &mut summary).unwrap();
        assert_eq!(groups.len(), 1, "one code hash");
        let group = groups.values().next().unwrap();
        assert_eq!(group.occurrences.len(), 2, "both control records are kept");
        assert_ne!(group.occurrences[0].ctrl, group.occurrences[1].ctrl);
        assert_ne!(
            control_signature(&group.occurrences[0].ctrl),
            control_signature(&group.occurrences[1].ctrl),
            "the variant changes a field the translator reads"
        );
        assert_eq!(
            differing_offsets(&group.occurrences[0].ctrl, &group.occurrences[1].ctrl),
            vec![0x3c, 0x40]
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Developer harness: scan every real archive WITHOUT per-archive dedup and write the variant inventory.
    /// Ignored by default so `cargo test` stays hermetic; only the explicit env variable starts the multi-GB read.
    #[test]
    #[ignore = "reads the player archives; set XC2_SHADER_VARIANT_INSTALL and XC2_SHADER_VARIANT_OUT"]
    fn inventories_real_control_variants_when_provided() {
        let install = std::env::var("XC2_SHADER_VARIANT_INSTALL").expect(
            "set XC2_SHADER_VARIANT_INSTALL to a real install root holding the player archives",
        );
        let out = std::env::var("XC2_SHADER_VARIANT_OUT")
            .expect("set XC2_SHADER_VARIANT_OUT to a writable output directory");
        let out = PathBuf::from(out);
        let _ = fs::remove_dir_all(&out);
        fs::create_dir_all(&out).unwrap();

        let sources = sources_for(crate::game::GameKind::Xc3, Path::new(&install))
            .unwrap_or_else(|error| panic!("cannot resolve census sources: {error}"));
        let mut groups: BTreeMap<String, HashGroup> = BTreeMap::new();
        let mut summary = ScanSummary::default();
        for source in &sources {
            eprintln!("scanning {} ...", source.label);
            scan_archive_occurrences(&source.path, &source.label, &mut groups, &mut summary)
                .unwrap();
        }

        // Global counters.
        let mut occurrences = 0usize;
        let mut hashes_multi_ctrl = 0usize;
        let mut holes_variants = 0usize; // same code, ctrl bytes differ, same semantic signature
        let mut semantic_variants = 0usize; // same code, ctrl bytes differ, semantic signature differs
        let mut byte_hits: BTreeMap<usize, usize> = BTreeMap::new();
        let mut stage_multi: BTreeMap<&str, usize> = BTreeMap::new();
        let mut multi_src = 0usize;

        let mut groups_tsv = String::from(
            "code_sha1_16\tstage\toccurrences\tdistinct_ctrl\tsources\tsemantic_groups\tsemantic_differs\tintra_archive_discarded\n",
        );
        let mut variant_tsv = String::from(
            "code_sha1_16\tstage\tgroup\tsource\tctrl_sha1_16\tconst_off\tconst_size\tlocal_x\tlocal_y\tlocal_z\tshared\tc0\tprogram\tdiff_offsets\tkept\n",
        );

        for (hash, group) in &groups {
            occurrences += group.occurrences.len();
            let mut distinct: Vec<&[u8]> = Vec::new();
            for occ in &group.occurrences {
                if !distinct.contains(&occ.ctrl.as_slice()) {
                    distinct.push(&occ.ctrl);
                }
            }
            let sources_seen: Vec<String> = {
                let mut v: Vec<String> =
                    group.occurrences.iter().map(|o| o.source.clone()).collect();
                v.sort();
                v.dedup();
                v
            };
            if sources_seen.len() > 1 {
                multi_src += 1;
            }
            let mut sigs: Vec<String> = distinct.iter().map(|c| control_signature(c)).collect();
            sigs.sort();
            sigs.dedup();
            let canonical = &group.occurrences[0];
            let has_intra_discard = group
                .occurrences
                .iter()
                .skip(1)
                .any(|occ| occ.source == canonical.source && occ.ctrl != canonical.ctrl);
            let ctrl_differs = distinct.len() > 1;
            if ctrl_differs {
                hashes_multi_ctrl += 1;
                *stage_multi.entry(group.stage.name()).or_insert(0) += 1;
                if sigs.len() > 1 {
                    semantic_variants += 1;
                } else {
                    holes_variants += 1;
                }
            }
            groups_tsv.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                hash,
                group.stage.name(),
                group.occurrences.len(),
                distinct.len(),
                sources_seen.join(","),
                sigs.len(),
                sigs.len() > 1,
                has_intra_discard
            ));

            for (index, occ) in group.occurrences.iter().enumerate() {
                if occ.ctrl == canonical.ctrl {
                    continue;
                }
                for offset in differing_offsets(&canonical.ctrl, &occ.ctrl) {
                    *byte_hits.entry(offset).or_insert(0) += 1;
                }
                let c = &occ.ctrl;
                let u32_at = |at: usize| read_u32(c, at);
                let local = if c.len() >= 0x60
                    && u32_at(0) == u32::from_le_bytes(CONTROL_MAGIC)
                    && u32_at(4) == 201
                {
                    (u32_at(0x58), u32_at(0x5c), u32_at(0x60))
                } else if c.len() >= 0x754 {
                    (u32_at(0x748), u32_at(0x74c), u32_at(0x750))
                } else {
                    (0, 0, 0)
                };
                let (const_off, const_size, shared, c0) = if c.len() >= 0xd8
                    && u32_at(0) == u32::from_le_bytes(CONTROL_MAGIC)
                    && u32_at(4) == 201
                {
                    (
                        u32_at(0x40),
                        u32_at(0x3c),
                        u32_at(0x50),
                        format!(
                            "u{}s{}t{}i{}p{}t{}",
                            c[0xb1],
                            c[0xb2],
                            c[0xb3],
                            c[0xb6],
                            c[0xa9],
                            read_u16(c, 0xba)
                        ),
                    )
                } else if c.len() >= 0x758 {
                    (u32_at(0x700), u32_at(0x6fc), u32_at(0x754), "nvn1".into())
                } else {
                    (0, 0, 0, "short".into())
                };
                let diffs: Vec<String> = differing_offsets(&canonical.ctrl, &occ.ctrl)
                    .into_iter()
                    .map(|o| format!("{o:#x}"))
                    .collect();
                variant_tsv.push_str(&format!(
                    "{}\t{}\t{}\t{}\t{}\t{:#x}\t{:#x}\t{}\t{}\t{}\t{:#x}\t{}\t{:#x}\t{}\t{}\n",
                    hash,
                    group.stage.name(),
                    sigs.iter()
                        .position(|s| *s == control_signature(&occ.ctrl))
                        .unwrap_or(0),
                    occ.source,
                    sha1_16(&occ.ctrl),
                    const_off,
                    const_size,
                    local.0,
                    local.1,
                    local.2,
                    shared,
                    c0,
                    u32_at(if c.len() >= 0xd8 && u32_at(4) == 201 {
                        0x38
                    } else {
                        0x6f8
                    }),
                    diffs.join(","),
                    index == 0
                ));
            }
        }

        fs::write(out.join("variant_groups.tsv"), groups_tsv).unwrap();
        fs::write(out.join("variant_occurrences.tsv"), variant_tsv).unwrap();

        let mut top_offsets: Vec<(usize, usize)> = byte_hits.into_iter().collect();
        top_offsets.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        let mut summary_text = String::new();
        summary_text.push_str(&format!(
            "sources={} distinct_hashes={} occurrences={} hashes_with_multiple_ctrl={} same_semantics={} semantic_difference={} multi_source_hashes={}\n",
            sources.len(),
            groups.len(),
            occurrences,
            hashes_multi_ctrl,
            holes_variants,
            semantic_variants,
            multi_src
        ));
        summary_text.push_str("multi_ctrl_by_stage:");
        for (stage, count) in &stage_multi {
            summary_text.push_str(&format!(" {stage}={count}"));
        }
        summary_text.push('\n');
        summary_text.push_str("differing_control_offsets (offset count):\n");
        for (offset, count) in top_offsets.iter().take(40) {
            summary_text.push_str(&format!("  {offset:#x}\t{count}\n"));
        }
        fs::write(out.join("summary.txt"), summary_text).unwrap();
        eprintln!("variant inventory written to {}", out.display());
    }

    /// Developer harness: extract a handful of REAL same-code/different-control pairs from the player archives, with the raw
    /// control bytes of every distinct variant, so the production harness can translate each one. Stops as soon as it has
    /// `want` pairs, so the multi-GB read is bounded. Ignored by default; only runs with both env variables set.
    #[test]
    #[ignore = "reads the player archives; set XC2_SHADER_PAIR_INSTALL and XC2_SHADER_PAIR_OUT"]
    fn extracts_real_control_variant_pairs_when_provided() {
        let install = std::env::var("XC2_SHADER_PAIR_INSTALL").expect(
            "set XC2_SHADER_PAIR_INSTALL to a real install root holding the player archives",
        );
        let out = std::env::var("XC2_SHADER_PAIR_OUT")
            .expect("set XC2_SHADER_PAIR_OUT to a writable output directory");
        let out = PathBuf::from(out);
        let _ = fs::remove_dir_all(&out);
        fs::create_dir_all(&out).unwrap();

        let sources = sources_for(crate::game::GameKind::Xc3, Path::new(&install))
            .unwrap_or_else(|error| panic!("cannot resolve census sources: {error}"));

        let want = 12usize;
        let max_records = 12000usize;
        struct PairGroup {
            stage: Stage,
            code: Vec<u8>,
            ctrls: Vec<Vec<u8>>,
            sources: Vec<String>,
        }
        let mut groups: BTreeMap<String, PairGroup> = BTreeMap::new();
        let mut records = 0usize;
        'outer: for source in &sources {
            eprintln!("pair scan: {} ...", source.label);
            let mut file = File::open(&source.path)
                .unwrap_or_else(|error| panic!("cannot open {}: {error}", source.path.display()));
            let archive_len = file.metadata().unwrap().len();
            for offset in scan_offsets(&mut file).unwrap() {
                let Some(decoded) = decode_record(&mut file, offset, archive_len) else {
                    continue;
                };
                records += 1;
                for block in scan_buffer(&decoded, 1) {
                    let entry = groups
                        .entry(block.hash.clone())
                        .or_insert_with(|| PairGroup {
                            stage: block.stage,
                            code: block.code.clone(),
                            ctrls: Vec::new(),
                            sources: Vec::new(),
                        });
                    if !entry.ctrls.contains(&block.ctrl) {
                        entry.ctrls.push(block.ctrl.clone());
                        entry.sources.push(source.label.clone());
                    }
                }
                let pairs = groups.values().filter(|g| g.ctrls.len() > 1).count();
                if pairs >= want {
                    eprintln!("pair scan: found {pairs} pairs after {records} records");
                    break 'outer;
                }
                if records >= max_records {
                    eprintln!("pair scan: record budget {max_records} reached, {pairs} pairs");
                    break 'outer;
                }
            }
        }

        let mut index = String::from(
            "code_sha1_16\tstage\tvariants\tctrls\tfirst_ctrl_sha1_16\tsecond_ctrl_sha1_16\tdiff_offsets\tfirst_source\tsecond_source\n",
        );
        let mut written = 0usize;
        for (hash, group) in &groups {
            if group.ctrls.len() < 2 || written >= want {
                continue;
            }
            fs::write(out.join(format!("code_{hash}.bin")), &group.code).unwrap();
            for (i, ctrl) in group.ctrls.iter().enumerate() {
                fs::write(out.join(format!("ctrl_{hash}_{i}.bin")), ctrl).unwrap();
            }
            let diffs: Vec<String> = differing_offsets(&group.ctrls[0], &group.ctrls[1])
                .into_iter()
                .map(|o| format!("{o:#x}"))
                .collect();
            index.push_str(&format!(
                "{hash}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                group.stage.name(),
                group.ctrls.len(),
                group.ctrls.len(),
                sha1_16(&group.ctrls[0]),
                sha1_16(&group.ctrls[1]),
                diffs.join(","),
                group.sources.first().cloned().unwrap_or_default(),
                group.sources.get(1).cloned().unwrap_or_default()
            ));
            written += 1;
        }
        fs::write(out.join("pairs.tsv"), index).unwrap();
        eprintln!(
            "extracted {} real control-variant pairs ({} records read) to {}",
            written,
            records,
            out.display()
        );
    }

    /// Developer harness: scan the player's real archive and write a real census directory.
    /// Ignored by default; only runs when both paths are provided, so `cargo test` stays hermetic.
    #[test]
    #[ignore = "reads the player archive; set XC2_SHADER_CENSUS_ARCHIVE and XC2_SHADER_CENSUS_OUT"]
    fn scans_the_real_archive_when_provided() {
        let archive = std::env::var("XC2_SHADER_CENSUS_ARCHIVE")
            .expect("set XC2_SHADER_CENSUS_ARCHIVE to the real player archive");
        let out = std::env::var("XC2_SHADER_CENSUS_OUT")
            .expect("set XC2_SHADER_CENSUS_OUT to a writable output directory");
        let out = PathBuf::from(out);
        if std::env::var_os("XC2_SHADER_CENSUS_FRESH").is_some() {
            let _ = fs::remove_dir_all(&out);
        }
        fs::create_dir_all(&out).unwrap();

        let sources = if let Ok(install) = std::env::var("XC2_SHADER_CENSUS_XB1_INSTALL") {
            sources_for(crate::game::GameKind::Xc1, Path::new(&install))
                .unwrap_or_else(|error| panic!("cannot resolve the XB1 census sources: {error}"))
        } else if let Ok(install) = std::env::var("XC2_SHADER_CENSUS_INSTALL") {
            sources_for(crate::game::GameKind::Xc3, Path::new(&install))
                .unwrap_or_else(|error| panic!("cannot resolve the XC3 census sources: {error}"))
        } else if std::env::var_os("XC2_SHADER_CENSUS_DLC").is_some() {
            sources_for_base_archive(Path::new(&archive))
        } else {
            vec![CensusSource::archive(&archive)]
        };
        let census = ensure_census_sources(&sources, &out).unwrap();
        eprintln!(
            "real census: sources={} blocks={} stages={:?} collisions={} pack_records={} wishp_blocks={} decoded={} bad={} reused={}",
            sources.len(),
            census.summary.blocks,
            census.summary.stages,
            census.summary.collisions.len(),
            census.summary.pack_records,
            census.summary.wishp_blocks,
            census.summary.decoded,
            census.summary.bad_record,
            census.reused,
        );
        // Reuse a second time to prove the stamp is stable for the real archives.
        let again = ensure_census_sources(&sources, &out).unwrap();
        assert!(again.reused);

        // Optionally prove the coverage contract against a real cache: the pending set and the
        // verified manifest after the translator has run.
        if let Ok(cache) = std::env::var("XC2_SHADER_CENSUS_CACHE") {
            let cache = PathBuf::from(cache);
            let before = self::pending(&out, &cache);
            eprintln!(
                "real census coverage: manifest={} pending={}",
                count(&out),
                before.len()
            );
            let moved = prune_unverified(&out, &cache).unwrap();
            eprintln!(
                "real census coverage: pruned={} manifest={} unresolved={} pending={}",
                moved.len(),
                count(&out),
                unresolved_hashes(&out).len(),
                self::pending(&out, &cache).len()
            );
        }
    }
}
