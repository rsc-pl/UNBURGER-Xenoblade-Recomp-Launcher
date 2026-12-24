// SPDX-License-Identifier: GPL-3.0-or-later
//! Game-files (dump) validation, `.nup` import and the "use these game files" record.
//!
//! This is a native port of the read-only parts of upstream `dump.rs` and `nup.rs`:
//!
//! * a dump folder with `exefs/` + `romfs/`, or a root with `base/` and `updates/<version>/`;
//! * a `.nup` package (format 1) unpacked into `base/`, `updates/<version>/` and `dlc/<id>/`;
//! * the accepted identities and module list come from the game profile (the `main` Build ID is
//!   40 hex characters at NSO0 offset 0x40);
//! * every candidate check is reported, so the Setup page can show why a path is refused.
//!
//! Nothing here writes into the chosen dump. A `.nup` is unpacked below the install root only
//! after the caller explicitly imports it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::game::{GameKind, GameProfile, NupLayout};
use crate::mods::patch::TARGET_MAIN_BUILD_ID_40;
use crate::platform::fs::{inspect_path_entry, HostFs, PathEntryKind, SystemHostFs};

pub const EXEFS_FILES: [&str; 7] = crate::game::EXEFS_MODULES;
/// Switch 2 Edition Upgrade Pack title ID: its RomFS is the game, not a normal add-on.
pub const NS2_UPGRADE_PACK_ID: &str = "0100E95004039062";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DumpCheck {
    pub label: String,
    pub ok: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DumpCandidate {
    /// `folder`, `base` or `update`.
    pub kind: String,
    pub version: String,
    pub path: PathBuf,
    pub exefs: PathBuf,
    pub romfs: PathBuf,
    pub ok: bool,
    pub checks: Vec<DumpCheck>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DumpReport {
    pub path: PathBuf,
    pub exists: bool,
    pub errors: Vec<String>,
    pub candidates: Vec<DumpCandidate>,
    pub chosen: Option<DumpCandidate>,
    pub dlc_dir: Option<PathBuf>,
    pub dlc: Vec<String>,
}

impl DumpReport {
    pub fn usable(&self) -> bool {
        self.chosen.is_some()
    }

    /// A one-line summary for the Setup page.
    pub fn summary(&self) -> String {
        match &self.chosen {
            Some(candidate) => format!(
                "{} game files accepted ({}{})",
                candidate.kind,
                candidate.path.display(),
                if candidate.version.is_empty() {
                    String::new()
                } else {
                    format!(", version {}", candidate.version)
                }
            ),
            None => self
                .errors
                .first()
                .cloned()
                .unwrap_or_else(|| "no usable game files".into()),
        }
    }
}

/// Read a decrypted NSO0 Build ID (20 bytes at offset 0x40, 40 hex characters).
pub fn read_build_id(main: &Path) -> Option<String> {
    let mut header = [0_u8; 0x54];
    File::open(main).ok()?.read_exact(&mut header).ok()?;
    if &header[..4] != b"NSO0" {
        return None;
    }
    Some(
        header[0x40..0x54]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

/// Launcher-owned marker written by a game-aware `.nup` import. It keeps an XB3 dump from being
/// extracted over an XB2 install root (and the reverse), independent of the folder name.
pub const GAME_MARKER_FILE: &str = ".launcher-game";

/// The launcher game id recorded in an extraction root, when present.
pub fn game_marker(path: &Path) -> Option<String> {
    fs::read_to_string(path.join(GAME_MARKER_FILE))
        .ok()
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
}

fn write_game_marker(out: &Path, game: GameKind) -> Result<(), String> {
    fs::write(out.join(GAME_MARKER_FILE), game.id()).map_err(|_| {
        format!(
            "cannot record the {} marker in {}",
            game.label(),
            out.display()
        )
    })
}

fn check_independent_root(out: &Path, game: GameKind) -> Result<(), String> {
    if let Some(existing) = game_marker(out) {
        if existing != game.id() {
            let other = GameKind::from_id(&existing)
                .map(|kind| kind.label().to_string())
                .unwrap_or(existing);
            return Err(format!(
                "{} already holds a {} install; use a separate install root for {} instead of overwriting it.",
                out.display(),
                other,
                game.label()
            ));
        }
    }
    // Installs imported before the marker existed (and dumps made by the upstream tools) carry
    // the base `main` NSO Build ID instead: XC2's Switch 1 dump is `base/exefs/main`, the flat
    // Switch 2 shape is `exefs/main`, a nested legacy dump is `dump/exefs/main`, and the
    // Switch 2 `.nup` import (every title) writes `nup_dump/exefs/main`. A unique
    // identification is proof; an unknown folder stays allowed because nothing is guessed.
    for relative in [
        "exefs/main",
        "nup_dump/exefs/main",
        "base/exefs/main",
        "dump/exefs/main",
    ] {
        let Some(build_id) = read_build_id(&out.join(relative)) else {
            continue;
        };
        if let [profile] = crate::game::identify(&[], Some(&build_id)).as_slice() {
            if profile.kind != game {
                return Err(format!(
                    "{} already holds a {} install (main Build ID {}); use a separate install root for {} instead of overwriting it.",
                    out.display(),
                    profile.label,
                    build_id,
                    game.label()
                ));
            }
            break;
        }
    }
    Ok(())
}

fn check_candidate(
    kind: &str,
    version: &str,
    dir: &Path,
    root_romfs: Option<&Path>,
    modules: &[&str],
    builds: &[String],
    romfs_archive: Option<&str>,
) -> DumpCandidate {
    let exefs = dir.join("exefs");
    let romfs = if dir.join("romfs").is_dir() {
        dir.join("romfs")
    } else if let Some(root_romfs) = root_romfs {
        root_romfs.to_path_buf()
    } else {
        dir.join("romfs")
    };
    let mut checks: Vec<DumpCheck> = modules
        .iter()
        .map(|name| DumpCheck {
            label: format!("exefs/{name}"),
            ok: exefs.join(name).is_file(),
        })
        .collect();
    checks.push(DumpCheck {
        label: "romfs/".into(),
        ok: romfs.is_dir(),
    });
    // The reference installers prove the dump with the RomFS archive (`bf2.ard` for XC2,
    // `bf3.ard` for XC3). A game without a known archive keeps the directory-only check.
    if let Some(archive) = romfs_archive {
        checks.push(DumpCheck {
            label: format!("romfs/{archive}"),
            ok: romfs.join(archive).is_file(),
        });
    }
    if exefs.join("main").is_file() {
        let build_id = read_build_id(&exefs.join("main"));
        checks.push(DumpCheck {
            label: "exefs/main is decrypted (NSO0)".into(),
            ok: build_id.is_some(),
        });
        if let Some(build_id) = build_id {
            if !builds.is_empty() {
                checks.push(DumpCheck {
                    label: format!("supported version (main Build ID {})", builds.join(" or ")),
                    ok: builds
                        .iter()
                        .any(|supported| supported.eq_ignore_ascii_case(&build_id)),
                });
            }
        }
    }
    let ok = checks.iter().all(|check| check.ok);
    DumpCandidate {
        kind: kind.into(),
        version: version.into(),
        path: dir.to_path_buf(),
        exefs,
        romfs,
        ok,
        checks,
    }
}

fn update_version_in_path(path: &Path) -> u64 {
    let components: Vec<String> = path
        .components()
        .map(|component| component.as_os_str().to_string_lossy().to_lowercase())
        .collect();
    let mut best = 0_u64;
    for pair in components.windows(2) {
        if pair[0] == "updates" {
            if let Ok(version) = pair[1].parse::<u64>() {
                best = best.max(version);
            }
        }
    }
    best
}

fn nested_exefs_parents(root: &Path, seen: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0_usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth >= 6 {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.eq_ignore_ascii_case("exefs") {
                if !seen.contains(&dir) {
                    out.push(dir.clone());
                }
            } else if !name.eq_ignore_ascii_case("romfs") {
                stack.push((path, depth + 1));
            }
        }
    }
    out.sort_by(|left, right| {
        update_version_in_path(right)
            .cmp(&update_version_in_path(left))
            .then_with(|| left.cmp(right))
    });
    out.dedup();
    out
}

fn is_title_id(name: &str) -> bool {
    name.len() == 16 && name.chars().all(|character| character.is_ascii_hexdigit())
}

fn has_romfs(addon: &Path) -> bool {
    if addon.join("romfs").is_dir() {
        return true;
    }
    let mut stack = vec![(addon.to_path_buf(), 0_usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth >= 6 {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.eq_ignore_ascii_case("romfs") {
                return true;
            }
            if !name.eq_ignore_ascii_case("exefs") {
                stack.push((path, depth + 1));
            }
        }
    }
    false
}

/// Folders that can hold the add-on titles for a scanned dump path. A selected extraction root
/// keeps `dlc/` beside `base/`; a caller that selected the `base/` folder directly still resolves
/// the sibling `dlc/` instead of losing the add-on content.
fn dlc_search_dirs(path: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![path.join("dlc")];
    if path.file_name().and_then(|name| name.to_str()) == Some("base") {
        if let Some(parent) = path.parent() {
            let sibling = parent.join("dlc");
            if !dirs.contains(&sibling) {
                dirs.push(sibling);
            }
        }
    }
    dirs
}

fn scan_dlc(dlc: &Path) -> Vec<String> {
    let mut out: Vec<String> = fs::read_dir(dlc)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.path().is_dir())
                .filter_map(|entry| {
                    let name = entry.file_name().to_string_lossy().to_string();
                    (is_title_id(&name)
                        && !name.eq_ignore_ascii_case(NS2_UPGRADE_PACK_ID)
                        && has_romfs(&entry.path()))
                    .then(|| name.to_uppercase())
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

fn version_order(left: &str, right: &str) -> std::cmp::Ordering {
    match (left.parse::<u64>(), right.parse::<u64>()) {
        (Ok(a), Ok(b)) => b.cmp(&a),
        (Ok(_), Err(_)) => std::cmp::Ordering::Less,
        (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
        (Err(_), Err(_)) => right.cmp(left),
    }
}

/// Scan a dump path. `builds` is the accepted `main` Build ID list; pass
/// [`crate::mods::patch::TARGET_MAIN_BUILD_ID_40`] for the retail 3.0.1 build.
pub fn scan(path: &Path, builds: &[String]) -> DumpReport {
    scan_inner(path, &EXEFS_FILES, builds, None)
}

/// Profile-aware scan. The accepted Build IDs and the required RomFS archive come from the
/// [`GameProfile`], so an XC3 dump is validated against `bf3.ard` and the XC3 `main` Build ID
/// instead of the XC2 constants. The file layout is the same `exefs/` + `romfs/` shape.
pub fn scan_for_game(path: &Path, game: GameKind) -> DumpReport {
    let profile = game.profile();
    // Keep the XC2 archive check out of the legacy `scan` path; the reference XC2 installer
    // checks `bf2.ard`, and the profile records it, so every title gets the same proof. The
    // module list comes from the profile too: XBX ships four modules, not the seven the
    // Xenoblade 1/2/3 dumps carry.
    scan_inner(
        path,
        profile.modules,
        &game.supported_builds(),
        profile.romfs_archive,
    )
}

fn scan_inner(
    path: &Path,
    modules: &[&str],
    builds: &[String],
    romfs_archive: Option<&str>,
) -> DumpReport {
    let mut report = DumpReport {
        path: path.to_path_buf(),
        exists: path.is_dir(),
        errors: Vec::new(),
        candidates: Vec::new(),
        chosen: None,
        dlc_dir: None,
        dlc: Vec::new(),
    };
    if path.as_os_str().is_empty() {
        report.errors.push("No folder chosen yet.".into());
        return report;
    }
    if !report.exists {
        report
            .errors
            .push("That folder does not exist or cannot be read.".into());
        return report;
    }
    let root_romfs = path.join("romfs").is_dir().then(|| path.join("romfs"));
    let mut seen = BTreeSet::new();
    if path.join("exefs").is_dir() {
        seen.insert(path.to_path_buf());
        report.candidates.push(check_candidate(
            "folder",
            "",
            path,
            root_romfs.as_deref(),
            modules,
            builds,
            romfs_archive,
        ));
    }
    if path.join("updates").is_dir() {
        let mut versions: Vec<String> = fs::read_dir(path.join("updates"))
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .filter(|entry| entry.path().is_dir())
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        versions.sort_by(|left, right| version_order(left, right));
        for version in versions {
            let dir = path.join("updates").join(&version);
            seen.insert(dir.clone());
            report.candidates.push(check_candidate(
                "update",
                &version,
                &dir,
                root_romfs.as_deref(),
                modules,
                builds,
                romfs_archive,
            ));
        }
    }
    if path.join("base").is_dir() {
        let dir = path.join("base");
        seen.insert(dir.clone());
        report.candidates.push(check_candidate(
            "base",
            "",
            &dir,
            root_romfs.as_deref(),
            modules,
            builds,
            romfs_archive,
        ));
    }
    if !report.candidates.iter().any(|candidate| candidate.ok) {
        for dir in nested_exefs_parents(path, &seen) {
            let version = update_version_in_path(&dir);
            report.candidates.push(check_candidate(
                "folder",
                &(if version > 0 {
                    version.to_string()
                } else {
                    String::new()
                }),
                &dir,
                root_romfs.as_deref(),
                modules,
                builds,
                romfs_archive,
            ));
        }
    }
    if report.candidates.is_empty() {
        report.errors.push(
            "This folder has no exefs/ folder, and no base/ or updates/ folder holding one. Pick the folder of your dump that contains exefs/ and romfs/."
                .into(),
        );
        return report;
    }
    report.chosen = report
        .candidates
        .iter()
        .find(|candidate| candidate.ok)
        .cloned();
    for dir in dlc_search_dirs(path) {
        let found = scan_dlc(&dir);
        if !found.is_empty() {
            report.dlc = found;
            report.dlc_dir = Some(dir);
            break;
        }
    }
    if report.dlc.is_empty() {
        let root_dlc = scan_dlc(path);
        if !root_dlc.is_empty() {
            report.dlc = root_dlc;
            report.dlc_dir = Some(path.to_path_buf());
        }
    }
    if report.chosen.is_none() {
        let wrong_version = report.candidates.iter().any(|candidate| {
            candidate
                .checks
                .iter()
                .any(|check| check.label.starts_with("supported version") && !check.ok)
        });
        report.errors.push(if wrong_version {
            "These game files are a different version from the one this recomp supports. Dump the supported update."
                .into()
        } else {
            format!(
                "No usable game files found. The folder needs exefs/ ({}) and romfs/.",
                modules.join(", ")
            )
        });
    }
    report
}

/// The default supported-build list (XC2).
pub fn supported_builds() -> Vec<String> {
    vec![TARGET_MAIN_BUILD_ID_40.to_string()]
}

/// The supported `main` Build ID list for one game profile.
pub fn supported_builds_for(game: GameKind) -> Vec<String> {
    game.supported_builds()
}

/// The largest data title and its uncompressed RomFS size, used by the Switch 2 `--dlc` rule.
fn dir_bytes(nup: &Nup, directory: u32, depth: u32) -> u64 {
    if depth > 64 {
        return 0;
    }
    let Some(dir) = nup.dirs.get(directory as usize) else {
        return 0;
    };
    let dir_count = nup.dirs.len() as u32;
    (dir.first_child..dir.first_child.saturating_add(dir.child_count))
        .filter_map(|slot| nup.children.get(slot as usize).copied())
        .map(|id| {
            if id < dir_count {
                dir_bytes(nup, id, depth + 1)
            } else {
                nup.files
                    .get((id - dir_count) as usize)
                    .map_or(0, |file| file.size)
            }
        })
        .sum()
}

/// The base title: the highest `version` among titles that carry an ExeFS. Ties keep the first
/// title in table order so the choice is deterministic without inventing a rule the NUP lacks.
fn choose_base(nup: &Nup) -> Option<usize> {
    let mut chosen: Option<usize> = None;
    for (index, package) in nup.packages.iter().enumerate() {
        if package.exefs_dir == NO_DIR {
            continue;
        }
        chosen = match chosen {
            Some(current) if nup.packages[current].version >= package.version => Some(current),
            _ => Some(index),
        };
    }
    chosen
}

/// The Switch 2 program title: the package whose title id is the profile's recorded program id.
/// A Switch 2 Edition package also carries the Switch 1 base title (whose ExeFS is a different
/// executable set), so selection by title id keeps the two program identities apart. A package
/// without the recorded program title is refused rather than falling back to the base title.
fn choose_program(nup: &Nup, program_title_id: u64) -> Option<usize> {
    nup.packages
        .iter()
        .position(|package| package.title_id == program_title_id && package.exefs_dir != NO_DIR)
}

/// The profile-aware form: prefer the recorded program title id, then the highest-version ExeFS
/// title that is not the base title and whose `main` Build ID is the supported program Build ID.
/// The second step accepts a package whose update title id differs from the program id while still
/// refusing the Switch 1 base executable set. A package with neither is refused.
fn choose_program_for_profile(file: &mut File, nup: &Nup, profile: &GameProfile) -> Option<usize> {
    if let Some(index) = choose_program(nup, profile.program_title_id) {
        return Some(index);
    }
    let mut best: Option<(usize, u32, u64)> = None;
    for (index, package) in nup.packages.iter().enumerate() {
        if package.exefs_dir == NO_DIR || package.title_id == profile.base_title_id {
            continue;
        }
        let Some(build_id) = read_package_main_build_id(file, nup, index) else {
            continue;
        };
        if !profile.matches_build_id(&build_id) {
            continue;
        }
        let candidate = (index, package.version, package.title_id);
        best = match best {
            Some(current) if (current.1, current.2) >= (candidate.1, candidate.2) => Some(current),
            _ => Some(candidate),
        };
    }
    best.map(|(index, _, _)| index)
}

/// The data title for the Switch 2 shape: a title without ExeFS whose RomFS is the game data.
///
/// When the profile names a RomFS archive (`bf3.ard` for Xenoblade 3) the base package's own RomFS
/// is the source when it contains that archive, and otherwise a RomFS-only package containing the
/// archive is chosen. A profile whose archive is absent from every package falls back to the
/// largest RomFS-only package so validation reports the missing archive. Without a profile
/// archive, a base title without RomFS uses the largest RomFS-only package, and a base title with
/// a RomFS keeps it unless a larger RomFS-only package exists.
fn choose_data_title(nup: &Nup, base: usize, profile: Option<&GameProfile>) -> Option<usize> {
    let base_package = nup.packages.get(base)?;
    let archive = profile.and_then(|profile| profile.romfs_archive);
    if let Some(archive) = archive {
        if base_package.romfs_dir != NO_DIR
            && find_file_in_dir(nup, base_package.romfs_dir, archive, 0).is_some()
        {
            return None;
        }
    }
    let mut largest: Option<(usize, u64)> = None;
    let mut matching: Option<(usize, u64)> = None;
    for (index, package) in nup.packages.iter().enumerate() {
        if index == base || package.exefs_dir != NO_DIR || package.romfs_dir == NO_DIR {
            continue;
        }
        let bytes = dir_bytes(nup, package.romfs_dir, 0);
        if largest.is_none_or(|(_, best)| bytes > best) {
            largest = Some((index, bytes));
        }
        if let Some(archive) = archive {
            if find_file_in_dir(nup, package.romfs_dir, archive, 0).is_some()
                && matching.is_none_or(|(_, best)| bytes > best)
            {
                matching = Some((index, bytes));
            }
        }
    }
    if let Some((index, _)) = matching {
        return Some(index);
    }
    if archive.is_some() {
        return largest.map(|(index, _)| index);
    }
    if base_package.romfs_dir == NO_DIR {
        return largest.map(|(index, _)| index);
    }
    let base_bytes = dir_bytes(nup, base_package.romfs_dir, 0);
    match largest {
        Some((index, bytes)) if bytes > base_bytes => Some(index),
        _ => None,
    }
}

/// The ExeFS package for the Switch 2 `--dlc` layout. A profile's recorded program title or
/// matching program Build ID wins over a competing base or update ExeFS; the highest-version
/// ExeFS title remains the fallback.
fn choose_switch2_base(
    file: &mut File,
    nup: &Nup,
    profile: Option<&GameProfile>,
    program_title_id: u64,
) -> Option<usize> {
    let program = match profile {
        Some(profile) => choose_program_for_profile(file, nup, profile),
        None if program_title_id != 0 => choose_program(nup, program_title_id),
        None => None,
    };
    program.or_else(|| choose_base(nup))
}

/// One title from a `.nup` table. Read from the table only; nothing is extracted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NupTitle {
    pub index: usize,
    pub title_id: u64,
    pub version: u32,
    pub has_exefs: bool,
    pub has_romfs: bool,
    /// Sum of the uncompressed RomFS file sizes, when the title has a RomFS.
    pub romfs_bytes: u64,
}

/// The identity of a `.nup` package, read before extraction. `candidates`/`detected` come from
/// the title ids and the `main` Build ID, never from the file name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NupIdentity {
    pub titles: Vec<NupTitle>,
    /// Title index chosen for the executable set: the profile's Switch 2 program title when the
    /// package records one, otherwise the highest-version title with an ExeFS.
    pub base_index: Option<usize>,
    /// Title index chosen as the game RomFS data title (Switch 2 shape), when needed.
    pub data_index: Option<usize>,
    /// The base title's `main` NSO0 Build ID (40 lowercase hex), when it could be read.
    pub main_build_id: Option<String>,
    /// Profiles whose title family or Build ID matches.
    pub candidates: Vec<&'static GameProfile>,
    /// Exactly one candidate, otherwise `None` (unknown or ambiguous).
    pub detected: Option<GameKind>,
}

impl NupIdentity {
    pub fn base(&self) -> Option<&NupTitle> {
        self.base_index.and_then(|index| self.titles.get(index))
    }

    pub fn data_title(&self) -> Option<&NupTitle> {
        self.data_index.and_then(|index| self.titles.get(index))
    }

    /// Add-on titles that are not the game RomFS (normal DLC), as upper-case 16-hex ids.
    pub fn normal_dlc_ids(&self) -> Vec<String> {
        self.titles
            .iter()
            .filter(|title| title.has_romfs && !title.has_exefs)
            .filter(|title| Some(title.index) != self.data_index)
            .map(|title| format!("{:016X}", title.title_id))
            .collect()
    }
}

/// Locate a file by name below a directory id. The NUP usually stores `main` directly below the
/// ExeFS dir, but a recursive search handles an update layout.
fn find_file_in_dir(nup: &Nup, directory: u32, name: &str, depth: u32) -> Option<usize> {
    if depth > 64 {
        return None;
    }
    let dir = nup.dirs.get(directory as usize)?;
    let dir_count = nup.dirs.len() as u32;
    for slot in dir.first_child..dir.first_child.saturating_add(dir.child_count) {
        let id = *nup.children.get(slot as usize)?;
        if id < dir_count {
            if let Some(found) = find_file_in_dir(nup, id, name, depth + 1) {
                return Some(found);
            }
        } else {
            let index = (id - dir_count) as usize;
            if nup.files.get(index).is_some_and(|file| file.name == name) {
                return Some(index);
            }
        }
    }
    None
}

fn child_dir_named(nup: &Nup, parent: u32, name: &str) -> Option<u32> {
    let dir = nup.dirs.get(parent as usize)?;
    let dir_count = nup.dirs.len() as u32;
    for slot in dir.first_child..dir.first_child.saturating_add(dir.child_count) {
        let id = *nup.children.get(slot as usize)?;
        if id < dir_count {
            let sub = nup.dirs.get(id as usize)?;
            if sub.name.eq_ignore_ascii_case(name) {
                return Some(id);
            }
        }
    }
    None
}

/// A package tree nested as `<root>/program/<n>/{exefs,romfs}` instead of directly below the
/// package root. The first matching program entry in table order is used.
fn nested_program_dir(nup: &Nup, root: u32, name: &str) -> Option<u32> {
    let program = child_dir_named(nup, root, "program")?;
    let dir = nup.dirs.get(program as usize)?;
    let dir_count = nup.dirs.len() as u32;
    for slot in dir.first_child..dir.first_child.saturating_add(dir.child_count) {
        let Some(id) = nup.children.get(slot as usize).copied() else {
            continue;
        };
        if id >= dir_count {
            continue;
        }
        if let Some(found) = child_dir_named(nup, id, name) {
            return Some(found);
        }
    }
    None
}

fn valid_package_dir(nup: &Nup, directory: u32) -> bool {
    directory != NO_DIR && (directory as usize) < nup.dirs.len()
}

/// Resolve each package's effective ExeFS and RomFS directories after the directory and child
/// tables are parsed. A recorded directory remains authoritative when valid; when it is absent,
/// the package root's direct `exefs`/`romfs` child and then `program/<n>/{exefs,romfs}` supply
/// the directory. A recorded ExeFS directory without `main` also defers to a root-level ExeFS.
fn resolve_package_dirs(nup: &mut Nup) {
    let configs: Vec<(u32, u32)> = nup
        .packages
        .iter()
        .map(|package| {
            let root = valid_package_dir(nup, package.root_dir).then_some(package.root_dir);
            let recorded_exefs =
                valid_package_dir(nup, package.exefs_dir).then_some(package.exefs_dir);
            let root_exefs = root.and_then(|root| {
                child_dir_named(nup, root, "exefs")
                    .or_else(|| nested_program_dir(nup, root, "exefs"))
            });
            let recorded_exefs_has_main =
                recorded_exefs.is_some_and(|dir| find_file_in_dir(nup, dir, "main", 0).is_some());
            let exefs = if recorded_exefs_has_main {
                recorded_exefs.unwrap_or(NO_DIR)
            } else if let Some(root_exefs) = root_exefs {
                root_exefs
            } else {
                recorded_exefs.unwrap_or(NO_DIR)
            };
            let recorded_romfs =
                valid_package_dir(nup, package.romfs_dir).then_some(package.romfs_dir);
            let romfs = recorded_romfs
                .or_else(|| {
                    root.and_then(|root| {
                        child_dir_named(nup, root, "romfs")
                            .or_else(|| nested_program_dir(nup, root, "romfs"))
                    })
                })
                .unwrap_or(NO_DIR);
            (exefs, romfs)
        })
        .collect();
    for (package, (exefs_dir, romfs_dir)) in nup.packages.iter_mut().zip(configs) {
        package.exefs_dir = exefs_dir;
        package.romfs_dir = romfs_dir;
    }
}

/// Read up to `want` bytes of one packed file, decompressing a codec-1 or raw-zstd prefix. This
/// is deliberately bounded: identification reads only the NSO header, never the whole archive.
fn read_file_prefix(file: &mut File, node: &FileNode, want: usize) -> Result<Vec<u8>, String> {
    let want = want.min(node.size as usize);
    if want == 0 {
        return Ok(Vec::new());
    }
    let stored = if node.extent_size != 0 {
        node.extent_size
    } else {
        node.size.saturating_add(64 * 1024)
    };
    file.seek(SeekFrom::Start(node.extent_offset))
        .map_err(|error| error.to_string())?;
    let mut magic = [0_u8; 4];
    let read = (&mut *file)
        .take(4)
        .read(&mut magic)
        .map_err(|error| error.to_string())?;
    let zstd_frame = read == 4 && magic == [0x28, 0xB5, 0x2F, 0xFD];
    file.seek(SeekFrom::Start(node.extent_offset))
        .map_err(|error| error.to_string())?;
    if node.codec != 0 || zstd_frame {
        let reader = (&mut *file).take(stored);
        let mut decoder = zstd::stream::read::Decoder::new(reader).map_err(|error| {
            format!(
                "{} could not be decompressed for identification: {error}",
                node.name
            )
        })?;
        let mut out = Vec::with_capacity(want);
        let mut buffer = [0_u8; 1024];
        while out.len() < want {
            match decoder.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    let take = read.min(want - out.len());
                    out.extend_from_slice(&buffer[..take]);
                }
                // A trailing frame from the next file can error after the header this read needs.
                Err(_) if !out.is_empty() => break,
                Err(error) => return Err(error.to_string()),
            }
        }
        return Ok(out);
    }
    let mut out = vec![0_u8; want];
    file.read_exact(&mut out)
        .map_err(|error| error.to_string())?;
    Ok(out)
}

/// Read a `main` Build ID from an NSO0 header.
pub fn read_build_id_bytes(header: &[u8]) -> Option<String> {
    if header.len() < 0x54 || &header[..4] != b"NSO0" {
        return None;
    }
    Some(
        header[0x40..0x54]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

/// Read one package's `exefs/main` NSO0 Build ID without extracting the archive.
fn read_package_main_build_id(file: &mut File, nup: &Nup, package: usize) -> Option<String> {
    let package = nup.packages.get(package)?;
    if package.exefs_dir == NO_DIR {
        return None;
    }
    let file_index = find_file_in_dir(nup, package.exefs_dir, "main", 0)?;
    let node = nup.files.get(file_index)?;
    let header = read_file_prefix(file, node, 0x54).ok()?;
    read_build_id_bytes(&header)
}

/// Identify a `.nup` from its title table and the base `main` header, before any extraction.
///
/// The returned candidates come from [`crate::game::identify`]. A title id family match is enough
/// to name the game; the Build ID adds evidence. An unknown or ambiguous package has
/// `detected == None` and must be refused by the caller rather than extracted into a guess.
pub fn identify_nup(nup_path: &Path) -> Result<NupIdentity, String> {
    let mut file = File::open(nup_path)
        .map_err(|error| format!("cannot open {}: {error}", nup_path.display()))?;
    let nup = parse_nup(&mut file)?;
    let mut titles = Vec::with_capacity(nup.packages.len());
    for (index, package) in nup.packages.iter().enumerate() {
        let has_exefs = package.exefs_dir != NO_DIR;
        let has_romfs = package.romfs_dir != NO_DIR;
        titles.push(NupTitle {
            index,
            title_id: package.title_id,
            version: package.version,
            has_exefs,
            has_romfs,
            romfs_bytes: if has_romfs {
                dir_bytes(&nup, package.romfs_dir, 0)
            } else {
                0
            },
        });
    }
    let mut base_index = choose_base(&nup);
    let mut data_index = base_index.and_then(|base| choose_data_title(&nup, base, None));
    let mut main_build_id = None;
    if let Some(base) = base_index {
        main_build_id = read_package_main_build_id(&mut file, &nup, base);
    }
    let title_ids: Vec<u64> = titles.iter().map(|title| title.title_id).collect();
    let candidates = crate::game::identify(&title_ids, main_build_id.as_deref());
    let detected = match candidates.as_slice() {
        [profile] => Some(profile.kind),
        _ => None,
    };
    if let Some(profile) = detected.map(|kind| kind.profile()) {
        // A Switch 2 Edition package carries both the Switch 1 base title and the Switch 2
        // program. Report the program's own ExeFS identity: the base title's Build ID belongs to
        // a different executable set and must never be shown as the package's main module.
        if let Some(program) = choose_program_for_profile(&mut file, &nup, profile) {
            base_index = Some(program);
            main_build_id = read_package_main_build_id(&mut file, &nup, program);
        }
        // The XB1 Switch 2 shape keeps the game RomFS in program index 0, which also ships an
        // ExeFS. The size-based rule deliberately skips ExeFS titles, so the recorded
        // program-zero title id decides the data index once the profile is known.
        if let Some(id) = profile.romfs_program_title_id {
            data_index = titles
                .iter()
                .find(|title| title.title_id == id && title.has_romfs)
                .map(|title| title.index);
        } else if profile.nup_layout == NupLayout::Switch2Dlc {
            // The profile's archive decides the game RomFS title even when the selected ExeFS
            // package carries a placeholder RomFS of its own.
            data_index = base_index.and_then(|base| choose_data_title(&nup, base, Some(profile)));
        }
    }
    Ok(NupIdentity {
        titles,
        base_index,
        data_index,
        main_build_id,
        candidates,
        detected,
    })
}

/// Persist the validated dump path in `launcher.json` (`dump_dir`).
pub fn save_dump_path(install_root: &Path, dump: &Path) -> Result<(), String> {
    let mut updates = std::collections::BTreeMap::new();
    updates.insert(
        "dump_dir".to_string(),
        serde_json::Value::String(dump.to_string_lossy().into_owned()),
    );
    crate::config::writer::write_launcher_json(&install_root.join("launcher.json"), &updates)
        .map_err(|error| error.to_string())
}

// ---------------------------------------------------------------------------------------------
// .nup (https://github.com/a55uka/nup, format 1)
// ---------------------------------------------------------------------------------------------

const NO_DIR: u32 = 0xFFFF_FFFF;
const KIND_BASE: u8 = 0;
const KIND_UPDATE: u8 = 1;
const KIND_ADDON: u8 = 2;
const MARKER: &str = ".nup_done";

struct Package {
    title_id: u64,
    root_dir: u32,
    exefs_dir: u32,
    romfs_dir: u32,
    version: u32,
    kind: u8,
}

struct Dir {
    name: String,
    first_child: u32,
    child_count: u32,
}

struct FileNode {
    name: String,
    size: u64,
    extent_offset: u64,
    extent_size: u64,
    codec: u8,
}

struct Nup {
    uuid: [u8; 16],
    file_size: u64,
    packages: Vec<Package>,
    dirs: Vec<Dir>,
    files: Vec<FileNode>,
    children: Vec<u32>,
}

fn u32_at(bytes: &[u8], offset: usize) -> Result<u32, String> {
    bytes
        .get(offset..offset + 4)
        .map(|slice| u32::from_le_bytes(slice.try_into().unwrap()))
        .ok_or_else(|| "The .nup file is truncated.".to_string())
}

fn u64_at(bytes: &[u8], offset: usize) -> Result<u64, String> {
    bytes
        .get(offset..offset + 8)
        .map(|slice| u64::from_le_bytes(slice.try_into().unwrap()))
        .ok_or_else(|| "The .nup file is truncated.".to_string())
}

fn parse_nup(file: &mut File) -> Result<Nup, String> {
    let real_size = file.metadata().map_err(|error| error.to_string())?.len();
    let mut header = [0_u8; 0x80];
    file.read_exact(&mut header)
        .map_err(|_| "This file is too small to be a .nup package.".to_string())?;
    if &header[0..4] != b"NUP\x01" {
        return Err("This is not a .nup package (wrong header).".into());
    }
    let toc_offset = u64_at(&header, 0x08)?;
    let toc_size = u64_at(&header, 0x10)?;
    let file_size = u64_at(&header, 0x40)?;
    if u32_at(&header, 0x4C)? != 0 {
        return Err("This .nup uses features this launcher does not know.".into());
    }
    if file_size != real_size
        || toc_offset
            .checked_add(toc_size)
            .is_none_or(|end| end > real_size)
        || toc_size > (1 << 30)
    {
        return Err("The .nup file is damaged or incomplete (size mismatch).".into());
    }
    let mut uuid = [0_u8; 16];
    uuid.copy_from_slice(&header[0x50..0x60]);

    let mut toc = vec![0_u8; toc_size as usize];
    file.seek(SeekFrom::Start(toc_offset))
        .map_err(|error| error.to_string())?;
    file.read_exact(&mut toc)
        .map_err(|error| error.to_string())?;
    if toc.get(0..4) != Some(b"TOC\x01") {
        return Err("The .nup table of contents is invalid.".into());
    }
    let package_count = u32_at(&toc, 4)? as usize;
    let dir_count = u64_at(&toc, 8)? as usize;
    let file_count = u64_at(&toc, 0x10)? as usize;
    let pool_offset = u64_at(&toc, 0x18)? as usize;
    let pool_size = u64_at(&toc, 0x20)? as usize;
    let pool = toc
        .get(pool_offset..pool_offset.saturating_add(pool_size))
        .ok_or("The .nup string table is out of bounds.")?;
    let name_at = |offset: u32, length: u32| -> Result<String, String> {
        let (offset, length) = (offset as usize, length as usize);
        let raw = pool
            .get(offset..offset.saturating_add(length))
            .ok_or("A name in the .nup is out of bounds.")?;
        Ok(String::from_utf8_lossy(raw).into_owned())
    };

    let mut position = 0x30_usize;
    let mut packages = Vec::with_capacity(package_count);
    for _ in 0..package_count {
        packages.push(Package {
            title_id: u64_at(&toc, position)?,
            root_dir: u32_at(&toc, position + 0x08)?,
            exefs_dir: u32_at(&toc, position + 0x0C)?,
            romfs_dir: u32_at(&toc, position + 0x10)?,
            version: u32_at(&toc, position + 0x14)?,
            kind: *toc
                .get(position + 0x18)
                .ok_or("The .nup file is truncated.")?,
        });
        position += 0x40;
    }
    let mut dirs = Vec::with_capacity(dir_count);
    for _ in 0..dir_count {
        dirs.push(Dir {
            name: name_at(u32_at(&toc, position)?, u32_at(&toc, position + 4)?)?,
            first_child: u32_at(&toc, position + 8)?,
            child_count: u32_at(&toc, position + 0x0C)?,
        });
        position += 0x18;
    }
    let mut files = Vec::with_capacity(file_count);
    for _ in 0..file_count {
        files.push(FileNode {
            name: name_at(u32_at(&toc, position)?, u32_at(&toc, position + 4)?)?,
            size: u64_at(&toc, position + 8)?,
            extent_offset: u64_at(&toc, position + 0x10)?,
            extent_size: u64_at(&toc, position + 0x18)?,
            codec: *toc
                .get(position + 0x40)
                .ok_or("The .nup file is truncated.")?,
        });
        position += 0x50;
    }
    if pool_offset < position || !(pool_offset - position).is_multiple_of(4) {
        return Err("The .nup table of contents is invalid.".into());
    }
    let children = (0..(pool_offset - position) / 4)
        .map(|index| u32_at(&toc, position + index * 4))
        .collect::<Result<Vec<_>, _>>()?;
    let mut nup = Nup {
        uuid,
        file_size,
        packages,
        dirs,
        files,
        children,
    };
    resolve_package_dirs(&mut nup);
    Ok(nup)
}

fn safe_name(name: &str) -> Result<&str, String> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', ':', '\0']) {
        return Err(format!("The .nup contains an unsafe file name: {name:?}"));
    }
    Ok(name)
}

/// Extraction phase, used by the background NUP worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NupPhase {
    /// Header read; only the archive size is known.
    Open,
    /// Table of contents being parsed.
    Toc,
    /// Files being copied out.
    Extracting,
    /// Extracted tree being scanned for the Build ID/DLC/version report.
    Scanning,
    /// Extraction finished.
    Complete,
}

/// One progress event from `extract_nup_with_progress`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NupProgress {
    pub phase: NupPhase,
    /// `base`, `update <version>` or `dlc <id>` while extracting.
    pub component: String,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub files_done: u64,
    pub files_total: u64,
}

impl NupProgress {
    pub fn fraction(&self) -> f32 {
        if self.bytes_total == 0 {
            0.0
        } else {
            (self.bytes_done as f32 / self.bytes_total as f32).clamp(0.0, 1.0)
        }
    }
}

struct Extractor<'a> {
    nup: &'a Nup,
    source: BufReader<File>,
    done: u64,
    total: u64,
    files_done: u64,
    files_total: u64,
    component: String,
    progress: &'a mut dyn FnMut(NupProgress),
    cancel: &'a dyn Fn() -> bool,
}

impl Extractor<'_> {
    fn emit(&mut self, phase: NupPhase) {
        (self.progress)(NupProgress {
            phase,
            component: self.component.clone(),
            bytes_done: self.done,
            bytes_total: self.total,
            files_done: self.files_done,
            files_total: self.files_total,
        });
    }

    fn dir_total(&self, directory: u32, depth: u32) -> u64 {
        if depth > 64 {
            return 0;
        }
        let Some(dir) = self.nup.dirs.get(directory as usize) else {
            return 0;
        };
        let dir_count = self.nup.dirs.len() as u32;
        (dir.first_child..dir.first_child.saturating_add(dir.child_count))
            .filter_map(|slot| self.nup.children.get(slot as usize).copied())
            .map(|id| {
                if id < dir_count {
                    self.dir_total(id, depth + 1)
                } else {
                    self.nup
                        .files
                        .get((id - dir_count) as usize)
                        .map_or(0, |file| file.size)
                }
            })
            .sum()
    }

    fn dir_files(&self, directory: u32, depth: u32) -> u64 {
        if depth > 64 {
            return 0;
        }
        let Some(dir) = self.nup.dirs.get(directory as usize) else {
            return 0;
        };
        let dir_count = self.nup.dirs.len() as u32;
        (dir.first_child..dir.first_child.saturating_add(dir.child_count))
            .filter_map(|slot| self.nup.children.get(slot as usize).copied())
            .map(|id| {
                if id < dir_count {
                    self.dir_files(id, depth + 1)
                } else {
                    u64::from(((id - dir_count) as usize) < self.nup.files.len())
                }
            })
            .sum()
    }

    fn dir(&mut self, directory: u32, out: &Path, depth: u32) -> Result<(), String> {
        if depth > 64 {
            return Err("The .nup folder tree is too deep.".into());
        }
        let dir = self
            .nup
            .dirs
            .get(directory as usize)
            .ok_or("The .nup refers to a folder that does not exist.")?;
        fs::create_dir_all(out)
            .map_err(|error| format!("cannot create {}: {error}", out.display()))?;
        let dir_count = self.nup.dirs.len() as u32;
        for slot in dir.first_child..dir.first_child.saturating_add(dir.child_count) {
            let id = *self
                .nup
                .children
                .get(slot as usize)
                .ok_or("The .nup folder listing is out of bounds.")?;
            if id < dir_count {
                let sub = &self.nup.dirs[id as usize];
                self.dir(id, &out.join(safe_name(&sub.name)?), depth + 1)?;
            } else {
                let file = self
                    .nup
                    .files
                    .get((id - dir_count) as usize)
                    .ok_or("The .nup refers to a file that does not exist.")?;
                self.file(file, &out.join(safe_name(&file.name)?))?;
            }
        }
        Ok(())
    }

    fn file(&mut self, file: &FileNode, destination: &Path) -> Result<(), String> {
        if (self.cancel)() {
            return Err("cancelled".into());
        }
        let mut out = BufWriter::with_capacity(
            1 << 20,
            File::create(destination)
                .map_err(|error| format!("cannot write {}: {error}", destination.display()))?,
        );
        if file.size > 0 {
            if file
                .extent_offset
                .checked_add(file.extent_size)
                .is_none_or(|end| end > self.nup.file_size)
            {
                return Err(format!("{} points outside the .nup file.", file.name));
            }
            self.source
                .seek(SeekFrom::Start(file.extent_offset))
                .map_err(|error| error.to_string())?;
            let mut part = (&mut self.source).take(file.extent_size);
            let written = match file.codec {
                0 => std::io::copy(&mut part, &mut out).map_err(|error| error.to_string())?,
                1 => {
                    let mut decoder = zstd::stream::read::Decoder::new(&mut part)
                        .map_err(|error| error.to_string())?;
                    std::io::copy(&mut decoder, &mut out).map_err(|error| {
                        format!("{} could not be decompressed: {error}", file.name)
                    })?
                }
                codec => {
                    return Err(format!(
                        "{} uses an unknown compression ({codec}).",
                        file.name
                    ))
                }
            };
            if written != file.size {
                return Err(format!("{} has the wrong size after unpacking.", file.name));
            }
        }
        out.flush()
            .map_err(|error| format!("cannot write {}: {error}", destination.display()))?;
        self.done += file.size;
        self.files_done += 1;
        self.emit(NupPhase::Extracting);
        Ok(())
    }
}

fn uuid_hex(uuid: &[u8; 16]) -> String {
    uuid.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// One package to write, and which of its two trees to write. The Switch 2 `--dlc` shape writes
/// the base title's ExeFS to `exefs/` (not `base/exefs`) and the game RomFS to `dlc/<id>/romfs`.
struct ExtractJob<'a> {
    package: &'a Package,
    destination: PathBuf,
    exefs: bool,
    romfs: bool,
    label: String,
}

/// Unpack a `.nup` package into `out` (`base/`, `updates/<version>/`, `dlc/<id>/`).
/// A finished unpack of the same package is reused.
pub fn extract_nup(
    nup_path: &Path,
    out: &Path,
    cancel: &dyn Fn() -> bool,
) -> Result<PathBuf, String> {
    extract_nup_with_progress(nup_path, out, cancel, &mut |_| {})
}

/// The progress-aware form. `progress` is called after the header, after the TOC and after every
/// extracted file; the worker keeps it off the UI thread and throttles before publishing.
pub fn extract_nup_with_progress(
    nup_path: &Path,
    out: &Path,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(NupProgress),
) -> Result<PathBuf, String> {
    extract_nup_with_layout(nup_path, out, NupLayout::BaseDir, cancel, progress)
}

/// Extract a `.nup` for one title. The layout comes from the game profile:
///
/// * [`NupLayout::BaseDir`]: the launcher's original `base/`, `updates/<v>/`, `dlc/<id>/` tree.
/// * [`NupLayout::Switch2Dlc`]: the upstream `--dlc` shape: the highest-version ExeFS title
///   becomes `exefs/`, the largest RomFS-only data title becomes `dlc/<id>/romfs` with `romfs`
///   pointing at it, and the remaining add-on titles become normal `dlc/<id>/romfs` folders.
/// * [`NupLayout::Switch2Program`]: the recorded Switch 2 program title becomes `exefs/`, every
///   ExeFS-bearing title with RomFS is merged into `romfs/` in ascending version order, and every
///   add-on becomes a normal `dlc/<id>/romfs` folder.
///
/// When the profile names a RomFS archive (`bf2.ard`/`bf3.ard`/`sts.ard`) the extracted tree must
/// contain it; an incomplete package is an error, never a silently accepted dump.
pub fn extract_nup_for_game(
    nup_path: &Path,
    out: &Path,
    game: GameKind,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(NupProgress),
) -> Result<PathBuf, String> {
    let profile = game.profile();
    check_independent_root(out, game)?;
    let extracted = extract_nup_with_layout_for(
        nup_path,
        out,
        profile.nup_layout,
        Some(profile),
        profile.program_title_id,
        profile.romfs_program_title_id,
        cancel,
        progress,
    )?;
    // A missing `bf3.ard` or `sts.ard` means the package did not carry the game data at all. The
    // original BaseDir flow reports the same fact through `scan_for_game`; it is left unchanged
    // here to keep XC2 imports compatible. XB1 records the program-zero title id instead of an
    // archive name, because its RomFS has no verified archive file name.
    if matches!(
        profile.nup_layout,
        NupLayout::Switch2Dlc | NupLayout::Switch2Program
    ) {
        if let Some(archive) = profile.romfs_archive {
            if !extracted.join("romfs").join(archive).is_file() {
                return Err(format!(
                    "The extracted game files do not contain romfs/{archive}; this .nup is incomplete for {}.",
                    profile.label
                ));
            }
        }
    }
    if profile.nup_layout == NupLayout::Switch2Program {
        // The program title supplies the whole ExeFS. Refuse a mixed or base-only executable
        // set instead of letting a later step discover it.
        for module in profile.modules {
            let path = extracted.join("exefs").join(module);
            match read_build_id(&path) {
                Some(build_id) if profile.matches_module_build_id(module, &build_id) => {}
                Some(build_id) => {
                    return Err(format!(
                        "The extracted ExeFS {module} Build ID {build_id} is not the {} program identity {}; the package did not supply a coherent {} executable set.",
                        profile.label,
                        profile.module_build_id(module).unwrap_or("<unrecorded>"),
                        profile.label
                    ))
                }
                None => {
                    return Err(format!(
                        "The extracted game files have no readable NSO0 {} ExeFS {module} module; this .nup is incomplete for {}.",
                        profile.label, profile.label
                    ))
                }
            }
        }
    }
    if profile.nup_layout == NupLayout::Switch2ProgramZero {
        let romfs = extracted.join("romfs");
        let has_content = romfs.is_dir()
            && std::fs::read_dir(&romfs)
                .map(|mut entries| entries.next().is_some())
                .unwrap_or(false);
        if !has_content {
            return Err(format!(
                "The extracted game files do not contain program 0's RomFS; this .nup is incomplete for {}.",
                profile.label
            ));
        }
    }
    write_game_marker(&extracted, game)?;
    Ok(extracted)
}

/// The layout-aware extraction core. `out` is replaced, so a stale tree from another game or
/// layout can never be mistaken for this import.
pub fn extract_nup_with_layout(
    nup_path: &Path,
    out: &Path,
    layout: NupLayout,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(NupProgress),
) -> Result<PathBuf, String> {
    extract_nup_with_layout_for(nup_path, out, layout, None, 0, None, cancel, progress)
}

/// The extraction core with the per-title program facts. `profile` supplies the identity and
/// module contract for the Switch 2 program layout. `program_title_id` and `romfs_title_id` are
/// zero/None for the other layouts; the XB1 shape uses them to select the Switch 2 program and
/// program index 0 by recorded title id instead of guessing from size.
#[allow(clippy::too_many_arguments)]
fn extract_nup_with_layout_for(
    nup_path: &Path,
    out: &Path,
    layout: NupLayout,
    profile: Option<&GameProfile>,
    program_title_id: u64,
    romfs_title_id: Option<u64>,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(NupProgress),
) -> Result<PathBuf, String> {
    let mut file = File::open(nup_path)
        .map_err(|error| format!("cannot open {}: {error}", nup_path.display()))?;
    let archive_size = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
    progress(NupProgress {
        phase: NupPhase::Open,
        component: "header".into(),
        bytes_done: 0,
        bytes_total: archive_size,
        files_done: 0,
        files_total: 0,
    });
    progress(NupProgress {
        phase: NupPhase::Toc,
        component: "toc".into(),
        bytes_done: 0,
        bytes_total: archive_size,
        files_done: 0,
        files_total: 0,
    });
    let nup = parse_nup(&mut file)?;
    let has_addons = nup
        .packages
        .iter()
        .any(|package| package.kind == KIND_ADDON);
    let layout_tag = match layout {
        NupLayout::BaseDir => "base",
        NupLayout::Switch2Dlc => "switch2",
        NupLayout::Switch2ProgramZero => "switch2-p0",
        NupLayout::Switch2Program => "switch2-program",
    };
    let stamp = format!(
        "{}:{}{}:{}",
        uuid_hex(&nup.uuid),
        nup.file_size,
        if has_addons { ":dlc" } else { "" },
        layout_tag
    );
    let switch2_selection = if layout == NupLayout::Switch2Dlc {
        let base_index = choose_switch2_base(&mut file, &nup, profile, program_title_id)
            .ok_or("This .nup has no base game or update in it.")?;
        let data_index = choose_data_title(&nup, base_index, profile);
        Some((base_index, data_index))
    } else {
        None
    };
    if fs::read_to_string(out.join(MARKER))
        .map(|existing| existing.trim() == stamp)
        .unwrap_or(false)
    {
        if let Some((base_index, data_index)) = switch2_selection {
            repair_switch2_dlc_reuse(
                &nup,
                out,
                base_index,
                data_index,
                profile.and_then(|profile| profile.romfs_archive),
                cancel,
            )?;
        }
        // A finished extraction is reused; the caller still gets a complete progress event.
        progress(NupProgress {
            phase: NupPhase::Complete,
            component: "reused".into(),
            bytes_done: archive_size,
            bytes_total: archive_size,
            files_done: 0,
            files_total: 0,
        });
        return Ok(out.to_path_buf());
    }
    // Extract into a sibling staging tree and publish it only after the marker is written. An
    // interrupted, cancelled or failed import must never delete the dump the player already has:
    // the previous tree is swapped aside and restored if the publish fails. This also means a
    // partial tree left by an earlier crash is not silently destroyed before the new run proves it
    // can finish; it is replaced (or the old one comes back) once the new extraction is complete.
    let staging = out.with_file_name(format!(
        ".{}.extract-{}",
        out.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("nup"),
        std::process::id()
    ));
    if staging.exists() {
        fs::remove_dir_all(&staging)
            .map_err(|error| format!("cannot clear {}: {error}", staging.display()))?;
    }
    fs::create_dir_all(&staging)
        .map_err(|error| format!("cannot create {}: {error}", staging.display()))?;
    let mut staging_tree = StagingTree {
        path: staging.clone(),
        keep: false,
    };

    let mut jobs: Vec<ExtractJob<'_>> = Vec::new();
    let data_index = match layout {
        NupLayout::BaseDir => {
            for package in &nup.packages {
                let destination = match package.kind {
                    KIND_BASE => staging.join("base"),
                    KIND_UPDATE => staging.join("updates").join(package.version.to_string()),
                    KIND_ADDON => staging
                        .join("dlc")
                        .join(format!("{:016X}", package.title_id)),
                    _ => continue,
                };
                let label = match package.kind {
                    KIND_BASE => "base".to_string(),
                    KIND_UPDATE => format!("update {}", package.version),
                    _ => format!("dlc {:016X}", package.title_id),
                };
                jobs.push(ExtractJob {
                    package,
                    destination,
                    exefs: package.exefs_dir != NO_DIR,
                    romfs: package.romfs_dir != NO_DIR,
                    label,
                });
            }
            None
        }
        NupLayout::Switch2Dlc => {
            let (base_index, data_index) =
                switch2_selection.ok_or("This .nup has no base game or update in it.")?;
            let base = &nup.packages[base_index];
            jobs.push(ExtractJob {
                package: base,
                destination: staging.clone(),
                exefs: true,
                // A separate data title replaces the base's placeholder RomFS; when the base
                // package itself is the data source its RomFS is extracted at the root.
                romfs: base.romfs_dir != NO_DIR && data_index.is_none(),
                label: "base".into(),
            });
            for (index, package) in nup.packages.iter().enumerate() {
                if index == base_index || package.exefs_dir != NO_DIR || package.romfs_dir == NO_DIR
                {
                    continue;
                }
                jobs.push(ExtractJob {
                    package,
                    destination: staging
                        .join("dlc")
                        .join(format!("{:016X}", package.title_id)),
                    exefs: false,
                    romfs: true,
                    label: format!("dlc {:016X}", package.title_id),
                });
            }
            data_index
        }
        NupLayout::Switch2ProgramZero => {
            let base_index = nup
                .packages
                .iter()
                .position(|package| {
                    package.title_id == program_title_id && package.exefs_dir != NO_DIR
                })
                .ok_or_else(|| {
                    format!(
                        "This .nup has no XB1 Switch 2 program title {:016X}; it cannot be imported as Xenoblade 1 Definitive Edition.",
                        program_title_id
                    )
                })?;
            let base = &nup.packages[base_index];
            jobs.push(ExtractJob {
                package: base,
                destination: staging.clone(),
                exefs: true,
                // The Switch 2 program's RomFS is a five-byte placeholder, not game data.
                romfs: false,
                label: "base".into(),
            });
            let data_index = romfs_title_id
                .and_then(|id| {
                    nup.packages
                        .iter()
                        .position(|package| package.title_id == id && package.romfs_dir != NO_DIR)
                })
                .ok_or_else(|| {
                    "This .nup has no XB1 program index 0 RomFS title; the game data is missing."
                        .to_string()
                })?;
            if data_index == base_index {
                return Err(
                    "The .nup records one title as both the Switch 2 program and the program-zero RomFS; it is not a usable XB1 package."
                        .into(),
                );
            }
            let data = &nup.packages[data_index];
            jobs.push(ExtractJob {
                package: data,
                destination: staging.clone(),
                exefs: false,
                romfs: true,
                label: "program 0 romfs".into(),
            });
            for (index, package) in nup.packages.iter().enumerate() {
                if index == base_index || index == data_index || package.romfs_dir == NO_DIR {
                    continue;
                }
                jobs.push(ExtractJob {
                    package,
                    destination: staging
                        .join("dlc")
                        .join(format!("{:016X}", package.title_id)),
                    exefs: false,
                    romfs: true,
                    label: format!("dlc {:016X}", package.title_id),
                });
            }
            Some(data_index)
        }
        NupLayout::Switch2Program => {
            let program_index = match profile {
                Some(profile) => choose_program_for_profile(&mut file, &nup, profile),
                None => choose_program(&nup, program_title_id),
            }
            .ok_or_else(|| {
                format!(
                    "This .nup has no Switch 2 program ExeFS title (expected {:016X}); it cannot be imported as this title.",
                    program_title_id
                )
            })?;
            let program = &nup.packages[program_index];
            jobs.push(ExtractJob {
                package: program,
                destination: staging.clone(),
                exefs: true,
                // A program title's RomFS, when present, is merged with the other ExeFS titles
                // below. Only one executable set is ever written.
                romfs: false,
                label: "program".into(),
            });
            // The base and update carry their own game data. Extract in ascending version order so
            // the update's files win, exactly as the reference extractor does. Extracting an
            // update over the base keeps base-only files and replaces changed ones.
            let mut romfs_titles: Vec<usize> = nup
                .packages
                .iter()
                .enumerate()
                .filter(|(_, package)| package.exefs_dir != NO_DIR && package.romfs_dir != NO_DIR)
                .map(|(index, _)| index)
                .collect();
            romfs_titles.sort_by_key(|index| {
                let package = &nup.packages[*index];
                (package.version, package.title_id)
            });
            for index in romfs_titles {
                let package = &nup.packages[index];
                jobs.push(ExtractJob {
                    package,
                    destination: staging.clone(),
                    exefs: false,
                    romfs: true,
                    label: format!("romfs {:016X}", package.title_id),
                });
            }
            let mut addons: Vec<usize> = nup
                .packages
                .iter()
                .enumerate()
                .filter(|(_, package)| package.exefs_dir == NO_DIR && package.romfs_dir != NO_DIR)
                .map(|(index, _)| index)
                .collect();
            addons.sort_by_key(|index| nup.packages[*index].title_id);
            for index in addons {
                let package = &nup.packages[index];
                jobs.push(ExtractJob {
                    package,
                    destination: staging
                        .join("dlc")
                        .join(format!("{:016X}", package.title_id)),
                    exefs: false,
                    romfs: true,
                    label: format!("dlc {:016X}", package.title_id),
                });
            }
            None
        }
    };
    let has_game_title = jobs.iter().any(|job| job.exefs || job.romfs);
    if !has_game_title {
        return Err("This .nup has no base game or update in it.".into());
    }
    let mut extractor = Extractor {
        nup: &nup,
        source: BufReader::with_capacity(1 << 20, file),
        done: 0,
        total: 0,
        files_done: 0,
        files_total: 0,
        component: "base".into(),
        progress,
        cancel,
    };
    for job in &jobs {
        for (enabled, directory) in [
            (job.exefs, job.package.exefs_dir),
            (job.romfs, job.package.romfs_dir),
        ] {
            if enabled && directory != NO_DIR && (directory as usize) < nup.dirs.len() {
                let bytes = extractor.dir_total(directory, 0);
                let files = extractor.dir_files(directory, 0);
                extractor.total += bytes;
                extractor.files_total += files;
            }
        }
    }
    extractor.emit(NupPhase::Extracting);
    for job in &jobs {
        if job.package.root_dir as usize >= nup.dirs.len() {
            return Err("The .nup package tree is invalid.".into());
        }
        extractor.component = job.label.clone();
        extractor.emit(NupPhase::Extracting);
        for (enabled, directory, name) in [
            (job.exefs, job.package.exefs_dir, "exefs"),
            (job.romfs, job.package.romfs_dir, "romfs"),
        ] {
            if !enabled || directory == NO_DIR {
                continue;
            }
            if directory as usize >= nup.dirs.len() {
                return Err("The .nup package tree is invalid.".into());
            }
            extractor.dir(directory, &job.destination.join(name), 0)?;
        }
    }
    // The Switch 2 game RomFS is one add-on title. Point `romfs` at it instead of duplicating a
    // multi-GiB tree. Unix uses a relative symlink that survives the publish rename. Windows uses
    // an absolute junction created after the publish rename, because NTFS junctions cannot store a
    // relative target; a filesystem that refuses the link still falls back to a real copy.
    let mut deferred_romfs_id: Option<String> = None;
    if layout == NupLayout::Switch2Dlc {
        if let Some(index) = data_index {
            let link = staging.join("romfs");
            if fs::symlink_metadata(&link).is_err() {
                let id = format!("{:016X}", nup.packages[index].title_id);
                if cfg!(windows) {
                    deferred_romfs_id = Some(id);
                } else {
                    create_switch2_romfs_link(&staging, &link, &id, cancel)?;
                }
            }
        }
    }
    fs::write(staging.join(MARKER), stamp)
        .map_err(|error| format!("cannot write {}: {error}", staging.join(MARKER).display()))?;
    // Publish only now: the previous tree is moved aside first so a failed publish restores it
    // instead of leaving the player with neither the old dump nor the new one.
    let previous = staging.with_file_name(format!(
        ".{}.previous-{}",
        out.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("nup"),
        std::process::id()
    ));
    if previous.exists() {
        fs::remove_dir_all(&previous)
            .map_err(|error| format!("cannot clear {}: {error}", previous.display()))?;
    }
    let had_previous = out.exists();
    if had_previous {
        fs::rename(out, &previous).map_err(|error| {
            format!(
                "cannot move the previous dump {} aside: {error}",
                out.display()
            )
        })?;
    }
    if let Err(error) = fs::rename(&staging, out) {
        if had_previous {
            let _ = fs::rename(&previous, out);
        }
        return Err(format!(
            "the .nup was extracted but cannot be published to {}: {error}",
            out.display()
        ));
    }
    if let Some(id) = deferred_romfs_id {
        if let Err(error) = link_switch2_romfs_after_publish(out, &id, cancel) {
            let rollback = rollback_failed_publish(out, &staging, &previous, had_previous);
            return Err(format!(
                "the .nup was extracted but cannot link romfs in {}: {error}; {}",
                out.display(),
                match rollback {
                    Ok(()) if had_previous => "the previous dump was restored".to_string(),
                    Ok(()) => "the incomplete new dump was removed".to_string(),
                    Err(rollback_error) => format!("rollback failed: {rollback_error}"),
                }
            ));
        }
    }
    staging_tree.keep = true;
    if had_previous {
        // The new tree is in place and complete; the copy moved aside is now redundant.
        let _ = fs::remove_dir_all(&previous);
    }
    extractor.emit(NupPhase::Complete);
    Ok(out.to_path_buf())
}

/// Remove a half-written staging tree unless the extraction was published.
struct StagingTree {
    path: PathBuf,
    keep: bool,
}

impl Drop for StagingTree {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Create the `romfs` directory link in `tree` to `dlc/<id>/romfs`. Unix stores a relative
/// symlink so the link survives a publish rename; Windows creates an absolute junction against
/// the final tree. A host that refuses a directory link receives a recursive copy of the data
/// title instead.
fn create_switch2_romfs_link(
    tree: &Path,
    link: &Path,
    id: &str,
    cancel: &dyn Fn() -> bool,
) -> Result<(), String> {
    let relative = PathBuf::from("dlc").join(id).join("romfs");
    if cfg!(windows) {
        let absolute_tree = if tree.is_absolute() {
            tree.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|error| format!("cannot resolve {}: {error}", tree.display()))?
                .join(tree)
        };
        let target = absolute_tree.join(&relative);
        match SystemHostFs.link_dir(&target, link) {
            Ok(_) => Ok(()),
            Err(link_error) => copy_tree(&target, link, cancel).map_err(|copy_error| {
                format!(
                    "cannot link {} -> {} ({link_error}); fallback copy failed: {copy_error}",
                    link.display(),
                    target.display()
                )
            }),
        }
    } else {
        let target = tree.join(&relative);
        match crate::platform::fs::link_relative_dir(&relative, link) {
            Ok(_) => Ok(()),
            Err(link_error) => copy_tree(&target, link, cancel).map_err(|copy_error| {
                format!(
                    "cannot link {} -> {} ({link_error}); fallback copy failed: {copy_error}",
                    link.display(),
                    target.display()
                )
            }),
        }
    }
}

fn link_switch2_romfs_after_publish(
    out: &Path,
    id: &str,
    cancel: &dyn Fn() -> bool,
) -> Result<(), String> {
    create_switch2_romfs_link(out, &out.join("romfs"), id, cancel)
}

fn repair_backup_path(out: &Path, tag: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    loop {
        let counter = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = out.join(format!(
            ".nup-repair-{tag}-{}-{counter}",
            std::process::id()
        ));
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
}

/// Remove a link or partial copy created by this repair attempt. Existing user entries are never
/// passed here.
fn remove_failed_repair_entry(path: &Path) {
    match inspect_path_entry(path) {
        Ok(kind) if kind.is_reparse() => {
            let _ = SystemHostFs.remove_link(path);
        }
        Ok(PathEntryKind::Directory) => {
            let _ = fs::remove_dir_all(path);
        }
        Ok(PathEntryKind::File) => {
            let _ = fs::remove_file(path);
        }
        _ => {}
    }
}

fn link_resolves_to(link: &Path, target: &Path) -> bool {
    match (fs::canonicalize(link), fs::canonicalize(target)) {
        (Ok(link_real), Ok(target_real)) => SystemHostFs.same_path(&link_real, &target_real),
        _ => false,
    }
}

fn collect_nup_romfs_entries(
    nup: &Nup,
    directory: u32,
    prefix: &str,
    depth: u32,
    files: &mut BTreeMap<String, u64>,
    dirs: &mut BTreeSet<String>,
) -> Result<(), String> {
    if depth > 64 {
        return Err("The .nup folder tree is too deep.".into());
    }
    let dir = nup
        .dirs
        .get(directory as usize)
        .ok_or("The .nup refers to a folder that does not exist.")?;
    let dir_count = nup.dirs.len() as u32;
    for slot in dir.first_child..dir.first_child.saturating_add(dir.child_count) {
        let id = *nup
            .children
            .get(slot as usize)
            .ok_or("The .nup folder listing is out of bounds.")?;
        if id < dir_count {
            let sub = nup
                .dirs
                .get(id as usize)
                .ok_or("The .nup refers to a folder that does not exist.")?;
            let name = safe_name(&sub.name)?;
            let path = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}/{name}")
            };
            dirs.insert(path.clone());
            collect_nup_romfs_entries(nup, id, &path, depth + 1, files, dirs)?;
        } else {
            let file = nup
                .files
                .get((id - dir_count) as usize)
                .ok_or("The .nup refers to a file that does not exist.")?;
            let name = safe_name(&file.name)?;
            let path = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}/{name}")
            };
            files.insert(path, file.size);
        }
    }
    Ok(())
}

fn collect_dir_entries(
    directory: &Path,
    prefix: &str,
    depth: u32,
    files: &mut BTreeMap<String, u64>,
    dirs: &mut BTreeSet<String>,
) -> bool {
    if depth > 64 {
        return false;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let Ok(file_type) = entry.file_type() else {
            return false;
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return false;
        };
        let path = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        if file_type.is_dir() {
            dirs.insert(path.clone());
            if !collect_dir_entries(&entry.path(), &path, depth + 1, files, dirs) {
                return false;
            }
        } else if file_type.is_file() {
            let Ok(metadata) = entry.metadata() else {
                return false;
            };
            files.insert(path, metadata.len());
        } else {
            return false;
        }
    }
    true
}

/// True when `root_romfs` recursively matches the base package's RomFS in the NUP table by names
/// and uncompressed sizes, including the empty case.
fn root_romfs_matches_base_placeholder(nup: &Nup, base: usize, root_romfs: &Path) -> bool {
    let Some(package) = nup.packages.get(base) else {
        return false;
    };
    if package.romfs_dir == NO_DIR {
        return false;
    }
    let mut expected_files = BTreeMap::new();
    let mut expected_dirs = BTreeSet::new();
    if collect_nup_romfs_entries(
        nup,
        package.romfs_dir,
        "",
        0,
        &mut expected_files,
        &mut expected_dirs,
    )
    .is_err()
    {
        return false;
    }
    let mut actual_files = BTreeMap::new();
    let mut actual_dirs = BTreeSet::new();
    if !collect_dir_entries(root_romfs, "", 0, &mut actual_files, &mut actual_dirs) {
        return false;
    }
    expected_files == actual_files && expected_dirs == actual_dirs
}

/// Repair the `romfs` view of a reused Switch 2 `--dlc` tree before the caller validates it.
///
/// When a separate data title is selected and `dlc/<id>/romfs` exists, the root `romfs` is
/// created or replaced if it is absent, matches the base placeholder directory from the NUP
/// table, or is a broken or differently directed link. A `romfs` that already resolves to the
/// data title or exposes the profile's archive is left untouched, and any other real directory or
/// entry is preserved.
fn repair_switch2_dlc_reuse(
    nup: &Nup,
    out: &Path,
    base_index: usize,
    data_index: Option<usize>,
    archive: Option<&str>,
    cancel: &dyn Fn() -> bool,
) -> Result<(), String> {
    let Some(data_index) = data_index else {
        return Ok(());
    };
    let data_package = nup
        .packages
        .get(data_index)
        .ok_or("The .nup data title is invalid.")?;
    let id = format!("{:016X}", data_package.title_id);
    let data_romfs = out.join("dlc").join(&id).join("romfs");
    if !data_romfs.is_dir() {
        return Ok(());
    }
    let link = out.join("romfs");
    let entry = inspect_path_entry(&link)
        .map_err(|error| format!("cannot inspect {}: {error}", link.display()))?;
    if matches!(entry, PathEntryKind::Absent) {
        return create_switch2_romfs_link(out, &link, &id, cancel).map_err(|error| {
            remove_failed_repair_entry(&link);
            format!(
                "cannot create the romfs link in {} for dlc/{id}/romfs: {error}",
                out.display()
            )
        });
    }
    if archive.is_some_and(|archive| link.join(archive).is_file())
        || link_resolves_to(&link, &data_romfs)
    {
        return Ok(());
    }
    match entry {
        PathEntryKind::Symlink { .. } | PathEntryKind::Junction { .. } => {
            replace_switch2_romfs_link(&link, out, &id, cancel)
        }
        PathEntryKind::Directory => {
            if root_romfs_matches_base_placeholder(nup, base_index, &link) {
                replace_placeholder_romfs_directory(&link, out, &id, cancel)
            } else {
                Ok(())
            }
        }
        PathEntryKind::File
        | PathEntryKind::OtherReparse { .. }
        | PathEntryKind::Other
        | PathEntryKind::Absent => Ok(()),
    }
}

fn replace_placeholder_romfs_directory(
    link: &Path,
    out: &Path,
    id: &str,
    cancel: &dyn Fn() -> bool,
) -> Result<(), String> {
    let backup = repair_backup_path(out, "placeholder");
    fs::rename(link, &backup).map_err(|error| {
        format!(
            "cannot move the placeholder romfs {} aside: {error}",
            link.display()
        )
    })?;
    match create_switch2_romfs_link(out, link, id, cancel) {
        Ok(()) => fs::remove_dir_all(&backup).map_err(|error| {
            format!(
                "the romfs link was created but the placeholder backup {} cannot be removed: {error}",
                backup.display()
            )
        }),
        Err(error) => {
            remove_failed_repair_entry(link);
            match fs::rename(&backup, link) {
                Ok(()) => Err(format!(
                    "cannot link {} to dlc/{id}/romfs: {error}; the placeholder directory was restored",
                    link.display()
                )),
                Err(restore_error) => Err(format!(
                    "cannot link {} to dlc/{id}/romfs: {error}; restoring the placeholder directory failed: {restore_error} (preserved at {})",
                    link.display(),
                    backup.display()
                )),
            }
        }
    }
}

#[cfg(not(windows))]
fn replace_switch2_romfs_link(
    link: &Path,
    out: &Path,
    id: &str,
    cancel: &dyn Fn() -> bool,
) -> Result<(), String> {
    let backup = repair_backup_path(out, "link");
    fs::rename(link, &backup).map_err(|error| {
        format!(
            "cannot move the existing romfs link {} aside: {error}",
            link.display()
        )
    })?;
    match create_switch2_romfs_link(out, link, id, cancel) {
        Ok(()) => {
            let _ = fs::remove_file(&backup);
            Ok(())
        }
        Err(error) => {
            remove_failed_repair_entry(link);
            match fs::rename(&backup, link) {
                Ok(()) => Err(format!(
                    "cannot replace the romfs link {} with dlc/{id}/romfs: {error}; the previous link was restored",
                    link.display()
                )),
                Err(restore_error) => Err(format!(
                    "cannot replace the romfs link {} with dlc/{id}/romfs: {error}; restoring the previous link failed: {restore_error} (preserved at {})",
                    link.display(),
                    backup.display()
                )),
            }
        }
    }
}

#[cfg(windows)]
fn replace_switch2_romfs_link(
    link: &Path,
    out: &Path,
    id: &str,
    cancel: &dyn Fn() -> bool,
) -> Result<(), String> {
    let previous = inspect_path_entry(link)
        .map_err(|error| format!("cannot inspect {}: {error}", link.display()))?;
    let previous_target = previous.link_target().map(|target| {
        if target.is_relative() {
            link.parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .join(target)
        } else {
            target.to_path_buf()
        }
    });
    SystemHostFs.remove_link(link).map_err(|error| {
        format!(
            "cannot remove the existing romfs link {}: {error}",
            link.display()
        )
    })?;
    match create_switch2_romfs_link(out, link, id, cancel) {
        Ok(()) => Ok(()),
        Err(error) => {
            remove_failed_repair_entry(link);
            let restored = match previous_target {
                Some(target) => SystemHostFs
                    .link_dir(&target, link)
                    .map(|_| ())
                    .map_err(|error| error.to_string()),
                None => Err("the previous link target is unavailable".into()),
            };
            match restored {
                Ok(()) => Err(format!(
                    "cannot replace the romfs link {} with dlc/{id}/romfs: {error}; the previous link was restored",
                    link.display()
                )),
                Err(restore_error) => Err(format!(
                    "cannot replace the romfs link {} with dlc/{id}/romfs: {error}; restoring the previous link failed: {restore_error}",
                    link.display()
                )),
            }
        }
    }
}

fn rollback_failed_publish(
    out: &Path,
    staging: &Path,
    previous: &Path,
    had_previous: bool,
) -> Result<(), String> {
    fs::rename(out, staging).map_err(|error| {
        format!(
            "cannot move the failed new dump {} back to {}: {error}",
            out.display(),
            staging.display()
        )
    })?;
    if had_previous {
        fs::rename(previous, out).map_err(|error| {
            format!(
                "cannot restore the previous dump {} to {}: {error}",
                previous.display(),
                out.display()
            )
        })?;
    }
    Ok(())
}

/// Recursive copy used only when a symlink cannot be created. Cancellation is checked between
/// files, so a fallback copy still stops when the player cancels.
fn copy_tree(source: &Path, destination: &Path, cancel: &dyn Fn() -> bool) -> Result<(), String> {
    if cancel() {
        return Err("NUP extraction was cancelled".into());
    }
    fs::create_dir_all(destination)
        .map_err(|error| format!("cannot create {}: {error}", destination.display()))?;
    let entries = fs::read_dir(source)
        .map_err(|error| format!("cannot read {}: {error}", source.display()))?;
    for entry in entries {
        if cancel() {
            return Err("NUP extraction was cancelled".into());
        }
        let entry = entry.map_err(|error| error.to_string())?;
        let path = entry.path();
        let target = destination.join(entry.file_name());
        if entry
            .file_type()
            .map_err(|error| error.to_string())?
            .is_dir()
        {
            copy_tree(&path, &target, cancel)?;
        } else {
            fs::copy(&path, &target).map_err(|error| {
                format!(
                    "cannot copy {} to {}: {error}",
                    path.display(),
                    target.display()
                )
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "xc2-dump-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn fake_main(build_id: &str) -> Vec<u8> {
        let mut header = vec![0_u8; 0x60];
        header[..4].copy_from_slice(b"NSO0");
        let raw: Vec<u8> = (0..20)
            .map(|index| u8::from_str_radix(&build_id[index * 2..index * 2 + 2], 16).unwrap())
            .collect();
        header[0x40..0x54].copy_from_slice(&raw);
        header
    }

    fn write_dump(root: &Path, build_id: &str) {
        fs::create_dir_all(root.join("exefs")).unwrap();
        fs::create_dir_all(root.join("romfs")).unwrap();
        for name in EXEFS_FILES {
            let bytes = if name == "main" {
                fake_main(build_id)
            } else {
                b"NSO0".to_vec()
            };
            fs::write(root.join("exefs").join(name), bytes).unwrap();
        }
    }

    #[test]
    fn accepts_a_supported_folder_and_reports_checks() {
        let root = temp("valid");
        write_dump(&root, TARGET_MAIN_BUILD_ID_40);
        let report = scan(&root, &supported_builds());
        assert!(report.usable(), "{:?}", report.errors);
        let chosen = report.chosen.unwrap();
        assert_eq!(chosen.kind, "folder");
        assert_eq!(chosen.exefs, root.join("exefs"));
        assert_eq!(chosen.romfs, root.join("romfs"));
        assert!(chosen.checks.iter().all(|check| check.ok));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_wrong_build_id_is_refused_with_a_version_error() {
        let root = temp("wrong-build");
        write_dump(&root, "0000000000000000000000000000000000000001");
        let report = scan(&root, &supported_builds());
        assert!(!report.usable());
        assert!(report.errors.join(" ").contains("different version"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn updates_are_preferred_in_descending_version_order_and_dlc_is_listed() {
        let root = temp("updates");
        write_dump(&root.join("updates/65536"), TARGET_MAIN_BUILD_ID_40);
        write_dump(&root.join("updates/131072"), TARGET_MAIN_BUILD_ID_40);
        fs::create_dir_all(root.join("dlc/04007EF01F8AF001/romfs")).unwrap();
        fs::create_dir_all(root.join("dlc/0100E95004039062/romfs")).unwrap();
        let report = scan(&root, &supported_builds());
        let chosen = report.chosen.expect("update");
        assert_eq!(chosen.version, "131072");
        assert_eq!(report.dlc, vec!["04007EF01F8AF001".to_string()]);
        assert_eq!(report.dlc_dir.as_deref(), Some(root.join("dlc").as_path()));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_selected_base_folder_keeps_the_sibling_addons_visible() {
        let root = temp("base-sibling-dlc");
        let dump = root.join("nup_dump");
        write_dump(&dump.join("base"), TARGET_MAIN_BUILD_ID_40);
        fs::write(dump.join("base/romfs/bf2.ard"), b"archive").unwrap();
        fs::create_dir_all(dump.join("dlc/04007EF01F8AF001/romfs")).unwrap();
        let report = scan_for_game(&dump.join("base"), GameKind::Xc2);
        assert!(report.usable(), "{:?}", report.errors);
        assert_eq!(report.dlc, vec!["04007EF01F8AF001".to_string()]);
        assert_eq!(report.dlc_dir.as_deref(), Some(dump.join("dlc").as_path()));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn save_dump_path_merges_launcher_json() {
        let root = temp("save-dump");
        fs::write(
            root.join("launcher.json"),
            r#"{"keep": true, "dump_dir": "old"}"#,
        )
        .unwrap();
        save_dump_path(&root, Path::new("/games/dump")).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(root.join("launcher.json")).unwrap()).unwrap();
        assert_eq!(value["keep"], true);
        assert_eq!(value["dump_dir"], "/games/dump");
        let _ = fs::remove_dir_all(root);
    }

    /// Build a minimal, uncompressed `.nup` with one base package holding `exefs/main`.
    fn synthetic_nup(directory: &Path, contents: &[u8]) -> PathBuf {
        let names = b"exefs\0main\0";
        let package_offset = 0x30_usize;
        let dirs_offset = package_offset + 0x40;
        let files_offset = dirs_offset + 2 * 0x18;
        let children_offset = files_offset + 0x50;
        let pool_offset = children_offset + 2 * 4;
        let mut toc = vec![0_u8; pool_offset + names.len()];
        toc[..4].copy_from_slice(b"TOC\x01");
        toc[4..8].copy_from_slice(&1_u32.to_le_bytes());
        toc[8..16].copy_from_slice(&2_u64.to_le_bytes());
        toc[0x10..0x18].copy_from_slice(&1_u64.to_le_bytes());
        toc[0x18..0x20].copy_from_slice(&(pool_offset as u64).to_le_bytes());
        toc[0x20..0x28].copy_from_slice(&(names.len() as u64).to_le_bytes());
        // package: base, root 0, exefs 1, no romfs, version 0, kind 0
        let p = package_offset;
        toc[p..p + 8].copy_from_slice(&0_u64.to_le_bytes());
        toc[p + 0x08..p + 0x0C].copy_from_slice(&0_u32.to_le_bytes());
        toc[p + 0x0C..p + 0x10].copy_from_slice(&1_u32.to_le_bytes());
        toc[p + 0x10..p + 0x14].copy_from_slice(&NO_DIR.to_le_bytes());
        toc[p + 0x14..p + 0x18].copy_from_slice(&0_u32.to_le_bytes());
        toc[p + 0x18] = KIND_BASE;
        // dir 0 root -> child slot 0 = dir 1
        let d = dirs_offset;
        toc[d..d + 4].copy_from_slice(&0_u32.to_le_bytes());
        toc[d + 4..d + 8].copy_from_slice(&4_u32.to_le_bytes()); // name "" length 0
        toc[d + 8..d + 0xC].copy_from_slice(&0_u32.to_le_bytes());
        toc[d + 0xC..d + 0x10].copy_from_slice(&1_u32.to_le_bytes());
        // dir 1 exefs -> child slot 1 = file 2
        let d2 = d + 0x18;
        toc[d2..d2 + 4].copy_from_slice(&0_u32.to_le_bytes()); // "exefs" at 0
        toc[d2 + 4..d2 + 8].copy_from_slice(&5_u32.to_le_bytes());
        toc[d2 + 8..d2 + 0xC].copy_from_slice(&1_u32.to_le_bytes());
        toc[d2 + 0xC..d2 + 0x10].copy_from_slice(&1_u32.to_le_bytes());
        // file 0 main, extent after TOC
        let f = files_offset;
        let extent_offset = (0x80 + toc.len()) as u64;
        toc[f..f + 4].copy_from_slice(&6_u32.to_le_bytes()); // "main" at 6
        toc[f + 4..f + 8].copy_from_slice(&4_u32.to_le_bytes());
        toc[f + 8..f + 0x10].copy_from_slice(&(contents.len() as u64).to_le_bytes());
        toc[f + 0x10..f + 0x18].copy_from_slice(&extent_offset.to_le_bytes());
        toc[f + 0x18..f + 0x20].copy_from_slice(&(contents.len() as u64).to_le_bytes());
        toc[f + 0x40] = 0;
        // children: dir 0 slot = 1 (dir), dir 1 slot = 2 (file 0, dir_count=2)
        toc[children_offset..children_offset + 4].copy_from_slice(&1_u32.to_le_bytes());
        toc[children_offset + 4..children_offset + 8].copy_from_slice(&2_u32.to_le_bytes());
        toc[pool_offset..].copy_from_slice(names);

        let file_size = extent_offset + contents.len() as u64;
        let mut header = vec![0_u8; 0x80];
        header[..4].copy_from_slice(b"NUP\x01");
        header[0x08..0x10].copy_from_slice(&0x80_u64.to_le_bytes());
        header[0x10..0x18].copy_from_slice(&(toc.len() as u64).to_le_bytes());
        header[0x40..0x48].copy_from_slice(&file_size.to_le_bytes());
        header[0x50..0x60].copy_from_slice(&[0xAB; 16]);

        let path = directory.join("game.nup");
        let mut bytes = header;
        bytes.extend_from_slice(&toc);
        bytes.extend_from_slice(contents);
        fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn nup_extract_writes_base_exefs_and_reuses_a_finished_unpack() {
        let root = temp("nup");
        let nup = synthetic_nup(&root, b"NSO0");
        let out = root.join("nup_dump");
        let result = extract_nup(&nup, &out, &|| false).unwrap();
        assert_eq!(result, out);
        assert_eq!(fs::read(out.join("base/exefs/main")).unwrap(), b"NSO0");
        assert!(out.join(".nup_done").is_file());
        // second call is a no-op reuse (no deletion error)
        assert_eq!(extract_nup(&nup, &out, &|| false).unwrap(), out);
        assert_eq!(fs::read(out.join("base/exefs/main")).unwrap(), b"NSO0");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_reused_extraction_keeps_the_existing_addon_tree() {
        let root = temp("nup-dlc-reuse");
        let nup = synthetic_nup(&root, b"NSO0");
        let out = root.join("nup_dump");
        extract_nup(&nup, &out, &|| false).unwrap();
        let addon = out.join("dlc/0100E95004038000/romfs");
        fs::create_dir_all(&addon).unwrap();
        fs::write(addon.join("bf2.ard"), b"addon").unwrap();
        let marker = fs::read_to_string(out.join(".nup_done")).unwrap();
        assert_eq!(extract_nup(&nup, &out, &|| false).unwrap(), out);
        assert_eq!(fs::read_to_string(out.join(".nup_done")).unwrap(), marker);
        assert_eq!(fs::read(addon.join("bf2.ard")).unwrap(), b"addon");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_failed_re_import_keeps_the_previous_dump_and_removes_only_its_staging_tree() {
        let root = temp("nup-keep");
        fs::create_dir_all(root.join("first")).unwrap();
        fs::create_dir_all(root.join("second")).unwrap();
        let first = synthetic_nup(&root.join("first"), b"NSO0");
        let second = synthetic_nup(&root.join("second"), b"NSO1!");
        let out = root.join("nup_dump");
        extract_nup(&first, &out, &|| false).unwrap();
        fs::write(out.join("keep.txt"), b"keep").unwrap();
        let marker = fs::read_to_string(out.join(".nup_done")).unwrap();

        // A different package starts a real extraction; cancelling it must not cost the existing
        // dump. Before staging, `out` was deleted before the first byte was written.
        assert!(extract_nup(&second, &out, &|| true).is_err());
        assert_eq!(fs::read(out.join("keep.txt")).unwrap(), b"keep");
        assert_eq!(fs::read(out.join("base/exefs/main")).unwrap(), b"NSO0");
        assert_eq!(
            fs::read_to_string(out.join(".nup_done")).unwrap(),
            marker,
            "the old marker and dump must survive a failed re-import"
        );
        let leftovers: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".nup_dump."))
            .collect();
        assert!(leftovers.is_empty(), "staging left behind: {leftovers:?}");

        // A partial tree from an interrupted run (no marker) is equally preserved on failure.
        fs::remove_file(out.join(".nup_done")).unwrap();
        assert!(extract_nup(&second, &out, &|| true).is_err());
        assert_eq!(fs::read(out.join("keep.txt")).unwrap(), b"keep");

        // Only a completed new extraction replaces the old tree.
        extract_nup(&second, &out, &|| false).unwrap();
        assert_eq!(fs::read(out.join("base/exefs/main")).unwrap(), b"NSO1!");
        assert!(!out.join("keep.txt").exists());
    }

    #[test]
    fn nup_rejects_a_wrong_header_and_honours_cancel() {
        let root = temp("nup-bad");
        let bad = root.join("bad.nup");
        fs::write(&bad, b"not a nup").unwrap();
        assert!(extract_nup(&bad, &root.join("out"), &|| false).is_err());
        let nup = synthetic_nup(&root, b"NSO0");
        assert!(extract_nup(&nup, &root.join("out2"), &|| true).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn switch2_romfs_link_after_publish_points_at_the_final_tree() {
        let root = temp("switch2-link");
        let out = root.join("nup_dump");
        let target = out.join("dlc").join("0100E95004038000").join("romfs");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("bf3.ard"), b"archive").unwrap();
        link_switch2_romfs_after_publish(&out, "0100E95004038000", &|| false).unwrap();
        assert_eq!(
            fs::read(out.join("romfs").join("bf3.ard")).unwrap(),
            b"archive"
        );
        assert!(SystemHostFs.is_reparse(&out.join("romfs")));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn an_empty_base_placeholder_romfs_matches_an_empty_root_directory() {
        let root = temp("empty-placeholder");
        let romfs = root.join("romfs");
        fs::create_dir_all(&romfs).unwrap();
        let nup = Nup {
            uuid: [0; 16],
            file_size: 0,
            packages: vec![Package {
                title_id: 1,
                root_dir: 0,
                exefs_dir: NO_DIR,
                romfs_dir: 1,
                version: 0,
                kind: KIND_BASE,
            }],
            dirs: vec![
                Dir {
                    name: String::new(),
                    first_child: 0,
                    child_count: 0,
                },
                Dir {
                    name: "romfs".into(),
                    first_child: 0,
                    child_count: 0,
                },
            ],
            files: Vec::new(),
            children: Vec::new(),
        };
        assert!(root_romfs_matches_base_placeholder(&nup, 0, &romfs));
        fs::write(romfs.join("extra.bin"), b"x").unwrap();
        assert!(!root_romfs_matches_base_placeholder(&nup, 0, &romfs));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rollback_failed_publish_restores_the_previous_dump() {
        let root = temp("rollback-publish");
        let out = root.join("nup_dump");
        let staging = root.join(".nup_dump.extract-1");
        let previous = root.join(".nup_dump.previous-1");
        fs::create_dir_all(out.join("failed")).unwrap();
        fs::write(out.join("failed/new.txt"), b"new").unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::create_dir_all(&previous).unwrap();
        fs::write(previous.join("keep.txt"), b"old").unwrap();
        rollback_failed_publish(&out, &staging, &previous, true).unwrap();
        assert!(!out.join("failed").exists());
        assert_eq!(fs::read(out.join("keep.txt")).unwrap(), b"old");
        assert_eq!(fs::read(staging.join("failed/new.txt")).unwrap(), b"new");
        let _ = fs::remove_dir_all(root);
    }
}
