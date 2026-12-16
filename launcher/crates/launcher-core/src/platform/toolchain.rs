// SPDX-License-Identifier: GPL-3.0-or-later
//! Windows toolchain and shader-harness resolution.
//!
//! Resolution order is explicit verified override, verified managed bundle, then (for Python/Zig)
//! the verified pinned upstream payload. A present wrong-format or corrupt candidate fails closed;
//! there is no system `PATH` fallback and no Proton harness fallback on Windows. The pure resolver
//! matches the shared fixture contract; the file helpers verify PE format, size and SHA-256 and
//! host-aware harness manifests.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::fs::{HostFs, SystemHostFs};
use super::image::{parse_pe_identity, ImageIdentity};

pub const UPSTREAM_PACKAGE_VERSION: &str = "0.4.0";
pub const UPSTREAM_PACKAGE_NAME: &str = "XC2-package-dist-0.4.0.zip";
pub const UPSTREAM_PACKAGE_SHA256: &str =
    "bcc356ba2d826f1f0ee5e82bd856a0ddd875b068c088ffe02b9292b3d2fed58a";
pub const PYTHON_VERSION: &str = "3.13.17";
pub const ZIG_VERSION: &str = "0.17.0";
pub const PYTHON_SHA256: &str = "7c2fc2b303a4ee3cc14cc17b47bc6e8bca98c78792edd123b846a560da44b203";
pub const PYTHON_SIZE: u64 = 105_696;
pub const ZIG_SHA256: &str = "f54b14f02a4d7d8ac62a94a0663486eb166bba3745d85b466238c1b93e723d46";
pub const ZIG_SIZE: u64 = 190_064_128;
pub const HARNESS_VERSION: &str = "0.3.6-p18";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostOs {
    Linux,
    Windows,
}

impl HostOs {
    pub const fn expected_format(self) -> ToolFormat {
        match self {
            HostOs::Linux => ToolFormat::Elf,
            HostOs::Windows => ToolFormat::Pe,
        }
    }

    pub const fn harness_executable(self) -> &'static str {
        match self {
            HostOs::Linux => "spirv_harness",
            HostOs::Windows => "spirv_harness.exe",
        }
    }

    pub const fn harness_runtime_identifier(self) -> &'static str {
        match self {
            HostOs::Linux => "linux-x64",
            HostOs::Windows => "win-x64",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolFormat {
    Elf,
    Pe,
}

impl ToolFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            ToolFormat::Elf => "elf",
            ToolFormat::Pe => "pe",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolKind {
    Tool,
    Harness,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolSource {
    Explicit,
    Managed,
    UpstreamPayload,
    LauncherBundle,
}

impl ToolSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            ToolSource::Explicit => "explicit",
            ToolSource::Managed => "managed",
            ToolSource::UpstreamPayload => "upstream_payload",
            ToolSource::LauncherBundle => "launcher_bundle",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub format: ToolFormat,
    pub verified: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpstreamIdentity {
    Current,
    SupportedOlder,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpstreamPayloadCandidate {
    pub identity: UpstreamIdentity,
    pub version: String,
    pub format: ToolFormat,
    pub verified: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ResolveRequest {
    pub kind: Option<ToolKind>,
    pub host: Option<HostOs>,
    pub explicit: Option<Candidate>,
    pub managed: Option<Candidate>,
    pub upstream_payload: Option<UpstreamPayloadCandidate>,
    pub launcher_bundle: Option<Candidate>,
    pub system_path_present: bool,
    pub proton_fallback_requested: bool,
    pub proton_available: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectedTool {
    pub source: ToolSource,
    pub format: ToolFormat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolResolveError {
    WrongFormat,
    ExplicitInvalid,
    ManagedBundleInvalid,
    UpstreamPayloadInvalid,
    MissingTool,
    LauncherBundleInvalid,
    MissingHarness,
    ProtonFallbackDisabled,
}

impl ToolResolveError {
    pub const fn as_str(self) -> &'static str {
        match self {
            ToolResolveError::WrongFormat => "wrong_format",
            ToolResolveError::ExplicitInvalid => "explicit_invalid",
            ToolResolveError::ManagedBundleInvalid => "managed_bundle_invalid",
            ToolResolveError::UpstreamPayloadInvalid => "upstream_payload_invalid",
            ToolResolveError::MissingTool => "missing_tool",
            ToolResolveError::LauncherBundleInvalid => "launcher_bundle_invalid",
            ToolResolveError::MissingHarness => "missing_harness",
            ToolResolveError::ProtonFallbackDisabled => "proton_fallback_disabled",
        }
    }
}

impl fmt::Display for ToolResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::error::Error for ToolResolveError {}

/// Pure resolution matching the Windows/Linux toolchain fixture rules.
pub fn resolve_tool(request: &ResolveRequest) -> Result<SelectedTool, ToolResolveError> {
    let host = request.host.unwrap_or(HostOs::Linux);
    let expected = host.expected_format();
    let kind = request.kind.unwrap_or(ToolKind::Tool);
    if let Some(explicit) = request.explicit {
        if explicit.format != expected {
            return Err(ToolResolveError::WrongFormat);
        }
        if !explicit.verified {
            return Err(ToolResolveError::ExplicitInvalid);
        }
        return Ok(SelectedTool {
            source: ToolSource::Explicit,
            format: expected,
        });
    }
    if let Some(managed) = request.managed {
        if managed.format != expected || !managed.verified {
            return Err(ToolResolveError::ManagedBundleInvalid);
        }
        return Ok(SelectedTool {
            source: ToolSource::Managed,
            format: expected,
        });
    }
    if kind == ToolKind::Tool {
        if let Some(upstream) = &request.upstream_payload {
            let valid = upstream.identity == UpstreamIdentity::Current
                && upstream.version == UPSTREAM_PACKAGE_VERSION
                && upstream.format == expected
                && upstream.verified;
            if !valid {
                return Err(ToolResolveError::UpstreamPayloadInvalid);
            }
            return Ok(SelectedTool {
                source: ToolSource::UpstreamPayload,
                format: expected,
            });
        }
        let _ = request.system_path_present;
        return Err(ToolResolveError::MissingTool);
    }
    if host == HostOs::Windows && request.proton_fallback_requested {
        let _ = request.proton_available;
        return Err(ToolResolveError::ProtonFallbackDisabled);
    }
    if let Some(bundle) = request.launcher_bundle {
        if bundle.format != expected || !bundle.verified {
            return Err(ToolResolveError::LauncherBundleInvalid);
        }
        return Ok(SelectedTool {
            source: ToolSource::LauncherBundle,
            format: expected,
        });
    }
    Err(ToolResolveError::MissingHarness)
}

pub fn is_hex64(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path)
        .map_err(|error| format!("could not read {}: {error}", path.display()))?;
    Ok(sha256_bytes(&bytes))
}

/// Cached toolchain manifest (`toolchain.json`) written beside a managed tool copy.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolchainManifest {
    pub schema: u32,
    pub target: String,
    pub source: String,
    pub package: ToolchainPackage,
    pub tools: ToolchainTools,
    #[serde(default)]
    pub license_notes: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolchainPackage {
    pub name: String,
    pub version: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolchainTools {
    pub python: ToolEntry,
    pub zig: ToolEntry,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolEntry {
    pub path: String,
    pub version: String,
    pub format: String,
    pub size: u64,
    pub sha256: String,
    #[serde(default)]
    pub required_imports: Vec<String>,
    pub licenses: Vec<String>,
}

impl ToolchainManifest {
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let manifest: Self = serde_json::from_slice(bytes)
            .map_err(|error| format!("invalid toolchain manifest: {error}"))?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.schema != 1 {
            return Err(format!(
                "unsupported toolchain manifest schema {}",
                self.schema
            ));
        }
        if self.target != "win-x64" {
            return Err(format!("toolchain target {:?} is not win-x64", self.target));
        }
        if self.package.name != UPSTREAM_PACKAGE_NAME
            || self.package.version != UPSTREAM_PACKAGE_VERSION
        {
            return Err("toolchain package pin does not name the 0.4.0 payload".into());
        }
        if !is_hex64(&self.package.sha256) {
            return Err("toolchain package sha256 is not 64 hex".into());
        }
        validate_tool_entry("python", &self.tools.python, PYTHON_VERSION)?;
        validate_tool_entry("zig", &self.tools.zig, ZIG_VERSION)?;
        if !self
            .license_notes
            .iter()
            .any(|note| note.contains("MIT") && note.contains("Zig"))
        {
            return Err("toolchain manifest is missing the Zig MIT notice".into());
        }
        if !self.license_notes.iter().any(|note| note.contains("PSF")) {
            return Err("toolchain manifest is missing the Python PSF notice".into());
        }
        Ok(())
    }
}

fn validate_tool_entry(
    name: &str,
    entry: &ToolEntry,
    expected_version: &str,
) -> Result<(), String> {
    if entry.format != "pe" || !entry.path.ends_with(".exe") {
        return Err(format!(
            "{name} must be a PE executable path ending in .exe"
        ));
    }
    if entry.version != expected_version {
        return Err(format!(
            "{name} version {:?} is not {expected_version}",
            entry.version
        ));
    }
    if !is_hex64(&entry.sha256) || entry.size == 0 {
        return Err(format!("{name} needs a 64-hex sha256 and non-zero size"));
    }
    if entry.licenses.is_empty() {
        return Err(format!("{name} needs at least one licence path"));
    }
    Ok(())
}

/// Verify a tool file against a pinned size, SHA-256 and host image format.
pub fn verify_tool_file(
    path: &Path,
    expected_size: u64,
    expected_sha256: &str,
    expected_format: ToolFormat,
) -> Result<ImageIdentity, String> {
    let bytes = std::fs::read(path)
        .map_err(|error| format!("could not read {}: {error}", path.display()))?;
    if bytes.len() as u64 != expected_size {
        return Err(format!(
            "{} size {} does not match pinned size {expected_size}",
            path.display(),
            bytes.len()
        ));
    }
    let actual = sha256_bytes(&bytes);
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        return Err(format!(
            "{} sha256 {actual} does not match pinned {expected_sha256}",
            path.display()
        ));
    }
    match expected_format {
        ToolFormat::Pe => {
            let identity = parse_pe_identity(&bytes)
                .map_err(|error| format!("{} is not a valid PE: {error}", path.display()))?;
            if !identity.is_pe32_plus_x64() {
                return Err(format!(
                    "{} is {} machine {}, expected PE32+ 0x8664",
                    path.display(),
                    identity.format,
                    identity.machine_hex()
                ));
            }
            Ok(ImageIdentity::Pe(identity))
        }
        ToolFormat::Elf => match super::image::image_identity_from_path(path) {
            Ok(identity @ ImageIdentity::Elf { .. }) => Ok(identity),
            Ok(_) => Err(format!("{} is not an ELF image", path.display())),
            Err(error) => Err(format!(
                "{} is not a valid ELF image: {error}",
                path.display()
            )),
        },
    }
}

/// Check a manifest-relative path: no absolute root, drive, backslash, empty/dot/dot-dot segment.
pub fn safe_relative_path(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') || path.contains(':') {
        return false;
    }
    path.split('/')
        .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn verify_relative_file(root: &Path, path: &str, role: &str) -> Result<PathBuf, String> {
    if !safe_relative_path(path) {
        return Err(format!("{role} path {path:?} is not a safe relative path"));
    }
    let full = root.join(path);
    let metadata = std::fs::metadata(&full)
        .map_err(|error| format!("{role} {} is missing: {error}", full.display()))?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(format!("{role} {} is not a non-empty file", full.display()));
    }
    Ok(full)
}

/// A managed tool root verified through its `toolchain.json` manifest.
#[derive(Clone, Debug)]
pub struct VerifiedToolchain {
    pub root: PathBuf,
    pub manifest: ToolchainManifest,
    pub python: PathBuf,
    pub zig: PathBuf,
}

/// Verify a managed tool root (override or `%LOCALAPPDATA%` cache). The manifest lists the exact
/// tool and licence files; every tool file must match its PE format, size and SHA-256, every
/// licence path must exist, and a pinned upstream payload must match the recorded Python/Zig
/// pins. A corrupt or wrong-format candidate fails closed instead of falling back.
pub fn verify_managed_toolchain(root: &Path) -> Result<VerifiedToolchain, String> {
    let manifest_path = root.join("toolchain.json");
    let bytes = std::fs::read(&manifest_path)
        .map_err(|error| format!("could not read {}: {error}", manifest_path.display()))?;
    let manifest = ToolchainManifest::parse(&bytes)?;
    if manifest.source == "pinned-upstream-payload" {
        if !manifest
            .package
            .sha256
            .eq_ignore_ascii_case(UPSTREAM_PACKAGE_SHA256)
        {
            return Err(
                "toolchain manifest package hash does not match the pinned 0.4.0 payload".into(),
            );
        }
        if manifest.tools.python.sha256 != PYTHON_SHA256
            || manifest.tools.python.size != PYTHON_SIZE
        {
            return Err("python does not match the pinned 0.4.0 payload identity".into());
        }
        if manifest.tools.zig.sha256 != ZIG_SHA256 || manifest.tools.zig.size != ZIG_SIZE {
            return Err("zig does not match the pinned 0.4.0 payload identity".into());
        }
    }
    let verify_entry = |name: &str, entry: &ToolEntry| -> Result<PathBuf, String> {
        let file = verify_relative_file(root, &entry.path, &format!("{name} tool"))?;
        verify_tool_file(&file, entry.size, &entry.sha256, ToolFormat::Pe)?;
        for license in &entry.licenses {
            verify_relative_file(root, license, &format!("{name} licence"))?;
        }
        Ok(file)
    };
    let python = verify_entry("python", &manifest.tools.python)?;
    let zig = verify_entry("zig", &manifest.tools.zig)?;
    Ok(VerifiedToolchain {
        root: root.to_path_buf(),
        manifest,
        python,
        zig,
    })
}

/// Verify an installed win-x64 shader-harness directory against its own manifest.
pub fn verify_harness_directory(directory: &Path) -> Result<PathBuf, String> {
    let manifest_path = directory.join("manifest.json");
    let bytes = std::fs::read(&manifest_path)
        .map_err(|error| format!("could not read {}: {error}", manifest_path.display()))?;
    let manifest = HarnessManifestView::parse(&bytes)?;
    manifest.verify_directory(directory, HostOs::Windows)?;
    Ok(directory.join(manifest.executable))
}

/// Host-aware shader-harness manifest. The launcher bundle and managed cache use this shape on
/// both hosts; `source_digest` stays cross-platform identical.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HarnessManifestView {
    pub schema: u32,
    pub contract: u32,
    pub version: String,
    pub source_digest: String,
    #[serde(default)]
    pub sdk: Option<String>,
    #[serde(default)]
    pub build_profile: Option<String>,
    #[serde(default)]
    pub framework: Option<String>,
    pub runtime_identifier: String,
    #[serde(default)]
    pub ryubing_commit: Option<String>,
    pub executable: String,
    pub executable_sha256: String,
    pub files: Vec<HarnessFileEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HarnessFileEntry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

impl HarnessManifestView {
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        serde_json::from_slice(bytes).map_err(|error| format!("invalid harness manifest: {error}"))
    }

    pub fn validate_for_host(&self, host: HostOs) -> Result<(), String> {
        if self.schema != 1 || self.contract != 1 {
            return Err("harness schema/contract must be 1".into());
        }
        if self.version != HARNESS_VERSION {
            return Err(format!(
                "harness version {:?} is not {HARNESS_VERSION}",
                self.version
            ));
        }
        if !is_hex64(&self.source_digest) {
            return Err("harness source_digest must be 64 hex".into());
        }
        if self.runtime_identifier != host.harness_runtime_identifier() {
            return Err(format!(
                "harness runtime_identifier {:?} is not {}",
                self.runtime_identifier,
                host.harness_runtime_identifier()
            ));
        }
        if self.executable != host.harness_executable() {
            return Err(format!(
                "harness executable {:?} is not {}",
                self.executable,
                host.harness_executable()
            ));
        }
        if !is_hex64(&self.executable_sha256) {
            return Err("harness executable_sha256 must be 64 hex".into());
        }
        if self.files.is_empty() {
            return Err("harness manifest has no files".into());
        }
        let mut seen = BTreeSet::new();
        for file in &self.files {
            if file.path.is_empty()
                || file.path.starts_with('/')
                || file.path.contains('\\')
                || file
                    .path
                    .split('/')
                    .any(|part| part.is_empty() || part == "." || part == "..")
            {
                return Err(format!("unsafe harness file path {:?}", file.path));
            }
            if !seen.insert(file.path.clone()) {
                return Err(format!("duplicate harness file {:?}", file.path));
            }
            if file.path.to_ascii_lowercase().ends_with(".pdb") {
                return Err(format!(
                    "harness manifest must not ship PDB {:?}",
                    file.path
                ));
            }
            if file.size == 0 || !is_hex64(&file.sha256) {
                return Err(format!("invalid harness file entry {:?}", file.path));
            }
        }
        let executable = self
            .files
            .iter()
            .find(|entry| entry.path == self.executable)
            .ok_or_else(|| "harness manifest does not list its own executable".to_string())?;
        if executable.sha256 != self.executable_sha256 {
            return Err("harness executable hash does not match its file entry".into());
        }
        Ok(())
    }

    /// Verify every listed file exists with the recorded size and SHA-256, and that the executable
    /// has the host image format.
    pub fn verify_directory(&self, directory: &Path, host: HostOs) -> Result<(), String> {
        self.validate_for_host(host)?;
        for file in &self.files {
            let path = directory.join(&file.path);
            let bytes = std::fs::read(&path)
                .map_err(|error| format!("could not read {}: {error}", path.display()))?;
            if bytes.len() as u64 != file.size {
                return Err(format!(
                    "{} size {} does not match manifest {}",
                    path.display(),
                    bytes.len(),
                    file.size
                ));
            }
            let actual = sha256_bytes(&bytes);
            if !actual.eq_ignore_ascii_case(&file.sha256) {
                return Err(format!(
                    "{} sha256 {actual} does not match manifest {}",
                    path.display(),
                    file.sha256
                ));
            }
        }
        let executable = directory.join(&self.executable);
        let identity = SystemHostFs
            .image_identity(&executable)
            .map_err(|error| error.to_string())?;
        match (host.expected_format(), identity) {
            (ToolFormat::Pe, ImageIdentity::Pe(pe)) if pe.is_pe32_plus_x64() => Ok(()),
            (ToolFormat::Elf, ImageIdentity::Elf { .. }) => Ok(()),
            _ => Err(format!(
                "{} is not the expected {} executable format",
                executable.display(),
                host.expected_format().as_str()
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_explicit_elf_is_rejected_before_fallback() {
        let request = ResolveRequest {
            kind: Some(ToolKind::Tool),
            host: Some(HostOs::Windows),
            explicit: Some(Candidate {
                format: ToolFormat::Elf,
                verified: true,
            }),
            managed: Some(Candidate {
                format: ToolFormat::Pe,
                verified: true,
            }),
            ..ResolveRequest::default()
        };
        assert_eq!(resolve_tool(&request), Err(ToolResolveError::WrongFormat));
    }

    #[test]
    fn windows_no_path_fallback() {
        let request = ResolveRequest {
            kind: Some(ToolKind::Tool),
            host: Some(HostOs::Windows),
            system_path_present: true,
            ..ResolveRequest::default()
        };
        assert_eq!(resolve_tool(&request), Err(ToolResolveError::MissingTool));
    }

    #[test]
    fn windows_harness_proton_fallback_is_disabled() {
        let request = ResolveRequest {
            kind: Some(ToolKind::Harness),
            host: Some(HostOs::Windows),
            proton_fallback_requested: true,
            proton_available: true,
            ..ResolveRequest::default()
        };
        assert_eq!(
            resolve_tool(&request),
            Err(ToolResolveError::ProtonFallbackDisabled)
        );
    }
}
