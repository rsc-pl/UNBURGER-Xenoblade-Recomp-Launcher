// SPDX-License-Identifier: GPL-3.0-or-later
//! Official GitHub Releases discovery for the managed launcher image.
//!
//! The launcher reads the public release list from the repository's REST API and keeps the stable
//! releases that carry a compatible Linux AppImage. GitHub publishes the asset size and a SHA-256
//! digest with each uploaded asset; an asset without a valid digest is not offered for automatic
//! installation, because the installer must verify the download before it replaces the running
//! image.
//!
//! The API response is the only production input. No version, URL, size or checksum is compiled
//! into this module; a local JSON index remains available as an explicit development override.

use serde::Deserialize;

use crate::proton_manager::{HttpTransport, UreqTransport};

use super::launcher_release::{
    LauncherAsset, LauncherRelease, LauncherReleaseError, ReleaseIndex, ReleaseSource,
    RELEASE_INDEX_SCHEMA,
};
use crate::updates::parse_version;

/// Public GitHub Releases API for the launcher repository.
pub const GITHUB_RELEASES_API: &str =
    "https://api.github.com/repos/rsc-pl/UNBURGER-Xenoblade-Recomp-Launcher/releases";

/// Human-facing releases page, used when a build cannot replace itself automatically.
pub const GITHUB_RELEASES_PAGE: &str =
    "https://github.com/rsc-pl/UNBURGER-Xenoblade-Recomp-Launcher/releases";

/// GitHub does not publish a release channel, so every non-draft, non-prerelease entry is treated
/// as stable. Both exclusions are applied before a release is mapped.
const STABLE_CHANNEL: &str = "stable";

#[derive(Clone, Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Clone, Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
    #[serde(default)]
    browser_download_url: String,
    #[serde(default)]
    state: Option<String>,
}

/// Reads the public release list. The transport is injectable so parsing and filtering can be
/// tested without network access.
pub struct GitHubReleaseSource {
    api_url: String,
    transport: Box<dyn HttpTransport>,
}

impl GitHubReleaseSource {
    pub fn new() -> Self {
        Self {
            api_url: GITHUB_RELEASES_API.to_string(),
            transport: Box::new(UreqTransport),
        }
    }

    pub fn with_transport(api_url: impl Into<String>, transport: Box<dyn HttpTransport>) -> Self {
        Self {
            api_url: api_url.into(),
            transport,
        }
    }
}

impl Default for GitHubReleaseSource {
    fn default() -> Self {
        Self::new()
    }
}

impl ReleaseSource for GitHubReleaseSource {
    fn index(&self) -> Result<ReleaseIndex, LauncherReleaseError> {
        let text = self
            .transport
            .get_text(&self.api_url)
            .map_err(LauncherReleaseError::Http)?;
        let raw: Vec<GitHubRelease> = serde_json::from_str(&text)
            .map_err(|error| LauncherReleaseError::InvalidMetadata(error.to_string()))?;
        let mut releases: Vec<LauncherRelease> = raw.into_iter().filter_map(map_release).collect();
        releases.sort_by(|left, right| {
            parse_version(&right.version).cmp(&parse_version(&left.version))
        });
        let index = ReleaseIndex {
            schema: RELEASE_INDEX_SCHEMA,
            channel: Some(STABLE_CHANNEL.to_string()),
            releases,
        };
        index.validate()?;
        Ok(index)
    }
}

fn map_release(release: GitHubRelease) -> Option<LauncherRelease> {
    if release.draft || release.prerelease {
        return None;
    }
    let version = normalize_version(&release.tag_name)?;
    let appimage = release
        .assets
        .iter()
        .filter(|asset| compatible_appimage(asset))
        .filter_map(map_asset)
        .min_by(|left, right| left.name.cmp(&right.name))?;
    Some(LauncherRelease {
        version,
        tag: Some(release.tag_name),
        channel: Some(STABLE_CHANNEL.to_string()),
        published_at: release.published_at,
        notes: release.body.unwrap_or_default(),
        page_url: release.html_url.filter(|url| valid_https(url)),
        appimage,
    })
}

/// A release tag may carry one optional `v`/`V` prefix. The mapping keeps four numeric components
/// so the comparison and the displayed version use the same shape.
fn normalize_version(value: &str) -> Option<String> {
    let parsed = parse_version(value)?;
    Some(format!(
        "{}.{}.{}.{}",
        parsed.0, parsed.1, parsed.2, parsed.3
    ))
}

fn compatible_appimage(asset: &GitHubAsset) -> bool {
    if asset
        .state
        .as_deref()
        .is_some_and(|state| state != "uploaded")
    {
        return false;
    }
    asset.name.starts_with("Xenoblade-Recomp-Launcher-")
        && asset.name.ends_with("-x86_64.AppImage")
        && !asset.name.contains('/')
        && !asset.name.contains('\\')
}

fn map_asset(asset: &GitHubAsset) -> Option<LauncherAsset> {
    let sha256 = parse_digest(asset.digest.as_deref())?;
    if !valid_https(&asset.browser_download_url) {
        return None;
    }
    Some(LauncherAsset {
        name: asset.name.clone(),
        url: asset.browser_download_url.clone(),
        sha256,
        size: (asset.size > 0).then_some(asset.size),
    })
}

/// GitHub reports `sha256:<hex>`. A missing or malformed digest leaves the release without a
/// compatible asset, so the updater never offers a download it cannot verify.
fn parse_digest(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    let hash = value
        .strip_prefix("sha256:")
        .or_else(|| value.strip_prefix("SHA256:"))?;
    if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(hash.to_ascii_lowercase())
}

fn valid_https(url: &str) -> bool {
    url.starts_with("https://")
        && !url
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proton_manager::{DownloadControl, DownloadOutcome, DownloadProgress};
    use std::path::Path;

    struct FixtureHttp(String);

    impl HttpTransport for FixtureHttp {
        fn get_text(&self, _url: &str) -> Result<String, String> {
            Ok(self.0.clone())
        }

        fn download(
            &self,
            _url: &str,
            _resume_from: u64,
            _destination: &Path,
            _progress: &mut dyn FnMut(DownloadProgress) -> DownloadControl,
        ) -> Result<DownloadOutcome, String> {
            Err("no download in this fixture".into())
        }
    }

    fn source(json: &str) -> GitHubReleaseSource {
        GitHubReleaseSource::with_transport(
            GITHUB_RELEASES_API,
            Box::new(FixtureHttp(json.to_string())),
        )
    }

    fn asset(name: &str, digest: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "name": name,
            "size": 42_715_640_u64,
            "digest": digest,
            "state": "uploaded",
            "browser_download_url": format!(
                "https://github.com/rsc-pl/UNBURGER-Xenoblade-Recomp-Launcher/releases/download/v0.4.0.4/{name}"
            ),
        })
    }

    fn release(tag: &str, prerelease: bool, assets: Vec<serde_json::Value>) -> serde_json::Value {
        serde_json::json!({
            "tag_name": tag,
            "name": tag,
            "draft": false,
            "prerelease": prerelease,
            "published_at": "2026-12-13T20:21:31Z",
            "body": format!("Notes for {tag}."),
            "html_url": format!(
                "https://github.com/rsc-pl/UNBURGER-Xenoblade-Recomp-Launcher/releases/tag/{tag}"
            ),
            "assets": assets,
        })
    }

    #[test]
    fn a_stable_release_maps_to_a_verified_appimage() {
        let json = serde_json::to_string(&vec![release(
            "v0.4.0.4",
            false,
            vec![
                asset(
                    "Xenoblade-Recomp-Launcher-0.4.0.4-aarch64.AppImage",
                    Some("sha256:00"),
                ),
                asset(
                    "Xenoblade-Recomp-Launcher-0.4.0.4-x86_64.AppImage",
                    Some(&format!("sha256:{}", "a".repeat(64))),
                ),
                asset(
                    "Xenoblade-Recomp-Launcher-0.4.0.4-x86_64.AppImage.sha256",
                    Some(&format!("sha256:{}", "b".repeat(64))),
                ),
            ],
        )])
        .unwrap();
        let index = source(&json).index().unwrap();
        let release = index.latest_after("0.4.0.3").unwrap();
        assert_eq!(release.version, "0.4.0.4");
        assert_eq!(release.tag.as_deref(), Some("v0.4.0.4"));
        assert_eq!(release.channel.as_deref(), Some("stable"));
        assert_eq!(
            release.appimage.name,
            "Xenoblade-Recomp-Launcher-0.4.0.4-x86_64.AppImage"
        );
        assert_eq!(release.appimage.sha256, "a".repeat(64));
        assert_eq!(release.appimage.size, Some(42_715_640));
        assert!(release.appimage.url.contains("/download/v0.4.0.4/"));
        assert!(release
            .page_url
            .as_deref()
            .unwrap()
            .starts_with("https://github.com/"));
        assert!(release.notes.contains("Notes for"));
    }

    #[test]
    fn prereleases_drafts_and_unparseable_tags_are_excluded() {
        let json = serde_json::to_string(&vec![
            release(
                "v0.4.0.4",
                false,
                vec![asset(
                    "Xenoblade-Recomp-Launcher-0.4.0.4-x86_64.AppImage",
                    Some(&format!("sha256:{}", "a".repeat(64))),
                )],
            ),
            {
                let mut prerelease = release(
                    "v0.5.0",
                    true,
                    vec![asset(
                        "Xenoblade-Recomp-Launcher-0.5.0-x86_64.AppImage",
                        Some(&format!("sha256:{}", "b".repeat(64))),
                    )],
                );
                prerelease["prerelease"] = serde_json::json!(true);
                prerelease
            },
            release(
                "nightly",
                false,
                vec![asset(
                    "Xenoblade-Recomp-Launcher-nightly-x86_64.AppImage",
                    Some(&format!("sha256:{}", "c".repeat(64))),
                )],
            ),
        ])
        .unwrap();
        let index = source(&json).index().unwrap();
        assert_eq!(index.releases.len(), 1);
        assert_eq!(index.releases[0].version, "0.4.0.4");
        assert!(index.latest_after("0.4.0.4").is_none());
    }

    #[test]
    fn an_asset_without_a_valid_digest_is_not_offered() {
        let json = serde_json::to_string(&vec![
            release(
                "v0.4.0.4",
                false,
                vec![asset(
                    "Xenoblade-Recomp-Launcher-0.4.0.4-x86_64.AppImage",
                    None,
                )],
            ),
            release(
                "v0.4.0.5",
                false,
                vec![asset(
                    "Xenoblade-Recomp-Launcher-0.4.0.5-x86_64.AppImage",
                    Some("sha256:not-a-digest"),
                )],
            ),
            release(
                "v0.4.0.6",
                false,
                vec![asset(
                    "Xenoblade-Recomp-Launcher-0.4.0.6-x86_64.AppImage",
                    Some("sha256:0123456789abcdef"),
                )],
            ),
        ])
        .unwrap();
        let index = source(&json).index().unwrap();
        assert!(index.releases.is_empty());
        assert!(index.latest_after("0.4.0.3").is_none());
    }

    #[test]
    fn incompatible_assets_do_not_make_a_release_installable() {
        let json = serde_json::to_string(&vec![release(
            "v0.4.0.4",
            false,
            vec![
                asset(
                    "Xenoblade-Recomp-Launcher-0.4.0.4-aarch64.AppImage",
                    Some(&format!("sha256:{}", "a".repeat(64))),
                ),
                asset(
                    "Xenoblade-Recomp-Launcher-0.4.0.4-x86_64.AppImage.zsync",
                    Some(&format!("sha256:{}", "b".repeat(64))),
                ),
                asset("notes.txt", Some(&format!("sha256:{}", "c".repeat(64)))),
            ],
        )])
        .unwrap();
        let index = source(&json).index().unwrap();
        assert!(index.releases.is_empty());
    }

    #[test]
    fn versions_accept_one_optional_v_prefix_and_four_components() {
        assert_eq!(normalize_version("v0.4.0.4").as_deref(), Some("0.4.0.4"));
        assert_eq!(normalize_version("V0.4.0.4").as_deref(), Some("0.4.0.4"));
        assert_eq!(normalize_version("0.4.0").as_deref(), Some("0.4.0.0"));
        assert_eq!(normalize_version("vv0.4.0.4"), None);
        assert_eq!(normalize_version("0.4.0.4-beta"), None);
    }
}
