// SPDX-License-Identifier: GPL-3.0-or-later
//! The game input a validated installation still carries.
//!
//! Once Setup has ingested a dump, the install owns `exefs/` and `romfs/`. A later maintenance
//! action (rebuild the shader cache, relink the game, resume an interrupted Setup) must reuse
//! that input instead of asking the player to pick or import the game again. The state is
//! derived from the installation itself on every start, game switch and rescan, so it survives a
//! launcher restart without copying anything.
//!
//! The four states the UI distinguishes:
//!
//! * [`InstallInputState::NewNeedsInput`]: nothing usable is installed; the player has to choose
//!   a dump, ExeFS/RomFS pair or package.
//! * [`InstallInputState::ValidImported`]: the installed ExeFS/RomFS (or a retained dump) passes
//!   the same archive/module checks Setup uses, so it can be passed to the pipeline as-is.
//! * [`InstallInputState::NeedsAttention`]: the root holds a partial installation (an executable,
//!   lift or payload) but the shared input is incomplete; an explicit choice is required.
//! * [`InstallInputState::DerivedOnly`]: the ingest evidence is complete even though no separate
//!   source folder is left; maintenance may rebuild derived artifacts without a new import.
//!
//! Nothing here writes, copies or re-imports. Identity, Build ID and module validation stay in
//! the doctor and ingest steps; this module only decides which already-present path to offer.

use std::path::{Path, PathBuf};

use crate::game::GameKind;

use super::GameInput;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallInputState {
    NewNeedsInput,
    ValidImported(GameInput),
    NeedsAttention(String),
    DerivedOnly(GameInput),
}

impl InstallInputState {
    /// The input a Setup run can use without asking the player, if any.
    pub fn input(&self) -> Option<&GameInput> {
        match self {
            Self::ValidImported(input) | Self::DerivedOnly(input) => Some(input),
            Self::NewNeedsInput | Self::NeedsAttention(_) => None,
        }
    }

    pub fn is_restorable(&self) -> bool {
        self.input().is_some()
    }
}

fn exefs_romfs(install_root: &Path) -> GameInput {
    GameInput::Exefs {
        exefs: install_root.join("exefs"),
        romfs: install_root.join("romfs"),
    }
}

fn dump_complete(dir: &Path, game: GameKind) -> bool {
    let profile = game.profile();
    let exefs = dir.join("exefs");
    let romfs = dir.join("romfs");
    let exefs_ok = profile
        .modules
        .iter()
        .all(|module| exefs.join(module).is_file());
    let romfs_ok = match profile.romfs_archive {
        Some(archive) => romfs.join(archive).is_file(),
        // XB1 has no verified RomFS archive name; the directory is the evidence.
        None => romfs.is_dir(),
    };
    exefs_ok && romfs_ok
}

fn dump_candidate(root: &Path, game: GameKind) -> Option<PathBuf> {
    // A flat dump has `exefs/` and `romfs/` beside each other; a `.nup` extraction keeps them
    // under `base/` with `dlc/` and `updates/` beside `base/`. Return the selected root in both
    // shapes so add-on lookup and the setup log keep the user-selected folder; the upstream
    // `--dump` argument resolves `base/` only when it invokes the engine.
    if dump_complete(root, game) || dump_complete(&root.join("base"), game) {
        return Some(root.to_path_buf());
    }
    None
}

/// Read-only restore of the input a validated install already carries.
pub fn restore(game: GameKind, install_root: &Path) -> InstallInputState {
    restore_for_target(game, install_root, crate::runtime::BuildTarget::LinuxGnu)
}

/// Read-only restore for an explicit target. A Windows-native installation proves its derived
/// input with the Windows executable and its own manifest, never with the ELF predicates.
pub fn restore_for_target(
    game: GameKind,
    install_root: &Path,
    build_target: crate::runtime::BuildTarget,
) -> InstallInputState {
    if super::orchestrator::ingest_complete(install_root, game) {
        return InstallInputState::ValidImported(exefs_romfs(install_root));
    }
    for dump in [install_root.join("dump"), install_root.join("nup_dump")] {
        if let Some(candidate) = dump_candidate(&dump, game) {
            return InstallInputState::ValidImported(GameInput::Dump(candidate));
        }
    }

    // Derived-only: the ingest step is already evidenced and a later maintenance action can run
    // without the original source folder. The ExeFS/RomFS paths are passed so an unexpected ingest
    // re-check fails with the missing input instead of treating the derived state as complete.
    let derived = match build_target {
        crate::runtime::BuildTarget::WindowsNative => {
            super::target_ready::link_ready(install_root, game, build_target)
                || super::target_ready::lift_ready(install_root, game, build_target)
                || install_root
                    .join(format!("{}.exe", game.profile().executable))
                    .is_file()
        }
        _ => match game {
            GameKind::Xc3 => {
                super::xb3::xb3_native_ready(install_root)
                    || super::xb3::xb3_lift_complete(install_root)
            }
            GameKind::Xc2 => {
                super::native_build::native_ready(install_root)
                    || super::cache::lift_is_reusable(install_root)
            }
            // The native XB1 link records its artifact beside the install, so a later maintenance
            // action can run after the original source folder is gone.
            GameKind::Xc1 => {
                super::xb1::xb1_native_ready(install_root)
                    || super::xb1::xb1_patched_exefs_complete(install_root)
            }
            // The native XBX link records its artifact beside the install, so a later maintenance
            // action can run after the original source folder is gone.
            GameKind::Xcx => {
                super::xcx::xcx_native_ready(install_root)
                    || super::xcx::xcx_patched_exefs_complete(install_root)
            }
        },
    };
    if derived {
        return InstallInputState::DerivedOnly(exefs_romfs(install_root));
    }

    if install_root.join("app").is_dir()
        || install_root.join("exefs").exists()
        || install_root.join("romfs").exists()
    {
        return InstallInputState::NeedsAttention(format!(
            "{} holds a partial installation, but its ExeFS/RomFS input is incomplete; choose the game folder again",
            install_root.display()
        ));
    }
    InstallInputState::NewNeedsInput
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "xc2-install-input-{}-{tag}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn write(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn complete_input(root: &Path, game: GameKind) {
        for module in game.profile().modules {
            write(&root.join("exefs").join(module), b"module");
        }
        match game.profile().romfs_archive {
            Some(archive) => write(&root.join("romfs").join(archive), b"archive"),
            None => write(&root.join("romfs").join("data.bin"), b"data"),
        }
    }

    #[test]
    fn a_completed_ingest_is_restored_without_an_import_step() {
        for game in [GameKind::Xc2, GameKind::Xc3, GameKind::Xc1] {
            let root = temp("ingested");
            complete_input(&root, game);
            let state = restore(game, &root);
            assert_eq!(
                state,
                InstallInputState::ValidImported(exefs_romfs(&root)),
                "{game}"
            );
            assert!(state.is_restorable());
        }
    }

    #[test]
    fn an_empty_root_needs_input() {
        let root = temp("empty");
        assert_eq!(
            restore(GameKind::Xc3, &root),
            InstallInputState::NewNeedsInput
        );
    }

    #[test]
    fn a_partial_install_needs_attention_instead_of_a_silent_reimport() {
        let root = temp("partial");
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::create_dir_all(root.join("exefs")).unwrap();
        match restore(GameKind::Xc3, &root) {
            InstallInputState::NeedsAttention(detail) => {
                assert!(detail.contains("incomplete"), "{detail}");
            }
            other => panic!("expected NeedsAttention, got {other:?}"),
        }
    }

    #[test]
    fn a_wrong_archive_is_not_accepted_as_input() {
        let root = temp("wrong-archive");
        write(&root.join("exefs/main"), b"module");
        for module in GameKind::Xc3.profile().modules {
            write(&root.join("exefs").join(module), b"module");
        }
        // XC2's archive in an XC3 root must not validate the input.
        write(&root.join("romfs/bf2.ard"), b"archive");
        assert!(!matches!(
            restore(GameKind::Xc3, &root),
            InstallInputState::ValidImported(_)
        ));
    }

    #[test]
    fn a_retained_dump_is_restored_at_its_root_with_the_sibling_addons() {
        let root = temp("retained-dump");
        let dump = root.join("nup_dump");
        let base = dump.join("base");
        for module in GameKind::Xc3.profile().modules {
            write(&base.join("exefs").join(module), b"module");
        }
        write(&base.join("romfs").join("bf3.ard"), b"archive");
        write(
            &dump
                .join("dlc")
                .join("010074F013263001")
                .join("romfs")
                .join("data.bin"),
            b"addon",
        );
        assert_eq!(
            restore(GameKind::Xc3, &root),
            InstallInputState::ValidImported(GameInput::Dump(dump.clone()))
        );
        let input = restore(GameKind::Xc3, &root).input().cloned().unwrap();
        assert!(
            crate::setup::addon_dirs_for_input(&input, &root)
                .into_iter()
                .any(|dir| dir == dump.join("dlc") && dir.is_dir()),
            "the restored input must keep the add-on folder beside base/"
        );
    }

    #[test]
    fn restore_never_creates_or_moves_a_file() {
        let root = temp("read-only");
        complete_input(&root, GameKind::Xc2);
        let before = listing(&root);
        let _ = restore(GameKind::Xc2, &root);
        assert_eq!(listing(&root), before);
    }

    fn listing(root: &Path) -> Vec<PathBuf> {
        let mut entries = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    pending.push(path.clone());
                }
                entries.push(path);
            }
        }
        entries.sort();
        entries
    }

    #[test]
    fn a_derived_install_can_run_maintenance_without_the_source_folder() {
        let root = temp("derived");
        write(&root.join("xc3_boot"), b"elf");
        for module in GameKind::Xc3.profile().modules {
            write(
                &root
                    .join("build/lift")
                    .join(module)
                    .join(format!("module_{module}.cpp")),
                b"// lifted",
            );
        }
        match restore(GameKind::Xc3, &root) {
            InstallInputState::DerivedOnly(input) => {
                assert!(matches!(input, GameInput::Exefs { .. }));
            }
            other => panic!("expected DerivedOnly, got {other:?}"),
        }
    }
}
