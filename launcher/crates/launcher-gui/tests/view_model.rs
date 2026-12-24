// SPDX-License-Identifier: GPL-3.0-or-later
//! View-model, navigation and read-only boundary tests. Nothing here writes to an install.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use launcher_core::backend::{
    BackendError, BackendId, CapabilityReport, ExecutionBackend, LaunchPlan, LaunchRequest,
    LaunchTarget,
};
use launcher_core::config::install_config::{LauncherConfig, GAME_XB2, GAME_XB3};
use launcher_core::proton_manager::{
    ManagedVersion, ProtonManager, ProtonManifest, ProtonPaths, UpdateDecision, UpdateMode,
    XdgRoots,
};
use launcher_core::setup::native_link::{CURRENT_NATIVE_LINK_UPSTREAM_VERSION, SUPPORTED_ADAPTERS};
use launcher_core::setup::SetupMode;
use launcher_core::storage::StorageLayout;
use launcher_core::updates::{
    FileReleaseSource, LauncherAsset, LauncherInstallOutcome, LauncherInstaller, LauncherMode,
    LauncherPaths, LauncherRelease, LauncherReleaseError, LauncherReleaseRunState,
    LauncherReleaseSession, LauncherReleaseSnapshot, ReleaseIndex, ReleaseSource,
    RELEASE_INDEX_SCHEMA,
};
use launcher_gui::app::{update, App};
use launcher_gui::message::Message;
use launcher_gui::model::{
    action_groups, backend_view, diagnostics_view, diagnostics_view_with_sources,
    existing_install_view, format_size, native_link_view, page_actions, page_actions_with,
    page_actions_with_downloads, page_actions_with_setup, play_card_order, setting_matches_query,
    setup_checklist, unburger_game_view, ConfigView, DiagnosticsSources, GameKind,
    ImportAvailability, InstallState, LauncherReleasePage, LogLevelChoice, PlayAvailability,
    PlayCard, ProtonDownloadAvailability, ProtonManagerView, SetupAvailability, SetupEvidence,
    StatusLevel, StepState, TranslationSelection, TranslationView, UnburgerDownloadAvailability,
    VoicePage, Xb1InstalledView, LAUNCH_REASON, PLAY_CONSENT_REASON,
};
use launcher_gui::nav::Tab;
use launcher_gui::services::{GuiServices, UnburgerSetupHook};
use launcher_gui::theme::{
    GameTheme, GameThemeChoice, MotionChoice, ResolvedTheme, ThemeChoice, UiPreferences,
};
use launcher_gui::view::{
    SIDEBAR_PADDING, SIDEBAR_SCROLLBAR_GAP, SIDEBAR_SCROLLBAR_MARGIN, SIDEBAR_SCROLLBAR_RESERVED,
    SIDEBAR_SCROLLBAR_WIDTH, SIDEBAR_WIDTH,
};
use launcher_unburger::{
    CompatibilityContext, GithubRelease, UnburgerPaths, UnburgerProvider, TARGET_BUILD_ID_40,
    TARGET_GAME_VERSION,
};

struct FakeBackend {
    available: bool,
}

impl ExecutionBackend for FakeBackend {
    fn id(&self) -> BackendId {
        BackendId::Proton
    }

    fn capability(&self, _target: &LaunchTarget) -> CapabilityReport {
        if self.available {
            CapabilityReport::available(BackendId::Proton, vec!["fake runner".into()])
        } else {
            CapabilityReport::unavailable(BackendId::Proton, "test runner is missing")
        }
    }

    fn plan(
        &self,
        _target: &LaunchTarget,
        _request: &LaunchRequest,
    ) -> Result<LaunchPlan, BackendError> {
        Ok(LaunchPlan {
            backend: BackendId::Proton,
            program: "test-runner".into(),
            args: vec!["--exefs".into(), "/game/exefs".into()],
            cwd: PathBuf::from("/game"),
            env: BTreeMap::from([("NXRT_XC2_FPS".into(), "60".into())]),
            env_remove: vec!["STEAM_COMPAT_MOUNTS".into()],
            notes: vec!["planning is read-only".into()],
        })
    }
}

fn layout() -> StorageLayout {
    StorageLayout::proton_package("/game", "/prefix")
}

fn fixture_releases() -> Vec<GithubRelease> {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/unburger-releases.json"
    ))
    .expect("release fixture must exist");
    serde_json::from_str(&text).expect("release fixture must parse")
}

fn translation_view() -> TranslationView {
    let provider = UnburgerProvider::new(
        UnburgerPaths::new("/tmp/xc2-gui-model-only", "/tmp/xc2-gui-model-payload"),
        PathBuf::new(),
    );
    let context = CompatibilityContext::xc2_301(TARGET_BUILD_ID_40);
    TranslationView::from_provider(&provider, &fixture_releases(), &context)
}

#[test]
fn backend_view_uses_select_and_plan_without_spawning() {
    let target = layout().launch_target(launcher_core::backend::InstallKind::Package);
    let request = LaunchRequest::default();
    let view = backend_view(&target, &request, &FakeBackend { available: true });
    assert_eq!(view.selected, Some(BackendId::Proton));
    let plan = view.plan.expect("available backend must plan");
    assert_eq!(plan.program, "test-runner");
    assert_eq!(plan.args[0], "--exefs");
    assert_eq!(plan.cwd, PathBuf::from("/game"));
    assert_eq!(plan.env.get("NXRT_XC2_FPS").map(String::as_str), Some("60"));
    assert!(view.selection_error.is_none());
}

#[test]
fn unavailable_backend_reports_a_reason_and_no_plan() {
    let target = layout().launch_target(launcher_core::backend::InstallKind::Package);
    let view = backend_view(
        &target,
        &LaunchRequest::default(),
        &FakeBackend { available: false },
    );
    // Selection is not capability: the player chose this backend, so the view names it even when
    // it cannot plan yet. The unavailable reason stays attached.
    assert_eq!(view.selected, Some(BackendId::Proton));
    assert!(view.plan.is_none());
    assert!(!view.is_available());
    let reason = view.selection_error.as_deref().unwrap();
    assert!(reason.contains("test runner is missing"));
}

#[test]
fn setup_checklist_follows_the_pipeline_contract() {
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
    let ids: Vec<&str> = setup_checklist(SetupMode::Package, false, &evidence)
        .iter()
        .map(|step| step.id)
        .collect();
    assert_eq!(ids, ["doctor", "ingest", "lift", "link", "shaders", "done"]);

    let ids: Vec<&str> = setup_checklist(SetupMode::Package, true, &evidence)
        .iter()
        .map(|step| step.id)
        .collect();
    assert_eq!(
        ids,
        [
            "doctor",
            "ingest",
            "translation",
            "lift",
            "link",
            "shaders",
            "done"
        ]
    );
}

#[test]
fn observed_evidence_is_labelled_and_not_fabricated_success() {
    let evidence = SetupEvidence {
        doctor: StepState::Pending,
        ingest: true,
        translation: StepState::Pending,
        lift: false,
        link: false,
        shaders: false,
        done: false,
    };
    let steps = setup_checklist(SetupMode::Package, false, &evidence);
    assert!(steps[1].state.is_observed());
    assert!(!steps[2].state.is_observed());
    assert!(!steps[2].state.is_blocked());
    assert!(steps[2].state.label().contains("not observed"));
}

#[test]
fn native_link_reason_is_visible_and_deterministic() {
    let view = native_link_view(false, Path::new("/nonexistent"), None, false);
    assert!(!view.available);
    let reason = view.reason.unwrap();
    assert!(reason.contains("UnsupportedHost"));
    assert!(reason.contains("Linux host"));
}

#[test]
fn translation_model_comes_from_unburger_ui_model() {
    let view = translation_view();
    let model = view.model.as_ref().expect("fixture must produce a model");
    assert_eq!(model.section_title, "Translation & Voice");
    assert_eq!(model.original_label, "Original game");
    assert_eq!(model.author, "rsc-pl");
    assert_eq!(model.unburger_label, "UNBURGER Re-translation Mod");
    assert_eq!(
        model.modes,
        vec!["latest-compatible", "specific-release", "local-archive"]
    );
    assert!(model.repo_url.contains("Xenoblade-2-Unburger"));
    assert_eq!(model.required_language, "Japanese");

    let choice = &model.choices[0];
    assert!(!choice.version.is_empty());
    assert!(!choice.name.is_empty());
    assert!(choice.size > 0);
    assert!(!choice.changelog.is_empty());
    assert!(choice
        .asset_name
        .starts_with("Xenoblade-2-Unburger-Switch2"));
    assert!(choice
        .asset_url
        .starts_with("https://github.com/rsc-pl/Xenoblade-2-Unburger/releases/download/"));
    assert_eq!(
        choice.compatibility,
        launcher_unburger::CompatibilityView::RequiresValidation
    );
    assert!(choice.reason.as_deref().unwrap_or("").contains("Build ID"));
}

#[test]
fn translation_selection_controls_the_optional_step() {
    let mut view = translation_view();
    assert_eq!(view.selection, TranslationSelection::LatestCompatible);
    assert!(view.uses_translation());
    view.select(TranslationSelection::Original);
    assert!(!view.uses_translation());
    view.select(TranslationSelection::LatestCompatible);
    assert!(view.uses_translation());
    view.select(TranslationSelection::LocalArchive(PathBuf::from(
        "/tmp/UNBURGER.zip",
    )));
    assert_eq!(view.local_archive, Some(PathBuf::from("/tmp/UNBURGER.zip")));
    assert_eq!(
        view.selection.to_choice(),
        launcher_unburger::TranslationChoice::LocalArchive(PathBuf::from("/tmp/UNBURGER.zip"))
    );
    view.select_release("V0.9.4");
    assert_eq!(
        view.selection.to_choice(),
        launcher_unburger::TranslationChoice::Release("V0.9.4".into())
    );
}

#[test]
fn release_sizes_are_human_readable() {
    assert_eq!(format_size(512), "512 B");
    assert_eq!(format_size(1536), "1.5 KiB");
    assert_eq!(format_size(3 * 1024 * 1024), "3.00 MiB");
}

#[test]
fn config_view_is_a_read_only_parse() {
    let view = ConfigView::from_text(
        "/game/nxrt.ini",
        "# comment\n[system]\nlanguage = Japanese\n[xc2]\nfps=120\n",
    );
    assert_eq!(view.entries.len(), 2);
    assert_eq!(view.get("system", "language"), Some("Japanese"));
    assert_eq!(view.get("xc2", "fps"), Some("120"));
    assert_eq!(view.section("xc2").count(), 1);
    assert!(view.error.is_none());
}

#[test]
fn diagnostics_use_the_core_layout() {
    let view = diagnostics_view(&layout(), 42);
    assert_eq!(view.play_log, PathBuf::from("/game/work/logs/play-42.log"));
    assert_eq!(
        view.play_stderr,
        PathBuf::from("/game/work/logs/play-42.err.txt")
    );
    assert_eq!(view.setup_log, PathBuf::from("/game/work/setup.log"));
    assert_eq!(view.mods_path, PathBuf::from("/game/mods"));
    assert_eq!(view.voice_path, PathBuf::from("/game/voice_subtitles"));
}

#[test]
fn diagnostics_report_the_selected_title_required_version() {
    let storage = layout();
    let xb2 = diagnostics_view_with_sources(
        &storage,
        42,
        &DiagnosticsSources {
            game: GameKind::Xc2,
            ..Default::default()
        },
    );
    let xb3 = diagnostics_view_with_sources(
        &storage,
        42,
        &DiagnosticsSources {
            game: GameKind::Xc3,
            ..Default::default()
        },
    );
    assert_eq!(xb2.report.versions.game, "3.0.1");
    assert_eq!(xb3.report.versions.game, "3.0.0");
}

#[test]
fn about_facts_match_the_packaged_shell() {
    let facts = launcher_gui::model::about_facts();
    assert_eq!(
        facts.version,
        launcher_core::version::LAUNCHER_PRODUCT_VERSION
    );
    assert_eq!(facts.license, "GPL-3.0-or-later");
    assert!(facts.renderer.contains("tiny-skia") || facts.renderer.contains("wgpu"));
    assert_eq!(
        facts.upstream,
        format!("v{CURRENT_NATIVE_LINK_UPSTREAM_VERSION}")
    );
    assert!(facts.repository.starts_with("https://"));
    assert!(facts.credits.contains("Rust"));
    assert!(facts.legal.contains("licences"));
}

#[test]
fn diagnostics_log_tail_is_read_only_and_filters_without_touching_files() {
    let root = voice_temp("diag-log");
    let logs = root.join("work/logs");
    std::fs::create_dir_all(&logs).unwrap();
    let play = logs.join("play-1.log");
    std::fs::write(
        &play,
        "info starting\nERROR vulkan device lost\nwarning slow frame\n",
    )
    .unwrap();
    let before = std::fs::metadata(&play).unwrap().len();
    let storage = StorageLayout::proton_package(&root, root.join("prefix"));
    let mut view = diagnostics_view(&storage, 1);
    assert!(!view.report.sections.is_empty());
    assert!(view.log.lines.iter().any(|line| line.contains("vulkan")));

    view.log_level = LogLevelChoice::Error;
    view.refresh_log();
    assert_eq!(view.log.lines, vec!["ERROR vulkan device lost"]);
    view.log_level = LogLevelChoice::All;
    view.log_query = "SLOW".into();
    view.refresh_log();
    assert_eq!(view.log.lines, vec!["warning slow frame"]);
    assert_eq!(std::fs::metadata(&play).unwrap().len(), before);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn all_pages_expose_actions_and_mutations_are_disabled_with_reasons() {
    let mut enabled = Vec::new();
    for tab in Tab::ALL {
        let actions = page_actions(tab);
        assert!(!actions.is_empty(), "{} has no action list", tab.label());
        for action in actions {
            if action.is_enabled() {
                enabled.push(action.id);
            } else {
                assert!(
                    action
                        .reason()
                        .is_some_and(|reason| !reason.trim().is_empty()),
                    "{} must explain why it is disabled",
                    action.id
                );
            }
        }
    }
    assert_eq!(
        enabled,
        [
            "play.refresh_preview",
            "play.refresh_preview",
            "play.open_run_folder",
            "play.open_mods_folder",
            "play.open_save_folder",
            "play.import_saves",
            "play.add_to_steam",
            "play.open_voice_dir",
            "play.open_log",
            "play.record_report",
            "setup.validate_dump",
            "setup.pick_nup",
            "setup.use_files",
            "settings.save",
            "downloads.manifest",
            "downloads.dlss",
            "downloads.fsr",
            "downloads.install_dlss",
            "downloads.ngx",
            "downloads.ngx_sdk",
            "downloads.cancel",
            "downloads.upscaler_files_check",
            "settings.save",
            "settings.save",
            "settings.save",
            "character.save",
            "character.reset_all",
            "character.refresh",
            "voice.refresh",
            "voice.import_file",
            "mods.refresh",
            "mods.import_file",
            "mods.import_folder",
            "mods.view_log",
            "mods.rebuild_now",
            "mods.apply_recompile",
            "mods.deploy_runtime_dlls",
            "mods.safe_mode_play",
            "updates.launcher_check",
            "updates.launcher_install",
            "updates.launcher_cancel",
            "updates.launcher_rollback",
            "about.copy_repo",
            "about.open_reports_dir",
            "settings.save",
            "locale.refresh",
        ]
    );
}

#[test]
fn play_actions_are_grouped_by_task_and_include_the_save_folder() {
    let actions = page_actions(Tab::Play);
    let save = actions
        .iter()
        .find(|action| action.id == "play.open_save_folder")
        .expect("Play must expose Open save folder");
    assert_eq!(save.label, "Open save folder");
    assert!(save.is_enabled());

    let groups = action_groups(Tab::Play, actions);
    let ids: Vec<&str> = groups.iter().map(|group| group.id).collect();
    assert_eq!(ids, ["game", "folders", "utilities", "diagnostics"]);
    let folders: Vec<&str> = groups[1].actions.iter().map(|action| action.id).collect();
    assert_eq!(
        folders,
        [
            "play.open_run_folder",
            "play.open_mods_folder",
            "play.open_save_folder",
            "play.open_voice_dir"
        ]
    );
    assert_eq!(groups[0].title, "Game");
    assert!(groups[0]
        .actions
        .iter()
        .any(|action| action.id == "play.launch"));

    // Every other page keeps the same component language through a single group.
    for tab in Tab::ALL.into_iter().filter(|tab| *tab != Tab::Play) {
        let grouped = action_groups(tab, page_actions(tab));
        assert_eq!(
            grouped.len(),
            1,
            "{} should render one action group",
            tab.label()
        );
        assert_eq!(grouped[0].title, "Actions");
    }
}

#[test]
fn play_card_order_keeps_the_session_card_off_play_and_files_last() {
    use PlayCard::{
        AdvancedBackend, AdvancedToggle, ExecutionBackend, Files, LaunchRequest, PlanNote,
        PlanPreview, Play,
    };
    assert_eq!(
        play_card_order(false),
        vec![Play, ExecutionBackend, AdvancedToggle, PlanNote, Files]
    );
    assert_eq!(
        play_card_order(true),
        vec![
            Play,
            ExecutionBackend,
            AdvancedBackend,
            PlanPreview,
            LaunchRequest,
            AdvancedToggle,
            PlanNote,
            Files,
        ]
    );
    for advanced_open in [false, true] {
        let cards = play_card_order(advanced_open);
        assert_eq!(cards.first(), Some(&Play), "Play is the first section");
        assert_eq!(
            cards.last(),
            Some(&Files),
            "the files, saves and reports card is always final"
        );
    }
}

#[test]
fn headless_app_reports_missing_backend_and_translation() {
    let root = PathBuf::from("/tmp/xc2-gui-test-headless-does-not-exist");
    let app = App::new(GuiServices::headless(root.clone()));
    assert!(!app.backend.is_available());
    assert!(app
        .backend
        .selection_error
        .as_deref()
        .unwrap_or("")
        .contains("No execution backend"));
    assert!(app.translation.model.is_none());
    assert!(!app.translation_step_present());
    assert!(
        !root.exists(),
        "constructing the shell must not create files"
    );
}

#[test]
fn compatibility_page_shows_the_effective_per_install_prefix() {
    use launcher_core::backend::selection::{CompatKind, CompatSelection};
    let prefix = PathBuf::from("/games/XC2/compatdata/pfx");
    let compat = CompatSelection {
        kind: CompatKind::Managed,
        words: vec!["/usr/bin/umu-run".into()],
        env: BTreeMap::new(),
        details: vec!["managed GE-Proton: GE-Proton11-17".into()],
        proton_dir: Some(PathBuf::from("/data/proton/runners/GE-Proton11-17")),
        umu_run: Some(PathBuf::from("/usr/bin/umu-run")),
        wine_prefix: prefix.clone(),
        compat_data_path: PathBuf::from("/games/XC2/compatdata"),
        install_root: PathBuf::from("/games/XC2"),
        custom_prefix: None,
        version: "GE-Proton11-17".into(),
    };
    let rows = launcher_gui::model::compat_display_rows(Some(&compat));
    let map: BTreeMap<_, _> = rows.into_iter().collect();
    assert_eq!(map.get("backend").map(String::as_str), Some("managed"));
    assert_eq!(
        map.get("version").map(String::as_str),
        Some("GE-Proton11-17")
    );
    assert_eq!(
        map.get("WINEPREFIX").map(String::as_str),
        Some(prefix.to_string_lossy().as_ref())
    );
    assert_eq!(
        map.get("STEAM_COMPAT_DATA_PATH").map(String::as_str),
        Some("/games/XC2/compatdata")
    );
}

#[test]
fn navigation_theme_and_scale_messages_are_pure() {
    let root = PathBuf::from("/tmp/xc2-gui-test-navigation-does-not-exist");
    let mut app = App::new(GuiServices::headless(root.clone()));
    assert_eq!(app.tab, Tab::Overview);

    let _ = update(&mut app, Message::TabSelected(Tab::Mods));
    assert_eq!(app.tab, Tab::Mods);
    let _ = update(&mut app, Message::NextTab);
    assert_eq!(app.tab, Tab::Compatibility);
    let _ = update(&mut app, Message::PreviousTab);
    assert_eq!(app.tab, Tab::Mods);

    let _ = update(&mut app, Message::ThemeSelected(ThemeChoice::Dark));
    assert_eq!(
        app.prefs.resolve(true),
        app.prefs.resolve(false),
        "an explicit theme ignores the system tone"
    );
    assert_eq!(app.prefs.resolve(false), ResolvedTheme::Dark);

    let _ = update(&mut app, Message::ScaleUp);
    assert_eq!(app.prefs.percent(), 105);
    let _ = update(&mut app, Message::ScaleReset);
    assert_eq!(app.prefs.percent(), 100);
    assert!(!root.exists(), "update handlers must not create files");
}

#[test]
fn appearance_theme_and_motion_choices_are_view_state_only() {
    let root = PathBuf::from("/tmp/xc2-gui-test-appearance-does-not-exist");
    let mut app = App::new(GuiServices::headless(root.clone()));
    assert_eq!(app.prefs.game_theme, GameThemeChoice::Auto);
    assert_eq!(app.prefs.motion, MotionChoice::Full);
    assert_eq!(app.game_theme(), GameTheme::Xb2);
    let xb2_accent = app.tokens().palette.accent;

    let _ = update(&mut app, Message::GameThemeSelected(GameThemeChoice::Xb3));
    assert_eq!(app.game_theme(), GameTheme::Xb3);
    assert_ne!(app.tokens().palette.accent, xb2_accent);

    let _ = update(&mut app, Message::MotionSelected(MotionChoice::Reduced));
    assert_eq!(app.prefs.motion, MotionChoice::Reduced);
    assert_eq!(app.pulse(), 0.5, "reduced motion holds a settled pulse");

    let _ = update(&mut app, Message::MotionSelected(MotionChoice::Full));
    assert_eq!(app.prefs.motion, MotionChoice::Full);

    let _ = update(&mut app, Message::ThemeSelected(ThemeChoice::Light));
    assert_eq!(app.prefs.theme, ThemeChoice::Light);
    assert!(!app.is_dark());
    assert!(!root.exists(), "appearance changes must not create files");

    // A composition root built for XBX resolves the XBX skin without changing any preference.
    let mut xcx_services = GuiServices::headless(root.clone());
    xcx_services.selected_game = GameKind::Xcx;
    let xcx_app = App::new(xcx_services);
    assert_eq!(xcx_app.game_theme(), GameTheme::Xcx);
    assert_eq!(xcx_app.tokens().game.id, "xcx");
    assert_ne!(xcx_app.tokens().palette.accent, xb2_accent);
    assert_eq!(xcx_app.prefs.game_theme, GameThemeChoice::Auto);
    assert!(
        !root.exists(),
        "resolving a game skin must not create files"
    );
}

#[test]
fn selecting_a_translation_inserts_the_checklist_step() {
    let root = PathBuf::from("/tmp/xc2-gui-test-translation-does-not-exist");
    let mut services = GuiServices::headless(root.clone());
    services.translation = translation_view();
    let mut app = App::new(services);
    // The UNBURGER Re-translation Mod is the default, so the translation step starts present.
    assert!(app.translation_step_present());

    let _ = update(
        &mut app,
        Message::TranslationSelected(TranslationSelection::Original),
    );
    assert!(!app.translation_step_present());

    let _ = update(
        &mut app,
        Message::TranslationSelected(TranslationSelection::LatestCompatible),
    );
    assert!(app.translation_step_present());
    let translation = app
        .setup_steps
        .iter()
        .find(|step| step.id == "translation")
        .unwrap();
    assert_eq!(
        app.setup_steps
            .iter()
            .position(|step| step.id == "translation"),
        Some(2)
    );
    assert_eq!(translation.requires, vec!["ingest"]);
    assert!(!root.exists());
}

#[test]
fn unburger_selection_enables_voice_and_japanese_automatically() {
    let root = voice_temp("auto-defaults");
    let mut services = GuiServices::headless(root.clone());
    services.translation = translation_view();
    services.install_root_explicit = true;
    let mut app = App::new(services);
    // App::new already applied the UNBURGER defaults; selecting it again is the explicit action
    // this test guards and must keep the voice pack and Japanese slot enabled.
    assert_eq!(
        app.translation.selection,
        TranslationSelection::LatestCompatible
    );

    let _ = update(
        &mut app,
        Message::TranslationSelected(TranslationSelection::LatestCompatible),
    );
    assert!(app.translation.uses_translation());
    assert!(app.voice.status.settings.subtitles, "voice defaults on");
    assert_eq!(app.voice.status.active_language, "unburger_en");
    assert_eq!(app.request.language.as_deref(), Some("Japanese"));
    assert_eq!(app.settings.draft("settings.game_lang"), "Japanese");
    assert!(app.voice_auto_from_translation);
    assert!(root.join("nxrt.ini").is_file());
    let ini = std::fs::read_to_string(root.join("nxrt.ini")).unwrap();
    assert!(ini.contains("voice_lang"));
    assert!(ini.contains("unburger_en"));
    assert!(ini.contains("Japanese"));

    let summary = app.setup_summary_lines().join("\n");
    assert!(summary.contains("UNBURGER Re-translation Mod"));
    assert!(summary.contains("UNBURGER English Voice Subtitles"));
    assert!(summary.contains("Japanese"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn unchecking_voice_does_not_disable_the_retranslation_mod() {
    let root = voice_temp("voice-deselect");
    let mut services = GuiServices::headless(root.clone());
    services.translation = translation_view();
    let mut app = App::new(services);
    app.install_root_explicit = true;
    let _ = update(
        &mut app,
        Message::TranslationSelected(TranslationSelection::LatestCompatible),
    );
    assert!(app.voice.status.settings.subtitles);

    let _ = update(&mut app, Message::VoiceToggle(false));
    assert!(!app.voice.status.settings.subtitles);
    assert!(app.voice_explicit_off);
    assert!(
        app.translation.uses_translation(),
        "unchecking voice must not clear the mod selection"
    );
    assert_eq!(app.request.language.as_deref(), Some("Japanese"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn voice_can_be_enabled_with_the_original_game() {
    let root = voice_temp("voice-without-mod");
    let mut services = GuiServices::headless(root.clone());
    services.translation = translation_view();
    let mut app = App::new(services);
    app.install_root_explicit = true;

    // Explicitly leave the default Re-translation Mod, then enable voice on its own.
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

#[test]
fn setup_summary_names_every_choice_in_order() {
    let root = voice_temp("summary");
    let mut services = GuiServices::headless(root.clone());
    services.translation = translation_view();
    let mut app = App::new(services);
    app.setup_inputs.nup = Some(PathBuf::from("/games/game.nup"));
    let lines = app.setup_summary_lines();
    assert_eq!(lines.len(), 9, "{lines:?}");
    assert!(lines[0].contains("game.nup"));
    assert!(lines[1].starts_with("Game:"));
    assert!(
        lines[2].contains("x86_64-pc-windows-gnu"),
        "the summary names the selected compile target: {lines:?}"
    );
    assert!(lines[3].starts_with("Link:"));
    assert!(
        lines[4].contains("UNBURGER Re-translation Mod"),
        "the default selection is the Re-translation Mod: {lines:?}"
    );
    assert!(lines[5].contains("Voice subtitles"));
    assert!(lines[6].contains("Game language"));
    assert!(lines[7].contains("Proton"));
    assert!(lines[8].contains("IPS-patched before Lift"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn production_build_defaults_to_the_wgpu_renderer() {
    // The About string is conditional on the `wgpu` feature at compile time.
    assert!(launcher_gui::model::about_facts().renderer.contains("wgpu"));
}

#[test]
fn sidebar_reserves_a_scrollbar_gutter_and_the_window_starts_wide() {
    // The embedded scrollbar reserves width + 2*margin + spacing inside the viewport, so nav rows
    // and their Ctrl+N labels never render under it.
    const {
        assert!(SIDEBAR_SCROLLBAR_RESERVED >= SIDEBAR_SCROLLBAR_WIDTH);
        assert!(SIDEBAR_SCROLLBAR_GAP > 0.0);
        assert!(SIDEBAR_PADDING >= SIDEBAR_SCROLLBAR_WIDTH);
    }
    let content_width = SIDEBAR_WIDTH - SIDEBAR_PADDING * 2.0 - SIDEBAR_SCROLLBAR_RESERVED;
    assert!(
        content_width >= 180.0,
        "nav rows need a readable clickable width: {content_width}"
    );
    assert_eq!(
        SIDEBAR_SCROLLBAR_MARGIN * 2.0 + SIDEBAR_SCROLLBAR_WIDTH + SIDEBAR_SCROLLBAR_GAP,
        SIDEBAR_SCROLLBAR_RESERVED
    );

    let default = launcher_gui::app::default_window_size();
    let minimum = launcher_gui::app::minimum_window_size();
    assert!(default.width >= 1280.0, "{}", default.width);
    assert!(default.height >= 800.0, "{}", default.height);
    assert!(default.width > minimum.width);
    assert!(default.height > minimum.height);
    assert!(minimum.width >= 1024.0, "{}", minimum.width);
    assert!(minimum.height >= 600.0, "{}", minimum.height);
    // Sidebar + page padding + a readable content column must fit the minimum window.
    assert!(minimum.width >= SIDEBAR_WIDTH + 48.0 + 700.0);
}

#[test]
fn setup_starts_in_standard_installation_mode() {
    let root = voice_temp("standard-mode");
    let app = App::new(GuiServices::headless(root.clone()));
    assert_eq!(app.setup_mode, SetupMode::Package);
    assert!(!app.setup_advanced_open);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn settings_search_message_updates_the_filter() {
    let root = voice_temp("settings-search");
    let mut app = App::new(GuiServices::headless(root.clone()));
    let _ = update(&mut app, Message::SettingsQueryChanged("fps".into()));
    assert_eq!(app.settings_query, "fps");
    let _ = update(&mut app, Message::SettingsQueryChanged(String::new()));
    assert!(app.settings_query.is_empty());
    assert!(setting_matches_query("settings.fps", "fps"));
    assert!(setting_matches_query("settings.fps", "frame rate"));
    assert!(setting_matches_query("settings.game_lang", "language"));
    assert!(!setting_matches_query("settings.fps", "gamma"));
    assert!(setting_matches_query("settings.fps", "  "));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn picked_paths_are_view_state_only() {
    let root = PathBuf::from("/tmp/xc2-gui-test-picker-does-not-exist");
    let mut app = App::new(GuiServices::headless(root.clone()));
    let _ = update(
        &mut app,
        Message::ExefsPicked(Some(PathBuf::from("/dump/exefs"))),
    );
    assert_eq!(app.setup_inputs.exefs, Some(PathBuf::from("/dump/exefs")));
    assert!(app
        .status
        .as_ref()
        .unwrap()
        .text
        .contains("no files were read or written"));
    assert!(!root.exists());
}

#[test]
fn theme_defaults_to_dark_and_ui_scale_is_clamped() {
    let mut prefs = UiPreferences::default();
    assert_eq!(prefs.theme, ThemeChoice::Dark);
    assert_eq!(prefs.resolve(true), ResolvedTheme::Dark);
    assert_eq!(prefs.resolve(false), ResolvedTheme::Dark);
    prefs.theme = ThemeChoice::System;
    assert_eq!(prefs.resolve(false), ResolvedTheme::Light);
    prefs.set_scale(99.0);
    assert_eq!(prefs.scale, UiPreferences::MAX_SCALE);
    assert_eq!(prefs.percent(), 150);
}

#[test]
fn adapter_pin_is_displayed_without_contacting_the_network() {
    assert_eq!(CURRENT_NATIVE_LINK_UPSTREAM_VERSION, "0.4.0");
    assert_eq!(
        SUPPORTED_ADAPTERS[0].upstream_version,
        CURRENT_NATIVE_LINK_UPSTREAM_VERSION
    );
    assert_eq!(
        launcher_gui::model::about_facts().upstream,
        format!("v{CURRENT_NATIVE_LINK_UPSTREAM_VERSION}")
    );
    assert_eq!(TARGET_GAME_VERSION, "3.0.1");
}

#[test]
fn proton_view_reads_the_manifest_and_never_claims_to_download() {
    let root = PathBuf::from(format!("/tmp/xc2-gui-proton-view-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let xdg = XdgRoots::resolve(
        &root,
        Some(&root.join("config")),
        Some(&root.join("data")),
        Some(&root.join("cache")),
        Some(&root.join("state")),
    );
    let paths = ProtonPaths::new(xdg);
    let manifest = ProtonManifest {
        active: Some("GE-Proton9-25".into()),
        previous: Some("GE-Proton9-9".into()),
        updated_at: "2026-01-01T00:00:00Z".into(),
        versions: vec![
            ManagedVersion {
                version: "GE-Proton9-9".into(),
                folder: "GE-Proton9-9".into(),
                url: "https://example.invalid/GE-Proton9-9.tar.gz".into(),
                sha512: "a".repeat(128),
                installed_at: "2026-01-01T00:00:00Z".into(),
                source: "github:GloriousEggroll/proton-ge-custom".into(),
                size: 10,
                archive_name: "GE-Proton9-9.tar.gz".into(),
                release_notes: None,
            },
            ManagedVersion {
                version: "GE-Proton9-25".into(),
                folder: "GE-Proton9-25".into(),
                url: "https://example.invalid/GE-Proton9-25.tar.gz".into(),
                sha512: "b".repeat(128),
                installed_at: "2026-02-01T00:00:00Z".into(),
                source: "github:GloriousEggroll/proton-ge-custom".into(),
                size: 20,
                archive_name: "GE-Proton9-25.tar.gz".into(),
                release_notes: Some("fixture".into()),
            },
        ],
        ..Default::default()
    };
    ProtonManager::new(paths.clone())
        .save_manifest(&manifest)
        .unwrap();
    let snapshot = include_str!("../../launcher-core/tests/data/proton-releases.json");
    let view = ProtonManagerView::load(&paths, UpdateMode::Notify, Some(snapshot), false);
    assert_eq!(view.active.as_deref(), Some("GE-Proton9-25"));
    assert_eq!(view.previous.as_deref(), Some("GE-Proton9-9"));
    assert_eq!(view.versions.len(), 2);
    assert_eq!(view.versions[0].version, "GE-Proton9-25");
    assert!(view.versions[0].active);
    assert!(view.versions[1].previous);
    assert_eq!(view.available_version.as_deref(), Some("GE-Proton10-1"));
    assert_eq!(view.release_count, 6);
    assert_eq!(
        view.decision,
        UpdateDecision::Notify {
            available: "GE-Proton10-1".into()
        }
    );
    assert!(view.active_runner().is_some());
    assert!(view.errors.is_empty());
    assert!(view.policy_summary().contains("GE-Proton10-1"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn proton_view_blocks_automatic_updates_while_a_game_runs() {
    let root = PathBuf::from(format!("/tmp/xc2-gui-proton-policy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let xdg = XdgRoots::resolve(
        &root,
        Some(&root.join("config")),
        Some(&root.join("data")),
        Some(&root.join("cache")),
        Some(&root.join("state")),
    );
    let paths = ProtonPaths::new(xdg);
    let snapshot = include_str!("../../launcher-core/tests/data/proton-releases.json");
    let view = ProtonManagerView::load(&paths, UpdateMode::Automatic, Some(snapshot), true);
    assert_eq!(
        view.decision,
        UpdateDecision::BlockedByGame {
            available: "GE-Proton10-1".into()
        }
    );
    assert!(view.policy_summary().contains("blocked"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn setup_start_without_an_explicit_install_root_is_refused() {
    let root = PathBuf::from("/tmp/xc2-gui-test-consent-does-not-exist");
    let mut app = App::new(GuiServices::headless(root.clone()));
    assert!(!app.install_root_explicit);
    let _ = update(&mut app, Message::SetupStart);
    assert!(app.setup_session.is_none());
    let status = app.status.expect("a refusal status");
    assert_eq!(status.level, StatusLevel::Error);
    assert!(status
        .text
        .contains("Choose an installation folder before starting Setup"));
    assert!(status.text.contains("explicitly chosen install root"));
    assert!(!root.exists(), "the refusal must not create the root");
}

#[test]
fn setup_start_without_game_inputs_is_refused_after_consent() {
    let root = PathBuf::from("/tmp/xc2-gui-test-inputs-does-not-exist");
    let mut services = GuiServices::headless(root.clone());
    services.install_root_explicit = true;
    let mut app = App::new(services);
    let _ = update(&mut app, Message::SetupStart);
    assert!(app.setup_session.is_none());
    let status = app.status.expect("a refusal status");
    assert_eq!(status.level, StatusLevel::Error);
    assert!(status.text.contains("before starting Setup"));
    assert!(!root.exists(), "the refusal must not create the root");
}

#[test]
fn pause_and_cancel_without_a_run_report_no_active_run() {
    let root = PathBuf::from("/tmp/xc2-gui-test-stop-does-not-exist");
    let mut app = App::new(GuiServices::headless(root.clone()));
    for message in [Message::SetupPause, Message::SetupCancel] {
        let _ = update(&mut app, message);
        let status = app.status.as_ref().expect("a status");
        assert_eq!(status.level, StatusLevel::Info);
        assert!(status.text.contains("No Setup run is active"));
    }
    assert!(!root.exists());
}

#[test]
fn existing_install_view_is_read_only_and_absent_for_a_missing_root() {
    let root = PathBuf::from("/tmp/xc2-gui-test-import-does-not-exist");
    let view = existing_install_view(
        &root,
        false,
        launcher_core::runtime::BuildTarget::WindowsGnu,
        launcher_core::game::GameKind::Xc2,
    );
    assert!(!view.available);
    assert!(!view.importable_without_rebuild);
    assert!(view
        .lines
        .iter()
        .any(|line| line.contains("normal Setup run")));
    assert!(!root.exists());
}

#[test]
fn translation_hook_is_send_and_sync_for_the_setup_worker() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<UnburgerSetupHook>();
}

#[test]
fn settings_save_refuses_without_an_explicit_install_root() {
    let root = PathBuf::from("/tmp/xc2-gui-test-settings-no-consent");
    let _ = std::fs::remove_dir_all(&root);
    let mut app = App::new(GuiServices::headless(root.clone()));
    let _ = update(
        &mut app,
        Message::SettingChanged("config.jobs".into(), "4".into()),
    );
    assert!(app.settings.is_dirty());
    let _ = update(&mut app, Message::SettingsSave);
    assert_eq!(app.status.as_ref().unwrap().level, StatusLevel::Error);
    assert!(app.settings.error.is_some());
    assert!(!root.exists(), "a refused save must not create anything");
}

#[test]
fn settings_drafts_can_be_discarded_and_reloaded() {
    let root = PathBuf::from("/tmp/xc2-gui-test-settings-discard");
    let _ = std::fs::remove_dir_all(&root);
    let mut app = App::new(GuiServices::headless(root.clone()));
    let _ = update(
        &mut app,
        Message::SettingChanged("settings.fps".into(), "120".into()),
    );
    assert_eq!(app.settings.draft("settings.fps"), "120");
    assert!(app.settings.is_dirty());
    let _ = update(&mut app, Message::SettingsReset);
    assert!(!app.settings.is_dirty());
    assert_eq!(app.settings.draft("settings.fps"), "60");
}

#[test]
fn settings_save_writes_only_after_consent_and_keeps_unknown_json_keys() {
    let root = PathBuf::from("/tmp/xc2-gui-test-settings-save");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("launcher.json"),
        "{\n  \"keep\": \"me\",\n  \"jobs\": 1\n}\n",
    )
    .unwrap();
    let mut app = App::new(GuiServices::headless(root.clone()));
    app.install_root_explicit = true;
    let _ = update(
        &mut app,
        Message::SettingChanged("config.jobs".into(), "6".into()),
    );
    let _ = update(&mut app, Message::SettingsSave);
    assert_eq!(app.status.as_ref().unwrap().level, StatusLevel::Info);
    let value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("launcher.json")).unwrap())
            .unwrap();
    assert_eq!(value["jobs"], 6);
    assert_eq!(value["keep"], "me");
    assert!(!app.settings.is_dirty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn settings_save_reports_the_validation_reason_and_writes_nothing() {
    let root = PathBuf::from("/tmp/xc2-gui-test-settings-invalid");
    let _ = std::fs::remove_dir_all(&root);
    let mut app = App::new(GuiServices::headless(root.clone()));
    app.install_root_explicit = true;
    let _ = update(
        &mut app,
        Message::SettingChanged("config.jobs".into(), "999".into()),
    );
    let _ = update(&mut app, Message::SettingsSave);
    assert_eq!(app.status.as_ref().unwrap().level, StatusLevel::Error);
    let error = app.settings.error.as_deref().unwrap();
    assert!(error.contains("maximum 256"), "{error}");
    assert!(!root.join("launcher.json").exists());
    assert!(app.settings.is_dirty());
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------------------------
// Voice Subtitles page
// ---------------------------------------------------------------------------------------------

static VOICE_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

fn voice_temp(tag: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "xc2-gui-voice-{tag}-{}-{}",
        std::process::id(),
        VOICE_TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

fn write_voice_fixture(root: &Path, stem: &str, body: &str) {
    let directory = root.join("voice_subtitles");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join(format!("{stem}.json")), body).unwrap();
}

#[test]
fn voice_page_lists_pack_metadata_and_reads_the_active_language() {
    let root = voice_temp("metadata");
    write_voice_fixture(
        &root,
        "sample",
        r#"{"meta":{"display_name":"Sample Pack","language":"en"},
            "speakers":{"1":{"name":"Rex"}},
            "cues":{"voice_1_Play":{"speaker_id":1,"text_full":"one"},
                    "voice_2_Play":{"speaker_id":1,"text_full":"two"}}}"#,
    );
    std::fs::write(
        root.join("nxrt.ini"),
        "[xc2]\nvoice_lang = sample\nvoice_subtitles = 1\nvoice_density = balanced\n",
    )
    .unwrap();
    let layout = StorageLayout::proton_package(&root, root.join("prefix"));
    let page = VoicePage::from_layout(&layout);

    assert_eq!(page.total(), 1);
    assert_eq!(page.active_label(), "Sample Pack");
    assert_eq!(page.status.active_language, "sample");
    assert!(page.status.settings.subtitles);
    assert_eq!(page.status.settings.density.as_str(), "balanced");
    let pack = &page.status.packs[0];
    assert_eq!(pack.cues, 2);
    assert_eq!(pack.speakers, 1);
    assert!(pack.active);
    assert!(page.summary().contains("1 pack(s)"));
    assert!(pack.summary().contains("2 cue(s)"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn voice_language_options_include_the_base_labels_and_every_installed_stem() {
    let root = voice_temp("options");
    write_voice_fixture(
        &root,
        "unburger_en",
        r#"{"cues":{"voice_1_Play":{"speaker_id":1,"text_full":"x"}}}"#,
    );
    std::fs::write(root.join("nxrt.ini"), "[xc2]\nvoice_lang = custom_fr\n").unwrap();
    let layout = StorageLayout::proton_package(&root, root.join("prefix"));
    let page = VoicePage::from_layout(&layout);
    let options = page.language_options();

    for expected in ["zh_hans", "zh_hant", "en", "ja", "unburger_en", "custom_fr"] {
        assert!(
            options.iter().any(|value| value == expected),
            "{expected}: {options:?}"
        );
    }
    assert_eq!(page.active_label(), "custom_fr");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn voice_page_load_is_read_only_for_a_missing_install() {
    let root = voice_temp("read-only");
    let layout = StorageLayout::proton_package(&root, root.join("prefix"));
    let page = VoicePage::from_layout(&layout);
    assert_eq!(page.total(), 0);
    assert!(!root.join("voice_subtitles").exists());
    assert!(!root.join("nxrt.ini").exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn voice_import_refuses_without_an_explicit_install_root() {
    let root = voice_temp("consent");
    let source = root.join("pack.json");
    std::fs::write(
        &source,
        r#"{"cues":{"voice_1_Play":{"speaker_id":1,"text_full":"x"}}}"#,
    )
    .unwrap();
    let mut app = App::new(GuiServices::headless(root.clone()));
    let _ = update(&mut app, Message::VoicePackPicked(Some(source)));
    assert_eq!(app.status.as_ref().unwrap().level, StatusLevel::Error);
    assert!(app.voice.error.is_some());
    assert!(!root.join("voice_subtitles/pack.json").exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn voice_import_and_delete_work_with_consent_and_confirmation() {
    let root = voice_temp("mutate");
    let source = root.join("pack.json");
    std::fs::write(
        &source,
        r#"{"meta":{"display_name":"Pack"},"cues":{"voice_1_Play":{"speaker_id":1,"text_full":"x"}}}"#,
    )
    .unwrap();
    let mut app = App::new(GuiServices::headless(root.clone()));
    app.install_root_explicit = true;

    let _ = update(&mut app, Message::VoicePackPicked(Some(source)));
    assert!(root.join("voice_subtitles/pack.json").is_file());
    assert_eq!(app.voice.total(), 1);

    let _ = update(&mut app, Message::VoiceDeleteRequest("pack".into()));
    assert!(root.join("voice_subtitles/pack.json").is_file());
    let _ = update(&mut app, Message::VoiceDeleteCancel);
    assert!(root.join("voice_subtitles/pack.json").is_file());

    let _ = update(&mut app, Message::VoiceDeleteRequest("pack".into()));
    let _ = update(&mut app, Message::VoiceDeleteConfirm);
    assert!(!root.join("voice_subtitles/pack.json").exists());
    assert_eq!(app.voice.total(), 0);
    let _ = std::fs::remove_dir_all(&root);
}

fn play_fixture(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "xc2-play-view-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn play_is_enabled_only_with_backend_executable_and_consent() {
    let root = play_fixture("enable");
    let exe = root.join("xc2_boot.exe");
    std::fs::write(&exe, b"MZ").unwrap();

    let ready = PlayAvailability::evaluate(true, None, &exe, "xc2_boot.exe", true, false, None);
    assert!(ready.enabled);
    assert!(ready.reason.is_none());
    let actions = page_actions_with(Tab::Play, &ready);
    assert!(actions
        .iter()
        .find(|action| action.id == "play.launch")
        .is_some_and(|action| action.is_enabled()));

    let no_backend = PlayAvailability::evaluate(
        false,
        Some("runner missing"),
        &exe,
        "xc2_boot.exe",
        true,
        false,
        None,
    );
    assert!(!no_backend.enabled);
    assert!(no_backend
        .reason
        .as_deref()
        .unwrap()
        .contains("runner missing"));

    let missing_exe = PlayAvailability::evaluate(
        true,
        None,
        &root.join("missing.exe"),
        "xc2_boot.exe",
        true,
        false,
        None,
    );
    assert!(!missing_exe.enabled);
    assert!(missing_exe
        .reason
        .as_deref()
        .unwrap()
        .contains("xc2_boot.exe"));

    let no_consent =
        PlayAvailability::evaluate(true, None, &exe, "xc2_boot.exe", false, false, None);
    assert!(!no_consent.enabled);
    assert_eq!(no_consent.reason.as_deref(), Some(PLAY_CONSENT_REASON));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn running_play_offers_stop_and_disables_a_second_launch() {
    let root = play_fixture("running");
    let exe = root.join("xc2_boot.exe");
    std::fs::write(&exe, b"MZ").unwrap();
    let running =
        PlayAvailability::evaluate(true, None, &exe, "xc2_boot.exe", true, true, Some(4242));
    let actions = page_actions_with(Tab::Play, &running);
    let stop = actions
        .iter()
        .find(|action| action.id == "play.cancel")
        .expect("a running session must expose Stop");
    assert!(stop.is_enabled());
    let launch = actions
        .iter()
        .find(|action| action.id == "play.launch")
        .expect("launch stays visible");
    assert!(!launch.is_enabled());
    assert!(launch.reason().unwrap().contains("4242"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn headless_play_is_disabled_with_a_concrete_reason() {
    let root = play_fixture("headless");
    let app = App::new(GuiServices::headless(root.clone()));
    let availability = app.play_availability();
    assert!(!availability.enabled);
    assert!(!availability.running);
    assert!(availability
        .reason
        .as_deref()
        .unwrap()
        .to_lowercase()
        .contains("choose a game installation folder"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn play_start_without_consent_never_reaches_the_service() {
    let root = play_fixture("no-consent");
    let mut app = App::new(GuiServices::headless(root.clone()));
    app.install_root_explicit = false;
    let _ = update(&mut app, Message::PlayStart);
    assert!(app.play_session.is_none());
    assert!(app.play_snapshot.is_none());
    assert!(app
        .status
        .as_ref()
        .is_some_and(|status| status.level == StatusLevel::Error));
    let _ = std::fs::remove_dir_all(&root);
}

fn setup_fixture(tag: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("xc2-gui-setup-import-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn setup_availability_names_the_missing_prerequisite() {
    assert!(!SetupAvailability::evaluate(false, false, true, false, false).enabled);
    let setup_reason = SetupAvailability::evaluate(false, false, true, false, false)
        .reason
        .unwrap();
    assert!(
        setup_reason.contains("Choose an installation folder before starting Setup"),
        "{setup_reason}"
    );
    assert!(
        setup_reason.contains("explicitly chosen install root"),
        "{setup_reason}"
    );
    assert!(!SetupAvailability::evaluate(true, false, false, false, false).enabled);
    assert!(
        SetupAvailability::evaluate(true, false, false, false, false)
            .reason
            .unwrap()
            .contains("ExeFS")
    );
    assert!(!SetupAvailability::evaluate(true, true, true, false, false).enabled);
    assert!(SetupAvailability::evaluate(true, true, true, false, false)
        .reason
        .unwrap()
        .contains("already running"));
    assert!(SetupAvailability::evaluate(true, false, false, true, false).enabled);
    assert!(SetupAvailability::evaluate(true, false, false, false, true).enabled);
}

#[test]
fn live_setup_action_is_enabled_by_explicit_root_plus_dump_and_import_is_separate() {
    let root = setup_fixture("actions");
    let dump = root.join("dump");
    std::fs::create_dir_all(&dump).unwrap();
    let mut services = GuiServices::headless(root.clone());
    services.install_root_explicit = true;
    let mut app = App::new(services);
    app.setup_inputs.dump = Some(dump);
    let setup = app.setup_availability();
    let import = app.import_availability();
    assert!(setup.enabled);
    assert!(!import.enabled);
    let actions = page_actions_with_setup(Tab::Setup, &app.play_availability(), &setup, &import);
    let run = actions
        .iter()
        .find(|action| action.id == "setup.run")
        .unwrap();
    assert!(run.is_enabled(), "{:?}", run.state);
    let import_action = actions
        .iter()
        .find(|action| action.id == "setup.import")
        .unwrap();
    assert!(!import_action.is_enabled());
    assert!(import_action.reason().unwrap().contains("existing"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn synthetic_existing_install_import_skips_only_verified_steps() {
    let root = setup_fixture("existing");
    std::fs::create_dir_all(root.join("exefs")).unwrap();
    let mut nso = vec![0u8; 0x60];
    nso[..4].copy_from_slice(b"NSO0");
    std::fs::write(root.join("exefs").join("main"), &nso).unwrap();
    std::fs::create_dir_all(root.join("romfs")).unwrap();
    std::fs::write(root.join("xc2_boot.exe"), b"MZ fixture").unwrap();
    for module in [
        "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
    ] {
        let dir = root.join("build").join("lift").join(module);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("module_{module}.cpp")), b"//").unwrap();
    }
    std::fs::create_dir_all(root.join("build")).unwrap();
    std::fs::write(
        root.join("build").join("install-manifest.json"),
        br#"{"lift":{"main":"h"},"link":{"main":"h"}}"#,
    )
    .unwrap();
    for dir in ["mods", "voice_subtitles", "save"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    std::fs::write(root.join("nxrt.ini"), b"[xc2]\n").unwrap();
    std::fs::write(root.join("launch.env"), b"X=1\n").unwrap();

    let view = existing_install_view(
        &root,
        false,
        launcher_core::runtime::BuildTarget::WindowsGnu,
        launcher_core::game::GameKind::Xc2,
    );
    assert!(view.available);
    assert!(view.verified_steps.contains(&"ingest"));
    assert!(view.verified_steps.contains(&"lift"));
    assert!(view.verified_steps.contains(&"link"));
    assert!(!view.verified_steps.contains(&"doctor"));

    let mut services = GuiServices::headless(root.clone());
    services.install_root_explicit = true;
    let mut app = App::new(services);
    assert!(!app.import_accepted);
    assert!(app.import_availability().enabled);
    assert!(
        app.setup_availability().enabled,
        "a validated installation restores its own ExeFS/RomFS input; the import is not a precondition"
    );
    let _ = update(&mut app, Message::SetupImport);
    assert!(app.import_accepted);
    assert!(app.setup_availability().enabled);
    assert!(!app.import_availability().enabled);
    let status = app.status.expect("an import status");
    assert_eq!(status.level, StatusLevel::Info);
    assert!(status.text.contains("ingest"));
    assert!(status.text.contains("lift"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn import_without_consent_is_refused_and_changes_nothing() {
    let root = setup_fixture("no-consent");
    std::fs::write(root.join("xc2_boot.exe"), b"MZ fixture").unwrap();
    let mut app = App::new(GuiServices::headless(root.clone()));
    assert!(!app.install_root_explicit);
    assert!(!app.import_availability().enabled);
    let _ = update(&mut app, Message::SetupImport);
    assert!(!app.import_accepted);
    assert_eq!(app.status.unwrap().level, StatusLevel::Error);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn setup_import_page_action_is_enabled_only_for_an_existing_install() {
    let setup = SetupAvailability::evaluate(true, false, false, false, false);
    let import = ImportAvailability::evaluate(true, true, false, false);
    let actions = page_actions_with_setup(
        Tab::Setup,
        &PlayAvailability::unavailable(LAUNCH_REASON),
        &setup,
        &import,
    );
    let import_action = actions
        .iter()
        .find(|action| action.id == "setup.import")
        .unwrap();
    assert!(import_action.is_enabled());
    let run = actions
        .iter()
        .find(|action| action.id == "setup.run")
        .unwrap();
    assert!(!run.is_enabled());
    assert!(run.reason().unwrap().contains("ExeFS"));
}

#[test]
fn proton_download_controls_name_consent_offline_running_and_catalog_reasons() {
    // No explicit root: consent is the reason, even online.
    let consent = ProtonDownloadAvailability::evaluate(false, true, false, false, true, true);
    assert!(!consent.check.enabled);
    let proton_reason = consent.check.reason.as_deref().unwrap();
    assert!(
        proton_reason.contains("Choose a game installation before managing Proton"),
        "{proton_reason}"
    );
    assert!(
        proton_reason.contains("explicitly chosen install root"),
        "{proton_reason}"
    );
    assert!(!consent.install.enabled);

    // Offline: network is the reason once consent exists.
    let offline = ProtonDownloadAvailability::evaluate(true, false, false, false, true, true);
    assert!(!offline.check.enabled);
    assert!(offline
        .check
        .reason
        .as_deref()
        .unwrap()
        .contains("network access"));

    // A running worker disables the mutation but enables Cancel.
    let running = ProtonDownloadAvailability::evaluate(true, true, true, false, true, true);
    assert!(!running.check.enabled);
    assert!(!running.install.enabled);
    assert!(running.cancel.enabled);
    assert!(running
        .install
        .reason
        .as_deref()
        .unwrap()
        .contains("already running"));

    // A running game blocks install.
    let game = ProtonDownloadAvailability::evaluate(true, true, false, true, true, true);
    assert!(!game.install.enabled);
    assert!(game
        .install
        .reason
        .as_deref()
        .unwrap()
        .contains("game is running"));

    // Online with consent but no catalog: install needs a fetched, selected release.
    let no_catalog = ProtonDownloadAvailability::evaluate(true, true, false, false, false, false);
    assert!(no_catalog.check.enabled);
    assert!(!no_catalog.install.enabled);
    assert!(no_catalog
        .install
        .reason
        .as_deref()
        .unwrap()
        .contains("catalog"));

    let ready = ProtonDownloadAvailability::evaluate(true, true, false, false, true, true);
    assert!(ready.check.enabled);
    assert!(ready.install.enabled);
    assert!(!ready.cancel.enabled);
}

#[test]
fn unburger_download_controls_require_a_compatible_choice_and_consent() {
    let no_root = UnburgerDownloadAvailability::evaluate(false, true, false, false, true);
    assert!(!no_root.install.enabled);
    let unburger_reason = no_root.install.reason.as_deref().unwrap();
    assert!(
        unburger_reason.contains("Choose a game installation before installing UNBURGER"),
        "{unburger_reason}"
    );
    assert!(
        unburger_reason.contains("explicitly chosen install root"),
        "{unburger_reason}"
    );

    let no_choice = UnburgerDownloadAvailability::evaluate(true, true, false, false, false);
    assert!(!no_choice.install.enabled);
    assert!(no_choice
        .install
        .reason
        .as_deref()
        .unwrap()
        .contains("UNBURGER release"));

    let offline = UnburgerDownloadAvailability::evaluate(true, false, false, false, true);
    assert!(offline
        .install
        .reason
        .as_deref()
        .unwrap()
        .contains("network access"));

    let ready = UnburgerDownloadAvailability::evaluate(true, true, false, false, true);
    assert!(ready.install.enabled);
    assert!(!ready.cancel.enabled);

    let running = UnburgerDownloadAvailability::evaluate(true, true, true, false, true);
    assert!(!running.install.enabled);
    assert!(running.cancel.enabled);
}

#[test]
fn headless_download_controls_stay_disabled_with_a_concrete_reason() {
    let root = setup_fixture("downloads-headless");
    let app = App::new(GuiServices::headless(root.clone()));
    let proton = app.proton_download_availability();
    let unburger = app.unburger_download_availability();
    assert!(!proton.check.enabled);
    assert!(!proton.install.enabled);
    assert!(!unburger.install.enabled);
    assert!(proton.check.reason.is_some());
    let actions = page_actions_with_downloads(
        Tab::Compatibility,
        &app.play_availability(),
        &app.setup_availability(),
        &app.import_availability(),
        &proton,
        &unburger,
    );
    let check = actions
        .iter()
        .find(|action| action.id == "compat.proton_check")
        .unwrap();
    assert!(!check.is_enabled());
    assert!(!check.reason().unwrap().trim().is_empty());
    let install = actions
        .iter()
        .find(|action| action.id == "compat.proton_install")
        .unwrap();
    assert!(!install.is_enabled());
    assert!(!install.reason().unwrap().trim().is_empty());
    let mods = page_actions_with_downloads(
        Tab::Mods,
        &app.play_availability(),
        &app.setup_availability(),
        &app.import_availability(),
        &proton,
        &unburger,
    );
    let unburger_action = mods
        .iter()
        .find(|action| action.id == "mods.unburger_install")
        .unwrap();
    assert!(!unburger_action.is_enabled());
    assert!(!unburger_action.reason().unwrap().trim().is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn download_actions_are_enabled_only_after_consent_network_and_catalog() {
    let ready_proton = ProtonDownloadAvailability::evaluate(true, true, false, false, true, true);
    let ready_unburger = UnburgerDownloadAvailability::evaluate(true, true, false, false, true);
    let actions = page_actions_with_downloads(
        Tab::Compatibility,
        &PlayAvailability::unavailable(LAUNCH_REASON),
        &SetupAvailability::unavailable("setup unavailable"),
        &ImportAvailability::evaluate(true, false, false, false),
        &ready_proton,
        &ready_unburger,
    );
    assert!(actions
        .iter()
        .find(|action| action.id == "compat.proton_check")
        .unwrap()
        .is_enabled());
    assert!(actions
        .iter()
        .find(|action| action.id == "compat.proton_install")
        .unwrap()
        .is_enabled());
    assert!(!actions
        .iter()
        .find(|action| action.id == "compat.proton_cancel")
        .unwrap()
        .is_enabled());

    let mods = page_actions_with_downloads(
        Tab::Mods,
        &PlayAvailability::unavailable(LAUNCH_REASON),
        &SetupAvailability::unavailable("setup unavailable"),
        &ImportAvailability::evaluate(true, false, false, false),
        &ready_proton,
        &ready_unburger,
    );
    assert!(mods
        .iter()
        .find(|action| action.id == "mods.unburger_install")
        .unwrap()
        .is_enabled());
    assert!(!mods
        .iter()
        .find(|action| action.id == "mods.unburger_cancel")
        .unwrap()
        .is_enabled());
}

#[test]
fn download_messages_never_start_a_session_without_consent() {
    let root = setup_fixture("downloads-no-consent");
    let mut app = App::new(GuiServices::headless(root.clone()));
    for message in [
        Message::ProtonCheck,
        Message::ProtonInstall,
        Message::UnburgerInstall,
    ] {
        let _ = update(&mut app, message);
    }
    assert!(app.proton_session.is_none());
    assert!(app.unburger_session.is_none());
    assert!(app
        .status
        .as_ref()
        .is_some_and(|status| status.level == StatusLevel::Error));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn online_consented_proton_check_creates_the_session_but_does_not_touch_the_network_here() {
    let root = setup_fixture("downloads-proton-session");
    let mut services = GuiServices::headless(root.clone());
    services.install_root_explicit = true;
    services.network_allowed = true;
    let app = App::new(services);
    let availability = app.proton_download_availability();
    assert!(
        availability.check.enabled,
        "{:?}",
        availability.check.reason
    );
    // The action is enabled; the test deliberately stops before a real fetch. The session is
    // created only when the action runs, and the worker owns the socket.
    let actions = page_actions_with_downloads(
        Tab::Compatibility,
        &app.play_availability(),
        &app.setup_availability(),
        &app.import_availability(),
        &availability,
        &app.unburger_download_availability(),
    );
    assert!(actions
        .iter()
        .find(|action| action.id == "compat.proton_check")
        .unwrap()
        .is_enabled());
    assert!(app.proton_session.is_none());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn restart_requires_two_presses_and_a_session_can_cancel() {
    let root = setup_fixture("restart-confirm");
    let mut services = GuiServices::headless(root.clone());
    services.restart_launch = Some(launcher_core::app_service::RestartLaunch::new("/bin/true"));
    let mut app = App::new(services);
    assert!(app.restart_unavailable_reason().is_none());
    assert!(!app.restart_pending);

    let _ = update(&mut app, Message::UpdatesRestartRequest);
    assert!(app.restart_pending);
    let _ = update(&mut app, Message::UpdatesRestartCancel);
    assert!(!app.restart_pending);
    assert!(app
        .status
        .as_ref()
        .is_some_and(|status| status.text.contains("nothing was spawned")));

    // A stray confirm without the first press is refused and does not spawn.
    let _ = update(&mut app, Message::UpdatesRestartConfirm);
    assert!(!app.restart_pending);
    assert!(app
        .restart_notice
        .as_deref()
        .is_some_and(|notice| notice.contains("Select Restart launcher before confirming")));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn restart_is_unavailable_when_no_restart_service_was_composed() {
    let root = setup_fixture("restart-unavailable");
    let mut app = App::new(GuiServices::headless(root.clone()));
    let _ = update(&mut app, Message::UpdatesRestartRequest);
    assert!(!app.restart_pending);
    assert!(app
        .restart_notice
        .as_deref()
        .is_some_and(|notice| notice.contains("not available in this session")));
    let _ = std::fs::remove_dir_all(&root);
}

/// The next launcher revision after the running product version. The page only offers an update
/// that is newer than the installed one, so a fixture that must be offered cannot name the current
/// version as a literal.
fn next_product_release() -> String {
    let current = launcher_core::version::LAUNCHER_PRODUCT_VERSION;
    let mut parts: Vec<u32> = current
        .split('.')
        .map(|part| part.parse().expect("the product version is numeric"))
        .collect();
    parts[3] += 1;
    format!("{}.{}.{}.{}", parts[0], parts[1], parts[2], parts[3])
}

fn test_launcher_release(version: &str) -> LauncherRelease {
    LauncherRelease {
        version: version.into(),
        tag: Some(format!("v{version}")),
        channel: Some("stable".into()),
        published_at: Some("2026-12-10T00:00:00Z".into()),
        notes: format!("Launcher {version} notes."),
        page_url: Some(format!("https://example.invalid/releases/v{version}")),
        appimage: LauncherAsset {
            name: format!("Xenoblade-Recomp-Launcher-{version}-x86_64.AppImage"),
            url: "https://example.invalid/launcher.AppImage".into(),
            sha256: "a".repeat(64),
            size: Some(1024),
        },
    }
}

fn test_launcher_snapshot(
    releases: Vec<LauncherRelease>,
    installed: &str,
) -> LauncherReleaseSnapshot {
    LauncherReleaseSnapshot {
        running: false,
        state: LauncherReleaseRunState::Done,
        message: "The installed launcher is current.".into(),
        downloaded: 0,
        total: None,
        installed_version: installed.into(),
        mode: LauncherMode::ManagedAppImage,
        releases,
        selected_version: None,
        outcome: None,
        error: None,
        endpoint_configured: true,
    }
}

fn write_test_launcher_index(path: &Path, releases: Vec<LauncherRelease>) {
    let index = ReleaseIndex {
        schema: RELEASE_INDEX_SCHEMA,
        channel: Some("stable".into()),
        releases,
    };
    std::fs::write(path, serde_json::to_string_pretty(&index).unwrap()).unwrap();
}

fn test_launcher_session(
    root: &Path,
    tag: &str,
    source: Box<dyn ReleaseSource>,
) -> LauncherReleaseSession {
    let executable = root.join("Xenoblade-Recomp-Launcher-0.3.6-x86_64.AppImage");
    std::fs::write(&executable, b"\x7fELF-test-image").unwrap();
    let installer = LauncherInstaller::new(LauncherPaths::new(&executable, root.join(tag)));
    LauncherReleaseSession::new(installer, source, true)
}

struct SlowReleaseSource;

impl ReleaseSource for SlowReleaseSource {
    fn index(&self) -> Result<ReleaseIndex, LauncherReleaseError> {
        std::thread::sleep(Duration::from_millis(150));
        Err(LauncherReleaseError::NotConfigured("test source".into()))
    }
}

struct DelayedFileReleaseSource {
    path: PathBuf,
}

impl ReleaseSource for DelayedFileReleaseSource {
    fn index(&self) -> Result<ReleaseIndex, LauncherReleaseError> {
        std::thread::sleep(Duration::from_millis(150));
        FileReleaseSource::new(&self.path).index()
    }
}

fn release_switch_fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let workspace = setup_fixture(tag);
    let xb2 = workspace.join("xb2");
    let xb3 = workspace.join("xb3");
    std::fs::create_dir_all(&xb2).unwrap();
    std::fs::create_dir_all(&xb3).unwrap();
    let config_path = xb2.join("launcher-config.json");
    let mut config = LauncherConfig::default();
    config.select_for_game(&xb2, GAME_XB2, "", 1);
    config.select_for_game(&xb3, GAME_XB3, "", 1);
    config.save(&config_path).unwrap();
    (workspace, xb2, xb3)
}

#[test]
fn launcher_release_page_reports_an_unconfigured_index() {
    let page = LauncherReleasePage::unchecked(false, LauncherMode::ManagedAppImage);
    assert!(!page.can_check(false));
    assert!(page
        .mutation_reason(false, false)
        .unwrap()
        .contains("XC2_LAUNCHER_RELEASE_INDEX"));
    assert!(!page.can_install(false, false));
    assert!(!page.can_rollback(false, false));
    assert_eq!(page.available_label(), "not checked");
    assert!(!page.snapshot.endpoint_configured);
}

#[test]
fn launcher_release_page_tracks_a_checked_release_and_its_guards() {
    let mut page = LauncherReleasePage::unchecked(true, LauncherMode::ManagedAppImage);
    page.apply_snapshot(&test_launcher_snapshot(
        vec![
            test_launcher_release("0.3.6"),
            test_launcher_release("0.3.7"),
        ],
        "0.3.6",
    ));
    assert_eq!(page.selected_version(), Some("0.3.7"));
    assert_eq!(page.available_label(), "0.3.7");
    assert!(page.can_check(false));
    assert!(page.can_install(false, false));
    assert!(!page.can_install(false, true));
    assert!(page
        .mutation_reason(false, true)
        .unwrap()
        .contains("game is running"));
    assert!(page.select("0.3.6"));
    assert!(!page.can_install(false, false));
    assert!(page.select("0.3.7"));
    assert!(page.can_install(false, false));
    assert!(!page.select("0.3.8"));

    let unmanaged = LauncherReleasePage::unchecked(
        true,
        LauncherMode::Unmanaged("install a release image".into()),
    );
    assert!(unmanaged
        .mutation_reason(false, false)
        .unwrap()
        .contains("install a release image"));
}

#[test]
fn launcher_release_page_keeps_a_selection_until_an_outcome_names_the_active_image() {
    let mut page = LauncherReleasePage::unchecked(true, LauncherMode::ManagedAppImage);
    page.apply_snapshot(&test_launcher_snapshot(
        vec![
            test_launcher_release("0.3.6"),
            test_launcher_release("0.3.7"),
        ],
        "0.3.6",
    ));
    assert_eq!(page.selected_version(), Some("0.3.7"));
    assert!(page.select("0.3.7"));

    let mut running = test_launcher_snapshot(
        vec![
            test_launcher_release("0.3.6"),
            test_launcher_release("0.3.7"),
        ],
        "0.3.6",
    );
    running.running = true;
    running.state = LauncherReleaseRunState::Downloading;
    running.selected_version = Some("0.3.6".into());
    page.apply_snapshot(&running);
    assert_eq!(page.selected_version(), Some("0.3.7"));

    let mut restored = test_launcher_snapshot(
        vec![
            test_launcher_release("0.3.6"),
            test_launcher_release("0.3.7"),
        ],
        "0.3.6",
    );
    restored.outcome = Some(LauncherInstallOutcome {
        version: "0.3.6".into(),
        previous_version: Some("0.3.7".into()),
        restart_required: true,
        rolled_back: true,
    });
    page.apply_snapshot(&restored);
    assert_eq!(page.selected_version(), Some("0.3.6"));
    assert!(!page.can_install(false, false));
}

#[test]
fn overview_and_updates_share_the_launcher_release_state() {
    let root = setup_fixture("launcher-release-shared");
    let mut app = App::new(GuiServices::headless(root.clone()));
    let installed = "0.3.6";
    let available = next_product_release();
    let mut page = LauncherReleasePage::unchecked(true, LauncherMode::ManagedAppImage);
    page.apply_snapshot(&test_launcher_snapshot(
        vec![test_launcher_release(&available)],
        installed,
    ));
    app.launcher_release = page;

    let overview = app.overview();
    assert_eq!(overview.launcher_update.installed_version, installed);
    assert_eq!(
        overview.launcher_update.available_version.as_deref(),
        Some(available.as_str())
    );
    assert!(overview.launcher_update.managed);
    assert_eq!(
        overview.launcher_update.download_url.as_deref(),
        Some("https://example.invalid/launcher.AppImage")
    );
    assert!(overview
        .launcher_update
        .release_page_url
        .as_deref()
        .unwrap()
        .contains(&available));
    assert_eq!(
        app.launcher_release.snapshot.available_version(),
        Some(available.as_str())
    );

    let _ = update(&mut app, Message::LauncherReleaseShowNotes);
    assert_eq!(app.tab, Tab::Updates);
    assert_eq!(
        app.launcher_release.selected_version(),
        Some(available.as_str())
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_unmanaged_launcher_offers_the_official_download_instead_of_replacing_itself() {
    let root = setup_fixture("launcher-release-unmanaged-download");
    let mut app = App::new(GuiServices::headless(root.clone()));
    let available = next_product_release();
    let mut snapshot = test_launcher_snapshot(vec![test_launcher_release(&available)], "0.3.6");
    snapshot.mode = LauncherMode::Unmanaged("install a release image".into());
    let mut page = LauncherReleasePage::unchecked(true, snapshot.mode.clone());
    page.apply_snapshot(&snapshot);
    app.launcher_release = page;

    let overview = app.overview();
    assert!(!overview.launcher_update.managed);
    assert_eq!(
        overview.launcher_update.download_url.as_deref(),
        Some("https://example.invalid/launcher.AppImage")
    );
    assert!(app
        .launcher_release
        .mutation_reason(false, false)
        .unwrap()
        .contains("install a release image"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn launcher_release_actions_report_an_unconfigured_index_without_a_session() {
    let root = setup_fixture("launcher-release-unconfigured");
    let mut app = App::new(GuiServices::headless(root.clone()));
    app.launcher_release = LauncherReleasePage::unchecked(false, LauncherMode::ManagedAppImage);

    let _ = update(&mut app, Message::LauncherReleaseCheck);
    assert!(app.launcher_release_session.is_none());
    assert!(app
        .status
        .as_ref()
        .is_some_and(|status| status.text.contains("XC2_LAUNCHER_RELEASE_INDEX")));

    app.status = None;
    let _ = update(&mut app, Message::LauncherReleaseInstall);
    assert!(app.launcher_release_session.is_none());
    assert!(app
        .status
        .as_ref()
        .is_some_and(|status| status.text.contains("XC2_LAUNCHER_RELEASE_INDEX")));

    app.status = None;
    let _ = update(&mut app, Message::LauncherReleaseRollback);
    assert!(app.launcher_release_session.is_none());
    assert!(app
        .status
        .as_ref()
        .is_some_and(|status| status.text.contains("XC2_LAUNCHER_RELEASE_INDEX")));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn launcher_release_check_wires_the_core_session_into_the_page() {
    let root = setup_fixture("launcher-release-check");
    let index = root.join("index.json");
    let available = next_product_release();
    write_test_launcher_index(&index, vec![test_launcher_release(&available)]);
    let session = test_launcher_session(&root, "data", Box::new(FileReleaseSource::new(&index)));
    let mut app = App::new(GuiServices::headless(root.clone()));
    let snapshot = session.snapshot();
    app.launcher_release.apply_snapshot(&snapshot);
    app.launcher_release_session = Some(session);

    let _ = update(&mut app, Message::LauncherReleaseCheck);
    let finished = app
        .launcher_release_session
        .as_ref()
        .expect("launcher release session")
        .wait();
    assert!(!finished.running);
    let _ = update(&mut app, Message::LauncherReleaseTick);

    assert_eq!(
        app.launcher_release.installed_version(),
        launcher_core::version::LAUNCHER_PRODUCT_VERSION
    );
    assert_eq!(app.launcher_release.available_label(), available.as_str());
    assert_eq!(
        app.launcher_release.selected_version(),
        Some(available.as_str())
    );
    assert!(app.launcher_release.can_install(false, false));
    assert!(app
        .status
        .as_ref()
        .is_some_and(|status| status.text.contains(&available)));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_running_launcher_release_blocks_restart_and_install() {
    let root = setup_fixture("launcher-release-busy");
    let mut session = test_launcher_session(&root, "data", Box::new(SlowReleaseSource));
    let mut app = App::new(GuiServices::headless(root.clone()));
    let snapshot = session.snapshot();
    app.launcher_release.apply_snapshot(&snapshot);
    assert!(session.check());
    app.launcher_release_session = Some(session);

    assert!(app.launcher_release_running());
    assert!(app
        .restart_unavailable_reason()
        .unwrap()
        .contains("update is running"));
    assert_eq!(app.install_owner(), Some("a launcher update"));

    let finished = app
        .launcher_release_session
        .as_ref()
        .expect("launcher release session")
        .wait();
    assert!(!finished.running);
    assert!(!app.launcher_release_running());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn launcher_release_page_and_session_survive_a_profile_switch() {
    let (workspace, xb2, xb3) = release_switch_fixture("release-switch");
    let available = next_product_release();
    let index = workspace.join("index.json");
    write_test_launcher_index(&index, vec![test_launcher_release(&available)]);
    let session = test_launcher_session(&xb2, "data", Box::new(FileReleaseSource::new(&index)));
    let mut app = App::new(GuiServices::headless(xb2));

    let mut page = LauncherReleasePage::unchecked(true, LauncherMode::ManagedAppImage);
    page.apply_snapshot(&test_launcher_snapshot(
        vec![test_launcher_release(&available)],
        "0.3.6",
    ));
    page.selected_version = Some(available.clone());
    let expected_page = page.clone();
    app.launcher_release = page;
    app.launcher_release_session = Some(session);

    app.select_game(GameKind::Xc3);
    assert_eq!(app.selected_game, GameKind::Xc3);
    assert_eq!(app.install_root, xb3);
    assert_eq!(app.launcher_release, expected_page);
    assert_eq!(
        app.launcher_release.selected_version(),
        Some(available.as_str())
    );
    assert!(
        app.launcher_release_session.is_some(),
        "the profile switch must keep the active launcher release session"
    );
    assert!(app.overview().updates.contains(&available));
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn launcher_release_state_survives_startup_validation() {
    let workspace = setup_fixture("release-startup-validation");
    let root = workspace.join("install");
    std::fs::create_dir_all(&root).unwrap();
    let index = workspace.join("index.json");
    let available = next_product_release();
    write_test_launcher_index(&index, vec![test_launcher_release(&available)]);
    let session = test_launcher_session(
        &workspace,
        "data",
        Box::new(DelayedFileReleaseSource { path: index }),
    );

    let mut app = App::new(GuiServices::headless(root.clone()));
    app.install_state = InstallState::Locating { path: root.clone() };
    app.install_root = PathBuf::from("/xenoblade-launcher-unconfigured-no-install-root");
    app.install_root_explicit = false;
    app.launcher_release = LauncherReleasePage::unchecked(true, LauncherMode::ManagedAppImage);
    let snapshot = session.snapshot();
    app.launcher_release.apply_snapshot(&snapshot);
    app.launcher_release_session = Some(session);

    let _ = update(&mut app, Message::LauncherReleaseCheck);
    let finished = app
        .launcher_release_session
        .as_ref()
        .expect("launcher release session")
        .wait();
    assert!(!finished.running);
    assert!(app.launcher_release_watching());

    let mut prepared_services = GuiServices::headless(root.clone());
    prepared_services.install_root_explicit = true;
    prepared_services.install_state = InstallState::Ready(root.clone());
    app.prepare_app_for_test(root.clone(), App::new(prepared_services));

    app.finish_install_validation(&root, InstallState::Ready(root.clone()));
    assert!(app.install_state.is_ready());
    assert_eq!(app.install_root, root);
    assert!(
        app.launcher_release_session.is_some(),
        "startup validation must keep the active launcher release session"
    );
    assert!(
        app.launcher_release_watching(),
        "startup validation must keep the pending poll tick"
    );
    assert_eq!(
        app.launcher_release.snapshot.state,
        LauncherReleaseRunState::Checking
    );

    let _ = update(&mut app, Message::LauncherReleaseTick);
    assert_eq!(app.launcher_release.available_label(), available.as_str());
    assert_eq!(
        app.launcher_release.selected_version(),
        Some(available.as_str())
    );
    assert!(!app.launcher_release_watching());
    assert!(app
        .status
        .as_ref()
        .is_some_and(|status| status.text.contains(&available)));
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn launcher_release_check_watch_and_result_survive_a_profile_switch() {
    let (workspace, xb2, xb3) = release_switch_fixture("release-watch-switch");
    let available = next_product_release();
    let index = workspace.join("index.json");
    write_test_launcher_index(&index, vec![test_launcher_release(&available)]);
    let session = test_launcher_session(
        &xb2,
        "data",
        Box::new(DelayedFileReleaseSource { path: index }),
    );
    let mut app = App::new(GuiServices::headless(xb2));
    app.launcher_release = LauncherReleasePage::unchecked(true, LauncherMode::ManagedAppImage);
    let snapshot = session.snapshot();
    app.launcher_release.apply_snapshot(&snapshot);
    app.launcher_release_session = Some(session);

    let _ = update(&mut app, Message::LauncherReleaseCheck);
    let finished = app
        .launcher_release_session
        .as_ref()
        .expect("launcher release session")
        .wait();
    assert!(!finished.running);
    assert!(app.launcher_release_watching());
    assert_eq!(
        app.launcher_release.snapshot.state,
        LauncherReleaseRunState::Checking
    );

    app.select_game(GameKind::Xc3);
    assert_eq!(app.selected_game, GameKind::Xc3);
    assert_eq!(app.install_root, xb3);
    assert!(app.launcher_release_session.is_some());
    assert!(app.launcher_release_watching());
    assert_eq!(
        app.launcher_release.snapshot.state,
        LauncherReleaseRunState::Checking
    );

    let _ = update(&mut app, Message::LauncherReleaseTick);
    assert_eq!(app.launcher_release.available_label(), available.as_str());
    assert!(!app.launcher_release_watching());
    assert!(app
        .status
        .as_ref()
        .is_some_and(|status| status.text.contains(&available)));
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn xb1_translation_view_reads_its_own_manifest() {
    let installed = Xb1InstalledView {
        version: "0.2.0".into(),
        release_tag: "V0.2.0".into(),
        enabled: true,
        required_language: "Japanese".into(),
    };
    let mut view = TranslationView::for_xb1(Some(installed), true);
    assert_eq!(view.selection, TranslationSelection::LatestCompatible);
    assert!(view.uses_translation());
    assert_eq!(view.installed_version(), Some("0.2.0"));
    assert!(view.effective_translation_active());
    assert!(view.model.is_none());
    assert!(view.unavailable.is_none());
    assert_eq!(
        view.selection.to_xb1_choice(),
        launcher_unburger::Xb1TranslationChoice::LatestCompatible
    );
    view.select(TranslationSelection::Original);
    assert!(!view.uses_translation());
    assert!(GameKind::Xc1.runtime_available());

    let unwired = TranslationView::for_xb1(None, false);
    assert!(!unwired.uses_translation());
    assert!(unwired.unavailable.is_some());

    // The recorded release tag is a real selectable choice for both recorded titles. XB1's tag
    // uses an upper-case V, so a lower-case-only parser would hide its recorded release.
    assert_eq!(
        unburger_game_view(GameKind::Xc1).recorded_release_tag(),
        Some("V0.2.0")
    );
    assert_eq!(
        unburger_game_view(GameKind::Xc3).recorded_release_tag(),
        Some("v0.5.0")
    );
    assert_eq!(
        unburger_game_view(GameKind::Xc2).recorded_release_tag(),
        None
    );
}
