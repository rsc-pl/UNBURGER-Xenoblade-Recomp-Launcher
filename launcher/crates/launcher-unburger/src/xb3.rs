// SPDX-License-Identifier: GPL-3.0-or-later
//! The XB3 (Xenoblade 3 - Switch 2 Edition) UNBURGER provider.
//!
//! This provider follows the same contract as the XB2 provider instead of a second UNBURGER
//! implementation. It reuses the same archive safety limits, the same IPS framing parser, the
//! same `[mods]` / `[system] language` editor and the same upstream `exefs_patch.py` bridge. Only
//! the release repository and the archive layout differ:
//!
//! ```text
//! rsc-pl/Xenoblade-3-Unburger  v0.5.0
//! Xenoblade-3-Unburger-Switch2-0.5.0.zip
//!   Xenoblade 3 Unburger SW2/
//!     romfs/bdat/ub/*.bdat          4200 BDAT files (RomFS override)
//!     romfs/bdat/ub/sortkey.bin     22592 bytes
//!     exefs/<40-hex build id>.ips   1099-byte IPS32, 7 records, EEOF
//! ```
//!
//! The Switch 1 archive uses `romfs/bdat/jp/*` and has no IPS; it is rejected, never converted.
//! A `romfs/bdat/gb/*` tree is also rejected: the Switch 2 archive has one `ub` folder and a
//! `sortkey.bin` index, and inventing a second layout would be a guess.
//!
//! The IPS is applied to the **staging** ExeFS (`build/exefs-patched`) before the lift step. The
//! provider exposes that step as [`Xb3Provider::prepare_before_lift`]; it never runs a lift,
//! never starts the game and never writes the vanilla `exefs/` or `romfs/`.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zip::ZipArchive;

use crate::archive::{collect_entries, file_sha256, strip_outer, ArchiveError, IpsFile};
use crate::http::{HttpClient, UreqHttp};
use crate::ips::{self, build_id_matches, parse_ips, sha256_hex};
use crate::manifest::IpsRecord;
use crate::mods_ini::{self, LanguageRestore};
use crate::patch::{self, CommandRunner, PatchState, SystemRunner};
use crate::profile::{
    AssetKind, Edition, GithubAsset, GithubRelease, ProbeResult, RepositoryAssetStems,
};
use crate::update::{
    self, ContentDiff, InstalledUpdateFacts, UpdateCheck, UpdatePlan, UpdatePolicy, UpdateTitle,
};
use crate::xb3_nso::{self, WidenedMain};

pub const REPO: &str = "rsc-pl/Xenoblade-3-Unburger";
pub const REPO_URL: &str = "https://github.com/rsc-pl/Xenoblade-3-Unburger";
pub const RELEASES_API: &str =
    "https://api.github.com/repos/rsc-pl/Xenoblade-3-Unburger/releases?per_page=100";

/// Game version this provider targets; `v0.5.0` requires `3.0.0`.
pub const TARGET_GAME_VERSION: &str = "3.0.0";
pub const TARGET_BUILD_ID_16: &str = "D93B70BCB9347C11";
pub const TARGET_BUILD_ID_40: &str = "D93B70BCB9347C11C815F29B6F18BDA0C4ACBEF1";

/// UNBURGER Switch 2 runs the translated text through the game's Japanese runtime slot. The
/// accepted value is the Switch language name (`Japanese`), not `ja`/`jp`.
pub const REQUIRED_LANGUAGE: &str = "Japanese";
pub const MOD_DIR_NAME: &str = "UNBURGER";

/// The verified v0.5.0 Switch 2 release. The digest is the published GitHub asset digest and was
/// re-checked against the archived copy; a mismatch is a hard refusal, not a warning.
pub const RELEASE_050_TAG: &str = "v0.5.0";
pub const RELEASE_050_ASSET: &str = "Xenoblade-3-Unburger-Switch2-0.5.0.zip";
pub const RELEASE_050_SHA256: &str =
    "49b815135395c849767d30c2e682a996955734b91db000faa0c6729a509a7c53";
pub const RELEASE_050_BYTES: u64 = 4_294_633;
/// The pinned archive's BDAT count. Reported in the manifest; not a hard install gate, because
/// a future release may legitimately add or re-pack entries.
pub const RELEASE_050_BDAT_FILES: usize = 4200;

/// Xenoblade 3 asset stems. The shared classifier accepts the long `Switch2`/`Switch1` and the
/// short `SW2`/`SW1` edition markers.
pub const ASSET_STEMS: RepositoryAssetStems = RepositoryAssetStems {
    translation: "xenoblade-3-unburger",
    voice: None,
};

/// Classify an XB3 asset by its real name. `xenoblade-3-unburger-0-3-0.zip` (the old joint
/// archive) is `Other`: its edition cannot be proven from the name, so it is never offered.
pub fn classify_asset(name: &str) -> AssetKind {
    crate::profile::classify_repository_asset(name, ASSET_STEMS)
}

pub fn is_switch2_translation(name: &str) -> bool {
    matches!(
        classify_asset(name),
        AssetKind::Translation(Edition::Switch2)
    )
}

/// Compare the IPS filename Build ID with the installed `main` Build ID. XB3 documents the
/// 40-hex prefix (`D93B...BEF1`); a real NSO0 header carries 64 hex. The shared
/// [`crate::ips::build_id_matches`] requires a 64-hex module id, so this helper accepts either
/// side as the prefix and never pads or guesses a missing suffix.
pub fn xb3_build_id_matches(patch_build_id: &str, expected: &str) -> bool {
    let patch = patch_build_id.trim().to_ascii_lowercase();
    let expected = expected.trim().to_ascii_lowercase();
    if patch == expected {
        return true;
    }
    if expected.len() >= 40 && patch.len() >= 40 {
        patch.starts_with(&expected) || expected.starts_with(&patch)
    } else {
        build_id_matches(&patch, &expected)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb3PackageStructure {
    /// Outer packaging folder stripped during extraction, e.g. `Xenoblade 3 Unburger SW2`.
    pub outer_root: Option<String>,
    pub romfs_bdat_ub_files: usize,
    pub romfs_bdat_gb_files: usize,
    pub romfs_bdat_other_files: usize,
    pub sortkey_present: bool,
    pub ips: Vec<IpsFile>,
    pub additional_files: Vec<String>,
    pub total_uncompressed: u64,
}

impl Xb3PackageStructure {
    pub fn is_switch2_layout(&self) -> bool {
        self.romfs_bdat_ub_files > 0
            && self.sortkey_present
            && self.romfs_bdat_gb_files == 0
            && self.romfs_bdat_other_files == 0
            && !self.ips.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb3ValidatedPackage {
    pub archive_sha256: String,
    pub archive_bytes: u64,
    pub structure: Xb3PackageStructure,
    pub ips_build_ids: Vec<String>,
    pub build_id_compatible: bool,
    /// True when the archive is the pinned v0.5.0 asset and its digest/size match.
    pub pinned_release_verified: bool,
    pub reason: Option<String>,
}

impl Xb3ValidatedPackage {
    pub fn compatible(&self) -> bool {
        self.structure.is_switch2_layout() && self.build_id_compatible && self.reason.is_none()
    }
}

/// Inspect an XB3 UNBURGER archive without writing anything. The expected Build ID is the
/// installed `main` NSO Build ID (40 or 64 hex).
pub fn inspect_archive(
    path: &Path,
    expected_build_id: Option<&str>,
) -> Result<Xb3ValidatedPackage, ArchiveError> {
    let archive_bytes = fs::metadata(path)
        .map_err(|e| ArchiveError::Io(e.to_string()))?
        .len();
    let archive_sha256 = file_sha256(path).map_err(|e| ArchiveError::Io(e.to_string()))?;
    let file = File::open(path).map_err(|e| ArchiveError::Io(e.to_string()))?;
    let mut archive = ZipArchive::new(file).map_err(|e| ArchiveError::Zip(e.to_string()))?;
    let (entries, outer) = collect_entries(&mut archive)?;

    let mut ub = 0usize;
    let mut gb = 0usize;
    let mut other_bdat = 0usize;
    let mut sortkey = false;
    let mut ips = Vec::new();
    let mut additional = Vec::new();
    let mut total = 0u64;

    for entry in &entries {
        if entry.is_dir {
            continue;
        }
        total = total.saturating_add(entry.size);
        let Some(rel) = strip_outer(&entry.rel, outer.as_deref()) else {
            continue;
        };
        let name = rel.to_string_lossy().replace('\\', "/");
        if name.eq_ignore_ascii_case("romfs/bdat/ub/sortkey.bin") {
            sortkey = true;
            continue;
        }
        if name.starts_with("romfs/bdat/ub/") {
            if name.to_ascii_lowercase().ends_with(".bdat") {
                ub += 1;
            } else {
                additional.push(name);
            }
            continue;
        }
        if name.starts_with("romfs/bdat/gb/") {
            gb += 1;
            continue;
        }
        if name.starts_with("romfs/bdat/") {
            other_bdat += 1;
            continue;
        }
        if let Some(file_name) = name.strip_prefix("exefs/") {
            if file_name.contains('/') || !file_name.to_ascii_lowercase().ends_with(".ips") {
                additional.push(name);
                continue;
            }
            let stem = Path::new(file_name)
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or_default();
            let mut data = Vec::new();
            archive
                .by_index(entry.index)
                .map_err(|err| ArchiveError::Zip(err.to_string()))?
                .read_to_end(&mut data)
                .map_err(|err| ArchiveError::Io(err.to_string()))?;
            let info = parse_ips(&data, stem).map_err(ArchiveError::Incompatible)?;
            ips.push(IpsFile {
                zip_path: entry.zip_name.clone(),
                file_name: file_name.to_string(),
                info,
            });
            continue;
        }
        if !name.is_empty() {
            additional.push(name);
        }
    }

    let ips_build_ids: Vec<String> = ips
        .iter()
        .map(|ips| ips.info.build_id.to_ascii_uppercase())
        .collect();
    let build_id_compatible = match expected_build_id {
        Some(expected) => ips
            .iter()
            .any(|ips| xb3_build_id_matches(&ips.info.build_id, expected)),
        None => true,
    };
    let pinned_release_verified = archive_sha256.eq_ignore_ascii_case(RELEASE_050_SHA256)
        && archive_bytes == RELEASE_050_BYTES;

    let structure = Xb3PackageStructure {
        outer_root: outer.map(|path| path.to_string_lossy().into_owned()),
        romfs_bdat_ub_files: ub,
        romfs_bdat_gb_files: gb,
        romfs_bdat_other_files: other_bdat,
        sortkey_present: sortkey,
        ips,
        additional_files: additional,
        total_uncompressed: total,
    };

    let reason = if !structure.is_switch2_layout() {
        Some(
            if structure.romfs_bdat_gb_files > 0 || structure.romfs_bdat_other_files > 0 {
                "not the Switch 2 layout: XB3 Switch 2 uses romfs/bdat/ub + sortkey.bin; romfs/bdat/gb or romfs/bdat/jp belongs to a different edition".into()
            } else if structure.ips.is_empty() {
                "missing exefs/<build-id>.ips; the Switch 1 archive has no IPS and is never used for the Switch 2 recomp".into()
            } else if !structure.sortkey_present {
                "missing romfs/bdat/ub/sortkey.bin; the Switch 2 BDAT override is incomplete".into()
            } else {
                "missing romfs/bdat/ub/*.bdat; not a Switch 2 UNBURGER archive".into()
            },
        )
    } else if !build_id_compatible {
        Some(format!(
            "the IPS targets {:?}, not this dump's main Build ID {}",
            ips_build_ids,
            expected_build_id.unwrap_or("<unknown>")
        ))
    } else {
        None
    };

    Ok(Xb3ValidatedPackage {
        archive_sha256,
        archive_bytes,
        structure,
        ips_build_ids,
        build_id_compatible,
        pinned_release_verified,
        reason,
    })
}

/// Extract an already-validated XB3 archive into `dest`. Files are written mode 0644 and are
/// never executed. The caller extracts into staging and swaps it into `mods/` afterwards.
pub fn extract_archive(path: &Path, dest: &Path) -> Result<Xb3PackageStructure, ArchiveError> {
    let file = File::open(path).map_err(|e| ArchiveError::Io(e.to_string()))?;
    let mut archive = ZipArchive::new(file).map_err(|e| ArchiveError::Zip(e.to_string()))?;
    let (entries, outer) = collect_entries(&mut archive)?;
    fs::create_dir_all(dest).map_err(|e| ArchiveError::Io(e.to_string()))?;
    for entry in &entries {
        let Some(rel) = strip_outer(&entry.rel, outer.as_deref()) else {
            continue;
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let out = dest.join(rel);
        if entry.is_dir {
            fs::create_dir_all(&out).map_err(|err| ArchiveError::Io(err.to_string()))?;
            continue;
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent).map_err(|err| ArchiveError::Io(err.to_string()))?;
        }
        let mut source = archive
            .by_index(entry.index)
            .map_err(|err| ArchiveError::Zip(err.to_string()))?;
        let mut target = File::create(&out).map_err(|err| ArchiveError::Io(err.to_string()))?;
        io::copy(&mut source, &mut target).map_err(|err| ArchiveError::Io(err.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&out, fs::Permissions::from_mode(0o644));
        }
    }
    Ok(inspect_archive(path, None)?.structure)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb3CompatibilityContext {
    pub game_version: String,
    pub main_build_id: String,
}

impl Xb3CompatibilityContext {
    pub fn new(main_build_id: impl Into<String>) -> Self {
        Self {
            game_version: TARGET_GAME_VERSION.into(),
            main_build_id: main_build_id.into(),
        }
    }
}

/// A probe of one downloaded candidate. Tests use a fake so selection is exercised without a
/// network or a real archive.
pub trait Xb3CandidateProbe {
    fn probe(
        &mut self,
        release: &GithubRelease,
        asset: &GithubAsset,
    ) -> Result<ProbeResult, String>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb3SelectedRelease {
    pub release: GithubRelease,
    pub asset: GithubAsset,
    pub probe: ProbeResult,
    pub skipped_newer: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Xb3SelectionError {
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

impl std::fmt::Display for Xb3SelectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoReleases => write!(f, "the Xenoblade 3 UNBURGER repository has no releases"),
            Self::NoSwitch2Candidates { searched } => write!(
                f,
                "no Switch 2 XB3 UNBURGER asset (Xenoblade-3-Unburger-Switch2-*.zip) was found in {searched} release(s); a Switch 1 archive is never used"
            ),
            Self::AmbiguousCompatible { release, assets } => write!(
                f,
                "release {release} contains more than one compatible Switch 2 XB3 UNBURGER asset ({}); refusing to guess",
                assets.join(", ")
            ),
            Self::NoCompatibleSwitch2 { searched } => write!(
                f,
                "no compatible Switch 2 XB3 UNBURGER archive was found in {} release(s); the IPS Build ID does not match this game dump ({})",
                searched.len(),
                searched.join(", ")
            ),
        }
    }
}

impl std::error::Error for Xb3SelectionError {}

/// Strict selection over releases sorted newest-first. Switch 1 assets are never probed.
pub fn select_compatible_release(
    releases: &[GithubRelease],
    probe: &mut dyn Xb3CandidateProbe,
) -> Result<Xb3SelectedRelease, Xb3SelectionError> {
    if releases.is_empty() {
        return Err(Xb3SelectionError::NoReleases);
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
                return Ok(Xb3SelectedRelease {
                    release: release.clone(),
                    asset: asset.clone(),
                    probe: result,
                    skipped_newer,
                });
            }
            _ => {
                return Err(Xb3SelectionError::AmbiguousCompatible {
                    release: release.tag_name.clone(),
                    assets: compatible.iter().map(|(a, _)| a.name.clone()).collect(),
                })
            }
        }
    }

    if !saw_switch2 {
        Err(Xb3SelectionError::NoSwitch2Candidates { searched })
    } else {
        Err(Xb3SelectionError::NoCompatibleSwitch2 {
            searched: searched_tags,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Xb3TranslationChoice {
    Original,
    LatestCompatible,
    /// Newest compatible official release with fresh metadata and a fresh archive download.
    ForceLatest,
    Release(String),
    LocalArchive(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb3SelectedPackage {
    pub path: PathBuf,
    pub release: Option<GithubRelease>,
    pub asset: Option<GithubAsset>,
    pub validated: Xb3ValidatedPackage,
    pub source: String,
    pub skipped_newer: bool,
    /// How the installation should follow the repository after this package is applied.
    pub update_policy: UpdatePolicy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb3Paths {
    pub install_root: PathBuf,
    pub mods: PathBuf,
    pub mod_dir: PathBuf,
    pub exefs: PathBuf,
    pub patched_exefs: PathBuf,
    pub ini: PathBuf,
    pub manifest: PathBuf,
    pub work: PathBuf,
    pub staging: PathBuf,
    pub archives: PathBuf,
    pub downloads: PathBuf,
}

impl Xb3Paths {
    pub fn new(install_root: impl Into<PathBuf>) -> Self {
        let root: PathBuf = install_root.into();
        let work = root.join("work").join("unburger");
        Self {
            mods: root.join("mods"),
            mod_dir: root.join("mods").join(MOD_DIR_NAME),
            exefs: root.join("exefs"),
            patched_exefs: root.join("build").join("exefs-patched"),
            ini: root.join("nxrt.ini"),
            manifest: root.join("build").join("xb3-unburger.json"),
            archives: work.join("archives"),
            staging: work.join("staging"),
            downloads: work.join("downloads"),
            work,
            install_root: root,
        }
    }

    /// The vanilla ExeFS the IPS patcher reads. The GUI `.nup` import writes the Switch 2 layout
    /// under `<install>/nup_dump` (`nup_dump/exefs`); an install promoted by the upstream bridge
    /// keeps a root `exefs` junction; a legacy dump may use `nup_dump/base/exefs` or
    /// `dump/exefs`. The first existing `main` wins and the vanilla tree is only read.
    pub fn exefs_source(&self) -> PathBuf {
        [
            self.exefs.join("main"),
            self.install_root
                .join("nup_dump")
                .join("exefs")
                .join("main"),
            self.install_root
                .join("nup_dump")
                .join("base")
                .join("exefs")
                .join("main"),
            self.install_root.join("dump").join("exefs").join("main"),
        ]
        .into_iter()
        .find(|candidate| candidate.is_file())
        .and_then(|candidate| candidate.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| self.exefs.clone())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Xb3Installed {
    pub version: String,
    pub release_tag: String,
    pub asset_name: String,
    pub source: String,
    pub archive_sha256: String,
    pub archive_bytes: u64,
    pub payload_sha256: String,
    pub romfs_sha256: String,
    pub ips: Vec<IpsRecord>,
    pub target_build_id: String,
    pub game_version: String,
    pub mod_name: String,
    pub enabled: bool,
    pub required_language: String,
    pub bdat_files: usize,
    pub sortkey_present: bool,
    pub installed_at: String,
    /// How this installation follows the repository. Legacy manifests omit it and the provider
    /// infers the policy from `source`.
    #[serde(default)]
    pub update_policy: UpdatePolicy,
}

impl Xb3Installed {
    /// The policy to apply when a newer release is discovered. A legacy `github-release` record
    /// follows the newest compatible release; anything explicitly local stays local.
    pub fn effective_update_policy(&self) -> UpdatePolicy {
        match &self.update_policy {
            UpdatePolicy::Unknown => {
                if self.source.contains("local") {
                    UpdatePolicy::LocalArchive
                } else {
                    UpdatePolicy::LatestCompatible
                }
            }
            policy => policy.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Xb3Language {
    pub required: String,
    pub previous: Option<String>,
    pub changed_by_unburger: bool,
    pub current: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Xb3Manifest {
    pub schema: u32,
    pub provider: String,
    pub repo_url: String,
    pub target_game_version: String,
    pub target_build_id: String,
    pub installed: Option<Xb3Installed>,
    pub previous: Option<Xb3Installed>,
    pub language: Xb3Language,
}

pub fn read_manifest(path: &Path) -> Xb3Manifest {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(|| Xb3Manifest {
            schema: 1,
            provider: REPO.into(),
            repo_url: REPO_URL.into(),
            target_game_version: TARGET_GAME_VERSION.into(),
            target_build_id: TARGET_BUILD_ID_40.into(),
            installed: None,
            previous: None,
            language: Xb3Language {
                required: REQUIRED_LANGUAGE.into(),
                ..Xb3Language::default()
            },
        })
}

pub fn write_manifest(path: &Path, manifest: &Xb3Manifest) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let mut text = serde_json::to_string_pretty(manifest).map_err(|error| error.to_string())?;
    text.push('\n');
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, text).map_err(|error| error.to_string())?;
    fs::rename(&temporary, path).map_err(|error| error.to_string())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb3InstallOutcome {
    pub installed: Xb3Installed,
    pub patch: PatchState,
    pub language_restore: LanguageRestore,
}

pub struct Xb3Provider {
    paths: Xb3Paths,
    python: PathBuf,
    payload_root: PathBuf,
    http: Box<dyn HttpClient>,
    runner: Box<dyn CommandRunner>,
}

impl Xb3Provider {
    pub fn new(
        paths: Xb3Paths,
        python: impl Into<PathBuf>,
        payload_root: impl Into<PathBuf>,
    ) -> Self {
        Self {
            paths,
            python: python.into(),
            payload_root: payload_root.into(),
            http: Box::new(UreqHttp),
            runner: Box::new(SystemRunner),
        }
    }

    pub fn with_io(
        paths: Xb3Paths,
        python: impl Into<PathBuf>,
        payload_root: impl Into<PathBuf>,
        http: Box<dyn HttpClient>,
        runner: Box<dyn CommandRunner>,
    ) -> Self {
        Self {
            paths,
            python: python.into(),
            payload_root: payload_root.into(),
            http,
            runner,
        }
    }

    pub fn paths(&self) -> &Xb3Paths {
        &self.paths
    }

    pub fn fetch_releases(&self) -> Result<Vec<GithubRelease>, String> {
        let text = self.http.get_text(RELEASES_API)?;
        serde_json::from_str(&text)
            .map_err(|error| format!("GitHub XB3 releases JSON could not be parsed: {error}"))
    }

    /// Select a local archive. The IPS Build ID must match the installed `main`.
    pub fn select_local(
        &self,
        path: &Path,
        ctx: &Xb3CompatibilityContext,
    ) -> Result<Xb3SelectedPackage, String> {
        let validated =
            inspect_archive(path, Some(&ctx.main_build_id)).map_err(|e| e.to_string())?;
        if !validated.compatible() {
            return Err(format!(
                "local archive is not a compatible Switch 2 XB3 UNBURGER package: {}",
                validated
                    .reason
                    .clone()
                    .unwrap_or_else(|| "unknown reason".into())
            ));
        }
        Ok(Xb3SelectedPackage {
            path: path.to_path_buf(),
            release: None,
            asset: None,
            validated,
            source: "local-archive".into(),
            skipped_newer: false,
            update_policy: UpdatePolicy::LocalArchive,
        })
    }

    /// Select and download according to [`Xb3TranslationChoice`]. Only the official repository is
    /// contacted. A Switch 1 asset is never a candidate or a fallback.
    pub fn select(
        &self,
        choice: &Xb3TranslationChoice,
        ctx: &Xb3CompatibilityContext,
    ) -> Result<Xb3SelectedPackage, String> {
        let update_policy = match choice {
            Xb3TranslationChoice::Original => UpdatePolicy::Unknown,
            Xb3TranslationChoice::LatestCompatible | Xb3TranslationChoice::ForceLatest => {
                UpdatePolicy::LatestCompatible
            }
            Xb3TranslationChoice::Release(tag) => UpdatePolicy::Pinned(tag.clone()),
            Xb3TranslationChoice::LocalArchive(_) => UpdatePolicy::LocalArchive,
        };
        match choice {
            Xb3TranslationChoice::Original => {
                Err("the original script has no XB3 UNBURGER package to select".into())
            }
            Xb3TranslationChoice::LocalArchive(path) => self.select_local(path, ctx),
            Xb3TranslationChoice::LatestCompatible
            | Xb3TranslationChoice::ForceLatest
            | Xb3TranslationChoice::Release(_) => {
                let fresh = matches!(choice, Xb3TranslationChoice::ForceLatest);
                let mut releases = self.fetch_releases()?;
                if let Xb3TranslationChoice::Release(tag) = choice {
                    releases.retain(|release| &release.tag_name == tag);
                    if releases.is_empty() {
                        return Err(format!("XB3 UNBURGER release {tag} was not found"));
                    }
                }
                fs::create_dir_all(&self.paths.downloads).map_err(|e| e.to_string())?;
                let mut probe = DownloadProbe {
                    http: self.http.as_ref(),
                    dir: &self.paths.downloads,
                    expected_build_id: &ctx.main_build_id,
                    fresh,
                    downloaded: BTreeMap::new(),
                };
                let selected = select_compatible_release(&releases, &mut probe)
                    .map_err(|error| error.to_string())?;
                let path = probe
                    .downloaded_path(&selected.release.tag_name, &selected.asset.name)
                    .ok_or_else(|| "the selected XB3 archive was not downloaded".to_string())?;
                let validated = inspect_archive(&path, Some(&ctx.main_build_id))
                    .map_err(|error| error.to_string())?;
                if !validated.compatible() {
                    return Err(format!(
                        "selected XB3 archive failed validation: {}",
                        validated.reason.unwrap_or_else(|| "unknown".into())
                    ));
                }
                Ok(Xb3SelectedPackage {
                    path,
                    release: Some(selected.release),
                    asset: Some(selected.asset),
                    validated,
                    source: "github-release".into(),
                    skipped_newer: selected.skipped_newer,
                    update_policy,
                })
            }
        }
    }

    /// Install or update transactionally. When `enable` is true the provider also:
    ///
    /// 1. enables `UNBURGER` in `[mods]` and sets `[system] language = Japanese`;
    /// 2. runs the upstream `exefs_patch.py` against `build/exefs-patched` **before** lift.
    ///
    /// The vanilla `exefs/` and `romfs/` are only read. Nothing is executed from the archive.
    pub fn install(
        &self,
        package: &Xb3SelectedPackage,
        enable: bool,
    ) -> Result<Xb3InstallOutcome, String> {
        let context = Xb3CompatibilityContext::new(TARGET_BUILD_ID_40);
        self.validate_for_install(package, &context)?;
        if !self.paths.exefs_source().join("main").is_file() {
            return Err(format!(
                "{} is missing; import the XB3 game files before installing UNBURGER",
                self.paths.exefs_source().join("main").display()
            ));
        }
        if package
            .release
            .as_ref()
            .is_some_and(|release| release.tag_name == RELEASE_050_TAG)
            && !package.validated.pinned_release_verified
        {
            return Err(format!(
                "{} is not the pinned {RELEASE_050_TAG} archive (SHA-256 or size mismatch); refusing to install",
                package.path.display()
            ));
        }

        self.cache_archive(&package.path)?;
        let old_manifest = read_manifest(&self.paths.manifest);
        let old_ini = fs::read(&self.paths.ini).ok();
        let previous_language = mods_ini::read_language(&self.paths.ini);

        let stamp = unique_stamp();
        let stage_root = self.paths.staging.join(format!("install-{stamp}"));
        let stage_mod = stage_root.join(MOD_DIR_NAME);
        if stage_root.exists() {
            fs::remove_dir_all(&stage_root).map_err(|e| e.to_string())?;
        }
        extract_archive(&package.path, &stage_mod).map_err(|e| e.to_string())?;
        let payload_sha256 = tree_sha256(&stage_mod)?;
        let romfs_sha256 = tree_sha256(&stage_mod.join("romfs"))?;

        let backup = self.paths.work.join(format!("backup-{stamp}"));
        let had_mod = self.paths.mod_dir.exists();
        if had_mod {
            fs::create_dir_all(&self.paths.work).map_err(|e| e.to_string())?;
            fs::rename(&self.paths.mod_dir, &backup).map_err(|e| e.to_string())?;
        }

        let committed = (|| -> Result<(PatchState, LanguageRestore), String> {
            fs::create_dir_all(&self.paths.mods).map_err(|e| e.to_string())?;
            fs::rename(&stage_mod, &self.paths.mod_dir).map_err(|e| e.to_string())?;
            mods_ini::set_enabled(&self.paths.ini, MOD_DIR_NAME, enable)?;
            let language_restore = if enable {
                let previous = match old_manifest.language.changed_by_unburger {
                    true => old_manifest.language.previous.clone(),
                    false => previous_language.clone(),
                };
                mods_ini::set_language(&self.paths.ini, REQUIRED_LANGUAGE)?;
                LanguageRestore::Restore(previous.unwrap_or_else(|| "auto".into()))
            } else {
                LanguageRestore::Keep
            };
            let patch_state = if enable {
                self.apply_patches()?
            } else {
                PatchState::default()
            };
            Ok((patch_state, language_restore))
        })();

        let (patch_state, language_restore) = match committed {
            Ok(value) => value,
            Err(error) => {
                let _ = fs::remove_dir_all(&self.paths.mod_dir);
                if had_mod && backup.is_dir() {
                    let _ = fs::rename(&backup, &self.paths.mod_dir);
                }
                match old_ini {
                    Some(bytes) => {
                        let _ = fs::write(&self.paths.ini, bytes);
                    }
                    None => {
                        let _ = fs::remove_file(&self.paths.ini);
                    }
                }
                let _ = fs::remove_dir_all(&stage_root);
                return Err(error);
            }
        };

        let installed =
            self.installed_record(package, &context, enable, payload_sha256, romfs_sha256);
        let mut manifest = old_manifest.clone();
        manifest.installed = Some(installed.clone());
        manifest.previous = old_manifest.installed.clone();
        manifest.language = Xb3Language {
            required: REQUIRED_LANGUAGE.into(),
            previous: match language_restore {
                LanguageRestore::Restore(ref previous) => Some(previous.clone()),
                _ => old_manifest.language.previous.clone(),
            },
            changed_by_unburger: enable || old_manifest.language.changed_by_unburger,
            current: mods_ini::read_language(&self.paths.ini),
        };
        write_manifest(&self.paths.manifest, &manifest)?;

        let _ = fs::remove_dir_all(&stage_root);
        if had_mod {
            let _ = fs::remove_dir_all(&backup);
        }
        Ok(Xb3InstallOutcome {
            installed,
            patch: patch_state,
            language_restore,
        })
    }

    /// The explicit IPS-before-lift step. It runs the upstream patcher over `mods/` and writes
    /// only `build/exefs-patched`; it never runs lift, link or the game.
    pub fn prepare_before_lift(&self) -> Result<PatchState, String> {
        self.apply_patches()
    }

    /// Update an installed XB3 translation by comparing the actual payload. A version string
    /// alone never invalidates a build: when the effective IPS patch set is unchanged, only the
    /// RomFS payload is replaced and the patched ExeFS, lift, link and shader artifacts stay
    /// valid. A changed effective patch set uses the full transactional install path. An update
    /// never changes the enabled state; a disabled mod stays disabled. `force` marks a Force
    /// Update: it refreshes the official payload and makes the installation follow the latest
    /// compatible release again, without forcing maintenance that content does not require.
    pub fn update(
        &self,
        package: &Xb3SelectedPackage,
        enable: bool,
        force: bool,
    ) -> Result<Xb3InstallOutcome, String> {
        let context = Xb3CompatibilityContext::new(TARGET_BUILD_ID_40);
        self.validate_for_install(package, &context)?;
        let manifest = read_manifest(&self.paths.manifest);
        let Some(installed) = manifest.installed.clone() else {
            return self.install(package, enable);
        };
        let effective_enable = installed.enabled;
        let (stage_root, stage_mod, diff) = self.stage_update(package)?;

        if diff.exefs_changed {
            let _ = fs::remove_dir_all(&stage_root);
            let mut updated = package.clone();
            updated.update_policy = if force {
                UpdatePolicy::LatestCompatible
            } else {
                installed.effective_update_policy()
            };
            return self.install(&updated, effective_enable);
        }

        let payload_changed = diff.has_payload_change();
        let backup = self.paths.work.join(format!("backup-{}", unique_stamp()));
        let had_mod = self.paths.mod_dir.exists();
        if payload_changed {
            if had_mod {
                fs::create_dir_all(&self.paths.mods).map_err(|error| error.to_string())?;
                fs::rename(&self.paths.mod_dir, &backup).map_err(|error| error.to_string())?;
            }
            if let Err(error) = fs::rename(&stage_mod, &self.paths.mod_dir) {
                if had_mod {
                    let _ = fs::rename(&backup, &self.paths.mod_dir);
                }
                let _ = fs::remove_dir_all(&stage_root);
                return Err(error.to_string());
            }
        }

        let committed = (|| -> Result<Xb3Installed, String> {
            let payload_sha256 = tree_sha256(&self.paths.mod_dir)?;
            let romfs_sha256 = tree_sha256(&self.paths.mod_dir.join("romfs"))?;
            let mut updated = installed.clone();
            updated.version = package
                .release
                .as_ref()
                .map(|release| release.tag_name.clone())
                .unwrap_or_else(|| installed.version.clone());
            updated.release_tag = updated.version.clone();
            updated.asset_name = package
                .asset
                .as_ref()
                .map(|asset| asset.name.clone())
                .unwrap_or_else(|| {
                    package
                        .path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default()
                });
            updated.source = package.source.clone();
            updated.archive_sha256 = package.validated.archive_sha256.clone();
            updated.archive_bytes = package.validated.archive_bytes;
            updated.payload_sha256 = payload_sha256;
            updated.romfs_sha256 = romfs_sha256;
            updated.ips = package
                .validated
                .structure
                .ips
                .iter()
                .map(|ips| IpsRecord {
                    file_name: ips.file_name.clone(),
                    build_id: ips.info.build_id.clone(),
                    sha256: ips.info.sha256.clone(),
                    records: ips.info.records,
                    bytes: ips.info.bytes,
                })
                .collect();
            updated.enabled = effective_enable;
            updated.installed_at = timestamp();
            updated.update_policy = if force {
                UpdatePolicy::LatestCompatible
            } else {
                installed.effective_update_policy()
            };

            let mut manifest = manifest.clone();
            manifest.previous = Some(installed.clone());
            manifest.installed = Some(updated.clone());
            manifest.language.current = mods_ini::read_language(&self.paths.ini);
            self.cache_archive(&package.path)?;
            write_manifest(&self.paths.manifest, &manifest)?;
            Ok(updated)
        })();

        let updated = match committed {
            Ok(updated) => updated,
            Err(error) => {
                if payload_changed {
                    let _ = fs::remove_dir_all(&self.paths.mod_dir);
                    if had_mod && backup.is_dir() {
                        let _ = fs::rename(&backup, &self.paths.mod_dir);
                    }
                }
                let _ = fs::remove_dir_all(&stage_root);
                return Err(error);
            }
        };
        if payload_changed && had_mod {
            let _ = fs::remove_dir_all(&backup);
        }
        let _ = fs::remove_dir_all(&stage_root);

        Ok(Xb3InstallOutcome {
            installed: updated,
            // A romfs-only update leaves the patched ExeFS and the patch state valid.
            patch: patch::read_state_file(&self.paths.install_root).unwrap_or_default(),
            language_restore: LanguageRestore::Keep,
        })
    }

    /// Inspect a package without writing to the installation. The staged extraction is removed
    /// before returning; the caller sees only the content difference and its maintenance.
    pub fn plan_incremental_update(
        &self,
        package: &Xb3SelectedPackage,
    ) -> Result<UpdatePlan, String> {
        let (stage_root, _stage_mod, mut diff) = self.stage_update(package)?;
        let affected_modules = if diff.exefs_changed {
            match self.target_modules(package) {
                Ok(modules) => modules,
                Err(error) => {
                    let _ = fs::remove_dir_all(&stage_root);
                    return Err(error);
                }
            }
        } else {
            Vec::new()
        };
        diff.affected_modules = affected_modules.clone();
        let maintenance = update::plan_maintenance(&diff, false);
        let stale_artifacts = stale_artifacts(&self.paths.install_root, &affected_modules);
        let translation_only = !diff.exefs_changed;
        let _ = fs::remove_dir_all(&stage_root);
        Ok(UpdatePlan {
            diff,
            maintenance,
            affected_modules,
            stale_artifacts,
            translation_only,
        })
    }

    /// Check the repository for a newer release. The installed manifest supplies the policy and
    /// the current version; a metadata-only check never downloads a package.
    pub fn check_update(&self, manual: bool, now: u64) -> UpdateCheck {
        let manifest = read_manifest(&self.paths.manifest);
        let installed = manifest
            .installed
            .as_ref()
            .map(|installed| InstalledUpdateFacts {
                title: UpdateTitle::Xc3,
                version: installed.version.clone(),
                release_tag: installed.release_tag.clone(),
                enabled: installed.enabled,
                source: installed.source.clone(),
            });
        let policy = manifest
            .installed
            .as_ref()
            .map(Xb3Installed::effective_update_policy)
            .unwrap_or_default();
        // The release index is fetched lazily: a missing installation answers without a request
        // and a fresh automatic cache can answer for any policy. A pinned or local installation
        // still discovers a newer compatible release; its policy keeps it from being offered.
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

    /// Enable a disabled XB3 installation. It applies the current IPS and reports the language
    /// restore target; the player's voice language is never changed for XB3.
    pub fn enable(&self) -> Result<Xb3InstallOutcome, String> {
        let mut manifest = read_manifest(&self.paths.manifest);
        let installed = manifest
            .installed
            .clone()
            .ok_or_else(|| "XB3 UNBURGER is not installed".to_string())?;
        let previous_language = mods_ini::read_language(&self.paths.ini);
        mods_ini::set_enabled(&self.paths.ini, MOD_DIR_NAME, true)?;
        let previous = match manifest.language.changed_by_unburger {
            true => manifest.language.previous.clone(),
            false => previous_language.clone(),
        };
        mods_ini::set_language(&self.paths.ini, REQUIRED_LANGUAGE)?;
        let patch_state = self.apply_patches()?;
        let mut updated = installed;
        updated.enabled = true;
        manifest.installed = Some(updated.clone());
        manifest.language = Xb3Language {
            required: REQUIRED_LANGUAGE.into(),
            previous: previous.clone(),
            changed_by_unburger: true,
            current: mods_ini::read_language(&self.paths.ini),
        };
        write_manifest(&self.paths.manifest, &manifest)?;
        Ok(Xb3InstallOutcome {
            installed: updated,
            patch: patch_state,
            language_restore: LanguageRestore::Restore(previous.unwrap_or_else(|| "auto".into())),
        })
    }

    fn update_cache_path(&self) -> PathBuf {
        self.paths.work.join("update-check-xc3.json")
    }

    /// Extract a package into a fresh staging tree and compare it with the installed mod folder.
    /// The caller owns the returned stage root and must remove it.
    fn stage_update(
        &self,
        package: &Xb3SelectedPackage,
    ) -> Result<(PathBuf, PathBuf, ContentDiff), String> {
        let stamp = unique_stamp();
        let stage_root = self.paths.staging.join(format!("update-{stamp}"));
        let stage_mod = stage_root.join(MOD_DIR_NAME);
        if stage_root.exists() {
            fs::remove_dir_all(&stage_root).map_err(|error| error.to_string())?;
        }
        extract_archive(&package.path, &stage_mod).map_err(|error| error.to_string())?;
        let diff = update::diff_trees(&self.paths.mod_dir, &stage_mod)?;
        Ok((stage_root, stage_mod, diff))
    }

    fn target_modules(&self, package: &Xb3SelectedPackage) -> Result<Vec<String>, String> {
        let source = self.paths.exefs_source();
        let entries = module_files(&source)?;
        let mut modules = Vec::new();
        for ips in &package.validated.structure.ips {
            match ips::matching_module(&ips.info.build_id, &entries) {
                Some(module) => modules.push(module.to_string()),
                None => {
                    return Err(format!(
                        "IPS {} does not match any installed XB3 NSO module",
                        ips.file_name
                    ))
                }
            }
        }
        modules.sort();
        modules.dedup();
        Ok(modules)
    }

    pub fn disable(&self) -> Result<Xb3InstallOutcome, String> {
        let mut manifest = read_manifest(&self.paths.manifest);
        let installed = manifest
            .installed
            .clone()
            .ok_or_else(|| "XB3 UNBURGER is not installed".to_string())?;
        mods_ini::set_enabled(&self.paths.ini, MOD_DIR_NAME, false)?;
        let patch_state = self.apply_patches()?;
        let current = mods_ini::read_language(&self.paths.ini);
        let restore = mods_ini::restore_decision(
            current.as_deref(),
            manifest.language.previous.as_deref(),
            manifest.language.changed_by_unburger,
        );
        let mut updated = installed;
        updated.enabled = false;
        manifest.installed = Some(updated.clone());
        manifest.language.current = current;
        write_manifest(&self.paths.manifest, &manifest)?;
        Ok(Xb3InstallOutcome {
            installed: updated,
            patch: patch_state,
            language_restore: restore,
        })
    }

    pub fn uninstall(&self, restore_language: bool) -> Result<LanguageRestore, String> {
        let mut manifest = read_manifest(&self.paths.manifest);
        let previous = manifest.installed.take();
        mods_ini::set_enabled(&self.paths.ini, MOD_DIR_NAME, false)?;
        mods_ini::remove_mod(&self.paths.ini, MOD_DIR_NAME)?;
        if self.paths.mod_dir.exists() {
            fs::remove_dir_all(&self.paths.mod_dir).map_err(|e| e.to_string())?;
        }
        let patch_state = self.apply_patches()?;
        let current = mods_ini::read_language(&self.paths.ini);
        let restore = mods_ini::restore_decision(
            current.as_deref(),
            manifest.language.previous.as_deref(),
            manifest.language.changed_by_unburger,
        );
        if restore_language {
            if let LanguageRestore::Restore(value) = &restore {
                mods_ini::set_language(&self.paths.ini, value)?;
            }
        }
        manifest.previous = previous;
        manifest.language.current = mods_ini::read_language(&self.paths.ini);
        write_manifest(&self.paths.manifest, &manifest)?;
        let _ = patch_state;
        Ok(restore)
    }

    /// Remove interrupted staging trees. Never removes `mods/` or a completed installation.
    pub fn recover(&self) -> Result<bool, String> {
        let mut recovered = false;
        if self.paths.staging.exists() {
            for entry in fs::read_dir(&self.paths.staging)
                .map_err(|e| e.to_string())?
                .flatten()
            {
                let path = entry.path();
                if path.is_dir() {
                    fs::remove_dir_all(&path).map_err(|e| e.to_string())?;
                    recovered = true;
                }
            }
        }
        Ok(recovered)
    }

    fn validate_for_install(
        &self,
        package: &Xb3SelectedPackage,
        context: &Xb3CompatibilityContext,
    ) -> Result<(), String> {
        if !package.validated.compatible() {
            return Err(format!(
                "selected XB3 archive failed validation: {}",
                package
                    .validated
                    .reason
                    .clone()
                    .unwrap_or_else(|| "unknown".into())
            ));
        }
        if !package
            .validated
            .ips_build_ids
            .iter()
            .any(|build_id| xb3_build_id_matches(build_id, &context.main_build_id))
        {
            return Err(format!(
                "the XB3 IPS targets {:?}, not the installed main Build ID {}",
                package.validated.ips_build_ids, context.main_build_id
            ));
        }
        // The archive is re-read from disk: the selection result is evidence, not authority.
        let current = inspect_archive(&package.path, Some(&context.main_build_id))
            .map_err(|error| error.to_string())?;
        if !current.compatible() {
            return Err(format!(
                "the XB3 archive changed since selection: {}",
                current.reason.unwrap_or_else(|| "incompatible".into())
            ));
        }
        Ok(())
    }

    fn apply_patches(&self) -> Result<PatchState, String> {
        // XB3 `main` carries two IPS32 code caves in the padding between text and rodata; the
        // upstream patcher only accepts records inside a declared segment. Stage a text-only
        // widening of `main` (image bytes untouched) so the unmodified upstream script can place
        // every record. A tampered or unexpected module fails closed here, before any write.
        let staged = self.stage_placeable_exefs()?;
        let command = patch::invocation_with_exefs(
            &self.python,
            &self.payload_root,
            &self.paths.install_root,
            &staged,
            false,
        );
        patch::apply(self.runner.as_ref(), &command)
    }

    /// The ExeFS the patcher must read. Normally the vanilla tree; when the UNBURGER IPS needs the
    /// text/rodata padding for `main`, a rewritten copy under `work/unburger/exefs-staged` whose
    /// `main` has only its text `dsize` extended. Other modules are hard-linked (or copied) so the
    /// tree stays flat, exactly like `build/exefs-patched`.
    fn stage_placeable_exefs(&self) -> Result<PathBuf, String> {
        let source = self.paths.exefs_source();
        let ips = self.active_ips_for_main(&source)?;
        let Some(ips) = ips else {
            return Ok(source);
        };
        let data = fs::read(source.join("main"))
            .map_err(|error| format!("cannot read {}: {error}", source.join("main").display()))?;
        let records = ips::record_ranges(&ips)?;
        let widened = match xb3_nso::widen_text_for_ips(&data, &records)? {
            Some(widened) if widened.widened() => widened,
            _ => return Ok(source),
        };
        let staged = self.paths.work.join("exefs-staged");
        if staged.exists() {
            fs::remove_dir_all(&staged).map_err(|error| error.to_string())?;
        }
        fs::create_dir_all(&staged).map_err(|error| error.to_string())?;
        copy_exefs_flat(&source, &staged, &widened)?;
        Ok(staged)
    }

    /// The IPS payload of the enabled and matching UNBURGER archive, when there is one.
    fn active_ips_for_main(&self, source: &Path) -> Result<Option<Vec<u8>>, String> {
        let Some(build_id) = ips::read_nso_build_id(&source.join("main")) else {
            return Ok(None);
        };
        if !mods_ini::read_mods(&self.paths.ini).enabled(MOD_DIR_NAME) {
            return Ok(None);
        }
        let mod_exefs = self.paths.mod_dir.join("exefs");
        let Ok(entries) = fs::read_dir(&mod_exefs) else {
            return Ok(None);
        };
        let mut candidates: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .and_then(|value| value.to_str())
                    .is_some_and(|value| value.eq_ignore_ascii_case("ips"))
            })
            .collect();
        candidates.sort();
        for path in candidates {
            let stem = path
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or_default();
            if !build_id_matches(stem, &build_id) {
                continue;
            }
            let data = fs::read(&path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            return Ok(Some(data));
        }
        Ok(None)
    }

    fn cache_archive(&self, path: &Path) -> Result<(), String> {
        let sha = file_sha256(path).map_err(|e| e.to_string())?;
        fs::create_dir_all(&self.paths.archives).map_err(|e| e.to_string())?;
        let destination = self.paths.archives.join(format!("{sha}.zip"));
        if destination.is_file() {
            return Ok(());
        }
        fs::copy(path, &destination).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn installed_record(
        &self,
        package: &Xb3SelectedPackage,
        context: &Xb3CompatibilityContext,
        enabled: bool,
        payload_sha256: String,
        romfs_sha256: String,
    ) -> Xb3Installed {
        let structure = &package.validated.structure;
        let ips = structure
            .ips
            .iter()
            .map(|ips| IpsRecord {
                file_name: ips.file_name.clone(),
                build_id: ips.info.build_id.clone(),
                sha256: ips.info.sha256.clone(),
                records: ips.info.records,
                bytes: ips.info.bytes,
            })
            .collect();
        Xb3Installed {
            version: package
                .release
                .as_ref()
                .map(|release| release.tag_name.clone())
                .unwrap_or_else(|| "local".into()),
            release_tag: package
                .release
                .as_ref()
                .map(|release| release.tag_name.clone())
                .unwrap_or_else(|| "local".into()),
            asset_name: package
                .asset
                .as_ref()
                .map(|asset| asset.name.clone())
                .unwrap_or_else(|| {
                    package
                        .path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default()
                }),
            source: package.source.clone(),
            archive_sha256: package.validated.archive_sha256.clone(),
            archive_bytes: package.validated.archive_bytes,
            payload_sha256,
            romfs_sha256,
            ips,
            target_build_id: context.main_build_id.to_ascii_lowercase(),
            game_version: context.game_version.clone(),
            mod_name: MOD_DIR_NAME.into(),
            enabled,
            required_language: REQUIRED_LANGUAGE.into(),
            bdat_files: structure.romfs_bdat_ub_files,
            sortkey_present: structure.sortkey_present,
            installed_at: timestamp(),
            update_policy: package.update_policy.clone(),
        }
    }
}

struct DownloadProbe<'a> {
    http: &'a dyn HttpClient,
    dir: &'a Path,
    expected_build_id: &'a str,
    fresh: bool,
    downloaded: BTreeMap<String, PathBuf>,
}

impl DownloadProbe<'_> {
    fn downloaded_path(&self, tag: &str, asset: &str) -> Option<PathBuf> {
        self.downloaded.get(&format!("{tag}/{asset}")).cloned()
    }
}

impl Xb3CandidateProbe for DownloadProbe<'_> {
    fn probe(
        &mut self,
        release: &GithubRelease,
        asset: &GithubAsset,
    ) -> Result<ProbeResult, String> {
        let destination = if self.fresh {
            self.dir
                .join(format!("force-{}-{}", unique_stamp(), asset.name))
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
        let validated = inspect_archive(&destination, Some(self.expected_build_id))
            .map_err(|error| error.to_string())?;
        let pinned = release.tag_name != RELEASE_050_TAG || validated.pinned_release_verified;
        let reason = if !pinned {
            Some(format!(
                "the {RELEASE_050_TAG} archive does not match its published SHA-256/size"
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

/// Mirror an ExeFS directory into `dest`, substituting the widened `main`. Other modules are
/// hard-linked when possible so the staging tree costs nothing and the vanilla tree is never
/// written; a hard link is a read-only alias, and the patcher only reads it.
fn copy_exefs_flat(source: &Path, dest: &Path, widened: &WidenedMain) -> Result<(), String> {
    let modules: std::collections::BTreeSet<&str> = [
        "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
    ]
    .into_iter()
    .collect();
    for entry in fs::read_dir(source)
        .map_err(|error| format!("cannot list {}: {error}", source.display()))?
        .flatten()
    {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("");
        if name == "main" {
            continue;
        }
        if !modules.contains(name) && !name.ends_with(".npdm") {
            continue;
        }
        let target = dest.join(name);
        if fs::hard_link(&path, &target).is_err() {
            fs::copy(&path, &target).map_err(|error| {
                format!(
                    "cannot copy {} to {}: {error}",
                    path.display(),
                    target.display()
                )
            })?;
        }
    }
    fs::write(dest.join("main"), &widened.bytes)
        .map_err(|error| format!("cannot write the staged main: {error}"))?;
    Ok(())
}

/// The vanilla NSO modules the IPS filenames can match, as `(name, path)`. Only files are
/// returned, sorted by name for a stable result.
fn module_files(exefs: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let mut modules = Vec::new();
    let entries =
        fs::read_dir(exefs).map_err(|error| format!("cannot list {}: {error}", exefs.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_string();
        if name.ends_with(".npdm") || !exefs_nso_like(&name) {
            continue;
        }
        modules.push((name, path));
    }
    modules.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(modules)
}

fn exefs_nso_like(name: &str) -> bool {
    matches!(
        name,
        "main" | "sdk" | "subsdk0" | "subsdk1" | "subsdk2" | "subsdk3" | "rtld"
    )
}

/// The build products a changed patch set invalidates for the affected modules.
fn stale_artifacts(install: &Path, modules: &[String]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for module in modules {
        out.push(install.join("build").join("lift").join(module));
        out.push(install.join("build").join("obj-zig").join(module));
    }
    if !modules.is_empty() {
        out.push(install.join("build").join("obj-zig-linux"));
        out.push(install.join("xc3_boot"));
    }
    out
}

fn unique_stamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}
fn timestamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().to_string())
        .unwrap_or_else(|_| "0".into())
}

fn tree_sha256(root: &Path) -> Result<String, String> {
    let mut files = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
        for entry in fs::read_dir(dir)?.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out)?;
            } else if path.is_file() {
                out.push(path);
            }
        }
        Ok(())
    }
    walk(root, &mut files).map_err(|error| error.to_string())?;
    files.sort();
    let mut hasher = Sha256::new();
    for path in files {
        let relative = path.strip_prefix(root).unwrap_or(&path);
        hasher.update(relative.to_string_lossy().as_bytes());
        hasher.update(b"\0");
        let bytes = fs::read(&path).map_err(|error| error.to_string())?;
        hasher.update(sha256_hex(&bytes).as_bytes());
        hasher.update(b"\n");
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Mutex;
    use zip::write::SimpleFileOptions;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xb3-unburger-{}-{tag}-{}",
                std::process::id(),
                unique_stamp()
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
        for index in 0..7u32 {
            data.extend_from_slice(&(0x20 + index * 4).to_be_bytes());
            data.extend_from_slice(&2u16.to_be_bytes());
            data.extend_from_slice(&[0xAA, 0xBB]);
        }
        data.extend_from_slice(b"EEOF");
        data
    }

    fn write_zip(path: &Path, entries: &[(String, Vec<u8>)]) {
        let file = File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in entries {
            zip.start_file(name.clone(), options).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap();
    }

    fn xb3_zip(path: &Path) {
        write_zip(
            path,
            &[
                (
                    "Xenoblade 3 Unburger SW2/romfs/bdat/ub/a_ms.bdat".into(),
                    b"BDAT".to_vec(),
                ),
                (
                    "Xenoblade 3 Unburger SW2/romfs/bdat/ub/sortkey.bin".into(),
                    b"SORT".to_vec(),
                ),
                (
                    "Xenoblade 3 Unburger SW2/exefs/D93B70BCB9347C11C815F29B6F18BDA0C4ACBEF1.ips"
                        .into(),
                    ips32_bytes(),
                ),
                (
                    "Xenoblade 3 Unburger SW2/README.txt".into(),
                    b"note".to_vec(),
                ),
            ],
        );
    }

    struct FakeRunner {
        states: Mutex<Vec<String>>,
        seen: Mutex<Vec<String>>,
    }

    impl FakeRunner {
        fn new() -> Self {
            Self {
                states: Mutex::new(vec![
                    r#"{"active":true,"modules":{"main":"abc"},"applied":[{"module":"main","source":"exefs/D93B.ips","records":7,"build_id":"D93B"}],"unmatched":[]}"#.into(),
                    r#"{"active":false,"modules":{},"applied":[],"unmatched":[]}"#.into(),
                    r#"{"active":false,"modules":{},"applied":[],"unmatched":[]}"#.into(),
                ]),
                seen: Mutex::new(Vec::new()),
            }
        }

        fn commands(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, command: &patch::PatchCommand) -> Result<String, String> {
            self.seen.lock().unwrap().push(command.args.join(" "));
            let mut states = self.states.lock().unwrap();
            if states.is_empty() {
                Ok(r#"{"active":false,"modules":{},"applied":[],"unmatched":[]}"#.into())
            } else {
                Ok(states.remove(0))
            }
        }
    }

    struct FakeHttp {
        releases: Option<String>,
        archives: BTreeMap<String, Vec<u8>>,
    }

    impl HttpClient for FakeHttp {
        fn get_text(&self, _url: &str) -> Result<String, String> {
            self.releases
                .clone()
                .ok_or_else(|| "no network in this test".into())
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

    fn install_root(root: &Path) -> Xb3Paths {
        let paths = Xb3Paths::new(root);
        for module in [
            "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
        ] {
            let file = paths.exefs.join(module);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, b"NSO0").unwrap();
        }
        fs::write(
            &paths.ini,
            b"[system]\nlanguage = English\n\n[mods]\norder = other\n",
        )
        .unwrap();
        paths
    }

    #[test]
    fn accepts_the_xb3_switch2_layout_and_rejects_the_other_editions() {
        let dir = TempDir::new("layout");
        let good = dir.path().join("good.zip");
        xb3_zip(&good);
        let package = inspect_archive(&good, Some(TARGET_BUILD_ID_40)).unwrap();
        assert!(package.compatible(), "{:?}", package.reason);
        assert_eq!(package.structure.romfs_bdat_ub_files, 1);
        assert!(package.structure.sortkey_present);
        assert_eq!(package.structure.ips.len(), 1);
        assert_eq!(package.structure.ips[0].info.records, 7);
        // 7 compact records; the real v0.5.0 IPS32 is 1099 bytes.
        assert_eq!(package.structure.ips[0].info.bytes, 65);
        assert_eq!(package.structure.additional_files, vec!["README.txt"]);

        let switch1 = dir.path().join("switch1.zip");
        write_zip(
            &switch1,
            &[(
                "Xenoblade 3 Unburger/romfs/bdat/jp/a_ms.bdat".into(),
                b"BDAT".to_vec(),
            )],
        );
        let package = inspect_archive(&switch1, None).unwrap();
        assert!(!package.compatible());
        assert!(package.reason.unwrap().contains("Switch 2 layout"));

        let gb = dir.path().join("gb.zip");
        write_zip(
            &gb,
            &[
                ("root/romfs/bdat/ub/a_ms.bdat".into(), b"BDAT".to_vec()),
                ("root/romfs/bdat/ub/sortkey.bin".into(), b"S".to_vec()),
                ("root/romfs/bdat/gb/a_ms.bdat".into(), b"BDAT".to_vec()),
                (
                    "root/exefs/D93B70BCB9347C11C815F29B6F18BDA0C4ACBEF1.ips".into(),
                    ips32_bytes(),
                ),
            ],
        );
        let package = inspect_archive(&gb, None).unwrap();
        assert!(!package.compatible());
        assert!(package.reason.unwrap().contains("romfs/bdat/gb"));
    }

    #[test]
    fn rejects_a_switch2_archive_whose_ips_targets_another_build() {
        let dir = TempDir::new("build-id");
        let zip = dir.path().join("mismatch.zip");
        write_zip(
            &zip,
            &[
                ("root/romfs/bdat/ub/a.bdat".into(), b"BDAT".to_vec()),
                ("root/romfs/bdat/ub/sortkey.bin".into(), b"S".to_vec()),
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

    #[test]
    fn installs_transactionally_sets_japanese_and_applies_ips_before_lift() {
        let dir = TempDir::new("install");
        let paths = install_root(dir.path());
        let zip = dir.path().join("xb3.zip");
        xb3_zip(&zip);
        let package = inspect_archive(&zip, Some(TARGET_BUILD_ID_40)).unwrap();
        assert!(package.compatible());
        let selected = Xb3SelectedPackage {
            path: zip,
            release: None,
            asset: None,
            validated: package,
            source: "test".into(),
            skipped_newer: false,
            update_policy: UpdatePolicy::LocalArchive,
        };
        let provider = Xb3Provider::with_io(
            paths.clone(),
            "python3",
            dir.path().join("app"),
            Box::new(FakeHttp {
                releases: None,
                archives: BTreeMap::new(),
            }),
            Box::new(FakeRunner::new()),
        );
        let outcome = provider.install(&selected, true).unwrap();
        assert_eq!(outcome.installed.bdat_files, 1);
        assert!(outcome.installed.sortkey_present);
        assert_eq!(outcome.installed.ips.len(), 1);
        assert!(outcome.installed.enabled);
        assert!(paths.mod_dir.join("romfs/bdat/ub/a_ms.bdat").is_file());
        assert!(paths.mod_dir.join("romfs/bdat/ub/sortkey.bin").is_file());
        assert!(paths
            .mod_dir
            .join("exefs/D93B70BCB9347C11C815F29B6F18BDA0C4ACBEF1.ips")
            .is_file());
        assert_eq!(
            mods_ini::read_language(&paths.ini).as_deref(),
            Some(REQUIRED_LANGUAGE)
        );
        assert!(mods_ini::read_mods(&paths.ini).enabled(MOD_DIR_NAME));
        let manifest = read_manifest(&paths.manifest);
        assert_eq!(
            manifest.installed.as_ref().unwrap().archive_sha256,
            outcome.installed.archive_sha256
        );
        assert_eq!(manifest.language.required, REQUIRED_LANGUAGE);
    }

    #[test]
    fn install_records_the_patch_invocation_paths() {
        let dir = TempDir::new("patch-cmd");
        let paths = install_root(dir.path());
        let zip = dir.path().join("xb3.zip");
        xb3_zip(&zip);
        let package = inspect_archive(&zip, Some(TARGET_BUILD_ID_40)).unwrap();
        let selected = Xb3SelectedPackage {
            path: zip,
            release: None,
            asset: None,
            validated: package,
            source: "test".into(),
            skipped_newer: false,
            update_policy: UpdatePolicy::LocalArchive,
        };
        let runner = std::sync::Arc::new(FakeRunner::new());
        struct Shared(std::sync::Arc<FakeRunner>);
        impl CommandRunner for Shared {
            fn run(&self, command: &patch::PatchCommand) -> Result<String, String> {
                self.0.run(command)
            }
        }
        let provider = Xb3Provider::with_io(
            paths.clone(),
            "python3",
            dir.path().join("app"),
            Box::new(FakeHttp {
                releases: None,
                archives: BTreeMap::new(),
            }),
            Box::new(Shared(runner.clone())),
        );
        provider.install(&selected, true).unwrap();
        let commands = runner.commands();
        assert_eq!(commands.len(), 1);
        let command = &commands[0];
        assert!(command.contains(&paths.exefs.to_string_lossy().to_string()));
        assert!(command.contains(&paths.mods.to_string_lossy().to_string()));
        assert!(command.contains(&paths.patched_exefs.to_string_lossy().to_string()));
        assert!(command.contains(&paths.ini.to_string_lossy().to_string()));
        assert!(!command.contains("--dry-run"));
    }

    #[test]
    fn install_reads_the_switch2_nup_dump_exefs_without_a_root_link() {
        let dir = TempDir::new("nup-dump-exefs");
        let paths = Xb3Paths::new(dir.path());
        // The GUI `.nup` import writes the ExeFS under `nup_dump/`, not a root `exefs` junction.
        let dump_exefs = dir.path().join("nup_dump").join("exefs");
        for module in [
            "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
        ] {
            let file = dump_exefs.join(module);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, b"NSO0").unwrap();
        }
        fs::write(
            &paths.ini,
            b"[system]\nlanguage = English\n\n[mods]\norder = other\n",
        )
        .unwrap();
        let zip = dir.path().join("xb3.zip");
        xb3_zip(&zip);
        let package = inspect_archive(&zip, Some(TARGET_BUILD_ID_40)).unwrap();
        let selected = Xb3SelectedPackage {
            path: zip,
            release: None,
            asset: None,
            validated: package,
            source: "test".into(),
            skipped_newer: false,
            update_policy: UpdatePolicy::LocalArchive,
        };
        let runner = std::sync::Arc::new(FakeRunner::new());
        struct Shared(std::sync::Arc<FakeRunner>);
        impl CommandRunner for Shared {
            fn run(&self, command: &patch::PatchCommand) -> Result<String, String> {
                self.0.run(command)
            }
        }
        let provider = Xb3Provider::with_io(
            paths.clone(),
            "python3",
            dir.path().join("app"),
            Box::new(FakeHttp {
                releases: None,
                archives: BTreeMap::new(),
            }),
            Box::new(Shared(runner.clone())),
        );
        provider.install(&selected, true).unwrap();
        let commands = runner.commands();
        assert_eq!(commands.len(), 1);
        assert!(
            commands[0].contains(&dump_exefs.to_string_lossy().to_string()),
            "{}",
            commands[0]
        );
        assert!(commands[0].contains(&paths.patched_exefs.to_string_lossy().to_string()));
    }

    #[test]
    fn uninstall_restores_the_previous_language_and_removes_the_mod() {
        let dir = TempDir::new("uninstall");
        let paths = install_root(dir.path());
        let zip = dir.path().join("xb3.zip");
        xb3_zip(&zip);
        let package = inspect_archive(&zip, Some(TARGET_BUILD_ID_40)).unwrap();
        let selected = Xb3SelectedPackage {
            path: zip,
            release: None,
            asset: None,
            validated: package,
            source: "test".into(),
            skipped_newer: false,
            update_policy: UpdatePolicy::LocalArchive,
        };
        let provider = Xb3Provider::with_io(
            paths.clone(),
            "python3",
            dir.path().join("app"),
            Box::new(FakeHttp {
                releases: None,
                archives: BTreeMap::new(),
            }),
            Box::new(FakeRunner::new()),
        );
        provider.install(&selected, true).unwrap();
        let restore = provider.uninstall(true).unwrap();
        assert_eq!(restore, LanguageRestore::Restore("English".into()));
        assert_eq!(
            mods_ini::read_language(&paths.ini).as_deref(),
            Some("English")
        );
        assert!(!paths.mod_dir.exists());
    }

    #[test]
    fn release_selection_ignores_switch1_and_prefers_the_newest_compatible_switch2() {
        let short_switch2 = GithubRelease {
            tag_name: "V0.6.0".into(),
            name: None,
            published_at: Some("2026-12-14T00:20:34Z".into()),
            body: None,
            draft: false,
            prerelease: false,
            assets: vec![
                GithubAsset {
                    name: "Xenoblade-3-Unburger-SW1-0-6.0.zip".into(),
                    size: 1,
                    browser_download_url: "https://example.invalid/s1".into(),
                    digest: None,
                    content_type: None,
                },
                GithubAsset {
                    name: "Xenoblade-3-Unburger-SW2-0-6.0.zip".into(),
                    size: 1,
                    browser_download_url: "https://example.invalid/s2".into(),
                    digest: None,
                    content_type: None,
                },
            ],
        };
        let legacy_switch2 = GithubRelease {
            tag_name: "v0.5.0".into(),
            name: None,
            published_at: Some("2026-12-05T23:55:50Z".into()),
            body: None,
            draft: false,
            prerelease: false,
            assets: vec![
                GithubAsset {
                    name: "Xenoblade-3-Unburger-Switch1-0.5.0.zip".into(),
                    size: 1,
                    browser_download_url: "https://example.invalid/legacy-s1".into(),
                    digest: None,
                    content_type: None,
                },
                GithubAsset {
                    name: "Xenoblade-3-Unburger-Switch2-0.5.0.zip".into(),
                    size: 1,
                    browser_download_url: "https://example.invalid/legacy-s2".into(),
                    digest: None,
                    content_type: None,
                },
            ],
        };
        struct Probe;
        impl Xb3CandidateProbe for Probe {
            fn probe(
                &mut self,
                _release: &GithubRelease,
                asset: &GithubAsset,
            ) -> Result<ProbeResult, String> {
                Ok(ProbeResult {
                    archive_sha256: "x".into(),
                    structure_switch2: is_switch2_translation(&asset.name),
                    ips_build_ids: vec![TARGET_BUILD_ID_40.into()],
                    build_id_compatible: true,
                    patched_exefs_sha256: None,
                    reason: None,
                })
            }
        }
        let selected =
            select_compatible_release(&[legacy_switch2, short_switch2], &mut Probe).unwrap();
        assert_eq!(selected.release.tag_name, "V0.6.0");
        assert_eq!(selected.asset.name, "Xenoblade-3-Unburger-SW2-0-6.0.zip");
        assert!(!selected.skipped_newer);
        assert_eq!(
            classify_asset("Xenoblade-3-Unburger-0-3-0.zip"),
            AssetKind::Other
        );
    }

    #[test]
    fn force_latest_refreshes_the_download_for_the_current_release() {
        let dir = TempDir::new("force");
        let paths = install_root(dir.path());
        let zip = dir.path().join("xb3.zip");
        xb3_zip(&zip);
        let bytes = fs::read(&zip).unwrap();
        let tag = "V0.6.0";
        let asset = "Xenoblade-3-Unburger-SW2-0-6.0.zip";
        let url = "https://example.invalid/Xenoblade-3-Unburger-SW2-0-6.0.zip";
        let releases = format!(
            r#"[{{"tag_name":"{tag}","published_at":"2026-12-14T00:20:34Z","assets":[
                {{"name":"Xenoblade-3-Unburger-SW1-0-6.0.zip","size":1,"browser_download_url":"https://example.invalid/sw1.zip"}},
                {{"name":"{asset}","size":{},"browser_download_url":"{url}"}}]}}]"#,
            bytes.len()
        );
        let cached = paths.downloads.join(format!("{tag}-{asset}"));
        fs::create_dir_all(cached.parent().unwrap()).unwrap();
        fs::write(&cached, b"stale cached archive").unwrap();
        let mut archives = BTreeMap::new();
        archives.insert(url.to_string(), bytes.clone());
        let provider = Xb3Provider::with_io(
            paths,
            "python3",
            dir.path().join("app"),
            Box::new(FakeHttp {
                releases: Some(releases),
                archives,
            }),
            Box::new(FakeRunner::new()),
        );
        let context = Xb3CompatibilityContext::new(TARGET_BUILD_ID_40);
        let package = provider
            .select(&Xb3TranslationChoice::ForceLatest, &context)
            .unwrap();
        assert_eq!(package.release.unwrap().tag_name, tag);
        assert_eq!(package.update_policy, UpdatePolicy::LatestCompatible);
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
    fn pinned_v050_identity_is_the_published_asset() {
        assert_eq!(RELEASE_050_ASSET, "Xenoblade-3-Unburger-Switch2-0.5.0.zip");
        assert_eq!(RELEASE_050_SHA256.len(), 64);
        assert_eq!(RELEASE_050_BYTES, 4_294_633);
        assert_eq!(RELEASE_050_BDAT_FILES, 4200);
        assert_eq!(
            TARGET_BUILD_ID_40,
            "D93B70BCB9347C11C815F29B6F18BDA0C4ACBEF1"
        );
    }
}
