// SPDX-License-Identifier: GPL-3.0-or-later
//! Update discovery and content-driven maintenance planning for the supported titles.
//!
//! The provider compares the installed payload with a selected package by content: extracted
//! RomFS files, the effective IPS patch set and the optional voice-subtitle JSON. A package
//! version or archive name alone never invalidates a build. The resulting [`MaintenanceNeeds`]
//! states which stage must run: a RomFS-only change keeps the lift, link and shader artifacts; a
//! subtitle-only change keeps every compiled artifact; only a changed effective ExeFS patch set
//! requires the affected modules to be lifted and linked again.
//!
//! Release metadata is cached per repository for an hour. A manual check bypasses the cache. A
//! network or API failure is reported as such and is never treated as "up to date".

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use launcher_core::platform::fs::{HostFs, SystemHostFs};

use crate::ips;
use crate::profile::GithubRelease;

/// Release metadata is reused for one hour unless the player asks for a manual check.
pub const CACHE_TTL_SECS: u64 = 3600;
/// Version 2 rejects caches written with a future timestamp by an older launcher.
const CACHE_SCHEMA: u32 = 2;

/// How the installed release should follow the repository.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdatePolicy {
    /// A legacy or unknown record. The provider infers the policy from the recorded source.
    #[default]
    Unknown,
    /// Follow the newest compatible stable release.
    LatestCompatible,
    /// Keep the named release; a newer release is reported but never offered as an update.
    Pinned(String),
    /// A player-provided archive. It is never replaced by a repository release.
    LocalArchive,
}

/// The repository and asset convention used by one title.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateTitle {
    Xc2,
    Xc3,
    /// Xenoblade 1 Definitive Edition. The shared planner reads its facts so an installed record
    /// is compared by content like the other titles.
    Xc1,
    /// Xenoblade X Definitive Edition.
    Xcx,
}

impl UpdateTitle {
    fn is_switch2_translation(self, name: &str) -> bool {
        match self {
            UpdateTitle::Xc2 => crate::profile::classify_asset(name).is_switch2_translation(),
            UpdateTitle::Xc3 => crate::xb3::is_switch2_translation(name),
            UpdateTitle::Xc1 => crate::xb1::is_switch2_translation(name),
            UpdateTitle::Xcx => crate::xcx::is_switch2_translation(name),
        }
    }
}

/// The installed facts the checker needs. It deliberately excludes paths and package contents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledUpdateFacts {
    pub title: UpdateTitle,
    pub version: String,
    pub release_tag: String,
    pub enabled: bool,
    pub source: String,
}

/// The update answer shown by Overview and Mods.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateAvailability {
    NotInstalled,
    UpToDate {
        installed: String,
    },
    Available {
        installed: String,
        latest: String,
    },
    /// The applied package is known to be incompatible. It is produced by the apply path after
    /// validating a concrete archive, never by a metadata-only check.
    NewerIncompatible {
        installed: String,
        latest: String,
        reason: String,
    },
    Pinned {
        installed: String,
        pinned: String,
        /// The newest compatible repository release, reported for discovery only. A pinned
        /// installation is never replaced automatically.
        latest: Option<String>,
    },
    LocalArchive {
        installed: String,
        /// The newest compatible repository release, reported for discovery only. A local
        /// archive is never replaced automatically.
        latest: Option<String>,
    },
    /// The mod is installed but disabled. An update keeps it disabled.
    Disabled {
        installed: String,
        latest: Option<String>,
    },
    CheckFailed {
        installed: Option<String>,
        reason: String,
    },
}

/// One immutable update answer. `error` can accompany a cached answer: a failed refresh does not
/// erase a known available update.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateCheck {
    pub repo: String,
    pub installed: Option<String>,
    pub latest: Option<String>,
    pub availability: UpdateAvailability,
    pub checked_at: u64,
    pub from_cache: bool,
    pub error: Option<String>,
}

impl UpdateCheck {
    pub fn not_installed(repo: impl Into<String>) -> Self {
        Self {
            repo: repo.into(),
            installed: None,
            latest: None,
            availability: UpdateAvailability::NotInstalled,
            checked_at: now_secs(),
            from_cache: false,
            error: None,
        }
    }

    /// True only when a concrete newer release is offered.
    pub fn update_available(&self) -> bool {
        matches!(
            self.availability,
            UpdateAvailability::Available { .. }
                | UpdateAvailability::Disabled {
                    latest: Some(_),
                    ..
                }
        )
    }

    /// The release tag a confirmed update would install.
    pub fn update_tag(&self) -> Option<&str> {
        match &self.availability {
            UpdateAvailability::Available { latest, .. } => Some(latest),
            UpdateAvailability::Disabled {
                latest: Some(latest),
                ..
            } => Some(latest),
            _ => None,
        }
    }

    /// One short sentence for the Overview fact row.
    pub fn status_line(&self) -> String {
        match &self.availability {
            UpdateAvailability::NotInstalled => "not installed".into(),
            UpdateAvailability::UpToDate { installed } => {
                format!("{installed} installed · up to date")
            }
            UpdateAvailability::Available { installed, latest } => {
                format!("{installed} installed · {latest} available")
            }
            UpdateAvailability::NewerIncompatible {
                installed, latest, ..
            } => format!("{installed} installed · {latest} not compatible with this dump"),
            UpdateAvailability::Pinned {
                installed,
                pinned,
                latest,
            } => match latest {
                Some(latest) => {
                    format!("{installed} installed · pinned to {pinned} · {latest} available")
                }
                None => format!("{installed} installed · pinned to {pinned}"),
            },
            UpdateAvailability::LocalArchive { installed, latest } => match latest {
                Some(latest) => {
                    format!("{installed} installed from a local archive · {latest} available")
                }
                None => format!("{installed} installed from a local archive"),
            },
            UpdateAvailability::Disabled { installed, latest } => match latest {
                Some(latest) => format!("{installed} installed (disabled) · {latest} available"),
                None => format!("{installed} installed (disabled)"),
            },
            UpdateAvailability::CheckFailed { installed, .. } => match installed {
                Some(installed) => format!("{installed} installed · update check failed"),
                None => "update check failed".into(),
            },
        }
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------------------------
// Release cache
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CacheDocument {
    schema: u32,
    repo: String,
    fetched_at: u64,
    releases: Vec<GithubRelease>,
}

/// Read a cache document only when it belongs to `repo` and has the expected schema.
pub fn read_cache(path: &Path, repo: &str) -> Option<(u64, Vec<GithubRelease>)> {
    let text = fs::read_to_string(path).ok()?;
    let document: CacheDocument = serde_json::from_str(&text).ok()?;
    if document.schema != CACHE_SCHEMA || document.repo != repo {
        return None;
    }
    Some((document.fetched_at, document.releases))
}

/// A cache timestamp later than `now` is not fresh: it can come from a clock that moved backwards, a
/// dual-boot time skew or a copied file. Treating it as fresh would pin an older release catalog for
/// as long as the clock stays behind it.
fn cache_is_fresh(fetched_at: u64, now: u64) -> bool {
    fetched_at <= now && now - fetched_at <= CACHE_TTL_SECS
}

/// Replace the cache atomically using a unique temporary file, with retries on Windows
/// if the destination is locked.
/// A cache write failure is reported to the caller but never prevents an otherwise valid answer.
pub fn write_cache(
    path: &Path,
    repo: &str,
    releases: &[GithubRelease],
    fetched_at: u64,
) -> Result<(), String> {
    let document = CacheDocument {
        schema: CACHE_SCHEMA,
        repo: repo.to_string(),
        fetched_at,
        releases: releases.to_vec(),
    };
    let text = serde_json::to_string_pretty(&document).map_err(|error| error.to_string())?;
    SystemHostFs
        .atomic_write(path, text.as_bytes())
        .map_err(|error| error.to_string())
}

// ---------------------------------------------------------------------------------------------
// Version comparison and availability
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct VersionKey {
    numbers: Vec<u64>,
    /// Dot-separated prerelease identifiers, empty for a stable version.
    prerelease: Vec<String>,
}

fn valid_prerelease_identifier(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn valid_build_identifier(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn parse_version(value: &str) -> Option<VersionKey> {
    let trimmed = value.trim();
    let trimmed = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    if trimmed.is_empty() {
        return None;
    }
    // Build metadata is optional and ignored for precedence, but it must be well formed.
    let without_build = match trimmed.split_once('+') {
        Some((core, build)) => {
            if build.is_empty()
                || build.contains('+')
                || build
                    .split('.')
                    .any(|identifier| !valid_build_identifier(identifier))
            {
                return None;
            }
            core
        }
        None => trimmed,
    };
    let (core, prerelease) = match without_build.split_once('-') {
        Some((core, suffix)) => {
            let identifiers: Vec<String> = suffix.split('.').map(str::to_string).collect();
            if identifiers
                .iter()
                .any(|id| !valid_prerelease_identifier(id))
            {
                return None;
            }
            (core, identifiers)
        }
        None => (without_build, Vec::new()),
    };
    if core.is_empty() {
        return None;
    }
    let mut numbers = Vec::new();
    for part in core.split('.') {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        numbers.push(part.parse::<u64>().ok()?);
    }
    Some(VersionKey {
        numbers,
        prerelease,
    })
}

fn is_numeric_identifier(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn compare_numeric_identifiers(left: &str, right: &str) -> Ordering {
    let left = left.trim_start_matches('0');
    let right = right.trim_start_matches('0');
    let left = if left.is_empty() { "0" } else { left };
    let right = if right.is_empty() { "0" } else { right };
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

/// Compare one pair of prerelease identifiers by the semver precedence rule: numeric identifiers
/// compare numerically, alphanumeric identifiers compare in ASCII order, and a numeric identifier
/// has lower precedence than an alphanumeric one.
fn compare_prerelease_identifier(left: &str, right: &str) -> Ordering {
    match (is_numeric_identifier(left), is_numeric_identifier(right)) {
        (true, true) => compare_numeric_identifiers(left, right),
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => left.cmp(right),
    }
}

fn compare_prerelease(left: &[String], right: &[String]) -> Ordering {
    for (lhs, rhs) in left.iter().zip(right) {
        match compare_prerelease_identifier(lhs, rhs) {
            Ordering::Equal => {}
            other => return other,
        }
    }
    left.len().cmp(&right.len())
}

/// Compare two release versions. Numeric components are compared field by field with missing
/// fields treated as zero. Prerelease identifiers follow the semver precedence rule, and a
/// prerelease sorts before the same stable version. A value that is not a well-formed numeric
/// version with an optional valid prerelease returns `None`; release selection then treats the
/// candidate as not newer instead of guessing a date-based order.
pub fn compare_versions(a: &str, b: &str) -> Option<Ordering> {
    let left = parse_version(a)?;
    let right = parse_version(b)?;
    let length = left.numbers.len().max(right.numbers.len());
    for index in 0..length {
        let lhs = left.numbers.get(index).copied().unwrap_or(0);
        let rhs = right.numbers.get(index).copied().unwrap_or(0);
        match lhs.cmp(&rhs) {
            Ordering::Equal => {}
            other => return Some(other),
        }
    }
    match (left.prerelease.is_empty(), right.prerelease.is_empty()) {
        (true, true) => Some(Ordering::Equal),
        (true, false) => Some(Ordering::Greater),
        (false, true) => Some(Ordering::Less),
        (false, false) => Some(compare_prerelease(&left.prerelease, &right.prerelease)),
    }
}

pub fn is_prerelease(version: &str) -> bool {
    parse_version(version).is_some_and(|key| !key.prerelease.is_empty())
}

fn installed_version_key(installed: &InstalledUpdateFacts) -> Option<&str> {
    [installed.version.as_str(), installed.release_tag.as_str()]
        .into_iter()
        .find(|value| parse_version(value).is_some())
}

fn release_is_newer(release: &GithubRelease, installed: &InstalledUpdateFacts) -> bool {
    match installed_version_key(installed) {
        Some(version) => matches!(
            compare_versions(&release.tag_name, version),
            Some(Ordering::Greater)
        ),
        // A non-numeric installed version cannot be ordered. Discovery still lists the newest
        // compatible release for a pinned or local record; the policy keeps it from being
        // offered automatically.
        None => false,
    }
}

fn switch2_translation_assets(release: &GithubRelease, title: UpdateTitle) -> bool {
    release
        .assets
        .iter()
        .any(|asset| title.is_switch2_translation(&asset.name))
}

/// Evaluate cached or freshly fetched release metadata against the installed facts.
pub fn evaluate_update(
    repo: &str,
    installed: Option<&InstalledUpdateFacts>,
    policy: &UpdatePolicy,
    releases: &[GithubRelease],
    checked_at: u64,
    from_cache: bool,
    error: Option<String>,
) -> UpdateCheck {
    let Some(installed) = installed else {
        return UpdateCheck {
            repo: repo.to_string(),
            installed: None,
            latest: None,
            availability: UpdateAvailability::NotInstalled,
            checked_at,
            from_cache,
            error,
        };
    };

    let latest = |tag: String, availability: UpdateAvailability| UpdateCheck {
        repo: repo.to_string(),
        installed: Some(installed.version.clone()),
        latest: Some(tag),
        availability,
        checked_at,
        from_cache,
        error: error.clone(),
    };

    let policy_only = matches!(policy, UpdatePolicy::Pinned(_) | UpdatePolicy::LocalArchive);
    let comparable_version = installed_version_key(installed).is_some();
    let allow_prerelease = installed_version_key(installed).is_some_and(is_prerelease);
    let mut candidates: Vec<&GithubRelease> = releases
        .iter()
        .filter(|release| !release.draft)
        // A stable installation accepts only a release that is both flagged stable and carries a
        // stable tag. A prerelease-tagged release with the flag unset is still not offered.
        .filter(|release| {
            allow_prerelease || (!release.prerelease && !is_prerelease(&release.tag_name))
        })
        .filter(|release| switch2_translation_assets(release, installed.title))
        .filter(|release| {
            if policy_only && !comparable_version {
                true
            } else {
                release_is_newer(release, installed)
            }
        })
        .collect();
    candidates.sort_by(
        |left, right| match compare_versions(&right.tag_name, &left.tag_name) {
            Some(ordering) => ordering,
            None => right
                .published_at
                .as_deref()
                .unwrap_or("")
                .cmp(left.published_at.as_deref().unwrap_or("")),
        },
    );
    let newest = candidates.first().map(|release| release.tag_name.clone());
    match policy {
        UpdatePolicy::Pinned(tag) => {
            return UpdateCheck {
                repo: repo.to_string(),
                installed: Some(installed.version.clone()),
                latest: newest.clone(),
                availability: UpdateAvailability::Pinned {
                    installed: installed.version.clone(),
                    pinned: tag.clone(),
                    latest: newest,
                },
                checked_at,
                from_cache,
                error,
            };
        }
        UpdatePolicy::LocalArchive => {
            return UpdateCheck {
                repo: repo.to_string(),
                installed: Some(installed.version.clone()),
                latest: newest.clone(),
                availability: UpdateAvailability::LocalArchive {
                    installed: installed.version.clone(),
                    latest: newest,
                },
                checked_at,
                from_cache,
                error,
            };
        }
        UpdatePolicy::LatestCompatible | UpdatePolicy::Unknown => {}
    }
    let Some(tag) = newest else {
        return UpdateCheck {
            repo: repo.to_string(),
            installed: Some(installed.version.clone()),
            latest: None,
            availability: UpdateAvailability::UpToDate {
                installed: installed.version.clone(),
            },
            checked_at,
            from_cache,
            error,
        };
    };
    if !installed.enabled {
        return latest(
            tag.clone(),
            UpdateAvailability::Disabled {
                installed: installed.version.clone(),
                latest: Some(tag),
            },
        );
    }
    latest(
        tag.clone(),
        UpdateAvailability::Available {
            installed: installed.version.clone(),
            latest: tag,
        },
    )
}

/// Build a `NewerIncompatible` answer after a concrete archive failed validation.
pub fn newer_incompatible(
    installed: &str,
    latest: impl Into<String>,
    reason: impl Into<String>,
) -> UpdateAvailability {
    UpdateAvailability::NewerIncompatible {
        installed: installed.to_string(),
        latest: latest.into(),
        reason: reason.into(),
    }
}

/// Combine a fetched result with the cache. A failed fetch keeps a cached *available* answer but
/// never turns a stale "up to date" answer into a successful check. `fetch` is called only when
/// the answer needs fresh release metadata: a fresh automatic cache and a missing installation
/// answer without it. A pinned or local installation still discovers a newer compatible official
/// release; its policy keeps that release from being offered automatically.
pub fn check_from_fetch<F>(
    cache_path: &Path,
    repo: &str,
    installed: Option<&InstalledUpdateFacts>,
    policy: &UpdatePolicy,
    manual: bool,
    now: u64,
    fetch: F,
) -> UpdateCheck
where
    F: FnOnce() -> Result<Vec<GithubRelease>, String>,
{
    let Some(installed) = installed else {
        return UpdateCheck::not_installed(repo);
    };

    // A future-dated cache is ignored for both the fast path and the failed-fetch fallback. It
    // cannot prove when the catalog was fetched, so it must never hide a newer release.
    let cache = read_cache(cache_path, repo).filter(|(fetched_at, _)| *fetched_at <= now);
    if !manual {
        if let Some((fetched_at, releases)) = &cache {
            if cache_is_fresh(*fetched_at, now) {
                return evaluate_update(
                    repo,
                    Some(installed),
                    policy,
                    releases,
                    *fetched_at,
                    true,
                    None,
                );
            }
        }
    }

    match fetch() {
        Ok(releases) => {
            let cache_error = write_cache(cache_path, repo, &releases, now).err();
            evaluate_update(
                repo,
                Some(installed),
                policy,
                &releases,
                now,
                false,
                cache_error,
            )
        }
        Err(error) => {
            if let Some((fetched_at, releases)) = cache {
                let cached = evaluate_update(
                    repo,
                    Some(installed),
                    policy,
                    &releases,
                    fetched_at,
                    true,
                    Some(error.clone()),
                );
                // A stale "up to date" answer is not evidence that the check succeeded.
                if cached.update_available()
                    || matches!(cached.availability, UpdateAvailability::Pinned { .. })
                    || matches!(cached.availability, UpdateAvailability::LocalArchive { .. })
                {
                    return cached;
                }
            }
            // A pinned or local installation still has a known installed state. A failed
            // discovery keeps that answer and reports the network failure instead of claiming
            // the installation is unknown.
            if matches!(policy, UpdatePolicy::Pinned(_) | UpdatePolicy::LocalArchive) {
                return evaluate_update(
                    repo,
                    Some(installed),
                    policy,
                    &[],
                    now,
                    false,
                    Some(error),
                );
            }
            UpdateCheck {
                repo: repo.to_string(),
                installed: Some(installed.version.clone()),
                latest: None,
                availability: UpdateAvailability::CheckFailed {
                    installed: Some(installed.version.clone()),
                    reason: error.clone(),
                },
                checked_at: now,
                from_cache: false,
                error: Some(error),
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Content diff and maintenance
// ---------------------------------------------------------------------------------------------

/// A canonical view of one IPS file. Records are sorted by offset, so a renamed file, a different
/// record order or a different ZIP entry name produces the same identity.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct IpsIdentity {
    pub build_id: String,
    pub records: Vec<(u32, Vec<u8>)>,
}

/// The content difference between the installed mod folder and a staged replacement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContentDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
    pub romfs_changed: bool,
    pub exefs_changed: bool,
    pub affected_modules: Vec<String>,
}

impl ContentDiff {
    pub fn has_payload_change(&self) -> bool {
        !self.added.is_empty() || !self.removed.is_empty() || !self.changed.is_empty()
    }
}

/// What an update must actually run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MaintenanceNeeds {
    pub replace_payload: bool,
    pub recompile_translation: bool,
    pub rebuild_voice_subtitles: bool,
    pub requires_relift: bool,
    pub requires_relink: bool,
    pub requires_shader_maintenance: bool,
    pub affected_modules: Vec<String>,
}

impl MaintenanceNeeds {
    pub fn recompile_required(&self) -> bool {
        self.requires_relift || self.requires_relink || self.recompile_translation
    }
}

/// The inspected difference between the installed payload and a selected update, with the
/// build products it invalidates. Produced before any write, so a recompile is shown only after
/// the package content was actually compared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdatePlan {
    pub diff: ContentDiff,
    pub maintenance: MaintenanceNeeds,
    pub affected_modules: Vec<String>,
    pub stale_artifacts: Vec<PathBuf>,
    pub translation_only: bool,
}

/// Derive maintenance from an inspected content difference and the subtitle comparison. A RomFS
/// change keeps the patched ExeFS, lift, link and shaders. A subtitle change keeps every compiled
/// artifact. Only a changed effective ExeFS patch set invalidates the affected modules.
pub fn plan_maintenance(diff: &ContentDiff, subtitles_changed: bool) -> MaintenanceNeeds {
    MaintenanceNeeds {
        replace_payload: diff.has_payload_change(),
        recompile_translation: diff.exefs_changed,
        rebuild_voice_subtitles: subtitles_changed,
        requires_relift: diff.exefs_changed,
        requires_relink: diff.exefs_changed,
        requires_shader_maintenance: diff.exefs_changed,
        affected_modules: diff.affected_modules.clone(),
    }
}

fn relative_files(root: &Path) -> Result<BTreeMap<String, PathBuf>, String> {
    let mut out = BTreeMap::new();
    fn walk(
        root: &Path,
        directory: &Path,
        out: &mut BTreeMap<String, PathBuf>,
    ) -> std::io::Result<()> {
        if !directory.is_dir() {
            return Ok(());
        }
        for entry in fs::read_dir(directory)?.flatten() {
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.is_dir() {
                walk(root, &path, out)?;
            } else if metadata.is_file() {
                let relative = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(relative, path);
            }
        }
        Ok(())
    }
    walk(root, root, &mut out).map_err(|error| error.to_string())?;
    Ok(out)
}

fn ips_files(mod_root: &Path) -> Result<Vec<PathBuf>, String> {
    let exefs = mod_root.join("exefs");
    let files = relative_files(&exefs)?;
    Ok(files
        .into_iter()
        .filter(|(name, _)| name.to_ascii_lowercase().ends_with(".ips"))
        .map(|(_, path)| path)
        .collect())
}

fn build_id_from_ips(path: &Path) -> String {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// Read every IPS under `mod_root/exefs` as an effective identity. An empty or missing folder is
/// an empty set.
pub fn ips_identities(mod_root: &Path) -> Result<Vec<IpsIdentity>, String> {
    let mut identities = Vec::new();
    for path in ips_files(mod_root)? {
        let data = fs::read(&path).map_err(|error| error.to_string())?;
        let records = ips::effective_records(&data)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        identities.push(IpsIdentity {
            build_id: build_id_from_ips(&path),
            records,
        });
    }
    identities.sort();
    identities.dedup();
    Ok(identities)
}

/// Compare the installed mod folder with a staged replacement. Both must be extracted trees. The
/// caller computes `affected_modules` separately because it needs the vanilla ExeFS.
pub fn diff_trees(installed: &Path, staged: &Path) -> Result<ContentDiff, String> {
    let old_files = relative_files(installed)?;
    let new_files = relative_files(staged)?;
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut changed = Vec::new();

    for (relative, new_path) in &new_files {
        match old_files.get(relative) {
            None => added.push(relative.clone()),
            Some(old_path) => {
                let old_bytes = fs::read(old_path).map_err(|error| error.to_string())?;
                let new_bytes = fs::read(new_path).map_err(|error| error.to_string())?;
                if old_bytes != new_bytes {
                    changed.push(relative.clone());
                }
            }
        }
    }
    for relative in old_files.keys() {
        if !new_files.contains_key(relative) {
            removed.push(relative.clone());
        }
    }

    let romfs_changed = added
        .iter()
        .chain(removed.iter())
        .chain(changed.iter())
        .any(|path| path.starts_with("romfs/"));
    let old_ips = ips_identities(installed)?;
    let new_ips = ips_identities(staged)?;
    let exefs_changed = old_ips != new_ips;

    Ok(ContentDiff {
        added,
        removed,
        changed,
        romfs_changed,
        exefs_changed,
        affected_modules: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::GithubAsset;

    fn release(tag: &str, date: &str, prerelease: bool, assets: &[&str]) -> GithubRelease {
        GithubRelease {
            tag_name: tag.into(),
            name: Some(tag.into()),
            published_at: Some(date.into()),
            body: None,
            draft: false,
            prerelease,
            assets: assets
                .iter()
                .map(|name| GithubAsset {
                    name: (*name).into(),
                    size: 1,
                    browser_download_url: format!("https://example.invalid/{name}"),
                    digest: None,
                    content_type: Some("application/zip".into()),
                })
                .collect(),
        }
    }

    fn installed(version: &str, enabled: bool) -> InstalledUpdateFacts {
        InstalledUpdateFacts {
            title: UpdateTitle::Xc2,
            version: version.into(),
            release_tag: version.into(),
            enabled,
            source: "github-release".into(),
        }
    }

    fn temp(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "ub-update-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn compares_numeric_and_prerelease_versions() {
        assert_eq!(compare_versions("v0.9.4", "0.9.4"), Some(Ordering::Equal));
        assert_eq!(
            compare_versions("v0.10.0", "v0.9.9"),
            Some(Ordering::Greater)
        );
        assert_eq!(compare_versions("1.0", "1.0.0"), Some(Ordering::Equal));
        assert_eq!(
            compare_versions("1.0.0-beta", "1.0.0"),
            Some(Ordering::Less)
        );
        assert_eq!(compare_versions("nightly", "1.0.0"), None);
        assert!(is_prerelease("v1.0.0-rc1"));
        // A fourth numeric field is compared in order, not treated as part of the patch.
        assert_eq!(
            compare_versions("0.4.0.10", "0.4.0.9"),
            Some(Ordering::Greater)
        );
        assert_eq!(compare_versions("0.4.0", "0.4.0.0"), Some(Ordering::Equal));
    }

    #[test]
    fn prerelease_identifiers_follow_semver_precedence() {
        assert_eq!(
            compare_versions("1.0.0-beta.1", "1.0.0-beta.2"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("1.0.0-beta.2", "1.0.0-beta.10"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("1.0.0-beta", "1.0.0-beta.1"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("1.0.0-alpha", "1.0.0-beta"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("1.0.0-beta.1", "1.0.0-rc.1"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("1.0.0-1", "1.0.0-alpha"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("1.0.0-beta.1", "1.0.0-beta.1"),
            Some(Ordering::Equal)
        );
        assert_eq!(
            compare_versions("1.0.0-rc.1", "1.0.0"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("1.0.0", "1.0.0+build.7"),
            Some(Ordering::Equal)
        );
        assert_eq!(
            compare_versions("1.0.0+build.7", "1.0.0+build.8"),
            Some(Ordering::Equal)
        );
        assert_eq!(compare_versions("1.0.0+", "1.0.0"), None);
        assert_eq!(compare_versions("1.0.0+bad!", "1.0.0"), None);
        assert_eq!(compare_versions("1.0.0+foo+bar", "1.0.0"), None);
        assert_eq!(compare_versions("1.0.0+foo..bar", "1.0.0"), None);
        assert_eq!(compare_versions("1.0.0-", "1.0.0"), None);
        assert_eq!(compare_versions("1.0.0-beta..1", "1.0.0"), None);
        assert_eq!(compare_versions("1.0.0-beta!", "1.0.0"), None);
    }

    #[test]
    fn an_older_or_equal_release_is_up_to_date() {
        let releases = vec![
            release(
                "v0.9.4",
                "2026-12-04T00:00:00Z",
                false,
                &["xenoblade-2-unburger-switch2-0-9-4.zip"],
            ),
            release(
                "v0.9.3",
                "2026-11-01T00:00:00Z",
                false,
                &["xenoblade-2-unburger-switch2-0-9-3.zip"],
            ),
        ];
        let check = evaluate_update(
            "repo",
            Some(&installed("v0.9.4", true)),
            &UpdatePolicy::LatestCompatible,
            &releases,
            10,
            false,
            None,
        );
        assert!(matches!(
            check.availability,
            UpdateAvailability::UpToDate { .. }
        ));
        assert!(!check.update_available());
    }

    #[test]
    fn a_compatible_newer_release_is_offered() {
        let releases = vec![release(
            "v0.9.5",
            "2026-12-10T00:00:00Z",
            false,
            &["xenoblade-2-unburger-switch2-0-9-5.zip"],
        )];
        let check = evaluate_update(
            "repo",
            Some(&installed("v0.9.4", true)),
            &UpdatePolicy::LatestCompatible,
            &releases,
            10,
            false,
            None,
        );
        assert_eq!(check.update_tag(), Some("v0.9.5"));
    }

    #[test]
    fn a_prerelease_is_not_offered_to_a_stable_installation() {
        let releases = vec![
            release(
                "v0.9.5-beta",
                "2026-12-10T00:00:00Z",
                true,
                &["xenoblade-2-unburger-switch2-0-9-5.zip"],
            ),
            // A prerelease-tagged release whose GitHub flag is unset still must not be offered.
            release(
                "v0.9.6-rc.1",
                "2026-12-11T00:00:00Z",
                false,
                &["xenoblade-2-unburger-switch2-0-9-6.zip"],
            ),
        ];
        let check = evaluate_update(
            "repo",
            Some(&installed("v0.9.4", true)),
            &UpdatePolicy::LatestCompatible,
            &releases,
            10,
            false,
            None,
        );
        assert!(matches!(
            check.availability,
            UpdateAvailability::UpToDate { .. }
        ));
    }

    #[test]
    fn a_switch1_only_newer_release_is_not_offered() {
        let releases = vec![release(
            "v0.9.5",
            "2026-12-10T00:00:00Z",
            false,
            &["xenoblade-2-unburger-switch1-0-9-5.zip"],
        )];
        let check = evaluate_update(
            "repo",
            Some(&installed("v0.9.4", true)),
            &UpdatePolicy::LatestCompatible,
            &releases,
            10,
            false,
            None,
        );
        assert!(!check.update_available());
    }

    #[test]
    fn pinned_local_and_disabled_installations_follow_their_policy() {
        let releases = vec![release(
            "v0.9.5",
            "2026-12-10T00:00:00Z",
            false,
            &["xenoblade-2-unburger-sw2-0-9.5.zip"],
        )];
        let facts = installed("v0.9.4", true);
        let pinned = evaluate_update(
            "repo",
            Some(&facts),
            &UpdatePolicy::Pinned("v0.9.4".into()),
            &releases,
            10,
            false,
            None,
        );
        assert!(matches!(
            pinned.availability,
            UpdateAvailability::Pinned {
                latest: Some(_),
                ..
            }
        ));
        assert_eq!(pinned.latest.as_deref(), Some("v0.9.5"));
        assert!(!pinned.update_available());
        assert!(pinned.status_line().contains("v0.9.5 available"));

        let local = evaluate_update(
            "repo",
            Some(&facts),
            &UpdatePolicy::LocalArchive,
            &releases,
            10,
            false,
            None,
        );
        assert!(matches!(
            local.availability,
            UpdateAvailability::LocalArchive {
                latest: Some(_),
                ..
            }
        ));
        assert_eq!(local.latest.as_deref(), Some("v0.9.5"));
        assert!(!local.update_available());
        assert!(local.status_line().contains("v0.9.5 available"));

        let disabled = evaluate_update(
            "repo",
            Some(&installed("v0.9.4", false)),
            &UpdatePolicy::LatestCompatible,
            &releases,
            10,
            false,
            None,
        );
        assert!(matches!(
            disabled.availability,
            UpdateAvailability::Disabled {
                latest: Some(_),
                ..
            }
        ));
        assert!(disabled.update_available());
    }

    #[test]
    fn every_title_recognises_the_published_switch2_asset_names() {
        // The live catalogs mix `Switch2` and `SW2`; both markers are Switch 2, and every
        // resolution still refuses the corresponding Switch 1 archive.
        let cases = [
            (
                UpdateTitle::Xc2,
                "Xenoblade-2-Unburger-SW2-0-9.5.zip",
                "Xenoblade-2-Unburger-SW1-0-9.5.zip",
            ),
            (
                UpdateTitle::Xc3,
                "Xenoblade-3-Unburger-SW2-0-6.0.zip",
                "Xenoblade-3-Unburger-SW1-0-6.0.zip",
            ),
            (
                UpdateTitle::Xc1,
                "Xenoblade-1-DE-Unburger-SW2-0-3-0.zip",
                "Xenoblade-1-DE-Unburger-SW1-0-3.0.zip",
            ),
            (
                UpdateTitle::Xcx,
                "Xenoblade-X-DE-Unburger-SW2-0-6.0.zip",
                "Xenoblade-X-DE-Unburger-SW1-0-6.0.zip",
            ),
        ];
        for (title, switch2, switch1) in cases {
            assert!(title.is_switch2_translation(switch2), "{title:?} {switch2}");
            assert!(
                !title.is_switch2_translation(switch1),
                "{title:?} accepted {switch1}"
            );
        }
    }

    #[test]
    fn a_fetch_failure_is_not_reported_as_up_to_date() {
        let cache = temp("offline").join("cache.json");
        let check = check_from_fetch(
            &cache,
            "repo",
            Some(&installed("v0.9.4", true)),
            &UpdatePolicy::LatestCompatible,
            true,
            100,
            || Err("offline".into()),
        );
        assert!(matches!(
            check.availability,
            UpdateAvailability::CheckFailed { .. }
        ));
        assert!(check.error.is_some());
    }

    #[test]
    fn a_failed_refresh_keeps_a_cached_available_release() {
        let cache = temp("cached").join("cache.json");
        let releases = vec![release(
            "v0.9.5",
            "2026-12-10T00:00:00Z",
            false,
            &["xenoblade-2-unburger-switch2-0-9-5.zip"],
        )];
        write_cache(&cache, "repo", &releases, 50).unwrap();
        let check = check_from_fetch(
            &cache,
            "repo",
            Some(&installed("v0.9.4", true)),
            &UpdatePolicy::LatestCompatible,
            true,
            100,
            || Err("offline".into()),
        );
        assert_eq!(check.update_tag(), Some("v0.9.5"));
        assert!(check.from_cache);
        assert!(check.error.is_some());
    }

    #[test]
    fn a_fresh_cache_is_reused_but_a_manual_check_bypasses_it() {
        let cache = temp("ttl").join("cache.json");
        let releases = vec![release(
            "v0.9.5",
            "2026-12-10T00:00:00Z",
            false,
            &["xenoblade-2-unburger-switch2-0-9-5.zip"],
        )];
        write_cache(&cache, "repo", &releases, 100).unwrap();

        // A fresh cache answers without using the fetched result.
        let automatic = check_from_fetch(
            &cache,
            "repo",
            Some(&installed("v0.9.4", true)),
            &UpdatePolicy::LatestCompatible,
            false,
            150,
            || Ok(Vec::new()),
        );
        assert!(automatic.from_cache);
        assert_eq!(automatic.update_tag(), Some("v0.9.5"));

        // A manual check uses the fetched result even when the cache is fresh.
        let manual = check_from_fetch(
            &cache,
            "repo",
            Some(&installed("v0.9.4", true)),
            &UpdatePolicy::LatestCompatible,
            true,
            150,
            || Ok(Vec::new()),
        );
        assert!(!manual.from_cache);
        assert!(matches!(
            manual.availability,
            UpdateAvailability::UpToDate { .. }
        ));
    }

    #[test]
    fn manual_refresh_bypasses_a_fresh_cache_and_finds_the_published_short_name() {
        let cache = temp("manual-short-name").join("cache.json");
        let old = vec![release(
            "v0.9.4",
            "2026-12-04T00:00:00Z",
            false,
            &["Xenoblade-2-Unburger-Switch2-0-9-4.zip"],
        )];
        // The live V0.9.5 catalog names the Switch 2 archive with the short marker.
        let newer = vec![release(
            "V0.9.5",
            "2026-12-14T00:12:54Z",
            false,
            &[
                "Xenoblade-2-Unburger-SW1-0-9.5.zip",
                "Xenoblade-2-Unburger-SW2-0-9.5.zip",
                "Xenoblade-2-Voice-Subtitles-Unburger-Switch2-0-9-5-.zip",
            ],
        )];
        write_cache(&cache, "repo", &old, 100).unwrap();
        let calls = std::cell::Cell::new(0usize);

        let automatic = check_from_fetch(
            &cache,
            "repo",
            Some(&installed("V0.9.4", true)),
            &UpdatePolicy::LatestCompatible,
            false,
            150,
            || {
                calls.set(calls.get() + 1);
                Ok(newer.clone())
            },
        );
        assert!(automatic.from_cache);
        assert!(!automatic.update_available());
        assert_eq!(calls.get(), 0);

        let manual = check_from_fetch(
            &cache,
            "repo",
            Some(&installed("V0.9.4", true)),
            &UpdatePolicy::LatestCompatible,
            true,
            150,
            || {
                calls.set(calls.get() + 1);
                Ok(newer.clone())
            },
        );
        assert!(!manual.from_cache);
        assert_eq!(manual.update_tag(), Some("V0.9.5"));
        assert_eq!(calls.get(), 1);
    }

    fn write_ips(path: &Path, payload: &[u8]) {
        let mut data = b"PATCH".to_vec();
        data.extend_from_slice(&[0x00, 0x10, 0x00]);
        data.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        data.extend_from_slice(payload);
        data.extend_from_slice(b"EOF");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    fn write_two_ips(path: &Path, records: &[(u32, &[u8])]) {
        let mut data = b"PATCH".to_vec();
        for (offset, payload) in records {
            data.extend_from_slice(&[(offset >> 16) as u8, (offset >> 8) as u8, *offset as u8]);
            data.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            data.extend_from_slice(payload);
        }
        data.extend_from_slice(b"EOF");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    fn write_tree(root: &Path, romfs: &[u8], ips_payload: &[u8]) {
        fs::create_dir_all(root.join("romfs/ub")).unwrap();
        fs::write(root.join("romfs/ub/a.bdat"), romfs).unwrap();
        write_ips(&root.join("exefs/AAAA.ips"), ips_payload);
    }

    #[test]
    fn a_romfs_only_change_keeps_every_compiled_artifact() {
        let root = temp("romfs");
        let old = root.join("old");
        let new = root.join("new");
        write_tree(&old, b"one", &[1, 2]);
        write_tree(&new, b"two", &[1, 2]);
        let diff = diff_trees(&old, &new).unwrap();
        assert!(diff.romfs_changed);
        assert!(!diff.exefs_changed);
        let plan = plan_maintenance(&diff, false);
        assert!(plan.replace_payload);
        assert!(!plan.recompile_required());
        assert!(!plan.requires_relift);
        assert!(!plan.requires_shader_maintenance);
    }

    #[test]
    fn a_subtitle_only_change_keeps_the_translation_build() {
        let root = temp("subs");
        let old = root.join("old");
        let new = root.join("new");
        write_tree(&old, b"one", &[1, 2]);
        write_tree(&new, b"one", &[1, 2]);
        let diff = diff_trees(&old, &new).unwrap();
        let plan = plan_maintenance(&diff, true);
        assert!(!plan.replace_payload);
        assert!(plan.rebuild_voice_subtitles);
        assert!(!plan.recompile_required());
    }

    #[test]
    fn reordered_or_renamed_ips_records_are_not_an_exefs_change() {
        // Same build ID and same effective records, but a different record order and framing.
        let root = temp("ips-reorder");
        let old = root.join("old");
        let new = root.join("new");
        fs::create_dir_all(old.join("exefs")).unwrap();
        fs::create_dir_all(new.join("exefs")).unwrap();
        write_two_ips(
            &old.join("exefs/AAAA.ips"),
            &[(0x1000, &[1, 2]), (0x2000, &[3])],
        );
        write_two_ips(
            &new.join("exefs/AAAA.ips"),
            &[(0x2000, &[3]), (0x1000, &[1, 2])],
        );
        let diff = diff_trees(&old, &new).unwrap();
        assert!(!diff.exefs_changed);
        assert!(!plan_maintenance(&diff, false).requires_relift);
    }

    #[test]
    fn a_changed_ips_requires_relift_and_relink() {
        let root = temp("ips-change");
        let old = root.join("old");
        let new = root.join("new");
        write_tree(&old, b"one", &[1, 2]);
        write_tree(&new, b"one", &[3, 4]);
        let diff = diff_trees(&old, &new).unwrap();
        assert!(diff.exefs_changed);
        let plan = plan_maintenance(&diff, false);
        assert!(plan.recompile_required());
        assert!(plan.requires_relift);
        assert!(plan.requires_shader_maintenance);
    }

    #[test]
    fn identical_content_is_not_invalidated_by_a_version_bump() {
        let root = temp("same");
        let old = root.join("old");
        let new = root.join("new");
        write_tree(&old, b"one", &[1, 2]);
        write_tree(&new, b"one", &[1, 2]);
        let diff = diff_trees(&old, &new).unwrap();
        assert!(!diff.has_payload_change());
        let plan = plan_maintenance(&diff, false);
        assert!(!plan.replace_payload);
        assert!(!plan.recompile_required());
    }
}
