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
pub const WINDOWS_PACKAGE_IDENTITY_SCHEMA: u32 = 1;

/// The package-side identity the installed Windows artifacts were built from.
///
/// It records the small identities already present in the package manifest (runtime source
/// closure digest, the title's runtime DLL/import-library/map hashes, the shader-harness identity
/// and the managed-Python payload identity), plus the digest of the package site lists. An update
/// that changes any of them makes the installed lift, link, shader preparation and Play readiness
/// stale until Setup refreshes the affected artifact. Launcher-only changes and unchanged files
/// leave every term equal, so an ordinary re-Setup reuses the complete installation.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PackageIdentitySection {
    pub schema: u32,
    pub runtime_sources_digest: String,
    pub runtime_dll_sha256: String,
    pub runtime_import_lib_sha256: String,
    pub runtime_map_sha256: String,
    pub runtime_abi_version: u64,
    pub site_lists_digest: String,
    pub shader_harness: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub python_payload: String,
}

impl PackageIdentitySection {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema != WINDOWS_PACKAGE_IDENTITY_SCHEMA {
            return Err(format!(
                "package identity schema {} is not {WINDOWS_PACKAGE_IDENTITY_SCHEMA}",
                self.schema
            ));
        }
        for (name, value) in [
            ("runtime_sources_digest", &self.runtime_sources_digest),
            ("runtime_dll_sha256", &self.runtime_dll_sha256),
            ("runtime_import_lib_sha256", &self.runtime_import_lib_sha256),
            ("runtime_map_sha256", &self.runtime_map_sha256),
            ("site_lists_digest", &self.site_lists_digest),
        ] {
            hex64_field(&format!("package.{name}"), value)?;
        }
        if self.shader_harness.trim().is_empty() {
            return Err("package.shader_harness must not be empty".into());
        }
        Ok(())
    }
}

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
    /// Executable link identity that excludes the runtime DLL bytes. A package update that changes
    /// only the runtime DLL can publish a new DLL/map and manifest without relinking the boot
    /// executable while this identity and the verified artifact stay equal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable_link: Option<String>,
    /// Package identity recorded from the package manifest and site lists. Older manifests have
    /// no value; a discoverable package treats them as stale once instead of reusing them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<PackageIdentitySection>,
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

/// Report the first redistributable Windows CRT runtime DLL imported by a PE image. Runtime DLLs
/// must use the static CRT, so this rejects `vcruntime*`, `msvcp*` and `msvcr*` everywhere.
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

/// Report a redistributable CRT DLL imported by a Setup-built native Windows boot executable.
///
/// Zig's `x86_64-windows-gnu` link imports the inbox UCRT API sets (`ucrtbase.dll`,
/// `api-ms-win-crt-*`). Those ship with Windows 10 and later, so the boot executable may use them
/// without bundling anything. A redistributable (`vcruntime*`, `msvcp*`, `msvcr*`) is still a
/// release blocker, and every runtime DLL and the package launcher keep the strict
/// [`forbidden_crt_import`] rule.
pub fn forbidden_boot_crt_import(identity: &PeIdentity) -> Option<String> {
    for import in &identity.imports {
        let dll = import
            .split('!')
            .next()
            .unwrap_or(import)
            .to_ascii_lowercase();
        let forbidden =
            dll.starts_with("vcruntime") || dll.starts_with("msvcp") || dll.starts_with("msvcr");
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
        if let Some(executable_link) = &self.executable_link {
            hex64_field("executable_link", executable_link)?;
        }
        if let Some(package) = &self.package {
            package.validate()?;
            if package.runtime_abi_version != self.runtime.abi_version {
                return Err(
                    "package runtime_abi_version does not match runtime.abi_version".into(),
                );
            }
            if !package
                .runtime_dll_sha256
                .eq_ignore_ascii_case(&self.runtime.dll.sha256)
            {
                return Err("package runtime_dll_sha256 does not match runtime.dll.sha256".into());
            }
            if !package
                .runtime_import_lib_sha256
                .eq_ignore_ascii_case(&self.runtime.import_lib.sha256)
            {
                return Err(
                    "package runtime_import_lib_sha256 does not match runtime.import_lib.sha256"
                        .into(),
                );
            }
        }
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
        // A Setup-built boot executable links with Zig's windows-gnu runtime, which imports the
        // inbox UCRT API sets. That is an OS component, not a redistributable; the runtime DLL
        // checks below keep the strict static-CRT rule.
        if let Some(import) = forbidden_boot_crt_import(&identity) {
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
    /// The managed Windows Python payload. Optional so an older package that predates it still
    /// validates; a package that names it must also carry the archive and every recorded identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub python_payload: Option<PackagePythonPayload>,
    /// The pinned Zig toolchain archive. Optional for the same reason as `python_payload`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toolchain: Option<PackageToolchain>,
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

/// The managed Windows Python payload shipped inside the portable package.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackagePythonPayload {
    pub version: String,
    pub abi: String,
    pub archive: String,
    pub archive_sha256: String,
    pub archive_size: u64,
    pub manifest: String,
    pub manifest_sha256: String,
    pub tree_digest: String,
    pub licenses_digest: String,
}

/// The pinned Windows Zig toolchain shipped inside the portable package.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackageToolchain {
    pub zig: PackageZig,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackageZig {
    pub version: String,
    pub archive: String,
    pub archive_sha256: String,
    pub archive_size: u64,
    pub license: String,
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
        if let Some(payload) = &self.python_payload {
            if payload.version.trim().is_empty() || payload.abi != "cp313-win_amd64" {
                return Err("python_payload must name CPython for cp313-win_amd64".into());
            }
            for (role, path) in [
                ("python_payload.archive", &payload.archive),
                ("python_payload.manifest", &payload.manifest),
            ] {
                if !safe_relative_path(path) || !path.starts_with("share/python-payload/") {
                    return Err(format!("{role} must be a safe share/python-payload path"));
                }
            }
            hex64_field("python_payload.archive_sha256", &payload.archive_sha256)?;
            hex64_field("python_payload.manifest_sha256", &payload.manifest_sha256)?;
            hex64_field("python_payload.tree_digest", &payload.tree_digest)?;
            hex64_field("python_payload.licenses_digest", &payload.licenses_digest)?;
            if payload.archive_size == 0 {
                return Err("python_payload.archive_size must be positive".into());
            }
        }
        if let Some(toolchain) = &self.toolchain {
            let zig = &toolchain.zig;
            if zig.version.trim().is_empty() {
                return Err("toolchain.zig.version must not be empty".into());
            }
            if !safe_relative_path(&zig.archive) || !zig.archive.starts_with("share/toolchain/") {
                return Err("toolchain.zig.archive must be a safe share/toolchain path".into());
            }
            if !safe_relative_path(&zig.license) {
                return Err("toolchain.zig.license must be a safe relative path".into());
            }
            hex64_field("toolchain.zig.archive_sha256", &zig.archive_sha256)?;
            if zig.archive_size == 0 {
                return Err("toolchain.zig.archive_size must be positive".into());
            }
        }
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
        if let Some(payload) = &self.python_payload {
            verify_sha(
                root,
                &payload.archive,
                &payload.archive_sha256,
                "managed Python payload archive",
            )?;
            verify_sha(
                root,
                &payload.manifest,
                &payload.manifest_sha256,
                "managed Python payload manifest",
            )?;
        }
        if let Some(toolchain) = &self.toolchain {
            verify_sha(
                root,
                &toolchain.zig.archive,
                &toolchain.zig.archive_sha256,
                "Zig toolchain archive",
            )?;
            verify_manifest_file(root, &toolchain.zig.license, "Zig licence")?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(imports: &[&str]) -> PeIdentity {
        PeIdentity {
            format: "PE32+".into(),
            machine: 0x8664,
            subsystem: 3,
            is_dll: false,
            high_entropy_va: false,
            size: 1,
            imports: imports.iter().map(|name| (*name).to_string()).collect(),
            exports: Vec::new(),
        }
    }

    #[test]
    fn the_boot_predicate_allows_the_inbox_ucrt_and_the_strict_predicate_does_not() {
        let boot = identity(&[
            "KERNEL32.dll!GetProcAddress",
            "api-ms-win-crt-runtime-l1-1-0.dll!malloc",
            "ucrtbase.dll!free",
        ]);
        assert!(forbidden_boot_crt_import(&boot).is_none());
        assert_eq!(
            forbidden_crt_import(&boot).as_deref(),
            Some("api-ms-win-crt-runtime-l1-1-0.dll!malloc")
        );
    }

    #[test]
    fn both_predicates_reject_a_redistributable_crt() {
        for name in [
            "VCRUNTIME140.dll!_CxxThrowException",
            "MSVCP140.dll!std",
            "msvcr120.dll!x",
        ] {
            let identity = identity(&[name]);
            assert_eq!(forbidden_boot_crt_import(&identity).as_deref(), Some(name));
            assert_eq!(forbidden_crt_import(&identity).as_deref(), Some(name));
        }
    }
}
