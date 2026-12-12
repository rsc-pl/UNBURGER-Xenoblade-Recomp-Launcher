// SPDX-License-Identifier: GPL-3.0-or-later
//! Upstream payload bootstrap and layout resolution.
//!
//! The release package `XC2-package-dist-<version>.zip` is **flat**: `engine/`, `runtime/`,
//! `tools/`, `xc2/`, `third_party/` sit at the top and the upstream engine moves them into
//! `<install>/app/` on its first run. The launcher therefore has three distinct roots:
//!
//! ```text
//! install_root  the player's game folder (exefs/, romfs/, nup_dump/, nxrt.ini, work/, app/)
//! app_root      <install>/app (the upstream payload: engine/xc2_setup.py, runtime/, tools/)
//! payload_root  app_root when the payload lives there, otherwise install_root (legacy checkout)
//! ```
//!
//! Passing `install_root` as the engine root looks for `<install>/engine/xc2_setup.py` and reports
//! a generic doctor failure. Every setup run resolves the layout first and, when the payload is
//! absent, downloads/verifies/extracts the pinned official package before the doctor can run. A
//! missing payload is a `MissingUpstreamPackage`/`BootstrapFailed` failure, never "doctor
//! rejected this machine".
//!
//! Nothing here touches `exefs/`, `romfs/`, `nup_dump/`, `game/`, `mods/`, `save/` or the player's
//! `.nup` file. Only `<install>/app` and `work/updates/` staging are written.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use zip::ZipArchive;

use crate::proton_manager::{DownloadControl, DownloadProgress, HttpTransport};
use crate::setup::native_link::{adapter_for_base, adapter_for_version};
use crate::setup::orchestrator::SetupFailure;
use crate::setup::{CancelToken, SetupMode};

/// Pinned upstream release that this launcher bootstraps.
pub const BOOTSTRAP_VERSION: &str = "0.4.0";
pub const BOOTSTRAP_PACKAGE_NAME: &str = "XC2-package-dist-0.4.0.zip";
pub const BOOTSTRAP_PACKAGE_URL: &str = "https://github.com/weile10000/xc2-ns2-recomp/releases/download/v0.4.0/XC2-package-dist-0.4.0.zip";
pub const BOOTSTRAP_SUMS_URL: &str =
    "https://github.com/weile10000/xc2-ns2-recomp/releases/download/v0.4.0/SHA256SUMS.txt";
/// SHA-256 from the official `SHA256SUMS.txt` for the pinned package. Used for a local archive
/// when no separate sums file is supplied, so an offline bootstrap still verifies the bytes.
pub const BOOTSTRAP_PACKAGE_SHA256: &str =
    "bcc356ba2d826f1f0ee5e82bd856a0ddd875b068c088ffe02b9292b3d2fed58a";

/// Files/directories that make `<install>/app` a usable upstream payload.
pub const PAYLOAD_REQUIRED_FILES: &[&str] = &["engine/xc2_setup.py", "runtime/xc2_rt.lib"];
pub const PAYLOAD_REQUIRED_DIRS: &[&str] = &["tools/python"];

/// What the installed upstream payload actually proves about itself.
///
/// Structural presence alone never establishes identity: the engine file is hashed and matched
/// against the pinned adapter bases. A declared version marker is supporting evidence: a
/// recognised version that disagrees with the engine bytes makes the payload unverified, while a
/// marker the launcher does not recognise is ignored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PayloadIdentity {
    /// No payload folder and no engine file.
    Missing,
    /// Some payload files exist, but the package would be damaged or half-written.
    Incomplete { missing: Vec<String> },
    /// The engine hash and package components match the pinned production release.
    Current {
        version: String,
        engine_sha256: String,
    },
    /// A recognised earlier upstream release. Usable for diagnostics/import, and the normal
    /// online Setup migrates it to [`Current`](Self::Current).
    SupportedOlder {
        version: String,
        engine_sha256: String,
    },
    /// The engine bytes do not match a supported package, the engine file cannot be read, or a
    /// declared version contradicts the engine bytes.
    Unknown { reason: String },
    /// An explicit source checkout (`tools/setup/xc2_setup.py`), not a release payload.
    DevelopmentCheckout,
}

impl PayloadIdentity {
    pub fn is_current(&self) -> bool {
        matches!(self, PayloadIdentity::Current { .. })
    }

    /// A payload this launcher can run: the pinned release, a supported earlier release, or an
    /// explicit development checkout. `Unknown` and `Incomplete` are never usable.
    pub fn is_usable(&self) -> bool {
        matches!(
            self,
            PayloadIdentity::Current { .. }
                | PayloadIdentity::SupportedOlder { .. }
                | PayloadIdentity::DevelopmentCheckout
        )
    }

    /// The version established by the engine bytes, never by a marker alone.
    pub fn version(&self) -> Option<&str> {
        match self {
            PayloadIdentity::Current { version, .. }
            | PayloadIdentity::SupportedOlder { version, .. } => Some(version),
            _ => None,
        }
    }

    pub fn engine_sha256(&self) -> Option<&str> {
        match self {
            PayloadIdentity::Current { engine_sha256, .. }
            | PayloadIdentity::SupportedOlder { engine_sha256, .. } => Some(engine_sha256),
            _ => None,
        }
    }

    /// A short description for logs, diagnostics and errors.
    pub fn describe(&self) -> String {
        match self {
            PayloadIdentity::Missing => "no upstream payload is installed".into(),
            PayloadIdentity::Incomplete { missing } => {
                format!("the upstream payload is incomplete (missing {})", missing.join(", "))
            }
            PayloadIdentity::Current { version, .. } => {
                format!("the verified upstream payload v{version} is installed")
            }
            PayloadIdentity::SupportedOlder { version, .. } => format!(
                "the supported upstream payload v{version} is installed, but the pinned production payload is v{BOOTSTRAP_VERSION}; normal online Setup migrates it"
            ),
            PayloadIdentity::Unknown { reason } => format!("the upstream payload identity is unverified: {reason}"),
            PayloadIdentity::DevelopmentCheckout => {
                "an explicit development checkout provides the upstream engine".into()
            }
        }
    }
}

const MAX_ZIP_ENTRIES: usize = 200_000;
const MAX_UNCOMPRESSED: u64 = 8 * 1024 * 1024 * 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// The three roots every setup caller must keep apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallLayout {
    /// The player's game folder.
    pub install_root: PathBuf,
    /// `<install>/app`, whether or not it exists yet.
    pub app_root: PathBuf,
    /// The folder the upstream engine runs from: `app_root` when it is the payload, otherwise
    /// the legacy flat `install_root`.
    pub payload_root: PathBuf,
}

impl InstallLayout {
    pub fn resolve(install_root: &Path) -> Self {
        let app_root = install_root.join("app");
        // Root resolution is a layout question, not an identity question. An engine under `app/`
        // means the upstream tree lives there even when a component is missing or older, so the
        // repair/migration path keeps reading the same root.
        let app_has_engine = app_root.join("engine").join("xc2_setup.py").is_file();
        let payload_root = if app_has_engine || payload_complete(&app_root) {
            app_root.clone()
        } else {
            install_root.to_path_buf()
        };
        Self {
            install_root: install_root.to_path_buf(),
            app_root,
            payload_root,
        }
    }

    /// The installed `<install>/app` identity.
    pub fn identity(&self) -> PayloadIdentity {
        payload_identity(&self.app_root)
    }

    /// True when `<install>/app` holds a payload this launcher can run (pinned, supported earlier,
    /// or a checkout). It is not proof that the payload is the pinned production release.
    pub fn payload_present(&self) -> bool {
        payload_complete(&self.app_root)
    }

    /// True only for the verified pinned production payload.
    pub fn payload_current(&self) -> bool {
        self.identity().is_current()
    }

    /// Some upstream engine is reachable, even if the payload is incomplete. Used to decide
    /// whether a missing-payload setup run needs bootstrap or a hard `MissingUpstreamPackage`.
    pub fn has_engine(&self) -> bool {
        self.app_root.join("engine").join("xc2_setup.py").is_file()
            || self
                .install_root
                .join("engine")
                .join("xc2_setup.py")
                .is_file()
            || self
                .install_root
                .join("tools")
                .join("setup")
                .join("xc2_setup.py")
                .is_file()
    }

    pub fn missing_payload(&self) -> Vec<String> {
        missing_payload(&self.app_root)
    }
}

/// True when `app_root` holds a payload this launcher can run. This replaces the old
/// file-existence check: an engine whose SHA-256 is not a supported upstream base is unknown, not
/// complete.
pub fn payload_complete(app_root: &Path) -> bool {
    payload_identity(app_root).is_usable()
}

/// The authoritative identity of a release payload folder. Read-only.
pub fn payload_identity(app_root: &Path) -> PayloadIdentity {
    if !app_root.is_dir() {
        return PayloadIdentity::Missing;
    }
    let missing = missing_payload(app_root);
    let engine = app_root.join("engine").join("xc2_setup.py");
    if !engine.is_file() {
        // An empty or unrelated folder is missing; a partially populated payload is damaged.
        if missing.len() == PAYLOAD_REQUIRED_FILES.len() + PAYLOAD_REQUIRED_DIRS.len() {
            return PayloadIdentity::Missing;
        }
        return PayloadIdentity::Incomplete { missing };
    }
    let Some(engine_sha256) = sha256_file(&engine) else {
        return PayloadIdentity::Unknown {
            reason: format!("{} is not readable", engine.display()),
        };
    };

    // A version marker is supporting evidence, never authority. A recognised version that
    // disagrees with the engine bytes describes a mixed or half-written payload; a marker the
    // launcher does not recognise is ignored and the engine hash decides.
    for version in declared_payload_versions(app_root) {
        if let Some(adapter) = adapter_for_version(&version) {
            if !adapter.base_sha256.eq_ignore_ascii_case(&engine_sha256) {
                return PayloadIdentity::Unknown {
                    reason: format!(
                        "the payload declares v{version} but engine/xc2_setup.py has SHA-256 {engine_sha256}, which does not match that release"
                    ),
                };
            }
        }
    }

    let Some(adapter) = adapter_for_base(&engine_sha256) else {
        return PayloadIdentity::Unknown {
            reason: format!(
                "engine/xc2_setup.py has SHA-256 {engine_sha256}, which matches no supported upstream release"
            ),
        };
    };
    if missing.is_empty() && adapter.upstream_version == BOOTSTRAP_VERSION {
        PayloadIdentity::Current {
            version: adapter.upstream_version.to_string(),
            engine_sha256,
        }
    } else if missing.is_empty() {
        PayloadIdentity::SupportedOlder {
            version: adapter.upstream_version.to_string(),
            engine_sha256,
        }
    } else {
        PayloadIdentity::Incomplete { missing }
    }
}

/// Identity of the payload a Setup mode would run. This also recognises the flat package layout
/// and an explicit source checkout, both of which the app-only identity cannot see.
pub fn install_payload_identity(install_root: &Path, mode: SetupMode) -> PayloadIdentity {
    let app = install_root.join("app");
    let app_identity = payload_identity(&app);
    if app_identity.is_usable() {
        return app_identity;
    }
    // A legacy flat release keeps the payload folders at the install root.
    let flat = payload_identity(install_root);
    if flat.is_usable() {
        return flat;
    }
    if mode == SetupMode::Checkout && is_development_checkout(install_root) {
        return PayloadIdentity::DevelopmentCheckout;
    }
    if matches!(app_identity, PayloadIdentity::Missing) {
        flat
    } else {
        app_identity
    }
}

/// A source checkout keeps the upstream engine at `tools/setup/xc2_setup.py`.
pub fn is_development_checkout(install_root: &Path) -> bool {
    install_root
        .join("tools")
        .join("setup")
        .join("xc2_setup.py")
        .is_file()
        && !install_root.join("engine").is_dir()
}

/// The version a UI may display: the engine-verified release when known. The engine bytes decide
/// the release, so an unrecognised payload has no verified version to show.
pub fn payload_display_version(payload_root: &Path) -> Option<String> {
    payload_identity(payload_root).version().map(str::to_owned)
}

fn declared_payload_versions(payload_root: &Path) -> Vec<String> {
    let mut versions = Vec::new();
    for name in ["PAYLOAD-VERSION", ".payload"] {
        if let Some(value) = read_marker_version(&payload_root.join(name)) {
            versions.push(value);
        }
    }
    if let Some(value) = read_marker_version(&payload_root.join(".bootstrap.json")) {
        versions.push(value);
    }
    versions.sort();
    versions.dedup();
    versions
}

fn read_marker_version(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return value
            .get("version")
            .and_then(|version| version.as_str())
            .map(str::trim)
            .filter(|version| !version.is_empty() && version.len() <= 128)
            .map(str::to_owned);
    }
    Some(trimmed.lines().next()?.trim().to_owned())
        .filter(|version| !version.is_empty() && version.len() <= 128)
}

fn sha256_file(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Some(format!("{:x}", hasher.finalize()))
}

pub fn missing_payload(app_root: &Path) -> Vec<String> {
    let mut missing = Vec::new();
    for rel in PAYLOAD_REQUIRED_FILES {
        if !app_root.join(rel).is_file() {
            missing.push((*rel).to_string());
        }
    }
    for rel in PAYLOAD_REQUIRED_DIRS {
        if !app_root.join(rel).is_dir() {
            missing.push(format!("{rel}/"));
        }
    }
    missing
}

/// Where the package comes from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum BootstrapSource {
    /// No download/extract is allowed (offline or no explicit source).
    #[default]
    None,
    /// A local official package. Bootstrap still verifies its SHA-256.
    Archive {
        path: PathBuf,
        /// Optional `SHA256SUMS.txt` beside the archive.
        sums: Option<PathBuf>,
    },
    /// Download `BOOTSTRAP_PACKAGE_NAME` and `SHA256SUMS.txt` from the pinned official release.
    Official,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootstrapOptions {
    pub source: BootstrapSource,
    /// Overrides the expected hash. Otherwise the sums file or the pinned v0.4.0 hash is used.
    pub expected_sha256: Option<String>,
    /// Install the archive even when a usable older payload is already present. Normal Setup sets
    /// this when the installed identity is not the pinned production release.
    pub migrate: bool,
}

impl Default for BootstrapOptions {
    fn default() -> Self {
        Self {
            source: BootstrapSource::None,
            expected_sha256: None,
            migrate: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootstrapPhase {
    Checking,
    Downloading,
    Verifying,
    Extracting,
    Installing,
    Complete,
}

impl BootstrapPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            BootstrapPhase::Checking => "checking the upstream payload",
            BootstrapPhase::Downloading => "downloading the upstream package",
            BootstrapPhase::Verifying => "verifying the upstream package",
            BootstrapPhase::Extracting => "extracting the upstream package",
            BootstrapPhase::Installing => "installing <install>/app",
            BootstrapPhase::Complete => "upstream payload ready",
        }
    }
}

/// One progress event. A field is `None` while the quantity is not known yet, which is exactly
/// what an indeterminate progress bar needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootstrapProgress {
    pub phase: BootstrapPhase,
    pub bytes_done: Option<u64>,
    pub bytes_total: Option<u64>,
    pub files_done: Option<u64>,
    pub files_total: Option<u64>,
}

impl BootstrapProgress {
    pub fn new(phase: BootstrapPhase) -> Self {
        Self {
            phase,
            bytes_done: None,
            bytes_total: None,
            files_done: None,
            files_total: None,
        }
    }

    pub fn with_bytes(phase: BootstrapPhase, done: u64, total: Option<u64>) -> Self {
        Self {
            phase,
            bytes_done: Some(done),
            bytes_total: total,
            files_done: None,
            files_total: None,
        }
    }

    pub fn operation(&self) -> String {
        self.phase.as_str().to_string()
    }
}

pub trait BootstrapObserver: Send + Sync {
    fn publish(&self, progress: BootstrapProgress);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BootstrapError {
    MissingPackage(String),
    Download(String),
    Verify(String),
    Archive(String),
    Layout(String),
    Cancelled,
    Io(String),
}

impl BootstrapError {
    pub fn failure(&self) -> SetupFailure {
        match self {
            BootstrapError::MissingPackage(_) => SetupFailure::MissingUpstreamPackage,
            BootstrapError::Layout(_) => SetupFailure::InvalidLayout,
            BootstrapError::Cancelled => SetupFailure::Interrupted,
            _ => SetupFailure::BootstrapFailed,
        }
    }
}

impl std::fmt::Display for BootstrapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BootstrapError::MissingPackage(detail) => {
                write!(f, "the upstream package is missing: {detail}")
            }
            BootstrapError::Download(detail) => write!(f, "upstream download failed: {detail}"),
            BootstrapError::Verify(detail) => write!(f, "upstream verification failed: {detail}"),
            BootstrapError::Archive(detail) => write!(f, "upstream archive is unusable: {detail}"),
            BootstrapError::Layout(detail) => write!(f, "upstream layout is invalid: {detail}"),
            BootstrapError::Cancelled => f.write_str("bootstrap was cancelled"),
            BootstrapError::Io(detail) => write!(f, "bootstrap I/O error: {detail}"),
        }
    }
}

impl std::error::Error for BootstrapError {}

/// Publishes at most one event per `PROGRESS_INTERVAL`, plus the final event. Avoids flooding the
/// GUI with 20k extraction events while still showing movement.
struct Gate<'a> {
    observer: Option<&'a dyn BootstrapObserver>,
    last: Instant,
}

impl<'a> Gate<'a> {
    fn new(observer: Option<&'a dyn BootstrapObserver>) -> Self {
        Self {
            observer,
            last: Instant::now() - PROGRESS_INTERVAL,
        }
    }

    fn send(&mut self, progress: BootstrapProgress) {
        if let Some(observer) = self.observer {
            observer.publish(progress);
        }
        self.last = Instant::now();
    }

    fn tick(&mut self, progress: BootstrapProgress) {
        if self.last.elapsed() >= PROGRESS_INTERVAL {
            self.send(progress);
        }
    }

    fn finish(&mut self, progress: BootstrapProgress) {
        self.send(progress);
    }
}

fn io_error(context: impl Into<String>, error: impl std::fmt::Display) -> BootstrapError {
    BootstrapError::Io(format!("{}: {error}", context.into()))
}

fn now_stamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|_| "0".into())
}

/// Ensure `<install>/app` holds the pinned upstream payload.
///
/// * The verified pinned payload returns immediately (`Checking` → `Complete`). A supported older
///   payload also returns when `options.migrate` is false; normal Setup sets it to true so the
///   pinned release replaces it.
/// * A missing payload is downloaded (official source) or read (local archive), verified against
///   its pinned digest, safely extracted into `work/updates/staging/`, and assembled into a staged
///   `app/` before the active tree is touched.
/// * The staged tree is validated, then switched in with two renames. A failure or cancellation
///   before the switch leaves the previous `app/` untouched; a failure after it restores the
///   previous tree.
/// * Player data outside `app/` is never touched. Valid `build/lift`, mods, saves, voice data and
///   configuration stay where they are.
pub fn bootstrap_payload(
    install_root: &Path,
    options: &BootstrapOptions,
    cancel: &CancelToken,
    observer: Option<&dyn BootstrapObserver>,
    http: Option<&dyn HttpTransport>,
) -> Result<InstallLayout, BootstrapError> {
    let mut gate = Gate::new(observer);
    gate.send(BootstrapProgress::new(BootstrapPhase::Checking));
    recover_interrupted_switch(install_root)?;

    let mut layout = InstallLayout::resolve(install_root);
    if layout.payload_current() || (!options.migrate && layout.payload_present()) {
        gate.finish(BootstrapProgress::new(BootstrapPhase::Complete));
        return Ok(layout);
    }
    if cancel.is_cancelled() {
        return Err(BootstrapError::Cancelled);
    }

    // A recognised flat package is adopted into `app/` first. The current release is then reused
    // without downloading it again; a supported older one still has to be staged and replaced.
    if !layout.app_root.exists()
        && payload_identity(install_root).is_usable()
        && crate::setup::import::migrate_layout(install_root).is_ok()
    {
        let migrated = InstallLayout::resolve(install_root);
        if migrated.payload_current() || (!options.migrate && migrated.payload_present()) {
            gate.finish(BootstrapProgress::new(BootstrapPhase::Complete));
            return Ok(migrated);
        }
        layout = migrated;
    }

    let staging = install_root
        .join("work")
        .join("updates")
        .join("staging")
        .join(format!("bootstrap-{BOOTSTRAP_VERSION}"));
    let downloads = install_root.join("work").join("updates").join("downloads");
    let extracted = staging.join("extracted");
    let staged_app = staging.join("app-new");

    let official = matches!(options.source, BootstrapSource::Official);
    let (archive, archive_sha256) = match &options.source {
        BootstrapSource::None => {
            let identity = install_payload_identity(install_root, SetupMode::Package);
            return Err(BootstrapError::MissingPackage(format!(
                "{} is not the pinned upstream payload ({}); no upstream package source is configured",
                layout.app_root.display(),
                identity.describe()
            )));
        }
        BootstrapSource::Archive { path, sums } => {
            if !path.is_file() {
                return Err(BootstrapError::MissingPackage(format!(
                    "{} does not exist",
                    path.display()
                )));
            }
            let expected = expected_hash(options, sums.as_deref(), path)?;
            let actual = verify_with_progress(path, &expected, cancel, &mut gate)?;
            (path.clone(), actual)
        }
        BootstrapSource::Official => {
            let http = http.ok_or_else(|| {
                BootstrapError::Download(
                    "no HTTP transport is configured for the official package".into(),
                )
            })?;
            download_official(&downloads, cancel, &mut gate, http)?
        }
    };

    if cancel.is_cancelled() {
        return Err(BootstrapError::Cancelled);
    }

    if extracted.exists() {
        fs::remove_dir_all(&extracted)
            .map_err(|e| io_error(format!("could not clear {}", extracted.display()), e))?;
    }
    fs::create_dir_all(&extracted)
        .map_err(|e| io_error(format!("could not create {}", extracted.display()), e))?;
    extract_zip_with_progress(&archive, &extracted, cancel, &mut gate)?;
    if cancel.is_cancelled() {
        return Err(BootstrapError::Cancelled);
    }

    let source_root = find_payload_dir(&extracted)?;
    if staged_app.exists() {
        fs::remove_dir_all(&staged_app)
            .map_err(|e| io_error(format!("could not clear {}", staged_app.display()), e))?;
    }
    fs::create_dir_all(&staged_app)
        .map_err(|e| io_error(format!("could not create {}", staged_app.display()), e))?;

    gate.send(BootstrapProgress::new(BootstrapPhase::Installing));
    let entries = fs::read_dir(&source_root)
        .map_err(|e| io_error(format!("could not read {}", source_root.display()), e))?;
    for entry in entries.flatten() {
        if cancel.is_cancelled() {
            let _ = fs::remove_dir_all(&staged_app);
            return Err(BootstrapError::Cancelled);
        }
        let destination = staged_app.join(entry.file_name());
        move_entry(&entry.path(), &destination)?;
    }

    let staged_identity = payload_identity(&staged_app);
    if !staged_identity.is_usable() {
        let _ = fs::remove_dir_all(&staged_app);
        return Err(BootstrapError::Layout(format!(
            "{} was extracted but is not a runnable payload: {}",
            archive.display(),
            staged_identity.describe()
        )));
    }
    if official && !staged_identity.is_current() {
        let _ = fs::remove_dir_all(&staged_app);
        return Err(BootstrapError::Layout(format!(
            "the official package {} does not contain the pinned payload: {}",
            archive.display(),
            staged_identity.describe()
        )));
    }
    let version = staged_identity
        .version()
        .unwrap_or(BOOTSTRAP_VERSION)
        .to_string();
    write_bootstrap_marker(&staged_app, &archive, &archive_sha256, &version)?;

    let stamp = now_stamp();
    let previous = switch_staged_app(install_root, &layout.app_root, &staged_app, &stamp)?;
    let installed = InstallLayout::resolve(install_root);
    let identity = installed.identity();
    let acceptable = identity.is_usable() && (!official || identity.is_current());
    if !acceptable {
        // Roll back so a failed validation never strands the player with the new tree.
        let failed = install_root
            .join("work")
            .join("updates")
            .join("previous")
            .join(format!("app-failed-{stamp}"));
        let _ = fs::rename(&installed.app_root, &failed);
        if let Some(previous) = &previous {
            let _ = fs::rename(previous, &installed.app_root);
        }
        return Err(BootstrapError::Layout(format!(
            "{} failed identity validation after installation ({}); the previous payload was restored",
            installed.app_root.display(),
            identity.describe()
        )));
    }

    // The staging tree is no longer needed after a successful switch. Keep the archive and the
    // previous app under `work/updates/previous/` for recovery.
    let _ = fs::remove_dir_all(&staging);
    gate.finish(BootstrapProgress::new(BootstrapPhase::Complete));
    Ok(installed)
}

/// A crash between the two switch renames leaves `app/` absent while the previous tree is still
/// under `work/updates/previous/`. Restore it before deciding whether the payload is usable.
fn recover_interrupted_switch(install_root: &Path) -> Result<(), BootstrapError> {
    let app = install_root.join("app");
    if app.exists() {
        return Ok(());
    }
    let previous = install_root.join("work").join("updates").join("previous");
    let mut candidates: Vec<PathBuf> = fs::read_dir(&previous)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.file_name().to_string_lossy().starts_with("app-"))
                .map(|entry| entry.path())
                .filter(|path| path.is_dir())
                .collect()
        })
        .unwrap_or_default();
    candidates.sort();
    if let Some(latest) = candidates.pop() {
        fs::rename(&latest, &app).map_err(|e| {
            io_error(
                format!(
                    "could not restore the previous payload {} to {}",
                    latest.display(),
                    app.display()
                ),
                e,
            )
        })?;
    }
    Ok(())
}

/// Move the active `app/` aside and rename the validated staged tree into place. On a rename
/// failure the previous tree is restored immediately.
fn switch_staged_app(
    install_root: &Path,
    app_root: &Path,
    staged_app: &Path,
    stamp: &str,
) -> Result<Option<PathBuf>, BootstrapError> {
    let previous = if app_root.exists() {
        let previous = install_root
            .join("work")
            .join("updates")
            .join("previous")
            .join(format!("app-{stamp}"));
        if let Some(parent) = previous.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| io_error(format!("could not create {}", parent.display()), e))?;
        }
        fs::rename(app_root, &previous).map_err(|e| {
            io_error(
                format!(
                    "could not move {} to {}",
                    app_root.display(),
                    previous.display()
                ),
                e,
            )
        })?;
        Some(previous)
    } else {
        None
    };
    if let Err(error) = fs::rename(staged_app, app_root) {
        if let Some(previous) = &previous {
            let _ = fs::rename(previous, app_root);
        }
        return Err(io_error(
            format!(
                "could not install the staged payload {} into {}",
                staged_app.display(),
                app_root.display()
            ),
            error,
        ));
    }
    Ok(previous)
}

fn expected_hash(
    options: &BootstrapOptions,
    sums: Option<&Path>,
    archive: &Path,
) -> Result<String, BootstrapError> {
    if let Some(expected) = &options.expected_sha256 {
        return Ok(expected.to_ascii_lowercase());
    }
    if let Some(sums) = sums {
        let text = fs::read_to_string(sums)
            .map_err(|e| io_error(format!("could not read {}", sums.display()), e))?;
        let parsed = crate::updates::checksum::Sha256Sums::parse(&text)
            .map_err(|e| BootstrapError::Verify(e.to_string()))?;
        let name = archive
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let advertised = parsed
            .require(&name)
            .map_err(|e| BootstrapError::Verify(e.to_string()))?;
        // A checksum list is not a license to install another release. When the name is the
        // pinned package, its digest must still be the pinned digest.
        if name == BOOTSTRAP_PACKAGE_NAME
            && !advertised.eq_ignore_ascii_case(BOOTSTRAP_PACKAGE_SHA256)
        {
            return Err(BootstrapError::Verify(format!(
                "the SHA256SUMS file names {advertised} for {BOOTSTRAP_PACKAGE_NAME}, but this launcher pins {BOOTSTRAP_PACKAGE_SHA256}; refusing to install a different release"
            )));
        }
        return Ok(advertised);
    }
    let name = archive
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name == BOOTSTRAP_PACKAGE_NAME {
        return Ok(BOOTSTRAP_PACKAGE_SHA256.to_string());
    }
    Err(BootstrapError::Verify(format!(
        "no SHA-256 is known for {name}; pass SHA256SUMS.txt or an explicit hash"
    )))
}

fn download_official(
    downloads: &Path,
    cancel: &CancelToken,
    gate: &mut Gate<'_>,
    http: &dyn HttpTransport,
) -> Result<(PathBuf, String), BootstrapError> {
    fs::create_dir_all(downloads)
        .map_err(|e| io_error(format!("could not create {}", downloads.display()), e))?;
    let sums_path = downloads.join("SHA256SUMS.txt");
    gate.send(BootstrapProgress::new(BootstrapPhase::Downloading));
    let sums_text = http
        .get_text(BOOTSTRAP_SUMS_URL)
        .map_err(BootstrapError::Download)?;
    fs::write(&sums_path, &sums_text)
        .map_err(|e| io_error(format!("could not write {}", sums_path.display()), e))?;
    let sums = crate::updates::checksum::Sha256Sums::parse(&sums_text)
        .map_err(|e| BootstrapError::Verify(e.to_string()))?;
    let advertised = sums
        .require(BOOTSTRAP_PACKAGE_NAME)
        .map_err(|e| BootstrapError::Verify(e.to_string()))?;
    if !advertised.eq_ignore_ascii_case(BOOTSTRAP_PACKAGE_SHA256) {
        return Err(BootstrapError::Verify(format!(
            "the publisher's SHA256SUMS names {advertised} for {BOOTSTRAP_PACKAGE_NAME}, but this launcher pins {BOOTSTRAP_PACKAGE_SHA256}; refusing to install a different release"
        )));
    }

    let archive = downloads.join(BOOTSTRAP_PACKAGE_NAME);
    if archive.is_file() {
        match verify_with_progress(&archive, BOOTSTRAP_PACKAGE_SHA256, cancel, gate) {
            Ok(actual) => return Ok((archive, actual)),
            Err(BootstrapError::Cancelled) => return Err(BootstrapError::Cancelled),
            Err(_) => {
                // A corrupt cache is not a manual-cleanup problem: remove it and download again.
                let _ = fs::remove_file(&archive);
            }
        }
    }

    let part = downloads.join(format!("{BOOTSTRAP_PACKAGE_NAME}.part"));
    // Two attempts: the first may resume a stale `.part`; a corrupt result is removed and the
    // second attempt downloads from zero.
    for attempt in 0..2 {
        if cancel.is_cancelled() {
            return Err(BootstrapError::Cancelled);
        }
        if attempt > 0 {
            let _ = fs::remove_file(&part);
        }
        let resume_from = if attempt == 0 {
            fs::metadata(&part).map(|meta| meta.len()).unwrap_or(0)
        } else {
            0
        };
        let mut last = 0_u64;
        let outcome = http
            .download(
                BOOTSTRAP_PACKAGE_URL,
                resume_from,
                &part,
                &mut |progress: DownloadProgress| {
                    if cancel.is_cancelled() {
                        return DownloadControl::Cancel;
                    }
                    if progress.downloaded != last {
                        last = progress.downloaded;
                        gate.tick(BootstrapProgress::with_bytes(
                            BootstrapPhase::Downloading,
                            progress.downloaded,
                            progress.total,
                        ));
                    }
                    DownloadControl::Continue
                },
            )
            .map_err(BootstrapError::Download)?;
        match outcome {
            crate::proton_manager::DownloadOutcome::Complete(_) => {}
            crate::proton_manager::DownloadOutcome::Cancelled(_) => {
                return Err(BootstrapError::Cancelled)
            }
        }
        match verify_with_progress(&part, BOOTSTRAP_PACKAGE_SHA256, cancel, gate) {
            Ok(actual) => {
                fs::rename(&part, &archive).map_err(|e| {
                    io_error(
                        format!("could not move {} into place", archive.display()),
                        e,
                    )
                })?;
                return Ok((archive, actual));
            }
            Err(BootstrapError::Cancelled) => return Err(BootstrapError::Cancelled),
            Err(error) if attempt == 0 => {
                let _ = fs::remove_file(&part);
                let _ = error;
            }
            Err(error) => return Err(error),
        }
    }
    Err(BootstrapError::Download(
        "the downloaded package did not verify after a clean retry".into(),
    ))
}

fn verify_with_progress(
    path: &Path,
    expected: &str,
    cancel: &CancelToken,
    gate: &mut Gate<'_>,
) -> Result<String, BootstrapError> {
    let mut file =
        File::open(path).map_err(|e| io_error(format!("could not open {}", path.display()), e))?;
    let total = file.metadata().map(|meta| meta.len()).ok();
    gate.send(BootstrapProgress::with_bytes(
        BootstrapPhase::Verifying,
        0,
        total,
    ));
    let mut hasher = Sha256::new();
    let mut done = 0_u64;
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        if cancel.is_cancelled() {
            return Err(BootstrapError::Cancelled);
        }
        let read = file
            .read(&mut buffer)
            .map_err(|e| io_error(format!("could not read {}", path.display()), e))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        done += read as u64;
        gate.tick(BootstrapProgress::with_bytes(
            BootstrapPhase::Verifying,
            done,
            total,
        ));
    }
    let actual = format!("{:x}", hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(BootstrapError::Verify(format!(
            "{} has SHA-256 {actual}, expected {expected}",
            path.display()
        )));
    }
    gate.finish(BootstrapProgress::with_bytes(
        BootstrapPhase::Verifying,
        done,
        total.or(Some(done)),
    ));
    Ok(actual)
}

fn safe_entry(name: &str) -> Result<PathBuf, BootstrapError> {
    if name.is_empty() || name.contains('\\') {
        return Err(BootstrapError::Archive(format!("unsafe entry {name:?}")));
    }
    let path = Path::new(name);
    if path.is_absolute() {
        return Err(BootstrapError::Archive(format!("absolute entry {name:?}")));
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return Err(BootstrapError::Archive(format!("unsafe entry {name:?}"))),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(BootstrapError::Archive(format!("empty entry {name:?}")));
    }
    Ok(out)
}

fn extract_zip_with_progress(
    archive_path: &Path,
    destination: &Path,
    cancel: &CancelToken,
    gate: &mut Gate<'_>,
) -> Result<(), BootstrapError> {
    let file = File::open(archive_path)
        .map_err(|e| io_error(format!("could not open {}", archive_path.display()), e))?;
    let mut archive = ZipArchive::new(file).map_err(|e| BootstrapError::Archive(e.to_string()))?;
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(BootstrapError::Archive(format!(
            "{} entries exceed the {MAX_ZIP_ENTRIES} limit",
            archive.len()
        )));
    }
    let mut total_bytes = 0_u64;
    let mut total_files = 0_u64;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|e| BootstrapError::Archive(e.to_string()))?;
        if !entry.is_dir() {
            total_bytes = total_bytes.saturating_add(entry.size());
            total_files = total_files.saturating_add(1);
        }
        if total_bytes > MAX_UNCOMPRESSED {
            return Err(BootstrapError::Archive(format!(
                "uncompressed size exceeds {MAX_UNCOMPRESSED} bytes"
            )));
        }
    }
    gate.send(BootstrapProgress {
        phase: BootstrapPhase::Extracting,
        bytes_done: Some(0),
        bytes_total: Some(total_bytes),
        files_done: Some(0),
        files_total: Some(total_files),
    });

    fs::create_dir_all(destination)
        .map_err(|e| io_error(format!("could not create {}", destination.display()), e))?;
    let mut seen = std::collections::BTreeSet::new();
    let mut bytes_done = 0_u64;
    let mut files_done = 0_u64;
    for index in 0..archive.len() {
        if cancel.is_cancelled() {
            return Err(BootstrapError::Cancelled);
        }
        let mut entry = archive
            .by_index(index)
            .map_err(|e| BootstrapError::Archive(e.to_string()))?;
        let name = entry.name().to_string();
        if entry
            .unix_mode()
            .map(|mode| mode & 0o170000 == 0o120000)
            .unwrap_or(false)
        {
            return Err(BootstrapError::Archive(format!("symlink entry {name:?}")));
        }
        let rel = safe_entry(&name)?;
        if !seen.insert(rel.clone()) {
            return Err(BootstrapError::Archive(format!("duplicate entry {name:?}")));
        }
        let out = destination.join(&rel);
        if entry.is_dir() {
            fs::create_dir_all(&out)
                .map_err(|e| io_error(format!("could not create {}", out.display()), e))?;
            continue;
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| io_error(format!("could not create {}", parent.display()), e))?;
        }
        let mut writer = File::create(&out)
            .map_err(|e| io_error(format!("could not create {}", out.display()), e))?;
        std::io::copy(&mut entry, &mut writer)
            .map_err(|e| io_error(format!("could not write {}", out.display()), e))?;
        bytes_done = bytes_done.saturating_add(entry.size());
        files_done += 1;
        gate.tick(BootstrapProgress {
            phase: BootstrapPhase::Extracting,
            bytes_done: Some(bytes_done),
            bytes_total: Some(total_bytes),
            files_done: Some(files_done),
            files_total: Some(total_files),
        });
    }
    gate.finish(BootstrapProgress {
        phase: BootstrapPhase::Extracting,
        bytes_done: Some(bytes_done),
        bytes_total: Some(total_bytes),
        files_done: Some(files_done),
        files_total: Some(total_files),
    });
    Ok(())
}

/// Find the payload inside the extraction: `<x>/app`, `<x>` itself, or a single wrapping folder.
fn find_payload_dir(extracted: &Path) -> Result<PathBuf, BootstrapError> {
    for candidate in [extracted.join("app"), extracted.to_path_buf()] {
        if candidate.join("engine").join("xc2_setup.py").is_file() {
            return Ok(candidate);
        }
    }
    let mut dirs: Vec<PathBuf> = fs::read_dir(extracted)
        .map_err(|e| io_error(format!("could not read {}", extracted.display()), e))?
        .flatten()
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .map(|entry| entry.path())
        .collect();
    if dirs.len() == 1 && dirs[0].join("engine").join("xc2_setup.py").is_file() {
        return Ok(dirs.remove(0));
    }
    Err(BootstrapError::Layout(format!(
        "{} contains no engine/xc2_setup.py payload root",
        extracted.display()
    )))
}

fn move_entry(source: &Path, destination: &Path) -> Result<(), BootstrapError> {
    if destination.exists() {
        if destination.is_dir() {
            fs::remove_dir_all(destination)
        } else {
            fs::remove_file(destination)
        }
        .map_err(|e| io_error(format!("could not replace {}", destination.display()), e))?;
    }
    match fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(_) => copy_tree(source, destination),
    }
}

fn copy_tree(source: &Path, destination: &Path) -> Result<(), BootstrapError> {
    if source.is_dir() {
        fs::create_dir_all(destination)
            .map_err(|e| io_error(format!("could not create {}", destination.display()), e))?;
        for entry in fs::read_dir(source)
            .map_err(|e| io_error(format!("could not read {}", source.display()), e))?
            .flatten()
        {
            copy_tree(&entry.path(), &destination.join(entry.file_name()))?;
        }
        let _ = fs::remove_dir_all(source);
        Ok(())
    } else {
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| io_error(format!("could not create {}", parent.display()), e))?;
        }
        fs::copy(source, destination)
            .map_err(|e| io_error(format!("could not copy {}", source.display()), e))?;
        let _ = fs::remove_file(source);
        Ok(())
    }
}

fn write_bootstrap_marker(
    app_root: &Path,
    archive: &Path,
    package_sha256: &str,
    version: &str,
) -> Result<(), BootstrapError> {
    let engine_sha256 =
        sha256_file(&app_root.join("engine").join("xc2_setup.py")).unwrap_or_default();
    let runtime_lib_sha256 =
        sha256_file(&app_root.join("runtime").join("xc2_rt.lib")).unwrap_or_default();
    let tools_python = app_root.join("tools").join("python").is_dir();
    let marker = serde_json::json!({
        "schema": 2,
        "version": version,
        "engine_sha256": engine_sha256,
        "runtime_lib_sha256": runtime_lib_sha256,
        "tools_python": tools_python,
        "package": {
            "name": archive.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(),
            "sha256": package_sha256,
        },
        "source": archive.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(),
        "installed_at": now_stamp(),
    });
    let path = app_root.join(".bootstrap.json");
    let mut file = File::create(&path)
        .map_err(|e| io_error(format!("could not write {}", path.display()), e))?;
    writeln!(
        file,
        "{}",
        serde_json::to_string_pretty(&marker).unwrap_or_else(|_| "{}".into())
    )
    .map_err(|e| io_error(format!("could not write {}", path.display()), e))
}

/// Reuse an already unpacked NUP dump without extracting the `.nup` again.
///
/// The accepted tree is `nup_dump/` with the `.nup_done` (or legacy `NUP_DONE`) marker, a decrypted
/// `base/exefs/main` (NSO0) or a top-level `exefs/main`, `romfs/`, and optional `dlc/`. The check is
/// read-only; `nup_dump` is never modified.
pub fn detect_existing_nup_dump(install_root: &Path) -> Option<PathBuf> {
    for candidate in [install_root.join("nup_dump"), install_root.to_path_buf()] {
        let marker = candidate.join(".nup_done").is_file() || candidate.join("NUP_DONE").is_file();
        let main = if candidate.join("base/exefs/main").is_file() {
            candidate.join("base/exefs/main")
        } else {
            candidate.join("exefs/main")
        };
        let romfs = candidate.join("base/romfs").is_dir() || candidate.join("romfs").is_dir();
        if marker && main.is_file() && romfs {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::updates::checksum::sha256_hex;
    use std::sync::atomic::{AtomicU64, Ordering};
    use zip::write::SimpleFileOptions;

    static TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-bootstrap-{}-{tag}-{}",
                std::process::id(),
                TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn reference_engine() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../runtime-native/vendor/xc2/setup")
            .join("xc2_setup.py")
    }

    fn package_zip(root: &Path) -> (PathBuf, String) {
        let path = root.join(BOOTSTRAP_PACKAGE_NAME);
        let file = File::create(&path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options = SimpleFileOptions::default();
        writer.start_file("engine/xc2_setup.py", options).unwrap();
        writer
            .write_all(&fs::read(reference_engine()).unwrap())
            .unwrap();
        for (name, bytes) in [
            ("runtime/xc2_rt.lib", b"LIB".as_slice()),
            ("runtime/xc2_rt.dll", b"DLL".as_slice()),
            ("tools/python/python.exe", b"PE".as_slice()),
            ("tools/build/zig/zig.exe", b"PE".as_slice()),
            ("PAYLOAD-VERSION", b"0.3.6\n".as_slice()),
            ("README.txt", b"readme".as_slice()),
        ] {
            writer.start_file(name, options).unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap();
        let bytes = fs::read(&path).unwrap();
        (path, sha256_hex(&bytes))
    }

    fn options(archive: &Path, hash: &str) -> BootstrapOptions {
        BootstrapOptions {
            source: BootstrapSource::Archive {
                path: archive.to_path_buf(),
                sums: None,
            },
            expected_sha256: Some(hash.to_string()),
            migrate: false,
        }
    }

    #[test]
    fn layout_keeps_install_and_payload_roots_distinct() {
        let root = TempDir::new("layout");
        let layout = InstallLayout::resolve(&root.0);
        assert_eq!(layout.app_root, root.0.join("app"));
        assert_eq!(layout.payload_root, root.0);
        assert!(!layout.payload_present());
        assert_eq!(layout.identity(), PayloadIdentity::Missing);

        fs::create_dir_all(root.0.join("app/engine")).unwrap();
        fs::copy(reference_engine(), root.0.join("app/engine/xc2_setup.py")).unwrap();
        fs::create_dir_all(root.0.join("app/runtime")).unwrap();
        fs::write(root.0.join("app/runtime/xc2_rt.lib"), b"lib").unwrap();
        fs::create_dir_all(root.0.join("app/tools/python")).unwrap();
        let layout = InstallLayout::resolve(&root.0);
        assert_eq!(layout.payload_root, root.0.join("app"));
        assert!(layout.payload_present());
        assert!(!layout.payload_current());
        assert!(matches!(
            layout.identity(),
            PayloadIdentity::SupportedOlder { .. }
        ));
    }

    #[test]
    fn payload_identity_requires_component_evidence_not_a_version_string() {
        let root = TempDir::new("identity");
        let app = root.0.join("app");
        fs::create_dir_all(app.join("engine")).unwrap();
        fs::write(app.join("engine/xc2_setup.py"), b"not the upstream engine").unwrap();
        fs::create_dir_all(app.join("runtime")).unwrap();
        fs::write(app.join("runtime/xc2_rt.lib"), b"lib").unwrap();
        fs::create_dir_all(app.join("tools/python")).unwrap();
        fs::write(app.join("PAYLOAD-VERSION"), b"0.4.0\n").unwrap();
        assert!(matches!(
            payload_identity(&app),
            PayloadIdentity::Unknown { .. }
        ));

        fs::copy(reference_engine(), app.join("engine/xc2_setup.py")).unwrap();
        fs::write(app.join("PAYLOAD-VERSION"), b"0.4.0\n").unwrap();
        // A recognised marker that disagrees with the engine bytes is a mixed payload, not a
        // supported older release.
        assert!(matches!(
            payload_identity(&app),
            PayloadIdentity::Unknown { .. }
        ));
        fs::write(app.join("PAYLOAD-VERSION"), b"0.3.6\n").unwrap();
        assert!(matches!(
            payload_identity(&app),
            PayloadIdentity::SupportedOlder { version, .. } if version == "0.3.6"
        ));
    }

    #[test]
    fn current_identity_comes_from_the_pinned_engine_hash() {
        let adapter =
            adapter_for_base("2f48fd476588722e2480c592fb122db58bef61b1931cdb5703667579734689b3")
                .expect("the pinned v0.4.0 engine base is known");
        assert_eq!(adapter.upstream_version, BOOTSTRAP_VERSION);
    }

    #[test]
    fn bootstrap_extracts_and_installs_app_without_touching_player_data() {
        let root = TempDir::new("install");
        let (archive, hash) = package_zip(&root.0);
        // Recovery data lives outside app/ and must survive.
        fs::create_dir_all(root.0.join("nup_dump/base/exefs")).unwrap();
        fs::write(root.0.join("nup_dump/base/exefs/main"), b"NSO0").unwrap();
        fs::write(root.0.join("keep.txt"), b"player").unwrap();

        let layout = bootstrap_payload(
            &root.0,
            &options(&archive, &hash),
            &CancelToken::new(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(layout.payload_root, root.0.join("app"));
        assert!(layout.payload_present());
        assert!(root.0.join("app/engine/xc2_setup.py").is_file());
        assert!(root.0.join("app/.bootstrap.json").is_file());
        assert!(root.0.join("nup_dump/base/exefs/main").is_file());
        assert_eq!(fs::read(root.0.join("keep.txt")).unwrap(), b"player");
        assert!(!root
            .0
            .join("work/updates/staging/bootstrap-0.4.0/extracted")
            .exists());
    }

    #[test]
    fn a_second_bootstrap_reuses_the_payload_and_never_reextracts() {
        let root = TempDir::new("reuse");
        let (archive, hash) = package_zip(&root.0);
        let first = bootstrap_payload(
            &root.0,
            &options(&archive, &hash),
            &CancelToken::new(),
            None,
            None,
        )
        .unwrap();
        let marker = fs::read(first.app_root.join(".bootstrap.json")).unwrap();
        let second = bootstrap_payload(
            &root.0,
            &options(&archive, &hash),
            &CancelToken::new(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(second, first);
        assert_eq!(
            fs::read(second.app_root.join(".bootstrap.json")).unwrap(),
            marker
        );
        // A recognised payload with no package source is reused, never re-downloaded.
        let third = bootstrap_payload(
            &root.0,
            &BootstrapOptions::default(),
            &CancelToken::new(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(third, first);
    }

    #[test]
    fn a_wrong_hash_never_installs_anything() {
        let root = TempDir::new("hash");
        let (archive, _) = package_zip(&root.0);
        let error = bootstrap_payload(
            &root.0,
            &options(&archive, &"0".repeat(64)),
            &CancelToken::new(),
            None,
            None,
        )
        .unwrap_err();
        assert!(matches!(error, BootstrapError::Verify(_)));
        assert!(!root.0.join("app").exists());
    }

    #[test]
    fn local_sums_that_disagree_with_the_pin_are_rejected_before_extraction() {
        let root = TempDir::new("sums-pin");
        let (archive, _) = package_zip(&root.0);
        let sums = root.0.join("SHA256SUMS.txt");
        fs::write(
            &sums,
            format!("{}  {}\n", "0".repeat(64), BOOTSTRAP_PACKAGE_NAME),
        )
        .unwrap();
        let error = bootstrap_payload(
            &root.0,
            &BootstrapOptions {
                source: BootstrapSource::Archive {
                    path: archive,
                    sums: Some(sums),
                },
                expected_sha256: None,
                migrate: false,
            },
            &CancelToken::new(),
            None,
            None,
        )
        .unwrap_err();
        let text = error.to_string();
        assert!(matches!(error, BootstrapError::Verify(_)), "{text}");
        assert!(
            text.contains("refusing to install a different release"),
            "{text}"
        );
        assert!(!root.0.join("app").exists());
    }

    #[test]
    fn a_failed_migration_leaves_the_previous_payload_and_player_artifacts() {
        let root = TempDir::new("failed-migration");
        let app = root.0.join("app");
        fs::create_dir_all(app.join("engine")).unwrap();
        fs::copy(reference_engine(), app.join("engine/xc2_setup.py")).unwrap();
        fs::create_dir_all(app.join("runtime")).unwrap();
        fs::write(app.join("runtime/xc2_rt.lib"), b"old lib").unwrap();
        fs::create_dir_all(app.join("tools/python")).unwrap();
        fs::write(app.join("PAYLOAD-VERSION"), b"0.3.6\n").unwrap();
        fs::write(app.join("old-marker"), b"keep me").unwrap();
        fs::create_dir_all(root.0.join("build/lift")).unwrap();
        fs::write(root.0.join("build/lift/keep.cpp"), b"lift").unwrap();
        fs::create_dir_all(root.0.join("mods")).unwrap();
        fs::write(root.0.join("mods/keep.txt"), b"mod").unwrap();

        // An archive whose engine is not a supported release must not replace the active tree.
        let archive = root.0.join("unknown.zip");
        let file = File::create(&archive).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let zip_options = SimpleFileOptions::default();
        writer
            .start_file("engine/xc2_setup.py", zip_options)
            .unwrap();
        writer.write_all(b"unknown engine").unwrap();
        writer
            .start_file("runtime/xc2_rt.lib", zip_options)
            .unwrap();
        writer.write_all(b"lib").unwrap();
        writer
            .start_file("tools/python/.keep", zip_options)
            .unwrap();
        writer.write_all(b"x").unwrap();
        writer.finish().unwrap();
        let hash = sha256_hex(&fs::read(&archive).unwrap());
        let mut opts = options(&archive, &hash);
        opts.migrate = true;

        let error = bootstrap_payload(&root.0, &opts, &CancelToken::new(), None, None).unwrap_err();
        assert!(matches!(error, BootstrapError::Layout(_)), "{error}");
        assert_eq!(fs::read(app.join("old-marker")).unwrap(), b"keep me");
        assert!(app.join("engine/xc2_setup.py").is_file());
        assert_eq!(
            fs::read(root.0.join("build/lift/keep.cpp")).unwrap(),
            b"lift"
        );
        assert_eq!(fs::read(root.0.join("mods/keep.txt")).unwrap(), b"mod");
    }

    #[test]
    fn a_supported_migration_switches_the_staged_payload_and_records_component_identity() {
        let root = TempDir::new("migration");
        let app = root.0.join("app");
        fs::create_dir_all(app.join("engine")).unwrap();
        fs::copy(reference_engine(), app.join("engine/xc2_setup.py")).unwrap();
        fs::create_dir_all(app.join("runtime")).unwrap();
        fs::write(app.join("runtime/xc2_rt.lib"), b"old lib").unwrap();
        fs::create_dir_all(app.join("tools/python")).unwrap();
        fs::write(app.join("PAYLOAD-VERSION"), b"0.3.6\n").unwrap();
        fs::write(app.join("old-marker"), b"old").unwrap();
        fs::create_dir_all(root.0.join("build/lift")).unwrap();
        fs::write(root.0.join("build/lift/keep.cpp"), b"lift").unwrap();
        fs::create_dir_all(root.0.join("shader_cache/spirv")).unwrap();
        fs::write(root.0.join("shader_cache/spirv/prefill.spv"), b"spv").unwrap();
        fs::create_dir_all(root.0.join("save")).unwrap();
        fs::write(root.0.join("save/keep.sav"), b"save").unwrap();
        fs::create_dir_all(root.0.join("mods/keep")).unwrap();
        fs::write(root.0.join("mods/keep/mod.json"), b"{}").unwrap();
        fs::create_dir_all(root.0.join("voice_subtitles")).unwrap();
        fs::write(root.0.join("voice_subtitles/keep.json"), b"{}").unwrap();
        fs::write(root.0.join("nxrt.ini"), b"[fs]\nmods = true\n").unwrap();

        let archive = root.0.join("replacement.zip");
        let file = File::create(&archive).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let zip_options = SimpleFileOptions::default();
        writer
            .start_file("engine/xc2_setup.py", zip_options)
            .unwrap();
        writer
            .write_all(&fs::read(reference_engine()).unwrap())
            .unwrap();
        writer
            .start_file("runtime/xc2_rt.lib", zip_options)
            .unwrap();
        writer.write_all(b"new lib").unwrap();
        writer
            .start_file("tools/python/.keep", zip_options)
            .unwrap();
        writer.write_all(b"x").unwrap();
        writer.start_file("PAYLOAD-VERSION", zip_options).unwrap();
        writer.write_all(b"0.3.6\n").unwrap();
        writer
            .start_file("replacement-marker", zip_options)
            .unwrap();
        writer.write_all(b"new").unwrap();
        writer.finish().unwrap();
        let hash = sha256_hex(&fs::read(&archive).unwrap());
        let mut opts = options(&archive, &hash);
        opts.migrate = true;

        let layout = bootstrap_payload(&root.0, &opts, &CancelToken::new(), None, None).unwrap();
        assert!(layout.payload_present());
        assert!(layout.app_root.join("replacement-marker").is_file());
        assert!(!layout.app_root.join("old-marker").exists());
        assert_eq!(
            fs::read(root.0.join("build/lift/keep.cpp")).unwrap(),
            b"lift"
        );
        // Payload migration replaces only `app/`; shader translation, saves, mods, voice data and
        // configuration are outside it and must not be touched.
        assert_eq!(
            fs::read(root.0.join("shader_cache/spirv/prefill.spv")).unwrap(),
            b"spv"
        );
        assert_eq!(fs::read(root.0.join("save/keep.sav")).unwrap(), b"save");
        assert_eq!(fs::read(root.0.join("mods/keep/mod.json")).unwrap(), b"{}");
        assert_eq!(
            fs::read(root.0.join("voice_subtitles/keep.json")).unwrap(),
            b"{}"
        );
        assert_eq!(
            fs::read(root.0.join("nxrt.ini")).unwrap(),
            b"[fs]\nmods = true\n"
        );
        let marker: serde_json::Value =
            serde_json::from_slice(&fs::read(layout.app_root.join(".bootstrap.json")).unwrap())
                .unwrap();
        assert_eq!(marker.get("schema").and_then(|v| v.as_u64()), Some(2));
        assert_eq!(
            marker
                .get("package")
                .and_then(|v| v.get("sha256"))
                .and_then(|v| v.as_str()),
            Some(hash.as_str())
        );
        assert_eq!(
            marker.get("engine_sha256").and_then(|v| v.as_str()),
            Some("4996010a062395c9ec16a8b6e580d38ded086a45b36304fbcf58201411c9a9d1")
        );
    }

    #[test]
    fn flat_payloads_and_source_checkouts_are_recognised_separately() {
        let root = TempDir::new("flat");
        fs::create_dir_all(root.0.join("engine")).unwrap();
        fs::copy(reference_engine(), root.0.join("engine/xc2_setup.py")).unwrap();
        fs::create_dir_all(root.0.join("runtime")).unwrap();
        fs::write(root.0.join("runtime/xc2_rt.lib"), b"lib").unwrap();
        fs::create_dir_all(root.0.join("tools/python")).unwrap();
        fs::write(root.0.join("PAYLOAD-VERSION"), b"0.3.6\n").unwrap();
        assert!(!root.0.join("app").exists());
        assert_eq!(
            install_payload_identity(&root.0, SetupMode::Package),
            payload_identity(&root.0)
        );
        assert!(matches!(
            install_payload_identity(&root.0, SetupMode::Package),
            PayloadIdentity::SupportedOlder { version, .. } if version == "0.3.6"
        ));

        let checkout = TempDir::new("checkout");
        fs::create_dir_all(checkout.0.join("tools/setup")).unwrap();
        fs::write(
            checkout.0.join("tools/setup/xc2_setup.py"),
            b"print('checkout')\n",
        )
        .unwrap();
        assert_eq!(
            install_payload_identity(&checkout.0, SetupMode::Checkout),
            PayloadIdentity::DevelopmentCheckout
        );
        // The same tree is not a release payload, so a package run does not adopt it.
        assert_eq!(
            install_payload_identity(&checkout.0, SetupMode::Package),
            PayloadIdentity::Missing
        );
    }

    struct RejectingHttp;

    impl HttpTransport for RejectingHttp {
        fn get_text(&self, _url: &str) -> Result<String, String> {
            Ok(format!("{}  {}\n", "0".repeat(64), BOOTSTRAP_PACKAGE_NAME))
        }

        fn download(
            &self,
            _url: &str,
            _resume_from: u64,
            _destination: &Path,
            _progress: &mut dyn FnMut(DownloadProgress) -> DownloadControl,
        ) -> Result<crate::proton_manager::DownloadOutcome, String> {
            Err("the download must not start when the publisher digest disagrees".into())
        }
    }

    #[test]
    fn official_metadata_that_disagrees_with_the_pin_is_rejected_before_download() {
        let root = TempDir::new("official-mismatch");
        let error = bootstrap_payload(
            &root.0,
            &BootstrapOptions {
                source: BootstrapSource::Official,
                expected_sha256: None,
                migrate: true,
            },
            &CancelToken::new(),
            None,
            Some(&RejectingHttp),
        )
        .unwrap_err();
        let text = error.to_string();
        assert!(matches!(error, BootstrapError::Verify(_)), "{text}");
        assert!(
            text.contains("refusing to install a different release"),
            "{text}"
        );
        assert!(!root.0.join("app").exists());
    }

    #[test]
    fn bootstrap_handles_a_path_with_spaces() {
        let root = TempDir::new("spaces root");
        let install = root.0.join("install folder with spaces");
        fs::create_dir_all(&install).unwrap();
        let (archive, hash) = package_zip(&root.0);
        let layout = bootstrap_payload(
            &install,
            &options(&archive, &hash),
            &CancelToken::new(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(layout.payload_root, install.join("app"));
        assert!(install.join("app/engine/xc2_setup.py").is_file());
    }

    #[test]
    fn missing_payload_without_a_source_is_not_a_doctor_failure() {
        let root = TempDir::new("missing");
        let error = bootstrap_payload(
            &root.0,
            &BootstrapOptions::default(),
            &CancelToken::new(),
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(error.failure(), SetupFailure::MissingUpstreamPackage);
        assert!(error.to_string().contains("no upstream package source"));
    }

    #[test]
    fn cancel_is_reported_and_never_claims_success() {
        let root = TempDir::new("cancel");
        let (archive, hash) = package_zip(&root.0);
        let cancel = CancelToken::new();
        cancel.cancel();
        let error =
            bootstrap_payload(&root.0, &options(&archive, &hash), &cancel, None, None).unwrap_err();
        assert_eq!(error, BootstrapError::Cancelled);
        assert!(!root.0.join("app/engine/xc2_setup.py").exists());
    }

    #[test]
    fn existing_nup_dump_is_detected_read_only() {
        let root = TempDir::new("nup");
        fs::create_dir_all(root.0.join("nup_dump/base/exefs")).unwrap();
        fs::create_dir_all(root.0.join("nup_dump/base/romfs")).unwrap();
        fs::create_dir_all(root.0.join("nup_dump/dlc")).unwrap();
        fs::write(root.0.join("nup_dump/base/exefs/main"), b"NSO0").unwrap();
        fs::write(root.0.join("nup_dump/.nup_done"), b"dump").unwrap();
        assert_eq!(
            detect_existing_nup_dump(&root.0),
            Some(root.0.join("nup_dump"))
        );
        fs::remove_file(root.0.join("nup_dump/base/exefs/main")).unwrap();
        assert_eq!(detect_existing_nup_dump(&root.0), None);
    }
}
