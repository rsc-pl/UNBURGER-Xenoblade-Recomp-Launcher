// SPDX-License-Identifier: GPL-3.0-or-later
//! Compile target and installed-runtime description.
//!
//! A *build target* is not an *execution backend*. The guest recompilation is built for
//! `x86_64-windows-gnu` with Zig and can run either through Proton, UMU or Wine, or as native
//! Windows code linked against the per-title runtime DLL. The native Linux runtime is built for
//! `x86_64-unknown-linux-gnu` and executed directly. Keeping the two axes separate is what lets
//! the execution layer grow without touching the setup/build code, and vice versa.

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
    /// Native Windows PE: generated code for `x86_64-windows-gnu` linked with the per-title
    /// MSVC-ABI runtime DLL. The stable target id is `x86_64-pc-windows-native` and matches
    /// `platform::native_windows::TARGET_ID_STR`.
    WindowsNative,
}

impl BuildTarget {
    pub const fn as_str(self) -> &'static str {
        match self {
            BuildTarget::WindowsGnu => "x86_64-pc-windows-gnu",
            BuildTarget::LinuxGnu => "x86_64-unknown-linux-gnu",
            BuildTarget::WindowsNative => "x86_64-pc-windows-native",
        }
    }

    /// Compiler triple for generated code. Only the native Windows target differs from
    /// [`Self::as_str`], because it reuses the windows-gnu code generator with the MSVC-ABI
    /// runtime.
    pub const fn compiler_target(self) -> &'static str {
        match self {
            BuildTarget::WindowsNative => "x86_64-windows-gnu",
            other => other.as_str(),
        }
    }

    pub const fn executable_suffix(self) -> &'static str {
        match self {
            BuildTarget::WindowsGnu | BuildTarget::WindowsNative => ".exe",
            BuildTarget::LinuxGnu => "",
        }
    }

    /// The backend that can execute a finished artifact of this target.
    pub const fn execution_backend(self) -> BackendId {
        match self {
            BuildTarget::WindowsGnu => BackendId::Proton,
            BuildTarget::LinuxGnu => BackendId::NativeLinux,
            BuildTarget::WindowsNative => BackendId::NativeWindows,
        }
    }

    pub const fn is_implemented(self) -> bool {
        // Every target has a backend and an artifact contract: the Windows/Proton path, the
        // native ELF path and the native Windows PE path. The flag describes the codebase, not
        // this host's installed artifacts; the backend capability check still verifies the
        // executable and manifest.
        matches!(
            self,
            BuildTarget::WindowsGnu | BuildTarget::LinuxGnu | BuildTarget::WindowsNative
        )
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
        assert_eq!(
            BuildTarget::WindowsNative.execution_backend(),
            BackendId::NativeWindows
        );
        assert!(BuildTarget::LinuxGnu.is_implemented());
        assert!(BuildTarget::WindowsNative.is_implemented());
    }

    #[test]
    fn the_native_windows_target_keeps_its_stable_id_and_a_separate_compiler_triple() {
        assert_eq!(
            BuildTarget::WindowsNative.as_str(),
            crate::platform::native_windows::TARGET_ID_STR
        );
        assert_eq!(
            BuildTarget::WindowsNative.compiler_target(),
            "x86_64-windows-gnu"
        );
        assert_eq!(BuildTarget::WindowsNative.executable_suffix(), ".exe");
        assert_eq!(
            BuildTarget::LinuxGnu.compiler_target(),
            BuildTarget::LinuxGnu.as_str()
        );
        assert_eq!(
            BuildTarget::WindowsNative.execution_backend().as_str(),
            crate::platform::native_windows::BACKEND_ID_STR
        );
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
