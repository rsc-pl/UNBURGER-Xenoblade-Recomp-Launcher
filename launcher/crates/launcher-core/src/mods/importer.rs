// SPDX-License-Identifier: GPL-3.0-or-later
//! Safe mod intake from a ZIP or a folder.
//!
//! This mirrors the UNBURGER archive extractor: absolute paths, `..`, backslashes, symlinks,
//! duplicate entries and over-limit archives are rejected before anything is written. Files are
//! written with mode 0644 and directories with 0755, so an executable bit inside an archive can
//! never make the launcher run a script. Nothing from an archive is executed.
//!
//! Import is transactional: files are extracted into a staging directory below `mods/`, validated
//! and only then renamed to `mods/<name>`. If a replacement was requested, the old folder is
//! captured as a [`Backup`] and restored when extraction or validation fails.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use zip::ZipArchive;

use super::state::{copy_tree, set_dir_mode, set_file_mode, Backup};

pub const MAX_ENTRIES: usize = 100_000;
pub const MAX_UNCOMPRESSED_BYTES: u64 = 2 * 1024 * 1024 * 1024;

const SEMANTIC_ROOTS: &[&str] = &["romfs", "exefs", "cheats", "atmosphere", "contents", "aoc"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportError {
    Io(String),
    Zip(String),
    UnsafePath(String),
    Symlink(String),
    TooLarge(String),
    Duplicate(String),
    InvalidName(String),
    Exists(String),
    Empty(String),
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportError::Io(message) => write!(f, "I/O error: {message}"),
            ImportError::Zip(message) => write!(f, "invalid ZIP archive: {message}"),
            ImportError::UnsafePath(path) => write!(f, "unsafe path in archive: {path}"),
            ImportError::Symlink(path) => write!(f, "symlink or special file: {path}"),
            ImportError::TooLarge(message) => write!(f, "mod exceeds the safety limit: {message}"),
            ImportError::Duplicate(path) => write!(f, "duplicate path in archive: {path}"),
            ImportError::InvalidName(name) => write!(f, "invalid mod folder name: {name:?}"),
            ImportError::Exists(name) => write!(f, "a mod named {name:?} already exists"),
            ImportError::Empty(name) => write!(f, "the mod {name:?} contains no files"),
        }
    }
}

impl std::error::Error for ImportError {}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportOutcome {
    pub name: String,
    pub files: usize,
    pub bytes: u64,
    pub has_romfs: bool,
    pub has_exefs: bool,
    pub has_cheats: bool,
    pub has_mod_json: bool,
    pub warnings: Vec<String>,
}

pub fn validate_mod_name(name: &str) -> Result<String, ImportError> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.starts_with('.')
        || trimmed.contains(['/', '\\', ':', '\t', '\n', '\r'])
    {
        return Err(ImportError::InvalidName(name.to_string()));
    }
    Ok(trimmed.to_string())
}

fn normalize_entry(name: &str) -> Result<PathBuf, ImportError> {
    if name.contains('\\') {
        return Err(ImportError::UnsafePath(name.to_string()));
    }
    let path = Path::new(name);
    if path.is_absolute() {
        return Err(ImportError::UnsafePath(name.to_string()));
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return Err(ImportError::UnsafePath(name.to_string())),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(ImportError::UnsafePath(name.to_string()));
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
) -> Result<(Vec<Entry>, Option<PathBuf>), ImportError> {
    if archive.len() > MAX_ENTRIES {
        return Err(ImportError::TooLarge(format!(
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
            .map_err(|error| ImportError::Zip(error.to_string()))?;
        let rel = normalize_entry(file.name())?;
        let mode = file.unix_mode();
        if mode.is_some_and(|mode| mode & 0o170000 == 0o120000) {
            return Err(ImportError::Symlink(file.name().to_string()));
        }
        if !file.is_dir() {
            total = total.saturating_add(file.size());
            if total > MAX_UNCOMPRESSED_BYTES {
                return Err(ImportError::TooLarge(format!(
                    "{total} uncompressed bytes (max {MAX_UNCOMPRESSED_BYTES})"
                )));
            }
        }
        let key = rel.to_string_lossy().to_string();
        if !seen.insert(key.clone()) {
            return Err(ImportError::Duplicate(key));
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
        if SEMANTIC_ROOTS.contains(&lower.as_str()) {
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

static IMPORT_COUNTER: AtomicU64 = AtomicU64::new(0);

fn staging_dir(root: &Path) -> PathBuf {
    let counter = IMPORT_COUNTER.fetch_add(1, Ordering::Relaxed);
    root.join(format!(".xc2-import-{}-{counter}", std::process::id()))
}

fn inspect_tree(root: &Path, name: &str) -> Result<ImportOutcome, ImportError> {
    let mut outcome = ImportOutcome {
        name: name.to_string(),
        ..ImportOutcome::default()
    };
    fn walk(root: &Path, current: &Path, outcome: &mut ImportOutcome) -> Result<(), ImportError> {
        for entry in fs::read_dir(current).map_err(|error| ImportError::Io(error.to_string()))? {
            let entry = entry.map_err(|error| ImportError::Io(error.to_string()))?;
            let file_type = entry
                .file_type()
                .map_err(|error| ImportError::Io(error.to_string()))?;
            if file_type.is_symlink() {
                return Err(ImportError::Symlink(entry.path().display().to_string()));
            }
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .map_err(|error| ImportError::Io(error.to_string()))?;
            let slash = relative.to_string_lossy().replace('\\', "/");
            if file_type.is_dir() {
                walk(root, &path, outcome)?;
                continue;
            }
            if !file_type.is_file() {
                return Err(ImportError::Symlink(path.display().to_string()));
            }
            outcome.files += 1;
            outcome.bytes = outcome.bytes.saturating_add(
                entry
                    .metadata()
                    .map_err(|error| ImportError::Io(error.to_string()))?
                    .len(),
            );
            if slash == "mod.json" {
                outcome.has_mod_json = true;
            }
            if slash.starts_with("romfs/")
                || slash.starts_with("contents/")
                || slash.starts_with("atmosphere/")
                || slash.starts_with("aoc/")
            {
                outcome.has_romfs = true;
            }
            if slash.starts_with("exefs/") || slash.contains("/exefs/") {
                outcome.has_exefs = true;
            }
            if slash.starts_with("cheats/") || slash.contains("/cheats/") {
                outcome.has_cheats = true;
            }
        }
        Ok(())
    }
    walk(root, root, &mut outcome)?;
    if outcome.files == 0 {
        return Err(ImportError::Empty(name.to_string()));
    }
    Ok(outcome)
}

fn normalize_modes(root: &Path) -> Result<(), ImportError> {
    for entry in fs::read_dir(root).map_err(|error| ImportError::Io(error.to_string()))? {
        let entry = entry.map_err(|error| ImportError::Io(error.to_string()))?;
        let file_type = entry
            .file_type()
            .map_err(|error| ImportError::Io(error.to_string()))?;
        if file_type.is_symlink() {
            return Err(ImportError::Symlink(entry.path().display().to_string()));
        }
        if file_type.is_dir() {
            set_dir_mode(&entry.path(), 0o755)
                .map_err(|error| ImportError::Io(error.to_string()))?;
            normalize_modes(&entry.path())?;
        } else if file_type.is_file() {
            set_file_mode(&entry.path(), 0o644)
                .map_err(|error| ImportError::Io(error.to_string()))?;
        } else {
            return Err(ImportError::Symlink(entry.path().display().to_string()));
        }
    }
    Ok(())
}

fn commit_staging(staging: &Path, target: &Path, name: &str) -> Result<ImportOutcome, ImportError> {
    normalize_modes(staging)?;
    let outcome = inspect_tree(staging, name)?;
    fs::rename(staging, target).map_err(|error| {
        let _ = fs::remove_dir_all(staging);
        ImportError::Io(error.to_string())
    })?;
    Ok(outcome)
}

/// Import one ZIP archive. `replace` captures the previous mod folder and restores it on failure.
pub fn import_zip(
    root: &Path,
    archive_path: &Path,
    requested_name: Option<&str>,
    replace: bool,
) -> Result<ImportOutcome, ImportError> {
    fs::create_dir_all(root).map_err(|error| ImportError::Io(error.to_string()))?;
    let file = File::open(archive_path).map_err(|error| ImportError::Io(error.to_string()))?;
    let mut archive = ZipArchive::new(file).map_err(|error| ImportError::Zip(error.to_string()))?;
    let (entries, outer) = collect_entries(&mut archive)?;

    let fallback_name = archive_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("Imported mod");
    let name = validate_mod_name(requested_name.unwrap_or(fallback_name))?;
    let target = root.join(&name);
    if target.exists() && !replace {
        return Err(ImportError::Exists(name));
    }

    let staging = staging_dir(root);
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).map_err(|error| ImportError::Io(error.to_string()))?;

    let backup = if replace && target.exists() {
        Backup::capture(&target).map_err(|error| ImportError::Io(error.to_string()))?
    } else {
        None
    };
    if backup.is_some() {
        let _ = fs::remove_dir_all(&target);
    }

    let extract = (|| -> Result<(), ImportError> {
        for entry in &entries {
            let Some(relative) = strip_outer(&entry.rel, outer.as_deref()) else {
                continue;
            };
            if relative.as_os_str().is_empty() {
                continue;
            }
            let destination = staging.join(relative);
            if entry.is_dir {
                fs::create_dir_all(&destination)
                    .map_err(|error| ImportError::Io(error.to_string()))?;
                continue;
            }
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent).map_err(|error| ImportError::Io(error.to_string()))?;
            }
            let mut source = archive
                .by_index(entry.index)
                .map_err(|error| ImportError::Zip(error.to_string()))?;
            let mut output =
                File::create(&destination).map_err(|error| ImportError::Io(error.to_string()))?;
            io::copy(&mut source, &mut output)
                .map_err(|error| ImportError::Io(error.to_string()))?;
            set_file_mode(&destination, 0o644)
                .map_err(|error| ImportError::Io(error.to_string()))?;
        }
        Ok(())
    })();

    let result = extract.and_then(|()| commit_staging(&staging, &target, &name));
    match result {
        Ok(outcome) => {
            if let Some(backup) = backup {
                let _ = backup.discard();
            }
            Ok(outcome)
        }
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            let _ = fs::remove_dir_all(&target);
            if let Some(backup) = backup {
                let _ = backup.restore();
            }
            Err(error)
        }
    }
}

fn walk_copy(
    source: &Path,
    destination: &Path,
    total: &mut u64,
    entries: &mut usize,
) -> Result<(), ImportError> {
    for entry in fs::read_dir(source).map_err(|error| ImportError::Io(error.to_string()))? {
        let entry = entry.map_err(|error| ImportError::Io(error.to_string()))?;
        *entries += 1;
        if *entries > MAX_ENTRIES {
            return Err(ImportError::TooLarge(format!(
                "more than {MAX_ENTRIES} entries"
            )));
        }
        let file_type = entry
            .file_type()
            .map_err(|error| ImportError::Io(error.to_string()))?;
        if file_type.is_symlink() {
            return Err(ImportError::Symlink(entry.path().display().to_string()));
        }
        let target = destination.join(entry.file_name());
        if file_type.is_dir() {
            fs::create_dir_all(&target).map_err(|error| ImportError::Io(error.to_string()))?;
            walk_copy(&entry.path(), &target, total, entries)?;
        } else if file_type.is_file() {
            let size = entry
                .metadata()
                .map_err(|error| ImportError::Io(error.to_string()))?
                .len();
            *total = total.saturating_add(size);
            if *total > MAX_UNCOMPRESSED_BYTES {
                return Err(ImportError::TooLarge(format!(
                    "{total} bytes (max {MAX_UNCOMPRESSED_BYTES})"
                )));
            }
            fs::copy(entry.path(), &target).map_err(|error| ImportError::Io(error.to_string()))?;
            set_file_mode(&target, 0o644).map_err(|error| ImportError::Io(error.to_string()))?;
        } else {
            return Err(ImportError::Symlink(entry.path().display().to_string()));
        }
    }
    Ok(())
}

/// Import a folder. Symlinks inside the source are rejected, not followed.
pub fn import_folder(
    root: &Path,
    source: &Path,
    requested_name: Option<&str>,
    replace: bool,
) -> Result<ImportOutcome, ImportError> {
    if !source.is_dir() {
        return Err(ImportError::Io(format!(
            "{} is not a folder",
            source.display()
        )));
    }
    fs::create_dir_all(root).map_err(|error| ImportError::Io(error.to_string()))?;
    let fallback_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("Imported mod");
    let name = validate_mod_name(requested_name.unwrap_or(fallback_name))?;
    let target = root.join(&name);
    if target.exists() && !replace {
        return Err(ImportError::Exists(name));
    }

    let staging = staging_dir(root);
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).map_err(|error| ImportError::Io(error.to_string()))?;

    let backup = if replace && target.exists() {
        Backup::capture(&target).map_err(|error| ImportError::Io(error.to_string()))?
    } else {
        None
    };
    if backup.is_some() {
        let _ = fs::remove_dir_all(&target);
    }

    let mut total = 0u64;
    let mut entries = 0usize;
    let result = walk_copy(source, &staging, &mut total, &mut entries)
        .and_then(|()| commit_staging(&staging, &target, &name));
    match result {
        Ok(outcome) => {
            if let Some(backup) = backup {
                let _ = backup.discard();
            }
            Ok(outcome)
        }
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            let _ = fs::remove_dir_all(&target);
            if let Some(backup) = backup {
                let _ = backup.restore();
            }
            Err(error)
        }
    }
}

/// Re-exported so callers can copy an already validated tree (used by backup/restore tests).
pub fn copy_validated_tree(source: &Path, destination: &Path) -> Result<(), ImportError> {
    copy_tree(source, destination).map_err(|error| ImportError::Io(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn temp_dir(tag: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "xc2-mods-import-{tag}-{}-{}",
            std::process::id(),
            IMPORT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let file = File::create(path).unwrap();
        let mut archive = zip::ZipWriter::new(file);
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in entries {
            archive.start_file(*name, options).unwrap();
            archive.write_all(data).unwrap();
        }
        archive.finish().unwrap();
    }

    #[test]
    fn imports_a_zip_and_strips_the_packaging_folder() {
        let directory = temp_dir("zip");
        let archive = directory.join("BetterUI.zip");
        write_zip(
            &archive,
            &[
                ("BetterUI/romfs/menu/a.bin", b"data"),
                ("BetterUI/mod.json", b"{\"name\":\"BetterUI\"}"),
            ],
        );
        let mods = directory.join("mods");
        let outcome = import_zip(&mods, &archive, Some("BetterUI"), false).unwrap();
        assert_eq!(outcome.name, "BetterUI");
        assert_eq!(outcome.files, 2);
        assert!(mods.join("BetterUI/romfs/menu/a.bin").is_file());
        assert!(mods.join("BetterUI/mod.json").is_file());
    }

    #[test]
    fn rejects_zip_traversal_and_backslashes() {
        let directory = temp_dir("traversal");
        let archive = directory.join("bad.zip");
        write_zip(&archive, &[("../escape", b"x")]);
        assert!(matches!(
            import_zip(&directory.join("mods"), &archive, None, false),
            Err(ImportError::UnsafePath(_))
        ));
        let backslash = directory.join("backslash.zip");
        write_zip(&backslash, &[("romfs\\evil", b"x")]);
        assert!(matches!(
            import_zip(&directory.join("mods"), &backslash, None, false),
            Err(ImportError::UnsafePath(_))
        ));
    }

    #[test]
    fn rejects_duplicate_entries_and_existing_names() {
        let directory = temp_dir("duplicate");
        let archive = directory.join("dup.zip");
        write_zip(&archive, &[("romfs/a", b"1"), ("./romfs/a", b"2")]);
        assert!(matches!(
            import_zip(&directory.join("mods"), &archive, None, false),
            Err(ImportError::Duplicate(_))
        ));
        let good = directory.join("good.zip");
        write_zip(&good, &[("romfs/a", b"1")]);
        let mods = directory.join("mods");
        import_zip(&mods, &good, Some("A"), false).unwrap();
        assert!(matches!(
            import_zip(&mods, &good, Some("A"), false),
            Err(ImportError::Exists(_))
        ));
    }

    #[test]
    fn imports_a_folder_and_rejects_a_symlink() {
        let directory = temp_dir("folder");
        let source = directory.join("MyMod");
        fs::create_dir_all(source.join("romfs")).unwrap();
        fs::write(source.join("romfs/file.bin"), "data").unwrap();
        let mods = directory.join("mods");
        let outcome = import_folder(&mods, &source, None, false).unwrap();
        assert_eq!(outcome.name, "MyMod");
        assert!(mods.join("MyMod/romfs/file.bin").is_file());

        #[cfg(unix)]
        {
            let linked_source = directory.join("LinkedMod");
            fs::create_dir_all(linked_source.join("romfs")).unwrap();
            std::os::unix::fs::symlink(
                source.join("romfs/file.bin"),
                linked_source.join("romfs/link"),
            )
            .unwrap();
            assert!(matches!(
                import_folder(&mods, &linked_source, None, false),
                Err(ImportError::Symlink(_))
            ));
            assert!(!mods.join("LinkedMod").exists());
        }
    }

    #[test]
    fn replacement_restores_the_previous_folder_when_extraction_fails() {
        let directory = temp_dir("replace");
        let mods = directory.join("mods");
        let target = mods.join("A");
        fs::create_dir_all(target.join("romfs")).unwrap();
        fs::write(target.join("romfs/old.bin"), "old").unwrap();
        let bad = directory.join("bad.zip");
        write_zip(&bad, &[("../escape", b"x")]);
        let result = import_zip(&mods, &bad, Some("A"), true);
        assert!(result.is_err());
        assert_eq!(
            fs::read_to_string(mods.join("A/romfs/old.bin")).unwrap(),
            "old"
        );
    }

    #[test]
    fn invalid_names_are_rejected() {
        for name in ["", "..", ".hidden", "a/b", "a\\b", "a:b"] {
            assert!(validate_mod_name(name).is_err(), "{name}");
        }
        assert_eq!(validate_mod_name("Better UI").unwrap(), "Better UI");
    }
}
