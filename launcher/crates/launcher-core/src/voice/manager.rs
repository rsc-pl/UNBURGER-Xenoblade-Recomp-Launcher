// SPDX-License-Identifier: GPL-3.0-or-later
//! The Voice Subtitles Manager.
//!
//! This is the single API the GUI uses. Every mutation takes an explicit install-relative name
//! (a pack stem), resolves it under `voice_subtitles/` and writes the matching `[xc2]` key in
//! `nxrt.ini`. The manager never edits a pack body, never touches `save/`, `mods/` or unrelated
//! ini lines, and never moves the directory: `voice_subtitles/` belongs to the shared tree, so a
//! launcher/runtime update that replaces artifacts leaves installed packs in place.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::model;
use crate::config::writer::{read_settings, write_settings, SettingEdit, SettingsPaths};
use crate::storage::{SharedLayout, StorageLayout};

use super::import::{self, ImportOutcome};
use super::validate::{validate_pack_bytes, MAX_PACK_BYTES};
use super::{VoiceError, VoiceLayout, PACK_EXTENSION, VOICE_DIR};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoicePaths {
    /// `<install>/voice_subtitles`.
    pub root: PathBuf,
    /// `<install>/nxrt.ini`.
    pub config: PathBuf,
}

impl VoicePaths {
    pub fn from_layout(shared: &SharedLayout) -> Self {
        Self {
            root: shared.voice_subtitles.clone(),
            config: shared.config.clone(),
        }
    }

    pub fn from_storage(layout: &StorageLayout) -> Self {
        Self::from_layout(&layout.shared)
    }

    pub fn for_install_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            root: root.join(VOICE_DIR),
            config: root.join("nxrt.ini"),
        }
    }

    fn settings_paths(&self) -> SettingsPaths {
        let parent = self
            .config
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        SettingsPaths {
            nxrt_ini: self.config.clone(),
            controls_ini: parent.join("controls.ini"),
            launch_env: parent.join("launch.env"),
            launcher_json: parent.join("launcher.json"),
        }
    }
}

/// The three upstream density values (`config/keys.tsv`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum VoiceDensity {
    #[default]
    Full,
    Balanced,
    Minimal,
}

impl VoiceDensity {
    pub const ALL: [VoiceDensity; 3] = [
        VoiceDensity::Full,
        VoiceDensity::Balanced,
        VoiceDensity::Minimal,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            VoiceDensity::Full => "full",
            VoiceDensity::Balanced => "balanced",
            VoiceDensity::Minimal => "minimal",
        }
    }

    pub fn parse(value: &str) -> Result<Self, VoiceError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "full" => Ok(VoiceDensity::Full),
            "balanced" => Ok(VoiceDensity::Balanced),
            "minimal" => Ok(VoiceDensity::Minimal),
            other => Err(VoiceError::Settings(format!(
                "{other:?} is not a voice density (expected full, balanced or minimal)"
            ))),
        }
    }
}

impl fmt::Display for VoiceDensity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceSettings {
    pub subtitles: bool,
    pub density: VoiceDensity,
    pub language: String,
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            subtitles: true,
            density: VoiceDensity::Full,
            language: "zh_hans".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoicePackInfo {
    pub stem: String,
    pub path: PathBuf,
    pub display_name: Option<String>,
    pub language: Option<String>,
    pub pack_version: Option<String>,
    pub format_version: Option<u32>,
    pub cues: usize,
    pub speakers: usize,
    pub bytes: u64,
    pub valid: bool,
    pub error: Option<String>,
    pub active: bool,
}

impl VoicePackInfo {
    /// `meta.display_name` when present, otherwise the stem. Mirrors the upstream selector.
    pub fn label(&self) -> &str {
        self.display_name.as_deref().unwrap_or(&self.stem)
    }

    pub fn summary(&self) -> String {
        if !self.valid {
            return format!(
                "{} · invalid: {}",
                self.stem,
                self.error.as_deref().unwrap_or("unknown error")
            );
        }
        let mut parts = vec![
            format!("{} cue(s)", self.cues),
            format!("{} speaker(s)", self.speakers),
        ];
        if let Some(language) = &self.language {
            parts.push(format!("language {language}"));
        }
        if let Some(version) = &self.pack_version {
            parts.push(format!("pack {version}"));
        }
        parts.push(format!("format v{}", self.format_version.unwrap_or(1)));
        format!("{} · {}", self.stem, parts.join(" · "))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceStatus {
    pub dir: PathBuf,
    pub packs: Vec<VoicePackInfo>,
    pub active_language: String,
    pub settings: VoiceSettings,
}

impl VoiceStatus {
    pub fn installed_count(&self) -> usize {
        self.packs.len()
    }

    pub fn active_pack(&self) -> Option<&VoicePackInfo> {
        self.packs
            .iter()
            .find(|pack| pack.stem.eq_ignore_ascii_case(&self.active_language))
    }

    pub fn invalid_count(&self) -> usize {
        self.packs.iter().filter(|pack| !pack.valid).count()
    }

    pub fn summary(&self) -> String {
        format!(
            "{} pack(s): {} valid, {} invalid; [xc2] voice_lang = {}; subtitles {}; density {}",
            self.packs.len(),
            self.packs.len().saturating_sub(self.invalid_count()),
            self.invalid_count(),
            self.active_language,
            if self.settings.subtitles { "on" } else { "off" },
            self.settings.density
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteResult {
    pub deleted: String,
    pub status: VoiceStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportResult {
    pub outcome: ImportOutcome,
    pub status: VoiceStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceManager {
    paths: VoicePaths,
}

impl VoiceManager {
    pub fn new(paths: VoicePaths) -> Self {
        Self { paths }
    }

    pub fn from_layout(layout: &StorageLayout) -> Self {
        Self::new(VoicePaths::from_storage(layout))
    }

    pub fn for_install_root(root: impl Into<PathBuf>) -> Self {
        Self::new(VoicePaths::for_install_root(root))
    }

    pub fn paths(&self) -> &VoicePaths {
        &self.paths
    }

    pub fn layout(&self) -> VoiceLayout {
        VoiceLayout {
            root: self.paths.root.clone(),
        }
    }

    pub fn pack_path(&self, stem: &str) -> PathBuf {
        self.paths.root.join(format!("{stem}.{PACK_EXTENSION}"))
    }

    /// Read the three `[xc2]` settings. Missing or malformed values fall back to the upstream
    /// defaults instead of failing the page.
    pub fn settings(&self) -> VoiceSettings {
        let snapshot = read_settings(&self.paths.settings_paths());
        let subtitles = snapshot
            .value("settings.voice_subtitles")
            .map(model::truthy)
            .unwrap_or(true);
        let density = snapshot
            .value("settings.voice_density")
            .and_then(|value| VoiceDensity::parse(value).ok())
            .unwrap_or_default();
        let language = snapshot
            .value("settings.voice_lang")
            .map(model::normalize_voice_lang)
            .unwrap_or_else(|| "zh_hans".into());
        VoiceSettings {
            subtitles,
            density,
            language,
        }
    }

    /// Read-only scan plus settings. A missing directory is an empty list, not an error.
    pub fn status(&self) -> VoiceStatus {
        let settings = self.settings();
        let active_language = settings.language.clone();
        let packs = self.scan(&active_language);
        VoiceStatus {
            dir: self.paths.root.clone(),
            packs,
            active_language,
            settings,
        }
    }

    pub fn refresh(&self) -> VoiceStatus {
        self.status()
    }

    fn scan(&self, active: &str) -> Vec<VoicePackInfo> {
        let Ok(entries) = fs::read_dir(&self.paths.root) else {
            return Vec::new();
        };
        let mut packs = Vec::new();
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file() {
                continue;
            }
            let path = entry.path();
            let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
                continue;
            };
            if !extension.eq_ignore_ascii_case(PACK_EXTENSION) {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if stem.is_empty() {
                continue;
            }
            let stem = stem.to_string();
            let active_flag = stem.eq_ignore_ascii_case(active);
            let bytes = entry.metadata().map(|metadata| metadata.len()).unwrap_or(0);
            let info = match validate_scan(&path, bytes) {
                Ok(info) => VoicePackInfo {
                    stem: stem.clone(),
                    path: path.clone(),
                    display_name: info.display_name,
                    language: info.language,
                    pack_version: info.pack_version,
                    format_version: Some(info.format_version),
                    cues: info.cues,
                    speakers: info.speakers,
                    bytes,
                    valid: true,
                    error: None,
                    active: active_flag,
                },
                Err(error) => VoicePackInfo {
                    stem,
                    path,
                    display_name: None,
                    language: None,
                    pack_version: None,
                    format_version: None,
                    cues: 0,
                    speakers: 0,
                    bytes,
                    valid: false,
                    error: Some(error.to_string()),
                    active: active_flag,
                },
            };
            packs.push(info);
        }
        packs.sort_by(|left, right| {
            left.stem
                .to_ascii_lowercase()
                .cmp(&right.stem.to_ascii_lowercase())
                .then_with(|| left.stem.cmp(&right.stem))
        });
        packs.dedup_by(|left, right| left.stem == right.stem);
        packs
    }

    fn write_edit(&self, id: &str, value: &str) -> Result<(), VoiceError> {
        write_settings(&self.paths.settings_paths(), &[SettingEdit::new(id, value)])
            .map_err(|error| VoiceError::Settings(error.to_string()))?;
        Ok(())
    }

    pub fn set_subtitles(&self, enabled: bool) -> Result<VoiceStatus, VoiceError> {
        self.write_edit("settings.voice_subtitles", if enabled { "1" } else { "0" })?;
        Ok(self.status())
    }

    pub fn set_density(&self, density: VoiceDensity) -> Result<VoiceStatus, VoiceError> {
        self.write_edit("settings.voice_density", density.as_str())?;
        Ok(self.status())
    }

    /// Normalise aliases (`zh_cn` -> `zh_hans`, `jp` -> `ja`, ...) through the settings registry,
    /// then persist the stem. Any `[a-z0-9_-]{1,32}` custom stem is accepted.
    pub fn set_language(&self, code: &str) -> Result<VoiceStatus, VoiceError> {
        let normalized =
            model::prepare_write("settings.voice_lang", code).map_err(VoiceError::Settings)?;
        self.write_edit("settings.voice_lang", &normalized)?;
        Ok(self.status())
    }

    /// Make an installed pack active by writing its stem to `[xc2] voice_lang`.
    pub fn activate(&self, stem: &str) -> Result<VoiceStatus, VoiceError> {
        let status = self.status();
        let Some(pack) = status
            .packs
            .iter()
            .find(|pack| pack.stem.eq_ignore_ascii_case(stem))
        else {
            return Err(VoiceError::NotFound(stem.to_string()));
        };
        if !pack.valid {
            return Err(VoiceError::InvalidField {
                file: stem.to_string(),
                field: "voice pack".into(),
                message: format!(
                    "it did not pass validation and cannot be activated: {}",
                    pack.error.as_deref().unwrap_or("unknown error")
                ),
            });
        }
        self.set_language(stem)
    }

    /// Delete exactly `voice_subtitles/<stem>.json`. Directories, symlinks, other extensions and
    /// paths outside the pack root are refused before any file is touched.
    pub fn delete(&self, stem: &str) -> Result<DeleteResult, VoiceError> {
        if stem.trim() != stem
            || !VoiceLayout::valid_language_code(stem)
            || stem.contains('.')
            || stem.len() > 255
        {
            return Err(VoiceError::InvalidName(stem.to_string()));
        }
        let root = fs::canonicalize(&self.paths.root)
            .map_err(|_| VoiceError::NotFound(stem.to_string()))?;
        let target = self.pack_path(stem);
        let metadata =
            fs::symlink_metadata(&target).map_err(|_| VoiceError::NotFound(stem.to_string()))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(VoiceError::UnsafeTarget(target.display().to_string()));
        }
        let canonical =
            fs::canonicalize(&target).map_err(|error| VoiceError::Io(error.to_string()))?;
        if canonical.parent() != Some(root.as_path()) {
            return Err(VoiceError::UnsafeTarget(target.display().to_string()));
        }
        if !canonical
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case(PACK_EXTENSION))
        {
            return Err(VoiceError::UnsafeTarget(target.display().to_string()));
        }
        fs::remove_file(&canonical).map_err(|error| VoiceError::Io(error.to_string()))?;
        Ok(DeleteResult {
            deleted: stem.to_string(),
            status: self.status(),
        })
    }

    pub fn import_json(&self, source: &Path, replace: bool) -> Result<ImportResult, VoiceError> {
        let outcome = import::import_json(&self.paths.root, source, replace)?;
        Ok(ImportResult {
            outcome,
            status: self.status(),
        })
    }

    pub fn import_zip(&self, archive: &Path, replace: bool) -> Result<ImportResult, VoiceError> {
        let outcome = import::import_zip(&self.paths.root, archive, replace)?;
        Ok(ImportResult {
            outcome,
            status: self.status(),
        })
    }

    pub fn import_path(&self, path: &Path, replace: bool) -> Result<ImportResult, VoiceError> {
        let outcome = import::import_path(&self.paths.root, path, replace)?;
        Ok(ImportResult {
            outcome,
            status: self.status(),
        })
    }
}

fn validate_scan(path: &Path, bytes: u64) -> Result<super::PackMetadata, VoiceError> {
    if bytes > MAX_PACK_BYTES {
        return Err(VoiceError::TooLarge(format!(
            "{} is {bytes} bytes (max {MAX_PACK_BYTES})",
            path.display()
        )));
    }
    let data = fs::read(path).map_err(|error| VoiceError::Io(error.to_string()))?;
    let file = path.display().to_string();
    validate_pack_bytes(&file, &data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn density_values_match_the_upstream_registry() {
        assert_eq!(
            VoiceDensity::ALL.map(VoiceDensity::as_str),
            ["full", "balanced", "minimal"]
        );
        assert_eq!(VoiceDensity::parse("FULL").unwrap(), VoiceDensity::Full);
        assert!(VoiceDensity::parse("verbose").is_err());
    }

    #[test]
    fn settings_defaults_match_upstream() {
        let settings = VoiceSettings::default();
        assert!(settings.subtitles);
        assert_eq!(settings.density, VoiceDensity::Full);
        assert_eq!(settings.language, "zh_hans");
    }
}
