// SPDX-License-Identifier: GPL-3.0-or-later
//! Provider manifest stored inside the upstream `build/install-manifest.json`.
//!
//! Upstream treats that file as a dictionary and preserves unknown keys, so the provider facts
//! live under one `unburger` key. Build state (`lift`, `link`, `shaders`) stays authoritative in
//! the same document; the provider records a *reference* to it rather than maintaining a second
//! copy. Patch state remains authoritative in `build/exefs-patched/m3_state.json`.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::profile::{REPO_URL, REQUIRED_LANGUAGE, TARGET_BUILD_ID_40, TARGET_GAME_VERSION};
use crate::update::UpdatePolicy;

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpsRecord {
    pub file_name: String,
    pub build_id: String,
    pub sha256: String,
    pub records: usize,
    pub bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExefsRecord {
    pub vanilla_sha256: String,
    pub patched_sha256: String,
    pub patched_state: String,
    pub modules: Vec<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum LinkState {
    /// No linked executable was invalidated (translation-only or disabled).
    NotRequired,
    /// Modules changed; lift/link must run before Play.
    Pending,
    /// The upstream build manifest records a link for the current patched inputs.
    Complete,
    /// No build has been observed yet.
    Unknown,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CompileState {
    /// The IPS/romfs payload changed without changing the patched ExeFS (translation-only update).
    NotRequired,
    /// Modules changed; lift/link must run before Play.
    Pending,
    /// Upstream `install-manifest.json` records a lift/link for the current patched inputs.
    Complete,
    /// No build has been observed yet.
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstalledUnburger {
    pub version: String,
    pub release_tag: String,
    pub asset_name: String,
    pub asset_url: String,
    pub source: String,
    pub archive_sha256: String,
    pub archive_bytes: u64,
    pub payload_sha256: String,
    pub romfs_sha256: String,
    pub ips: Vec<IpsRecord>,
    pub target_build_id: String,
    pub game_version: String,
    pub mod_name: String,
    pub enabled: bool,
    pub required_language: String,
    pub installed_at: String,
    pub patched_exefs: Option<ExefsRecord>,
    pub compile_state: CompileState,
    pub link_state: LinkState,
    pub compile_source: String,
    /// How this installation follows the repository. Legacy manifests omit it and the provider
    /// infers the policy from `source`.
    #[serde(default)]
    pub update_policy: UpdatePolicy,
}

impl InstalledUnburger {
    /// The policy to apply when a newer release is discovered. A legacy `github-release` record
    /// follows the newest compatible release; anything explicitly local stays local.
    pub fn effective_update_policy(&self) -> UpdatePolicy {
        match &self.update_policy {
            UpdatePolicy::Unknown => {
                if self.source.contains("local") || self.source.contains("rollback") {
                    UpdatePolicy::LocalArchive
                } else {
                    UpdatePolicy::LatestCompatible
                }
            }
            policy => policy.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LanguageRecord {
    pub required: String,
    pub previous: Option<String>,
    pub changed_by_unburger: bool,
    pub current: Option<String>,
}

impl Default for LanguageRecord {
    fn default() -> Self {
        Self {
            required: REQUIRED_LANGUAGE.into(),
            previous: None,
            changed_by_unburger: false,
            current: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceRecord {
    pub code: String,
    pub version: String,
    pub asset_name: String,
    pub asset_url: String,
    pub archive_sha256: String,
    pub json_sha256: String,
    pub enabled: bool,
    pub installed_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnburgerManifest {
    pub schema: u32,
    pub provider: String,
    pub repo_url: String,
    pub target_game_version: String,
    pub target_build_id: String,
    pub installed: Option<InstalledUnburger>,
    pub language: LanguageRecord,
    pub voice: Option<VoiceRecord>,
    /// Previous installation retained for rollback. Never a second authoritative state.
    pub previous: Option<InstalledUnburger>,
}

impl Default for UnburgerManifest {
    fn default() -> Self {
        Self {
            schema: SCHEMA_VERSION,
            provider: crate::profile::REPO.into(),
            repo_url: REPO_URL.into(),
            target_game_version: TARGET_GAME_VERSION.into(),
            target_build_id: TARGET_BUILD_ID_40.into(),
            installed: None,
            language: LanguageRecord::default(),
            voice: None,
            previous: None,
        }
    }
}

impl UnburgerManifest {
    pub fn installed(&self) -> Option<&InstalledUnburger> {
        self.installed.as_ref()
    }

    pub fn is_installed(&self) -> bool {
        self.installed.is_some()
    }
}

fn read_doc(path: &Path) -> serde_json::Value {
    fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({ "version": 1 }))
}

pub fn read_unburger(path: &Path) -> UnburgerManifest {
    let doc = read_doc(path);
    doc.get("unburger")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

/// Write only the `unburger` key, preserving every upstream key (`version`, `lift`, `link`,
/// `shaders`, ...). The file is replaced atomically.
pub fn write_unburger(path: &Path, manifest: &UnburgerManifest) -> Result<(), String> {
    let mut doc = read_doc(path);
    let obj = doc
        .as_object_mut()
        .ok_or_else(|| "install-manifest.json is not a JSON object".to_string())?;
    obj.entry("version").or_insert_with(|| serde_json::json!(1));
    obj.insert(
        "unburger".into(),
        serde_json::to_value(manifest).map_err(|e| e.to_string())?,
    );
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("unburger.tmp");
    fs::write(
        &tmp,
        serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())? + "\n",
    )
    .map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "ub-manifest-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&d).unwrap();
        d.join("install-manifest.json")
    }

    fn sample() -> UnburgerManifest {
        UnburgerManifest {
            installed: Some(InstalledUnburger {
                version: "V0.9.4".into(),
                release_tag: "V0.9.4".into(),
                asset_name: "Xenoblade-2-Unburger-Switch2-0-9-4.zip".into(),
                asset_url: "https://example.invalid/x.zip".into(),
                source: "github-release".into(),
                archive_sha256: "a".into(),
                archive_bytes: 1,
                payload_sha256: "b".into(),
                romfs_sha256: "c".into(),
                ips: vec![],
                target_build_id: TARGET_BUILD_ID_40.into(),
                game_version: TARGET_GAME_VERSION.into(),
                mod_name: "UNBURGER".into(),
                enabled: true,
                required_language: REQUIRED_LANGUAGE.into(),
                installed_at: "now".into(),
                patched_exefs: None,
                compile_state: CompileState::Pending,
                link_state: LinkState::Pending,
                compile_source: "build/install-manifest.json".into(),
                update_policy: UpdatePolicy::LatestCompatible,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn writes_under_one_key_and_preserves_upstream_build_state() {
        let p = temp();
        fs::write(
            &p,
            r#"{"version":1,"lift":{"modules":{"main":"abc"}},"link":{"sha":"def"},"runtime_dlls":["xc2_rt.dll"]}"#,
        )
        .unwrap();
        write_unburger(&p, &sample()).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(doc["version"], 1);
        assert_eq!(doc["lift"]["modules"]["main"], "abc");
        assert_eq!(doc["link"]["sha"], "def");
        assert_eq!(doc["unburger"]["installed"]["version"], "V0.9.4");
        assert_eq!(read_unburger(&p).installed.unwrap().mod_name, "UNBURGER");
    }

    #[test]
    fn missing_manifest_is_created_with_a_schema() {
        let p = temp();
        write_unburger(&p, &sample()).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(doc["version"], 1);
        assert_eq!(doc["unburger"]["schema"], SCHEMA_VERSION);
    }
}
