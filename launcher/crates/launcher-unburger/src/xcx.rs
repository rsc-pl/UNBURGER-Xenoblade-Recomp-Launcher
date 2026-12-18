// SPDX-License-Identifier: GPL-3.0-or-later
//! The XBX (Xenoblade X Definitive Edition - Nintendo Switch 2 Edition) UNBURGER
//! provider.
//!
//! The Xenoblade X Definitive Edition provider accepts a Switch 2 archive containing
//! `romfs/ub/*.bdat` and an IPS for the installed main Build ID. The archive uses the same layout
//! as Xenoblade 1 Definitive Edition; the repository, release and Build ID facts are:
//!
//! ```text
//! Reference release: rsc-pl/Xenoblade-X-DE-Unburger  V0.5.0
//! Asset: Xenoblade-X-DE-Unburger-SW2-0-5-0.zip
//!   Xenoblade X DE Unburger SW2/
//!     romfs/ub/*.bdat               1,802 BDAT files (RomFS override)
//!     exefs/CECD4049...BBBB2.ips    classic IPS, offset/size records
//! ```
//!
//! The Switch 1 archive is named `...-SW1-...` and is rejected. The provider stages the validated
//! RomFS and IPS under `<install>/mods/UNBURGER`, records the archive digest and switches the
//! Japanese language slot. The native Setup applies the IPS before it lifts and links the game.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::archive::{self, ArchiveError, PackageStructure};
use crate::http::{HttpClient, UreqHttp};
use crate::manifest::{
    self, CompileState, InstalledUnburger, IpsRecord, LanguageRecord, LinkState, UnburgerManifest,
};
use crate::mods_ini;
use crate::patch;
use crate::profile::{
    AssetKind, Edition, GithubAsset, GithubRelease, ProbeResult, RepositoryAssetStems,
};
use crate::update::{self, InstalledUpdateFacts, UpdateCheck, UpdatePolicy, UpdateTitle};

pub const REPO: &str = "rsc-pl/Xenoblade-X-DE-Unburger";
pub const REPO_URL: &str = "https://github.com/rsc-pl/Xenoblade-X-DE-Unburger";
pub const RELEASES_API: &str =
    "https://api.github.com/repos/rsc-pl/Xenoblade-X-DE-Unburger/releases?per_page=100";

/// Switch 2 Edition game version this provider targets.
pub const TARGET_GAME_VERSION: &str = "2.0.0";
/// The `main` Build ID the official Switch 2 IPS targets (40 hex, uppercase like upstream).
pub const TARGET_BUILD_ID_40: &str = "CECD404955035A51747C746CFA652E10D3EBBBB2";

/// UNBURGER runs translated text through the game's Japanese runtime slot. The provider stages the
/// RomFS text BDAT files and the ExeFS IPS only; it installs no audio and renames no content.
pub const REQUIRED_LANGUAGE: &str = "Japanese";
pub const MOD_DIR_NAME: &str = "UNBURGER";

/// The V0.5.0 Switch 2 reference release. Its SHA-256 and byte count identify the recorded
/// archive; a different archive is still validated structurally and by Build ID, because a newer
/// release may change the bytes.
pub const RELEASE_050_TAG: &str = "V0.5.0";
pub const RELEASE_050_VERSION: &str = "0.5.0";
pub const RELEASE_050_ASSET: &str = "Xenoblade-X-DE-Unburger-SW2-0-5-0.zip";
pub const RELEASE_050_SHA256: &str =
    "0f7cca0660d66f6f60f810af8163a7fa84ba49df1278fc99462ca842bf7ce739";
pub const RELEASE_050_BYTES: u64 = 7_116_323;
/// BDAT file count of the V0.5.0 reference archive. Reported in the manifest; not an install
/// requirement.
pub const RELEASE_050_BDAT_FILES: usize = 1_802;

/// Xenoblade X Definitive Edition asset stems. The shared classifier accepts the long and short
/// edition markers; the Switch 1 archive is not offered as the Switch 2 translation.
pub const ASSET_STEMS: RepositoryAssetStems = RepositoryAssetStems {
    translation: "xenoblade-x-de-unburger",
    voice: None,
};

/// Classify an XBX asset by its real name. The Switch 1 archive is a distinct edition and is not
/// offered as the Switch 2 translation.
pub fn classify_asset(name: &str) -> AssetKind {
    crate::profile::classify_repository_asset(name, ASSET_STEMS)
}

pub fn is_switch2_translation(name: &str) -> bool {
    matches!(
        classify_asset(name),
        AssetKind::Translation(Edition::Switch2)
    )
}

/// The result of inspecting one XBX archive. `pinned_release_verified` records whether the bytes
/// match the V0.5.0 reference release archive; a matching digest does not make an incompatible
/// archive installable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XcxValidatedPackage {
    pub archive_sha256: String,
    pub archive_bytes: u64,
    pub structure: PackageStructure,
    pub ips_build_ids: Vec<String>,
    pub build_id_compatible: bool,
    pub pinned_release_verified: bool,
    pub reason: Option<String>,
}

impl XcxValidatedPackage {
    pub fn compatible(&self) -> bool {
        self.structure.is_switch2_layout() && self.build_id_compatible && self.reason.is_none()
    }

    pub fn bdat_files(&self) -> usize {
        self.structure.romfs_ub_files
    }
}

/// Compare the IPS filename Build ID with the installed `main` Build ID. The official archive
/// names the 40-hex prefix and a real NSO0 header reports 64 hex, so either side may be a prefix
/// of the other.
pub fn xcx_build_id_matches(patch_build_id: &str, expected: &str) -> bool {
    let patch = patch_build_id.trim().to_ascii_lowercase();
    let expected = expected.trim().to_ascii_lowercase();
    if patch == expected {
        return true;
    }
    if expected.len() >= 40 && patch.len() >= 40 {
        patch.starts_with(&expected) || expected.starts_with(&patch)
    } else {
        crate::ips::build_id_matches(&patch, &expected)
    }
}

/// Inspect an XBX archive without writing anything.
pub fn inspect_archive(
    path: &Path,
    expected_build_id: Option<&str>,
) -> Result<XcxValidatedPackage, ArchiveError> {
    let validated = archive::inspect_archive(path, None)?;
    let build_id_compatible = match expected_build_id {
        Some(expected) => validated
            .structure
            .ips
            .iter()
            .any(|ips| xcx_build_id_matches(&ips.info.build_id, expected)),
        None => true,
    };
    let reason = if !validated.structure.is_switch2_layout() {
        Some(if validated.structure.romfs_bdat_jp_files > 0 {
            "Switch 1 layout (romfs/bdat) or missing Switch 2 IPS; not installable into the Switch 2 recomp".into()
        } else {
            "missing the Switch 2 romfs/ub BDAT folder or exefs/<build-id>.ips".into()
        })
    } else if !build_id_compatible {
        Some(format!(
            "the IPS targets {:?}, not this dump's main Build ID {}",
            validated.ips_build_ids,
            expected_build_id.unwrap_or("<unknown>")
        ))
    } else {
        None
    };
    let pinned_release_verified = validated
        .archive_sha256
        .eq_ignore_ascii_case(RELEASE_050_SHA256)
        && validated.archive_bytes == RELEASE_050_BYTES;
    Ok(XcxValidatedPackage {
        archive_sha256: validated.archive_sha256,
        archive_bytes: validated.archive_bytes,
        structure: validated.structure,
        ips_build_ids: validated.ips_build_ids,
        build_id_compatible,
        pinned_release_verified,
        reason,
    })
}

/// Extract an already-validated XBX archive into `dest`. Files are never executed.
pub fn extract_archive(path: &Path, dest: &Path) -> Result<PackageStructure, ArchiveError> {
    archive::extract_archive(path, dest)
}

/// Filesystem facts for one XBX install root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XcxPaths {
    pub install_root: PathBuf,
    pub mods: PathBuf,
    pub mod_dir: PathBuf,
    pub exefs: PathBuf,
    pub patched_exefs: PathBuf,
    pub ini: PathBuf,
    pub manifest: PathBuf,
    pub staging: PathBuf,
    pub archives: PathBuf,
    pub downloads: PathBuf,
}

impl XcxPaths {
    pub fn new(install_root: impl Into<PathBuf>) -> Self {
        let root: PathBuf = install_root.into();
        Self {
            mods: root.join("mods"),
            mod_dir: root.join("mods").join(MOD_DIR_NAME),
            exefs: root.join("exefs"),
            patched_exefs: root.join("build").join("exefs-patched"),
            ini: root.join("nxrt.ini"),
            manifest: root.join("build").join("install-manifest.json"),
            staging: root.join("work").join("xcx"),
            archives: root.join("work").join("xcx").join("archives"),
            downloads: root.join("work").join("xcx").join("downloads"),
            install_root: root,
        }
    }

    /// The ExeFS root the imported dump exposed. The provider reads `main` here before install.
    pub fn exefs_source(&self) -> PathBuf {
        self.exefs.clone()
    }
}

pub fn read_manifest(path: &Path) -> UnburgerManifest {
    manifest::read_unburger(path)
}

pub fn write_manifest(path: &Path, value: &UnburgerManifest) -> Result<(), String> {
    manifest::write_unburger(path, value)
}

/// An XBX manifest with this provider's own identity instead of the XB2 defaults.
pub fn default_manifest() -> UnburgerManifest {
    UnburgerManifest {
        schema: manifest::SCHEMA_VERSION,
        provider: REPO.into(),
        repo_url: REPO_URL.into(),
        target_game_version: TARGET_GAME_VERSION.into(),
        target_build_id: TARGET_BUILD_ID_40.into(),
        installed: None,
        language: LanguageRecord {
            required: REQUIRED_LANGUAGE.into(),
            ..LanguageRecord::default()
        },
        voice: None,
        previous: None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XcxInstallOutcome {
    pub installed: InstalledUnburger,
    pub warnings: Vec<String>,
    /// Modules whose effective ExeFS patch changed in this operation.
    pub changed_modules: Vec<String>,
}

fn version_from_asset_name(asset_name: &str) -> String {
    let stem = asset_name.trim_end_matches(".zip");
    let lower = stem.to_ascii_lowercase();
    let Some(position) = lower.rfind("-sw2-") else {
        return "0.0.0".into();
    };
    let mut parts: Vec<&str> = stem[position + 5..]
        .split('-')
        .filter(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
        .collect();
    if parts.is_empty() {
        return "0.0.0".into();
    }
    while parts.len() < 3 {
        parts.push("0");
    }
    parts.truncate(3);
    parts.join(".")
}

fn now_stamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{secs}")
}

fn copy_tree(source: &Path, dest: &Path) -> Result<(), String> {
    if !source.is_dir() {
        return Err(format!("{} is not a directory", source.display()));
    }
    fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    for entry in fs::read_dir(source).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let from = entry.path();
        let to = dest.join(entry.file_name());
        if from.is_dir() {
            copy_tree(&from, &to)?;
        } else {
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            fs::copy(&from, &to).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&to, fs::Permissions::from_mode(0o644));
            }
        }
    }
    Ok(())
}

/// Install a validated Switch 2 archive into the XBX install root. The RomFS override and IPS
/// are staged under `mods/UNBURGER`, the mod is enabled in `nxrt.ini`, the Japanese slot is
/// selected and the provider manifest records the exact digest. The native Setup lift step
/// applies the IPS to the staging ExeFS before linking `xcx_boot`.
pub fn install_archive(
    paths: &XcxPaths,
    archive_path: &Path,
    source: &str,
    asset_name: &str,
    asset_url: &str,
    release_tag: &str,
    enable: bool,
) -> Result<XcxInstallOutcome, String> {
    let expected = crate::ips::read_nso_build_id(&paths.exefs.join("main"));
    let validated =
        inspect_archive(archive_path, expected.as_deref()).map_err(|e| e.to_string())?;
    if !validated.compatible() {
        return Err(format!(
            "selected XBX archive failed validation: {}",
            validated
                .reason
                .clone()
                .unwrap_or_else(|| "incompatible with this game dump".into())
        ));
    }
    let mut warnings = Vec::new();
    if !validated.pinned_release_verified {
        warnings.push(
            "the archive differs from the V0.5.0 reference release digest; it was accepted by structure and Build ID"
                .to_string(),
        );
    }
    let staging = paths.staging.join("archive");
    let _ = fs::remove_dir_all(&staging);
    let structure = extract_archive(archive_path, &staging).map_err(|e| e.to_string())?;
    if !staging.join("romfs").join("ub").is_dir() {
        return Err("the extracted archive has no romfs/ub directory".into());
    }
    let _ = fs::remove_dir_all(&paths.mod_dir);
    fs::create_dir_all(&paths.mod_dir).map_err(|e| e.to_string())?;
    copy_tree(&staging.join("romfs"), &paths.mod_dir.join("romfs"))?;
    if staging.join("exefs").is_dir() {
        copy_tree(&staging.join("exefs"), &paths.mod_dir.join("exefs"))?;
    }

    if let Some(parent) = paths.ini.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    if !paths.ini.is_file() {
        let mut file = fs::File::create(&paths.ini).map_err(|e| e.to_string())?;
        file.write_all(b"[system]\nlanguage = English\n\n[mods]\norder = \n")
            .map_err(|e| e.to_string())?;
    }
    mods_ini::set_enabled(&paths.ini, MOD_DIR_NAME, enable).map_err(|e| e.to_string())?;
    let previous = if enable {
        mods_ini::set_language(&paths.ini, REQUIRED_LANGUAGE).map_err(|e| e.to_string())?
    } else {
        None
    };

    let payload_sha256 = patch::tree_sha256(&paths.mod_dir)?;
    let romfs_sha256 = patch::tree_sha256(&paths.mod_dir.join("romfs"))?;
    let ips: Vec<IpsRecord> = structure
        .ips
        .iter()
        .map(|ips| IpsRecord {
            file_name: ips.file_name.clone(),
            build_id: ips.info.build_id.to_ascii_uppercase(),
            sha256: ips.info.sha256.clone(),
            records: ips.info.records,
            bytes: ips.info.bytes,
        })
        .collect();
    let version = if !release_tag.is_empty() {
        release_tag.trim_start_matches(['v', 'V']).to_string()
    } else if validated.pinned_release_verified {
        RELEASE_050_VERSION.to_string()
    } else {
        version_from_asset_name(asset_name)
    };
    let installed = InstalledUnburger {
        version,
        release_tag: release_tag.into(),
        asset_name: asset_name.into(),
        asset_url: asset_url.into(),
        source: source.into(),
        archive_sha256: validated.archive_sha256.clone(),
        archive_bytes: validated.archive_bytes,
        payload_sha256,
        romfs_sha256,
        ips,
        target_build_id: TARGET_BUILD_ID_40.into(),
        game_version: TARGET_GAME_VERSION.into(),
        mod_name: "Xenoblade X DE Unburger".into(),
        enabled: enable,
        required_language: REQUIRED_LANGUAGE.into(),
        installed_at: now_stamp(),
        patched_exefs: None,
        compile_state: CompileState::NotRequired,
        link_state: LinkState::Pending,
        compile_source: "xcx-provider".into(),
        update_policy: if source == "local-archive" {
            UpdatePolicy::LocalArchive
        } else {
            UpdatePolicy::LatestCompatible
        },
    };

    let mut record = read_manifest(&paths.manifest);
    record.schema = manifest::SCHEMA_VERSION;
    record.provider = REPO.into();
    record.repo_url = REPO_URL.into();
    record.target_game_version = TARGET_GAME_VERSION.into();
    record.target_build_id = TARGET_BUILD_ID_40.into();
    record.previous = record.installed.clone();
    record.installed = Some(installed.clone());
    record.language = LanguageRecord {
        required: REQUIRED_LANGUAGE.into(),
        previous: previous.clone(),
        changed_by_unburger: previous.is_some(),
        current: enable.then(|| REQUIRED_LANGUAGE.to_string()),
    };
    if let Some(parent) = paths.manifest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    write_manifest(&paths.manifest, &record)?;
    Ok(XcxInstallOutcome {
        installed,
        warnings,
        changed_modules: Vec::new(),
    })
}

/// Enable or disable the installed override without touching the payload. The staged ExeFS and
/// the linked build consumed the old enabled set, so the next Setup must re-stage and relink.
pub fn set_enabled(paths: &XcxPaths, enabled: bool) -> Result<InstalledUnburger, String> {
    let mut record = read_manifest(&paths.manifest);
    let Some(mut installed) = record.installed.clone() else {
        return Err("XBX UNBURGER is not installed".into());
    };
    mods_ini::set_enabled(&paths.ini, MOD_DIR_NAME, enabled).map_err(|e| e.to_string())?;
    installed.enabled = enabled;
    record.installed = Some(installed.clone());
    write_manifest(&paths.manifest, &record)?;
    invalidate_staged_build(paths);
    Ok(installed)
}

/// Remove the override and restore the previous language only when this provider changed it.
pub fn uninstall(paths: &XcxPaths, restore_language: bool) -> Result<(), String> {
    let mut record = read_manifest(&paths.manifest);
    let _ = mods_ini::set_enabled(&paths.ini, MOD_DIR_NAME, false);
    let _ = mods_ini::remove_mod(&paths.ini, MOD_DIR_NAME);
    let current = mods_ini::read_language(&paths.ini);
    let decision = mods_ini::restore_decision(
        current.as_deref(),
        record.language.previous.as_deref(),
        record.language.changed_by_unburger,
    );
    if restore_language {
        if let mods_ini::LanguageRestore::Restore(previous) = &decision {
            mods_ini::set_language(&paths.ini, previous).map_err(|e| e.to_string())?;
        }
    }
    let _ = fs::remove_dir_all(&paths.mod_dir);
    invalidate_staged_build(paths);
    record.installed = None;
    record.previous = None;
    record.language.current = mods_ini::read_language(&paths.ini);
    write_manifest(&paths.manifest, &record)?;
    Ok(())
}

fn invalidate_staged_build(paths: &XcxPaths) {
    let _ = fs::remove_file(paths.patched_exefs.join("m3_state.json"));
    let _ = fs::remove_file(
        paths
            .install_root
            .join("work/native/logs/lift-records.json"),
    );
    let _ = fs::remove_file(paths.install_root.join("build/lift-state.json"));
}

fn same_ips(installed: &[IpsRecord], staged: &[archive::IpsFile]) -> bool {
    if installed.len() != staged.len() {
        return false;
    }
    let mut left: Vec<(String, String, usize, u64)> = installed
        .iter()
        .map(|ips| {
            (
                ips.build_id.to_ascii_uppercase(),
                ips.sha256.to_ascii_lowercase(),
                ips.records,
                ips.bytes,
            )
        })
        .collect();
    let mut right: Vec<(String, String, usize, u64)> = staged
        .iter()
        .map(|ips| {
            (
                ips.info.build_id.to_ascii_uppercase(),
                ips.info.sha256.to_ascii_lowercase(),
                ips.info.records,
                ips.info.bytes,
            )
        })
        .collect();
    left.sort();
    right.sort();
    left == right
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XcxValidationReport {
    pub installed_version: Option<String>,
    pub enabled: bool,
    pub bdat_files: usize,
    pub ips_files: Vec<String>,
    pub problems: Vec<String>,
}

/// Read-only validation of the installed override.
pub fn validate(paths: &XcxPaths) -> XcxValidationReport {
    let record = read_manifest(&paths.manifest);
    let installed = record.installed.clone();
    let mut problems = Vec::new();
    let romfs_ub = paths.mod_dir.join("romfs").join("ub");
    let mut bdat_files = 0usize;
    if romfs_ub.is_dir() {
        if let Ok(entries) = fs::read_dir(&romfs_ub) {
            for entry in entries.flatten() {
                if entry
                    .path()
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("bdat"))
                {
                    bdat_files += 1;
                }
            }
        }
    } else {
        problems.push("mods/UNBURGER/romfs/ub is missing".into());
    }
    let exefs = paths.mod_dir.join("exefs");
    let mut ips_files = Vec::new();
    if exefs.is_dir() {
        if let Ok(entries) = fs::read_dir(&exefs) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("ips"))
                {
                    ips_files.push(entry.file_name().to_string_lossy().into_owned());
                }
            }
        }
    }
    if ips_files.is_empty() {
        problems.push("mods/UNBURGER/exefs contains no IPS".into());
    }
    if let Some(installed) = installed.as_ref() {
        if !installed
            .target_build_id
            .eq_ignore_ascii_case(TARGET_BUILD_ID_40)
        {
            problems.push(format!(
                "the installed manifest targets Build ID {}, not the Switch 2 program {}",
                installed.target_build_id, TARGET_BUILD_ID_40
            ));
        }
        if let Some(main_id) = crate::ips::read_nso_build_id(&paths.exefs.join("main")) {
            if !installed
                .ips
                .iter()
                .any(|ips| xcx_build_id_matches(&ips.build_id, &main_id))
            {
                problems.push(format!(
                    "no installed IPS targets the current main Build ID {main_id}"
                ));
            }
        }
    }
    XcxValidationReport {
        installed_version: installed.map(|i| i.version),
        enabled: mods_ini::read_mods(&paths.ini).enabled(MOD_DIR_NAME),
        bdat_files,
        ips_files,
        problems,
    }
}

// ---------------------------------------------------------------------------------------------
// Release selection (official GitHub repository only; tests use a probe fake)
// ---------------------------------------------------------------------------------------------

pub trait XcxCandidateProbe {
    fn probe(
        &mut self,
        release: &GithubRelease,
        asset: &GithubAsset,
    ) -> Result<ProbeResult, String>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XcxSelectedRelease {
    pub release: GithubRelease,
    pub asset: GithubAsset,
    pub probe: ProbeResult,
    pub skipped_newer: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum XcxSelectionError {
    NoReleases,
    NoSwitch2Candidates {
        searched: usize,
    },
    AmbiguousCompatible {
        release: String,
        assets: Vec<String>,
    },
    NoCompatibleSwitch2 {
        searched: Vec<String>,
    },
}

impl std::fmt::Display for XcxSelectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoReleases => write!(f, "the Xenoblade X DE UNBURGER repository has no releases"),
            Self::NoSwitch2Candidates { searched } => write!(
                f,
                "no Switch 2 XBX UNBURGER asset (Xenoblade-X-DE-Unburger-SW2-*.zip) was found in {searched} release(s); a Switch 1 archive is never used"
            ),
            Self::AmbiguousCompatible { release, assets } => write!(
                f,
                "release {release} contains more than one compatible Switch 2 XBX UNBURGER asset ({}); refusing to guess",
                assets.join(", ")
            ),
            Self::NoCompatibleSwitch2 { searched } => write!(
                f,
                "no compatible Switch 2 XBX UNBURGER archive was found in {} release(s); the IPS Build ID does not match this game dump ({})",
                searched.len(),
                searched.join(", ")
            ),
        }
    }
}

impl std::error::Error for XcxSelectionError {}

/// Strict selection over releases sorted newest-first. Switch 1 assets are never probed.
pub fn select_compatible_release(
    releases: &[GithubRelease],
    probe: &mut dyn XcxCandidateProbe,
) -> Result<XcxSelectedRelease, XcxSelectionError> {
    if releases.is_empty() {
        return Err(XcxSelectionError::NoReleases);
    }
    let mut ordered: Vec<&GithubRelease> =
        releases.iter().filter(|release| !release.draft).collect();
    ordered.sort_by(|a, b| {
        b.published_at
            .as_deref()
            .unwrap_or("")
            .cmp(a.published_at.as_deref().unwrap_or(""))
    });

    let mut searched = 0usize;
    let mut saw_switch2 = false;
    let mut skipped_newer = false;
    let mut searched_tags = Vec::new();

    for release in ordered {
        let candidates: Vec<&GithubAsset> = release
            .assets
            .iter()
            .filter(|asset| is_switch2_translation(&asset.name))
            .collect();
        if candidates.is_empty() {
            continue;
        }
        saw_switch2 = true;
        searched += 1;
        searched_tags.push(release.tag_name.clone());

        let mut compatible: Vec<(&GithubAsset, ProbeResult)> = Vec::new();
        let mut reasons = Vec::new();
        for asset in candidates {
            match probe.probe(release, asset) {
                Ok(result) if result.compatible() => compatible.push((asset, result)),
                Ok(result) => reasons.push(format!(
                    "{}: {}",
                    asset.name,
                    result.reason.unwrap_or_else(|| "incompatible".into())
                )),
                Err(error) => reasons.push(format!("{}: {error}", asset.name)),
            }
        }
        match compatible.len() {
            0 => {
                skipped_newer = true;
                if !reasons.is_empty() {
                    searched_tags.push(format!("{} ({})", release.tag_name, reasons.join("; ")));
                }
            }
            1 => {
                let (asset, result) = compatible.pop().expect("one compatible asset");
                return Ok(XcxSelectedRelease {
                    release: release.clone(),
                    asset: asset.clone(),
                    probe: result,
                    skipped_newer,
                });
            }
            _ => {
                return Err(XcxSelectionError::AmbiguousCompatible {
                    release: release.tag_name.clone(),
                    assets: compatible.iter().map(|(a, _)| a.name.clone()).collect(),
                })
            }
        }
    }

    if !saw_switch2 {
        Err(XcxSelectionError::NoSwitch2Candidates { searched })
    } else {
        Err(XcxSelectionError::NoCompatibleSwitch2 {
            searched: searched_tags,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Provider: official release discovery, download and local install
// ---------------------------------------------------------------------------------------------

/// The Setup-page choice for XBX. It is deliberately separate from the other choice enums so a
/// selection can never be handed to the wrong provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum XcxTranslationChoice {
    Original,
    LatestCompatible,
    /// Newest compatible official release with fresh metadata and a fresh archive download.
    ForceLatest,
    Release(String),
    LocalArchive(PathBuf),
}

/// One selected and validated XBX archive, ready for [`XcxProvider::install`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XcxSelectedPackage {
    pub path: PathBuf,
    pub release: Option<GithubRelease>,
    pub asset: Option<GithubAsset>,
    pub validated: XcxValidatedPackage,
    /// `local-archive` or the release tag the asset came from.
    pub source: String,
    pub skipped_newer: bool,
}

/// Discovery, download and install for the official repository. Only
/// `https://github.com/rsc-pl/Xenoblade-X-DE-Unburger` is contacted; a Switch 1 asset is not a
/// candidate or fallback. The provider stages the RomFS override and the IPS under
/// `mods/UNBURGER`; Setup applies the IPS during the native lift.
pub struct XcxProvider {
    paths: XcxPaths,
    http: Box<dyn HttpClient>,
}

impl XcxProvider {
    pub fn new(paths: XcxPaths) -> Self {
        Self {
            paths,
            http: Box::new(UreqHttp),
        }
    }

    /// Test and offline constructor. Production callers use [`Self::new`].
    pub fn with_http(paths: XcxPaths, http: Box<dyn HttpClient>) -> Self {
        Self { paths, http }
    }

    pub fn paths(&self) -> &XcxPaths {
        &self.paths
    }

    pub fn fetch_releases(&self) -> Result<Vec<GithubRelease>, String> {
        let text = self.http.get_text(RELEASES_API)?;
        serde_json::from_str(&text)
            .map_err(|error| format!("GitHub XBX DE releases JSON could not be parsed: {error}"))
    }

    pub fn select_local(
        &self,
        path: &Path,
        expected_build_id: Option<&str>,
    ) -> Result<XcxSelectedPackage, String> {
        let validated =
            inspect_archive(path, expected_build_id).map_err(|error| error.to_string())?;
        if !validated.compatible() {
            return Err(format!(
                "local archive is not a compatible Switch 2 XBX UNBURGER package: {}",
                validated
                    .reason
                    .clone()
                    .unwrap_or_else(|| "unknown reason".into())
            ));
        }
        Ok(XcxSelectedPackage {
            path: path.to_path_buf(),
            release: None,
            asset: None,
            validated,
            source: "local-archive".into(),
            skipped_newer: false,
        })
    }

    pub fn select(
        &self,
        choice: &XcxTranslationChoice,
        expected_build_id: Option<&str>,
    ) -> Result<XcxSelectedPackage, String> {
        match choice {
            XcxTranslationChoice::Original => {
                Err("the original game has no XBX UNBURGER package to select".into())
            }
            XcxTranslationChoice::LocalArchive(path) => self.select_local(path, expected_build_id),
            XcxTranslationChoice::LatestCompatible
            | XcxTranslationChoice::ForceLatest
            | XcxTranslationChoice::Release(_) => {
                let fresh = matches!(choice, XcxTranslationChoice::ForceLatest);
                let mut releases = self.fetch_releases()?;
                if let XcxTranslationChoice::Release(tag) = choice {
                    releases.retain(|release| &release.tag_name == tag);
                    if releases.is_empty() {
                        return Err(format!("XBX UNBURGER release {tag} was not found"));
                    }
                }
                fs::create_dir_all(&self.paths.downloads).map_err(|e| e.to_string())?;
                let mut probe = DownloadProbe {
                    http: self.http.as_ref(),
                    dir: &self.paths.downloads,
                    expected_build_id,
                    fresh,
                    downloaded: BTreeMap::new(),
                };
                let selected = select_compatible_release(&releases, &mut probe)
                    .map_err(|error| error.to_string())?;
                let path = probe
                    .downloaded_path(&selected.release.tag_name, &selected.asset.name)
                    .ok_or_else(|| "the selected XBX archive was not downloaded".to_string())?;
                let validated =
                    inspect_archive(&path, expected_build_id).map_err(|e| e.to_string())?;
                if !validated.compatible() {
                    return Err(format!(
                        "selected XBX archive failed validation: {}",
                        validated.reason.unwrap_or_else(|| "unknown reason".into())
                    ));
                }
                let source = selected.release.tag_name.clone();
                Ok(XcxSelectedPackage {
                    path,
                    release: Some(selected.release),
                    asset: Some(selected.asset),
                    validated,
                    source,
                    skipped_newer: selected.skipped_newer,
                })
            }
        }
    }

    pub fn install(
        &self,
        package: &XcxSelectedPackage,
        enable: bool,
    ) -> Result<XcxInstallOutcome, String> {
        let asset_name = package
            .asset
            .as_ref()
            .map(|asset| asset.name.clone())
            .or_else(|| {
                package
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "local.zip".into());
        let asset_url = package
            .asset
            .as_ref()
            .map(|asset| asset.browser_download_url.clone())
            .unwrap_or_default();
        let release_tag = package
            .release
            .as_ref()
            .map(|release| release.tag_name.as_str())
            .unwrap_or("");
        install_archive(
            &self.paths,
            &package.path,
            &package.source,
            &asset_name,
            &asset_url,
            release_tag,
            enable,
        )
    }

    pub fn check_update(&self, manual: bool, now: u64) -> UpdateCheck {
        let manifest = read_manifest(&self.paths.manifest);
        let installed = manifest
            .installed
            .as_ref()
            .map(|installed| InstalledUpdateFacts {
                title: UpdateTitle::Xcx,
                version: installed.version.clone(),
                release_tag: installed.release_tag.clone(),
                enabled: installed.enabled,
                source: installed.source.clone(),
            });
        let policy = manifest
            .installed
            .as_ref()
            .map(InstalledUnburger::effective_update_policy)
            .unwrap_or_default();
        update::check_from_fetch(
            &self.update_cache_path(),
            REPO,
            installed.as_ref(),
            &policy,
            manual,
            now,
            || self.fetch_releases(),
        )
    }

    /// Replace an installed translation. A version string alone never invalidates the build: the
    /// effective IPS set decides whether the staged ExeFS, lift and link stay valid. `force` marks
    /// a Force Update: it refreshes the official payload and makes the installation follow the
    /// latest compatible release again.
    pub fn update(
        &self,
        package: &XcxSelectedPackage,
        enable: bool,
        force: bool,
    ) -> Result<XcxInstallOutcome, String> {
        let manifest = read_manifest(&self.paths.manifest);
        let Some(installed) = manifest.installed.clone() else {
            return self.install(package, enable);
        };
        let exefs_changed = !same_ips(&installed.ips, &package.validated.structure.ips);
        let mut outcome = self.install(package, installed.enabled)?;
        let mut record = read_manifest(&self.paths.manifest);
        if let Some(updated) = record.installed.as_mut() {
            updated.update_policy = if force {
                UpdatePolicy::LatestCompatible
            } else {
                installed.effective_update_policy()
            };
        }
        record.language.previous = manifest.language.previous.clone();
        record.language.changed_by_unburger = manifest.language.changed_by_unburger;
        record.language.current = mods_ini::read_language(&self.paths.ini);
        write_manifest(&self.paths.manifest, &record)?;
        if let Some(updated) = record.installed.as_ref() {
            outcome.installed.update_policy = updated.update_policy.clone();
        }
        if exefs_changed {
            invalidate_staged_build(&self.paths);
            outcome.changed_modules = ips_modules(&self.paths, &package.validated.structure.ips);
        }
        Ok(outcome)
    }

    fn update_cache_path(&self) -> PathBuf {
        self.paths.staging.join("update-check-xcx.json")
    }
}

fn ips_modules(paths: &XcxPaths, staged: &[archive::IpsFile]) -> Vec<String> {
    let mut modules = Vec::new();
    if let Ok(entries) = fs::read_dir(&paths.exefs) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(build_id) = crate::ips::read_nso_build_id(&path) else {
                continue;
            };
            if staged
                .iter()
                .any(|ips| xcx_build_id_matches(&ips.info.build_id, &build_id))
            {
                modules.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    modules.sort();
    modules.dedup();
    modules
}

struct DownloadProbe<'a> {
    http: &'a dyn HttpClient,
    dir: &'a Path,
    expected_build_id: Option<&'a str>,
    fresh: bool,
    downloaded: BTreeMap<String, PathBuf>,
}

impl DownloadProbe<'_> {
    fn downloaded_path(&self, tag: &str, asset: &str) -> Option<PathBuf> {
        self.downloaded.get(&format!("{tag}/{asset}")).cloned()
    }
}

impl XcxCandidateProbe for DownloadProbe<'_> {
    fn probe(
        &mut self,
        release: &GithubRelease,
        asset: &GithubAsset,
    ) -> Result<ProbeResult, String> {
        let key = format!("{}/{}", release.tag_name, asset.name);
        if let Some(path) = self.downloaded.get(&key) {
            let validated =
                inspect_archive(path, self.expected_build_id).map_err(|e| e.to_string())?;
            return Ok(probe_result(&validated));
        }
        fs::create_dir_all(self.dir).map_err(|e| e.to_string())?;
        let target = if self.fresh {
            self.dir.join(format!(
                "force-{}-{}-{}",
                now_stamp(),
                std::process::id(),
                asset.name
            ))
        } else {
            self.dir.join(&asset.name)
        };
        self.http
            .download(&asset.browser_download_url, &target)
            .map_err(|e| e.to_string())?;
        let validated =
            inspect_archive(&target, self.expected_build_id).map_err(|e| e.to_string())?;
        self.downloaded.insert(key, target);
        Ok(probe_result(&validated))
    }
}

fn probe_result(validated: &XcxValidatedPackage) -> ProbeResult {
    ProbeResult {
        archive_sha256: validated.archive_sha256.clone(),
        structure_switch2: validated.structure.is_switch2_layout(),
        ips_build_ids: validated.ips_build_ids.clone(),
        build_id_compatible: validated.build_id_compatible,
        patched_exefs_sha256: None,
        reason: validated.reason.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use zip::write::SimpleFileOptions;

    static STAMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-xcx-unburger-{}-{tag}-{}",
                std::process::id(),
                STAMP.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn ips_bytes() -> Vec<u8> {
        let mut data = b"PATCH".to_vec();
        data.extend_from_slice(&[0x00, 0x00, 0x10]);
        data.extend_from_slice(&[0x00, 0x02]);
        data.extend_from_slice(&[0xAA, 0xBB]);
        data.extend_from_slice(b"EOF");
        data
    }

    fn write_zip(path: &Path, entries: &[(String, Vec<u8>)]) {
        let file = fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in entries {
            zip.start_file(name.clone(), options).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap();
    }

    fn xcx_zip(path: &Path) {
        write_zip(
            path,
            &[
                (
                    "Xenoblade X DE Unburger SW2/romfs/ub/a_ms.bdat".into(),
                    b"BDAT".to_vec(),
                ),
                (
                    format!("Xenoblade X DE Unburger SW2/exefs/{TARGET_BUILD_ID_40}.ips"),
                    ips_bytes(),
                ),
            ],
        );
    }

    fn install_root(root: &Path) -> XcxPaths {
        let paths = XcxPaths::new(root);
        for module in ["main", "sdk", "subsdk0", "rtld"] {
            let file = paths.exefs.join(module);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, b"NSO0").unwrap();
        }
        paths
    }

    #[test]
    fn the_official_release_identity_matches_the_reference_archive() {
        assert_eq!(REPO, "rsc-pl/Xenoblade-X-DE-Unburger");
        assert_eq!(TARGET_GAME_VERSION, "2.0.0");
        assert_eq!(
            TARGET_BUILD_ID_40,
            "CECD404955035A51747C746CFA652E10D3EBBBB2"
        );
        assert_eq!(RELEASE_050_TAG, "V0.5.0");
        assert_eq!(RELEASE_050_ASSET, "Xenoblade-X-DE-Unburger-SW2-0-5-0.zip");
        assert_eq!(RELEASE_050_BYTES, 7_116_323);
        assert_eq!(RELEASE_050_BDAT_FILES, 1_802);
        assert!(is_switch2_translation(RELEASE_050_ASSET));
        assert!(!is_switch2_translation(
            "Xenoblade-X-DE-Unburger-SW1-0-5-0.zip"
        ));
    }

    #[test]
    fn the_build_id_matcher_accepts_the_short_and_long_forms() {
        assert!(xcx_build_id_matches(
            "CECD404955035A51747C746CFA652E10D3EBBBB2",
            "cecd404955035a51747c746cfa652e10d3ebbbb2"
        ));
        assert!(xcx_build_id_matches(
            "CECD404955035A51747C746CFA652E10D3EBBBB2",
            "CECD404955035A51747C746CFA652E10D3EBBBB2000000000000000000000000"
        ));
        assert!(!xcx_build_id_matches(
            "CECD404955035A51747C746CFA652E10D3EBBBB2",
            "8BEF68ED1EEBC24BF7278040E63B83F6E417E2E2"
        ));
        // The Switch 1 base program's main module is a different executable set.
        assert!(!xcx_build_id_matches(
            "CECD404955035A51747C746CFA652E10D3EBBBB2",
            "EC4ED46BBC4A9EBBE7CE0AF7A4A8EBBC09E5724A"
        ));
    }

    #[test]
    fn a_switch1_program_exefs_does_not_select_the_switch2_ips() {
        let dir = TempDir::new("switch1-ips");
        let good = dir.path().join("good.zip");
        xcx_zip(&good);
        let package =
            inspect_archive(&good, Some("EC4ED46BBC4A9EBBE7CE0AF7A4A8EBBC09E5724A")).unwrap();
        assert!(!package.compatible());
        assert!(package
            .reason
            .unwrap()
            .contains("not this dump's main Build ID"));
    }

    #[test]
    fn accepts_the_switch2_layout_and_rejects_the_switch1_layout() {
        let dir = TempDir::new("layout");
        let good = dir.path().join("good.zip");
        xcx_zip(&good);
        let package = inspect_archive(&good, Some(TARGET_BUILD_ID_40)).unwrap();
        assert!(package.compatible(), "{:?}", package.reason);
        assert_eq!(package.bdat_files(), 1);
        assert_eq!(package.structure.ips.len(), 1);

        let switch1 = dir.path().join("switch1.zip");
        write_zip(
            &switch1,
            &[(
                "Xenoblade X Unburger SW1/romfs/bdat/gb/a.bdat".into(),
                b"BDAT".to_vec(),
            )],
        );
        let package = inspect_archive(&switch1, Some(TARGET_BUILD_ID_40)).unwrap();
        assert!(!package.compatible());
    }

    #[test]
    fn rejects_an_archive_whose_ips_targets_another_build() {
        let dir = TempDir::new("mismatch");
        let zip = dir.path().join("mismatch.zip");
        write_zip(
            &zip,
            &[
                ("root/romfs/ub/a.bdat".into(), b"BDAT".to_vec()),
                (
                    "root/exefs/AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA.ips".into(),
                    ips_bytes(),
                ),
            ],
        );
        let package = inspect_archive(&zip, Some(TARGET_BUILD_ID_40)).unwrap();
        assert!(!package.compatible());
        assert!(package.reason.unwrap().contains("not this dump"));
    }

    #[test]
    fn installs_sets_the_japanese_slot_and_can_be_disabled_and_removed() {
        let dir = TempDir::new("install");
        let paths = install_root(dir.path());
        let zip = dir.path().join("xcx.zip");
        xcx_zip(&zip);
        let outcome =
            install_archive(&paths, &zip, "local-archive", "xcx.zip", "", "", true).unwrap();
        assert!(outcome.installed.enabled);
        assert_eq!(outcome.installed.required_language, REQUIRED_LANGUAGE);
        assert_eq!(outcome.installed.ips.len(), 1);
        assert!(paths.mod_dir.join("romfs").join("ub").is_dir());
        let ini = fs::read_to_string(&paths.ini).unwrap();
        assert!(ini.contains("language = Japanese"), "{ini}");

        let report = validate(&paths);
        assert_eq!(report.bdat_files, 1);
        assert!(report.enabled);
        assert!(report.problems.is_empty(), "{:?}", report.problems);

        let installed = set_enabled(&paths, false).unwrap();
        assert!(!installed.enabled);
        assert!(!validate(&paths).enabled);

        uninstall(&paths, true).unwrap();
        assert!(!paths.mod_dir.exists());
        let restored = fs::read_to_string(&paths.ini).unwrap();
        assert!(restored.contains("language = English"), "{restored}");
        assert!(validate(&paths).installed_version.is_none());
    }

    struct CatalogHttp(&'static str);

    impl HttpClient for CatalogHttp {
        fn get_text(&self, _url: &str) -> Result<String, String> {
            Ok(self.0.to_string())
        }

        fn download(&self, _url: &str, _destination: &Path) -> Result<u64, String> {
            Err("the metadata check never downloads an archive".into())
        }
    }

    struct ArchiveHttp {
        releases: String,
        archives: BTreeMap<String, Vec<u8>>,
    }

    impl HttpClient for ArchiveHttp {
        fn get_text(&self, _url: &str) -> Result<String, String> {
            Ok(self.releases.clone())
        }

        fn download(&self, url: &str, destination: &Path) -> Result<u64, String> {
            let bytes = self
                .archives
                .get(url)
                .ok_or_else(|| format!("unexpected download {url}"))?;
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            fs::write(destination, bytes).map_err(|error| error.to_string())?;
            Ok(bytes.len() as u64)
        }
    }

    #[test]
    fn force_latest_refreshes_the_download_for_the_current_release() {
        let dir = TempDir::new("force");
        let paths = install_root(dir.path());
        let zip = dir.path().join("xcx.zip");
        xcx_zip(&zip);
        let bytes = fs::read(&zip).unwrap();
        let tag = "V0.6.0";
        let asset = "Xenoblade-X-DE-Unburger-SW2-0-6.0.zip";
        let url = "https://example.invalid/Xenoblade-X-DE-Unburger-SW2-0-6.0.zip";
        let releases = format!(
            r#"[{{"tag_name":"{tag}","published_at":"2026-12-14T00:22:13Z","assets":[
                {{"name":"Xenoblade-X-DE-Unburger-SW1-0-6.0.zip","size":1,"browser_download_url":"https://example.invalid/sw1.zip"}},
                {{"name":"{asset}","size":{},"browser_download_url":"{url}"}}]}}]"#,
            bytes.len()
        );
        let cached = paths.downloads.join(asset);
        fs::create_dir_all(cached.parent().unwrap()).unwrap();
        fs::write(&cached, b"stale cached archive").unwrap();
        let mut archives = BTreeMap::new();
        archives.insert(url.to_string(), bytes.clone());
        let provider = XcxProvider::with_http(paths, Box::new(ArchiveHttp { releases, archives }));
        let package = provider
            .select(&XcxTranslationChoice::ForceLatest, Some(TARGET_BUILD_ID_40))
            .unwrap();
        assert_eq!(package.source, tag);
        assert_eq!(fs::read(&package.path).unwrap(), bytes);
        assert_ne!(package.path, cached);
        assert!(package
            .path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains("force-"));
    }

    #[test]
    fn update_check_discovers_a_newer_sw2_release() {
        let dir = TempDir::new("update-sw2");
        let paths = install_root(dir.path());
        let zip = dir.path().join("Xenoblade-X-DE-Unburger-SW2-0-5-0.zip");
        xcx_zip(&zip);
        install_archive(
            &paths,
            &zip,
            "V0.5.0",
            "Xenoblade-X-DE-Unburger-SW2-0-5-0.zip",
            "https://example.invalid/V0.5.0.zip",
            "V0.5.0",
            true,
        )
        .unwrap();
        let catalog = r#"[{"tag_name":"V0.5.1","published_at":"2026-12-05T00:00:00Z","draft":false,"prerelease":false,"assets":[
            {"name":"Xenoblade-X-DE-Unburger-SW1-0-5-1.zip","size":1,"browser_download_url":"https://example.invalid/sw1.zip"},
            {"name":"Xenoblade-X-DE-Unburger-SW2-0-5-1.zip","size":1,"browser_download_url":"https://example.invalid/sw2.zip"}]}]"#;
        let provider = XcxProvider::with_http(paths, Box::new(CatalogHttp(catalog)));
        let check = provider.check_update(true, 10);
        assert_eq!(check.update_tag(), Some("V0.5.1"));
        assert!(check.error.is_none());
        assert!(check.update_available());
    }

    struct FakeProbe {
        compatible: bool,
    }

    impl XcxCandidateProbe for FakeProbe {
        fn probe(
            &mut self,
            _release: &GithubRelease,
            _asset: &GithubAsset,
        ) -> Result<ProbeResult, String> {
            Ok(ProbeResult {
                archive_sha256: "0".repeat(64),
                structure_switch2: self.compatible,
                ips_build_ids: vec![TARGET_BUILD_ID_40.into()],
                build_id_compatible: self.compatible,
                patched_exefs_sha256: None,
                reason: (!self.compatible).then(|| "incompatible".into()),
            })
        }
    }

    fn release(tag: &str, published: &str, assets: &[&str]) -> GithubRelease {
        GithubRelease {
            tag_name: tag.into(),
            name: None,
            published_at: Some(published.into()),
            body: None,
            draft: false,
            prerelease: false,
            assets: assets
                .iter()
                .map(|name| GithubAsset {
                    name: (*name).into(),
                    size: 1,
                    browser_download_url: format!("https://example.invalid/{name}"),
                    digest: None,
                    content_type: None,
                })
                .collect(),
        }
    }

    #[test]
    fn selection_skips_switch1_and_an_incompatible_newer_release() {
        let releases = vec![
            release(
                "V9.0.0",
                "2026-12-01",
                &["Xenoblade-X-DE-Unburger-SW2-9-0-0.zip"],
            ),
            release(
                "V0.5.0",
                "2026-11-18",
                &[
                    "Xenoblade-X-DE-Unburger-SW1-0-5-0.zip",
                    "Xenoblade-X-DE-Unburger-SW2-0-5-0.zip",
                ],
            ),
        ];
        let mut probe = FakeProbe { compatible: false };
        // Every SW2 archive is incompatible, so selection must fail rather than fall back to SW1.
        let error = select_compatible_release(&releases, &mut probe).expect_err("no compatible");
        assert!(matches!(
            error,
            XcxSelectionError::NoCompatibleSwitch2 { .. }
        ));

        // A compatible SW2 archive in the older release is chosen; the newer one is skipped.
        struct OneCompatible;
        impl XcxCandidateProbe for OneCompatible {
            fn probe(
                &mut self,
                release: &GithubRelease,
                asset: &GithubAsset,
            ) -> Result<ProbeResult, String> {
                let ok = release.tag_name == "V0.5.0" && is_switch2_translation(&asset.name);
                Ok(ProbeResult {
                    archive_sha256: "0".repeat(64),
                    structure_switch2: ok,
                    ips_build_ids: vec![TARGET_BUILD_ID_40.into()],
                    build_id_compatible: ok,
                    patched_exefs_sha256: None,
                    reason: (!ok).then(|| "incompatible".into()),
                })
            }
        }
        let selected = select_compatible_release(&releases, &mut OneCompatible).expect("select");
        assert_eq!(selected.release.tag_name, "V0.5.0");
        assert_eq!(selected.asset.name, "Xenoblade-X-DE-Unburger-SW2-0-5-0.zip");
        assert!(selected.skipped_newer);
    }
}
