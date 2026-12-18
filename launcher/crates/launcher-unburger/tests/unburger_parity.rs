// SPDX-License-Identifier: GPL-3.0-or-later
//! Cross-title, cross-target UNBURGER discovery and selection contract.
//!
//! The fixture in `tests/data/current-releases.json` records the public V0.9.5, V0.6.0, V0.3.0 and
//! V0.6.0 release metadata for Xenoblade 2, Xenoblade 3, Xenoblade 1 Definitive Edition and
//! Xenoblade X Definitive Edition. Every test uses synthetic install roots and fake HTTP clients;
//! no socket or real installation is opened.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::backend::native_linux::NativeLinuxBackend;
use launcher_core::backend::native_windows::NativeWindowsBackend;
use launcher_core::backend::{BackendId, ExecutionBackend, InstallKind};
use launcher_core::game::GameKind;
use launcher_core::platform::native_windows::NativeWindowsLayout;
use launcher_core::runtime::BuildTarget;
use launcher_core::setup::{
    target_executable_path, target_lift_ready, target_link_ready, target_manifest_path,
};
use launcher_core::storage::StorageLayout;
use launcher_unburger::profile::{
    classify_repository_asset, AssetKind, CandidateProbe, Edition, GithubAsset, GithubRelease,
    ProbeResult, RepositoryAssetStems,
};
use launcher_unburger::update::{
    check_from_fetch, compare_versions, evaluate_update, write_cache, InstalledUpdateFacts,
    UpdateAvailability, UpdatePolicy, UpdateTitle, CACHE_TTL_SECS,
};
use launcher_unburger::{
    xb1, xb3, xcx, Xb1CandidateProbe, Xb3CandidateProbe, XcxCandidateProbe, XB1_REPO, XB3_REPO,
    XCX_REPO,
};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct TitleCase {
    label: &'static str,
    title: UpdateTitle,
    kind: GameKind,
    repo: &'static str,
    game_version: &'static str,
    build_id: &'static str,
    installed_version: &'static str,
    latest_tag: &'static str,
    latest_asset: &'static str,
    previous_asset: &'static str,
}

const TITLES: [TitleCase; 4] = [
    TitleCase {
        label: "XB2",
        title: UpdateTitle::Xc2,
        kind: GameKind::Xc2,
        repo: launcher_unburger::REPO,
        game_version: launcher_unburger::TARGET_GAME_VERSION,
        build_id: launcher_unburger::TARGET_BUILD_ID_40,
        installed_version: "V0.9.4",
        latest_tag: "V0.9.5",
        latest_asset: "Xenoblade-2-Unburger-SW2-0-9.5.zip",
        previous_asset: "Xenoblade-2-Unburger-Switch2-0-9-4.zip",
    },
    TitleCase {
        label: "XB3",
        title: UpdateTitle::Xc3,
        kind: GameKind::Xc3,
        repo: XB3_REPO,
        game_version: xb3::TARGET_GAME_VERSION,
        build_id: xb3::TARGET_BUILD_ID_40,
        installed_version: "v0.5.0",
        latest_tag: "V0.6.0",
        latest_asset: "Xenoblade-3-Unburger-SW2-0-6.0.zip",
        previous_asset: "Xenoblade-3-Unburger-Switch2-0.5.0.zip",
    },
    TitleCase {
        label: "XB1",
        title: UpdateTitle::Xc1,
        kind: GameKind::Xc1,
        repo: XB1_REPO,
        game_version: xb1::TARGET_GAME_VERSION,
        build_id: xb1::TARGET_BUILD_ID_40,
        installed_version: "V0.2.0",
        latest_tag: "V0.3.0",
        latest_asset: "Xenoblade-1-DE-Unburger-SW2-0-3-0.zip",
        previous_asset: "Xenoblade-1-DE-Unburger-SW2-0-2.zip",
    },
    TitleCase {
        label: "XBX",
        title: UpdateTitle::Xcx,
        kind: GameKind::Xcx,
        repo: XCX_REPO,
        game_version: xcx::TARGET_GAME_VERSION,
        build_id: xcx::TARGET_BUILD_ID_40,
        installed_version: "V0.5.0",
        latest_tag: "V0.6.0",
        latest_asset: "Xenoblade-X-DE-Unburger-SW2-0-6.0.zip",
        previous_asset: "Xenoblade-X-DE-Unburger-SW2-0-5-0.zip",
    },
];

fn temp(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "ub-parity-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn catalogs() -> BTreeMap<String, Vec<GithubRelease>> {
    let text = include_str!("data/current-releases.json");
    serde_json::from_str(text).expect("the current-release fixture must parse")
}

fn catalog_for(case: &TitleCase) -> Vec<GithubRelease> {
    let key = match case.kind {
        GameKind::Xc2 => "xc2",
        GameKind::Xc3 => "xc3",
        GameKind::Xc1 => "xc1",
        GameKind::Xcx => "xcx",
    };
    catalogs()
        .get(key)
        .cloned()
        .unwrap_or_else(|| panic!("missing catalog for {}", case.label))
}

fn stems_for(kind: GameKind) -> RepositoryAssetStems {
    match kind {
        GameKind::Xc2 => launcher_unburger::profile::ASSET_STEMS,
        GameKind::Xc3 => xb3::ASSET_STEMS,
        GameKind::Xc1 => xb1::ASSET_STEMS,
        GameKind::Xcx => xcx::ASSET_STEMS,
    }
}

fn classify_for(kind: GameKind, name: &str) -> AssetKind {
    let classifier = match kind {
        GameKind::Xc2 => launcher_unburger::profile::classify_asset,
        GameKind::Xc3 => xb3::classify_asset,
        GameKind::Xc1 => xb1::classify_asset,
        GameKind::Xcx => xcx::classify_asset,
    };
    let classified = classifier(name);
    assert_eq!(classified, classify_repository_asset(name, stems_for(kind)));
    classified
}

fn asset(name: &str) -> GithubAsset {
    GithubAsset {
        name: name.to_string(),
        size: 1,
        browser_download_url: format!("https://example.invalid/{name}"),
        digest: None,
        content_type: Some("application/zip".to_string()),
    }
}

fn release(tag: &str, date: &str, names: &[String]) -> GithubRelease {
    GithubRelease {
        tag_name: tag.to_string(),
        name: Some(tag.to_string()),
        published_at: Some(date.to_string()),
        body: None,
        draft: false,
        prerelease: false,
        assets: names.iter().map(|name| asset(name)).collect(),
    }
}

fn facts(case: &TitleCase, version: &str, enabled: bool) -> InstalledUpdateFacts {
    InstalledUpdateFacts {
        title: case.title,
        version: version.to_string(),
        release_tag: version.to_string(),
        enabled,
        source: "github-release".to_string(),
    }
}

struct RecordingProbe {
    compatible: BTreeSet<String>,
    incompatible: BTreeSet<String>,
    seen: Vec<String>,
}

impl RecordingProbe {
    fn new(compatible: &[&str], incompatible: &[&str]) -> Self {
        Self {
            compatible: compatible.iter().map(|name| (*name).to_string()).collect(),
            incompatible: incompatible
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
            seen: Vec::new(),
        }
    }

    fn probe(&mut self, asset: &GithubAsset) -> Result<ProbeResult, String> {
        self.seen.push(asset.name.clone());
        if self.compatible.contains(&asset.name) {
            Ok(ProbeResult {
                archive_sha256: "a".repeat(64),
                structure_switch2: true,
                ips_build_ids: vec!["0123456789abcdef".into()],
                build_id_compatible: true,
                patched_exefs_sha256: Some("b".repeat(64)),
                reason: None,
            })
        } else if self.incompatible.contains(&asset.name) {
            Ok(ProbeResult {
                archive_sha256: "c".repeat(64),
                structure_switch2: true,
                ips_build_ids: vec!["DEADBEEF".into()],
                build_id_compatible: false,
                patched_exefs_sha256: None,
                reason: Some("IPS Build ID does not match this dump".into()),
            })
        } else {
            Err("asset was not downloaded".into())
        }
    }
}

struct ProbeXc2<'a>(&'a mut RecordingProbe);
impl CandidateProbe for ProbeXc2<'_> {
    fn probe(
        &mut self,
        _release: &GithubRelease,
        asset: &GithubAsset,
    ) -> Result<ProbeResult, String> {
        self.0.probe(asset)
    }
}

struct ProbeXb1<'a>(&'a mut RecordingProbe);
impl Xb1CandidateProbe for ProbeXb1<'_> {
    fn probe(
        &mut self,
        _release: &GithubRelease,
        asset: &GithubAsset,
    ) -> Result<ProbeResult, String> {
        self.0.probe(asset)
    }
}

struct ProbeXb3<'a>(&'a mut RecordingProbe);
impl Xb3CandidateProbe for ProbeXb3<'_> {
    fn probe(
        &mut self,
        _release: &GithubRelease,
        asset: &GithubAsset,
    ) -> Result<ProbeResult, String> {
        self.0.probe(asset)
    }
}

struct ProbeXcx<'a>(&'a mut RecordingProbe);
impl XcxCandidateProbe for ProbeXcx<'_> {
    fn probe(
        &mut self,
        _release: &GithubRelease,
        asset: &GithubAsset,
    ) -> Result<ProbeResult, String> {
        self.0.probe(asset)
    }
}

#[derive(Debug)]
struct SelectedAsset {
    tag: String,
    asset: String,
    skipped_newer: bool,
}

fn select_for(
    case: &TitleCase,
    releases: &[GithubRelease],
    probe: &mut RecordingProbe,
) -> Result<SelectedAsset, String> {
    match case.kind {
        GameKind::Xc2 => {
            let selected = launcher_unburger::profile::select_compatible_release(
                releases,
                &mut ProbeXc2(probe),
            )
            .map_err(|error| error.to_string())?;
            Ok(SelectedAsset {
                tag: selected.release.tag_name,
                asset: selected.asset.name,
                skipped_newer: selected.skipped_newer,
            })
        }
        GameKind::Xc3 => {
            let selected = xb3::select_compatible_release(releases, &mut ProbeXb3(probe))
                .map_err(|error| error.to_string())?;
            Ok(SelectedAsset {
                tag: selected.release.tag_name,
                asset: selected.asset.name,
                skipped_newer: selected.skipped_newer,
            })
        }
        GameKind::Xc1 => {
            let selected = xb1::select_compatible_release(releases, &mut ProbeXb1(probe))
                .map_err(|error| error.to_string())?;
            Ok(SelectedAsset {
                tag: selected.release.tag_name,
                asset: selected.asset.name,
                skipped_newer: selected.skipped_newer,
            })
        }
        GameKind::Xcx => {
            let selected = xcx::select_compatible_release(releases, &mut ProbeXcx(probe))
                .map_err(|error| error.to_string())?;
            Ok(SelectedAsset {
                tag: selected.release.tag_name,
                asset: selected.asset.name,
                skipped_newer: selected.skipped_newer,
            })
        }
    }
}

fn is_selection_error(error: &str) -> bool {
    !error.is_empty()
}

// ---------------------------------------------------------------------------------------------
// Classification and declared metadata
// ---------------------------------------------------------------------------------------------

#[test]
fn every_title_accepts_short_long_mixed_case_and_separator_variants() {
    for case in &TITLES {
        let stems = stems_for(case.kind);
        let stem = stems.translation;
        for marker in ["SW2", "sw2", "sW2", "Switch2", "switch2", "SWITCH2"] {
            for separator in ['-', '_'] {
                for tail in ["1-0.zip", "1-0-extra.zip", "1_0.zip"] {
                    let name = format!("{stem}{separator}{marker}{separator}{tail}");
                    assert!(
                        matches!(
                            classify_for(case.kind, &name),
                            AssetKind::Translation(Edition::Switch2)
                        ),
                        "{} rejected {name}",
                        case.label
                    );
                }
            }
        }
        for marker in ["SW1", "sw1", "sW1", "Switch1", "switch1", "SWITCH1"] {
            for separator in ['-', '_'] {
                let name = format!("{stem}{separator}{marker}{separator}1-0.ZIP");
                assert!(
                    matches!(
                        classify_for(case.kind, &name),
                        AssetKind::Translation(Edition::Switch1)
                    ),
                    "{} misclassified {name}",
                    case.label
                );
                assert!(!classify_for(case.kind, &name).is_switch2_translation());
            }
        }
        // A separator is required after both the stem and the edition marker.
        for name in [
            format!("{stem}SW2-1-0.zip"),
            format!("{stem}-SW2.zip"),
            format!("{stem}-S1-1-0.zip"),
            format!("{stem}-0-6-0.zip"),
            format!("{stem}-SW2-1-0.tar"),
        ] {
            assert_eq!(
                classify_for(case.kind, &name),
                AssetKind::Other,
                "{} accepted {name}",
                case.label
            );
        }
        // Another title's asset stem is never claimed by this title.
        let other_stem = TITLES
            .iter()
            .find(|other| other.kind != case.kind)
            .map(|other| stems_for(other.kind).translation)
            .unwrap();
        assert_eq!(
            classify_for(case.kind, &format!("{other_stem}-SW2-1-0.zip")),
            AssetKind::Other
        );
    }

    // The Xenoblade 2 voice subtitle asset is a voice asset, never a translation asset.
    for marker in ["SW2", "Switch2", "sw2", "sW2"] {
        for separator in ['-', '_'] {
            let name = format!(
                "xenoblade-2-voice-subtitles-unburger{separator}{marker}{separator}0-9-5-.ZIP"
            );
            assert!(
                classify_for(GameKind::Xc2, &name).is_switch2_voice(),
                "rejected voice asset {name}"
            );
            assert!(!classify_for(GameKind::Xc2, &name).is_switch2_translation());
        }
    }
    assert!(!classify_for(
        GameKind::Xc2,
        "xenoblade-2-voice-subtitles-unburger-sw1-0-9-5-.zip"
    )
    .is_switch2_voice());
}

#[test]
fn title_dispatch_accepts_the_real_asset_names_and_rejects_switch1() {
    for case in &TITLES {
        let releases = catalog_for(case);
        let installed = facts(case, case.installed_version, true);
        let check = evaluate_update(
            case.repo,
            Some(&installed),
            &UpdatePolicy::LatestCompatible,
            &releases,
            100,
            false,
            None,
        );
        assert_eq!(check.update_tag(), Some(case.latest_tag), "{}", case.label);
        assert!(check.update_available());
        assert!(check.error.is_none());
    }
}

#[test]
fn declared_profile_and_runtime_target_metadata_agree_with_the_shared_classifier() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
    for case in &TITLES {
        let profile = case.kind.profile();
        assert_eq!(profile.unburger.repo, case.repo, "{}", case.label);
        assert_eq!(
            profile.unburger.required_game_version, case.game_version,
            "{}",
            case.label
        );
        assert!(
            profile
                .unburger
                .main_build_id_40
                .eq_ignore_ascii_case(case.build_id),
            "{}",
            case.label
        );
        assert_eq!(profile.unburger.required_language, "Japanese");

        let target_dir = match case.kind {
            GameKind::Xc2 => "xc2ns2",
            GameKind::Xc3 => "xc3ns2",
            GameKind::Xc1 => "xc1de",
            GameKind::Xcx => "xcxns2",
        };
        let text = fs::read_to_string(
            root.join("runtime-native")
                .join("targets")
                .join(target_dir)
                .join("target.json"),
        )
        .unwrap_or_else(|error| panic!("{} target.json: {error}", case.label));
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        let Some(unburger) = value.get("unburger") else {
            // Xenoblade 2 has no runtime target metadata block; its profile and provider stay
            // authoritative.
            continue;
        };
        let recorded_repo = unburger
            .get("repo")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                unburger
                    .get("compatibility_fixture")
                    .and_then(|fixture| fixture.get("repo"))
                    .and_then(serde_json::Value::as_str)
            });
        if let Some(repo) = recorded_repo {
            assert_eq!(repo, case.repo, "{} target.json repo", case.label);
        }
        if let Some(language) = unburger.get("required_language").and_then(|v| v.as_str()) {
            assert_eq!(language, profile.unburger.required_language);
        }
        if let Some(asset) = unburger.get("asset").and_then(|v| v.as_str()) {
            assert!(
                classify_for(case.kind, asset).is_switch2_translation(),
                "{} target.json asset {asset} is not a Switch 2 translation",
                case.label
            );
        }
        if let Some(build_id) = unburger.get("main_build_id").and_then(|v| v.as_str()) {
            assert!(build_id.eq_ignore_ascii_case(case.build_id));
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Normal update discovery through the shared checker
// ---------------------------------------------------------------------------------------------

#[test]
fn normal_update_check_discovers_the_real_latest_release_for_all_titles() {
    for case in &TITLES {
        let root = temp(&format!("discover-{}", case.label));
        let cache = root.join("update-check.json");
        let releases = catalog_for(case);
        let installed = facts(case, case.installed_version, true);
        let check = check_from_fetch(
            &cache,
            case.repo,
            Some(&installed),
            &UpdatePolicy::LatestCompatible,
            true,
            1_000,
            || Ok(releases.clone()),
        );
        assert_eq!(check.update_tag(), Some(case.latest_tag), "{}", case.label);
        assert_eq!(check.latest.as_deref(), Some(case.latest_tag));
        assert!(check.update_available());
        assert!(!check.from_cache);
        assert!(check.error.is_none(), "{}: {:?}", case.label, check.error);
        let status = check.status_line();
        assert!(status.contains(case.latest_tag), "{}: {status}", case.label);
        assert!(status.contains("available"), "{}: {status}", case.label);
        let cached = launcher_unburger::update::read_cache(&cache, case.repo)
            .unwrap_or_else(|| panic!("{} cache was not written", case.label));
        assert_eq!(cached.0, 1_000);
        assert!(!cached.1.is_empty());
        let _ = fs::remove_dir_all(&root);
    }
}

#[test]
fn cache_ttl_manual_bypass_and_corrupt_or_future_caches_never_pin_an_older_catalog() {
    let case = &TITLES[1];
    let root = temp("cache");
    let cache = root.join("update-check.json");
    let full = catalog_for(case);
    let old: Vec<GithubRelease> = full
        .iter()
        .filter(|release| release.tag_name != case.latest_tag)
        .cloned()
        .collect();
    let installed = facts(case, case.installed_version, true);
    assert_eq!(
        compare_versions(case.latest_tag, case.installed_version),
        Some(std::cmp::Ordering::Greater)
    );

    // A fresh cache answers without fetching, including a manual bypass check that fetches anew.
    write_cache(&cache, case.repo, &old, 100).unwrap();
    let mut fetched = 0usize;
    let automatic = check_from_fetch(
        &cache,
        case.repo,
        Some(&installed),
        &UpdatePolicy::LatestCompatible,
        false,
        150,
        || {
            fetched += 1;
            Ok(full.clone())
        },
    );
    assert!(automatic.from_cache);
    assert!(!automatic.update_available());
    assert_eq!(fetched, 0);
    let manual = check_from_fetch(
        &cache,
        case.repo,
        Some(&installed),
        &UpdatePolicy::LatestCompatible,
        true,
        150,
        || {
            fetched += 1;
            Ok(full.clone())
        },
    );
    assert!(!manual.from_cache);
    assert_eq!(manual.update_tag(), Some(case.latest_tag));
    assert_eq!(fetched, 1);

    // An expired cache fetches again.
    let mut fetched = 0usize;
    let expired = check_from_fetch(
        &cache,
        case.repo,
        Some(&installed),
        &UpdatePolicy::LatestCompatible,
        false,
        150 + CACHE_TTL_SECS + 1,
        || {
            fetched += 1;
            Ok(full.clone())
        },
    );
    assert!(!expired.from_cache);
    assert_eq!(expired.update_tag(), Some(case.latest_tag));
    assert_eq!(fetched, 1);

    // A corrupt cache is ignored and replaced by a fetch.
    fs::write(&cache, b"{not valid json").unwrap();
    let mut fetched = 0usize;
    let recovered = check_from_fetch(
        &cache,
        case.repo,
        Some(&installed),
        &UpdatePolicy::LatestCompatible,
        false,
        200,
        || {
            fetched += 1;
            Ok(full.clone())
        },
    );
    assert_eq!(fetched, 1);
    assert_eq!(recovered.update_tag(), Some(case.latest_tag));
    assert!(recovered.error.is_none());

    // An old schema document is ignored.
    let old_schema = serde_json::json!({
        "schema": 1,
        "repo": case.repo,
        "fetched_at": 200,
        "releases": old,
    });
    fs::write(&cache, serde_json::to_vec(&old_schema).unwrap()).unwrap();
    let mut fetched = 0usize;
    let migrated = check_from_fetch(
        &cache,
        case.repo,
        Some(&installed),
        &UpdatePolicy::LatestCompatible,
        false,
        250,
        || {
            fetched += 1;
            Ok(full.clone())
        },
    );
    assert_eq!(fetched, 1);
    assert_eq!(migrated.update_tag(), Some(case.latest_tag));

    // A future-dated cache is ignored rather than treated as fresh. This is the clock-skew and
    // copied-cache case that would otherwise pin an older release catalog.
    write_cache(&cache, case.repo, &old, 10_000).unwrap();
    let mut fetched = 0usize;
    let future = check_from_fetch(
        &cache,
        case.repo,
        Some(&installed),
        &UpdatePolicy::LatestCompatible,
        false,
        300,
        || {
            fetched += 1;
            Ok(full.clone())
        },
    );
    assert_eq!(fetched, 1);
    assert!(!future.from_cache);
    assert_eq!(future.update_tag(), Some(case.latest_tag));
    assert_eq!(
        launcher_unburger::update::read_cache(&cache, case.repo)
            .unwrap()
            .0,
        300
    );

    // A future-dated cache is also not trusted as a fallback when the refresh fails.
    write_cache(&cache, case.repo, &old, 10_000).unwrap();
    let failed = check_from_fetch(
        &cache,
        case.repo,
        Some(&installed),
        &UpdatePolicy::LatestCompatible,
        true,
        300,
        || Err("offline".into()),
    );
    assert!(matches!(
        failed.availability,
        UpdateAvailability::CheckFailed { .. }
    ));
    assert!(!failed.update_available());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_failed_fetch_is_never_reported_as_up_to_date_and_a_cache_write_error_does_not_hide_a_update() {
    for case in &TITLES {
        let root = temp(&format!("failure-{}", case.label));
        let cache = root.join("update-check.json");
        let installed = facts(case, case.installed_version, true);
        let failed = check_from_fetch(
            &cache,
            case.repo,
            Some(&installed),
            &UpdatePolicy::LatestCompatible,
            true,
            100,
            || Err("the release index is unreachable".into()),
        );
        assert!(matches!(
            failed.availability,
            UpdateAvailability::CheckFailed { .. }
        ));
        assert!(failed.error.is_some());
        assert!(!failed.update_available());
        let status = failed.status_line();
        assert!(status.contains("update check failed"), "{status}");
        assert!(!status.contains("up to date"), "{status}");

        // A cache write failure leaves the fetched answer available and records the write error.
        let blocker = root.join("blocked");
        fs::write(&blocker, b"file").unwrap();
        let unwritable = blocker.join("update-check.json");
        let releases = catalog_for(case);
        let check = check_from_fetch(
            &unwritable,
            case.repo,
            Some(&installed),
            &UpdatePolicy::LatestCompatible,
            true,
            100,
            || Ok(releases),
        );
        assert_eq!(check.update_tag(), Some(case.latest_tag), "{}", case.label);
        assert!(check.update_available());
        assert!(check.error.is_some());
        assert!(check.status_line().contains("available"));
        let _ = fs::remove_dir_all(&root);
    }
}

#[test]
fn pinned_local_and_disabled_policies_keep_discovery_and_offer_semantics() {
    for case in &TITLES {
        let releases = catalog_for(case);
        let enabled = facts(case, case.installed_version, true);
        let pinned = evaluate_update(
            case.repo,
            Some(&enabled),
            &UpdatePolicy::Pinned(case.installed_version.to_string()),
            &releases,
            100,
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
        assert_eq!(pinned.latest.as_deref(), Some(case.latest_tag));
        assert!(!pinned.update_available());
        assert!(pinned.status_line().contains(case.latest_tag));

        let local = evaluate_update(
            case.repo,
            Some(&enabled),
            &UpdatePolicy::LocalArchive,
            &releases,
            100,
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
        assert_eq!(local.latest.as_deref(), Some(case.latest_tag));
        assert!(!local.update_available());
        assert!(local.status_line().contains(case.latest_tag));

        let disabled = evaluate_update(
            case.repo,
            Some(&facts(case, case.installed_version, false)),
            &UpdatePolicy::LatestCompatible,
            &releases,
            100,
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
        assert_eq!(disabled.update_tag(), Some(case.latest_tag));
        assert!(disabled.update_available());
        assert!(disabled.status_line().contains("disabled"));

        // A pinned or local record keeps its policy when a refresh fails and is never reported as
        // an unknown installation.
        let cache = temp(&format!("policy-failure-{}", case.label)).join("cache.json");
        let failed = check_from_fetch(
            &cache,
            case.repo,
            Some(&enabled),
            &UpdatePolicy::LocalArchive,
            true,
            100,
            || Err("offline".into()),
        );
        assert!(matches!(
            failed.availability,
            UpdateAvailability::LocalArchive { .. }
        ));
        assert!(failed.error.is_some());
        assert!(!failed.update_available());
    }
}

#[test]
fn a_switch1_only_newer_release_is_not_offered_for_any_title() {
    for case in &TITLES {
        let stem = stems_for(case.kind).translation;
        let releases = vec![release(
            "V9.9.9",
            "2027-01-01T00:00:00Z",
            &[format!("{stem}-SW1-9-9-9.zip")],
        )];
        let installed = facts(case, case.installed_version, true);
        let check = evaluate_update(
            case.repo,
            Some(&installed),
            &UpdatePolicy::LatestCompatible,
            &releases,
            100,
            false,
            None,
        );
        assert!(matches!(
            check.availability,
            UpdateAvailability::UpToDate { .. }
        ));
        assert!(!check.update_available());
        assert_eq!(check.update_tag(), None);
    }
}

// ---------------------------------------------------------------------------------------------
// Archive selection
// ---------------------------------------------------------------------------------------------

#[test]
fn release_selection_uses_the_real_metadata_and_never_probes_switch1_or_voice_assets() {
    for case in &TITLES {
        let releases = catalog_for(case);
        let mut probe = RecordingProbe::new(&[case.latest_asset], &[]);
        let selected = select_for(case, &releases, &mut probe).unwrap();
        assert_eq!(selected.tag, case.latest_tag, "{}", case.label);
        assert_eq!(selected.asset, case.latest_asset, "{}", case.label);
        assert!(!selected.skipped_newer);
        assert_eq!(probe.seen, vec![case.latest_asset.to_string()]);
    }
}

#[test]
fn a_newer_incompatible_switch2_is_skipped_for_an_older_compatible_one() {
    for case in &TITLES {
        let releases = catalog_for(case);
        let mut probe = RecordingProbe::new(&[case.previous_asset], &[case.latest_asset]);
        let selected = select_for(case, &releases, &mut probe).unwrap();
        assert_eq!(selected.asset, case.previous_asset, "{}", case.label);
        assert!(selected.skipped_newer, "{}", case.label);
        assert_eq!(
            probe.seen,
            vec![
                case.latest_asset.to_string(),
                case.previous_asset.to_string()
            ],
            "{}",
            case.label
        );
    }
}

#[test]
fn a_newer_switch1_only_release_is_skipped_and_never_probed() {
    for case in &TITLES {
        let stem = stems_for(case.kind).translation;
        let mut releases = catalog_for(case);
        releases.insert(
            0,
            release(
                "V9.9.9",
                "2027-01-01T00:00:00Z",
                &[format!("{stem}-SW1-9-9-9.zip")],
            ),
        );
        let mut probe = RecordingProbe::new(&[case.latest_asset], &[]);
        let selected = select_for(case, &releases, &mut probe).unwrap();
        assert_eq!(selected.asset, case.latest_asset, "{}", case.label);
        assert!(!selected.skipped_newer);
        assert_eq!(probe.seen, vec![case.latest_asset.to_string()]);
    }
}

#[test]
fn switch1_only_voice_only_and_incompatible_catalogs_abort_without_fallback() {
    for case in &TITLES {
        let stem = stems_for(case.kind).translation;
        let only_switch1 = vec![release(
            "V9.9.9",
            "2027-01-01T00:00:00Z",
            &[format!("{stem}-SW1-9-9-9.zip")],
        )];
        let mut probe = RecordingProbe::new(&[], &[]);
        let error = select_for(case, &only_switch1, &mut probe).unwrap_err();
        assert!(is_selection_error(&error), "{}: {error}", case.label);
        assert!(
            probe.seen.is_empty(),
            "{} probed a Switch 1 asset",
            case.label
        );

        // A newer incompatible SW2 followed by an older SW1-only release fails; it never falls
        // back to the older Switch 1 archive.
        let mixed = vec![
            release(
                "V9.9.9",
                "2027-01-01T00:00:00Z",
                &[format!("{stem}-SW2-9-9-9.zip")],
            ),
            release(
                "V9.9.8",
                "2026-12-01T00:00:00Z",
                &[format!("{stem}-Switch1-9-9-8.zip")],
            ),
        ];
        let newer_sw2 = format!("{stem}-SW2-9-9-9.zip");
        let mut probe = RecordingProbe::new(&[], &[newer_sw2.as_str()]);
        let error = select_for(case, &mixed, &mut probe).unwrap_err();
        assert!(is_selection_error(&error), "{}: {error}", case.label);
        assert_eq!(probe.seen, vec![newer_sw2]);
    }

    // A voice-only release is never a translation candidate.
    let voice_only = vec![release(
        "V9.9.9",
        "2027-01-01T00:00:00Z",
        &["Xenoblade-2-Voice-Subtitles-Unburger-SW2-9-9-9-.zip".to_string()],
    )];
    let mut probe = RecordingProbe::new(&[], &[]);
    let error = select_for(&TITLES[0], &voice_only, &mut probe).unwrap_err();
    assert!(!error.is_empty());
    assert!(probe.seen.is_empty());
}

#[test]
fn force_selection_is_version_agnostic_and_never_picks_switch1() {
    // Force Update uses the same strict selection with fresh metadata, so the installed version
    // plays no part and a same-version release is eligible. A Switch 1-only newer release is still
    // skipped because the edition classifier rejects it.
    for case in &TITLES {
        let releases = catalog_for(case);
        let installed = facts(case, case.latest_tag, true);
        assert_eq!(installed.version, case.latest_tag);
        let mut probe = RecordingProbe::new(&[case.latest_asset], &[]);
        let selected = select_for(case, &releases, &mut probe).unwrap();
        assert_eq!(selected.tag, case.latest_tag);
        assert_eq!(selected.asset, case.latest_asset);

        let stem = stems_for(case.kind).translation;
        let with_newer_switch1 = vec![
            release(
                "V9.9.9",
                "2027-01-01T00:00:00Z",
                &[format!("{stem}-SW1-9-9-9.zip")],
            ),
            releases[0].clone(),
        ];
        let mut probe = RecordingProbe::new(&[case.latest_asset], &[]);
        let selected = select_for(case, &with_newer_switch1, &mut probe).unwrap();
        assert_eq!(selected.asset, case.latest_asset);
    }
}

// ---------------------------------------------------------------------------------------------
// Cross-platform layout and backend parity
// ---------------------------------------------------------------------------------------------

#[test]
fn linux_and_windows_layouts_share_provider_paths_and_keep_target_artifacts_isolated() {
    let root = temp("layouts");
    for case in &TITLES {
        let install = root.join(case.label);
        let linux = StorageLayout::native_package_for(case.kind, &install);
        let windows = StorageLayout::native_windows_package_for(case.kind, &install);
        let native_windows = NativeWindowsLayout::for_game(case.kind, &install);

        assert_eq!(linux.shared, windows.shared, "{} shared layout", case.label);
        assert_eq!(linux.platform.target, BuildTarget::LinuxGnu);
        assert_eq!(windows.platform.target, BuildTarget::WindowsNative);
        assert_eq!(windows.platform.backend, BackendId::NativeWindows);
        assert_eq!(
            target_manifest_path(&install, case.kind, BuildTarget::LinuxGnu),
            linux.platform.manifest
        );
        assert_eq!(
            target_manifest_path(&install, case.kind, BuildTarget::WindowsNative),
            windows.platform.manifest
        );
        assert_eq!(
            target_executable_path(&install, case.kind, BuildTarget::LinuxGnu),
            linux.platform.executable
        );
        assert_eq!(
            target_executable_path(&install, case.kind, BuildTarget::WindowsNative),
            windows.platform.executable
        );
        assert_eq!(windows.platform.manifest, native_windows.manifest);
        assert_eq!(windows.platform.executable, native_windows.executable);
        assert_eq!(windows.platform.build_dir, native_windows.build_dir);
        assert!(windows
            .platform
            .executable
            .to_string_lossy()
            .ends_with(&format!("{}.exe", case.kind.profile().executable)));
        assert!(!linux.platform.executable.to_string_lossy().contains(".exe"));

        // The providers key their state from the shared install root, so the target selection
        // cannot change the manifest or update-cache path they read.
        let cache_xc3_linux = xb3::Xb3Paths::new(&linux.shared.root)
            .work
            .join("update-check-xc3.json");
        let cache_xc3_windows = xb3::Xb3Paths::new(&windows.shared.root)
            .work
            .join("update-check-xc3.json");
        assert_eq!(cache_xc3_linux, cache_xc3_windows);
        assert_eq!(
            xb3::Xb3Paths::new(&linux.shared.root).manifest,
            xb3::Xb3Paths::new(&windows.shared.root).manifest
        );
        let xc2_linux =
            launcher_unburger::UnburgerPaths::new(&linux.shared.root, &linux.shared.root);
        let xc2_windows =
            launcher_unburger::UnburgerPaths::new(&windows.shared.root, &windows.shared.root);
        assert_eq!(xc2_linux.manifest, xc2_windows.manifest);
        assert_eq!(xc2_linux.work, xc2_windows.work);

        // An empty root is not a completed link or lift for either target. A decoy artifact from
        // the other target never satisfies the wrong target's predicate.
        assert!(!target_link_ready(
            &install,
            case.kind,
            BuildTarget::LinuxGnu
        ));
        assert!(!target_link_ready(
            &install,
            case.kind,
            BuildTarget::WindowsNative
        ));
        assert!(!target_lift_ready(
            &install,
            case.kind,
            BuildTarget::LinuxGnu
        ));
        assert!(!target_lift_ready(
            &install,
            case.kind,
            BuildTarget::WindowsNative
        ));
        fs::create_dir_all(linux.platform.manifest.parent().unwrap()).unwrap();
        fs::write(
            &linux.platform.manifest,
            br#"{"version":1,"lift":{"main":"x"},"link":"abc"}"#,
        )
        .unwrap();
        fs::write(&linux.platform.executable, b"\x7fELF").unwrap();
        assert!(!target_link_ready(
            &install,
            case.kind,
            BuildTarget::WindowsNative
        ));
        fs::create_dir_all(windows.platform.manifest.parent().unwrap()).unwrap();
        fs::write(&windows.platform.manifest, br#"{"version":1}"#).unwrap();
        fs::write(&windows.platform.executable, b"MZ").unwrap();
        assert!(!target_link_ready(
            &install,
            case.kind,
            BuildTarget::LinuxGnu
        ));
        let _ = fs::remove_dir_all(&install);
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn linux_and_windows_backends_report_distinct_targets_for_the_same_capability_shape() {
    let root = temp("backends");
    let linux_backend = NativeLinuxBackend::new();
    let windows_backend = NativeWindowsBackend::new();
    assert_eq!(linux_backend.id(), BackendId::NativeLinux);
    assert_eq!(windows_backend.id(), BackendId::NativeWindows);
    assert_eq!(linux_backend.id().build_target(), BuildTarget::LinuxGnu);
    assert_eq!(
        windows_backend.id().build_target(),
        BuildTarget::WindowsNative
    );
    for case in &TITLES {
        let install = root.join(case.label);
        let linux_target = StorageLayout::native_package_for(case.kind, &install)
            .launch_target(InstallKind::Package);
        let windows_target = StorageLayout::native_windows_package_for(case.kind, &install)
            .launch_target(InstallKind::Package);
        let linux_capability = linux_backend.capability(&linux_target);
        let windows_capability = windows_backend.capability(&windows_target);
        assert!(!linux_capability.available, "{}", case.label);
        assert!(!windows_capability.available, "{}", case.label);
        assert_eq!(linux_target.run_dir, windows_target.run_dir);
        assert_ne!(linux_target.executable, windows_target.executable);
    }
    let _ = fs::remove_dir_all(&root);
}
