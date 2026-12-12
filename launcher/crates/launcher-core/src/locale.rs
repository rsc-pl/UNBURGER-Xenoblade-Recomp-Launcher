// SPDX-License-Identifier: GPL-3.0-or-later
//! Language packs: `<launcher folder>/locales/<code>.json`.
//!
//! Direct port of upstream `locale.rs` semantics:
//!
//! * only `code` and `strings` are read; every non-string value is skipped;
//! * `name` falls back to the code;
//! * the code inside the pack must match the file name, otherwise the pack is skipped;
//! * `template.json` is not a language;
//! * missing keys fall back to English.
//!
//! A pack is data only: it cannot execute code or name a path. The [`LocaleCatalog`] keeps the
//! active language and offers the fallback lookup the GUI uses.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocaleInfo {
    pub code: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalePack {
    pub code: String,
    pub name: String,
    pub strings: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocaleCatalog {
    directory: PathBuf,
    packs: BTreeMap<String, LocalePack>,
    skipped: Vec<String>,
    active: String,
}

fn valid_code(code: &str) -> bool {
    !code.is_empty()
        && code.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '-' || character == '_'
        })
}

fn read_pack(path: &Path) -> Result<LocalePack, String> {
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::to_string);
    let text = fs::read_to_string(path).map_err(|error| error.to_string())?;
    let text = text.trim_start_matches('\u{feff}');
    let root: serde_json::Value =
        serde_json::from_str(text).map_err(|error| format!("not JSON: {error}"))?;
    let code = root
        .get("code")
        .and_then(|value| value.as_str())
        .map(str::to_string)
        .or_else(|| stem.clone())
        .ok_or("no code")?;
    if !valid_code(&code) {
        return Err(format!("not a language code: {code}"));
    }
    if let Some(stem) = stem.as_deref() {
        if !code.eq_ignore_ascii_case(stem) {
            return Err(format!(
                "code {code:?} does not match the file name {stem:?}.json"
            ));
        }
    }
    let name = root
        .get("name")
        .and_then(|value| value.as_str())
        .unwrap_or(&code)
        .to_string();
    let mut strings = BTreeMap::new();
    if let Some(map) = root.get("strings").and_then(|value| value.as_object()) {
        for (key, value) in map {
            if let Some(string) = value.as_str() {
                strings.insert(key.clone(), string.to_string());
            }
        }
    }
    if strings.is_empty() {
        return Err("no strings".into());
    }
    Ok(LocalePack {
        code,
        name,
        strings,
    })
}

impl LocaleCatalog {
    /// Read every usable pack in `directory`. A missing directory is an empty catalog (the
    /// built-in English strings remain available).
    pub fn load(directory: impl Into<PathBuf>) -> Self {
        let directory = directory.into();
        let mut packs = BTreeMap::new();
        let mut skipped = Vec::new();
        if let Ok(entries) = fs::read_dir(&directory) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
                    continue;
                }
                if path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.eq_ignore_ascii_case("template.json"))
                {
                    continue;
                }
                match read_pack(&path) {
                    Ok(pack) => {
                        packs.insert(pack.code.to_ascii_lowercase(), pack);
                    }
                    Err(error) => skipped.push(format!("{}: {error}", path.display())),
                }
            }
        }
        Self {
            directory,
            packs,
            skipped,
            active: "en".into(),
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn list(&self) -> Vec<LocaleInfo> {
        self.packs
            .values()
            .map(|pack| LocaleInfo {
                code: pack.code.clone(),
                name: pack.name.clone(),
            })
            .collect()
    }

    pub fn codes(&self) -> Vec<String> {
        let mut codes: BTreeSet<String> =
            self.packs.values().map(|pack| pack.code.clone()).collect();
        codes.insert("en".into());
        codes.into_iter().collect()
    }

    pub fn skipped(&self) -> &[String] {
        &self.skipped
    }

    pub fn active(&self) -> &str {
        &self.active
    }

    /// Select an installed language. Unknown codes are refused; the active language is unchanged.
    pub fn set_active(&mut self, code: &str) -> Result<(), String> {
        if code.eq_ignore_ascii_case("en") {
            self.active = "en".into();
            return Ok(());
        }
        let key = code.to_ascii_lowercase();
        if self.packs.contains_key(&key) {
            self.active = code.to_string();
            Ok(())
        } else {
            Err(format!("language pack {code:?} is not installed"))
        }
    }

    pub fn pack(&self, code: &str) -> Option<&LocalePack> {
        self.packs.get(&code.to_ascii_lowercase())
    }

    /// Look up a key with the documented English fallback. The fallback comes from the `en` pack
    /// when one exists, otherwise from the caller's built-in table.
    pub fn lookup(&self, key: &str, builtin_english: &BTreeMap<String, String>) -> Option<String> {
        if let Some(pack) = self.pack(&self.active) {
            if let Some(value) = pack.strings.get(key) {
                return Some(value.clone());
            }
        }
        if let Some(pack) = self.pack("en") {
            if let Some(value) = pack.strings.get(key) {
                return Some(value.clone());
            }
        }
        builtin_english.get(key).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "xc2-locale-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn lists_valid_packs_and_skips_bad_ones() {
        let dir = temp("list");
        fs::write(
            dir.join("de.json"),
            r#"{"code":"de","name":"Deutsch","strings":{"nav.play":"Spielen","num":7}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("fr.json"),
            r#"{"code":"xx","name":"Wrong","strings":{"a":"b"}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("template.json"),
            r#"{"code":"template","strings":{"a":"b"}}"#,
        )
        .unwrap();
        fs::write(dir.join("empty.json"), r#"{"code":"empty","strings":{}}"#).unwrap();
        let catalog = LocaleCatalog::load(&dir);
        let list = catalog.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].code, "de");
        assert_eq!(list[0].name, "Deutsch");
        assert_eq!(
            catalog.pack("de").unwrap().strings.get("nav.play").unwrap(),
            "Spielen"
        );
        assert!(!catalog.pack("de").unwrap().strings.contains_key("num"));
        // `fr.json` (code/name mismatch) and `empty.json` (no strings) are skipped;
        // `template.json` is ignored by name and is not reported as skipped.
        assert_eq!(catalog.skipped().len(), 2);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn active_language_and_english_fallback_work() {
        let dir = temp("fallback");
        fs::write(
            dir.join("de.json"),
            r#"{"code":"de","name":"Deutsch","strings":{"only.de":"Hallo"}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("en.json"),
            r#"{"code":"en","name":"English","strings":{"only.en":"Hello"}}"#,
        )
        .unwrap();
        let mut catalog = LocaleCatalog::load(&dir);
        let builtin = BTreeMap::from([("builtin".to_string(), "Built".to_string())]);
        catalog.set_active("de").unwrap();
        assert_eq!(catalog.active(), "de");
        assert_eq!(
            catalog.lookup("only.de", &builtin).as_deref(),
            Some("Hallo")
        );
        assert_eq!(
            catalog.lookup("only.en", &builtin).as_deref(),
            Some("Hello")
        );
        assert_eq!(
            catalog.lookup("builtin", &builtin).as_deref(),
            Some("Built")
        );
        assert!(catalog.set_active("xx").is_err());
        assert_eq!(catalog.active(), "de");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn codes_always_include_english() {
        let dir = temp("codes");
        let catalog = LocaleCatalog::load(&dir);
        assert_eq!(catalog.codes(), vec!["en".to_string()]);
        assert!(catalog.list().is_empty());
        let _ = fs::remove_dir_all(dir);
    }
}
