// SPDX-License-Identifier: GPL-3.0-or-later
//! Texture-pack manager for the runtime texture override folder.
//!
//! The runtime reads `[pbr] tex_override_dir` (or `<install>/tex_override` when empty) and
//! indexes `.dds`/`.png` files whose stem starts with 16 hexadecimal digits. Packs are folders
//! below that root; `pack.json` supplies optional metadata and the fallback enabled/priority
//! values for packs not listed in `_order.json`. `_order.json` stores `{"order":[...],
//! "disabled":[...]}`; index 0 in `order` is the highest priority and wins conflicts.
//!
//! This service only scans when its caller asks for a snapshot and only writes `_order.json`
//! on an explicit mutation. The launcher never scans the texture folder at startup.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::platform::fs::{HostFs, SystemHostFs};

/// Order file written beside the pack folders.
pub const ORDER_FILE: &str = "_order.json";
/// Optional per-pack metadata file.
pub const PACK_META_FILE: &str = "pack.json";

fn ends_with_ci(text: &str, suffix: &str) -> bool {
    let text = text.as_bytes();
    let suffix = suffix.as_bytes();
    text.len() >= suffix.len() && text[text.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

/// A folder name a pack may use. Rejects separators, control characters, hidden names and the
/// `_disabled` / `.disabled` suffixes the runtime skips.
pub fn is_safe_pack_name(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && name != "."
        && name != ".."
        && !name.starts_with('.')
        && !name.contains(['/', '\\', ':'])
        && !name.chars().any(char::is_control)
        && !ends_with_ci(name, "_disabled")
        && !ends_with_ci(name, ".disabled")
}

/// Parse the runtime's 16-hex filename prefix rule: exactly 16 hex digits, optionally followed by
/// `_`, `-`, `.` and a label. Returns the numeric hash when the prefix is valid.
pub fn parse_hex16_prefix(stem: &str) -> Option<u64> {
    let bytes = stem.as_bytes();
    if bytes.len() < 16 {
        return None;
    }
    let mut value = 0_u64;
    for &byte in &bytes[..16] {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => return None,
        };
        value = (value << 4) | u64::from(digit);
    }
    if bytes.len() > 16 && !matches!(bytes[16], b'_' | b'-' | b'.') {
        return None;
    }
    Some(value)
}

/// Resolved paths for one installation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TexturePackPaths {
    pub root: PathBuf,
    pub order_file: PathBuf,
}

impl TexturePackPaths {
    /// An empty configured value uses `<install>/tex_override`. A relative value is resolved
    /// against the install root so the manager and the common installed layout agree; absolute
    /// paths are preferred because the runtime resolves a relative path against its own working
    /// directory.
    pub fn for_install_root(install_root: &Path, configured_dir: &str) -> Self {
        let configured = configured_dir.trim();
        let root = if configured.is_empty() {
            install_root.join("tex_override")
        } else {
            let path = PathBuf::from(configured);
            if path.is_absolute() {
                path
            } else {
                install_root.join(path)
            }
        };
        Self::for_tex_dir(root)
    }

    pub fn for_tex_dir(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let order_file = root.join(ORDER_FILE);
        Self { root, order_file }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TexturePacksError {
    InvalidName(String),
    NotFound(String),
    Disabled(String),
    UnsafePath(String),
    InvalidOrder(String),
    Io(String),
}

impl fmt::Display for TexturePacksError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TexturePacksError::InvalidName(name) => {
                write!(f, "invalid texture pack name: {name:?}")
            }
            TexturePacksError::NotFound(name) => {
                write!(f, "texture pack {name:?} does not exist")
            }
            TexturePacksError::Disabled(name) => {
                write!(f, "texture pack {name:?} is disabled")
            }
            TexturePacksError::UnsafePath(path) => {
                write!(f, "refusing to modify outside the texture folder: {path}")
            }
            TexturePacksError::InvalidOrder(reason) => write!(f, "invalid pack order: {reason}"),
            TexturePacksError::Io(message) => write!(f, "I/O error: {message}"),
        }
    }
}

impl std::error::Error for TexturePacksError {}

/// One discovered pack folder in display order. `rank` is 1 for the highest-priority enabled
/// pack and `None` for a disabled pack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TexturePack {
    pub folder: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub map_res: String,
    pub declared_enabled: bool,
    pub priority: i32,
    pub enabled: bool,
    pub rank: Option<usize>,
    pub order_listed: bool,
    pub dds_count: usize,
    pub png_count: usize,
    pub unique_hashes: usize,
    pub bytes: u64,
    pub pack_json_present: bool,
    pub pack_json_error: Option<String>,
}

impl TexturePack {
    pub fn has_overrides(&self) -> bool {
        self.dds_count > 0 || self.png_count > 0
    }
}

/// One top-level file beside the pack folders.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootLooseFile {
    pub name: String,
    pub recognized: bool,
    pub is_dds: bool,
    pub hash: Option<String>,
    pub bytes: u64,
}

/// One texture file that supplies a hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextureCandidate {
    /// Pack folder name, or `"root"` for a loose file.
    pub source: String,
    pub pack_name: String,
    /// Path relative to the pack folder, or the file name for a root loose file.
    pub file: String,
    pub is_dds: bool,
    pub size: u64,
    pub layer: i32,
}

/// A texture hash supplied by more than one file. `winner` is the file the runtime loads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextureConflict {
    pub hash: String,
    pub winner: TextureCandidate,
    pub others: Vec<TextureCandidate>,
}

/// Read-only result of one scan of the texture folder.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TexturePackSnapshot {
    pub root: PathBuf,
    pub exists: bool,
    pub order_file: PathBuf,
    pub order_present: bool,
    pub order_error: Option<String>,
    pub packs: Vec<TexturePack>,
    pub root_loose: Vec<RootLooseFile>,
    pub conflicts: Vec<TextureConflict>,
    pub active_dds_count: usize,
    pub active_png_count: usize,
    pub active_unique_hashes: usize,
    pub active_bytes: u64,
    pub errors: Vec<String>,
}

impl TexturePackSnapshot {
    pub fn enabled_count(&self) -> usize {
        self.packs.iter().filter(|pack| pack.enabled).count()
    }

    pub fn disabled_count(&self) -> usize {
        self.packs.iter().filter(|pack| !pack.enabled).count()
    }

    pub fn conflict_count(&self) -> usize {
        self.conflicts.len()
    }

    pub fn recognized_root_loose(&self) -> usize {
        self.root_loose
            .iter()
            .filter(|file| file.recognized)
            .count()
    }

    pub fn pack(&self, folder: &str) -> Option<&TexturePack> {
        self.packs.iter().find(|pack| pack.folder == folder)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PackMeta {
    name: String,
    version: String,
    author: String,
    description: String,
    map_res: String,
    enabled: bool,
    priority: i32,
    present: bool,
    error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PackFile {
    relative: String,
    hash: String,
    is_dds: bool,
    size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ScannedPack {
    folder: String,
    meta: PackMeta,
    files: Vec<PackFile>,
    dds_count: usize,
    png_count: usize,
    unique_hashes: usize,
    bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct OrderConfig {
    present: bool,
    order: Vec<String>,
    disabled: Vec<String>,
    error: Option<String>,
}

/// One mutable/readable view over `<tex_dir>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TexturePacksManager {
    paths: TexturePackPaths,
}

impl TexturePacksManager {
    pub fn new(paths: TexturePackPaths) -> Self {
        Self { paths }
    }

    pub fn from_install_root(install_root: &Path, configured_dir: &str) -> Self {
        Self::new(TexturePackPaths::for_install_root(
            install_root,
            configured_dir,
        ))
    }

    pub fn for_tex_dir(root: impl Into<PathBuf>) -> Self {
        Self::new(TexturePackPaths::for_tex_dir(root))
    }

    pub fn paths(&self) -> &TexturePackPaths {
        &self.paths
    }

    /// Scan the folder and compute the effective order, counts and conflicts the runtime sees.
    pub fn snapshot(&self) -> TexturePackSnapshot {
        let root = self.paths.root.clone();
        let mut snapshot = TexturePackSnapshot {
            root: root.clone(),
            order_file: self.paths.order_file.clone(),
            ..Default::default()
        };
        let metadata = match fs::metadata(&root) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return snapshot,
            Err(error) => {
                snapshot
                    .errors
                    .push(format!("cannot read {}: {error}", root.display()));
                return snapshot;
            }
        };
        if !metadata.is_dir() {
            snapshot
                .errors
                .push(format!("{} is not a folder", root.display()));
            return snapshot;
        }
        snapshot.exists = true;

        let order = self.read_order();
        snapshot.order_present = order.present;
        snapshot.order_error = order.error.clone();

        let mut scanned = Vec::new();
        let entries = match fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(error) => {
                snapshot
                    .errors
                    .push(format!("cannot list {}: {error}", root.display()));
                return snapshot;
            }
        };
        let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => continue,
            };
            if file_type.is_dir() {
                if !is_safe_pack_name(name) {
                    continue;
                }
                let folder = root.join(name);
                let meta = read_pack_meta(&folder.join(PACK_META_FILE), name);
                let (files, dds_count, png_count, unique_hashes, bytes) = scan_pack_files(&folder);
                scanned.push(ScannedPack {
                    folder: name.to_string(),
                    meta,
                    files,
                    dds_count,
                    png_count,
                    unique_hashes,
                    bytes,
                });
            }
        }

        // Map order and disabled names only when _order.json parsed as an object. Unsafe names are
        // ignored so a hand-edited file cannot direct a mutation outside the texture folder.
        let mut order_rank: HashMap<String, usize> = HashMap::new();
        if order.present {
            for (index, name) in order.order.iter().enumerate() {
                if is_safe_pack_name(name) {
                    order_rank.entry(name.clone()).or_insert(index);
                }
            }
        }
        let disabled_names: BTreeSet<String> = order
            .disabled
            .iter()
            .filter(|name| is_safe_pack_name(name))
            .cloned()
            .collect();

        let mut enabled_indices = Vec::new();
        let mut enabled_flags = Vec::with_capacity(scanned.len());
        for (index, pack) in scanned.iter().enumerate() {
            let listed = order.present
                && order_rank
                    .get(&pack.folder)
                    .is_some_and(|_| !disabled_names.contains(&pack.folder));
            let enabled = if order.present {
                if disabled_names.contains(&pack.folder) {
                    false
                } else if listed || order_rank.contains_key(&pack.folder) {
                    true
                } else {
                    pack.meta.enabled
                }
            } else {
                pack.meta.enabled
            };
            if enabled {
                enabled_indices.push(index);
            }
            enabled_flags.push(enabled);
        }

        // Load order matches the runtime: unlisted packs load first in ascending (priority,
        // folder) order, then listed packs in reverse index order. The last loaded pack wins.
        enabled_indices.sort_by(|&left, &right| {
            let a = &scanned[left];
            let b = &scanned[right];
            let a_order = order_rank
                .get(&a.folder)
                .map(|index| *index as i32)
                .unwrap_or(-1);
            let b_order = order_rank
                .get(&b.folder)
                .map(|index| *index as i32)
                .unwrap_or(-1);
            let a_listed = a_order >= 0;
            let b_listed = b_order >= 0;
            if a_listed != b_listed {
                return if a_listed {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Less
                };
            }
            if a_listed {
                b_order.cmp(&a_order)
            } else {
                a.meta
                    .priority
                    .cmp(&b.meta.priority)
                    .then_with(|| a.folder.cmp(&b.folder))
            }
        });
        let mut load_layer: HashMap<String, i32> = HashMap::new();
        for (position, &index) in enabled_indices.iter().enumerate() {
            load_layer.insert(scanned[index].folder.clone(), position as i32 + 1);
        }

        // Display order: enabled packs in winner-first order (rank 1 wins), then disabled packs
        // sorted by folder name.
        let mut display = Vec::new();
        let mut rank = 1_usize;
        for &index in enabled_indices.iter().rev() {
            let pack = &scanned[index];
            display.push(build_texture_pack(
                pack,
                true,
                Some(rank),
                order.present && order_rank.contains_key(&pack.folder),
            ));
            rank += 1;
        }
        for (index, pack) in scanned.iter().enumerate() {
            if !enabled_flags[index] {
                display.push(build_texture_pack(
                    pack,
                    false,
                    None,
                    order.present && order_rank.contains_key(&pack.folder),
                ));
            }
        }
        snapshot.packs = display;

        let mut candidates: BTreeMap<String, Vec<TextureCandidate>> = BTreeMap::new();
        for &index in &enabled_indices {
            let pack = &scanned[index];
            let layer = *load_layer.get(&pack.folder).unwrap_or(&0);
            let pack_name = if pack.meta.name.is_empty() {
                pack.folder.clone()
            } else {
                pack.meta.name.clone()
            };
            for file in &pack.files {
                candidates
                    .entry(file.hash.clone())
                    .or_default()
                    .push(TextureCandidate {
                        source: pack.folder.clone(),
                        pack_name: pack_name.clone(),
                        file: file.relative.clone(),
                        is_dds: file.is_dds,
                        size: file.size,
                        layer,
                    });
            }
        }

        // Root loose files. The control file itself is not a texture and is not listed.
        let root_layer = enabled_indices.len() as i32 + 1 + 1000;
        for entry in fs::read_dir(&root)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
        {
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => continue,
            };
            if !file_type.is_file() {
                continue;
            }
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if name == ORDER_FILE {
                continue;
            }
            let path = entry.path();
            let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
            let (recognized, is_dds, hash) = classify_texture_path(&path);
            snapshot.root_loose.push(RootLooseFile {
                name: name.to_string(),
                recognized,
                is_dds,
                hash: hash.clone(),
                bytes: size,
            });
            if let Some(hash) = hash {
                candidates.entry(hash).or_default().push(TextureCandidate {
                    source: "root".into(),
                    pack_name: "root".into(),
                    file: name.to_string(),
                    is_dds,
                    size,
                    layer: root_layer,
                });
            }
        }
        snapshot.root_loose.sort_by(|a, b| a.name.cmp(&b.name));

        for (hash, mut list) in candidates {
            // Winner: higher layer first, then DDS over PNG, then the lexicographically first path
            // (the runtime keeps the first sorted file at the same layer and format).
            list.sort_by(|a, b| {
                b.layer
                    .cmp(&a.layer)
                    .then_with(|| b.is_dds.cmp(&a.is_dds))
                    .then_with(|| a.file.cmp(&b.file))
                    .then_with(|| a.source.cmp(&b.source))
            });
            let winner = list.remove(0);
            if !list.is_empty() {
                snapshot.conflicts.push(TextureConflict {
                    hash,
                    winner,
                    others: list,
                });
            }
        }
        snapshot.conflicts.sort_by(|a, b| a.hash.cmp(&b.hash));

        for &index in &enabled_indices {
            let pack = &scanned[index];
            snapshot.active_dds_count += pack.dds_count;
            snapshot.active_png_count += pack.png_count;
            snapshot.active_bytes += pack.bytes;
        }
        for file in &snapshot.root_loose {
            if file.recognized {
                if file.is_dds {
                    snapshot.active_dds_count += 1;
                } else {
                    snapshot.active_png_count += 1;
                }
                snapshot.active_bytes += file.bytes;
            }
        }
        // Unique hashes across active packs and recognized root files.
        let mut active_hashes = BTreeSet::new();
        for &index in &enabled_indices {
            for file in &scanned[index].files {
                active_hashes.insert(file.hash.clone());
            }
        }
        for file in &snapshot.root_loose {
            if let Some(hash) = &file.hash {
                active_hashes.insert(hash.clone());
            }
        }
        snapshot.active_unique_hashes = active_hashes.len();
        snapshot
    }

    /// Enable or disable one discovered pack. Re-enabling puts the pack at the top of the order.
    pub fn set_enabled(
        &self,
        folder: &str,
        enabled: bool,
    ) -> Result<TexturePackSnapshot, TexturePacksError> {
        self.require_safe_name(folder)?;
        let snapshot = self.snapshot();
        let Some(pack) = snapshot.pack(folder) else {
            return Err(TexturePacksError::NotFound(folder.to_string()));
        };
        if pack.enabled == enabled {
            return Ok(snapshot);
        }
        let mut order: Vec<String> = snapshot
            .packs
            .iter()
            .filter(|pack| pack.enabled)
            .map(|pack| pack.folder.clone())
            .collect();
        order.retain(|name| name != folder);
        if enabled {
            order.insert(0, folder.to_string());
        }
        self.write_order(&snapshot, order)?;
        Ok(self.snapshot())
    }

    /// Move one enabled pack up (higher priority) or down in the top-wins order.
    pub fn move_pack(
        &self,
        folder: &str,
        up: bool,
    ) -> Result<TexturePackSnapshot, TexturePacksError> {
        self.require_safe_name(folder)?;
        let snapshot = self.snapshot();
        let Some(pack) = snapshot.pack(folder) else {
            return Err(TexturePacksError::NotFound(folder.to_string()));
        };
        if !pack.enabled {
            return Err(TexturePacksError::Disabled(folder.to_string()));
        }
        let mut order: Vec<String> = snapshot
            .packs
            .iter()
            .filter(|pack| pack.enabled)
            .map(|pack| pack.folder.clone())
            .collect();
        let Some(index) = order.iter().position(|name| name == folder) else {
            return Ok(snapshot);
        };
        if up {
            if index == 0 {
                return Ok(snapshot);
            }
            order.swap(index, index - 1);
        } else {
            if index + 1 >= order.len() {
                return Ok(snapshot);
            }
            order.swap(index, index + 1);
        }
        self.write_order(&snapshot, order)?;
        Ok(self.snapshot())
    }

    /// Replace the enabled pack order with an explicit top-wins list.
    pub fn reorder(&self, order: &[String]) -> Result<TexturePackSnapshot, TexturePacksError> {
        let snapshot = self.snapshot();
        let known: BTreeSet<&str> = snapshot
            .packs
            .iter()
            .map(|pack| pack.folder.as_str())
            .collect();
        let mut seen = BTreeSet::new();
        for name in order {
            self.require_safe_name(name)?;
            if !known.contains(name.as_str()) {
                return Err(TexturePacksError::NotFound(name.clone()));
            }
            if !seen.insert(name.clone()) {
                return Err(TexturePacksError::InvalidOrder(format!(
                    "{name:?} appears more than once"
                )));
            }
        }
        self.write_order(&snapshot, order.to_vec())?;
        Ok(self.snapshot())
    }

    fn require_safe_name(&self, folder: &str) -> Result<(), TexturePacksError> {
        if !is_safe_pack_name(folder) {
            return Err(TexturePacksError::InvalidName(folder.to_string()));
        }
        let target = self.paths.root.join(folder);
        let metadata = fs::symlink_metadata(&target)
            .map_err(|_| TexturePacksError::NotFound(folder.into()))?;
        if metadata.file_type().is_symlink() {
            return Err(TexturePacksError::UnsafePath(target.display().to_string()));
        }
        let root = fs::canonicalize(&self.paths.root).unwrap_or_else(|_| self.paths.root.clone());
        let canonical =
            fs::canonicalize(&target).map_err(|_| TexturePacksError::NotFound(folder.into()))?;
        if canonical == root || !canonical.starts_with(&root) {
            return Err(TexturePacksError::UnsafePath(target.display().to_string()));
        }
        Ok(())
    }

    fn read_order(&self) -> OrderConfig {
        let path = &self.paths.order_file;
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return OrderConfig::default()
            }
            Err(error) => {
                return OrderConfig {
                    error: Some(format!("cannot read {}: {error}", path.display())),
                    ..Default::default()
                }
            }
        };
        let value: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(error) => {
                return OrderConfig {
                    error: Some(format!("{} is not valid JSON: {error}", path.display())),
                    ..Default::default()
                }
            }
        };
        let Some(object) = value.as_object() else {
            return OrderConfig {
                error: Some(format!("{} is not a JSON object", path.display())),
                ..Default::default()
            };
        };
        let strings = |key: &str| -> Vec<String> {
            object
                .get(key)
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        };
        OrderConfig {
            present: true,
            order: strings("order"),
            disabled: strings("disabled"),
            error: None,
        }
    }

    fn write_order(
        &self,
        snapshot: &TexturePackSnapshot,
        order: Vec<String>,
    ) -> Result<(), TexturePacksError> {
        let known: BTreeSet<String> = snapshot
            .packs
            .iter()
            .map(|pack| pack.folder.clone())
            .collect();
        let mut seen = BTreeSet::new();
        for name in &order {
            if !is_safe_pack_name(name) {
                return Err(TexturePacksError::InvalidName(name.clone()));
            }
            if !known.contains(name) {
                return Err(TexturePacksError::NotFound(name.clone()));
            }
            if !seen.insert(name.clone()) {
                return Err(TexturePacksError::InvalidOrder(format!(
                    "{name:?} appears more than once"
                )));
            }
        }
        let disabled: Vec<String> = known
            .iter()
            .filter(|name| !seen.contains(*name))
            .cloned()
            .collect();
        #[derive(serde::Serialize)]
        struct OrderDocument<'a> {
            order: &'a [String],
            disabled: &'a [String],
        }
        let document = OrderDocument {
            order: &order,
            disabled: &disabled,
        };
        let mut text = serde_json::to_string(&document)
            .map_err(|error| TexturePacksError::Io(error.to_string()))?;
        text.push('\n');
        SystemHostFs
            .atomic_write(&self.paths.order_file, text.as_bytes())
            .map_err(|error| TexturePacksError::Io(error.to_string()))
    }
}

fn build_texture_pack(
    pack: &ScannedPack,
    enabled: bool,
    rank: Option<usize>,
    order_listed: bool,
) -> TexturePack {
    TexturePack {
        folder: pack.folder.clone(),
        name: if pack.meta.name.is_empty() {
            pack.folder.clone()
        } else {
            pack.meta.name.clone()
        },
        version: pack.meta.version.clone(),
        author: pack.meta.author.clone(),
        description: pack.meta.description.clone(),
        map_res: pack.meta.map_res.clone(),
        declared_enabled: pack.meta.enabled,
        priority: pack.meta.priority,
        enabled,
        rank,
        order_listed,
        dds_count: pack.dds_count,
        png_count: pack.png_count,
        unique_hashes: pack.unique_hashes,
        bytes: pack.bytes,
        pack_json_present: pack.meta.present,
        pack_json_error: pack.meta.error.clone(),
    }
}

fn read_pack_meta(path: &Path, folder: &str) -> PackMeta {
    let mut meta = PackMeta {
        name: folder.to_string(),
        enabled: true,
        ..Default::default()
    };
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return meta,
        Err(error) => {
            meta.error = Some(error.to_string());
            return meta;
        }
    };
    meta.present = true;
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => {
            meta.error = Some(error.to_string());
            return meta;
        }
    };
    let Some(object) = value.as_object() else {
        meta.error = Some("pack.json root is not a JSON object".into());
        return meta;
    };
    let as_text = |key: &str| -> String {
        match object.get(key) {
            Some(Value::String(text)) => text.trim().to_string(),
            Some(Value::Number(number)) => number.to_string(),
            _ => String::new(),
        }
    };
    let name = as_text("name");
    if !name.is_empty() {
        meta.name = name;
    }
    meta.version = as_text("version");
    meta.author = as_text("author");
    meta.description = as_text("description");
    meta.map_res = as_text("map_res");
    if let Some(enabled) = object.get("enabled").and_then(Value::as_bool) {
        meta.enabled = enabled;
    }
    meta.priority = match object.get("priority") {
        Some(Value::Number(number)) => number
            .as_i64()
            .map(|value| value.clamp(-100_000, 100_000) as i32)
            .unwrap_or(0),
        Some(Value::String(text)) => text
            .trim()
            .parse::<i64>()
            .map(|value| value.clamp(-100_000, 100_000) as i32)
            .unwrap_or(0),
        _ => 0,
    };
    meta
}

fn classify_texture_path(path: &Path) -> (bool, bool, Option<String>) {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    let is_dds = extension.as_deref() == Some("dds");
    let is_png = extension.as_deref() == Some("png");
    if !is_dds && !is_png {
        return (false, false, None);
    }
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return (false, false, None);
    };
    match parse_hex16_prefix(stem) {
        Some(hash) => (true, is_dds, Some(format!("{hash:016x}"))),
        None => (false, is_dds, None),
    }
}

fn scan_pack_files(dir: &Path) -> (Vec<PackFile>, usize, usize, usize, u64) {
    let mut paths = Vec::new();
    collect_regular_files(dir, dir, &mut paths);
    paths.sort();
    let mut files = Vec::new();
    let mut dds_count = 0;
    let mut png_count = 0;
    let mut hashes = BTreeSet::new();
    let mut bytes = 0_u64;
    for relative in paths {
        let path = dir.join(&relative);
        let (recognized, is_dds, hash) = classify_texture_path(&path);
        if !recognized {
            continue;
        }
        let Some(hash) = hash else {
            continue;
        };
        let size = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        if is_dds {
            dds_count += 1;
        } else {
            png_count += 1;
        }
        hashes.insert(hash.clone());
        bytes += size;
        files.push(PackFile {
            relative,
            hash,
            is_dds,
            size,
        });
    }
    (files, dds_count, png_count, hashes.len(), bytes)
}

fn collect_regular_files(base: &Path, dir: &Path, out: &mut Vec<String>) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            collect_regular_files(base, &path, out);
        } else if file_type.is_file() {
            if let Ok(relative) = path.strip_prefix(base) {
                if let Some(relative) = relative.to_str() {
                    out.push(relative.replace('\\', "/"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-texture-packs-{}-{tag}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn hex_prefix_rules_match_the_runtime() {
        assert_eq!(
            parse_hex16_prefix("0123456789abcdef"),
            Some(0x0123456789abcdef)
        );
        assert_eq!(
            parse_hex16_prefix("FEDCBA9876543210_label"),
            Some(0xfedcba9876543210)
        );
        assert!(parse_hex16_prefix("0123456789abcde").is_none());
        assert!(parse_hex16_prefix("0123456789abcdeg").is_none());
        assert!(parse_hex16_prefix("0123456789abcdefXlabel").is_none());
        assert!(parse_hex16_prefix("not-a-hash-label").is_none());
    }

    #[test]
    fn scan_skips_hidden_and_disabled_folders_and_counts_nested_files() {
        let dir = TempDir::new("scan");
        let root = dir.path();
        write(
            &root.join("PackA/sub/0123456789abcdef_albedo.DDS"),
            &[1_u8; 10],
        );
        write(&root.join("PackA/sub/0123456789abcde0.png"), &[2_u8; 7]);
        write(&root.join("PackA/notahash.dds"), &[3_u8; 4]);
        write(&root.join("PackA/readme.txt"), b"notes");
        write(&root.join(".hidden/1111111111111111.dds"), &[4_u8; 2]);
        write(
            &root.join("PackB_disabled/2222222222222222.dds"),
            &[5_u8; 2],
        );
        write(
            &root.join("PackC.disabled/3333333333333333.png"),
            &[6_u8; 2],
        );
        write(&root.join("fedcba9876543210_root.png"), &[7_u8; 5]);
        write(&root.join("notes.txt"), b"root note");

        let manager = TexturePacksManager::for_tex_dir(root);
        let snapshot = manager.snapshot();
        assert!(snapshot.exists);
        assert!(!snapshot.order_present);
        assert_eq!(snapshot.packs.len(), 1);
        let pack = &snapshot.packs[0];
        assert_eq!(pack.folder, "PackA");
        assert_eq!(pack.dds_count, 1);
        assert_eq!(pack.png_count, 1);
        assert_eq!(pack.unique_hashes, 2);
        assert_eq!(pack.bytes, 17);
        assert!(pack.enabled);
        assert_eq!(pack.rank, Some(1));
        assert_eq!(snapshot.active_dds_count, 1);
        assert_eq!(snapshot.active_png_count, 2);
        assert_eq!(snapshot.active_unique_hashes, 3);
        assert!(snapshot
            .root_loose
            .iter()
            .any(|file| { file.name == "fedcba9876543210_root.png" && file.recognized }));
        assert!(snapshot
            .root_loose
            .iter()
            .any(|file| file.name == "notes.txt" && !file.recognized));
        assert!(!snapshot
            .root_loose
            .iter()
            .any(|file| file.name == ORDER_FILE));
    }

    #[test]
    fn pack_json_metadata_and_fallback_ordering_are_honored() {
        let dir = TempDir::new("meta");
        let root = dir.path();
        write(&root.join("Alpha/0123456789abcdef.dds"), &[1_u8; 3]);
        write(&root.join("Bravo/1111111111111111.dds"), &[2_u8; 4]);
        write(&root.join("Charlie/2222222222222222.png"), &[3_u8; 5]);
        write(&root.join("Delta/3333333333333333.dds"), &[4_u8; 6]);
        write(
            &root.join("Alpha/pack.json"),
            br#"{"name":"Alpha PBR","version":"1.2.3","author":"Author","description":"Demo","map_res":"ma01","enabled":true,"priority":5}"#,
        );
        write(
            &root.join("Bravo/pack.json"),
            br#"{"name":"Bravo Off","enabled":false,"priority":9}"#,
        );
        write(
            &root.join("Charlie/pack.json"),
            br#"{"name":"Charlie","priority":0}"#,
        );
        write(
            &root.join("Delta/pack.json"),
            br#"{"name":"Delta Listed","enabled":false}"#,
        );

        let manager = TexturePacksManager::for_tex_dir(root);
        let snapshot = manager.snapshot();
        let alpha = snapshot.pack("Alpha").unwrap();
        assert_eq!(alpha.name, "Alpha PBR");
        assert_eq!(alpha.version, "1.2.3");
        assert_eq!(alpha.author, "Author");
        assert_eq!(alpha.description, "Demo");
        assert_eq!(alpha.map_res, "ma01");
        assert_eq!(alpha.priority, 5);
        assert!(alpha.pack_json_present);
        assert!(alpha.pack_json_error.is_none());
        assert!(alpha.enabled);
        assert_eq!(alpha.rank, Some(1));

        let bravo = snapshot.pack("Bravo").unwrap();
        assert!(!bravo.declared_enabled);
        assert!(!bravo.enabled);
        assert_eq!(bravo.rank, None);
        // Alpha has priority 5, Charlie priority 0, so Alpha loads later and wins.
        let enabled: Vec<&str> = snapshot
            .packs
            .iter()
            .filter(|pack| pack.enabled)
            .map(|pack| pack.folder.as_str())
            .collect();
        assert_eq!(enabled, ["Alpha", "Charlie"]);

        // Listing Delta in _order.json overrides its pack.json enabled=false, matching the runtime.
        write(
            &root.join(ORDER_FILE),
            br#"{"order":["Charlie","Delta"],"disabled":[]}"#,
        );
        let snapshot = manager.snapshot();
        assert!(snapshot.order_present);
        assert!(snapshot.pack("Delta").unwrap().enabled);
        assert_eq!(snapshot.pack("Charlie").unwrap().rank, Some(1));
        assert_eq!(snapshot.pack("Delta").unwrap().rank, Some(2));
        assert_eq!(snapshot.pack("Alpha").unwrap().rank, Some(3));
        assert!(!snapshot.pack("Bravo").unwrap().enabled);
    }

    #[test]
    fn reorder_disable_reenable_and_order_file_round_trip() {
        let dir = TempDir::new("order");
        let root = dir.path();
        for (name, hash) in [
            ("PackA", "0123456789abcdef"),
            ("PackB", "1111111111111111"),
            ("PackC", "2222222222222222"),
        ] {
            write(&root.join(name).join(format!("{hash}.dds")), &[0_u8; 1]);
        }
        write(&root.join("keep.txt"), b"unrelated");
        write(&root.join("PackA/notes.txt"), b"still here");
        let manager = TexturePacksManager::for_tex_dir(root);

        let snapshot = manager
            .reorder(&["PackB".into(), "PackA".into(), "PackC".into()])
            .unwrap();
        let order: Vec<&str> = snapshot
            .packs
            .iter()
            .filter(|pack| pack.enabled)
            .map(|pack| pack.folder.as_str())
            .collect();
        assert_eq!(order, ["PackB", "PackA", "PackC"]);
        assert_eq!(snapshot.pack("PackB").unwrap().rank, Some(1));
        let order_text = fs::read_to_string(root.join(ORDER_FILE)).unwrap();
        assert_eq!(
            order_text,
            "{\"order\":[\"PackB\",\"PackA\",\"PackC\"],\"disabled\":[]}\n"
        );
        let value: Value = serde_json::from_str(&order_text).unwrap();
        assert_eq!(
            value["order"],
            serde_json::json!(["PackB", "PackA", "PackC"])
        );
        assert_eq!(value["disabled"], serde_json::json!([]));
        assert_eq!(
            fs::read_to_string(root.join("keep.txt")).unwrap(),
            "unrelated"
        );
        assert_eq!(
            fs::read_to_string(root.join("PackA/notes.txt")).unwrap(),
            "still here"
        );
        let leftovers: Vec<_> = fs::read_dir(root)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");

        let disabled = manager.set_enabled("PackB", false).unwrap();
        assert!(!disabled.pack("PackB").unwrap().enabled);
        assert_eq!(disabled.pack("PackB").unwrap().rank, None);
        let value: Value =
            serde_json::from_str(&fs::read_to_string(root.join(ORDER_FILE)).unwrap()).unwrap();
        assert_eq!(value["order"], serde_json::json!(["PackA", "PackC"]));
        assert_eq!(value["disabled"], serde_json::json!(["PackB"]));

        let enabled = manager.set_enabled("PackB", true).unwrap();
        let order: Vec<&str> = enabled
            .packs
            .iter()
            .filter(|pack| pack.enabled)
            .map(|pack| pack.folder.as_str())
            .collect();
        assert_eq!(order, ["PackB", "PackA", "PackC"]);
        assert_eq!(enabled.pack("PackB").unwrap().rank, Some(1));

        let moved = manager.move_pack("PackB", false).unwrap();
        let order: Vec<&str> = moved
            .packs
            .iter()
            .filter(|pack| pack.enabled)
            .map(|pack| pack.folder.as_str())
            .collect();
        assert_eq!(order, ["PackA", "PackB", "PackC"]);

        let reloaded = TexturePacksManager::for_tex_dir(root).snapshot();
        assert_eq!(reloaded.pack("PackA").unwrap().rank, Some(1));
        assert_eq!(reloaded.pack("PackB").unwrap().rank, Some(2));
    }

    #[test]
    fn conflicts_report_the_winning_file_and_root_loose_wins() {
        let dir = TempDir::new("conflicts");
        let root = dir.path();
        let hash = "0123456789abcdef";
        write(&root.join("PackA").join(format!("{hash}.dds")), &[1_u8; 4]);
        write(&root.join("PackB").join(format!("{hash}.dds")), &[2_u8; 3]);
        write(&root.join("PackA").join(format!("{hash}.png")), &[3_u8; 2]);
        let manager = TexturePacksManager::for_tex_dir(root);

        // Equal priority and no order: the lexicographically later folder loads later and wins.
        let snapshot = manager.snapshot();
        assert_eq!(snapshot.conflict_count(), 1);
        let conflict = &snapshot.conflicts[0];
        assert_eq!(conflict.hash, hash);
        assert_eq!(conflict.winner.source, "PackB");
        assert_eq!(conflict.others.len(), 2);
        assert!(conflict
            .others
            .iter()
            .any(|item| item.source == "PackA" && item.is_dds));
        assert!(conflict
            .others
            .iter()
            .any(|item| item.source == "PackA" && !item.is_dds));

        // _order.json index 0 wins conflicts.
        write(
            &root.join(ORDER_FILE),
            br#"{"order":["PackA","PackB"],"disabled":[]}"#,
        );
        let snapshot = manager.snapshot();
        assert_eq!(snapshot.conflicts[0].winner.source, "PackA");
        assert!(snapshot.conflicts[0].winner.is_dds);

        let moved = manager.move_pack("PackB", true).unwrap();
        assert_eq!(moved.conflicts[0].winner.source, "PackB");

        // A root loose file always wins over any pack, and only DDS beats PNG in the same pack.
        write(&root.join(format!("{hash}.png")), &[4_u8; 9]);
        let snapshot = manager.snapshot();
        assert_eq!(snapshot.conflicts[0].winner.source, "root");
        assert_eq!(snapshot.conflicts[0].winner.file, format!("{hash}.png"));
        assert!(snapshot
            .root_loose
            .iter()
            .any(|file| { file.recognized && file.hash.as_deref() == Some("0123456789abcdef") }));
    }

    #[test]
    fn unsafe_names_and_malformed_order_are_handled_without_writes() {
        let dir = TempDir::new("unsafe");
        let root = dir.path();
        write(&root.join("PackA/0123456789abcdef.dds"), &[1_u8]);
        write(&root.join(ORDER_FILE), b"{not json");
        let manager = TexturePacksManager::for_tex_dir(root);

        let snapshot = manager.snapshot();
        assert!(!snapshot.order_present);
        assert!(snapshot.order_error.is_some());
        assert!(snapshot.pack("PackA").unwrap().enabled);

        for bad in [
            "../escape",
            "a/b",
            "a\\b",
            ".hidden",
            "Pack_disabled",
            "x:y",
            "",
        ] {
            assert!(matches!(
                manager.set_enabled(bad, true),
                Err(TexturePacksError::InvalidName(_))
            ));
            assert!(!is_safe_pack_name(bad));
        }
        assert!(matches!(
            manager.set_enabled("Missing", true),
            Err(TexturePacksError::NotFound(_))
        ));
        assert!(matches!(
            manager.reorder(&["PackA".into(), "PackA".into()]),
            Err(TexturePacksError::InvalidOrder(_))
        ));
        assert!(matches!(
            manager.reorder(&["Missing".into()]),
            Err(TexturePacksError::NotFound(_))
        ));
        // The malformed file is untouched until an explicit mutation succeeds.
        assert_eq!(
            fs::read_to_string(root.join(ORDER_FILE)).unwrap(),
            "{not json"
        );
        let fixed = manager.set_enabled("PackA", false).unwrap();
        assert!(!fixed.pack("PackA").unwrap().enabled);
        let value: Value =
            serde_json::from_str(&fs::read_to_string(root.join(ORDER_FILE)).unwrap()).unwrap();
        assert_eq!(value["order"], serde_json::json!([]));
        assert_eq!(value["disabled"], serde_json::json!(["PackA"]));
    }

    #[test]
    fn invalid_pack_json_uses_folder_defaults_and_reports_the_error() {
        let dir = TempDir::new("badmeta");
        let root = dir.path();
        write(&root.join("PackA/0123456789abcdef.dds"), &[1_u8]);
        write(&root.join("PackA/pack.json"), b"{broken");
        let manager = TexturePacksManager::for_tex_dir(root);
        let snapshot = manager.snapshot();
        let pack = snapshot.pack("PackA").unwrap();
        assert_eq!(pack.name, "PackA");
        assert!(pack.enabled);
        assert!(pack.pack_json_present);
        assert!(pack.pack_json_error.is_some());
    }

    #[test]
    fn missing_root_is_empty_and_creates_nothing() {
        let dir = TempDir::new("missing");
        let root = dir.path().join("does-not-exist");
        let manager = TexturePacksManager::for_tex_dir(&root);
        let snapshot = manager.snapshot();
        assert!(!snapshot.exists);
        assert!(snapshot.packs.is_empty());
        assert!(!root.exists());
        let configured = TexturePackPaths::for_install_root(dir.path(), "");
        assert_eq!(configured.root, dir.path().join("tex_override"));
        let explicit = TexturePackPaths::for_install_root(dir.path(), "/tmp/custom-packs");
        assert_eq!(explicit.root, PathBuf::from("/tmp/custom-packs"));
        let relative = TexturePackPaths::for_install_root(dir.path(), "packs/local");
        assert_eq!(relative.root, dir.path().join("packs/local"));
    }
}
