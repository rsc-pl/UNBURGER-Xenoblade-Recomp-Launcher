// SPDX-License-Identifier: GPL-3.0-or-later
//! UNBURGER release identification and strict Switch 2 asset selection.
//!
//! The upstream project publishes **separate Switch 1 and Switch 2 archives**. The launcher must
//! never choose a ZIP because it is first, newest or the only asset: it must prove the asset is
//! the Switch 2 variant by all three of
//!
//! 1. the real asset naming convention,
//! 2. the archive's Switch 2 structure (`romfs/ub` + `exefs/<build-id>.ips`), and
//! 3. exe-patch compatibility (the IPS target Build ID matches the installed `main`).
//!
//! If the newest release has no compatible Switch 2 archive, older releases are searched. A
//! Switch 1 archive is never a fallback. If no unique compatible Switch 2 archive exists, the
//! installation aborts with a visible error.

use serde::{Deserialize, Serialize};

pub const REPO: &str = "rsc-pl/Xenoblade-2-Unburger";
pub const REPO_URL: &str = "https://github.com/rsc-pl/Xenoblade-2-Unburger";
pub const RELEASES_API: &str =
    "https://api.github.com/repos/rsc-pl/Xenoblade-2-Unburger/releases?per_page=100";
pub const AUTHOR: &str = "rsc-pl";

/// Base game version this provider requires. Future versions are accepted only after the release
/// metadata and the installed executable (Build ID / patched ExeFS) validate.
pub const TARGET_GAME_VERSION: &str = "3.0.1";
pub const TARGET_BUILD_ID_16: &str = "8BEF68ED1EEBC24B";
pub const TARGET_BUILD_ID_40: &str = "8BEF68ED1EEBC24BF7278040E63B83F6E417E2E2";

/// UNBURGER Switch 2 runs translated English text through the game's Japanese runtime slot.
/// The actual `nxrt.ini` key is `[system] language` (`NXRT_SYSTEM_LANGUAGE`); its accepted value
/// is the Switch language name, not `ja`/`jp`.
pub const REQUIRED_LANGUAGE: &str = "Japanese";
pub const MOD_DIR_NAME: &str = "UNBURGER";
pub const VOICE_PACK_CODE: &str = "unburger_en";

/// Xenoblade 2 asset stems. The shared classifier adds both edition markers and the voice form.
pub const ASSET_STEMS: RepositoryAssetStems = RepositoryAssetStems {
    translation: "xenoblade-2-unburger",
    voice: Some("xenoblade-2-voice-subtitles-unburger"),
};

/// The repository-specific leading part of an official asset name, without an edition marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepositoryAssetStems {
    /// Leading stem for a translation archive, e.g. `xenoblade-3-unburger`.
    pub translation: &'static str,
    /// Leading stem for an optional voice-subtitle archive.
    pub voice: Option<&'static str>,
}

fn strip_separator(value: &str) -> Option<&str> {
    value.strip_prefix('-').or_else(|| value.strip_prefix('_'))
}

/// The edition marker that follows `stem` in `name`. Both the long `Switch1`/`Switch2` and the
/// short `SW1`/`SW2` forms are accepted. The marker must end at a separator so an arbitrary name
/// cannot match by accident.
fn edition_after_stem(name: &str, stem: &str) -> Option<Edition> {
    let rest = strip_separator(name.strip_prefix(stem)?)?;
    for (marker, edition) in [
        ("switch2", Edition::Switch2),
        ("sw2", Edition::Switch2),
        ("switch1", Edition::Switch1),
        ("sw1", Edition::Switch1),
    ] {
        if rest
            .strip_prefix(marker)
            .and_then(strip_separator)
            .is_some()
        {
            return Some(edition);
        }
    }
    None
}

/// Classify one official asset name with the shared edition rules. A ZIP without a recognised
/// translation or voice stem is `Other`; it is never a candidate by accident.
pub fn classify_repository_asset(name: &str, stems: RepositoryAssetStems) -> AssetKind {
    let lower = name.trim().to_ascii_lowercase();
    if !lower.ends_with(".zip") {
        return AssetKind::Other;
    }
    if let Some(voice) = stems.voice {
        if let Some(edition) = edition_after_stem(&lower, voice) {
            return AssetKind::VoiceSubtitles(edition);
        }
    }
    if let Some(edition) = edition_after_stem(&lower, stems.translation) {
        return AssetKind::Translation(edition);
    }
    AssetKind::Other
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edition {
    Switch1,
    Switch2,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssetKind {
    Translation(Edition),
    VoiceSubtitles(Edition),
    Other,
}

impl AssetKind {
    pub fn is_switch2_translation(self) -> bool {
        matches!(self, AssetKind::Translation(Edition::Switch2))
    }

    pub fn is_switch2_voice(self) -> bool {
        matches!(self, AssetKind::VoiceSubtitles(Edition::Switch2))
    }
}

/// Classify by the project's real asset names. A generic `*.zip` is `Other`; it is never a
/// candidate by accident.
pub fn classify_asset(name: &str) -> AssetKind {
    classify_repository_asset(name, ASSET_STEMS)
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct GithubAsset {
    pub name: String,
    pub size: u64,
    pub browser_download_url: String,
    #[serde(default)]
    pub digest: Option<String>,
    #[serde(default)]
    pub content_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct GithubRelease {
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
    pub assets: Vec<GithubAsset>,
}

impl GithubRelease {
    pub fn display_name(&self) -> String {
        self.name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.tag_name)
            .to_string()
    }

    pub fn switch2_translation_assets(&self) -> Vec<&GithubAsset> {
        self.assets
            .iter()
            .filter(|a| classify_asset(&a.name).is_switch2_translation())
            .collect()
    }

    pub fn switch2_voice_assets(&self) -> Vec<&GithubAsset> {
        self.assets
            .iter()
            .filter(|a| classify_asset(&a.name).is_switch2_voice())
            .collect()
    }

    pub fn has_switch1_only(&self) -> bool {
        let has_s1 = self.assets.iter().any(|a| {
            matches!(
                classify_asset(&a.name),
                AssetKind::Translation(Edition::Switch1)
                    | AssetKind::VoiceSubtitles(Edition::Switch1)
            )
        });
        has_s1 && self.switch2_translation_assets().is_empty()
    }
}

/// Evidence produced by inspecting a downloaded candidate. Selection uses this, not just the
/// asset name, so a mislabelled or wrong-edition archive cannot be installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeResult {
    pub archive_sha256: String,
    pub structure_switch2: bool,
    pub ips_build_ids: Vec<String>,
    pub build_id_compatible: bool,
    pub patched_exefs_sha256: Option<String>,
    pub reason: Option<String>,
}

impl ProbeResult {
    pub fn compatible(&self) -> bool {
        self.structure_switch2 && self.build_id_compatible && self.reason.is_none()
    }
}

/// Probe one asset. Implemented by the archive/manager layer with a real download; tests use a
/// fake so the selection rule can be exercised without network access.
pub trait CandidateProbe {
    fn probe(
        &mut self,
        release: &GithubRelease,
        asset: &GithubAsset,
    ) -> Result<ProbeResult, String>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompatibilityContext {
    pub game_version: String,
    pub main_build_id: String,
    pub patched_exefs_sha256: Option<String>,
}

impl CompatibilityContext {
    pub fn xc2_301(main_build_id: impl Into<String>) -> Self {
        Self {
            game_version: TARGET_GAME_VERSION.into(),
            main_build_id: main_build_id.into(),
            patched_exefs_sha256: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedRelease {
    pub release: GithubRelease,
    pub asset: GithubAsset,
    pub probe: ProbeResult,
    /// True when at least one newer release had a Switch2-named asset that failed compatibility.
    pub skipped_newer: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SelectionError {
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

impl std::fmt::Display for SelectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SelectionError::NoReleases => write!(f, "the UNBURGER repository has no releases"),
            SelectionError::NoSwitch2Candidates { searched } => write!(
                f,
                "no Switch 2 UNBURGER asset (Xenoblade-2-Unburger-Switch2-*.zip) was found in {searched} release(s); a Switch 1 archive is never used"
            ),
            SelectionError::AmbiguousCompatible { release, assets } => write!(
                f,
                "release {release} contains more than one compatible Switch 2 UNBURGER asset ({}); refusing to guess",
                assets.join(", ")
            ),
            SelectionError::NoCompatibleSwitch2 { searched } => write!(
                f,
                "no compatible Switch 2 UNBURGER archive was found in {} release(s); the IPS Build ID does not match this game dump ({}). A Switch 1 archive is never used",
                searched.len(),
                searched.join(", ")
            ),
        }
    }
}

impl std::error::Error for SelectionError {}

/// Strict selection over releases sorted newest-first.
///
/// A release is considered only if it contains at least one asset whose *name* is a Switch 2
/// translation archive. Every such asset is probed; exactly one compatible candidate wins. If a
/// release has several compatible candidates the selection aborts. If none is compatible, the
/// search continues with the next older release. Switch 1 assets are never probed as candidates.
pub fn select_compatible_release(
    releases: &[GithubRelease],
    probe: &mut dyn CandidateProbe,
) -> Result<SelectedRelease, SelectionError> {
    if releases.is_empty() {
        return Err(SelectionError::NoReleases);
    }

    let mut ordered: Vec<&GithubRelease> = releases.iter().filter(|r| !r.draft).collect();
    // ISO-8601 timestamps sort lexicographically. Missing dates go last; the API order is kept
    // stable for ties.
    ordered.sort_by(|a, b| {
        b.published_at
            .as_deref()
            .unwrap_or("")
            .cmp(a.published_at.as_deref().unwrap_or(""))
    });

    let mut searched = 0usize;
    let mut saw_switch2_name = false;
    let mut skipped_newer = false;
    let mut reasons: Vec<String> = Vec::new();

    for release in ordered {
        let candidates = release.switch2_translation_assets();
        if candidates.is_empty() {
            if release.has_switch1_only() {
                reasons.push(format!("{}: Switch 1 only", release.tag_name));
            }
            continue;
        }
        saw_switch2_name = true;
        searched += 1;

        let mut compatible: Vec<(&GithubAsset, ProbeResult)> = Vec::new();
        let mut incompatible: Vec<String> = Vec::new();
        for asset in candidates {
            match probe.probe(release, asset) {
                Ok(result) if result.compatible() => compatible.push((asset, result)),
                Ok(result) => incompatible.push(format!(
                    "{}: {}",
                    asset.name,
                    result.reason.unwrap_or_else(|| "incompatible".into())
                )),
                Err(err) => incompatible.push(format!("{}: {err}", asset.name)),
            }
        }

        if compatible.len() > 1 {
            return Err(SelectionError::AmbiguousCompatible {
                release: release.tag_name.clone(),
                assets: compatible.iter().map(|(a, _)| a.name.clone()).collect(),
            });
        }
        if let Some((asset, result)) = compatible.pop() {
            return Ok(SelectedRelease {
                release: release.clone(),
                asset: asset.clone(),
                probe: result,
                skipped_newer,
            });
        }
        skipped_newer = true;
        reasons.push(format!(
            "{}: no compatible Switch 2 archive ({})",
            release.tag_name,
            incompatible.join("; ")
        ));
    }

    if !saw_switch2_name {
        Err(SelectionError::NoSwitch2Candidates { searched })
    } else {
        Err(SelectionError::NoCompatibleSwitch2 { searched: reasons })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset(name: &str) -> GithubAsset {
        GithubAsset {
            name: name.into(),
            size: 123,
            browser_download_url: format!("https://example.invalid/{name}"),
            digest: Some("sha256:00".into()),
            content_type: Some("application/zip".into()),
        }
    }

    fn release(tag: &str, date: &str, names: &[&str]) -> GithubRelease {
        GithubRelease {
            tag_name: tag.into(),
            name: Some(tag.into()),
            published_at: Some(date.into()),
            body: None,
            draft: false,
            prerelease: false,
            assets: names.iter().map(|n| asset(n)).collect(),
        }
    }

    struct FakeProbe {
        good: Vec<String>,
        fail: Vec<String>,
    }

    impl CandidateProbe for FakeProbe {
        fn probe(
            &mut self,
            _release: &GithubRelease,
            asset: &GithubAsset,
        ) -> Result<ProbeResult, String> {
            if self.good.iter().any(|n| n == &asset.name) {
                Ok(ProbeResult {
                    archive_sha256: "abc".into(),
                    structure_switch2: true,
                    ips_build_ids: vec![TARGET_BUILD_ID_40.into()],
                    build_id_compatible: true,
                    patched_exefs_sha256: Some("def".into()),
                    reason: None,
                })
            } else if self.fail.iter().any(|n| n == &asset.name) {
                Ok(ProbeResult {
                    archive_sha256: "bad".into(),
                    structure_switch2: true,
                    ips_build_ids: vec!["DEADBEEF".into()],
                    build_id_compatible: false,
                    patched_exefs_sha256: None,
                    reason: Some("IPS Build ID does not match this dump".into()),
                })
            } else {
                Err("not downloaded".into())
            }
        }
    }

    #[test]
    fn classifies_the_real_asset_names_and_never_treats_switch1_as_switch2() {
        let sw2 = classify_asset("Xenoblade-2-Unburger-Switch2-0-9-4.zip");
        let sw1 = classify_asset("Xenoblade-2-Unburger-Switch1-0-9-4.zip");
        let short_sw2 = classify_asset("Xenoblade-2-Unburger-SW2-0-9.5.zip");
        let short_sw1 = classify_asset("Xenoblade-2-Unburger-SW1-0-9.5.zip");
        let voice = classify_asset("Xenoblade-2-Voice-Subtitles-Unburger-Switch2-0-9-4-.zip");
        assert!(sw2.is_switch2_translation());
        assert!(short_sw2.is_switch2_translation());
        assert_eq!(
            classify_asset("Xenoblade-2-Unburger-0-9-4.zip"),
            AssetKind::Other
        );
        assert!(matches!(sw1, AssetKind::Translation(Edition::Switch1)));
        assert!(matches!(
            short_sw1,
            AssetKind::Translation(Edition::Switch1)
        ));
        assert!(voice.is_switch2_voice());
        assert!(
            classify_asset("Xenoblade-2-Voice-Subtitles-Unburger-SW2-0-9-5-.zip")
                .is_switch2_voice()
        );
    }

    #[test]
    fn every_title_uses_the_shared_edition_classifier_for_short_and_legacy_stems() {
        type Classifier = fn(&str) -> AssetKind;
        let cases: [(Classifier, &str, &str, &str, &str); 4] = [
            (
                crate::profile::classify_asset,
                "Xenoblade-2-Unburger-SW2-0-9.5.zip",
                "Xenoblade-2-Unburger-SW1-0-9.5.zip",
                "Xenoblade-2-Unburger-Switch2-0-9-4.zip",
                "Xenoblade-2-Unburger-Switch1-0-9-4.zip",
            ),
            (
                crate::xb1::classify_asset,
                "Xenoblade-1-DE-Unburger-SW2-0-3-0.zip",
                "Xenoblade-1-DE-Unburger-SW1-0-3.0.zip",
                "Xenoblade-1-DE-Unburger-Switch2-0-2.zip",
                "Xenoblade-1-DE-Unburger-Switch1-0-2.zip",
            ),
            (
                crate::xb3::classify_asset,
                "Xenoblade-3-Unburger-SW2-0-6.0.zip",
                "Xenoblade-3-Unburger-SW1-0-6.0.zip",
                "Xenoblade-3-Unburger-Switch2-0.5.0.zip",
                "Xenoblade-3-Unburger-Switch1-0.5.0.zip",
            ),
            (
                crate::xcx::classify_asset,
                "Xenoblade-X-DE-Unburger-SW2-0-6.0.zip",
                "Xenoblade-X-DE-Unburger-SW1-0-6.0.zip",
                "Xenoblade-X-DE-Unburger-Switch2-0-5-0.zip",
                "Xenoblade-X-DE-Unburger-Switch1-0-5-0.zip",
            ),
        ];
        for (classify, short_switch2, short_switch1, legacy_switch2, legacy_switch1) in cases {
            assert!(
                matches!(
                    classify(short_switch2),
                    AssetKind::Translation(Edition::Switch2)
                ),
                "rejected {short_switch2}"
            );
            assert!(
                matches!(
                    classify(short_switch1),
                    AssetKind::Translation(Edition::Switch1)
                ),
                "misclassified {short_switch1}"
            );
            assert!(
                !classify(short_switch1).is_switch2_translation(),
                "treated {short_switch1} as Switch 2"
            );
            assert!(
                matches!(
                    classify(legacy_switch2),
                    AssetKind::Translation(Edition::Switch2)
                ),
                "rejected legacy {legacy_switch2}"
            );
            assert!(
                matches!(
                    classify(legacy_switch1),
                    AssetKind::Translation(Edition::Switch1)
                ),
                "misclassified legacy {legacy_switch1}"
            );
            assert!(
                !classify(legacy_switch1).is_switch2_translation(),
                "treated legacy {legacy_switch1} as Switch 2"
            );
        }
    }

    #[test]
    fn selects_switch2_even_when_switch1_is_listed_first() {
        let r = release(
            "V0.9.4",
            "2026-12-04T01:35:57Z",
            &[
                "Xenoblade-2-Unburger-Switch1-0-9-4.zip",
                "Xenoblade-2-Unburger-Switch2-0-9-4.zip",
            ],
        );
        let mut probe = FakeProbe {
            good: vec!["Xenoblade-2-Unburger-Switch2-0-9-4.zip".into()],
            fail: vec![],
        };
        let got = select_compatible_release(&[r], &mut probe).unwrap();
        assert_eq!(got.asset.name, "Xenoblade-2-Unburger-Switch2-0-9-4.zip");
        assert!(!got.skipped_newer);
    }

    #[test]
    fn falls_back_to_an_older_switch2_release_when_the_newest_is_incompatible() {
        let newer = release(
            "V0.9.5",
            "2026-12-10T00:00:00Z",
            &["Xenoblade-2-Unburger-Switch2-0-9-5.zip"],
        );
        let older = release(
            "V0.9.4",
            "2026-12-04T01:35:57Z",
            &["Xenoblade-2-Unburger-Switch2-0-9-4.zip"],
        );
        let mut probe = FakeProbe {
            good: vec!["Xenoblade-2-Unburger-Switch2-0-9-4.zip".into()],
            fail: vec!["Xenoblade-2-Unburger-Switch2-0-9-5.zip".into()],
        };
        let got = select_compatible_release(&[newer, older], &mut probe).unwrap();
        assert_eq!(got.release.tag_name, "V0.9.4");
        assert!(got.skipped_newer);
    }

    #[test]
    fn aborts_when_only_switch1_archives_exist() {
        let r = release(
            "V0.9.4",
            "2026-12-04T01:35:57Z",
            &["Xenoblade-2-Unburger-Switch1-0-9-4.zip"],
        );
        let mut probe = FakeProbe {
            good: vec![],
            fail: vec![],
        };
        let err = select_compatible_release(&[r], &mut probe).unwrap_err();
        assert!(matches!(
            err,
            SelectionError::NoSwitch2Candidates { searched: 0 }
        ));
        assert!(err.to_string().contains("Switch 1 archive is never used"));
    }

    #[test]
    fn aborts_when_no_switch2_asset_is_compatible() {
        let r = release(
            "V0.9.4",
            "2026-12-04T01:35:57Z",
            &["Xenoblade-2-Unburger-Switch2-0-9-4.zip"],
        );
        let mut probe = FakeProbe {
            good: vec![],
            fail: vec!["Xenoblade-2-Unburger-Switch2-0-9-4.zip".into()],
        };
        let err = select_compatible_release(&[r], &mut probe).unwrap_err();
        assert!(matches!(err, SelectionError::NoCompatibleSwitch2 { .. }));
    }

    #[test]
    fn refuses_to_guess_between_two_compatible_switch2_assets() {
        let r = release(
            "V0.9.4",
            "2026-12-04T01:35:57Z",
            &[
                "Xenoblade-2-Unburger-Switch2-0-9-4.zip",
                "Xenoblade-2-Unburger-Switch2-0-9-4-alt.zip",
            ],
        );
        let mut probe = FakeProbe {
            good: vec![
                "Xenoblade-2-Unburger-Switch2-0-9-4.zip".into(),
                "Xenoblade-2-Unburger-Switch2-0-9-4-alt.zip".into(),
            ],
            fail: vec![],
        };
        let err = select_compatible_release(&[r], &mut probe).unwrap_err();
        assert!(matches!(err, SelectionError::AmbiguousCompatible { .. }));
    }
}
