// SPDX-License-Identifier: GPL-3.0-or-later
//! Native Linux backend selection and per-backend readiness.
//!
//! All fixtures live under `/tmp`; no process is spawned and no socket is opened. The headless
//! composition root supplies the real native backend (its capability probe reads only the
//! fixture), so the test exercises the same selection path as the Play page.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::backend::BackendId;
use launcher_gui::app::{update, App};
use launcher_gui::message::Message;
use launcher_gui::model::InstallState;
use launcher_gui::services::GuiServices;

fn temp(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "xc2-native-gui-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// The shared dump/lift/shader evidence both backends read, plus a native ELF and its manifest.
fn write_native_install(root: &Path) {
    std::fs::write(root.join("xc2_boot"), b"\x7fELF\x02\x01\x01\x00native").unwrap();
    std::fs::write(root.join("xc2_boot.exe"), b"MZ").unwrap();
    std::fs::create_dir_all(root.join("romfs")).unwrap();
    std::fs::write(root.join("romfs/bf2.ard"), b"archive").unwrap();

    let build = root.join("build");
    std::fs::create_dir_all(&build).unwrap();
    // The native link consumes these lifted modules, so the recorded lift must describe the
    // patched ExeFS this fixture links.
    for module in [
        "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
    ] {
        std::fs::create_dir_all(build.join("exefs-patched")).unwrap();
        std::fs::write(build.join("exefs-patched").join(module), b"module").unwrap();
    }
    std::fs::write(
        build.join("exefs-patched").join("m3_state.json"),
        br#"{"active":true}"#,
    )
    .unwrap();
    let lift = launcher_core::setup::native_build::native_lift(root)
        .expect("the fixture lift inputs are complete");
    std::fs::write(
        build.join("install-manifest.json"),
        format!(
            r#"{{"version":1,"lift":{},"link":"windows-link"}}"#,
            serde_json::to_string(&lift).unwrap()
        ),
    )
    .unwrap();
    std::fs::create_dir_all(build.join("native")).unwrap();
    let fingerprint =
        launcher_core::setup::native_artifacts::file_fingerprint(&root.join("xc2_boot"));
    let (size, artifact_sha) = fingerprint.split_once(':').unwrap();
    std::fs::write(
        build.join("native/install-manifest.json"),
        format!(
            r#"{{"version":1,"lift":{{"main":"done"}},"link":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","artifact":{{"size":{size},"sha256":"{artifact_sha}"}}}}"#
        ),
    )
    .unwrap();
    for module in [
        "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
    ] {
        let dir = build.join("lift").join(module);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("module_{module}.cpp")), "// lifted").unwrap();
    }
    let spirv = root.join("shader_cache").join("spirv");
    std::fs::create_dir_all(&spirv).unwrap();
    std::fs::write(spirv.join("prefill.spv"), b"spirv").unwrap();
    std::fs::write(spirv.join("results.tsv"), b"hash\tresources\nprefill\t\n").unwrap();
    std::fs::write(build.join("prefilled"), b"native discovery complete\n").unwrap();
    // Native readiness requires the executable's finished pipeline preparation, not only the
    // translated cache and the discovery marker. The launcher signature records the inputs the
    // runtime's marker was made for; without it the card can verify only the cache.
    std::fs::write(
        root.join("shader_cache").join("prepare.state"),
        b"key: scheme=3 programs=1 rasters=2 keys=0123456789abcdef keyrecords=1 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 1\nprepared: 1\nmissing: 0\nfailed: 0\ncomplete: 1\n",
    )
    .unwrap();
    launcher_core::setup::prepare_signature::write_signature(
        launcher_core::game::GameKind::Xc2,
        root,
        &root.join("xc2_boot"),
    )
    .unwrap();
}

fn app(root: &Path) -> App {
    let mut services = GuiServices::headless(root.to_path_buf());
    services.install_root_explicit = true;
    services.install_state = InstallState::Ready(root.to_path_buf());
    App::new(services)
}

#[test]
fn native_backend_is_selectable_and_readiness_follows_the_selection() {
    let root = temp("select");
    write_native_install(&root);
    let mut app = app(&root);

    assert_eq!(app.selected_backend, BackendId::Proton);
    assert_eq!(app.readiness.backend, Some(BackendId::Proton));
    // The headless composition root has no Proton runner, so the default target is not playable.
    assert!(!app.play_availability().enabled);

    let _ = update(&mut app, Message::BackendSelected(BackendId::NativeLinux));
    assert_eq!(app.selected_backend, BackendId::NativeLinux);
    assert_eq!(app.readiness.backend, Some(BackendId::NativeLinux));
    assert_eq!(app.target.executable, root.join("xc2_boot"));
    assert_eq!(
        app.layout.platform.manifest,
        root.join("build/native/install-manifest.json")
    );
    for id in [
        "backend",
        "executable",
        "manifest",
        "lift",
        "prefill",
        "rebuild",
    ] {
        assert_eq!(
            app.readiness.check(id).map(|check| check.ok),
            Some(true),
            "{id}: {:?}",
            app.readiness.play_reason()
        );
    }
    assert!(
        app.play_availability().enabled,
        "native readiness must enable Play: {:?}",
        app.readiness.play_reason()
    );

    // The choice is persisted in the launcher document, not inside the game tree.
    let text = std::fs::read_to_string(app.launcher_config_path.clone()).unwrap();
    assert!(text.contains("\"native-linux\""), "{text}");

    // Refresh keeps the selected backend instead of silently falling back to Proton.
    let _ = update(&mut app, Message::RefreshPreview);
    assert_eq!(app.selected_backend, BackendId::NativeLinux);

    // Switching back is lossless: the Proton target and its readiness are restored.
    let _ = update(&mut app, Message::BackendSelected(BackendId::Proton));
    assert_eq!(app.selected_backend, BackendId::Proton);
    assert_eq!(app.target.executable, root.join("xc2_boot.exe"));
    assert_eq!(app.readiness.backend, Some(BackendId::Proton));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn native_backend_without_an_elf_is_unavailable() {
    let root = temp("notelf");
    write_native_install(&root);
    std::fs::write(root.join("xc2_boot"), b"MZ").unwrap();
    let mut app = app(&root);
    let _ = update(&mut app, Message::BackendSelected(BackendId::NativeLinux));
    assert_eq!(app.selected_backend, BackendId::NativeLinux);
    let backend_check = app.readiness.check("backend").expect("backend check");
    assert!(!backend_check.ok);
    assert!(backend_check.detail.contains("not a native Linux ELF"));
    assert!(!app.play_availability().enabled);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn native_backend_requires_the_native_manifest_link() {
    let root = temp("nolink");
    write_native_install(&root);
    std::fs::write(
        root.join("build/native/install-manifest.json"),
        r#"{"version":1,"lift":{"main":"done"},"link":""}"#,
    )
    .unwrap();
    let mut app = app(&root);
    let _ = update(&mut app, Message::BackendSelected(BackendId::NativeLinux));
    let manifest = app.readiness.check("manifest").expect("manifest check");
    assert!(!manifest.ok, "an empty link is not evidence");
    assert!(!app.play_availability().enabled);
    let _ = std::fs::remove_dir_all(&root);
}
