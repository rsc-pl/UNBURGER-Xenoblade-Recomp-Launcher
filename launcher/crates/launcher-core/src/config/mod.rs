// SPDX-License-Identifier: GPL-3.0-or-later
//! Configuration boundary.
//!
//! Game configuration and platform configuration are different things even when they live in the
//! same UI:
//!
//! * **Shared**: `nxrt.ini` and `launch.env`. These describe the game build (RomFS paths, FPS,
//!   language, NVN workarounds). A native runtime must read the same values.
//! * **Platform**: which runner is used, where Proton/GE-Proton lives, which prefix or Wine
//!   prefix to reuse, the UMU `GAMEID`. These are meaningless to a native runtime and must not
//!   leak into shared files or into the setup engine's ABI inputs.
//!
//! Persistence of [`PlatformSettings`] (runner/Proton/prefix choices) remains a host concern: the
//! GUI/config layer owns that format and no backend reads the launcher's settings JSON directly.
//! The launcher does write the upstream `launcher.json` keys (language, jobs, folders, startup
//! behaviour); it does not derive the Proton-specific [`PlatformSettings`] fields from them.
//!
//! The typed model and the write layer sit below the same boundary:
//!
//! - [`model`]: one [`model::SettingDef`] per `settings.*` / `config.*` setting, with
//!   allowed values, defaults, ranges and upstream read normalisation.
//! - [`writer`]: line-preserving editors for `nxrt.ini`, `controls.ini`, `launch.env` and a
//!   merge writer for `launcher.json`; unknown keys, comments, ordering and line endings survive.
//! - [`launch`]: the `INI → LaunchRequest` bridge used by the GUI and `ProtonBackend::plan`.

pub mod install_config;
pub mod launch;
pub mod model;
pub mod writer;

pub use install_config::{
    config_path as launcher_config_path, ConfigError, ConfigLoad, InstallRecord, LauncherConfig,
    GAME_XC2,
};

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::storage::SharedLayout;

/// The files that belong to the game, not to an execution backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedConfig {
    pub nxrt_ini: PathBuf,
    pub launch_env: PathBuf,
}

impl SharedConfig {
    pub fn from_layout(shared: &SharedLayout) -> Self {
        Self {
            nxrt_ini: shared.config.clone(),
            launch_env: shared.launch_env.clone(),
        }
    }
}

/// Host-side choices for the Proton/UMU/Wine backend.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlatformSettings {
    /// Explicit runner command line; empty means auto-detect.
    pub runner: Option<String>,
    /// `PROTON_DIR` override (a folder containing `proton`).
    pub proton_dir: Option<PathBuf>,
    /// UMU `PROTONPATH` (usually a GE-Proton folder).
    pub proton_path: Option<PathBuf>,
    /// UMU/Wine `WINEPREFIX`.
    pub wine_prefix: Option<PathBuf>,
    /// UMU `GAMEID`; upstream uses `0` for the generic fix.
    pub game_id: Option<String>,
    /// Explicit managed-runner root; `None` uses the XDG data root.
    pub managed_proton_root: Option<PathBuf>,
    /// True only when the player explicitly selected the Steam backend. Steam is never a silent
    /// fallback for a missing managed GE-Proton.
    pub steam_explicit: bool,
    /// Proton update policy. `Notify` is the default.
    pub update_mode: crate::proton_manager::UpdateMode,
}

impl PlatformSettings {
    /// Convert to the backend's option type without exposing it to the GUI.
    ///
    /// `install_root` determines the per-install prefix (`<install>/compatdata/pfx`); it is never
    /// a global path. `wine_prefix` is the Advanced custom-prefix override, not the default.
    pub fn proton_options(
        &self,
        install_root: PathBuf,
        home: Option<PathBuf>,
    ) -> crate::backend::proton::ProtonOptions {
        crate::backend::proton::ProtonOptions {
            runner: self.runner.clone(),
            proton_dir: self.proton_dir.clone(),
            proton_path: self.proton_path.clone(),
            wine_prefix: self.wine_prefix.clone(),
            game_id: self.game_id.clone(),
            managed_proton_root: self.managed_proton_root.clone(),
            install_root: Some(install_root),
            steam_explicit: self.steam_explicit,
            home,
            ..Default::default()
        }
    }
}

/// A key from `nxrt.ini` plus its value, in file order. Kept generic so config code can diff
/// files without pulling a parser into core.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IniEntry {
    pub section: String,
    pub key: String,
    pub value: String,
}

/// Minimal `key = value` reader for tests and diagnostics. It intentionally does not rewrite
/// files: only the settings layer may do that, after validating types.
pub fn parse_ini(text: &str) -> Vec<IniEntry> {
    let mut out = Vec::new();
    let mut section = String::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            out.push(IniEntry {
                section: section.clone(),
                key: k.trim().to_string(),
                value: v.trim().to_string(),
            });
        }
    }
    out
}

/// Read the game environment file written by the setup engine, without interpreting it.
pub fn read_launch_env(path: &Path) -> BTreeMap<String, String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sections_comments_and_values() {
        let text = "# c\n[system]\nlanguage = Japanese\n\n[xc2]\nfps=120\n";
        let got = parse_ini(text);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].section, "system");
        assert_eq!(got[0].key, "language");
        assert_eq!(got[0].value, "Japanese");
        assert_eq!(got[1].section, "xc2");
        assert_eq!(got[1].value, "120");
    }

    #[test]
    fn platform_settings_and_shared_config_are_separate_types() {
        let shared = SharedConfig {
            nxrt_ini: "/g/nxrt.ini".into(),
            launch_env: "/g/launch.env".into(),
        };
        let platform = PlatformSettings {
            runner: Some("wine".into()),
            ..Default::default()
        };
        assert!(!shared.nxrt_ini.to_string_lossy().contains("runner"));
        assert_eq!(platform.runner.as_deref(), Some("wine"));
    }
}
