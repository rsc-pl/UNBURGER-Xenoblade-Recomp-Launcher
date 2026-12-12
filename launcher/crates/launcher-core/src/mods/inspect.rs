// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only inventory of `mods/` and the rebuild facts derived from it.
//!
//! A snapshot answers, per installed mod: what it contains (RomFS / ARH-ARD archive records /
//! DLC LayeredFS / code patch / cheats), whether it is enabled, which files it overrides, which
//! patches target which ExeFS module, which options and cheats exist, and whether the current
//! state differs from the last setup run. Conflicts are per logical path (or per ExeFS module) and
//! follow `[mods] order`: top of the list wins.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::cheat::{parse_cheat_file, CheatItem};
use super::conflicts::{compute_conflicts, ConflictGroup, ModConflict};
use super::options::{parse_mod_json, ModOptionSpec};
use super::patch::{
    build_id_matches, parse_ips, parse_pchtxt, read_nso_info, sha256_hex, IpsMagic, NsoInfo,
    APP_ID, RETAIL_BUILD_ID, TARGET_MAIN_BUILD_ID_40,
};
use super::state::{read_cheats_enabled, read_choices, read_mods_state, ModsState};

pub const NS2_COMMON_BDAT_TABLES: u32 = 926;
pub const NS1_COMMON_BDAT_TABLES: u32 = 844;
#[allow(dead_code)]
pub const SUPPORTED_GAME_VERSION: &str = "3.0.1";

/// Paths the mod manager reads. `save` is recorded so deletion can prove it never leaves `mods/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModsPaths {
    pub root: PathBuf,
    pub config: PathBuf,
    pub exefs: PathBuf,
    pub build: PathBuf,
    pub logs: PathBuf,
    pub save: PathBuf,
}

impl ModsPaths {
    pub fn from_layout(layout: &crate::storage::StorageLayout) -> Self {
        Self {
            root: layout.shared.mods.clone(),
            config: layout.shared.config.clone(),
            exefs: layout.shared.exefs.clone(),
            // The M3 state is shared by both targets: the patched ExeFS and the lift inputs are
            // the same files, so `m3_pending.json`/`m3_applied.json` live under the shared
            // `build/` directory. A native manifest lives under `build/native/`, but it is link
            // evidence, not a second M3 state. Reading the platform build dir here made the
            // native snapshot compare every module against a non-existent
            // `build/native/m3_applied.json`, so Play stayed blocked on "Mod rebuild pending"
            // forever even after a verified native link.
            build: layout.shared.root.join("build"),
            logs: layout.platform.logs_dir.clone(),
            save: layout.shared.save.clone(),
        }
    }

    pub fn for_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            root: root.join("mods"),
            config: root.join("nxrt.ini"),
            exefs: root.join("exefs"),
            build: root.join("build"),
            logs: root.join("work").join("logs"),
            save: root.join("save"),
        }
    }

    pub fn setup_log(&self) -> PathBuf {
        self.logs
            .parent()
            .map(|work| work.join("setup.log"))
            .unwrap_or_else(|| self.logs.join("setup.log"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ModKind {
    RomFs,
    Archive,
    DlcLayeredFs,
    CodePatch,
    Cheats,
    Empty,
}

impl ModKind {
    pub const fn label(self) -> &'static str {
        match self {
            ModKind::RomFs => "RomFS",
            ModKind::Archive => "ARH/ARD",
            ModKind::DlcLayeredFs => "DLC LayeredFS",
            ModKind::CodePatch => "Code patch",
            ModKind::Cheats => "Cheats",
            ModKind::Empty => "Empty",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModHealth {
    Green,
    Yellow,
    Red,
    Off,
}

impl ModHealth {
    pub const fn label(self) -> &'static str {
        match self {
            ModHealth::Green => "Active",
            ModHealth::Yellow => "Active with warnings",
            ModHealth::Red => "Inactive",
            ModHealth::Off => "Disabled",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModCaps {
    pub logical_paths: usize,
    pub archive_records: usize,
    pub code_patches: usize,
    pub unmatched_patches: usize,
    pub cheats_memory: usize,
    pub cheats_code: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModItem {
    pub folder: String,
    pub name: String,
    pub version: String,
    pub game: String,
    pub author: String,
    pub description: String,
    pub enabled: bool,
    pub rank: usize,
    pub kinds: Vec<ModKind>,
    pub health: ModHealth,
    /// Stable machine-readable reason: active / warning / pending_rebuild / incompatible /
    /// version_mismatch / empty / disabled.
    pub health_reason: String,
    pub meta_error: Option<String>,
    pub version_mismatch: bool,
    pub empty: bool,
    pub bdat_error: Option<String>,
    pub options: Vec<ModOptionSpec>,
    pub cheats: Vec<CheatItem>,
    pub caps: ModCaps,
    pub pending_rebuild: bool,
    pub conflict_count: usize,
    pub conflicts: Vec<ModConflict>,
    pub dlc_layeredfs: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebuildPolicy {
    /// The native Linux Zig link policy: code patches invalidate only affected modules and the
    /// native link is the default link step.
    Native,
}

impl RebuildPolicy {
    pub const fn label(self) -> &'static str {
        match self {
            RebuildPolicy::Native => "native",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RebuildPlan {
    /// Modules whose desired fingerprint differs from `build/m3_applied.json`.
    pub affected_modules: Vec<String>,
    /// Modules recorded as pending in `nxrt.ini`.
    pub pending_modules: Vec<String>,
    /// Last applied fingerprint per module.
    pub applied: BTreeMap<String, String>,
    /// Desired fingerprint per module.
    pub desired: BTreeMap<String, String>,
    pub policy: Option<RebuildPolicy>,
}

impl RebuildPlan {
    pub fn needs_rebuild(&self) -> bool {
        !self.affected_modules.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct M3Facts {
    pub active: bool,
    pub applied_sources: Vec<String>,
    pub unmatched_sources: Vec<String>,
    pub module_fingerprints: BTreeMap<String, String>,
    /// `build/m3_pending.json` exists when Setup staged a rebuild.
    pub pending_active: bool,
    pub pending_modules: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModsSnapshot {
    pub mods_dir: PathBuf,
    pub main_build_id: String,
    pub has_exefs_patched: bool,
    pub needs_rebuild: bool,
    pub rebuild_modules: Vec<String>,
    pub pending_modules: Vec<String>,
    pub mods: Vec<ModItem>,
    pub conflicts: Vec<ConflictGroup>,
    pub m3: M3Facts,
}

impl ModsSnapshot {
    pub fn enabled_count(&self) -> usize {
        self.mods.iter().filter(|item| item.enabled).count()
    }

    pub fn disabled_count(&self) -> usize {
        self.mods.iter().filter(|item| !item.enabled).count()
    }

    pub fn pending_count(&self) -> usize {
        self.mods.iter().filter(|item| item.pending_rebuild).count()
    }

    pub fn conflict_count(&self) -> usize {
        self.conflicts.len()
    }

    pub fn find(&self, folder: &str) -> Option<&ModItem> {
        self.mods.iter().find(|item| item.folder == folder)
    }

    /// True when the detected `main` NSO0 Build ID is the retail 3.0.1 target. A 16-hex retail
    /// prefix or the 40-hex target ID both count.
    pub fn main_build_id_is_target(&self) -> bool {
        super::patch::is_target_main(&self.main_build_id)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModLogView {
    pub file: PathBuf,
    pub lines: Vec<String>,
    pub total_matched: usize,
    pub m3: M3Facts,
    pub setup_tail: Vec<String>,
}

impl ModLogView {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn has_lines(&self) -> bool {
        !self.lines.is_empty() || !self.setup_tail.is_empty()
    }
}

/// `NXRT_FS_MODS` value that makes the runtime skip RomFS mods and runtime cheats.
pub const SAFE_MODE_MODS: &str = "__safe_mode_no_mods__";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SafeModePlan {
    pub env: BTreeMap<String, String>,
    pub mods_dir: PathBuf,
    pub note: String,
}

impl SafeModePlan {
    pub fn env_pairs(&self) -> Vec<(String, String)> {
        self.env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }
}

fn hex_sha256(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    format!("{:x}", hasher.finalize())
}

pub fn discover_mod_folders(root: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || !entry.path().is_dir() {
                return None;
            }
            Some(name)
        })
        .collect();
    names.sort_by_key(|name| name.to_ascii_lowercase());
    names
}

pub fn resolve_order(present: &[String], ini_order: &[String]) -> Vec<String> {
    let present_set: BTreeSet<&str> = present.iter().map(String::as_str).collect();
    let mut out = Vec::with_capacity(present.len());
    let mut seen = BTreeSet::new();
    for name in ini_order {
        if present_set.contains(name.as_str()) && seen.insert(name.clone()) {
            out.push(name.clone());
        }
    }
    for name in present {
        if seen.insert(name.clone()) {
            out.push(name.clone());
        }
    }
    out
}

pub fn base_romfs_dir(mod_dir: &Path) -> Option<PathBuf> {
    let mut candidates = vec![
        mod_dir.join("romfs"),
        mod_dir
            .join("atmosphere")
            .join("contents")
            .join(APP_ID)
            .join("romfs"),
        mod_dir.join("contents").join(APP_ID).join("romfs"),
        mod_dir.join(APP_ID).join("romfs"),
    ];
    if let Ok(entries) = fs::read_dir(mod_dir.join("atmosphere").join("contents")) {
        for entry in entries.flatten() {
            if entry.path().join("romfs").is_dir() {
                candidates.push(entry.path().join("romfs"));
            }
        }
    }
    candidates.into_iter().find(|path| path.is_dir())
}

pub fn patch_roots(mod_dir: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for candidate in [
        mod_dir.join("exefs"),
        mod_dir
            .join("atmosphere")
            .join("contents")
            .join(APP_ID)
            .join("exefs"),
        mod_dir.join("contents").join(APP_ID).join("exefs"),
        mod_dir.join(APP_ID).join("exefs"),
    ] {
        if candidate.is_dir() {
            roots.push(candidate);
        }
    }
    let atmosphere_patches = mod_dir.join("atmosphere").join("exefs_patches");
    if atmosphere_patches.is_dir() {
        if let Ok(entries) = fs::read_dir(&atmosphere_patches) {
            let mut subdirectories: Vec<PathBuf> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_dir())
                .collect();
            subdirectories.sort();
            roots.extend(subdirectories);
        }
        roots.push(atmosphere_patches);
    }
    roots
}

pub fn cheat_roots(mod_dir: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for candidate in [
        mod_dir.join("cheats"),
        mod_dir
            .join("atmosphere")
            .join("contents")
            .join(APP_ID)
            .join("cheats"),
        mod_dir.join("contents").join(APP_ID).join("cheats"),
        mod_dir.join(APP_ID).join("cheats"),
    ] {
        if candidate.is_dir() {
            roots.push(candidate);
        }
    }
    roots
}

pub fn collect_tree_logical_paths(root: &Path) -> BTreeSet<String> {
    fn walk(base: &Path, current: &Path, out: &mut BTreeSet<String>) {
        let Ok(entries) = fs::read_dir(current) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            if path.is_dir() {
                walk(base, &path, out);
            } else if path.is_file() {
                if let Ok(relative) = path.strip_prefix(base) {
                    let logical = relative
                        .to_string_lossy()
                        .replace('\\', "/")
                        .to_ascii_lowercase();
                    if !logical.is_empty() {
                        out.insert(logical);
                    }
                }
            }
        }
    }
    let mut out = BTreeSet::new();
    if root.is_dir() {
        walk(root, root, &mut out);
    }
    out
}

pub fn has_archive_content(root: &Path) -> bool {
    if root.join("bf2.ard").is_dir()
        || root.join("ard").is_dir()
        || root.join("append.bin").is_file()
    {
        return true;
    }
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir()
                && path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("ard"))
            {
                return true;
            }
        }
    }
    false
}

fn archive_record_count(layers: &[PathBuf]) -> usize {
    fn walk(current: &Path, out: &mut usize) {
        let Ok(entries) = fs::read_dir(current) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.is_file() {
                let extension = path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if extension == "arh" || extension == "ard" {
                    *out += 1;
                }
            }
        }
    }
    let mut count = 0;
    for layer in layers {
        if has_archive_content(layer) {
            walk(layer, &mut count);
        }
    }
    count
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BdatCheck {
    Ok { tables: u32, compressed: bool },
    Mismatch { tables: u32, compressed: bool },
    Invalid(String),
}

fn inspect_common_bdat(path: &Path) -> BdatCheck {
    let Ok(mut file) = fs::File::open(path) else {
        return BdatCheck::Invalid("cannot open common.bdat".into());
    };
    let mut head = [0u8; 0x30];
    let read = match file.read(&mut head) {
        Ok(read) => read,
        Err(error) => return BdatCheck::Invalid(format!("cannot read common.bdat: {error}")),
    };
    if read < 8 {
        return BdatCheck::Invalid("common.bdat is too small (< 8 bytes)".into());
    }
    if &head[..4] == b"xbc1" {
        if read < 0x30 {
            return BdatCheck::Invalid("truncated xbc1 header in common.bdat".into());
        }
        let mut decoder = flate2::read::ZlibDecoder::new(file);
        let mut raw = [0u8; 8];
        if let Err(error) = decoder.read_exact(&mut raw) {
            return BdatCheck::Invalid(format!("failed to decompress xbc1 common.bdat: {error}"));
        }
        let tables = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
        return if tables == NS2_COMMON_BDAT_TABLES {
            BdatCheck::Ok {
                tables,
                compressed: true,
            }
        } else {
            BdatCheck::Mismatch {
                tables,
                compressed: true,
            }
        };
    }
    let tables = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
    if tables == NS2_COMMON_BDAT_TABLES {
        BdatCheck::Ok {
            tables,
            compressed: false,
        }
    } else {
        BdatCheck::Mismatch {
            tables,
            compressed: false,
        }
    }
}

fn check_layers_common_bdat(layers: &[PathBuf]) -> Option<String> {
    fn find(dir: &Path) -> Option<PathBuf> {
        let entries = fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(hit) = find(&path) {
                    return Some(hit);
                }
            } else if path.is_file()
                && entry
                    .file_name()
                    .to_string_lossy()
                    .eq_ignore_ascii_case("common.bdat")
            {
                return Some(path);
            }
        }
        None
    }
    for layer in layers {
        if let Some(bdat) = find(layer) {
            match inspect_common_bdat(&bdat) {
                BdatCheck::Ok { .. } => {}
                BdatCheck::Mismatch { tables, .. } => {
                    return Some(format!(
                        "common.bdat has {tables} tables (NS2 3.0.1 requires {NS2_COMMON_BDAT_TABLES}; NS1 has {NS1_COMMON_BDAT_TABLES})"
                    ));
                }
                BdatCheck::Invalid(message) => return Some(message),
            }
        }
    }
    None
}

/// True when the mod carries a DLC-style LayeredFS tree instead of only the base game overlay.
pub fn has_dlc_layeredfs(mod_dir: &Path) -> bool {
    if mod_dir.join("aoc").is_dir() {
        return true;
    }
    for base in [
        mod_dir.join("atmosphere").join("contents"),
        mod_dir.join("contents"),
    ] {
        let Ok(entries) = fs::read_dir(base) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.eq_ignore_ascii_case(APP_ID) {
                continue;
            }
            if name.len() >= 16 && name.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                let candidate = entry.path();
                if candidate.join("romfs").is_dir() || candidate.join("cheats").is_dir() {
                    return true;
                }
            }
        }
    }
    false
}

fn read_exefs_info(exefs: &Path) -> BTreeMap<String, NsoInfo> {
    let Ok(entries) = fs::read_dir(exefs) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if let Some(info) = read_nso_info(&path) {
            out.insert(entry.file_name().to_string_lossy().to_string(), info);
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DiscoveredPatch {
    source: String,
    sha256: String,
    build_id: String,
}

fn scan_mod_patches(mod_name: &str, mod_dir: &Path) -> Vec<DiscoveredPatch> {
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut out = Vec::new();
    for root in patch_roots(mod_dir) {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .collect();
        files.sort();
        for path in files {
            let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if !seen.insert(canonical) {
                continue;
            }
            let Some(extension) = path
                .extension()
                .and_then(|extension| extension.to_str())
                .map(|extension| extension.to_ascii_lowercase())
            else {
                continue;
            };
            let Ok(raw) = fs::read(&path) else {
                continue;
            };
            let sha = sha256_hex(&raw);
            let file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_string();
            if extension == "pchtxt" {
                let info = parse_pchtxt(&String::from_utf8_lossy(&raw));
                if info.valid {
                    out.push(DiscoveredPatch {
                        source: format!("{mod_name}:{file_name}"),
                        sha256: sha,
                        build_id: info.build_id,
                    });
                }
            } else if extension == "ips" {
                let stem = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .unwrap_or_default()
                    .to_string();
                if let Ok(info) = parse_ips(&raw, &stem) {
                    if !matches!(info.magic, IpsMagic::Ips | IpsMagic::Ips32) {
                        continue;
                    }
                    out.push(DiscoveredPatch {
                        source: format!("{mod_name}:{file_name}"),
                        sha256: sha,
                        build_id: info.build_id,
                    });
                }
            }
        }
    }
    out
}

struct ScannedCheats {
    items: Vec<CheatItem>,
    code_patches: Vec<DiscoveredPatch>,
}

fn scan_mod_cheats(
    mod_name: &str,
    mod_dir: &Path,
    main_build_id: Option<&str>,
    main_text_end: u64,
    enabled_titles: Option<&BTreeSet<String>>,
) -> ScannedCheats {
    let mut out = ScannedCheats {
        items: Vec::new(),
        code_patches: Vec::new(),
    };
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    for root in cheat_roots(mod_dir) {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("txt"))
            })
            .collect();
        files.sort();
        for path in files {
            let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if !seen.insert(canonical) {
                continue;
            }
            let stem = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if let Some(main_build_id) = main_build_id {
                if stem.len() < 16
                    || !stem.bytes().all(|byte| byte.is_ascii_hexdigit())
                    || !main_build_id.to_ascii_lowercase().starts_with(&stem)
                {
                    continue;
                }
            }
            let items = parse_cheat_file(&path, main_text_end, enabled_titles);
            let file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_string();
            for item in &items {
                if item.enabled && item.kind == crate::mods::cheat::CheatKind::Code {
                    out.code_patches.push(DiscoveredPatch {
                        source: format!("{mod_name}:{file_name}#{}", item.title),
                        sha256: hex_sha256(
                            format!("{mod_name}:{file_name}#{}", item.title).as_bytes(),
                        ),
                        build_id: main_build_id.unwrap_or(RETAIL_BUILD_ID).to_string(),
                    });
                }
            }
            out.items.extend(items);
        }
    }
    out
}

fn read_m3_applied(build: &Path) -> BTreeMap<String, String> {
    let Ok(text) = fs::read_to_string(build.join("m3_applied.json")) else {
        return BTreeMap::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    if let Some(modules) = value.get("modules").and_then(serde_json::Value::as_object) {
        for (module, fingerprint) in modules {
            if let Some(fingerprint) = fingerprint.as_str() {
                out.insert(module.clone(), fingerprint.to_string());
            }
        }
    }
    out
}

pub fn read_m3_facts(build: &Path) -> M3Facts {
    let mut facts = M3Facts {
        module_fingerprints: read_m3_applied(build),
        ..M3Facts::default()
    };
    if let Ok(text) = fs::read_to_string(build.join("exefs-patched").join("m3_state.json")) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
            facts.active = value
                .get("active")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            if let Some(applied) = value.get("applied").and_then(serde_json::Value::as_array) {
                for entry in applied {
                    if let Some(source) = entry.get("source").and_then(serde_json::Value::as_str) {
                        facts.applied_sources.push(source.to_string());
                    }
                }
            }
            if let Some(unmatched) = value.get("unmatched").and_then(serde_json::Value::as_array) {
                for entry in unmatched {
                    if let Some(source) = entry.get("source").and_then(serde_json::Value::as_str) {
                        facts.unmatched_sources.push(source.to_string());
                    }
                }
            }
        }
    }
    if let Ok(text) = fs::read_to_string(build.join("m3_pending.json")) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
            facts.pending_active = value
                .get("active")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            if let Some(modules) = value.get("modules").and_then(serde_json::Value::as_object) {
                for (module, fingerprint) in modules {
                    if let Some(fingerprint) = fingerprint.as_str() {
                        facts
                            .pending_modules
                            .insert(module.clone(), fingerprint.to_string());
                    }
                }
            }
        }
    }
    facts
}

fn find_latest_log(paths: &ModsPaths) -> Option<PathBuf> {
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    if let Ok(entries) = fs::read_dir(&paths.logs) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if !(name.starts_with("play-") && name.ends_with(".log")) {
                continue;
            }
            let modified = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            candidates.push((modified, path));
        }
    }
    for name in ["nxrt.log", "fefw.log"] {
        let path = paths.root.parent().unwrap_or(&paths.root).join(name);
        if path.is_file() {
            let modified = fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            candidates.push((modified, path));
        }
    }
    candidates.sort_by_key(|(modified, _)| *modified);
    candidates.pop().map(|(_, path)| path)
}

fn read_tail(path: &Path, limit: usize) -> Vec<String> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let lines: Vec<String> = text.lines().map(ToOwned::to_owned).collect();
    let start = lines.len().saturating_sub(limit);
    lines[start..].to_vec()
}

pub fn read_mod_log(paths: &ModsPaths) -> ModLogView {
    let m3 = read_m3_facts(&paths.build);
    let setup_tail = read_tail(&paths.setup_log(), 80);
    let Some(log_path) = find_latest_log(paths) else {
        return ModLogView {
            m3,
            setup_tail,
            ..ModLogView::default()
        };
    };
    let Ok(text) = fs::read_to_string(&log_path) else {
        return ModLogView {
            file: log_path,
            m3,
            setup_tail,
            ..ModLogView::default()
        };
    };
    let mut lines = Vec::new();
    let mut total_matched = 0usize;
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("[mods]")
            || lower.contains("[cheats]")
            || lower.contains("mods:")
            || lower.contains("cheats:")
        {
            total_matched += 1;
            if lines.len() < 500 {
                lines.push(line.to_string());
            }
        }
    }
    ModLogView {
        file: log_path,
        lines,
        total_matched,
        m3,
        setup_tail,
    }
}

fn merge_plan(
    items: &[ModItem],
    matches_by_mod: &BTreeMap<String, Vec<(String, DiscoveredPatch)>>,
    exefs_info: &BTreeMap<String, NsoInfo>,
    applied: &BTreeMap<String, String>,
    state: &ModsState,
) -> RebuildPlan {
    let mut desired: BTreeMap<String, String> = exefs_info
        .keys()
        .map(|module| (module.clone(), String::new()))
        .collect();
    for item in items.iter().rev() {
        if !item.enabled {
            continue;
        }
        let Some(matches) = matches_by_mod.get(&item.folder) else {
            continue;
        };
        for (module, patch) in matches {
            let buffer = format!("{}\t{}\n", patch.source, patch.sha256);
            desired
                .entry(module.clone())
                .and_modify(|value| value.push_str(&buffer))
                .or_insert(buffer);
        }
    }
    for value in desired.values_mut() {
        if !value.is_empty() {
            *value = hex_sha256(value.as_bytes());
        }
    }
    let mut affected_modules = Vec::new();
    let mut modules: BTreeSet<String> = desired.keys().cloned().collect();
    modules.extend(applied.keys().cloned());
    for module in modules {
        let wanted = desired.get(&module).cloned().unwrap_or_default();
        let have = applied.get(&module).cloned().unwrap_or_default();
        if wanted != have {
            affected_modules.push(module);
        }
    }
    affected_modules.sort();
    let mut pending_modules: Vec<String> = state.pending_rebuild.iter().cloned().collect();
    if state.pending_all {
        pending_modules = affected_modules.clone();
    }
    pending_modules.sort();
    RebuildPlan {
        affected_modules,
        pending_modules,
        applied: applied.clone(),
        desired,
        policy: Some(RebuildPolicy::Native),
    }
}

/// Compute a full, read-only snapshot.
pub fn compute_snapshot(paths: &ModsPaths) -> ModsSnapshot {
    let present = discover_mod_folders(&paths.root);
    let state = read_mods_state(&paths.config);
    let ordered = resolve_order(&present, &state.order);
    let choices = read_choices(&paths.root);
    let cheats_enabled = read_cheats_enabled(&paths.root);
    let exefs_info = read_exefs_info(&paths.exefs);
    let main_info = exefs_info.get("main");
    let main_build_id = main_info
        .map(|info| info.build_id.clone())
        .unwrap_or_else(|| RETAIL_BUILD_ID.to_string());
    let main_text_end = main_info.map(|info| info.text_end).unwrap_or(0);

    let mut items = Vec::with_capacity(ordered.len());
    let mut matches_by_mod: BTreeMap<String, Vec<(String, DiscoveredPatch)>> = BTreeMap::new();
    let mut path_owners: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut module_owners: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for (index, folder) in ordered.iter().enumerate() {
        let mod_dir = paths.root.join(folder);
        let enabled = !state.disabled.contains(folder);
        let parsed = parse_mod_json(&mod_dir, choices.get(folder));

        let mut layers = Vec::new();
        if let Some(base) = base_romfs_dir(&mod_dir) {
            layers.push(base);
        }
        for option in &parsed.options {
            if option.kind == super::options::OptionKind::Toggle && option.value != "true" {
                continue;
            }
            if option.path.is_empty() || option.unsafe_path {
                continue;
            }
            let candidate = mod_dir.join(&option.path);
            if candidate.is_dir() {
                layers.push(candidate);
            }
        }

        let mut logical_paths = BTreeSet::new();
        for layer in &layers {
            logical_paths.extend(collect_tree_logical_paths(layer));
        }
        let has_romfs = !logical_paths.is_empty();
        let has_archive = layers.iter().any(|layer| has_archive_content(layer));
        let dlc_layeredfs = has_dlc_layeredfs(&mod_dir);
        let bdat_error = check_layers_common_bdat(&layers);
        let archive_records = archive_record_count(&layers);

        let patches = scan_mod_patches(folder, &mod_dir);
        let mut matched = 0usize;
        let mut unmatched = 0usize;
        let mut matches: Vec<(String, DiscoveredPatch)> = Vec::new();
        for patch in patches {
            let target = exefs_info
                .iter()
                .find(|(_, info)| build_id_matches(&patch.build_id, &info.build_id))
                .map(|(module, _)| module.clone());
            match target {
                Some(module) => {
                    matched += 1;
                    matches.push((module, patch));
                }
                None => unmatched += 1,
            }
        }
        let scanned_cheats = scan_mod_cheats(
            folder,
            &mod_dir,
            Some(&main_build_id),
            main_text_end,
            cheats_enabled.get(folder),
        );
        for patch in &scanned_cheats.code_patches {
            matched += 1;
            matches.push(("main".to_string(), patch.clone()));
        }

        let empty = !has_romfs
            && !has_archive
            && matched == 0
            && unmatched == 0
            && scanned_cheats.items.is_empty();
        let mut kinds = Vec::new();
        if has_romfs {
            kinds.push(ModKind::RomFs);
        }
        if has_archive {
            kinds.push(ModKind::Archive);
        }
        if dlc_layeredfs {
            kinds.push(ModKind::DlcLayeredFs);
        }
        if matched > 0 || unmatched > 0 {
            kinds.push(ModKind::CodePatch);
        }
        if !scanned_cheats.items.is_empty() {
            kinds.push(ModKind::Cheats);
        }
        if kinds.is_empty() {
            kinds.push(ModKind::Empty);
        }

        let caps = ModCaps {
            logical_paths: logical_paths.len(),
            archive_records,
            code_patches: matched,
            unmatched_patches: unmatched,
            cheats_memory: scanned_cheats
                .items
                .iter()
                .filter(|item| item.kind == crate::mods::cheat::CheatKind::Memory)
                .count(),
            cheats_code: scanned_cheats
                .items
                .iter()
                .filter(|item| item.kind == crate::mods::cheat::CheatKind::Code)
                .count(),
        };

        if enabled {
            for path in &logical_paths {
                path_owners
                    .entry(path.clone())
                    .or_default()
                    .push(folder.clone());
            }
            for (module, _) in &matches {
                module_owners
                    .entry(module.clone())
                    .or_default()
                    .push(folder.clone());
            }
        }

        let meta = parsed.meta.clone().unwrap_or_default();
        items.push(ModItem {
            folder: folder.clone(),
            name: if meta.name.is_empty() {
                folder.clone()
            } else {
                meta.name.clone()
            },
            version: meta.version,
            game: meta.game,
            author: meta.author,
            description: meta.description,
            enabled,
            rank: index + 1,
            kinds,
            health: ModHealth::Off,
            health_reason: "disabled".into(),
            meta_error: parsed.error,
            version_mismatch: parsed.version_mismatch,
            empty,
            bdat_error,
            options: parsed.options,
            cheats: scanned_cheats.items,
            caps,
            pending_rebuild: false,
            conflict_count: 0,
            conflicts: Vec::new(),
            dlc_layeredfs,
        });
        matches_by_mod.insert(folder.clone(), matches);
    }

    let applied = read_m3_applied(&paths.build);
    let plan = merge_plan(&items, &matches_by_mod, &exefs_info, &applied, &state);
    let dirty: BTreeSet<&str> = plan.affected_modules.iter().map(String::as_str).collect();

    let (conflict_groups, per_mod_conflicts) = compute_conflicts(&path_owners, &module_owners);

    for item in &mut items {
        if item.enabled {
            if let Some(matches) = matches_by_mod.get(&item.folder) {
                item.pending_rebuild = matches
                    .iter()
                    .any(|(module, _)| dirty.contains(module.as_str()));
            }
        }
        if let Some(conflicts) = per_mod_conflicts.get(&item.folder) {
            item.conflict_count = conflicts.len();
            item.conflicts = conflicts.clone();
        }
        let has_payload = item.caps.logical_paths > 0
            || item.caps.archive_records > 0
            || item.dlc_layeredfs
            || !item.cheats.is_empty()
            || item.caps.code_patches > 0;
        let loses = item
            .conflicts
            .iter()
            .any(|conflict| conflict.role == "loses");
        let (health, reason) = if !item.enabled {
            (ModHealth::Off, "disabled")
        } else if item.empty {
            (ModHealth::Red, "empty")
        } else if item.bdat_error.is_some() {
            (ModHealth::Red, "incompatible")
        } else if item.version_mismatch {
            (ModHealth::Yellow, "version_mismatch")
        } else if item.pending_rebuild {
            (ModHealth::Yellow, "pending_rebuild")
        } else if item.caps.unmatched_patches > 0 || loses {
            (ModHealth::Yellow, "warning")
        } else if has_payload {
            (ModHealth::Green, "active")
        } else {
            (ModHealth::Yellow, "not_verified")
        };
        item.health = health;
        item.health_reason = reason.into();
    }

    let has_exefs_patched = paths
        .build
        .join("exefs-patched")
        .join("m3_state.json")
        .is_file();
    let m3 = read_m3_facts(&paths.build);
    ModsSnapshot {
        mods_dir: paths.root.clone(),
        main_build_id,
        has_exefs_patched,
        needs_rebuild: plan.needs_rebuild(),
        rebuild_modules: plan.affected_modules.clone(),
        pending_modules: plan.pending_modules.clone(),
        mods: items,
        conflicts: conflict_groups,
        m3,
    }
}

/// Compute just the rebuild plan for an existing snapshot.
pub fn rebuild_plan(paths: &ModsPaths) -> RebuildPlan {
    let snapshot = compute_snapshot(paths);
    let applied = read_m3_applied(&paths.build);
    let state = read_mods_state(&paths.config);
    let exefs_info = read_exefs_info(&paths.exefs);
    let mut matches_by_mod = BTreeMap::new();
    for item in &snapshot.mods {
        let mod_dir = paths.root.join(&item.folder);
        if !item.enabled {
            matches_by_mod.insert(item.folder.clone(), Vec::new());
            continue;
        }
        let mut matches = Vec::new();
        for patch in scan_mod_patches(&item.folder, &mod_dir) {
            if let Some((module, info)) = exefs_info
                .iter()
                .find(|(_, info)| build_id_matches(&patch.build_id, &info.build_id))
            {
                let _ = info;
                matches.push((module.clone(), patch));
            }
        }
        let cheats = scan_mod_cheats(
            &item.folder,
            &mod_dir,
            Some(&snapshot.main_build_id),
            exefs_info
                .get("main")
                .map(|info| info.text_end)
                .unwrap_or(0),
            read_cheats_enabled(&paths.root).get(&item.folder),
        );
        for patch in cheats.code_patches {
            matches.push(("main".to_string(), patch));
        }
        matches_by_mod.insert(item.folder.clone(), matches);
    }
    merge_plan(
        &snapshot.mods,
        &matches_by_mod,
        &exefs_info,
        &applied,
        &state,
    )
}

/// Target main Build ID used for diagnostics and compatibility display.
pub fn target_main_build_id() -> &'static str {
    TARGET_MAIN_BUILD_ID_40
}
