// SPDX-License-Identifier: GPL-3.0-or-later
//! Steam non-Steam shortcut planning.
//!
//! Upstream writes `userdata/<account>/config/shortcuts.vdf` and asks a running Steam to close
//! first. That is a destructive, account-wide mutation the native launcher does **not** perform
//! without the player's explicit choice. Its equivalent:
//!
//! 1. discovers Steam accounts read-only (`~/.steam/steam`, `~/.local/share/Steam`, Flatpak) for
//!    the status message;
//! 2. builds the same binary KeyValues entry upstream would add/update;
//! 3. writes `shortcuts-entry.vdf` and `README-steam.txt` into a folder the player chooses
//!    (default `<run>/work/steam/`), with instructions for importing it.
//!
//! Steam is never started, stopped or modified by this module. The KeyValues codec is a direct
//! port of the upstream launcher's `steam.rs` and is tested for byte round-trip.

use std::fs;
use std::path::{Path, PathBuf};

/// Display name of the shortcut. The upstream constant names its own game; this launcher names
/// the game it actually launches.
pub const APP_NAME: &str = "Xenoblade (recomp)";
const DIR_VAR: &str = "NXRT_LAUNCHER_DIR=\"";

#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Map(Vec<(Vec<u8>, Node)>),
    Str(Vec<u8>),
    Int(u32),
    Float([u8; 4]),
    U64(u64),
}

fn cstr<'a>(data: &'a [u8], index: &mut usize) -> Result<&'a [u8], String> {
    let end = data[*index..]
        .iter()
        .position(|&byte| byte == 0)
        .ok_or("shortcuts.vdf: unterminated string")?
        + *index;
    let value = &data[*index..end];
    *index = end + 1;
    Ok(value)
}

fn take<const N: usize>(data: &[u8], index: &mut usize) -> Result<[u8; N], String> {
    let bytes: [u8; N] = data
        .get(*index..*index + N)
        .ok_or("shortcuts.vdf: cut short")?
        .try_into()
        .unwrap();
    *index += N;
    Ok(bytes)
}

fn parse_map(data: &[u8], index: &mut usize) -> Result<Vec<(Vec<u8>, Node)>, String> {
    let mut out = Vec::new();
    loop {
        let kind = *data.get(*index).ok_or("shortcuts.vdf: cut short")?;
        *index += 1;
        if kind == 0x08 {
            return Ok(out);
        }
        let key = cstr(data, index)?.to_vec();
        let value = match kind {
            0x00 => Node::Map(parse_map(data, index)?),
            0x01 => Node::Str(cstr(data, index)?.to_vec()),
            0x02 => Node::Int(u32::from_le_bytes(take::<4>(data, index)?)),
            0x03 => Node::Float(take::<4>(data, index)?),
            0x07 => Node::U64(u64::from_le_bytes(take::<8>(data, index)?)),
            other => return Err(format!("shortcuts.vdf: unknown field type 0x{other:02x}")),
        };
        out.push((key, value));
    }
}

/// Parse a binary KeyValues document (`shortcuts.vdf`).
pub fn parse_shortcuts_vdf(data: &[u8]) -> Result<Vec<(Vec<u8>, Node)>, String> {
    let mut index = 0;
    let top = parse_map(data, &mut index)?;
    if index != data.len() {
        return Err("shortcuts.vdf: data after the end".into());
    }
    Ok(top)
}

fn write_map(out: &mut Vec<u8>, map: &[(Vec<u8>, Node)]) {
    for (key, value) in map {
        let kind = match value {
            Node::Map(_) => 0x00,
            Node::Str(_) => 0x01,
            Node::Int(_) => 0x02,
            Node::Float(_) => 0x03,
            Node::U64(_) => 0x07,
        };
        out.push(kind);
        out.extend_from_slice(key);
        out.push(0);
        match value {
            Node::Map(map) => write_map(out, map),
            Node::Str(string) => {
                out.extend_from_slice(string);
                out.push(0);
            }
            Node::Int(number) => out.extend_from_slice(&number.to_le_bytes()),
            Node::Float(bytes) => out.extend_from_slice(bytes),
            Node::U64(number) => out.extend_from_slice(&number.to_le_bytes()),
        }
    }
    out.push(0x08);
}

fn encode(top: &[(Vec<u8>, Node)]) -> Vec<u8> {
    let mut out = Vec::new();
    write_map(&mut out, top);
    out
}

fn get<'a>(map: &'a [(Vec<u8>, Node)], key: &str) -> Option<&'a Node> {
    map.iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(key.as_bytes()))
        .map(|(_, value)| value)
}

fn set(map: &mut Vec<(Vec<u8>, Node)>, key: &str, value: Node) {
    match map
        .iter_mut()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(key.as_bytes()))
    {
        Some(entry) => entry.1 = value,
        None => map.push((key.as_bytes().to_vec(), value)),
    }
}

fn str_of(map: &[(Vec<u8>, Node)], key: &str) -> String {
    match get(map, key) {
        Some(Node::Str(value)) => String::from_utf8_lossy(value).into_owned(),
        _ => String::new(),
    }
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0_u32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// The shortcut id Steam ROM Manager and upstream use: CRC32 of the quoted exe and the name,
/// with the top bit set.
pub fn shortcut_id(exe_quoted: &str, name: &str) -> u32 {
    crc32(format!("{exe_quoted}{name}").as_bytes()) | 0x8000_0000
}

fn quoted(path: &Path) -> String {
    format!("\"{}\"", path.display())
}

fn is_ours(entry: &[(Vec<u8>, Node)], exe: &Path) -> bool {
    str_of(entry, "Exe").trim().trim_matches('"') == exe.to_string_lossy()
}

/// Launch options with this launcher's `NXRT_LAUNCHER_DIR="..."` replaced; the player's other
/// options are preserved (direct port of upstream `launch_options`).
pub fn launch_options(existing: &str, dir: Option<&str>) -> String {
    let mut rest = existing.to_string();
    if let Some(index) = rest.find(DIR_VAR) {
        let end = rest[index + DIR_VAR.len()..]
            .find('"')
            .map_or(rest.len(), |offset| index + DIR_VAR.len() + offset + 1);
        rest.replace_range(index..end, "");
    }
    let rest = rest.split_whitespace().collect::<Vec<_>>().join(" ");
    match dir {
        None if rest == "%command%" => String::new(),
        None => rest,
        Some(dir) if rest.is_empty() => format!("{DIR_VAR}{dir}\" %command%"),
        Some(dir) if rest.contains("%command%") => format!("{DIR_VAR}{dir}\" {rest}"),
        Some(dir) => format!("{DIR_VAR}{dir}\" %command% {rest}"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SteamShortcut {
    pub app_name: String,
    pub exe: PathBuf,
    pub start_dir: PathBuf,
    /// `NXRT_LAUNCHER_DIR` the runtime needs, if the launcher is separate from the game.
    pub launcher_dir: Option<PathBuf>,
}

impl SteamShortcut {
    pub fn new(exe: impl Into<PathBuf>, start_dir: impl Into<PathBuf>) -> Self {
        Self {
            app_name: APP_NAME.into(),
            exe: exe.into(),
            start_dir: start_dir.into(),
            launcher_dir: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SteamPlan {
    pub bytes: Vec<u8>,
    /// True when an existing entry for the same exe was updated.
    pub updated: bool,
    pub app_id: u32,
    pub entry_index: String,
}

fn upsert(
    top: &mut Vec<(Vec<u8>, Node)>,
    shortcut: &SteamShortcut,
) -> Result<(bool, String, u32), String> {
    if top.is_empty() {
        top.push((b"shortcuts".to_vec(), Node::Map(vec![])));
    }
    let Some(Node::Map(list)) = top
        .iter_mut()
        .find(|(key, _)| key.eq_ignore_ascii_case(b"shortcuts"))
        .map(|(_, value)| value)
    else {
        return Err("shortcuts.vdf has no shortcuts list".into());
    };
    let exe_quoted = quoted(&shortcut.exe);
    let launcher_dir = shortcut
        .launcher_dir
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned());
    if let Some((key, Node::Map(entry))) = list
        .iter_mut()
        .find(|(_, value)| matches!(value, Node::Map(entry) if is_ours(entry, &shortcut.exe)))
    {
        let index = String::from_utf8_lossy(key).into_owned();
        let app_id = match get(entry, "appid") {
            Some(Node::Int(id)) => *id,
            _ => shortcut_id(&exe_quoted, &shortcut.app_name),
        };
        set(entry, "Exe", Node::Str(exe_quoted.into_bytes()));
        set(
            entry,
            "StartDir",
            Node::Str(quoted(&shortcut.start_dir).into_bytes()),
        );
        let options = launch_options(&str_of(entry, "LaunchOptions"), launcher_dir.as_deref());
        set(entry, "LaunchOptions", Node::Str(options.into_bytes()));
        return Ok((true, index, app_id));
    }

    let index = (0..)
        .map(|number: usize| number.to_string())
        .find(|number| !list.iter().any(|(key, _)| key == number.as_bytes()))
        .unwrap_or_else(|| list.len().to_string());
    let string = |value: &str| Node::Str(value.as_bytes().to_vec());
    let app_id = shortcut_id(&exe_quoted, &shortcut.app_name);
    let entry = vec![
        (b"appid".to_vec(), Node::Int(app_id)),
        (b"AppName".to_vec(), string(&shortcut.app_name)),
        (b"Exe".to_vec(), string(&exe_quoted)),
        (b"StartDir".to_vec(), string(&quoted(&shortcut.start_dir))),
        (b"icon".to_vec(), string("")),
        (b"ShortcutPath".to_vec(), string("")),
        (
            b"LaunchOptions".to_vec(),
            string(&launch_options("", launcher_dir.as_deref())),
        ),
        (b"IsHidden".to_vec(), Node::Int(0)),
        (b"AllowDesktopConfig".to_vec(), Node::Int(1)),
        (b"AllowOverlay".to_vec(), Node::Int(1)),
        (b"OpenVR".to_vec(), Node::Int(0)),
        (b"Devkit".to_vec(), Node::Int(0)),
        (b"DevkitGameID".to_vec(), string("")),
        (b"DevkitOverrideAppID".to_vec(), Node::Int(0)),
        (b"LastPlayTime".to_vec(), Node::Int(0)),
        (b"FlatpakAppID".to_vec(), string("")),
        (b"tags".to_vec(), Node::Map(vec![])),
    ];
    list.push((index.clone().into_bytes(), Node::Map(entry)));
    Ok((false, index, app_id))
}

/// Build a `shortcuts.vdf` document containing (or updating) this game's shortcut.
///
/// `existing` is an already-parsed document when the player wants to merge into one; passing
/// `None` produces a fresh document. Nothing is written.
pub fn build_shortcut_vdf(
    shortcut: &SteamShortcut,
    existing: Option<&[u8]>,
) -> Result<SteamPlan, String> {
    for path in [
        shortcut.exe.to_string_lossy().into_owned(),
        shortcut.start_dir.to_string_lossy().into_owned(),
        shortcut
            .launcher_dir
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default(),
    ] {
        if path.contains('"') {
            return Err(
                "the game folder contains a '\"', which a Steam shortcut cannot hold".into(),
            );
        }
    }
    let mut top = match existing {
        Some(data) => {
            let top = parse_shortcuts_vdf(data)?;
            if encode(&top) != data {
                return Err(
                    "shortcuts.vdf has a layout this launcher does not know; it was left as it is"
                        .into(),
                );
            }
            top
        }
        None => Vec::new(),
    };
    let (updated, entry_index, app_id) = upsert(&mut top, shortcut)?;
    Ok(SteamPlan {
        bytes: encode(&top),
        updated,
        app_id,
        entry_index,
    })
}

/// Where the player may write the plan. `output` may be a directory (the plan is named
/// `shortcuts-entry.vdf`) or an explicit file path.
pub fn write_shortcut_plan(
    output: &Path,
    shortcut: &SteamShortcut,
    plan: &SteamPlan,
) -> Result<PathBuf, String> {
    let path = if output.extension().is_some() {
        output.to_path_buf()
    } else {
        output.join("shortcuts-entry.vdf")
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    fs::write(&path, &plan.bytes)
        .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    let readme = path.with_file_name("README-steam.txt");
    let instructions = format!(
        "Steam shortcut for {name}\n\n\
         This file was prepared for you; Steam was not modified.\n\
         Existing entry: {updated}\n\
         appid: {appid}\n\
         Exe: {exe}\n\
         StartDir: {start}\n\n\
         To import it, copy shortcuts-entry.vdf over\n\
         <Steam>/userdata/<account>/config/shortcuts.vdf while Steam is closed.\n\
         Keep a backup of the original file. Steam will add the game as a\n\
         non-Steam shortcut and run it with Proton.\n",
        name = shortcut.app_name,
        updated = if plan.updated { "updated" } else { "new" },
        appid = plan.app_id,
        exe = shortcut.exe.display(),
        start = shortcut.start_dir.display(),
    );
    fs::write(&readme, instructions)
        .map_err(|error| format!("could not write {}: {error}", readme.display()))?;
    Ok(path)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SteamAccount {
    pub account: String,
    pub shortcuts: PathBuf,
}

/// Read-only Steam account discovery. No file is opened for writing.
pub fn discover_accounts(home: &Path) -> Vec<SteamAccount> {
    let roots = [
        home.join(".steam").join("steam"),
        home.join(".local").join("share").join("Steam"),
        home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"),
    ];
    let mut accounts = Vec::new();
    for root in roots {
        let userdata = root.join("userdata");
        let Ok(entries) = fs::read_dir(&userdata) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == "0" || !name.bytes().all(|byte| byte.is_ascii_digit()) {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                accounts.push(SteamAccount {
                    shortcuts: path.join("config").join("shortcuts.vdf"),
                    account: name,
                });
            }
        }
    }
    accounts.sort_by(|left, right| left.account.cmp(&right.account));
    accounts.dedup_by(|left, right| left.account == right.account);
    accounts
}

/// Explicit consent for the one account-wide write. The boolean cannot be set by accident.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SteamConsent(bool);

impl SteamConsent {
    pub fn granted() -> Self {
        Self(true)
    }

    pub fn refused() -> Self {
        Self(false)
    }

    pub fn is_granted(self) -> bool {
        self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SteamWriteOutcome {
    pub shortcuts: PathBuf,
    pub backup: Option<PathBuf>,
    pub updated: bool,
    pub app_id: u32,
    /// Duplicate entries for this launcher that were removed in the same pass.
    pub duplicates_removed: usize,
}

/// Detect a running Steam without executing `ps`. Reads `/proc/<pid>/comm` and
/// `/proc/<pid>/cmdline`; Flatpak Steam appears as `steam`/`steamwebhelper` in the same tree.
pub fn steam_is_running(proc_root: &Path) -> bool {
    let Ok(entries) = fs::read_dir(proc_root) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let comm = fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
        let comm = comm.trim();
        if comm == "steam" || comm == "steamwebhelper" {
            return true;
        }
        let cmdline = fs::read(entry.path().join("cmdline")).unwrap_or_default();
        if cmdline
            .split(|byte| *byte == 0)
            .any(|part| part == b"steam" || part == b"steamwebhelper")
        {
            return true;
        }
    }
    false
}

fn unique_suffix() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos().to_string())
        .unwrap_or_else(|_| std::process::id().to_string())
}

fn backup_shortcuts(path: &Path, backup_root: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(backup_root)
        .map_err(|error| format!("could not create {}: {error}", backup_root.display()))?;
    let name = format!("shortcuts.vdf.{}.bak", unique_suffix());
    let backup = backup_root.join(name);
    fs::copy(path, &backup).map_err(|error| {
        format!(
            "could not back up {} to {}: {error}",
            path.display(),
            backup.display()
        )
    })?;
    Ok(backup)
}

/// Atomic replace: write a sibling temp file, sync it, then rename over the target. On failure
/// the original file is untouched and the temp file is removed.
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    if !parent.is_dir() {
        return Err(format!(
            "{} does not exist; choose a discovered Steam account",
            parent.display()
        ));
    }
    let temp = parent.join(format!(".shortcuts.vdf.{}.tmp", unique_suffix()));
    let result = (|| -> Result<(), String> {
        let mut file = fs::File::create(&temp)
            .map_err(|error| format!("could not create {}: {error}", temp.display()))?;
        file.write_all(bytes)
            .map_err(|error| format!("could not write {}: {error}", temp.display()))?;
        file.sync_all()
            .map_err(|error| format!("could not sync {}: {error}", temp.display()))?;
        fs::rename(&temp, path).map_err(|error| {
            format!(
                "could not replace {} with {}: {error}",
                path.display(),
                temp.display()
            )
        })?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn load_existing(path: &Path) -> Result<Vec<(Vec<u8>, Node)>, String> {
    match fs::read(path) {
        Ok(bytes) => {
            let top = parse_shortcuts_vdf(&bytes)?;
            if encode(&top) != bytes {
                return Err(
                    "shortcuts.vdf has a layout this launcher does not know; it was left as it is"
                        .into(),
                );
            }
            Ok(top)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(format!("could not read {}: {error}", path.display())),
    }
}

fn shortcuts_list_mut(top: &mut Vec<(Vec<u8>, Node)>) -> Result<&mut Vec<(Vec<u8>, Node)>, String> {
    if top.is_empty() {
        top.push((b"shortcuts".to_vec(), Node::Map(vec![])));
    }
    match top
        .iter_mut()
        .find(|(key, _)| key.eq_ignore_ascii_case(b"shortcuts"))
        .map(|(_, value)| value)
    {
        Some(Node::Map(list)) => Ok(list),
        _ => Err("shortcuts.vdf has no shortcuts list".into()),
    }
}

fn dedupe_own(list: &mut Vec<(Vec<u8>, Node)>, exe: &Path) -> usize {
    let mut seen = false;
    let before = list.len();
    list.retain(|(_, value)| match value {
        Node::Map(entry) if is_ours(entry, exe) => {
            if seen {
                false
            } else {
                seen = true;
                true
            }
        }
        _ => true,
    });
    before - list.len()
}

/// Write (add or update) this launcher's entry directly into a discovered account.
///
/// The caller must pass explicit consent, a discovered [`SteamAccount`] and a backup directory.
/// A running Steam is refused: Steam rewrites `shortcuts.vdf` on exit and would lose the change.
pub fn write_shortcut_to_account(
    account: &SteamAccount,
    shortcut: &SteamShortcut,
    consent: SteamConsent,
    steam_running: bool,
    backup_root: &Path,
) -> Result<SteamWriteOutcome, String> {
    if !consent.is_granted() {
        return Err("writing a Steam shortcut needs explicit confirmation".into());
    }
    if steam_running {
        return Err(
            "Steam is running; close it before writing shortcuts.vdf so Steam cannot overwrite the change"
                .into(),
        );
    }
    let path = &account.shortcuts;
    let mut top = load_existing(path)?;
    let old_bytes = fs::read(path).ok();
    let (updated, _, app_id) = upsert(&mut top, shortcut)?;
    let duplicates_removed = {
        let list = shortcuts_list_mut(&mut top)?;
        dedupe_own(list, &shortcut.exe)
    };
    let bytes = encode(&top);
    let backup = if old_bytes.is_some() {
        Some(backup_shortcuts(path, backup_root)?)
    } else {
        None
    };
    if let Err(error) = atomic_write(path, &bytes) {
        if let (Some(old), Some(backup_path)) = (old_bytes.as_deref(), backup.as_deref()) {
            let _ = atomic_write(path, old);
            return Err(format!(
                "{error}; restored the backup at {}",
                backup_path.display()
            ));
        }
        return Err(error);
    }
    Ok(SteamWriteOutcome {
        shortcuts: path.clone(),
        backup,
        updated,
        app_id,
        duplicates_removed,
    })
}

/// Remove only this launcher's entry, preserving every other shortcut byte-for-byte.
pub fn remove_shortcut_from_account(
    account: &SteamAccount,
    shortcut: &SteamShortcut,
    consent: SteamConsent,
    steam_running: bool,
    backup_root: &Path,
) -> Result<SteamWriteOutcome, String> {
    if !consent.is_granted() {
        return Err("removing a Steam shortcut needs explicit confirmation".into());
    }
    if steam_running {
        return Err(
            "Steam is running; close it before rewriting shortcuts.vdf so Steam cannot overwrite the change"
                .into(),
        );
    }
    let path = &account.shortcuts;
    let old_bytes = fs::read(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!("{} does not exist", path.display())
        } else {
            format!("could not read {}: {error}", path.display())
        }
    })?;
    let mut top = parse_shortcuts_vdf(&old_bytes)?;
    let list = shortcuts_list_mut(&mut top)?;
    let before = list.len();
    list.retain(|(_, value)| match value {
        Node::Map(entry) => !is_ours(entry, &shortcut.exe),
        _ => true,
    });
    let removed = before - list.len();
    if removed == 0 {
        return Err("no shortcut for this launcher was found in that account".into());
    }
    let bytes = encode(&top);
    let backup = backup_shortcuts(path, backup_root)?;
    if let Err(error) = atomic_write(path, &bytes) {
        let _ = atomic_write(path, &old_bytes);
        return Err(format!(
            "{error}; restored the backup at {}",
            backup.display()
        ));
    }
    Ok(SteamWriteOutcome {
        shortcuts: path.clone(),
        backup: Some(backup),
        updated: false,
        app_id: 0,
        duplicates_removed: removed.saturating_sub(1),
    })
}

/// Restore a `shortcuts.vdf` from a backup produced by this module.
pub fn rollback_shortcut(account: &SteamAccount, backup: &Path) -> Result<(), String> {
    let bytes = fs::read(backup)
        .map_err(|error| format!("could not read {}: {error}", backup.display()))?;
    // Refuse to restore arbitrary files: a shortcut backup must parse as KeyValues.
    parse_shortcuts_vdf(&bytes)?;
    atomic_write(&account.shortcuts, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_crc_matches_the_standard_test_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn build_and_round_trip_a_shortcut() {
        let shortcut = SteamShortcut::new("/games/xc2/xc2_boot.exe", "/games/xc2");
        let plan = build_shortcut_vdf(&shortcut, None).unwrap();
        let parsed = parse_shortcuts_vdf(&plan.bytes).unwrap();
        assert_eq!(encode(&parsed), plan.bytes);
        assert!(!plan.updated);
        let Some(Node::Map(list)) = get(&parsed, "shortcuts") else {
            panic!("shortcuts map");
        };
        assert_eq!(list.len(), 1);
        let Node::Map(entry) = &list[0].1 else {
            panic!("entry map");
        };
        assert_eq!(str_of(entry, "AppName"), APP_NAME);
        assert_eq!(str_of(entry, "Exe"), "\"/games/xc2/xc2_boot.exe\"");
        assert_eq!(str_of(entry, "StartDir"), "\"/games/xc2\"");
        assert!(matches!(get(entry, "appid"), Some(Node::Int(id)) if id & 0x8000_0000 != 0));
    }

    #[test]
    fn a_second_add_updates_in_place_and_keeps_player_options() {
        let shortcut = SteamShortcut::new("/games/xc2/xc2_boot.exe", "/games/xc2");
        let first = build_shortcut_vdf(&shortcut, None).unwrap();
        let mut with_options = parse_shortcuts_vdf(&first.bytes).unwrap();
        let Some(Node::Map(list)) = with_options
            .iter_mut()
            .find(|(key, _)| key == b"shortcuts")
            .map(|(_, value)| value)
        else {
            panic!("shortcuts map");
        };
        let Some((_, Node::Map(entry))) = list.first_mut() else {
            panic!("entry");
        };
        set(
            entry,
            "LaunchOptions",
            Node::Str(b"PROTON_LOG=1 %command% -fullscreen".to_vec()),
        );
        let existing = encode(&with_options);
        let mut moved = shortcut.clone();
        moved.start_dir = PathBuf::from("/elsewhere");
        let second = build_shortcut_vdf(&moved, Some(&existing)).unwrap();
        assert!(second.updated);
        let parsed = parse_shortcuts_vdf(&second.bytes).unwrap();
        let Some(Node::Map(list)) = get(&parsed, "shortcuts") else {
            panic!("shortcuts map");
        };
        assert_eq!(list.len(), 1);
        let Node::Map(entry) = &list[0].1 else {
            panic!("entry");
        };
        assert_eq!(str_of(entry, "StartDir"), "\"/elsewhere\"");
        assert_eq!(
            str_of(entry, "LaunchOptions"),
            "PROTON_LOG=1 %command% -fullscreen"
        );
    }

    #[test]
    fn launch_options_replace_only_the_launcher_variable() {
        assert_eq!(launch_options("", None), "");
        assert_eq!(
            launch_options("", Some("Z:/a")),
            "NXRT_LAUNCHER_DIR=\"Z:/a\" %command%"
        );
        assert_eq!(
            launch_options("NXRT_LAUNCHER_DIR=\"Z:/old\" %command%", Some("Z:/new")),
            "NXRT_LAUNCHER_DIR=\"Z:/new\" %command%"
        );
        assert_eq!(
            launch_options("PROTON_LOG=1 NXRT_LAUNCHER_DIR=\"Z:/old\" %command%", None),
            "PROTON_LOG=1 %command%"
        );
    }

    #[test]
    fn plan_is_written_only_to_the_chosen_output() {
        let root = std::env::temp_dir().join(format!(
            "xc2-steam-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let shortcut = SteamShortcut::new("/g/xc2_boot.exe", "/g");
        let plan = build_shortcut_vdf(&shortcut, None).unwrap();
        let written = write_shortcut_plan(&root, &shortcut, &plan).unwrap();
        assert_eq!(fs::read(&written).unwrap(), plan.bytes);
        assert!(root.join("README-steam.txt").is_file());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn accounts_are_discovered_read_only() {
        let home = std::env::temp_dir().join(format!(
            "xc2-steam-home-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(home.join(".local/share/Steam/userdata/123/config")).unwrap();
        fs::create_dir_all(home.join(".local/share/Steam/userdata/0")).unwrap();
        let accounts = discover_accounts(&home);
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].account, "123");
        assert!(!accounts[0].shortcuts.exists());
        let _ = fs::remove_dir_all(home);
    }

    fn temp_tree(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "xc2-steam-write-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("userdata/123/config")).unwrap();
        root
    }

    fn account(root: &Path) -> SteamAccount {
        SteamAccount {
            account: "123".into(),
            shortcuts: root.join("userdata/123/config/shortcuts.vdf"),
        }
    }

    #[test]
    fn direct_write_backs_up_preserves_other_entries_and_updates_in_place() {
        let root = temp_tree("preserve");
        let account = account(&root);
        let other = SteamShortcut::new("/games/other/game.exe", "/games/other");
        let other_plan = build_shortcut_vdf(&other, None).unwrap();
        fs::write(&account.shortcuts, &other_plan.bytes).unwrap();

        let ours = SteamShortcut::new("/games/xc2/xc2_boot.exe", "/games/xc2");
        let first = write_shortcut_to_account(
            &account,
            &ours,
            SteamConsent::granted(),
            false,
            &root.join("backups"),
        )
        .unwrap();
        assert!(!first.updated);
        assert!(first.backup.as_ref().is_some_and(|path| path.is_file()));
        let parsed = parse_shortcuts_vdf(&fs::read(&account.shortcuts).unwrap()).unwrap();
        let Some(Node::Map(list)) = get(&parsed, "shortcuts") else {
            panic!("shortcuts");
        };
        assert_eq!(list.len(), 2);
        assert!(list.iter().any(
            |(_, value)| matches!(value, Node::Map(entry) if str_of(entry, "AppName") == APP_NAME)
        ));
        assert!(list.iter().any(|(_, value)| matches!(value, Node::Map(entry) if str_of(entry, "Exe") == "\"/games/other/game.exe\"")));

        let second = write_shortcut_to_account(
            &account,
            &ours,
            SteamConsent::granted(),
            false,
            &root.join("backups"),
        )
        .unwrap();
        assert!(second.updated);
        let parsed = parse_shortcuts_vdf(&fs::read(&account.shortcuts).unwrap()).unwrap();
        let Some(Node::Map(list)) = get(&parsed, "shortcuts") else {
            panic!("shortcuts");
        };
        assert_eq!(list.len(), 2, "an update must not add a second entry");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn duplicates_are_removed_and_remove_only_touches_our_entry() {
        let root = temp_tree("dedup");
        let account = account(&root);
        let ours = SteamShortcut::new("/games/xc2/xc2_boot.exe", "/games/xc2");
        let plan = build_shortcut_vdf(&ours, None).unwrap();
        // Duplicate the entry under a second index and add an unrelated one.
        let mut top = parse_shortcuts_vdf(&plan.bytes).unwrap();
        let list = shortcuts_list_mut(&mut top).unwrap();
        let entry = list[0].1.clone();
        list.push((b"1".to_vec(), entry));
        let other = SteamShortcut::new("/games/other/game.exe", "/games/other");
        upsert(&mut top, &other).unwrap();
        fs::write(&account.shortcuts, encode(&top)).unwrap();

        let result = write_shortcut_to_account(
            &account,
            &ours,
            SteamConsent::granted(),
            false,
            &root.join("backups"),
        )
        .unwrap();
        assert_eq!(result.duplicates_removed, 1);
        let parsed = parse_shortcuts_vdf(&fs::read(&account.shortcuts).unwrap()).unwrap();
        let Some(Node::Map(list)) = get(&parsed, "shortcuts") else {
            panic!("shortcuts");
        };
        assert_eq!(list.len(), 2);

        let removed = remove_shortcut_from_account(
            &account,
            &ours,
            SteamConsent::granted(),
            false,
            &root.join("backups"),
        )
        .unwrap();
        assert!(removed.backup.is_some());
        let parsed = parse_shortcuts_vdf(&fs::read(&account.shortcuts).unwrap()).unwrap();
        let Some(Node::Map(list)) = get(&parsed, "shortcuts") else {
            panic!("shortcuts");
        };
        assert_eq!(list.len(), 1);
        let Node::Map(entry) = &list[0].1 else {
            panic!("entry");
        };
        assert_eq!(str_of(entry, "Exe"), "\"/games/other/game.exe\"");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn consent_and_a_running_steam_are_both_required() {
        let root = temp_tree("consent");
        let account = account(&root);
        let ours = SteamShortcut::new("/games/xc2/xc2_boot.exe", "/games/xc2");
        let refused = write_shortcut_to_account(
            &account,
            &ours,
            SteamConsent::refused(),
            false,
            &root.join("backups"),
        )
        .unwrap_err();
        assert!(refused.contains("explicit confirmation"));
        let running = write_shortcut_to_account(
            &account,
            &ours,
            SteamConsent::granted(),
            true,
            &root.join("backups"),
        )
        .unwrap_err();
        assert!(running.contains("Steam is running"));
        assert!(!account.shortcuts.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rollback_restores_the_previous_shortcuts_file() {
        let root = temp_tree("rollback");
        let account = account(&root);
        let ours = SteamShortcut::new("/games/xc2/xc2_boot.exe", "/games/xc2");
        write_shortcut_to_account(
            &account,
            &ours,
            SteamConsent::granted(),
            false,
            &root.join("backups"),
        )
        .unwrap();
        let first = fs::read(&account.shortcuts).unwrap();
        let mut moved = ours.clone();
        moved.start_dir = PathBuf::from("/games/xc2-new");
        let second = write_shortcut_to_account(
            &account,
            &moved,
            SteamConsent::granted(),
            false,
            &root.join("backups"),
        )
        .unwrap();
        assert_ne!(fs::read(&account.shortcuts).unwrap(), first);
        rollback_shortcut(&account, second.backup.as_ref().unwrap()).unwrap();
        assert_eq!(fs::read(&account.shortcuts).unwrap(), first);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn steam_running_detection_reads_proc_without_spawning() {
        let root = std::env::temp_dir().join(format!(
            "xc2-steam-proc-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("41")).unwrap();
        fs::write(root.join("41/comm"), "bash\n").unwrap();
        fs::write(root.join("41/cmdline"), b"bash\0-c\0true\0").unwrap();
        assert!(!steam_is_running(&root));
        fs::create_dir_all(root.join("42")).unwrap();
        fs::write(root.join("42/comm"), "steamwebhelper\n").unwrap();
        assert!(steam_is_running(&root));
        let _ = fs::remove_dir_all(&root);
    }
}
