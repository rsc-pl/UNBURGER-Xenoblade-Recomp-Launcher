// SPDX-License-Identifier: GPL-3.0-or-later
//! GE-Proton release metadata and strict asset selection.
//!
//! The only release source is the official GloriousEggroll repository. A release is usable when it
//! has exactly one `.tar.gz` archive for the host architecture (or a single legacy archive without
//! an architecture suffix) and the matching `.sha512sum` asset. The checksum is never inferred from
//! an optional digest field.
//!
//! Since GE-Proton11-3 the project publishes two archives per release: `-x86_64` and `-aarch64`.
//! The launcher itself only supports x86_64 hosts; the *downloader* merely recognises which
//! archive matches the machine it is built for, so a future ARM build does not need a selector
//! rewrite. ARM support is not claimed here.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use serde::Deserialize;
use sha2::{Digest, Sha512};

pub const GE_REPO_URL: &str = "https://github.com/GloriousEggroll/proton-ge-custom";
pub const GE_RELEASES_API: &str =
    "https://api.github.com/repos/GloriousEggroll/proton-ge-custom/releases?per_page=100";
pub const SOURCE_GITHUB: &str = "github:GloriousEggroll/proton-ge-custom";

/// One GitHub release asset.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ProtonAsset {
    pub name: String,
    pub size: u64,
    pub browser_download_url: String,
}

/// One official GE-Proton release. `body` is the GitHub release note shown read-only in the GUI.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ProtonRelease {
    pub tag_name: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub assets: Vec<ProtonAsset>,
}

impl ProtonRelease {
    pub fn version(&self) -> &str {
        self.tag_name.trim()
    }

    pub fn display_name(&self) -> String {
        self.name
            .as_deref()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or(&self.tag_name)
            .to_string()
    }

    pub fn release_notes(&self) -> Option<&str> {
        self.body.as_deref().filter(|b| !b.trim().is_empty())
    }

    pub fn is_stable(&self) -> bool {
        !self.draft && !self.prerelease
    }

    /// The archive and checksum assets for the host architecture, or a precise reason why this
    /// release is unusable.
    pub fn selected_asset(&self) -> Result<SelectedAsset, ReleaseError> {
        select_asset(self)
    }

    /// The archive and checksum assets for an explicit target architecture.
    pub fn selected_asset_for(
        &self,
        target: Option<TargetArch>,
    ) -> Result<SelectedAsset, ReleaseError> {
        select_asset_for(self, target)
    }
}

/// Architecture tag carried by a GE-Proton asset name.
///
/// This only describes which archive the downloader picks. The launcher executable supports
/// x86_64 hosts; no ARM launcher support is claimed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetArch {
    X86_64,
    Aarch64,
}

impl TargetArch {
    /// The host architecture, or `None` for a target the downloader does not name.
    pub fn host() -> Option<Self> {
        Self::parse(std::env::consts::ARCH)
    }

    pub fn parse(arch: &str) -> Option<Self> {
        match arch.trim().to_ascii_lowercase().as_str() {
            "x86_64" | "x86-64" | "amd64" => Some(TargetArch::X86_64),
            "aarch64" | "arm64" => Some(TargetArch::Aarch64),
            _ => None,
        }
    }

    pub const fn suffix(self) -> &'static str {
        match self {
            TargetArch::X86_64 => "x86_64",
            TargetArch::Aarch64 => "aarch64",
        }
    }

    /// Architecture named by an archive filename, or `None` for a legacy unsuffixed archive.
    pub fn from_asset_name(name: &str) -> Option<Self> {
        let lower = name.to_ascii_lowercase();
        let stem = lower.strip_suffix(".tar.gz")?;
        if stem.ends_with("-x86_64") || stem.ends_with("_x86_64") {
            Some(TargetArch::X86_64)
        } else if stem.ends_with("-aarch64") || stem.ends_with("_aarch64") {
            Some(TargetArch::Aarch64)
        } else {
            None
        }
    }
}

/// A verified asset pair. `archive.size` is the authoritative download size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedAsset {
    pub archive: ProtonAsset,
    pub checksum: ProtonAsset,
    /// Architecture of the selected archive; `None` for a legacy unsuffixed archive.
    pub arch: Option<TargetArch>,
}

impl SelectedAsset {
    pub fn archive_name(&self) -> &str {
        &self.archive.name
    }

    pub fn checksum_url(&self) -> &str {
        &self.checksum.browser_download_url
    }

    pub fn archive_url(&self) -> &str {
        &self.archive.browser_download_url
    }
}

/// A parsed API response, newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReleaseCatalog {
    releases: Vec<ProtonRelease>,
}

impl ReleaseCatalog {
    pub fn parse(json: &str) -> Result<Self, ReleaseError> {
        let releases: Vec<ProtonRelease> =
            serde_json::from_str(json).map_err(|e| ReleaseError::Json(e.to_string()))?;
        Ok(Self::from_releases(releases))
    }

    pub fn from_releases(mut releases: Vec<ProtonRelease>) -> Self {
        releases.sort_by_key(|release| std::cmp::Reverse(version_key(release.version())));
        Self { releases }
    }

    pub fn all(&self) -> &[ProtonRelease] {
        &self.releases
    }

    /// Stable releases with a complete official asset pair, newest first.
    pub fn stable(&self) -> Vec<&ProtonRelease> {
        self.releases
            .iter()
            .filter(|release| release.is_stable() && release.selected_asset().is_ok())
            .collect()
    }

    /// Latest stable release with the official archive + SHA-512 pair.
    pub fn latest_stable(&self) -> Option<&ProtonRelease> {
        self.stable().into_iter().next()
    }

    pub fn find(&self, version: &str) -> Option<&ProtonRelease> {
        self.releases.iter().find(|r| r.version() == version)
    }

    /// Versions offered to the UI: stable, valid, newest first.
    pub fn versions(&self) -> Vec<String> {
        self.stable()
            .into_iter()
            .map(|release| release.version().to_string())
            .collect()
    }
}

/// Sort key for GE-Proton tags such as `GE-Proton9-25` or `GE-Proton10-1`.
///
/// Numeric groups are compared as numbers, so `9-25` sorts above `9-9` and below `10-1`. A
/// non-numeric tag sorts below any numeric tag but is still deterministic.
pub fn version_key(tag: &str) -> (bool, Vec<u64>) {
    let numbers: Vec<u64> = tag
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|part| part.parse().ok())
        .collect();
    (!numbers.is_empty(), numbers)
}

/// Select exactly one official archive for the host architecture and its checksum.
pub fn select_asset(release: &ProtonRelease) -> Result<SelectedAsset, ReleaseError> {
    select_asset_for(release, TargetArch::host())
}

/// Select exactly one official archive for `target` and its checksum.
///
/// Rules, in order:
///
/// 1. exactly one archive with a suffix matching `target` wins (`-x86_64` on x86_64 hosts);
/// 2. otherwise exactly one legacy archive without an architecture suffix is used as fallback;
/// 3. two or more archives for the same effective architecture are ambiguous and rejected;
/// 4. a release that only publishes a different architecture is `UnsupportedArch`.
///
/// A dual-architecture release (`-x86_64` plus `-aarch64`) is therefore *not* ambiguous.
pub fn select_asset_for(
    release: &ProtonRelease,
    target: Option<TargetArch>,
) -> Result<SelectedAsset, ReleaseError> {
    let archives: Vec<&ProtonAsset> = release
        .assets
        .iter()
        .filter(|asset| {
            let name = asset.name.to_ascii_lowercase();
            name.ends_with(".tar.gz") && !name.ends_with(".sha512sum")
        })
        .collect();
    if archives.is_empty() {
        return Err(ReleaseError::MissingArchive {
            version: release.version().to_string(),
        });
    }

    let ambiguous = |assets: &[&ProtonAsset]| ReleaseError::AmbiguousArchive {
        version: release.version().to_string(),
        assets: assets.iter().map(|a| a.name.clone()).collect(),
    };

    let chosen = match target {
        Some(arch) => {
            let matching: Vec<&ProtonAsset> = archives
                .iter()
                .copied()
                .filter(|asset| TargetArch::from_asset_name(&asset.name) == Some(arch))
                .collect();
            match matching.as_slice() {
                [one] => Some(*one),
                [] => {
                    let legacy: Vec<&ProtonAsset> = archives
                        .iter()
                        .copied()
                        .filter(|asset| TargetArch::from_asset_name(&asset.name).is_none())
                        .collect();
                    match legacy.as_slice() {
                        [one] => Some(*one),
                        [] => None,
                        _ => return Err(ambiguous(&legacy)),
                    }
                }
                _ => return Err(ambiguous(&matching)),
            }
        }
        None => {
            // Unknown host architecture: only a legacy archive (or a single asset) is safe.
            let legacy: Vec<&ProtonAsset> = archives
                .iter()
                .copied()
                .filter(|asset| TargetArch::from_asset_name(&asset.name).is_none())
                .collect();
            match (legacy.as_slice(), archives.as_slice()) {
                ([one], _) => Some(*one),
                ([], [one]) => Some(*one),
                ([], _) => None,
                _ => return Err(ambiguous(&legacy)),
            }
        }
    };

    let Some(archive) = chosen else {
        return Err(ReleaseError::UnsupportedArch {
            version: release.version().to_string(),
            target: target.map(|arch| arch.suffix().to_string()),
            assets: archives.iter().map(|a| a.name.clone()).collect(),
        });
    };
    let stem = archive
        .name
        .strip_suffix(".tar.gz")
        .unwrap_or(&archive.name)
        .to_ascii_lowercase();
    let checksum = release.assets.iter().find(|asset| {
        let name = asset.name.to_ascii_lowercase();
        name == format!("{stem}.sha512sum") || name == format!("{stem}.tar.gz.sha512sum")
    });
    match checksum {
        Some(checksum) => Ok(SelectedAsset {
            arch: TargetArch::from_asset_name(&archive.name),
            archive: archive.clone(),
            checksum: checksum.clone(),
        }),
        None => Err(ReleaseError::MissingChecksum {
            version: release.version().to_string(),
            asset: archive.name.clone(),
        }),
    }
}

/// Parse a `sha512sum` document. The first 128-hex token wins; a filename column is accepted but
/// never used to select a different file.
pub fn parse_sha512sum(text: &str) -> Result<(String, Option<String>), ReleaseError> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        if hash.len() != 128 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let filename = parts.next().map(|name| {
            name.trim_start_matches('*')
                .trim_start_matches("./")
                .to_string()
        });
        return Ok((hash.to_ascii_lowercase(), filename));
    }
    Err(ReleaseError::ChecksumFormat)
}

/// Stream a file through SHA-512. No hash is computed from a partially downloaded file unless
/// the caller explicitly asks for that path; the installer always passes the completed file.
pub fn verify_sha512_file(path: &Path) -> Result<String, ReleaseError> {
    let mut file = File::open(path).map_err(|e| ReleaseError::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    let mut hasher = Sha512::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|e| ReleaseError::Io {
            path: path.to_path_buf(),
            source: e,
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[derive(Debug)]
pub enum ReleaseError {
    Json(String),
    MissingArchive {
        version: String,
    },
    AmbiguousArchive {
        version: String,
        assets: Vec<String>,
    },
    MissingChecksum {
        version: String,
        asset: String,
    },
    UnsupportedArch {
        version: String,
        target: Option<String>,
        assets: Vec<String>,
    },
    ChecksumFormat,
    Io {
        path: std::path::PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for ReleaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReleaseError::Json(e) => write!(f, "release JSON is malformed: {e}"),
            ReleaseError::MissingArchive { version } => {
                write!(f, "release {version} has no .tar.gz archive")
            }
            ReleaseError::AmbiguousArchive { version, assets } => write!(
                f,
                "release {version} has more than one .tar.gz archive: {}",
                assets.join(", ")
            ),
            ReleaseError::MissingChecksum { version, asset } => {
                write!(f, "release {version} has no .sha512sum matching {asset}")
            }
            ReleaseError::UnsupportedArch {
                version,
                target,
                assets,
            } => write!(
                f,
                "release {version} publishes no archive for {} (assets: {})",
                target.as_deref().unwrap_or("the host architecture"),
                assets.join(", ")
            ),
            ReleaseError::ChecksumFormat => {
                f.write_str("the .sha512sum document has no 128-hex SHA-512 line")
            }
            ReleaseError::Io { path, source } => {
                write!(f, "could not read {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for ReleaseError {}
