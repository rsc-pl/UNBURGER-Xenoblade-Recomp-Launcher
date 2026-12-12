// SPDX-License-Identifier: GPL-3.0-or-later
//! Mod layout. Mods are runtime-neutral: RomFS overlays, ExeFS code patches and DMNT cheats are
//! consumed by the game build, not by the execution backend. A future native backend must read
//! the same folder instead of keeping a second copy.
//!
//! Facts preserved from upstream v0.3.6:
//! * `mods/<name>/mod.json`: optional metadata/options (`name`, `version`, `game`, `author`,
//!   `description`, `options`).
//! * `mods/<name>/romfs/`: loose files override matching `bf2.ard` entries.
//! * `mods/<name>/exefs/`: `.ips`/`.pchtxt` code patches; applying them requires a link rebuild.
//! * `mods/<name>/cheats/8BEF68ED1EEBC24B.txt`: DMNT cheats for the 3.0.1 `main`.
//! * Top of `[mods] order` is highest priority.
//! * Runtime keys: `[fs] mods`, `[mods] order`, `[mods] disabled`, `[mods] pending_rebuild`.
//! * NS2 3.0.1 `common.bdat` has 926 tables; the NS1 844-table file is rejected.

use std::path::{Path, PathBuf};

use crate::storage::SharedLayout;

pub mod cheat;
pub mod conflicts;
pub mod importer;
pub mod inspect;
pub mod manager;
pub mod options;
pub mod patch;
pub mod state;

pub use inspect::{
    compute_snapshot, discover_mod_folders, read_mod_log, rebuild_plan, ModItem, ModKind,
    ModLogView, ModsPaths, ModsSnapshot, RebuildPlan, RebuildPolicy, SafeModePlan, SAFE_MODE_MODS,
};
pub use manager::{DeleteResult, ImportResult, ModsError, ModsManager, MoveDirection};

/// Names that the runtime and the setup engine agree on. Not configurable; changing them would
/// break compatibility with an upstream install.
pub const MOD_METADATA: &str = "mod.json";
pub const MOD_ROMFS: &str = "romfs";
pub const MOD_EXEFS: &str = "exefs";
pub const MOD_CHEATS: &str = "cheats";
pub const RETAIL_BUILD_ID: &str = "8BEF68ED1EEBC24B";
pub const NS2_TABLE_COUNT: u32 = 926;
pub const NS1_TABLE_COUNT: u32 = 844;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModsLayout {
    pub root: PathBuf,
}

impl ModsLayout {
    pub fn from_layout(shared: &SharedLayout) -> Self {
        Self {
            root: shared.mods.clone(),
        }
    }

    pub fn mod_dir(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    pub fn metadata(&self, name: &str) -> PathBuf {
        self.mod_dir(name).join(MOD_METADATA)
    }

    pub fn romfs(&self, name: &str) -> PathBuf {
        self.mod_dir(name).join(MOD_ROMFS)
    }

    pub fn exefs(&self, name: &str) -> PathBuf {
        self.mod_dir(name).join(MOD_EXEFS)
    }

    pub fn cheats(&self, name: &str) -> PathBuf {
        self.mod_dir(name)
            .join(MOD_CHEATS)
            .join(format!("{RETAIL_BUILD_ID}.txt"))
    }
}

/// Why a mod cannot be loaded without a rebuild.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModApplyCost {
    /// RomFS overlay and runtime cheats: next launch.
    Instant,
    /// ExeFS code patch: setup must relink the boot executable.
    Rebuild,
    /// Wrong `common.bdat` or build ID: refused.
    Rejected,
}

/// A fact the setup UI can show without opening the mod.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModCompatibility {
    pub apply: ModApplyCost,
    pub runtime_neutral: bool,
}

pub fn compatibility_for(has_exefs_patch: bool, bdat_table_count: Option<u32>) -> ModCompatibility {
    if bdat_table_count == Some(NS1_TABLE_COUNT) {
        return ModCompatibility {
            apply: ModApplyCost::Rejected,
            runtime_neutral: true,
        };
    }
    ModCompatibility {
        apply: if has_exefs_patch {
            ModApplyCost::Rebuild
        } else {
            ModApplyCost::Instant
        },
        runtime_neutral: true,
    }
}

/// True when a path is inside the shared mods root.
pub fn is_mod_path(root: &Path, candidate: &Path) -> bool {
    candidate.starts_with(root)
}

#[cfg(test)]
#[path = "mods/tests.rs"]
mod scenario_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_uses_upstream_names() {
        let shared = crate::storage::StorageLayout::proton_package("/g", "/p");
        let m = ModsLayout::from_layout(&shared.shared);
        assert_eq!(
            m.metadata("Better UI"),
            PathBuf::from("/g/mods/Better UI/mod.json")
        );
        assert_eq!(
            m.cheats("X"),
            PathBuf::from("/g/mods/X/cheats/8BEF68ED1EEBC24B.txt")
        );
    }

    #[test]
    fn exefs_patch_needs_a_rebuild_but_is_runtime_neutral() {
        let c = compatibility_for(true, Some(NS2_TABLE_COUNT));
        assert_eq!(c.apply, ModApplyCost::Rebuild);
        assert!(c.runtime_neutral);
    }

    #[test]
    fn ns1_bdat_is_rejected() {
        assert_eq!(
            compatibility_for(false, Some(NS1_TABLE_COUNT)).apply,
            ModApplyCost::Rejected
        );
    }
}
