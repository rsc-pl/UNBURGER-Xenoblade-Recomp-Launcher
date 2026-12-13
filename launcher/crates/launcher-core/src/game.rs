// SPDX-License-Identifier: GPL-3.0-or-later
//! Game profiles shared by Setup, the `.nup` importer and the launcher shell.
//!
//! The launcher supports more than one title. A game profile owns the *facts* that differ
//! between titles (title ids, the supported `main` Build ID, the RomFS archive name, the
//! executable name, the NUP output shape and the UNBURGER target), so the installer and the
//! extractor can share profile-driven operations while each title retains its own runtime adapter.
//!
//! Nothing here opens game data. Every value is either a public title/program id from the pinned
//! adapter facts or a naming convention. A value that is not known is `None`, never guessed.

use std::fmt;

use crate::config::install_config::{GAME_XB1DE, GAME_XB2, GAME_XB3};

/// A title the launcher knows by name. The launcher-owned stable id (not a Nintendo title id) is
/// what [`crate::config::install_config::InstallRecord`] stores.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash, PartialOrd, Ord)]
pub enum GameKind {
    #[default]
    Xc2,
    Xc3,
    /// Xenoblade 1 Definitive Edition - Nintendo Switch 2 Edition.
    Xc1,
}

impl GameKind {
    pub const ALL: [GameKind; 3] = [GameKind::Xc2, GameKind::Xc3, GameKind::Xc1];

    /// Launcher-owned stable id written to `launcher.json` (`xb2`, `xb3` or `xb1de`).
    pub const fn id(self) -> &'static str {
        match self {
            GameKind::Xc2 => GAME_XB2,
            GameKind::Xc3 => GAME_XB3,
            GameKind::Xc1 => GAME_XB1DE,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            GameKind::Xc2 => "XB2",
            GameKind::Xc3 => "XB3",
            GameKind::Xc1 => "XB1",
        }
    }

    /// The full public title, used in profile-switch prompts.
    pub const fn display_name(self) -> &'static str {
        self.profile().title
    }

    pub fn from_id(value: &str) -> Option<Self> {
        match value {
            GAME_XB2 => Some(GameKind::Xc2),
            GAME_XB3 => Some(GameKind::Xc3),
            GAME_XB1DE => Some(GameKind::Xc1),
            _ => None,
        }
    }

    /// The profile with the ids and paths for this game. Always a static fact, never a probe.
    pub const fn profile(self) -> &'static GameProfile {
        match self {
            GameKind::Xc2 => &XC2,
            GameKind::Xc3 => &XC3,
            GameKind::Xc1 => &XC1,
        }
    }

    /// True only when a title has a launcher runtime adapter. XB3 uses the native xc3_boot
    /// link. Readiness and Play still require the real artifacts.
    pub const fn launcher_available(self) -> bool {
        self.profile().runtime_available
    }

    /// True when the NUP extraction/setup *front half* is available. This separates "the launcher
    /// can import this game's files" from "the launcher can run the game".
    pub const fn setup_available(self) -> bool {
        true
    }

    /// True when the runtime half (lift/link/play) exists.
    pub const fn runtime_available(self) -> bool {
        self.profile().runtime_available
    }

    /// True only for the title with a Windows/Zig link. XB1 DE and XB3 have a native ELF target
    /// only, so Proton is not a supported execution mode for them.
    pub const fn supports_proton(self) -> bool {
        matches!(self, GameKind::Xc2)
    }

    /// One sentence for the Overview page. It never claims that a blocked runtime works.
    pub const fn support_note(self) -> &'static str {
        match self {
            GameKind::Xc2 => "XB2 NS2 target: Setup and Play are available.",
            GameKind::Xc3 => "XB3 NS2 target: Setup and Play use the native xc3_boot link.",
            GameKind::Xc1 => "XB1 DE NS2 target: Setup and Play use the native xc1_boot link.",
        }
    }

    /// The accepted `main` Build ID list for this game's dump scan.
    pub fn supported_builds(self) -> Vec<String> {
        self.profile()
            .supported_main_build_ids
            .iter()
            .map(|id| (*id).to_string())
            .collect()
    }
}

impl fmt::Display for GameKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// How the `.nup` extractor lays out its output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NupLayout {
    /// The launcher's original shape: `base/exefs`, `base/romfs`, `updates/<v>/`, `dlc/<id>/`.
    /// Upstream XB2 expects `dump/exefs` + `dump/romfs`, but the doctor and the engine's
    /// `--dump` argument already understand `base/` (`setup::upstream_dump_arg`).
    BaseDir,
    /// The Switch 2 `--dlc` shape used by XB3: the base title's ExeFS becomes `exefs/`, the
    /// largest data title becomes `romfs/` (a symlink to `dlc/<id>/romfs`, or a copy when a
    /// symlink is unavailable), and every other add-on is extracted to `dlc/<id>/romfs`.
    Switch2Dlc,
    /// The XB1 Switch 2 shape: the program title's ExeFS becomes `exefs/`, the program index 0
    /// title's full game RomFS becomes `romfs/`, and every other add-on goes to `dlc/<id>/romfs`.
    Switch2ProgramZero,
}

/// The UNBURGER facts for one game. They are metadata only; the provider decides whether an
/// archive is installable and the GUI never installs anything itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnburgerTarget {
    pub repo: &'static str,
    /// Game version the current UNBURGER release requires.
    pub required_game_version: &'static str,
    /// The `main` Build ID (40 hex) the Switch 2 IPS must target.
    pub main_build_id_40: &'static str,
    /// The Switch 2 asset name used for release selection.
    pub switch2_asset_prefix: &'static str,
    /// Required runtime language slot (`Japanese` for the supported UNBURGER releases).
    pub required_language: &'static str,
    /// Number of loose RomFS `.bdat` files the Switch 2 archive carries, when known.
    pub bdat_files: Option<u32>,
    /// Non-`bdat` support files expected beside the bdat tree (for example `sortkey.bin`).
    pub support_files: &'static [&'static str],
    /// True only when the launcher's provider is wired for this game. All three titles are wired.
    pub install_wired: bool,
}

/// Public facts for one title. This is the only place the launcher hard-codes a title id or a
/// Build ID; every consumer (NUP identity, dump scan, setup dispatch) reads the profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GameProfile {
    pub kind: GameKind,
    pub label: &'static str,
    pub title: &'static str,
    /// Base application title id (`0100…`).
    pub base_title_id: u64,
    /// Program/recompiler title id (`0400…`) from the pinned adapter config.
    pub program_title_id: u64,
    /// Accepted `main` Build IDs (40 lowercase hex).
    pub supported_main_build_ids: &'static [&'static str],
    /// ExeFS module names, in the upstream order.
    pub modules: &'static [&'static str],
    /// The RomFS archive that proves the dump is complete (`bf2.ard` / `bf3.ard`). XB1 has no
    /// verified archive name, so it uses `None` and proves completeness through the program-zero
    /// RomFS title below.
    pub romfs_archive: Option<&'static str>,
    /// For the Switch 2 program-zero shape, the title id whose RomFS carries the game data.
    /// `None` for the other layouts.
    pub romfs_program_title_id: Option<u64>,
    /// Executable base name without the target suffix (`xc2_boot` / `xc3_boot`).
    pub executable: &'static str,
    /// True only when lift/link/Play exist for this title.
    pub runtime_available: bool,
    /// How the `.nup` importer lays out the extracted tree.
    pub nup_layout: NupLayout,
    /// The save folder name the reference port uses.
    pub save_folder: &'static str,
    pub unburger: UnburgerTarget,
}

impl GameProfile {
    /// The game content version this launcher and the UNBURGER provider require.
    pub fn required_game_version(self) -> &'static str {
        self.unburger.required_game_version
    }

    /// The `main` Build ID the launcher audits against (the first supported id).
    pub fn main_build_id(self) -> &'static str {
        self.supported_main_build_ids[0]
    }

    /// True when a Nintendo title id belongs to this game's family. Add-on/update titles keep
    /// the upper 48 bits of the base title id, so a data title without a hard-coded id still
    /// identifies the game.
    pub fn matches_title_id(self, title_id: u64) -> bool {
        title_id == self.base_title_id
            || title_id == self.program_title_id
            || (title_id >> 16) == (self.base_title_id >> 16)
            || (title_id >> 16) == (self.program_title_id >> 16)
    }

    /// True when a `main` NSO Build ID (16 or 40 hex) matches this game.
    pub fn matches_build_id(self, build_id: &str) -> bool {
        let candidate = build_id.trim().to_ascii_lowercase();
        if candidate.is_empty() {
            return false;
        }
        self.supported_main_build_ids.iter().any(|known| {
            let known = known.to_ascii_lowercase();
            // A real NSO0 header reports 32 bytes (64 hex) while the registry stores the
            // 20-byte SHA-1 prefix (40 hex); accept either side as a prefix of the other. The
            // short form is at least 16 hex so a one-character manifest fragment cannot match.
            candidate == known
                || (candidate.len() >= 16 && known.starts_with(&candidate))
                || candidate.starts_with(&known)
        })
    }
}

pub const EXEFS_MODULES: [&str; 7] = [
    "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
];

pub static XC2: GameProfile = GameProfile {
    kind: GameKind::Xc2,
    label: "XB2",
    title: "Xenoblade 2 - Nintendo Switch 2 Edition",
    base_title_id: 0x0100_E950_0403_8000,
    program_title_id: 0x0400_E950_0403_8001,
    supported_main_build_ids: &["8bef68ed1eebc24bf7278040e63b83f6e417e2e2"],
    modules: &EXEFS_MODULES,
    romfs_archive: Some("bf2.ard"),
    romfs_program_title_id: None,
    executable: "xc2_boot",
    runtime_available: true,
    nup_layout: NupLayout::BaseDir,
    save_folder: "Xenoblade2NS2RecompPC",
    unburger: UnburgerTarget {
        repo: "rsc-pl/Xenoblade-2-Unburger",
        required_game_version: "3.0.1",
        main_build_id_40: "8bef68ed1eebc24bf7278040e63b83f6e417e2e2",
        switch2_asset_prefix: "xenoblade-2-unburger-switch2-",
        required_language: "Japanese",
        bdat_files: None,
        support_files: &[],
        install_wired: true,
    },
};

pub static XC3: GameProfile = GameProfile {
    kind: GameKind::Xc3,
    label: "XB3",
    title: "Xenoblade 3 - Nintendo Switch 2 Edition",
    base_title_id: 0x0100_74F0_1326_2000,
    program_title_id: 0x0400_74F0_1326_2001,
    supported_main_build_ids: &["d93b70bcb9347c11c815f29b6f18bda0c4acbef1"],
    modules: &EXEFS_MODULES,
    romfs_archive: Some("bf3.ard"),
    romfs_program_title_id: None,
    executable: "xc3_boot",
    runtime_available: true,
    nup_layout: NupLayout::Switch2Dlc,
    save_folder: "Xenoblade3NS2RecompPC",
    unburger: UnburgerTarget {
        repo: "rsc-pl/Xenoblade-3-Unburger",
        required_game_version: "3.0.0",
        main_build_id_40: "d93b70bcb9347c11c815f29b6f18bda0c4acbef1",
        switch2_asset_prefix: "xenoblade-3-unburger-switch2-",
        required_language: "Japanese",
        bdat_files: Some(4200),
        support_files: &["sortkey.bin"],
        install_wired: true,
    },
};

pub static XC1: GameProfile = GameProfile {
    kind: GameKind::Xc1,
    label: "XB1",
    title: "Xenoblade 1 Definitive Edition",
    base_title_id: 0x0100_FF50_0E34_A000,
    program_title_id: 0x0400_FF50_0E34_A001,
    supported_main_build_ids: &["bb7b2f62784f5faa1282aa5f5c61ef168763dcd7"],
    modules: &EXEFS_MODULES,
    // The Switch 2 program's own RomFS is a five-byte placeholder; the game data lives in
    // program index 0. There is no verified archive file name, so completeness is the program-0
    // RomFS directory recorded below, never a guessed `bf1.ard`.
    romfs_archive: None,
    romfs_program_title_id: Some(0x0400_FF50_0E34_A000),
    executable: "xc1_boot",
    // The native `xc1_boot` link lifts the patched ExeFS with the installed nxrecomp and runs the
    // shared runtime. Play still requires the real lift, link and shader artifacts.
    runtime_available: true,
    nup_layout: NupLayout::Switch2ProgramZero,
    save_folder: "Xenoblade1NS2RecompPC",
    unburger: UnburgerTarget {
        repo: "rsc-pl/Xenoblade-DE-Unburger",
        required_game_version: "2.0.0",
        main_build_id_40: "bb7b2f62784f5faa1282aa5f5c61ef168763dcd7",
        switch2_asset_prefix: "xenoblade-1-de-unburger-sw2-",
        required_language: "Japanese",
        bdat_files: Some(60),
        support_files: &[],
        install_wired: true,
    },
};

/// Every known profile, in library order.
pub const PROFILES: [&GameProfile; 3] = [&XC2, &XC3, &XC1];

/// The profile with this launcher id, or `None`.
pub fn profile(id: &str) -> Option<&'static GameProfile> {
    PROFILES
        .iter()
        .copied()
        .find(|profile| profile.kind.id() == id)
}

/// Profiles whose title family or `main` Build ID matches the supplied facts. A title id is
/// enough; a Build ID is additional evidence. The result is de-duplicated and stable.
pub fn identify(title_ids: &[u64], build_id: Option<&str>) -> Vec<&'static GameProfile> {
    let mut out: Vec<&'static GameProfile> = Vec::new();
    for profile in PROFILES {
        let title_match = title_ids
            .iter()
            .any(|title_id| profile.matches_title_id(*title_id));
        let build_match = build_id.is_some_and(|build_id| profile.matches_build_id(build_id));
        if title_match || build_match {
            out.push(profile);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_ids_and_families_are_distinct() {
        assert_eq!(XC2.kind.id(), "xb2");
        assert_eq!(XC3.kind.id(), "xb3");
        assert_ne!(XC2.base_title_id >> 16, XC3.base_title_id >> 16);
        assert!(XC2.matches_title_id(0x0100_E950_0403_9001));
        assert!(XC3.matches_title_id(0x0100_74F0_1326_3009));
        assert!(!XC2.matches_title_id(0x0100_74F0_1326_3009));
        assert!(!XC3.matches_title_id(0x0100_E950_0403_8000));
    }

    #[test]
    fn build_id_matching_accepts_the_short_and_long_forms() {
        assert!(XC2.matches_build_id("8BEF68ED1EEBC24B"));
        assert!(XC2.matches_build_id("8bef68ed1eebc24bf7278040e63b83f6e417e2e2"));
        assert!(XC2
            .matches_build_id("8bef68ed1eebc24bf7278040e63b83f6e417e2e2000000000000000000000000"));
        assert!(!XC2.matches_build_id("8"));
        assert!(!XC2.matches_build_id("D93B70BCB9347C11C815F29B6F18BDA0C4ACBEF1"));
        assert!(XC3.matches_build_id("D93B70BCB9347C11C815F29B6F18BDA0C4ACBEF1"));
    }

    #[test]
    fn both_titles_ship_a_wired_runtime() {
        assert!(XC2.runtime_available);
        assert!(XC3.runtime_available);
        assert!(GameKind::Xc2.launcher_available());
        assert!(GameKind::Xc3.launcher_available());
        assert!(GameKind::Xc3.setup_available());
        assert_eq!(XC3.nup_layout, NupLayout::Switch2Dlc);
        assert_eq!(XC2.nup_layout, NupLayout::BaseDir);
    }

    #[test]
    fn identify_uses_the_title_family_not_a_file_name() {
        let xc3 = identify(&[0x0100_74F0_1326_3009], None);
        assert_eq!(xc3.len(), 1);
        assert_eq!(xc3[0].kind, GameKind::Xc3);

        let xc2_by_build = identify(&[], Some("8BEF68ED1EEBC24BF7278040E63B83F6E417E2E2"));
        assert_eq!(xc2_by_build[0].kind, GameKind::Xc2);

        assert!(identify(&[0x0100_0000_0000_0001], None).is_empty());
    }

    #[test]
    fn the_unburger_target_records_the_switch2_release() {
        assert_eq!(XC3.unburger.repo, "rsc-pl/Xenoblade-3-Unburger");
        assert_eq!(XC3.unburger.required_game_version, "3.0.0");
        assert_eq!(XC3.unburger.bdat_files, Some(4200));
        assert_eq!(XC3.unburger.support_files, &["sortkey.bin"]);
        assert!(XC3.unburger.install_wired);
        assert!(XC2.unburger.install_wired);
    }

    #[test]
    fn the_xb1_profile_is_the_switch2_program_zero_target() {
        assert_eq!(XC1.kind, GameKind::Xc1);
        assert_eq!(XC1.kind.id(), "xb1de");
        assert_eq!(
            XC1.main_build_id(),
            "bb7b2f62784f5faa1282aa5f5c61ef168763dcd7"
        );
        assert!(XC1.matches_build_id("BB7B2F62784F5FAA1282AA5F5C61EF168763DCD7"));
        assert!(!XC1.matches_build_id("d93b70bcb9347c11c815f29b6f18bda0c4acbef1"));
        assert_eq!(XC1.romfs_archive, None);
        assert_eq!(XC1.romfs_program_title_id, Some(0x0400_FF50_0E34_A000));
        assert_eq!(XC1.nup_layout, NupLayout::Switch2ProgramZero);
        assert_eq!(XC1.executable, "xc1_boot");
        assert_eq!(XC1.save_folder, "Xenoblade1NS2RecompPC");
        assert!(XC1.runtime_available);
        assert!(XC1.unburger.install_wired);
        assert_eq!(XC1.unburger.repo, "rsc-pl/Xenoblade-DE-Unburger");
        assert_eq!(XC1.unburger.required_game_version, "2.0.0");
        assert_eq!(XC1.unburger.bdat_files, Some(60));
        assert_eq!(XC1.unburger.required_language, "Japanese");
        // The program title is 0400FF500E34A001 while the RomFS lives in program index 0.
        assert_eq!(XC1.program_title_id, 0x0400_FF50_0E34_A001);
        assert!(XC1.matches_title_id(0x0100_FF50_0E34_B001));
        assert!(!XC1.matches_title_id(0x0100_E950_0403_8000));
        assert!(GameKind::Xc1.launcher_available());
        assert!(GameKind::Xc1.setup_available());
    }
}
