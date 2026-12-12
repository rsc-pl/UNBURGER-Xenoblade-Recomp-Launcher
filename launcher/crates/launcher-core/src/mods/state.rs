// SPDX-License-Identifier: GPL-3.0-or-later
//! Persistent mod state: `nxrt.ini` `[mods]`, `.mod_choices.json`, `.cheats_enabled.tsv`.
//!
//! The writers preserve unrelated lines and comments, write through a sibling temporary file and
//! keep a backup of the previous file until the rename succeeds. A failed write restores the
//! backup instead of leaving a half-written configuration.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

pub const CHOICES_FILE: &str = ".mod_choices.json";
pub const CHEATS_FILE: &str = ".cheats_enabled.tsv";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModsState {
    pub order: Vec<String>,
    pub disabled: BTreeSet<String>,
    pub pending_rebuild: BTreeSet<String>,
    /// Upstream sometimes writes the literal `1`; remember it so a later explicit list can replace it.
    pub pending_all: bool,
}

impl ModsState {
    pub fn enabled(&self, name: &str) -> bool {
        self.order.iter().any(|entry| entry == name) && !self.disabled.contains(name)
    }

    pub fn pending(&self, name: &str) -> bool {
        self.pending_all || self.pending_rebuild.contains(name)
    }
}

fn split_csv(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn join_csv<'a>(items: impl IntoIterator<Item = &'a String>) -> String {
    items.into_iter().cloned().collect::<Vec<_>>().join(",")
}

fn section_of(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        Some(trimmed[1..trimmed.len() - 1].trim().to_ascii_lowercase())
    } else {
        None
    }
}

fn key_value(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.starts_with(';')
        || trimmed.starts_with('[')
    {
        return None;
    }
    let (key, value) = trimmed.split_once('=')?;
    Some((key.trim().to_ascii_lowercase(), value.trim().to_string()))
}

pub fn read_mods_state(path: &Path) -> ModsState {
    let Ok(text) = fs::read_to_string(path) else {
        return ModsState::default();
    };
    let mut state = ModsState::default();
    let mut in_mods = false;
    for line in text.lines() {
        if let Some(section) = section_of(line) {
            in_mods = section == "mods";
            continue;
        }
        if !in_mods {
            continue;
        }
        let Some((key, value)) = key_value(line) else {
            continue;
        };
        match key.as_str() {
            "order" => state.order = split_csv(&value),
            "disabled" => state.disabled = split_csv(&value).into_iter().collect(),
            "pending_rebuild" => {
                if matches!(value.as_str(), "1" | "true" | "yes") {
                    state.pending_all = true;
                } else {
                    state.pending_all = false;
                    state.pending_rebuild = split_csv(&value).into_iter().collect();
                }
            }
            _ => {}
        }
    }
    state
}

fn set_in_section(lines: &mut Vec<String>, section: &str, key: &str, value: &str) {
    let mut in_section = false;
    let mut section_end: Option<usize> = None;
    let mut found: Option<usize> = None;
    for (index, line) in lines.iter().enumerate() {
        if let Some(current) = section_of(line) {
            if in_section && section_end.is_none() {
                section_end = Some(index);
            }
            in_section = current == section.to_ascii_lowercase();
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some((name, _)) = key_value(line) {
            if name == key.to_ascii_lowercase() {
                found = Some(index);
                break;
            }
        }
    }
    if let Some(index) = found {
        lines[index] = format!("{key} = {value}");
        return;
    }
    let insert_at = section_end.unwrap_or(lines.len());
    lines.insert(insert_at, format!("{key} = {value}"));
    if section_end.is_none()
        && !lines
            .iter()
            .any(|line| section_of(line).as_deref() == Some(&section.to_ascii_lowercase()))
    {
        lines.insert(insert_at, format!("[{section}]"));
    }
}

/// Backup of a file or directory. Restoring removes the replacement and puts the previous tree
/// back; discarding deletes the backup after a successful rename.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Backup {
    original: PathBuf,
    backup: PathBuf,
    was_dir: bool,
}

impl Backup {
    pub fn capture(path: &Path) -> io::Result<Option<Self>> {
        if !path.try_exists()? {
            return Ok(None);
        }
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("entry");
        let backup = path.with_file_name(format!(".{file_name}.xc2-backup"));
        if backup.try_exists()? {
            if backup.is_dir() {
                fs::remove_dir_all(&backup)?;
            } else {
                fs::remove_file(&backup)?;
            }
        }
        let was_dir = path.is_dir();
        if was_dir {
            copy_tree(path, &backup)?;
        } else {
            fs::copy(path, &backup)?;
        }
        Ok(Some(Self {
            original: path.to_path_buf(),
            backup,
            was_dir,
        }))
    }

    pub fn original(&self) -> &Path {
        &self.original
    }

    pub fn restore(self) -> io::Result<()> {
        if self.original.try_exists()? {
            if self.original.is_dir() {
                fs::remove_dir_all(&self.original)?;
            } else {
                fs::remove_file(&self.original)?;
            }
        }
        if self.was_dir {
            copy_tree(&self.backup, &self.original)?;
            fs::remove_dir_all(&self.backup)?;
        } else {
            fs::rename(&self.backup, &self.original)?;
        }
        Ok(())
    }

    pub fn discard(self) -> io::Result<()> {
        if self.backup.try_exists()? {
            if self.was_dir {
                fs::remove_dir_all(&self.backup)?;
            } else {
                fs::remove_file(&self.backup)?;
            }
        }
        Ok(())
    }
}

pub fn copy_tree(source: &Path, destination: &Path) -> io::Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let target = destination.join(entry.file_name());
        if file_type.is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("symlink is not allowed: {}", entry.path().display()),
            ));
        }
        if file_type.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), &target)?;
            set_file_mode(&target, 0o644)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn set_file_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(unix)]
pub(crate) fn set_dir_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
pub(crate) fn set_dir_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn set_file_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_path(path: &Path) -> PathBuf {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("entry");
    path.with_file_name(format!(
        ".{file_name}.xc2-tmp-{}-{counter}",
        std::process::id()
    ))
}

pub fn write_text_atomic(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let backup = Backup::capture(path).map_err(|error| error.to_string())?;
    let temporary = temp_path(path);
    if let Err(error) = fs::write(&temporary, text) {
        let _ = fs::remove_file(&temporary);
        if let Some(backup) = backup {
            let _ = backup.restore();
        }
        return Err(error.to_string());
    }
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        if let Some(backup) = backup {
            let _ = backup.restore();
        }
        return Err(error.to_string());
    }
    if let Some(backup) = backup {
        let _ = backup.discard();
    }
    Ok(())
}

/// Write `[mods] order/disabled/pending_rebuild` without touching other sections.
pub fn write_mods_state(path: &Path, state: &ModsState) -> Result<(), String> {
    let text = fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = text.lines().map(ToOwned::to_owned).collect();
    if !lines
        .iter()
        .any(|line| section_of(line).as_deref() == Some("mods"))
    {
        if !lines.is_empty() && !lines.last().is_some_and(|line| line.trim().is_empty()) {
            lines.push(String::new());
        }
        lines.push("[mods]".into());
    }
    set_in_section(&mut lines, "mods", "order", &join_csv(&state.order));
    set_in_section(
        &mut lines,
        "mods",
        "disabled",
        &join_csv(state.disabled.iter()),
    );
    let pending = if state.pending_all && state.pending_rebuild.is_empty() {
        "1".to_string()
    } else {
        join_csv(state.pending_rebuild.iter())
    };
    set_in_section(&mut lines, "mods", "pending_rebuild", &pending);
    write_text_atomic(path, &(lines.join("\n") + "\n"))
}

pub fn read_choices(root: &Path) -> BTreeMap<String, BTreeMap<String, Value>> {
    let Ok(text) = fs::read_to_string(root.join(CHOICES_FILE)) else {
        return BTreeMap::new();
    };
    serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or_default()
}

pub fn write_choices(
    root: &Path,
    choices: &BTreeMap<String, BTreeMap<String, Value>>,
) -> Result<(), String> {
    let text = serde_json::to_string_pretty(choices).map_err(|error| error.to_string())? + "\n";
    write_text_atomic(&root.join(CHOICES_FILE), &text)
}

pub fn read_cheats_enabled(root: &Path) -> BTreeMap<String, BTreeSet<String>> {
    let Ok(text) = fs::read_to_string(root.join(CHEATS_FILE)) else {
        return BTreeMap::new();
    };
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((module, title)) = line.split_once('\t') {
            let module = module.trim();
            let title = title.trim();
            if !module.is_empty() && !title.is_empty() {
                out.entry(module.to_string())
                    .or_default()
                    .insert(title.to_string());
            }
        }
    }
    out
}

pub fn write_cheats_enabled(
    root: &Path,
    enabled: &BTreeMap<String, BTreeSet<String>>,
) -> Result<(), String> {
    let mut text = String::from(
        "# Auto-generated by XC2 Native Launcher. Format: <mod_folder>\\t<cheat_title>\n",
    );
    for (module, titles) in enabled {
        for title in titles {
            let clean = title.replace(['\t', '\r', '\n'], " ").trim().to_string();
            if !clean.is_empty() {
                text.push_str(&format!("{module}\t{clean}\n"));
            }
        }
    }
    write_text_atomic(&root.join(CHEATS_FILE), &text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "xc2-mods-state-{tag}-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn mods_state_round_trips_and_preserves_unrelated_lines() {
        let directory = temp_dir("ini");
        let path = directory.join("nxrt.ini");
        fs::write(&path, "# keep\n[system]\nlanguage = Japanese\n").unwrap();
        let state = ModsState {
            order: vec!["A".into(), "B".into()],
            disabled: BTreeSet::from(["B".into()]),
            pending_rebuild: BTreeSet::from(["A".into()]),
            pending_all: false,
        };
        write_mods_state(&path, &state).unwrap();
        let parsed = read_mods_state(&path);
        assert_eq!(parsed.order, vec!["A", "B"]);
        assert!(parsed.disabled.contains("B"));
        assert!(parsed.pending("A"));
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep"));
        assert!(text.contains("language = Japanese"));
        assert_eq!(text.matches("[mods]").count(), 1);
    }

    #[test]
    fn choices_and_cheats_round_trip() {
        let directory = temp_dir("choices");
        let choices = BTreeMap::from([(
            "A".to_string(),
            BTreeMap::from([("style".to_string(), Value::String("clean".into()))]),
        )]);
        write_choices(&directory, &choices).unwrap();
        assert_eq!(read_choices(&directory), choices);

        let cheats = BTreeMap::from([("A".to_string(), BTreeSet::from(["Infinite HP".into()]))]);
        write_cheats_enabled(&directory, &cheats).unwrap();
        assert_eq!(read_cheats_enabled(&directory), cheats);
    }

    #[test]
    fn backup_restores_the_previous_file() {
        let directory = temp_dir("backup");
        let path = directory.join("nxrt.ini");
        fs::write(&path, "[mods]\norder = A\n").unwrap();
        let backup = Backup::capture(&path).unwrap().unwrap();
        fs::write(&path, "[mods]\norder = Broken\n").unwrap();
        backup.restore().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "[mods]\norder = A\n");
    }

    #[test]
    fn backup_restores_a_directory_tree() {
        let directory = temp_dir("backup-dir");
        let path = directory.join("mods");
        fs::create_dir_all(path.join("romfs")).unwrap();
        fs::write(path.join("romfs/file.txt"), "old").unwrap();
        let backup = Backup::capture(&path).unwrap().unwrap();
        fs::remove_dir_all(&path).unwrap();
        fs::create_dir_all(path.join("romfs")).unwrap();
        fs::write(path.join("romfs/file.txt"), "new").unwrap();
        backup.restore().unwrap();
        assert_eq!(
            fs::read_to_string(path.join("romfs/file.txt")).unwrap(),
            "old"
        );
    }
}
