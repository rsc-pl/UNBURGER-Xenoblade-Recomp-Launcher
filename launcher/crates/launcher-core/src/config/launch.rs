// SPDX-License-Identifier: GPL-3.0-or-later
//! The `INI → LaunchRequest` bridge.
//!
//! Play and the settings GUI both need the same interpretation of the files the setup engine
//! writes. This module is the only place that turns `nxrt.ini` and `launch.env` into a
//! [`LaunchRequest`], so the GUI never re-implements the mapping and `ProtonBackend::plan`
//! keeps owning process-level environment export.
//!
//! The mapping is deliberately narrow and matches upstream `play.rs`:
//!
//! * `[xc2] fps` becomes `NXRT_XC2_FPS` / `NXRT_NVN_PRESENT_INTERVAL_HZ` through
//!   [`crate::backend::fps_environment`] after the model maps 0/30 → 0, keeps 60/90/120 and maps
//!   anything else to 60. A 0 value exports `NXRT_XC2_FPS=0` and the 30 Hz interval.
//! * `[system] language` becomes `NXRT_SYSTEM_LANGUAGE`, unless it is empty. `auto` is passed
//!   through unchanged: the runtime resolves it.
//! * every `KEY=VALUE` line in `launch.env` becomes an environment entry, comments ignored.

use std::collections::BTreeMap;
use std::path::Path;

use crate::backend::LaunchRequest;

use super::model;
use super::writer::{self, Ini, SettingsError, SettingsPaths};

/// Build the request from the two game-owned files.
///
/// Missing files are not errors: they mean defaults, which is what a fresh install needs. A file
/// that exists but cannot be read is an error so Play can explain it instead of silently
/// launching with defaults.
pub fn request_from_files(paths: &SettingsPaths) -> Result<LaunchRequest, SettingsError> {
    read_request(&paths.nxrt_ini, &paths.launch_env)
}

/// Build the request from explicit paths. `launch_env` may be absent.
pub fn read_request(nxrt_ini: &Path, launch_env: &Path) -> Result<LaunchRequest, SettingsError> {
    let ini_text = match std::fs::read_to_string(nxrt_ini) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(SettingsError::Io {
                path: nxrt_ini.to_path_buf(),
                message: error.to_string(),
            })
        }
    };

    let (fps, language) = match ini_text {
        Some(text) => {
            let ini = Ini::parse(&text);
            let fps = ini
                .get("xc2", "fps")
                .map(|value| model::find("settings.fps").unwrap().normalize(&value))
                .and_then(|value| value.parse::<u32>().ok());
            let language = ini
                .get("system", "language")
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty());
            (fps, language)
        }
        None => (None, None),
    };

    let launch_env = match std::fs::read_to_string(launch_env) {
        Ok(text) => writer::read_env_map(&text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(error) => {
            return Err(SettingsError::Io {
                path: launch_env.to_path_buf(),
                message: error.to_string(),
            })
        }
    };

    Ok(LaunchRequest {
        fps,
        language,
        launch_env,
        ..LaunchRequest::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::proton::ProtonBackend;
    use crate::backend::{ExecutionBackend, InstallKind, LaunchTarget};
    use std::fs;
    use std::path::PathBuf;

    fn temp_root(name: &str) -> PathBuf {
        let root = PathBuf::from(format!(
            "/tmp/xc2-launch-bridge-{}-{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&root);
        root
    }

    fn target(root: &Path) -> LaunchTarget {
        LaunchTarget {
            kind: InstallKind::Package,
            executable: root.join("xc2_boot.exe"),
            run_dir: root.to_path_buf(),
            launcher_dir: root.to_path_buf(),
            exefs: root.join("game/exefs"),
            romfs: root.join("game/romfs-301"),
            save_dir: root.join("save"),
            shader_cache: root.join("shader_cache/spirv"),
            missing_shaders: root.join("work/missing"),
            logs_dir: root.join("work/logs"),
            nxrt_ini: root.join("nxrt.ini"),
            launch_env: Some(root.join("launch.env")),
            aoc_dir: None,
            checkout_script: None,
            platform_root: root.join("state/proton"),
        }
    }

    fn backend() -> ProtonBackend {
        ProtonBackend::from_words(vec!["wine".into()]).unwrap()
    }

    #[test]
    fn reads_fps_and_language_from_nxrt_ini() {
        let root = temp_root("read");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("nxrt.ini"),
            "[system]\nlanguage = Japanese\n[xc2]\nfps = 120\n",
        )
        .unwrap();
        let request = read_request(&root.join("nxrt.ini"), &root.join("launch.env")).unwrap();
        assert_eq!(request.fps, Some(120));
        assert_eq!(request.language.as_deref(), Some("Japanese"));

        // The backend turns them into the runtime variables.
        fs::write(root.join("xc2_boot.exe"), b"MZ").unwrap();
        let plan = backend().plan(&target(&root), &request).unwrap();
        assert_eq!(plan.env.get("NXRT_SYSTEM_LANGUAGE").unwrap(), "Japanese");
        assert_eq!(plan.env.get("NXRT_XC2_FPS").unwrap(), "120");
        assert_eq!(plan.env.get("NXRT_NVN_PRESENT_INTERVAL_HZ").unwrap(), "120");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fps_thirty_normalises_to_zero_before_export() {
        let root = temp_root("fps30");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("nxrt.ini"), "[xc2]\nfps = 30\n").unwrap();
        let request = read_request(&root.join("nxrt.ini"), &root.join("launch.env")).unwrap();
        assert_eq!(request.fps, Some(0));
        fs::write(root.join("xc2_boot.exe"), b"MZ").unwrap();
        let plan = backend().plan(&target(&root), &request).unwrap();
        assert_eq!(plan.env.get("NXRT_XC2_FPS").unwrap(), "0");
        assert_eq!(plan.env.get("NXRT_NVN_PRESENT_INTERVAL_HZ").unwrap(), "30");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unknown_fps_falls_back_to_sixty() {
        let root = temp_root("fps45");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("nxrt.ini"), "[xc2]\nfps = 45\n").unwrap();
        let request = read_request(&root.join("nxrt.ini"), &root.join("launch.env")).unwrap();
        assert_eq!(request.fps, Some(60));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn launch_env_entries_are_loaded_and_comments_ignored() {
        let root = temp_root("env");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("launch.env"),
            "# engine\nXC2_301_BOOTPARAM=1\nNXRT_MEMORY_LIMIT_GB = 24\n",
        )
        .unwrap();
        let request = read_request(&root.join("nxrt.ini"), &root.join("launch.env")).unwrap();
        assert_eq!(request.launch_env.get("XC2_301_BOOTPARAM").unwrap(), "1");
        assert_eq!(
            request.launch_env.get("NXRT_MEMORY_LIMIT_GB").unwrap(),
            "24"
        );
        assert!(!request.launch_env.contains_key("# engine"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_files_use_defaults_without_error_or_creation() {
        let root = temp_root("missing");
        let request = read_request(&root.join("nxrt.ini"), &root.join("launch.env")).unwrap();
        assert_eq!(request.fps, None);
        assert_eq!(request.language, None);
        assert!(request.launch_env.is_empty());
        assert!(!root.exists());
    }

    #[test]
    fn auto_language_is_passed_through_for_the_runtime() {
        let root = temp_root("auto");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("nxrt.ini"), "[system]\nlanguage = auto\n").unwrap();
        let request = read_request(&root.join("nxrt.ini"), &root.join("launch.env")).unwrap();
        assert_eq!(request.language.as_deref(), Some("auto"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_language_is_not_exported_as_an_empty_variable() {
        let root = temp_root("empty");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("nxrt.ini"), "[system]\nlanguage = \n").unwrap();
        let request = read_request(&root.join("nxrt.ini"), &root.join("launch.env")).unwrap();
        assert_eq!(request.language, None);
        let _ = fs::remove_dir_all(&root);
    }
}
