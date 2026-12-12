// SPDX-License-Identifier: GPL-3.0-or-later
//! Safe voice pack intake from a ZIP archive or a loose `.json` file.
//!
//! The rules deliberately mirror the mod importer:
//! * absolute paths, `..`, backslashes, symlinks, duplicate entries and over-limit archives are
//!   rejected before anything is written;
//! * only `*.json` members are installed; a `README`/`README.md`/`README.txt` is accepted and
//!   ignored (never copied into `voice_subtitles/`), every other member is ignored;
//! * a packaging wrapper folder is stripped, and packs may live at the archive root or under
//!   `voice_subtitles/`, exactly like the upstream launcher;
//! * every selected JSON is validated; if any member is invalid the whole ZIP is refused and
//!   nothing is written (no partial imports);
//! * an existing stem is a conflict unless `replace` is true; replacement captures the old file
//!   and restores it if a later write fails.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use zip::ZipArchive;

use super::validate::{validate_pack_bytes, PackMetadata, MAX_PACK_BYTES};
use super::{VoiceError, VoiceLayout};

pub const MAX_ENTRIES: usize = 10_000;
pub const MAX_UNCOMPRESSED_BYTES: u64 = 128 * 1024 * 1024;

const VOICE_DIR: &str = "voice_subtitles";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedPack {
    pub stem: String,
    pub metadata: PackMetadata,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportOutcome {
    pub installed: Vec<ImportedPack>,
    /// Stems whose previous file was replaced.
    pub replaced: Vec<String>,
    /// True when the archive contained a README (it was not copied).
    pub readme: bool,
    /// Number of installed JSON packs.
    pub files: usize,
}

impl ImportOutcome {
    pub fn stems(&self) -> Vec<&str> {
        self.installed
            .iter()
            .map(|pack| pack.stem.as_str())
            .collect()
    }
}

/// Upstream `sanitize_voice_lang_stem`: lowercase ASCII alphanumerics, `_` and `-`, max 32.
pub fn sanitize_stem(raw: &str) -> Result<String, VoiceError> {
    let stem: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|character| {
            character.is_ascii_alphanumeric() || *character == '_' || *character == '-'
        })
        .collect();
    if stem.is_empty() || stem.len() > 32 || !VoiceLayout::valid_language_code(&stem) {
        return Err(VoiceError::InvalidName(raw.to_string()));
    }
    Ok(stem)
}

fn normalize_entry(name: &str) -> Result<PathBuf, VoiceError> {
    if name.contains('\\') {
        return Err(VoiceError::UnsafePath(name.to_string()));
    }
    let path = Path::new(name);
    if path.is_absolute() {
        return Err(VoiceError::UnsafePath(name.to_string()));
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return Err(VoiceError::UnsafePath(name.to_string())),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(VoiceError::UnsafePath(name.to_string()));
    }
    Ok(out)
}

#[derive(Clone, Debug)]
struct Entry {
    index: usize,
    rel: PathBuf,
    is_dir: bool,
}

fn collect_entries(
    archive: &mut ZipArchive<File>,
) -> Result<(Vec<Entry>, Option<PathBuf>), VoiceError> {
    if archive.len() > MAX_ENTRIES {
        return Err(VoiceError::TooLarge(format!(
            "{} entries (max {MAX_ENTRIES})",
            archive.len()
        )));
    }
    let mut entries = Vec::with_capacity(archive.len());
    let mut seen = BTreeSet::new();
    let mut total = 0u64;
    for index in 0..archive.len() {
        let file = archive
            .by_index(index)
            .map_err(|error| VoiceError::Zip(error.to_string()))?;
        let rel = normalize_entry(file.name())?;
        if file
            .unix_mode()
            .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            return Err(VoiceError::Symlink(file.name().to_string()));
        }
        if !file.is_dir() {
            total = total.saturating_add(file.size());
            if total > MAX_UNCOMPRESSED_BYTES {
                return Err(VoiceError::TooLarge(format!(
                    "{total} uncompressed bytes (max {MAX_UNCOMPRESSED_BYTES})"
                )));
            }
        }
        let key = rel.to_string_lossy().to_string();
        if !seen.insert(key.clone()) {
            return Err(VoiceError::Duplicate(key));
        }
        entries.push(Entry {
            index,
            rel,
            is_dir: file.is_dir(),
        });
    }

    let firsts: BTreeSet<&std::ffi::OsStr> = entries
        .iter()
        .filter_map(|entry| {
            entry
                .rel
                .components()
                .next()
                .and_then(|component| match component {
                    Component::Normal(part) => Some(part),
                    _ => None,
                })
        })
        .collect();
    let has_root_file = entries
        .iter()
        .any(|entry| entry.rel.components().count() == 1 && !entry.is_dir);
    let outer = if firsts.len() == 1 && !has_root_file {
        let first = firsts.into_iter().next().unwrap();
        let lower = first.to_string_lossy().to_ascii_lowercase();
        if lower == VOICE_DIR || lower.starts_with("readme") {
            None
        } else {
            Some(PathBuf::from(first))
        }
    } else {
        None
    };
    Ok((entries, outer))
}

fn strip_outer<'a>(rel: &'a Path, outer: Option<&Path>) -> Option<&'a Path> {
    match outer {
        Some(root) => rel.strip_prefix(root).ok(),
        None => Some(rel),
    }
}

/// The file name to install, or `None` when the member is not a pack at the supported depth.
fn selected_name(rel: &Path, outer: Option<&Path>) -> Option<String> {
    let rel = strip_outer(rel, outer)?;
    let components: Vec<Component<'_>> = rel.components().collect();
    let name = match components.as_slice() {
        [Component::Normal(name)] => *name,
        [Component::Normal(first), Component::Normal(name)]
            if first.to_string_lossy().eq_ignore_ascii_case(VOICE_DIR) =>
        {
            *name
        }
        _ => return None,
    };
    Some(name.to_string_lossy().to_string())
}

fn is_json(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
}

fn is_readme(name: &str) -> bool {
    name.to_ascii_lowercase().starts_with("readme")
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), VoiceError> {
    let parent = target
        .parent()
        .ok_or_else(|| VoiceError::Io(format!("{} has no parent directory", target.display())))?;
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("pack");
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(".{name}.tmp-{}-{counter}", std::process::id()));
    if let Err(error) = fs::write(&temporary, bytes) {
        let _ = fs::remove_file(&temporary);
        return Err(VoiceError::Io(error.to_string()));
    }
    if let Err(error) = crate::mods::state::set_file_mode(&temporary, 0o644) {
        let _ = fs::remove_file(&temporary);
        return Err(VoiceError::Io(error.to_string()));
    }
    if let Err(error) = fs::rename(&temporary, target) {
        let _ = fs::remove_file(&temporary);
        return Err(VoiceError::Io(error.to_string()));
    }
    Ok(())
}

fn commit_packs(
    root: &Path,
    packs: Vec<(String, Vec<u8>, PackMetadata)>,
    replace: bool,
    readme: bool,
) -> Result<ImportOutcome, VoiceError> {
    if packs.is_empty() {
        return Err(VoiceError::Empty(
            "the voice pack selection contains no .json pack".into(),
        ));
    }
    fs::create_dir_all(root).map_err(|error| VoiceError::Io(error.to_string()))?;

    let mut stems = BTreeSet::new();
    for (stem, _, _) in &packs {
        if !stems.insert(stem.clone()) {
            return Err(VoiceError::Duplicate(stem.clone()));
        }
    }
    let conflicts: Vec<String> = packs
        .iter()
        .filter(|(stem, _, _)| root.join(format!("{stem}.json")).exists())
        .map(|(stem, _, _)| stem.clone())
        .collect();
    if !conflicts.is_empty() && !replace {
        return Err(VoiceError::Conflict(conflicts));
    }

    let mut backups: Vec<crate::mods::state::Backup> = Vec::new();
    let mut written: Vec<PathBuf> = Vec::new();
    let result = (|| -> Result<(), VoiceError> {
        for (stem, bytes, _) in &packs {
            let target = root.join(format!("{stem}.json"));
            if target.exists() {
                let backup = crate::mods::state::Backup::capture(&target)
                    .map_err(|error| VoiceError::Io(error.to_string()))?
                    .ok_or_else(|| {
                        VoiceError::Io(format!("could not back up {}", target.display()))
                    })?;
                backups.push(backup);
            }
            write_atomic(&target, bytes)?;
            written.push(target);
        }
        Ok(())
    })();

    match result {
        Ok(()) => {
            for backup in backups {
                let _ = backup.discard();
            }
            Ok(ImportOutcome {
                installed: packs
                    .into_iter()
                    .map(|(stem, _, metadata)| ImportedPack { stem, metadata })
                    .collect(),
                replaced: conflicts,
                readme,
                files: written.len(),
            })
        }
        Err(error) => {
            for target in &written {
                let _ = fs::remove_file(target);
            }
            for backup in backups.into_iter().rev() {
                let _ = backup.restore();
            }
            Err(error)
        }
    }
}

/// Import one loose `.json` file into `root`.
pub fn import_json(root: &Path, source: &Path, replace: bool) -> Result<ImportOutcome, VoiceError> {
    let extension = source
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    if !extension.eq_ignore_ascii_case("json") {
        return Err(VoiceError::UnsupportedType(
            source
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| source.display().to_string()),
        ));
    }
    let raw_stem = source
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| VoiceError::InvalidName(source.display().to_string()))?;
    let stem = sanitize_stem(raw_stem)?;
    let size = fs::metadata(source)
        .map_err(|error| VoiceError::Io(error.to_string()))?
        .len();
    if size > MAX_PACK_BYTES {
        return Err(VoiceError::TooLarge(format!(
            "{} is {size} bytes (max {MAX_PACK_BYTES})",
            source.display()
        )));
    }
    let bytes = fs::read(source).map_err(|error| VoiceError::Io(error.to_string()))?;
    let metadata = validate_pack_bytes(&source.display().to_string(), &bytes)?;
    commit_packs(root, vec![(stem, bytes, metadata)], replace, false)
}

/// Import every `*.json` pack from a ZIP archive into `root`.
pub fn import_zip(
    root: &Path,
    archive_path: &Path,
    replace: bool,
) -> Result<ImportOutcome, VoiceError> {
    let file = File::open(archive_path).map_err(|error| VoiceError::Io(error.to_string()))?;
    let mut archive = ZipArchive::new(file).map_err(|error| VoiceError::Zip(error.to_string()))?;
    let (entries, outer) = collect_entries(&mut archive)?;

    let mut readme = false;
    let mut candidates: Vec<(usize, String, String)> = Vec::new();
    for entry in &entries {
        if entry.is_dir {
            continue;
        }
        let Some(name) = selected_name(&entry.rel, outer.as_deref()) else {
            continue;
        };
        if is_json(&name) {
            candidates.push((entry.index, entry.rel.display().to_string(), name));
        } else if is_readme(&name) {
            readme = true;
        }
    }
    if candidates.is_empty() {
        return Err(VoiceError::Empty(
            "the voice pack archive contains no .json pack at the root or under voice_subtitles/"
                .into(),
        ));
    }

    let mut packs = Vec::with_capacity(candidates.len());
    let mut stems = BTreeSet::new();
    for (index, display, name) in candidates {
        let raw_stem = Path::new(&name)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or_else(|| VoiceError::InvalidName(name.clone()))?;
        let stem = sanitize_stem(raw_stem)?;
        if !stems.insert(stem.clone()) {
            return Err(VoiceError::Duplicate(stem));
        }
        let mut source = archive
            .by_index(index)
            .map_err(|error| VoiceError::Zip(error.to_string()))?;
        if source.size() > MAX_PACK_BYTES {
            return Err(VoiceError::TooLarge(format!(
                "{display} is {} bytes (max {MAX_PACK_BYTES})",
                source.size()
            )));
        }
        let mut bytes = Vec::new();
        source
            .read_to_end(&mut bytes)
            .map_err(|error| VoiceError::Io(error.to_string()))?;
        let metadata = validate_pack_bytes(&display, &bytes)?;
        packs.push((stem, bytes, metadata));
    }

    commit_packs(root, packs, replace, readme)
}

/// Validate and atomically install already-downloaded bytes under `root`.
pub fn install_json_bytes(
    root: &Path,
    file: &str,
    raw_stem: &str,
    bytes: Vec<u8>,
    replace: bool,
) -> Result<ImportOutcome, VoiceError> {
    let stem = sanitize_stem(raw_stem)?;
    let metadata = validate_pack_bytes(file, &bytes)?;
    commit_packs(root, vec![(stem, bytes, metadata)], replace, false)
}

/// Official standalone English voice-subtitle JSON, independent of the translation archive.
pub const UNBURGER_VOICE_URL: &str =
    "https://raw.githubusercontent.com/rsc-pl/Xenoblade-2-Unburger/refs/heads/master/voice_subtitles/unburger_en.json";
/// The only stem the official standalone download may install.
pub const UNBURGER_VOICE_STEM: &str = "unburger_en";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteImport {
    pub outcome: ImportOutcome,
    pub sha256: String,
    pub source: String,
}

/// Download one official standalone JSON document and install it atomically.
///
/// The full body is validated before anything is written; `replace` follows the same conflict
/// contract as a local import. Network access is injected so `cargo test` stays socket-free.
pub fn install_remote_json(
    root: &Path,
    url: &str,
    http: &dyn crate::proton_manager::http::HttpTransport,
    replace: bool,
) -> Result<RemoteImport, VoiceError> {
    let text = http
        .get_text(url)
        .map_err(|error| VoiceError::Io(format!("could not download {url}: {error}")))?;
    let bytes = text.into_bytes();
    let remote_name = Path::new(url)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(UNBURGER_VOICE_STEM);
    let raw_stem = Path::new(remote_name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| VoiceError::InvalidName(remote_name.to_string()))?;
    let stem = sanitize_stem(raw_stem)?;
    if stem != UNBURGER_VOICE_STEM {
        return Err(VoiceError::InvalidName(format!(
            "{stem:?} is not the official voice pack stem {UNBURGER_VOICE_STEM:?}"
        )));
    }
    let metadata = validate_pack_bytes(remote_name, &bytes)?;
    let sha256 = crate::setup::native_link::sha256_hex(&bytes);
    let outcome = commit_packs(root, vec![(stem, bytes, metadata)], replace, false)?;
    Ok(RemoteImport {
        outcome,
        sha256,
        source: url.to_string(),
    })
}

/// Dispatch by extension. Anything that is not `.zip` or `.json` is refused with a clear error.
pub fn import_path(root: &Path, path: &Path, replace: bool) -> Result<ImportOutcome, VoiceError> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "json" => import_json(root, path, replace),
        "zip" => import_zip(root, path, replace),
        _ => Err(VoiceError::UnsupportedType(
            path.file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| path.display().to_string()),
        )),
    }
}

/// Exposed for tests that need an empty directory without touching user data.
pub fn ensure_root(root: &Path) -> io::Result<()> {
    fs::create_dir_all(root)
}
