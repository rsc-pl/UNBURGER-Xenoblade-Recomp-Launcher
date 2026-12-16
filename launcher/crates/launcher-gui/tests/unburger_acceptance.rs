// SPDX-License-Identifier: GPL-3.0-or-later
//! Acceptance tests at the GUI→service boundary.
//!
//! These tests never spawn a process and never touch a real install: every fixture lives under
//! `/tmp`, and no Setup run is started (the Start guard and the frozen plan are asserted without
//! reaching the worker thread).
//!
//! The twelve acceptance cases:
//! 1  auto-voice on translation select ....... `selecting_the_mod_enables_voice_and_japanese`
//! 2  auto-Japanese and previous restore ...... `selecting_original_restores_the_previous_language`
//! 3  deselect voice keeps the mod ........... `unchecking_voice_keeps_the_mod_selected`
//! 4  voice independently with Original ....... `voice_installs_with_the_original_game`
//! 5  activation after install ................ `voice_pack_activates_after_install`
//! 6  complete summary ........................ `summary_lists_every_choice`
//! 7  Start is the single execution path ...... `start_refuses_before_inputs_are_complete`
//! 8  IPS before Lift ......................... `translation_step_precedes_lift`
//! 9  standard installation without a selector  `standard_mode_is_the_default`
//! 10 execution controls come after the choices `execution_is_gated_by_root_and_source`
//! 11 cross-page language/voice sync ........... `language_and_voice_controls_agree`
//! 12 wgpu default renderer ................... `production_renderer_defaults_to_wgpu`

use std::path::{Path, PathBuf};

use launcher_core::setup::SetupMode;
use launcher_gui::app::{update, App};
use launcher_gui::message::Message;
use launcher_gui::model::{
    about_facts, setup_checklist, SetupEvidence, StepState, TranslationSelection, TranslationView,
    UnburgerUpdateView, UNBURGER_MOD_NAME, UNBURGER_VOICE_NAME, UNBURGER_VOICE_STEM,
};
use launcher_gui::nav::Tab;
use launcher_gui::services::GuiServices;
use launcher_unburger::{
    CompatibilityContext, GithubRelease, UnburgerPaths, UnburgerProvider, TARGET_BUILD_ID_40,
};

fn temp(tag: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "xc2-gui-unburger-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

fn translation_view() -> TranslationView {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/unburger-releases.json"
    ))
    .expect("release fixture must exist");
    let releases: Vec<GithubRelease> =
        serde_json::from_str(&text).expect("release fixture must parse");
    let provider = UnburgerProvider::new(
        UnburgerPaths::new(
            "/tmp/xc2-gui-unburger-model",
            "/tmp/xc2-gui-unburger-payload",
        ),
        PathBuf::new(),
    );
    TranslationView::from_provider(
        &provider,
        &releases,
        &CompatibilityContext::xc2_301(TARGET_BUILD_ID_40),
    )
}

fn app(root: &Path) -> App {
    let mut services = GuiServices::headless(root.to_path_buf());
    services.install_root_explicit = true;
    services.translation = translation_view();
    App::new(services)
}

fn write_voice(root: &Path, stem: &str) {
    let directory = root.join("voice_subtitles");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join(format!("{stem}.json")),
        r#"{"meta":{"display_name":"UNBURGER English Voice Subtitles","language":"en"},
            "speakers":{"1":{"name":"Rex"}},
            "cues":{"voice_1_Play":{"speaker_id":1,"text_full":"one"},
                    "voice_2_Play":{"speaker_id":1,"text_full":"two"}}}"#,
    )
    .unwrap();
}

// Default --------------------------------------------------------------------------------------
#[test]
fn default_setup_selects_unburger_voice_and_japanese() {
    let root = temp("default");
    let app = app(&root);

    // First-run Setup starts on the Re-translation Mod, not Original.
    assert_eq!(
        app.translation.selection,
        TranslationSelection::LatestCompatible
    );
    assert!(app.translation.uses_translation());
    assert!(app.translation_step_present());
    assert!(app.voice.status.settings.subtitles, "voice defaults on");
    assert_eq!(app.voice.status.active_language, UNBURGER_VOICE_STEM);
    assert!(app.voice_auto_from_translation);
    assert_eq!(app.request.language.as_deref(), Some("Japanese"));
    assert_eq!(app.settings.draft("settings.game_lang"), "Japanese");
    assert!(
        app.previous_game_language.is_some(),
        "an explicit Original choice can restore the previous language"
    );

    // Overview and the summary use the same default, not a stale Original label.
    let overview = app.overview();
    assert!(
        overview.translation.contains(UNBURGER_MOD_NAME),
        "{}",
        overview.translation
    );
    let summary = app.setup_summary_lines().join("\n");
    assert!(summary.contains(UNBURGER_MOD_NAME), "{summary}");
    assert!(summary.contains(UNBURGER_VOICE_NAME), "{summary}");
    assert!(summary.contains("Game language: Japanese"), "{summary}");

    // The default is persisted before Setup so the plan installs voice and Japanese.
    let ini = std::fs::read_to_string(root.join("nxrt.ini")).expect("default writes nxrt.ini");
    assert!(ini.contains("Japanese"), "{ini}");
    assert!(ini.contains(UNBURGER_VOICE_STEM), "{ini}");
    let _ = std::fs::remove_dir_all(&root);
}

// Case 1, defaults and cross-page sync ---------------------------------------------------------
#[test]
fn selecting_the_mod_enables_voice_and_japanese() {
    let root = temp("auto");
    let mut app = app(&root);
    let _ = update(
        &mut app,
        Message::TranslationSelected(TranslationSelection::LatestCompatible),
    );

    assert!(app.translation.uses_translation());
    assert!(app.voice.status.settings.subtitles, "voice defaults on");
    assert_eq!(app.voice.status.active_language, UNBURGER_VOICE_STEM);
    assert_eq!(app.request.language.as_deref(), Some("Japanese"));
    assert_eq!(app.settings.draft("settings.game_lang"), "Japanese");
    assert!(app.voice_auto_from_translation);
    assert_eq!(
        app.translation
            .model
            .as_ref()
            .map(|model| model.unburger_label.as_str()),
        Some(UNBURGER_MOD_NAME)
    );

    // The summary includes the official voice pack without a manual import step.
    let summary = app.setup_summary_lines().join("\n");
    assert!(summary.contains(UNBURGER_VOICE_NAME), "{summary}");
    assert!(summary.contains("Japanese"), "{summary}");
    let _ = std::fs::remove_dir_all(&root);
}

// Case 2, restore -----------------------------------------------------------------------------
#[test]
fn selecting_original_restores_the_previous_language() {
    let root = temp("restore");
    let mut app = app(&root);
    // Start from the new default, explicitly return to Original, then record English as the
    // player's previous language before selecting the mod again.
    let _ = update(
        &mut app,
        Message::TranslationSelected(TranslationSelection::Original),
    );
    app.request.language = Some("English".into());
    app.settings.set("settings.game_lang", "English");

    let _ = update(
        &mut app,
        Message::TranslationSelected(TranslationSelection::LatestCompatible),
    );
    assert_eq!(app.request.language.as_deref(), Some("Japanese"));

    let _ = update(
        &mut app,
        Message::TranslationSelected(TranslationSelection::Original),
    );
    assert_eq!(app.request.language.as_deref(), Some("English"));
    assert_eq!(app.settings.draft("settings.game_lang"), "English");
    let overview = app.overview();
    assert!(
        overview.translation.contains("Original game"),
        "{}",
        overview.translation
    );

    // A different language is blocked while the mod is active.
    let _ = update(
        &mut app,
        Message::TranslationSelected(TranslationSelection::LatestCompatible),
    );
    let _ = update(
        &mut app,
        Message::SettingChanged("settings.game_lang".into(), "French".into()),
    );
    let _ = update(&mut app, Message::SettingsSave);
    let error = app.settings.error.as_deref().unwrap_or_default();
    assert!(error.contains(UNBURGER_MOD_NAME), "{error}");
    assert_eq!(app.settings.draft("settings.game_lang"), "Japanese");
    let _ = std::fs::remove_dir_all(&root);
}

// Case 3 --------------------------------------------------------------------------------------
#[test]
fn unchecking_voice_keeps_the_mod_selected() {
    let root = temp("deselect");
    let mut app = app(&root);
    let _ = update(
        &mut app,
        Message::TranslationSelected(TranslationSelection::LatestCompatible),
    );
    assert!(app.voice.status.settings.subtitles);

    let _ = update(&mut app, Message::VoiceToggle(false));
    assert!(!app.voice.status.settings.subtitles);
    assert!(app.voice_explicit_off);
    assert!(app.translation.uses_translation());
    let _ = std::fs::remove_dir_all(&root);
}

// Case 4, independence ------------------------------------------------------------------------
#[test]
fn voice_installs_with_the_original_game() {
    let root = temp("voice-alone");
    let mut app = app(&root);
    // Leave the default Re-translation Mod, then prove voice is independent of it.
    let _ = update(
        &mut app,
        Message::TranslationSelected(TranslationSelection::Original),
    );
    let _ = update(&mut app, Message::VoiceToggle(false));
    assert!(!app.voice.status.settings.subtitles);
    let _ = update(&mut app, Message::VoiceToggle(true));

    assert!(app.voice.status.settings.subtitles);
    assert!(!app.translation.uses_translation());
    assert_eq!(app.translation.selection, TranslationSelection::Original);
    let _ = std::fs::remove_dir_all(&root);
}

// Case 5 --------------------------------------------------------------------------------------
#[test]
fn voice_pack_activates_after_install() {
    let root = temp("activate");
    write_voice(&root, UNBURGER_VOICE_STEM);
    let mut app = app(&root);
    app.install_root_explicit = true;
    app.voice = launcher_gui::model::VoicePage::from_layout(&app.layout);
    assert_eq!(app.voice.total(), 1);

    let _ = update(&mut app, Message::VoiceToggle(true));
    let _ = update(&mut app, Message::VoiceActivate(UNBURGER_VOICE_STEM.into()));

    assert!(app.voice.status.settings.subtitles);
    assert_eq!(app.voice.status.active_language, UNBURGER_VOICE_STEM);
    assert!(app.voice.status.packs.iter().any(|pack| pack.active));
    let _ = std::fs::remove_dir_all(&root);
}

// Case 6 --------------------------------------------------------------------------------------
#[test]
fn summary_lists_every_choice() {
    let root = temp("summary");
    let mut app = app(&root);
    app.setup_inputs.dump = Some(root.join("dump"));
    let _ = update(
        &mut app,
        Message::TranslationSelected(TranslationSelection::LatestCompatible),
    );

    let lines = app.setup_summary_lines();
    assert_eq!(lines.len(), 9, "{lines:?}");
    assert!(lines[0].starts_with("Source:"), "{lines:?}");
    assert!(lines[1].starts_with("Game:"), "{lines:?}");
    assert!(lines[2].starts_with("Backend:"), "{lines:?}");
    assert!(
        lines[2].contains("x86_64-pc-windows-gnu"),
        "the summary must name the selected compile target: {lines:?}"
    );
    assert!(lines[3].starts_with("Link:"), "{lines:?}");
    assert!(lines[4].starts_with("Translation:"), "{lines:?}");
    assert!(lines[5].starts_with("Voice subtitles:"), "{lines:?}");
    assert!(lines[6].starts_with("Game language:"), "{lines:?}");
    assert!(lines[7].starts_with("Proton:"), "{lines:?}");
    assert!(lines[8].contains("IPS-patched before Lift"), "{lines:?}");
    let _ = std::fs::remove_dir_all(&root);
}

// Case 7 --------------------------------------------------------------------------------------
#[test]
fn start_refuses_before_inputs_are_complete() {
    let root = temp("start-guard");
    let mut app = app(&root);
    // No source has been chosen yet: Start must refuse and must not freeze a plan.
    assert!(app.setup_plan.is_none());
    let _ = update(&mut app, Message::SetupStart);
    assert_eq!(
        app.status.as_ref().map(|s| s.text.as_str()),
        Some(launcher_gui::model::SETUP_INPUT_REASON)
    );
    assert!(app.setup_plan.is_none());
    assert!(app.setup_session.is_none());
    let _ = std::fs::remove_dir_all(&root);
}

// Case 8 --------------------------------------------------------------------------------------
#[test]
fn translation_step_precedes_lift() {
    let evidence = SetupEvidence {
        doctor: StepState::Observed {
            evidence: "test".into(),
        },
        ingest: false,
        translation: StepState::Pending,
        lift: false,
        link: false,
        shaders: false,
        done: false,
    };
    let ids: Vec<&str> = setup_checklist(SetupMode::Package, true, &evidence)
        .iter()
        .map(|step| step.id)
        .collect();
    let translation = ids.iter().position(|id| *id == "translation").unwrap();
    let lift = ids.iter().position(|id| *id == "lift").unwrap();
    assert!(
        translation < lift,
        "translation must run before Lift: {ids:?}"
    );
}

// Case 9 --------------------------------------------------------------------------------------
#[test]
fn standard_mode_is_the_default() {
    let root = temp("standard");
    let app = app(&root);
    assert_eq!(app.setup_mode, SetupMode::Package);
    let _ = std::fs::remove_dir_all(&root);
}

// Case 10 -------------------------------------------------------------------------------------
#[test]
fn execution_is_gated_by_root_and_source() {
    let root = temp("exec-gate");
    let mut services = GuiServices::headless(root.clone());
    services.install_root_explicit = false;
    services.translation = translation_view();
    let mut app = App::new(services);

    let unavailable = app.setup_availability();
    assert!(!unavailable.enabled);
    assert!(unavailable
        .reason
        .as_deref()
        .is_some_and(|reason| reason.contains("install root")));

    // Choosing a source before the install location is not enough.
    app.setup_inputs.dump = Some(root.clone());
    let unavailable = app.setup_availability();
    assert!(!unavailable.enabled);

    // With an explicit root and a real directory as the source, execution unlocks.
    app.install_root_explicit = true;
    let available = app.setup_availability();
    assert!(available.enabled, "{:?}", available.reason);
    let _ = std::fs::remove_dir_all(&root);
}

// Case 11, cross-page sync --------------------------------------------------------------------
#[test]
fn language_and_voice_controls_agree() {
    let root = temp("sync");
    let mut app = app(&root);
    let _ = update(
        &mut app,
        Message::TranslationSelected(TranslationSelection::LatestCompatible),
    );

    // Request, settings draft, voice settings and the translation provider view all agree.
    assert_eq!(app.request.language.as_deref(), Some("Japanese"));
    assert_eq!(app.settings.draft("settings.game_lang"), "Japanese");
    assert!(app.voice.status.settings.subtitles);
    assert_eq!(app.voice.status.active_language, UNBURGER_VOICE_STEM);
    assert_eq!(
        app.translation
            .model
            .as_ref()
            .map(|model| model.required_language.as_str()),
        Some("Japanese")
    );
    let _ = std::fs::remove_dir_all(&root);
}

// Case 12 -------------------------------------------------------------------------------------
#[test]
fn production_renderer_defaults_to_wgpu() {
    // `about_facts().renderer` is compiled from `cfg!(feature = "wgpu")`, so this single
    // assertion proves the feature is on without a constant-valued assert.
    assert!(about_facts().renderer.contains("wgpu"));
}

// Case 13, effective term ----------------------------------------------------------------------
#[test]
fn effective_term_follows_the_enabled_install() {
    let root = temp("term");
    let mut services = GuiServices::headless(root.clone());
    services.install_root_explicit = true;
    // A disabled XB3 install: the selection still names the mod, but the game serves the
    // original text, so every page must say so.
    services.translation = TranslationView::for_xb3(
        Some(launcher_gui::model::Xb3InstalledView {
            version: "v0.5.0".into(),
            release_tag: "v0.5.0".into(),
            enabled: false,
            required_language: "Japanese".into(),
        }),
        true,
    );
    let mut app = App::new(services);
    app.install_root_explicit = true;

    assert!(app.translation.uses_translation());
    assert!(
        !app.translation.effective_translation_active(),
        "a disabled install must not be reported as active"
    );
    let overview = app.overview();
    assert!(
        overview.translation.contains("disabled"),
        "{}",
        overview.translation
    );
    assert!(
        overview
            .translation
            .contains("Original game text is active"),
        "{}",
        overview.translation
    );

    // Enabling the same record flips the term without changing the selection.
    app.translation = TranslationView::for_xb3(
        Some(launcher_gui::model::Xb3InstalledView {
            version: "v0.5.0".into(),
            release_tag: "v0.5.0".into(),
            enabled: true,
            required_language: "Japanese".into(),
        }),
        true,
    );
    assert!(app.translation.effective_translation_active());
    assert!(app.overview().translation.contains("v0.5.0"));

    // Choosing Original leaves the original game active even with an enabled install.
    app.translation.select(TranslationSelection::Original);
    assert!(!app.translation.effective_translation_active());
    assert!(app.overview().translation.contains("Original game"));
    let _ = std::fs::remove_dir_all(&root);
}

// Case 14, Overview/Mods consistency -----------------------------------------------------------
#[test]
fn overview_and_mods_share_the_update_answer() {
    use launcher_unburger::{UpdateAvailability, UpdateCheck};

    let root = temp("shared-update");
    let mut app = app(&root);
    app.network_allowed = true;
    app.translation.installed_on_disk = Some("v0.9.4".into());
    let check = UpdateCheck {
        repo: "rsc-pl/Xenoblade-2-Unburger".into(),
        installed: Some("v0.9.4".into()),
        latest: Some("v0.9.5".into()),
        availability: UpdateAvailability::Available {
            installed: "v0.9.4".into(),
            latest: "v0.9.5".into(),
        },
        checked_at: 1,
        from_cache: false,
        error: None,
    };
    app.translation.update =
        launcher_gui::model::UnburgerUpdateView::from_check(&check, false, false);
    app.unburger_update_check = Some(check);

    // Both pages read the same value, including the concrete release page.
    assert!(app.translation.update.available);
    assert!(app.overview().translation.contains("v0.9.5"));
    assert_eq!(
        app.translation.update.notes_url.as_deref(),
        Some("https://github.com/rsc-pl/Xenoblade-2-Unburger/releases/tag/v0.9.5")
    );

    let unburger = app.unburger_download_availability();
    assert!(unburger.update.enabled, "{:?}", unburger.update.reason);
    for tab in [Tab::Overview, Tab::Mods] {
        let actions = launcher_gui::model::page_actions_with_downloads(
            tab,
            &app.play_availability(),
            &app.setup_availability(),
            &app.import_availability(),
            &app.proton_download_availability(),
            &unburger,
        );
        let update = actions
            .iter()
            .find(|action| action.id == "mods.unburger_update")
            .expect("the update action is exposed");
        assert!(
            update.is_enabled(),
            "{} hides the shared update: {:?}",
            tab.label(),
            update.reason()
        );
        let check_action = actions
            .iter()
            .find(|action| action.id == "mods.unburger_check")
            .expect("the check action is exposed");
        assert!(check_action.is_enabled());
    }
    let _ = std::fs::remove_dir_all(&root);
}

// Case 15, failure is not "up to date" ---------------------------------------------------------
#[test]
fn a_failed_update_check_does_not_claim_the_install_is_current() {
    use launcher_unburger::{UpdateAvailability, UpdateCheck};

    let root = temp("check-failure");
    let mut app = app(&root);
    app.network_allowed = true;
    app.translation.installed_on_disk = Some("v0.9.4".into());
    let check = UpdateCheck {
        repo: "rsc-pl/Xenoblade-2-Unburger".into(),
        installed: Some("v0.9.4".into()),
        latest: None,
        availability: UpdateAvailability::CheckFailed {
            installed: Some("v0.9.4".into()),
            reason: "offline".into(),
        },
        checked_at: 1,
        from_cache: false,
        error: Some("offline".into()),
    };
    app.translation.update =
        launcher_gui::model::UnburgerUpdateView::from_check(&check, false, false);
    app.unburger_update_check = Some(check);

    assert!(!app.translation.update.available);
    assert!(app.translation.update.error.is_some());
    assert!(app
        .translation
        .update
        .status
        .contains("update check failed"));
    // The installed version is still reported; a failed check is not a deletion.
    assert!(app.overview().translation.contains("v0.9.4"));
    assert!(
        !app.overview().translation.contains("up to date"),
        "{}",
        app.overview().translation
    );
    let _ = std::fs::remove_dir_all(&root);
}

// Release notes link --------------------------------------------------------------------------

fn notes_view(url: &str) -> UnburgerUpdateView {
    UnburgerUpdateView {
        status: "v0.9.5 available".into(),
        installed: Some("v0.9.4".into()),
        latest: Some("v0.9.5".into()),
        available: true,
        can_update: true,
        notes_url: Some(url.into()),
        ..UnburgerUpdateView::default()
    }
}

#[test]
fn release_notes_action_without_a_link_reports_the_missing_state() {
    let root = temp("notes-missing");
    let mut app = app(&root);
    assert!(app.translation.update.notes_url.is_none());

    let _ = update(&mut app, Message::OpenUnburgerNotes);

    let status = app.status.as_ref().expect("a status line is shown");
    assert!(status.text.contains("No UNBURGER release notes"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn release_notes_action_refuses_a_non_https_link() {
    let root = temp("notes-insecure");
    let mut app = app(&root);
    app.translation.update = notes_view("http://example.invalid/releases/v0.9.5");

    // The shell helper rejects the scheme before it can reach the desktop opener.
    let _ = update(&mut app, Message::OpenUnburgerNotes);

    let status = app.status.as_ref().expect("a status line is shown");
    assert!(status.text.contains("HTTPS address"), "{}", status.text);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_release_notes_link_builds_at_the_minimum_window_and_largest_scale() {
    let root = temp("notes-layout");
    let mut app = app(&root);
    app.tab = Tab::Mods;
    app.translation.update = notes_view(
        "https://github.com/rsc-pl/Xenoblade-2-Unburger/releases/tag/v0.9.5-with-a-long-tag",
    );

    let minimum = launcher_gui::app::minimum_window_size();
    for scale in [0.8, 1.0, 1.5] {
        app.prefs.set_scale(scale);
        // Wide shell at the supported minimum, and the compact shell the responsive branch uses
        // below its own breakpoint. Both must build the card with the wrapping link.
        let _ = launcher_gui::view::content(&app, minimum);
        let _ = launcher_gui::view::content(&app, iced::Size::new(800.0, 640.0));
    }
    let _ = std::fs::remove_dir_all(&root);
}

// Force Update availability ----------------------------------------------------------------
#[test]
fn force_update_is_available_when_up_to_date_and_confirms_pinned_or_custom() {
    let root = temp("force-availability");
    let mut app = app(&root);
    app.network_allowed = true;
    app.translation.installed_on_disk = Some("v0.9.4".into());
    app.translation.update = launcher_gui::model::UnburgerUpdateView::idle();

    let unburger = app.unburger_download_availability();
    assert!(
        unburger.force_update.enabled,
        "{:?}",
        unburger.force_update.reason
    );
    assert!(!unburger.update.enabled);

    for tab in [Tab::Overview, Tab::Mods] {
        let actions = launcher_gui::model::page_actions_with_downloads(
            tab,
            &app.play_availability(),
            &app.setup_availability(),
            &app.import_availability(),
            &app.proton_download_availability(),
            &unburger,
        );
        let force = actions
            .iter()
            .find(|action| action.id == "mods.unburger_force_update")
            .expect("the force update action is exposed");
        assert!(force.is_enabled(), "{} hides force update", tab.label());
    }

    use launcher_unburger::UpdatePolicy;
    assert!(!launcher_gui::model::force_update_needs_confirmation(
        &UpdatePolicy::LatestCompatible
    ));
    assert!(launcher_gui::model::force_update_needs_confirmation(
        &UpdatePolicy::Pinned("v0.9.4".into())
    ));
    assert!(launcher_gui::model::force_update_needs_confirmation(
        &UpdatePolicy::LocalArchive
    ));
    let _ = std::fs::remove_dir_all(&root);
}

// Force Update confirmation wiring ---------------------------------------------------------
#[test]
fn force_update_on_a_pinned_install_waits_for_confirmation() {
    use launcher_unburger::manifest::{
        write_unburger, CompileState, InstalledUnburger, LinkState, UnburgerManifest,
    };
    use launcher_unburger::{UpdatePolicy, TARGET_BUILD_ID_40, TARGET_GAME_VERSION};

    let root = temp("force-confirm");
    let paths = launcher_unburger::UnburgerPaths::new(&root, &root);
    let manifest = UnburgerManifest {
        schema: 1,
        provider: launcher_unburger::REPO.into(),
        repo_url: launcher_unburger::REPO_URL.into(),
        target_game_version: TARGET_GAME_VERSION.into(),
        target_build_id: TARGET_BUILD_ID_40.into(),
        installed: Some(InstalledUnburger {
            version: "V0.9.4".into(),
            release_tag: "V0.9.4".into(),
            asset_name: "Xenoblade-2-Unburger-SW2-0-9-4.zip".into(),
            asset_url: "https://example.invalid/V0.9.4.zip".into(),
            source: "github-release".into(),
            archive_sha256: "a".repeat(64),
            archive_bytes: 1,
            payload_sha256: "b".repeat(64),
            romfs_sha256: "c".repeat(64),
            ips: Vec::new(),
            target_build_id: TARGET_BUILD_ID_40.into(),
            game_version: TARGET_GAME_VERSION.into(),
            mod_name: "UNBURGER".into(),
            enabled: true,
            required_language: "Japanese".into(),
            installed_at: "now".into(),
            patched_exefs: None,
            compile_state: CompileState::NotRequired,
            link_state: LinkState::NotRequired,
            compile_source: "test".into(),
            update_policy: UpdatePolicy::Pinned("V0.9.4".into()),
        }),
        ..UnburgerManifest::default()
    };
    write_unburger(&paths.manifest, &manifest).unwrap();

    let mut app = app(&root);
    app.network_allowed = true;
    app.translation.installed_on_disk = Some("V0.9.4".into());
    app.request_unburger_force_update();
    assert!(app.unburger_force_confirm);
    assert!(app.unburger_update_session.is_none());
    app.cancel_unburger_force_update();
    assert!(!app.unburger_force_confirm);
    let _ = std::fs::remove_dir_all(&root);
}
