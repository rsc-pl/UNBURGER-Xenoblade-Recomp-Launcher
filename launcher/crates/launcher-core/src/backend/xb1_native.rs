// SPDX-License-Identifier: GPL-3.0-or-later
//! XB1 DE native (ELF) execution backend.
//!
//! XB1 shares the native runtime with XB2 and XB3, but its boot contract differs in ways that make
//! [`super::native_linux::NativeLinuxBackend`] wrong:
//!
//! * the executable is `xc1_boot`, not `xc2_boot`;
//! * the boot takes an absolute `--exefs build/exefs-patched` and runs from the install root;
//! * RomFS comes from the player's own `romfs_source()` (a `nup_dump/romfs` folder or the
//!   imported root link), not the XB2 `game/romfs-301` junction;
//! * there is no `.ard` shader archive and no archived prefill command.
//!
//! [`crate::setup::xb1::boot_plan`] already encodes that contract; this backend only adapts it to
//! the [`ExecutionBackend`] trait so Play and diagnostics keep a single process-construction path.

use std::collections::BTreeMap;

use super::{
    BackendError, BackendId, CapabilityReport, ExecutionBackend, GfxMode, InstallKind, LaunchPlan,
    LaunchRequest, LaunchTarget,
};
use crate::setup::xb1::{self, Xb1Gfx};

pub const BACKEND_ID: BackendId = BackendId::NativeLinux;

/// The native XB1 backend. Stateless; every fact is read from the target/install root.
#[derive(Clone, Copy, Debug, Default)]
pub struct Xb1NativeBackend;

impl Xb1NativeBackend {
    pub fn new() -> Self {
        Self
    }

    fn capability_error(&self, target: &LaunchTarget) -> Option<String> {
        if target.kind != InstallKind::Package {
            return Some(
                "the native XB1 target is a package install; checkout mode is not supported".into(),
            );
        }
        if !target.executable.is_file() {
            return Some(format!(
                "native xc1_boot was not found at {}; run the native Setup/link step first",
                target.executable.display()
            ));
        }
        if !crate::setup::native_link::is_elf(&target.executable) {
            return Some(format!(
                "{} is not a native Linux ELF executable (magic 0x7fELF)",
                target.executable.display()
            ));
        }
        if !xb1::xb1_native_ready(&target.run_dir) {
            return Some(format!(
                "{} has no completed native link for xc1_boot; run the native Setup/link step first",
                target
                    .run_dir
                    .join(xb1::XB1_NATIVE_MANIFEST_REL)
                    .display()
            ));
        }
        None
    }
}

impl ExecutionBackend for Xb1NativeBackend {
    fn id(&self) -> BackendId {
        BACKEND_ID
    }

    fn capability(&self, target: &LaunchTarget) -> CapabilityReport {
        match self.capability_error(target) {
            Some(reason) => CapabilityReport::unavailable(BACKEND_ID, reason),
            None => CapabilityReport::available(
                BACKEND_ID,
                vec![
                    format!("native ELF: {}", target.executable.display()),
                    format!(
                        "manifest: {}",
                        target.run_dir.join(xb1::XB1_NATIVE_MANIFEST_REL).display()
                    ),
                ],
            ),
        }
    }

    fn plan(
        &self,
        target: &LaunchTarget,
        request: &LaunchRequest,
    ) -> Result<LaunchPlan, BackendError> {
        if let Some(reason) = self.capability_error(target) {
            return Err(BackendError::Unavailable(reason));
        }
        let stamp = request.session_stamp.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0)
        });
        let gfx = match request.gfx {
            GfxMode::Window => Xb1Gfx::Window,
            GfxMode::Headless => Xb1Gfx::Headless,
        };
        let plan = xb1::boot_plan(&target.run_dir, gfx, stamp);
        if !plan.missing.is_empty() {
            return Err(BackendError::Unavailable(format!(
                "the XB1 installation is not ready to boot: {}",
                plan.missing.join("; ")
            )));
        }

        let mut env: BTreeMap<String, String> = plan.env.into_iter().collect();
        // The session log always lives under the install's own log folder so diagnostics can find
        // it; the planner's timestamped name is only the default.
        env.insert(
            "NXRT_LOG".into(),
            target
                .logs_dir
                .join(format!("play-{stamp}.log"))
                .to_string_lossy()
                .into_owned(),
        );
        if request.safe_mode {
            // A non-existent path overrides `[fs] mods` without editing `nxrt.ini`.
            env.insert("NXRT_FS_MODS".into(), "__safe_mode_no_mods__".into());
        }
        // XB1's present interval is part of the title facts (`game::Info::present_interval_hz`
        // is 60, the Switch 2 Edition's own rate), so the launch plan injects no second value;
        // a player's ini or environment key remains the only override above it.
        for (key, value) in request.launch_env.clone() {
            env.insert(key, value);
        }
        for (key, value) in request.extra_env.clone() {
            env.insert(key, value);
        }
        // A stale Proton/Wine switch must never reach a native process.
        env.retain(|key, _| !super::native_linux::is_proton_only_variable(key));
        env.remove("XC2_SHADER_HARNESS");

        let mut args = plan.args;
        // The planner already wrote the log path into `--log`; keep it in sync with `NXRT_LOG`.
        if let Some(index) = args.iter().position(|arg| arg == "--log") {
            if index + 1 < args.len() {
                args[index + 1] = env["NXRT_LOG"].clone();
            }
        }

        let mut notes = plan.notes;
        notes.push(format!("program: {}", plan.program.display()));
        notes.push(format!("args: {}", args.join(" ")));
        notes.push(format!("cwd: {}", plan.cwd.display()));
        for (key, value) in &env {
            notes.push(format!("env: {key}={value}"));
        }

        Ok(LaunchPlan {
            backend: BACKEND_ID,
            program: plan.program.to_string_lossy().into_owned(),
            args,
            cwd: plan.cwd,
            env,
            env_remove: Vec::new(),
            notes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    fn temp_root(name: &str) -> std::path::PathBuf {
        let root = std::path::PathBuf::from(format!(
            "/tmp/xc1-native-plan-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        root
    }

    /// The smallest install the planner accepts: every module, the patched ExeFS, an ELF
    /// `xc1_boot` and a manifest with a `link` entry.
    fn ready_install(root: &Path) {
        let modules = [
            "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
        ];
        fs::create_dir_all(root.join("exefs")).unwrap();
        fs::create_dir_all(root.join("romfs")).unwrap();
        fs::write(root.join("romfs").join("monolib"), b"romfs").unwrap();
        let patched = root.join("build").join("exefs-patched");
        fs::create_dir_all(&patched).unwrap();
        for module in modules {
            fs::write(root.join("exefs").join(module), b"exefs").unwrap();
            fs::write(patched.join(module), b"patched").unwrap();
        }
        fs::write(patched.join("m3_state.json"), b"{\"active\":true}").unwrap();
        let boot = b"\x7fELF\x02\x01\x01\x00native";
        fs::write(root.join("xc1_boot"), boot).unwrap();
        fs::create_dir_all(root.join("build/native")).unwrap();
        let sha = crate::setup::native_artifacts::sha256_of_file(&root.join("xc1_boot"));
        fs::write(
            root.join(xb1::XB1_NATIVE_MANIFEST_REL),
            format!(
                r#"{{"version":1,"target":"xc1de","lift":{{"main":"done"}},"link":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","artifact":{{"size":{},"sha256":"{sha}"}}}}"#,
                boot.len()
            ),
        )
        .unwrap();
    }

    fn plan(root: &Path, request: LaunchRequest) -> LaunchPlan {
        let layout =
            crate::storage::StorageLayout::native_package_for(crate::game::GameKind::Xc1, root);
        let target = layout.launch_target(InstallKind::Package);
        Xb1NativeBackend::new()
            .plan(&target, &request)
            .expect("a ready install must plan")
    }

    #[test]
    fn a_missing_manifest_makes_the_backend_unavailable() {
        let root = temp_root("no-manifest");
        ready_install(&root);
        fs::remove_file(root.join(xb1::XB1_NATIVE_MANIFEST_REL)).unwrap();
        let layout =
            crate::storage::StorageLayout::native_package_for(crate::game::GameKind::Xc1, &root);
        let target = layout.launch_target(InstallKind::Package);
        let capability = Xb1NativeBackend::new().capability(&target);
        assert!(!capability.available, "{capability:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_plan_boots_the_patched_exefs_without_any_proton_switch() {
        let root = temp_root("plan");
        ready_install(&root);
        let plan = plan(
            &root,
            LaunchRequest {
                session_stamp: Some(7),
                ..LaunchRequest::default()
            },
        );
        assert_eq!(
            plan.program,
            root.join("xc1_boot").to_string_lossy(),
            "the plan must run the launcher-built xc1_boot"
        );
        assert!(plan.args.iter().any(|arg| arg == "--exefs"));
        assert!(plan
            .args
            .iter()
            .any(|arg| arg == &root.join("build/exefs-patched").to_string_lossy()));
        assert_eq!(
            plan.env.get("NXRT_FS_ROMFS").map(String::as_str),
            Some(root.join("romfs").to_string_lossy().as_ref())
        );
        assert_eq!(
            plan.env.get("NXRT_FS_SAVE_DIR").map(String::as_str),
            Some(root.join("save").to_string_lossy().as_ref()),
            "an XB1 install keeps its saves under its own root"
        );
        assert_eq!(
            plan.env.get("NXRT_SYSTEM_LANGUAGE").map(String::as_str),
            Some("Japanese")
        );
        assert_eq!(
            plan.env.get("NXRT_NVN_FRONT_FACE_MODE").map(String::as_str),
            Some("2"),
            "the XB1 plan must pin the no-flip front face"
        );
        // controls.ini is relative to the run folder, so the cwd keeps each title's bindings
        // under its own installation.
        assert_eq!(plan.cwd, root);
        assert!(
            !plan
                .env
                .keys()
                .any(|key| key.contains("PROTON") || key.contains("WINE")),
            "a native launch must not inherit a Proton/Wine switch: {:?}",
            plan.env
        );
        assert!(!plan.env.contains_key("NXRT_NVN_PRESENT_INTERVAL_HZ"));
        assert!(
            !plan.env.contains_key("NXRT_XC2_FPS"),
            "the XB1 launch must not inherit the XC2/XB3 frame-rate mapping: {:?}",
            plan.env
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn safe_mode_overrides_the_mods_path_and_an_explicit_override_still_wins() {
        let root = temp_root("safe-mode");
        ready_install(&root);
        let mut extra_env = BTreeMap::new();
        extra_env.insert("WINEPREFIX".to_string(), "/nope".to_string());
        let safe = plan(
            &root,
            LaunchRequest {
                safe_mode: true,
                extra_env,
                session_stamp: Some(7),
                ..LaunchRequest::default()
            },
        );
        assert_eq!(
            safe.env.get("NXRT_FS_MODS").map(String::as_str),
            Some("__safe_mode_no_mods__")
        );
        assert!(!safe.env.contains_key("WINEPREFIX"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn headless_uses_the_headless_gfx_argument() {
        let root = temp_root("headless");
        ready_install(&root);
        let plan = plan(
            &root,
            LaunchRequest {
                gfx: GfxMode::Headless,
                session_stamp: Some(7),
                ..LaunchRequest::default()
            },
        );
        let gfx_arg = plan
            .args
            .iter()
            .position(|arg| arg == "--gfx")
            .expect("the boot always passes --gfx");
        assert_eq!(
            plan.args.get(gfx_arg + 1).map(String::as_str),
            Some("headless")
        );
        let _ = fs::remove_dir_all(&root);
    }
}
