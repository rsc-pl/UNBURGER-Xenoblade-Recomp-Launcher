// SPDX-License-Identifier: GPL-3.0-or-later
//! Edits the existing `nxrt.ini` keys the upstream mod system already owns.
//!
//! * `[mods] order`: highest priority first; enabling UNBURGER puts it first.
//! * `[mods] disabled`: a disabled mod stays installed and selectable.
//! * `[mods] pending_rebuild`: set when an ExeFS code patch changes.
//! * `[system] language`: the runtime language slot. UNBURGER Switch 2 needs `Japanese`.
//!
//! The editor preserves unrelated lines and comments. It never creates a second configuration
//! file or a parallel mod list.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use crate::profile::REQUIRED_LANGUAGE;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModsState {
    pub order: Vec<String>,
    pub disabled: BTreeSet<String>,
    pub pending_rebuild: bool,
}

impl ModsState {
    pub fn enabled(&self, name: &str) -> bool {
        self.order.iter().any(|n| n == name) && !self.disabled.iter().any(|n| n == name)
    }
}

fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn join_list(items: &[String]) -> String {
    items.join(",")
}

fn section_of(line: &str) -> Option<String> {
    let t = line.trim();
    if t.starts_with('[') && t.ends_with(']') {
        Some(t[1..t.len() - 1].trim().to_ascii_lowercase())
    } else {
        None
    }
}

fn key_value(line: &str) -> Option<(String, String)> {
    let t = line.trim();
    if t.is_empty() || t.starts_with('#') || t.starts_with(';') || t.starts_with('[') {
        return None;
    }
    let (k, v) = t.split_once('=')?;
    Some((k.trim().to_ascii_lowercase(), v.trim().to_string()))
}

/// Parse `[mods]` without rewriting. Missing keys are empty/false.
pub fn read_mods(path: &Path) -> ModsState {
    let Ok(text) = fs::read_to_string(path) else {
        return ModsState::default();
    };
    let mut out = ModsState::default();
    let mut in_mods = false;
    for line in text.lines() {
        if let Some(sec) = section_of(line) {
            in_mods = sec == "mods";
            continue;
        }
        if !in_mods {
            continue;
        }
        let Some((k, v)) = key_value(line) else {
            continue;
        };
        match k.as_str() {
            "order" => out.order = split_list(&v),
            "disabled" => out.disabled = split_list(&v).into_iter().collect(),
            "pending_rebuild" => out.pending_rebuild = !v.is_empty() && v != "0" && v != "false",
            _ => {}
        }
    }
    out
}

fn set_in_section(lines: &mut Vec<String>, section: &str, key: &str, value: &str) {
    let mut in_section = false;
    let mut section_end: Option<usize> = None;
    let mut found: Option<usize> = None;
    for (i, line) in lines.iter().enumerate() {
        if let Some(sec) = section_of(line) {
            if in_section && section_end.is_none() {
                section_end = Some(i);
            }
            in_section = sec == section.to_ascii_lowercase();
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some((k, _)) = key_value(line) {
            if k == key.to_ascii_lowercase() {
                found = Some(i);
                break;
            }
        }
    }
    if let Some(i) = found {
        lines[i] = format!("{key} = {value}");
        return;
    }
    let insert_at = section_end.unwrap_or(lines.len());
    lines.insert(insert_at, format!("{key} = {value}"));
    if section_end.is_none()
        && !lines
            .iter()
            .any(|l| section_of(l).as_deref() == Some(&section.to_ascii_lowercase()))
    {
        lines.insert(insert_at, format!("[{section}]"));
    }
}

fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("unburger.tmp");
    fs::write(&tmp, text).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

fn rewrite_mods(path: &Path, state: &ModsState) -> Result<(), String> {
    let text = fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = text.lines().map(ToOwned::to_owned).collect();
    if !lines
        .iter()
        .any(|l| section_of(l).as_deref() == Some("mods"))
    {
        if !lines.is_empty() && !lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.push(String::new());
        }
        lines.push("[mods]".into());
    }
    set_in_section(&mut lines, "mods", "order", &join_list(&state.order));
    set_in_section(
        &mut lines,
        "mods",
        "disabled",
        &join_list(&state.disabled.iter().cloned().collect::<Vec<_>>()),
    );
    set_in_section(
        &mut lines,
        "mods",
        "pending_rebuild",
        if state.pending_rebuild { "1" } else { "" },
    );
    write_atomic(path, &(lines.join("\n") + "\n"))
}

/// Enable or disable a mod in the official `[mods]` lists.
pub fn set_enabled(path: &Path, name: &str, enabled: bool) -> Result<ModsState, String> {
    let mut state = read_mods(path);
    let was_enabled = state.enabled(name);
    state.order.retain(|n| n != name);
    state.disabled.remove(name);
    if enabled {
        state.order.insert(0, name.to_string());
    } else {
        state.disabled.insert(name.to_string());
    }
    if was_enabled != enabled {
        state.pending_rebuild = true;
    }
    rewrite_mods(path, &state)?;
    Ok(state)
}

/// Remove a mod from both lists, for uninstall.
pub fn remove_mod(path: &Path, name: &str) -> Result<ModsState, String> {
    let mut state = read_mods(path);
    let was = state.enabled(name)
        || state.order.iter().any(|n| n == name)
        || state.disabled.contains(name);
    state.order.retain(|n| n != name);
    state.disabled.remove(name);
    if was {
        state.pending_rebuild = true;
    }
    rewrite_mods(path, &state)?;
    Ok(state)
}

/// Set one key in one section without disturbing any other line. Used for the optional voice
/// pack keys in `[xc2]`; the same routine backs `[system] language`.
pub fn set_key(path: &Path, section: &str, key: &str, value: &str) -> Result<(), String> {
    let text = fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = text.lines().map(ToOwned::to_owned).collect();
    if !lines
        .iter()
        .any(|l| section_of(l).as_deref() == Some(&section.to_ascii_lowercase()))
    {
        if !lines.is_empty() && !lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.push(String::new());
        }
        lines.push(format!("[{section}]"));
    }
    set_in_section(&mut lines, section, key, value);
    write_atomic(path, &(lines.join("\n") + "\n"))
}

pub fn read_language(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let mut in_system = false;
    for line in text.lines() {
        if let Some(sec) = section_of(line) {
            in_system = sec == "system";
            continue;
        }
        if !in_system {
            continue;
        }
        if let Some((k, v)) = key_value(line) {
            if k == "language" {
                return Some(v);
            }
        }
    }
    None
}

/// Set `[system] language` and return the previous value. The runtime accepts Switch language
/// names, so UNBURGER's required slot is the literal `Japanese`.
pub fn set_language(path: &Path, language: &str) -> Result<Option<String>, String> {
    let previous = read_language(path);
    let text = fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = text.lines().map(ToOwned::to_owned).collect();
    if !lines
        .iter()
        .any(|l| section_of(l).as_deref() == Some("system"))
    {
        if !lines.is_empty() && !lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.push(String::new());
        }
        lines.push("[system]".into());
    }
    set_in_section(&mut lines, "system", "language", language);
    write_atomic(path, &(lines.join("\n") + "\n"))?;
    Ok(previous)
}

pub fn required_language() -> &'static str {
    REQUIRED_LANGUAGE
}

/// What to do with the language slot when UNBURGER is disabled or removed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LanguageRestore {
    /// Current slot is still the UNBURGER value and a previous value was recorded.
    Restore(String),
    /// The player changed the slot after installing UNBURGER. Do not overwrite it silently.
    Offer { previous: String, current: String },
    /// Nothing to restore.
    Keep,
}

pub fn restore_decision(
    current: Option<&str>,
    previous: Option<&str>,
    changed_by_unburger: bool,
) -> LanguageRestore {
    let Some(prev) = previous.filter(|p| !p.trim().is_empty()) else {
        return LanguageRestore::Keep;
    };
    if !changed_by_unburger {
        return LanguageRestore::Keep;
    }
    match current {
        Some(cur) if cur == REQUIRED_LANGUAGE => LanguageRestore::Restore(prev.to_string()),
        Some(cur) => LanguageRestore::Offer {
            previous: prev.to_string(),
            current: cur.to_string(),
        },
        None => LanguageRestore::Restore(prev.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_file() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "ub-ini-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&d).unwrap();
        d.join("nxrt.ini")
    }

    #[test]
    fn enable_puts_unburger_first_and_disable_keeps_it_installed() {
        let p = temp_file();
        fs::write(
            &p,
            "[mods]\norder = Other\npending_rebuild =\n[system]\nlanguage = auto\n",
        )
        .unwrap();
        let s = set_enabled(&p, "UNBURGER", true).unwrap();
        assert_eq!(s.order, vec!["UNBURGER", "Other"]);
        assert!(s.pending_rebuild);
        assert!(read_mods(&p).enabled("UNBURGER"));

        let s = set_enabled(&p, "UNBURGER", false).unwrap();
        assert!(!s.enabled("UNBURGER"));
        assert!(s.disabled.contains("UNBURGER"));
        assert!(read_mods(&p).disabled.contains("UNBURGER"));
    }

    #[test]
    fn language_edit_preserves_the_previous_value_and_other_lines() {
        let p = temp_file();
        fs::write(&p, "# keep\n[system]\nlanguage = auto\nregion = Europe\n").unwrap();
        assert_eq!(
            set_language(&p, "Japanese").unwrap().as_deref(),
            Some("auto")
        );
        assert_eq!(read_language(&p).as_deref(), Some("Japanese"));
        let text = fs::read_to_string(&p).unwrap();
        assert!(text.contains("# keep"));
        assert!(text.contains("region = Europe"));
    }

    #[test]
    fn restore_never_overwrites_a_player_change_silently() {
        assert_eq!(
            restore_decision(Some("Japanese"), Some("auto"), true),
            LanguageRestore::Restore("auto".into())
        );
        assert_eq!(
            restore_decision(Some("French"), Some("auto"), true),
            LanguageRestore::Offer {
                previous: "auto".into(),
                current: "French".into()
            }
        );
        assert_eq!(
            restore_decision(Some("Japanese"), Some("auto"), false),
            LanguageRestore::Keep
        );
    }

    #[test]
    fn creates_the_mods_section_without_touching_existing_content() {
        let p = temp_file();
        fs::write(&p, "[system]\nlanguage = auto\n").unwrap();
        set_enabled(&p, "UNBURGER", true).unwrap();
        let text = fs::read_to_string(&p).unwrap();
        assert!(text.contains("[mods]"));
        assert!(text.contains("order = UNBURGER"));
        assert!(text.contains("language = auto"));
    }
}

#[cfg(test)]
mod voice_key_tests {
    use super::*;

    #[test]
    fn voice_keys_land_in_one_xc2_section_without_duplication() {
        let p = std::env::temp_dir().join(format!("ub-xc2-{}.ini", std::process::id()));
        fs::write(&p, "[system]\nlanguage = Japanese\n").unwrap();
        set_key(&p, "xc2", "voice_subtitles", "true").unwrap();
        set_key(&p, "xc2", "voice_lang", "unburger_en").unwrap();
        let text = fs::read_to_string(&p).unwrap();
        assert_eq!(text.matches("[xc2]").count(), 1);
        assert!(text.contains("voice_subtitles = true"));
        assert!(text.contains("voice_lang = unburger_en"));
        assert!(text.contains("language = Japanese"));
        let _ = fs::remove_file(&p);
    }
}
