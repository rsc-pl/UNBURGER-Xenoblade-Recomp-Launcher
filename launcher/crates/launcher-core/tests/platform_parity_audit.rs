// SPDX-License-Identifier: GPL-3.0-or-later
//! Focused cross-target launcher contract checks.
//!
//! These tests compare Native Linux and Native Windows layouts, shared target predicates, execution
//! mode defaults and release-asset selection without touching an installed game, a network or a
//! desktop session.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::backend::native_windows::NativeWindowsBackend;
use launcher_core::backend::{BackendId, ExecutionBackend, InstallKind};
use launcher_core::config::install_config::LauncherConfig;
use launcher_core::game::{GameKind, PROFILES};
use launcher_core::platform::native_windows::NativeWindowsLayout;
use launcher_core::platform::updates::{
    select_release_asset, ReleaseAsset, ReleaseInfo, ReleaseReject,
};
use launcher_core::runtime::BuildTarget;
use launcher_core::setup::{
    target_executable_path, target_lift_ready, target_link_ready, target_manifest_path,
};
use launcher_core::storage::StorageLayout;

static NEXT: AtomicU64 = AtomicU64::new(0);

fn temp(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "xc2-parity-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn native_target_layouts_share_game_data_and_isolate_artifacts_for_all_titles() {
    let root = temp("layouts");
    for profile in PROFILES {
        let install = root.join(profile.kind.id());
        let linux = StorageLayout::native_package_for(profile.kind, &install);
        let windows = StorageLayout::native_windows_package_for(profile.kind, &install);
        let native_windows = NativeWindowsLayout::for_game(profile.kind, &install);

        assert_eq!(linux.shared, windows.shared, "{}", profile.label);
        assert_eq!(linux.platform.target, BuildTarget::LinuxGnu);
        assert_eq!(windows.platform.target, BuildTarget::WindowsNative);
        assert_eq!(windows.platform.backend, BackendId::NativeWindows);
        assert_eq!(
            target_manifest_path(&install, profile.kind, BuildTarget::LinuxGnu),
            linux.platform.manifest
        );
        assert_eq!(
            target_manifest_path(&install, profile.kind, BuildTarget::WindowsNative),
            windows.platform.manifest
        );
        assert_eq!(
            target_executable_path(&install, profile.kind, BuildTarget::LinuxGnu),
            linux.platform.executable
        );
        assert_eq!(
            target_executable_path(&install, profile.kind, BuildTarget::WindowsNative),
            windows.platform.executable
        );
        assert_eq!(windows.platform.manifest, native_windows.manifest);
        assert_eq!(windows.platform.executable, native_windows.executable);
        assert_eq!(windows.platform.build_dir, native_windows.build_dir);
        assert_eq!(windows.platform.shader_cache, linux.platform.shader_cache);
        assert_ne!(
            windows.platform.manifest, linux.platform.manifest,
            "{} targets must not share a manifest",
            profile.label
        );
        assert_ne!(
            windows.platform.executable, linux.platform.executable,
            "{} targets must not share an executable",
            profile.label
        );

        // Empty installs are not complete for either target, and a decoy artifact in one target
        // never satisfies the other target's predicate.
        for target in [BuildTarget::LinuxGnu, BuildTarget::WindowsNative] {
            assert!(!target_link_ready(&install, profile.kind, target));
            assert!(!target_lift_ready(&install, profile.kind, target));
        }
        fs::create_dir_all(linux.platform.manifest.parent().unwrap()).unwrap();
        fs::write(
            &linux.platform.manifest,
            br#"{"version":1,"lift":{"main":"x"},"link":"abc"}"#,
        )
        .unwrap();
        fs::write(&linux.platform.executable, b"\x7fELF").unwrap();
        assert!(!target_link_ready(
            &install,
            profile.kind,
            BuildTarget::WindowsNative
        ));
        fs::create_dir_all(windows.platform.manifest.parent().unwrap()).unwrap();
        fs::write(&windows.platform.manifest, br#"{"version":1}"#).unwrap();
        fs::write(&windows.platform.executable, b"MZ").unwrap();
        assert!(!target_link_ready(
            &install,
            profile.kind,
            BuildTarget::LinuxGnu
        ));
        let _ = fs::remove_dir_all(&install);
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn native_windows_backend_and_layout_name_the_same_target_for_every_title() {
    let root = temp("backend");
    let backend = NativeWindowsBackend::new();
    assert_eq!(backend.id(), BackendId::NativeWindows);
    assert_eq!(backend.id().build_target(), BuildTarget::WindowsNative);
    for profile in PROFILES {
        let install = root.join(profile.kind.id());
        let layout = StorageLayout::native_windows_package_for(profile.kind, &install);
        let target = layout.launch_target(InstallKind::Package);
        assert_eq!(target.executable, layout.platform.executable);
        assert_eq!(target.run_dir, layout.shared.root);
        assert_eq!(target.shader_cache, layout.platform.shader_cache);
        assert_eq!(target.nxrt_ini, layout.shared.config);
        assert_eq!(
            target.launch_env.as_deref(),
            Some(layout.shared.launch_env.as_path())
        );
        let capability = backend.capability(&target);
        assert!(
            !capability.available,
            "{} empty install must not report a ready Windows backend",
            profile.label
        );
        let _ = fs::remove_dir_all(&install);
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn execution_mode_defaults_follow_the_host_for_all_four_titles() {
    let config = LauncherConfig::default();
    for profile in PROFILES {
        let linux = config.execution_mode(profile.kind, true);
        assert_eq!(linux.backend, BackendId::NativeLinux, "{}", profile.label);
        let windows = config.execution_mode(profile.kind, false);
        assert_eq!(
            windows.backend,
            BackendId::NativeWindows,
            "{}",
            profile.label
        );
        assert_eq!(linux.notice, None);
        assert_eq!(windows.notice, None);
    }

    // An explicit per-game choice overrides the default on either host.
    let mut explicit = LauncherConfig::default();
    explicit
        .game_backends
        .insert(GameKind::Xc3.id().to_string(), "native-windows".into());
    assert_eq!(
        explicit.execution_mode(GameKind::Xc3, true).backend,
        BackendId::NativeWindows
    );
    explicit
        .game_backends
        .insert(GameKind::Xc3.id().to_string(), "native-linux".into());
    assert_eq!(
        explicit.execution_mode(GameKind::Xc3, false).backend,
        BackendId::NativeLinux
    );
}

fn release_with_assets(names: &[&str]) -> ReleaseInfo {
    ReleaseInfo {
        tag_name: "v0.4.1".into(),
        draft: false,
        prerelease: false,
        assets: names
            .iter()
            .map(|name| ReleaseAsset {
                name: (*name).into(),
                size: 1,
                digest: Some(format!("sha256:{}", "a".repeat(64))),
                browser_download_url: format!("https://example.invalid/{name}"),
                state: Some("uploaded".into()),
            })
            .collect(),
    }
}

#[test]
fn launcher_release_asset_selection_is_host_specific_but_validation_is_shared() {
    let windows_name = "Xenoblade-Recomp-Launcher-0.4.1.0-windows-x64.zip";
    let linux_name = "Xenoblade-Recomp-Launcher-0.4.1.0-x86_64.AppImage";
    let both = release_with_assets(&[linux_name, windows_name]);

    let windows = select_release_asset("windows", "x86_64", &both).unwrap();
    assert_eq!(windows.asset, windows_name);
    let linux = select_release_asset("linux", "x86_64", &both).unwrap();
    assert_eq!(linux.asset, linux_name);
    assert_eq!(windows.version, linux.version);
    assert_eq!(linux.version, "0.4.1.0");
    assert_eq!(
        select_release_asset("macos", "x86_64", &both),
        Err(ReleaseReject::NoMatchingAsset)
    );

    // Shared rejection rules apply on both hosts.
    for host in ["windows", "linux"] {
        let mut missing_digest = both.clone();
        missing_digest.assets[0].digest = None;
        missing_digest.assets[1].digest = None;
        assert_eq!(
            select_release_asset(host, "x86_64", &missing_digest),
            Err(ReleaseReject::MissingDigest)
        );
        let mut insecure = both.clone();
        for asset in &mut insecure.assets {
            asset.browser_download_url = "http://example.invalid/release".into();
        }
        assert_eq!(
            select_release_asset(host, "x86_64", &insecure),
            Err(ReleaseReject::NonHttps)
        );
        let mut prerelease = both.clone();
        prerelease.prerelease = true;
        assert_eq!(
            select_release_asset(host, "x86_64", &prerelease),
            Err(ReleaseReject::UnstableRelease)
        );
    }
}
