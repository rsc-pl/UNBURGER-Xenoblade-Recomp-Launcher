// SPDX-License-Identifier: GPL-3.0-or-later
//! Update boundary and launcher-release channel.
//!
//! Upstream ships a launcher and an engine together, but this launcher does not replace the
//! installed engine payload at runtime. The rules the boundary encodes:
//!
//! * `upstream/` (or `app/` in a package install) is the installed payload. Setup prepares it
//!   from a pinned package or the player's own files; no update worker rewrites it.
//! * `adapters/` is local, versioned, and records the upstream version it was written against.
//! * The native-link adapter and the parity registry are local and never rewritten.
//! * Shared player data (`game/`, `mods/`, `voice_subtitles/`, `save/`, `nxrt.ini`) is never
//!   touched by a launcher update.
//!
//! [`launcher_release`] replaces only the managed `.AppImage` that contains this launcher: one
//! executable, verified before it is allowed to run, with the previous image kept for rollback.
//! [`github`] reads the official release list and asset digests by default; an explicit JSON index
//! remains available for development. [`checksum`] parses `SHA256SUMS.txt` for the pinned Setup
//! package. The original Windows launcher from an upstream package is skipped and never installed
//! or executed.

use std::path::{Path, PathBuf};

pub mod checksum;
pub mod github;
pub mod launcher_release;

pub use github::{GitHubReleaseSource, GITHUB_RELEASES_API, GITHUB_RELEASES_PAGE};
pub use launcher_release::{
    FileReleaseSource, HttpReleaseSource, ImageVerifier, InstallPlan, LauncherAsset,
    LauncherInstallOutcome, LauncherInstaller, LauncherMode, LauncherPaths, LauncherRelease,
    LauncherReleaseError, LauncherReleaseRunState, LauncherReleaseSession, LauncherReleaseSnapshot,
    LauncherState, ReleaseIndex, ReleaseSource, ReleaseSourceConfig, StructuralVerifier,
    LAUNCHER_VERSION, RELEASE_INDEX_ENV, RELEASE_INDEX_SCHEMA,
};

/// Explicit consent for a mutation. A running game always blocks a launcher replacement, even
/// with consent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpdateConsent {
    granted: bool,
    pub game_running: bool,
}

impl UpdateConsent {
    pub const fn granted() -> Self {
        Self {
            granted: true,
            game_running: false,
        }
    }

    pub const fn denied() -> Self {
        Self {
            granted: false,
            game_running: false,
        }
    }

    pub const fn during_game() -> Self {
        Self {
            granted: true,
            game_running: true,
        }
    }

    pub const fn is_granted(self) -> bool {
        self.granted
    }
}

impl Default for UpdateConsent {
    fn default() -> Self {
        Self::denied()
    }
}

/// Parse exactly three or four complete ASCII-digit components into a numeric tuple. Three
/// components are an older release and use revision zero. A single optional `v`/`V` prefix is
/// accepted for compatible tag values. Suffixes, extra components, empty or non-digit components,
/// separators, surrounding whitespace and values that do not fit `u64` are rejected.
pub fn parse_version(text: &str) -> Option<(u64, u64, u64, u64)> {
    let text = text
        .strip_prefix('v')
        .or_else(|| text.strip_prefix('V'))
        .unwrap_or(text);
    if text.is_empty() || text != text.trim() {
        return None;
    }
    let mut parts = text.split('.');
    let first = parse_version_component(parts.next()?)?;
    let second = parse_version_component(parts.next()?)?;
    let third = parse_version_component(parts.next()?)?;
    let fourth = match parts.next() {
        Some(part) => parse_version_component(part)?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((first, second, third, fourth))
}

fn parse_version_component(component: &str) -> Option<u64> {
    if component.is_empty() || !component.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    component.parse().ok()
}

/// True when `candidate` is newer than `current` (both tags or versions).
pub fn is_newer(current: &str, candidate: &str) -> bool {
    match (parse_version(current), parse_version(candidate)) {
        (Some(current), Some(candidate)) => candidate > current,
        _ => false,
    }
}

/// Which upstream shape the installed payload came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayloadSource {
    /// A source checkout (the developer path).
    Checkout,
    /// A release zip (`app/` payload plus runtime).
    Package,
}

/// Directories with different ownership rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateLayout {
    pub install_root: PathBuf,
    /// Which upstream shape the payload has: a package install keeps it under `app/`, a source
    /// checkout under `upstream/`.
    pub source: PayloadSource,
    /// The installed upstream payload. Setup writes it only when it is missing or incomplete.
    pub upstream: PathBuf,
    /// Local adapters (native-link script, compatibility shims).
    pub adapters: PathBuf,
    /// Parity registry and evidence.
    pub authority: PathBuf,
    /// Shared player data; never rewritten by a launcher update.
    pub shared: Vec<PathBuf>,
}

impl UpdateLayout {
    pub fn new(install_root: impl Into<PathBuf>, source: PayloadSource) -> Self {
        let root: PathBuf = install_root.into();
        let upstream = match source {
            PayloadSource::Checkout => root.join("upstream"),
            PayloadSource::Package => root.join("app"),
        };
        Self {
            source,
            upstream,
            adapters: root.join("adapters"),
            authority: root.join("authority"),
            shared: vec![
                root.join("game"),
                root.join("exefs"),
                root.join("romfs"),
                root.join("mods"),
                root.join("voice_subtitles"),
                root.join("save"),
                root.join("nxrt.ini"),
                root.join("launch.env"),
            ],
            install_root: root,
        }
    }

    /// True when a launcher update may replace this path. Anything under the shared roots or under
    /// `adapters/` is protected.
    pub fn replaceable(&self, path: &Path) -> bool {
        path.starts_with(&self.upstream)
            && !self.shared.iter().any(|s| path.starts_with(s))
            && !path.starts_with(&self.adapters)
            && !path.starts_with(&self.authority)
    }
}

/// One patch stacked on top of another. The native host uses a second patch (`python-resolve.patch`)
/// on top of the link patch, so its `base_sha256` is the *link result*, not the upstream engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterPatchPin {
    /// Patch file name relative to the adapter directory.
    pub diff: PathBuf,
    /// SHA-256 of the exact input the patch applies to.
    pub base_sha256: Option<String>,
    /// SHA-256 of the patch/diff artifact.
    pub diff_sha256: Option<String>,
    /// SHA-256 of the patched working copy after this patch.
    pub result_sha256: Option<String>,
}

impl AdapterPatchPin {
    /// True when every pinned hash is present and matches its expected value.
    pub fn hashes_match(&self, base: &str, diff: &str, result: &str) -> bool {
        self.base_sha256.as_deref() == Some(base)
            && self.diff_sha256.as_deref() == Some(diff)
            && self.result_sha256.as_deref() == Some(result)
    }
}

/// Version pin for a local adapter. A mismatch is a warning, never an automatic rewrite.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterPin {
    /// Stable adapter name, e.g. `native-linux-setup`.
    pub name: String,
    /// Upstream version the adapter was verified against, e.g. `0.3.6`.
    pub upstream_version: String,
    /// Adapter's own interface version.
    pub adapter_version: u32,
    /// Entry point relative to the adapters root.
    pub entry: PathBuf,
    /// SHA-256 of the upstream engine the first patch was written against. A different installed
    /// engine means the adapter must be rebased before it is used.
    pub base_sha256: Option<String>,
    /// SHA-256 of the first patch/diff artifact (the native link).
    pub diff_sha256: Option<String>,
    /// SHA-256 of the working copy after the first patch.
    pub result_sha256: Option<String>,
    /// Optional second patch stacked on top of the first result (native Python resolution).
    pub python_patch: Option<AdapterPatchPin>,
    /// Optional third patch stacked on top of the Python result (native host: symlink junctions,
    /// Linux log redaction, effective package tools).
    pub host_patch: Option<AdapterPatchPin>,
}

impl AdapterPin {
    /// True when every pinned hash is present and matches its expected value.
    pub fn hashes_match(&self, base: &str, diff: &str, result: &str) -> bool {
        self.base_sha256.as_deref() == Some(base)
            && self.diff_sha256.as_deref() == Some(diff)
            && self.result_sha256.as_deref() == Some(result)
    }

    /// True when the second stacked patch exists and its hashes match.
    pub fn python_patch_hashes_match(&self, base: &str, diff: &str, result: &str) -> bool {
        self.python_patch
            .as_ref()
            .is_some_and(|patch| patch.hashes_match(base, diff, result))
    }

    /// True when the third stacked patch exists and its hashes match.
    pub fn host_patch_hashes_match(&self, base: &str, diff: &str, result: &str) -> bool {
        self.host_patch
            .as_ref()
            .is_some_and(|patch| patch.hashes_match(base, diff, result))
    }
}

impl AdapterPin {
    pub fn matches(&self, upstream_version: &str) -> bool {
        self.upstream_version == upstream_version
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_data_and_adapters_are_not_replaceable() {
        let u = UpdateLayout::new("/g", PayloadSource::Checkout);
        assert!(u.replaceable(Path::new("/g/upstream/tools/setup/xc2_setup.py")));
        assert!(!u.replaceable(Path::new("/g/mods/x/mod.json")));
        assert!(!u.replaceable(Path::new("/g/adapters/native-linux/xc2_setup.py")));
        assert!(!u.replaceable(&u.authority.join("upstream_features.json")));
    }

    #[test]
    fn package_upstream_is_app() {
        let u = UpdateLayout::new("/g", PayloadSource::Package);
        assert_eq!(u.upstream, PathBuf::from("/g/app"));
        assert!(u.replaceable(Path::new("/g/app/engine/xc2_setup.py")));
    }

    #[test]
    fn adapter_pin_is_version_checked() {
        let p = AdapterPin {
            name: "native-linux-setup".into(),
            upstream_version: "0.3.6".into(),
            adapter_version: 1,
            entry: "native-linux/xc2_setup.py".into(),
            base_sha256: Some("a".into()),
            diff_sha256: Some("b".into()),
            result_sha256: Some("c".into()),
            python_patch: None,
            host_patch: None,
        };
        assert!(p.matches("0.3.6"));
        assert!(!p.matches("0.3.7"));
        assert!(p.hashes_match("a", "b", "c"));
        assert!(!p.hashes_match("a", "b", "d"));
    }

    #[test]
    fn launcher_versions_compare_numeric_four_components() {
        assert_eq!(parse_version("0.4.0.1"), Some((0, 4, 0, 1)));
        assert_eq!(parse_version("v0.3.6"), Some((0, 3, 6, 0)));
        assert_eq!(parse_version("V0.3.6"), Some((0, 3, 6, 0)));
        assert!(is_newer("0.4.0.1", "0.4.0.2"));
        assert!(is_newer("0.4.0.2", "0.4.0.10"));
        assert!(is_newer("0.4.0.99", "0.4.1.0"));
        assert!(is_newer("0.3.6", "0.4.0.1"));
        assert!(!is_newer("0.4.0.1", "0.4.0.1"));
        assert!(!is_newer("0.4.0.2", "0.4.0.1"));
        assert!(!is_newer("nightly", "0.4.0.2"));

        for invalid in [
            "",
            " ",
            "0.4.0.2 ",
            " 0.4.0.2",
            "0.4.0.2junk",
            "0.4.bad.2",
            "0.4.0.2.3",
            "0.4.0.2/invalid",
            "0.4..2",
            "0.4.0.",
            "v",
            "vv0.4.0.1",
            "0.4.0.18446744073709551616",
        ] {
            assert_eq!(parse_version(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn the_product_version_tracks_the_pinned_upstream_triplet() {
        let version = crate::version::LAUNCHER_PRODUCT_VERSION;
        let components: Vec<&str> = version.split('.').collect();
        assert_eq!(components.len(), 4, "product version needs four components");
        assert!(
            components
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())),
            "product version components must be ASCII digits"
        );
        let parsed = parse_version(version).expect("the product version must parse");
        assert_ne!(parsed.3, 0, "launcher revision must be nonzero");
        let upstream =
            parse_version(crate::setup::native_link::CURRENT_NATIVE_LINK_UPSTREAM_VERSION)
                .expect("the pinned upstream version must parse");
        assert_eq!(
            (parsed.0, parsed.1, parsed.2),
            (upstream.0, upstream.1, upstream.2),
            "product version must track the pinned upstream triplet"
        );
        assert_eq!(LAUNCHER_VERSION, version);
    }
}
