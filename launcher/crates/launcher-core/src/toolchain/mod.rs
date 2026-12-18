// SPDX-License-Identifier: GPL-3.0-or-later
//! Managed host toolchain for the native Linux pipeline.
//!
//! Setup provisions the compiler, shader translator and Proton runner it needs instead of
//! assuming the player already has them. This module is the single read/provision status surface
//! for the tools this pipeline needs:
//!
//! | component | required by | default location |
//! |---|---|---|
//! | managed Python payload | every upstream Python step | launcher `share/.../python-payload` |
//! | native Python venv | fallback when no payload is usable | `<install>/work/python-venv` |
//! | pip dependencies | lift/ingest | inside the payload or venv |
//! | native Zig (ELF) | native link | configurable tools root, else PATH |
//! | shader harness (ELF) | shaders | configurable tools root, else `<install>/work/shader-harness` |
//! | spirv-val | optional validation | not required: the package runs `--no-val` |
//! | UMU | explicit Proton fallback / prefill | PATH |
//! | GE-Proton | Proton backend | `ProtonManager` |
//!
//! Native Windows Setup provisions its own packaged CPython, Zig and win-x64 shader harness in
//! `setup/native_windows.rs`; this module's status and provisioning plans cover the Linux
//! pipeline.
//!
//! Tools are **shared** and versioned under one configurable root, separated from game installs,
//! so several games and versions can share an identical tool. The default root is
//! `$XDG_DATA_HOME/xenoblade-launcher/tools` (or `~/.local/share/xenoblade-launcher/tools`); a
//! setting can point it somewhere else entirely.
//!
//! Operational behavior:
//!
//! * the module does not run `sudo` or install system packages, and writes only under the
//!   configurable tools root and its temporary extraction directories;
//! * executable checks require native Linux ELF files, so a Windows `.exe` is reported as blocked
//!   or missing instead of treated as an installed Linux component;
//! * download plans use pinned sources: the shader harness plan names the project release
//!   artifact built from the pinned Ryubing revision (see [`HARNESS_*`]) and requires its
//!   generated manifest, and the Zig plan carries the official upstream URL, SHA-256 and size.
//!   The module reports these plans and performs no network download.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::platform::process::quiet_command;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Version of the shader-harness artifact. The Ampere `SURED.D` decoder/emitter is compiled into
/// the managed assemblies.
pub const HARNESS_VERSION: &str = "0.3.6-p18";
/// Main executable inside the harness directory (the .NET apphost is an ELF on linux-x64).
pub const HARNESS_EXECUTABLE: &str = "spirv_harness";
/// Generated integrity and compatibility manifest inside the harness directory. The manifest is
/// produced by `shader-harness/build.sh`; it records the source identity and the SHA-256 of every
/// bundled file. The manifest, rather than a fixed archive or executable hash, is the production
/// identity.
pub const HARNESS_MANIFEST_FILE: &str = "manifest.json";
/// Launcher-owned record of which installed bundle is selected. The record names the directory
/// and repeats the manifest identity, so Setup and Play follow the same verified bundle instead of
/// relying on the version directory name.
pub const HARNESS_SELECTION_FILE: &str = ".selected.json";
/// File name of the release bundle (unpacked to the harness version directory). The archive
/// SHA-256 is read from the optional sibling `.sha256` file, and the manifest records each
/// bundled file's SHA-256.
pub const HARNESS_ARCHIVE_NAME: &str = "spirv-harness-linux-x64-0.3.6-p18.tar.xz";
/// Approximate unpacked size of the self-contained artifact, used only for a provisioning
/// estimate before a bundle has been inspected.
pub const HARNESS_UNPACKED_BYTES: u64 = 88_226_528;
/// Ryubing fork revision staged into `third_party/ryubing` by `setup_ryujinx.ps1`.
pub const HARNESS_RYUBING_COMMIT: &str = "a82350bb774f70fcbd41c9987bf67a3775409963";
/// Official archive used to stage the translator (MIT).
pub const HARNESS_RYUBING_URL: &str =
    "https://git.ryujinx.app/projects/Ryubing/archive/a82350bb774f70fcbd41c9987bf67a3775409963.tar.gz";
/// Rust-side version of the shader-harness contract. A manifest with another contract is not
/// installed or executed.
pub const HARNESS_CONTRACT_VERSION: u32 = 1;

/// One file recorded in a harness manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

/// The generated harness manifest. It is the integrity contract between the build, the package
/// and the launcher. `source_digest` covers the translator sources, patches and dependency pins
/// only: two compatible SDK rebuilds therefore share it, while changing a patch or a pinned
/// dependency changes it and invalidates the translated-shader cache.
///
/// File hashes, archive compression and PDB contents are deliberately separate from
/// `source_digest`. They prove bundle integrity; they do not decide cache compatibility.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessManifest {
    pub schema: u32,
    pub contract: u32,
    pub version: String,
    pub source_digest: String,
    #[serde(default)]
    pub sdk: Option<String>,
    #[serde(default)]
    pub framework: Option<String>,
    #[serde(default)]
    pub runtime_identifier: Option<String>,
    #[serde(default)]
    pub ryubing_commit: Option<String>,
    pub executable: String,
    pub executable_sha256: String,
    #[serde(default)]
    pub files: Vec<HarnessFile>,
}

impl HarnessManifest {
    pub fn parse(bytes: &[u8]) -> Result<Self, ToolchainError> {
        let manifest: Self = serde_json::from_slice(bytes).map_err(|error| {
            ToolchainError::Artifact(format!("manifest.json is invalid: {error}"))
        })?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn from_path(path: &Path) -> Result<Self, ToolchainError> {
        let bytes = fs::read(path).map_err(|error| {
            ToolchainError::Io(format!("could not read {}: {error}", path.display()))
        })?;
        Self::parse(&bytes)
    }

    /// Structural checks that do not read the payload. Path safety matters because the manifest
    /// drives a copy/extract operation.
    pub fn validate(&self) -> Result<(), ToolchainError> {
        if self.schema != 1 {
            return Err(ToolchainError::Artifact(format!(
                "unsupported harness manifest schema {}",
                self.schema
            )));
        }
        if self.contract != HARNESS_CONTRACT_VERSION {
            return Err(ToolchainError::Artifact(format!(
                "harness contract {} is not supported (expected {HARNESS_CONTRACT_VERSION})",
                self.contract
            )));
        }
        if self.version != HARNESS_VERSION {
            return Err(ToolchainError::Artifact(format!(
                "harness version {} is not the installed launcher's {HARNESS_VERSION}",
                self.version
            )));
        }
        if self.executable != HARNESS_EXECUTABLE {
            return Err(ToolchainError::Artifact(format!(
                "harness executable {:?} is not {HARNESS_EXECUTABLE}",
                self.executable
            )));
        }
        if self.source_digest.trim().is_empty() || self.executable_sha256.trim().is_empty() {
            return Err(ToolchainError::Artifact(
                "harness manifest has an empty source or executable identity".into(),
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        for file in &self.files {
            if !is_safe_manifest_path(&file.path) {
                return Err(ToolchainError::Artifact(format!(
                    "harness manifest path {:?} is not a safe relative path",
                    file.path
                )));
            }
            if !seen.insert(file.path.as_str()) {
                return Err(ToolchainError::Artifact(format!(
                    "harness manifest lists {:?} twice",
                    file.path
                )));
            }
        }
        let executable = self
            .files
            .iter()
            .find(|file| file.path == self.executable)
            .ok_or_else(|| {
                ToolchainError::Artifact("harness manifest does not list its own executable".into())
            })?;
        if executable.sha256 != self.executable_sha256 {
            return Err(ToolchainError::Artifact(
                "harness manifest executable hash disagrees with its file entry".into(),
            ));
        }
        Ok(())
    }

    /// Cache compatibility key. Metadata, compression, the SDK patch level and debug symbols are
    /// not part of it.
    pub fn source_identity(&self) -> String {
        format!("{}-{}", self.contract, self.source_digest)
    }

    pub fn file(&self, path: &str) -> Option<&HarnessFile> {
        self.files.iter().find(|file| file.path == path)
    }
}

/// The persisted selection under the shared harness root. It is a hint, not an authority: the
/// directory it names is used only while its manifest still reports the recorded source identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct HarnessSelection {
    schema: u32,
    directory: String,
    source_identity: String,
}

fn is_safe_manifest_path(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') {
        return false;
    }
    path.split('/')
        .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// Zig release version used by the official linux-x64 download and matching the Windows
/// package's bundled `zig.exe`. The linux-x64 archive includes `doc/langref.html`; the
/// Windows package uses a privacy-repacked archive with documentation removed and source
/// normalizations applied.
pub const ZIG_VERSION: &str = "0.17.0";
/// Official stable download for linux-x64. `index.json` is the source of both values.
pub const ZIG_URL: &str = "https://ziglang.org/download/0.17.0/zig-x86_64-linux-0.17.0.tar.xz";
pub const ZIG_SHA256: &str = "1cbe9df9f27e6b78d14ccbca43b6703a404ef79ef1c463de901d7f088d4e2026";
pub const ZIG_BYTES: u64 = 57_332_648;

/// Package mode passes `--no-val` to `build_cache.py`, so spirv-val is never spawned.
pub const SPIRV_VAL_REQUIRED: bool = false;

/// A tool the native pipeline can detect, report and (where possible) provision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolId {
    PythonVenv,
    PipDeps,
    Zig,
    ShaderHarness,
    SpirvVal,
    Umu,
    GeProton,
}

impl ToolId {
    pub const fn as_str(self) -> &'static str {
        match self {
            ToolId::PythonVenv => "python-venv",
            ToolId::PipDeps => "pip-deps",
            ToolId::Zig => "zig",
            ToolId::ShaderHarness => "shader-harness",
            ToolId::SpirvVal => "spirv-val",
            ToolId::Umu => "umu",
            ToolId::GeProton => "ge-proton",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            ToolId::PythonVenv => "Managed Python venv",
            ToolId::PipDeps => "Python dependencies",
            ToolId::Zig => "Native Zig compiler",
            ToolId::ShaderHarness => "Shader harness",
            ToolId::SpirvVal => "spirv-val (optional)",
            ToolId::Umu => "UMU runner",
            ToolId::GeProton => "GE-Proton",
        }
    }

    pub const fn required_for_setup(self) -> bool {
        matches!(
            self,
            ToolId::PythonVenv | ToolId::Zig | ToolId::ShaderHarness
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolState {
    /// Present and usable for the native pipeline.
    Ready,
    /// Required but absent.
    Missing,
    /// Optional and absent (the pipeline has an explicit non-Proton path).
    Optional,
    /// Deliberately not required for this mode.
    NotRequired,
    /// Present but unusable (wrong format, wrong checksum, wrong version).
    Blocked,
}

impl ToolState {
    pub const fn as_str(self) -> &'static str {
        match self {
            ToolState::Ready => "ready",
            ToolState::Missing => "missing",
            ToolState::Optional => "optional",
            ToolState::NotRequired => "not-required",
            ToolState::Blocked => "blocked",
        }
    }

    pub const fn is_usable(self) -> bool {
        matches!(
            self,
            ToolState::Ready | ToolState::NotRequired | ToolState::Optional
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProvisionSource {
    /// Existing managed Python environment from `setup::venv` (payload interpreter or venv).
    ManagedVenv,
    /// A native tool already on the host (`zig`, `umu-run`, `spirv-val`).
    System,
    /// Official upstream release archive with a published checksum (Zig).
    OfficialDownload,
    /// A pinned artifact produced by this project's CI (shader harness).
    ProjectReleaseArtifact,
    /// `ProtonManager` / compatibilitytools.d (GE-Proton).
    ProtonManager,
    /// The player must point at an existing installation.
    UserChoice,
}

impl ProvisionSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            ProvisionSource::ManagedVenv => "managed-venv",
            ProvisionSource::System => "system",
            ProvisionSource::OfficialDownload => "official-download",
            ProvisionSource::ProjectReleaseArtifact => "project-release-artifact",
            ProvisionSource::ProtonManager => "proton-manager",
            ProvisionSource::UserChoice => "user-choice",
        }
    }
}

/// A concrete provisioning plan. `automatic` is false whenever this build cannot complete the
/// step without a release download or a player decision; the GUI shows the plan instead of
/// silently failing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProvisionPlan {
    pub source: ProvisionSource,
    /// Official URL, when one exists. Never fabricated.
    pub url: Option<String>,
    /// Expected SHA-256 of the downloaded artifact or executable.
    pub sha256: Option<String>,
    pub bytes: Option<u64>,
    pub target: PathBuf,
    pub automatic: bool,
    pub steps: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolStatus {
    pub id: ToolId,
    pub state: ToolState,
    pub version: Option<String>,
    pub path: Option<PathBuf>,
    pub sha256: Option<String>,
    pub detail: String,
    pub provision: Option<ProvisionPlan>,
}

impl ToolStatus {
    pub fn usable(&self) -> bool {
        self.state.is_usable()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolchainReport {
    pub root: PathBuf,
    pub host_is_linux: bool,
    pub tools: Vec<ToolStatus>,
}

impl ToolchainReport {
    pub fn tool(&self, id: ToolId) -> Option<&ToolStatus> {
        self.tools.iter().find(|tool| tool.id == id)
    }

    /// True when every required component is usable. Optional components may be absent.
    pub fn ready(&self) -> bool {
        self.tools
            .iter()
            .filter(|tool| tool.id.required_for_setup())
            .all(ToolStatus::usable)
    }

    /// Required components that are missing or unusable, in report order.
    pub fn blocking(&self) -> Vec<&ToolStatus> {
        self.tools
            .iter()
            .filter(|tool| tool.id.required_for_setup() && !tool.usable())
            .collect()
    }

    pub fn summary(&self) -> String {
        self.tools
            .iter()
            .map(|tool| format!("{}={}", tool.id.as_str(), tool.state.as_str()))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Shared, versioned tools root, separate from every game install.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolchainLayout {
    pub root: PathBuf,
}

impl ToolchainLayout {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Priority: an explicit setting, then `$XDG_DATA_HOME/xenoblade-launcher/tools`, then
    /// `$HOME/.local/share/xenoblade-launcher/tools`. An explicit path is used verbatim so a
    /// player can put tools on a different disk than the home directory.
    pub fn resolve(
        configured: Option<PathBuf>,
        xdg_data_home: Option<PathBuf>,
        home: Option<PathBuf>,
    ) -> Self {
        if let Some(root) = configured.filter(|path| !path.as_os_str().is_empty()) {
            return Self::new(root);
        }
        if let Some(data) = xdg_data_home.filter(|path| path.is_absolute()) {
            return Self::new(data.join(crate::proton_manager::LAUNCHER_DIR).join("tools"));
        }
        let home = home.unwrap_or_else(|| PathBuf::from("."));
        Self::new(
            home.join(".local/share")
                .join(crate::proton_manager::LAUNCHER_DIR)
                .join("tools"),
        )
    }

    pub fn downloads(&self) -> PathBuf {
        self.root.join("downloads")
    }

    pub fn python_venvs(&self) -> PathBuf {
        self.root.join("python-venvs")
    }

    pub fn zig_dir(&self, version: &str) -> PathBuf {
        self.root.join("zig").join(version)
    }

    pub fn zig(&self, version: &str) -> PathBuf {
        self.zig_dir(version).join("zig")
    }

    pub fn harness_dir(&self, version: &str) -> PathBuf {
        self.root.join("harness").join(version)
    }

    pub fn harness(&self, version: &str) -> PathBuf {
        self.harness_dir(version).join(HARNESS_EXECUTABLE)
    }

    /// Installed harness executables in selection order. The recorded selection comes first, then
    /// manifest-bearing bundles (newest first), then directory bundles without a usable manifest.
    /// Only existing files are returned; integrity is verified by [`Self::find_installed_harness`]
    /// or [`verify_harness_directory`].
    pub fn installed_harness_candidates(&self) -> Vec<PathBuf> {
        self.harness_directories()
            .into_iter()
            .map(|dir| dir.join(HARNESS_EXECUTABLE))
            .filter(|path| path.is_file())
            .collect()
    }

    /// Harness directories in selection order. A recorded verified selection is first. Other
    /// directories that carry a usable manifest follow, newest install first, so a version string
    /// on the directory name never decides the bundle. Directories without a usable manifest come
    /// last and are only a legacy fallback.
    fn harness_directories(&self) -> Vec<PathBuf> {
        let harness_root = self.root.join("harness");
        let mut dirs = Vec::new();
        if let Ok(entries) = fs::read_dir(&harness_root) {
            for entry in entries.filter_map(Result::ok) {
                if entry.file_type().ok().is_some_and(|kind| kind.is_dir()) {
                    dirs.push(entry.path());
                }
            }
        }
        dirs.sort();
        let (mut verified, mut other): (Vec<PathBuf>, Vec<PathBuf>) = dirs
            .into_iter()
            .partition(|dir| HarnessManifest::from_path(&dir.join(HARNESS_MANIFEST_FILE)).is_ok());
        let newest_first = |a: &PathBuf, b: &PathBuf| {
            directory_freshness(b)
                .cmp(&directory_freshness(a))
                // Descending names break a tie in favour of a digest-qualified install over the
                // bare version directory, which keeps the choice deterministic without a marker.
                .then_with(|| b.cmp(a))
        };
        verified.sort_by(newest_first);
        other.sort_by(newest_first);
        let mut ordered = verified;
        ordered.extend(other);
        if let Some(selected) = self.selected_directory() {
            if let Some(index) = ordered.iter().position(|dir| dir == &selected) {
                let selected = ordered.remove(index);
                ordered.insert(0, selected);
            }
        }
        ordered
    }

    fn selection_path(&self) -> PathBuf {
        self.root.join("harness").join(HARNESS_SELECTION_FILE)
    }

    /// The recorded selection, when its directory still carries the same manifest identity and
    /// executable. A stale or incomplete record is ignored, never used to force a bundle.
    fn selected_directory(&self) -> Option<PathBuf> {
        let bytes = fs::read(self.selection_path()).ok()?;
        let selection: HarnessSelection = serde_json::from_slice(&bytes).ok()?;
        if selection.schema != 1
            || selection.directory.is_empty()
            || selection.directory.contains(['/', '\\'])
            || matches!(selection.directory.as_str(), "." | "..")
        {
            return None;
        }
        let dir = self.root.join("harness").join(&selection.directory);
        if !dir.is_dir() {
            return None;
        }
        let manifest = HarnessManifest::from_path(&dir.join(HARNESS_MANIFEST_FILE)).ok()?;
        if manifest.source_identity() != selection.source_identity
            || !dir.join(HARNESS_EXECUTABLE).is_file()
        {
            return None;
        }
        Some(dir)
    }

    /// Record the selected bundle for later Setup and Play calls. A write failure leaves the
    /// existing selection in place; it never changes which verified bundle is usable.
    fn record_selection(&self, dir: &Path, manifest: &HarnessManifest) {
        let Some(directory) = dir.file_name().and_then(|name| name.to_str()) else {
            return;
        };
        let selection = HarnessSelection {
            schema: 1,
            directory: directory.to_string(),
            source_identity: manifest.source_identity(),
        };
        let selection_path = self.selection_path();
        let Some(parent) = selection_path.parent() else {
            return;
        };
        if fs::create_dir_all(parent).is_err() {
            return;
        }
        let Ok(bytes) = serde_json::to_vec_pretty(&selection) else {
            return;
        };
        let temporary = parent.join(format!(".selected-{}.json.tmp", std::process::id()));
        if fs::write(&temporary, bytes).is_err() {
            return;
        }
        let _ = fs::rename(&temporary, selection_path);
    }

    pub fn umu(&self) -> PathBuf {
        self.root.join("umu").join("umu-run")
    }

    pub fn proton(&self) -> PathBuf {
        self.root.join("proton")
    }

    /// Copy a self-contained harness directory into the shared tools root using its generated
    /// manifest as the integrity contract.
    ///
    /// The copy is transactional: it is written to a sibling temp directory, every manifest entry
    /// is verified, and only then renamed into place. A previously installed bundle with the same
    /// source identity is reused. A different source identity is installed under a
    /// digest-qualified directory instead of overwriting the old one, so an interrupted or
    /// equivalent rebuild never destroys a working translator.
    pub fn install_harness_from_dir(&self, source: &Path) -> Result<PathBuf, ToolchainError> {
        let manifest = HarnessManifest::from_path(&source.join(HARNESS_MANIFEST_FILE))?;
        verify_harness_directory(source, &manifest, true)?;
        if let Some(existing) = self.matching_install(&manifest) {
            self.record_selection(&existing, &manifest);
            return Ok(existing.join(HARNESS_EXECUTABLE));
        }
        let dest = self.destination_for(&manifest);
        if dest.exists() {
            // A concurrent install by the same identity won the rename; reuse it when its payload
            // still verifies. An incomplete copy is never treated as installed.
            if let Ok(existing_manifest) =
                HarnessManifest::from_path(&dest.join(HARNESS_MANIFEST_FILE))
            {
                if existing_manifest.source_identity() == manifest.source_identity()
                    && verify_harness_directory(&dest, &existing_manifest, true).is_ok()
                {
                    self.record_selection(&dest, &existing_manifest);
                    return Ok(dest.join(HARNESS_EXECUTABLE));
                }
            }
            return Err(ToolchainError::Conflict(format!(
                "{} already exists with a different or incomplete harness identity",
                dest.display()
            )));
        }
        let installed = self.copy_installed_tree(source, &dest, &manifest)?;
        self.record_selection(&dest, &manifest);
        Ok(installed)
    }

    /// Install a harness from a `.tar.xz` release bundle.
    ///
    /// The bundle's own `manifest.json` is the integrity source. When a sibling `.sha256` file or
    /// an explicit value is present, the archive bytes are checked first as defence in depth.
    /// Extraction goes to a fresh temporary directory under the tools root (so a partial
    /// extraction can never look installed) and every manifest entry is verified before the
    /// directory is renamed into place. `tar` is used read-only with `--no-same-owner`; nothing is
    /// installed system-wide.
    pub fn install_harness_from_archive(
        &self,
        archive: &Path,
        expected_archive_sha256: Option<&str>,
    ) -> Result<PathBuf, ToolchainError> {
        if !archive.is_file() {
            return Err(ToolchainError::Artifact(format!(
                "{} is not a file",
                archive.display()
            )));
        }
        if let Some(expected) = expected_archive_sha256 {
            let actual = sha256_file(archive)?;
            if actual != expected {
                return Err(ToolchainError::Checksum {
                    what: archive.display().to_string(),
                    expected: expected.to_string(),
                    actual,
                });
            }
        }
        fs::create_dir_all(&self.root).map_err(|error| {
            ToolchainError::Io(format!("could not create {}: {error}", self.root.display()))
        })?;
        let tmp = self
            .root
            .join(format!(".harness-extract-{}", std::process::id()));
        if tmp.exists() {
            fs::remove_dir_all(&tmp).map_err(|error| {
                ToolchainError::Io(format!("could not clear {}: {error}", tmp.display()))
            })?;
        }
        fs::create_dir_all(&tmp).map_err(|error| {
            ToolchainError::Io(format!("could not create {}: {error}", tmp.display()))
        })?;
        let mut command = Command::new("tar");
        command
            .arg("-xJf")
            .arg(archive)
            .arg("-C")
            .arg(&tmp)
            .arg("--strip-components=1")
            .arg("--no-same-owner")
            .arg("--no-same-permissions");
        let status = quiet_command(&mut command).status().map_err(|error| {
            let _ = fs::remove_dir_all(&tmp);
            ToolchainError::Io(format!("could not run tar: {error}"))
        })?;
        if !status.success() {
            let _ = fs::remove_dir_all(&tmp);
            return Err(ToolchainError::Artifact(format!(
                "tar failed to extract {} (status {status})",
                archive.display()
            )));
        }
        let manifest = match HarnessManifest::from_path(&tmp.join(HARNESS_MANIFEST_FILE)) {
            Ok(manifest) => manifest,
            Err(error) => {
                let _ = fs::remove_dir_all(&tmp);
                return Err(error);
            }
        };
        if let Err(error) = verify_harness_directory(&tmp, &manifest, true) {
            let _ = fs::remove_dir_all(&tmp);
            return Err(error);
        }
        if let Some(existing) = self.matching_install(&manifest) {
            let _ = fs::remove_dir_all(&tmp);
            self.record_selection(&existing, &manifest);
            return Ok(existing.join(HARNESS_EXECUTABLE));
        }
        let dest = self.destination_for(&manifest);
        if dest.exists() {
            // A concurrent install by the same identity won the rename; reuse it when its payload
            // still verifies. An incomplete copy is never treated as installed.
            if let Ok(existing_manifest) =
                HarnessManifest::from_path(&dest.join(HARNESS_MANIFEST_FILE))
            {
                if existing_manifest.source_identity() == manifest.source_identity()
                    && verify_harness_directory(&dest, &existing_manifest, true).is_ok()
                {
                    let _ = fs::remove_dir_all(&tmp);
                    self.record_selection(&dest, &existing_manifest);
                    return Ok(dest.join(HARNESS_EXECUTABLE));
                }
            }
            let _ = fs::remove_dir_all(&tmp);
            return Err(ToolchainError::Conflict(format!(
                "{} already exists with a different or incomplete harness identity",
                dest.display()
            )));
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                let _ = fs::remove_dir_all(&tmp);
                ToolchainError::Io(format!("could not create {}: {error}", parent.display()))
            })?;
        }
        fs::rename(&tmp, &dest).map_err(|error| {
            let _ = fs::remove_dir_all(&tmp);
            ToolchainError::Io(format!(
                "could not move {} into {}: {error}",
                tmp.display(),
                dest.display()
            ))
        })?;
        self.record_selection(&dest, &manifest);
        Ok(dest.join(HARNESS_EXECUTABLE))
    }

    fn copy_installed_tree(
        &self,
        source: &Path,
        dest: &Path,
        manifest: &HarnessManifest,
    ) -> Result<PathBuf, ToolchainError> {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                ToolchainError::Io(format!("could not create {}: {error}", parent.display()))
            })?;
        }
        let tmp = dest.with_extension(format!("tmp-{}", std::process::id()));
        if tmp.exists() {
            fs::remove_dir_all(&tmp).map_err(|error| {
                ToolchainError::Io(format!("could not clear {}: {error}", tmp.display()))
            })?;
        }
        copy_tree(source, &tmp)?;
        if let Err(error) = verify_harness_directory(&tmp, manifest, true) {
            let _ = fs::remove_dir_all(&tmp);
            return Err(error);
        }
        fs::rename(&tmp, dest).map_err(|error| {
            let _ = fs::remove_dir_all(&tmp);
            ToolchainError::Io(format!(
                "could not move {} into {}: {error}",
                tmp.display(),
                dest.display()
            ))
        })?;
        Ok(dest.join(HARNESS_EXECUTABLE))
    }

    /// An installed bundle with the same verified content identity (contract and source digest)
    /// whose payload still verifies. An equivalent rebuild on another compatible SDK is reused;
    /// an incomplete or altered copy is never selected.
    pub fn matching_install(&self, manifest: &HarnessManifest) -> Option<PathBuf> {
        let harness_root = self.root.join("harness");
        let mut candidates = Vec::new();
        if let Ok(entries) = fs::read_dir(&harness_root) {
            for entry in entries.filter_map(Result::ok) {
                if entry.file_type().ok().is_some_and(|kind| kind.is_dir()) {
                    candidates.push(entry.path());
                }
            }
        }
        candidates.sort();
        candidates.into_iter().find(|dir| {
            HarnessManifest::from_path(&dir.join(HARNESS_MANIFEST_FILE))
                .map(|installed| {
                    installed.source_identity() == manifest.source_identity()
                        && verify_harness_directory(dir, &installed, true).is_ok()
                })
                .unwrap_or(false)
        })
    }

    /// Choose a directory for a bundle that has no verified matching install. The exact version
    /// directory is used when it is free; otherwise a digest-qualified sibling is used. If that
    /// sibling already exists without being a verified match (an incomplete or different install),
    /// a numbered sibling is chosen so provisioning never overwrites or deletes it.
    fn destination_for(&self, manifest: &HarnessManifest) -> PathBuf {
        let primary = self.harness_dir(HARNESS_VERSION);
        if !primary.exists() {
            return primary;
        }
        let short = &manifest.source_digest[..manifest.source_digest.len().min(12)];
        let digest_dir = self.harness_dir(&format!("{HARNESS_VERSION}-{short}"));
        if !digest_dir.exists() {
            return digest_dir;
        }
        for suffix in 2..=99 {
            let candidate = self.harness_dir(&format!("{HARNESS_VERSION}-{short}-{suffix}"));
            if !candidate.exists() {
                return candidate;
            }
        }
        digest_dir
    }

    /// The installed harness to use. The recorded selection wins, then a manifest-bearing bundle
    /// whose payload still verifies, newest install first. A version directory name alone never
    /// selects a bundle, so an older same-version directory cannot override a newer verified one.
    /// A manifest-less ELF in the exact version directory is accepted only when no verified bundle
    /// exists. The returned manifest lets callers derive the cache compatibility identity without
    /// hashing the executable again.
    pub fn find_installed_harness(&self) -> Option<(PathBuf, Option<HarnessManifest>)> {
        for dir in self.harness_directories() {
            if let Ok(manifest) = HarnessManifest::from_path(&dir.join(HARNESS_MANIFEST_FILE)) {
                let exe = dir.join(HARNESS_EXECUTABLE);
                if exe.is_file() && verify_harness_directory(&dir, &manifest, false).is_ok() {
                    return Some((exe, Some(manifest)));
                }
            }
        }
        // A manifest-less ELF is the older install format. A directory that carries a manifest is
        // never treated as manifest-less: a tampered bundle must be reported, not skipped.
        let exact_dir = self.harness_dir(HARNESS_VERSION);
        let exact = exact_dir.join(HARNESS_EXECUTABLE);
        if !exact_dir.join(HARNESS_MANIFEST_FILE).is_file() && exact.is_file() && is_elf(&exact) {
            return Some((exact, None));
        }
        None
    }

    /// The first installed harness whose manifest exists but whose payload no longer verifies.
    /// Detection reports it as blocked instead of quietly falling back to another translator.
    pub fn broken_installed_harness(&self) -> Option<(PathBuf, String)> {
        for dir in self.harness_directories() {
            let manifest_path = dir.join(HARNESS_MANIFEST_FILE);
            if !manifest_path.is_file() {
                continue;
            }
            let manifest = match HarnessManifest::from_path(&manifest_path) {
                Ok(manifest) => manifest,
                Err(error) => return Some((dir.join(HARNESS_EXECUTABLE), error.to_string())),
            };
            if let Err(error) = verify_harness_directory(&dir, &manifest, false) {
                return Some((dir.join(HARNESS_EXECUTABLE), error.to_string()));
            }
        }
        None
    }
}

/// Verify a directory against a harness manifest. `full` hashes every listed file; a quick
/// check hashes only the executable and compares the recorded sizes. Both paths reject missing,
/// oversized or path-escaping entries.
pub fn verify_harness_directory(
    dir: &Path,
    manifest: &HarnessManifest,
    full: bool,
) -> Result<(), ToolchainError> {
    manifest.validate()?;
    let exe = dir.join(&manifest.executable);
    if !exe.is_file() {
        return Err(ToolchainError::Artifact(format!(
            "{} has no {}",
            dir.display(),
            manifest.executable
        )));
    }
    let actual = sha256_file(&exe)?;
    if actual != manifest.executable_sha256 {
        return Err(ToolchainError::Checksum {
            what: exe.display().to_string(),
            expected: manifest.executable_sha256.clone(),
            actual,
        });
    }
    for file in &manifest.files {
        let path = dir.join(&file.path);
        let metadata = fs::metadata(&path).map_err(|error| {
            ToolchainError::Artifact(format!(
                "{} is missing from the harness bundle: {error}",
                path.display()
            ))
        })?;
        if metadata.len() != file.size {
            return Err(ToolchainError::Checksum {
                what: path.display().to_string(),
                expected: format!("size {}", file.size),
                actual: format!("size {}", metadata.len()),
            });
        }
        if full && file.path != manifest.executable {
            let digest = sha256_file(&path)?;
            if digest != file.sha256 {
                return Err(ToolchainError::Checksum {
                    what: path.display().to_string(),
                    expected: file.sha256.clone(),
                    actual: digest,
                });
            }
        }
    }
    Ok(())
}

/// Read the harness manifest that a release bundle will install.
///
/// The package ships `manifest.json` beside the archive, so that copy is used when it parses. An
/// explicit developer bundle that has no sibling manifest is inspected with `tar -O`, which reads
/// the same generated manifest without extracting the payload. Installation still verifies the
/// extracted payload against that manifest; this function only identifies what the bundle contains.
pub fn harness_manifest_from_archive(archive: &Path) -> Result<HarnessManifest, ToolchainError> {
    let dir = archive.parent().unwrap_or(Path::new("."));
    for candidate in [
        dir.join(HARNESS_MANIFEST_FILE),
        PathBuf::from(format!("{}.manifest.json", archive.display())),
    ] {
        if candidate.is_file() {
            if let Ok(manifest) = HarnessManifest::from_path(&candidate) {
                return Ok(manifest);
            }
        }
    }
    let mut command = Command::new("tar");
    command
        .arg("-xJf")
        .arg(archive)
        .arg("-O")
        .arg("--wildcards")
        .arg("*/manifest.json");
    let output = quiet_command(&mut command).output().map_err(|error| {
        ToolchainError::Io(format!("could not inspect {}: {error}", archive.display()))
    })?;
    if !output.status.success() || output.stdout.is_empty() {
        return Err(ToolchainError::Artifact(format!(
            "{} does not contain a readable harness manifest",
            archive.display()
        )));
    }
    HarnessManifest::parse(&output.stdout)
}

/// Where the release bundle is looked for, in priority order. This is how a packaged launcher
/// finds its own artifact without a network download and without inventing a URL.
///
/// * `$XC2_SHADER_HARNESS_ARTIFACT`: explicit override (CI, developer, player mirror);
/// * `<tools>/shader-harness/<archive>`: a previously downloaded bundle;
/// * `<tools>/downloads/<archive>`: the shared download cache;
/// * `<exe_dir>/../share/xenoblade-launcher/shader-harness/<archive>`: a system/portable install,
///   also under a `dist/` child for a source publish.
pub fn find_harness_archive(layout: &ToolchainLayout) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("XC2_SHADER_HARNESS_ARTIFACT") {
        candidates.push(PathBuf::from(path));
    }
    candidates.push(
        layout
            .root
            .join("shader-harness")
            .join(HARNESS_ARCHIVE_NAME),
    );
    candidates.push(layout.downloads().join(HARNESS_ARCHIVE_NAME));
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for share in ["xenoblade-launcher", "xc2-launcher"] {
                candidates.push(
                    dir.join("../share")
                        .join(share)
                        .join("shader-harness")
                        .join(HARNESS_ARCHIVE_NAME),
                );
                candidates.push(
                    dir.join("../share")
                        .join(share)
                        .join("shader-harness")
                        .join("dist")
                        .join(HARNESS_ARCHIVE_NAME),
                );
            }
        }
    }
    candidates.into_iter().find(|path| path.is_file())
}

/// Read `SHA256` from the conventional `<archive>.sha256` sibling (`<hash>  <name>`). The value
/// is optional: the manifest alone is sufficient integrity evidence, but checking the archive
/// bytes catches a truncated transfer before extraction begins.
pub fn sibling_archive_sha256(archive: &Path) -> Option<String> {
    let path = PathBuf::from(format!("{}.sha256", archive.display()));
    let text = fs::read_to_string(path).ok()?;
    text.split_whitespace().next().map(str::to_string)
}

/// Installed harnesses left under an earlier launcher directory name (`xc2-launcher`,
/// `fefw-recomp`). The shared tools root is `<data>/<launcher>/tools`, so the sibling data
/// directories are derived from it; nothing is read from `$HOME` here, which keeps hermetic
/// callers independent of the host's real tree.
pub fn legacy_harness_dirs(layout: &ToolchainLayout) -> Vec<PathBuf> {
    let Some(launcher_dir) = layout.root.parent() else {
        return Vec::new();
    };
    let Some(data_dir) = launcher_dir.parent() else {
        return Vec::new();
    };
    crate::proton_manager::LEGACY_LAUNCHER_DIRS
        .iter()
        .map(|legacy| {
            data_dir
                .join(legacy)
                .join("tools")
                .join("harness")
                .join(HARNESS_VERSION)
        })
        .collect()
}

/// Ensure a compatible harness is installed.
///
/// When a release bundle is present, its manifest is the authority. An installed bundle with the
/// same verified source identity is reused, even when its directory name differs;
/// otherwise the bundle is installed beside the existing directories. A same-version directory
/// with different contents therefore cannot override the packaged translator, and an incomplete
/// install is not selected. When no bundle is present, the recorded selection or newest verified
/// install is reused, with the manifest-less exact-version directory as the legacy fallback. Never
/// downloads over the network and never deletes an installed bundle.
pub fn ensure_harness(layout: &ToolchainLayout) -> Result<PathBuf, ToolchainError> {
    if let Some(archive) = find_harness_archive(layout) {
        let manifest = harness_manifest_from_archive(&archive)?;
        if let Some(existing) = layout.matching_install(&manifest) {
            let path = existing.join(HARNESS_EXECUTABLE);
            layout.record_selection(&existing, &manifest);
            return Ok(path);
        }
        let expected = sibling_archive_sha256(&archive);
        return layout.install_harness_from_archive(&archive, expected.as_deref());
    }
    if let Some((path, Some(manifest))) = layout.find_installed_harness() {
        let dir = path.parent().unwrap_or(Path::new("."));
        // The install is reused only when every manifest file is present and intact. A partial
        // extraction or a deleted runtime file falls through instead of failing later in the
        // translator spawn.
        if verify_harness_directory(dir, &manifest, true).is_ok() {
            layout.record_selection(dir, &manifest);
            return Ok(path);
        }
    }
    if let Some((path, None)) = layout.find_installed_harness() {
        // A manifest-less ELF under the exact version directory is an older install. It remains
        // usable when no current bundle is present; its cache identity is derived from the
        // executable bytes instead of a source manifest.
        return Ok(path);
    }
    for legacy in legacy_harness_dirs(layout) {
        if !legacy.join(HARNESS_MANIFEST_FILE).is_file() {
            continue;
        }
        if let Ok(path) = layout.install_harness_from_dir(&legacy) {
            return Ok(path);
        }
    }
    Err(ToolchainError::Artifact(format!(
        "no compatible shader harness is installed and the release bundle {HARNESS_ARCHIVE_NAME} was not found; run Setup from the packaged launcher or provide XC2_SHADER_HARNESS_ARTIFACT"
    )))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolchainError {
    Io(String),
    Artifact(String),
    Checksum {
        what: String,
        expected: String,
        actual: String,
    },
    Conflict(String),
}

impl std::fmt::Display for ToolchainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ToolchainError::Io(message) => write!(f, "toolchain I/O: {message}"),
            ToolchainError::Artifact(message) => write!(f, "toolchain artifact: {message}"),
            ToolchainError::Checksum {
                what,
                expected,
                actual,
            } => write!(
                f,
                "toolchain checksum mismatch for {what}: expected {expected}, found {actual}"
            ),
            ToolchainError::Conflict(message) => write!(f, "toolchain conflict: {message}"),
        }
    }
}

impl std::error::Error for ToolchainError {}

/// Every path the detector may read. All of them are explicit so tests use `/tmp` fixtures and
/// never inspect the host's real tool installation by accident.
#[derive(Clone, Debug)]
pub struct ToolchainInputs<'a> {
    pub layout: &'a ToolchainLayout,
    pub host_is_linux: bool,
    /// Managed venv interpreter (`<install>/work/python-venv/bin/python`).
    pub python: Option<&'a Path>,
    /// Explicit native Zig.
    pub zig: Option<&'a Path>,
    pub search_zig_path: bool,
    /// Search `PATH` for optional tools (`spirv-val`, `umu-run`). Off in hermetic tests and in
    /// the clean-environment probe so a host tool cannot make a stripped environment look ready.
    pub search_path: bool,
    /// Effective harness (`<install>/work/shader-harness/spirv_harness`); falls back to the
    /// shared tools root for the pinned version.
    pub harness: Option<&'a Path>,
    pub spirv_val: Option<&'a Path>,
    pub umu_run: Option<&'a Path>,
    pub proton: Option<&'a Path>,
    /// Run `--version`/`version` probes. Off in unit tests and in pure status queries that must
    /// not spawn a process.
    pub probe_versions: bool,
}

impl<'a> ToolchainInputs<'a> {
    pub fn new(layout: &'a ToolchainLayout) -> Self {
        Self {
            layout,
            host_is_linux: cfg!(target_os = "linux"),
            python: None,
            zig: None,
            search_zig_path: true,
            search_path: true,
            harness: None,
            spirv_val: None,
            umu_run: None,
            proton: None,
            probe_versions: false,
        }
    }
}

/// Read-only status of every component. This never writes and never downloads.
pub fn detect(inputs: &ToolchainInputs<'_>) -> ToolchainReport {
    let tools = vec![
        detect_python(inputs),
        detect_pip(inputs),
        detect_zig(inputs),
        detect_harness(inputs),
        detect_spirv_val(inputs),
        detect_umu(inputs),
        detect_proton(inputs),
    ];
    ToolchainReport {
        root: inputs.layout.root.clone(),
        host_is_linux: inputs.host_is_linux,
        tools,
    }
}

fn detect_python(inputs: &ToolchainInputs<'_>) -> ToolStatus {
    let path = inputs.python;
    let usable = path.is_some_and(|path| path.is_file() && is_elf(path));
    if usable {
        let version = inputs
            .probe_versions
            .then(|| probe_version(path.unwrap(), &["--version"]))
            .flatten();
        ToolStatus {
            id: ToolId::PythonVenv,
            state: ToolState::Ready,
            version,
            path: path.map(Path::to_path_buf),
            sha256: None,
            detail: format!(
                "{} is a native Linux interpreter (managed Python environment)",
                path.unwrap().display()
            ),
            provision: None,
        }
    } else {
        ToolStatus {
            id: ToolId::PythonVenv,
            state: ToolState::Missing,
            version: None,
            path: path.map(Path::to_path_buf),
            sha256: None,
            detail: "no native Python environment was found; Setup reuses the verified bundled managed Python payload, a verified upstream payload interpreter, or creates <install>/work/python-venv from the host python3. A Windows python.exe is never executed".into(),
            provision: Some(ProvisionPlan {
                source: ProvisionSource::ManagedVenv,
                url: None,
                sha256: None,
                bytes: None,
                target: inputs
                    .layout
                    .python_venvs()
                    .join("<install>-work-python-venv"),
                automatic: true,
                steps: vec![
                    "reuse the verified bundled managed Python payload (python-payload/manifest.json) when present".into(),
                    "otherwise reuse the verified upstream payload interpreter when it ships a native ELF python3 (setup::venv::verify_payload_python)".into(),
                    "otherwise create the venv from a native python3 and install the pinned binary wheels for capstone, lz4 and zstandard with the payload's nxrecomp".into(),
                ],
            }),
        }
    }
}

fn detect_pip(inputs: &ToolchainInputs<'_>) -> ToolStatus {
    let usable = inputs.python.is_some_and(|path| path.is_file());
    ToolStatus {
        id: ToolId::PipDeps,
        state: if usable {
            ToolState::Ready
        } else {
            ToolState::Missing
        },
        version: None,
        path: None,
        sha256: None,
        detail: if usable {
            "validated against the managed Python environment (capstone, lz4, zstandard, nxrecomp)"
                .into()
        } else {
            "the dependencies live inside the managed Python environment (payload interpreter or venv); they are validated before use"
                .into()
        },
        provision: None,
    }
}

fn detect_zig(inputs: &ToolchainInputs<'_>) -> ToolStatus {
    let configured = inputs.zig;
    let found = configured
        .filter(|path| path.is_file() && is_elf(path))
        .map(Path::to_path_buf)
        .or_else(|| {
            inputs
                .search_zig_path
                .then(|| find_on_path(&["zig"]))
                .flatten()
                .filter(|path| is_elf(path))
        });
    let blocked = configured.is_some_and(|path| path.exists() && !is_elf(path));
    match (&found, blocked) {
        (Some(path), _) => {
            let version = inputs
                .probe_versions
                .then(|| probe_version(path, &["version"]))
                .flatten();
            ToolStatus {
                id: ToolId::Zig,
                state: ToolState::Ready,
                version,
                path: Some(path.clone()),
                sha256: None,
                detail: format!("{} is a native Linux ELF Zig", path.display()),
                provision: None,
            }
        }
        (None, true) => ToolStatus {
            id: ToolId::Zig,
            state: ToolState::Blocked,
            version: None,
            path: configured.map(Path::to_path_buf),
            sha256: None,
            detail: "the configured Zig is not a native Linux ELF; a Windows zig.exe under Wine/Proton is not a fallback".into(),
            provision: Some(zig_plan(inputs)),
        },
        (None, false) => ToolStatus {
            id: ToolId::Zig,
            state: ToolState::Missing,
            version: None,
            path: None,
            sha256: None,
            detail: format!(
                "no native Linux Zig was found; install Zig {ZIG_VERSION} or put it under {}",
                inputs.layout.zig_dir(ZIG_VERSION).display()
            ),
            provision: Some(zig_plan(inputs)),
        },
    }
}

fn zig_plan(inputs: &ToolchainInputs<'_>) -> ProvisionPlan {
    ProvisionPlan {
        source: ProvisionSource::OfficialDownload,
        url: Some(ZIG_URL.into()),
        sha256: Some(ZIG_SHA256.into()),
        bytes: Some(ZIG_BYTES),
        target: inputs.layout.zig(ZIG_VERSION),
        // The official archive and checksum are pinned; the download/extract UI is wired by the
        // release packaging layer. Never `curl | sh`.
        automatic: false,
        steps: vec![
            format!("download {ZIG_URL}"),
            format!("verify SHA-256 {ZIG_SHA256}"),
            format!(
                "extract to {} and keep the `zig` ELF (never zig.exe)",
                inputs.layout.zig_dir(ZIG_VERSION).display()
            ),
        ],
    }
}

fn detect_harness(inputs: &ToolchainInputs<'_>) -> ToolStatus {
    let (path, manifest) = match inputs.harness {
        Some(explicit) => {
            let manifest_path = explicit
                .parent()
                .map(|dir| dir.join(HARNESS_MANIFEST_FILE))
                .filter(|path| path.is_file());
            let manifest = match manifest_path {
                Some(path) => match HarnessManifest::from_path(&path) {
                    Ok(manifest) => Some(manifest),
                    Err(error) => {
                        return ToolStatus {
                            id: ToolId::ShaderHarness,
                            state: ToolState::Blocked,
                            version: Some(HARNESS_VERSION.into()),
                            path: Some(explicit.to_path_buf()),
                            sha256: None,
                            detail: format!(
                                "the harness manifest {} is unusable: {error}",
                                path.display()
                            ),
                            provision: Some(harness_plan(inputs)),
                        };
                    }
                },
                None => None,
            };
            (explicit.to_path_buf(), manifest)
        }
        None => match inputs.layout.find_installed_harness() {
            Some(found) => found,
            None => {
                if let Some((path, reason)) = inputs.layout.broken_installed_harness() {
                    return ToolStatus {
                        id: ToolId::ShaderHarness,
                        state: ToolState::Blocked,
                        version: Some(HARNESS_VERSION.into()),
                        path: Some(path.clone()),
                        sha256: None,
                        detail: format!("{} failed its manifest check: {reason}", path.display()),
                        provision: Some(harness_plan(inputs)),
                    };
                }
                return ToolStatus {
                    id: ToolId::ShaderHarness,
                    state: ToolState::Missing,
                    version: Some(HARNESS_VERSION.into()),
                    path: None,
                    sha256: None,
                    detail: format!(
                        "the self-contained linux-x64 shader harness {} is not installed; the Windows spirv_harness.exe is never executed directly",
                        HARNESS_VERSION
                    ),
                    provision: Some(harness_plan(inputs)),
                };
            }
        },
    };
    if !path.is_file() {
        return ToolStatus {
            id: ToolId::ShaderHarness,
            state: ToolState::Missing,
            version: Some(HARNESS_VERSION.into()),
            path: None,
            sha256: None,
            detail: format!(
                "the self-contained linux-x64 shader harness {} is not installed; the Windows spirv_harness.exe is never executed directly",
                HARNESS_VERSION
            ),
            provision: Some(harness_plan(inputs)),
        };
    }
    if !is_elf(&path) {
        return ToolStatus {
            id: ToolId::ShaderHarness,
            state: ToolState::Blocked,
            version: Some(HARNESS_VERSION.into()),
            path: Some(path.clone()),
            sha256: None,
            detail: format!(
                "{} exists but is not a native Linux ELF; refusing to execute a Windows .exe",
                path.display()
            ),
            provision: Some(harness_plan(inputs)),
        };
    }
    if let Some(manifest) = manifest {
        if let Some(dir) = path.parent() {
            if let Err(error) = verify_harness_directory(dir, &manifest, false) {
                return ToolStatus {
                    id: ToolId::ShaderHarness,
                    state: ToolState::Blocked,
                    version: Some(HARNESS_VERSION.into()),
                    path: Some(path.clone()),
                    sha256: Some(manifest.executable_sha256.clone()),
                    detail: format!("{} failed its manifest check: {error}", path.display()),
                    provision: Some(harness_plan(inputs)),
                };
            }
        }
        let short = &manifest.source_digest[..manifest.source_digest.len().min(12)];
        return ToolStatus {
            id: ToolId::ShaderHarness,
            state: ToolState::Ready,
            version: Some(HARNESS_VERSION.into()),
            path: Some(path.clone()),
            sha256: Some(manifest.executable_sha256.clone()),
            detail: format!(
                "{} is the manifest-verified self-contained linux-x64 ELF (source {short}, Ryubing {})",
                path.display(),
                &HARNESS_RYUBING_COMMIT[..12]
            ),
            provision: None,
        };
    }
    let actual = sha256_file(&path).unwrap_or_default();
    ToolStatus {
        id: ToolId::ShaderHarness,
        state: ToolState::Ready,
        version: Some(HARNESS_VERSION.into()),
        path: Some(path.clone()),
        sha256: (!actual.is_empty()).then_some(actual),
        detail: format!(
            "{} is a compatible installed self-contained linux-x64 ELF (no source manifest; the translated-shader cache identity uses its bytes)",
            path.display()
        ),
        provision: None,
    }
}

fn harness_plan(inputs: &ToolchainInputs<'_>) -> ProvisionPlan {
    ProvisionPlan {
        source: ProvisionSource::ProjectReleaseArtifact,
        url: None,
        sha256: None,
        bytes: Some(HARNESS_UNPACKED_BYTES),
        target: inputs.layout.harness_dir(HARNESS_VERSION),
        automatic: false,
        steps: vec![
            format!(
                "obtain the release artifact {HARNESS_ARCHIVE_NAME} (built from Ryubing {HARNESS_RYUBING_COMMIT})"
            ),
            "verify every file against the bundle's generated manifest.json".into(),
            format!(
                "unpack it into {} without replacing a manifest-identified install",
                inputs.layout.harness_dir(HARNESS_VERSION).display()
            ),
            format!("verify {HARNESS_EXECUTABLE} SHA-256 and its ELF magic"),
        ],
    }
}

fn detect_spirv_val(inputs: &ToolchainInputs<'_>) -> ToolStatus {
    let found = inputs
        .spirv_val
        .filter(|path| path.is_file() && is_elf(path))
        .map(Path::to_path_buf)
        .or_else(|| {
            inputs
                .search_path
                .then(|| find_on_path(&["spirv-val"]))
                .flatten()
        });
    match found {
        Some(path) => ToolStatus {
            id: ToolId::SpirvVal,
            state: ToolState::Ready,
            version: inputs
                .probe_versions
                .then(|| probe_version(&path, &["--version"]))
                .flatten(),
            path: Some(path),
            sha256: None,
            detail: "optional; the package shader step runs build_cache.py with --no-val".into(),
            provision: None,
        },
        None => ToolStatus {
            id: ToolId::SpirvVal,
            state: ToolState::NotRequired,
            version: None,
            path: None,
            sha256: None,
            detail: "not required: package mode passes --no-val, so no SPIR-V validation subprocess is started".into(),
            provision: None,
        },
    }
}

fn detect_umu(inputs: &ToolchainInputs<'_>) -> ToolStatus {
    let found = inputs
        .umu_run
        .filter(|path| path.is_file())
        .map(Path::to_path_buf)
        .or_else(|| {
            inputs
                .search_path
                .then(|| find_on_path(&["umu-run"]))
                .flatten()
        })
        .or_else(|| inputs.layout.umu().is_file().then(|| inputs.layout.umu()));
    match found {
        Some(path) => ToolStatus {
            id: ToolId::Umu,
            state: ToolState::Ready,
            version: inputs
                .probe_versions
                .then(|| probe_version(&path, &["--version"]))
                .flatten(),
            path: Some(path),
            sha256: None,
            detail: "used only for the explicit managed-Proton shader fallback and the headless prefill".into(),
            provision: None,
        },
        None => ToolStatus {
            id: ToolId::Umu,
            state: ToolState::Optional,
            version: None,
            path: None,
            sha256: None,
            detail: "not found; native shader translation works without it, but the headless prefill needs an explicit Proton backend".into(),
            provision: Some(ProvisionPlan {
                source: ProvisionSource::UserChoice,
                url: Some("https://github.com/Open-Wine-Components/umu-launcher".into()),
                sha256: None,
                bytes: None,
                target: inputs.layout.umu(),
                automatic: false,
                steps: vec![
                    "install umu-launcher from the distribution or its official release".into(),
                    "or point the launcher at an existing umu-run in Settings".into(),
                ],
            }),
        },
    }
}

fn detect_proton(inputs: &ToolchainInputs<'_>) -> ToolStatus {
    let found = inputs
        .proton
        .filter(|path| path.is_dir())
        .map(Path::to_path_buf)
        .or_else(|| {
            let managed = inputs.layout.proton();
            managed.is_dir().then_some(managed)
        });
    match found {
        Some(path) => ToolStatus {
            id: ToolId::GeProton,
            state: ToolState::Ready,
            version: None,
            path: Some(path),
            sha256: None,
            detail: "GE-Proton is managed by proton_manager; this entry is its shared status".into(),
            provision: None,
        },
        None => ToolStatus {
            id: ToolId::GeProton,
            state: ToolState::Optional,
            version: None,
            path: None,
            sha256: None,
            detail: "no GE-Proton build was selected; required only for the Proton backend and the headless shader prefill".into(),
            provision: Some(ProvisionPlan {
                source: ProvisionSource::ProtonManager,
                url: None,
                sha256: None,
                bytes: None,
                target: inputs.layout.proton(),
                automatic: false,
                steps: vec![
                    "choose/install a GE-Proton build in the launcher's Proton manager".into(),
                ],
            }),
        },
    }
}

pub fn sha256_file(path: &Path) -> Result<String, ToolchainError> {
    let bytes = fs::read(path).map_err(|error| {
        ToolchainError::Io(format!("could not read {}: {error}", path.display()))
    })?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(format!("{:x}", hasher.finalize()))
}

/// Installation freshness of a harness directory. The directory mtime records when the bundle was
/// unpacked or copied; a manifest-bearing install that is older than another is not preferred.
fn directory_freshness(dir: &Path) -> std::time::SystemTime {
    fs::metadata(dir)
        .and_then(|metadata| metadata.modified())
        .unwrap_or(std::time::UNIX_EPOCH)
}

/// True for a native ELF file. A Windows PE (`.exe`) returns false.
pub fn is_elf(path: &Path) -> bool {
    match fs::read(path) {
        Ok(bytes) => bytes.starts_with(b"\x7fELF"),
        Err(_) => false,
    }
}

pub fn find_on_path(names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn probe_version(program: &Path, args: &[&str]) -> Option<String> {
    let mut command = Command::new(program);
    command.args(args);
    let output = quiet_command(&mut command).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let text = if text.trim().is_empty() {
        String::from_utf8_lossy(&output.stderr)
    } else {
        text
    };
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

fn copy_tree(source: &Path, dest: &Path) -> Result<(), ToolchainError> {
    fs::create_dir_all(dest).map_err(|error| {
        ToolchainError::Io(format!("could not create {}: {error}", dest.display()))
    })?;
    let entries = fs::read_dir(source).map_err(|error| {
        ToolchainError::Io(format!("could not read {}: {error}", source.display()))
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| ToolchainError::Io(error.to_string()))?;
        let from = entry.path();
        let to = dest.join(entry.file_name());
        let metadata = fs::symlink_metadata(&from)
            .map_err(|error| ToolchainError::Io(format!("{}: {error}", from.display())))?;
        if metadata.file_type().is_symlink() {
            let target = fs::read_link(&from)
                .map_err(|error| ToolchainError::Io(format!("{}: {error}", from.display())))?;
            let resolved = if target.is_absolute() {
                target
            } else {
                from.parent().unwrap_or(Path::new(".")).join(target)
            };
            if resolved.is_dir() {
                copy_tree(&resolved, &to)?;
            } else {
                fs::copy(&resolved, &to).map_err(|error| {
                    ToolchainError::Io(format!(
                        "{} -> {}: {error}",
                        resolved.display(),
                        to.display()
                    ))
                })?;
            }
        } else if metadata.is_dir() {
            copy_tree(&from, &to)?;
        } else {
            fs::copy(&from, &to).map_err(|error| {
                ToolchainError::Io(format!("{} -> {}: {error}", from.display(), to.display()))
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-toolchain-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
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

    fn elf(path: &Path) {
        fs::write(path, b"\x7fELF\x02\x01\x01\x00rest").unwrap();
    }

    #[test]
    fn tools_root_prefers_setting_then_xdg_then_home() {
        assert_eq!(
            ToolchainLayout::resolve(
                Some(PathBuf::from("/mnt/tools")),
                Some(PathBuf::from("/data")),
                Some(PathBuf::from("/home/p")),
            )
            .root,
            PathBuf::from("/mnt/tools")
        );
        assert_eq!(
            ToolchainLayout::resolve(
                None,
                Some(PathBuf::from("/data")),
                Some(PathBuf::from("/home/p"))
            )
            .root,
            PathBuf::from("/data/xenoblade-launcher/tools")
        );
        assert_eq!(
            ToolchainLayout::resolve(None, None, Some(PathBuf::from("/home/p"))).root,
            PathBuf::from("/home/p/.local/share/xenoblade-launcher/tools")
        );
    }

    #[test]
    fn detection_reports_missing_required_tools_with_plans() {
        let root = TempDir::new("missing");
        let layout = ToolchainLayout::new(&root.0);
        // Simulate a stripped environment: no PATH search, no explicit tools.
        let inputs = ToolchainInputs {
            search_zig_path: false,
            search_path: false,
            host_is_linux: true,
            ..ToolchainInputs::new(&layout)
        };
        let report = detect(&inputs);
        assert!(!report.ready());
        // Every required component is missing and names what would be provisioned.
        assert_eq!(
            report
                .blocking()
                .iter()
                .map(|tool| tool.id)
                .collect::<Vec<_>>(),
            [ToolId::PythonVenv, ToolId::Zig, ToolId::ShaderHarness]
        );
        assert_eq!(
            report.tool(ToolId::PythonVenv).unwrap().state,
            ToolState::Missing
        );
        assert_eq!(report.tool(ToolId::Umu).unwrap().state, ToolState::Optional);
        assert_eq!(
            report.tool(ToolId::GeProton).unwrap().state,
            ToolState::Optional
        );
        let harness = report.tool(ToolId::ShaderHarness).unwrap();
        assert_eq!(harness.state, ToolState::Missing);
        let plan = harness.provision.as_ref().unwrap();
        assert_eq!(plan.source, ProvisionSource::ProjectReleaseArtifact);
        // The bundle carries its own manifest; there is no fixed hash in the plan.
        assert_eq!(plan.sha256, None);
        // Never invent a URL for its own artifact.
        assert_eq!(plan.url, None);
        let zig = report.tool(ToolId::Zig).unwrap();
        assert_eq!(zig.state, ToolState::Missing);
        let zig_plan = zig.provision.as_ref().unwrap();
        assert_eq!(zig_plan.url.as_deref(), Some(ZIG_URL));
        assert_eq!(zig_plan.sha256.as_deref(), Some(ZIG_SHA256));
        // spirv-val is not required (package mode --no-val).
        assert_eq!(
            report.tool(ToolId::SpirvVal).unwrap().state,
            ToolState::NotRequired
        );
    }

    fn collect_files(root: &Path) -> Vec<HarnessFile> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<HarnessFile>) {
            for entry in fs::read_dir(dir).unwrap().filter_map(Result::ok) {
                let path = entry.path();
                if path.is_dir() {
                    walk(root, &path, out);
                } else if path.file_name().and_then(|name| name.to_str())
                    != Some(HARNESS_MANIFEST_FILE)
                {
                    let rel = path
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.push(HarnessFile {
                        path: rel,
                        size: fs::metadata(&path).unwrap().len(),
                        sha256: sha256_file(&path).unwrap(),
                    });
                }
            }
        }
        let mut files = Vec::new();
        walk(root, root, &mut files);
        files.sort_by(|a, b| a.path.cmp(&b.path));
        files
    }

    fn write_manifest(dir: &Path, digest: &str) -> HarnessManifest {
        let files = collect_files(dir);
        let executable = files
            .iter()
            .find(|file| file.path == HARNESS_EXECUTABLE)
            .expect("fixture has an executable")
            .clone();
        let manifest = HarnessManifest {
            schema: 1,
            contract: HARNESS_CONTRACT_VERSION,
            version: HARNESS_VERSION.into(),
            source_digest: digest.into(),
            sdk: Some("10.0.114".into()),
            framework: Some("net10.0".into()),
            runtime_identifier: Some("linux-x64".into()),
            ryubing_commit: Some(HARNESS_RYUBING_COMMIT.into()),
            executable: HARNESS_EXECUTABLE.into(),
            executable_sha256: executable.sha256,
            files,
        };
        fs::write(
            dir.join(HARNESS_MANIFEST_FILE),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        manifest
    }

    fn fixture_harness(dir: &Path) -> HarnessManifest {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join(HARNESS_EXECUTABLE),
            b"\x7fELF\x02\x01\x01\x00fixture",
        )
        .unwrap();
        fs::write(dir.join("libhostfxr.so"), b"runtime").unwrap();
        write_manifest(dir, "fixture-source")
    }

    #[test]
    fn detection_accepts_a_manifest_verified_harness_without_a_historical_hash() {
        let root = TempDir::new("ready");
        let layout = ToolchainLayout::new(&root.0);
        let venv = root.0.join("python");
        let zig = root.0.join("zig");
        let manifest = fixture_harness(&layout.harness_dir(HARNESS_VERSION));
        elf(&venv);
        elf(&zig);
        let inputs = ToolchainInputs {
            python: Some(&venv),
            zig: Some(&zig),
            search_zig_path: false,
            ..ToolchainInputs::new(&layout)
        };
        let report = detect(&inputs);
        assert_eq!(
            report.tool(ToolId::PythonVenv).unwrap().state,
            ToolState::Ready
        );
        assert_eq!(report.tool(ToolId::Zig).unwrap().state, ToolState::Ready);
        let harness = report.tool(ToolId::ShaderHarness).unwrap();
        assert_eq!(harness.state, ToolState::Ready);
        assert_eq!(
            harness.sha256.as_deref(),
            Some(manifest.executable_sha256.as_str())
        );
        assert!(harness.detail.contains("manifest-verified"));
        assert!(report.ready());
    }

    #[test]
    fn detection_blocks_a_harness_whose_manifest_no_longer_matches() {
        let root = TempDir::new("tampered");
        let layout = ToolchainLayout::new(&root.0);
        let dir = layout.harness_dir(HARNESS_VERSION);
        fixture_harness(&dir);
        fs::write(
            dir.join(HARNESS_EXECUTABLE),
            b"\x7fELF\x02\x01\x01\x00tampered",
        )
        .unwrap();
        let inputs = ToolchainInputs {
            search_zig_path: false,
            ..ToolchainInputs::new(&layout)
        };
        let report = detect(&inputs);
        let harness = report.tool(ToolId::ShaderHarness).unwrap();
        assert_eq!(harness.state, ToolState::Blocked);
        assert!(harness.detail.contains("manifest check"));
    }

    #[test]
    fn a_windows_exe_is_rejected_and_a_missing_harness_blocks() {
        let root = TempDir::new("pe");
        let layout = ToolchainLayout::new(&root.0);
        let exe = root.0.join("spirv_harness.exe");
        fs::write(&exe, b"MZ\x90\x00").unwrap();
        let inputs = ToolchainInputs {
            harness: Some(&exe),
            search_zig_path: false,
            ..ToolchainInputs::new(&layout)
        };
        let report = detect(&inputs);
        let harness = report.tool(ToolId::ShaderHarness).unwrap();
        assert_eq!(harness.state, ToolState::Blocked);
        assert!(harness.detail.contains("not a native Linux ELF"));
    }

    #[test]
    fn legacy_launcher_directories_are_searched_for_the_pinned_harness() {
        let data = PathBuf::from("/data");
        let layout = ToolchainLayout::new(data.join("xenoblade-launcher").join("tools"));
        assert_eq!(
            legacy_harness_dirs(&layout),
            vec![
                data.join("xc2-launcher")
                    .join("tools")
                    .join("harness")
                    .join(HARNESS_VERSION),
                data.join("fefw-recomp")
                    .join("tools")
                    .join("harness")
                    .join(HARNESS_VERSION),
            ]
        );
    }

    #[test]
    fn installing_the_harness_is_transactional_and_manifest_verified() {
        let root = TempDir::new("install");
        let layout = ToolchainLayout::new(&root.0);
        let source = root.0.join("source");
        let manifest = fixture_harness(&source);
        let installed = layout.install_harness_from_dir(&source).unwrap();
        assert!(installed.is_file());
        assert!(installed.with_file_name(HARNESS_MANIFEST_FILE).is_file());
        assert!(installed.with_file_name("libhostfxr.so").is_file());
        // Re-running the same source identity reuses the install.
        assert_eq!(layout.install_harness_from_dir(&source).unwrap(), installed);
        // A different source identity is installed beside the first, not over it.
        fs::write(source.join("libhostfxr.so"), b"runtime-v2").unwrap();
        let second = write_manifest(&source, "fixture-source-v2");
        let other = layout.install_harness_from_dir(&source).unwrap();
        assert_ne!(other, installed);
        assert!(other.with_file_name(HARNESS_MANIFEST_FILE).is_file());
        assert_ne!(manifest.source_digest, second.source_digest);
        // A tampered copy never reaches the destination.
        fs::write(
            source.join(HARNESS_EXECUTABLE),
            b"\x7fELF\x02\x01\x01\x00tampered",
        )
        .unwrap();
        assert!(layout.install_harness_from_dir(&source).is_err());
    }

    #[test]
    fn an_equivalent_rebuild_reuses_the_install_and_its_cache_identity() {
        let root = TempDir::new("install-rebuild");
        let layout = ToolchainLayout::new(&root.0);
        let source = root.0.join("source");
        let first = fixture_harness(&source);
        let installed = layout.install_harness_from_dir(&source).unwrap();

        // A compatible SDK rebuild changes the executable and runtime bytes while the translator
        // source identity stays the same. It is the same translator and the same translated-shader
        // cache identity, so the installed bundle is reused instead of copied again.
        fs::write(
            source.join(HARNESS_EXECUTABLE),
            b"\x7fELF\x02\x01\x01\x00rebuild",
        )
        .unwrap();
        fs::write(source.join("libhostfxr.so"), b"runtime-rebuild").unwrap();
        let rebuilt = write_manifest(&source, "fixture-source");
        assert_ne!(first.executable_sha256, rebuilt.executable_sha256);
        assert_eq!(first.source_identity(), rebuilt.source_identity());

        assert_eq!(layout.install_harness_from_dir(&source).unwrap(), installed);
        assert_eq!(harness_directory_count(&layout), 1);
        assert_eq!(
            fs::read(&installed).unwrap(),
            b"\x7fELF\x02\x01\x01\x00fixture"
        );
        assert_eq!(
            HarnessManifest::from_path(&installed.with_file_name(HARNESS_MANIFEST_FILE))
                .unwrap()
                .source_identity(),
            "1-fixture-source"
        );
    }

    fn make_release_archive(dir: &Path, files: &[(&str, &[u8])], digest: &str) -> PathBuf {
        let staging = dir.join("staging");
        let dist = staging.join("dist");
        fs::create_dir_all(&dist).unwrap();
        for (name, bytes) in files {
            let path = dist.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, bytes).unwrap();
        }
        write_manifest(&dist, digest);
        let archive = dir.join("bundle.tar.xz");
        let status = Command::new("tar")
            .arg("-cJf")
            .arg(&archive)
            .arg("-C")
            .arg(&staging)
            .arg("dist")
            .status()
            .unwrap();
        assert!(status.success(), "tar must create the synthetic bundle");
        archive
    }

    fn packaged_archive(
        layout: &ToolchainLayout,
        root: &Path,
        files: &[(&str, &[u8])],
        digest: &str,
    ) -> PathBuf {
        let archive = make_release_archive(root, files, digest);
        let dest = layout
            .root
            .join("shader-harness")
            .join(HARNESS_ARCHIVE_NAME);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::rename(&archive, &dest).unwrap();
        dest
    }

    fn harness_directory_count(layout: &ToolchainLayout) -> usize {
        fs::read_dir(layout.root.join("harness"))
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                    .count()
            })
            .unwrap_or_default()
    }

    fn no_extract_leftovers(layout: &ToolchainLayout) {
        let leftovers: Vec<_> = fs::read_dir(&layout.root)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .filter(|name| name.starts_with(".harness-extract-"))
                    .collect()
            })
            .unwrap_or_default();
        assert!(leftovers.is_empty(), "extraction leaked {leftovers:?}");
    }

    #[test]
    fn archive_install_rejects_a_wrong_archive_hash_before_extraction() {
        let root = TempDir::new("archive-hash");
        let layout = ToolchainLayout::new(&root.0);
        let archive = make_release_archive(
            &root.0,
            &[(HARNESS_EXECUTABLE, b"\x7fELF-fixture")],
            "archive-source",
        );
        let error = layout
            .install_harness_from_archive(&archive, Some("deadbeef"))
            .unwrap_err();
        assert!(matches!(error, ToolchainError::Checksum { .. }));
        assert!(!layout.harness_dir(HARNESS_VERSION).exists());
        no_extract_leftovers(&layout);
    }

    #[test]
    fn archive_install_rejects_a_tampered_archive() {
        let root = TempDir::new("archive-tamper");
        let layout = ToolchainLayout::new(&root.0);
        let archive = make_release_archive(
            &root.0,
            &[(HARNESS_EXECUTABLE, b"\x7fELF-fixture")],
            "archive-source",
        );
        let expected = sha256_file(&archive).unwrap();
        let mut bytes = fs::read(&archive).unwrap();
        bytes.push(0);
        fs::write(&archive, bytes).unwrap();
        let error = layout
            .install_harness_from_archive(&archive, Some(&expected))
            .unwrap_err();
        assert!(matches!(error, ToolchainError::Checksum { .. }));
        assert!(!layout.harness_dir(HARNESS_VERSION).exists());
        no_extract_leftovers(&layout);
    }

    #[test]
    fn archive_install_rejects_a_tampered_executable_and_removes_the_extraction() {
        let root = TempDir::new("archive-executable");
        let layout = ToolchainLayout::new(&root.0);
        let archive = make_release_archive(
            &root.0,
            &[
                (HARNESS_EXECUTABLE, b"\x7fELF-fixture"),
                ("libhostfxr.so", b"runtime"),
            ],
            "archive-source",
        );
        let expected = sha256_file(&archive).unwrap();
        // Rewrite the manifest to claim a different executable hash and repack it. This is what a
        // corrupted or malicious bundle looks like.
        let staging = root.0.join("staging");
        let manifest_path = staging.join("dist").join(HARNESS_MANIFEST_FILE);
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        manifest["executable_sha256"] = serde_json::Value::String("0".repeat(64));
        for file in manifest["files"].as_array_mut().unwrap() {
            if file["path"] == HARNESS_EXECUTABLE {
                file["sha256"] = serde_json::Value::String("0".repeat(64));
            }
        }
        fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let status = Command::new("tar")
            .arg("-cJf")
            .arg(&archive)
            .arg("-C")
            .arg(&staging)
            .arg("dist")
            .status()
            .unwrap();
        assert!(status.success());
        let error = layout
            .install_harness_from_archive(&archive, Some(&expected))
            .unwrap_err();
        assert!(matches!(error, ToolchainError::Checksum { .. }));
        assert!(!layout.harness_dir(HARNESS_VERSION).exists());
        no_extract_leftovers(&layout);
    }

    #[test]
    fn archive_install_reports_a_missing_bundle() {
        let root = TempDir::new("archive-missing");
        let layout = ToolchainLayout::new(&root.0);
        let error = layout
            .install_harness_from_archive(&root.0.join("absent.tar.xz"), None)
            .unwrap_err();
        assert!(matches!(error, ToolchainError::Artifact(_)));
        assert!(!layout.harness_dir(HARNESS_VERSION).exists());
    }

    #[test]
    fn archive_install_keeps_a_legacy_install_and_adds_the_current_bundle() {
        let root = TempDir::new("archive-conflict");
        let layout = ToolchainLayout::new(&root.0);
        let legacy = layout.harness_dir(HARNESS_VERSION);
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join(HARNESS_EXECUTABLE), b"\x7fELF-legacy").unwrap();
        let archive = make_release_archive(
            &root.0,
            &[(HARNESS_EXECUTABLE, b"\x7fELF-fixture")],
            "archive-source",
        );
        let installed = layout.install_harness_from_archive(&archive, None).unwrap();
        assert_ne!(installed, legacy.join(HARNESS_EXECUTABLE));
        assert_eq!(
            fs::read(legacy.join(HARNESS_EXECUTABLE)).unwrap(),
            b"\x7fELF-legacy",
            "the legacy install must not be overwritten"
        );
        assert!(installed.with_file_name(HARNESS_MANIFEST_FILE).is_file());
        // The manifest-bearing bundle wins during detection.
        assert_eq!(layout.find_installed_harness().unwrap().0, installed);
        no_extract_leftovers(&layout);
    }

    #[test]
    fn a_packaged_bundle_identity_outranks_an_older_same_version_directory() {
        let root = TempDir::new("content-select");
        let layout = ToolchainLayout::new(&root.0);
        let exact = layout.harness_dir(HARNESS_VERSION);
        let older = fixture_harness(&exact);
        assert_eq!(older.source_digest, "fixture-source");
        packaged_archive(
            &layout,
            &root.0,
            &[
                (HARNESS_EXECUTABLE, b"\x7fELF\x02\x01\x01\x00packaged"),
                ("libhostfxr.so", b"runtime-packaged"),
            ],
            "packaged-source",
        );

        let selected = ensure_harness(&layout).unwrap();
        let selected_dir = selected.parent().unwrap();
        assert_ne!(selected_dir, exact);
        let manifest =
            HarnessManifest::from_path(&selected_dir.join(HARNESS_MANIFEST_FILE)).unwrap();
        assert_eq!(manifest.source_digest, "packaged-source");
        assert_eq!(manifest.source_identity(), "1-packaged-source");

        // The older exact-version bundle is preserved untouched.
        assert_eq!(
            HarnessManifest::from_path(&exact.join(HARNESS_MANIFEST_FILE))
                .unwrap()
                .source_digest,
            "fixture-source"
        );
        assert_eq!(
            fs::read(exact.join(HARNESS_EXECUTABLE)).unwrap(),
            b"\x7fELF\x02\x01\x01\x00fixture"
        );

        // The recorded selection makes Setup and Play choose the packaged bundle.
        assert_eq!(layout.find_installed_harness().unwrap().0, selected);
        assert_eq!(
            layout.installed_harness_candidates().first(),
            Some(&selected)
        );
        assert_eq!(
            fs::read(selected_dir.join("libhostfxr.so")).unwrap(),
            b"runtime-packaged"
        );
    }

    #[test]
    fn a_bundle_with_the_packaged_identity_is_reused_without_a_second_install() {
        let root = TempDir::new("content-reuse");
        let layout = ToolchainLayout::new(&root.0);
        let archive = packaged_archive(
            &layout,
            &root.0,
            &[
                (HARNESS_EXECUTABLE, b"\x7fELF\x02\x01\x01\x00same"),
                ("libhostfxr.so", b"runtime-same"),
            ],
            "same-source",
        );
        let first = ensure_harness(&layout).unwrap();
        assert_eq!(harness_directory_count(&layout), 1);
        let manifest =
            HarnessManifest::from_path(&first.parent().unwrap().join(HARNESS_MANIFEST_FILE))
                .unwrap();
        assert_eq!(manifest.source_identity(), "1-same-source");

        // The installed bundle is the packaged identity; removing the archive must not force a
        // reinstall or a second directory.
        fs::remove_file(&archive).unwrap();
        assert_eq!(ensure_harness(&layout).unwrap(), first);
        assert_eq!(harness_directory_count(&layout), 1);
    }

    #[test]
    fn an_incomplete_install_is_not_selected_and_is_preserved_beside_a_new_bundle() {
        let root = TempDir::new("content-incomplete");
        let layout = ToolchainLayout::new(&root.0);
        let exact = layout.harness_dir(HARNESS_VERSION);
        fixture_harness(&exact);
        fs::remove_file(exact.join("libhostfxr.so")).unwrap();

        assert!(layout.find_installed_harness().is_none());
        let inputs = ToolchainInputs {
            search_zig_path: false,
            search_path: false,
            ..ToolchainInputs::new(&layout)
        };
        assert_eq!(
            detect(&inputs).tool(ToolId::ShaderHarness).unwrap().state,
            ToolState::Blocked
        );

        packaged_archive(
            &layout,
            &root.0,
            &[
                (HARNESS_EXECUTABLE, b"\x7fELF\x02\x01\x01\x00complete"),
                ("libhostfxr.so", b"runtime-complete"),
            ],
            "complete-source",
        );
        let selected = ensure_harness(&layout).unwrap();
        assert_ne!(selected.parent().unwrap(), exact);
        assert!(selected.with_file_name("libhostfxr.so").is_file());
        assert!(!exact.join("libhostfxr.so").exists());
        assert_eq!(layout.find_installed_harness().unwrap().0, selected);
    }

    #[test]
    fn corrupt_archive_extraction_fails_without_a_partial_install() {
        let root = TempDir::new("archive-corrupt");
        let layout = ToolchainLayout::new(&root.0);
        let archive = root.0.join("corrupt.tar.xz");
        fs::write(&archive, b"this is not an xz archive").unwrap();
        let expected = sha256_file(&archive).unwrap();
        let error = layout
            .install_harness_from_archive(&archive, Some(&expected))
            .unwrap_err();
        assert!(matches!(error, ToolchainError::Artifact(_)));
        assert!(!layout.harness_dir(HARNESS_VERSION).exists());
        no_extract_leftovers(&layout);
    }

    #[test]
    fn a_manifest_with_a_path_escape_is_refused() {
        let root = TempDir::new("manifest-escape");
        let dir = root.0.join("dist");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(HARNESS_EXECUTABLE), b"\x7fELF").unwrap();
        let manifest = HarnessManifest {
            schema: 1,
            contract: HARNESS_CONTRACT_VERSION,
            version: HARNESS_VERSION.into(),
            source_digest: "escape".into(),
            sdk: None,
            framework: None,
            runtime_identifier: None,
            ryubing_commit: None,
            executable: HARNESS_EXECUTABLE.into(),
            executable_sha256: sha256_file(&dir.join(HARNESS_EXECUTABLE)).unwrap(),
            files: vec![
                HarnessFile {
                    path: HARNESS_EXECUTABLE.into(),
                    size: 5,
                    sha256: sha256_file(&dir.join(HARNESS_EXECUTABLE)).unwrap(),
                },
                HarnessFile {
                    path: "../outside".into(),
                    size: 1,
                    sha256: "00".repeat(32),
                },
            ],
        };
        let error = manifest.validate().unwrap_err();
        assert!(matches!(error, ToolchainError::Artifact(_)));
        assert!(error.to_string().contains("safe relative path"));
    }

    #[test]
    fn find_harness_archive_prefers_the_tools_bundle() {
        let root = TempDir::new("archive-find");
        let layout = ToolchainLayout::new(&root.0);
        let bundled = layout
            .root
            .join("shader-harness")
            .join(HARNESS_ARCHIVE_NAME);
        fs::create_dir_all(bundled.parent().unwrap()).unwrap();
        fs::write(&bundled, b"bundle").unwrap();
        assert_eq!(find_harness_archive(&layout), Some(bundled));
    }
}
