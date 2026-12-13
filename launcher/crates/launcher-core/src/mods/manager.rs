// SPDX-License-Identifier: GPL-3.0-or-later
//! The Mod Manager API.
//!
//! Every mutation takes an explicit mod-folder name, never a path supplied by the caller, and
//! resolves it under the manager's `mods/` root. Configuration writes are transactional and back
//! up the previous file. Import is staged and renamed; deletion is limited to `mods/<name>` and
//! refuses to touch a save/dump root even if a path is misconfigured.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::cheat::CheatKind;
use super::importer::{
    import_folder as import_folder_files, import_zip as import_zip_files, ImportError,
    ImportOutcome,
};
use super::inspect::{
    compute_snapshot, discover_mod_folders, read_mod_log, rebuild_plan, resolve_order, ModLogView,
    ModsPaths, ModsSnapshot, RebuildPlan, SafeModePlan, SAFE_MODE_MODS,
};
use super::options::{parse_mod_json, OptionKind};
use super::state::{
    read_cheats_enabled, read_choices, read_mods_state, write_cheats_enabled, write_choices,
    write_mods_state, Backup,
};
use super::ModsLayout;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModsError {
    InvalidName(String),
    NotFound(String),
    Io(String),
    Import(ImportError),
    InvalidOption(String),
    InvalidCheat(String),
    UnsafePath(String),
}

impl fmt::Display for ModsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ModsError::InvalidName(name) => write!(f, "invalid mod folder name: {name:?}"),
            ModsError::NotFound(name) => write!(f, "mod folder {name:?} does not exist"),
            ModsError::Io(message) => write!(f, "I/O error: {message}"),
            ModsError::Import(error) => write!(f, "{error}"),
            ModsError::InvalidOption(message) => write!(f, "{message}"),
            ModsError::InvalidCheat(message) => write!(f, "{message}"),
            ModsError::UnsafePath(path) => write!(f, "refusing to modify outside mods/: {path}"),
        }
    }
}

impl std::error::Error for ModsError {}

impl From<ImportError> for ModsError {
    fn from(error: ImportError) -> Self {
        ModsError::Import(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveDirection {
    Up,
    Down,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportResult {
    pub folder: String,
    pub warnings: Vec<String>,
    pub outcome: ImportOutcome,
    pub snapshot: ModsSnapshot,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteResult {
    pub deleted: String,
    pub had_code_mods: bool,
    pub snapshot: ModsSnapshot,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModsManager {
    paths: ModsPaths,
}

fn is_mod_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && trimmed != "."
        && trimmed != ".."
        && !trimmed.starts_with('.')
        && !trimmed.contains(['/', '\\', ':', '\t', '\n', '\r'])
}

impl ModsManager {
    pub fn new(paths: ModsPaths) -> Self {
        Self { paths }
    }

    pub fn from_layout(
        layout: &crate::storage::StorageLayout,
        game: crate::game::GameKind,
    ) -> Self {
        Self::new(ModsPaths::from_layout(layout, game))
    }

    pub fn for_root(root: impl Into<PathBuf>) -> Self {
        Self::new(ModsPaths::for_root(root))
    }

    /// A structural-only scan with the selected title for the data comparison.
    pub fn for_root_for(root: impl Into<PathBuf>, game: crate::game::GameKind) -> Self {
        Self::new(ModsPaths::for_root_for(root, game))
    }

    pub fn paths(&self) -> &ModsPaths {
        &self.paths
    }

    fn supported_game_version(&self) -> Option<&'static str> {
        self.paths
            .game
            .map(|game| game.profile().required_game_version())
    }

    pub fn layout(&self) -> ModsLayout {
        ModsLayout {
            root: self.paths.root.clone(),
        }
    }

    pub fn snapshot(&self) -> ModsSnapshot {
        compute_snapshot(&self.paths)
    }

    pub fn refresh(&self) -> ModsSnapshot {
        self.snapshot()
    }

    pub fn rebuild_plan(&self) -> RebuildPlan {
        rebuild_plan(&self.paths)
    }

    pub fn log(&self) -> ModLogView {
        read_mod_log(&self.paths)
    }

    pub fn safe_mode_plan(&self) -> SafeModePlan {
        let mut env = BTreeMap::new();
        env.insert("NXRT_FS_MODS".to_string(), SAFE_MODE_MODS.to_string());
        SafeModePlan {
            env,
            mods_dir: self.paths.root.clone(),
            note: "Safe mode launches with NXRT_FS_MODS=__safe_mode_no_mods__: RomFS overlays and runtime cheats are skipped without editing nxrt.ini. Code patches already compiled into the exe still apply.".into(),
        }
    }

    fn require_mod(&self, name: &str) -> Result<PathBuf, ModsError> {
        if !is_mod_name(name) {
            return Err(ModsError::InvalidName(name.to_string()));
        }
        let target = self.paths.root.join(name);
        if !target.is_dir() {
            return Err(ModsError::NotFound(name.to_string()));
        }
        self.guard_target(&target)?;
        Ok(target)
    }

    fn guard_target(&self, target: &Path) -> Result<(), ModsError> {
        let root = fs::canonicalize(&self.paths.root).unwrap_or_else(|_| self.paths.root.clone());
        let canonical =
            fs::canonicalize(target).map_err(|error| ModsError::Io(error.to_string()))?;
        if canonical == root || !canonical.starts_with(&root) {
            return Err(ModsError::UnsafePath(target.display().to_string()));
        }
        if let Ok(save) = fs::canonicalize(&self.paths.save) {
            if canonical.starts_with(&save) {
                return Err(ModsError::UnsafePath(target.display().to_string()));
            }
        }
        let metadata =
            fs::symlink_metadata(target).map_err(|error| ModsError::Io(error.to_string()))?;
        if metadata.file_type().is_symlink() {
            return Err(ModsError::UnsafePath(target.display().to_string()));
        }
        Ok(())
    }

    fn write_state(&self, state: &super::state::ModsState) -> Result<(), ModsError> {
        write_mods_state(&self.paths.config, state).map_err(ModsError::Io)
    }

    fn refresh_pending(&self) -> Result<ModsSnapshot, ModsError> {
        let snapshot = self.snapshot();
        let pending: BTreeSet<String> = snapshot
            .mods
            .iter()
            .filter(|item| item.pending_rebuild)
            .map(|item| item.folder.clone())
            .collect();
        let mut state = read_mods_state(&self.paths.config);
        state.pending_all = false;
        state.pending_rebuild = pending;
        self.write_state(&state)?;
        Ok(self.snapshot())
    }

    pub fn set_enabled(&self, name: &str, enabled: bool) -> Result<ModsSnapshot, ModsError> {
        self.require_mod(name)?;
        let mut state = read_mods_state(&self.paths.config);
        state.order.retain(|entry| entry != name);
        state.disabled.remove(name);
        if enabled {
            state.order.insert(0, name.to_string());
        } else {
            state.disabled.insert(name.to_string());
        }
        self.write_state(&state)?;
        self.refresh_pending()
    }

    pub fn reorder(&self, order: &[String]) -> Result<ModsSnapshot, ModsError> {
        let present = discover_mod_folders(&self.paths.root);
        for name in order {
            if !present.iter().any(|candidate| candidate == name) {
                return Err(ModsError::NotFound(name.clone()));
            }
        }
        let clean = resolve_order(&present, order);
        let mut state = read_mods_state(&self.paths.config);
        state.order = clean;
        self.write_state(&state)?;
        self.refresh_pending()
    }

    pub fn move_mod(
        &self,
        name: &str,
        direction: MoveDirection,
    ) -> Result<ModsSnapshot, ModsError> {
        self.require_mod(name)?;
        let snapshot = self.snapshot();
        let mut order: Vec<String> = snapshot
            .mods
            .iter()
            .map(|item| item.folder.clone())
            .collect();
        let Some(index) = order.iter().position(|entry| entry == name) else {
            return Err(ModsError::NotFound(name.to_string()));
        };
        let target = match direction {
            MoveDirection::Up if index > 0 => index - 1,
            MoveDirection::Up => return Ok(snapshot),
            MoveDirection::Down if index + 1 < order.len() => index + 1,
            MoveDirection::Down => return Ok(snapshot),
        };
        order.swap(index, target);
        self.reorder(&order)
    }

    pub fn delete(&self, name: &str) -> Result<DeleteResult, ModsError> {
        let target = self.require_mod(name)?;
        let before = self.snapshot();
        let had_code_mods = before.find(name).is_some_and(|item| {
            item.caps.code_patches > 0
                || item
                    .cheats
                    .iter()
                    .any(|cheat| cheat.kind == CheatKind::Code && cheat.enabled)
        });
        let backup = Backup::capture(&target)
            .map_err(|error| ModsError::Io(error.to_string()))?
            .ok_or_else(|| ModsError::NotFound(name.to_string()))?;
        fs::remove_dir_all(&target).map_err(|error| {
            let _ = backup.clone().restore();
            ModsError::Io(error.to_string())
        })?;

        let result = (|| -> Result<(), ModsError> {
            let mut state = read_mods_state(&self.paths.config);
            state.order.retain(|entry| entry != name);
            state.disabled.remove(name);
            state.pending_rebuild.remove(name);
            self.write_state(&state)?;

            let mut choices = read_choices(&self.paths.root);
            choices.remove(name);
            write_choices(&self.paths.root, &choices).map_err(ModsError::Io)?;

            let mut cheats = read_cheats_enabled(&self.paths.root);
            cheats.remove(name);
            write_cheats_enabled(&self.paths.root, &cheats).map_err(ModsError::Io)?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                let _ = backup.discard();
                Ok(DeleteResult {
                    deleted: name.to_string(),
                    had_code_mods,
                    snapshot: self.refresh_pending()?,
                })
            }
            Err(error) => {
                let _ = backup.restore();
                Err(error)
            }
        }
    }

    pub fn import_zip(
        &self,
        archive: &Path,
        requested_name: Option<&str>,
        replace: bool,
    ) -> Result<ImportResult, ModsError> {
        let outcome = import_zip_files(&self.paths.root, archive, requested_name, replace)?;
        self.after_import(outcome)
    }

    pub fn import_folder(
        &self,
        source: &Path,
        requested_name: Option<&str>,
        replace: bool,
    ) -> Result<ImportResult, ModsError> {
        let outcome = import_folder_files(&self.paths.root, source, requested_name, replace)?;
        self.after_import(outcome)
    }

    pub fn import_path(
        &self,
        path: &Path,
        requested_name: Option<&str>,
        replace: bool,
    ) -> Result<ImportResult, ModsError> {
        if path.is_dir() {
            self.import_folder(path, requested_name, replace)
        } else {
            self.import_zip(path, requested_name, replace)
        }
    }

    fn after_import(&self, outcome: ImportOutcome) -> Result<ImportResult, ModsError> {
        let mut state = read_mods_state(&self.paths.config);
        if !state.order.iter().any(|entry| entry == &outcome.name) {
            state.order.push(outcome.name.clone());
        }
        if let Err(error) = self.write_state(&state) {
            let _ = fs::remove_dir_all(self.paths.root.join(&outcome.name));
            return Err(error);
        }
        Ok(ImportResult {
            folder: outcome.name.clone(),
            warnings: outcome.warnings.clone(),
            outcome,
            snapshot: self.refresh_pending()?,
        })
    }

    pub fn set_option(
        &self,
        name: &str,
        key: &str,
        value: &str,
    ) -> Result<ModsSnapshot, ModsError> {
        let target = self.require_mod(name)?;
        let mut choices = read_choices(&self.paths.root);
        let saved = choices.get(name);
        let parsed = parse_mod_json(&target, saved, self.supported_game_version());
        let Some(option) = parsed.options.iter().find(|option| option.key == key) else {
            return Err(ModsError::InvalidOption(format!(
                "mod {name:?} has no option {key:?}"
            )));
        };
        let normalized = match option.kind {
            OptionKind::Toggle => match value.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "on" => "true".to_string(),
                "false" | "0" | "off" => "false".to_string(),
                other => {
                    return Err(ModsError::InvalidOption(format!(
                        "option {key:?} expects true/false, got {other:?}"
                    )))
                }
            },
            OptionKind::Select => {
                if !option.choices.iter().any(|choice| choice.id == value) {
                    return Err(ModsError::InvalidOption(format!(
                        "option {key:?} has no choice {value:?}"
                    )));
                }
                value.to_string()
            }
        };
        let entry = choices.entry(name.to_string()).or_default();
        entry.insert(
            key.to_string(),
            if normalized == "true" {
                Value::Bool(true)
            } else if normalized == "false" {
                Value::Bool(false)
            } else {
                Value::String(normalized)
            },
        );
        write_choices(&self.paths.root, &choices).map_err(ModsError::Io)?;
        Ok(self.snapshot())
    }

    pub fn set_cheat(
        &self,
        name: &str,
        title: &str,
        enabled: bool,
    ) -> Result<ModsSnapshot, ModsError> {
        self.require_mod(name)?;
        let snapshot = self.snapshot();
        let Some(item) = snapshot.find(name) else {
            return Err(ModsError::NotFound(name.to_string()));
        };
        if !item.cheats.iter().any(|cheat| cheat.title == title) {
            return Err(ModsError::InvalidCheat(format!(
                "mod {name:?} has no cheat titled {title:?} for this Build ID"
            )));
        }
        let mut cheats = read_cheats_enabled(&self.paths.root);
        let set = cheats.entry(name.to_string()).or_default();
        if enabled {
            set.insert(title.to_string());
        } else {
            set.remove(title);
        }
        if set.is_empty() {
            cheats.remove(name);
        }
        write_cheats_enabled(&self.paths.root, &cheats).map_err(ModsError::Io)?;
        self.refresh_pending()
    }

    /// Record the current m3 diff as pending. The actual Setup/link run owns the rebuild; this
    /// method never claims that the executable was relinked.
    pub fn mark_rebuild_pending(&self) -> Result<RebuildPlan, ModsError> {
        let plan = self.rebuild_plan();
        let snapshot = self.snapshot();
        let pending: BTreeSet<String> = snapshot
            .mods
            .iter()
            .filter(|item| item.pending_rebuild)
            .map(|item| item.folder.clone())
            .collect();
        let mut state = read_mods_state(&self.paths.config);
        state.pending_all = false;
        state.pending_rebuild = pending;
        self.write_state(&state)?;
        Ok(plan)
    }

    /// A rebuild is needed only for modules whose desired fingerprint differs from the applied
    /// one. This is the same `m3_applied` comparison the upstream launcher performs.
    pub fn needs_rebuild(&self) -> bool {
        self.rebuild_plan().needs_rebuild()
    }

    pub fn options(&self, name: &str) -> Result<Vec<super::options::ModOptionSpec>, ModsError> {
        let target = self.require_mod(name)?;
        let choices = read_choices(&self.paths.root);
        Ok(parse_mod_json(&target, choices.get(name), self.supported_game_version()).options)
    }

    pub fn save_choices(
        &self,
        choices: &BTreeMap<String, BTreeMap<String, Value>>,
    ) -> Result<(), ModsError> {
        write_choices(&self.paths.root, choices).map_err(ModsError::Io)
    }
}
