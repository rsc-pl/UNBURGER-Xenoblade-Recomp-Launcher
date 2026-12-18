// SPDX-License-Identifier: GPL-3.0-or-later
//! Cross-title contracts for the game profile registry and the native target descriptors.
//!
//! The launcher profile and `runtime-native/targets/<id>/target.json` are separate sources of
//! truth for the same title. These tests read both and fail when a title is registered without a
//! matching target, when the identity facts disagree, or when a package check omits a shipped
//! title. No game data, process or network access is involved.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use launcher_core::backend::BackendId;
use launcher_core::config::install_config::{ExecutionModeSource, LauncherConfig};
use launcher_core::game::{GameKind, PROFILES};
use launcher_core::sched::SchedPolicy;
use launcher_core::setup::archive_shaders::native_shaders_complete;
use launcher_core::setup::prepare_signature::{prepare_paths, prepare_state_path, write_signature};
use launcher_core::storage::StorageLayout;
use serde_json::Value;

/// The repository root, three levels above the crate manifest directory.
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("the crate lives below the repository root")
        .to_path_buf()
}

/// Every `runtime-native/targets/<id>/target.json`, in directory order.
fn target_descriptors() -> Vec<(PathBuf, Value)> {
    let targets = repo_root().join("runtime-native").join("targets");
    let mut files: Vec<PathBuf> = fs::read_dir(&targets)
        .expect("runtime-native/targets is readable")
        .flatten()
        .map(|entry| entry.path().join("target.json"))
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|path| {
            let text = fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
            let json = serde_json::from_str(&text)
                .unwrap_or_else(|error| panic!("{} is not valid JSON: {error}", path.display()));
            (path, json)
        })
        .collect()
}

fn hex_u64(value: &Value, key: &str) -> u64 {
    let text = value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("target descriptor has no string {key}"));
    u64::from_str_radix(text.trim_start_matches("0x"), 16)
        .unwrap_or_else(|error| panic!("{key} {text:?} is not hexadecimal: {error}"))
}

#[test]
fn four_titles_are_registered_and_the_existing_order_is_stable() {
    assert_eq!(
        GameKind::ALL.len(),
        4,
        "the launcher library must list every shipped title"
    );
    assert_eq!(PROFILES.len(), GameKind::ALL.len());

    // The three titles that existed before the fourth one keep their order. A player's stored
    // selection and the library page therefore do not move when another title is added.
    let ids: Vec<&str> = GameKind::ALL.iter().map(|game| game.id()).collect();
    assert_eq!(&ids[..3], &["xb2", "xb3", "xb1de"]);

    let mut seen_ids = BTreeSet::new();
    for game in GameKind::ALL {
        let profile = game.profile();
        assert_eq!(profile.kind, game);
        assert!(
            seen_ids.insert(profile.kind.id()),
            "duplicate id {}",
            profile.kind.id()
        );
        assert!(profile.runtime_available);
        assert!(game.launcher_available());
        assert!(game.setup_available());
        assert_eq!(Some(profile.kind), GameKind::from_id(profile.kind.id()));
    }

    // Only the Windows/Zig title offers Proton. A profile that gains the flag without a real
    // target would make the launcher offer an execution mode that cannot start.
    let proton: Vec<&str> = GameKind::ALL
        .iter()
        .filter(|game| game.supports_proton())
        .map(|game| game.id())
        .collect();
    assert_eq!(proton, ["xb2"]);
}

#[test]
fn each_title_has_one_matching_runtime_target() {
    let targets = target_descriptors();
    assert_eq!(
        targets.len(),
        4,
        "runtime-native/targets must describe exactly the four shipped titles"
    );

    let mut matched_targets = BTreeSet::new();
    for game in GameKind::ALL {
        let profile = game.profile();
        let matches: Vec<&(PathBuf, Value)> = targets
            .iter()
            .filter(|(_, target)| {
                target
                    .pointer("/linux_target/executable")
                    .and_then(Value::as_str)
                    == Some(profile.executable)
            })
            .collect();
        assert_eq!(
            matches.len(),
            1,
            "{} ({}) must have exactly one target whose linux executable is that name",
            profile.label,
            profile.executable
        );

        let (path, target) = matches[0];
        let id = target
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{} has no id", path.display()));
        assert!(
            matched_targets.insert(id.to_string()),
            "target {id} matches more than one profile"
        );
        assert_eq!(
            target.get("platform").and_then(Value::as_str),
            Some("Switch2")
        );
        assert_eq!(hex_u64(target, "base_title_id"), profile.base_title_id);
        assert_eq!(
            hex_u64(target, "recompiled_program_id"),
            profile.program_title_id
        );

        let build_id = target
            .get("main_build_id")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{} has no main_build_id", path.display()))
            .to_ascii_lowercase();
        assert_eq!(build_id, profile.main_build_id());

        let builder = target
            .pointer("/linux_target/builder")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{} has no linux builder", path.display()));
        assert!(
            repo_root().join(builder).is_file(),
            "the builder {} does not exist",
            builder
        );
        assert_eq!(
            target
                .pointer("/linux_target/target")
                .and_then(Value::as_str),
            Some("x86_64-unknown-linux-gnu")
        );

        let modules: Vec<&str> = target["modules"]
            .as_array()
            .unwrap_or_else(|| panic!("{} has no modules", path.display()))
            .iter()
            .filter_map(|module| module.get("name").and_then(Value::as_str))
            .collect();
        for required in ["main", "sdk", "rtld"] {
            assert!(
                modules.contains(&required),
                "{} target does not list module {required}",
                profile.label
            );
        }
        let target_modules: BTreeSet<&str> = modules.into_iter().collect();
        let profile_modules: BTreeSet<&str> = profile.modules.iter().copied().collect();
        assert_eq!(
            target_modules, profile_modules,
            "{} launcher and target disagree on the ExeFS modules",
            profile.label
        );

        let archive = target
            .pointer("/romfs/main_archive")
            .and_then(Value::as_str);
        assert_eq!(
            archive, profile.romfs_archive,
            "{} launcher and target disagree on the RomFS archive",
            profile.label
        );

        if let Some(manifest) = target.get("manifest") {
            assert_eq!(
                manifest.get("target_isolated").and_then(Value::as_bool),
                Some(true),
                "{} shares its artifact tree with another target",
                profile.label
            );
        }
        if let Some(unburger) = target.get("unburger") {
            assert_eq!(
                unburger.get("ips_before_lift").and_then(Value::as_bool),
                Some(true),
                "{} would lift before the UNBURGER patch",
                profile.label
            );
        }
    }
    assert_eq!(matched_targets.len(), 4);
}

#[test]
fn the_launcher_package_verifies_every_title_builder() {
    let root = repo_root();
    let script =
        fs::read_to_string(root.join("build-appimage.sh")).expect("build-appimage.sh is readable");
    for (_, target) in target_descriptors() {
        let builder = target
            .pointer("/linux_target/builder")
            .and_then(Value::as_str)
            .expect("every target has a linux builder");
        assert!(
            root.join(builder).is_file(),
            "the builder {} is missing",
            builder
        );
        assert!(
            script.contains(builder),
            "build-appimage.sh does not verify the packaged {builder}"
        );
    }
}

#[test]
fn the_launcher_package_carries_the_licence_notices() {
    // The AppImage is the distributed artifact. Its payload must carry the licence and notice files
    // for the launcher, the shader harness and the native runtime, not only the source closure.
    let root = repo_root();
    let script =
        fs::read_to_string(root.join("build-appimage.sh")).expect("build-appimage.sh is readable");
    for required in [
        "install -m 0644 \"$ROOT/LICENSE\"",
        "install -m 0644 \"$ROOT/THIRD_PARTY_NOTICES.md\"",
        "\"$ROOT\"/shader-harness/licenses/*",
        "-cf - runtime-native",
        "shader-harness/licenses",
    ] {
        assert!(
            script.contains(required),
            "build-appimage.sh must install the licence closure: missing {required:?}"
        );
    }
    assert!(
        root.join("LICENSE").is_file(),
        "the root licence is missing"
    );
    assert!(
        root.join("THIRD_PARTY_NOTICES.md").is_file(),
        "the root third-party notices are missing"
    );
    assert!(
        root.join("runtime-native/LICENSE").is_file(),
        "the runtime licence is missing"
    );
    assert!(
        root.join("runtime-native/THIRD_PARTY_NOTICES.md").is_file(),
        "the runtime third-party notices are missing"
    );
    let harness_licenses: Vec<_> = fs::read_dir(root.join("shader-harness/licenses"))
        .expect("the shader-harness licence directory is readable")
        .flatten()
        .filter(|entry| entry.path().is_file())
        .collect();
    assert!(
        !harness_licenses.is_empty(),
        "the shader-harness licence texts are missing"
    );
}

#[test]
fn launcher_state_is_per_title_and_forgetting_one_keeps_the_others() {
    let mut config = LauncherConfig::default();
    let base = std::env::temp_dir().join("xc2-cross-title-contract");
    for (index, game) in GameKind::ALL.iter().enumerate() {
        let root = base.join(game.id());
        config.select_for_game(&root, game.id(), game.label(), 10 + index as u64);
        config.set_sched_policy(game.id(), SchedPolicy::CacheRich);
        config
            .game_backends
            .insert(game.id().to_string(), "native-linux".to_string());
        config.remember_nup_source(game.id(), &root.join("game.nup"));
    }

    let active = *GameKind::ALL.last().unwrap();
    config.set_active_game(active.id());
    let before: Vec<_> = GameKind::ALL
        .iter()
        .map(|game| {
            (
                game.id(),
                config.root_for(game.id()).map(Path::to_path_buf),
                config.sched_policy_for(game.id()),
                config.game_backends.get(game.id()).cloned(),
                config.nup_source_for(game.id()).map(Path::to_path_buf),
            )
        })
        .collect();

    let removed = GameKind::ALL[0];
    config.forget_game(removed.id());

    assert!(config.root_for(removed.id()).is_none());
    assert_eq!(config.sched_policy_for(removed.id()), SchedPolicy::Default);
    assert!(config.nup_source_for(removed.id()).is_none());
    assert_eq!(config.active_game_kind(), Some(active));

    for (index, game) in GameKind::ALL.iter().enumerate().skip(1) {
        assert_eq!(
            (
                game.id(),
                config.root_for(game.id()).map(Path::to_path_buf),
                config.sched_policy_for(game.id()),
                config.game_backends.get(game.id()).cloned(),
                config.nup_source_for(game.id()).map(Path::to_path_buf),
            ),
            before[index],
            "forgetting {} changed {}",
            removed.id(),
            game.id()
        );
    }
}

#[test]
fn execution_mode_defaults_to_native_and_never_offers_an_unimplemented_backend() {
    let mut config = LauncherConfig::default();
    for game in GameKind::ALL {
        let choice = config.execution_mode(game, true);
        assert_eq!(choice.backend, BackendId::NativeLinux);
        assert_eq!(choice.source, ExecutionModeSource::Default);
        assert!(choice.notice.is_none());
    }

    for game in GameKind::ALL {
        config
            .game_backends
            .insert(game.id().to_string(), "proton".to_string());
        let choice = config.execution_mode(game, true);
        if game.supports_proton() {
            assert_eq!(choice.backend, BackendId::Proton);
            assert!(choice.notice.is_none());
        } else {
            assert_eq!(
                choice.backend,
                BackendId::NativeLinux,
                "{} has no Windows target and must not run through Proton",
                game.label()
            );
            assert!(choice.notice.is_some());
        }
        config.game_backends.clear();
    }
}

#[test]
fn every_title_resolves_its_own_executable_and_prepare_artifacts() {
    let mut executables = BTreeSet::new();
    let mut save_folders = BTreeSet::new();
    let mut families = BTreeSet::new();

    for game in GameKind::ALL {
        let profile = game.profile();
        let install = std::env::temp_dir()
            .join("xc2-cross-title-contract")
            .join(game.id());
        let layout = StorageLayout::native_package_for(game, &install);
        assert_eq!(layout.platform.executable, install.join(profile.executable));
        assert_eq!(layout.shared.save, install.join("save"));
        assert!(executables.insert(profile.executable));
        assert!(save_folders.insert(profile.save_folder));
        assert!(families.insert(profile.base_title_id >> 16));

        let (keys, cache) = prepare_paths(game, &install);
        assert!(
            keys.starts_with(&install),
            "{} keys escape the install",
            game.label()
        );
        assert!(
            cache.starts_with(&install),
            "{} cache escapes the install",
            game.label()
        );
    }
}

#[test]
fn install_root_inference_distinguishes_the_fourth_title() {
    // `native_shaders_complete` infers the title from the executable beside the install root.
    // An XBX root must not be read as XC2 when a preparation artifact happens to exist under
    // XC2's `work/native` directory, and the XBX root-level key file must select XBX.
    let marker = "key: scheme=4 programs=2 rasters=2 keys=0123456789abcdef keyrecords=7 gpu=GPU driver=1 api=2 cache=abc salt=\n\
                  programs: 2\nprepared: 2\nmissing: 0\nfailed: 0\nseconds: 0.1\ncomplete: 1\n";
    let root = std::env::temp_dir().join(format!("xc2-cross-title-infer-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("shader_cache/spirv")).unwrap();
    fs::create_dir_all(root.join("build")).unwrap();
    fs::create_dir_all(root.join("romfs")).unwrap();
    fs::write(root.join("romfs/sts.ard"), b"archive").unwrap();
    fs::create_dir_all(root.join("work/native")).unwrap();
    fs::write(root.join("xcx_boot"), b"\x7fELFfixture").unwrap();
    fs::write(root.join("shader_cache/spirv/base.spv"), b"spv").unwrap();
    fs::write(
        root.join("shader_cache/spirv/results.tsv"),
        b"hash\tgroup\tstage\nbase\t.\tvertex\n",
    )
    .unwrap();
    fs::write(root.join("build/prefilled"), b"fixture\n").unwrap();
    fs::write(prepare_state_path(&root), marker.as_bytes()).unwrap();
    fs::write(
        root.join("work/native/pipeline_keys.bin"),
        b"NXPKEYS2fixture-records",
    )
    .unwrap();
    fs::write(root.join("work/native/pipeline_cache.bin"), b"cache").unwrap();
    write_signature(GameKind::Xc2, &root, &root.join("xcx_boot")).unwrap();
    assert!(
        !native_shaders_complete(&root),
        "an XBX install must not be read as an XC2 install"
    );

    fs::write(root.join("pipeline_keys.bin"), b"NXPKEYS2fixture-records").unwrap();
    fs::write(root.join("pipeline_cache.bin"), b"cache").unwrap();
    write_signature(GameKind::Xcx, &root, &root.join("xcx_boot")).unwrap();
    assert!(
        native_shaders_complete(&root),
        "an XBX install must resolve its own root-level preparation artifacts"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn title_identity_families_do_not_overlap() {
    for (index, left) in GameKind::ALL.iter().enumerate() {
        for right in GameKind::ALL.iter().skip(index + 1) {
            let left_profile = left.profile();
            let right_profile = right.profile();
            assert_ne!(left_profile.label, right_profile.label);
            assert_ne!(left_profile.title, right_profile.title);
            assert_ne!(left_profile.executable, right_profile.executable);
            assert_ne!(left_profile.save_folder, right_profile.save_folder);
            assert_ne!(
                left_profile.base_title_id >> 16,
                right_profile.base_title_id >> 16,
                "{} and {} share a title family",
                left_profile.label,
                right_profile.label
            );
            assert!(
                !left_profile.matches_title_id(right_profile.base_title_id),
                "{} claims {}'s title id",
                left_profile.label,
                right_profile.label
            );
            assert!(
                !right_profile.matches_title_id(left_profile.base_title_id),
                "{} claims {}'s title id",
                right_profile.label,
                left_profile.label
            );
        }
    }
}
