// SPDX-License-Identifier: GPL-3.0-or-later
//! The shared native runtime build tree.
//!
//! Both title adapters link the same production archives (`libnxrt_gfx.a`, `libnxrt.a` and the
//! pinned dependency libraries). The shell build scripts and this module must resolve that
//! directory identically, or the launcher records an identity for archives the link did not use.
//!
//! Resolution order:
//!
//! 1. `NXRT_GFX_BUILD` when set: the documented developer override.
//! 2. `$XDG_CACHE_HOME/xenoblade-launcher/runtime-build`, or
//!    `$HOME/.cache/xenoblade-launcher/runtime-build`.
//!
//! The default lives outside the source tree and outside the package, so a read-only AppImage can
//! still prepare and reuse it. The preparation script uses the same order.

use std::path::PathBuf;

/// The per-user managed build directory, without consulting the override.
pub fn managed_runtime_build_dir() -> Option<PathBuf> {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".cache"))
        })?;
    Some(cache.join("xenoblade-launcher").join("runtime-build"))
}

/// The effective runtime build directory shared by Setup, the build scripts and the identities.
pub fn runtime_build_dir() -> Option<PathBuf> {
    std::env::var_os("NXRT_GFX_BUILD")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(managed_runtime_build_dir)
}

/// The environment pair that pins a child build script to [`runtime_build_dir`].
pub fn runtime_build_env() -> Option<(String, String)> {
    runtime_build_dir().map(|path| {
        (
            "NXRT_GFX_BUILD".to_string(),
            path.to_string_lossy().into_owned(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_directory_is_outside_the_source_tree() {
        let path = managed_runtime_build_dir().expect("a home or cache directory");
        assert!(path.ends_with("xenoblade-launcher/runtime-build"));
        assert!(!path.starts_with(env!("CARGO_MANIFEST_DIR")));
    }
}
