// SPDX-License-Identifier: GPL-3.0-or-later
//! XBX view-model boundaries: `.nup` identity, the native Setup dispatch and the UNBURGER facts.
//!
//! These are data-level tests. No display, process, worker or socket is started.

use std::path::PathBuf;

use launcher_core::backend::BackendId;
use launcher_core::game::{XBX, XC2};
use launcher_core::setup::{NupIdentity, NupTitle};
use launcher_core::storage::StorageLayout;
use launcher_gui::model::{
    nup_import_plan, unburger_game_view, GameKind, NupImportDecision, SetupDispatch,
    TranslationSelection, TranslationView, XcxInstalledView,
};

fn identity(candidates: Vec<&'static launcher_core::game::GameProfile>) -> NupIdentity {
    let detected = match candidates.as_slice() {
        [profile] => Some(profile.kind),
        _ => None,
    };
    NupIdentity {
        titles: vec![NupTitle {
            index: 0,
            title_id: 0x0100_4530_19AA_8000,
            version: 0,
            has_exefs: true,
            has_romfs: false,
            romfs_bytes: 0,
        }],
        base_index: Some(0),
        data_index: None,
        main_build_id: Some("cecd404955035a51747c746cfa652e10d3ebbbb2".into()),
        candidates,
        detected,
    }
}

#[test]
fn an_xcx_nup_extracts_through_the_switch2_program_layout() {
    let plan = nup_import_plan(GameKind::Xcx, &identity(vec![&XBX]));
    assert_eq!(plan.decision, NupImportDecision::Extract);
    assert_eq!(plan.target, Some(GameKind::Xcx));
    assert_eq!(
        plan.output_layout,
        Some(launcher_core::game::NupLayout::Switch2Program)
    );
    let message = plan.message;
    assert!(message.contains("XBX"), "{message}");
    assert!(message.contains("cecd4049"), "{message}");
}

#[test]
fn an_xcx_nup_selected_as_xc2_offers_a_profile_switch() {
    let plan = nup_import_plan(GameKind::Xc2, &identity(vec![&XBX]));
    assert_eq!(
        plan.decision,
        NupImportDecision::SwitchProfile {
            detected: GameKind::Xcx
        }
    );
    assert!(plan.target.is_none());
}

#[test]
fn an_ambiguous_nup_is_never_extracted() {
    let plan = nup_import_plan(GameKind::Xcx, &identity(vec![&XC2, &XBX]));
    assert_eq!(plan.decision, NupImportDecision::Ambiguous);
    assert!(plan.target.is_none());
}

#[test]
fn the_native_dispatch_names_the_xcx_executable() {
    let root = PathBuf::from("/tmp/xcx-dispatch");
    let layout = StorageLayout::native_package_for(GameKind::Xcx, &root);
    let dispatch = SetupDispatch::for_game(BackendId::NativeLinux, &layout, GameKind::Xcx);
    assert!(!dispatch.proton_section_visible);
    assert!(
        dispatch.build_target.contains("xcx_boot"),
        "{}",
        dispatch.build_target
    );
    assert_eq!(
        dispatch.program.file_name().and_then(|name| name.to_str()),
        Some("xcx_boot")
    );
}

#[test]
fn the_unburger_view_records_the_reference_switch2_release() {
    let facts = unburger_game_view(GameKind::Xcx);
    assert_eq!(
        facts.repo_url,
        "https://github.com/rsc-pl/Xenoblade-X-DE-Unburger"
    );
    assert_eq!(facts.release, "V0.5.0");
    assert_eq!(facts.asset, "Xenoblade-X-DE-Unburger-SW2-0-5-0.zip");
    assert_eq!(
        facts.sha256,
        Some("0f7cca0660d66f6f60f810af8163a7fa84ba49df1278fc99462ca842bf7ce739")
    );
    assert_eq!(
        facts.main_build_id,
        "cecd404955035a51747c746cfa652e10d3ebbbb2"
    );
    assert_eq!(facts.required_game_version, "2.0.0");
    assert_eq!(facts.required_language, "Japanese");
    assert_eq!(facts.bdat_files, Some(1802));
    assert!(facts.install_wired);
    assert_eq!(facts.recorded_release_tag(), Some("V0.5.0"));
}

#[test]
fn the_xcx_translation_view_keeps_its_own_installed_state() {
    let installed = XcxInstalledView {
        version: "0.5.0".into(),
        release_tag: "V0.5.0".into(),
        enabled: true,
        required_language: "Japanese".into(),
    };
    let view = TranslationView::for_xcx(Some(installed), true);
    assert_eq!(view.installed_version(), Some("0.5.0"));
    assert!(view.effective_translation_active());

    let disabled = TranslationView::for_xcx(
        Some(XcxInstalledView {
            enabled: false,
            ..XcxInstalledView {
                version: "0.5.0".into(),
                release_tag: "V0.5.0".into(),
                enabled: false,
                required_language: "Japanese".into(),
            }
        }),
        true,
    );
    assert!(!disabled.effective_translation_active());

    let local = TranslationSelection::LocalArchive(PathBuf::from("/tmp/xcx.zip"));
    match local.to_xcx_choice() {
        launcher_unburger::XcxTranslationChoice::LocalArchive(path) => {
            assert_eq!(path, PathBuf::from("/tmp/xcx.zip"));
        }
        other => panic!("wrong XBX choice: {other:?}"),
    }
}

/// The actual XBX provider hook stages the manifest, bdat override and IPS before lift. The patch
/// state appears only after the lift step runs the shared ExeFS patcher.
#[test]
fn the_xcx_provider_stages_its_manifest_and_ips_before_lift() {
    use std::fs;
    use std::io::Write;

    use launcher_core::game::XBX;
    use launcher_core::setup::{GameInput, SetupRequest, TranslationHook};
    use launcher_gui::services::UnburgerSetupHook;
    use launcher_unburger::XcxPaths;

    let root = std::env::temp_dir().join(format!(
        "xcx-provider-stage-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("exefs")).unwrap();
    fs::create_dir_all(root.join("romfs")).unwrap();
    let mut main = vec![0_u8; 0x60];
    main[..4].copy_from_slice(b"NSO0");
    main[0x40..0x54].copy_from_slice(&hex("cecd404955035a51747c746cfa652e10d3ebbbb2"));
    fs::write(root.join("exefs/main"), main).unwrap();
    fs::write(root.join("romfs/sts.ard"), b"archive").unwrap();

    let zip_path = root.join("unburger.zip");
    let file = fs::File::create(&zip_path).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    zip.start_file("Xenoblade X DE Unburger SW2/romfs/ub/a_ms.bdat", options)
        .unwrap();
    zip.write_all(b"BDAT").unwrap();
    let mut ips = b"PATCH".to_vec();
    ips.extend_from_slice(&[0x00, 0x00, 0x10, 0x00, 0x02, 0xAA, 0xBB]);
    ips.extend_from_slice(b"EOF");
    zip.start_file(
        "Xenoblade X DE Unburger SW2/exefs/CECD404955035A51747C746CFA652E10D3EBBBB2.ips",
        options,
    )
    .unwrap();
    zip.write_all(&ips).unwrap();
    zip.finish().unwrap();

    let hook = UnburgerSetupHook {
        selection: TranslationSelection::LocalArchive(zip_path),
        voice: false,
        game: GameKind::Xcx,
    };
    let request = SetupRequest {
        python: PathBuf::new(),
        payload_root: root.join("app"),
        install_root: root.clone(),
        input: GameInput::Dump(root.clone()),
        jobs: 0,
        dry_run: false,
        skip: Vec::new(),
        aoc_dir: None,
    };
    let mut log = Vec::new();
    hook.prepare_before_lift(&request, &mut log).expect("stage");
    assert!(!root.join("build/exefs-patched/m3_state.json").exists());
    assert!(hook.is_prepared(&request));
    let report = launcher_unburger::validate_xcx(&XcxPaths::new(root.clone()));
    assert!(report.installed_version.is_some());
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert!(report
        .ips_files
        .iter()
        .any(|name| name.to_ascii_lowercase().contains(XBX.main_build_id())));
    let manifest = launcher_unburger::read_xcx_manifest(&XcxPaths::new(root.clone()).manifest);
    let installed = manifest.installed.expect("installed manifest");
    assert_eq!(
        installed.target_build_id,
        "CECD404955035A51747C746CFA652E10D3EBBBB2"
    );
    assert_eq!(installed.ips.len(), 1);

    // A missing or invalid provider manifest is never treated as a successful prep.
    let manifest_path = launcher_unburger::XcxPaths::new(root.clone()).manifest;
    fs::write(&manifest_path, b"not json").unwrap();
    assert!(!hook.is_prepared(&request));
    fs::remove_file(&manifest_path).unwrap();
    assert!(!hook.is_prepared(&request));
    let _ = fs::remove_dir_all(root);
}

fn hex(value: &str) -> Vec<u8> {
    (0..value.len() / 2)
        .map(|index| u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).unwrap())
        .collect()
}
