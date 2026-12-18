// SPDX-License-Identifier: GPL-3.0-or-later
//! XB3 native (ELF) execution backend.
//!
//! XB3 shares the native ELF runtime with XB2, but its boot contract is different in four ways
//! that make reusing [`super::native_linux::NativeLinuxBackend`] wrong:
//!
//! * the executable is `xc3_boot`, not `xc2_boot`;
//! * the measured boot takes an **absolute** `--exefs build/exefs-patched` and runs from the
//!   install root, because the XB3 build script does not create the literal
//!   `work/native/exefs\<module>` links the XB2 boot opens;
//! * the retail launch set (`XC2_301_BOOTPARAM`, `XC2_301_VAMM`, `NXRT_NVN_FRONT_FACE_MODE=2`)
//!   and the Japanese language slot are required; without `XC2_301_BOOTPARAM` and
//!   `XC2_301_VAMM` the guest aborts before any IPC, and `NXRT_AOC_DIR` is set when the add-on
//!   root exists;
//! * RomFS comes from the player's own `romfs_source()` (a `nup_dump/romfs` folder or a
//!   `<dump>/dlc/<title>/romfs` symlink), not the XB2 `game/romfs-301` junction.
//!
//! [`crate::setup::xb3::boot_plan`] already encodes that contract; this backend only adapts it to
//! the [`ExecutionBackend`] trait so Play and diagnostics keep a single process-construction path.

use std::collections::BTreeMap;

use super::{
    BackendError, BackendId, CapabilityReport, ExecutionBackend, GfxMode, InstallKind, LaunchPlan,
    LaunchRequest, LaunchTarget,
};
use crate::setup::xb3::{self, Xb3Gfx};

pub const BACKEND_ID: BackendId = BackendId::NativeLinux;

/// The native XB3 backend. Stateless; every fact is read from the target/install root.
#[derive(Clone, Copy, Debug, Default)]
pub struct Xb3NativeBackend;

impl Xb3NativeBackend {
    pub fn new() -> Self {
        Self
    }

    fn capability_error(&self, target: &LaunchTarget) -> Option<String> {
        if target.kind != InstallKind::Package {
            return Some(
                "the native XB3 target is a package install; checkout mode is not supported".into(),
            );
        }
        if !target.executable.is_file() {
            return Some(format!(
                "native xc3_boot was not found at {}; run the native Setup/link step first",
                target.executable.display()
            ));
        }
        if !crate::setup::native_link::is_elf(&target.executable) {
            return Some(format!(
                "{} is not a native Linux ELF executable (magic 0x7fELF)",
                target.executable.display()
            ));
        }
        if !xb3::xb3_native_ready(&target.run_dir) {
            return Some(format!(
                "{} has no completed native link for xc3_boot; run the native Setup/link step first",
                target
                    .run_dir
                    .join(xb3::XB3_NATIVE_MANIFEST_REL)
                    .display()
            ));
        }
        None
    }
}

impl ExecutionBackend for Xb3NativeBackend {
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
                        target.run_dir.join(xb3::XB3_NATIVE_MANIFEST_REL).display()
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
            GfxMode::Window => Xb3Gfx::Window,
            GfxMode::Headless => Xb3Gfx::Headless,
        };
        let plan = xb3::boot_plan(&target.run_dir, gfx, stamp);
        if !plan.missing.is_empty() {
            return Err(BackendError::Unavailable(format!(
                "the XB3 installation is not ready to boot: {}",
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
        // Pacing. Xenoblade 3 advances its logic by a fixed 1/60 s per presented frame, so the
        // present rate is the game's speed: at 30 presents/s the world and the controls run at half
        // rate. The shipped `xc3_boot` is built from the reference boot body, whose active `main`
        // still carries the XC2-era fallback
        // `if (!config_has("nvn","present_interval_hz")) config_set("nvn","present_interval_hz","30")`
        // (the XC3 `arm_frame_rate` path that would override it is inside `#if 0`). XC3's own `Info`
        // leaves `present_interval_hz = 0`, so that fallback would be the only rate source and would
        // pin the game to 30. The same author's XC3 `run/nxrt.ini` ships `present_interval_hz = 60`,
        // so the backend sets that rate explicitly.
        //
        // `[xc2] fps` still decides it (0/30 -> 30, 60/90/120 -> that rate, unset -> 60), the
        // same mapping XB2 uses, so a player who asks for 30 gets 30.
        //
        // It has to be an environment variable, not a profile field: the runtime's config
        // lookup is `env > ini > default` (runtime-native/src/diag/config.cpp:71-76), and the
        // boot body writes its 30 through `config_set`, i.e. into the ini map. Only the env
        // entry outranks it, and it also reaches `vi_nv.cpp active_vsync_hz()`, which defaults
        // to 60 but clamps anything it is given up to at least 30.
        let (fps, present_hz) = super::fps_environment(request.fps);
        env.insert("NXRT_XC2_FPS".into(), fps);
        env.insert("NXRT_NVN_PRESENT_INTERVAL_HZ".into(), present_hz);
        // A `launch.env` already read by the caller is applied after the planner's set, the same
        // order `native_linux.rs` uses (base set, then `launch.env`, then overrides), so an
        // explicit value still wins over the new front-face default. The XB3 backend does not
        // read the XB2 engine's `<install>/launch.env` file itself: its `XC2_301_*` and memory
        // switches are XB2 measurements (see `archive_shaders::xb3_native_run_command`).
        for (key, value) in request.launch_env.clone() {
            env.insert(key, value);
        }
        // User overrides win, but a stale Proton/Wine switch must never reach a native process.
        for (key, value) in request.extra_env.clone() {
            env.insert(key, value);
        }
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
            "/tmp/xc3-native-plan-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        root
    }

    /// The smallest install the planner accepts: every module, the RomFS archive, the patched
    /// ExeFS, the lift folders, an ELF `xc3_boot` and a manifest with a `link` entry.
    fn ready_install(root: &Path) {
        let modules = [
            "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
        ];
        for module in modules {
            fs::create_dir_all(root.join("exefs")).unwrap();
            fs::write(root.join("exefs").join(module), b"exefs").unwrap();
            let lift = root.join("build").join("lift").join(module);
            fs::create_dir_all(&lift).unwrap();
            fs::write(lift.join("module.cpp"), b"// lifted").unwrap();
        }
        fs::create_dir_all(root.join("romfs")).unwrap();
        fs::write(root.join("romfs").join("bf3.ard"), b"bf3").unwrap();
        let patched = root.join("build").join("exefs-patched");
        fs::create_dir_all(&patched).unwrap();
        for module in modules {
            fs::write(patched.join(module), b"patched").unwrap();
        }
        fs::write(patched.join("m3_state.json"), b"{}").unwrap();
        let boot = b"\x7fELF\x02\x01\x01\x00native";
        fs::write(root.join("xc3_boot"), boot).unwrap();
        fs::create_dir_all(root.join("build/native")).unwrap();
        // Readiness binds the manifest to the executable on disk; the fixture records that
        // identity so the planner's capability check is testing the plan, not a stale manifest.
        let sha = crate::setup::native_artifacts::sha256_of_file(&root.join("xc3_boot"));
        fs::write(
            root.join(xb3::XB3_NATIVE_MANIFEST_REL),
            format!(
                r#"{{"version":1,"target":"xc3ns2","lift":{{"main":"done"}},"link":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","artifact":{{"size":{},"sha256":"{sha}"}}}}"#,
                boot.len()
            ),
        )
        .unwrap();
    }

    fn plan(root: &Path, fps: Option<u32>) -> LaunchPlan {
        let layout =
            crate::storage::StorageLayout::native_package_for(crate::game::GameKind::Xc3, root);
        let target = layout.launch_target(InstallKind::Package);
        let request = LaunchRequest {
            fps,
            session_stamp: Some(7),
            ..LaunchRequest::default()
        };
        Xb3NativeBackend::new()
            .plan(&target, &request)
            .expect("a ready install must plan")
    }

    /// XB3 advances its logic 1/60 s per presented frame, so a 30 Hz present interval is half
    /// speed. The default plan must ask for 60, and `[xc2] fps` must still be honoured.
    #[test]
    fn the_plan_asks_for_60hz_not_the_boot_bodys_30hz_fallback() {
        let root = temp_root("pace");
        ready_install(&root);

        let default = plan(&root, None);
        assert_eq!(
            default
                .env
                .get("NXRT_NVN_PRESENT_INTERVAL_HZ")
                .map(String::as_str),
            Some("60"),
            "an unset fps must not fall back to the boot body's 30 Hz XC2 default"
        );
        assert_eq!(
            default.env.get("NXRT_XC2_FPS").map(String::as_str),
            Some("60")
        );

        // The player's own request still wins: 30 really means 30.
        let thirty = plan(&root, Some(30));
        assert_eq!(
            thirty
                .env
                .get("NXRT_NVN_PRESENT_INTERVAL_HZ")
                .map(String::as_str),
            Some("30")
        );
        assert_eq!(
            thirty.env.get("NXRT_XC2_FPS").map(String::as_str),
            Some("0")
        );

        let one_twenty = plan(&root, Some(120));
        assert_eq!(
            one_twenty
                .env
                .get("NXRT_NVN_PRESENT_INTERVAL_HZ")
                .map(String::as_str),
            Some("120")
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A launch.env/extra_env override is applied after the pacing default, so an advanced user
    /// can force any interval, and a Proton switch never reaches the native process.
    #[test]
    fn an_explicit_override_beats_the_pacing_default() {
        let root = temp_root("override");
        ready_install(&root);
        let layout =
            crate::storage::StorageLayout::native_package_for(crate::game::GameKind::Xc3, &root);
        let target = layout.launch_target(InstallKind::Package);
        let mut extra_env = BTreeMap::new();
        extra_env.insert("NXRT_NVN_PRESENT_INTERVAL_HZ".to_string(), "90".to_string());
        extra_env.insert("WINEPREFIX".to_string(), "/nope".to_string());
        let request = LaunchRequest {
            fps: None,
            extra_env,
            session_stamp: Some(7),
            ..LaunchRequest::default()
        };
        let plan = Xb3NativeBackend::new().plan(&target, &request).unwrap();
        assert_eq!(
            plan.env
                .get("NXRT_NVN_PRESENT_INTERVAL_HZ")
                .map(String::as_str),
            Some("90")
        );
        assert!(!plan.env.contains_key("WINEPREFIX"));
        let _ = fs::remove_dir_all(&root);
    }

    /// The planner pins `NXRT_NVN_FRONT_FACE_MODE=2`, but a `launch.env` the caller already read is
    /// applied after it (the same precedence `native_linux.rs` gives `launch.env` over
    /// `NATIVE_BASE_ENV`): an explicit value must still win, including back to `1`.
    #[test]
    fn an_explicit_launch_env_override_beats_the_plan_default() {
        let root = temp_root("front-face-override");
        ready_install(&root);
        let layout =
            crate::storage::StorageLayout::native_package_for(crate::game::GameKind::Xc3, &root);
        let target = layout.launch_target(InstallKind::Package);

        let default = Xb3NativeBackend::new()
            .plan(
                &target,
                &LaunchRequest {
                    session_stamp: Some(7),
                    ..LaunchRequest::default()
                },
            )
            .unwrap();
        assert_eq!(
            default
                .env
                .get("NXRT_NVN_FRONT_FACE_MODE")
                .map(String::as_str),
            Some("2")
        );

        let mut launch_env = BTreeMap::new();
        launch_env.insert("NXRT_NVN_FRONT_FACE_MODE".to_string(), "1".to_string());
        let overridden = Xb3NativeBackend::new()
            .plan(
                &target,
                &LaunchRequest {
                    launch_env,
                    session_stamp: Some(7),
                    ..LaunchRequest::default()
                },
            )
            .unwrap();
        assert_eq!(
            overridden
                .env
                .get("NXRT_NVN_FRONT_FACE_MODE")
                .map(String::as_str),
            Some("1"),
            "an explicit launch.env override must replace the planner's measured default"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
