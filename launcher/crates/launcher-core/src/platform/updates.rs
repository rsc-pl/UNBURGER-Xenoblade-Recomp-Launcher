// SPDX-License-Identifier: GPL-3.0-or-later
//! Windows release asset selection and staged-update decision rules.
//!
//! Selection is host-aware and single-asset: a Windows host accepts only the exact
//! `Xenoblade-Recomp-Launcher-<four-component-version>-windows-x64.zip` name. Update installation
//! never replaces a running executable; staged changes are applied by the next-start helper and
//! rolled back from a verified previous copy.

use serde::{Deserialize, Serialize};

use crate::updates::parse_version;

pub const ASSET_PREFIX: &str = "Xenoblade-Recomp-Launcher-";
pub const WINDOWS_ASSET_SUFFIX: &str = "-windows-x64.zip";
pub const LINUX_ASSET_SUFFIX: &str = "-x86_64.AppImage";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ReleaseAsset {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub digest: Option<String>,
    #[serde(default)]
    pub browser_download_url: String,
    #[serde(default)]
    pub state: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ReleaseInfo {
    #[serde(default)]
    pub tag_name: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedReleaseAsset {
    pub asset: String,
    pub version: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReleaseReject {
    UnstableRelease,
    InvalidVersion,
    UnsafeName,
    MultipleMatchingAssets,
    NoMatchingAsset,
    MissingDigest,
    InvalidDigest,
    NonHttps,
}

impl ReleaseReject {
    pub const fn as_str(self) -> &'static str {
        match self {
            ReleaseReject::UnstableRelease => "unstable_release",
            ReleaseReject::InvalidVersion => "invalid_version",
            ReleaseReject::UnsafeName => "unsafe_name",
            ReleaseReject::MultipleMatchingAssets => "multiple_matching_assets",
            ReleaseReject::NoMatchingAsset => "no_matching_asset",
            ReleaseReject::MissingDigest => "missing_digest",
            ReleaseReject::InvalidDigest => "invalid_digest",
            ReleaseReject::NonHttps => "non_https",
        }
    }
}

pub fn normalize_version(text: &str) -> Option<String> {
    let parsed = parse_version(text)?;
    Some(format!(
        "{}.{}.{}.{}",
        parsed.0, parsed.1, parsed.2, parsed.3
    ))
}

pub fn safe_asset_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    if name
        .chars()
        .any(|character| (character as u32) < 32 || character as u32 == 127)
    {
        return false;
    }
    !name.contains('/') && !name.contains('\\') && !name.contains("..") && !name.starts_with('-')
}

fn host_suffix(host_os: &str, host_arch: &str) -> Option<&'static str> {
    match (host_os, host_arch) {
        ("windows", "x86_64") => Some(WINDOWS_ASSET_SUFFIX),
        ("linux", "x86_64") => Some(LINUX_ASSET_SUFFIX),
        _ => None,
    }
}

fn classify_asset(name: &str, suffix: &str, version: &str) -> bool {
    name == format!("{ASSET_PREFIX}{version}{suffix}")
}

fn parse_asset_digest(value: Option<&str>) -> Result<String, ReleaseReject> {
    let Some(text) = value else {
        return Err(ReleaseReject::MissingDigest);
    };
    let trimmed = text.trim();
    let digest = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))
        .ok_or(ReleaseReject::InvalidDigest)?;
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(ReleaseReject::InvalidDigest);
    }
    Ok(digest.to_ascii_lowercase())
}

pub fn select_release_asset(
    host_os: &str,
    host_arch: &str,
    release: &ReleaseInfo,
) -> Result<SelectedReleaseAsset, ReleaseReject> {
    if release.draft || release.prerelease {
        return Err(ReleaseReject::UnstableRelease);
    }
    let Some(version) = normalize_version(&release.tag_name) else {
        return Err(ReleaseReject::InvalidVersion);
    };
    let suffix = host_suffix(host_os, host_arch);
    let mut matching: Vec<&ReleaseAsset> = Vec::new();
    for asset in &release.assets {
        if let Some(state) = asset.state.as_deref() {
            if state != "uploaded" {
                continue;
            }
        }
        let safe = safe_asset_name(&asset.name);
        let classified = suffix.is_some_and(|suffix| classify_asset(&asset.name, suffix, &version));
        if !safe && !classified {
            let unsafe_host_name = asset.name.starts_with(ASSET_PREFIX)
                && match host_os {
                    "windows" => asset.name.ends_with(WINDOWS_ASSET_SUFFIX),
                    "linux" => asset.name.ends_with(LINUX_ASSET_SUFFIX),
                    _ => false,
                };
            if unsafe_host_name {
                return Err(ReleaseReject::UnsafeName);
            }
            continue;
        }
        if classified {
            matching.push(asset);
        }
    }
    if matching.len() > 1 {
        return Err(ReleaseReject::MultipleMatchingAssets);
    }
    let Some(asset) = matching.first() else {
        return Err(ReleaseReject::NoMatchingAsset);
    };
    let digest = parse_asset_digest(asset.digest.as_deref())?;
    let url = asset.browser_download_url.as_str();
    if !url.starts_with("https://")
        || url
            .chars()
            .any(|character| character.is_whitespace() || (character as u32) < 32)
    {
        return Err(ReleaseReject::NonHttps);
    }
    let _ = digest;
    Ok(SelectedReleaseAsset {
        asset: asset.name.clone(),
        version,
    })
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UpdateGiven {
    #[serde(default)]
    pub game_running: bool,
    #[serde(default)]
    pub download_sha_ok: bool,
    #[serde(default)]
    pub zip_safe: bool,
    #[serde(default)]
    pub manifest_version_ok: bool,
    #[serde(default)]
    pub target_running: bool,
    #[serde(default)]
    pub helper_available: bool,
    #[serde(default)]
    pub pending_state: bool,
    #[serde(default)]
    pub pending_version: Option<String>,
    #[serde(default)]
    pub swap_result: Option<String>,
    #[serde(default)]
    pub backup_valid: bool,
    #[serde(default)]
    pub target_matches: Option<String>,
    #[serde(default)]
    pub previous_valid: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateDecision {
    pub outcome: String,
    pub reason: Option<String>,
    pub target_matches: Option<String>,
    pub retains_previous: Option<bool>,
    pub mutates_running_exe: bool,
    pub preserves_game_install: bool,
    pub preserves_user_data: bool,
}

impl UpdateDecision {
    fn base(outcome: &str) -> Self {
        Self {
            outcome: outcome.to_string(),
            reason: None,
            target_matches: None,
            retains_previous: None,
            mutates_running_exe: false,
            preserves_game_install: true,
            preserves_user_data: true,
        }
    }

    fn refuse(outcome: &str, reason: &str) -> Self {
        let mut decision = Self::base(outcome);
        decision.reason = Some(reason.to_string());
        decision
    }

    fn target(mut self, target: &str) -> Self {
        self.target_matches = Some(target.to_string());
        self
    }

    fn retains(mut self, retains: bool) -> Self {
        self.retains_previous = Some(retains);
        self
    }
}

pub fn decide_update_swap(request: &str, given: &UpdateGiven) -> UpdateDecision {
    match request {
        "install_update" => {
            if given.game_running {
                UpdateDecision::refuse("refuse", "game_running")
            } else if !given.download_sha_ok {
                UpdateDecision::refuse("refuse", "checksum_mismatch")
            } else if !given.zip_safe {
                UpdateDecision::refuse("refuse", "unsafe_archive")
            } else if !given.manifest_version_ok {
                UpdateDecision::refuse("refuse", "manifest_mismatch")
            } else if given.target_running && !given.helper_available {
                UpdateDecision::refuse("refuse", "helper_unavailable")
            } else {
                UpdateDecision::base("staged_pending_next_start")
            }
        }
        "apply_pending" => {
            if !given.pending_state {
                UpdateDecision::refuse("refuse", "no_pending_update")
            } else if given.target_running {
                UpdateDecision::refuse("refuse", "locked_target")
            } else if !given.helper_available {
                UpdateDecision::refuse("refuse", "helper_unavailable")
            } else {
                match given.swap_result.as_deref() {
                    Some("success") => UpdateDecision::base("applied").target("new").retains(true),
                    Some("fail_before_rename") => UpdateDecision::base("rolled_back").target("old"),
                    Some("fail_after_rename") => {
                        if given.backup_valid {
                            UpdateDecision::base("rolled_back").target("old")
                        } else {
                            UpdateDecision::base("failed_manual").target("unknown")
                        }
                    }
                    _ => UpdateDecision::base("failed_manual"),
                }
            }
        }
        "recover" => {
            if !given.pending_state {
                UpdateDecision::base("no_op")
            } else if given.target_matches.as_deref() == Some("new") {
                UpdateDecision::base("applied").target("new").retains(true)
            } else if given.target_matches.as_deref() == Some("old") && given.backup_valid {
                UpdateDecision::base("rolled_back").target("old")
            } else {
                UpdateDecision::base("failed_manual")
            }
        }
        "rollback" => {
            if given.game_running {
                UpdateDecision::refuse("refuse", "game_running")
            } else if !given.previous_valid {
                UpdateDecision::refuse("refuse", "previous_invalid")
            } else if given.target_running {
                UpdateDecision::refuse("refuse", "locked_target")
            } else {
                let _ = &given.pending_version;
                UpdateDecision::base("rolled_back").target("old")
            }
        }
        _ => UpdateDecision::base("failed_manual"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_only_the_host_asset_for_the_release_version() {
        let release = ReleaseInfo {
            tag_name: "v0.4.1".into(),
            assets: vec![ReleaseAsset {
                name: "Xenoblade-Recomp-Launcher-0.4.1.0-windows-x64.zip".into(),
                digest: Some(format!("sha256:{}", "2".repeat(64))),
                browser_download_url: "https://example.invalid/a.zip".into(),
                state: Some("uploaded".into()),
                ..ReleaseAsset::default()
            }],
            ..ReleaseInfo::default()
        };
        let selected = select_release_asset("windows", "x86_64", &release).unwrap();
        assert_eq!(selected.version, "0.4.1.0");
        assert_eq!(
            select_release_asset("linux", "x86_64", &release),
            Err(ReleaseReject::NoMatchingAsset)
        );
    }

    #[test]
    fn running_launcher_is_never_replaced_in_place() {
        let given = UpdateGiven {
            download_sha_ok: true,
            zip_safe: true,
            manifest_version_ok: true,
            target_running: true,
            helper_available: true,
            ..UpdateGiven::default()
        };
        let decision = decide_update_swap("install_update", &given);
        assert_eq!(decision.outcome, "staged_pending_next_start");
        assert!(!decision.mutates_running_exe);
        assert!(decision.preserves_game_install);
        assert!(decision.preserves_user_data);
    }
}
