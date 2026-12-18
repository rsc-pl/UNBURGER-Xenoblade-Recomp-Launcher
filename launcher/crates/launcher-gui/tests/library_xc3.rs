// SPDX-License-Identifier: GPL-3.0-or-later
//! Game library, profile switching and the XC3 `.nup`/Setup boundaries.
//!
//! These are view-model tests: no display, no process, no worker start and no socket. The
//! `.nup` extraction itself is covered by `launcher-core/tests/nup_xc3.rs` and `nup_xc1.rs`
//! with synthetic archives; here we assert the decisions the shell makes around them.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::backend::BackendId;
use launcher_core::config::install_config::{LauncherConfig, GAME_XB2, GAME_XB3};
use launcher_core::game::{NupLayout, XC2, XC3};
use launcher_core::setup::{NupIdentity, NupTitle};
use launcher_gui::app::{update, App};
use launcher_gui::message::Message;
use launcher_gui::model::{
    nup_import_plan, unburger_game_view, GameKind, InstallState, NupImportDecision,
    SetupAvailability, TranslationSelection,
};
use launcher_gui::services::GuiServices;

fn temp(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "xc2-library-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn config_with(path: &Path, records: &[(&str, &Path)]) {
    let mut config = LauncherConfig::default();
    for (game, root) in records {
        config.select(root, game, "", 1);
    }
    config.save(path).unwrap();
}

fn app_at(root: &Path, config: &Path) -> App {
    let mut services = GuiServices::headless(root.to_path_buf());
    services.install_root_explicit = true;
    services.install_state = InstallState::Ready(root.to_path_buf());
    services.launcher_config_path = config.to_path_buf();
    App::new(services)
}

fn identity(candidates: Vec<&'static launcher_core::game::GameProfile>) -> NupIdentity {
    let detected = match candidates.as_slice() {
        [profile] => Some(profile.kind),
        _ => None,
    };
    NupIdentity {
        titles: vec![NupTitle {
            index: 0,
            title_id: 0x0100_74F0_1326_2000,
            version: 0,
            has_exefs: true,
            has_romfs: false,
            romfs_bytes: 0,
        }],
        base_index: Some(0),
        data_index: None,
        main_build_id: Some("d93b70bcb9347c11c815f29b6f18bda0c4acbef1".into()),
        candidates,
        detected,
    }
}

#[test]
fn the_library_shows_both_games_and_marks_the_selected_profile() {
    let root = temp("library");
    let config = root.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &root)]);
    let app = app_at(&root, &config);

    let library = app.game_library();
    assert_eq!(library.len(), 4);
    assert_eq!(library[0].game, GameKind::Xc2);
    assert_eq!(library[1].game, GameKind::Xc3);
    assert_eq!(library[2].game, GameKind::Xc1);
    assert_eq!(library[3].game, GameKind::Xcx);
    assert!(library[0].selected);
    assert!(!library[1].selected);
    assert!(!library[2].selected);
    assert!(!library[3].selected);
    assert_eq!(
        library[0].install_root.as_deref(),
        Some(root.as_path()),
        "the XC2 row points at the remembered XC2 root"
    );
    assert!(
        library[1].install_root.is_none(),
        "the XC3 row never inherits the XC2 root"
    );
    assert!(
        library[2].install_root.is_none(),
        "the XB1 row never inherits the XC2 root"
    );
    assert!(
        library[3].install_root.is_none(),
        "the XBX row never inherits the XC2 root"
    );
    assert!(library[0].setup_available);
    assert!(library[1].setup_available, "XC3 extraction is available");
    assert!(library[2].setup_available, "XB1 extraction is available");
    assert!(library[3].setup_available, "XBX extraction is available");
    assert!(library[0].runtime_available);
    assert!(
        library[1].runtime_available,
        "the XB3 native runtime adapter is wired"
    );
    assert!(
        library[2].runtime_available,
        "the XB1 native runtime adapter is wired"
    );
    assert!(
        library[3].runtime_available,
        "the XBX native runtime adapter is wired"
    );
}

#[test]
fn selecting_xc3_without_its_own_root_does_not_reuse_the_xc2_root() {
    let xc2 = temp("xc2-root");
    let config = xc2.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &xc2)]);
    let mut app = app_at(&xc2, &config);

    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));

    assert_eq!(app.selected_game, GameKind::Xc3);
    assert!(!app.install_state.is_ready());
    assert!(
        app.install_root != xc2,
        "the XC2 root must never become the XC3 root"
    );
    assert!(!app.install_root_explicit);
    let library = app.game_library();
    assert!(library[1].selected);
    assert!(
        library[0].install_root.as_deref() == Some(xc2.as_path()),
        "the XC2 installation stays remembered"
    );
    assert!(library[1].install_root.is_none());
    let setup = app.setup_availability();
    assert!(!setup.enabled);
    let reason = setup.reason.unwrap_or_default();
    assert!(
        reason.contains("Choose an installation folder before starting Setup"),
        "{reason}"
    );
    assert!(
        reason.contains("explicitly chosen install root"),
        "{reason}"
    );
    assert!(!reason.contains("unavailable"), "{reason}");
}

#[test]
fn selecting_a_remembered_xc3_root_switches_the_whole_context() {
    let xc2 = temp("switch-xc2");
    let xc3 = temp("switch-xc3");
    let config = xc2.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &xc2), (GAME_XB3, &xc3)]);
    let mut app = app_at(&xc2, &config);
    assert_eq!(app.selected_game, GameKind::Xc2);

    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));

    assert_eq!(app.selected_game, GameKind::Xc3);
    assert_eq!(app.install_root, xc3);
    assert_eq!(app.layout.shared.root, xc3);
    assert!(app.install_state.is_ready());
    assert!(app.install_root_explicit);
    let library = app.game_library();
    assert!(library[1].selected && library[1].ready);
    assert!(library[0].ready && library[0].install_root.as_deref() == Some(xc2.as_path()));
}

#[test]
fn a_root_recorded_for_another_game_is_refused() {
    let xc2 = temp("cross-xc2");
    let config = xc2.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &xc2)]);
    let mut app = app_at(&xc2, &config);
    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));

    let error = app
        .apply_install_root(xc2.clone(), false, false)
        .expect_err("the XC2 folder must not be accepted for XC3");
    let text = error.to_string();
    assert!(
        text.contains("already recorded as the XB2 installation"),
        "{text}"
    );
    assert_eq!(app.selected_game, GameKind::Xc3);
    assert!(!app.install_state.is_ready());
}

#[test]
fn nup_identity_switches_on_another_known_game_and_refuses_unknown_packages() {
    let xc3 = identity(vec![&XC3]);
    let switch = nup_import_plan(GameKind::Xc2, &xc3);
    assert_eq!(
        switch.decision,
        NupImportDecision::SwitchProfile {
            detected: GameKind::Xc3
        }
    );
    assert_eq!(switch.target, None);
    assert!(switch.message.contains("Xenoblade 3"));
    assert!(switch.message.contains("will not be touched"));

    let extract = nup_import_plan(GameKind::Xc3, &xc3);
    assert_eq!(extract.decision, NupImportDecision::Extract);
    assert_eq!(extract.target, Some(GameKind::Xc3));
    assert_eq!(extract.output_layout, Some(NupLayout::Switch2Dlc));

    let xc2 = identity(vec![&XC2]);
    let mismatch = nup_import_plan(GameKind::Xc3, &xc2);
    assert!(matches!(
        mismatch.decision,
        NupImportDecision::SwitchProfile {
            detected: GameKind::Xc2
        }
    ));

    let unknown = nup_import_plan(GameKind::Xc3, &identity(Vec::new()));
    assert_eq!(unknown.decision, NupImportDecision::Unknown);
    assert_eq!(unknown.target, None);
}

#[test]
fn confirming_the_switch_without_an_xc3_root_stops_before_extraction() {
    let xc2 = temp("pending-xc2");
    let config = xc2.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &xc2)]);
    let mut app = app_at(&xc2, &config);
    let plan = nup_import_plan(GameKind::Xc2, &identity(vec![&XC3]));
    app.pending_nup = Some(plan);
    app.nup_sources
        .insert(GAME_XB3.to_string(), xc2.join("fake.nup"));

    let _ = update(&mut app, Message::NupSwitchGame);

    assert_eq!(app.selected_game, GameKind::Xc3);
    assert!(app.nup_session.is_none(), "nothing may be extracted yet");
    assert!(!app.install_state.is_ready());
    let notice = app.nup_notice.unwrap_or_default();
    assert!(
        notice.contains("separate XB3 installation folder"),
        "{notice}"
    );
}

#[test]
fn both_profiles_offer_setup_and_the_consent_rule_is_the_same() {
    let xc3 = SetupAvailability::for_game(GameKind::Xc3, true, false, true, false, false);
    assert!(xc3.enabled, "{:?}", xc3.reason);
    let xc2 = SetupAvailability::for_game(GameKind::Xc2, true, false, true, false, false);
    // XB1 runs through its own native link, and its import/ingest/translation front half must
    // stay usable with the same consent rule as the other titles.
    let xb1 = SetupAvailability::for_game(GameKind::Xc1, true, false, true, false, false);
    assert!(xb1.enabled, "{:?}", xb1.reason);
    assert!(xc2.enabled, "{:?}", xc2.reason);

    // The guard is consent, not the title: an unconfigured root stays disabled for both.
    for game in [GameKind::Xc2, GameKind::Xc3] {
        let without_root = SetupAvailability::for_game(game, false, false, true, false, false);
        assert!(!without_root.enabled);
        let reason = without_root.reason.unwrap_or_default();
        assert!(
            reason.contains("Choose an installation folder before starting Setup"),
            "{reason}"
        );
        assert!(
            reason.contains("explicitly chosen install root"),
            "{reason}"
        );
    }
}

#[test]
fn each_profile_keeps_its_own_backend_choice() {
    let xc2 = temp("backend-xc2");
    let xc3 = temp("backend-xc3");
    let config = xc2.join("launcher.json");
    let mut document = LauncherConfig::default();
    document.select(&xc2, GAME_XB2, "", 1);
    document.select(&xc3, GAME_XB3, "", 2);
    document
        .game_backends
        .insert(GAME_XB2.to_string(), "proton".into());
    document
        .game_backends
        .insert(GAME_XB3.to_string(), "native-linux".into());
    document.save(&config).unwrap();

    let mut app = app_at(&xc2, &config);
    assert_eq!(app.selected_backend, BackendId::Proton);

    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));
    assert_eq!(app.selected_game, GameKind::Xc3);
    assert_eq!(app.selected_backend, BackendId::NativeLinux);

    // XB3 has no Windows/Zig target, so Proton is refused instead of being persisted.
    let _ = update(&mut app, Message::BackendSelected(BackendId::Proton));
    assert_eq!(app.selected_backend, BackendId::NativeLinux);

    let _ = update(&mut app, Message::GameSelected(GameKind::Xc2));
    assert_eq!(app.selected_backend, BackendId::Proton);

    let saved = LauncherConfig::load(&config).config;
    assert_eq!(
        saved.game_backends.get(GAME_XB3).map(String::as_str),
        Some("native-linux")
    );
    assert_eq!(
        saved.game_backends.get(GAME_XB2).map(String::as_str),
        Some("proton")
    );
}

#[test]
fn xc3_unburger_v050_is_recorded_and_wired_for_installation() {
    let xc3 = unburger_game_view(GameKind::Xc3);
    assert_eq!(
        xc3.repo_url,
        "https://github.com/rsc-pl/Xenoblade-3-Unburger"
    );
    assert_eq!(xc3.release, "v0.5.0");
    assert_eq!(xc3.asset, "Xenoblade-3-Unburger-Switch2-0.5.0.zip");
    assert_eq!(
        xc3.sha256,
        Some("49b815135395c849767d30c2e682a996955734b91db000faa0c6729a509a7c53")
    );
    assert_eq!(
        xc3.main_build_id,
        "d93b70bcb9347c11c815f29b6f18bda0c4acbef1"
    );
    assert_eq!(xc3.required_game_version, "3.0.0");
    assert_eq!(xc3.required_language, "Japanese");
    assert_eq!(xc3.bdat_files, Some(4200));
    assert_eq!(xc3.support_files, &["sortkey.bin"]);
    assert!(xc3.install_wired);
    assert!(!xc3.note.contains("unavailable"));
    assert_eq!(xc3.recorded_release_tag(), Some("v0.5.0"));
    assert!(xc3.note.contains("IPS32"), "{}", xc3.note);
    assert!(xc3.note.contains("before recompiling"), "{}", xc3.note);
    assert_eq!(xc3.main_build_id, XC3.unburger.main_build_id_40);

    let xc2 = unburger_game_view(GameKind::Xc2);
    assert!(xc2.install_wired);
    assert_eq!(xc2.recorded_release_tag(), None);

    let root = temp("unburger-xc3");
    let config = root.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &root)]);
    let mut app = app_at(&root, &config);
    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));
    // The XB3 provider is wired and has no `TranslationUiModel`; the view reports both states.
    assert!(app.translation.model.is_none());
    assert!(app.translation.xb3_wired);
    assert!(app.translation.unavailable.is_none());

    let archive = root.join("Xenoblade-3-Unburger-Switch2-0.5.0.zip");
    let _ = update(&mut app, Message::LocalArchivePicked(Some(archive.clone())));
    assert_eq!(
        app.translation.local_archive.as_deref(),
        Some(archive.as_path())
    );
    assert!(matches!(
        app.translation.selection,
        TranslationSelection::LocalArchive(ref path) if path == &archive
    ));
    assert!(
        !app.install_root.join("nxrt.ini").exists(),
        "selecting an XC3 archive must not write game configuration"
    );
}

#[test]
fn switching_back_from_an_unconfigured_xc3_restores_the_xc2_context() {
    let xc2 = temp("back-xc2");
    let config = xc2.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &xc2)]);
    let mut app = app_at(&xc2, &config);

    // This is the welcome-screen state: XC3 has no folder, so the shell leaves the tab view.
    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));
    assert_eq!(app.selected_game, GameKind::Xc3);
    assert!(!app.install_state.is_ready());

    // The library must still be usable on that screen; switching back restores XC2's own root
    // instead of leaving the player stuck on the unconfigured profile.
    let _ = update(&mut app, Message::GameSelected(GameKind::Xc2));
    assert_eq!(app.selected_game, GameKind::Xc2);
    assert_eq!(app.install_root, xc2);
    assert!(app.install_state.is_ready());
    assert!(app.install_root_explicit);
    let library = app.game_library();
    assert!(library[0].selected && library[0].ready);
    assert!(!library[1].selected && library[1].install_root.is_none());
}

#[test]
fn xc3_summary_names_its_own_executable_and_plan() {
    let xc2 = temp("summary-xc2");
    let xc3 = temp("summary-xc3");
    let config = xc2.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &xc2), (GAME_XB3, &xc3)]);
    let mut app = app_at(&xc2, &config);
    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));
    assert_eq!(app.selected_game, GameKind::Xc3);

    let lines = app.setup_summary_lines().join("\n");
    // The XB3 plan names its own artifact and never borrows the XB2 executable name.
    assert!(lines.contains("xc3_boot"), "{lines}");
    assert!(!lines.contains("xc2_boot"), "{lines}");
    assert!(!lines.contains("unavailable"), "{lines}");
    assert!(
        lines.contains("IPS-patched before the native link"),
        "{lines}"
    );
    assert!(
        !lines.contains("Voice subtitles"),
        "XB3 has no voice-subtitle stage: {lines}"
    );
    assert!(lines.contains("native ELF"), "{lines}");
}

#[test]
fn xc3_play_names_the_missing_link_instead_of_a_bare_folder() {
    let xc2 = temp("play-xc2");
    let xc3 = temp("play-xc3");
    let config = xc2.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &xc2), (GAME_XB3, &xc3)]);
    let mut app = app_at(&xc2, &config);
    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));

    let play = app.play_availability();
    assert!(!play.enabled);
    assert!(!play.running);
    // A folder that merely exists is not a completed `xc3_boot` link; Play names the real gap.
    let reason = play.reason.unwrap_or_default();
    assert!(reason.contains("xc3_boot"), "{reason}");
    assert!(!reason.contains("unavailable"), "{reason}");
}

#[test]
fn xc3_recorded_release_is_selectable_without_a_write() {
    let xc2 = temp("release-xc2");
    let config = xc2.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &xc2)]);
    let mut app = app_at(&xc2, &config);
    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));
    assert!(app.translation.model.is_none());

    let _ = update(
        &mut app,
        Message::TranslationSelected(TranslationSelection::Release("v0.5.0".into())),
    );

    assert_eq!(
        app.translation.selection,
        TranslationSelection::Release("v0.5.0".into())
    );
    assert!(app.translation.selection.label().contains("v0.5.0"));
    // Selecting a release is view state; the install itself is owned by Setup's hook. An
    // unconfigured XC3 root means no file is written here.
    assert!(app.translation.model.is_none());
    assert!(app.translation.uses_translation());
    assert!(
        !xc2.join("nxrt.ini").exists(),
        "selecting an XC3 release must not write game configuration"
    );
    let summary = app.setup_summary_lines().join("\n");
    assert!(!summary.contains("xc2_boot"), "{summary}");
    assert!(summary.contains("xc3_boot"), "{summary}");
}

#[test]
fn xc3_japanese_slot_stays_a_recorded_requirement_without_a_write() {
    let xc2 = temp("lang-xc2");
    let config = xc2.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &xc2)]);
    let mut app = app_at(&xc2, &config);
    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));

    let facts = unburger_game_view(GameKind::Xc3);
    assert_eq!(facts.required_language, "Japanese");

    // Both recorded choices are accepted as view state. Unlike XC2, neither may install the
    // provider or persist the Japanese slot while the XC3 runtime/provider is unavailable.
    let _ = update(
        &mut app,
        Message::TranslationSelected(TranslationSelection::Release("v0.5.0".into())),
    );
    let archive = xc2.join("Xenoblade-3-Unburger-Switch2-0.5.0.zip");
    let _ = update(&mut app, Message::LocalArchivePicked(Some(archive.clone())));
    assert!(matches!(
        app.translation.selection,
        TranslationSelection::LocalArchive(ref path) if path == &archive
    ));
    // The selection is real (provider wired), but the unconfigured root forbids any write.
    assert!(app.translation.uses_translation());
    assert!(!xc2.join("nxrt.ini").exists());
}
