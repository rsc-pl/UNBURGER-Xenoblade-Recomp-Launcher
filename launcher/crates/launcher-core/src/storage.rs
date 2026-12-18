// SPDX-License-Identifier: GPL-3.0-or-later
//! Where things live, split into what every backend shares and what each backend/target owns.
//!
//! A backend reuses game data, configuration, mods and voice packs without duplicating them, while
//! keeping build objects, ABI manifests and caches that depend on the platform separate. This
//! module is the single place that decides that split.
//!
//! Shared (runtime-neutral, format-compatible):
//!
//! ```text
//! <install>/game/romfs-301      romfs source/junction
//! <install>/romfs               the dumped romfs
//! <install>/exefs               the dump's modules (and patched staging underneath build/)
//! <install>/game/dlc-301        add-on content
//! <install>/mods                mod folders
//! <install>/voice_subtitles     Voice Pack JSON files
//! <install>/save                player saves
//! <install>/nxrt.ini            runtime configuration
//! <install>/launch.env          engine-written launch switches
//! <install>/fonts, upscalers    launcher-level assets
//! ```
//!
//! Isolated (per backend and compile target):
//!
//! ```text
//! <install>/artifacts
//!   <backend>/<target>/runtime
//!   <backend>/<target>/build
//!   <backend>/<target>/shader_cache
//!   <backend>/<target>/logs
//!   <backend>/<target>/prefix
//! ```
//!
//! The upstream package layout keeps the Proton runtime at the install root because the Windows
//! loader only searches beside the executable and because `game/romfs-301`, `save/` and
//! `shader_cache/` are literal paths baked into the engine. [`StorageLayout::proton_package`]
//! reproduces that layout. [`StorageLayout::native_package_for`] keeps the same shared data and
//! moves the native ELF products under `build/native/` and `work/native/`.
//! [`StorageLayout::native_windows_package_for`] does the same for the native Windows PE.
//! [`StorageLayout::isolated`] is the reserved fully isolated shape.

use std::path::{Path, PathBuf};

use crate::backend::{BackendId, InstallKind, LaunchTarget};
use crate::runtime::BuildTarget;

/// Runtime-neutral player data. Two backends pointing at the same install share these paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedLayout {
    pub root: PathBuf,
    pub exefs: PathBuf,
    pub romfs: PathBuf,
    /// `game/romfs-301`: the Proton layout mount; native targets use [`Self::romfs`].
    pub romfs_mount: PathBuf,
    /// `game/dlc-301`: the normalized add-on root.
    pub dlc_root: PathBuf,
    pub mods: PathBuf,
    pub voice_subtitles: PathBuf,
    pub save: PathBuf,
    pub config: PathBuf,
    pub launch_env: PathBuf,
    pub launcher_dir: PathBuf,
}

/// Backend/target-owned artifacts. Nothing here is read by a different backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlatformLayout {
    pub backend: BackendId,
    pub target: BuildTarget,
    pub platform_root: PathBuf,
    pub runtime_dir: PathBuf,
    pub executable: PathBuf,
    pub build_dir: PathBuf,
    pub shader_cache: PathBuf,
    pub missing_shaders: PathBuf,
    pub logs_dir: PathBuf,
    pub prefix_dir: PathBuf,
    pub manifest: PathBuf,
}

/// Shared paths plus one platform-specific artifact tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageLayout {
    pub shared: SharedLayout,
    pub platform: PlatformLayout,
}

impl StorageLayout {
    /// The upstream release-package layout, used by the Proton backend.
    ///
    /// `prefix_dir` is the Proton/Wine prefix path recorded in the layout. Upstream's default was
    /// a global `~/.local/share/fefw-recomp/proton`; the launcher passes
    /// `<install>/compatdata/pfx` (`selection::prefix_path`), so the prefix is per install.
    /// `shader_cache` stays in the install root because the Windows engine resolves it
    /// through an environment variable with that literal default; moving it would be a behaviour
    /// change, not an architectural one.
    pub fn proton_package(
        install_root: impl Into<PathBuf>,
        prefix_dir: impl Into<PathBuf>,
    ) -> Self {
        let root: PathBuf = install_root.into();
        let shared = SharedLayout {
            exefs: root.join("exefs"),
            romfs: root.join("romfs"),
            romfs_mount: root.join("game").join("romfs-301"),
            dlc_root: root.join("game").join("dlc-301"),
            mods: root.join("mods"),
            voice_subtitles: root.join("voice_subtitles"),
            save: root.join("save"),
            config: root.join("nxrt.ini"),
            launch_env: root.join("launch.env"),
            launcher_dir: root.clone(),
            root: root.clone(),
        };
        let platform = PlatformLayout {
            backend: BackendId::Proton,
            target: BuildTarget::WindowsGnu,
            platform_root: root.clone(),
            runtime_dir: root.clone(),
            executable: root.join("xc2_boot.exe"),
            build_dir: root.join("build"),
            shader_cache: root.join("shader_cache").join("spirv"),
            missing_shaders: root.join("work").join("missing"),
            logs_dir: root.join("work").join("logs"),
            prefix_dir: prefix_dir.into(),
            manifest: root.join("build").join("install-manifest.json"),
        };
        Self { shared, platform }
    }

    /// The native ELF layout. It keeps the same shared game data and the same install
    /// root as the Proton package layout, but names the native artifacts explicitly:
    ///
    /// ```text
    /// <install>/xc2_boot                         the monolithic ELF (no .exe, no DLL)
    /// <install>/build/native/                    native build products and manifest
    /// <install>/work/native/                     objects, logs, missing-shader dumps and state
    /// <install>/shader_cache/spirv               shared shader cache (reused; rebuilt only when the
    ///                                            translator inputs change or the player asks for it)
    /// ```
    ///
    /// The manifest is separate from `build/install-manifest.json`, so a native link can never
    /// overwrite the Windows target's `link`/`runtime_dlls` evidence. `prefix_dir` is
    /// `work/native/state`; the backend never creates `compatdata/pfx`.
    pub fn native_package(install_root: impl Into<PathBuf>) -> Self {
        Self::native_package_for(crate::game::GameKind::Xc2, install_root)
    }

    /// The native ELF layout for one game. The executable name comes from the game profile
    /// (`xc2_boot` / `xc3_boot`); every other path is the shared native shape. A caller that
    /// knows the game must use this instead of [`Self::native_package`], or XB3 would be probed
    /// for an `xc2_boot` that will never exist.
    pub fn native_package_for(
        game: crate::game::GameKind,
        install_root: impl Into<PathBuf>,
    ) -> Self {
        let root: PathBuf = install_root.into();
        let mut layout = Self::native_package_paths(root);
        layout.platform.executable = layout.shared.root.join(game.profile().executable);
        layout
    }

    fn native_package_paths(root: PathBuf) -> Self {
        let shared = SharedLayout {
            exefs: root.join("exefs"),
            romfs: root.join("romfs"),
            romfs_mount: root.join("game").join("romfs-301"),
            dlc_root: root.join("game").join("dlc-301"),
            mods: root.join("mods"),
            voice_subtitles: root.join("voice_subtitles"),
            save: root.join("save"),
            config: root.join("nxrt.ini"),
            launch_env: root.join("launch.env"),
            launcher_dir: root.clone(),
            root: root.clone(),
        };
        let platform_root = root.join("work").join("native").join("state");
        let platform = PlatformLayout {
            backend: BackendId::NativeLinux,
            target: BuildTarget::LinuxGnu,
            platform_root: platform_root.clone(),
            runtime_dir: root.clone(),
            executable: root.join("xc2_boot"),
            build_dir: root.join("build").join("native"),
            // The shader cache is shared by both targets; the runtime translates the same
            // blocks and Setup extends the cache in place.
            shader_cache: root.join("shader_cache").join("spirv"),
            missing_shaders: root.join("work").join("native").join("missing"),
            logs_dir: root.join("work").join("native").join("logs"),
            prefix_dir: platform_root,
            manifest: root
                .join("build")
                .join("native")
                .join("install-manifest.json"),
        };
        Self { shared, platform }
    }

    /// The native Windows layout for one game. It keeps the shared game data at the install root
    /// and names the PE artifacts explicitly:
    ///
    /// ```text
    /// <install>/<title>_boot.exe               the PE32+ boot executable, beside its runtime DLLs
    /// <install>/build/native-windows/          native Windows build products and manifest
    /// <install>/work/native-windows/           objects, logs, missing-shader dumps and state
    /// <install>/shader_cache/spirv             shared shader cache (reused; rebuilt only when the
    ///                                          translator inputs change or the player asks for it)
    /// ```
    ///
    /// These paths match [`crate::platform::native_windows::NativeWindowsLayout`], so the
    /// platform planner, Play, the GUI and diagnostics cannot disagree. The manifest is separate
    /// from `build/install-manifest.json` (Proton) and `build/native/install-manifest.json`
    /// (native ELF), so one target can never overwrite another's `link` evidence. `prefix_dir`
    /// names `work/native-windows/state`; the backend never creates a Wine prefix.
    pub fn native_windows_package_for(
        game: crate::game::GameKind,
        install_root: impl Into<PathBuf>,
    ) -> Self {
        let root: PathBuf = install_root.into();
        let shared = SharedLayout {
            exefs: root.join("exefs"),
            romfs: root.join("romfs"),
            romfs_mount: root.join("game").join("romfs-301"),
            dlc_root: root.join("game").join("dlc-301"),
            mods: root.join("mods"),
            voice_subtitles: root.join("voice_subtitles"),
            save: root.join("save"),
            config: root.join("nxrt.ini"),
            launch_env: root.join("launch.env"),
            launcher_dir: root.clone(),
            root: root.clone(),
        };
        let platform_root = root.join("work").join("native-windows").join("state");
        let platform = PlatformLayout {
            backend: BackendId::NativeWindows,
            target: BuildTarget::WindowsNative,
            platform_root: platform_root.clone(),
            runtime_dir: root.clone(),
            executable: root.join(format!("{}.exe", game.profile().executable)),
            build_dir: root.join("build").join("native-windows"),
            shader_cache: root.join("shader_cache").join("spirv"),
            missing_shaders: root.join("work").join("native-windows").join("missing"),
            logs_dir: root.join("work").join("native-windows").join("logs"),
            prefix_dir: platform_root,
            manifest: root
                .join("build")
                .join("native-windows")
                .join("install-manifest.json"),
        };
        Self { shared, platform }
    }

    /// The native Windows layout for Xenoblade 2. A caller that knows the game must use
    /// [`Self::native_windows_package_for`], or another title would be probed for an `xc2_boot`
    /// that will never exist.
    pub fn native_windows_package(install_root: impl Into<PathBuf>) -> Self {
        Self::native_windows_package_for(crate::game::GameKind::Xc2, install_root)
    }

    /// Reserved shape for a backend whose artifacts must not collide with another backend's.
    ///
    /// No caller builds this in v0.1; it exists so a future backend (or a second Proton line)
    /// can be added by choosing a different artifact root, not by editing shared path handling.
    pub fn isolated(
        install_root: impl Into<PathBuf>,
        backend: BackendId,
        target: BuildTarget,
        prefix_dir: impl Into<PathBuf>,
    ) -> Self {
        let root: PathBuf = install_root.into();
        let shared = SharedLayout {
            exefs: root.join("exefs"),
            romfs: root.join("romfs"),
            romfs_mount: root.join("game").join("romfs-301"),
            dlc_root: root.join("game").join("dlc-301"),
            mods: root.join("mods"),
            voice_subtitles: root.join("voice_subtitles"),
            save: root.join("save"),
            config: root.join("nxrt.ini"),
            launch_env: root.join("launch.env"),
            launcher_dir: root.clone(),
            root: root.clone(),
        };
        let platform_root = root
            .join("artifacts")
            .join(backend.as_str())
            .join(target.as_str());
        let runtime_dir = platform_root.join("runtime");
        let executable = runtime_dir.join(format!("xc2_boot{}", target.executable_suffix()));
        let platform = PlatformLayout {
            backend,
            target,
            platform_root: platform_root.clone(),
            runtime_dir,
            executable,
            build_dir: platform_root.join("build"),
            shader_cache: platform_root.join("shader_cache"),
            missing_shaders: platform_root.join("missing"),
            logs_dir: platform_root.join("logs"),
            prefix_dir: prefix_dir.into(),
            manifest: platform_root.join("build").join("install-manifest.json"),
        };
        Self { shared, platform }
    }

    /// Build the backend's data view. Shared fields come only from [`SharedLayout`]; artifact
    /// fields come only from [`PlatformLayout`]. No module needs to know the concrete layout.
    ///
    /// Proton keeps the upstream `game/romfs-301` mount. Native Linux and Native Windows read the
    /// install-root `romfs` folder that ingest, `nxrt.ini`, shader preparation and Play share.
    pub fn launch_target(&self, kind: InstallKind) -> LaunchTarget {
        let romfs = match self.platform.backend {
            BackendId::Proton => self.shared.romfs_mount.clone(),
            BackendId::NativeLinux | BackendId::NativeWindows => self.shared.romfs.clone(),
        };
        LaunchTarget {
            kind,
            executable: self.platform.executable.clone(),
            run_dir: self.shared.root.clone(),
            launcher_dir: self.shared.launcher_dir.clone(),
            exefs: self.shared.exefs.clone(),
            romfs,
            save_dir: self.shared.save.clone(),
            shader_cache: self.platform.shader_cache.clone(),
            missing_shaders: self.platform.missing_shaders.clone(),
            logs_dir: self.platform.logs_dir.clone(),
            nxrt_ini: self.shared.config.clone(),
            launch_env: Some(self.shared.launch_env.clone()),
            aoc_dir: Some(self.shared.dlc_root.clone()),
            checkout_script: None,
            platform_root: self.platform.platform_root.clone(),
        }
    }

    /// True when this is a fully isolated layout: no shared path is inside the platform artifact
    /// tree and every platform path is inside it.
    ///
    /// The legacy [`StorageLayout::proton_package`] intentionally returns `false`: upstream keeps
    /// the runtime, build directory and shader cache at the install root, beside the shared data.
    /// The method exists for the future native layout and for diagnostics.
    pub fn artifacts_are_isolated(&self) -> bool {
        let shared = [
            &self.shared.exefs,
            &self.shared.romfs,
            &self.shared.romfs_mount,
            &self.shared.dlc_root,
            &self.shared.mods,
            &self.shared.voice_subtitles,
            &self.shared.save,
            &self.shared.config,
            &self.shared.launch_env,
        ];
        shared
            .iter()
            .all(|p| !p.starts_with(&self.platform.platform_root))
            && self
                .platform
                .executable
                .starts_with(&self.platform.platform_root)
            && self
                .platform
                .build_dir
                .starts_with(&self.platform.platform_root)
            && self
                .platform
                .shader_cache
                .starts_with(&self.platform.platform_root)
            && self
                .platform
                .logs_dir
                .starts_with(&self.platform.platform_root)
    }
}

/// The default Proton prefix path used by upstream's Linux launcher.
pub fn default_proton_prefix(home: &Path) -> PathBuf {
    home.join(".local")
        .join("share")
        .join("fefw-recomp")
        .join("proton")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_layout_matches_upstream_paths() {
        let s = StorageLayout::proton_package("/g", "/home/me/.local/share/fefw-recomp/proton");
        assert_eq!(s.shared.exefs, PathBuf::from("/g/exefs"));
        assert_eq!(s.shared.romfs_mount, PathBuf::from("/g/game/romfs-301"));
        assert_eq!(s.platform.executable, PathBuf::from("/g/xc2_boot.exe"));
        assert_eq!(
            s.platform.shader_cache,
            PathBuf::from("/g/shader_cache/spirv")
        );
        assert_eq!(s.platform.logs_dir, PathBuf::from("/g/work/logs"));
        assert_eq!(
            s.platform.manifest,
            PathBuf::from("/g/build/install-manifest.json")
        );
        let target = s.launch_target(InstallKind::Package);
        assert_eq!(target.romfs, PathBuf::from("/g/game/romfs-301"));
    }

    #[test]
    fn backends_share_player_data_but_not_artifacts() {
        let proton = StorageLayout::proton_package("/g", "/prefix/p");
        let native = StorageLayout::isolated(
            "/g",
            BackendId::NativeLinux,
            BuildTarget::LinuxGnu,
            "/prefix/n",
        );
        assert_eq!(proton.shared.exefs, native.shared.exefs);
        assert_eq!(proton.shared.mods, native.shared.mods);
        assert_eq!(proton.shared.voice_subtitles, native.shared.voice_subtitles);
        assert_eq!(proton.shared.save, native.shared.save);
        assert_eq!(proton.shared.config, native.shared.config);
        assert_ne!(proton.platform.build_dir, native.platform.build_dir);
        assert_ne!(proton.platform.executable, native.platform.executable);
        assert_ne!(proton.platform.shader_cache, native.platform.shader_cache);
        assert!(native.artifacts_are_isolated());
        assert!(!proton.artifacts_are_isolated());
        assert!(native
            .platform
            .executable
            .starts_with(&native.platform.platform_root));
    }

    #[test]
    fn native_package_layout_keeps_shared_data_and_names_native_artifacts() {
        let native = StorageLayout::native_package("/g");
        assert_eq!(native.platform.backend, BackendId::NativeLinux);
        assert_eq!(native.platform.target, BuildTarget::LinuxGnu);
        assert_eq!(native.platform.executable, PathBuf::from("/g/xc2_boot"));
        assert_eq!(native.platform.build_dir, PathBuf::from("/g/build/native"));
        assert_eq!(
            native.platform.manifest,
            PathBuf::from("/g/build/native/install-manifest.json")
        );
        assert_eq!(
            native.platform.shader_cache,
            PathBuf::from("/g/shader_cache/spirv")
        );
        assert_eq!(
            native.platform.logs_dir,
            PathBuf::from("/g/work/native/logs")
        );
        assert_eq!(
            native.platform.prefix_dir,
            PathBuf::from("/g/work/native/state")
        );
        // Shared data is identical to the Proton package layout.
        let proton = StorageLayout::proton_package("/g", "/g/compatdata/pfx");
        assert_eq!(native.shared, proton.shared);

        let target = native.launch_target(InstallKind::Package);
        assert_eq!(target.executable, PathBuf::from("/g/xc2_boot"));
        assert_eq!(target.run_dir, PathBuf::from("/g"));
        assert_eq!(target.romfs, PathBuf::from("/g/romfs"));
        assert_eq!(target.platform_root, PathBuf::from("/g/work/native/state"));
        assert_eq!(target.logs_dir, PathBuf::from("/g/work/native/logs"));
        assert_eq!(target.shader_cache, PathBuf::from("/g/shader_cache/spirv"));
        // The native layout is deliberately not the isolated artifact tree: it reuses the
        // install-root executable and shared shader cache, exactly like the Proton package.
        assert!(!native.artifacts_are_isolated());
    }

    #[test]
    fn native_windows_layout_matches_the_platform_planner_paths() {
        for game in crate::game::GameKind::ALL {
            let layout = StorageLayout::native_windows_package_for(game, "/g");
            let platform =
                crate::platform::native_windows::NativeWindowsLayout::for_game(game, "/g");
            assert_eq!(layout.platform.backend, BackendId::NativeWindows);
            assert_eq!(layout.platform.target, BuildTarget::WindowsNative);
            assert_eq!(layout.platform.executable, platform.executable, "{game}");
            assert_eq!(layout.platform.build_dir, platform.build_dir, "{game}");
            assert_eq!(
                layout.platform.platform_root, platform.platform_root,
                "{game}"
            );
            assert_eq!(layout.platform.runtime_dir, platform.runtime_dir, "{game}");
            assert_eq!(
                layout.platform.shader_cache, platform.shader_cache,
                "{game}"
            );
            assert_eq!(
                layout.platform.missing_shaders, platform.missing_shaders,
                "{game}"
            );
            assert_eq!(layout.platform.logs_dir, platform.logs_dir, "{game}");
            assert_eq!(layout.platform.prefix_dir, platform.platform_root, "{game}");
            assert_eq!(layout.platform.manifest, platform.manifest, "{game}");
            assert_eq!(layout.shared.exefs, platform.exefs, "{game}");
            assert_eq!(layout.shared.romfs, platform.romfs, "{game}");
            assert_eq!(layout.shared.romfs_mount, platform.romfs_mount, "{game}");
            assert_eq!(layout.shared.dlc_root, platform.dlc_root, "{game}");
            assert_eq!(layout.shared.mods, platform.mods, "{game}");
            assert_eq!(
                layout.shared.voice_subtitles, platform.voice_subtitles,
                "{game}"
            );
            assert_eq!(layout.shared.save, platform.save, "{game}");
            assert_eq!(layout.shared.config, platform.config, "{game}");
            assert_eq!(layout.shared.launch_env, platform.launch_env, "{game}");
            assert_eq!(layout.shared.launcher_dir, platform.launcher_dir, "{game}");
            assert_eq!(layout.platform.executable, platform.executable, "{game}");
            assert_eq!(
                layout.platform.executable,
                PathBuf::from("/g").join(format!("{}.exe", game.profile().executable))
            );
            assert_eq!(
                layout.platform.manifest,
                PathBuf::from("/g/build/native-windows/install-manifest.json")
            );
            assert_eq!(
                layout.platform.logs_dir,
                PathBuf::from("/g/work/native-windows/logs")
            );
            assert_eq!(
                layout.platform.shader_cache,
                PathBuf::from("/g/shader_cache/spirv")
            );
            // Shared player data is identical to the other package layouts.
            let proton = StorageLayout::proton_package("/g", "/g/compatdata/pfx");
            assert_eq!(layout.shared, proton.shared);

            let target = layout.launch_target(InstallKind::Package);
            assert_eq!(target.executable, platform.executable);
            assert_eq!(target.romfs, platform.romfs);
            assert_eq!(
                target.platform_root,
                PathBuf::from("/g/work/native-windows/state")
            );
            assert_eq!(
                target.logs_dir,
                PathBuf::from("/g/work/native-windows/logs")
            );
        }
        let xc2 = StorageLayout::native_windows_package("/g");
        assert_eq!(xc2.platform.executable, PathBuf::from("/g/xc2_boot.exe"));
        assert!(!xc2.artifacts_are_isolated());
    }
}
