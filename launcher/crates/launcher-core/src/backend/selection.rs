// SPDX-License-Identifier: GPL-3.0-or-later
//! One authoritative compatibility selection for every entry point.
//!
//! Setup and the headless shader prefill use the launcher-managed GE-Proton build.
//! `ProtonBackend::discover` checks that runner before Steam, so Play cannot start *Steam Proton
//! Experimental* with `STEAM_COMPAT_DATA_PATH=~/.local/share/proton`, a second prefix and a
//! `pfx.lock` in the home directory.
//!
//! This module is the single decision point. `ProtonBackend::discover`, the shader/prefill wrapper
//! and the GUI composition root all resolve [`CompatSelection`] through [`resolve`], so Setup, the
//! prefill, the pipeline prepare step, Play and safe mode name the same installation, version,
//! prefix and environment.
//!
//! Priority (highest first):
//!
//! 1. the launcher-managed runner recorded as `active` in the Proton manifest;
//! 2. an explicit user `runner` command line, or an explicit `PROTON_DIR` build;
//! 3. an explicit UMU `PROTONPATH`, else UMU's own default (`umu-run` present);
//! 4. Steam Proton: **only** when the user explicitly chose the Steam backend;
//! 5. a plain `wine` fallback.
//!
//! There is never a silent Steam Experimental selection. A missing managed runner is reported as
//! unavailable rather than replaced by a different Proton behind the player's back.
//!
//! ## Prefix layout
//!
//! Every game install gets its own prefix *inside* `install_root`:
//!
//! ```text
//! <install>/compatdata/pfx   WINEPREFIX / Wine prefix
//! <install>/compatdata       STEAM_COMPAT_DATA_PATH (Steam-compatible, per game)
//! ```
//!
//! This is the Steam layout (`steamapps/compatdata/<appid>/pfx`). UMU 1.4.3 derives
//! `STEAM_COMPAT_DATA_PATH` from `WINEPREFIX` and creates its own `pfx` entry under it, so the
//! launcher always passes the same two paths and lets the selected runner initialise the tree on
//! the first real run. Nothing is ever written to `~/.local/share/proton`, `~/Games/umu/0` or any
//! other global location; runners and tools stay shared, only the prefix is per install. A second
//! game (XC3) therefore gets a different prefix automatically.
//!
//! An optional explicit `WINEPREFIX` (the Advanced setting) replaces the default prefix; its
//! parent becomes `STEAM_COMPAT_DATA_PATH`. A legacy `<install>/prefix` is copied once into the
//! new location and kept untouched as a backup (see
//! [`migrate_legacy_prefix`]); save data under `<install>/save` is never touched.
//!
//! Nothing here spawns a process. [`CompatSelection::ensure_layout`] creates the two directories;
//! the first real Proton/UMU run initialises the Wine registry inside them.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::backend::proton::{
    dir_name, find_ge_proton, find_steam_proton, find_steam_runtime_entry, ProtonOptions,
};
use crate::proton_manager::active_runner_from_root;

/// Which compatibility layer [`resolve`] selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompatKind {
    /// The runner marked `active` in the launcher's Proton manifest.
    Managed,
    /// An explicit user command line (`PlatformSettings::runner`) or `PROTON_DIR`.
    Custom,
    /// `umu-run`, with an explicit or default `PROTONPATH`.
    Umu,
    /// Steam Proton, only after an explicit choice.
    Steam,
    /// Plain `wine` fallback.
    Wine,
}

impl CompatKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            CompatKind::Managed => "managed",
            CompatKind::Custom => "custom",
            CompatKind::Umu => "umu",
            CompatKind::Steam => "steam",
            CompatKind::Wine => "wine",
        }
    }

    /// True when this selection is a Proton/UMU container and the game tree must be mounted.
    pub const fn is_container(self) -> bool {
        matches!(
            self,
            CompatKind::Managed | CompatKind::Umu | CompatKind::Steam
        )
    }
}

/// Host-side inputs to the single selection. Paths are data; nothing is validated by guessing.
#[derive(Clone, Debug, Default)]
pub struct SelectionInputs {
    /// The install root. Prefixes live under it.
    pub install_root: PathBuf,
    /// Explicit managed-runner root (`XC2_PROTON_ROOT`); `None` derives the XDG data root.
    pub managed_root: Option<PathBuf>,
    /// Explicit `XDG_DATA_HOME` override (used only to derive `managed_root`).
    pub xdg_data_home: Option<PathBuf>,
    /// Explicit user runner command line.
    pub runner: Option<String>,
    /// Explicit UMU `PROTONPATH` (a GE-Proton directory).
    pub proton_path: Option<PathBuf>,
    /// Explicit Proton directory (Steam-style `proton` script folder / `PROTON_DIR`).
    pub proton_dir: Option<PathBuf>,
    /// Explicit `WINEPREFIX` (the Advanced custom-prefix override).
    pub custom_prefix: Option<PathBuf>,
    /// UMU `GAMEID`; upstream uses "0" for the generic fix.
    pub game_id: Option<String>,
    /// Steam root override.
    pub steam_root: Option<PathBuf>,
    /// True only when the player explicitly selected the Steam backend.
    pub steam_explicit: bool,
    pub home: Option<PathBuf>,
    /// `umu-run` override; `None` searches `PATH`.
    pub umu_run: Option<PathBuf>,
    /// `wine` override; `None` searches `PATH`.
    pub wine: Option<PathBuf>,
}

impl SelectionInputs {
    /// Build inputs for an install root and home directory.
    pub fn for_install(install_root: impl Into<PathBuf>, home: Option<PathBuf>) -> Self {
        Self {
            install_root: install_root.into(),
            home,
            ..Self::default()
        }
    }
}

/// The single resolved compatibility configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompatSelection {
    pub kind: CompatKind,
    /// Runner words; `words[0]` is the program and the rest are its arguments.
    pub words: Vec<String>,
    /// Runner-owned environment (`PROTONPATH`, `GAMEID`, `WINEPREFIX`, ...).
    pub env: BTreeMap<String, String>,
    /// Non-fatal facts for logs and the Play header.
    pub details: Vec<String>,
    /// The selected GE-Proton/Proton directory (the folder holding `proton`), if any.
    pub proton_dir: Option<PathBuf>,
    /// `umu-run` executable, when this selection runs through UMU.
    pub umu_run: Option<PathBuf>,
    /// The effective Wine prefix (`<install>/compatdata/pfx` by default).
    pub wine_prefix: PathBuf,
    /// The Steam-compatible data root (`<install>/compatdata` by default).
    pub compat_data_path: PathBuf,
    /// The install root this prefix belongs to.
    pub install_root: PathBuf,
    /// The explicit Advanced override, when one was used.
    pub custom_prefix: Option<PathBuf>,
    /// Human-readable version (`GE-Proton11-17`, `umu-run`, a Steam version, ...).
    pub version: String,
}

impl CompatSelection {
    /// True when the selection runs through `umu-run`.
    pub fn uses_umu(&self) -> bool {
        self.umu_run.is_some()
    }

    /// True when the selection is a container backend (needs `STEAM_COMPAT_MOUNTS`).
    pub fn is_container(&self) -> bool {
        self.kind.is_container() || crate::backend::is_umu(&self.words)
    }

    /// The effective `WINEPREFIX`. Always inside the install (or the explicit override).
    pub fn effective_prefix(&self) -> &Path {
        &self.wine_prefix
    }

    /// The effective `STEAM_COMPAT_DATA_PATH`.
    pub fn effective_compat_data(&self) -> &Path {
        &self.compat_data_path
    }

    /// Create the per-install prefix/data directories. Idempotent; does not spawn anything.
    ///
    /// A legacy `<install>/prefix` is copied into the new tree once and kept as a backup. The
    /// first real Proton/UMU run then initialises the Wine registry inside the prefix, so no
    /// player terminal step is required.
    pub fn ensure_layout(&self) -> io::Result<PrefixLayoutState> {
        let mut migration = MigrationOutcome::NotNeeded;
        if self.custom_prefix.is_none() {
            migration = migrate_legacy_prefix(&self.install_root, None)
                .map_err(|error| io::Error::other(error.to_string()))?;
        }
        let created = !self.compat_data_path.exists() || !self.wine_prefix.exists();
        fs::create_dir_all(&self.compat_data_path)?;
        fs::create_dir_all(&self.wine_prefix)?;
        Ok(PrefixLayoutState {
            install_root: self.install_root.clone(),
            prefix: self.wine_prefix.clone(),
            compat_data_path: self.compat_data_path.clone(),
            created,
            initialised: prefix_initialised(&self.wine_prefix),
            migration,
        })
    }

    /// A one-line description for the Play header.
    pub fn summary(&self) -> String {
        let program = self.words.first().cloned().unwrap_or_default();
        format!(
            "{} {} via {} (prefix {}, compat {})",
            self.kind.as_str(),
            self.version,
            program,
            self.wine_prefix.display(),
            self.compat_data_path.display()
        )
    }

    /// Stable, log-safe lines naming the resolved backend, executable, prefix, cwd-independent
    /// arguments and the environment keys that matter. Never contains a secret.
    pub fn log_lines(&self) -> Vec<String> {
        let mut lines = vec![
            format!("selection: {}", self.kind.as_str()),
            format!("version: {}", self.version),
            format!("runner: {}", self.words.join(" ")),
            format!("WINEPREFIX: {}", self.wine_prefix.display()),
            format!(
                "STEAM_COMPAT_DATA_PATH: {}",
                self.compat_data_path.display()
            ),
        ];
        for (key, value) in &self.env {
            lines.push(format!("env: {key}={value}"));
        }
        lines.extend(self.details.iter().map(|d| format!("detail: {d}")));
        lines
    }
}

/// Whether a prefix directory has been initialised by a real Proton/UMU run.
pub fn prefix_initialised(prefix: &Path) -> bool {
    prefix.join("system.reg").is_file()
}

/// The default Steam-compatible data root for an install.
pub fn compat_data_path(install_root: &Path, custom_prefix: Option<&Path>) -> PathBuf {
    match custom_prefix {
        Some(prefix) => prefix
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| install_root.join("compatdata")),
        None => install_root.join("compatdata"),
    }
}

/// The effective Wine prefix for an install.
///
/// Default: `<install>/compatdata/pfx` (Steam `compatdata/<appid>/pfx`). An explicit override is
/// used verbatim; it must be absolute, otherwise the default is kept so a bad setting can never
/// point outside the install.
pub fn prefix_path(install_root: &Path, custom_prefix: Option<&Path>) -> PathBuf {
    match custom_prefix.filter(|path| path.is_absolute()) {
        Some(prefix) => prefix.to_path_buf(),
        None => install_root.join("compatdata").join("pfx"),
    }
}

/// Why no compatibility layer could be selected. The message names what was checked; it is
/// returned to the Play/Setup availability surface instead of starting a different Proton.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionError(pub String);

impl std::fmt::Display for SelectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SelectionError {}

/// Result of creating the prefix layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrefixLayoutState {
    pub install_root: PathBuf,
    pub prefix: PathBuf,
    pub compat_data_path: PathBuf,
    /// True when at least one directory had to be created.
    pub created: bool,
    /// True when `system.reg` already exists (a real run initialised the prefix).
    pub initialised: bool,
    pub migration: MigrationOutcome,
}

/// What happened to the legacy `<install>/prefix` directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MigrationOutcome {
    /// No legacy directory existed.
    NotNeeded,
    /// The legacy directory exists and the new prefix already exists; nothing was changed.
    AlreadyMigrated,
    /// A custom prefix is configured, so the legacy default was left alone.
    SkippedCustom,
    /// The legacy prefix was copied and is kept untouched as a backup.
    Migrated {
        from: PathBuf,
        to: PathBuf,
        files: u64,
        bytes: u64,
    },
}

/// Copy the legacy `<install>/prefix` tree into the new per-install prefix exactly once.
///
/// The old tree is **never deleted**; it stays as the backup. Saves live in `<install>/save`
/// and are not part of the prefix, so they are untouched. Symlinks (`dosdevices`, `pfx`) and file
/// permissions are preserved. A partial copy is removed on failure so the next attempt starts
/// clean and the legacy tree remains usable.
pub fn migrate_legacy_prefix(
    install_root: &Path,
    custom_prefix: Option<&Path>,
) -> Result<MigrationOutcome, MigrationError> {
    if custom_prefix.is_some() {
        return Ok(MigrationOutcome::SkippedCustom);
    }
    let legacy = install_root.join("prefix");
    if !legacy.is_dir() {
        return Ok(MigrationOutcome::NotNeeded);
    }
    let target = prefix_path(install_root, None);
    if target.exists() {
        return Ok(MigrationOutcome::AlreadyMigrated);
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|error| MigrationError {
            path: parent.to_path_buf(),
            message: error.to_string(),
        })?;
    }
    let mut stats = CopyStats::default();
    if let Err(error) = copy_tree(&legacy, &target, &mut stats) {
        let _ = fs::remove_dir_all(&target);
        return Err(error);
    }
    let record = serde_json::json!({
        "schema": 1,
        "kind": "legacy-prefix-copy",
        "source": legacy.to_string_lossy(),
        "target": target.to_string_lossy(),
        "backup": true,
        "files": stats.files,
        "bytes": stats.bytes,
        "at": timestamp(),
    });
    let record_path = target
        .parent()
        .unwrap_or(install_root)
        .join("prefix-migration.json");
    let _ = fs::write(
        record_path,
        serde_json::to_vec_pretty(&record).unwrap_or_default(),
    );
    Ok(MigrationOutcome::Migrated {
        from: legacy,
        to: target,
        files: stats.files,
        bytes: stats.bytes,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationError {
    pub path: PathBuf,
    pub message: String,
}

impl std::fmt::Display for MigrationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "could not migrate {}: {}",
            self.path.display(),
            self.message
        )
    }
}

impl std::error::Error for MigrationError {}

#[derive(Default)]
struct CopyStats {
    files: u64,
    bytes: u64,
}

fn copy_tree(from: &Path, to: &Path, stats: &mut CopyStats) -> Result<(), MigrationError> {
    let metadata = fs::symlink_metadata(from).map_err(|error| MigrationError {
        path: from.to_path_buf(),
        message: error.to_string(),
    })?;
    if metadata.file_type().is_symlink() {
        let target = fs::read_link(from).map_err(|error| MigrationError {
            path: from.to_path_buf(),
            message: error.to_string(),
        })?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, to).map_err(|error| MigrationError {
                path: to.to_path_buf(),
                message: error.to_string(),
            })?;
            return Ok(());
        }
        #[cfg(not(unix))]
        {
            // Windows has no byte-preserving symlink copy without a privilege; copy the link's
            // target content so a migrated prefix keeps every file.
            let resolved = if target.is_absolute() {
                target
            } else {
                from.parent()
                    .map(|parent| parent.join(&target))
                    .unwrap_or(target)
            };
            let link_metadata = fs::metadata(&resolved).map_err(|error| MigrationError {
                path: resolved.clone(),
                message: error.to_string(),
            })?;
            if link_metadata.is_dir() {
                copy_tree(&resolved, to, stats)?;
            } else if link_metadata.is_file() {
                fs::copy(&resolved, to).map_err(|error| MigrationError {
                    path: to.to_path_buf(),
                    message: error.to_string(),
                })?;
                stats.files += 1;
                stats.bytes += link_metadata.len();
            }
            return Ok(());
        }
    }
    if metadata.is_dir() {
        fs::create_dir_all(to).map_err(|error| MigrationError {
            path: to.to_path_buf(),
            message: error.to_string(),
        })?;
        let entries = fs::read_dir(from).map_err(|error| MigrationError {
            path: from.to_path_buf(),
            message: error.to_string(),
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| MigrationError {
                path: from.to_path_buf(),
                message: error.to_string(),
            })?;
            copy_tree(&entry.path(), &to.join(entry.file_name()), stats)?;
        }
        return Ok(());
    }
    if metadata.is_file() {
        fs::copy(from, to).map_err(|error| MigrationError {
            path: from.to_path_buf(),
            message: error.to_string(),
        })?;
        stats.files += 1;
        stats.bytes += metadata.len();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = metadata.permissions().mode();
            let _ = fs::set_permissions(to, fs::Permissions::from_mode(mode));
        }
    }
    Ok(())
}

fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn managed_root(inputs: &SelectionInputs) -> Option<PathBuf> {
    if let Some(root) = &inputs.managed_root {
        return Some(root.clone());
    }
    let data = inputs
        .xdg_data_home
        .clone()
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("XDG_DATA_HOME").map(PathBuf::from))
        .filter(|path| path.is_absolute())
        .or_else(|| {
            inputs
                .home
                .as_ref()
                .map(|home| home.join(".local").join("share"))
        })?;
    Some(
        data.join(crate::proton_manager::LAUNCHER_DIR)
            .join("proton"),
    )
}

/// Locate `umu-run`: an explicit setting is authoritative (a stale explicit path is reported as
/// unavailable instead of being silently replaced by a different binary on `PATH`). Without an
/// explicit setting the ordinary `PATH` search applies.
fn umu_on_host(inputs: &SelectionInputs) -> Option<PathBuf> {
    match &inputs.umu_run {
        Some(path) => path.is_file().then(|| path.clone()),
        None => crate::toolchain::find_on_path(&["umu-run"]),
    }
}

/// Locate `wine` with the same explicit-wins, no-silent-substitution rule as [`umu_on_host`].
fn wine_on_host(inputs: &SelectionInputs) -> Option<PathBuf> {
    match &inputs.wine {
        Some(path) => path.is_file().then(|| path.clone()),
        None => crate::toolchain::find_on_path(&["wine"]),
    }
}

fn base_selection(
    inputs: &SelectionInputs,
    kind: CompatKind,
    words: Vec<String>,
    details: Vec<String>,
    version: String,
) -> CompatSelection {
    let custom = inputs
        .custom_prefix
        .clone()
        .filter(|path| path.is_absolute());
    let wine_prefix = prefix_path(&inputs.install_root, custom.as_deref());
    let compat_data_path = compat_data_path(&inputs.install_root, custom.as_deref());
    CompatSelection {
        kind,
        words,
        env: BTreeMap::new(),
        details,
        proton_dir: None,
        umu_run: None,
        wine_prefix,
        compat_data_path,
        install_root: inputs.install_root.clone(),
        custom_prefix: custom,
        version,
    }
}

fn with_common_env(selection: &mut CompatSelection, inputs: &SelectionInputs) {
    selection.env.insert(
        "WINEPREFIX".into(),
        selection.wine_prefix.to_string_lossy().into_owned(),
    );
    selection.env.insert(
        "STEAM_COMPAT_DATA_PATH".into(),
        selection.compat_data_path.to_string_lossy().into_owned(),
    );
    selection.env.insert(
        "GAMEID".into(),
        inputs.game_id.clone().unwrap_or_else(|| "0".into()),
    );
}

/// Resolve the one compatibility configuration. Pure: no process, no directory creation.
pub fn resolve(inputs: &SelectionInputs) -> Result<CompatSelection, SelectionError> {
    // 1. The managed runner recorded as active in the manifest is the launcher's own choice.
    if let Some(root) = managed_root(inputs) {
        if let Some(proton_script) = active_runner_from_root(&root) {
            let proton_dir = proton_script
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| root.clone());
            let version = dir_name(&proton_dir);
            let mut selection = base_selection(
                inputs,
                CompatKind::Managed,
                Vec::new(),
                vec![format!(
                    "managed GE-Proton: {version} ({})",
                    proton_script.display()
                )],
                version,
            );
            selection.proton_dir = Some(proton_dir.clone());
            if let Some(umu) = umu_on_host(inputs) {
                selection.words = vec![umu.to_string_lossy().into_owned()];
                selection.umu_run = Some(umu);
                selection.env.insert(
                    "PROTONPATH".into(),
                    proton_dir.to_string_lossy().into_owned(),
                );
                selection
                    .details
                    .push("UMU runner prefixes the managed GE-Proton build".into());
            } else {
                selection.words = vec![
                    proton_script.to_string_lossy().into_owned(),
                    "waitforexitandrun".into(),
                ];
                selection
                    .details
                    .push("direct Proton (no umu-run on PATH)".into());
                selection.env.insert(
                    "STEAM_COMPAT_CLIENT_INSTALL_PATH".into(),
                    inputs.install_root.to_string_lossy().into_owned(),
                );
            }
            with_common_env(&mut selection, inputs);
            return Ok(selection);
        }
    }

    // 2. An explicit user runner command line, or an explicit PROTON_DIR build.
    if let Some(runner) = inputs
        .runner
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let words = crate::backend::split_runner_words(runner);
        if words.is_empty() {
            return Err(SelectionError(
                "the runner setting is empty after parsing".into(),
            ));
        }
        let umu = words
            .first()
            .filter(|word| Path::new(word).file_name().is_some_and(|n| n == "umu-run"))
            .map(PathBuf::from);
        let mut selection = base_selection(
            inputs,
            CompatKind::Custom,
            words,
            vec![format!("custom runner: {runner}")],
            "custom runner".into(),
        );
        selection.umu_run = umu;
        if let Some(proton) = inputs.proton_path.clone() {
            selection
                .env
                .insert("PROTONPATH".into(), proton.to_string_lossy().into_owned());
            selection
                .details
                .push(format!("PROTONPATH={}", proton.display()));
            selection.version = dir_name(&proton);
            selection.proton_dir = Some(proton);
        }
        with_common_env(&mut selection, inputs);
        return Ok(selection);
    }
    if let Some(dir) = inputs.proton_dir.clone().filter(|path| path.is_dir()) {
        let script = dir.join("proton");
        if script.is_file() {
            let version = dir_name(&dir);
            let mut selection = base_selection(
                inputs,
                CompatKind::Custom,
                vec![
                    script.to_string_lossy().into_owned(),
                    "waitforexitandrun".into(),
                ],
                vec![format!("explicit PROTON_DIR: {version}")],
                version,
            );
            selection.proton_dir = Some(dir);
            selection.env.insert(
                "STEAM_COMPAT_CLIENT_INSTALL_PATH".into(),
                inputs.install_root.to_string_lossy().into_owned(),
            );
            with_common_env(&mut selection, inputs);
            return Ok(selection);
        }
    }

    let umu = umu_on_host(inputs);

    // 3. An explicit UMU PROTONPATH, else UMU's own default.
    if let Some(proton_dir) = inputs.proton_path.clone() {
        let version = dir_name(&proton_dir);
        if let Some(umu) = umu.clone() {
            let mut selection = base_selection(
                inputs,
                CompatKind::Umu,
                vec![umu.to_string_lossy().into_owned()],
                vec![format!("UMU runner with explicit PROTONPATH {version}")],
                version,
            );
            selection.proton_dir = Some(proton_dir.clone());
            selection.umu_run = Some(umu);
            selection.env.insert(
                "PROTONPATH".into(),
                proton_dir.to_string_lossy().into_owned(),
            );
            with_common_env(&mut selection, inputs);
            return Ok(selection);
        }
        // No UMU and an explicit GE-Proton directory: run Proton directly.
        let proton_script = proton_dir.join("proton");
        if proton_script.is_file() {
            let mut selection = base_selection(
                inputs,
                CompatKind::Managed,
                vec![
                    proton_script.to_string_lossy().into_owned(),
                    "waitforexitandrun".into(),
                ],
                vec![format!("direct Proton from explicit PROTONPATH: {version}")],
                version,
            );
            selection.proton_dir = Some(proton_dir);
            selection.env.insert(
                "STEAM_COMPAT_CLIENT_INSTALL_PATH".into(),
                inputs.install_root.to_string_lossy().into_owned(),
            );
            with_common_env(&mut selection, inputs);
            return Ok(selection);
        }
    }

    if let Some(umu) = umu {
        let proton_dir = find_ge_proton(inputs.home.as_deref());
        let version = proton_dir
            .as_deref()
            .map(dir_name)
            .unwrap_or_else(|| "umu-run".into());
        let mut selection = base_selection(
            inputs,
            CompatKind::Umu,
            vec![umu.to_string_lossy().into_owned()],
            vec!["UMU default PROTONPATH".into()],
            version,
        );
        selection.umu_run = Some(umu);
        if let Some(dir) = proton_dir {
            selection
                .details
                .push(format!("UMU sees GE-Proton {}", dir_name(&dir)));
            selection
                .env
                .insert("PROTONPATH".into(), dir.to_string_lossy().into_owned());
            selection.proton_dir = Some(dir);
        }
        with_common_env(&mut selection, inputs);
        return Ok(selection);
    }

    // 4. Steam Proton only after an explicit choice. Never a silent Experimental fallback.
    if inputs.steam_explicit {
        let options = ProtonOptions {
            proton_dir: inputs.proton_dir.clone(),
            steam_root: inputs.steam_root.clone(),
            home: inputs.home.clone(),
            ..Default::default()
        };
        if let Some((version, proton_dir, client_install, libraries)) =
            find_steam_proton(&options, inputs.home.as_deref())
        {
            let mut words = Vec::new();
            if let Some(entry) = find_steam_runtime_entry(&proton_dir, &libraries) {
                words.push(entry.to_string_lossy().into_owned());
                words.push("--verb=waitforexitandrun".into());
                words.push("--".into());
            }
            words.push(proton_dir.join("proton").to_string_lossy().into_owned());
            words.push("waitforexitandrun".into());
            let mut selection = base_selection(
                inputs,
                CompatKind::Steam,
                words,
                vec![format!("Steam Proton (explicit): {version}")],
                version,
            );
            selection.proton_dir = Some(proton_dir);
            selection.env.insert(
                "STEAM_COMPAT_CLIENT_INSTALL_PATH".into(),
                client_install.to_string_lossy().into_owned(),
            );
            with_common_env(&mut selection, inputs);
            return Ok(selection);
        }
        return Err(SelectionError(
            "the Steam backend was selected explicitly but no Steam Proton build was found".into(),
        ));
    }

    // 5. Plain wine is a last resort, not a Proton replacement.
    if let Some(wine) = wine_on_host(inputs) {
        let mut selection = base_selection(
            inputs,
            CompatKind::Wine,
            vec![wine.to_string_lossy().into_owned()],
            vec!["Wine fallback".into()],
            "wine".into(),
        );
        with_common_env(&mut selection, inputs);
        return Ok(selection);
    }

    Err(SelectionError(
        "no compatibility layer is available: no active managed GE-Proton, no explicit runner, \
         no umu-run, and Steam is only used after an explicit choice"
            .into(),
    ))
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
                "xc2-selection-{}-{tag}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn managed_fixture(root: &Path, version: &str) -> PathBuf {
        let runner = root.join("runners").join(version);
        fs::create_dir_all(&runner).unwrap();
        fs::write(runner.join("proton"), b"#!/bin/sh\nexit 0\n").unwrap();
        fs::write(runner.join("version"), version).unwrap();
        let manifest = serde_json::json!({
            "schema": 1,
            "active": version,
            "previous": null,
            "updated_at": "2026-01-01T00:00:00Z",
            "versions": [{
                "version": version,
                "folder": version,
                "url": "https://example.invalid/archive.tar.gz",
                "sha512": "a".repeat(128),
                "installed_at": "2026-01-01T00:00:00Z",
                "source": "github:GloriousEggroll/proton-ge-custom",
                "size": 1,
                "archive_name": "archive.tar.gz",
                "release_notes": null
            }]
        });
        fs::write(
            root.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        runner
    }

    fn steam_fixture(root: &Path) -> PathBuf {
        let proton = root
            .join("steamapps")
            .join("common")
            .join("Proton Experimental");
        fs::create_dir_all(&proton).unwrap();
        fs::write(proton.join("proton"), b"#!/bin/sh\nexit 0\n").unwrap();
        fs::write(
            root.join("steamapps").join("libraryfolders.vdf"),
            format!(
                "\"libraryfolders\"\n{{\n  \"0\"\n  {{\n    \"path\" \"{}\"\n  }}\n}}\n",
                root.display()
            ),
        )
        .unwrap();
        proton
    }

    fn fake_umu(root: &Path) -> PathBuf {
        let umu = root.join("umu-run");
        fs::write(&umu, b"#!/bin/sh\nexit 0\n").unwrap();
        umu
    }

    #[test]
    fn managed_runner_wins_over_steam_and_custom_and_uses_the_install_prefix() {
        let root = TempDir::new("priority");
        let managed = managed_fixture(&root.0, "GE-Proton11-17");
        let steam = steam_fixture(&root.0);
        let umu = fake_umu(&root.0);
        let inputs = SelectionInputs {
            install_root: root.0.join("install"),
            managed_root: Some(root.0.clone()),
            runner: Some("/usr/bin/other-runner".into()),
            umu_run: Some(umu.clone()),
            home: Some(root.0.clone()),
            steam_explicit: true,
            ..SelectionInputs::default()
        };
        let selected = resolve(&inputs).unwrap();
        assert_eq!(selected.kind, CompatKind::Managed);
        assert_eq!(selected.version, "GE-Proton11-17");
        assert_eq!(selected.words, vec![umu.to_string_lossy()]);
        assert_eq!(
            selected.env.get("PROTONPATH").map(String::as_str),
            Some(managed.to_string_lossy().as_ref())
        );
        assert_eq!(
            selected.wine_prefix,
            root.0.join("install").join("compatdata").join("pfx")
        );
        assert_eq!(
            selected.compat_data_path,
            root.0.join("install").join("compatdata")
        );
        assert_eq!(
            selected.env.get("WINEPREFIX").map(String::as_str),
            Some(selected.wine_prefix.to_string_lossy().as_ref())
        );
        assert_eq!(
            selected
                .env
                .get("STEAM_COMPAT_DATA_PATH")
                .map(String::as_str),
            Some(selected.compat_data_path.to_string_lossy().as_ref())
        );
        assert!(steam.is_dir());
        assert_ne!(selected.proton_dir.as_deref(), Some(steam.as_path()));
    }

    #[test]
    fn explicit_custom_runner_is_used_when_no_managed_runner_is_active() {
        let root = TempDir::new("custom");
        let inputs = SelectionInputs {
            install_root: root.0.join("install"),
            managed_root: Some(root.0.join("empty-managed")),
            runner: Some("/usr/bin/custom".into()),
            home: Some(root.0.clone()),
            ..SelectionInputs::default()
        };
        let selected = resolve(&inputs).unwrap();
        assert_eq!(selected.kind, CompatKind::Custom);
        assert_eq!(selected.words, vec!["/usr/bin/custom"]);
        assert_eq!(
            selected.env.get("WINEPREFIX").map(String::as_str),
            Some(
                root.0
                    .join("install")
                    .join("compatdata")
                    .join("pfx")
                    .to_string_lossy()
                    .as_ref()
            )
        );
    }

    #[test]
    fn umu_is_selected_before_steam_and_gets_the_explicit_proton_path() {
        let root = TempDir::new("umu");
        let proton = root.0.join("GE-Proton11-17");
        fs::create_dir_all(&proton).unwrap();
        fs::write(proton.join("proton"), b"#!/bin/sh\nexit 0\n").unwrap();
        let umu = fake_umu(&root.0);
        steam_fixture(&root.0.join("steam"));
        let inputs = SelectionInputs {
            install_root: root.0.join("install"),
            proton_path: Some(proton.clone()),
            umu_run: Some(umu.clone()),
            home: Some(root.0.clone()),
            ..SelectionInputs::default()
        };
        let selected = resolve(&inputs).unwrap();
        assert_eq!(selected.kind, CompatKind::Umu);
        assert_eq!(selected.words, vec![umu.to_string_lossy()]);
        assert_eq!(
            selected.env.get("PROTONPATH").map(String::as_str),
            Some(proton.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn steam_is_never_silent_and_works_only_with_an_explicit_choice() {
        let root = TempDir::new("steam");
        let steam_root = root.0.join("steam");
        let proton = steam_fixture(&steam_root);
        let inputs = SelectionInputs {
            install_root: root.0.join("install"),
            managed_root: Some(root.0.join("empty-managed")),
            steam_root: Some(steam_root.clone()),
            steam_explicit: false,
            home: Some(root.0.clone()),
            // Keep the host's umu-run and wine out of this test: the point is the Steam fallback.
            umu_run: Some(root.0.join("no-umu")),
            wine: Some(root.0.join("no-wine")),
            ..SelectionInputs::default()
        };
        let error = resolve(&inputs).unwrap_err();
        assert!(error
            .to_string()
            .contains("Steam is only used after an explicit choice"));

        let mut explicit = inputs;
        explicit.steam_explicit = true;
        let selected = resolve(&explicit).unwrap();
        assert_eq!(selected.kind, CompatKind::Steam);
        assert_eq!(selected.proton_dir.as_deref(), Some(proton.as_path()));
        assert_eq!(
            selected
                .env
                .get("STEAM_COMPAT_DATA_PATH")
                .map(String::as_str),
            Some(
                root.0
                    .join("install")
                    .join("compatdata")
                    .to_string_lossy()
                    .as_ref()
            )
        );
    }

    #[test]
    fn the_active_managed_runner_survives_a_manifest_reload() {
        let root = TempDir::new("persist");
        let managed = managed_fixture(&root.0, "GE-Proton11-17");
        let inputs = SelectionInputs {
            install_root: root.0.join("install"),
            managed_root: Some(root.0.clone()),
            home: Some(root.0.clone()),
            umu_run: Some(root.0.join("no-umu")),
            ..SelectionInputs::default()
        };
        let first = resolve(&inputs).unwrap();
        let second = resolve(&inputs).unwrap();
        assert_eq!(first, second);
        assert_eq!(second.proton_dir.as_deref(), Some(managed.as_path()));
        assert_eq!(second.version, "GE-Proton11-17");
    }

    #[test]
    fn prefix_layout_is_per_install_and_shared_by_every_operation() {
        let root = TempDir::new("layout");
        let one = root.0.join("XC2");
        let two = root.0.join("XC3");
        assert_eq!(prefix_path(&one, None), one.join("compatdata").join("pfx"));
        assert_eq!(compat_data_path(&one, None), one.join("compatdata"));
        assert_ne!(prefix_path(&one, None), prefix_path(&two, None));
        let umu = fake_umu(&root.0);
        let proton = managed_fixture(&root.0.join("managed"), "GE-Proton11-17");
        let inputs = SelectionInputs {
            install_root: one.clone(),
            managed_root: Some(root.0.join("managed")),
            umu_run: Some(umu),
            home: Some(root.0.clone()),
            ..SelectionInputs::default()
        };
        let selected = resolve(&inputs).unwrap();
        assert_eq!(selected.wine_prefix, prefix_path(&one, None));
        assert_eq!(selected.compat_data_path, compat_data_path(&one, None));
        // The same selection drives the Play plan and the prefill wrapper below.
        assert_eq!(
            selected.env.get("WINEPREFIX").map(String::as_str),
            Some(prefix_path(&one, None).to_string_lossy().as_ref())
        );
        assert_eq!(selected.proton_dir.as_deref(), Some(proton.as_path()));
    }

    #[test]
    fn custom_prefix_override_is_honoured_and_displayed() {
        let root = TempDir::new("custom-prefix");
        let custom = root.0.join("elsewhere").join("my-prefix");
        let inputs = SelectionInputs {
            install_root: root.0.join("install"),
            managed_root: Some(root.0.join("empty-managed")),
            runner: Some("/usr/bin/custom".into()),
            custom_prefix: Some(custom.clone()),
            home: Some(root.0.clone()),
            ..SelectionInputs::default()
        };
        let selected = resolve(&inputs).unwrap();
        assert_eq!(selected.wine_prefix, custom);
        assert_eq!(
            selected.compat_data_path,
            root.0.join("elsewhere"),
            "the custom prefix's parent is the Steam data root"
        );
        assert_eq!(
            selected.env.get("WINEPREFIX").map(String::as_str),
            Some(custom.to_string_lossy().as_ref())
        );
        assert!(selected.summary().contains("my-prefix"));
    }

    #[test]
    fn ensure_layout_creates_both_directories_without_a_process() {
        let root = TempDir::new("ensure");
        let install = root.0.join("install");
        let selected = base_selection(
            &SelectionInputs::for_install(&install, Some(root.0.clone())),
            CompatKind::Managed,
            vec!["/bin/true".into()],
            Vec::new(),
            "test".into(),
        );
        let state = selected.ensure_layout().unwrap();
        assert!(selected.wine_prefix.is_dir());
        assert!(selected.compat_data_path.is_dir());
        assert!(state.created);
        assert!(!state.initialised);
        // A real first Proton/UMU run writes system.reg; the next call observes it.
        fs::write(selected.wine_prefix.join("system.reg"), b"WINE REGISTRY").unwrap();
        assert!(prefix_initialised(&selected.wine_prefix));
        let again = selected.ensure_layout().unwrap();
        assert!(again.initialised);
        assert!(!again.created);
    }

    #[test]
    fn legacy_prefix_is_copied_once_and_saves_are_preserved() {
        let root = TempDir::new("migrate");
        let install = root.0.join("install");
        let legacy = install.join("prefix");
        fs::create_dir_all(legacy.join("drive_c")).unwrap();
        fs::write(legacy.join("system.reg"), b"old registry").unwrap();
        fs::write(legacy.join("drive_c").join("user.dat"), b"user data").unwrap();
        std::os::unix::fs::symlink("drive_c", legacy.join("dosdevices")).unwrap();
        fs::create_dir_all(install.join("save")).unwrap();
        fs::write(install.join("save").join("slot1.sav"), b"save data").unwrap();

        let outcome = migrate_legacy_prefix(&install, None).unwrap();
        assert!(matches!(outcome, MigrationOutcome::Migrated { .. }));
        let target = install.join("compatdata").join("pfx");
        assert_eq!(
            fs::read(target.join("system.reg")).unwrap(),
            b"old registry"
        );
        assert_eq!(
            fs::read(target.join("drive_c").join("user.dat")).unwrap(),
            b"user data"
        );
        assert!(target.join("dosdevices").is_symlink());
        // The legacy tree stays as the backup, and saves are untouched.
        assert!(legacy.join("system.reg").is_file());
        assert_eq!(
            fs::read(install.join("save").join("slot1.sav")).unwrap(),
            b"save data"
        );
        assert!(install.join("compatdata/prefix-migration.json").is_file());

        // A second call is a no-op and never overwrites the migrated prefix.
        fs::write(target.join("system.reg"), b"new registry").unwrap();
        let again = migrate_legacy_prefix(&install, None).unwrap();
        assert_eq!(again, MigrationOutcome::AlreadyMigrated);
        assert_eq!(
            fs::read(target.join("system.reg")).unwrap(),
            b"new registry"
        );
    }

    #[test]
    fn a_custom_prefix_never_triggers_the_legacy_migration() {
        let root = TempDir::new("migrate-custom");
        let install = root.0.join("install");
        fs::create_dir_all(install.join("prefix")).unwrap();
        let custom = root.0.join("custom").join("pfx");
        assert_eq!(
            migrate_legacy_prefix(&install, Some(&custom)).unwrap(),
            MigrationOutcome::SkippedCustom
        );
        assert!(install.join("prefix").is_dir());
        assert!(!install.join("compatdata").exists());
    }
}
