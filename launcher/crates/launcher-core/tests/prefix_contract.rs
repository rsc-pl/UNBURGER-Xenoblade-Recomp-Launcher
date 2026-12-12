// SPDX-License-Identifier: GPL-3.0-or-later
//! Prefix contract: one selection, one per-install prefix, four entry points.
//!
//! One selection must reach every entry point: Play, Setup and the headless prefill resolve the
//! same Proton, prefix and `STEAM_COMPAT_DATA_PATH`, all inside the install root. A second
//! selection (for example Steam Experimental with `~/.local/share/proton`) writes a different
//! prefix and its own `pfx.lock` in the home directory. The test drives the real resolution paths
//! (no game data, no recompilation, no shader regeneration, no socket):
//!
//! * `setup`: the generated managed-Proton harness wrapper and the prefill runner;
//! * `pipeline`: the runner environment that `--prepare-shaders` inherits;
//! * `play`: `ProtonBackend::discover` + `plan` + `prepare`;
//! * `safe mode`: the same plan, with `safe_mode` only adding mod suppression.
//!
//! Every one of them must name the same GE-Proton version, `WINEPREFIX` and
//! `STEAM_COMPAT_DATA_PATH`, all inside the install root.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::backend::proton::{ProtonBackend, ProtonOptions};
use launcher_core::backend::selection::{
    compat_data_path, migrate_legacy_prefix, prefix_path, resolve, CompatKind, MigrationOutcome,
    SelectionInputs,
};
use launcher_core::backend::{ExecutionBackend, InstallKind, LaunchRequest};
use launcher_core::setup::shader::{write_proton_runner, ShaderHarnessInputs};
use launcher_core::setup::{resolve_shader_harness, ShaderBackend};
use launcher_core::storage::StorageLayout;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "xc2-prefix-{tag}-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A managed-runner root with one active version, shaped like `ProtonManifest`.
fn managed_fixture(root: &Path, version: &str) -> PathBuf {
    let runner = root.join("runners").join(version);
    fs::create_dir_all(&runner).unwrap();
    fs::write(runner.join("proton"), b"#!/bin/sh\nexit 0\n").unwrap();
    fs::write(runner.join("version"), version).unwrap();
    let manifest = serde_json::json!({
        "schema": 1,
        "active": version,
        "previous": null,
        "updated_at": "2026-01-01T00:00:00Z",
        "versions": [{
            "version": version,
            "folder": version,
            "url": "https://example.invalid/archive.tar.gz",
            "sha512": "a".repeat(128),
            "installed_at": "2026-01-01T00:00:00Z",
            "source": "github:GloriousEggroll/proton-ge-custom",
            "size": 1,
            "archive_name": "archive.tar.gz",
            "release_notes": null
        }]
    });
    fs::write(
        root.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    runner
}

fn fake_umu(root: &Path) -> PathBuf {
    let umu = root.join("umu-run");
    fs::write(&umu, b"#!/bin/sh\nexit 0\n").unwrap();
    umu
}

/// Keep host binaries out of hermetic tests: an explicit missing path disables `PATH` discovery.
fn no_host_binaries(inputs: &mut SelectionInputs, root: &Path) {
    inputs.umu_run = Some(root.join("no-umu"));
    inputs.wine = Some(root.join("no-wine"));
}

#[test]
fn play_setup_prefill_and_safe_mode_share_one_selection_and_prefix() {
    let tmp = TempDir::new("shared");
    let install = tmp.0.join("XC2");
    fs::create_dir_all(&install).unwrap();
    fs::write(install.join("xc2_boot.exe"), b"MZ").unwrap();
    let managed_root = tmp.0.join("managed");
    let runner = managed_fixture(&managed_root, "GE-Proton11-17");
    let umu = fake_umu(&tmp.0);

    let options = ProtonOptions {
        umu_run: Some(umu.clone()),
        managed_proton_root: Some(managed_root.clone()),
        install_root: Some(install.clone()),
        wine: Some(tmp.0.join("no-wine")),
        home: Some(tmp.0.clone()),
        ..Default::default()
    };
    let layout = StorageLayout::proton_package(&install, prefix_path(&install, None));
    let target = layout.launch_target(InstallKind::Package);

    // Play resolves the selection and prepares the prefix before spawning anything.
    let backend = ProtonBackend::discover(&options, &target).unwrap();
    let selection = backend.selection().expect("Play keeps the selection");
    assert_eq!(selection.kind, CompatKind::Managed);
    assert_eq!(selection.version, "GE-Proton11-17");
    assert_eq!(selection.proton_dir.as_deref(), Some(runner.as_path()));
    assert_eq!(
        selection.wine_prefix,
        install.join("compatdata").join("pfx")
    );
    assert_eq!(selection.compat_data_path, install.join("compatdata"));
    assert!(!selection.wine_prefix.starts_with(tmp.0.join(".local")));
    assert!(!selection.summary().contains("Steam"));

    let state = backend.prepare(&target).unwrap().unwrap();
    assert!(state.prefix.is_dir());
    assert!(state.compat_data_path.is_dir());
    assert_eq!(state.prefix, selection.wine_prefix);
    assert!(
        !state.initialised,
        "the first real run initialises the registry"
    );

    let play = backend.plan(&target, &LaunchRequest::default()).unwrap();
    assert_eq!(
        play.env.get("WINEPREFIX").map(String::as_str),
        Some(selection.wine_prefix.to_string_lossy().as_ref())
    );
    assert_eq!(
        play.env.get("STEAM_COMPAT_DATA_PATH").map(String::as_str),
        Some(selection.compat_data_path.to_string_lossy().as_ref())
    );
    assert_eq!(
        play.env.get("PROTONPATH").map(String::as_str),
        Some(runner.to_string_lossy().as_ref())
    );
    assert_eq!(play.env.get("GAMEID").map(String::as_str), Some("0"));
    // Play never inherits the headless prefill/pipeline arguments.
    let rendered = play.args.join(" ");
    assert!(!rendered.contains("--prepare-shaders"));
    assert!(!rendered.contains("spirv_harness"));
    assert!(!rendered.contains("umu-harness"));
    assert!(!play.program.contains("spirv_harness"));

    // Safe mode is the same selection and prefix; it only suppresses mods.
    let safe = backend
        .plan(
            &target,
            &LaunchRequest {
                safe_mode: true,
                ..LaunchRequest::default()
            },
        )
        .unwrap();
    assert_eq!(
        safe.env.get("WINEPREFIX").map(String::as_str),
        Some(selection.wine_prefix.to_string_lossy().as_ref())
    );
    assert_eq!(
        safe.env.get("NXRT_FS_MODS").map(String::as_str),
        Some("__safe_mode_no_mods__")
    );

    // Setup/prefill: the generated runner and harness wrappers export the same two paths.
    let prefill = write_proton_runner(&install, &umu, &runner, None).unwrap();
    let prefill_script = fs::read_to_string(&prefill).unwrap();
    assert!(prefill_script.contains(&format!("WINEPREFIX='{}'", selection.wine_prefix.display())));
    assert!(prefill_script.contains(&format!(
        "STEAM_COMPAT_DATA_PATH='{}'",
        selection.compat_data_path.display()
    )));
    assert!(prefill_script.contains(&format!("PROTONPATH='{}'", runner.display())));
    assert!(!prefill_script.contains("Games/umu"));

    let windows_exe = install
        .join("tools")
        .join("spirv_harness")
        .join("spirv_harness.exe");
    fs::create_dir_all(windows_exe.parent().unwrap()).unwrap();
    fs::write(&windows_exe, b"MZ").unwrap();
    let harness = resolve_shader_harness(&ShaderHarnessInputs {
        install_root: &install,
        tools_root: None,
        explicit_native: None,
        windows_exe: Some(&windows_exe),
        umu_run: Some(&umu),
        proton_path: Some(&runner),
        custom_prefix: None,
        allow_managed_proton: true,
    })
    .unwrap();
    assert_eq!(harness.backend, ShaderBackend::ManagedProton);
    let harness_script = fs::read_to_string(&harness.executable).unwrap();
    assert!(harness_script.contains(&format!("WINEPREFIX='{}'", selection.wine_prefix.display())));
    // Setup names the same version Play selected.
    assert!(harness_script.contains(&format!("PROTONPATH='{}'", runner.display())));

    // The same inputs resolve the same version a second time (restart/persist).
    let again = resolve(&options.selection_inputs(&install)).unwrap();
    assert_eq!(again.version, selection.version);
    assert_eq!(again.wine_prefix, selection.wine_prefix);
}

#[test]
fn two_games_get_separate_prefixes_and_install_roots_stay_self_contained() {
    let tmp = TempDir::new("two-games");
    let xc2 = tmp.0.join("XC2");
    let xc3 = tmp.0.join("XC3");
    assert_eq!(prefix_path(&xc2, None), xc2.join("compatdata/pfx"));
    assert_eq!(prefix_path(&xc3, None), xc3.join("compatdata/pfx"));
    assert_ne!(prefix_path(&xc2, None), prefix_path(&xc3, None));
    assert_eq!(compat_data_path(&xc2, None), xc2.join("compatdata"));
    assert_eq!(compat_data_path(&xc3, None), xc3.join("compatdata"));
    // Shared runners are global: both installs select the same managed version.
    let managed_root = tmp.0.join("managed");
    let runner = managed_fixture(&managed_root, "GE-Proton11-17");
    for install in [&xc2, &xc3] {
        let mut inputs = SelectionInputs::for_install(install.clone(), Some(tmp.0.clone()));
        inputs.managed_root = Some(managed_root.clone());
        no_host_binaries(&mut inputs, &tmp.0);
        let selected = resolve(&inputs).unwrap();
        assert_eq!(selected.version, "GE-Proton11-17");
        assert_eq!(selected.proton_dir.as_deref(), Some(runner.as_path()));
        assert!(selected.wine_prefix.starts_with(install));
        assert!(selected.compat_data_path.starts_with(install));
    }
}

#[test]
fn advanced_custom_prefix_is_used_inside_the_selection_and_by_play() {
    let tmp = TempDir::new("custom");
    let install = tmp.0.join("XC2");
    fs::create_dir_all(&install).unwrap();
    fs::write(install.join("xc2_boot.exe"), b"MZ").unwrap();
    let custom = tmp.0.join("prefixes").join("xc2-alt");
    let managed_root = tmp.0.join("managed");
    managed_fixture(&managed_root, "GE-Proton11-17");
    let options = ProtonOptions {
        umu_run: Some(fake_umu(&tmp.0)),
        managed_proton_root: Some(managed_root),
        install_root: Some(install.clone()),
        wine_prefix: Some(custom.clone()),
        wine: Some(tmp.0.join("no-wine")),
        home: Some(tmp.0.clone()),
        ..Default::default()
    };
    let target =
        StorageLayout::proton_package(&install, &custom).launch_target(InstallKind::Package);
    let backend = ProtonBackend::discover(&options, &target).unwrap();
    let selection = backend.selection().unwrap();
    assert_eq!(selection.wine_prefix, custom);
    assert_eq!(selection.compat_data_path, tmp.0.join("prefixes"));
    assert_eq!(selection.custom_prefix.as_deref(), Some(custom.as_path()));
    let plan = backend.plan(&target, &LaunchRequest::default()).unwrap();
    assert_eq!(
        plan.env.get("WINEPREFIX").map(String::as_str),
        Some(custom.to_string_lossy().as_ref())
    );
}

#[test]
fn a_legacy_prefix_is_copied_kept_as_backup_and_never_touches_saves() {
    let tmp = TempDir::new("migrate");
    let install = tmp.0.join("XC2");
    let legacy = install.join("prefix");
    fs::create_dir_all(legacy.join("drive_c")).unwrap();
    fs::write(legacy.join("system.reg"), b"old registry").unwrap();
    fs::write(legacy.join("drive_c").join("user.dat"), b"user data").unwrap();
    fs::create_dir_all(install.join("save")).unwrap();
    fs::write(install.join("save").join("slot1.sav"), b"save data").unwrap();

    let first = migrate_legacy_prefix(&install, None).unwrap();
    assert!(matches!(first, MigrationOutcome::Migrated { .. }));
    let target = install.join("compatdata").join("pfx");
    assert_eq!(
        fs::read(target.join("system.reg")).unwrap(),
        b"old registry"
    );
    // The legacy tree is the backup; saves are untouched.
    assert!(legacy.join("system.reg").is_file());
    assert_eq!(
        fs::read(install.join("save").join("slot1.sav")).unwrap(),
        b"save data"
    );
    assert_eq!(
        migrate_legacy_prefix(&install, None).unwrap(),
        MigrationOutcome::AlreadyMigrated
    );
}

#[test]
fn steam_is_only_selected_with_an_explicit_backend_choice() {
    let tmp = TempDir::new("steam");
    let install = tmp.0.join("XC2");
    let steam_root = tmp.0.join("Steam");
    let proton = steam_root.join("steamapps/common/Proton Experimental");
    fs::create_dir_all(&proton).unwrap();
    fs::write(proton.join("proton"), b"#!/bin/sh\nexit 0\n").unwrap();
    fs::write(
        steam_root.join("steamapps/libraryfolders.vdf"),
        format!(
            "\"libraryfolders\"\n{{\n  \"0\"\n  {{\n    \"path\" \"{}\"\n  }}\n}}\n",
            steam_root.display()
        ),
    )
    .unwrap();

    let mut inputs = SelectionInputs::for_install(install.clone(), Some(tmp.0.clone()));
    inputs.managed_root = Some(tmp.0.join("empty-managed"));
    inputs.steam_root = Some(steam_root.clone());
    no_host_binaries(&mut inputs, &tmp.0);

    let error = resolve(&inputs).unwrap_err();
    assert!(error.0.contains("explicit choice"), "{}", error.0);

    inputs.steam_explicit = true;
    let selected = resolve(&inputs).unwrap();
    assert_eq!(selected.kind, CompatKind::Steam);
    // Even an explicit Steam choice keeps the prefix inside the install.
    assert_eq!(selected.wine_prefix, install.join("compatdata/pfx"));
    assert_eq!(selected.compat_data_path, install.join("compatdata"));
}
