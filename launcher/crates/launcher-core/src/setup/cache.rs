// SPDX-License-Identifier: GPL-3.0-or-later
//! Setup cache policy.
//!
//! The native link adapter from the reference builds into
//! `<install>/build/obj-zig-linux/<cache_key>` so it never reuses objects or PCHs produced by a
//! Windows-hosted attempt. The Python adapter computes the key itself; this module provides the
//! same shape on the Rust side for diagnostics, doctor output and tests, without trying to
//! duplicate the adapter's private inputs (CPU probe, ZIG_FLAGS). The key is built only from
//! explicit inputs, so a caller cannot accidentally get a "cache hit" from an unstated fact.
//!
//! Three rules are encoded here:
//!
//! * the native object cache is keyed by the lift manifest, compiler, upstream version and flags;
//! * a lift is reusable when its manifest entry and all seven module files are present;
//! * the shader cache is extended in place; Setup deletes a translation only when the translator
//!   inputs that produced it changed, when the block's stage cannot be trusted, or when the
//!   player asks for an explicit rebuild.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::native_link::EXPECTED_MODULES;

/// Directory the reference uses for native objects.
pub const NATIVE_OBJECT_PARENT: &str = "obj-zig-linux";

/// One stable cache key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheKey(pub String);

impl CacheKey {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CacheKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Inputs that must not change for a native object directory to be reusable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheInputs<'a> {
    /// Raw bytes of `build/install-manifest.json` (`lift` entry included).
    pub lift_manifest: &'a [u8],
    /// Raw bytes of the native Zig executable.
    pub zig: &'a [u8],
    /// Upstream setup version.
    pub upstream_version: &'a str,
    /// Target and optimisation flags that change code generation.
    pub zig_flags: &'a str,
    /// Install root, so two players' trees never share an object directory.
    pub install_root: &'a Path,
    /// Optional CPU variant.
    pub cpu: Option<&'a str>,
}

/// Deterministic SHA-256 over a length-prefixed encoding. Length prefixes prevent a field
/// boundary from being shifted into the next field.
pub fn cache_key(inputs: &CacheInputs<'_>) -> CacheKey {
    fn field(hasher: &mut Sha256, bytes: &[u8]) {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
    let mut hasher = Sha256::new();
    field(&mut hasher, b"xc2-native-object-cache-v1");
    field(&mut hasher, inputs.lift_manifest);
    field(&mut hasher, inputs.zig);
    field(&mut hasher, inputs.upstream_version.as_bytes());
    field(&mut hasher, inputs.zig_flags.as_bytes());
    field(
        &mut hasher,
        inputs.install_root.to_string_lossy().as_bytes(),
    );
    field(&mut hasher, inputs.cpu.unwrap_or("").as_bytes());
    CacheKey(format!("{:x}", hasher.finalize()))
}

/// Paths produced by a cache plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachePlan {
    pub key: CacheKey,
    pub native_objects: PathBuf,
    pub lift: PathBuf,
    pub shader_cache: PathBuf,
}

impl CachePlan {
    /// `<install>/build/obj-zig-linux/<cache_key>`, the reference's object directory.
    pub fn for_install(install_root: &Path, key: CacheKey) -> Self {
        let build = install_root.join("build");
        Self {
            native_objects: build.join(NATIVE_OBJECT_PARENT).join(&key.0),
            lift: build.join("lift"),
            shader_cache: install_root.join("shader_cache").join("spirv"),
            key,
        }
    }

    /// Create only the directories a step needs. Existing objects are never removed.
    pub fn prepare(&self) -> Result<(), String> {
        fs::create_dir_all(&self.native_objects).map_err(|e| {
            format!(
                "could not create native object cache {}: {e}",
                self.native_objects.display()
            )
        })?;
        fs::create_dir_all(&self.shader_cache).map_err(|e| {
            format!(
                "could not create shader cache {}: {e}",
                self.shader_cache.display()
            )
        })?;
        Ok(())
    }
}

/// A lift is reusable only when the manifest says it completed *and* every module file exists.
/// A stale/partial `build/lift` is not reused, and the orchestrator re-runs the lift step.
pub fn lift_is_reusable(install_root: &Path) -> bool {
    let manifest = install_root.join("build").join("install-manifest.json");
    let Ok(bytes) = fs::read(&manifest) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    let manifest_ok = value
        .get("lift")
        .and_then(|lift| lift.as_object())
        .is_some_and(|lift| !lift.is_empty());
    if !manifest_ok {
        return false;
    }
    let lift = install_root.join("build").join("lift");
    EXPECTED_MODULES.iter().all(|module| {
        lift.join(module)
            .join(format!("module_{module}.cpp"))
            .is_file()
    })
}

/// Shader cache path holder. The struct exists instead of a bare path so a caller cannot
/// "refresh" the directory by deleting it without naming the policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShaderCachePolicy {
    pub root: PathBuf,
}

impl ShaderCachePolicy {
    pub fn for_install(install_root: &Path) -> Self {
        Self {
            root: install_root.join("shader_cache").join("spirv"),
        }
    }

    /// Create the cache if absent. This helper never removes an existing `.spv` or the prefill
    /// pack; the explicit rebuild and the translator-input invalidation live in
    /// `archive_shaders`.
    pub fn prepare(&self) -> Result<(), String> {
        fs::create_dir_all(&self.root)
            .map_err(|e| format!("could not create {}: {e}", self.root.display()))
    }

    /// Number of shader files currently cached. Read-only.
    pub fn entries(&self) -> usize {
        fs::read_dir(&self.root)
            .map(|read| read.flatten().filter(|e| e.path().is_file()).count())
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-cache-{}-{tag}-{}",
                std::process::id(),
                TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn cache_key_is_deterministic_and_input_sensitive() {
        let root = Path::new("/g");
        let a = cache_key(&CacheInputs {
            lift_manifest: b"{\"lift\":{\"main\":\"h\"}}",
            zig: b"\x7fELFzig",
            upstream_version: "0.3.6",
            zig_flags: "-O1",
            install_root: root,
            cpu: Some("baseline"),
        });
        let b = cache_key(&CacheInputs {
            lift_manifest: b"{\"lift\":{\"main\":\"h\"}}",
            zig: b"\x7fELFzig",
            upstream_version: "0.3.6",
            zig_flags: "-O1",
            install_root: root,
            cpu: Some("baseline"),
        });
        assert_eq!(a, b);
        assert_eq!(a.as_str().len(), 64);

        let changed = cache_key(&CacheInputs {
            lift_manifest: b"{\"lift\":{\"main\":\"different\"}}",
            zig: b"\x7fELFzig",
            upstream_version: "0.3.6",
            zig_flags: "-O1",
            install_root: root,
            cpu: Some("baseline"),
        });
        assert_ne!(a, changed);
    }

    #[test]
    fn object_directory_matches_the_reference_layout() {
        let plan = CachePlan::for_install(Path::new("/g"), CacheKey("abc".into()));
        assert_eq!(
            plan.native_objects,
            PathBuf::from("/g/build/obj-zig-linux/abc")
        );
        assert_eq!(plan.lift, PathBuf::from("/g/build/lift"));
        assert_eq!(plan.shader_cache, PathBuf::from("/g/shader_cache/spirv"));
    }

    #[test]
    fn shader_prepare_is_append_only() {
        let root = TempDir::new("shaders");
        let policy = ShaderCachePolicy::for_install(&root.0);
        policy.prepare().unwrap();
        let first = policy.root.join("0001.spv");
        fs::write(&first, b"spirv").unwrap();
        assert_eq!(policy.entries(), 1);
        policy.prepare().unwrap();
        assert_eq!(policy.entries(), 1);
        assert_eq!(fs::read(&first).unwrap(), b"spirv");
    }

    #[test]
    fn lift_reuse_requires_manifest_and_all_modules() {
        let root = TempDir::new("lift");
        assert!(!lift_is_reusable(&root.0));
        for module in EXPECTED_MODULES {
            let dir = root.0.join("build").join("lift").join(module);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("module_{module}.cpp")), b"//").unwrap();
        }
        assert!(!lift_is_reusable(&root.0));
        fs::write(
            root.0.join("build").join("install-manifest.json"),
            b"{\"lift\":{\"main\":\"hash\"}}",
        )
        .unwrap();
        assert!(lift_is_reusable(&root.0));

        fs::remove_file(
            root.0
                .join("build")
                .join("lift")
                .join("rtld")
                .join("module_rtld.cpp"),
        )
        .unwrap();
        assert!(!lift_is_reusable(&root.0));
    }
}
