// SPDX-License-Identifier: GPL-3.0-or-later
//! Import save files from a folder or ZIP into the account folder the runtime opens.
//!
//! Upstream copies every `.sav` under a chosen folder (four directories deep) into
//! `<run>/save/account/<uid>/`. The native equivalent keeps that rule and adds:
//!
//! * ZIP input as well as a folder;
//! * traversal/absolute/symlink rejection before any write;
//! * a staging directory, so a failed import leaves no half-copied set;
//! * a backup of files that are replaced (`save/account/.import-backups/<stamp>/`).
//!
//! Only `.sav` files are read. `game/`, `mods/`, `voice_subtitles/` and `nxrt.ini` are untouched.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use crate::storage::StorageLayout;

/// The title-profile account folder upstream uses when no account directory exists yet.
pub const SAVE_ACCOUNT_UID: &str = "0100000000000000635232534e324358";
/// Files are accepted at most this many directories below the chosen source.
pub const MAX_SAVE_DEPTH: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveImport {
    pub copied: usize,
    pub seen: usize,
    /// The account save folder files were written to.
    pub destination: PathBuf,
    /// Backup folder, present only when at least one existing file was replaced.
    pub backup: Option<PathBuf>,
}

fn stamp() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

fn is_save(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("sav"))
}

/// Every `.sav` under `source` up to `MAX_SAVE_DEPTH`, as `(relative name, bytes)`.
fn read_folder(source: &Path) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut out = BTreeMap::new();
    let mut stack = vec![(source.to_path_buf(), 0_usize)];
    while let Some((dir, depth)) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|error| format!("could not read {}: {error}", dir.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)
                .map_err(|error| format!("could not stat {}: {error}", path.display()))?;
            if metadata.file_type().is_symlink() {
                // A symlink could point outside the chosen source; skip rather than follow it.
                continue;
            }
            if metadata.is_dir() {
                if depth < MAX_SAVE_DEPTH {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            if !is_save(&path) {
                continue;
            }
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| format!("save file {} has no usable name", path.display()))?;
            let bytes = fs::read(&path)
                .map_err(|error| format!("could not read {}: {error}", path.display()))?;
            out.insert(name.to_string(), bytes);
        }
    }
    Ok(out)
}

fn safe_zip_name(name: &str) -> Option<String> {
    if name.is_empty() || name.contains('\\') || name.contains('\0') {
        return None;
    }
    let path = Path::new(name);
    if path.is_absolute() {
        return None;
    }
    let mut depth = 0_usize;
    let mut file_name = None;
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                depth += 1;
                file_name = Some(part.to_string_lossy().into_owned());
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if depth == 0 || depth > MAX_SAVE_DEPTH + 1 {
        return None;
    }
    let file_name = file_name?;
    if !file_name.to_ascii_lowercase().ends_with(".sav") {
        return None;
    }
    Some(file_name)
}

fn read_zip(path: &Path) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let file = fs::File::open(path)
        .map_err(|error| format!("could not open {}: {error}", path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|error| format!("{} is not a valid ZIP: {error}", path.display()))?;
    let mut out = BTreeMap::new();
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| format!("could not read ZIP entry {index}: {error}"))?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().to_string();
        let Some(safe) = safe_zip_name(&name) else {
            // Non-save entries are ignored. A path-traversal entry is rejected outright: a ZIP
            // that tries to escape must not be partially imported.
            if name.contains("..") || name.starts_with('/') || name.contains('\\') {
                return Err(format!("refusing unsafe save archive entry {name:?}"));
            }
            continue;
        };
        if out.contains_key(&safe) {
            return Err(format!("save archive has two files named {safe:?}"));
        }
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .map_err(|error| format!("could not read {name}: {error}"))?;
        out.insert(safe, bytes);
    }
    Ok(out)
}

fn account_destination(account: &Path) -> PathBuf {
    let existing = fs::read_dir(account).ok().and_then(|entries| {
        entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .filter(|path| {
                !path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with('.'))
            })
            .min()
    });
    existing.unwrap_or_else(|| account.join(SAVE_ACCOUNT_UID))
}

/// Import saves from `source` (a folder or `.sav` ZIP) into the layout's account save folder.
pub fn import_saves(layout: &StorageLayout, source: &Path) -> Result<SaveImport, String> {
    let source = source.to_path_buf();
    if !source.exists() {
        return Err(format!("{} does not exist", source.display()));
    }
    let saves = if source.is_dir() {
        read_folder(&source)?
    } else if source
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("zip"))
    {
        read_zip(&source)?
    } else {
        return Err(format!(
            "{} is neither a folder nor a .zip of save files",
            source.display()
        ));
    };
    let seen = saves.len();
    if seen == 0 {
        return Err(format!("no .sav files under {}", source.display()));
    }

    let account = layout.shared.save.join("account");
    fs::create_dir_all(&account)
        .map_err(|error| format!("could not create {}: {error}", account.display()))?;
    let destination = account_destination(&account);
    let staging = account.join(format!(".import-staging-{}", stamp()));
    fs::create_dir_all(&staging)
        .map_err(|error| format!("could not create {}: {error}", staging.display()))?;

    let result = (|| -> Result<SaveImport, String> {
        fs::create_dir_all(&destination)
            .map_err(|error| format!("could not create {}: {error}", destination.display()))?;
        for (name, bytes) in &saves {
            fs::write(staging.join(name), bytes)
                .map_err(|error| format!("could not stage {name}: {error}"))?;
        }
        let backup_root = account.join(".import-backups").join(format!("{}", stamp()));
        let mut backup: Option<PathBuf> = None;
        let mut copied = 0_usize;
        for name in saves.keys() {
            let target = destination.join(name);
            if target.exists() {
                fs::create_dir_all(&backup_root).map_err(|error| {
                    format!("could not create {}: {error}", backup_root.display())
                })?;
                fs::copy(&target, backup_root.join(name))
                    .map_err(|error| format!("could not back up {}: {error}", target.display()))?;
                backup = Some(backup_root.clone());
            }
            fs::rename(staging.join(name), &target)
                .or_else(|_| fs::copy(staging.join(name), &target).map(|_| ()))
                .map_err(|error| format!("could not write {}: {error}", target.display()))?;
            copied += 1;
        }
        Ok(SaveImport {
            copied,
            seen,
            destination,
            backup,
        })
    })();

    let _ = fs::remove_dir_all(&staging);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "xc2-saves-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn layout(root: &Path) -> StorageLayout {
        StorageLayout::proton_package(root, root.join("prefix"))
    }

    #[test]
    fn copies_nested_saves_and_ignores_other_files() {
        let root = temp("folder");
        let source = root.join("source");
        fs::create_dir_all(source.join("a/b/c/d")).unwrap();
        fs::write(source.join("top.sav"), b"top").unwrap();
        fs::write(source.join("a/b/c/d/deep.SAV"), b"deep").unwrap();
        fs::write(source.join("a/readme.txt"), b"no").unwrap();
        let import = import_saves(&layout(&root), &source).unwrap();
        assert_eq!(import.seen, 2);
        assert_eq!(import.copied, 2);
        assert!(import.destination.join("top.sav").is_file());
        assert!(import.destination.join("deep.SAV").is_file());
        assert!(!import.destination.join("readme.txt").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn zip_traversal_is_refused_before_any_write() {
        let root = temp("zip-traversal");
        let zip_path = root.join("saves.zip");
        let file = fs::File::create(&zip_path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        writer
            .start_file("../escape.sav", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"evil").unwrap();
        writer.finish().unwrap();
        let error = import_saves(&layout(&root), &zip_path).unwrap_err();
        assert!(error.contains("unsafe"), "{error}");
        assert!(!root.join("escape.sav").exists());
        assert!(!layout(&root).shared.save.join("escape.sav").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn zip_import_accepts_only_save_entries_and_backs_up_replacements() {
        let root = temp("zip-backup");
        let layout = layout(&root);
        let destination = layout.shared.save.join("account").join(SAVE_ACCOUNT_UID);
        fs::create_dir_all(&destination).unwrap();
        fs::write(destination.join("bf2savefile.sav"), b"old").unwrap();

        let zip_path = root.join("saves.zip");
        let file = fs::File::create(&zip_path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        writer
            .start_file(
                "nested/bf2savefile.sav",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        writer.write_all(b"new").unwrap();
        writer
            .start_file("notes.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"skip").unwrap();
        writer.finish().unwrap();

        let import = import_saves(&layout, &zip_path).unwrap();
        assert_eq!(import.copied, 1);
        assert_eq!(
            fs::read(destination.join("bf2savefile.sav")).unwrap(),
            b"new"
        );
        let backup = import.backup.expect("backup for replaced save");
        assert_eq!(fs::read(backup.join("bf2savefile.sav")).unwrap(), b"old");
        assert!(!destination.join("notes.txt").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn no_save_files_is_an_error_and_creates_nothing() {
        let root = temp("empty");
        let source = root.join("source");
        fs::create_dir_all(&source).unwrap();
        let error = import_saves(&layout(&root), &source).unwrap_err();
        assert!(error.contains("no .sav"));
        assert!(!layout(&root).shared.save.join("account").exists());
        let _ = fs::remove_dir_all(root);
    }
}
