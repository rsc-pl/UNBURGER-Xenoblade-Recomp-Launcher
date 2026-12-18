// SPDX-License-Identifier: GPL-3.0-or-later
//! Host directory resolution shared by Linux and Windows.
//!
//! On Linux, [`HostDirs::resolve`] maps the supplied home directory and optional XDG base
//! directories to the launcher directory bases. On Windows, the roaming AppData base holds the
//! launcher configuration directory and the local AppData base holds launcher data; cache and
//! state default beneath the data directory, and logs, tools, runtime builds, the shader harness
//! and the release channel are derived beneath the data or state directories. Known Folder values
//! take precedence over environment fallbacks.
//!
//! Explicit absolute override variables name the final per-role directory. Relative values are
//! ignored with a recorded warning; empty values are treated as unset. Missing required Windows
//! bases are explicit errors, never `/`.
//!
//! [`HostDirs::resolve_windows`] is a pure resolver so the Windows mapping can be exercised on any
//! host with synthetic environment values; [`HostDirs::from_host_environment`] reads the real
//! environment and, on Windows, the Known Folder API first.

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};

/// Directory name used beneath the platform configuration and data roots.
pub const LAUNCHER_DIR: &str = "xenoblade-launcher";

/// Explicit override variable names. Each names the final role directory, not a base path.
pub const CONFIG_DIR_ENV: &str = "XC2_LAUNCHER_CONFIG_DIR";
pub const DATA_DIR_ENV: &str = "XC2_LAUNCHER_DATA_DIR";
pub const CACHE_DIR_ENV: &str = "XC2_LAUNCHER_CACHE_DIR";
pub const STATE_DIR_ENV: &str = "XC2_LAUNCHER_STATE_DIR";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostDirsError {
    /// A required base (`"config"` or `"local"`) is absent or not an absolute Windows path.
    MissingBase(&'static str),
    /// An explicitly supplied base was malformed.
    InvalidBase(&'static str),
}

impl HostDirsError {
    /// Stable reason token used in diagnostics and fixtures.
    pub fn reason(&self) -> String {
        match self {
            HostDirsError::MissingBase(base) => format!("missing_{base}_base"),
            HostDirsError::InvalidBase(base) => format!("invalid_{base}_base"),
        }
    }
}

impl fmt::Display for HostDirsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason())
    }
}

impl std::error::Error for HostDirsError {}

/// Explicit Windows environment overrides. `None` means the variable is unset; `Some("")` is
/// treated the same as unset by the resolver.
#[derive(Clone, Debug, Default)]
pub struct HostOverrides<'a> {
    pub config_dir: Option<&'a OsStr>,
    pub data_dir: Option<&'a OsStr>,
    pub cache_dir: Option<&'a OsStr>,
    pub state_dir: Option<&'a OsStr>,
}

/// Known Folder values, injected for deterministic tests.
#[derive(Clone, Debug, Default)]
pub struct KnownFolders<'a> {
    pub roaming_app_data: Option<&'a OsStr>,
    pub local_app_data: Option<&'a OsStr>,
    pub profile: Option<&'a OsStr>,
}

/// Host environment inputs to the Windows directory resolver.
#[derive(Clone, Debug, Default)]
pub struct HostEnv<'a> {
    pub appdata: Option<&'a OsStr>,
    pub local_appdata: Option<&'a OsStr>,
    pub user_profile: Option<&'a OsStr>,
    pub known: KnownFolders<'a>,
    pub overrides: HostOverrides<'a>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostKind {
    /// Linux/XDG: the public fields hold base directories and getters append `xenoblade-launcher`.
    UnixBase,
    /// Windows: the public fields hold the final launcher-owned role directories.
    WindowsFinal,
}

/// The launcher's host directory set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostDirs {
    pub home: PathBuf,
    pub config: PathBuf,
    pub data: PathBuf,
    pub cache: PathBuf,
    pub state: PathBuf,
    kind: HostKind,
    warnings: Vec<String>,
}

impl HostDirs {
    /// Resolve XDG base directories using the supplied home directory and optional overrides.
    /// Missing overrides use `.config`, `.local/share`, `.cache` and `.local/state` under `home`.
    pub fn resolve(
        home: &Path,
        config: Option<&Path>,
        data: Option<&Path>,
        cache: Option<&Path>,
        state: Option<&Path>,
    ) -> Self {
        Self {
            config: config
                .map(Path::to_path_buf)
                .unwrap_or_else(|| home.join(".config")),
            data: data
                .map(Path::to_path_buf)
                .unwrap_or_else(|| home.join(".local").join("share")),
            cache: cache
                .map(Path::to_path_buf)
                .unwrap_or_else(|| home.join(".cache")),
            state: state
                .map(Path::to_path_buf)
                .unwrap_or_else(|| home.join(".local").join("state")),
            home: home.to_path_buf(),
            kind: HostKind::UnixBase,
            warnings: Vec::new(),
        }
    }

    /// Resolve host directories from the process environment.
    ///
    /// Linux reads the absolute `HOME` path and `XDG_*` base directories, falling back to `/`
    /// when `HOME` is unset or relative. Windows reads the Known Folder API first, then the
    /// `%APPDATA%`, `%LOCALAPPDATA%` and `%USERPROFILE%` environment values, and applies the
    /// explicit `XC2_LAUNCHER_*_DIR` overrides as final role directories.
    pub fn from_host_environment() -> Result<Self, HostDirsError> {
        #[cfg(not(windows))]
        {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .unwrap_or_else(|| PathBuf::from("/"));
            let env_path = |name: &str| {
                std::env::var_os(name)
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
            };
            Ok(Self::resolve(
                &home,
                env_path("XDG_CONFIG_HOME").as_deref(),
                env_path("XDG_DATA_HOME").as_deref(),
                env_path("XDG_CACHE_HOME").as_deref(),
                env_path("XDG_STATE_HOME").as_deref(),
            ))
        }
        #[cfg(windows)]
        {
            let known = windows_known::known_folders();
            let appdata = std::env::var_os("APPDATA");
            let local_appdata = std::env::var_os("LOCALAPPDATA");
            let user_profile = std::env::var_os("USERPROFILE");
            let config_override = std::env::var_os(CONFIG_DIR_ENV);
            let data_override = std::env::var_os(DATA_DIR_ENV);
            let cache_override = std::env::var_os(CACHE_DIR_ENV);
            let state_override = std::env::var_os(STATE_DIR_ENV);
            let env = HostEnv {
                appdata: appdata.as_deref(),
                local_appdata: local_appdata.as_deref(),
                user_profile: user_profile.as_deref(),
                known: KnownFolders {
                    roaming_app_data: known.roaming.as_deref(),
                    local_app_data: known.local.as_deref(),
                    profile: known.profile.as_deref(),
                },
                overrides: HostOverrides {
                    config_dir: config_override.as_deref(),
                    data_dir: data_override.as_deref(),
                    cache_dir: cache_override.as_deref(),
                    state_dir: state_override.as_deref(),
                },
            };
            Self::resolve_windows(&env)
        }
    }

    /// Pure Windows mapping. Known Folder values win over environment variables, and absolute
    /// overrides replace the final role directories; a required base that is absent or not
    /// absolute is a `MissingBase` error.
    pub fn resolve_windows(env: &HostEnv<'_>) -> Result<Self, HostDirsError> {
        let config_base = env
            .known
            .roaming_app_data
            .filter(|value| windows_path_absolute(value))
            .or_else(|| env.appdata.filter(|value| windows_path_absolute(value)))
            .map(PathBuf::from)
            .ok_or(HostDirsError::MissingBase("config"))?;
        let local_base = env
            .known
            .local_app_data
            .filter(|value| windows_path_absolute(value))
            .or_else(|| {
                env.local_appdata
                    .filter(|value| windows_path_absolute(value))
            })
            .map(PathBuf::from)
            .ok_or(HostDirsError::MissingBase("local"))?;
        let home = env
            .known
            .profile
            .filter(|value| windows_path_absolute(value))
            .or_else(|| {
                env.user_profile
                    .filter(|value| windows_path_absolute(value))
            })
            .map(PathBuf::from)
            .unwrap_or_default();

        let mut warnings = Vec::new();
        let mut final_override = |name: &str, value: Option<&OsStr>| -> Option<PathBuf> {
            let value = value?;
            if value.is_empty() {
                return None;
            }
            if !windows_path_absolute(value) {
                warnings.push(format!("ignored-relative:{name}"));
                return None;
            }
            Some(PathBuf::from(value))
        };
        let config_override = final_override(CONFIG_DIR_ENV, env.overrides.config_dir);
        let data_override = final_override(DATA_DIR_ENV, env.overrides.data_dir);
        let cache_override = final_override(CACHE_DIR_ENV, env.overrides.cache_dir);
        let state_override = final_override(STATE_DIR_ENV, env.overrides.state_dir);

        let launcher_config =
            config_override.unwrap_or_else(|| windows_join(&config_base, LAUNCHER_DIR));
        let launcher_data =
            data_override.unwrap_or_else(|| windows_join(&local_base, LAUNCHER_DIR));
        let launcher_cache =
            cache_override.unwrap_or_else(|| windows_join(&launcher_data, "cache"));
        let launcher_state = state_override.unwrap_or_else(|| launcher_data.clone());

        Ok(Self {
            home,
            config: launcher_config,
            data: launcher_data,
            cache: launcher_cache,
            state: launcher_state,
            kind: HostKind::WindowsFinal,
            warnings,
        })
    }

    /// Warnings recorded by resolution, for example an ignored relative override.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn is_windows_layout(&self) -> bool {
        self.kind == HostKind::WindowsFinal
    }

    pub fn launcher_config(&self) -> PathBuf {
        match self.kind {
            HostKind::UnixBase => self.config.join(LAUNCHER_DIR),
            HostKind::WindowsFinal => self.config.clone(),
        }
    }

    pub fn launcher_data(&self) -> PathBuf {
        match self.kind {
            HostKind::UnixBase => self.data.join(LAUNCHER_DIR),
            HostKind::WindowsFinal => self.data.clone(),
        }
    }

    pub fn launcher_cache(&self) -> PathBuf {
        match self.kind {
            HostKind::UnixBase => self.cache.join(LAUNCHER_DIR),
            HostKind::WindowsFinal => self.cache.clone(),
        }
    }

    pub fn launcher_state(&self) -> PathBuf {
        match self.kind {
            HostKind::UnixBase => self.state.join(LAUNCHER_DIR),
            HostKind::WindowsFinal => self.state.clone(),
        }
    }

    pub fn launcher_logs(&self) -> PathBuf {
        match self.kind {
            HostKind::UnixBase => self.state.join(LAUNCHER_DIR).join("log"),
            HostKind::WindowsFinal => windows_join(&self.state, "log"),
        }
    }

    fn join_role(&self, child: &str) -> PathBuf {
        match self.kind {
            HostKind::UnixBase => self.launcher_data().join(child),
            HostKind::WindowsFinal => windows_join(&self.data, child),
        }
    }

    pub fn tools_root(&self) -> PathBuf {
        self.join_role("tools")
    }

    pub fn runtime_build_root(&self) -> PathBuf {
        self.join_role("runtime-build")
    }

    pub fn shader_harness_root(&self) -> PathBuf {
        self.join_role("shader-harness")
    }

    pub fn launcher_release_root(&self) -> PathBuf {
        self.join_role("launcher-release")
    }

    /// Proton is a Linux compatibility path. On Windows it is unavailable and no prefix is ever
    /// created.
    pub fn managed_proton_root(&self) -> Option<PathBuf> {
        match self.kind {
            HostKind::UnixBase => Some(self.launcher_data().join("proton")),
            HostKind::WindowsFinal => None,
        }
    }
}

/// True for a Windows drive-absolute (`C:\` or `C:/`) or UNC (`\\server\share`) path. This is
/// string based so fixtures run identically on Linux and Windows.
pub fn windows_path_absolute(value: &OsStr) -> bool {
    let Some(text) = value.to_str() else {
        return false;
    };
    let bytes = text.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    if let Some(rest) = text.strip_prefix(r"\\") {
        let mut parts = rest.split(['\\', '/']);
        let server = parts.next().unwrap_or_default();
        let share = parts.next().unwrap_or_default();
        return !server.is_empty() && !share.is_empty();
    }
    false
}

/// Pure Windows path join for the resolver's output. On Windows `Path::join` already uses `\`;
/// on other hosts this preserves the fixture-visible backslash layout.
pub fn windows_join(base: &Path, child: &str) -> PathBuf {
    #[cfg(windows)]
    {
        base.join(child)
    }
    #[cfg(not(windows))]
    {
        let text = base.to_str().unwrap_or_default();
        let trimmed = text.trim_end_matches(['\\', '/']);
        PathBuf::from(format!("{trimmed}\\{child}"))
    }
}

#[cfg(windows)]
mod windows_known {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStringExt;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const FOLDERID_PROFILE: Guid = Guid {
        data1: 0x5E6C_858F,
        data2: 0x0E22,
        data3: 0x4760,
        data4: [0x9A, 0xFE, 0xEA, 0x33, 0x17, 0xB6, 0x71, 0x73],
    };
    const FOLDERID_ROAMING_APP_DATA: Guid = Guid {
        data1: 0x3EB6_85DB,
        data2: 0x65F9,
        data3: 0x4CF6,
        data4: [0xA0, 0x3A, 0xE3, 0xEF, 0x65, 0x72, 0x9F, 0x3D],
    };
    const FOLDERID_LOCAL_APP_DATA: Guid = Guid {
        data1: 0xF1B3_2785,
        data2: 0x6FBA,
        data3: 0x4FCF,
        data4: [0x9D, 0x55, 0x7B, 0x8E, 0x7F, 0x15, 0x70, 0x91],
    };

    #[link(name = "shell32")]
    extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const Guid,
            flags: u32,
            token: *mut c_void,
            path: *mut *mut u16,
        ) -> i32;
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CoTaskMemFree(pointer: *mut c_void);
    }

    pub(super) struct KnownFolderStrings {
        pub roaming: Option<std::ffi::OsString>,
        pub local: Option<std::ffi::OsString>,
        pub profile: Option<std::ffi::OsString>,
    }

    unsafe fn query(id: *const Guid) -> Option<std::ffi::OsString> {
        let mut pointer: *mut u16 = std::ptr::null_mut();
        let result = SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut pointer);
        if result != 0 || pointer.is_null() {
            return None;
        }
        let mut length = 0_usize;
        while *pointer.add(length) != 0 {
            length += 1;
        }
        let slice = std::slice::from_raw_parts(pointer, length);
        let value = std::ffi::OsString::from_wide(slice);
        CoTaskMemFree(pointer as *mut c_void);
        Some(value)
    }

    pub(super) fn known_folders() -> KnownFolderStrings {
        // SAFETY: the Known Folder API returns an allocated NUL-terminated UTF-16 string owned by
        // this process until CoTaskMemFree; each pointer is freed once.
        unsafe {
            KnownFolderStrings {
                roaming: query(&FOLDERID_ROAMING_APP_DATA),
                local: query(&FOLDERID_LOCAL_APP_DATA),
                profile: query(&FOLDERID_PROFILE),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn s(value: &str) -> OsString {
        OsString::from(value)
    }

    #[test]
    fn linux_mapping_matches_xdg_defaults() {
        let home = Path::new("/home/player");
        let dirs = HostDirs::resolve(home, None, None, None, None);
        assert_eq!(
            dirs.launcher_config(),
            home.join(".config/xenoblade-launcher")
        );
        assert_eq!(
            dirs.launcher_data(),
            home.join(".local/share/xenoblade-launcher")
        );
        assert_eq!(
            dirs.launcher_cache(),
            home.join(".cache/xenoblade-launcher")
        );
        assert_eq!(
            dirs.launcher_logs(),
            home.join(".local/state/xenoblade-launcher/log")
        );
        assert_eq!(
            dirs.tools_root(),
            home.join(".local/share/xenoblade-launcher/tools")
        );
        assert!(dirs.managed_proton_root().is_some());
    }

    #[test]
    fn windows_mapping_is_pure_and_reports_errors() {
        let appdata = s(r"C:\Users\Tëst\AppData\Roaming");
        let local = s(r"C:\Users\Tëst\AppData\Local");
        let profile = s(r"C:\Users\Tëst");
        let env = HostEnv {
            appdata: Some(&appdata),
            local_appdata: Some(&local),
            user_profile: Some(&profile),
            ..HostEnv::default()
        };
        let dirs = HostDirs::resolve_windows(&env).unwrap();
        assert_eq!(dirs.home, PathBuf::from(r"C:\Users\Tëst"));
        assert_eq!(
            dirs.launcher_config(),
            PathBuf::from(r"C:\Users\Tëst\AppData\Roaming\xenoblade-launcher")
        );
        assert_eq!(
            dirs.launcher_data(),
            PathBuf::from(r"C:\Users\Tëst\AppData\Local\xenoblade-launcher")
        );
        assert_eq!(
            dirs.launcher_logs(),
            PathBuf::from(r"C:\Users\Tëst\AppData\Local\xenoblade-launcher\log")
        );
        assert!(dirs.managed_proton_root().is_none());

        let missing = HostEnv {
            appdata: Some(&appdata),
            ..HostEnv::default()
        };
        assert_eq!(
            HostDirs::resolve_windows(&missing).unwrap_err().reason(),
            "missing_local_base"
        );
    }

    #[test]
    fn relative_override_is_ignored_with_a_warning() {
        let appdata = s(r"C:\Users\Tëst\AppData\Roaming");
        let local = s(r"C:\Users\Tëst\AppData\Local");
        let relative = s(r"relative\cfg");
        let env = HostEnv {
            appdata: Some(&appdata),
            local_appdata: Some(&local),
            overrides: HostOverrides {
                config_dir: Some(&relative),
                ..HostOverrides::default()
            },
            ..HostEnv::default()
        };
        let dirs = HostDirs::resolve_windows(&env).unwrap();
        assert_eq!(
            dirs.warnings(),
            &[format!("ignored-relative:{CONFIG_DIR_ENV}")]
        );
        assert_eq!(
            dirs.launcher_config(),
            PathBuf::from(r"C:\Users\Tëst\AppData\Roaming\xenoblade-launcher")
        );
    }
}
