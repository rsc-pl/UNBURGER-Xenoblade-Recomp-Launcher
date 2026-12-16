// SPDX-License-Identifier: GPL-3.0-or-later
//! Manifest shapes and validation for the Windows-native target and portable package.
//!
//! The install manifest is target-isolated under `build/native-windows/`; the package manifest
//! records the launcher executable, shader-harness bundle, runtime DLL/import-library/map
//! identities and notices. Every validator rejects private paths, PDBs and bundled NVIDIA/AMD
//! binaries.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::fs::{HostFs, SystemHostFs};
use super::image::{ImageIdentity, PeIdentity};
use super::toolchain::{is_hex64, safe_relative_path, sha256_file, HarnessManifestView, HostOs};
use crate::version::LAUNCHER_PRODUCT_VERSION;

pub const NATIVE_WINDOWS_TARGET: &str = "native-windows";
pub const NATIVE_WINDOWS_MANIFEST_REL: &str = "build/native-windows/install-manifest.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WindowsInstallManifest {
    pub version: u64,
    pub target: String,
    pub game: String,
    pub lift: LiftSection,
    pub link: String,
    pub abi: AbiSection,
    pub cpu: String,
    pub stub: String,
    pub closure: String,
    pub runtime: RuntimeSection,
    pub artifact: ArtifactSection,
    #[serde(default)]
    pub lift_reused_from: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiftSection {
    pub tool: String,
    pub modules: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AbiSection {
    pub source: String,
    pub version: u64,
    #[serde(rename = "kAbiVersion")]
    pub k_abi_version: u64,
    pub headers: BTreeMap<String, String>,
    pub count: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeSection {
    pub dll: RuntimeDll,
    pub import_lib: RuntimeImportLib,
    #[serde(default)]
    pub map: Option<RuntimeMap>,
    pub abi_version: u64,
    pub runtime_dlls: Vec<String>,
    pub exports: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeDll {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub machine: String,
    pub format: String,
    pub exports_sha256: String,
    #[serde(default)]
    pub build_stamp: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeImportLib {
    pub path: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeMap {
    pub path: String,
    pub sha256: String,
    pub sanitized: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArtifactSection {
    pub path: String,
    pub format: String,
    pub machine: String,
    pub subsystem: String,
    pub high_entropy_va: bool,
    pub size: u64,
    pub sha256: String,
}

/// Report the first Windows CRT runtime DLL imported by a PE image. Runtime DLLs and the boot
/// executable use the static CRT; a dynamic import is a release blocker rather than a supported
/// prerequisite unless the policy records an explicit exception.
pub fn forbidden_crt_import(identity: &PeIdentity) -> Option<String> {
    for import in &identity.imports {
        let dll = import
            .split('!')
            .next()
            .unwrap_or(import)
            .to_ascii_lowercase();
        let forbidden = dll.starts_with("vcruntime")
            || dll.starts_with("msvcp")
            || dll.starts_with("msvcr")
            || dll == "ucrtbase.dll"
            || dll.starts_with("api-ms-win-crt-");
        if forbidden {
            return Some(import.clone());
        }
    }
    None
}

fn verify_manifest_file(
    root: &Path,
    relative: &str,
    role: &str,
) -> Result<std::path::PathBuf, String> {
    if !safe_relative_path(relative) {
        return Err(format!(
            "{role} path {relative:?} is not a safe relative path"
        ));
    }
    let path = root.join(relative);
    if !path.is_file() {
        return Err(format!("{role} {} is missing", path.display()));
    }
    Ok(path)
}

fn verify_sha(root: &Path, relative: &str, expected: &str, role: &str) -> Result<(), String> {
    let path = verify_manifest_file(root, relative, role)?;
    let actual = sha256_file(&path)?;
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(format!(
            "{role} {} sha256 {actual} does not match manifest {expected}",
            path.display()
        ));
    }
    Ok(())
}

fn pe_from_file(root: &Path, relative: &str, role: &str) -> Result<PeIdentity, String> {
    let path = verify_manifest_file(root, relative, role)?;
    match SystemHostFs
        .image_identity(&path)
        .map_err(|error| error.to_string())?
    {
        ImageIdentity::Pe(identity) => Ok(identity),
        ImageIdentity::Elf { .. } => Err(format!("{role} {} is ELF, not PE", path.display())),
    }
}

pub fn manifest_text_has_forbidden_fragment(text: &str) -> Option<&'static str> {
    let lowered = text.to_ascii_lowercase();
    let local = format!("{}{}", ".", "local");
    let home = format!("{}{}{}", "/", "home", "/");
    let user_root = format!("{}{}{}", "c:", "\\", "users\\");
    let launcher_json = format!(
        "{}{}{}",
        "appdata\\roaming\\xenoblade-launcher\\", "launcher", ".json"
    );
    let pdb = format!("{}{}", ".", "pdb");
    let dlss = format!("{}{}", "nvngx_", "dlss.dll");
    let fragments = [
        (format!("{local}/"), "private-layout"),
        (format!("{local}\\"), "private-layout"),
        (home, "private-layout"),
        (user_root, "private-layout"),
        (launcher_json, "private-layout"),
        (pdb, "pdb"),
        (dlss, "bundled-dlss"),
    ];
    fragments
        .into_iter()
        .find(|(needle, _)| lowered.contains(needle))
        .map(|(_, label)| label)
}

fn hex64_field(name: &str, value: &str) -> Result<(), String> {
    if !is_hex64(value) {
        return Err(format!("{name} must be 64 hex characters"));
    }
    Ok(())
}

impl WindowsInstallManifest {
    pub fn validate(&self) -> Result<(), String> {
        if self.version != 1 {
            return Err("install manifest version must be 1".into());
        }
        if self.target != NATIVE_WINDOWS_TARGET {
            return Err("install manifest target must be native-windows".into());
        }
        if !["xb2", "xb3", "xb1", "xbx"].contains(&self.game.as_str()) {
            return Err(format!("unknown install manifest game {:?}", self.game));
        }
        hex64_field("lift.tool", &self.lift.tool)?;
        if self.lift.modules.is_empty() {
            return Err("lift.modules must not be empty".into());
        }
        for (module, hash) in &self.lift.modules {
            hex64_field(&format!("lift.modules.{module}"), hash)?;
        }
        if self.game == "xb2" {
            let expected = [
                "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
            ];
            if self.lift.modules.len() != expected.len()
                || !expected
                    .iter()
                    .all(|name| self.lift.modules.contains_key(*name))
            {
                return Err("XB2 manifest needs seven lift modules".into());
            }
        }
        hex64_field("link", &self.link)?;
        if self.abi.version != self.abi.k_abi_version {
            return Err("ABI versions must agree".into());
        }
        hex64_field("abi.sha256", &self.abi.sha256)?;
        if self.abi.count != self.abi.headers.len() as u64 {
            return Err("abi.count does not match the header map".into());
        }
        for (header, hash) in &self.abi.headers {
            hex64_field(&format!("abi.headers.{header}"), hash)?;
        }
        if self.cpu.trim().is_empty() {
            return Err("cpu baseline must not be empty".into());
        }
        hex64_field("stub", &self.stub)?;
        hex64_field("closure", &self.closure)?;
        let dll = &self.runtime.dll;
        if !dll.path.ends_with(".dll") {
            return Err("runtime dll path must end .dll".into());
        }
        if dll.format != "PE32+" || dll.machine != "0x8664" {
            return Err("runtime dll must be PE32+ x64".into());
        }
        hex64_field("runtime.dll.sha256", &dll.sha256)?;
        if dll.size == 0 {
            return Err("runtime dll size must be positive".into());
        }
        hex64_field("runtime.dll.exports_sha256", &dll.exports_sha256)?;
        hex64_field("runtime.import_lib.sha256", &self.runtime.import_lib.sha256)?;
        match &self.runtime.map {
            Some(map) => {
                if !map.sanitized {
                    return Err("runtime map must be marked sanitized".into());
                }
                hex64_field("runtime.map.sha256", &map.sha256)?;
            }
            None => return Err("runtime map identity is required".into()),
        }
        let dll_basename = Path::new(&dll.path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&dll.path);
        if !self
            .runtime
            .runtime_dlls
            .iter()
            .any(|entry| entry == &dll.path || entry == dll_basename)
        {
            return Err("runtime_dlls must include the runtime dll basename".into());
        }
        let prefix = match self.game.as_str() {
            "xb2" => "xc2",
            "xb3" => "xc3",
            "xb1" => "xc1",
            "xbx" => "xcx",
            _ => unreachable!(),
        };
        for required in [
            format!("{prefix}_rt_set_modules"),
            format!("{prefix}_rt_main"),
            format!("{prefix}_rt_build_stamp"),
        ] {
            if !self.runtime.exports.iter().any(|name| name == &required) {
                return Err(format!("C ABI export {required} missing"));
            }
        }
        let artifact = &self.artifact;
        if artifact.format != "PE32+" || artifact.machine != "0x8664" {
            return Err("artifact must be PE32+ x64".into());
        }
        if artifact.high_entropy_va {
            return Err("artifact must clear HIGH_ENTROPY_VA".into());
        }
        if artifact.subsystem != "console" && artifact.subsystem != "windows" {
            return Err("artifact subsystem must be console or windows".into());
        }
        hex64_field("artifact.sha256", &artifact.sha256)?;
        if artifact.size == 0 {
            return Err("artifact size must be positive".into());
        }
        let text = serde_json::to_string(self).map_err(|error| error.to_string())?;
        if let Some(needle) = manifest_text_has_forbidden_fragment(&text) {
            return Err(format!("manifest contains forbidden fragment {needle:?}"));
        }
        Ok(())
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let manifest: Self = serde_json::from_slice(bytes)
            .map_err(|error| format!("invalid install manifest: {error}"))?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Readiness predicate: the executable is a PE32+ x86-64 artifact matching the manifest,
    /// and the runtime DLL and import library match their recorded identities on disk.
    pub fn verify_on_disk(&self, install_root: &Path) -> Result<(), String> {
        self.validate()?;
        if !safe_relative_path(&self.artifact.path) {
            return Err(format!(
                "artifact path {:?} is not a safe relative path",
                self.artifact.path
            ));
        }
        let executable = install_root.join(&self.artifact.path);
        let bytes = std::fs::read(&executable)
            .map_err(|error| format!("could not read {}: {error}", executable.display()))?;
        if bytes.len() as u64 != self.artifact.size {
            return Err(format!(
                "{} size {} does not match manifest {}",
                executable.display(),
                bytes.len(),
                self.artifact.size
            ));
        }
        let actual = crate::platform::toolchain::sha256_bytes(&bytes);
        if !actual.eq_ignore_ascii_case(&self.artifact.sha256) {
            return Err(format!(
                "{} sha256 {actual} does not match manifest {}",
                executable.display(),
                self.artifact.sha256
            ));
        }
        let identity = SystemHostFs
            .pe_identity(&executable)
            .map_err(|error| error.to_string())?;
        if !identity.is_pe32_plus_x64() {
            return Err(format!("{} is not PE32+ x86-64", executable.display()));
        }
        if identity.high_entropy_va {
            return Err(format!(
                "{} still sets HIGH_ENTROPY_VA",
                executable.display()
            ));
        }
        let expected_subsystem = match self.artifact.subsystem.as_str() {
            "console" => 3,
            "windows" => 2,
            other => return Err(format!("unknown artifact subsystem {other:?}")),
        };
        if identity.subsystem != expected_subsystem {
            return Err(format!(
                "{} subsystem {} does not match manifest {}",
                executable.display(),
                identity.subsystem,
                self.artifact.subsystem
            ));
        }
        if let Some(import) = forbidden_crt_import(&identity) {
            return Err(format!(
                "{} imports dynamic CRT {import}",
                executable.display()
            ));
        }
        if !safe_relative_path(&self.runtime.dll.path) {
            return Err(format!(
                "runtime dll path {:?} is not a safe relative path",
                self.runtime.dll.path
            ));
        }
        let dll_path = install_root.join(&self.runtime.dll.path);
        let dll_bytes = std::fs::read(&dll_path)
            .map_err(|error| format!("could not read {}: {error}", dll_path.display()))?;
        if dll_bytes.len() as u64 != self.runtime.dll.size {
            return Err(format!(
                "{} size does not match manifest",
                dll_path.display()
            ));
        }
        let dll_sha = crate::platform::toolchain::sha256_bytes(&dll_bytes);
        if !dll_sha.eq_ignore_ascii_case(&self.runtime.dll.sha256) {
            return Err(format!(
                "{} sha256 does not match manifest",
                dll_path.display()
            ));
        }
        let dll_identity = SystemHostFs
            .pe_identity(&dll_path)
            .map_err(|error| error.to_string())?;
        if !dll_identity.is_pe32_plus_x64() || !dll_identity.is_dll {
            return Err(format!("{} is not a PE32+ x64 DLL", dll_path.display()));
        }
        if dll_identity.high_entropy_va {
            return Err(format!("{} still sets HIGH_ENTROPY_VA", dll_path.display()));
        }
        if let Some(import) = forbidden_crt_import(&dll_identity) {
            return Err(format!(
                "{} imports dynamic CRT {import}",
                dll_path.display()
            ));
        }
        if !safe_relative_path(&self.runtime.import_lib.path) {
            return Err(format!(
                "runtime import_lib path {:?} is not a safe relative path",
                self.runtime.import_lib.path
            ));
        }
        let lib_path = install_root.join(&self.runtime.import_lib.path);
        let lib_sha = sha256_file(&lib_path)?;
        if !lib_sha.eq_ignore_ascii_case(&self.runtime.import_lib.sha256) {
            return Err(format!(
                "{} sha256 does not match manifest",
                lib_path.display()
            ));
        }
        if let Some(map) = &self.runtime.map {
            verify_sha(install_root, &map.path, &map.sha256, "runtime map")?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WindowsPackageManifest {
    pub schema: u32,
    pub version: String,
    pub platform: String,
    pub launcher: PackageLauncher,
    pub shader_harness: PackageHarness,
    pub runtime_sources: PackageRuntimeSources,
    pub windows_runtime: PackageWindowsRuntime,
    pub notices: PackageNotices,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackageLauncher {
    pub path: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackageHarness {
    pub version: String,
    pub contract: u32,
    pub archive: String,
    pub archive_sha256: String,
    pub manifest: String,
    pub manifest_sha256: String,
    pub source_digest: String,
    pub runtime_identifier: String,
    pub executable: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackageRuntimeSources {
    pub path: String,
    pub digest: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackageWindowsRuntime {
    pub abi_version: u64,
    pub titles: BTreeMap<String, PackageRuntimeTitle>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackageRuntimeTitle {
    pub dll: String,
    pub import_lib: String,
    pub map: String,
    pub dll_sha256: String,
    pub import_lib_sha256: String,
    pub map_sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackageNotices {
    pub license: NoticedPath,
    pub third_party: NoticedPath,
    pub shader_harness_licenses: NoticedDigest,
    pub runtime_native: RuntimeNativeNotices,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NoticedPath {
    pub path: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NoticedDigest {
    pub path: String,
    pub digest: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeNativeNotices {
    pub license: String,
    pub third_party: String,
    pub codec_notices: String,
}

impl WindowsPackageManifest {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema != 1 {
            return Err("package manifest schema must be 1".into());
        }
        if self.version != LAUNCHER_PRODUCT_VERSION {
            return Err(format!(
                "package manifest version {:?} is not {LAUNCHER_PRODUCT_VERSION}",
                self.version
            ));
        }
        if self.version.split('.').count() != 4
            || self
                .version
                .split('.')
                .any(|part| part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err("package version must be four numeric components".into());
        }
        if self.platform != "windows-x86_64" {
            return Err("package platform must be windows-x86_64".into());
        }
        if self.launcher.path != "xenoblade-launcher.exe" {
            return Err("launcher path must be xenoblade-launcher.exe".into());
        }
        hex64_field("launcher.sha256", &self.launcher.sha256)?;
        let harness = &self.shader_harness;
        if harness.runtime_identifier != "win-x64" || harness.executable != "spirv_harness.exe" {
            return Err("package harness target fields must be win-x64 spirv_harness.exe".into());
        }
        if harness.version != "0.3.6-p18" || harness.contract != 1 {
            return Err("package harness version/contract mismatch".into());
        }
        if harness.archive != "share/shader-harness/spirv-harness-win-x64-0.3.6-p18.zip" {
            return Err("package harness archive path mismatch".into());
        }
        if harness.manifest != "share/shader-harness/manifest.json" {
            return Err("package harness manifest path mismatch".into());
        }
        hex64_field("shader_harness.source_digest", &harness.source_digest)?;
        hex64_field("shader_harness.archive_sha256", &harness.archive_sha256)?;
        hex64_field("shader_harness.manifest_sha256", &harness.manifest_sha256)?;
        if self.runtime_sources.path != "share/runtime-native" {
            return Err("runtime source closure path mismatch".into());
        }
        hex64_field("runtime_sources.digest", &self.runtime_sources.digest)?;
        if self.windows_runtime.abi_version != 3 {
            return Err("windows runtime abi_version must be 3".into());
        }
        let expected_titles = ["xc2", "xc3", "xc1", "xcx"];
        if self.windows_runtime.titles.len() != expected_titles.len()
            || !expected_titles
                .iter()
                .all(|title| self.windows_runtime.titles.contains_key(*title))
        {
            return Err("windows runtime needs all four titles".into());
        }
        for (title, entry) in &self.windows_runtime.titles {
            if entry.dll != format!("share/windows-runtime/{title}_rt.dll") {
                return Err(format!("{title} dll path mismatch"));
            }
            if entry.import_lib != format!("share/windows-runtime/{title}_rt.lib") {
                return Err(format!("{title} import lib path mismatch"));
            }
            if entry.map != format!("share/windows-runtime/{title}_rt.map") {
                return Err(format!("{title} map path mismatch"));
            }
            hex64_field(&format!("{title}.dll_sha256"), &entry.dll_sha256)?;
            hex64_field(
                &format!("{title}.import_lib_sha256"),
                &entry.import_lib_sha256,
            )?;
            hex64_field(&format!("{title}.map_sha256"), &entry.map_sha256)?;
        }
        if self.notices.license.path != "licenses/LICENSE" {
            return Err("root licence path mismatch".into());
        }
        if self.notices.third_party.path != "licenses/THIRD_PARTY_NOTICES.md" {
            return Err("root notices path mismatch".into());
        }
        if self.notices.shader_harness_licenses.path != "licenses/shader-harness" {
            return Err("harness licence path mismatch".into());
        }
        if self.notices.runtime_native.license != "licenses/runtime-native/LICENSE"
            || self.notices.runtime_native.third_party
                != "licenses/runtime-native/THIRD_PARTY_NOTICES.md"
            || self.notices.runtime_native.codec_notices != "licenses/runtime-native/CODECS_NOTE.md"
        {
            return Err("runtime-native notice paths mismatch".into());
        }
        hex64_field("notices.license.sha256", &self.notices.license.sha256)?;
        hex64_field(
            "notices.third_party.sha256",
            &self.notices.third_party.sha256,
        )?;
        hex64_field(
            "notices.shader_harness_licenses.digest",
            &self.notices.shader_harness_licenses.digest,
        )?;
        let text = serde_json::to_string(self).map_err(|error| error.to_string())?;
        if let Some(needle) = manifest_text_has_forbidden_fragment(&text) {
            return Err(format!("manifest contains forbidden fragment {needle:?}"));
        }
        Ok(())
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let manifest: Self = serde_json::from_slice(bytes)
            .map_err(|error| format!("invalid package manifest: {error}"))?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Verify every file the package manifest names in an extracted portable folder: launcher
    /// PE and hash, shader-harness archive/manifest identities, runtime DLL/import-library/map
    /// hashes and PE flags, runtime source closure directory, and notice files.
    pub fn verify_on_disk(&self, root: &Path) -> Result<(), String> {
        self.validate()?;
        if !safe_relative_path(&self.launcher.path) {
            return Err("launcher path is not a safe relative path".into());
        }
        let launcher = pe_from_file(root, &self.launcher.path, "launcher")?;
        if !launcher.is_pe32_plus_x64() {
            return Err("launcher is not PE32+ x86-64".into());
        }
        if let Some(import) = forbidden_crt_import(&launcher) {
            return Err(format!("launcher imports dynamic CRT {import}"));
        }
        verify_sha(root, &self.launcher.path, &self.launcher.sha256, "launcher")?;
        verify_sha(
            root,
            &self.shader_harness.archive,
            &self.shader_harness.archive_sha256,
            "shader harness archive",
        )?;
        let harness_manifest_path = verify_manifest_file(
            root,
            &self.shader_harness.manifest,
            "shader harness manifest",
        )?;
        let harness_manifest_sha = sha256_file(&harness_manifest_path)?;
        if !harness_manifest_sha.eq_ignore_ascii_case(&self.shader_harness.manifest_sha256) {
            return Err(format!(
                "shader harness manifest sha256 {harness_manifest_sha} does not match package manifest {}",
                self.shader_harness.manifest_sha256
            ));
        }
        let bytes = std::fs::read(&harness_manifest_path).map_err(|error| {
            format!(
                "could not read {}: {error}",
                harness_manifest_path.display()
            )
        })?;
        let harness = HarnessManifestView::parse(&bytes)?;
        harness.validate_for_host(HostOs::Windows)?;
        if harness.version != self.shader_harness.version
            || harness.contract != self.shader_harness.contract
            || harness.source_digest != self.shader_harness.source_digest
        {
            return Err("shader harness manifest identity does not match package manifest".into());
        }
        if !safe_relative_path(&self.runtime_sources.path) {
            return Err("runtime source closure path is not safe".into());
        }
        let runtime_sources = root.join(&self.runtime_sources.path);
        if !runtime_sources.is_dir() {
            return Err(format!(
                "runtime source closure {} is missing",
                runtime_sources.display()
            ));
        }
        for (title, entry) in &self.windows_runtime.titles {
            verify_sha(
                root,
                &entry.dll,
                &entry.dll_sha256,
                &format!("{title} runtime dll"),
            )?;
            verify_sha(
                root,
                &entry.import_lib,
                &entry.import_lib_sha256,
                &format!("{title} import library"),
            )?;
            verify_sha(
                root,
                &entry.map,
                &entry.map_sha256,
                &format!("{title} runtime map"),
            )?;
            let dll = pe_from_file(root, &entry.dll, &format!("{title} runtime dll"))?;
            if !dll.is_pe32_plus_x64() || !dll.is_dll {
                return Err(format!("{title} runtime DLL is not PE32+ x86-64 DLL"));
            }
            if dll.high_entropy_va {
                return Err(format!("{title} runtime DLL sets HIGH_ENTROPY_VA"));
            }
            if let Some(import) = forbidden_crt_import(&dll) {
                return Err(format!("{title} runtime DLL imports dynamic CRT {import}"));
            }
        }
        verify_sha(
            root,
            &self.notices.license.path,
            &self.notices.license.sha256,
            "licence notice",
        )?;
        verify_sha(
            root,
            &self.notices.third_party.path,
            &self.notices.third_party.sha256,
            "third-party notice",
        )?;
        if !safe_relative_path(&self.notices.shader_harness_licenses.path)
            || !root
                .join(&self.notices.shader_harness_licenses.path)
                .is_dir()
        {
            return Err("shader-harness licence directory is missing".into());
        }
        for (role, path) in [
            (
                "runtime-native licence",
                &self.notices.runtime_native.license,
            ),
            (
                "runtime-native third-party notice",
                &self.notices.runtime_native.third_party,
            ),
            (
                "runtime-native codec notice",
                &self.notices.runtime_native.codec_notices,
            ),
        ] {
            verify_manifest_file(root, path, role)?;
        }
        Ok(())
    }
}

/// Result of looking for a portable launcher package in a folder. A development checkout or an
/// unmanaged folder is reported as manual replacement instead of being treated as a package.
#[derive(Clone, Debug)]
pub enum PortablePackageState {
    Portable(Box<WindowsPackageManifest>),
    ManualReplaceRequired(String),
}

impl PortablePackageState {
    pub fn is_portable(&self) -> bool {
        matches!(self, PortablePackageState::Portable(_))
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            PortablePackageState::Portable(_) => None,
            PortablePackageState::ManualReplaceRequired(reason) => Some(reason),
        }
    }
}

pub fn discover_portable_package(root: &Path) -> PortablePackageState {
    let manifest_path = root.join("manifest.json");
    let bytes = match std::fs::read(&manifest_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return PortablePackageState::ManualReplaceRequired(format!(
                "no package manifest at {}: {error}",
                manifest_path.display()
            ))
        }
    };
    let manifest = match WindowsPackageManifest::parse(&bytes) {
        Ok(manifest) => manifest,
        Err(error) => return PortablePackageState::ManualReplaceRequired(error),
    };
    if let Err(error) = manifest.verify_on_disk(root) {
        return PortablePackageState::ManualReplaceRequired(error);
    }
    PortablePackageState::Portable(Box::new(manifest))
}
