// SPDX-License-Identifier: GPL-3.0-or-later
//! Composition root.
//!
//! This is the only module that names a concrete execution backend and constructs the UNBURGER
//! provider. It performs read-only discovery and hands *view models* to the widget layer. It
//! contains no process-construction call, no Proton path and no Python path: runner discovery is
//! done by `launcher-core`, and the provider's optional interpreter is only used by mutation APIs
//! that the read-only UI never calls.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use launcher_core::backend::native_linux::NativeLinuxBackend;
use launcher_core::backend::native_windows::NativeWindowsBackend;
use launcher_core::backend::proton::ProtonBackend;
use launcher_core::backend::selection::{self, CompatSelection};
use launcher_core::backend::xb1_native::Xb1NativeBackend;
use launcher_core::backend::xb3_native::Xb3NativeBackend;
use launcher_core::backend::xcx_native::XcxNativeBackend;
use launcher_core::backend::{BackendId, ExecutionBackend, InstallKind, LaunchRequest};
use launcher_core::config::install_config::{config_path as launcher_config_path, LauncherConfig};
use launcher_core::config::PlatformSettings;
use launcher_core::game::GameKind;
use launcher_core::proton_manager::UreqTransport;
use launcher_core::proton_manager::{ProtonPaths, UpdateMode, XdgRoots};
use launcher_core::setup::{
    bundled_managed_python, find_native_python, SetupRequest, TranslationHook,
};
use launcher_core::storage::StorageLayout;
use launcher_core::voice::{
    fetch_and_install, VoiceDownloadConfig, VoiceManager, OFFICIAL_VOICE_URL,
};
use launcher_unburger::ips::read_nso_build_id;
use launcher_unburger::{
    CompatibilityContext, GithubRelease, UnburgerPaths, UnburgerProvider, Xb3CompatibilityContext,
    Xb3Paths, Xb3Provider, TARGET_GAME_VERSION,
};

use crate::model::{
    ConfigView, InstallState, ProtonManagerView, TranslationView, Xb1InstalledView,
    Xb3InstalledView, XcxInstalledView,
};

/// Inert absolute path used while no installation is chosen. It cannot be the process working
/// directory, so no read or write silently treats the current directory as an install root.
pub const UNCONFIGURED_ROOT: &str = "/xenoblade-launcher-unconfigured-no-install-root";

/// Everything the shell needs to build its view models. `backend` is a trait object so widgets
/// cannot depend on a concrete Proton/UMU type.
pub struct GuiServices {
    pub layout: StorageLayout,
    /// The native ELF layout. Shared dump/mods/saves are identical to [`Self::layout`]; only the
    /// executable, manifest, logs and state root differ.
    pub native_layout: StorageLayout,
    /// The native Windows PE layout. Shared dump/mods/saves are again identical; the executable
    /// is `<title>_boot.exe`, the manifest is `build/native-windows/install-manifest.json` and
    /// the state root is `work/native-windows/state`.
    pub windows_layout: StorageLayout,
    pub request: LaunchRequest,
    /// Trait object so widgets cannot depend on a concrete Proton/UMU type. `Arc` lets the Play
    /// service borrow the same backend while the GUI keeps it for plan previews.
    pub backend: Option<Arc<dyn ExecutionBackend>>,
    /// The native backend is always constructible; its capability probe decides whether the
    /// selected install has a native ELF and a completed native link.
    pub native_backend: Arc<dyn ExecutionBackend>,
    /// The native Windows backend. It is constructible on every host; the capability probe
    /// decides whether this install carries a linked PE.
    pub windows_backend: Arc<dyn ExecutionBackend>,
    /// The backend resolved from an explicit stored choice, then the legacy launcher-wide key,
    /// then the fresh default. Environment `XC2_EXECUTION_BACKEND` overrides it for one run.
    pub preferred_backend: BackendId,
    /// When true, a rescan preserves this backend instead of re-discovering the host runner.
    /// Tests inject a fake backend and set this; production constructors leave it false so the
    /// managed runner installed by Setup is picked up without a restart.
    pub backend_locked: bool,
    /// The single resolved compatibility selection (backend, version, per-install prefix). The
    /// Compatibility page renders it; Play/Setup/prefill use the same one.
    pub compat: Option<CompatSelection>,
    pub translation: TranslationView,
    pub config: ConfigView,
    pub compatibility: CompatibilityContext,
    pub proton: ProtonManagerView,
    /// Resolved managed-runner paths; the download session needs them and the view does not.
    pub proton_paths: ProtonPaths,
    /// False when `XC2_OFFLINE` is set; network controls stay disabled with a concrete reason.
    pub network_allowed: bool,
    pub host_is_linux: bool,
    pub install_root: PathBuf,
    /// The payload root (the checkout, or `<install>/app` in a package).
    pub payload_root: PathBuf,
    /// A native Linux interpreter, or an empty path when none was found. The doctor turns an
    /// empty path into `PythonMissing`; it is never replaced by a Windows `python.exe`.
    pub python: PathBuf,
    /// True only when `XC2_INSTALL_ROOT` (or an explicit picker) chose the root. Setup refuses to
    /// treat the process working directory as consent.
    pub install_root_explicit: bool,
    /// Where the launcher is in choosing an installation. `Unconfigured` is the normal first run.
    pub install_state: InstallState,
    /// The launcher-side document that remembers chosen locations (XDG config, not game data).
    pub launcher_config_path: PathBuf,
    /// Non-fatal problems reading the launcher config; shown as a neutral recovery hint.
    pub config_errors: Vec<String>,
    /// How the current process should re-execute itself. `None` in headless/tests prevents the
    /// restart control from spawning the test binary.
    pub restart_launch: Option<launcher_core::app_service::RestartLaunch>,
    /// The profile this composition root was built for. Every path, layout and readiness value in
    /// this struct belongs to this game; a root from another game is never silently adopted.
    pub selected_game: GameKind,
}

impl GuiServices {
    /// Read-only host discovery. The install root comes from `XC2_INSTALL_ROOT`, otherwise from
    /// the remembered launcher configuration. With neither, the launcher starts
    /// [`InstallState::Unconfigured`]: the working directory is never used as a root.
    pub fn detect() -> Self {
        let xdg = XdgRoots::from_environment();
        // One-time, read-only migration from earlier launcher directory names. The old tree is
        // kept; the canonical directory is used only when it does not already exist. This is a
        // production entry point, so tests (which pass an explicit XDG root) never touch the
        // real user directories.
        let _migrations = xdg.migrate_legacy_launcher_dirs();
        let config_path = launcher_config_path(&xdg);
        let env_root = env::var_os("XC2_INSTALL_ROOT")
            .map(PathBuf::from)
            .or_else(|| {
                // Advanced override: a bare folder argument. Anything that is not an existing
                // directory (a desktop-file flag or a stray URI) is ignored.
                env::args_os()
                    .nth(1)
                    .map(PathBuf::from)
                    .filter(|path| path.is_dir())
            });
        Self::detect_inner(config_path, env_root, xdg)
    }

    /// Deterministic helper for tests: read this config file, ignore the environment override.
    /// The remembered location is returned as [`InstallState::Locating`] so the caller can decide
    /// when to run the asynchronous validation.
    pub fn detect_with_config(config_path: PathBuf) -> Self {
        let xdg = XdgRoots::from_environment();
        Self::detect_inner(config_path, None, xdg)
    }

    /// A validated, explicitly chosen root. Used by the picker, import and change-location paths
    /// after [`evaluate_install_root`] returned `Ready`.
    pub fn for_root(root: PathBuf, explicit: bool) -> Self {
        let xdg = XdgRoots::from_environment();
        let config_path = launcher_config_path(&xdg);
        Self::for_root_with_config(root, explicit, config_path, xdg)
    }

    /// Same as [`Self::for_root`], but reads the persisted backend choice from the caller's
    /// launcher document instead of the process-wide XDG default. A restored session or a test
    /// fixture must not inherit an unrelated user configuration. The game defaults to XB2 for
    /// callers that do not know a profile; the shell always uses [`Self::for_game_root_with_config`].
    pub fn for_root_with_config(
        root: PathBuf,
        explicit: bool,
        config_path: PathBuf,
        xdg: XdgRoots,
    ) -> Self {
        Self::for_game_root_with_config(root, GameKind::Xc2, explicit, config_path, xdg)
    }

    /// A validated root **for one game**. The selected game is carried on the composition root so
    /// the shell never has to infer it from a possibly-stale global `install_root`.
    pub fn for_game_root_with_config(
        root: PathBuf,
        game: GameKind,
        explicit: bool,
        config_path: PathBuf,
        xdg: XdgRoots,
    ) -> Self {
        Self::build(
            root.clone(),
            game,
            explicit,
            InstallState::Ready(root),
            config_path,
            Vec::new(),
            xdg,
        )
    }

    /// The normal first-run state. No filesystem location is read as a root.
    pub fn unconfigured() -> Self {
        let xdg = XdgRoots::from_environment();
        let _migrations = xdg.migrate_legacy_launcher_dirs();
        let config_path = launcher_config_path(&xdg);
        Self::unconfigured_at(config_path, xdg)
    }

    /// First-run state with an explicit config path (tests use a `/tmp` file).
    pub fn unconfigured_at(config_path: PathBuf, xdg: XdgRoots) -> Self {
        let selected_game = LauncherConfig::load(&config_path)
            .config
            .active_game_kind()
            .unwrap_or_default();
        Self::unconfigured_for_game_at(selected_game, config_path, xdg)
    }

    /// First-run / no-root state for one explicit profile. The library still shows every title;
    /// this profile simply has no root of its own yet.
    pub fn unconfigured_for_game_at(game: GameKind, config_path: PathBuf, xdg: XdgRoots) -> Self {
        Self::build(
            PathBuf::from(UNCONFIGURED_ROOT),
            game,
            false,
            InstallState::Unconfigured,
            config_path,
            Vec::new(),
            xdg,
        )
    }

    fn detect_inner(config_path: PathBuf, env_root: Option<PathBuf>, xdg: XdgRoots) -> Self {
        let mut load = LauncherConfig::load(&config_path);
        // Recover game -> root bindings from metadata already inside each install tree. This
        // repairs a legacy/duplicated record in memory; a readable document is persisted once so
        // the next start does not need to repair again. Malformed documents are never rewritten.
        let repair = load.config.repair_install_bindings();
        if repair.changed && load.errors.is_empty() {
            let _ = load.config.save(&config_path);
        }
        if let Some(root) = env_root {
            let identified = launcher_core::config::install_config::identify_install_game(&root);
            let selected_game = identified
                .game
                .or_else(|| load.config.active_game_kind())
                .unwrap_or_default();
            let state = evaluate_install_root(&root);
            return if state.is_ready() {
                let ready_root = state.path().unwrap_or(&root).to_path_buf();
                Self::build(
                    ready_root,
                    selected_game,
                    true,
                    state,
                    config_path,
                    load.errors,
                    xdg,
                )
            } else {
                Self::build(
                    PathBuf::from(UNCONFIGURED_ROOT),
                    selected_game,
                    false,
                    state,
                    config_path,
                    load.errors,
                    xdg,
                )
            };
        }

        // The active profile is explicit, or the one bound to the legacy remembered root. Never
        // infer it by scanning arbitrary install records: a duplicated XB2->XB3 record would
        // make XB2 the selected game while the root stayed XB3.
        let selected_game = load
            .config
            .active_game_kind()
            .or_else(|| {
                let root = load.config.selected_root()?;
                load.config
                    .installs
                    .iter()
                    .find(|record| record.path == root)
                    .and_then(|record| GameKind::from_id(&record.game))
            })
            .unwrap_or_default();
        let root = load
            .config
            .root_for(selected_game.id())
            .map(PathBuf::from)
            .or_else(|| {
                // The legacy global mirror is only a fallback for documents written before
                // `active_game`/`game_roots` existed. When an explicit active profile has no
                // valid binding, its old mirror must not resurrect the other game's root.
                load.config
                    .active_game
                    .is_none()
                    .then(|| load.config.selected_root().map(PathBuf::from))
                    .flatten()
            });
        match root {
            Some(root) => Self::build(
                PathBuf::from(UNCONFIGURED_ROOT),
                selected_game,
                false,
                InstallState::Locating { path: root },
                config_path,
                load.errors,
                xdg,
            ),
            None => Self::build(
                PathBuf::from(UNCONFIGURED_ROOT),
                selected_game,
                false,
                InstallState::Unconfigured,
                config_path,
                load.errors,
                xdg,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        install_root: PathBuf,
        selected_game: GameKind,
        install_root_explicit: bool,
        install_state: InstallState,
        launcher_config_path: PathBuf,
        config_errors: Vec<String>,
        xdg: XdgRoots,
    ) -> Self {
        let home = Some(xdg.home.clone());
        let managed_override = env::var_os("XC2_PROTON_ROOT").map(PathBuf::from);
        let proton_paths = match &managed_override {
            Some(root) => ProtonPaths::with_managed_root(xdg.clone(), root.clone()),
            None => ProtonPaths::new(xdg.clone()),
        };
        // Advanced overrides. The default is always the per-install prefix and the managed
        // GE-Proton runner; Steam is only selected when the player explicitly asks for it. An
        // invalid (relative) prefix is ignored rather than pointed outside the install by mistake.
        let custom_prefix = env::var_os("XC2_WINE_PREFIX")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        let steam_explicit = env::var("XC2_COMPAT_BACKEND")
            .map(|value| value.eq_ignore_ascii_case("steam"))
            .unwrap_or(false);
        let settings = PlatformSettings {
            wine_prefix: custom_prefix,
            steam_explicit,
            // The manager and the backend must resolve the same root even when XdgRoots was
            // built from an explicit test root rather than the environment.
            managed_proton_root: Some(proton_paths.managed_root.clone()),
            ..PlatformSettings::default()
        };
        // One per-install prefix: `<install>/compatdata/pfx` (Advanced may override it). It is
        // never the legacy global `~/.local/share/fefw-recomp/proton`.
        let prefix = selection::prefix_path(&install_root, settings.wine_prefix.as_deref());
        let layout = StorageLayout::proton_package(&install_root, prefix);
        let native_layout = StorageLayout::native_package_for(selected_game, &install_root);
        let windows_layout =
            StorageLayout::native_windows_package_for(selected_game, &install_root);
        let native_backend: Arc<dyn ExecutionBackend> = match selected_game {
            GameKind::Xc3 => Arc::new(Xb3NativeBackend::new()),
            GameKind::Xc2 => Arc::new(NativeLinuxBackend::new()),
            GameKind::Xc1 => Arc::new(Xb1NativeBackend::new()),
            GameKind::Xcx => Arc::new(XcxNativeBackend::new()),
        };
        let windows_backend: Arc<dyn ExecutionBackend> = Arc::new(NativeWindowsBackend::new());
        let stored_mode = LauncherConfig::load(&launcher_config_path)
            .config
            .execution_mode(selected_game, cfg!(target_os = "linux"));
        let preferred_backend = env::var("XC2_EXECUTION_BACKEND")
            .ok()
            .and_then(|value| BackendId::parse(&value))
            .unwrap_or(stored_mode.backend);
        // XB1, XB3 and XBX have no Windows/Zig target. A command-line override must not point any
        // of them at an XC2 executable. The replacement is the host's native target.
        let preferred_backend =
            if preferred_backend == BackendId::Proton && !selected_game.supports_proton() {
                if cfg!(target_os = "linux") {
                    BackendId::NativeLinux
                } else {
                    BackendId::NativeWindows
                }
            } else {
                preferred_backend
            };
        let target = layout.launch_target(InstallKind::Package);

        let config_text = fs::read_to_string(&layout.shared.config).ok();
        let config = match &config_text {
            Some(text) => ConfigView::from_text(layout.shared.config.clone(), text),
            None => ConfigView::unavailable(
                layout.shared.config.clone(),
                format!(
                    "{} was not found; the configuration view stays empty until Setup writes it",
                    layout.shared.config.display()
                ),
            ),
        };

        let mut request = launcher_core::config::launch::read_request(
            &layout.shared.config,
            &layout.shared.launch_env,
        )
        .unwrap_or_default();
        request.sched = LauncherConfig::load(&launcher_config_path)
            .config
            .sched_policy_for(selected_game.id());

        let proton_snapshot =
            env::var_os("XC2_PROTON_RELEASES_JSON").and_then(|path| fs::read_to_string(path).ok());
        let proton = ProtonManagerView::load(
            &proton_paths,
            UpdateMode::Notify,
            proton_snapshot.as_deref(),
            false,
        );
        let options = settings.proton_options(install_root.clone(), home);
        let compat = selection::resolve(&options.selection_inputs(&install_root)).ok();
        let backend: Option<Arc<dyn ExecutionBackend>> = ProtonBackend::discover(&options, &target)
            .ok()
            .map(|backend| Arc::new(backend) as Arc<dyn ExecutionBackend>);

        let payload_root = env::var_os("XC2_PAYLOAD_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                launcher_core::setup::InstallLayout::resolve(&install_root).payload_root
            });
        let python = match env::var_os("XC2_PYTHON").filter(|value| !value.is_empty()) {
            Some(value) => PathBuf::from(value),
            None => bundled_managed_python()
                .or_else(|| find_native_python(None, true))
                .unwrap_or_default(),
        };
        // The interpreter is unused by `ui_model`; the read-only UI never installs or patches.
        let unburger_paths = UnburgerPaths::new(&install_root, payload_root.clone());
        let unburger_manifest = unburger_paths.manifest.clone();
        let provider = UnburgerProvider::new(unburger_paths, python.clone());
        let releases = load_release_snapshot();
        let main_build_id =
            read_nso_build_id(&layout.shared.exefs.join("main")).unwrap_or_default();
        // The compatibility facts name the selected title's own version and the installed ExeFS
        // Build ID; the providers validate their own target Build ID separately.
        let compatibility = CompatibilityContext {
            game_version: selected_game.profile().required_game_version().into(),
            main_build_id: main_build_id.clone(),
            patched_exefs_sha256: None,
        };
        let translation = match selected_game {
            GameKind::Xc2 => {
                let mut view = TranslationView::from_provider(&provider, &releases, &compatibility);
                // Installed evidence is authoritative and independent of the provider/release
                // index: a failed provider must not rewrite an installed mod as "missing".
                view.installed_on_disk =
                    launcher_unburger::manifest::read_unburger(&unburger_manifest)
                        .installed
                        .map(|installed| installed.version);
                view
            }
            GameKind::Xc3 => {
                let manifest =
                    launcher_unburger::xb3::read_manifest(&Xb3Paths::new(&install_root).manifest);
                let installed = manifest.installed.map(|installed| Xb3InstalledView {
                    version: installed.version,
                    release_tag: installed.release_tag,
                    enabled: installed.enabled,
                    required_language: installed.required_language,
                });
                TranslationView::for_xb3(installed, true)
            }
            // XB1 DE uses its own provider, release repository and manifest. Setup installs the
            // selected official or local archive before the native lift, so the staged IPS is part
            // of the bytes `xc1_boot` links.
            GameKind::Xc1 => {
                let manifest = launcher_unburger::xb1::read_manifest(
                    &launcher_unburger::Xb1Paths::new(&install_root).manifest,
                );
                let installed = manifest.installed.map(|installed| Xb1InstalledView {
                    version: installed.version,
                    release_tag: installed.release_tag,
                    enabled: installed.enabled,
                    required_language: installed.required_language,
                });
                TranslationView::for_xb1(installed, true)
            }
            // XBX uses its own provider and manifest with the same Switch 2 archive shape.
            GameKind::Xcx => {
                let manifest = launcher_unburger::xcx::read_manifest(
                    &launcher_unburger::XcxPaths::new(&install_root).manifest,
                );
                let installed = manifest.installed.map(|installed| XcxInstalledView {
                    version: installed.version,
                    release_tag: installed.release_tag,
                    enabled: installed.enabled,
                    required_language: installed.required_language,
                });
                TranslationView::for_xcx(installed, true)
            }
        };
        let restart_launch = launcher_core::app_service::RestartLaunch::current_process(
            install_root_explicit.then_some(install_root.as_path()),
        )
        .ok();

        Self {
            layout,
            native_layout,
            windows_layout,
            request,
            backend,
            native_backend,
            windows_backend,
            preferred_backend,
            backend_locked: false,
            compat,
            translation,
            config,
            compatibility,
            proton,
            proton_paths,
            network_allowed: env::var_os("XC2_OFFLINE").is_none(),
            host_is_linux: cfg!(target_os = "linux"),
            install_root,
            payload_root,
            python,
            install_root_explicit,
            install_state,
            launcher_config_path,
            config_errors,
            restart_launch,
            selected_game,
        }
    }

    /// Deterministic, no-environment constructor used by tests and by the headless smoke test.
    /// Offline by default so a test can never start a network mutation by accident. The provided
    /// root is treated as a **validated** location (tests supply their own fixture), while
    /// `install_root_explicit` stays `false`: a fixture root is not the player's consent.
    pub fn headless(install_root: PathBuf) -> Self {
        let layout = StorageLayout::proton_package(
            &install_root,
            selection::prefix_path(&install_root, None),
        );
        let native_layout = StorageLayout::native_package(&install_root);
        let windows_layout = StorageLayout::native_windows_package(&install_root);
        let proton_paths = ProtonPaths::with_managed_root(
            XdgRoots::resolve(&install_root, None, None, None, None),
            install_root.join("proton"),
        );
        let mut translation = TranslationView::unavailable(
            "UNBURGER provider is not initialised in this headless session",
        );
        // Read-only installed evidence remains visible even when the provider is not wired.
        translation.installed_on_disk = launcher_unburger::manifest::read_unburger(
            &UnburgerPaths::new(
                &install_root,
                launcher_core::setup::InstallLayout::resolve(&install_root).payload_root,
            )
            .manifest,
        )
        .installed
        .map(|installed| installed.version);
        Self {
            layout,
            native_layout,
            windows_layout,
            request: LaunchRequest::default(),
            backend: None,
            native_backend: Arc::new(NativeLinuxBackend::new()),
            windows_backend: Arc::new(NativeWindowsBackend::new()),
            preferred_backend: BackendId::Proton,
            backend_locked: false,
            compat: None,
            translation,
            config: ConfigView::unavailable(install_root.join("nxrt.ini"), "nxrt.ini not loaded"),
            compatibility: CompatibilityContext {
                game_version: TARGET_GAME_VERSION.into(),
                main_build_id: String::new(),
                patched_exefs_sha256: None,
            },
            proton: ProtonManagerView::empty(install_root.join("proton")),
            proton_paths,
            network_allowed: false,
            host_is_linux: cfg!(target_os = "linux"),
            payload_root: launcher_core::setup::InstallLayout::resolve(&install_root).payload_root,
            python: PathBuf::new(),
            install_root_explicit: false,
            install_state: InstallState::Ready(install_root.clone()),
            launcher_config_path: install_root.join("launcher-config.json"),
            config_errors: Vec::new(),
            restart_launch: None,
            install_root,
            selected_game: GameKind::Xc2,
        }
    }
}

/// Rebuild install-derived state after Setup/recompile wrote new files. The XDG roots and (when
/// supplied) a test backend are carried over from the live session; everything else is re-read
/// from the install root, so the managed runner/config/manifest installed during Setup is seen
/// without restarting the launcher.
pub fn rescan_for_root(
    root: PathBuf,
    game: GameKind,
    explicit: bool,
    state: InstallState,
    launcher_config_path: PathBuf,
    xdg: XdgRoots,
    locked_backend: Option<Arc<dyn ExecutionBackend>>,
) -> GuiServices {
    let mut services = GuiServices::build(
        root,
        game,
        explicit,
        state,
        launcher_config_path,
        Vec::new(),
        xdg,
    );
    if let Some(backend) = locked_backend {
        services.backend = Some(backend);
        services.backend_locked = true;
    }
    services
}

/// Count of metadata probes performed by [`evaluate_install_root`] in this process.
///
/// The widget layer must never advance this while drawing: the library readiness is cached and
/// only explicit lifecycle points re-probe. Tests use it to assert that bound directly instead of
/// guessing from wall-clock time.
static INSTALL_ROOT_PROBES: AtomicUsize = AtomicUsize::new(0);

/// Number of [`evaluate_install_root`] metadata reads so far. Diagnostic/test helper; it is one
/// relaxed atomic increment per probe and has no effect on launcher behaviour.
pub fn install_root_probe_count() -> usize {
    INSTALL_ROOT_PROBES.load(Ordering::Relaxed)
}

/// Validate a candidate installation directory. This performs only a metadata read; it never
/// creates, moves or writes anything. Used by the picker task and by the startup restore.
pub fn evaluate_install_root(path: &std::path::Path) -> InstallState {
    if path.as_os_str().is_empty() {
        return InstallState::Unconfigured;
    }
    let _ = INSTALL_ROOT_PROBES.fetch_add(1, Ordering::Relaxed);
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => InstallState::Ready(path.to_path_buf()),
        Ok(_) => InstallState::Invalid {
            reason: format!("{} is a file, not a folder", path.display()),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => InstallState::Unavailable {
            path: path.to_path_buf(),
            reason: "the folder does not exist or the drive is not mounted".into(),
        },
        Err(error) => InstallState::Unavailable {
            path: path.to_path_buf(),
            reason: error.to_string(),
        },
    }
}

/// Read an optional, already-fetched GitHub releases JSON document. The GUI never performs the
/// request; this keeps release discovery in the setup/service layer.
fn load_release_snapshot() -> Vec<GithubRelease> {
    let Some(path) = env::var_os("XC2_UNBURGER_RELEASES_JSON") else {
        return Vec::new();
    };
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

/// The Setup translation stage, supplied to `launcher-core` as a trait object.
///
/// `launcher-core` cannot depend on `launcher-unburger` (the dependency points the other way), so
/// the composition root owns this adapter. It constructs a provider on the Setup worker thread
/// from the request, which keeps the provider's non-`Sync` HTTP/runner handles out of the GUI
/// state. Each title's provider performs its own pre-lift step; the adapter never guesses.
pub struct UnburgerSetupHook {
    /// The exact choice made on the Setup page. `Original` never installs a mod.
    pub selection: crate::model::TranslationSelection,
    /// Install and activate the official English voice-subtitle JSON in the same Setup run.
    pub voice: bool,
    /// Which provider drives the step. XB2, XB3, XB1 and XBX share the "IPS before lift" contract
    /// but not the package format, the Build ID or the patcher, so the hook never guesses.
    pub game: launcher_core::game::GameKind,
}

impl TranslationHook for UnburgerSetupHook {
    /// XB1 and XBX stage the provider payload under `mods/`; their lift step is what writes
    /// `build/exefs-patched`, so the resume evidence is the installed provider manifest. The
    /// other titles keep the upstream patch-state check.
    fn is_prepared(&self, request: &SetupRequest) -> bool {
        match self.game {
            launcher_core::game::GameKind::Xc1 => {
                let paths = launcher_unburger::Xb1Paths::new(request.install_root.clone());
                let report = launcher_unburger::validate_xb1(&paths);
                report.installed_version.is_some() && report.problems.is_empty()
            }
            launcher_core::game::GameKind::Xcx => {
                let paths = launcher_unburger::XcxPaths::new(request.install_root.clone());
                let report = launcher_unburger::validate_xcx(&paths);
                report.installed_version.is_some() && report.problems.is_empty()
            }
            _ => request
                .install_root
                .join("build")
                .join("exefs-patched")
                .join("m3_state.json")
                .is_file(),
        }
    }

    fn prepare_before_lift(
        &self,
        request: &SetupRequest,
        log: &mut dyn std::io::Write,
    ) -> Result<(), String> {
        if self.selection.uses_translation() {
            match self.game {
                launcher_core::game::GameKind::Xc2 => {
                    install_translation(request, log, &self.selection)?
                }
                launcher_core::game::GameKind::Xc3 => {
                    install_xb3_translation(request, log, &self.selection)?
                }
                launcher_core::game::GameKind::Xc1 => {
                    install_xb1_translation(request, log, &self.selection)?
                }
                launcher_core::game::GameKind::Xcx => {
                    install_xcx_translation(request, log, &self.selection)?
                }
            }
        }
        if self.voice {
            install_voice(request, log)?;
        }
        Ok(())
    }
}

/// The XB3 half of the pre-lift step. `Xb3Provider::install` extracts the mod, enables it, sets
/// the Japanese slot and runs the upstream patcher over `build/exefs-patched`; a `LocalArchive`
/// selection is validated against the installed `main` Build ID exactly like a downloaded one.
fn install_xb3_translation(
    request: &SetupRequest,
    log: &mut dyn std::io::Write,
    selection: &crate::model::TranslationSelection,
) -> Result<(), String> {
    let paths = Xb3Paths::new(request.install_root.clone());
    let exefs = paths.exefs_source();
    let main = exefs.join("main");
    let build_id = read_nso_build_id(&main).ok_or_else(|| {
        format!(
            "UNBURGER needs the ingested XB3 ExeFS main module; {} could not be read",
            main.display()
        )
    })?;
    let context = Xb3CompatibilityContext::new(build_id.clone());
    let provider = Xb3Provider::new(paths, request.python.clone(), request.payload_root.clone());
    let _ = writeln!(
        log,
        "translation: selecting XB3 UNBURGER package ({}) for main Build ID {build_id}",
        selection.label()
    );
    let package = provider
        .select(&selection.to_xb3_choice(), &context)
        .map_err(|error| format!("XB3 UNBURGER selection failed: {error}"))?;
    let _ = writeln!(
        log,
        "translation: selected {} ({} bytes, source {})",
        package.path.display(),
        package.validated.archive_bytes,
        package.source
    );
    let outcome = provider
        .install(&package, true)
        .map_err(|error| format!("XB3 UNBURGER install failed: {error}"))?;
    if !outcome.installed.enabled {
        return Err(
            "XB3 UNBURGER installed but is not enabled; refusing to lift a vanilla ExeFS".into(),
        );
    }
    let _ = writeln!(
        log,
        "translation: installed XB3 {} enabled={} language={} patched_state={:?}",
        outcome.installed.version,
        outcome.installed.enabled,
        outcome.installed.required_language,
        outcome.patch
    );
    Ok(())
}

/// The XB1 DE half of the pre-lift step. The provider validates the archive against the
/// ingested `main` Build ID, stages the RomFS override and IPS under `mods/UNBURGER` and switches
/// the Japanese slot. The lift step then applies the IPS to the staging ExeFS before the native
/// link, so `xc1_boot` is built from the translated bytes.
fn install_xb1_translation(
    request: &SetupRequest,
    log: &mut dyn std::io::Write,
    selection: &crate::model::TranslationSelection,
) -> Result<(), String> {
    let paths = launcher_unburger::Xb1Paths::new(request.install_root.clone());
    let main = paths.exefs.join("main");
    let build_id = read_nso_build_id(&main).ok_or_else(|| {
        format!(
            "UNBURGER needs the ingested XB1 DE ExeFS main module; {} could not be read",
            main.display()
        )
    })?;
    let provider = launcher_unburger::Xb1Provider::new(paths.clone());
    let _ = writeln!(
        log,
        "translation: selecting XB1 DE UNBURGER package ({}) for main Build ID {build_id}",
        selection.label(),
    );
    let package = provider
        .select(&selection.to_xb1_choice(), Some(&build_id))
        .map_err(|error| format!("XB1 DE UNBURGER selection failed: {error}"))?;
    let _ = writeln!(
        log,
        "translation: selected {} ({} bytes, source {})",
        package.path.display(),
        package.validated.archive_bytes,
        package.source
    );
    let outcome = provider
        .install(&package, true)
        .map_err(|error| format!("XB1 DE UNBURGER install failed: {error}"))?;
    if !outcome.installed.enabled {
        return Err(
            "XB1 DE UNBURGER installed but is not enabled; refusing to continue with a vanilla ExeFS"
                .into(),
        );
    }
    for warning in &outcome.warnings {
        let _ = writeln!(log, "translation: warning: {warning}");
    }
    let _ = writeln!(
        log,
        "translation: installed XB1 DE {} enabled={} language={} ips={:?}",
        outcome.installed.version,
        outcome.installed.enabled,
        outcome.installed.required_language,
        outcome.installed.ips.len()
    );
    Ok(())
}

/// The XBX half of the pre-lift step. The provider validates the archive against the ingested
/// `main` Build ID, stages the RomFS override and IPS under `mods/UNBURGER` and selects the
/// Japanese slot. The lift step then applies the IPS to the staging ExeFS before the native link.
fn install_xcx_translation(
    request: &SetupRequest,
    log: &mut dyn std::io::Write,
    selection: &crate::model::TranslationSelection,
) -> Result<(), String> {
    let paths = launcher_unburger::XcxPaths::new(request.install_root.clone());
    let main = paths.exefs.join("main");
    let build_id = read_nso_build_id(&main).ok_or_else(|| {
        format!(
            "UNBURGER needs the ingested XBX ExeFS main module; {} could not be read",
            main.display()
        )
    })?;
    let provider = launcher_unburger::XcxProvider::new(paths.clone());
    let _ = writeln!(
        log,
        "translation: selecting XBX UNBURGER package ({}) for main Build ID {build_id}",
        selection.label(),
    );
    let package = provider
        .select(&selection.to_xcx_choice(), Some(&build_id))
        .map_err(|error| format!("XBX UNBURGER selection failed: {error}"))?;
    let _ = writeln!(
        log,
        "translation: selected {} ({} bytes, source {})",
        package.path.display(),
        package.validated.archive_bytes,
        package.source
    );
    let outcome = provider
        .install(&package, true)
        .map_err(|error| format!("XBX UNBURGER install failed: {error}"))?;
    if !outcome.installed.enabled {
        return Err(
            "XBX UNBURGER installed but is not enabled; refusing to continue with a vanilla ExeFS"
                .into(),
        );
    }
    for warning in &outcome.warnings {
        let _ = writeln!(log, "translation: warning: {warning}");
    }
    let _ = writeln!(
        log,
        "translation: installed XBX {} enabled={} language={} ips={:?}",
        outcome.installed.version,
        outcome.installed.enabled,
        outcome.installed.required_language,
        outcome.installed.ips.len()
    );
    Ok(())
}

fn install_translation(
    request: &SetupRequest,
    log: &mut dyn std::io::Write,
    selection: &crate::model::TranslationSelection,
) -> Result<(), String> {
    let main = request.install_root.join("exefs").join("main");
    let build_id = read_nso_build_id(&main).ok_or_else(|| {
        format!(
            "UNBURGER needs the ingested ExeFS main module; {} could not be read",
            main.display()
        )
    })?;
    let context = CompatibilityContext {
        game_version: if launcher_unburger::ips::is_target_main(&build_id) {
            TARGET_GAME_VERSION.into()
        } else {
            "unknown".into()
        },
        main_build_id: build_id.clone(),
        patched_exefs_sha256: None,
    };
    let paths = UnburgerPaths::new(request.install_root.clone(), request.payload_root.clone());
    let provider = UnburgerProvider::new(paths, request.python.clone());
    let _ = writeln!(
        log,
        "translation: selecting UNBURGER package ({}) for main Build ID {build_id}",
        selection.label()
    );
    let package = provider
        .select(&selection.to_choice(), &context)
        .map_err(|error| format!("UNBURGER selection failed: {error}"))?;
    let _ = writeln!(
        log,
        "translation: selected {} ({} bytes, source {})",
        package.path.display(),
        package.validated.archive_bytes,
        package.source
    );
    let outcome = provider
        .install(&package, true)
        .map_err(|error| format!("UNBURGER install failed: {error}"))?;
    if !outcome.installed.enabled {
        return Err(
            "UNBURGER installed but is not enabled; refusing to lift a vanilla ExeFS".into(),
        );
    }
    let patched = outcome
        .installed
        .patched_exefs
        .as_ref()
        .map(|record| record.patched_state.clone())
        .unwrap_or_else(|| "<none>".into());
    let _ = writeln!(
        log,
        "translation: installed {} enabled={} language={} modules={:?} patched_state={patched}",
        outcome.installed.version,
        outcome.installed.enabled,
        outcome.installed.required_language,
        outcome.changed_modules
    );
    Ok(())
}

fn install_voice(request: &SetupRequest, log: &mut dyn std::io::Write) -> Result<(), String> {
    let manager = VoiceManager::for_install_root(&request.install_root);
    let replace = manager
        .pack_path(crate::model::UNBURGER_VOICE_STEM)
        .exists();
    let config = VoiceDownloadConfig {
        root: request.install_root.join("voice_subtitles"),
        url: OFFICIAL_VOICE_URL.to_string(),
        replace,
    };
    let result = fetch_and_install(&config, &UreqTransport)
        .map_err(|error| format!("voice subtitles install failed: {error}"))?;
    let status = manager
        .set_subtitles(true)
        .and_then(|_| manager.set_language(crate::model::UNBURGER_VOICE_STEM))
        .map_err(|error| format!("voice subtitle settings failed: {error}"))?;
    let _ = writeln!(
        log,
        "voice: installed {} (sha256 {}) files={} active={} text={}",
        crate::model::UNBURGER_VOICE_NAME,
        result.sha256,
        result.outcome.files,
        status.active_language,
        status.settings.subtitles
    );
    Ok(())
}
