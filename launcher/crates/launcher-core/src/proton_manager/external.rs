// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only discovery of Proton builds the launcher does not own.
//!
//! The launcher must know which external runners exist so the user can point `PROTONPATH` at one,
//! but it must never install, update, switch or delete them. This module only reads directory
//! entries and `version` files. It has no mutation API at all.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

pub const EXTERNAL_READ_ONLY_NOTE: &str =
    "External Proton installations are discovered read-only; the launcher never writes to them.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProtonFlavor {
    GeProton,
    ProtonCachyOs,
    UmuProton,
    SteamProton,
    Custom,
}

impl ProtonFlavor {
    pub const fn as_str(self) -> &'static str {
        match self {
            ProtonFlavor::GeProton => "GE-Proton",
            ProtonFlavor::ProtonCachyOs => "Proton-CachyOS",
            ProtonFlavor::UmuProton => "UMU-Proton",
            ProtonFlavor::SteamProton => "Steam Proton",
            ProtonFlavor::Custom => "custom path",
        }
    }
}

impl fmt::Display for ProtonFlavor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalProton {
    pub flavor: ProtonFlavor,
    pub version: String,
    /// Directory containing `proton` (or the `proton` executable for a custom file).
    pub path: PathBuf,
    /// Where the entry came from; used by diagnostics.
    pub source: String,
}

impl ExternalProton {
    pub fn is_read_only(&self) -> bool {
        true
    }

    pub fn summary(&self) -> String {
        format!(
            "{} {} ({}, read-only)",
            self.flavor,
            self.version,
            self.path.display()
        )
    }

    /// Describe how the backend would use this runner. This is a plan only: no path is written,
    /// no environment is applied and activation always stays a user choice.
    pub fn use_plan(&self, data_path: &Path, wine_prefix: &Path) -> ExternalUsePlan {
        ExternalUsePlan {
            flavor: self.flavor,
            version: self.version.clone(),
            proton_path: self.path.clone(),
            data_path: data_path.to_path_buf(),
            wine_prefix: wine_prefix.to_path_buf(),
            read_only: true,
            note: EXTERNAL_READ_ONLY_NOTE,
        }
    }
}

/// A read-only description of using an external runner. It contains no filesystem mutation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalUsePlan {
    pub flavor: ProtonFlavor,
    pub version: String,
    pub proton_path: PathBuf,
    pub data_path: PathBuf,
    pub wine_prefix: PathBuf,
    pub read_only: bool,
    pub note: &'static str,
}

impl ExternalUsePlan {
    pub fn environment(&self) -> Vec<(String, String)> {
        vec![
            (
                "PROTONPATH".into(),
                self.proton_path.to_string_lossy().into_owned(),
            ),
            (
                "STEAM_COMPAT_DATA_PATH".into(),
                self.data_path.to_string_lossy().into_owned(),
            ),
            (
                "WINEPREFIX".into(),
                self.wine_prefix.to_string_lossy().into_owned(),
            ),
        ]
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExternalScanRoots {
    pub home: Option<PathBuf>,
    pub steam_roots: Vec<PathBuf>,
    pub compatibility_dirs: Vec<PathBuf>,
    pub umu_roots: Vec<PathBuf>,
    pub custom_paths: Vec<PathBuf>,
}

impl ExternalScanRoots {
    /// Standard locations for a Linux user plus an optional explicit Steam root and custom path.
    pub fn for_home(home: &Path, steam_root: Option<&Path>, custom_paths: Vec<PathBuf>) -> Self {
        let mut steam_roots = vec![
            home.join(".local/share/Steam"),
            home.join(".steam/steam"),
            home.join(".steam/root"),
            home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"),
        ];
        if let Some(root) = steam_root {
            steam_roots.insert(0, root.to_path_buf());
        }
        let mut compatibility_dirs = Vec::new();
        for root in &steam_roots {
            compatibility_dirs.push(root.join("compatibilitytools.d"));
        }
        // Linux system-wide Steam compatibility tools. A non-Linux host keeps only the
        // user-scoped roots derived from `home`.
        #[cfg(target_os = "linux")]
        compatibility_dirs.extend([
            PathBuf::from("/usr/share/steam/compatibilitytools.d"),
            PathBuf::from("/usr/local/share/steam/compatibilitytools.d"),
        ]);
        let umu_roots = vec![
            home.join(".local/share/umu/steamrt64"),
            home.join(".local/share/umu/compatibilitytools"),
            home.join(".local/share/umu/steamrt64/pv-runtime"),
        ];
        Self {
            home: Some(home.to_path_buf()),
            steam_roots,
            compatibility_dirs,
            umu_roots,
            custom_paths,
        }
    }
}

/// Discover external runners. Missing roots are ignored; permission errors are ignored for that
/// root so one unreadable directory cannot hide the others. Nothing is created or modified.
pub fn discover_external(roots: &ExternalScanRoots) -> Vec<ExternalProton> {
    let mut found = Vec::new();
    for dir in &roots.compatibility_dirs {
        scan_runner_dir(dir, "compatibilitytools.d", &mut found);
    }
    for root in &roots.steam_roots {
        let common = root.join("steamapps/common");
        scan_steam_common(&common, &mut found);
    }
    for root in &roots.umu_roots {
        scan_umu_root(root, &mut found);
    }
    for path in &roots.custom_paths {
        scan_custom(path, &mut found);
    }
    found.sort_by(|a, b| {
        (a.flavor, a.version.to_ascii_lowercase(), &a.path).cmp(&(
            b.flavor,
            b.version.to_ascii_lowercase(),
            &b.path,
        ))
    });
    found.dedup_by(|a, b| a.path == b.path);
    found
}

fn scan_runner_dir(dir: &Path, source: &str, found: &mut Vec<ExternalProton>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() || !path.join("proton").is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let flavor = classify(&name);
        if flavor == ProtonFlavor::Custom {
            continue;
        }
        found.push(ExternalProton {
            flavor,
            version: read_version(&path).unwrap_or(name),
            path,
            source: source.to_string(),
        });
    }
}

fn scan_steam_common(common: &Path, found: &mut Vec<ExternalProton>) {
    let Ok(entries) = fs::read_dir(common) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        if !name.starts_with("Proton") || !path.join("proton").is_file() {
            continue;
        }
        found.push(ExternalProton {
            flavor: ProtonFlavor::SteamProton,
            version: read_version(&path).unwrap_or(name),
            path,
            source: "steamapps/common".to_string(),
        });
    }
}

fn scan_umu_root(root: &Path, found: &mut Vec<ExternalProton>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() || !path.join("proton").is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let flavor = if name.to_ascii_lowercase().contains("umu") {
            ProtonFlavor::UmuProton
        } else if name.to_ascii_lowercase().contains("cachyos") {
            ProtonFlavor::ProtonCachyOs
        } else if name.to_ascii_lowercase().starts_with("ge-proton") {
            ProtonFlavor::GeProton
        } else {
            continue;
        };
        found.push(ExternalProton {
            flavor,
            version: read_version(&path).unwrap_or(name),
            path,
            source: "UMU runner directory".to_string(),
        });
    }
}

fn scan_custom(path: &Path, found: &mut Vec<ExternalProton>) {
    let (dir, version) = if path.is_file() {
        let dir = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| path.to_path_buf());
        let version = read_version(&dir).unwrap_or_else(|| {
            dir.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| dir.display().to_string())
        });
        (dir, version)
    } else if path.is_dir() && path.join("proton").is_file() {
        let version = read_version(path).unwrap_or_else(|| {
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string())
        });
        (path.to_path_buf(), version)
    } else {
        return;
    };
    found.push(ExternalProton {
        flavor: ProtonFlavor::Custom,
        version,
        path: dir,
        source: "configured custom path".to_string(),
    });
}

/// Classify a `compatibilitytools.d` directory name. Only names with a known upstream shape are
/// returned; an arbitrary folder is not claimed to be a Proton build.
pub fn classify(name: &str) -> ProtonFlavor {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("ge-proton") || lower.starts_with("proton-ge") {
        ProtonFlavor::GeProton
    } else if lower.contains("cachyos") {
        ProtonFlavor::ProtonCachyOs
    } else if lower.starts_with("umu-proton") || lower.contains("-umu-") {
        ProtonFlavor::UmuProton
    } else if lower.starts_with("proton") {
        ProtonFlavor::SteamProton
    } else {
        ProtonFlavor::Custom
    }
}

fn read_version(dir: &Path) -> Option<String> {
    let text = fs::read_to_string(dir.join("version")).ok()?;
    let version = text.trim();
    (!version.is_empty()).then(|| version.to_string())
}
