// SPDX-License-Identifier: GPL-3.0-or-later
//! One schema for `build/install-manifest.json` entries.
//!
//! Upstream v0.3.6 writes the completed link as the SHA-256 **string** returned by
//! `link_inputs_hash()` (`xc2_setup.py:1190-1206`, `step_link_package` at 1860-1867). `lift` is a
//! non-empty **object**. The launcher's readiness, resume and setup-complete gate must agree with
//! both writers; an object-only test would reject every real adapter link and disable Play after a
//! successful Setup.
//!
//! `MANIFEST_VERSION` mirrors upstream `MANIFEST_VERSION = 1`; `load_install_manifest()` returns
//! `{}` for a document without it, so the Rust writer must keep the key present.

use std::path::Path;

use serde_json::Value;

/// Manifest schema version understood by the pinned upstream engine (`xc2_setup.py:891`).
pub const MANIFEST_VERSION: u64 = 1;

/// Whether a manifest entry carries real evidence.
///
/// * `link`: SHA-256 hex string written by `write_link_manifest` / `step_link_package`.
/// * `lift`: non-empty object written by the lift step.
///
/// Any other shape, an empty object, an empty/whitespace string, or `null` is not evidence.
pub fn manifest_entry_has_value(entry: &Value) -> bool {
    match entry {
        Value::String(text) => !text.trim().is_empty(),
        Value::Object(map) => !map.is_empty(),
        _ => false,
    }
}

/// Read a manifest document and return whether `key` carries real evidence.
///
/// A missing, unreadable or malformed document is `false`; the caller never guesses.
pub fn manifest_entry_present(manifest_path: &Path, key: &str) -> bool {
    let Ok(bytes) = std::fs::read(manifest_path) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    value.get(key).is_some_and(manifest_entry_has_value)
}

/// The completed link predicate shared by readiness, resume and the setup-complete gate.
pub fn link_present(manifest_path: &Path) -> bool {
    manifest_entry_present(manifest_path, "link")
}

/// Update one manifest key using a unique temporary file and atomic replacement.
/// On Windows, retry if the destination is locked.
pub fn write_manifest_entry_atomic(
    manifest_path: &Path,
    key: &str,
    value: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let store = crate::platform::persistence::JsonStore::new(
        std::sync::Arc::new(crate::platform::fs::SystemHostFs),
        manifest_path,
    );
    if !manifest_path.is_file() {
        store
            .write(&serde_json::json!({"version": MANIFEST_VERSION}))
            .map_err(|error| error.to_string())?;
    }
    store
        .update_object(|object| {
            object.insert(key.to_string(), value);
        })
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "xc2-manifest-{}-{tag}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn link_accepts_the_upstream_sha_string_and_the_lift_object_shape() {
        let root = temp("shapes");
        let path = root.join("install-manifest.json");
        let sha = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        fs::write(&path, format!(r#"{{"link":"{sha}"}}"#)).unwrap();
        assert!(link_present(&path), "upstream writes link as a string");

        fs::write(&path, r#"{"link":{"main":"hash"}}"#).unwrap();
        assert!(link_present(&path), "an object is still valid evidence");

        for empty in [r#"{"link":""}"#, r#"{"link":"   "}"#, r#"{"link":{}}"#] {
            fs::write(&path, empty).unwrap();
            assert!(!link_present(&path), "{empty} is not evidence");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_malformed_or_wrong_shapes_are_not_evidence() {
        let root = temp("missing");
        let path = root.join("install-manifest.json");
        assert!(!link_present(&path));

        fs::write(&path, b"not json").unwrap();
        assert!(!link_present(&path));

        for wrong in [r#"{"link":null}"#, r#"{"link":42}"#, r#"{"link":true}"#] {
            fs::write(&path, wrong).unwrap();
            assert!(!link_present(&path), "{wrong} is not evidence");
        }

        fs::write(&path, r#"{"lift":{"main":"hash"}}"#).unwrap();
        assert!(!link_present(&path), "a lift entry is not a link entry");
        assert!(manifest_entry_present(&path, "lift"));
        let _ = fs::remove_dir_all(&root);
    }
}
