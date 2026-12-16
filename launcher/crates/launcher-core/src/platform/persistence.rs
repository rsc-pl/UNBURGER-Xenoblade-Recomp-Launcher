// SPDX-License-Identifier: GPL-3.0-or-later
//! Windows-compatible Setup persistence: unique temporary files, atomic replacement with bounded
//! retries, advisory per-install locks and unknown-key-preserving JSON updates.
//!
//! The store never uses a fixed `.tmp` name, so two launcher or Setup processes cannot collide.
//! On Windows the parent-directory sync is a no-op and replacement uses the platform retry path.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value};

use super::fs::{HostFs, HostLock};
use super::manifests::{WindowsInstallManifest, NATIVE_WINDOWS_MANIFEST_REL};

#[derive(Debug)]
pub enum PersistError {
    Io(String),
    Locked(PathBuf),
    TimedOut(PathBuf),
    Json(String),
    InvalidManifest(String),
}

impl std::fmt::Display for PersistError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PersistError::Io(message) => f.write_str(message),
            PersistError::Locked(path) => write!(f, "{} is locked", path.display()),
            PersistError::TimedOut(path) => write!(f, "timed out locking {}", path.display()),
            PersistError::Json(message) => f.write_str(message),
            PersistError::InvalidManifest(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for PersistError {}

impl From<super::fs::HostFsError> for PersistError {
    fn from(error: super::fs::HostFsError) -> Self {
        match error {
            super::fs::HostFsError::Locked(path) => PersistError::Locked(path),
            super::fs::HostFsError::TimedOut(path) => PersistError::TimedOut(path),
            other => PersistError::Io(other.to_string()),
        }
    }
}

pub struct JsonStore {
    fs: Arc<dyn HostFs>,
    path: PathBuf,
}

impl JsonStore {
    pub fn new(fs: Arc<dyn HostFs>, path: impl Into<PathBuf>) -> Self {
        Self {
            fs,
            path: path.into(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read(&self) -> Result<Value, PersistError> {
        let bytes = std::fs::read(&self.path).map_err(|error| {
            PersistError::Io(format!("could not read {}: {error}", self.path.display()))
        })?;
        serde_json::from_slice(&bytes).map_err(|error| {
            PersistError::Json(format!("invalid JSON in {}: {error}", self.path.display()))
        })
    }

    pub fn write(&self, value: &Value) -> Result<(), PersistError> {
        let mut text = serde_json::to_string_pretty(value)
            .map_err(|error| PersistError::Json(error.to_string()))?;
        text.push('\n');
        self.fs
            .atomic_write(&self.path, text.as_bytes())
            .map_err(PersistError::from)
    }

    /// Update a JSON object while preserving unknown keys. A non-object document is rejected.
    pub fn update_object<F>(&self, mutate: F) -> Result<Value, PersistError>
    where
        F: FnOnce(&mut Map<String, Value>),
    {
        let mut value = self.read()?;
        let object = value.as_object_mut().ok_or_else(|| {
            PersistError::Json(format!("{} is not a JSON object", self.path.display()))
        })?;
        mutate(object);
        let updated = value.clone();
        self.write(&updated)?;
        Ok(updated)
    }

    pub fn lock(&self, timeout: Duration) -> Result<Box<dyn HostLock>, PersistError> {
        let lock_path = self.path.with_extension("lock");
        self.fs
            .advisory_lock(&lock_path, timeout)
            .map_err(PersistError::from)
    }
}

/// Write the native Windows install manifest atomically to its target-isolated path.
pub fn persist_windows_install_manifest(
    fs: &dyn HostFs,
    install_root: &Path,
    manifest: &WindowsInstallManifest,
) -> Result<PathBuf, PersistError> {
    manifest.validate().map_err(PersistError::InvalidManifest)?;
    let path = install_root.join(NATIVE_WINDOWS_MANIFEST_REL);
    let mut text = serde_json::to_string_pretty(manifest)
        .map_err(|error| PersistError::Json(error.to_string()))?;
    text.push('\n');
    fs.atomic_write(&path, text.as_bytes())?;
    Ok(path)
}

/// Read and validate a native Windows install manifest from an install root.
pub fn read_windows_install_manifest(
    install_root: &Path,
) -> Result<WindowsInstallManifest, PersistError> {
    let path = install_root.join(NATIVE_WINDOWS_MANIFEST_REL);
    let bytes = std::fs::read(&path)
        .map_err(|error| PersistError::Io(format!("could not read {}: {error}", path.display())))?;
    WindowsInstallManifest::parse(&bytes).map_err(PersistError::InvalidManifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::fs::SystemHostFs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "xc2-persist-{}-{tag}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn update_preserves_unknown_keys_and_replaces_atomically() {
        let root = temp_dir("update");
        let path = root.join("build/native-windows/install-manifest.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"version":1,"unknown":{"keep":"me"}}"#).unwrap();
        let store = JsonStore::new(Arc::new(SystemHostFs), &path);
        let updated = store
            .update_object(|object| {
                object.insert("link".into(), Value::String("abc".into()));
            })
            .unwrap();
        assert_eq!(updated["unknown"]["keep"], "me");
        assert_eq!(updated["link"], "abc");
        let on_disk: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(on_disk, updated);
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn store_lock_is_exclusive() {
        let root = temp_dir("lock");
        let path = root.join("state.json");
        let store = JsonStore::new(Arc::new(SystemHostFs), &path);
        let mut lock = store.lock(Duration::from_millis(100)).unwrap();
        assert!(matches!(
            store.lock(Duration::from_millis(30)),
            Err(PersistError::TimedOut(_))
        ));
        lock.release();
        drop(store.lock(Duration::from_millis(100)).unwrap());
        let _ = std::fs::remove_dir_all(root);
    }
}
