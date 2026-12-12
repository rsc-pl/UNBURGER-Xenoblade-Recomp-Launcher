// SPDX-License-Identifier: GPL-3.0-or-later
//! Managed runner installation, manifest, switching, rollback and removal.
//!
//! Layout under `<XDG_DATA_HOME>/xenoblade-launcher/proton` (or an explicit override):
//!
//! ```text
//! proton/
//!   manifest.json
//!   runners/GE-Proton9-25/{proton,version,files/...}
//!   runners/GE-Proton9-20/...
//!   .staging/<version>-<pid>-<n>/
//! ```
//!
//! Downloads live under `<XDG_CACHE_HOME>/xenoblade-launcher/proton/downloads`; the persistent log is
//! `<XDG_STATE_HOME>/xenoblade-launcher/log/proton.log`. No external Proton directory is written.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::archive::{ensure_disk_space, extract_tar_gz, validate_payload_tree};
use super::http::{
    DownloadControl, DownloadOutcome, DownloadProgress, HttpTransport, UreqTransport,
};
use super::release::{
    parse_sha512sum, verify_sha512_file, ProtonRelease, ReleaseCatalog, GE_RELEASES_API,
    SOURCE_GITHUB,
};
use super::{can_switch, ManagerError, SwitchConsent, XdgRoots};

pub const MANIFEST_SCHEMA: u32 = 1;
static STAGING_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Resolved directories for the managed runner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtonPaths {
    pub roots: XdgRoots,
    pub managed_root: PathBuf,
    pub runners: PathBuf,
    pub staging: PathBuf,
    pub downloads: PathBuf,
    pub manifest: PathBuf,
    pub log: PathBuf,
}

impl ProtonPaths {
    pub fn new(roots: XdgRoots) -> Self {
        Self::with_managed_root(roots.clone(), roots.managed_proton_root())
    }

    /// Use an explicit managed-runner directory (the user-facing override). Cache and log roots
    /// stay XDG-based.
    pub fn with_managed_root(roots: XdgRoots, managed_root: impl Into<PathBuf>) -> Self {
        let managed_root = managed_root.into();
        Self {
            runners: managed_root.join("runners"),
            staging: managed_root.join(".staging"),
            manifest: managed_root.join("manifest.json"),
            downloads: roots.launcher_cache().join("proton").join("downloads"),
            log: roots.launcher_logs().join("proton.log"),
            managed_root,
            roots,
        }
    }

    pub fn from_environment() -> Self {
        Self::new(XdgRoots::from_environment())
    }
}

/// One installed runner recorded in the manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedVersion {
    pub version: String,
    /// Directory name under `runners/`, never absolute.
    pub folder: String,
    pub url: String,
    pub sha512: String,
    /// RFC 3339 UTC timestamp.
    pub installed_at: String,
    /// `github:GloriousEggroll/proton-ge-custom` for a managed download.
    pub source: String,
    pub size: u64,
    pub archive_name: String,
    #[serde(default)]
    pub release_notes: Option<String>,
}

/// Persistent manifest. Writes are atomic (temp file in the same directory + rename).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtonManifest {
    pub schema: u32,
    pub active: Option<String>,
    pub previous: Option<String>,
    pub updated_at: String,
    #[serde(default)]
    pub versions: Vec<ManagedVersion>,
}

impl Default for ProtonManifest {
    fn default() -> Self {
        Self {
            schema: MANIFEST_SCHEMA,
            active: None,
            previous: None,
            updated_at: now_rfc3339(),
            versions: Vec::new(),
        }
    }
}

impl ProtonManifest {
    pub fn find(&self, version: &str) -> Option<&ManagedVersion> {
        self.versions.iter().find(|entry| entry.version == version)
    }

    pub fn active_version(&self) -> Option<&ManagedVersion> {
        self.active.as_deref().and_then(|active| self.find(active))
    }

    pub(crate) fn upsert(&mut self, installed: ManagedVersion) {
        if let Some(existing) = self
            .versions
            .iter_mut()
            .find(|entry| entry.version == installed.version)
        {
            *existing = installed;
        } else {
            self.versions.push(installed);
        }
        self.versions.sort_by(|a, b| {
            super::release::version_key(&b.version).cmp(&super::release::version_key(&a.version))
        });
        self.updated_at = now_rfc3339();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallOptions {
    /// Manifest `source` value. Defaults to the official repository label.
    pub source: String,
    /// Make this version active when no version is active yet (first install).
    pub activate_if_none: bool,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            source: SOURCE_GITHUB.to_string(),
            activate_if_none: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwitchOutcome {
    pub previous: Option<String>,
    pub active: String,
}

/// Managed Proton installation. The manager never downloads in `new`; network access only happens
/// in `catalog` and `install_release`, and tests inject a fake transport.
pub struct ProtonManager {
    paths: ProtonPaths,
    http: Box<dyn HttpTransport>,
}

impl ProtonManager {
    pub fn new(paths: ProtonPaths) -> Self {
        Self::with_transport(paths, Box::new(UreqTransport))
    }

    pub fn with_transport(paths: ProtonPaths, http: Box<dyn HttpTransport>) -> Self {
        Self { paths, http }
    }

    pub fn paths(&self) -> &ProtonPaths {
        &self.paths
    }

    /// Fetch and parse the official release list.
    pub fn catalog(&self) -> Result<ReleaseCatalog, ManagerError> {
        let text = self
            .http
            .get_text(GE_RELEASES_API)
            .map_err(ManagerError::Http)?;
        ReleaseCatalog::parse(&text).map_err(ManagerError::Release)
    }

    pub fn load_manifest(&self) -> Result<ProtonManifest, ManagerError> {
        match fs::read_to_string(&self.paths.manifest) {
            Ok(text) => {
                serde_json::from_str(&text).map_err(|e| ManagerError::Manifest(e.to_string()))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(ProtonManifest::default())
            }
            Err(error) => Err(ManagerError::Io {
                what: format!("could not read {}", self.paths.manifest.display()),
                source: error,
            }),
        }
    }

    /// Atomic manifest write. A crash leaves the previous manifest intact.
    pub fn save_manifest(&self, manifest: &ProtonManifest) -> Result<(), ManagerError> {
        if let Some(parent) = self.paths.manifest.parent() {
            fs::create_dir_all(parent).map_err(|e| ManagerError::Io {
                what: format!("could not create {}", parent.display()),
                source: e,
            })?;
        }
        let temp = self
            .paths
            .manifest
            .with_extension(format!("json.tmp-{}", std::process::id()));
        let bytes = serde_json::to_vec_pretty(manifest)
            .map_err(|e| ManagerError::Manifest(format!("could not serialize: {e}")))?;
        fs::write(&temp, bytes).map_err(|e| ManagerError::Io {
            what: format!("could not write {}", temp.display()),
            source: e,
        })?;
        fs::rename(&temp, &self.paths.manifest).map_err(|e| {
            let _ = fs::remove_file(&temp);
            ManagerError::Io {
                what: format!("could not replace {}", self.paths.manifest.display()),
                source: e,
            }
        })?;
        Ok(())
    }

    pub fn active_version(&self) -> Result<Option<String>, ManagerError> {
        Ok(self.load_manifest()?.active)
    }

    pub fn versions(&self) -> Result<Vec<ManagedVersion>, ManagerError> {
        Ok(self.load_manifest()?.versions)
    }

    /// Absolute `proton` script path for an installed version.
    pub fn runner_path(&self, version: &str) -> Result<PathBuf, ManagerError> {
        let manifest = self.load_manifest()?;
        let entry = manifest
            .find(version)
            .ok_or_else(|| ManagerError::UnknownVersion(version.to_string()))?;
        if !safe_folder(&entry.folder) {
            return Err(ManagerError::Manifest(format!(
                "manifest folder {:?} is not a safe relative name",
                entry.folder
            )));
        }
        let root = self.paths.runners.join(&entry.folder);
        if !root.join("proton").is_file() {
            return Err(ManagerError::UnknownVersion(version.to_string()));
        }
        Ok(root.join("proton"))
    }

    /// Runner selected by the manifest, falling back to the newest installed version. This is the
    /// path `ProtonBackend::discover` uses for UMU `PROTONPATH`.
    pub fn active_or_latest_runner(&self) -> Result<Option<PathBuf>, ManagerError> {
        let manifest = self.load_manifest()?;
        if let Some(active) = manifest.active.as_deref() {
            if let Ok(path) = self.runner_path(active) {
                return Ok(Some(path));
            }
        }
        for entry in &manifest.versions {
            if entry.folder == manifest.active.as_deref().unwrap_or_default() {
                continue;
            }
            if safe_folder(&entry.folder) {
                let path = self.paths.runners.join(&entry.folder).join("proton");
                if path.is_file() {
                    return Ok(Some(path));
                }
            }
        }
        Ok(None)
    }

    /// Install a release that came from the official API.
    pub fn install_release(
        &self,
        release: &ProtonRelease,
        options: &InstallOptions,
        progress: &mut dyn FnMut(DownloadProgress) -> DownloadControl,
    ) -> Result<ManagedVersion, ManagerError> {
        release.is_stable().then_some(()).ok_or_else(|| {
            ManagerError::InvalidRelease(format!("{} is a draft or prerelease", release.version()))
        })?;
        let selected = release.selected_asset()?;
        let version = release.version().to_string();
        if !safe_folder(&version) {
            return Err(ManagerError::InvalidRelease(format!(
                "version {version:?} is not a safe directory name"
            )));
        }
        let expected_bytes = super::archive::required_download_space(selected.archive.size);
        ensure_disk_space(&self.paths.managed_root, expected_bytes)?;
        self.ensure_layout()?;

        let checksum_text = self
            .http
            .get_text(selected.checksum_url())
            .map_err(ManagerError::Http)?;
        let (expected_hash, _) = parse_sha512sum(&checksum_text)?;

        let archive_path = self.paths.downloads.join(&selected.archive.name);
        let part_path = self
            .paths
            .downloads
            .join(format!("{}.part", selected.archive.name));
        let already_cached = archive_path.is_file()
            && verify_sha512_file(&archive_path)
                .map(|actual| actual == expected_hash)
                .unwrap_or(false);
        if !already_cached {
            fs::create_dir_all(&self.paths.downloads).map_err(|e| ManagerError::Io {
                what: format!("could not create {}", self.paths.downloads.display()),
                source: e,
            })?;
            let resume_from = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
            let outcome = self
                .http
                .download(selected.archive_url(), resume_from, &part_path, progress)
                .map_err(ManagerError::Http)?;
            if let DownloadOutcome::Cancelled(_) = outcome {
                return Err(ManagerError::Cancelled);
            }
            let actual = verify_sha512_file(&part_path)?;
            if actual != expected_hash {
                let _ = fs::remove_file(&part_path);
                return Err(ManagerError::ChecksumMismatch {
                    expected: expected_hash,
                    actual,
                });
            }
            fs::rename(&part_path, &archive_path).map_err(|e| ManagerError::Io {
                what: format!(
                    "could not move {} into the download cache",
                    part_path.display()
                ),
                source: e,
            })?;
        }

        let archive_size = fs::metadata(&archive_path)
            .map_err(|e| ManagerError::Io {
                what: format!("could not stat {}", archive_path.display()),
                source: e,
            })?
            .len();
        let staging = self.unique_staging(&version);
        let result = self.stage_and_commit(
            &version,
            release,
            options,
            &archive_path,
            &expected_hash,
            archive_size,
            &staging,
        );
        // The validated payload was renamed out of staging on success; remove the now-empty
        // staging tree in both cases so a crash cannot accumulate extraction debris.
        let _ = fs::remove_dir_all(&staging);
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn stage_and_commit(
        &self,
        version: &str,
        release: &ProtonRelease,
        options: &InstallOptions,
        archive_path: &Path,
        expected_hash: &str,
        archive_size: u64,
        staging: &Path,
    ) -> Result<ManagedVersion, ManagerError> {
        let extracted = staging.join("extracted");
        extract_tar_gz(archive_path, &extracted)?;
        let payload = validate_payload_tree(&extracted)?;
        let folder = version.to_string();
        let final_dir = self.paths.runners.join(&folder);
        let mut manifest = self.load_manifest()?;
        let known = manifest.find(version).cloned();
        if final_dir.exists() && known.is_none() {
            return Err(ManagerError::InvalidRelease(format!(
                "{} already exists but is not in the manifest; refusing to overwrite an unmanaged directory",
                final_dir.display()
            )));
        }
        let backup = self.swap_tree(&payload, &final_dir)?;

        let installed = ManagedVersion {
            version: version.to_string(),
            folder,
            url: release.selected_asset()?.archive_url().to_string(),
            sha512: expected_hash.to_string(),
            installed_at: now_rfc3339(),
            source: options.source.clone(),
            size: archive_size,
            archive_name: release.selected_asset()?.archive_name().to_string(),
            release_notes: release.release_notes().map(str::to_string),
        };
        manifest.upsert(installed.clone());
        if options.activate_if_none && manifest.active.is_none() {
            manifest.active = Some(version.to_string());
        }
        if let Err(error) = self.save_manifest(&manifest) {
            // Restore the previous tree: the filesystem rename must not outlive a failed manifest.
            let _ = fs::remove_dir_all(&final_dir);
            if let Some(backup) = backup {
                let _ = fs::rename(backup, &final_dir);
            }
            return Err(error);
        }
        if let Some(backup) = backup {
            let _ = fs::remove_dir_all(backup);
        }
        let _ = self.append_log(&format!(
            "installed {version} sha512={expected_hash} source={}",
            options.source
        ));
        Ok(installed)
    }

    /// Rename a validated payload into place. If a directory already exists it is moved aside and
    /// restored when the new rename fails. The backup is returned so the caller can keep it until
    /// the manifest write succeeds.
    fn swap_tree(&self, payload: &Path, final_dir: &Path) -> Result<Option<PathBuf>, ManagerError> {
        let parent = final_dir.parent().unwrap_or(&self.paths.runners);
        fs::create_dir_all(parent).map_err(|e| ManagerError::Io {
            what: format!("could not create {}", parent.display()),
            source: e,
        })?;
        let backup = if final_dir.exists() {
            let backup = parent.join(format!(
                ".backup-{}-{}-{}",
                final_dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "runner".into()),
                std::process::id(),
                STAGING_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::rename(final_dir, &backup).map_err(|e| ManagerError::Io {
                what: format!("could not move {}", final_dir.display()),
                source: e,
            })?;
            Some(backup)
        } else {
            None
        };
        match fs::rename(payload, final_dir) {
            Ok(()) => Ok(backup),
            Err(error) => {
                if let Some(backup) = backup {
                    let _ = fs::rename(&backup, final_dir);
                }
                Err(ManagerError::Io {
                    what: format!("could not atomically install {}", final_dir.display()),
                    source: error,
                })
            }
        }
    }

    /// Switch the active runner. Never allowed while a game runs; always needs consent.
    pub fn switch_active(
        &self,
        version: &str,
        consent: SwitchConsent,
    ) -> Result<SwitchOutcome, ManagerError> {
        let mut manifest = self.load_manifest()?;
        if manifest.find(version).is_none() {
            return Err(ManagerError::UnknownVersion(version.to_string()));
        }
        if consent.game_running {
            return Err(ManagerError::VersionRunning(
                manifest
                    .active
                    .clone()
                    .unwrap_or_else(|| version.to_string()),
            ));
        }
        if manifest.active.as_deref() == Some(version) {
            return Err(ManagerError::ConsentRequired(format!(
                "{version} is already active"
            )));
        }
        if !can_switch(consent, manifest.active.as_deref(), version) {
            return Err(ManagerError::ConsentRequired(version.to_string()));
        }
        let previous = manifest.active.replace(version.to_string());
        manifest.previous = previous.clone();
        manifest.updated_at = now_rfc3339();
        self.save_manifest(&manifest)?;
        let _ = self.append_log(&format!(
            "active {} -> {version}",
            previous.as_deref().unwrap_or("(none)")
        ));
        Ok(SwitchOutcome {
            previous,
            active: version.to_string(),
        })
    }

    /// Return to the version recorded before the last switch.
    pub fn rollback(&self, consent: SwitchConsent) -> Result<SwitchOutcome, ManagerError> {
        let manifest = self.load_manifest()?;
        let previous = manifest
            .previous
            .clone()
            .ok_or_else(|| ManagerError::UnknownVersion("(no previous version)".into()))?;
        self.switch_active(&previous, consent)
    }

    /// Remove an inactive runner. Refuses the active version and any removal while a game runs.
    pub fn remove_version(&self, version: &str, game_running: bool) -> Result<(), ManagerError> {
        if game_running {
            return Err(ManagerError::VersionRunning(version.to_string()));
        }
        let mut manifest = self.load_manifest()?;
        if manifest.active.as_deref() == Some(version) {
            return Err(ManagerError::ActiveVersion(version.to_string()));
        }
        let Some(entry) = manifest.find(version).cloned() else {
            return Err(ManagerError::UnknownVersion(version.to_string()));
        };
        if !safe_folder(&entry.folder) {
            return Err(ManagerError::Manifest("unsafe folder".into()));
        }
        let dir = self.paths.runners.join(&entry.folder);
        let trash = self.paths.runners.join(format!(
            ".trash-{}-{}-{}",
            entry.folder,
            std::process::id(),
            STAGING_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        if dir.exists() {
            fs::rename(&dir, &trash).map_err(|e| ManagerError::Io {
                what: format!("could not stage removal of {}", dir.display()),
                source: e,
            })?;
        }
        manifest.versions.retain(|entry| entry.version != version);
        if manifest.previous.as_deref() == Some(version) {
            manifest.previous = None;
        }
        manifest.updated_at = now_rfc3339();
        if let Err(error) = self.save_manifest(&manifest) {
            if trash.exists() {
                let _ = fs::rename(&trash, &dir);
            }
            return Err(error);
        }
        if trash.exists() {
            fs::remove_dir_all(&trash).map_err(|e| ManagerError::Io {
                what: format!("could not delete {}", trash.display()),
                source: e,
            })?;
        }
        let _ = self.append_log(&format!("removed {version}"));
        Ok(())
    }

    /// Remove every version that is neither active nor the rollback target.
    pub fn prune_unused(&self, game_running: bool) -> Result<Vec<String>, ManagerError> {
        if game_running {
            return Err(ManagerError::VersionRunning("(prune)".into()));
        }
        let manifest = self.load_manifest()?;
        let keep: Vec<&str> = [manifest.active.as_deref(), manifest.previous.as_deref()]
            .into_iter()
            .flatten()
            .collect();
        let remove = manifest
            .versions
            .iter()
            .filter(|entry| !keep.contains(&entry.version.as_str()))
            .map(|entry| entry.version.clone())
            .collect::<Vec<_>>();
        let mut removed = Vec::new();
        for version in remove {
            self.remove_version(&version, false)?;
            removed.push(version);
        }
        Ok(removed)
    }

    fn ensure_layout(&self) -> Result<(), ManagerError> {
        for dir in [
            &self.paths.managed_root,
            &self.paths.runners,
            &self.paths.staging,
        ] {
            fs::create_dir_all(dir).map_err(|e| ManagerError::Io {
                what: format!("could not create {}", dir.display()),
                source: e,
            })?;
        }
        Ok(())
    }

    fn unique_staging(&self, version: &str) -> PathBuf {
        let counter = STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
        self.paths
            .staging
            .join(format!("{version}-{}-{counter}", std::process::id()))
    }

    fn append_log(&self, line: &str) -> Result<(), ManagerError> {
        if let Some(parent) = self.paths.log.parent() {
            fs::create_dir_all(parent).map_err(|e| ManagerError::Io {
                what: format!("could not create {}", parent.display()),
                source: e,
            })?;
        }
        let stamp = now_rfc3339();
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.paths.log)
            .map_err(|e| ManagerError::Io {
                what: format!("could not open {}", self.paths.log.display()),
                source: e,
            })?;
        writeln!(file, "{stamp} {line}").map_err(|e| ManagerError::Io {
            what: format!("could not write {}", self.paths.log.display()),
            source: e,
        })
    }
}

fn safe_folder(folder: &str) -> bool {
    !folder.is_empty()
        && folder != "."
        && folder != ".."
        && folder
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// `proton` script path from a managed root without constructing the manager (used by
/// `ProtonBackend::discover` when no transport is needed).
pub fn active_runner_from_root(root: &Path) -> Option<PathBuf> {
    let manifest = fs::read_to_string(root.join("manifest.json")).ok()?;
    let manifest: ProtonManifest = serde_json::from_str(&manifest).ok()?;
    for version in [manifest.active.as_deref(), manifest.previous.as_deref()]
        .into_iter()
        .flatten()
    {
        if let Some(entry) = manifest.find(version) {
            if safe_folder(&entry.folder) {
                let candidate = root.join("runners").join(&entry.folder).join("proton");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    manifest
        .versions
        .iter()
        .filter(|entry| safe_folder(&entry.folder))
        .map(|entry| root.join("runners").join(&entry.folder).join("proton"))
        .find(|candidate| candidate.is_file())
}

pub fn now_rfc3339() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    format_unix_utc(seconds)
}

/// Convert Unix seconds to `YYYY-MM-DDTHH:MM:SSZ` without a chrono dependency.
pub fn format_unix_utc(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let day_seconds = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        day_seconds / 3600,
        (day_seconds % 3600) / 60,
        day_seconds % 60
    )
}

/// Howard Hinnant's `civil_from_days` algorithm.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}
