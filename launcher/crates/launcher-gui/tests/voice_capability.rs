// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-title voice-subtitle capability: visibility, navigation and configuration paths.
//!
//! Only Xenoblade 2 implements the party voice-subtitle overlay. These are view-model tests: no
//! display, no process, no worker start and no network. They assert the pure navigation and
//! configuration data the shell renders, so a hidden page cannot be reached through a shortcut,
//! a profile switch or a stored key from another title.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::config::install_config::{
    LauncherConfig, GAME_XB1DE, GAME_XB2, GAME_XB3, GAME_XBXDE,
};
use launcher_gui::app::{update, App};
use launcher_gui::message::Message;
use launcher_gui::model::{
    filter_supported_actions, in_game_feature_setting_ids, Action, GameKind, InstallState,
};
use launcher_gui::nav::Tab;
use launcher_gui::services::GuiServices;

fn temp(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "xc2-voice-capability-{}-{tag}-{}",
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

fn ctrl_digit(digit: &str) -> Message {
    Message::Keyboard(iced::keyboard::Event::KeyPressed {
        key: iced::keyboard::Key::Character(digit.into()),
        modified_key: iced::keyboard::Key::Character(digit.into()),
        physical_key: iced::keyboard::key::Physical::Unidentified(
            iced::keyboard::key::NativeCode::Unidentified,
        ),
        location: iced::keyboard::Location::Standard,
        modifiers: iced::keyboard::Modifiers::CTRL,
        text: None,
        repeat: false,
    })
}

fn ini_value(root: &Path, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(root.join("nxrt.ini")).ok()?;
    text.lines().find_map(|line| {
        let (name, value) = line.split_once('=')?;
        (name.trim() == key).then(|| value.trim().to_string())
    })
}

#[test]
fn only_xb2_reports_the_voice_subtitle_capability() {
    for game in GameKind::ALL {
        assert_eq!(
            game.supports_voice_subtitles(),
            game == GameKind::Xc2,
            "{} must report the capability only when its runtime implements it",
            game.label()
        );
    }
}

#[test]
fn the_voice_page_is_offered_only_for_xb2() {
    let root = temp("tabs");
    let config = root.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &root)]);
    let mut app = app_at(&root, &config);

    for game in GameKind::ALL {
        let _ = update(&mut app, Message::GameSelected(game));
        assert_eq!(app.selected_game, game);
        let offered = app.visible_tabs().contains(&Tab::VoiceSubtitles);
        assert_eq!(
            offered,
            game == GameKind::Xc2,
            "{} voice page visibility",
            game.label()
        );
        assert_eq!(
            app.visible_tabs().len(),
            if matches!(game, GameKind::Xc2 | GameKind::Xcx) {
                14
            } else {
                13
            },
            "{} hides the pages its runtime does not implement",
            game.label()
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_play_page_voice_folder_action_follows_the_capability() {
    for game in GameKind::ALL {
        let mut actions = vec![
            Action::enabled("play.open_voice_dir", "Open voice subtitles folder"),
            Action::enabled("play.open_log", "Open latest game log/report"),
        ];
        filter_supported_actions(&mut actions, game);
        assert_eq!(
            actions
                .iter()
                .any(|action| action.id == "play.open_voice_dir"),
            game == GameKind::Xc2,
            "{} voice folder action",
            game.label()
        );
        assert!(
            actions.iter().any(|action| action.id == "play.open_log"),
            "{} keeps the unrelated actions",
            game.label()
        );
    }
}

#[test]
fn the_diagnostics_voice_row_is_hidden_but_the_report_is_kept() {
    let root = temp("diagnostics");
    let config = root.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &root)]);
    let mut app = app_at(&root, &config);

    for game in GameKind::ALL {
        let _ = update(&mut app, Message::GameSelected(game));
        assert_eq!(
            app.diagnostic_section_visible("voice"),
            game == GameKind::Xc2,
            "{} diagnostics voice row",
            game.label()
        );
        assert!(
            app.diagnostic_section_visible("mods"),
            "{} keeps unrelated sections",
            game.label()
        );
        assert!(
            app.diagnostic_section_visible("logs"),
            "{} keeps the log section",
            game.label()
        );
        assert!(
            app.diagnostics
                .report
                .sections
                .iter()
                .any(|section| section.id == "voice"),
            "{} keeps the internal voice report",
            game.label()
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn in_game_feature_rows_omit_voice_for_every_unsupported_title() {
    let voice_rows = [
        "settings.voice_subtitles",
        "settings.voice_density",
        "settings.voice_lang",
    ];
    for game in GameKind::ALL {
        let ids = in_game_feature_setting_ids(game);
        for shared in [
            "settings.game_lang",
            "settings.nav_overlay",
            "settings.nav_picker",
            "settings.nav_color",
        ] {
            assert!(ids.contains(&shared), "{} keeps {shared}", game.label());
        }
        for voice in voice_rows {
            assert_eq!(
                ids.contains(&voice),
                game == GameKind::Xc2,
                "{} voice row {voice}",
                game.label()
            );
        }
    }
}

#[test]
fn switching_away_from_the_voice_page_leaves_a_visible_page() {
    let xb2 = temp("switch-xb2");
    let xb3 = temp("switch-xb3");
    let config = xb2.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &xb2), (GAME_XB3, &xb3)]);
    let mut app = app_at(&xb2, &config);

    let _ = update(&mut app, Message::TabSelected(Tab::VoiceSubtitles));
    assert_eq!(app.tab, Tab::VoiceSubtitles);

    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));
    assert_eq!(app.selected_game, GameKind::Xc3);
    assert_ne!(
        app.tab,
        Tab::VoiceSubtitles,
        "an unavailable voice page must not remain selected"
    );
    assert!(!app.tab_available(Tab::VoiceSubtitles));

    let _ = update(&mut app, Message::GameSelected(GameKind::Xc2));
    assert!(app.tab_available(Tab::VoiceSubtitles));
    let _ = std::fs::remove_dir_all(&xb2);
    let _ = std::fs::remove_dir_all(&xb3);
}

#[test]
fn keyboard_navigation_skips_the_hidden_voice_page() {
    let xb2 = temp("keys-xb2");
    let xb3 = temp("keys-xb3");
    let config = xb2.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &xb2), (GAME_XB3, &xb3)]);
    let mut app = app_at(&xb2, &config);

    // XB2: Ctrl+7 selects the voice page and the plain next step reaches it.
    let _ = update(&mut app, Message::TabSelected(Tab::InGameFeatures));
    let _ = update(&mut app, ctrl_digit("7"));
    assert_eq!(app.tab, Tab::VoiceSubtitles);
    let _ = update(&mut app, Message::TabSelected(Tab::InGameFeatures));
    let _ = update(&mut app, Message::NextTab);
    assert_eq!(app.tab, Tab::VoiceSubtitles);

    // XB3: the shortcut leaves the page untouched and next skips to Mods.
    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));
    let _ = update(&mut app, Message::TabSelected(Tab::InGameFeatures));
    let _ = update(&mut app, ctrl_digit("7"));
    assert_eq!(app.tab, Tab::InGameFeatures);
    let _ = update(&mut app, Message::NextTab);
    assert_eq!(app.tab, Tab::Mods);
    let _ = update(&mut app, Message::PreviousTab);
    assert_eq!(app.tab, Tab::InGameFeatures);

    let _ = std::fs::remove_dir_all(&xb2);
    let _ = std::fs::remove_dir_all(&xb3);
}

#[test]
fn an_inherited_xb2_voice_key_cannot_enable_the_stage_on_another_title() {
    let xb2 = temp("inherit-xb2");
    let xb3 = temp("inherit-xb3");
    // A copied ini still carries the XB2 key. It must stay inert for XB3.
    std::fs::write(
        xb3.join("nxrt.ini"),
        "[xc2]\nvoice_subtitles = 1\nvoice_lang = unburger_en\n",
    )
    .unwrap();
    let config = xb2.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &xb2), (GAME_XB3, &xb3)]);
    let mut app = app_at(&xb2, &config);

    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));
    assert_eq!(app.selected_game, GameKind::Xc3);
    assert!(
        !app.setup_voice_enabled(),
        "XB3 must never run the XB2 voice-subtitle stage"
    );
    // The inherited value is visible in the read model but the control is not rendered.
    assert!(app.voice.status.settings.subtitles);
    let before = std::fs::read_to_string(xb3.join("nxrt.ini")).unwrap();

    let _ = update(&mut app, Message::VoiceToggle(false));
    assert!(
        app.voice.status.settings.subtitles,
        "the blocked toggle must not change the stored value"
    );
    assert!(app.voice.error.is_some(), "the refusal is reported");
    assert_eq!(
        std::fs::read_to_string(xb3.join("nxrt.ini")).unwrap(),
        before,
        "another title's ini is never written by a voice control"
    );

    let _ = std::fs::remove_dir_all(&xb2);
    let _ = std::fs::remove_dir_all(&xb3);
}

#[test]
fn xb2_voice_preference_survives_a_profile_round_trip() {
    let xb2 = temp("roundtrip-xb2");
    let xb3 = temp("roundtrip-xb3");
    let config = xb2.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &xb2), (GAME_XB3, &xb3)]);
    let mut app = app_at(&xb2, &config);
    assert_eq!(app.selected_game, GameKind::Xc2);

    let _ = update(&mut app, Message::VoiceToggle(false));
    assert!(!app.voice.status.settings.subtitles);
    assert_eq!(
        ini_value(&xb2, "voice_subtitles").as_deref(),
        Some("0"),
        "the XB2 choice is persisted"
    );

    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));
    let _ = update(&mut app, Message::GameSelected(GameKind::Xc2));
    assert_eq!(app.selected_game, GameKind::Xc2);
    assert!(
        !app.voice.status.settings.subtitles,
        "switching titles must not rewrite the XB2 preference"
    );
    assert_eq!(ini_value(&xb2, "voice_subtitles").as_deref(), Some("0"));

    let _ = std::fs::remove_dir_all(&xb2);
    let _ = std::fs::remove_dir_all(&xb3);
}

#[test]
fn the_shared_voice_section_never_runs_for_an_unsupported_title() {
    for game in [GameKind::Xc3, GameKind::Xc1, GameKind::Xcx] {
        let xb2 = temp("stage-xb2");
        let other = temp(&format!("stage-{}", game.id()));
        let config = xb2.join("launcher.json");
        let game_id = match game {
            GameKind::Xc3 => GAME_XB3,
            GameKind::Xc1 => GAME_XB1DE,
            GameKind::Xcx => GAME_XBXDE,
            GameKind::Xc2 => unreachable!(),
        };
        config_with(&config, &[(GAME_XB2, &xb2), (game_id, &other)]);
        let mut app = app_at(&xb2, &config);
        let _ = update(&mut app, Message::GameSelected(game));
        assert!(
            !app.setup_voice_enabled(),
            "{} must not install the XB2 voice pack",
            game.label()
        );
        assert!(
            !app.setup_summary_lines()
                .iter()
                .any(|line| line.contains("Voice subtitles")),
            "{} must not show a voice-subtitle plan line",
            game.label()
        );
        let _ = std::fs::remove_dir_all(&xb2);
        let _ = std::fs::remove_dir_all(&other);
    }
}
