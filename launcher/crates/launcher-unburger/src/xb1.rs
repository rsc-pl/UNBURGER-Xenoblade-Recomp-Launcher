// SPDX-License-Identifier: GPL-3.0-or-later
//! The XB1 (Xenoblade 1 Definitive Edition - Nintendo Switch 2 Edition) UNBURGER provider.
//!
//! The Xenoblade 1 Definitive Edition provider accepts a Switch 2 archive containing
//! `romfs/ub/*.bdat` and an IPS for the installed main Build ID. The archive uses the same layout
//! as Xenoblade 2, so the provider reuses the shared archive safety limits, the IPS framing
//! parser, the `[mods]` / `[system] language` editor and the transaction helpers. The repository,
//! release and Build ID facts are:
//!
//! ```text
//! Reference release: rsc-pl/Xenoblade-DE-Unburger  V0.2.0
//! Asset: Xenoblade-1-DE-Unburger-SW2-0-2.zip
//!   Xenoblade DE Unburger SW2/
//!     romfs/ub/*.bdat              60 BDAT files (RomFS override)
//!     exefs/BB7B...DCD7.ips        751-byte IPS32, 55 records, EEOF
//!     manifest.json                upstream record (informational only)
//! ```
//!
//! The Switch 1 archive uses `romfs/bdat/gb/*` and has no IPS; it is rejected. The provider stages
//! the validated RomFS and IPS under `<install>/mods/UNBURGER`, records the archive digest and
//! switches the Japanese language slot. The native Setup applies the IPS before it lifts and links
//! the game.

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

pub const REPO: &str = "rsc-pl/Xenoblade-DE-Unburger";
pub const REPO_URL: &str = "https://github.com/rsc-pl/Xenoblade-DE-Unburger";
pub const RELEASES_API: &str =
    "https://api.github.com/repos/rsc-pl/Xenoblade-DE-Unburger/releases?per_page=100";

/// Switch 2 Edition game version this provider targets.
pub const TARGET_GAME_VERSION: &str = "2.0.0";
/// The `main` Build ID the official Switch 2 IPS targets (40 hex, uppercase like upstream).
pub const TARGET_BUILD_ID_40: &str = "BB7B2F62784F5FAA1282AA5F5C61EF168763DCD7";

/// UNBURGER runs translated text through the game's Japanese runtime slot.
pub const REQUIRED_LANGUAGE: &str = "Japanese";
pub const MOD_DIR_NAME: &str = "UNBURGER";

/// The V0.2.0 Switch 2 reference release. Its SHA-256 and byte count identify the recorded
/// archive; a different archive is still validated structurally and by Build ID, because a newer
/// release may change the bytes.
pub const RELEASE_020_TAG: &str = "V0.2.0";
pub const RELEASE_020_VERSION: &str = "0.2.0";
pub const RELEASE_020_ASSET: &str = "Xenoblade-1-DE-Unburger-SW2-0-2.zip";
pub const RELEASE_020_SHA256: &str =
    "18abd804d7e05fd629a9f0b8209476999adeea29a76e15769eaf94eebc1016ab";
pub const RELEASE_020_BYTES: u64 = 1_562_465;
/// BDAT file count of the V0.2.0 reference archive. Reported in the manifest; not an install
/// requirement.
pub const RELEASE_020_BDAT_FILES: usize = 60;

/// Xenoblade 1 Definitive Edition asset stems. The shared classifier accepts the long and short
/// edition markers; the Switch 1 archive is not offered as the Switch 2 translation.
pub const ASSET_STEMS: RepositoryAssetStems = RepositoryAssetStems {
    translation: "xenoblade-1-de-unburger",
    voice: None,
};

/// Classify an XB1 DE asset by its real name. The Switch 1 archive is `Other`-compatible only as
/// a distinct edition; it is not offered as the Switch 2 translation.
pub fn classify_asset(name: &str) -> AssetKind {
    crate::profile::classify_repository_asset(name, ASSET_STEMS)
}

pub fn is_switch2_translation(name: &str) -> bool {
    matches!(
        classify_asset(name),
        AssetKind::Translation(Edition::Switch2)
    )
}

/// The result of inspecting one XB1 archive. `pinned_release_verified` records whether the bytes
/// match the V0.2.0 reference release archive; a matching digest does not make an incompatible
/// archive installable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb1ValidatedPackage {
    pub archive_sha256: String,
    pub archive_bytes: u64,
    pub structure: PackageStructure,
    pub ips_build_ids: Vec<String>,
    pub build_id_compatible: bool,
    pub pinned_release_verified: bool,
    pub reason: Option<String>,
}

impl Xb1ValidatedPackage {
    pub fn compatible(&self) -> bool {
        self.structure.is_switch2_layout() && self.build_id_compatible && self.reason.is_none()
    }

    pub fn bdat_files(&self) -> usize {
        self.structure.romfs_ub_files
    }
}

/// Compare the IPS filename Build ID with the installed `main` Build ID. The official archive
/// names the 40-hex prefix and a real NSO0 header reports 64 hex, so either side may be a prefix
/// of the other. This mirrors the XB3 helper instead of using the strict 64-hex module matcher.
pub fn xb1_build_id_matches(patch_build_id: &str, expected: &str) -> bool {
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

/// Inspect an XB1 archive without writing anything.
pub fn inspect_archive(
    path: &Path,
    expected_build_id: Option<&str>,
) -> Result<Xb1ValidatedPackage, ArchiveError> {
    // The shared inspector is given `None` and the Build ID is compared here, because its strict
    // matcher requires a 64-hex module id while the XB1 profile and asset name use 40 hex.
    let validated = archive::inspect_archive(path, None)?;
    let build_id_compatible = match expected_build_id {
        Some(expected) => validated
            .structure
            .ips
            .iter()
            .any(|ips| xb1_build_id_matches(&ips.info.build_id, expected)),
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
        .eq_ignore_ascii_case(RELEASE_020_SHA256)
        && validated.archive_bytes == RELEASE_020_BYTES;
    Ok(Xb1ValidatedPackage {
        archive_sha256: validated.archive_sha256,
        archive_bytes: validated.archive_bytes,
        structure: validated.structure,
        ips_build_ids: validated.ips_build_ids,
        build_id_compatible,
        pinned_release_verified,
        reason,
    })
}

/// Extract an already-validated XB1 archive into `dest`. Files are written mode 0644 and are never
/// executed.
pub fn extract_archive(path: &Path, dest: &Path) -> Result<PackageStructure, ArchiveError> {
    archive::extract_archive(path, dest)
}

/// Filesystem facts for one XB1 install root. It mirrors the XB2 layout because the provider
/// reuses the same `mods/UNBURGER` override and `build/install-manifest.json` contract.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb1Paths {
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

impl Xb1Paths {
    pub fn new(install_root: impl Into<PathBuf>) -> Self {
        let root: PathBuf = install_root.into();
        Self {
            mods: root.join("mods"),
            mod_dir: root.join("mods").join(MOD_DIR_NAME),
            exefs: root.join("exefs"),
            patched_exefs: root.join("build").join("exefs-patched"),
            ini: root.join("nxrt.ini"),
            manifest: root.join("build").join("install-manifest.json"),
            staging: root.join("work").join("xb1"),
            archives: root.join("work").join("xb1").join("archives"),
            downloads: root.join("work").join("xb1").join("downloads"),
            install_root: root,
        }
    }
}

pub fn read_manifest(path: &Path) -> UnburgerManifest {
    manifest::read_unburger(path)
}

pub fn write_manifest(path: &Path, value: &UnburgerManifest) -> Result<(), String> {
    manifest::write_unburger(path, value)
}

/// An XB1 manifest with this provider's own identity instead of the XB2 defaults.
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
pub struct Xb1InstallOutcome {
    pub installed: InstalledUnburger,
    pub warnings: Vec<String>,
    /// Modules whose effective ExeFS patch changed in this operation. Empty for an install and for
    /// a RomFS-only update, which keeps the patched ExeFS and the linked build valid.
    pub changed_modules: Vec<String>,
}

/// Derive a dotted version from a Switch 2 asset name such as
/// `Xenoblade-1-DE-Unburger-SW2-0-3.zip` -> `0.3.0`. The official naming uses `SW2-<major>-<minor>`;
/// a missing patch component becomes zero, so the result is comparable by the shared planner.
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

/// Install a validated Switch 2 archive into the XB1 install root. The archive's RomFS override
/// and IPS are staged under `mods/UNBURGER`, the mod is enabled in `nxrt.ini`, the Japanese slot
/// is selected and the provider manifest records the exact digest. The native Setup lift step
/// applies the IPS to the staging ExeFS before linking `xc1_boot`.
///
/// `release_tag` is the official tag the asset came from, or an empty string for a local archive.
/// `enable = false` stages the files without enabling the mod or changing the game language.
pub fn install_archive(
    paths: &Xb1Paths,
    archive_path: &Path,
    source: &str,
    asset_name: &str,
    asset_url: &str,
    release_tag: &str,
    enable: bool,
) -> Result<Xb1InstallOutcome, String> {
    let expected = crate::ips::read_nso_build_id(&paths.exefs.join("main"));
    let validated =
        inspect_archive(archive_path, expected.as_deref()).map_err(|e| e.to_string())?;
    if !validated.compatible() {
        return Err(format!(
            "selected XB1 DE archive failed validation: {}",
            validated
                .reason
                .clone()
                .unwrap_or_else(|| "incompatible with this game dump".into())
        ));
    }
    let mut warnings = Vec::new();
    if !validated.pinned_release_verified {
        warnings.push(
            "the archive differs from the V0.2.0 reference release digest; it was accepted by structure and Build ID"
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
    // A repository release is identified by its tag: the asset name only encodes major and minor,
    // so deriving the version from it would leave a patch release looking newer than itself and
    // offer the same update forever. A local archive has no tag and falls back to the name.
    let version = if !release_tag.is_empty() {
        release_tag.trim_start_matches(['v', 'V']).to_string()
    } else if validated.pinned_release_verified {
        RELEASE_020_VERSION.to_string()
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
        mod_name: "Xenoblade DE Unburger".into(),
        enabled: enable,
        required_language: REQUIRED_LANGUAGE.into(),
        installed_at: now_stamp(),
        patched_exefs: None,
        compile_state: CompileState::NotRequired,
        link_state: LinkState::Pending,
        compile_source: "xb1-provider".into(),
        // A player-provided archive is never replaced by a repository release. A release
        // installation follows the newest compatible release.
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
    Ok(Xb1InstallOutcome {
        installed,
        warnings,
        changed_modules: Vec::new(),
    })
}

/// Enable or disable the installed override without touching the payload. The staged ExeFS and
/// the linked build consumed the old enabled set, so the next Setup must re-stage and relift.
pub fn set_enabled(paths: &Xb1Paths, enabled: bool) -> Result<InstalledUnburger, String> {
    let mut record = read_manifest(&paths.manifest);
    let Some(mut installed) = record.installed.clone() else {
        return Err("XB1 DE UNBURGER is not installed".into());
    };
    mods_ini::set_enabled(&paths.ini, MOD_DIR_NAME, enabled).map_err(|e| e.to_string())?;
    installed.enabled = enabled;
    record.installed = Some(installed.clone());
    write_manifest(&paths.manifest, &record)?;
    invalidate_staged_build(paths);
    Ok(installed)
}

/// Remove the override and restore the previous language only when this provider changed it.
///
/// The decision is `mods_ini::restore_decision`: a language the player changed after installing
/// is offered rather than overwritten, and a slot another owner changed is kept. Removing the
/// mod also makes the staged ExeFS and the lift the boot was linked from stale, so the next Setup
/// relinks vanilla bytes instead of leaving a translated build that the manifest no longer owns.
pub fn uninstall(paths: &Xb1Paths, restore_language: bool) -> Result<(), String> {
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

/// Drop the evidence that the staged ExeFS and the lifted build still describe the installed
/// translation. The payload change invalidates only the build products that consumed the old
/// patch set; a later Setup re-applies the patches and relifts what changed.
fn invalidate_staged_build(paths: &Xb1Paths) {
    let _ = fs::remove_file(paths.patched_exefs.join("m3_state.json"));
    let _ = fs::remove_file(
        paths
            .install_root
            .join("work/native/logs/lift-records.json"),
    );
    let _ = fs::remove_file(paths.install_root.join("build/lift-state.json"));
}

/// Whether an installed manifest's IPS records describe the same effective patch set as `staged`.
/// A renamed ZIP entry or a different record order is not a content change.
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
pub struct Xb1ValidationReport {
    pub installed_version: Option<String>,
    pub enabled: bool,
    pub bdat_files: usize,
    pub ips_files: Vec<String>,
    pub problems: Vec<String>,
}

/// Read-only validation of the installed override.
pub fn validate(paths: &Xb1Paths) -> Xb1ValidationReport {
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
    Xb1ValidationReport {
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

pub trait Xb1CandidateProbe {
    fn probe(
        &mut self,
        release: &GithubRelease,
        asset: &GithubAsset,
    ) -> Result<ProbeResult, String>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb1SelectedRelease {
    pub release: GithubRelease,
    pub asset: GithubAsset,
    pub probe: ProbeResult,
    pub skipped_newer: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Xb1SelectionError {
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

impl std::fmt::Display for Xb1SelectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoReleases => write!(f, "the Xenoblade 1 DE UNBURGER repository has no releases"),
            Self::NoSwitch2Candidates { searched } => write!(
                f,
                "no Switch 2 XB1 DE UNBURGER asset (Xenoblade-1-DE-Unburger-SW2-*.zip) was found in {searched} release(s); a Switch 1 archive is never used"
            ),
            Self::AmbiguousCompatible { release, assets } => write!(
                f,
                "release {release} contains more than one compatible Switch 2 XB1 DE UNBURGER asset ({}); refusing to guess",
                assets.join(", ")
            ),
            Self::NoCompatibleSwitch2 { searched } => write!(
                f,
                "no compatible Switch 2 XB1 DE UNBURGER archive was found in {} release(s); the IPS Build ID does not match this game dump ({})",
                searched.len(),
                searched.join(", ")
            ),
        }
    }
}

impl std::error::Error for Xb1SelectionError {}

/// Strict selection over releases sorted newest-first. Switch 1 assets are never probed.
pub fn select_compatible_release(
    releases: &[GithubRelease],
    probe: &mut dyn Xb1CandidateProbe,
) -> Result<Xb1SelectedRelease, Xb1SelectionError> {
    if releases.is_empty() {
        return Err(Xb1SelectionError::NoReleases);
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
                return Ok(Xb1SelectedRelease {
                    release: release.clone(),
                    asset: asset.clone(),
                    probe: result,
                    skipped_newer,
                });
            }
            _ => {
                return Err(Xb1SelectionError::AmbiguousCompatible {
                    release: release.tag_name.clone(),
                    assets: compatible.iter().map(|(a, _)| a.name.clone()).collect(),
                })
            }
        }
    }

    if !saw_switch2 {
        Err(Xb1SelectionError::NoSwitch2Candidates { searched })
    } else {
        Err(Xb1SelectionError::NoCompatibleSwitch2 {
            searched: searched_tags,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Provider: official release discovery, download and local install
// ---------------------------------------------------------------------------------------------

/// The Setup-page choice for XB1. It is deliberately separate from the XB2/XB3 choice enums so a
/// selection can never be handed to the wrong provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Xb1TranslationChoice {
    Original,
    LatestCompatible,
    /// Newest compatible official release with fresh metadata and a fresh archive download.
    ForceLatest,
    Release(String),
    LocalArchive(PathBuf),
}

/// One selected and validated XB1 archive, ready for [`Xb1Provider::install`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb1SelectedPackage {
    pub path: PathBuf,
    /// `None` for a local archive, which has no release record.
    pub release: Option<GithubRelease>,
    pub asset: Option<GithubAsset>,
    pub validated: Xb1ValidatedPackage,
    /// `local-archive` or the release tag the asset came from.
    pub source: String,
    pub skipped_newer: bool,
}

/// Discovery, download and install for the official repository. Only
/// `https://github.com/rsc-pl/Xenoblade-DE-Unburger` is contacted; a Switch 1 asset is not a
/// candidate or fallback. The provider stages the RomFS override and the IPS under
/// `mods/UNBURGER`; Setup applies the IPS during the native lift.
pub struct Xb1Provider {
    paths: Xb1Paths,
    http: Box<dyn HttpClient>,
}

impl Xb1Provider {
    pub fn new(paths: Xb1Paths) -> Self {
        Self {
            paths,
            http: Box::new(UreqHttp),
        }
    }

    /// Test and offline constructor. Production callers use [`Self::new`].
    pub fn with_http(paths: Xb1Paths, http: Box<dyn HttpClient>) -> Self {
        Self { paths, http }
    }

    pub fn paths(&self) -> &Xb1Paths {
        &self.paths
    }

    pub fn fetch_releases(&self) -> Result<Vec<GithubRelease>, String> {
        let text = self.http.get_text(RELEASES_API)?;
        serde_json::from_str(&text)
            .map_err(|error| format!("GitHub XB1 DE releases JSON could not be parsed: {error}"))
    }

    /// A local archive is validated against the installed `main` Build ID when one is readable.
    pub fn select_local(
        &self,
        path: &Path,
        expected_build_id: Option<&str>,
    ) -> Result<Xb1SelectedPackage, String> {
        let validated =
            inspect_archive(path, expected_build_id).map_err(|error| error.to_string())?;
        if !validated.compatible() {
            return Err(format!(
                "local archive is not a compatible Switch 2 XB1 DE UNBURGER package: {}",
                validated
                    .reason
                    .clone()
                    .unwrap_or_else(|| "unknown reason".into())
            ));
        }
        Ok(Xb1SelectedPackage {
            path: path.to_path_buf(),
            release: None,
            asset: None,
            validated,
            source: "local-archive".into(),
            skipped_newer: false,
        })
    }

    /// Select, download and validate according to the Setup-page choice. A pinned release tag is
    /// filtered first; every candidate archive is inspected before it is accepted.
    pub fn select(
        &self,
        choice: &Xb1TranslationChoice,
        expected_build_id: Option<&str>,
    ) -> Result<Xb1SelectedPackage, String> {
        match choice {
            Xb1TranslationChoice::Original => {
                Err("the original game has no XB1 DE UNBURGER package to select".into())
            }
            Xb1TranslationChoice::LocalArchive(path) => self.select_local(path, expected_build_id),
            Xb1TranslationChoice::LatestCompatible
            | Xb1TranslationChoice::ForceLatest
            | Xb1TranslationChoice::Release(_) => {
                let fresh = matches!(choice, Xb1TranslationChoice::ForceLatest);
                let mut releases = self.fetch_releases()?;
                if let Xb1TranslationChoice::Release(tag) = choice {
                    releases.retain(|release| &release.tag_name == tag);
                    if releases.is_empty() {
                        return Err(format!("XB1 DE UNBURGER release {tag} was not found"));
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
                    .ok_or_else(|| "the selected XB1 DE archive was not downloaded".to_string())?;
                let validated =
                    inspect_archive(&path, expected_build_id).map_err(|e| e.to_string())?;
                if !validated.compatible() {
                    return Err(format!(
                        "selected XB1 DE archive failed validation: {}",
                        validated.reason.unwrap_or_else(|| "unknown reason".into())
                    ));
                }
                let source = selected.release.tag_name.clone();
                Ok(Xb1SelectedPackage {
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

    /// Stage a selected package under `mods/UNBURGER`. `enable` also switches the mod and the
    /// Japanese language slot. The IPS is recorded here and applied to `build/exefs-patched` by
    /// the Setup lift step before the native link, so `xc1_boot` links the translated bytes.
    pub fn install(
        &self,
        package: &Xb1SelectedPackage,
        enable: bool,
    ) -> Result<Xb1InstallOutcome, String> {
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

    /// Check the official repository for a newer release. The installed manifest supplies the
    /// policy and the current version; a metadata-only check always answers from the XB1 release
    /// index and never downloads an archive.
    pub fn check_update(&self, manual: bool, now: u64) -> UpdateCheck {
        let manifest = read_manifest(&self.paths.manifest);
        let installed = manifest
            .installed
            .as_ref()
            .map(|installed| InstalledUpdateFacts {
                title: UpdateTitle::Xc1,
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
    /// effective IPS set decides whether the patched ExeFS, lift and link stay valid. The enabled
    /// state, the update policy and the language this provider changed are preserved; a RomFS-only
    /// update leaves every compiled artifact current, and a changed IPS set invalidates only the
    /// staged patch state and lift records the next Setup rebuilds. `force` marks a Force Update:
    /// it refreshes the official payload and makes the installation follow the latest compatible
    /// release again.
    pub fn update(
        &self,
        package: &Xb1SelectedPackage,
        enable: bool,
        force: bool,
    ) -> Result<Xb1InstallOutcome, String> {
        let manifest = read_manifest(&self.paths.manifest);
        let Some(installed) = manifest.installed.clone() else {
            return self.install(package, enable);
        };
        let exefs_changed = !same_ips(&installed.ips, &package.validated.structure.ips);
        let mut outcome = self.install(package, installed.enabled)?;
        // `install` re-records the language from the current slot; keep the value this provider
        // originally replaced and the policy the player chose, not the concrete tag of this run.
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
        self.paths.staging.join("update-check-xc1.json")
    }
}

/// The ExeFS modules whose NSO0 Build ID matches one of the staged IPS files. XB1's official
/// archive patches `main` only; matching by Build ID keeps a future archive with another target
/// from claiming modules it does not touch.
fn ips_modules(paths: &Xb1Paths, staged: &[archive::IpsFile]) -> Vec<String> {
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
                .any(|ips| xb1_build_id_matches(&ips.info.build_id, &build_id))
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

impl Xb1CandidateProbe for DownloadProbe<'_> {
    fn probe(
        &mut self,
        release: &GithubRelease,
        asset: &GithubAsset,
    ) -> Result<ProbeResult, String> {
        let destination = if self.fresh {
            self.dir.join(format!(
                "force-{}-{}-{}",
                now_stamp(),
                std::process::id(),
                asset.name
            ))
        } else {
            self.dir.join(format!(
                "{}-{}",
                release.tag_name.replace('/', "_"),
                asset.name
            ))
        };
        if self.fresh || !destination.is_file() {
            self.http
                .download(&asset.browser_download_url, &destination)?;
        }
        self.downloaded.insert(
            format!("{}/{}", release.tag_name, asset.name),
            destination.clone(),
        );
        let validated = inspect_archive(&destination, self.expected_build_id)
            .map_err(|error| error.to_string())?;
        // The V0.2.0 reference release must match its recorded digest; another release is
        // accepted by structure and Build ID alone.
        let pinned = release.tag_name != RELEASE_020_TAG || validated.pinned_release_verified;
        let reason = if !pinned {
            Some(format!(
                "the {RELEASE_020_TAG} archive does not match its published SHA-256/size"
            ))
        } else {
            validated.reason.clone()
        };
        Ok(ProbeResult {
            archive_sha256: validated.archive_sha256,
            structure_switch2: validated.structure.is_switch2_layout(),
            ips_build_ids: validated.ips_build_ids,
            build_id_compatible: validated.build_id_compatible,
            patched_exefs_sha256: None,
            reason,
        })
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
                "xb1-unburger-{}-{tag}-{}",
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

    fn ips32_bytes() -> Vec<u8> {
        let mut data = b"IPS32".to_vec();
        for index in 0..55u32 {
            data.extend_from_slice(&(0x20 + index * 4).to_be_bytes());
            data.extend_from_slice(&2u16.to_be_bytes());
            data.extend_from_slice(&[0xAA, 0xBB]);
        }
        data.extend_from_slice(b"EEOF");
        data
    }

    /// A minimal NSO0 header with the XB1 DE `main` Build ID, enough for the module matcher.
    fn fake_main_nso() -> Vec<u8> {
        let mut header = vec![0u8; 0x60];
        header[..4].copy_from_slice(b"NSO0");
        let build_id = TARGET_BUILD_ID_40;
        for (index, byte) in header[0x40..0x54].iter_mut().enumerate() {
            *byte = u8::from_str_radix(&build_id[index * 2..index * 2 + 2], 16).unwrap();
        }
        header
    }

    fn xb1_zip_with(path: &Path, bdat: &[u8], ips: Vec<u8>) {
        write_zip(
            path,
            &[
                (
                    "Xenoblade DE Unburger SW2/romfs/ub/a_ms.bdat".into(),
                    bdat.to_vec(),
                ),
                (
                    "Xenoblade DE Unburger SW2/exefs/BB7B2F62784F5FAA1282AA5F5C61EF168763DCD7.ips"
                        .into(),
                    ips,
                ),
            ],
        );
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

    fn xb1_zip(path: &Path) {
        write_zip(
            path,
            &[
                (
                    "Xenoblade DE Unburger SW2/romfs/ub/a_ms.bdat".into(),
                    b"BDAT".to_vec(),
                ),
                (
                    "Xenoblade DE Unburger SW2/exefs/BB7B2F62784F5FAA1282AA5F5C61EF168763DCD7.ips"
                        .into(),
                    ips32_bytes(),
                ),
                (
                    "Xenoblade DE Unburger SW2/manifest.json".into(),
                    b"{}".to_vec(),
                ),
            ],
        );
    }

    fn install_root(root: &Path) -> Xb1Paths {
        let paths = Xb1Paths::new(root);
        for module in [
            "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
        ] {
            let file = paths.exefs.join(module);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, b"NSO0").unwrap();
        }
        paths
    }

    #[test]
    fn accepts_the_xb1_switch2_layout_and_rejects_the_switch1_layout() {
        let dir = TempDir::new("layout");
        let good = dir.path().join("good.zip");
        xb1_zip(&good);
        let package = inspect_archive(&good, Some(TARGET_BUILD_ID_40)).unwrap();
        assert!(package.compatible(), "{:?}", package.reason);
        assert_eq!(package.bdat_files(), 1);
        assert_eq!(package.structure.ips.len(), 1);
        assert_eq!(package.structure.ips[0].info.records, 55);

        let switch1 = dir.path().join("switch1.zip");
        write_zip(
            &switch1,
            &[(
                "Xenoblade 1 Unburger/romfs/bdat/gb/a.bdat".into(),
                b"BDAT".to_vec(),
            )],
        );
        let package = inspect_archive(&switch1, Some(TARGET_BUILD_ID_40)).unwrap();
        assert!(!package.compatible());
    }

    #[test]
    fn installs_sets_the_japanese_slot_records_the_digest_and_can_be_disabled() {
        let dir = TempDir::new("install");
        let paths = install_root(dir.path());
        let zip = dir.path().join("xb1.zip");
        xb1_zip(&zip);
        let outcome =
            install_archive(&paths, &zip, "local-archive", "xb1.zip", "", "", true).unwrap();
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
                    ips32_bytes(),
                ),
            ],
        );
        let package = inspect_archive(&zip, Some(TARGET_BUILD_ID_40)).unwrap();
        assert!(!package.compatible());
        assert!(package.reason.unwrap().contains("not this dump"));
    }

    struct FakeHttp {
        releases: String,
        archives: BTreeMap<String, Vec<u8>>,
    }

    impl HttpClient for FakeHttp {
        fn get_text(&self, _url: &str) -> Result<String, String> {
            Ok(self.releases.clone())
        }

        fn download(&self, url: &str, destination: &Path) -> Result<u64, String> {
            let bytes = self
                .archives
                .get(url)
                .ok_or_else(|| format!("unexpected download {url}"))?;
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            fs::write(destination, bytes).map_err(|e| e.to_string())?;
            Ok(bytes.len() as u64)
        }
    }

    #[test]
    fn provider_discovers_the_switch2_asset_and_installs_it() {
        let dir = TempDir::new("provider");
        let paths = install_root(dir.path());
        let zip = dir.path().join("xb1.zip");
        xb1_zip(&zip);
        let bytes = fs::read(&zip).unwrap();
        let url = "https://example.invalid/Xenoblade-1-DE-Unburger-SW2-9-9.zip";
        let releases = format!(
            r#"[{{"tag_name":"V9.9.9","published_at":"2026-01-01T00:00:00Z","assets":[
                {{"name":"Xenoblade-1-DE-Unburger-SW1-9-9.zip","size":1,"browser_download_url":"https://example.invalid/sw1.zip"}},
                {{"name":"Xenoblade-1-DE-Unburger-SW2-9-9.zip","size":{},"browser_download_url":"{url}"}}]}}]"#,
            bytes.len()
        );
        let mut archives = BTreeMap::new();
        archives.insert(url.to_string(), bytes);
        let provider =
            Xb1Provider::with_http(paths.clone(), Box::new(FakeHttp { releases, archives }));
        let package = provider
            .select(
                &Xb1TranslationChoice::LatestCompatible,
                Some(TARGET_BUILD_ID_40),
            )
            .unwrap();
        assert!(
            package.validated.compatible(),
            "{:?}",
            package.validated.reason
        );
        assert_eq!(package.source, "V9.9.9");
        assert_eq!(
            package.asset.as_ref().unwrap().name,
            "Xenoblade-1-DE-Unburger-SW2-9-9.zip"
        );
        assert!(package.path.is_file());

        let outcome = provider.install(&package, true).unwrap();
        assert!(outcome.installed.enabled);
        assert_eq!(outcome.installed.release_tag, "V9.9.9");
        assert_eq!(outcome.installed.version, "9.9.9");
        assert!(paths.mod_dir.join("romfs").join("ub").is_dir());
        assert!(validate(&paths).enabled);
    }

    #[test]
    fn force_latest_refreshes_the_download_for_the_current_release() {
        let dir = TempDir::new("force");
        let paths = install_root(dir.path());
        let zip = dir.path().join("xb1.zip");
        xb1_zip(&zip);
        let bytes = fs::read(&zip).unwrap();
        let tag = "V0.3.0";
        let asset = "Xenoblade-1-DE-Unburger-SW2-0-3-0.zip";
        let url = "https://example.invalid/Xenoblade-1-DE-Unburger-SW2-0-3-0.zip";
        let releases = format!(
            r#"[{{"tag_name":"{tag}","published_at":"2026-12-14T00:26:49Z","assets":[
                {{"name":"Xenoblade-1-DE-Unburger-SW1-0-3.0.zip","size":1,"browser_download_url":"https://example.invalid/sw1.zip"}},
                {{"name":"{asset}","size":{},"browser_download_url":"{url}"}}]}}]"#,
            bytes.len()
        );
        let cached = paths.downloads.join(format!("{tag}-{asset}"));
        fs::create_dir_all(cached.parent().unwrap()).unwrap();
        fs::write(&cached, b"stale cached archive").unwrap();
        let mut archives = BTreeMap::new();
        archives.insert(url.to_string(), bytes.clone());
        let provider = Xb1Provider::with_http(paths, Box::new(FakeHttp { releases, archives }));
        let package = provider
            .select(&Xb1TranslationChoice::ForceLatest, Some(TARGET_BUILD_ID_40))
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
    fn a_local_archive_is_never_offered_a_repository_update() {
        let dir = TempDir::new("update-local");
        let paths = install_root(dir.path());
        fs::write(paths.exefs.join("main"), fake_main_nso()).unwrap();
        let zip = dir.path().join("xb1.zip");
        xb1_zip(&zip);
        install_archive(&paths, &zip, "local-archive", "xb1.zip", "", "", true).unwrap();
        let provider = Xb1Provider::with_http(
            paths,
            Box::new(FakeHttp {
                releases: "[]".into(),
                archives: BTreeMap::new(),
            }),
        );
        let check = provider.check_update(true, 10);
        assert!(!check.update_available());
        assert!(matches!(
            check.availability,
            update::UpdateAvailability::LocalArchive { .. }
        ));
    }

    #[test]
    fn check_update_offers_a_newer_switch2_release_and_ignores_switch1() {
        let dir = TempDir::new("update-release");
        let paths = install_root(dir.path());
        fs::write(paths.exefs.join("main"), fake_main_nso()).unwrap();
        let zip = dir.path().join("Xenoblade-1-DE-Unburger-SW2-0-2.zip");
        xb1_zip(&zip);
        install_archive(
            &paths,
            &zip,
            "V0.2.0",
            "Xenoblade-1-DE-Unburger-SW2-0-2.zip",
            "https://example.invalid/V0.2.0.zip",
            "V0.2.0",
            true,
        )
        .unwrap();
        let releases = r#"[{"tag_name":"V9.9.9","published_at":"2026-01-01T00:00:00Z","assets":[
            {"name":"Xenoblade-1-DE-Unburger-SW1-9-9.zip","size":1,"browser_download_url":"https://example.invalid/sw1.zip"},
            {"name":"Xenoblade-1-DE-Unburger-SW2-9-9.zip","size":1,"browser_download_url":"https://example.invalid/sw2.zip"}]}]"#;
        let provider = Xb1Provider::with_http(
            paths,
            Box::new(FakeHttp {
                releases: releases.into(),
                archives: BTreeMap::new(),
            }),
        );
        let check = provider.check_update(true, 10);
        assert!(check.update_available());
        assert_eq!(check.update_tag(), Some("V9.9.9"));
    }

    #[test]
    fn a_romfs_only_update_keeps_the_build_and_preserves_enabled_state() {
        let dir = TempDir::new("update-romfs");
        let paths = install_root(dir.path());
        fs::write(paths.exefs.join("main"), fake_main_nso()).unwrap();
        let first = dir.path().join("first.zip");
        xb1_zip_with(&first, b"BDAT-ONE", ips32_bytes());
        install_archive(&paths, &first, "V0.2.0", "first.zip", "", "V0.2.0", true).unwrap();
        set_enabled(&paths, false).unwrap();
        let state = paths.patched_exefs.join("m3_state.json");
        let records = paths
            .install_root
            .join("work/native/logs/lift-records.json");
        fs::create_dir_all(state.parent().unwrap()).unwrap();
        fs::write(&state, b"{}").unwrap();
        fs::create_dir_all(records.parent().unwrap()).unwrap();
        fs::write(&records, b"{}").unwrap();

        let second = dir.path().join("second.zip");
        xb1_zip_with(&second, b"BDAT-TWO", ips32_bytes());
        let provider = Xb1Provider::with_http(
            paths.clone(),
            Box::new(FakeHttp {
                releases: "[]".into(),
                archives: BTreeMap::new(),
            }),
        );
        let package = provider
            .select_local(&second, Some(TARGET_BUILD_ID_40))
            .unwrap();
        let outcome = provider.update(&package, true, false).unwrap();
        assert!(!outcome.installed.enabled, "a disabled mod stays disabled");
        assert!(outcome.changed_modules.is_empty());
        assert!(
            state.is_file(),
            "a RomFS-only change keeps the staged build"
        );
        assert!(records.is_file());
    }

    #[test]
    fn a_changed_patch_set_invalidates_the_staged_build_and_names_the_module() {
        let dir = TempDir::new("update-ips");
        let paths = install_root(dir.path());
        fs::write(paths.exefs.join("main"), fake_main_nso()).unwrap();
        let first = dir.path().join("first.zip");
        xb1_zip_with(&first, b"BDAT", ips32_bytes());
        install_archive(&paths, &first, "V0.2.0", "first.zip", "", "V0.2.0", true).unwrap();
        let state = paths.patched_exefs.join("m3_state.json");
        let records = paths
            .install_root
            .join("work/native/logs/lift-records.json");
        fs::create_dir_all(state.parent().unwrap()).unwrap();
        fs::write(&state, b"{}").unwrap();
        fs::create_dir_all(records.parent().unwrap()).unwrap();
        fs::write(&records, b"{}").unwrap();

        let mut changed = b"IPS32".to_vec();
        changed.extend_from_slice(&0x20u32.to_be_bytes());
        changed.extend_from_slice(&2u16.to_be_bytes());
        changed.extend_from_slice(&[0xCC, 0xDD]);
        changed.extend_from_slice(b"EEOF");
        let second = dir.path().join("second.zip");
        xb1_zip_with(&second, b"BDAT", changed);
        let provider = Xb1Provider::with_http(
            paths.clone(),
            Box::new(FakeHttp {
                releases: "[]".into(),
                archives: BTreeMap::new(),
            }),
        );
        let package = provider
            .select_local(&second, Some(TARGET_BUILD_ID_40))
            .unwrap();
        let outcome = provider.update(&package, true, false).unwrap();
        assert_eq!(outcome.changed_modules, vec!["main"]);
        assert!(!state.exists(), "a changed patch set must force a re-stage");
        assert!(!records.exists());
    }

    #[test]
    fn toggling_the_mod_invalidates_the_staged_build() {
        let dir = TempDir::new("toggle-invalidate");
        let paths = install_root(dir.path());
        let zip = dir.path().join("xb1.zip");
        xb1_zip(&zip);
        install_archive(&paths, &zip, "V0.2.0", "xb1.zip", "", "V0.2.0", true).unwrap();
        let state = paths.patched_exefs.join("m3_state.json");
        let records = paths
            .install_root
            .join("work/native/logs/lift-records.json");
        fs::create_dir_all(state.parent().unwrap()).unwrap();
        fs::write(&state, b"{}").unwrap();
        fs::create_dir_all(records.parent().unwrap()).unwrap();
        fs::write(&records, b"{}").unwrap();
        let installed = set_enabled(&paths, false).unwrap();
        assert!(!installed.enabled);
        assert!(!state.exists());
        assert!(!records.exists());
    }

    #[test]
    fn uninstall_does_not_overwrite_a_language_the_player_changed_later() {
        let dir = TempDir::new("uninstall-language");
        let paths = install_root(dir.path());
        let zip = dir.path().join("xb1.zip");
        xb1_zip(&zip);
        install_archive(&paths, &zip, "V0.2.0", "xb1.zip", "", "V0.2.0", true).unwrap();
        let ini = fs::read_to_string(&paths.ini).unwrap();
        assert!(ini.contains("language = Japanese"), "{ini}");
        fs::write(
            &paths.ini,
            ini.replace("language = Japanese", "language = French"),
        )
        .unwrap();
        uninstall(&paths, true).unwrap();
        let after = fs::read_to_string(&paths.ini).unwrap();
        assert!(after.contains("language = French"), "{after}");
    }

    #[test]
    fn asset_names_yield_a_comparable_version() {
        assert_eq!(
            version_from_asset_name("Xenoblade-1-DE-Unburger-SW2-0-2.zip"),
            "0.2.0"
        );
        assert_eq!(
            version_from_asset_name("Xenoblade-1-DE-Unburger-SW2-1-4-2.zip"),
            "1.4.2"
        );
        assert_eq!(version_from_asset_name("unexpected.zip"), "0.0.0");
    }

    #[test]
    fn a_disabled_install_stages_files_without_changing_the_language() {
        let dir = TempDir::new("disabled");
        let paths = install_root(dir.path());
        fs::write(
            &paths.ini,
            b"[system]\nlanguage = French\n\n[mods]\norder =\n",
        )
        .unwrap();
        let zip = dir.path().join("xb1.zip");
        xb1_zip(&zip);
        let outcome =
            install_archive(&paths, &zip, "local-archive", "xb1.zip", "", "", false).unwrap();
        assert!(!outcome.installed.enabled);
        let ini = fs::read_to_string(&paths.ini).unwrap();
        assert!(ini.contains("language = French"), "{ini}");
        assert!(paths.mod_dir.join("romfs").join("ub").is_dir());
    }

    #[test]
    fn a_mismatched_pinned_v020_archive_is_never_selected() {
        let dir = TempDir::new("pinned");
        let paths = install_root(dir.path());
        let zip = dir.path().join("xb1.zip");
        xb1_zip(&zip);
        let bytes = fs::read(&zip).unwrap();
        let url = "https://example.invalid/Xenoblade-1-DE-Unburger-SW2-0-2.zip";
        let releases = format!(
            r#"[{{"tag_name":"{RELEASE_020_TAG}","published_at":"2025-01-01T00:00:00Z","assets":[
                {{"name":"{RELEASE_020_ASSET}","size":{},"browser_download_url":"{url}"}}]}}]"#,
            bytes.len()
        );
        let mut archives = BTreeMap::new();
        archives.insert(url.to_string(), bytes);
        let provider = Xb1Provider::with_http(paths, Box::new(FakeHttp { releases, archives }));
        let error = provider
            .select(
                &Xb1TranslationChoice::LatestCompatible,
                Some(TARGET_BUILD_ID_40),
            )
            .unwrap_err();
        assert!(error.contains("no compatible"), "{error}");
    }

    /// External probe: point `XB1_UNBURGER_ARCHIVE` at the official V0.2.0 Switch 2 archive.
    /// It fails when the variable is absent instead of passing silently.
    #[test]
    #[ignore]
    fn inspects_the_real_v020_archive_when_provided() {
        let path = std::env::var("XB1_UNBURGER_ARCHIVE").unwrap_or_else(|_| {
            panic!("set XB1_UNBURGER_ARCHIVE to the official Xenoblade-1-DE-Unburger-SW2-0-2.zip")
        });
        let package = inspect_archive(Path::new(&path), Some(TARGET_BUILD_ID_40)).unwrap();
        assert!(package.compatible(), "{:?}", package.reason);
        assert!(package.pinned_release_verified);
        assert_eq!(package.bdat_files(), RELEASE_020_BDAT_FILES);
        assert_eq!(package.structure.ips.len(), 1);
        assert_eq!(package.structure.ips[0].info.records, 55);
    }
}
