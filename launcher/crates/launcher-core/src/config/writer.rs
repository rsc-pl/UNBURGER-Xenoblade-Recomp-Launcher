// SPDX-License-Identifier: GPL-3.0-or-later
//! Line-preserving writers and readers for the four configuration files.
//!
//! `nxrt.ini`, `controls.ini` and `launch.env` are edited as text. A write changes only the
//! value of one known `key = value` line and leaves every other byte alone: comments, unknown
//! keys, sections, ordering, blank lines, quoting and CRLF/LF line endings survive. New keys are
//! appended at the end of their section; a new section is appended at the end of the file.
//! `controls.ini` is never created: it exists only after the game's first start.
//!
//! `launcher.json` is a JSON object; unknown keys and their JSON types are preserved by merging
//! into the existing object. Keys are written in serde_json's deterministic object order.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::model::{self, SettingDef, SettingFile, SettingKind, DEFINITIONS};

pub const CONTROLS_MISSING: &str =
    "controls.ini does not exist yet. Start the game once so it creates it.";

/// Concrete files the launcher's config layer reads and writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsPaths {
    pub nxrt_ini: PathBuf,
    pub controls_ini: PathBuf,
    pub launch_env: PathBuf,
    pub launcher_json: PathBuf,
}

impl SettingsPaths {
    /// The package/checkout layout: all four files live in the install (run) folder.
    ///
    /// Upstream keeps `launcher.json` in the Tauri app-config directory. The native launcher has
    /// no Tauri app handle, so the portable install-root location is used here; the GUI receives
    /// these paths explicitly and never derives a user data directory itself.
    pub fn from_install_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            nxrt_ini: root.join("nxrt.ini"),
            controls_ini: root.join("controls.ini"),
            launch_env: root.join("launch.env"),
            launcher_json: root.join("launcher.json"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingEdit {
    pub id: String,
    pub value: String,
}

impl SettingEdit {
    pub fn new(id: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            value: value.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct WriteReport {
    /// Files whose contents changed and were replaced atomically.
    pub written: Vec<PathBuf>,
    /// Registry ids that were applied (latent/unknown/invalid edits never reach this list).
    pub changed: Vec<String>,
    /// Human-readable extra facts (resolution window special-case, ui_language mirror).
    pub notes: Vec<String>,
}

impl WriteReport {
    pub fn summary(&self) -> String {
        if self.changed.is_empty() {
            return "No settings changed.".into();
        }
        format!(
            "Saved {} setting{} in {} file{}.",
            self.changed.len(),
            if self.changed.len() == 1 { "" } else { "s" },
            self.written.len(),
            if self.written.len() == 1 { "" } else { "s" }
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingsError {
    UnknownSetting(String),
    InvalidValue { id: String, reason: String },
    LatentSetting(String),
    ControlsIniMissing,
    InvalidLauncherJson(String),
    Io { path: PathBuf, message: String },
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SettingsError::UnknownSetting(id) => write!(f, "unknown setting {id:?}"),
            SettingsError::InvalidValue { id, reason } => {
                write!(f, "{id}: {reason}")
            }
            SettingsError::LatentSetting(id) => {
                write!(
                    f,
                    "{id}: this entry has no persisted key or widget in upstream v0.3.6"
                )
            }
            SettingsError::ControlsIniMissing => f.write_str(CONTROLS_MISSING),
            SettingsError::InvalidLauncherJson(reason) => {
                write!(f, "launcher.json is not a JSON object: {reason}")
            }
            SettingsError::Io { path, message } => {
                write!(f, "cannot access {}: {message}", path.display())
            }
        }
    }
}

impl std::error::Error for SettingsError {}

/// Values as the settings page reads them. Missing files use registry defaults; missing is not an
/// error. `raw` keeps the unnormalised text so diagnostics can show what is on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsSnapshot {
    pub paths: SettingsPaths,
    pub values: BTreeMap<String, String>,
    pub raw: BTreeMap<String, String>,
    pub nxrt_exists: bool,
    pub controls_exists: bool,
    pub launcher_exists: bool,
    pub errors: Vec<String>,
}

impl SettingsSnapshot {
    pub fn value(&self, id: &str) -> Option<&str> {
        self.values.get(id).map(String::as_str)
    }

    pub fn raw_value(&self, id: &str) -> Option<&str> {
        self.raw.get(id).map(String::as_str)
    }

    pub fn controls_enabled(&self) -> bool {
        self.controls_exists
    }
}

/// Read all four files without creating anything. This is safe to call on a missing install.
pub fn read_settings(paths: &SettingsPaths) -> SettingsSnapshot {
    let mut io_errors = Vec::new();
    let nxrt_text = read_optional(&paths.nxrt_ini, &mut io_errors);
    let controls_text = read_optional(&paths.controls_ini, &mut io_errors);
    let mut launcher_errors = Vec::new();
    let launcher = read_launcher_object(&paths.launcher_json, &mut launcher_errors);
    let mut errors: Vec<String> = io_errors
        .into_iter()
        .map(|error| error.to_string())
        .collect();
    errors.extend(launcher_errors);
    let nxrt = nxrt_text.as_deref().map(Ini::parse);
    let controls = controls_text.as_deref().map(Ini::parse);

    let mut values = BTreeMap::new();
    let mut raw = BTreeMap::new();
    for def in DEFINITIONS {
        if def.latent {
            values.insert(def.id.to_string(), String::new());
            raw.insert(def.id.to_string(), String::new());
            continue;
        }
        let current = match def.file {
            SettingFile::NxrtIni => nxrt.as_ref().and_then(|ini| ini.get(def.section, def.key)),
            SettingFile::ControlsIni => controls
                .as_ref()
                .and_then(|ini| ini.get(def.section, def.key)),
            SettingFile::LauncherJson => launcher
                .as_ref()
                .and_then(|object| object.get(def.key))
                .and_then(json_to_setting_text),
            SettingFile::Latent => None,
        };
        let raw_value = current.unwrap_or_else(|| def.default.to_string());
        values.insert(def.id.to_string(), def.normalize(&raw_value));
        raw.insert(def.id.to_string(), raw_value);
    }

    SettingsSnapshot {
        paths: paths.clone(),
        values,
        raw,
        nxrt_exists: paths.nxrt_ini.is_file(),
        controls_exists: paths.controls_ini.is_file(),
        launcher_exists: paths.launcher_json.is_file(),
        errors,
    }
}

/// Apply validated edits transactionally: every value is checked before any file is touched, and
/// every changed file is written through a temporary file plus rename.
pub fn write_settings(
    paths: &SettingsPaths,
    edits: &[SettingEdit],
) -> Result<WriteReport, SettingsError> {
    if edits.is_empty() {
        return Ok(WriteReport::default());
    }

    let mut prepared: Vec<(&'static SettingDef, String)> = Vec::new();
    for edit in edits {
        let def =
            model::find(&edit.id).ok_or_else(|| SettingsError::UnknownSetting(edit.id.clone()))?;
        if def.latent {
            return Err(SettingsError::LatentSetting(edit.id.clone()));
        }
        let value =
            def.prepare_write(&edit.value)
                .map_err(|reason| SettingsError::InvalidValue {
                    id: edit.id.clone(),
                    reason,
                })?;
        prepared.push((def, value));
    }

    if prepared
        .iter()
        .any(|(def, _)| def.file == SettingFile::ControlsIni)
        && !paths.controls_ini.is_file()
    {
        return Err(SettingsError::ControlsIniMissing);
    }

    let mut nxrt_error = Vec::new();
    let nxrt_text = read_optional(&paths.nxrt_ini, &mut nxrt_error);
    if let Some(error) = nxrt_error.pop() {
        return Err(error);
    }
    let nxrt_original = nxrt_text.clone().unwrap_or_else(baseline_game_ini_text);
    let mut nxrt = Ini::parse(&nxrt_original);

    let controls_original = if paths.controls_ini.is_file() {
        let mut errors = Vec::new();
        let text = read_optional(&paths.controls_ini, &mut errors);
        if let Some(error) = errors.pop() {
            return Err(error);
        }
        text
    } else {
        None
    };
    let mut controls = controls_original.as_deref().map(Ini::parse);

    let mut json_errors = Vec::new();
    let mut launcher =
        read_launcher_object(&paths.launcher_json, &mut json_errors).unwrap_or_default();
    if let Some(reason) = json_errors.pop() {
        return Err(SettingsError::InvalidLauncherJson(reason));
    }

    let mut report = WriteReport::default();
    let mut nxrt_touched = false;
    let mut controls_touched = false;
    let mut json_touched = false;

    for (def, value) in prepared {
        match def.file {
            SettingFile::NxrtIni => {
                nxrt.set(def.section, def.key, &value);
                if def.id == "settings.resolution" {
                    let (width, height) = window_size_for_resolution(&value);
                    nxrt.set("gfx", "window_width", &width.to_string());
                    nxrt.set("gfx", "window_height", &height.to_string());
                    report.notes.push(format!(
                        "resolution {value:?} also sets [gfx] window_width={width}, window_height={height}"
                    ));
                }
                nxrt_touched = true;
            }
            SettingFile::ControlsIni => {
                let ini = controls.as_mut().ok_or(SettingsError::ControlsIniMissing)?;
                ini.set(def.section, def.key, &value);
                controls_touched = true;
            }
            SettingFile::LauncherJson => {
                launcher.insert(def.key.to_string(), setting_json_value(def, &value));
                if def.id == "config.lang" {
                    let mirror = if value == "zh" { "zh" } else { "auto" };
                    nxrt.set("gfx", "ui_language", mirror);
                    nxrt_touched = true;
                    report.notes.push(format!(
                        "[gfx] ui_language = {mirror} mirrors config.lang = {value:?}"
                    ));
                }
                json_touched = true;
            }
            SettingFile::Latent => return Err(SettingsError::LatentSetting(def.id.to_string())),
        }
        report.changed.push(def.id.to_string());
    }

    if nxrt_touched {
        let text = nxrt.to_text();
        if text != nxrt_original || !paths.nxrt_ini.exists() {
            write_atomic(&paths.nxrt_ini, &text)?;
            report.written.push(paths.nxrt_ini.clone());
        }
    }
    if controls_touched {
        let text = controls
            .as_ref()
            .map(Ini::to_text)
            .ok_or(SettingsError::ControlsIniMissing)?;
        if Some(&text) != controls_original.as_ref() {
            write_atomic(&paths.controls_ini, &text)?;
            report.written.push(paths.controls_ini.clone());
        }
    }
    if json_touched {
        let value = serde_json::Value::Object(launcher);
        let mut text = serde_json::to_string_pretty(&value)
            .map_err(|error| SettingsError::InvalidLauncherJson(error.to_string()))?;
        let original_had_newline = fs::read_to_string(&paths.launcher_json)
            .map(|text| text.ends_with('\n'))
            .unwrap_or(false);
        if original_had_newline {
            text.push('\n');
        }
        write_atomic(&paths.launcher_json, &text)?;
        report.written.push(paths.launcher_json.clone());
    }

    Ok(report)
}

/// The upstream resolution special-case: `[am] resolution` is what the console reports, while
/// the window is created from `[gfx] window_width/height`. Empty/unparsable means 0 (display size).
pub fn window_size_for_resolution(value: &str) -> (u32, u32) {
    let (width, height) = match value.trim().split_once(['x', 'X']) {
        Some((w, h)) => (w.trim().parse::<u32>().ok(), h.trim().parse::<u32>().ok()),
        None => (None, None),
    };
    match (width, height) {
        (Some(w), Some(h)) if w >= 320 && h >= 240 => (w, h),
        _ => (0, 0),
    }
}

/// Upsert environment entries in `launch.env`, preserving comments, unknown keys, ordering and
/// line endings. This is the writer the setup/config layer may use; Play itself only reads.
pub fn write_launch_env(path: &Path, entries: &[(&str, &str)]) -> Result<(), SettingsError> {
    let mut errors = Vec::new();
    let original = read_optional(path, &mut errors);
    if let Some(error) = errors.pop() {
        return Err(error);
    }
    let mut env = EnvFile::parse(original.as_deref().unwrap_or(""));
    for (key, value) in entries {
        if key.trim().is_empty() || key.contains(['=', '\r', '\n']) {
            return Err(SettingsError::InvalidValue {
                id: "launch.env".into(),
                reason: format!("invalid environment key {key:?}"),
            });
        }
        if value.contains(['\r', '\n']) {
            return Err(SettingsError::InvalidValue {
                id: "launch.env".into(),
                reason: format!("newlines are not allowed in {key}"),
            });
        }
        env.set(key, value);
    }
    write_atomic(path, &env.to_text())
}

/// Merge updates into `launcher.json`. Unknown keys and their types survive; an existing invalid
/// document is refused rather than replaced.
pub fn write_launcher_json(
    path: &Path,
    updates: &BTreeMap<String, serde_json::Value>,
) -> Result<(), SettingsError> {
    let mut errors = Vec::new();
    let mut object = read_launcher_object(path, &mut errors).unwrap_or_default();
    if let Some(reason) = errors.pop() {
        return Err(SettingsError::InvalidLauncherJson(reason));
    }
    for (key, value) in updates {
        object.insert(key.clone(), value.clone());
    }
    let mut text = serde_json::to_string_pretty(&serde_json::Value::Object(object))
        .map_err(|error| SettingsError::InvalidLauncherJson(error.to_string()))?;
    if fs::read_to_string(path)
        .map(|text| text.ends_with('\n'))
        .unwrap_or(false)
    {
        text.push('\n');
    }
    write_atomic(path, &text)
}

// ---------------------------------------------------------------------------------------------
// .ini line editor (ported from upstream `launcher/src-tauri/src/ini.rs`)
// ---------------------------------------------------------------------------------------------

/// A careful line editor for the runtime's ini files. It never rebuilds a file from a parsed
/// model, so comments, unknown keys, section order and line endings are preserved.
#[derive(Clone, Debug)]
pub struct Ini {
    lines: Vec<String>,
    eol: &'static str,
    final_eol: bool,
}

fn section_name(line: &str) -> Option<String> {
    let t = line.trim();
    if t.starts_with('[') {
        if let Some(end) = t.find(']') {
            return Some(t[1..end].trim().to_ascii_lowercase());
        }
    }
    None
}

/// Index of the `=` of a key line, or `None` for blanks, comments, sections and lines without `=`.
fn key_eq(line: &str) -> Option<usize> {
    let t = line.trim_start();
    if t.is_empty() || t.starts_with(';') || t.starts_with('#') || t.starts_with('[') {
        return None;
    }
    line.find('=')
}

/// Split the text after `=` into (value, tail), where tail is trailing blanks and any comment.
fn split_value(rest: &str) -> (&str, &str) {
    if let Some(stripped) = rest.strip_prefix('"') {
        if let Some(close) = stripped.find('"') {
            let end = close + 2;
            return (&rest[..end], &rest[end..]);
        }
    }
    let bytes = rest.as_bytes();
    for i in 1..bytes.len() {
        if (bytes[i] == b';' || bytes[i] == b'#') && (bytes[i - 1] == b' ' || bytes[i - 1] == b'\t')
        {
            let mut start = i;
            while start > 0 && (bytes[start - 1] == b' ' || bytes[start - 1] == b'\t') {
                start -= 1;
            }
            return (&rest[..start], &rest[start..]);
        }
    }
    let trimmed = rest.trim_end();
    (trimmed, &rest[trimmed.len()..])
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        value[1..value.len() - 1].to_string()
    } else {
        value.to_string()
    }
}

/// Quote a value only when the runtime would otherwise misread it.
fn format_value(value: &str) -> String {
    let value: String = value.chars().filter(|c| *c != '\r' && *c != '\n').collect();
    let needs = value != value.trim()
        || value.contains(" ;")
        || value.contains(" #")
        || value.contains("\t;")
        || value.contains("\t#")
        || value.starts_with('"');
    if needs && !value.contains('"') {
        format!("\"{value}\"")
    } else {
        value
    }
}

impl Ini {
    pub fn parse(text: &str) -> Self {
        let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let final_eol = text.ends_with('\n');
        let lines = text.lines().map(str::to_string).collect();
        Self {
            lines,
            eol,
            final_eol,
        }
    }

    pub fn empty() -> Self {
        Self {
            lines: Vec::new(),
            eol: "\r\n",
            final_eol: true,
        }
    }

    /// Line index of the last `key` in `section`, if any.
    fn find(&self, section: &str, key: &str) -> Option<usize> {
        let (section, key) = (section.to_ascii_lowercase(), key.to_ascii_lowercase());
        let mut current = String::new();
        let mut hit = None;
        for (index, line) in self.lines.iter().enumerate() {
            if let Some(found) = section_name(line) {
                current = found;
                continue;
            }
            if current == section {
                if let Some(eq) = key_eq(line) {
                    if line[..eq].trim().to_ascii_lowercase() == key {
                        hit = Some(index);
                    }
                }
            }
        }
        hit
    }

    pub fn get(&self, section: &str, key: &str) -> Option<String> {
        let index = self.find(section, key)?;
        let line = &self.lines[index];
        let eq = key_eq(line)?;
        let rest = line[eq + 1..].trim_start();
        Some(unquote(split_value(rest).0))
    }

    /// Every `section.key` (lower case), last value wins for repeated keys.
    pub fn all(&self) -> Vec<(String, String)> {
        let mut current = String::new();
        let mut out: Vec<(String, String)> = Vec::new();
        for line in &self.lines {
            if let Some(section) = section_name(line) {
                current = section;
                continue;
            }
            if let Some(eq) = key_eq(line) {
                if current.is_empty() {
                    continue;
                }
                let key = format!("{}.{}", current, line[..eq].trim().to_ascii_lowercase());
                let value = unquote(split_value(line[eq + 1..].trim_start()).0);
                if let Some(entry) = out.iter_mut().find(|entry| entry.0 == key) {
                    entry.1 = value;
                } else {
                    out.push((key, value));
                }
            }
        }
        out
    }

    /// Set one key. Existing lines keep their key spelling, spacing, trailing comment and EOL.
    pub fn set(&mut self, section: &str, key: &str, value: &str) {
        let value = format_value(value);
        if let Some(index) = self.find(section, key) {
            let line = &self.lines[index];
            let eq = key_eq(line).unwrap();
            let after = &line[eq + 1..];
            let blanks = after.len() - after.trim_start().len();
            let (_, tail) = split_value(&after[blanks..]);
            self.lines[index] = format!("{}{}{}{}", &line[..=eq], &after[..blanks], value, tail);
            return;
        }
        let new_line = format!("{key} = {value}");
        let target = section.to_ascii_lowercase();
        let mut current = String::new();
        let mut last_in_section: Option<usize> = None;
        let mut found_section = false;
        for (index, line) in self.lines.iter().enumerate() {
            if let Some(found) = section_name(line) {
                current = found;
                if current == target {
                    found_section = true;
                    last_in_section = Some(index);
                }
                continue;
            }
            if current == target && !line.trim().is_empty() {
                last_in_section = Some(index);
            }
        }
        if found_section {
            self.lines.insert(last_in_section.unwrap() + 1, new_line);
        } else {
            if self
                .lines
                .last()
                .is_some_and(|line| !line.trim().is_empty())
            {
                self.lines.push(String::new());
            }
            self.lines.push(format!("[{section}]"));
            self.lines.push(new_line);
        }
    }

    pub fn to_text(&self) -> String {
        let mut text = self.lines.join(self.eol);
        if self.final_eol {
            text.push_str(self.eol);
        }
        text
    }
}

// ---------------------------------------------------------------------------------------------
// launch.env line editor
// ---------------------------------------------------------------------------------------------

/// A line-preserving `KEY=VALUE` editor. `#` comments and unknown keys are copied verbatim.
#[derive(Clone, Debug)]
pub struct EnvFile {
    lines: Vec<String>,
    eol: &'static str,
    final_eol: bool,
}

impl EnvFile {
    pub fn parse(text: &str) -> Self {
        let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let final_eol = text.ends_with('\n');
        Self {
            lines: text.lines().map(str::to_string).collect(),
            eol,
            final_eol,
        }
    }

    fn find(&self, key: &str) -> Option<usize> {
        self.lines.iter().position(|line| {
            let trimmed = line.trim_start();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                return false;
            }
            line.split_once('=')
                .is_some_and(|(candidate, _)| candidate.trim() == key)
        })
    }

    pub fn get(&self, key: &str) -> Option<String> {
        let index = self.find(key)?;
        let (_, value) = self.lines[index].split_once('=')?;
        Some(value.trim().to_string())
    }

    pub fn set(&mut self, key: &str, value: &str) {
        if let Some(index) = self.find(key) {
            let line = &self.lines[index];
            let eq = line.find('=').unwrap();
            let after = &line[eq + 1..];
            let blanks = after.len() - after.trim_start().len();
            let rest = &after[blanks..];
            let mut tail = "";
            for (space, character) in rest.char_indices() {
                if character == ' ' || character == '\t' {
                    let candidate = &rest[space..];
                    let trimmed = candidate.trim_start();
                    if trimmed.starts_with('#') || trimmed.starts_with(';') {
                        tail = candidate;
                        break;
                    }
                }
            }
            self.lines[index] = format!("{}{}{}{}", &line[..=eq], &after[..blanks], value, tail);
            return;
        }
        self.lines.push(format!("{key}={value}"));
    }

    pub fn to_text(&self) -> String {
        let mut text = self.lines.join(self.eol);
        if self.final_eol {
            text.push_str(self.eol);
        }
        text
    }
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

fn read_optional(path: &Path, errors: &mut Vec<SettingsError>) -> Option<String> {
    match fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            errors.push(SettingsError::Io {
                path: path.to_path_buf(),
                message: error.to_string(),
            });
            None
        }
    }
}

fn read_launcher_object(
    path: &Path,
    errors: &mut Vec<String>,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            errors.push(format!("cannot read {}: {error}", path.display()));
            return None;
        }
    };
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(serde_json::Value::Object(object)) => Some(object),
        Ok(_) => {
            errors.push("the document is not an object".into());
            None
        }
        Err(error) => {
            errors.push(error.to_string());
            None
        }
    }
}

fn json_to_setting_text(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Bool(value) => Some(if *value { "1" } else { "0" }.into()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn setting_json_value(def: &SettingDef, value: &str) -> serde_json::Value {
    match def.kind {
        SettingKind::Toggle => serde_json::Value::Bool(model::truthy(value)),
        SettingKind::Number => value
            .parse::<i64>()
            .map(serde_json::Value::from)
            .unwrap_or_else(|_| serde_json::Value::from(0)),
        _ => serde_json::Value::String(value.to_string()),
    }
}

pub(crate) fn baseline_game_ini_text() -> String {
    let mut ini = Ini::parse(
        "; nxrt.ini: settings of the XC2 NS2 recomp runtime. The launcher writes the [fs] and [aoc] paths and the keys the settings page owns; every other line is left as it is.\n",
    );
    ini.set("am", "operation_mode", "docked");
    ini.set("am", "resolution", "1920x1080");
    ini.set("gfx", "present_mode", "fifo");
    ini.set("dlss", "upscaler", "taau");
    ini.set("dlss", "frame_gen", "0");
    ini.set("upscale", "render_quality", "native");
    ini.set("upscale", "lock_render_size", "1");
    ini.set("xc2", "fps", "60");
    ini.set("system", "language", "auto");
    ini.set("media", "video_decoder", "library");
    ini.set("media", "movie_timer_poke", "1");
    ini.set("media", "movie_pts_wallclock", "0");
    ini.to_text()
}

fn write_atomic(path: &Path, text: &str) -> Result<(), SettingsError> {
    // Use a unique temporary file to avoid collisions between launcher and Setup processes.
    // Replace the destination atomically, with bounded retries on Windows.
    use crate::platform::fs::{HostFs, SystemHostFs};

    SystemHostFs
        .atomic_write(path, text.as_bytes())
        .map_err(|error| SettingsError::Io {
            path: path.to_path_buf(),
            message: error.to_string(),
        })
}

/// Read a `launch.env` body into a map. Comments and lines without `=` are ignored; a repeated
/// key takes its last value, matching process-environment semantics.
pub fn read_env_map(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=') {
            out.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    out
}

/// Ids present in a snapshot, used by tests and diagnostics.
pub fn known_ids() -> BTreeSet<&'static str> {
    DEFINITIONS.iter().map(|def| def.id).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "# header comment\r\n\r\n[display]\r\nwindow_mode = windowed ; keep\r\nvsync=1\r\nUnknownKey = 5\r\n\r\n[mouse]\r\nyaw = 0.5\r\n";

    fn temp_root(name: &str) -> PathBuf {
        let root = PathBuf::from(format!("/tmp/xc2-config-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&root);
        root
    }

    #[test]
    fn ini_round_trip_preserves_every_byte_without_edits() {
        for sample in [SAMPLE, "[fs]\nsave_dir = \n", "# only\n", ""] {
            assert_eq!(Ini::parse(sample).to_text(), sample);
        }
    }

    #[test]
    fn ini_edits_keep_unknown_keys_comments_order_and_crlf() {
        let mut ini = Ini::parse(SAMPLE);
        assert_eq!(
            ini.get("DISPLAY", "Window_Mode").as_deref(),
            Some("windowed")
        );
        ini.set("display", "window_mode", "borderless");
        ini.set("display", "vsync", "0");
        let out = ini.to_text();
        assert!(out.contains("window_mode = borderless ; keep\r\n"));
        assert!(out.contains("vsync=0\r\n"));
        assert!(out.contains("UnknownKey = 5\r\n"));
        assert!(out.starts_with("# header comment\r\n"));
        assert!(out.ends_with("yaw = 0.5\r\n"));
    }

    #[test]
    fn ini_inserts_keys_at_section_end_and_sections_at_file_end() {
        let mut ini = Ini::parse(SAMPLE);
        ini.set("display", "fps_limit", "auto");
        ini.set("audio", "volume", "0.5");
        let out = ini.to_text();
        assert!(out.contains("UnknownKey = 5\r\nfps_limit = auto\r\n\r\n[mouse]"));
        assert!(out.ends_with("[audio]\r\nvolume = 0.5\r\n"));
        assert_eq!(
            Ini::parse(&out).get("audio", "volume").as_deref(),
            Some("0.5")
        );
    }

    #[test]
    fn ini_quotes_only_when_the_runtime_needs_it() {
        let mut ini = Ini::empty();
        ini.set("fs", "romfs", "C:/a b/x ; y");
        assert_eq!(ini.get("fs", "romfs").as_deref(), Some("C:/a b/x ; y"));
        assert!(ini.to_text().contains("\"C:/a b/x ; y\""));
        ini.set("fs", "romfs", "C:/plain/path");
        assert_eq!(ini.to_text(), "[fs]\r\nromfs = C:/plain/path\r\n");
    }

    #[test]
    fn env_round_trip_and_known_key_edit_preserve_the_rest() {
        let sample =
            "# written by setup\nXC2_301_BOOTPARAM=1\nNXRT_XC2_FPS = 60\nUNKNOWN_KEY=keep\n";
        assert_eq!(EnvFile::parse(sample).to_text(), sample);
        let mut env = EnvFile::parse(sample);
        env.set("NXRT_XC2_FPS", "120");
        let out = env.to_text();
        assert!(out.starts_with("# written by setup\n"));
        assert!(out.contains("NXRT_XC2_FPS = 120\n"));
        assert!(out.contains("UNKNOWN_KEY=keep\n"));
        assert!(out.contains("XC2_301_BOOTPARAM=1\n"));
    }

    #[test]
    fn env_edits_preserve_trailing_comments_and_file_style() {
        let sample = "# c\r\nNXRT_MEMORY_LIMIT_GB = 24 ; engine default\r\nOTHER=1\r\n";
        let mut env = EnvFile::parse(sample);
        env.set("NXRT_MEMORY_LIMIT_GB", "32");
        let out = env.to_text();
        assert_eq!(
            out,
            "# c\r\nNXRT_MEMORY_LIMIT_GB = 32 ; engine default\r\nOTHER=1\r\n"
        );
    }

    #[test]
    fn env_new_keys_are_appended_and_written_atomically() {
        let root = temp_root("env");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("launch.env");
        fs::write(&path, "# c\nA=1\n").unwrap();
        write_launch_env(&path, &[("B", "2"), ("A", "3")]).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text, "# c\nA=3\nB=2\n");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn launcher_json_merge_preserves_unknown_keys_and_types() {
        let root = temp_root("json");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("launcher.json");
        fs::write(
            &path,
            "{\n  \"lang\": \"en\",\n  \"unknown\": {\"nested\": [1, 2]},\n  \"jobs\": 4\n}\n",
        )
        .unwrap();
        let updates = BTreeMap::from([
            ("lang".to_string(), serde_json::Value::from("zh")),
            ("jobs".to_string(), serde_json::Value::from(8)),
        ]);
        write_launcher_json(&path, &updates).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["lang"], "zh");
        assert_eq!(value["jobs"], 8);
        assert_eq!(value["unknown"]["nested"][1], 2);
        assert!(fs::read_to_string(&path).unwrap().ends_with('\n'));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prep_mode_round_trips_through_the_nvn_section() {
        let root = temp_root("prep-mode");
        fs::create_dir_all(&root).unwrap();
        let paths = SettingsPaths::from_install_root(&root);
        // A missing file and a missing key both show the runtime default.
        assert_eq!(
            read_settings(&paths).value("settings.prep_mode"),
            Some("balanced")
        );
        assert!(!paths.nxrt_ini.exists());

        // The write appends the key to the existing [nvn] section and leaves its other keys alone.
        fs::write(&paths.nxrt_ini, "[nvn]\ngpl_async = 1\n").unwrap();
        let report =
            write_settings(&paths, &[SettingEdit::new("settings.prep_mode", "smooth")]).unwrap();
        assert_eq!(report.changed, vec!["settings.prep_mode".to_string()]);
        let ini = Ini::parse(&fs::read_to_string(&paths.nxrt_ini).unwrap());
        assert_eq!(ini.get("nvn", "prep_mode").as_deref(), Some("smooth"));
        assert_eq!(ini.get("nvn", "gpl_async").as_deref(), Some("1"));
        assert_eq!(
            read_settings(&paths).value("settings.prep_mode"),
            Some("smooth")
        );

        // A value the runtime does not know is shown as the default, matching prep_mode_from_string.
        fs::write(&paths.nxrt_ini, "[nvn]\nprep_mode = something\n").unwrap();
        assert_eq!(
            read_settings(&paths).value("settings.prep_mode"),
            Some("balanced")
        );

        // The writer applies the same normalisation, so a hand-typed unknown value becomes balanced
        // instead of persisting a key the runtime would ignore.
        let report =
            write_settings(&paths, &[SettingEdit::new("settings.prep_mode", "fast")]).unwrap();
        assert_eq!(report.changed, vec!["settings.prep_mode".to_string()]);
        let ini = Ini::parse(&fs::read_to_string(&paths.nxrt_ini).unwrap());
        assert_eq!(ini.get("nvn", "prep_mode").as_deref(), Some("balanced"));
        assert_eq!(
            read_settings(&paths).value("settings.prep_mode"),
            Some("balanced")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn renderer_controls_round_trip_and_leave_explicit_values_alone() {
        let root = temp_root("renderer-controls");
        fs::create_dir_all(&root).unwrap();
        let paths = SettingsPaths::from_install_root(&root);
        // Missing keys show the runtime's vendor-aware default.
        assert_eq!(
            read_settings(&paths).value("settings.mirror_capture"),
            Some("auto")
        );
        assert_eq!(
            read_settings(&paths).value("settings.present_ahead"),
            Some("auto")
        );

        // A value the player wrote is read back and survives a change to the other key.
        fs::write(
            &paths.nxrt_ini,
            "[nvn]\nmirror_capture = off\npresent_ahead = 0\n",
        )
        .unwrap();
        assert_eq!(
            read_settings(&paths).value("settings.mirror_capture"),
            Some("off")
        );
        assert_eq!(
            read_settings(&paths).value("settings.present_ahead"),
            Some("0")
        );
        let report = write_settings(
            &paths,
            &[SettingEdit::new("settings.mirror_capture", "auto")],
        )
        .unwrap();
        assert_eq!(report.changed, vec!["settings.mirror_capture".to_string()]);
        let ini = Ini::parse(&fs::read_to_string(&paths.nxrt_ini).unwrap());
        assert_eq!(ini.get("nvn", "mirror_capture").as_deref(), Some("auto"));
        assert_eq!(ini.get("nvn", "present_ahead").as_deref(), Some("0"));
        let _ = fs::remove_dir_all(&root);

        // A new file gets the two keys in [nvn]; neither is written as a literal default.
        let root = temp_root("renderer-controls-fresh");
        fs::create_dir_all(&root).unwrap();
        let paths = SettingsPaths::from_install_root(&root);
        write_settings(
            &paths,
            &[
                SettingEdit::new("settings.mirror_capture", "auto"),
                SettingEdit::new("settings.present_ahead", "1"),
            ],
        )
        .unwrap();
        let ini = Ini::parse(&fs::read_to_string(&paths.nxrt_ini).unwrap());
        assert_eq!(ini.get("nvn", "mirror_capture").as_deref(), Some("auto"));
        assert_eq!(ini.get("nvn", "present_ahead").as_deref(), Some("1"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prep_mode_is_stored_per_install_root() {
        let first = temp_root("prep-mode-first");
        let second = temp_root("prep-mode-second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        let first_paths = SettingsPaths::from_install_root(&first);
        let second_paths = SettingsPaths::from_install_root(&second);
        write_settings(
            &first_paths,
            &[SettingEdit::new("settings.prep_mode", "smooth")],
        )
        .unwrap();
        assert_eq!(
            read_settings(&first_paths).value("settings.prep_mode"),
            Some("smooth")
        );
        assert_eq!(
            read_settings(&second_paths).value("settings.prep_mode"),
            Some("balanced")
        );
        assert!(!second_paths.nxrt_ini.exists());
        let _ = fs::remove_dir_all(&first);
        let _ = fs::remove_dir_all(&second);
    }

    #[test]
    fn write_settings_preserves_unknown_lines_and_applies_known_values() {
        let root = temp_root("preserve");
        fs::create_dir_all(&root).unwrap();
        let paths = SettingsPaths::from_install_root(&root);
        let original = "# my comment\n[system]\nlanguage = Japanese\nUnknown=7\n\n[xc2]\nfps = 30\n; keep me\n";
        fs::write(&paths.nxrt_ini, original).unwrap();
        let report = write_settings(
            &paths,
            &[
                SettingEdit::new("settings.fps", "120"),
                SettingEdit::new("settings.save_dir", "my saves"),
            ],
        )
        .unwrap();
        let text = fs::read_to_string(&paths.nxrt_ini).unwrap();
        assert!(text.starts_with("# my comment\n"));
        assert!(text.contains("language = Japanese\nUnknown=7\n"));
        assert!(text.contains("[xc2]\nfps = 120\n; keep me\n"));
        assert!(text.ends_with("[fs]\nsave_dir = my saves\n"));
        assert_eq!(report.changed.len(), 2);
        assert_eq!(report.written, vec![paths.nxrt_ini.clone()]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn runtime_switches_round_trip_through_the_xc2_section() {
        // The F1 page and the launcher edit the same [xc2] keys. Writing one must keep the other switches and the
        // UNBURGER voice pack selection intact, and reading it back must show the value the game will use.
        let root = temp_root("runtime-switches");
        fs::create_dir_all(&root).unwrap();
        let paths = SettingsPaths::from_install_root(&root);
        fs::write(
            &paths.nxrt_ini,
            "[xc2]\nfps = 60\nvoice_lang = unburger_en\nvoice_subtitles = 1\n",
        )
        .unwrap();
        write_settings(
            &paths,
            &[
                SettingEdit::new("settings.nav_overlay", "0"),
                SettingEdit::new("settings.nav_picker", "0"),
                SettingEdit::new("settings.voice_subtitles", "1"),
            ],
        )
        .unwrap();
        let ini = Ini::parse(&fs::read_to_string(&paths.nxrt_ini).unwrap());
        assert_eq!(ini.get("xc2", "nav_overlay").as_deref(), Some("0"));
        assert_eq!(ini.get("xc2", "nav_picker").as_deref(), Some("0"));
        assert_eq!(ini.get("xc2", "voice_subtitles").as_deref(), Some("1"));
        assert_eq!(ini.get("xc2", "voice_lang").as_deref(), Some("unburger_en"));
        assert_eq!(ini.get("xc2", "fps").as_deref(), Some("60"));
        let snapshot = read_settings(&paths);
        assert_eq!(snapshot.value("settings.nav_overlay"), Some("0"));
        assert_eq!(snapshot.value("settings.nav_picker"), Some("0"));
        assert_eq!(snapshot.value("settings.voice_subtitles"), Some("1"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn world_texture_and_workbench_settings_round_trip_through_pbr_and_xc2() {
        let root = temp_root("pbr-world-texture");
        fs::create_dir_all(&root).unwrap();
        let paths = SettingsPaths::from_install_root(&root);
        fs::write(
            &paths.nxrt_ini,
            "[xc2]\nfps = 60\n[pbr]\ntex_override = false\n",
        )
        .unwrap();
        write_settings(
            &paths,
            &[
                SettingEdit::new("settings.pbr_world", "true"),
                SettingEdit::new("settings.pbr_grass_distance", "2.0"),
                SettingEdit::new("settings.pbr_shadow_distance", "1.5"),
                SettingEdit::new("settings.pbr_shadow_quality", "2"),
                SettingEdit::new("settings.xc2_lod_dist_mult", "3.0"),
                SettingEdit::new("settings.xc2_lod_smart_cap", "1"),
                SettingEdit::new("settings.xc2_lod_affect_shadow", "0"),
                SettingEdit::new("settings.xc2_npc_dist_mult", "1.5"),
                SettingEdit::new("settings.xc2_npc_pool_guard", "true"),
                SettingEdit::new("settings.pbr_tex_override", "1"),
                SettingEdit::new("settings.pbr_workbench", "true"),
                SettingEdit::new("settings.pbr_tex_override_dir", r"C:\packs\override"),
            ],
        )
        .unwrap();
        let ini = Ini::parse(&fs::read_to_string(&paths.nxrt_ini).unwrap());
        assert_eq!(ini.get("pbr", "world").as_deref(), Some("1"));
        assert_eq!(ini.get("pbr", "grass_distance").as_deref(), Some("2.0"));
        assert_eq!(ini.get("pbr", "shadow_distance").as_deref(), Some("1.5"));
        assert_eq!(ini.get("pbr", "shadow_quality").as_deref(), Some("2"));
        assert_eq!(ini.get("pbr", "tex_override").as_deref(), Some("1"));
        assert_eq!(ini.get("pbr", "workbench").as_deref(), Some("1"));
        assert_eq!(
            ini.get("pbr", "tex_override_dir").as_deref(),
            Some("C:/packs/override")
        );
        assert_eq!(ini.get("xc2", "lod_dist_mult").as_deref(), Some("3.0"));
        assert_eq!(ini.get("xc2", "lod_smart_cap").as_deref(), Some("1"));
        assert_eq!(ini.get("xc2", "lod_affect_shadow").as_deref(), Some("0"));
        assert_eq!(ini.get("xc2", "npc_dist_mult").as_deref(), Some("1.5"));
        assert_eq!(ini.get("xc2", "npc_pool_guard").as_deref(), Some("1"));
        assert_eq!(ini.get("xc2", "fps").as_deref(), Some("60"));
        let snapshot = read_settings(&paths);
        assert_eq!(snapshot.value("settings.pbr_world"), Some("1"));
        assert_eq!(snapshot.value("settings.pbr_grass_distance"), Some("2.0"));
        assert_eq!(
            snapshot.value("settings.pbr_tex_override_dir"),
            Some("C:/packs/override")
        );
        assert_eq!(snapshot.value("settings.pbr_workbench"), Some("1"));
        // Removed legacy keys are never written by the new controls.
        for removed in [
            "grass_dist_mult",
            "grass_heap_extra_mb",
            "shadow_enhance",
            "shadow_res_mode",
            "char_shadow_mode",
            "shadow_full_res",
        ] {
            assert_eq!(ini.get("xc2", removed), None, "{removed}");
        }
        // Out-of-range values are refused before touching the file.
        let error = write_settings(
            &paths,
            &[SettingEdit::new("settings.pbr_grass_distance", "9.0")],
        )
        .unwrap_err();
        assert!(error.to_string().contains("maximum 4.0"), "{error}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolution_special_case_sizes_the_window_and_auto_uses_display_size() {
        let root = temp_root("resolution");
        let paths = SettingsPaths::from_install_root(&root);
        write_settings(
            &paths,
            &[SettingEdit::new("settings.resolution", "2560x1440")],
        )
        .unwrap();
        let ini = Ini::parse(&fs::read_to_string(&paths.nxrt_ini).unwrap());
        assert_eq!(ini.get("am", "resolution").as_deref(), Some("2560x1440"));
        assert_eq!(ini.get("gfx", "window_width").as_deref(), Some("2560"));
        assert_eq!(ini.get("gfx", "window_height").as_deref(), Some("1440"));

        write_settings(&paths, &[SettingEdit::new("settings.resolution", "")]).unwrap();
        let ini = Ini::parse(&fs::read_to_string(&paths.nxrt_ini).unwrap());
        assert_eq!(ini.get("gfx", "window_width").as_deref(), Some("0"));
        assert_eq!(ini.get("gfx", "window_height").as_deref(), Some("0"));
        assert_eq!(window_size_for_resolution("auto"), (0, 0));
        assert_eq!(window_size_for_resolution("100x100"), (0, 0));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn all_resolution_presets_write_the_console_resolution_and_window_size() {
        let root = temp_root("resolution-presets");
        let paths = SettingsPaths::from_install_root(&root);
        let cases = [
            ("", 0, 0),
            ("1280x720", 1280, 720),
            ("1920x1080", 1920, 1080),
            ("2560x1440", 2560, 1440),
            ("3840x2160", 3840, 2160),
            ("1920x1200", 1920, 1200),
            ("2560x1600", 2560, 1600),
            ("2560x1080", 2560, 1080),
            ("3440x1440", 3440, 1440),
            ("3840x1600", 3840, 1600),
            ("5120x1440", 5120, 1440),
        ];
        for (resolution, width, height) in cases {
            write_settings(
                &paths,
                &[SettingEdit::new("settings.resolution", resolution)],
            )
            .unwrap();
            let ini = Ini::parse(&fs::read_to_string(&paths.nxrt_ini).unwrap());
            let width_text = width.to_string();
            let height_text = height.to_string();
            assert_eq!(ini.get("am", "resolution").as_deref(), Some(resolution));
            assert_eq!(
                ini.get("gfx", "window_width").as_deref(),
                Some(width_text.as_str())
            );
            assert_eq!(
                ini.get("gfx", "window_height").as_deref(),
                Some(height_text.as_str())
            );
        }
        write_settings(&paths, &[SettingEdit::new("settings.ultrawide", "off")]).unwrap();
        let ini = Ini::parse(&fs::read_to_string(&paths.nxrt_ini).unwrap());
        assert_eq!(ini.get("xc2", "ultrawide").as_deref(), Some("off"));
        write_settings(&paths, &[SettingEdit::new("settings.ultrawide", "auto")]).unwrap();
        let ini = Ini::parse(&fs::read_to_string(&paths.nxrt_ini).unwrap());
        assert_eq!(ini.get("xc2", "ultrawide").as_deref(), Some("auto"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ui_language_mirrors_config_lang() {
        let root = temp_root("uilang");
        let paths = SettingsPaths::from_install_root(&root);
        write_settings(&paths, &[SettingEdit::new("config.lang", "zh")]).unwrap();
        let ini = Ini::parse(&fs::read_to_string(&paths.nxrt_ini).unwrap());
        assert_eq!(ini.get("gfx", "ui_language").as_deref(), Some("zh"));
        assert_eq!(read_settings(&paths).value("config.lang"), Some("zh"));

        write_settings(&paths, &[SettingEdit::new("config.lang", "en")]).unwrap();
        let ini = Ini::parse(&fs::read_to_string(&paths.nxrt_ini).unwrap());
        assert_eq!(ini.get("gfx", "ui_language").as_deref(), Some("auto"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn controls_edits_are_refused_until_the_game_has_written_the_file() {
        let root = temp_root("controls-gate");
        let paths = SettingsPaths::from_install_root(&root);
        let error =
            write_settings(&paths, &[SettingEdit::new("settings.hdr_mode", "on")]).unwrap_err();
        assert_eq!(error, SettingsError::ControlsIniMissing);
        assert!(
            !paths.nxrt_ini.exists(),
            "a refused edit must not create files"
        );
        assert!(!root.exists(), "a refused edit must not create the root");

        fs::create_dir_all(&root).unwrap();
        fs::write(
            &paths.controls_ini,
            "# game-written\n[hdr]\nmode = auto ; F1 owns this\n[audio]\ndevice = default\n",
        )
        .unwrap();
        write_settings(
            &paths,
            &[
                SettingEdit::new("settings.hdr_mode", "on"),
                SettingEdit::new("settings.audio_device", "Speakers"),
            ],
        )
        .unwrap();
        let text = fs::read_to_string(&paths.controls_ini).unwrap();
        assert!(text.starts_with("# game-written\n"));
        assert!(text.contains("mode = on ; F1 owns this\n"));
        assert!(text.contains("device = Speakers\n"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn launcher_json_round_trips_unknown_keys_through_write_settings() {
        let root = temp_root("launcher-merge");
        fs::create_dir_all(&root).unwrap();
        let paths = SettingsPaths::from_install_root(&root);
        fs::write(
            &paths.launcher_json,
            "{\n  \"lang\": \"en\",\n  \"keep\": \"me\",\n  \"minimize_on_play\": false\n}\n",
        )
        .unwrap();
        write_settings(
            &paths,
            &[
                SettingEdit::new("config.jobs", "12"),
                SettingEdit::new("config.minimize_on_play", "true"),
            ],
        )
        .unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&paths.launcher_json).unwrap()).unwrap();
        assert_eq!(value["jobs"], 12);
        assert_eq!(value["minimize_on_play"], true);
        assert_eq!(value["keep"], "me");
        let snapshot = read_settings(&paths);
        assert_eq!(snapshot.value("config.jobs"), Some("12"));
        assert_eq!(snapshot.value("config.minimize_on_play"), Some("1"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn invalid_values_are_rejected_before_any_file_is_written() {
        let root = temp_root("invalid");
        let paths = SettingsPaths::from_install_root(&root);
        let error =
            write_settings(&paths, &[SettingEdit::new("settings.out_latency", "500")]).unwrap_err();
        match error {
            SettingsError::InvalidValue { id, reason } => {
                assert_eq!(id, "settings.out_latency");
                assert!(reason.contains("maximum 200"));
            }
            other => panic!("unexpected error: {other}"),
        }
        assert!(!root.exists());
        assert!(!paths.nxrt_ini.exists());
    }

    #[test]
    fn latent_dlss_is_rejected_and_read_as_empty() {
        let root = temp_root("latent");
        let paths = SettingsPaths::from_install_root(&root);
        let error = write_settings(
            &paths,
            &[SettingEdit::new("settings.dlss_dll_latent", "C:/dlss")],
        )
        .unwrap_err();
        assert!(matches!(error, SettingsError::LatentSetting(_)));
        let snapshot = read_settings(&paths);
        assert_eq!(snapshot.value("settings.dlss_dll_latent"), Some(""));
        assert!(!root.exists());
    }

    #[test]
    fn reading_a_missing_install_uses_defaults_without_creating_anything() {
        let root = temp_root("missing");
        let paths = SettingsPaths::from_install_root(&root);
        let snapshot = read_settings(&paths);
        assert_eq!(snapshot.value("settings.fps"), Some("60"));
        assert_eq!(snapshot.value("settings.voice_lang"), Some("zh_hans"));
        assert_eq!(snapshot.value("config.jobs"), Some("0"));
        assert!(!snapshot.nxrt_exists);
        assert!(!snapshot.controls_exists);
        assert!(!root.exists());
    }

    #[test]
    fn malformed_launcher_json_is_refused_instead_of_overwritten() {
        let root = temp_root("bad-json");
        fs::create_dir_all(&root).unwrap();
        let paths = SettingsPaths::from_install_root(&root);
        fs::write(&paths.launcher_json, "{not json").unwrap();
        let error = write_settings(&paths, &[SettingEdit::new("config.jobs", "2")]).unwrap_err();
        assert!(matches!(error, SettingsError::InvalidLauncherJson(_)));
        assert_eq!(
            fs::read_to_string(&paths.launcher_json).unwrap(),
            "{not json"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn baseline_ini_is_created_on_the_first_settings_write() {
        let root = temp_root("baseline");
        let paths = SettingsPaths::from_install_root(&root);
        write_settings(&paths, &[SettingEdit::new("settings.upscaler", "fsr3")]).unwrap();
        let text = fs::read_to_string(&paths.nxrt_ini).unwrap();
        assert!(text.starts_with("; nxrt.ini: settings of the XC2 NS2 recomp runtime."));
        let ini = Ini::parse(&text);
        assert_eq!(ini.get("dlss", "upscaler").as_deref(), Some("fsr3"));
        assert_eq!(ini.get("am", "resolution").as_deref(), Some("1920x1080"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn no_op_edit_does_not_rewrite_the_file() {
        let root = temp_root("noop");
        fs::create_dir_all(&root).unwrap();
        let paths = SettingsPaths::from_install_root(&root);
        let original = "[xc2]\nfps = 60\n";
        fs::write(&paths.nxrt_ini, original).unwrap();
        let report = write_settings(&paths, &[SettingEdit::new("settings.fps", "60")]).unwrap();
        assert!(report.written.is_empty());
        assert_eq!(fs::read_to_string(&paths.nxrt_ini).unwrap(), original);
        let _ = fs::remove_dir_all(&root);
    }
}
