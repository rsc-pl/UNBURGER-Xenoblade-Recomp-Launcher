// SPDX-License-Identifier: GPL-3.0-or-later
//! Compile target and installed-runtime description.
//!
//! A *build target* is not an *execution backend*. v0.3.6 builds the guest recompilation for
//! `x86_64-windows-gnu` with Zig and runs the resulting PE through Proton, UMU or Wine. A future
//! native Linux runtime would be built for `x86_64-unknown-linux-gnu` and executed directly.
//! Keeping the two axes separate is what lets the execution layer grow without touching the
//! setup/build code, and vice versa.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::backend::BackendId;

/// The architecture/OS the guest recompilation is compiled for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BuildTarget {
    /// `x86_64-windows-gnu`, produced by the Zig toolchain shipped in a package.
    WindowsGnu,
    /// `x86_64-unknown-linux-gnu`; reserved for the future ELF runtime.
    LinuxGnu,
}

impl BuildTarget {
    pub const fn as_str(self) -> &'static str {
        match self {
            BuildTarget::WindowsGnu => "x86_64-pc-windows-gnu",
            BuildTarget::LinuxGnu => "x86_64-unknown-linux-gnu",
        }
    }

    pub const fn executable_suffix(self) -> &'static str {
        match self {
            BuildTarget::WindowsGnu => ".exe",
            BuildTarget::LinuxGnu => "",
        }
    }

    /// The backend that can execute a finished artifact of this target.
    pub const fn execution_backend(self) -> BackendId {
        match self {
            BuildTarget::WindowsGnu => BackendId::Proton,
            BuildTarget::LinuxGnu => BackendId::NativeLinux,
        }
    }

    pub const fn is_implemented(self) -> bool {
        // Both targets are implemented: the Windows/Proton path and the native ELF path. The flag
        // describes the codebase, not this host's installed artifacts; the
        // backend capability check still verifies the executable and manifest.
        matches!(self, BuildTarget::WindowsGnu | BuildTarget::LinuxGnu)
    }
}

impl fmt::Display for BuildTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A runtime payload that setup produced or that a release package shipped.
///
/// `root` is the directory holding the executable and the runtime library. For a package this
/// is the install root (the Windows loader only finds `xc2_rt.dll` next to the exe); for an
/// isolated layout it is the backend/target artifact directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeInstall {
    pub backend: BackendId,
    pub target: BuildTarget,
    pub root: PathBuf,
    pub executable: PathBuf,
    pub manifest: PathBuf,
}

impl RuntimeInstall {
    pub fn new(
        backend: BackendId,
        target: BuildTarget,
        root: impl Into<PathBuf>,
        executable: impl Into<PathBuf>,
        manifest: impl Into<PathBuf>,
    ) -> Self {
        Self {
            backend,
            target,
            root: root.into(),
            executable: executable.into(),
            manifest: manifest.into(),
        }
    }

    /// True when `backend` is allowed to execute this payload.
    ///
    /// This is a static target check, not a file check. The backend's own capability method
    /// still verifies that the executable exists and that its runtime is installed.
    pub fn usable_by(&self, backend: BackendId) -> bool {
        self.target.execution_backend() == backend && self.backend == backend
    }

    pub fn executable_name(&self) -> &Path {
        &self.executable
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_name_their_own_backend() {
        assert_eq!(
            BuildTarget::WindowsGnu.execution_backend(),
            BackendId::Proton
        );
        assert_eq!(
            BuildTarget::LinuxGnu.execution_backend(),
            BackendId::NativeLinux
        );
        assert!(BuildTarget::LinuxGnu.is_implemented());
    }

    #[test]
    fn a_windows_runtime_is_not_usable_by_the_native_backend() {
        let r = RuntimeInstall::new(
            BackendId::Proton,
            BuildTarget::WindowsGnu,
            "/install",
            "/install/xc2_boot.exe",
            "/install/build/install-manifest.json",
        );
        assert!(r.usable_by(BackendId::Proton));
        assert!(!r.usable_by(BackendId::NativeLinux));
    }
}
