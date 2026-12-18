// SPDX-License-Identifier: GPL-3.0-or-later
//! Native Windows (PE) execution backend.
//!
//! The native Windows target links `<install>/<title>_boot.exe` against the per-title MSVC-ABI
//! runtime DLL and runs it directly on the Windows host. No Wine, Proton or UMU process is
//! involved. This module is only the [`ExecutionBackend`] wrapper: the layout, capability probe
//! and environment plan live in [`crate::platform::native_windows`], so Play, Setup and the GUI
//! read the same rules.
//!
//! The backend has no compatibility prefix. Its state root is
//! `<install>/work/native-windows/state`, already named by
//! [`StorageLayout::native_windows_package_for`](crate::storage::StorageLayout::native_windows_package_for);
//! `prepare` creates it and nothing else.

use std::fs;

use super::selection::PrefixLayoutState;
use super::{
    BackendError, BackendId, CapabilityReport, ExecutionBackend, LaunchPlan, LaunchRequest,
    LaunchTarget,
};
use crate::platform::native_windows::NativeWindowsBackend as PlatformNativeWindowsBackend;

pub const BACKEND_ID: BackendId = BackendId::NativeWindows;

/// Thin backend over the platform planner, so the GUI and Play never construct a second plan.
pub struct NativeWindowsBackend {
    planner: PlatformNativeWindowsBackend,
}

impl NativeWindowsBackend {
    pub fn new() -> Self {
        Self {
            planner: PlatformNativeWindowsBackend::new(),
        }
    }

    pub fn with_details(details: Vec<String>) -> Self {
        Self {
            planner: PlatformNativeWindowsBackend::with_details(details),
        }
    }
}

impl Default for NativeWindowsBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecutionBackend for NativeWindowsBackend {
    fn id(&self) -> BackendId {
        BACKEND_ID
    }

    fn capability(&self, target: &LaunchTarget) -> CapabilityReport {
        let report = self.planner.capability(target);
        let details = report.details;
        match report.reason {
            Some(reason) => CapabilityReport::unavailable(BACKEND_ID, reason),
            None => CapabilityReport::available(BACKEND_ID, details),
        }
    }

    fn plan(
        &self,
        target: &LaunchTarget,
        request: &LaunchRequest,
    ) -> Result<LaunchPlan, BackendError> {
        let plan = self.planner.plan(target, request)?;
        Ok(LaunchPlan {
            backend: BACKEND_ID,
            program: plan.program,
            args: plan.args,
            cwd: plan.cwd,
            env: plan.env,
            env_remove: plan.env_remove,
            notes: plan.notes,
        })
    }

    fn prepare(&self, target: &LaunchTarget) -> Result<Option<PrefixLayoutState>, BackendError> {
        // No Wine prefix and no registry. The native backend only needs its own state root, so a
        // moved install cannot leave a stale prefix behind.
        fs::create_dir_all(&target.platform_root).map_err(|error| {
            BackendError::Spawn(format!(
                "could not create the native Windows state directory {}: {error}",
                target.platform_root.display()
            ))
        })?;
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{GfxMode, InstallKind, LaunchRequest, LaunchTarget};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "xc2-native-windows-backend-{}-{tag}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn target(root: &Path) -> LaunchTarget {
        LaunchTarget {
            kind: InstallKind::Package,
            executable: root.join("xc2_boot.exe"),
            run_dir: root.to_path_buf(),
            launcher_dir: root.to_path_buf(),
            exefs: root.join("exefs"),
            romfs: root.join("game/romfs-301"),
            save_dir: root.join("save"),
            shader_cache: root.join("shader_cache/spirv"),
            missing_shaders: root.join("work/native-windows/missing"),
            logs_dir: root.join("work/native-windows/logs"),
            nxrt_ini: root.join("nxrt.ini"),
            launch_env: Some(root.join("launch.env")),
            aoc_dir: Some(root.join("game/dlc-301")),
            checkout_script: None,
            platform_root: root.join("work/native-windows/state"),
        }
    }

    #[test]
    fn the_backend_names_its_stable_id() {
        let backend = NativeWindowsBackend::new();
        assert_eq!(backend.id(), BackendId::NativeWindows);
        assert_eq!(backend.id().as_str(), "native-windows");
        assert!(backend.id().is_native());
        assert_eq!(
            backend.id().build_target(),
            crate::runtime::BuildTarget::WindowsNative
        );
    }

    #[test]
    fn a_missing_executable_is_unavailable_and_never_plans() {
        let root = temp("missing");
        let backend = NativeWindowsBackend::new();
        let report = backend.capability(&target(&root));
        assert!(!report.available);
        assert!(report.reason.unwrap().contains("xc2_boot.exe"));
        let error = backend
            .plan(&target(&root), &LaunchRequest::default())
            .unwrap_err();
        assert!(matches!(error, BackendError::Unavailable(_)));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn checkout_mode_is_rejected() {
        let root = temp("checkout");
        let mut t = target(&root);
        t.kind = InstallKind::Checkout;
        let report = NativeWindowsBackend::new().capability(&t);
        assert!(!report.available);
        assert!(report.reason.unwrap().contains("checkout"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn prepare_creates_only_the_native_state_root() {
        let root = temp("prepare");
        let t = target(&root);
        assert!(NativeWindowsBackend::new().prepare(&t).unwrap().is_none());
        assert!(t.platform_root.is_dir());
        assert!(!root.join("compatdata").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn the_gfx_mode_is_part_of_the_request_contract() {
        // Planning is gated by capability, but the request field must stay backend-neutral: the
        // same enum value is passed to the platform planner, which renders `window`/`headless`.
        assert_eq!(GfxMode::Window.as_str(), "window");
        assert_eq!(GfxMode::Headless.as_str(), "headless");
    }
}
