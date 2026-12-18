// SPDX-License-Identifier: GPL-3.0-or-later
//! Target-first readiness predicates shared by Setup, the GUI and Play.
//!
//! `BuildTarget` selects the authoritative artifact contract before the title selects the
//! executable name. A title-native ELF predicate must never judge a native Windows install, and
//! a Windows manifest path must never be checked with the ELF predicate.

use std::path::{Path, PathBuf};

use crate::game::GameKind;
use crate::runtime::BuildTarget;

/// The manifest the selected target's link predicate reads.
pub fn manifest_path(install_root: &Path, _game: GameKind, target: BuildTarget) -> PathBuf {
    match target {
        BuildTarget::LinuxGnu => install_root
            .join("build")
            .join("native")
            .join("install-manifest.json"),
        BuildTarget::WindowsNative => install_root
            .join("build")
            .join("native-windows")
            .join("install-manifest.json"),
        BuildTarget::WindowsGnu => install_root.join("build").join("install-manifest.json"),
    }
}

/// The boot executable the selected target's link predicate checks.
pub fn executable_path(install_root: &Path, game: GameKind, target: BuildTarget) -> PathBuf {
    match target {
        BuildTarget::LinuxGnu => install_root.join(game.profile().executable),
        BuildTarget::WindowsNative => {
            install_root.join(format!("{}.exe", game.profile().executable))
        }
        BuildTarget::WindowsGnu => install_root.join("xc2_boot.exe"),
    }
}

/// The authoritative link predicate for the selected target and title.
pub fn link_ready(install_root: &Path, game: GameKind, target: BuildTarget) -> bool {
    match target {
        BuildTarget::LinuxGnu => match game {
            GameKind::Xc3 => crate::setup::xb3::xb3_native_ready(install_root),
            GameKind::Xc2 => crate::setup::native_build::native_ready(install_root),
            GameKind::Xc1 => crate::setup::xb1::xb1_native_ready(install_root),
            GameKind::Xcx => crate::setup::xcx::xcx_native_ready(install_root),
        },
        BuildTarget::WindowsNative => {
            crate::setup::native_windows::link_current(install_root, game)
        }
        BuildTarget::WindowsGnu => {
            executable_path(install_root, game, target).is_file()
                && crate::setup::manifest::link_present(&manifest_path(install_root, game, target))
        }
    }
}

/// The authoritative lift predicate for the selected target and title.
pub fn lift_ready(install_root: &Path, game: GameKind, target: BuildTarget) -> bool {
    match target {
        BuildTarget::LinuxGnu => match game {
            GameKind::Xc3 => {
                crate::setup::xb3::xb3_lift_complete(install_root)
                    && crate::setup::xb3::xb3_lift_current(install_root)
            }
            GameKind::Xc2 => {
                crate::setup::cache::lift_is_reusable(install_root)
                    && crate::setup::native_build::native_lift_current(install_root)
            }
            GameKind::Xc1 => {
                crate::setup::xb1::xb1_patched_exefs_complete(install_root)
                    && crate::setup::xb1::xb1_lift_current(install_root)
            }
            GameKind::Xcx => {
                crate::setup::xcx::xcx_patched_exefs_complete(install_root)
                    && crate::setup::xcx::xcx_lift_current(install_root)
            }
        },
        BuildTarget::WindowsNative => {
            crate::setup::native_windows::lift_complete(install_root, game)
        }
        BuildTarget::WindowsGnu => match game {
            GameKind::Xc3 => crate::setup::xb3::xb3_lift_complete(install_root),
            GameKind::Xc2 => crate::setup::cache::lift_is_reusable(install_root),
            GameKind::Xc1 | GameKind::Xcx => false,
        },
    }
}
