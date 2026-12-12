// SPDX-License-Identifier: GPL-3.0-or-later
//! Proton Manager.
//!
//! This module owns the launcher-managed Proton runner: discovery of official GE-Proton
//! releases, SHA-512 verification, a staged validation pipeline, an atomic install, a manifest,
//! update policy and read-only discovery of externally installed Proton builds.
//!
//! Boundaries that the rest of the launcher relies on:
//!
//! * **No mutation before verification.** A release is downloaded into a staging directory and
//!   its SHA-512 is checked before any existing runner is touched. A mismatch returns an error
//!   and leaves the installed tree and manifest unchanged.
//! * **No archive escape.** Tar entries with absolute paths, `..`, symlinks, hard links or
//!   unsupported special files are rejected. The extracted tree is walked again before the
//!   atomic rename.
//! * **No active-runner update while the game runs.** The policy layer is pure and testable;
//!   switching a version always requires explicit consent.
//! * **External runners are read-only.** GE-Proton, Proton-CachyOS, UMU-Proton, Steam Proton and
//!   custom paths are only discovered and described. No external path is ever modified.
//!
//! Tests use synthetic local JSON/tar fixtures and a fake HTTP transport; `cargo test` never
//! opens a network connection.

use std::fmt;
use std::path::{Path, PathBuf};

pub mod archive;
pub mod external;
pub mod http;
pub mod manager;
pub mod release;
pub mod session;

pub use archive::{
    available_bytes, ensure_disk_space, extract_tar_gz, is_safe_relative, required_download_space,
    validate_payload_tree, ArchiveError,
};
pub use external::{
    classify, discover_external, ExternalProton, ExternalScanRoots, ExternalUsePlan, ProtonFlavor,
    EXTERNAL_READ_ONLY_NOTE,
};
pub use http::{
    DownloadControl, DownloadOutcome, DownloadProgress, DownloadReport, HttpTransport,
    UreqTransport,
};
pub use manager::{
    active_runner_from_root, format_unix_utc, InstallOptions, ManagedVersion, ProtonManager,
    ProtonManifest, ProtonPaths, SwitchOutcome, MANIFEST_SCHEMA,
};
pub use release::{
    parse_sha512sum, select_asset, select_asset_for, verify_sha512_file, version_key, ProtonAsset,
    ProtonRelease, ReleaseCatalog, ReleaseError, SelectedAsset, TargetArch, GE_RELEASES_API,
    GE_REPO_URL, SOURCE_GITHUB,
};
pub use session::{
    manifest_path, ProtonConsent, ProtonInstallSession, ProtonInstallSnapshot, ProtonRunState,
};

/// Root directory names under XDG roots. Everything managed lives below
/// `<data>/xenoblade-launcher/proton` unless a test or the user supplies an explicit override.
pub const LAUNCHER_DIR: &str = "xenoblade-launcher";
/// Earlier launcher directory names. Read-only migration sources; never deleted or rewritten.
pub const LEGACY_LAUNCHER_DIRS: &[&str] = &["xc2-launcher", "fefw-recomp"];
pub const PROTON_DIR: &str = "proton";

/// XDG roots plus the optional managed-runner override.
///
/// `$XDG_CONFIG_HOME` defaults to `~/.config`; `$XDG_DATA_HOME` to `~/.local/share`;
/// `$XDG_CACHE_HOME` to `~/.cache`; logs go to `$XDG_STATE_HOME/xenoblade-launcher/log` because the
/// XDG spec puts persistent logs in the state directory. A manager override replaces only the
/// Proton runner root, never the cache or log roots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XdgRoots {
    pub home: PathBuf,
    pub config: PathBuf,
    pub data: PathBuf,
    pub cache: PathBuf,
    pub state: PathBuf,
}

impl XdgRoots {
    /// Resolve roots from `HOME` and the XDG environment variables. Empty values are ignored and
    /// relative values are rejected, matching the XDG base-directory specification.
    pub fn from_environment() -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| PathBuf::from("/"));
        let env_path = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        Self::resolve(
            &home,
            env_path("XDG_CONFIG_HOME").as_deref(),
            env_path("XDG_DATA_HOME").as_deref(),
            env_path("XDG_CACHE_HOME").as_deref(),
            env_path("XDG_STATE_HOME").as_deref(),
        )
    }

    /// Deterministic resolver used by tests and by the GUI composition root.
    pub fn resolve(
        home: &Path,
        config: Option<&Path>,
        data: Option<&Path>,
        cache: Option<&Path>,
        state: Option<&Path>,
    ) -> Self {
        Self {
            config: config
                .map(Path::to_path_buf)
                .unwrap_or_else(|| home.join(".config")),
            data: data
                .map(Path::to_path_buf)
                .unwrap_or_else(|| home.join(".local").join("share")),
            cache: cache
                .map(Path::to_path_buf)
                .unwrap_or_else(|| home.join(".cache")),
            state: state
                .map(Path::to_path_buf)
                .unwrap_or_else(|| home.join(".local").join("state")),
            home: home.to_path_buf(),
        }
    }

    pub fn launcher_config(&self) -> PathBuf {
        self.config.join(LAUNCHER_DIR)
    }

    pub fn launcher_data(&self) -> PathBuf {
        self.data.join(LAUNCHER_DIR)
    }

    pub fn launcher_cache(&self) -> PathBuf {
        self.cache.join(LAUNCHER_DIR)
    }

    pub fn launcher_logs(&self) -> PathBuf {
        self.state.join(LAUNCHER_DIR).join("log")
    }

    /// Default managed-runner root: `<XDG_DATA_HOME>/xenoblade-launcher/proton`.
    pub fn managed_proton_root(&self) -> PathBuf {
        self.launcher_data().join(PROTON_DIR)
    }

    /// Copy launcher-owned config/data/cache/state from an earlier directory name to the
    /// canonical one. The old tree is left in place (no delete, no rename) and every copied file
    /// is verified byte-for-byte. A target that already exists is never merged or overwritten.
    pub fn migrate_legacy_launcher_dirs(&self) -> Vec<LauncherMigration> {
        let mut outcomes = Vec::new();
        for base in [&self.config, &self.data, &self.cache, &self.state] {
            let target = base.join(LAUNCHER_DIR);
            for legacy_name in LEGACY_LAUNCHER_DIRS {
                let legacy = base.join(legacy_name);
                if !legacy.is_dir() {
                    continue;
                }
                let status = if target.exists() {
                    LauncherMigrationStatus::TargetExists
                } else {
                    match copy_tree_verified(&legacy, &target) {
                        Ok((files, bytes)) => LauncherMigrationStatus::Copied { files, bytes },
                        Err(error) => LauncherMigrationStatus::Failed(error),
                    }
                };
                outcomes.push(LauncherMigration {
                    base: base.clone(),
                    legacy,
                    target: target.clone(),
                    status,
                });
                break;
            }
        }
        outcomes
    }
}

/// Result of migrating one XDG base directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LauncherMigration {
    pub base: PathBuf,
    pub legacy: PathBuf,
    pub target: PathBuf,
    pub status: LauncherMigrationStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LauncherMigrationStatus {
    /// The canonical directory already existed; nothing was read or written.
    TargetExists,
    /// The tree was copied and every file verified. `legacy` was not deleted.
    Copied { files: u64, bytes: u64 },
    /// Copy or verification failed. The partial target (created by this call) was removed.
    Failed(String),
}

fn copy_tree_verified(legacy: &Path, target: &Path) -> Result<(u64, u64), String> {
    let copy = || -> Result<(u64, u64), String> {
        let mut files = 0_u64;
        let mut bytes = 0_u64;
        copy_dir_recursive(legacy, target, &mut files, &mut bytes)?;
        Ok((files, bytes))
    };
    match copy() {
        Ok(result) => Ok(result),
        Err(error) => {
            // The target did not exist before this call, so removing the partial copy is safe.
            let _ = std::fs::remove_dir_all(target);
            Err(error)
        }
    }
}

fn copy_dir_recursive(
    source: &Path,
    target: &Path,
    files: &mut u64,
    bytes: &mut u64,
) -> Result<(), String> {
    std::fs::create_dir_all(target)
        .map_err(|error| format!("could not create {}: {error}", target.display()))?;
    let entries = std::fs::read_dir(source)
        .map_err(|error| format!("could not read {}: {error}", source.display()))?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let from = entry.path();
        let to = target.join(&name);
        let metadata = std::fs::symlink_metadata(&from)
            .map_err(|error| format!("could not inspect {}: {error}", from.display()))?;
        let kind = metadata.file_type();
        if kind.is_symlink() {
            let link = std::fs::read_link(&from)
                .map_err(|error| format!("could not read link {}: {error}", from.display()))?;
            copy_symlink(&link, &to)?;
            let copied = std::fs::read_link(&to)
                .map_err(|error| format!("could not verify link {}: {error}", to.display()))?;
            if copied != link {
                return Err(format!("symlink mismatch at {}", to.display()));
            }
        } else if kind.is_dir() {
            copy_dir_recursive(&from, &to, files, bytes)?;
        } else if kind.is_file() {
            std::fs::copy(&from, &to).map_err(|error| {
                format!(
                    "could not copy {} to {}: {error}",
                    from.display(),
                    to.display()
                )
            })?;
            let size = std::fs::metadata(&to)
                .map_err(|error| format!("could not inspect {}: {error}", to.display()))?
                .len();
            *files += 1;
            *bytes += size;
            verify_file(&from, &to, size)?;
        }
    }
    Ok(())
}

fn copy_symlink(link: &Path, target: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(link, target)
            .map_err(|error| format!("could not create symlink {}: {error}", target.display()))
    }
    #[cfg(not(unix))]
    {
        let _ = (link, target);
        Err("launcher migration only supports symlinks on Unix".into())
    }
}

fn verify_file(source: &Path, target: &Path, size: u64) -> Result<(), String> {
    if source == target {
        return Ok(());
    }
    use sha2::{Digest, Sha256};
    let digest = |path: &Path| -> Result<String, String> {
        let mut file = std::fs::File::open(path)
            .map_err(|error| format!("could not open {}: {error}", path.display()))?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; 1 << 20];
        loop {
            let read = std::io::Read::read(&mut file, &mut buffer)
                .map_err(|error| format!("could not read {}: {error}", path.display()))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(format!("{:x}", hasher.finalize()))
    };
    if std::fs::metadata(target)
        .map(|metadata| metadata.len())
        .unwrap_or_default()
        != size
    {
        return Err(format!("size mismatch at {}", target.display()));
    }
    if digest(source)? != digest(target)? {
        return Err(format!("content mismatch at {}", target.display()));
    }
    Ok(())
}

/// Update modes. `Notify` is the default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UpdateMode {
    /// Never check automatically; the user asks for a version explicitly.
    Manual,
    /// Discover newer versions and show a notice, but never install or switch.
    #[default]
    Notify,
    /// Install a newer version when no game is running. Switching still needs consent.
    Automatic,
}

impl UpdateMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            UpdateMode::Manual => "manual",
            UpdateMode::Notify => "notify",
            UpdateMode::Automatic => "automatic",
        }
    }
}

impl fmt::Display for UpdateMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A pure update decision. It never mutates anything; the caller acts on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateDecision {
    /// The installed version is current, or no newer version exists.
    UpToDate,
    /// The user must confirm a download (Manual/Notify).
    Notify { available: String },
    /// Automatic mode may install the newer version into a new directory.
    AutoInstall { available: String },
    /// A game is running; no install, switch or removal is allowed.
    BlockedByGame { available: String },
    /// The newer release is active and switching without consent is forbidden.
    RequiresConsent { active: String, available: String },
}

/// Evaluate the update policy.
///
/// `active` is the version the running configuration points at. `available` is the stable
/// release the catalog chose, if any. The rules mirror the spec:
///
/// 1. a game in progress blocks every mutation, even `Automatic`;
/// 2. `Manual` never discovers or acts on its own;
/// 3. `Notify` only reports;
/// 4. `Automatic` may install a *new* directory while idle, but activation is a separate,
///    consent-gated operation ([`SwitchConsent`]).
pub fn update_decision(
    mode: UpdateMode,
    active: Option<&str>,
    available: Option<&str>,
    game_running: bool,
) -> UpdateDecision {
    let Some(available) = available else {
        return UpdateDecision::UpToDate;
    };
    if active == Some(available) {
        return UpdateDecision::UpToDate;
    }
    match mode {
        UpdateMode::Manual => UpdateDecision::UpToDate,
        UpdateMode::Notify => UpdateDecision::Notify {
            available: available.to_string(),
        },
        UpdateMode::Automatic if game_running => UpdateDecision::BlockedByGame {
            available: available.to_string(),
        },
        UpdateMode::Automatic => UpdateDecision::AutoInstall {
            available: available.to_string(),
        },
    }
}

/// Explicit consent for switching the active runner. `game_running` is a separate fact, not a
/// consent value: a running game always blocks the switch even when consent was granted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwitchConsent {
    granted: bool,
    pub game_running: bool,
}

impl SwitchConsent {
    pub const fn granted() -> Self {
        Self {
            granted: true,
            game_running: false,
        }
    }

    pub const fn denied() -> Self {
        Self {
            granted: false,
            game_running: false,
        }
    }

    pub const fn during_game() -> Self {
        Self {
            granted: false,
            game_running: true,
        }
    }

    pub const fn granted_during_game() -> Self {
        Self {
            granted: true,
            game_running: true,
        }
    }

    pub const fn is_granted(self) -> bool {
        self.granted
    }
}

/// True when switching `target` is permitted. Kept separate from [`update_decision`] because
/// switching is always explicit: the user (or an automation acting on the user's behalf) must set
/// `consent`, and no game may be running.
pub fn can_switch(consent: SwitchConsent, active: Option<&str>, target: &str) -> bool {
    if active == Some(target) {
        return false;
    }
    consent.is_granted() && !consent.game_running
}

/// Errors from the manager. Every failure names the operation; callers show the text verbatim.
#[derive(Debug)]
pub enum ManagerError {
    Http(String),
    Release(ReleaseError),
    Archive(ArchiveError),
    Io {
        what: String,
        source: std::io::Error,
    },
    ChecksumMismatch {
        expected: String,
        actual: String,
    },
    MissingSha512 {
        asset: String,
    },
    InsufficientSpace {
        required: u64,
        available: u64,
        path: PathBuf,
    },
    Cancelled,
    UnknownVersion(String),
    ActiveVersion(String),
    VersionRunning(String),
    ConsentRequired(String),
    Manifest(String),
    InvalidRelease(String),
}

impl fmt::Display for ManagerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ManagerError::Http(e) => write!(f, "network request failed: {e}"),
            ManagerError::Release(e) => write!(f, "release metadata is unusable: {e}"),
            ManagerError::Archive(e) => write!(f, "downloaded archive is unusable: {e}"),
            ManagerError::Io { what, source } => write!(f, "{what}: {source}"),
            ManagerError::ChecksumMismatch { expected, actual } => write!(
                f,
                "SHA-512 mismatch: expected {expected}, got {actual}; nothing was installed"
            ),
            ManagerError::MissingSha512 { asset } => {
                write!(f, "release asset {asset} has no matching .sha512sum")
            }
            ManagerError::InsufficientSpace {
                required,
                available,
                path,
            } => write!(
                f,
                "not enough free space at {}: need {required} bytes, {available} available",
                path.display()
            ),
            ManagerError::Cancelled => f.write_str("download cancelled; partial data was kept"),
            ManagerError::UnknownVersion(v) => {
                write!(f, "version {v} is not managed by the launcher")
            }
            ManagerError::ActiveVersion(v) => {
                write!(f, "version {v} is active and cannot be removed")
            }
            ManagerError::VersionRunning(v) => {
                write!(f, "version {v} is in use by a running game")
            }
            ManagerError::ConsentRequired(v) => write!(
                f,
                "switching to {v} requires explicit consent and no running game"
            ),
            ManagerError::Manifest(e) => write!(f, "manifest is unusable: {e}"),
            ManagerError::InvalidRelease(e) => write!(f, "invalid release: {e}"),
        }
    }
}

impl std::error::Error for ManagerError {}

impl From<ReleaseError> for ManagerError {
    fn from(value: ReleaseError) -> Self {
        ManagerError::Release(value)
    }
}

impl From<ArchiveError> for ManagerError {
    fn from(value: ArchiveError) -> Self {
        ManagerError::Archive(value)
    }
}

#[cfg(test)]
mod tests;
