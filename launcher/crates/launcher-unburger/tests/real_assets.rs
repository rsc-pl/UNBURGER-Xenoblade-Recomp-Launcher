// SPDX-License-Identifier: GPL-3.0-or-later
//! UNBURGER release selection and archive verification.
//!
//! The selection/model tests are hermetic: they read the maintained
//! `tests/data/unburger-releases.json` fixture and a synthetic candidate probe, so no network or
//! real archive is required. The real-archive structure tests need the official release ZIPs and
//! are compiled only with the `external-archive` feature; `scripts/run-acceptance.sh` supplies
//! `XC2_UNBURGER_ASSETS` and fails when the archives are absent. They never touch the network and
//! never write outside a temporary extraction directory.

use std::path::PathBuf;

use launcher_unburger::ips::build_id_matches;
use launcher_unburger::manager::{UnburgerPaths, UnburgerProvider};
use launcher_unburger::profile::{
    select_compatible_release, CandidateProbe, CompatibilityContext, GithubAsset, GithubRelease,
    ProbeResult, SelectionError, TARGET_BUILD_ID_40,
};

fn releases_fixture() -> Vec<GithubRelease> {
    serde_json::from_str(include_str!("data/unburger-releases.json"))
        .expect("the maintained release fixture must parse")
}

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "ub-real-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// A synthetic probe: a Switch 2 translation asset is treated as compatible without downloading
/// it. This exercises release ordering and rejection without any real archive bytes.
struct SyntheticProbe;

impl CandidateProbe for SyntheticProbe {
    fn probe(
        &mut self,
        _release: &GithubRelease,
        asset: &GithubAsset,
    ) -> Result<ProbeResult, String> {
        let switch2 = asset
            .name
            .to_ascii_lowercase()
            .starts_with("xenoblade-2-unburger-switch2-");
        Ok(ProbeResult {
            archive_sha256: "0".repeat(64),
            structure_switch2: switch2,
            ips_build_ids: Vec::new(),
            build_id_compatible: switch2,
            patched_exefs_sha256: None,
            reason: (!switch2).then(|| "synthetic: not a Switch 2 asset".into()),
        })
    }
}

#[test]
fn release_metadata_selects_the_newest_compatible_switch2_archive() {
    let releases = releases_fixture();
    let module_bid = format!("{TARGET_BUILD_ID_40}aabbccddeeff001122334455");
    assert!(build_id_matches(TARGET_BUILD_ID_40, &module_bid));

    let selected = select_compatible_release(&releases, &mut SyntheticProbe).unwrap();
    assert_eq!(selected.release.tag_name, "V0.9.4");
    assert_eq!(
        selected.asset.name,
        "Xenoblade-2-Unburger-Switch2-0-9-4.zip"
    );
    assert!(!selected.skipped_newer);
}

#[test]
fn release_metadata_skips_a_newer_incompatible_switch2_archive() {
    let releases = releases_fixture();
    // A probe that rejects the newest release and accepts everything else proves the selector
    // records what it skipped instead of silently returning an older release.
    struct RejectNewest;
    impl CandidateProbe for RejectNewest {
        fn probe(
            &mut self,
            release: &GithubRelease,
            _asset: &GithubAsset,
        ) -> Result<ProbeResult, String> {
            let ok = release.tag_name != "V0.9.4";
            Ok(ProbeResult {
                archive_sha256: "1".repeat(64),
                structure_switch2: ok,
                ips_build_ids: Vec::new(),
                build_id_compatible: ok,
                patched_exefs_sha256: None,
                reason: (!ok).then(|| "synthetic: build id mismatch".into()),
            })
        }
    }
    let selected =
        select_compatible_release(&releases, &mut RejectNewest).expect("an older release matches");
    assert_eq!(selected.release.tag_name, "v0.9.3");
    assert!(
        selected.skipped_newer,
        "the newer incompatible release must be reported"
    );
}

#[test]
fn release_metadata_never_falls_back_to_a_switch1_only_release() {
    // Keep only the 0.9.1 release, which has a single non-Switch-2 asset name.
    let only_old: Vec<GithubRelease> = releases_fixture()
        .into_iter()
        .filter(|r| r.tag_name == "0.9.1")
        .collect();
    struct NeverProbe;
    impl CandidateProbe for NeverProbe {
        fn probe(&mut self, _: &GithubRelease, _: &GithubAsset) -> Result<ProbeResult, String> {
            panic!("a non-Switch2 asset must never be probed as a candidate");
        }
    }
    let err = select_compatible_release(&only_old, &mut NeverProbe).unwrap_err();
    assert!(matches!(err, SelectionError::NoSwitch2Candidates { .. }));
    assert!(err.to_string().contains("Switch 1 archive is never used"));
}

#[test]
fn ui_model_exposes_original_and_unburger_with_all_selection_modes() {
    let releases = releases_fixture();
    let tmp = temp_dir("ui");
    let provider = UnburgerProvider::with_io(
        UnburgerPaths::new(tmp.join("game"), tmp.join("payload")),
        "python3",
        Box::new(launcher_unburger::http::UreqHttp),
        Box::new(NoRunner),
        true,
    );
    let bid = format!("{TARGET_BUILD_ID_40}aabbccddeeff001122334455");
    let model = provider.ui_model(&releases, &CompatibilityContext::xc2_301(&bid));
    assert_eq!(model.section_title, "Translation & Voice");
    assert_eq!(model.original_label, "Original game");
    assert_eq!(model.unburger_label, "UNBURGER Re-translation Mod");
    assert_eq!(model.author, "rsc-pl");
    assert!(model.repo_url.contains("Xenoblade-2-Unburger"));
    assert_eq!(model.required_language, "Japanese");
    assert_eq!(
        model.modes,
        vec!["latest-compatible", "specific-release", "local-archive"]
    );
    assert!(model
        .choices
        .iter()
        .any(|c| c.asset_name == "Xenoblade-2-Unburger-Switch2-0-9-4.zip"));
    let _ = std::fs::remove_dir_all(&tmp);
}

struct NoRunner;

impl launcher_unburger::patch::CommandRunner for NoRunner {
    fn run(&self, _command: &launcher_unburger::patch::PatchCommand) -> Result<String, String> {
        Err("not used".into())
    }
}

#[cfg(feature = "external-archive")]
mod real_archives {
    use super::*;
    use launcher_unburger::archive::{extract_archive, extract_voice_pack, inspect_archive};

    fn fixture(name: &str) -> PathBuf {
        let root = std::env::var_os("XC2_UNBURGER_ASSETS").expect(
            "XC2_UNBURGER_ASSETS must point at a directory containing the official UNBURGER ZIPs",
        );
        let p = PathBuf::from(root).join(name);
        assert!(
            p.is_file(),
            "required release archive is missing at {}",
            p.display()
        );
        p
    }

    #[test]
    fn real_switch2_archive_preserves_its_dedicated_ub_folder_and_ips() {
        let zip = fixture("Xenoblade-2-Unburger-Switch2-0-9-4.zip");
        let p = inspect_archive(&zip, None).unwrap();
        assert_eq!(p.structure.romfs_ub_files, 4565);
        assert_eq!(p.structure.romfs_bdat_jp_files, 0);
        assert_eq!(p.structure.ips.len(), 1);
        assert_eq!(
            p.structure.ips[0].file_name,
            "8BEF68ED1EEBC24BF7278040E63B83F6E417E2E2.ips"
        );
        assert_eq!(p.structure.ips[0].info.records, 64);
        assert_eq!(p.structure.ips[0].info.bytes, 785);
        assert!(p.structure.additional_files.is_empty());
        assert!(p.structure.executable_entries.is_empty());
        assert!(p.structure.is_switch2_layout());

        let out = temp_dir("extract");
        let structure = extract_archive(&zip, &out).unwrap();
        assert_eq!(structure.romfs_ub_files, 4565);
        assert!(out.join("romfs/ub").is_dir());
        assert!(out
            .join("exefs/8BEF68ED1EEBC24BF7278040E63B83F6E417E2E2.ips")
            .is_file());
        assert!(!out.join("Xenoblade 2 Unburger SW2").exists());
        // Spot-check a real BDAT path rather than only counting.
        assert!(out.join("romfs/ub/tlk7000004302_ms.bdat").is_file());
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn real_switch1_archive_is_never_accepted_as_switch2() {
        let zip = fixture("Xenoblade-2-Unburger-Switch1-0-9-4.zip");
        let p = inspect_archive(&zip, None).unwrap();
        assert!(!p.compatible());
        assert_eq!(p.structure.romfs_ub_files, 0);
        assert!(p.structure.romfs_bdat_jp_files > 0);
        assert!(p.structure.ips.is_empty());
        assert!(p.reason.unwrap().contains("Switch 1"));
    }

    #[test]
    fn real_voice_pack_yields_only_the_subtitle_json() {
        let zip = fixture("Xenoblade-2-Voice-Subtitles-Unburger-Switch2-0-9-4-.zip");
        let out = temp_dir("voice");
        let files = extract_voice_pack(&zip, &out).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "unburger_en.json");
        let text = std::fs::read_to_string(out.join("unburger_en.json")).unwrap();
        assert!(text.contains("\"cues\""));
        assert!(text.contains("\"speaker_id\""));
        let _ = std::fs::remove_dir_all(&out);
    }
}
