// SPDX-License-Identifier: GPL-3.0-or-later
//! GUI and service composition checks for UNBURGER discovery.
//!
//! The same synthetic XB3 install is opened with the stored `native-linux` and `native-windows`
//! backends. Each run reads the installed manifest through the composition root and uses the real
//! current release metadata fixture through a fresh release cache, so no socket is opened.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::backend::BackendId;
use launcher_core::config::install_config::LauncherConfig;
use launcher_core::game::GameKind;
use launcher_core::proton_manager::XdgRoots;
use launcher_gui::app::App;
use launcher_gui::model::UnburgerUpdateView;
use launcher_gui::services::GuiServices;
use launcher_unburger::profile::GithubRelease;
use launcher_unburger::update::{
    evaluate_update, now_secs, write_cache, InstalledUpdateFacts, UpdateAvailability, UpdatePolicy,
    UpdateTitle,
};
use launcher_unburger::xb3::{write_manifest, Xb3Installed, Xb3Manifest, Xb3Paths};
use launcher_unburger::{UnburgerUpdateSession, UpdateTarget, XB3_REPO, XB3_TARGET_BUILD_ID_40};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn temp(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "xc2-gui-unburger-discovery-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn xb3_catalog() -> Vec<GithubRelease> {
    let text = include_str!("../../launcher-unburger/tests/data/current-releases.json");
    let catalogs: BTreeMap<String, Vec<GithubRelease>> =
        serde_json::from_str(text).expect("release fixture parses");
    catalogs
        .get("xc3")
        .cloned()
        .expect("the fixture has an XB3 catalog")
}

fn write_installed_xb3(root: &std::path::Path) {
    let paths = Xb3Paths::new(root);
    fs::create_dir_all(paths.install_root.join("exefs")).unwrap();
    fs::create_dir_all(paths.install_root.join("mods")).unwrap();
    fs::create_dir_all(paths.install_root.join("save")).unwrap();
    let manifest = Xb3Manifest {
        schema: 1,
        provider: XB3_REPO.into(),
        repo_url: launcher_unburger::XB3_REPO_URL.into(),
        target_game_version: "3.0.0".into(),
        target_build_id: XB3_TARGET_BUILD_ID_40.into(),
        installed: Some(Xb3Installed {
            version: "v0.5.0".into(),
            release_tag: "v0.5.0".into(),
            asset_name: "Xenoblade-3-Unburger-Switch2-0.5.0.zip".into(),
            source: "github-release".into(),
            archive_sha256: "0".repeat(64),
            archive_bytes: 1,
            payload_sha256: "0".repeat(64),
            romfs_sha256: "0".repeat(64),
            ips: Vec::new(),
            target_build_id: XB3_TARGET_BUILD_ID_40.into(),
            game_version: "3.0.0".into(),
            mod_name: "UNBURGER".into(),
            enabled: true,
            required_language: "Japanese".into(),
            bdat_files: 4200,
            sortkey_present: true,
            installed_at: "1797105245".into(),
            update_policy: UpdatePolicy::LatestCompatible,
        }),
        previous: None,
        language: Default::default(),
    };
    write_manifest(&paths.manifest, &manifest).unwrap();
    write_cache(
        &paths.work.join("update-check-xc3.json"),
        XB3_REPO,
        &xb3_catalog(),
        now_secs(),
    )
    .unwrap();
}

#[test]
fn xb3_discovery_reads_the_installed_manifest_and_current_catalog_for_both_backends() {
    for (backend_id, backend) in [
        ("native-linux", BackendId::NativeLinux),
        ("native-windows", BackendId::NativeWindows),
    ] {
        let root = temp(backend_id);
        let install = root.join("C3");
        write_installed_xb3(&install);
        let config_path = root.join("launcher.json");
        let mut config = LauncherConfig::default();
        config.select_for_game(&install, "xb3", "C3", 1);
        config.game_backends.insert("xb3".into(), backend_id.into());
        config.save(&config_path).unwrap();

        let xdg = XdgRoots::resolve(&root, None, None, None, None);
        let services = GuiServices::for_game_root_with_config(
            install.clone(),
            GameKind::Xc3,
            true,
            config_path,
            xdg,
        );
        let mut app = App::new(services);
        assert_eq!(app.selected_game, GameKind::Xc3, "{backend_id}");
        assert_eq!(app.selected_backend, backend, "{backend_id}");
        let expected_manifest = match backend {
            BackendId::NativeLinux => launcher_core::setup::target_manifest_path(
                &install,
                GameKind::Xc3,
                launcher_core::runtime::BuildTarget::LinuxGnu,
            ),
            BackendId::NativeWindows => launcher_core::setup::target_manifest_path(
                &install,
                GameKind::Xc3,
                launcher_core::runtime::BuildTarget::WindowsNative,
            ),
            BackendId::Proton => unreachable!(),
        };
        assert_eq!(app.layout.platform.manifest, expected_manifest);

        // The composition root reads build/xb3-unburger.json independently of the target layout.
        assert_eq!(app.translation.installed_version(), Some("v0.5.0"));
        let installed = app.translation.xb3_installed.as_ref().unwrap();
        assert!(installed.enabled);
        assert!(app.translation.uses_translation());

        // A fresh cache answers the automatic check without a network request and reports V0.6.0.
        let target = UpdateTarget::Xc3 {
            paths: Xb3Paths::new(install.clone()),
            python: PathBuf::new(),
            payload_root: install.clone(),
        };
        let check = UnburgerUpdateSession::new(target).check(false);
        assert!(check.from_cache, "{backend_id}");
        assert_eq!(check.update_tag(), Some("V0.6.0"), "{backend_id}");
        assert!(check.error.is_none(), "{backend_id}: {:?}", check.error);
        assert!(check.update_available(), "{backend_id}");

        app.network_allowed = true;
        app.unburger_update_check = Some(check.clone());
        app.translation.update = UnburgerUpdateView::from_check(&check, false, false);
        assert!(app.translation.update.available);
        assert!(app.translation.update.can_update);
        assert!(app.translation.update.status.contains("V0.6.0"));
        let overview = app.overview();
        assert!(
            overview.translation.contains("V0.6.0"),
            "{backend_id}: {}",
            overview.translation
        );
        let availability = app.unburger_download_availability();
        assert!(
            availability.update.enabled,
            "{backend_id}: {:?}",
            availability.update.reason
        );
        assert!(availability.force_update.enabled, "{backend_id}");
        let _ = fs::remove_dir_all(&root);
    }
}

#[test]
fn pinned_and_local_views_show_the_discovered_release_without_offering_replacement() {
    let releases = xb3_catalog();
    let facts = InstalledUpdateFacts {
        title: UpdateTitle::Xc3,
        version: "v0.5.0".into(),
        release_tag: "v0.5.0".into(),
        enabled: true,
        source: "github-release".into(),
    };
    for policy in [
        UpdatePolicy::Pinned("v0.5.0".into()),
        UpdatePolicy::LocalArchive,
    ] {
        let check = evaluate_update(XB3_REPO, Some(&facts), &policy, &releases, 100, false, None);
        assert!(matches!(
            check.availability,
            UpdateAvailability::Pinned { .. } | UpdateAvailability::LocalArchive { .. }
        ));
        assert_eq!(check.latest.as_deref(), Some("V0.6.0"));
        assert!(!check.update_available());
        let view = UnburgerUpdateView::from_check(&check, false, false);
        assert!(!view.available);
        assert!(!view.can_update);
        assert_eq!(view.latest.as_deref(), Some("V0.6.0"));
        assert!(view.status.contains("V0.6.0"));
        assert_eq!(
            view.notes_url.as_deref(),
            Some("https://github.com/rsc-pl/Xenoblade-3-Unburger/releases/tag/V0.6.0")
        );
    }
}
