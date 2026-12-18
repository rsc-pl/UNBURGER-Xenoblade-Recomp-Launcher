// SPDX-License-Identifier: GPL-3.0-or-later
//! GUI wiring tests: every upstream action is reachable, drag-and-drop reaches the core
//! mod importer, and mutating actions refuse without explicit consent. Nothing here spawns a
//! process: open actions are only checked for presence, never pressed.

use std::io::Write;
use std::path::PathBuf;

use launcher_gui::app::{update, App};
use launcher_gui::message::Message;
use launcher_gui::model::{in_game_feature_setting_ids, page_actions, GameKind};
use launcher_gui::nav::Tab;
use launcher_gui::services::GuiServices;

fn temp(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "xc2-gui-feature-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn app(root: &std::path::Path) -> App {
    let mut services = GuiServices::headless(root.to_path_buf());
    services.install_root_explicit = true;
    App::new(services)
}

fn action_ids(app: &App) -> Vec<&'static str> {
    page_actions(app.tab)
        .into_iter()
        .map(|action| action.id)
        .collect()
}

#[test]
fn every_gui_feature_action_is_exposed_on_its_page() {
    let root = temp("actions");
    let mut app = app(&root);

    app.tab = Tab::Play;
    let play = action_ids(&app);
    for id in [
        "play.open_run_folder",
        "play.open_mods_folder",
        "play.open_save_folder",
        "play.import_saves",
        "play.add_to_steam",
        "play.open_voice_dir",
        "play.open_log",
        "play.record_report",
    ] {
        assert!(play.contains(&id), "Play is missing {id}: {play:?}");
    }

    app.tab = Tab::Setup;
    let setup = action_ids(&app);
    for id in ["setup.validate_dump", "setup.pick_nup", "setup.use_files"] {
        assert!(setup.contains(&id), "Setup is missing {id}: {setup:?}");
    }

    app.tab = Tab::Mods;
    let mods = action_ids(&app);
    for id in ["mods.deploy_runtime_dlls", "mods.apply_recompile"] {
        assert!(mods.contains(&id), "Mods is missing {id}: {mods:?}");
    }

    app.tab = Tab::Graphics;
    let downloads = action_ids(&app);
    for id in [
        "downloads.manifest",
        "downloads.dlss",
        "downloads.install_dlss",
        "downloads.fsr",
        "downloads.ngx",
        "downloads.ngx_sdk",
        "downloads.cancel",
        "downloads.upscaler_files_check",
    ] {
        assert!(downloads.contains(&id), "Graphics is missing {id}");
    }

    app.tab = Tab::About;
    assert!(action_ids(&app).contains(&"about.open_reports_dir"));

    app.tab = Tab::Settings;
    assert!(action_ids(&app).contains(&"locale.refresh"));

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn every_page_maps_to_an_upstream_shell_section() {
    for tab in Tab::ALL {
        assert!(
            ["Play", "Setup", "Mods", "Settings", "About"].contains(&tab.upstream_section()),
            "{} has no upstream section",
            tab.label()
        );
        assert!(!tab.description().is_empty());
    }
}

#[test]
fn graphics_settings_include_background_preparation_mode() {
    let ids = launcher_gui::model::graphics_setting_ids();
    assert!(ids.contains(&"settings.prep_mode"));
    for id in ids {
        assert!(
            launcher_gui::model::setting_def(id).is_some(),
            "Graphics lists a setting without a definition: {id}"
        );
    }
    let def = launcher_gui::model::setting_def("settings.prep_mode").unwrap();
    assert_eq!(def.section, "nvn");
    assert_eq!(def.key, "prep_mode");
    assert_eq!(def.default, "balanced");
    assert!(def.options() == ["balanced", "smooth"]);
    assert!(def.restart_required);
    assert_eq!(def.restart_scope, Some("game"));

    // The display labels map back to the values the writer persists.
    let options = vec!["balanced".to_string(), "smooth".to_string()];
    assert_eq!(
        launcher_gui::model::selected_option_value(
            "settings.prep_mode",
            &options,
            "Balanced (default)"
        ),
        "balanced"
    );
    assert_eq!(
        launcher_gui::model::selected_option_value(
            "settings.prep_mode",
            &options,
            "Smooth (prioritize upcoming draws)"
        ),
        "smooth"
    );
    assert_eq!(
        launcher_gui::model::selected_option_value("settings.fps", &["60".to_string()], "60"),
        "60"
    );
}

#[test]
fn graphics_settings_include_the_renderer_controls() {
    let ids = launcher_gui::model::graphics_setting_ids();
    for id in ["settings.mirror_capture", "settings.present_ahead"] {
        assert!(ids.contains(&id), "Graphics is missing {id}");
        let def = launcher_gui::model::setting_def(id).unwrap();
        assert_eq!(def.section, "nvn");
        assert_eq!(def.default, "auto");
        assert!(def.restart_required);
        assert_eq!(def.restart_scope, Some("game"));
    }

    let capture = launcher_gui::model::setting_def("settings.mirror_capture").unwrap();
    assert_eq!(capture.key, "mirror_capture");
    assert!(capture.options() == ["auto", "on", "off"]);
    let ahead = launcher_gui::model::setting_def("settings.present_ahead").unwrap();
    assert_eq!(ahead.key, "present_ahead");
    assert!(ahead.options() == ["auto", "0", "1", "2", "3"]);
}

#[test]
fn xc2_in_game_features_include_world_texture_and_workbench_rows_only_for_xc2() {
    let new_rows = [
        "settings.pbr_world",
        "settings.pbr_grass_distance",
        "settings.pbr_shadow_distance",
        "settings.pbr_shadow_quality",
        "settings.xc2_lod_dist_mult",
        "settings.xc2_lod_smart_cap",
        "settings.xc2_lod_affect_shadow",
        "settings.xc2_npc_dist_mult",
        "settings.xc2_npc_pool_guard",
        "settings.pbr_tex_override",
        "settings.pbr_tex_override_dir",
        "settings.pbr_workbench",
    ];
    let xc2 = in_game_feature_setting_ids(GameKind::Xc2);
    for id in new_rows {
        assert!(xc2.contains(&id), "XB2 is missing {id}");
        let def = launcher_gui::model::setting_def(id).unwrap();
        assert!(
            (def.section == "pbr" || def.section == "xc2") && !def.key.is_empty(),
            "{id} has the wrong section/key"
        );
    }
    for game in [GameKind::Xc3, GameKind::Xc1, GameKind::Xcx] {
        let ids = in_game_feature_setting_ids(game);
        for id in new_rows {
            assert!(
                !ids.contains(&id),
                "{} must not expose Xenoblade 2 setting {id}",
                game.label()
            );
        }
    }
    assert_eq!(
        launcher_gui::model::setting_def("settings.pbr_tex_override")
            .unwrap()
            .default,
        "0"
    );
    assert_eq!(
        launcher_gui::model::setting_def("settings.pbr_workbench")
            .unwrap()
            .default,
        "0"
    );
}

#[test]
fn texture_packs_do_not_scan_at_startup_and_scan_when_the_mods_page_opens() {
    let root = temp("texture-packs-page");
    std::fs::create_dir_all(root.join("tex_override/PackA")).unwrap();
    std::fs::create_dir_all(root.join("tex_override/PackB")).unwrap();
    std::fs::write(root.join("tex_override/PackA/0123456789abcdef.dds"), b"a").unwrap();
    std::fs::write(root.join("tex_override/PackB/1111111111111111.dds"), b"b").unwrap();
    std::fs::write(root.join("nxrt.ini"), "[pbr]\ntex_override = true\n").unwrap();

    let mut app = app(&root);
    assert!(app.texture_packs.enabled);
    assert!(
        !app.texture_packs.loaded,
        "startup must not scan the folder"
    );
    assert!(app.texture_packs.snapshot.is_none());

    let _ = update(&mut app, Message::TabSelected(Tab::Mods));
    assert!(app.texture_packs.loaded);
    let snapshot = app.texture_packs.snapshot.as_ref().unwrap();
    assert_eq!(snapshot.packs.len(), 2);
    // Equal priority with no order: PackB sorts after PackA and wins by default.
    assert_eq!(snapshot.packs[0].folder, "PackB");
    assert_eq!(snapshot.packs[1].folder, "PackA");

    let _ = update(&mut app, Message::TexturePackMove("PackA".into(), true));
    let order: Vec<_> = app
        .texture_packs
        .snapshot
        .as_ref()
        .unwrap()
        .packs
        .iter()
        .filter(|pack| pack.enabled)
        .map(|pack| pack.folder.clone())
        .collect();
    assert_eq!(order, ["PackA", "PackB"]);

    let _ = update(&mut app, Message::TexturePackToggle("PackB".into(), false));
    assert!(!app.texture_packs.pack("PackB").unwrap().enabled);
    let value: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("tex_override/_order.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(value["order"], serde_json::json!(["PackA"]));
    assert_eq!(value["disabled"], serde_json::json!(["PackB"]));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn saving_texture_settings_updates_the_texture_packs_page_without_scanning() {
    let root = temp("texture-packs-save");
    std::fs::create_dir_all(root.join("tex_override/PackA")).unwrap();
    std::fs::write(root.join("tex_override/PackA/0123456789abcdef.dds"), b"a").unwrap();
    let mut app = app(&root);
    let _ = update(
        &mut app,
        Message::SettingChanged("settings.pbr_tex_override".into(), "1".into()),
    );
    let _ = update(
        &mut app,
        Message::SettingChanged(
            "settings.pbr_tex_override_dir".into(),
            "custom_packs".into(),
        ),
    );
    let _ = update(&mut app, Message::SettingsSave);
    assert!(app.settings.error.is_none(), "{:?}", app.settings.error);
    assert!(app.texture_packs.enabled);
    assert_eq!(app.texture_packs.dir, root.join("custom_packs"));
    assert!(!app.texture_packs.loaded);
    let text = std::fs::read_to_string(root.join("nxrt.ini")).unwrap();
    assert!(text.contains("tex_override = 1"), "{text}");
    assert!(text.contains("tex_override_dir = custom_packs"), "{text}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn texture_packs_stay_unscanned_while_disabled_until_rescan() {
    let root = temp("texture-packs-disabled");
    std::fs::create_dir_all(root.join("tex_override/PackA")).unwrap();
    std::fs::write(root.join("tex_override/PackA/0123456789abcdef.dds"), b"a").unwrap();
    let mut app = app(&root);
    assert!(!app.texture_packs.enabled);
    let _ = update(&mut app, Message::TabSelected(Tab::Mods));
    assert!(
        !app.texture_packs.loaded,
        "disabled texture replacement must not scan the folder on page use"
    );
    let _ = update(&mut app, Message::TexturePacksRescan);
    assert!(app.texture_packs.loaded);
    assert_eq!(app.texture_packs.snapshot.as_ref().unwrap().packs.len(), 1);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_dropped_mod_zip_is_imported_through_the_core_service() {
    let root = temp("drop");
    let mut app = app(&root);
    let archive = root.join("DroppedMod.zip");
    let file = std::fs::File::create(&archive).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    zip.start_file("mod.json", zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(br#"{"Name":"Dropped"}"#).unwrap();
    zip.finish().unwrap();

    let _ = update(&mut app, Message::FileDropped(archive));
    let status = app.status.as_ref().expect("drop must report a status");
    assert!(
        status.text.contains("Imported") || status.text.contains("Dropped"),
        "unexpected status: {}",
        status.text
    );
    assert!(root.join("mods").join("DroppedMod").is_dir());

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn use_files_records_only_after_explicit_consent() {
    let root = temp("use-files");
    std::fs::create_dir_all(root.join("exefs")).unwrap();
    std::fs::create_dir_all(root.join("romfs")).unwrap();
    let mut app = app(&root);
    app.setup_inputs.exefs = Some(root.join("exefs"));
    app.setup_inputs.romfs = Some(root.join("romfs"));

    let _ = update(&mut app, Message::PerformAction("setup.use_files"));
    let text = std::fs::read_to_string(root.join("launcher.json")).unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        value["exefs_dir"],
        root.join("exefs").to_string_lossy().as_ref()
    );
    assert_eq!(
        value["romfs_dir"],
        root.join("romfs").to_string_lossy().as_ref()
    );

    // Without an explicitly chosen root the same action must refuse and write nothing.
    let unconsented = temp("use-files-consent");
    std::fs::create_dir_all(unconsented.join("exefs")).unwrap();
    std::fs::create_dir_all(unconsented.join("romfs")).unwrap();
    let mut refused = App::new(GuiServices::headless(unconsented.clone()));
    refused.setup_inputs.exefs = Some(unconsented.join("exefs"));
    refused.setup_inputs.romfs = Some(unconsented.join("romfs"));
    let _ = update(&mut refused, Message::PerformAction("setup.use_files"));
    assert_eq!(
        refused.status.as_ref().map(|status| status.level),
        Some(launcher_gui::model::StatusLevel::Error)
    );
    assert!(!unconsented.join("launcher.json").exists());

    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(unconsented);
}

#[test]
fn mutating_actions_refuse_without_an_explicit_install_root() {
    let root = temp("consent");
    let services = GuiServices::headless(root.clone()); // install_root_explicit = false
    let mut app = App::new(services);

    let _ = update(&mut app, Message::PerformAction("play.record_report"));
    let status = app.status.as_ref().expect("refusal must be visible");
    assert_eq!(status.level, launcher_gui::model::StatusLevel::Error);
    assert!(status
        .text
        .contains("Choose an installation folder before recording a report"));
    assert!(status.text.contains("explicitly chosen install root"));
    assert!(!root.join("work/reports").exists());

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn offline_upscaler_download_is_refused_without_a_thread_or_socket() {
    let root = temp("offline");
    let app = app(&root);
    let mut app = app;
    assert!(!app.network_allowed);
    let _ = update(
        &mut app,
        Message::UpscalerStart(launcher_core::upscaler::UpscalerKind::Dlss),
    );
    let status = app
        .status
        .as_ref()
        .expect("offline refusal must be visible");
    assert!(status.text.contains("XC2_OFFLINE"), "{}", status.text);
    assert!(app.upscaler_session.is_none());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn offline_dlss_component_install_is_refused_without_a_thread_or_socket() {
    let root = temp("offline-dlss");
    let mut app = app(&root);
    app.selected_backend = launcher_core::backend::BackendId::NativeLinux;
    assert!(!app.network_allowed);
    let _ = update(&mut app, Message::UpscalerInstallDlss);
    let status = app
        .status
        .as_ref()
        .expect("offline refusal must be visible");
    assert!(status.text.contains("XC2_OFFLINE"), "{}", status.text);
    assert!(app.upscaler_session.is_none());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn manifest_and_files_check_actions_report_without_network() {
    let root = temp("manifest");
    let mut app = app(&root);
    let _ = update(&mut app, Message::PerformAction("downloads.manifest"));
    let status = app.status.as_ref().unwrap();
    assert!(status.text.contains("DLSS") && status.text.contains("FSR"));

    let _ = update(
        &mut app,
        Message::PerformAction("downloads.upscaler_files_check"),
    );
    let status = app.status.as_ref().unwrap();
    assert!(status.text.contains("FSR upscaling"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn locale_refresh_reads_only_the_locales_folder() {
    let root = temp("locale");
    std::fs::create_dir_all(root.join("locales")).unwrap();
    std::fs::write(
        root.join("locales/de.json"),
        r#"{"code":"de","name":"Deutsch","strings":{"a":"b"}}"#,
    )
    .unwrap();
    let mut app = app(&root);
    let _ = update(&mut app, Message::LocaleRefresh);
    assert_eq!(app.locale.list().len(), 1);
    let _ = update(&mut app, Message::LocaleSelected("de".into()));
    assert_eq!(app.locale.active(), "de");
    let _ = std::fs::remove_dir_all(root);
}
