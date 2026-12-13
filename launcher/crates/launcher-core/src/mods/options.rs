// SPDX-License-Identifier: GPL-3.0-or-later
//! `mod.json` metadata and declarative options.
//!
//! Only fields the upstream launcher interprets are read: `name`, `version`, `game`, `author`,
//! `description` and `options`. Choices are resolved against `.mod_choices.json`; the file itself
//! is written by [`super::state`]. Alternative option subtrees are accepted only when the relative
//! path is safe (no absolute paths, `..`, dotfiles, tabs or newlines).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path};

use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModMeta {
    pub name: String,
    pub version: String,
    pub game: String,
    pub author: String,
    pub description: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionKind {
    Toggle,
    Select,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptionChoice {
    pub id: String,
    pub label: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModOptionSpec {
    pub key: String,
    pub label: String,
    pub hint: String,
    pub kind: OptionKind,
    pub value: String,
    pub path: String,
    pub choices: Vec<OptionChoice>,
    pub unsafe_path: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedMod {
    pub meta: Option<ModMeta>,
    pub error: Option<String>,
    pub options: Vec<ModOptionSpec>,
    pub version_mismatch: bool,
}

/// True when a relative subdirectory named by `mod.json` may be layered over RomFS.
pub fn is_safe_layer_rel(raw: &str) -> bool {
    let raw = raw.trim();
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.starts_with('\\')
        || raw.contains(':')
        || raw.contains('\t')
        || raw.contains('\n')
        || raw.contains('\r')
    {
        return false;
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return false;
    }
    let mut has_normal = false;
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                if part.to_string_lossy().starts_with('.') {
                    return false;
                }
                has_normal = true;
            }
            _ => return false,
        }
    }
    has_normal
}

/// True when a `mod.json` `game` value describes the selected title's supported version. A
/// caller without a title context cannot judge the value and does not flag a mismatch.
pub fn game_version_matches(game: &str, supported: Option<&str>) -> bool {
    let game = game.trim();
    if game == "*" || game.eq_ignore_ascii_case("any") {
        return true;
    }
    let Some(supported) = supported else {
        return true;
    };
    game == supported.trim()
}

fn value_as_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Bool(flag) => Some(if *flag { "true" } else { "false" }.into()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn spec_string(object: &serde_json::Map<String, Value>, key: &str) -> String {
    object
        .get(key)
        .and_then(value_as_string)
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// Parse `mod.json`. `saved_choices` is the mod's entry from `.mod_choices.json`; `supported`
/// is the selected title's supported game version, or `None` when the caller has no title.
pub fn parse_mod_json(
    mod_dir: &Path,
    saved_choices: Option<&BTreeMap<String, Value>>,
    supported: Option<&str>,
) -> ParsedMod {
    let path = mod_dir.join(super::MOD_METADATA);
    if !path.is_file() {
        return ParsedMod::default();
    }
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) => {
            return ParsedMod {
                error: Some(format!("Cannot read mod.json: {error}")),
                ..ParsedMod::default()
            }
        }
    };
    let root: Value = match serde_json::from_str(text.trim_start_matches('\u{feff}')) {
        Ok(value) => value,
        Err(error) => {
            return ParsedMod {
                error: Some(format!("Invalid mod.json: {error}")),
                ..ParsedMod::default()
            }
        }
    };
    let Some(object) = root.as_object() else {
        return ParsedMod {
            error: Some("mod.json must be a JSON object".into()),
            ..ParsedMod::default()
        };
    };

    let meta = ModMeta {
        name: spec_string(object, "name"),
        version: spec_string(object, "version"),
        game: spec_string(object, "game"),
        author: spec_string(object, "author"),
        description: spec_string(object, "description"),
    };
    let version_mismatch = !meta.game.is_empty() && !game_version_matches(&meta.game, supported);

    let mut options = Vec::new();
    if let Some(raw_options) = object.get("options").and_then(Value::as_object) {
        for (key, raw_spec) in raw_options {
            let Some(spec) = raw_spec.as_object() else {
                continue;
            };
            let label = spec
                .get("label")
                .and_then(value_as_string)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| key.clone());
            let hint = spec_string(spec, "hint");
            let raw_type = spec_string(spec, "type").to_ascii_lowercase();
            let saved = saved_choices.and_then(|choices| choices.get(key));

            if raw_type == "toggle" || (raw_type.is_empty() && spec.get("values").is_none()) {
                let default = spec
                    .get("default")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let active = saved
                    .and_then(Value::as_bool)
                    .or_else(|| {
                        saved
                            .and_then(value_as_string)
                            .map(|value| value == "true" || value == "1")
                    })
                    .unwrap_or(default);
                let rel_path = spec_string(spec, "path");
                options.push(ModOptionSpec {
                    key: key.clone(),
                    label,
                    hint,
                    kind: OptionKind::Toggle,
                    value: if active { "true" } else { "false" }.into(),
                    unsafe_path: !rel_path.is_empty() && !is_safe_layer_rel(&rel_path),
                    path: rel_path,
                    choices: Vec::new(),
                });
                continue;
            }

            let mut choices = Vec::new();
            if let Some(values) = spec.get("values").and_then(Value::as_object) {
                for (choice_id, raw_choice) in values {
                    let (choice_label, choice_path) = if let Some(choice) = raw_choice.as_object() {
                        (
                            choice
                                .get("label")
                                .and_then(value_as_string)
                                .filter(|value| !value.is_empty())
                                .unwrap_or_else(|| choice_id.clone()),
                            spec_string(choice, "path"),
                        )
                    } else {
                        (
                            choice_id.clone(),
                            value_as_string(raw_choice)
                                .unwrap_or_default()
                                .trim()
                                .to_string(),
                        )
                    };
                    choices.push(OptionChoice {
                        id: choice_id.clone(),
                        label: choice_label,
                        path: choice_path,
                    });
                }
            }
            let default = spec
                .get("default")
                .and_then(value_as_string)
                .unwrap_or_else(|| {
                    choices
                        .first()
                        .map(|choice| choice.id.clone())
                        .unwrap_or_default()
                });
            let mut value = saved.and_then(value_as_string).unwrap_or(default);
            if !choices.is_empty() && !choices.iter().any(|choice| choice.id == value) {
                value = choices[0].id.clone();
            }
            let selected_path = choices
                .iter()
                .find(|choice| choice.id == value)
                .map(|choice| choice.path.clone())
                .unwrap_or_default();
            options.push(ModOptionSpec {
                key: key.clone(),
                label,
                hint,
                kind: OptionKind::Select,
                value,
                unsafe_path: !selected_path.is_empty() && !is_safe_layer_rel(&selected_path),
                path: selected_path,
                choices,
            });
        }
    }

    ParsedMod {
        meta: Some(meta),
        error: None,
        options,
        version_mismatch,
    }
}
