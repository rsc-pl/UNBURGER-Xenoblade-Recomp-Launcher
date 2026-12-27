// SPDX-License-Identifier: GPL-3.0-or-later
//! Application state, update loop and shell composition.
//!
//! Update handlers only change view state, refresh read-only models, run native file pickers or
//! write the clipboard. They never execute a command and never touch a game file.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use iced::{Size, Subscription, Task};
use launcher_core::app_service::{
    PlayRunState, PlaySession, PlaySessionConfig, PlaySnapshot, RestartBlockers, RestartConsent,
    RestartManager,
};
use launcher_core::backend::effective_exefs;
use launcher_core::backend::{
    BackendId, CapabilityReport, ExecutionBackend, InstallKind, LaunchRequest, LaunchTarget,
};
use launcher_core::config::install_config::{
    config_path as default_launcher_config_path, now_unix, InstallRecord, LauncherConfig,
    WindowSize,
};
use launcher_core::config::writer::{write_settings, SettingEdit, SettingsPaths};
use launcher_core::locale::LocaleCatalog;
use launcher_core::mods::{ModsError, ModsManager, ModsSnapshot, MoveDirection};
use launcher_core::proton_manager::{
    ProtonConsent, ProtonInstallSession, ProtonInstallSnapshot, ProtonPaths, XdgRoots,
};
use launcher_core::setup::cache::ShaderCachePolicy;
use launcher_core::setup::dump::{self, DumpReport};
use launcher_core::setup::native_artifacts;
use launcher_core::setup::{
    bundled_managed_python, detect_existing_install, detect_existing_nup_dump, find_native_python,
    plan_import, restore_install_input_for_target, BootstrapSource, GameInput, InstallInputState,
    InstallLayout, MaintenanceAction, MaintenanceScope, NativeLinuxSetup, NupRunState, NupSession,
    NupSessionConfig, NupSnapshot, SetupMode, SetupRequest, SetupRunOptions, SetupRunState,
    SetupSession, SetupSessionConfig, SetupSnapshot, TranslationHook,
};
use launcher_core::shell::{self, CommandOpener, RecordedReport};
use launcher_core::storage::StorageLayout;
use launcher_core::texture_packs::{TexturePackPaths, TexturePackSnapshot, TexturePacksManager};
use launcher_core::updates::{
    LauncherReleaseRunState, LauncherReleaseSession, UpdateConsent, GITHUB_RELEASES_PAGE,
    RELEASE_INDEX_ENV,
};
use launcher_core::upscaler::{
    dlss_components, dlss_install_plan, dlss_support as upscaler_dlss_support,
    files_status as upscaler_files_status, route as upscaler_route, DlssComponents, DlssSupport,
    UpscalerConsent, UpscalerKind, UpscalerSession, UpscalerSnapshot,
};
use launcher_core::voice::{
    VoiceDensity, VoiceDownloadConfig, VoiceDownloadSession, VoiceDownloadSnapshot,
    VoiceDownloadState, VoiceError, VoiceManager, VoiceStatus, OFFICIAL_VOICE_URL,
};
use launcher_core::xcx_character::PcId;
use launcher_unburger::{
    CompatibilityContext, UnburgerConsent, UnburgerInstallSession, UnburgerInstallSnapshot,
    UnburgerUpdateSession, UpdatePolicy, UpdateRequest, UpdateTarget, REPO_URL,
};

use crate::character_customization::CharacterCustomizationPage;
use crate::services::UnburgerSetupHook;

use crate::message::Message;
use crate::model::{
    backend_view, diagnostics_view_with_sources, existing_install_view, native_link_view,
    nup_import_plan, setup_checklist, BackendView, CompatibilityFacts, ConfigView,
    DiagnosticsSources, DiagnosticsView, ExistingInstallView, GameKind, GameLibraryEntry,
    ImportAvailability, InstallState, InstallationReadiness, LauncherReleasePage,
    LauncherUpdateSummary, ModsPage, NativeLinkView, NupImportDecision, NupImportPlan,
    OperationError, OverviewView, PlayAvailability, ProtonDownloadAvailability, ProtonManagerView,
    ReadinessCheck, SchedView, SettingsPage, SetupAvailability, SetupDispatch, SetupEvidence,
    SetupStepView, StatusMessage, StepState, TexturePacksPage, TranslationSelection,
    TranslationView, UnburgerDownloadAvailability, VoicePage, UNBURGER_MOD_NAME,
    UNBURGER_VOICE_NAME, UNBURGER_VOICE_STEM,
};
use crate::nav::Tab;
use crate::services::GuiServices;
use crate::theme::{GameTheme, ThemeTokens, UiPreferences};

/// Inputs that can change the rendered token set: resolved system tone, selected game skin and the
/// manual preferences. Used as the memoization key for [`App::tokens`].
type TokensCacheKey = (bool, GameKind, UiPreferences);

/// A `GuiServices`/`App` composition built by a validation task, waiting for the update handler.
/// The path is checked before use, so a result for a folder the player already changed (or a
/// profile switch during validation) is discarded.
struct PreparedApp {
    path: PathBuf,
    app: App,
    summary: Option<String>,
    /// The `pending_import` value the shell was built for. A late answer for a cancelled import
    /// must not install the import summary.
    import: bool,
}

#[derive(Default)]
struct PreparedAppSlot {
    path: Option<PathBuf>,
    prepared: Option<PreparedApp>,
}

type PreparedAppSlotHandle = Arc<Mutex<PreparedAppSlot>>;

/// Everything from the *current* shell needed to build the replacement context for a validated
/// root. Snapshotted before the worker starts; plain data, and `App` is `Send`.
struct RootApplyContext {
    prefs: UiPreferences,
    system_theme: iced::theme::Mode,
    tab: Tab,
    selected_game: GameKind,
    nup_sources: BTreeMap<String, PathBuf>,
    backend_locked: bool,
    backend_impl: Option<Arc<dyn ExecutionBackend>>,
    launcher_config_path: PathBuf,
    proton_roots: XdgRoots,
}

/// The game/root context a location validation was started under. A completion for another
/// profile, another root, or an older generation is stale and must be ignored.
#[derive(Clone, Debug)]
struct PendingValidation {
    path: PathBuf,
    game: GameKind,
    generation: u64,
}

/// Lock the prepared-app slot without panicking on a poisoned worker.
fn lock_prepared(slot: &PreparedAppSlotHandle) -> std::sync::MutexGuard<'_, PreparedAppSlot> {
    slot.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Paths chosen in Setup. They are view state only: choosing a folder does not read, move or
/// write anything. Setup consumes them when Start is pressed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SetupInputs {
    pub exefs: Option<PathBuf>,
    pub romfs: Option<PathBuf>,
    pub dump: Option<PathBuf>,
    pub nup: Option<PathBuf>,
    pub local_archive: Option<PathBuf>,
}

/// Immutable per-run view of the Setup choices. This is what the summary showed when Start was
/// pressed; the service request is built from the same values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupPlan {
    pub source: String,
    pub translation: TranslationSelection,
    pub voice: bool,
    pub game_language: String,
    pub proton: String,
    pub mode: SetupMode,
    /// The backend and compile target frozen at Start. Setup never substitutes the other one.
    pub backend: BackendId,
    pub build_target: &'static str,
}

pub struct App {
    pub tab: Tab,
    pub prefs: UiPreferences,
    pub system_theme: iced::theme::Mode,
    pub backend: BackendView,
    pub setup_mode: SetupMode,
    pub setup_inputs: SetupInputs,
    /// The game source this installation still carries. Derived from the install on every
    /// refresh, so a validated import survives navigation, a restart, a game switch and a
    /// maintenance action without asking the player to import again.
    pub install_input: InstallInputState,
    /// Steps a direct maintenance action asked to re-evaluate in the next Start. Empty for a
    /// normal Setup run; cleared as soon as the run is constructed.
    pub maintenance_force: Vec<&'static str>,
    /// Frozen choices captured when Start was pressed. Editing controls while a run is active is
    /// refused so the running request cannot silently diverge from what the summary showed.
    pub setup_plan: Option<SetupPlan>,
    pub setup_steps: Vec<SetupStepView>,
    pub translation: TranslationView,
    pub config: ConfigView,
    pub settings: SettingsPage,
    /// XBX character appearance drafts. The page is reachable only for a title whose profile
    /// declares the capability; the field stays idle otherwise.
    pub character_customization: CharacterCustomizationPage,
    /// Per-game CPU scheduling policy and the detected topology shown by the Graphics card.
    pub sched: SchedView,
    /// Settings search: filters by id, name, description and ini key.
    pub settings_query: String,
    pub diagnostics: DiagnosticsView,
    pub mods: ModsPage,
    /// Xenoblade 2 texture-pack view. Idle until the Mods page is opened with texture replacement
    /// enabled or the player presses rescan; startup never scans the texture folder.
    pub texture_packs: TexturePacksPage,
    pub voice: VoicePage,
    pub compatibility: CompatibilityFacts,
    /// The single resolved compatibility selection (backend/version/per-install prefix), shown on
    /// the Compatibility page and used by Play/Setup/prefill.
    pub compat: Option<launcher_core::backend::selection::CompatSelection>,
    pub proton: ProtonManagerView,
    pub native_link: NativeLinkView,
    /// Launcher-release state for the managed AppImage. The backend owns the check, download
    /// and replacement; this page only shows its snapshot.
    pub launcher_release: LauncherReleasePage,
    pub status: Option<StatusMessage>,
    /// The layout for the selected backend. [`Self::proton_layout`] and [`Self::native_layout`]
    /// keep both roots so switching backends never loses the other target's artifacts.
    pub layout: StorageLayout,
    pub proton_layout: StorageLayout,
    pub native_layout: StorageLayout,
    /// The native Windows PE layout, with its own manifest under `build/native-windows/`.
    pub windows_layout: StorageLayout,
    /// The backend selected on the Play page. Shared dump/mods/saves are backend-independent.
    pub selected_backend: BackendId,
    /// The game whose installation is active. XB3 is selectable (and remembered per game) but its
    /// Setup/Play path is explicitly not implemented; readiness says so instead of guessing.
    pub selected_game: GameKind,
    /// Remembered installations from the launcher document, one per `(game, path)`.
    pub game_installs: Vec<InstallRecord>,
    /// Authoritative game id -> install root. This is the only map the shell reads when it needs
    /// another profile's root; a record list with a duplicated/mislabelled entry cannot leak a
    /// root across titles.
    pub game_roots: BTreeMap<String, PathBuf>,
    /// Monotonic token for the current game/install context. Async completions carry the value
    /// they were started under; a completion from an older context is ignored.
    context_generation: u64,
    /// Validation context captured when an off-thread location check starts. Carried across a
    /// profile switch so a late answer for the old profile is recognised as stale.
    pending_validation: Option<PendingValidation>,
    /// Installed payload version read from `<payload_root>/PAYLOAD-VERSION` (never guessed).
    pub payload_version: Option<String>,
    /// Current logical window size. Restored from the launcher document at startup and remembered
    /// again when the window closes.
    pub window_size: Size,
    window_size_dirty: bool,
    /// Coarse phase advanced only by an operation poll tick. It drives the progress pulse while a
    /// worker is running and stops advancing when the shell is idle. Reduced motion holds it
    /// steady; it is view state and never persisted.
    animation_phase: u8,
    pub target: LaunchTarget,
    pub request: LaunchRequest,
    pub context: CompatibilityContext,
    pub install_root: PathBuf,
    pub host_is_linux: bool,
    /// Payload root (checkout or `<install>/app`); setup reads the engine from here.
    pub payload_root: PathBuf,
    /// A native interpreter resolved at startup, or an empty path (the doctor reports it).
    pub python: PathBuf,
    /// Setup requires an install root selected by the player; the current directory is not used
    /// as an implicit root.
    pub install_root_explicit: bool,
    /// Whether an installation has actually been chosen and validated. The welcome screen is
    /// shown whenever this is not `Ready`.
    pub install_state: InstallState,
    /// The one cached Play decision. Recomputed on explicit Refresh, successful Setup/recompile
    /// completion and Play end; never probed by the widget layer.
    pub readiness: InstallationReadiness,
    /// Readiness of every *other* remembered profile root, keyed by game id. `Some(ready)` after a
    /// synchronous lifecycle refresh (construction, explicit Refresh/rescan, a picker choice and a
    /// finished Setup); `None` while the boot task is still checking. The widget layer reads this
    /// map; it never stats a remembered root on a draw, an animation tick or a theme-only change.
    library_ready: BTreeMap<String, Option<bool>>,
    /// The one token set for the current (tone, skin, preferences) generation. `tokens()` is
    /// called from many widget helpers; caching it here keeps palette/scale work out of the
    /// per-row path without changing how any row is drawn.
    tokens_cache: Cell<Option<(TokensCacheKey, ThemeTokens)>>,
    /// Rebuild counter for [`Self::tokens`]. Test/diagnostic only; lets a hermetic test assert the
    /// token set is computed once per state generation rather than once per row.
    tokens_recomputations: Cell<u64>,
    /// Whole shell built by an off-thread validation task. Installing this instead of calling
    /// `GuiServices::for_root_with_config` + `App::new` on the event loop is what keeps a slow
    /// remembered mount from freezing the window when validation finishes.
    prepared_app: PreparedAppSlotHandle,
    /// DLC payload was observed during the last readiness probe (informational).
    pub dlc_present: bool,
    /// The launcher-side config document (XDG config, never inside the install).
    pub launcher_config_path: PathBuf,
    /// Neutral first-run / recovery sentence; never a red startup error.
    pub onboarding_notice: Option<String>,
    /// Read-only summary produced when an existing installation was imported.
    pub onboarding_import_summary: Option<String>,
    /// True when the next validation comes from "Import existing installation".
    pub pending_import: bool,
    /// Live Setup worker. Kept in `launcher-core`; the GUI only polls its snapshot.
    pub setup_session: Option<SetupSession>,
    pub setup_snapshot: Option<SetupSnapshot>,
    /// Game/root the live Setup worker was started for. A completion for another context is
    /// never allowed to rescan or mark the current profile ready.
    setup_context: Option<(GameKind, PathBuf)>,
    /// Background `.nup` verify/extract worker. The GUI only polls its snapshot; no filesystem
    /// reads and no extraction happen on the UI thread.
    pub nup_session: Option<NupSession>,
    pub nup_snapshot: Option<NupSnapshot>,
    /// Live Play worker. The only process construction lives in `launcher-core::app_service`;
    /// the GUI polls the snapshot and asks the service to start/stop.
    pub play_session: Option<PlaySession>,
    pub play_snapshot: Option<PlaySnapshot>,
    /// Game/root the live Play worker was started for; a completion from another profile never
    /// updates this shell's readiness or status.
    play_context: Option<(GameKind, PathBuf)>,
    play_finished_notified: bool,
    /// Read-only offer to reuse an existing install; Start is still required.
    pub existing_install: ExistingInstallView,
    /// Set only when the player pressed the import action. It makes the exact verified steps
    /// reusable for the next Start; it does not modify the install.
    pub import_accepted: bool,
    setup_finished_notified: bool,
    /// Live launcher-release worker. Created on the first launcher-release action so startup
    /// never reads the state file or hashes the running image.
    pub launcher_release_session: Option<LauncherReleaseSession>,
    launcher_release_finished_notified: bool,
    /// True from the moment an updater task starts until its terminal snapshot has been applied.
    /// The poll subscription reads this instead of the session's running flag, so a check that
    /// finishes before the first tick is still applied exactly once.
    launcher_release_watch: bool,
    /// Restart service. The view only asks it to spawn; it never builds a command line.
    pub restart_manager: Option<RestartManager>,
    /// True after the first press, before the explicit confirm press.
    pub restart_pending: bool,
    pub restart_notice: Option<String>,
    /// Managed GE-Proton paths and the live catalog/install worker. Production transport
    /// (`ProtonManager::new` -> the core HTTP transport) is constructed inside the session worker.
    pub proton_paths: ProtonPaths,
    pub proton_session: Option<ProtonInstallSession>,
    pub proton_snapshot: Option<ProtonInstallSnapshot>,
    proton_finished_notified: bool,
    /// Live UNBURGER release/install worker. Production transport (`UnburgerProvider::new` ->
    /// `UreqHttp`) is constructed inside the session worker.
    pub unburger_session: Option<UnburgerInstallSession>,
    pub unburger_snapshot: Option<UnburgerInstallSnapshot>,
    unburger_finished_notified: bool,
    /// Shared update worker and its last metadata answer. Overview and Mods read the same
    /// `translation.update` value, so the two pages cannot disagree.
    pub unburger_update_session: Option<launcher_unburger::UnburgerUpdateSession>,
    pub unburger_update_check: Option<launcher_unburger::UpdateCheck>,
    pub unburger_update_checking: bool,
    unburger_update_finished_notified: bool,
    /// True after a Force Update request on a pinned or local installation, until the player
    /// confirms or cancels the replacement.
    pub unburger_force_confirm: bool,
    /// False when `XC2_OFFLINE` is set. Download controls stay disabled with a concrete reason.
    pub network_allowed: bool,
    /// Last explicit game-files validation result (Setup page).
    pub dump_report: Option<DumpReport>,
    /// Result of the last `.nup` import, shown on Setup.
    pub nup_notice: Option<String>,
    /// The last identified `.nup` when it belongs to another profile. Nothing is extracted until
    /// the player confirms the switch and the correct game root exists.
    pub pending_nup: Option<NupImportPlan>,
    /// The last read identity, kept for the Setup view (title ids/Build ID evidence).
    pub nup_identity: Option<launcher_core::setup::NupIdentity>,
    /// Remembered `.nup` source per launcher game id, so switching profiles never points XB3 at
    /// the XB2 archive.
    pub nup_sources: BTreeMap<String, PathBuf>,
    /// Setup page "Advanced" disclosure. Internal details stay here, out of the main flow.
    pub setup_advanced_open: bool,
    /// Play page "Advanced" disclosure. Backend/plan/request diagnostics stay out of the normal
    /// first-run flow and are available on demand (and on the Diagnostics tab).
    pub play_advanced_open: bool,
    /// Where the last Steam shortcut plan was written (Play page).
    pub steam_plan: Option<PathBuf>,
    /// Read-only discovered Steam accounts, populated only when the player prepares a shortcut.
    pub steam_accounts: Vec<shell::SteamAccount>,
    pub steam_account: Option<String>,
    /// One confirmation step for the account-wide write.
    pub steam_write_pending: bool,
    pub steam_remove_pending: bool,
    pub steam_notice: Option<String>,
    /// Last report recorded from the Play page.
    pub recorded_report: Option<RecordedReport>,
    /// Installed launcher UI languages from `<install>/locales`.
    pub locale: LocaleCatalog,
    /// Background DLSS/FSR installer. Network and writes stay in `launcher-core`.
    pub upscaler_session: Option<UpscalerSession>,
    pub upscaler_snapshot: Option<UpscalerSnapshot>,
    upscaler_finished_notified: bool,
    /// Native Linux DLSS evidence: build capability, installed NGX runtime and the last runtime
    /// report. Rebound when settings, the build tree or the installer changes it.
    pub dlss_support: DlssSupport,
    pub dlss_components: DlssComponents,
    /// Standalone official voice-pack download worker. It never touches the ExeFS or recompiles.
    pub voice_download: Option<VoiceDownloadSession>,
    pub voice_download_snapshot: Option<VoiceDownloadSnapshot>,
    voice_download_finished_notified: bool,
    /// True when the UNBURGER Re-translation Mod switched voice subtitles on by default.
    pub voice_auto_from_translation: bool,
    /// True when the player explicitly unchecked voice while the mod stays selected.
    pub voice_explicit_off: bool,
    /// The game language that was active before UNBURGER required Japanese, restored on Original.
    pub previous_game_language: Option<String>,
    backend_impl: Option<Arc<dyn ExecutionBackend>>,
    proton_backend: Option<Arc<dyn ExecutionBackend>>,
    native_backend: Arc<dyn ExecutionBackend>,
    /// The native Windows backend, kept beside the native Linux one so a switch loses nothing.
    windows_backend: Arc<dyn ExecutionBackend>,
    /// True when the composition root injected a backend that a rescan must not replace.
    backend_locked: bool,
    /// True while a location remembered in the launcher config is being validated. The successful
    /// validation lands on Overview; a fresh picker choice keeps the Setup hand-off.
    startup_restore: bool,
}

impl App {
    pub fn new(services: GuiServices) -> Self {
        Self::with_library_probe(services, true)
    }

    /// Composition-root constructor. It returns before any remembered profile root is touched;
    /// [`Self::library_readiness_task`] probes them on the executor so a slow or disconnected
    /// mount can never delay window creation or the first frame.
    pub fn new_deferred(services: GuiServices) -> Self {
        Self::with_library_probe(services, false)
    }

    fn with_library_probe(services: GuiServices, probe_now: bool) -> Self {
        let GuiServices {
            layout,
            native_layout,
            windows_layout,
            request,
            backend,
            native_backend,
            windows_backend,
            preferred_backend,
            backend_locked,
            compat,
            translation,
            config,
            compatibility,
            proton,
            proton_paths,
            network_allowed,
            host_is_linux,
            install_root,
            payload_root,
            python,
            install_root_explicit,
            install_state,
            launcher_config_path,
            config_errors,
            restart_launch,
            selected_game: service_game,
        } = services;
        let startup_restore = matches!(&install_state, InstallState::Locating { .. });
        let proton_layout = layout.clone();
        let proton_backend = backend.clone();
        // A backend the composition root locked in (a test runner or a pinned target) is
        // authoritative, including on a profile switch. Otherwise the remembered preference picks
        // the artifact layout; a merely discovered backend never overrides it.
        let selected_backend = if backend_locked {
            backend
                .as_ref()
                .map(|backend| backend.id())
                .unwrap_or(preferred_backend)
        } else {
            preferred_backend
        };
        let (layout, backend) = match selected_backend {
            BackendId::NativeLinux => (native_layout.clone(), Some(native_backend.clone())),
            BackendId::NativeWindows => (windows_layout.clone(), Some(windows_backend.clone())),
            BackendId::Proton => (layout, backend),
        };
        let target = layout.launch_target(InstallKind::Package);
        let backend_view = match backend.as_ref() {
            Some(backend) => backend_view(&target, &request, backend.as_ref()),
            None => BackendView::unavailable_selected(
                selected_backend,
                "No execution backend was discovered. Play stays disabled; this is not a launch failure.",
            ),
        };
        let mods = ModsPage::from_layout(&layout, service_game);
        let voice = VoicePage::from_layout(&layout);
        let native_link = native_link_view(host_is_linux, &install_root, None, true);
        let compat_context = compatibility;
        let compatibility = CompatibilityFacts::from(&compat_context);
        let existing_install = existing_install_view(
            &install_root,
            translation.uses_translation(),
            selected_backend.build_target(),
            service_game,
        );
        let settings = SettingsPage::load(&SettingsPaths::from_install_root(&install_root));
        let texture_packs = TexturePacksPage::idle(
            &install_root,
            settings
                .snapshot
                .value("settings.pbr_tex_override_dir")
                .unwrap_or(""),
            settings
                .snapshot
                .value("settings.pbr_tex_override")
                .is_some_and(|value| {
                    crate::model::setting_def("settings.pbr_tex_override")
                        .is_some_and(|def| def.toggle_checked(value))
                }),
        );
        let runtime_build = launcher_core::setup::native_runtime::runtime_build_dir();
        let dlss_support = upscaler_dlss_support(
            &install_root,
            runtime_build.as_deref(),
            settings.draft("settings.upscaler") == "dlss",
        );
        let dlss_components = dlss_components(&install_root, runtime_build.as_deref());
        let capability = backend_view
            .capability
            .as_ref()
            .map(|view| CapabilityReport {
                backend: view.backend,
                available: view.available,
                reason: view.reason.clone(),
                details: view.details.clone(),
            });
        let upstream_version = launcher_core::setup::payload_display_version(&payload_root);
        let mut launcher_config = LauncherConfig::load(&launcher_config_path).config;
        // Hydrate/repair game -> root bindings from the launcher document and existing metadata.
        // This is in-memory only; a production boot already persisted the repair in `detect`.
        launcher_config.repair_install_bindings();
        let game_installs = launcher_config.installs.clone();
        let game_roots = launcher_config.game_roots.clone();
        // The composition root already knows which profile it was built for. Do not re-infer the
        // game from a global `install_root`: a duplicated legacy record (xb2 -> XB3 folder) would
        // select XB2 while every path below still belonged to XB3.
        let selected_game = service_game;
        // The launcher document is the per-game source of truth for the scheduling policy. The
        // services constructor also seeds the request; this read runs after binding repair and
        // keeps the request and the settings card on the same value.
        let mut request = request;
        let sched_policy = launcher_config.sched_policy_for(selected_game.id());
        let sched = SchedView::detect(
            sched_policy,
            &install_root.join("nxrt.ini"),
            &install_root.join("launch.env"),
        );
        request.sched = sched.policy;
        let initial_nup_sources = launcher_config.nup_sources.clone();
        let payload_version = upstream_version.clone();
        let diagnostics = diagnostics_view_with_sources(
            &layout,
            session_stamp(),
            &DiagnosticsSources {
                proton_manifest: Some(&proton.manifest_path),
                upstream_version: upstream_version.as_deref(),
                capability: capability.as_ref(),
                target: Some(&target),
                game: selected_game,
            },
        );

        let locales = LocaleCatalog::load(install_root.join("locales"));
        let restart_manager = restart_launch.map(RestartManager::new);
        let initial_window_size = load_window_size(&launcher_config_path);
        // A validated installation lands on the new Overview page; onboarding still replaces the
        // shell entirely while no root is ready.
        let start_tab = if install_state.is_ready() {
            Tab::Overview
        } else {
            Tab::Play
        };
        let install_input = restore_install_input_for_target(
            selected_game,
            &install_root,
            selected_backend.build_target(),
        );
        let mut app = Self {
            tab: start_tab,
            prefs: UiPreferences::default(),
            system_theme: iced::theme::Mode::None,
            backend: backend_view,
            setup_mode: SetupMode::Package,
            setup_inputs: SetupInputs::default(),
            install_input,
            maintenance_force: Vec::new(),
            setup_plan: None,
            setup_steps: Vec::new(),
            translation,
            config,
            settings,
            character_customization: CharacterCustomizationPage::idle(),
            sched,
            settings_query: String::new(),
            diagnostics,
            mods,
            texture_packs,
            voice,
            compatibility,
            compat,
            proton,
            native_link,
            launcher_release: LauncherReleasePage::detect(),
            status: None,
            layout,
            proton_layout,
            native_layout,
            windows_layout,
            selected_backend,
            selected_game,
            game_installs,
            game_roots,
            context_generation: 0,
            pending_validation: None,
            payload_version,
            window_size: initial_window_size,
            window_size_dirty: false,
            animation_phase: 0,
            target,
            request,
            context: compat_context,
            install_root,
            host_is_linux,
            payload_root,
            python,
            install_root_explicit,
            install_state,
            readiness: InstallationReadiness::unknown(
                "readiness has not been probed yet; press Refresh",
            ),
            library_ready: BTreeMap::new(),
            tokens_cache: Cell::new(None),
            tokens_recomputations: Cell::new(0),
            prepared_app: Arc::new(Mutex::new(PreparedAppSlot::default())),
            dlc_present: false,
            launcher_config_path,
            onboarding_notice: config_errors.first().cloned().map(|error| {
                format!("{error}. Choose the installation folder again if the saved location was wrong.")
            }),
            onboarding_import_summary: None,
            pending_import: false,
            setup_session: None,
            setup_snapshot: None,
            setup_context: None,
            nup_session: None,
            nup_snapshot: None,
            pending_nup: None,
            nup_identity: None,
            nup_sources: initial_nup_sources,
            play_session: None,
            play_snapshot: None,
            play_context: None,
            play_finished_notified: false,
            existing_install,
            import_accepted: false,
            setup_finished_notified: false,
            launcher_release_session: None,
            launcher_release_finished_notified: false,
            launcher_release_watch: false,
            restart_manager,
            restart_pending: false,
            restart_notice: None,
            proton_paths,
            proton_session: None,
            proton_snapshot: None,
            proton_finished_notified: false,
            unburger_session: None,
            unburger_snapshot: None,
            unburger_finished_notified: false,
            unburger_update_session: None,
            unburger_update_check: None,
            unburger_update_checking: false,
            unburger_update_finished_notified: false,
            unburger_force_confirm: false,
            network_allowed,
            dump_report: None,
            nup_notice: None,
            setup_advanced_open: false,
            play_advanced_open: false,
            steam_plan: None,
            steam_accounts: Vec::new(),
            steam_account: None,
            steam_write_pending: false,
            steam_remove_pending: false,
            steam_notice: None,
            recorded_report: None,
            locale: locales,
            upscaler_session: None,
            upscaler_snapshot: None,
            upscaler_finished_notified: false,
            dlss_support,
            dlss_components,
            voice_download: None,
            voice_download_snapshot: None,
            voice_download_finished_notified: false,
            voice_auto_from_translation: false,
            voice_explicit_off: false,
            previous_game_language: None,
            backend_impl: backend,
            proton_backend,
            native_backend,
            windows_backend,
            backend_locked,
            startup_restore,
        };
        // The Setup default is the UNBURGER Re-translation Mod. Applying the same defaults here
        // as on an explicit selection keeps first-run Setup, the summary and the plan consistent:
        // voice subtitles and the Japanese language slot are on unless the player chose otherwise.
        // A stored falsey `[xc2] voice_subtitles` value is the player's choice: the overlay
        // defaults to on, so a false reading comes from an explicit stored off. Treating it as an
        // opt-out keeps a restart and a profile switch from re-enabling the pack.
        app.voice_explicit_off = !app.voice.status.settings.subtitles;
        if app.selected_game == GameKind::Xc3 {
            app.translation = TranslationView::for_xb3(
                app.translation.xb3_installed.clone(),
                app.translation.xb3_wired,
            );
        } else {
            apply_unburger_defaults(&mut app, false);
        }
        app.apply_stored_game_backend();
        app.refresh_derived_state();
        if probe_now {
            // One probe per remembered root for this generation. The library rows then read this
            // cached map; a draw (or a theme/animation-only redraw) never touches another
            // profile's directory.
            app.refresh_library_readiness();
        } else {
            // Mark every remembered root as "checking…" without touching it. The boot task or the
            // validation-completion task will fill these in off the UI thread.
            app.mark_library_pending();
        }
        app
    }

    /// Mark every other remembered profile root as not yet checked. No filesystem call.
    fn mark_library_pending(&mut self) {
        self.library_ready = GameKind::ALL
            .into_iter()
            .filter(|game| *game != self.selected_game)
            .filter(|game| self.remembered_root(*game).is_some())
            .map(|game| (game.id().to_string(), None))
            .collect();
    }

    /// One off-thread probe per remembered, non-selected profile root.
    ///
    /// The selected profile is already covered by [`Self::startup_task`]/`install_state`; this task
    /// exists for the other title's row. It is the only way a draw-path readiness value is
    /// produced at startup, so a 15-second `stat` never blocks the event loop. The mapper carries
    /// the path back so a result for a root the player has since changed is ignored.
    pub fn library_readiness_task(&self) -> Task<Message> {
        let probes: Vec<(GameKind, PathBuf)> = GameKind::ALL
            .into_iter()
            .filter(|game| *game != self.selected_game)
            .filter_map(|game| {
                let path = self.remembered_root(game)?.to_path_buf();
                Some((game, path))
            })
            .collect();
        Task::batch(probes.into_iter().map(|(game, path)| {
            let probe_path = path.clone();
            let message_game = game;
            Task::perform(
                async move { crate::services::evaluate_install_root(&probe_path).is_ready() },
                move |ready| Message::LibraryReadiness {
                    game: message_game,
                    path: path.clone(),
                    ready,
                },
            )
        }))
    }

    /// Take the shell a validation task prepared for exactly this root. A mismatch (the player
    /// changed the folder or switched profiles while the task ran) returns `None` and the caller
    /// falls back to the synchronous path, which re-checks the same rules.
    fn take_prepared_app(&self, path: &Path) -> Option<PreparedApp> {
        // The root must still be the one this shell is waiting for.
        let still_waiting = matches!(
            &self.install_state,
            InstallState::Locating { path: waiting } if waiting == path
        );
        if !still_waiting {
            return None;
        }
        let mut slot = lock_prepared(&self.prepared_app);
        let matches_selected = slot.prepared.as_ref().is_some_and(|prepared| {
            prepared.app.selected_game == self.selected_game
                && prepared.import == self.pending_import
        });
        if slot.path.as_deref() == Some(path) && matches_selected {
            let prepared = slot.prepared.take();
            slot.path = None;
            prepared
        } else {
            None
        }
    }

    /// Test hook: place a prebuilt shell in the slot, exactly as the validation task does.
    /// Production code never calls this; the task in [`validate_install_root`] fills the slot.
    #[doc(hidden)]
    pub fn prepare_app_for_test(&self, path: PathBuf, app: App) {
        let mut slot = lock_prepared(&self.prepared_app);
        slot.path = Some(path.clone());
        slot.prepared = Some(PreparedApp {
            path,
            app,
            summary: None,
            import: self.pending_import,
        });
    }

    /// Record one background readiness answer. A result for a root that is no longer remembered
    /// (the player changed the folder meanwhile) is dropped rather than overwriting the new state.
    fn set_library_ready(&mut self, game: GameKind, path: &Path, ready: bool) {
        if self.remembered_root(game) != Some(path) {
            return;
        }
        self.library_ready
            .insert(game.id().to_string(), Some(ready));
    }

    /// Re-probe every remembered profile root exactly once and cache the result for
    /// [`Self::game_library`]. Callers are explicit lifecycle points only: construction/rebuild,
    /// an explicit Refresh/rescan, a picker choice and a finished Setup. Never call this from the
    /// view, an animation tick or a theme/appearance change.
    fn refresh_library_readiness(&mut self) {
        self.library_ready = GameKind::ALL
            .into_iter()
            .filter_map(|game| {
                let root = self.remembered_root(game)?;
                Some((
                    game.id().to_string(),
                    Some(crate::services::evaluate_install_root(root).is_ready()),
                ))
            })
            .collect();
    }

    /// Restore the backend remembered for the selected profile. The global `backend` key remains
    /// the last used value; this map keeps the titles from inheriting each other's target.
    fn apply_stored_game_backend(&mut self) {
        let Some(id) = LauncherConfig::load(&self.launcher_config_path)
            .config
            .game_backends
            .get(self.selected_game.id())
            .and_then(|value| BackendId::parse(value))
        else {
            return;
        };
        // XB1, XB3 and XBX have no Windows/Zig link. A record written before the native adapter
        // existed (or by hand) must not route their Setup/link through the Proton target; the
        // native layout is the only one that can produce their boot executable.
        let id = if !self.selected_game.supports_proton() && id == BackendId::Proton {
            BackendId::NativeLinux
        } else {
            id
        };
        if id != self.selected_backend {
            self.selected_backend = id;
            self.apply_backend_layout();
        }
    }

    /// The welcome/onboarding screen replaces the normal shell until a location is validated.
    pub fn onboarding_visible(&self) -> bool {
        !self.install_state.is_ready()
    }

    /// The neutral sentence shown on the welcome screen.
    pub fn onboarding_description(&self) -> String {
        self.install_state.description()
    }

    /// An asynchronous validation task for a remembered location. Iced runs this off the UI
    /// thread, so a slow or disconnected drive never blocks the window from drawing. On success
    /// the whole replacement shell (services, readiness and derived view models) is built in the
    /// same task; the update handler only installs it.
    pub fn startup_task(&mut self) -> Task<Message> {
        let InstallState::Locating { path } = &self.install_state else {
            return Task::none();
        };
        let path = path.clone();
        self.begin_validation(&path);
        let context = self.root_apply_context();
        let import = self.pending_import;
        validate_install_root(path, Some((context, import)), self.prepared_app.clone())
    }

    /// Remember which game/root/generation a location validation belongs to. Called before the
    /// task is spawned; the completion checks it before touching any state.
    fn begin_validation(&mut self, path: &Path) {
        self.pending_validation = Some(PendingValidation {
            path: path.to_path_buf(),
            game: self.selected_game,
            generation: self.context_generation,
        });
    }

    /// Positive evidence that the active root belongs to another title. `None` means "matches or
    /// not proven". A brand-new/empty folder must stay usable, so absence of proof is never an
    /// error. Every mutating or Play path calls this before touching the root.
    pub fn install_identity_conflict(&self) -> Option<String> {
        let identity =
            launcher_core::config::install_config::identify_install_game(&self.install_root);
        match identity.game {
            Some(game) if game != self.selected_game => Some(format!(
                "{} contains a {} installation, but {} is selected. Nothing was written; choose {}'s own root or switch profile.",
                self.install_root.display(),
                game,
                self.selected_game,
                self.selected_game
            )),
            _ => None,
        }
    }

    /// True while any worker owns the install; changing the location is refused then, because the
    /// running request is bound to the old root.
    pub fn install_owner(&self) -> Option<&'static str> {
        if self
            .play_session
            .as_ref()
            .is_some_and(PlaySession::is_running)
        {
            return Some("the game");
        }
        if self
            .setup_session
            .as_ref()
            .is_some_and(SetupSession::is_running)
        {
            return Some("Setup");
        }
        if self.launcher_release_running() {
            return Some("a launcher update");
        }
        if self
            .nup_session
            .as_ref()
            .is_some_and(NupSession::is_running)
        {
            return Some("a .nup import");
        }
        if self
            .unburger_session
            .as_ref()
            .is_some_and(|session| session.is_running())
        {
            return Some("an UNBURGER install");
        }
        if self
            .unburger_update_session
            .as_ref()
            .is_some_and(UnburgerUpdateSession::is_running)
        {
            return Some("an UNBURGER update");
        }
        if self
            .proton_session
            .as_ref()
            .is_some_and(|session| session.is_running())
        {
            return Some("a runner download");
        }
        if self
            .upscaler_session
            .as_ref()
            .is_some_and(|session| session.is_running())
        {
            return Some("an upscaler install");
        }
        if self
            .voice_download
            .as_ref()
            .is_some_and(|session| session.is_running())
        {
            return Some("a voice-subtitle download");
        }
        None
    }

    /// The always-visible game library. Every known title is selectable, even when it has no
    /// installation yet; `ready` only reports whether the *separate* remembered root is usable.
    pub fn game_library(&self) -> Vec<GameLibraryEntry> {
        GameKind::ALL
            .into_iter()
            .map(|game| {
                let root = self.remembered_root(game).map(Path::to_path_buf);
                let checked = if game == self.selected_game {
                    true
                } else {
                    self.library_ready
                        .get(game.id())
                        .is_some_and(Option::is_some)
                };
                let ready = if game == self.selected_game {
                    // The selected profile is authoritative in `install_state`; never re-probe it.
                    self.install_state.is_ready() && self.install_root_explicit
                } else {
                    // The other profile reads the cached readiness captured at the last explicit
                    // refresh or background boot check. No filesystem call happens while drawing.
                    root.is_some()
                        && self
                            .library_ready
                            .get(game.id())
                            .copied()
                            .flatten()
                            .unwrap_or(false)
                };
                GameLibraryEntry {
                    game,
                    selected: game == self.selected_game,
                    install_root: root,
                    ready,
                    checked,
                    setup_available: game.setup_available(),
                    runtime_available: game.runtime_available(),
                    support_note: game.support_note(),
                }
            })
            .collect()
    }

    /// The remembered root for one game, never the root of another title.
    pub fn remembered_root(&self, game: GameKind) -> Option<&Path> {
        self.game_roots.get(game.id()).map(PathBuf::as_path)
    }

    /// True when the selected title's runtime implements party voice subtitles. Availability is a
    /// title capability, not the player's stored enabled/disabled choice.
    pub fn voice_subtitles_supported(&self) -> bool {
        self.selected_game.supports_voice_subtitles()
    }

    /// True when the selected title has a native character appearance path. The page is a title
    /// capability: it does not exist for a game that cannot apply the preference.
    pub fn character_customization_supported(&self) -> bool {
        self.selected_game.supports_character_customization()
    }

    /// Load the page's effective character data once, when that page is the current page. An
    /// explicit Refresh reloads it.
    fn ensure_character_customization_loaded(&mut self) {
        if self.tab == Tab::CharacterCustomization
            && self.character_customization_supported()
            && !self.character_customization.loaded
        {
            self.load_character_customization();
        }
    }

    fn reload_character_customization(&mut self) {
        if self.character_customization_supported() {
            self.load_character_customization();
        }
    }

    /// Re-resolve the page after a state that changes effective names, such as a mods rescan, a
    /// language change or a UNBURGER update. An unopened page stays lazy.
    fn reload_character_customization_if_loaded(&mut self) {
        if self.character_customization.loaded {
            self.reload_character_customization();
        }
    }

    fn load_character_customization(&mut self) {
        if !self.install_state.is_ready() {
            self.character_customization
                .unavailable("Choose a Xenoblade X installation to read its character data.");
            return;
        }
        let root = self.install_root.clone();
        self.character_customization.load(&root);
    }

    /// Scan texture packs when the Mods page is opened for Xenoblade 2 with texture replacement
    /// enabled. The default-off state keeps the folder untouched until the player presses Rescan.
    fn ensure_texture_packs_page_use(&mut self) {
        if self.tab != Tab::Mods || self.selected_game != GameKind::Xc2 {
            return;
        }
        let enabled = saved_texture_override_enabled(self);
        let dir = saved_texture_override_dir(self);
        let root = self.install_root.clone();
        if enabled {
            self.texture_packs.refresh(&root, &dir, true);
        } else {
            self.texture_packs.enabled = false;
            self.texture_packs.dir = TexturePackPaths::for_install_root(&root, &dir).root;
        }
    }

    /// True when the diagnostics page should show a report section. The voice section is display
    /// only for a title whose runtime implements the overlay. The underlying report and its log
    /// lines are still produced for the support bundle.
    pub fn diagnostic_section_visible(&self, id: &str) -> bool {
        id != "voice" || self.voice_subtitles_supported()
    }

    /// True when a page describes a capability the selected title actually implements. The voice
    /// page is omitted for a title without the overlay, so no disabled destination or empty page
    /// is offered.
    pub fn tab_available(&self, tab: Tab) -> bool {
        match tab {
            Tab::VoiceSubtitles => self.voice_subtitles_supported(),
            Tab::CharacterCustomization => self.character_customization_supported(),
            _ => true,
        }
    }

    /// The pages the shell offers, in stable order.
    pub fn visible_tabs(&self) -> Vec<Tab> {
        Tab::ALL
            .iter()
            .copied()
            .filter(|tab| self.tab_available(*tab))
            .collect()
    }

    fn next_visible_tab(&self) -> Tab {
        let tabs = self.visible_tabs();
        let index = tabs.iter().position(|tab| *tab == self.tab).unwrap_or(0);
        tabs[(index + 1) % tabs.len()]
    }

    fn previous_visible_tab(&self) -> Tab {
        let tabs = self.visible_tabs();
        let index = tabs.iter().position(|tab| *tab == self.tab).unwrap_or(0);
        tabs[(index + tabs.len() - 1) % tabs.len()]
    }

    /// Keep the shell on a page the selected title can show after a profile switch.
    fn coerce_available_tab(&mut self) {
        if !self.tab_available(self.tab) {
            self.tab = Tab::Play;
        }
    }

    /// Switching profiles is a context switch, not a reuse: the target game's own remembered root
    /// is loaded, or the shell becomes unconfigured for that game. A worker owning the current
    /// root blocks the switch so a running extraction/install cannot be rebound mid-flight.
    pub fn select_game(&mut self, game: GameKind) {
        if self.selected_game == game {
            return;
        }
        if let Some(owner) = self.install_owner() {
            self.status = Some(StatusMessage::info(format!(
                "{owner} is still running; stop it before switching the game profile."
            )));
            return;
        }
        if self
            .nup_session
            .as_ref()
            .is_some_and(NupSession::is_running)
            || self
                .unburger_session
                .as_ref()
                .is_some_and(|session| session.is_running())
            || self
                .proton_session
                .as_ref()
                .is_some_and(|session| session.is_running())
        {
            self.status = Some(StatusMessage::info(
                "An import or runner download is still running; wait for it before switching the game profile.",
            ));
            return;
        }
        let root = self.remembered_root(game).map(Path::to_path_buf);
        let state = match root.as_deref() {
            Some(path) => crate::services::evaluate_install_root(path),
            None => InstallState::Unconfigured,
        };
        self.rebuild_for_game(game, root, state);
        self.persist_active_game(game);
        let note = match &self.install_state {
            InstallState::Ready(path) => format!(
                "Profile switched to {game}: {} installation at {}.",
                game,
                path.display()
            ),
            other => format!(
                "Profile switched to {game}: {}. Choose {}'s own installation folder; the other game's files are never reused.",
                other.description(),
                game
            ),
        };
        self.status = Some(StatusMessage::info(note));
    }

    /// Carry the launcher-release state into a freshly built shell. The release check belongs to
    /// the running launcher, not to one game profile or installation root, so a rebuilt shell
    /// keeps the page snapshot, the active session and the poll state; an in-flight check
    /// continues and its result still reaches the page.
    fn transfer_launcher_release_state(&mut self, next: &mut App) {
        next.launcher_release = self.launcher_release.clone();
        next.launcher_release_session = self.launcher_release_session.take();
        next.launcher_release_watch = self.launcher_release_watch;
        next.launcher_release_finished_notified = self.launcher_release_finished_notified;
    }

    /// Rebuild the whole per-game context (root, layouts, backend candidates, manifests, mods,
    /// saves, logs, shader cache and readiness) from one root. The previous App is replaced, so no
    /// field can keep pointing at the other game's tree.
    fn rebuild_for_game(&mut self, game: GameKind, root: Option<PathBuf>, state: InstallState) {
        let prefs = self.prefs;
        let system_theme = self.system_theme;
        let tab = if state.is_ready() {
            self.tab
        } else {
            Tab::Play
        };
        let nup_sources = self.nup_sources.clone();
        let mut services = match root.clone() {
            Some(root) => GuiServices::for_game_root_with_config(
                root,
                game,
                true,
                self.launcher_config_path.clone(),
                self.proton_paths.roots.clone(),
            ),
            None => GuiServices::unconfigured_for_game_at(
                game,
                self.launcher_config_path.clone(),
                self.proton_paths.roots.clone(),
            ),
        };
        if self.backend_locked {
            services.backend = self.backend_impl.clone();
            services.backend_locked = true;
        }
        let mut rebuilt = App::new(services);
        rebuilt.prefs = prefs;
        rebuilt.system_theme = system_theme;
        rebuilt.tab = tab;
        rebuilt.selected_game = game;
        rebuilt.coerce_available_tab();
        rebuilt.ensure_texture_packs_page_use();
        // Merge: the rebuilt shell already loaded the persisted sources; keep any pick made since
        // the last save without ever borrowing another game's archive.
        for (id, path) in nup_sources {
            rebuilt.nup_sources.entry(id).or_insert(path);
        }
        rebuilt.pending_nup = None;
        rebuilt.nup_identity = None;
        rebuilt.apply_stored_game_backend();
        rebuilt.install_root_explicit = state.is_ready();
        rebuilt.install_state = state;
        rebuilt.onboarding_notice = Some(rebuilt.install_state.description());
        if let Some(path) = rebuilt.remembered_root(game).map(Path::to_path_buf) {
            if rebuilt.install_state.is_ready() {
                rebuilt.setup_inputs.dump = Some(path.join("nup_dump"));
            }
        }
        rebuilt.context_generation = self.context_generation.wrapping_add(1);
        // Keep a validation that was already in flight. Its completion now sees a different
        // game/generation and is dropped instead of rebuilding the new profile from the old root.
        rebuilt.pending_validation = self.pending_validation.clone();
        self.transfer_launcher_release_state(&mut rebuilt);
        *self = rebuilt;
    }

    /// Validate and apply a chosen location. Only a real failure returns `Err`; an unavailable
    /// folder becomes a recovery state with a neutral sentence. `persist` writes the launcher
    /// config (explicit user choice) and is off during startup restore.
    pub fn apply_install_root(
        &mut self,
        root: PathBuf,
        import: bool,
        persist: bool,
    ) -> Result<(), OperationError> {
        self.apply_install_root_inner(root, import, persist, true, None)
    }

    /// Shared implementation. `probe_now` is false only for the startup-validation completion:
    /// the rebuilt context must not stat another remembered profile's root on the event-loop
    /// thread. `validated_state` is the answer the off-thread startup task already produced; when
    /// present it is reused instead of stat()ing the remembered root a second time on this thread.
    fn apply_install_root_inner(
        &mut self,
        root: PathBuf,
        import: bool,
        persist: bool,
        probe_now: bool,
        validated_state: Option<InstallState>,
    ) -> Result<(), OperationError> {
        if let Some(owner) = self.install_owner() {
            return Err(OperationError::Busy(format!(
                "{owner} is still running; stop it before changing the installation location."
            )));
        }
        // A folder bound to another title is never reused. This is the second half of the
        // `.nup` identity guard: even a correct archive must not be extracted into XB2's tree.
        if let Some((other_id, _)) = self
            .game_roots
            .iter()
            .find(|(game, path)| game.as_str() != self.selected_game.id() && path.as_path() == root)
        {
            let other = GameKind::from_id(other_id)
                .map(|game| game.to_string())
                .unwrap_or_else(|| other_id.clone());
            let reason = format!(
                "{} is already recorded as the {other} installation; choose a separate folder for {}.",
                root.display(),
                self.selected_game
            );
            self.status = Some(StatusMessage::error(reason.clone()));
            return Err(OperationError::InvalidInstall { path: root, reason });
        }
        // Evidence inside the folder also wins over the selected profile. A folder already holding
        // another title's Build ID/marker is never adopted as this game's root.
        if let Some(other) = launcher_core::config::install_config::identify_install_game(&root)
            .game
            .filter(|game| *game != self.selected_game)
        {
            let reason = format!(
                "{} already contains a {} installation; choose a separate folder for {}.",
                root.display(),
                other,
                self.selected_game
            );
            self.status = Some(StatusMessage::error(reason.clone()));
            return Err(OperationError::InvalidInstall { path: root, reason });
        }
        let state = match validated_state {
            // Trust the off-thread probe that produced this message; do not repeat its I/O here.
            Some(state) => state,
            None => crate::services::evaluate_install_root(&root),
        };
        if !state.is_ready() {
            let reason = match &state {
                InstallState::Unavailable { reason, .. } | InstallState::Invalid { reason } => {
                    reason.clone()
                }
                InstallState::Unconfigured => "no folder was chosen".into(),
                _ => "the folder could not be used".into(),
            };
            self.install_state = state;
            self.install_root_explicit = false;
            self.onboarding_notice = Some(self.install_state.description());
            return Err(OperationError::InvalidInstall { path: root, reason });
        }

        // Snapshot everything the heavy rebuild needs. The synchronous path below keeps the old
        // behaviour; the validation task uses the same snapshot off-thread.
        let context = self.root_apply_context();
        let prepared = build_validated_app(context, root.clone(), import, probe_now);
        self.install_prepared_app(prepared, persist)
    }

    /// Snapshot the current appearance/tab/profile inputs needed by [`build_validated_app`].
    fn root_apply_context(&self) -> RootApplyContext {
        let tab = if self.onboarding_visible() {
            if self.startup_restore {
                // A remembered location validated at startup is a normal launch, not onboarding.
                Tab::Overview
            } else {
                // Choosing a new installation is the end of onboarding; continue on Setup.
                Tab::Setup
            }
        } else {
            self.tab
        };
        RootApplyContext {
            prefs: self.prefs,
            system_theme: self.system_theme,
            tab,
            selected_game: self.selected_game,
            nup_sources: self.nup_sources.clone(),
            backend_locked: self.backend_locked,
            backend_impl: self.backend_impl.clone(),
            launcher_config_path: self.launcher_config_path.clone(),
            proton_roots: self.proton_paths.roots.clone(),
        }
    }

    /// Install a shell prepared by a worker. Appearance changes made while the worker ran are
    /// carried over; persistence and the user-visible status stay on the event-loop thread.
    fn install_prepared_app(
        &mut self,
        mut prepared: PreparedApp,
        persist: bool,
    ) -> Result<(), OperationError> {
        prepared.app.prefs = self.prefs;
        prepared.app.system_theme = self.system_theme;
        prepared.app.animation_phase = self.animation_phase;
        // A background library answer can arrive while the worker builds this shell. The prepared
        // shell was built with every row pending, so carry the already-checked answers over for
        // the roots that are still remembered; otherwise a row would stay "checking…" for ever
        // after startup validation installed its result.
        let carried: Vec<(String, bool)> = self
            .library_ready
            .iter()
            .filter_map(|(id, value)| {
                let ready = (*value)?;
                let game = GameKind::from_id(id)?;
                (prepared.app.remembered_root(game) == self.remembered_root(game))
                    .then(|| (id.clone(), ready))
            })
            .collect();
        let root = prepared.path.clone();
        let summary = prepared.summary.clone();
        let next_generation = self.context_generation.wrapping_add(1);
        self.transfer_launcher_release_state(&mut prepared.app);
        *self = prepared.app;
        self.context_generation = next_generation;
        self.pending_validation = None;
        for (id, ready) in carried {
            if self.library_ready.get(&id).is_some_and(Option::is_none) {
                self.library_ready.insert(id, Some(ready));
            }
        }
        if persist {
            self.persist_install(&root)?;
            self.status = Some(StatusMessage::hint(format!(
                "Installation location saved: {}.",
                root.display()
            )));
        } else if let Some(summary) = summary {
            self.status = Some(StatusMessage::hint(summary));
        }
        Ok(())
    }

    /// Finish an asynchronous validation started by [`App::startup_task`] or the picker.
    pub fn finish_install_validation(&mut self, path: &Path, state: InstallState) {
        // A pending Force Update confirmation belongs to the previous install root.
        self.unburger_force_confirm = false;
        // A completion for another profile/root/generation is ignored. It must never rebuild this
        // shell from a folder that belongs to the game the player switched away from.
        if let Some(pending) = self.pending_validation.take() {
            let stale = pending.path.as_path() != path
                || pending.game != self.selected_game
                || pending.generation != self.context_generation;
            if stale {
                return;
            }
        }
        match state {
            state @ InstallState::Ready(_) => {
                let import = self.pending_import;
                // The validation task may have built the whole replacement shell off-thread.
                // Installing it is O(1); only a stale/missing result falls back to the
                // synchronous rebuild below. The check happens before clearing `pending_import`
                // so a cancelled import cannot install its late summary.
                if let Some(prepared) = self.take_prepared_app(path) {
                    self.pending_import = false;
                    if let Err(error) = self.install_prepared_app(prepared, true) {
                        self.status = Some(StatusMessage::hint(error.to_string()));
                    }
                    return;
                }
                self.pending_import = false;
                // Do not stat another remembered profile on this (event-loop) thread when a slow
                // startup validation finishes; the update handler returns the off-thread task.
                // The already-validated state is reused, so the remembered root is not re-probed.
                if let Err(error) = self.apply_install_root_inner(
                    path.to_path_buf(),
                    import,
                    true,
                    false,
                    Some(state),
                ) {
                    self.status = Some(StatusMessage::hint(error.to_string()));
                }
            }
            other => {
                let import = self.pending_import;
                self.pending_import = false;
                self.install_state = other;
                self.install_root_explicit = false;
                self.onboarding_notice = Some(self.install_state.description());
                self.status = None;
                if import {
                    self.onboarding_import_summary = Some(
                        "Import needs a folder that exists; choose it again when the drive is available."
                            .into(),
                    );
                }
            }
        }
    }

    /// Remember an explicitly chosen location in the launcher config. The binding is written for
    /// the *selected game* only; the other profile's root is left byte-for-byte unchanged.
    pub fn persist_install(&mut self, root: &Path) -> Result<(), OperationError> {
        if self.launcher_config_path.as_os_str().is_empty() {
            return Err(OperationError::Config(
                "no launcher configuration path is available".into(),
            ));
        }
        let mut config = LauncherConfig::load(&self.launcher_config_path).config;
        config.repair_install_bindings();
        let name = root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("XB2")
            .to_string();
        config.select_for_game(root, self.selected_game.id(), &name, now_unix());
        if let Some(nup) = self.nup_sources.get(self.selected_game.id()).cloned() {
            config.remember_nup_source(self.selected_game.id(), &nup);
        }
        config
            .save(&self.launcher_config_path)
            .map_err(|error| OperationError::Config(error.to_string()))?;
        self.game_installs = config.installs;
        self.game_roots = config.game_roots;
        Ok(())
    }

    /// Remember which profile the player switched to, without touching either root. A failure to
    /// save leaves the in-memory switch intact and only adds a neutral hint.
    fn persist_active_game(&mut self, game: GameKind) {
        if self.launcher_config_path.as_os_str().is_empty() {
            return;
        }
        let mut config = LauncherConfig::load(&self.launcher_config_path).config;
        config.repair_install_bindings();
        config.set_active_game(game.id());
        if let Err(error) = config.save(&self.launcher_config_path) {
            self.status = Some(StatusMessage::hint(format!(
                "The profile switch is active but could not be remembered: {error}"
            )));
        }
    }

    pub fn refresh_backend(&mut self) {
        self.backend = match self.backend_impl.as_ref() {
            Some(backend) => backend_view(&self.target, &self.request, backend.as_ref()),
            None => BackendView::unavailable_selected(
                self.selected_backend,
                "No execution backend was discovered. Play stays disabled; this is not a launch failure.",
            ),
        };
    }

    /// Switch the selected execution backend without reinstalling anything. The dump, mods,
    /// shader cache and save directory are shared, so only the artifact layout changes.
    pub fn select_backend(&mut self, id: BackendId) {
        if self.selected_backend == id {
            return;
        }
        // XB1, XB3 and XBX have no Windows/Zig link, so Proton is not a selectable target for
        // them. Refusing is better than persisting a backend that could never produce their boot
        // executable.
        if id == BackendId::Proton && !self.selected_game.supports_proton() {
            self.status = Some(StatusMessage::info(format!(
                "{} has no Windows/Zig link; its only execution backend is Native Linux.",
                self.selected_game
            )));
            return;
        }
        if let Some(owner) = self.install_owner() {
            self.status = Some(StatusMessage::info(format!(
                "{owner} is still running; stop it before switching the execution backend."
            )));
            return;
        }
        if self
            .setup_session
            .as_ref()
            .is_some_and(|session| session.is_running())
        {
            self.status = Some(StatusMessage::info(
                "Setup is still running; wait for it to finish before switching the execution backend.",
            ));
            return;
        }
        self.selected_backend = id;
        self.apply_backend_layout();
        let persisted = self.persist_backend(id);
        let note = match persisted {
            Ok(()) => String::new(),
            Err(error) => format!(" (the choice could not be saved: {error})"),
        };
        self.status = Some(StatusMessage::info(format!(
            "Execution backend set to {id}{note}. The installation and saves were not modified."
        )));
    }

    /// Rebuild the selected target from the retained per-backend layouts.
    fn apply_backend_layout(&mut self) {
        let (layout, backend) = match self.selected_backend {
            BackendId::Proton => (self.proton_layout.clone(), self.proton_backend.clone()),
            BackendId::NativeLinux => (
                self.native_layout.clone(),
                Some(self.native_backend.clone()),
            ),
            BackendId::NativeWindows => (
                self.windows_layout.clone(),
                Some(self.windows_backend.clone()),
            ),
        };
        self.layout = layout;
        self.backend_impl = backend;
        self.target = self.layout.launch_target(InstallKind::Package);
        self.mods.snapshot = ModsManager::from_layout(&self.layout, self.selected_game).snapshot();
        self.refresh_backend();
        self.refresh_derived_state();
    }

    /// Persist the backend choice in the launcher document (XDG config, never game data).
    fn persist_backend(&mut self, id: BackendId) -> Result<(), OperationError> {
        if self.launcher_config_path.as_os_str().is_empty() {
            return Err(OperationError::Config(
                "no launcher configuration path is available".into(),
            ));
        }
        let mut config = LauncherConfig::load(&self.launcher_config_path).config;
        config.backend = Some(id.as_str().to_string());
        config
            .game_backends
            .insert(self.selected_game.id().to_string(), id.as_str().to_string());
        config
            .save(&self.launcher_config_path)
            .map_err(|error| OperationError::Config(error.to_string()))
    }

    /// Apply a terminal Setup snapshot. Called by the poll path and by the testable
    /// [`Message::SetupFinished`] path. Every terminal state rescans the install and recomputes
    /// readiness from the on-disk evidence, so a failed or cancelled run cannot leave a stale
    /// "ready" answer (and a successful one cannot leave a stale "not ready" answer).
    pub fn apply_setup_finished(&mut self, snapshot: &SetupSnapshot) {
        self.setup_snapshot = Some(snapshot.clone());
        if snapshot.running {
            return;
        }
        self.setup_finished_notified = true;
        match snapshot.state {
            SetupRunState::Complete => {
                self.rescan_install();
                // A `Complete` snapshot is not itself proof: the report can only be trusted after
                // the same readiness probe Play uses. If a mandatory check still fails, say so
                // instead of claiming Setup completed and leaving the player with a disabled Play.
                if let Some(check) = self.readiness.failed() {
                    self.status = Some(StatusMessage::error(format!(
                        "Setup finished but the installation is not ready: {} ({}). Fix the named check and run Setup again.",
                        check.label, check.detail
                    )));
                } else {
                    self.status = Some(StatusMessage::info(
                        "Setup completed. Readiness and the setup checklist were refreshed without a restart.",
                    ));
                }
            }
            SetupRunState::Cancelled => {
                self.rescan_install();
                self.status = Some(StatusMessage::info(
                    "Setup was cancelled. Readiness was recomputed from the current artifacts; completed steps stay reusable.",
                ));
            }
            SetupRunState::Failed => {
                self.rescan_install();
                self.status =
                    Some(StatusMessage::error(snapshot.error.clone().unwrap_or_else(
                        || "Setup failed; see work/setup.log.".into(),
                    )));
            }
            SetupRunState::Running => {}
        }
    }

    /// Recompute the one cached Play decision. This is the only place that probes the install for
    /// readiness; the view layer reads [`App::readiness`] and never touches the filesystem.
    pub fn refresh_readiness(&mut self) {
        let entry = match self.target.kind {
            InstallKind::Checkout => self
                .target
                .checkout_script
                .as_deref()
                .unwrap_or(self.target.executable.as_path())
                .to_path_buf(),
            InstallKind::Package => self.target.executable.clone(),
        };
        let consent_ok = self.install_state.is_ready() && self.install_root_explicit;
        let capability = self.backend.capability.as_ref();
        let backend_available = capability.is_some_and(|capability| capability.available);
        let backend_reason = capability
            .and_then(|capability| capability.reason.clone())
            .or_else(|| self.backend.selection_error.clone())
            .unwrap_or_else(|| "no backend capability report".into());
        let entry_ok = entry.is_file();
        let xb1 = self.selected_game == GameKind::Xc1;
        // The link predicate is selected by execution backend/target first, then by title. A
        // title-native ELF predicate must never judge a Windows-native install (or the reverse):
        // each target writes its own executable suffix and manifest path.
        let link_target = self.selected_backend.build_target();
        let checked_manifest = launcher_core::setup::target_manifest_path(
            &self.layout.shared.root,
            self.selected_game,
            link_target,
        );
        let checked_executable = launcher_core::setup::target_executable_path(
            &self.layout.shared.root,
            self.selected_game,
            link_target,
        );
        let link_predicate = match self.selected_backend {
            BackendId::NativeWindows => "native Windows manifest",
            BackendId::NativeLinux => "native ELF manifest",
            BackendId::Proton => "upstream manifest",
        };
        let manifest_link = launcher_core::setup::target_link_ready(
            &self.layout.shared.root,
            self.selected_game,
            link_target,
        );
        // A manifest `link` is evidence of a link only while the artifact it names is present.
        // An install can carry a native manifest for an executable that is no longer on disk;
        // showing that as PASS is a false positive. Link evidence without the executable is
        // NEEDS, never PASS.
        let manifest_ok = entry_ok && manifest_link;
        let native_target = self.selected_backend == BackendId::NativeLinux;
        let windows_native = self.selected_backend == BackendId::NativeWindows;
        // The native link consumes the lifted C++, so Play requires the recorded lift to still
        // describe the current patched ExeFS, sites and lifter. The Proton target keeps the
        // upstream manifest contract that its own engine records.
        let lift_ok = launcher_core::setup::target_lift_ready(
            &self.layout.shared.root,
            self.selected_game,
            link_target,
        );
        let prefill_entries = ShaderCachePolicy::for_install(&self.layout.shared.root).entries();
        // The native step is complete only when translation produced `.spv` + `results.tsv` and
        // the headless discovery wrote `build/prefilled`. A cache directory or `results.tsv`
        // alone is not Play evidence. Runtime-discovered growth (new programs, pipeline keys or a
        // marker the runtime rewrote for the same GPU/driver) is incremental maintenance that
        // Play performs itself, so it stays playable. The Proton target keeps its existing gate.
        // The Windows helper passes the native `.exe`, the Windows discovery inbox and the
        // install-root working directory to the same shared readiness decision.
        let native_shader_readiness = if windows_native {
            launcher_core::setup::native_windows::shader_readiness(
                &self.layout.shared.root,
                self.selected_game,
            )
        } else {
            launcher_core::setup::archive_shaders::native_shaders_ready(
                self.selected_game,
                &self.layout.shared.root,
            )
        };
        let native_prefill_ok =
            (native_target || windows_native) && native_shader_readiness.playable();
        let native_prefill_incremental = (native_target || windows_native)
            && native_prefill_ok
            && !native_shader_readiness.is_ready();
        let native_prewarm_pending = matches!(
            native_shader_readiness,
            launcher_core::setup::prepare_signature::PrepareReadiness::PrecompilePending(_)
        );
        let prefill_ok = if native_target || windows_native {
            native_prefill_ok
        } else {
            prefill_entries > 0
        };
        let pending_mods =
            self.mods.snapshot.needs_rebuild || self.mods.snapshot.pending_count() > 0;

        let mut checks = vec![ReadinessCheck {
            id: "consent",
            label: "Installation consent".into(),
            ok: consent_ok,
            detail: if consent_ok {
                self.install_root.display().to_string()
            } else {
                crate::model::PLAY_CONSENT_REASON.into()
            },
        }];
        checks.push(ReadinessCheck {
            id: "game",
            label: format!("{} game support", self.selected_game),
            ok: self.selected_game.launcher_available(),
            detail: self.selected_game.support_note().into(),
        });
        checks.push(ReadinessCheck {
            id: "backend",
            label: format!(
                "{} backend",
                match self.selected_backend {
                    BackendId::Proton => "Proton/UMU",
                    BackendId::NativeLinux => "Native Linux",
                    BackendId::NativeWindows => "Native Windows",
                }
            ),
            ok: backend_available,
            detail: if backend_available {
                self.backend
                    .selected
                    .map(|backend| backend.as_str().to_string())
                    .unwrap_or_else(|| "available".into())
            } else {
                backend_reason
            },
        });
        checks.push(ReadinessCheck {
            id: "executable",
            label: "Game executable".into(),
            ok: entry_ok,
            detail: if entry_ok {
                entry.display().to_string()
            } else {
                format!("{} was not found; run Setup first", entry.display())
            },
        });
        checks.push(ReadinessCheck {
            id: "manifest",
            label: "Install manifest (link)".into(),
            ok: manifest_ok,
            detail: if manifest_ok {
                format!(
                    "{} verified against {} ({link_predicate})",
                    checked_manifest.display(),
                    checked_executable.display()
                )
            } else if !entry_ok && manifest_link {
                format!(
                    "{} has a `link` entry but the executable {} is missing; a link is only evidence together with its artifact",
                    checked_manifest.display(),
                    checked_executable.display()
                )
            } else if let Some(detail) = if windows_native {
                launcher_core::setup::native_windows::package_stale_detail(
                    &self.layout.shared.root,
                    self.selected_game,
                )
            } else {
                None
            } {
                format!("the native Windows installation does not match the current package: {detail}")
            } else {
                let recovery = if windows_native {
                    Some(launcher_core::setup::native_windows::recover_windows_install_manifest(
                        &self.layout.shared.root,
                        self.selected_game,
                    ))
                } else {
                    None
                };
                match recovery {
                    Some(Ok(_)) => format!(
                        "{} or {} is missing or incomplete, but the verified artifacts match the current package; run Setup to repair the record without recompiling",
                        checked_manifest.display(),
                        checked_executable.display()
                    ),
                    Some(Err(error)) => format!(
                        "{} does not verify against {} and the installed artifacts cannot be recovered ({error}); run Setup to relink or repair the record",
                        checked_manifest.display(),
                        checked_executable.display()
                    ),
                    None => format!(
                        "{} is missing or has no completed `link` entry for {} ({link_predicate}); run Setup again",
                        checked_manifest.display(),
                        checked_executable.display()
                    ),
                }
            },
        });
        checks.push(ReadinessCheck {
            id: "lift",
            label: "Lift artifacts".into(),
            ok: lift_ok,
            detail: if lift_ok {
                if xb1 {
                    self.layout
                        .shared
                        .root
                        .join("build")
                        .join("exefs-patched")
                        .display()
                        .to_string()
                } else {
                    self.layout
                        .shared
                        .root
                        .join("build")
                        .join("lift")
                        .display()
                        .to_string()
                }
            } else if xb1 {
                "build/exefs-patched is missing or the recorded XB1 lift records are stale; run Setup"
                    .into()
            } else if let Some(detail) = if windows_native {
                launcher_core::setup::native_windows::package_stale_detail(
                    &self.layout.shared.root,
                    self.selected_game,
                )
            } else {
                None
            } {
                format!("the native Windows lift is not current for the package: {detail}")
            } else {
                "build/lift is missing, incomplete or stale; run Setup".into()
            },
        });
        checks.push(ReadinessCheck {
            id: "prefill",
            label: "Shader prefill".into(),
            ok: prefill_ok,
            detail: if native_prefill_incremental {
                if native_prewarm_pending {
                    format!(
                        "{prefill_entries} translated shader(s) and build/prefilled are present; the optional pipeline prewarm has not finished, and Play prepares it on launch"
                    )
                } else {
                    format!(
                        "{prefill_entries} translated shader(s) and build/prefilled are present; the runtime prepared new shader or pipeline entries after Setup, and Play prepares only those on demand"
                    )
                }
            } else if native_prefill_ok {
                format!(
                    "{prefill_entries} translated shader(s) and build/prefilled are present"
                )
            } else if native_target {
                format!(
                    "native shader translation and build/prefilled are incomplete ({native_shader_readiness}); let Setup finish the shaders step"
                )
            } else if windows_native {
                format!(
                    "the native Windows shader translation or its pipeline preparation is incomplete ({native_shader_readiness}); let Setup finish the shaders step"
                )
            } else if prefill_entries > 0 {
                format!("{prefill_entries} shader cache entr(y/ies) present")
            } else {
                "shader_cache/spirv is empty; let Setup finish the prefill".into()
            },
        });
        checks.push(ReadinessCheck {
            id: "rebuild",
            label: "Mod rebuild".into(),
            ok: !pending_mods,
            detail: if pending_mods {
                "mods are pending a rebuild; run Setup to relink before Play".into()
            } else {
                "no pending module rebuild".into()
            },
        });

        let proton_selected = self
            .compat
            .as_ref()
            .map(|selection| selection.version.clone())
            .or_else(|| self.proton.active.clone());
        // `selected_backend` is the only source of the backend shown on Overview, Setup, Play,
        // Compatibility and the readiness checks. `BackendView` only describes whether that same
        // backend can execute right now.
        let backend_label = Some(match self.selected_backend {
            BackendId::NativeLinux if backend_available => {
                format!("{} · native ELF", self.selected_backend)
            }
            BackendId::NativeLinux => {
                format!("{} selected · backend not available", self.selected_backend)
            }
            BackendId::NativeWindows if backend_available => {
                format!("{} · native PE", self.selected_backend)
            }
            BackendId::NativeWindows => {
                format!("{} selected · backend not available", self.selected_backend)
            }
            BackendId::Proton => match &proton_selected {
                Some(version) => format!("{} · {version}", self.selected_backend),
                None => self.selected_backend.to_string(),
            },
        });
        self.dlc_present = if self.selected_backend == BackendId::NativeWindows {
            launcher_core::platform::native_windows::windows_aoc_dir(
                &self.layout.shared.root,
                self.selected_game,
            )
            .is_some()
        } else {
            self.layout.shared.dlc_root.is_dir()
        };
        let selected_is_native = self.selected_backend == BackendId::NativeLinux;
        self.readiness = InstallationReadiness::evaluate(
            checks,
            backend_label,
            Some(self.selected_backend),
            if selected_is_native {
                None
            } else {
                proton_selected
            },
            self.dlc_present,
        );
    }

    /// Mark the cached readiness stale after a settings save that requires a rebuild. A save that
    /// only changes runtime requests (FPS, language, audio device) must not disable Play.
    pub fn mark_readiness_stale(&mut self, detail: impl Into<String>) {
        self.readiness.mark_stale(detail);
    }

    /// Rebuild every derived service from the install root. Setup writes the config, executable
    /// and manifest after `App::new`; without this the cached backend/target/request kept the
    /// pre-Setup answer until the launcher was restarted. Explicit Refresh, a successful Setup,
    /// a recompile completion and Play end are the only callers.
    pub fn rescan_install(&mut self) {
        let services = crate::services::rescan_for_root(
            self.install_root.clone(),
            self.selected_game,
            self.install_root_explicit,
            self.install_state.clone(),
            self.launcher_config_path.clone(),
            self.proton_paths.roots.clone(),
            self.backend_locked
                .then(|| self.backend_impl.clone())
                .flatten(),
        );
        self.proton_layout = services.layout;
        self.native_layout = services.native_layout;
        self.windows_layout = services.windows_layout;
        self.request = services.request;
        self.compat = services.compat;
        self.proton_backend = services.backend;
        self.native_backend = services.native_backend;
        self.windows_backend = services.windows_backend;
        self.backend_locked = services.backend_locked;
        self.config = services.config;
        self.proton = services.proton;
        self.payload_root = services.payload_root;
        self.context = services.compatibility.clone();
        self.compatibility = CompatibilityFacts::from(&services.compatibility);
        // Setup/update can install a payload; only an engine-verified identity is displayed.
        self.payload_version = launcher_core::setup::payload_display_version(&self.payload_root);
        // Reapply the player's selected backend from the refreshed roots. This keeps a native
        // selection across Setup/recompile instead of silently falling back to Proton.
        self.apply_backend_layout();
        // An explicit rescan is the only moment the other profiles' readiness is re-probed.
        self.refresh_library_readiness();
    }

    /// The one derived-state sequence shared by the first start and every refresh/rescan. Setup
    /// (or an external run) can write the executable, manifest and mod state after these values
    /// were first computed; both paths must re-read them with the same functions.
    fn refresh_derived_state(&mut self) {
        self.refresh_setup();
        self.refresh_readiness();
    }

    /// Cached, allocation-light summary for the Overview page. It performs no filesystem or
    /// network work: every fact was captured by [`App::refresh_readiness`] or a page model.
    pub fn overview(&self) -> OverviewView {
        // The displayed version is the engine-verified payload identity. A bare marker is not
        // authoritative, so a payload whose engine bytes are unrecognised has no version to show.
        let version = self.payload_version.clone();
        // The Updates page manages the launcher image only. This summary reports its last check
        // without performing one; startup does not read launcher state or hash the image.
        let updates = {
            let page = &self.launcher_release;
            let installed = page.installed_version();
            if page.snapshot.releases.is_empty() {
                if page.snapshot.error.is_some() {
                    format!("Launcher {installed} · update check failed")
                } else if page.snapshot.endpoint_configured {
                    format!("Launcher {installed} · no check yet")
                } else {
                    format!("Launcher {installed} · no update source configured")
                }
            } else if let Some(available) = page.snapshot.available_version() {
                format!("Launcher {available} available (installed {installed})")
            } else {
                format!("Launcher {installed} up to date")
            }
        };
        let page = &self.launcher_release;
        let release = page.available_release();
        let launcher_update = LauncherUpdateSummary {
            installed_version: page.installed_version().to_string(),
            available_version: page.snapshot.available_version().map(str::to_string),
            managed: page.snapshot.mode.is_managed(),
            checking: page.snapshot.running,
            error: page.snapshot.error.clone(),
            download_url: page.download_url().map(str::to_string),
            release_page_url: release
                .and_then(|release| release.page_url.clone())
                .or_else(|| Some(GITHUB_RELEASES_PAGE.to_string())),
        };
        let backend = self
            .readiness
            .backend_label
            .clone()
            .unwrap_or_else(|| self.backend.summary());
        // Hide Proton entirely for the native backend: there is no runner, GE-Proton version or
        // UMU selection in that execution path.
        let proton = if self.selected_backend == BackendId::Proton {
            Some(
                self.readiness
                    .proton_selected
                    .clone()
                    .or_else(|| self.proton.active.clone())
                    .unwrap_or_else(|| "not selected yet".into()),
            )
        } else {
            None
        };
        let dlc = if self.dlc_present {
            let path = if self.selected_backend == BackendId::NativeWindows {
                launcher_core::platform::native_windows::windows_aoc_dir(
                    &self.layout.shared.root,
                    self.selected_game,
                )
                .unwrap_or_else(|| self.layout.shared.dlc_root.clone())
            } else {
                self.layout.shared.dlc_root.clone()
            };
            format!("DLC payload present at {}", path.display())
        } else {
            "No DLC payload observed".into()
        };
        let translation = match (
            self.translation.installed_version(),
            self.translation.selection.uses_translation(),
            self.translation.effective_translation_active(),
        ) {
            (Some(installed), true, true) => match &self.unburger_update_check {
                Some(check) => format!("{UNBURGER_MOD_NAME} {}", check.status_line()),
                None => format!("{UNBURGER_MOD_NAME} {installed} installed"),
            },
            (Some(installed), true, false) => format!(
                "{UNBURGER_MOD_NAME} {installed} installed but disabled · Original game text is active"
            ),
            (Some(installed), false, _) => format!(
                "{UNBURGER_MOD_NAME} {installed} installed · Original game selected for the next Setup run"
            ),
            (None, true, _) => format!(
                "{UNBURGER_MOD_NAME} selected ({})",
                self.translation.selection.label()
            ),
            (None, false, _) => "Original game (no translation mod)".into(),
        };
        let voice = self.voice.summary();
        let runtime_executable = self
            .target
            .executable
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.target.executable.display().to_string());
        let runtime = match (self.selected_backend, self.target.kind) {
            (BackendId::NativeLinux, _) => {
                format!("Native Linux ELF · package runtime ({runtime_executable})")
            }
            (BackendId::NativeWindows, _) => {
                format!("Native Windows PE · package runtime ({runtime_executable})")
            }
            (_, InstallKind::Package) => {
                format!("Proton/UMU · package runtime ({runtime_executable})")
            }
            (_, InstallKind::Checkout) => "Developer checkout runtime".to_string(),
        };
        OverviewView {
            title: "Xenoblade Recomp Launcher".to_string(),
            subtitle: "Native Rust + Iced launcher · no game data is shipped or downloaded".into(),
            version,
            runtime,
            readiness: self.readiness.clone(),
            backend,
            proton,
            dlc,
            translation,
            voice,
            updates,
            launcher_update,
            install_root: self.install_root.clone(),
        }
    }

    /// The game skin currently in effect (manual Appearance override or the selected game).
    pub fn game_theme(&self) -> GameTheme {
        self.prefs.resolve_game(self.selected_game)
    }

    /// The one token set for the current tone, game skin and manual scale.
    ///
    /// Widget helpers call this from every row; the cache key makes the palette/scale work happen
    /// once per state generation instead of once per row. The key covers every input, so no
    /// separate invalidation hook can be missed.
    pub fn tokens(&self) -> ThemeTokens {
        let key = (
            self.system_theme == iced::theme::Mode::Dark,
            self.selected_game,
            self.prefs,
        );
        if let Some((cached_key, tokens)) = self.tokens_cache.get() {
            if cached_key == key {
                return tokens;
            }
        }
        let tokens = self.prefs.tokens(key.0, key.1);
        self.tokens_recomputations
            .set(self.tokens_recomputations.get() + 1);
        self.tokens_cache.set(Some((key, tokens)));
        tokens
    }

    /// Number of real [`Self::tokens`] rebuilds since construction. Test/diagnostic helper.
    pub fn tokens_recomputations(&self) -> u64 {
        self.tokens_recomputations.get()
    }

    /// A settled `0..=1` progress pulse. The phase only advances on an active poll tick.
    pub fn pulse(&self) -> f32 {
        self.prefs.motion.pulse(self.animation_phase)
    }

    /// Advance the cheap progress pulse. Called only from a running-worker poll tick, so an idle
    /// shell never schedules a redraw for animation.
    fn advance_animation(&mut self) {
        if self.prefs.motion.allows_full() {
            self.animation_phase = self.animation_phase.wrapping_add(1);
        }
    }

    /// The live Play control state, derived from the single cached [`App::readiness`]. Every Play
    /// button (Overview, the persistent footer and the Play page action) calls this, so they can
    /// never disagree.
    pub fn play_availability(&self) -> PlayAvailability {
        let running = self
            .play_session
            .as_ref()
            .is_some_and(PlaySession::is_running);
        let pid = if running {
            self.play_snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.pid)
        } else {
            None
        };
        if running {
            let suffix = pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default();
            return PlayAvailability {
                enabled: false,
                running: true,
                pid,
                reason: Some(format!(
                    "The game is already running{suffix}. Stop it before starting again."
                )),
            };
        }
        // A profile with `runtime_available` false has no backend of its own. Even a root that
        // happens to contain files must not enable Play, because the launch plan belongs to
        // another title.
        if !self.selected_game.runtime_available() {
            return PlayAvailability::unavailable(format!(
                "{} has no launcher runtime in this build; Play is disabled and no game process is built.",
                self.selected_game
            ));
        }
        match self.readiness.play_reason() {
            Some(reason) => PlayAvailability::unavailable(reason),
            None => PlayAvailability::enabled(),
        }
    }

    /// The direct maintenance action that fits the failed Play check, when there is one. The
    /// action reuses the Setup session; it does not run a second pipeline.
    pub fn maintenance_action(&self) -> Option<MaintenanceAction> {
        let play = self.play_availability();
        if play.enabled || play.running {
            return None;
        }
        self.readiness.maintenance()
    }

    /// Live Setup availability. The filesystem facts are checked here, but the decision is the
    /// pure [`SetupAvailability`] contract so the view and tests agree.
    pub fn setup_availability(&self) -> SetupAvailability {
        let running = self
            .setup_session
            .as_ref()
            .is_some_and(SetupSession::is_running);
        let has_dump = self
            .setup_inputs
            .dump
            .as_ref()
            .is_some_and(|path| path.is_dir());
        let has_exefs_romfs = self
            .setup_inputs
            .exefs
            .as_ref()
            .is_some_and(|path| path.is_dir())
            && self
                .setup_inputs
                .romfs
                .as_ref()
                .is_some_and(|path| path.is_dir());
        let has_import = (self.import_accepted && self.existing_install.available)
            || self.install_input.is_restorable();
        SetupAvailability::for_game(
            self.selected_game,
            self.install_state.is_ready() && self.install_root_explicit,
            running,
            has_dump,
            has_exefs_romfs,
            has_import,
        )
    }

    /// Everything that currently owns the install. Restart is refused while any is active.
    pub fn restart_blockers(&self) -> RestartBlockers {
        RestartBlockers {
            game_running: self
                .play_snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.running)
                || self
                    .play_session
                    .as_ref()
                    .is_some_and(PlaySession::is_running),
            setup_running: self
                .setup_snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.is_running())
                || self
                    .setup_session
                    .as_ref()
                    .is_some_and(SetupSession::is_running),
            update_running: self.launcher_release_running(),
        }
    }

    /// True while the launcher-release worker owns the running image.
    pub fn launcher_release_running(&self) -> bool {
        self.launcher_release_session
            .as_ref()
            .is_some_and(LauncherReleaseSession::is_running)
    }

    /// True from the moment an updater task starts until its terminal snapshot has been applied.
    /// The poll subscription reads this same flag, including after a shell rebuild.
    pub fn launcher_release_watching(&self) -> bool {
        self.launcher_release_watch
    }

    /// `None` when the restart action may be pressed, otherwise the user-visible reason.
    pub fn restart_unavailable_reason(&self) -> Option<String> {
        let blockers = self.restart_blockers();
        if let Some(reason) = blockers.reason() {
            return Some(reason.to_string());
        }
        match self.restart_manager.as_ref() {
            Some(manager) => manager.preflight(&blockers).err().map(|error| error.to_string()),
            None => Some(
                "restart is not available in this session; start the launcher from its own executable"
                    .into(),
            ),
        }
    }

    pub fn import_availability(&self) -> ImportAvailability {
        let running = self
            .setup_session
            .as_ref()
            .is_some_and(SetupSession::is_running);
        ImportAvailability::evaluate(
            self.install_state.is_ready() && self.install_root_explicit,
            self.existing_install.available,
            running,
            self.import_accepted,
        )
    }

    /// Live GE-Proton download controls. The session owns the network and the manifest write;
    /// this only decides whether the buttons may be pressed.
    pub fn proton_download_availability(&self) -> ProtonDownloadAvailability {
        let running = self
            .proton_session
            .as_ref()
            .is_some_and(ProtonInstallSession::is_running);
        let game_running = self
            .play_session
            .as_ref()
            .is_some_and(PlaySession::is_running);
        let (has_catalog, has_selection) = self
            .proton_snapshot
            .as_ref()
            .map(|snapshot| {
                (
                    !snapshot.releases.is_empty(),
                    snapshot.selected_version.is_some(),
                )
            })
            .unwrap_or((false, false));
        ProtonDownloadAvailability::evaluate(
            self.install_state.is_ready() && self.install_root_explicit,
            self.network_allowed,
            running,
            game_running,
            has_catalog,
            has_selection,
        )
    }

    /// Live UNBURGER download controls. A compatible release or local archive must be selected
    /// first; the provider validates and installs it.
    pub fn unburger_download_availability(&self) -> UnburgerDownloadAvailability {
        let install_running = self
            .unburger_session
            .as_ref()
            .is_some_and(UnburgerInstallSession::is_running);
        let update_running = self
            .unburger_update_session
            .as_ref()
            .is_some_and(UnburgerUpdateSession::is_running);
        let running = install_running || update_running;
        let game_running = self
            .play_session
            .as_ref()
            .is_some_and(PlaySession::is_running);
        let blocked = if running {
            Some(crate::model::UNBURGER_RUNNING_REASON)
        } else if game_running {
            Some(crate::model::UNBURGER_GAME_REASON)
        } else if !self.install_root_explicit {
            Some(crate::model::UNBURGER_CONSENT_REASON)
        } else if !self.network_allowed {
            Some(crate::model::UNBURGER_NETWORK_REASON)
        } else {
            None
        };
        UnburgerDownloadAvailability::evaluate(
            self.install_state.is_ready() && self.install_root_explicit,
            self.network_allowed,
            running,
            game_running,
            self.translation.uses_translation(),
        )
        .with_update(self.translation.update.available, blocked)
        .with_force(self.translation.installed_version().is_some(), blocked)
    }

    /// The update worker target for the active game. `None` before a root is chosen.
    fn unburger_update_target(&self) -> Option<UpdateTarget> {
        if !self.install_state.is_ready() {
            return None;
        }
        let root = self.install_root.clone();
        Some(match self.selected_game {
            GameKind::Xc2 => UpdateTarget::Xc2 {
                paths: launcher_unburger::UnburgerPaths::new(root, self.payload_root.clone()),
                python: self.python.clone(),
            },
            GameKind::Xc3 => UpdateTarget::Xc3 {
                paths: launcher_unburger::Xb3Paths::new(root),
                python: self.python.clone(),
                payload_root: self.payload_root.clone(),
            },
            // XB1 DE keeps its own repository, release index and manifest; the update worker
            // reads the XB1 provider and never points at another title's repository.
            GameKind::Xc1 => UpdateTarget::Xc1 {
                paths: launcher_unburger::Xb1Paths::new(root),
            },
            GameKind::Xcx => UpdateTarget::Xcx {
                paths: launcher_unburger::XcxPaths::new(root),
            },
        })
    }

    fn sync_unburger_update_view(&mut self) {
        let applying = self
            .unburger_update_session
            .as_ref()
            .is_some_and(UnburgerUpdateSession::is_running);
        self.translation.update = match &self.unburger_update_check {
            Some(check) => crate::model::UnburgerUpdateView::from_check(
                check,
                self.unburger_update_checking,
                applying,
            ),
            None if self.unburger_update_checking => crate::model::UnburgerUpdateView {
                status: "Checking for a newer UNBURGER release…".into(),
                checking: true,
                applying,
                ..Default::default()
            },
            None => crate::model::UnburgerUpdateView::idle(),
        };
    }

    /// Start a metadata check off the event loop. Automatic checks are skipped when no install is
    /// present; a manual check always runs. A pinned or local install still reports a newer
    /// release, but its policy keeps it from being offered.
    pub fn check_unburger_update(&mut self, manual: bool) -> Task<Message> {
        if self.unburger_update_checking {
            return Task::none();
        }
        if !manual && self.translation.installed_version().is_none() {
            return Task::none();
        }
        let Some(target) = self.unburger_update_target() else {
            return Task::none();
        };
        self.unburger_update_checking = true;
        self.sync_unburger_update_view();
        Task::perform(
            async move { Ok(UnburgerUpdateSession::new(target).check(manual)) },
            Message::UnburgerUpdateChecked,
        )
    }

    /// Apply the offered update through the shared worker. The provider validates the archive and
    /// compares the effective content before writing anything; the enabled state and voice
    /// language of the installed mod are preserved.
    pub fn apply_unburger_update(&mut self) {
        let Some(check) = self.unburger_update_check.clone() else {
            self.status = Some(StatusMessage::error(
                "Check for an available UNBURGER update first.",
            ));
            return;
        };
        let Some(tag) = check.update_tag().map(str::to_string) else {
            self.status = Some(StatusMessage::error(
                "No compatible newer UNBURGER release is offered right now.",
            ));
            return;
        };
        self.start_unburger_update(Some(tag), false);
    }

    /// Request a Force Update. It fetches fresh metadata and a fresh archive, and can reinstall
    /// the same version. Replacing a pinned or local installation needs a second confirmation.
    pub fn request_unburger_force_update(&mut self) {
        let availability = self.unburger_download_availability();
        if !availability.force_update.enabled {
            let reason = availability
                .force_update
                .reason
                .clone()
                .unwrap_or_else(|| "Force update is not available right now.".into());
            self.status = Some(StatusMessage::error(reason));
            return;
        }
        if crate::model::force_update_needs_confirmation(&self.unburger_installed_policy()) {
            self.unburger_force_confirm = true;
            self.status = Some(StatusMessage::info(
                "Force update will replace the pinned or custom UNBURGER install with the latest compatible official release. Confirm to continue.",
            ));
            return;
        }
        self.start_unburger_update(None, true);
    }

    pub fn confirm_unburger_force_update(&mut self) {
        if !self.unburger_force_confirm {
            return;
        }
        self.unburger_force_confirm = false;
        self.start_unburger_update(None, true);
    }

    pub fn cancel_unburger_force_update(&mut self) {
        if self.unburger_force_confirm {
            self.unburger_force_confirm = false;
            self.status = Some(StatusMessage::info(
                "Force update cancelled; the installation was not changed.",
            ));
        }
    }

    fn unburger_installed_policy(&self) -> UpdatePolicy {
        match self.selected_game {
            GameKind::Xc2 => launcher_unburger::manifest::read_unburger(
                &launcher_unburger::UnburgerPaths::new(
                    self.install_root.clone(),
                    self.payload_root.clone(),
                )
                .manifest,
            )
            .installed
            .as_ref()
            .map(|installed| installed.effective_update_policy())
            .unwrap_or_default(),
            GameKind::Xc3 => launcher_unburger::xb3::read_manifest(
                &launcher_unburger::Xb3Paths::new(self.install_root.clone()).manifest,
            )
            .installed
            .as_ref()
            .map(|installed| installed.effective_update_policy())
            .unwrap_or_default(),
            GameKind::Xc1 => launcher_unburger::xb1::read_manifest(
                &launcher_unburger::Xb1Paths::new(self.install_root.clone()).manifest,
            )
            .installed
            .as_ref()
            .map(|installed| installed.effective_update_policy())
            .unwrap_or_default(),
            GameKind::Xcx => launcher_unburger::xcx::read_manifest(
                &launcher_unburger::XcxPaths::new(self.install_root.clone()).manifest,
            )
            .installed
            .as_ref()
            .map(|installed| installed.effective_update_policy())
            .unwrap_or_default(),
        }
    }

    fn start_unburger_update(&mut self, tag: Option<String>, force: bool) {
        self.unburger_force_confirm = false;
        if let Some(message) = self.install_identity_conflict() {
            self.status = Some(StatusMessage::error(message));
            return;
        }
        if self.unburger_update_session.is_none() {
            let Some(target) = self.unburger_update_target() else {
                self.status = Some(StatusMessage::error(
                    "Choose the installation folder before updating UNBURGER.",
                ));
                return;
            };
            self.unburger_update_session = Some(UnburgerUpdateSession::new(target));
        }
        let release_tag = || {
            tag.clone()
                .expect("a normal update always carries the discovered release tag")
        };
        let request = match self.selected_game {
            GameKind::Xc2 => UpdateRequest::Xc2 {
                choice: if force {
                    launcher_unburger::TranslationChoice::ForceLatest
                } else {
                    launcher_unburger::TranslationChoice::Release(release_tag())
                },
                context: self.context.clone(),
                force_update: force,
            },
            GameKind::Xc3 => {
                let main = launcher_unburger::Xb3Paths::new(self.install_root.clone())
                    .exefs_source()
                    .join("main");
                let Some(build_id) = launcher_unburger::ips::read_nso_build_id(&main) else {
                    self.status = Some(StatusMessage::error(
                        "The XB3 main module could not be read; the update cannot be validated.",
                    ));
                    return;
                };
                UpdateRequest::Xc3 {
                    choice: if force {
                        launcher_unburger::Xb3TranslationChoice::ForceLatest
                    } else {
                        launcher_unburger::Xb3TranslationChoice::Release(release_tag())
                    },
                    context: launcher_unburger::Xb3CompatibilityContext::new(build_id),
                    force_update: force,
                }
            }
            GameKind::Xc1 => {
                let main = launcher_unburger::Xb1Paths::new(self.install_root.clone())
                    .exefs
                    .join("main");
                let Some(build_id) = launcher_unburger::ips::read_nso_build_id(&main) else {
                    self.status = Some(StatusMessage::error(
                        "The XB1 DE main module could not be read; the update cannot be validated.",
                    ));
                    return;
                };
                UpdateRequest::Xc1 {
                    choice: if force {
                        launcher_unburger::Xb1TranslationChoice::ForceLatest
                    } else {
                        launcher_unburger::Xb1TranslationChoice::Release(release_tag())
                    },
                    expected_build_id: Some(build_id),
                    force_update: force,
                }
            }
            GameKind::Xcx => {
                let main = launcher_unburger::XcxPaths::new(self.install_root.clone())
                    .exefs
                    .join("main");
                let Some(build_id) = launcher_unburger::ips::read_nso_build_id(&main) else {
                    self.status = Some(StatusMessage::error(
                        "The XBX main module could not be read; the update cannot be validated.",
                    ));
                    return;
                };
                UpdateRequest::Xcx {
                    choice: if force {
                        launcher_unburger::XcxTranslationChoice::ForceLatest
                    } else {
                        launcher_unburger::XcxTranslationChoice::Release(release_tag())
                    },
                    expected_build_id: Some(build_id),
                    force_update: force,
                }
            }
        };
        let game_running = self
            .play_session
            .as_ref()
            .is_some_and(PlaySession::is_running);
        let started = self
            .unburger_update_session
            .as_mut()
            .is_some_and(|session| {
                session.apply_with_consent(
                    request,
                    UnburgerConsent::granted().with_game_running(game_running),
                )
            });
        if started {
            self.unburger_update_finished_notified = false;
            self.status = Some(StatusMessage::info(if force {
                "Applying the UNBURGER force update; fresh metadata and archive are downloaded, and maintenance follows the actual content difference."
            } else {
                "Applying the UNBURGER update; the provider compares the effective content before any write."
            }));
        } else {
            let message = self
                .unburger_update_session
                .as_ref()
                .and_then(|session| session.snapshot().error)
                .unwrap_or_else(|| "The UNBURGER update could not be started.".into());
            self.status = Some(StatusMessage::error(message));
        }
        self.sync_unburger_update_view();
    }

    /// The summary is one ordered list so tests and the view agree.
    /// The compile/link target implied by the one selected backend. Setup, the summary, Play,
    /// Compatibility and Overview read this instead of deriving a second target from `backend`.
    pub fn setup_dispatch(&self) -> SetupDispatch {
        SetupDispatch::for_game(self.selected_backend, &self.layout, self.selected_game)
    }

    /// Whether Setup installs the Xenoblade 2 UNBURGER voice-subtitle pack. Only the title whose
    /// runtime implements the overlay uses this pack; every other title's text language selection
    /// is independent.
    pub fn setup_voice_enabled(&self) -> bool {
        self.voice_subtitles_supported()
            && (self.voice.status.settings.subtitles
                || (self.translation.uses_translation() && !self.voice_explicit_off))
    }

    /// Freeze the selected backend's Setup options without falling back to another backend.
    pub fn setup_run_options(
        &self,
        translation: bool,
        bootstrap: BootstrapSource,
    ) -> SetupRunOptions {
        let proton_selected = self.selected_backend == BackendId::Proton;
        // A native plan has no Proton prefix and no UMU runner. Passing either would let the
        // engine write a Proton wrapper and probe Proton for a plan that never executes it.
        let (umu_run, proton_path, custom_prefix) = if proton_selected {
            (
                self.compat
                    .as_ref()
                    .and_then(|selection| selection.umu_run.clone()),
                self.compat
                    .as_ref()
                    .and_then(|selection| selection.proton_dir.clone()),
                self.compat
                    .as_ref()
                    .and_then(|selection| selection.custom_prefix.clone()),
            )
        } else {
            (None, None, None)
        };
        SetupRunOptions {
            mode: self.setup_mode,
            // The link/shader steps are parameterised by the title; the planner never guesses.
            game: self.selected_game,
            build_target: self.selected_backend.build_target(),
            translation,
            resume: true,
            force: self.maintenance_force.clone(),
            jobs: 0,
            install_root_explicit: true,
            bootstrap,
            // The native ELF target links with the host toolchain and runs its own headless
            // prefill; it does not need the Windows shader harness. The Proton target keeps the
            // existing harness/prefill contract. This is a capability difference, not a
            // fallback: the other target's runner is never substituted.
            require_shader_harness: proton_selected,
            allow_proton_shader_fallback: proton_selected
                && self
                    .compat
                    .as_ref()
                    .and_then(|selection| selection.proton_dir.clone())
                    .is_some(),
            umu_run,
            proton_path,
            custom_prefix,
            ..SetupRunOptions::default()
        }
    }

    /// The chosen game source, worded only from what the player selected. Shared by the XB2
    /// summary and the XB3 blocked summary.
    fn setup_source_line(&self) -> String {
        if let Some(nup) = &self.setup_inputs.nup {
            format!(".nup package {}", nup.display())
        } else if let Some(dump) = &self.setup_inputs.dump {
            format!("dump folder {}", dump.display())
        } else if let (Some(exefs), Some(romfs)) =
            (&self.setup_inputs.exefs, &self.setup_inputs.romfs)
        {
            format!("ExeFS {} + RomFS {}", exefs.display(), romfs.display())
        } else {
            match &self.install_input {
                InstallInputState::ValidImported(input) => {
                    format!(
                        "{} (restored from the installation)",
                        game_input_line(input)
                    )
                }
                InstallInputState::DerivedOnly(input) => format!(
                    "{} (derived artifacts are current; no new import)",
                    game_input_line(input)
                ),
                InstallInputState::NeedsAttention(detail) => detail.clone(),
                InstallInputState::NewNeedsInput => "not chosen yet".into(),
            }
        }
    }

    pub fn setup_summary_lines(&self) -> Vec<String> {
        let source = self.setup_source_line();
        // A profile without a runtime adapter must not borrow another title's build target.
        if !self.selected_game.runtime_available() {
            return vec![
                format!("Source: {source}"),
                format!(
                    "Game: {} (extraction, DLC checks and UNBURGER staging only)",
                    self.selected_game.label()
                ),
                "Runtime: unavailable. This profile has no lift, compile, link or shader adapter, so Start is disabled."
                    .into(),
                format!("Translation: {}", self.translation.selection.label()),
                if self.translation.uses_translation() {
                    "Setup validates and stages the selected UNBURGER archive under mods/UNBURGER and switches the text slot; the lift step then stops because no runtime exists."
                } else {
                    "No IPS is staged, no ExeFS is modified and the lift step stops because no runtime exists."
                }
                .into(),
            ];
        }
        // The UNBURGER voice-subtitle pack belongs to the XB2 runtime. A title without that
        // overlay gets no voice stage in its plan, so the summary names none instead of reporting
        // an unavailable control.
        let dispatch = self.setup_dispatch();
        let mut lines = vec![
            format!("Source: {source}"),
            format!("Game: {}", self.selected_game.label()),
            format!(
                "Backend: {} · build target {}",
                dispatch.backend, dispatch.build_target
            ),
            format!("Link: {}", dispatch.link_step),
            format!("Translation: {}", self.translation.selection.label()),
        ];
        if self.voice_subtitles_supported() {
            let voice = if self.voice.status.settings.subtitles {
                format!("{UNBURGER_VOICE_NAME} (install + activate)")
            } else {
                "off".into()
            };
            lines.push(format!("Voice subtitles: {voice}"));
        }
        lines.push(format!(
            "Game language: {}",
            self.request.language.as_deref().unwrap_or("auto")
        ));
        if dispatch.proton_section_visible {
            let proton = self
                .proton
                .active
                .as_deref()
                .map(|version| format!("installed {version}"))
                .unwrap_or_else(|| "automatic (latest compatible or download)".into());
            lines.push(format!("Proton: {proton}"));
        }
        lines.push(match self.selected_game {
            GameKind::Xc2 => {
                "Translation mod: installed and IPS-patched before Lift. Voice pack: installed in the same run without recompiling."
                    .into()
            }
            GameKind::Xc3 => {
                "Translation mod: installed and IPS-patched before the native link; the XB2 voice pack is never installed into an XB3 root."
                    .into()
            }
            GameKind::Xc1 => {
                "Translation mod: installed and IPS-patched before the native link; the XB2 voice pack is never installed into an XB1 root."
                    .into()
            }
            GameKind::Xcx => {
                "Translation mod: installed and IPS-patched before the native link; the archive stages the text override and its IPS only."
                    .into()
            }
        });
        lines
    }

    pub fn refresh_setup(&mut self) {
        let doctor = doctor_state(&self.backend);
        let translation = translation_state(&self.translation);
        self.install_input = restore_install_input_for_target(
            self.selected_game,
            &self.install_root,
            self.selected_backend.build_target(),
        );
        let evidence =
            SetupEvidence::from_layout(&self.layout, doctor, translation, self.selected_game);
        self.setup_steps = setup_checklist(
            self.setup_mode,
            self.translation.uses_translation(),
            &evidence,
        );
        self.native_link = match self.selected_backend.build_target() {
            launcher_core::runtime::BuildTarget::WindowsGnu => {
                native_link_view(self.host_is_linux, &self.install_root, None, true)
            }
            launcher_core::runtime::BuildTarget::WindowsNative => NativeLinkView::not_applicable(
                "The native Windows boot executable is produced by the launcher-hosted Setup engine (link step), not by the Linux Zig adapter. The Setup checklist reports its artifact.",
            ),
            // The native Linux ELF target links with clang (`probe_native_build`); the Windows
            // Zig adapter never runs there. Probing it would report a missing Zig as a Setup
            // failure on an installation that Play accepts.
            launcher_core::runtime::BuildTarget::LinuxGnu => NativeLinkView::not_applicable(
                "The native Linux ELF build links with clang, so the Windows Zig adapter is not probed. The backend capability and readiness checks cover this target.",
            ),
        };
        self.existing_install = existing_install_view(
            &self.install_root,
            self.translation.uses_translation(),
            self.selected_backend.build_target(),
            self.selected_game,
        );
    }

    pub fn theme(&self) -> iced::Theme {
        self.prefs
            .resolve(self.system_theme == iced::theme::Mode::Dark)
            .iced(self.game_theme())
    }

    pub fn is_dark(&self) -> bool {
        self.prefs
            .resolve(self.system_theme == iced::theme::Mode::Dark)
            .is_dark()
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        update(self, message)
    }

    /// Test-friendly read of the translation step presence without exposing internals.
    pub fn translation_step_present(&self) -> bool {
        self.setup_steps.iter().any(|step| step.id == "translation")
    }
}

/// Exclusivity rule shared by Setup, recompile and Play: one installation has at most one owner
/// at a time. Split out so the rule can be asserted without constructing a live worker.
pub fn owner_conflict(owner: Option<&str>, action: &str) -> Option<String> {
    owner.map(|owner| {
        format!("{owner} is running; {action} cannot own the same installation at once.")
    })
}

fn doctor_state(backend: &BackendView) -> StepState {
    match &backend.capability {
        Some(capability) if capability.available => StepState::Observed {
            evidence: format!("{} capability report is available", capability.backend),
        },
        Some(capability) => StepState::Blocked {
            reason: capability
                .reason
                .clone()
                .unwrap_or_else(|| format!("{} is unavailable", capability.backend)),
        },
        None => StepState::Blocked {
            reason: backend
                .selection_error
                .clone()
                .unwrap_or_else(|| "no backend capability report".into()),
        },
    }
}

fn translation_state(translation: &TranslationView) -> StepState {
    // Installed evidence is authoritative. A provider or release-index failure only affects
    // installing and updating the mod; it never invalidates what the manifest already records.
    if let Some(version) = translation.installed_version() {
        return StepState::Observed {
            evidence: format!("UNBURGER {version} is recorded in the install manifest"),
        };
    }
    // The original game is a deliberate selection, not a missing prerequisite.
    if !translation.selection.uses_translation() {
        return StepState::Pending;
    }
    match &translation.unavailable {
        Some(reason) => StepState::Blocked {
            reason: format!(
                "no installed translation was found, and the provider is unavailable: {reason}"
            ),
        },
        // The mod is selected but not installed yet; Setup installs it.
        None => StepState::Pending,
    }
}

pub fn update(app: &mut App, message: Message) -> Task<Message> {
    match message {
        Message::WindowResized(size) => {
            if (size.width - app.window_size.width).abs() >= 0.5
                || (size.height - app.window_size.height).abs() >= 0.5
            {
                app.window_size = size;
                app.window_size_dirty = true;
            }
        }
        Message::WindowCloseRequested(id) => {
            // One write on close; resizing never touches the launcher document.
            let _ = persist_window_size(app);
            return iced::window::close(id);
        }
        Message::TabSelected(tab) => {
            if !app.tab_available(tab) {
                return Task::none();
            }
            app.tab = tab;
            if tab == Tab::CharacterCustomization {
                app.ensure_character_customization_loaded();
            }
            if matches!(tab, Tab::Graphics | Tab::InGameFeatures) {
                refresh_upscaler_support(app);
            }
            app.ensure_texture_packs_page_use();
        }
        Message::NextTab => {
            app.tab = app.next_visible_tab();
            app.ensure_character_customization_loaded();
            app.ensure_texture_packs_page_use();
        }
        Message::PreviousTab => {
            app.tab = app.previous_visible_tab();
            app.ensure_character_customization_loaded();
            app.ensure_texture_packs_page_use();
        }
        Message::Keyboard(event) => {
            if let iced::keyboard::Event::KeyPressed { key, modifiers, .. } = event {
                if modifiers.control() {
                    match key {
                        iced::keyboard::Key::Character(character) => {
                            if let Some(tab) = Tab::from_shortcut(character.as_ref()) {
                                if app.tab_available(tab) {
                                    app.tab = tab;
                                    app.ensure_character_customization_loaded();
                                    app.ensure_texture_packs_page_use();
                                }
                            }
                        }
                        iced::keyboard::Key::Named(iced::keyboard::key::Named::Tab) => {
                            app.tab = if modifiers.shift() {
                                app.previous_visible_tab()
                            } else {
                                app.next_visible_tab()
                            };
                            app.ensure_character_customization_loaded();
                            app.ensure_texture_packs_page_use();
                        }
                        _ => {}
                    }
                }
            }
        }
        Message::SystemTheme(mode) => app.system_theme = mode,
        Message::ThemeSelected(choice) => {
            app.prefs.theme = choice;
            app.status = Some(StatusMessage::info(format!(
                "Theme set to {} (not persisted).",
                choice.label()
            )));
        }
        Message::GameThemeSelected(choice) => {
            app.prefs.game_theme = choice;
            app.status = Some(StatusMessage::info(format!(
                "Game theme set to {} (view state; not persisted).",
                choice.label()
            )));
        }
        Message::MotionSelected(choice) => {
            app.prefs.motion = choice;
            app.status = Some(StatusMessage::info(format!(
                "{} (view state; not persisted).",
                choice.label()
            )));
        }
        Message::ScaleUp => {
            app.prefs.increase_scale();
            app.status = Some(StatusMessage::info(format!(
                "Interface scale {}%.",
                app.prefs.percent()
            )));
        }
        Message::ScaleDown => {
            app.prefs.decrease_scale();
            app.status = Some(StatusMessage::info(format!(
                "Interface scale {}%.",
                app.prefs.percent()
            )));
        }
        Message::ScaleReset => {
            app.prefs.scale = 1.0;
            app.status = Some(StatusMessage::info("Interface scale reset to 100%."));
        }
        Message::SetupModeSelected(mode) => {
            if refuse_setup_change(app) {
                return Task::none();
            }
            app.setup_mode = mode;
            app.refresh_setup();
            app.status = Some(StatusMessage::info(format!(
                "Setup checklist switched to {} mode.",
                mode.as_str()
            )));
        }
        Message::SetupAdvancedToggle => {
            app.setup_advanced_open = !app.setup_advanced_open;
        }
        Message::PlayAdvancedToggle => {
            app.play_advanced_open = !app.play_advanced_open;
        }
        Message::SetupStart => start_setup(app),
        Message::MaintenanceStart(scope) => start_maintenance(app, scope),
        Message::SetupPause => stop_setup(app, true),
        Message::SetupCancel => stop_setup(app, false),
        Message::SetupImport => accept_import(app),
        Message::SetupTick => {
            app.advance_animation();
            poll_setup(app)
        }
        // Only the pulse moves. The remembered root is being read off-thread by `startup_task`;
        // this proves to the player that verification is still progressing.
        Message::StartupTick => app.advance_animation(),
        Message::SetupFinished(snapshot) => app.apply_setup_finished(&snapshot),
        Message::BackendSelected(id) => {
            app.select_backend(id);
        }
        Message::PlayStart => start_play(app),
        Message::PlayCancel => cancel_play(app),
        Message::PlayTick => {
            app.advance_animation();
            poll_play(app)
        }
        Message::RecompileComplete => {
            app.rescan_install();
            app.status = Some(StatusMessage::info(
                "Recompile finished; installation readiness was recomputed from the new artifacts.",
            ));
        }
        Message::SteamAccountSelected(account) => {
            app.steam_account = Some(account.clone());
            app.steam_write_pending = false;
            app.steam_remove_pending = false;
            app.steam_notice = Some(format!("Steam account {account} selected."));
        }
        Message::SteamWriteRequest => request_steam_write(app),
        Message::SteamWriteConfirm => confirm_steam_write(app),
        Message::SteamWriteCancel => {
            app.steam_write_pending = false;
            app.steam_notice = Some("Steam write cancelled; nothing was changed.".into());
        }
        Message::SteamRemoveRequest => request_steam_remove(app),
        Message::SteamRemoveConfirm => confirm_steam_remove(app),
        Message::SteamRemoveCancel => {
            app.steam_remove_pending = false;
            app.steam_notice = Some("Steam removal cancelled; nothing was changed.".into());
        }
        Message::PickExefs => return pick_folder(Message::ExefsPicked),
        Message::PickRomfs => return pick_folder(Message::RomfsPicked),
        Message::PickDump => return pick_folder(Message::DumpPicked),
        Message::PickLocalArchive => return pick_archive(Message::LocalArchivePicked),
        Message::PickInstallRoot => return pick_folder(install_root_picked_create),
        Message::PickImportRoot => return pick_folder(install_root_picked_import),
        Message::ChangeInstallRoot => return pick_folder(install_root_picked_create),
        Message::RetryInstallRoot => {
            if let Some(path) = app.install_state.path().map(Path::to_path_buf) {
                app.pending_import = false;
                app.install_state = crate::model::InstallState::Locating { path: path.clone() };
                app.onboarding_notice = Some(app.install_state.description());
                app.begin_validation(&path);
                return validate_install_root(
                    path,
                    Some((app.root_apply_context(), false)),
                    app.prepared_app.clone(),
                );
            }
            app.onboarding_notice =
                Some("No remembered location is available; choose an installation folder.".into());
        }
        Message::InstallRootPicked { path: None, import } => {
            app.pending_import = false;
            app.onboarding_notice = Some(if import {
                "Import cancelled; no location changed.".into()
            } else {
                "No folder was chosen; no location changed.".into()
            });
            app.status = Some(StatusMessage::info(
                app.onboarding_notice.clone().unwrap_or_default(),
            ));
        }
        Message::InstallRootPicked {
            path: Some(path),
            import,
        } => {
            app.pending_import = import;
            app.startup_restore = false;
            app.install_state = crate::model::InstallState::Locating { path: path.clone() };
            app.onboarding_notice = Some(app.install_state.description());
            app.begin_validation(&path);
            return validate_install_root(
                path,
                Some((app.root_apply_context(), import)),
                app.prepared_app.clone(),
            );
        }
        Message::InstallRootValidated { path, state } => {
            app.finish_install_validation(&path, state);
            // The rebuilt context deliberately did not touch the *other* remembered roots on this
            // thread. Fill their library rows from the executor.
            let readiness = app.library_readiness_task();
            let update = app.check_unburger_update(false);
            return Task::batch([readiness, update]);
        }
        Message::LibraryReadiness { game, path, ready } => {
            app.set_library_ready(game, &path, ready);
        }
        Message::ExefsPicked(path) => {
            if refuse_setup_change(app) {
                return Task::none();
            }
            app.setup_inputs.exefs = path;
            app.status = Some(picked_status("ExeFS folder", &app.setup_inputs.exefs));
        }
        Message::RomfsPicked(path) => {
            if refuse_setup_change(app) {
                return Task::none();
            }
            app.setup_inputs.romfs = path;
            app.status = Some(picked_status("RomFS folder", &app.setup_inputs.romfs));
        }
        Message::DumpPicked(path) => {
            if refuse_setup_change(app) {
                return Task::none();
            }
            app.setup_inputs.dump = path;
            app.status = Some(picked_status("game dump folder", &app.setup_inputs.dump));
        }
        Message::LocalArchivePicked(path) => {
            app.setup_inputs.local_archive = path.clone();
            match path {
                Some(path) => {
                    app.translation
                        .select(TranslationSelection::LocalArchive(path));
                    if setup_translation_wired(app) {
                        apply_unburger_defaults(app, true);
                        app.refresh_setup();
                    } else {
                        // Selection only: this profile has no provider, so no patch is installed
                        // and no game file is changed.
                        app.nup_notice = Some(format!(
                            "{} selected for {}; this profile has no UNBURGER provider, so installation stays disabled. No game file was changed.",
                            app.translation.selection.label(),
                            app.selected_game
                        ));
                    }
                    app.status = Some(StatusMessage::info(
                        app.translation
                            .local_archive
                            .as_ref()
                            .map(|path| {
                                format!(
                                    "Local UNBURGER archive selected ({}); the GUI does not read, extract or install it.",
                                    path.display()
                                )
                            })
                            .unwrap_or_else(|| "Local archive selected.".into()),
                    ));
                }
                None => {
                    app.status = Some(StatusMessage::info(
                        "File picker cancelled; no path changed.",
                    ));
                }
            }
        }
        Message::TranslationSelected(selection) => {
            if refuse_setup_change(app) {
                return Task::none();
            }
            app.translation.select(selection);
            if setup_translation_wired(app) {
                apply_unburger_defaults(app, true);
                app.refresh_setup();
            }
            app.status = Some(StatusMessage::info(format!(
                "Translation selection: {}.",
                app.translation.selection.label()
            )));
        }
        Message::ReleaseSelected(version) => {
            if refuse_setup_change(app) {
                return Task::none();
            }
            app.translation.select_release(version);
            apply_unburger_defaults(app, true);
            app.refresh_setup();
            app.status = Some(StatusMessage::info(format!(
                "Translation selection: {}.",
                app.translation.selection.label()
            )));
        }
        Message::UpdatesRestartRequest => request_restart(app),
        Message::UpdatesRestartConfirm => return confirm_restart(app),
        Message::UpdatesRestartCancel => {
            app.restart_pending = false;
            app.status = Some(StatusMessage::info(
                "Restart cancelled; nothing was spawned.",
            ));
        }
        Message::LauncherReleaseCheck => start_launcher_release_check(app),
        Message::LauncherReleaseSelected(version) => {
            if app.launcher_release.select(&version) {
                app.status = Some(StatusMessage::info(format!(
                    "Selected launcher {version}; review the notes, then install."
                )));
            } else {
                app.status = Some(StatusMessage::error(
                    "That launcher release is not in the fetched list; run a check again.",
                ));
            }
        }
        Message::LauncherReleaseInstall => start_launcher_release_install(app),
        Message::LauncherReleaseInstallAvailable => {
            if let Some(version) = app
                .launcher_release
                .snapshot
                .available_version()
                .map(str::to_string)
            {
                app.launcher_release.select(&version);
            }
            start_launcher_release_install(app);
        }
        Message::LauncherReleaseCancel => cancel_launcher_release(app),
        Message::LauncherReleaseRollback => start_launcher_release_rollback(app),
        Message::LauncherReleaseShowNotes => show_launcher_release_notes(app),
        Message::LauncherReleaseOpenDownload => open_launcher_release_download(app),
        Message::LauncherReleaseTick => {
            app.advance_animation();
            poll_launcher_release(app)
        }
        Message::ProtonCheck => start_proton_check(app),
        Message::ProtonReleaseSelected(version) => {
            if let Some(session) = app.proton_session.as_ref() {
                if session.select(&version) {
                    app.proton_snapshot = Some(session.snapshot());
                    app.status = Some(StatusMessage::info(format!(
                        "Selected GE-Proton {version}; press Install to download and verify it."
                    )));
                }
            } else {
                app.status = Some(StatusMessage::error(
                    "Fetch the GE-Proton catalog before choosing a release.",
                ));
            }
        }
        Message::ProtonInstall => start_proton_install(app),
        Message::ProtonCancel => cancel_proton(app),
        Message::ProtonTick => {
            app.advance_animation();
            poll_proton(app)
        }
        Message::UnburgerInstall => start_unburger_install(app),
        Message::UnburgerCancel => cancel_unburger(app),
        Message::UnburgerTick => {
            app.advance_animation();
            poll_unburger(app)
        }
        Message::UnburgerCheckUpdate { manual } => {
            return app.check_unburger_update(manual);
        }
        Message::UnburgerUpdateChecked(result) => {
            app.unburger_update_checking = false;
            match result {
                Ok(check) => {
                    app.status = Some(StatusMessage::info(check.status_line()));
                    app.unburger_update_check = Some(check);
                }
                Err(error) => {
                    app.status = Some(StatusMessage::error(format!(
                        "The UNBURGER update check could not run: {error}"
                    )));
                }
            }
            app.sync_unburger_update_view();
        }
        Message::UnburgerUpdate => app.apply_unburger_update(),
        Message::UnburgerForceUpdate => app.request_unburger_force_update(),
        Message::UnburgerForceUpdateConfirm => app.confirm_unburger_force_update(),
        Message::UnburgerForceUpdateCancel => app.cancel_unburger_force_update(),
        Message::UnburgerUpdateTick => {
            app.advance_animation();
            return poll_unburger_update(app);
        }
        Message::OpenUnburgerNotes => open_unburger_notes(app),
        Message::DiagnosticsRefresh => refresh_diagnostics(app),
        Message::DiagnosticsLogQuery(query) => {
            app.diagnostics.log_query = query;
            app.diagnostics.refresh_log();
        }
        Message::DiagnosticsLogLevel(level) => {
            app.diagnostics.log_level = level;
            app.diagnostics.refresh_log();
        }
        Message::GameSelected(game) => {
            app.unburger_force_confirm = false;
            app.select_game(game);
            return app.check_unburger_update(false);
        }
        Message::PickNup => return pick_nup(),
        Message::PickSaves => return pick_folder(Message::SavesPicked),
        Message::NupPicked(path) => {
            if refuse_setup_change(app) {
                return Task::none();
            }
            app.setup_inputs.nup = path.clone();
            nup_import(app, path.as_deref());
        }
        Message::NupSwitchGame => nup_switch_game(app),
        Message::NupTick => {
            app.advance_animation();
            poll_nup(app)
        }
        Message::NupCancel => cancel_nup(app),
        Message::SavesPicked(path) => saves_import(app, path.as_deref()),
        Message::OpenReportsDir => open_reports_dir(app),
        Message::FileDropped(path) => {
            if path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("nup"))
            {
                app.setup_inputs.nup = Some(path.clone());
                nup_import(app, Some(&path));
            } else {
                mods_import(app, Some(&path));
            }
        }
        Message::LocaleRefresh => refresh_locale(app),
        Message::LocaleSelected(code) => locale_selected(app, &code),
        Message::UpscalerStart(kind) => start_upscaler(app, kind),
        Message::UpscalerInstallDlss => install_dlss_components(app),
        Message::UpscalerCancel => cancel_upscaler(app),
        Message::UpscalerTick => {
            app.advance_animation();
            poll_upscaler(app)
        }
        Message::UpscalerRefresh => {
            refresh_upscaler_support(app);
            app.status = Some(StatusMessage::info(format!(
                "Native DLSS: {}.",
                app.dlss_support.label()
            )));
        }
        Message::PickModArchive => return pick_mod_archive(),
        Message::PickModFolder => return pick_folder(Message::ModFolderPicked),
        Message::ModArchivePicked(path) => mods_import(app, path.as_deref()),
        Message::ModFolderPicked(path) => mods_import(app, path.as_deref()),
        Message::ModToggle(name, enabled) => mods_set_enabled(app, &name, enabled),
        Message::ModMove(name, up) => mods_move(app, &name, up),
        Message::ModDelete(name) => mods_delete(app, &name),
        Message::ModDeleteRequest(name) => {
            app.mods.pending_delete = Some(name.clone());
            app.status = Some(StatusMessage::info(format!(
                "Press Confirm delete to remove {name:?}, or Cancel."
            )));
        }
        Message::ModDeleteConfirm => {
            if let Some(name) = app.mods.pending_delete.take() {
                mods_delete(app, &name);
            }
        }
        Message::ModDeleteCancel => {
            app.mods.pending_delete = None;
            app.status = Some(StatusMessage::info("Delete cancelled."));
        }
        Message::ModOpenFolder(name) => mods_open_folder(app, &name),
        Message::ModOptionSet(name, key, value) => mods_set_option(app, &name, &key, &value),
        Message::ModCheatSet(name, title, enabled) => mods_set_cheat(app, &name, &title, enabled),
        Message::ModRefresh => refresh_mods(app),
        Message::ModRebuildNow => mods_rebuild(app),
        Message::ModSafeModePlay => mods_safe_mode(app),
        Message::ModViewLog => mods_view_log(app),
        Message::TexturePacksRescan => texture_packs_rescan(app),
        Message::TexturePackToggle(folder, enabled) => {
            texture_packs_set_enabled(app, &folder, enabled)
        }
        Message::TexturePackMove(folder, up) => texture_packs_move(app, &folder, up),
        Message::TexturePacksOpenFolder => open_texture_packs_folder(app),
        Message::VoiceRefresh => refresh_voice(app),
        Message::PickVoicePack => return pick_voice_pack(),
        Message::VoicePackPicked(path) => voice_import(app, path.as_deref(), false),
        Message::VoiceActivate(stem) => voice_activate(app, &stem),
        Message::VoiceLanguageSelected(code) => voice_language(app, &code),
        Message::VoiceDensitySelected(density) => voice_density(app, &density),
        Message::VoiceToggle(enabled) => {
            if refuse_setup_change(app) {
                return Task::none();
            }
            voice_toggle(app, enabled)
        }
        Message::VoiceDeleteRequest(stem) => {
            app.voice.pending_delete = Some(stem.clone());
            app.status = Some(StatusMessage::info(format!(
                "Press Confirm delete to remove {stem:?}, or Cancel."
            )));
        }
        Message::VoiceDeleteConfirm => {
            if let Some(stem) = app.voice.pending_delete.take() {
                voice_delete(app, &stem);
            }
        }
        Message::VoiceDeleteCancel => {
            app.voice.pending_delete = None;
            app.status = Some(StatusMessage::info("Voice pack delete cancelled."));
        }
        Message::VoiceReplaceConfirm => {
            if let Some(path) = app.voice.pending_import.take() {
                voice_import(app, Some(&path), true);
            }
        }
        Message::VoiceReplaceCancel => {
            app.voice.pending_import = None;
            app.status = Some(StatusMessage::info(
                "Replace cancelled; the existing pack was kept.",
            ));
        }
        Message::VoiceOfficialDownload => request_voice_download(app),
        Message::VoiceOfficialDownloadConfirm => start_voice_download(app, true),
        Message::VoiceOfficialDownloadCancel => {
            if app
                .voice_download
                .as_ref()
                .is_some_and(VoiceDownloadSession::is_running)
            {
                cancel_voice_download(app);
            } else {
                app.voice.pending_download = false;
                app.status = Some(StatusMessage::info(
                    "Voice pack download cancelled; the existing pack was kept.",
                ));
            }
        }
        Message::VoiceDownloadTick => {
            app.advance_animation();
            poll_voice_download(app)
        }
        Message::RefreshPreview => {
            app.rescan_install();
            app.status = Some(StatusMessage::info(
                "Installation readiness, backend plan and setup evidence were refreshed without a restart.",
            ));
        }
        Message::SettingChanged(id, value) => {
            app.settings.set(&id, value);
            if id == "settings.upscaler" {
                refresh_upscaler_support(app);
            }
            app.status = Some(StatusMessage::info(format!(
                "Editing {id}; press Save to write it."
            )));
        }
        Message::CharacterBustChanged(pc_id, percent) => {
            app.character_customization
                .set_percent(PcId::new(pc_id), i64::from(percent));
            app.status = Some(StatusMessage::info(
                "Editing a character percentage; press Save to write it.",
            ));
        }
        Message::CharacterRowReset(pc_id) => {
            app.character_customization
                .reset_character(PcId::new(pc_id));
            app.status = Some(StatusMessage::info(
                "Character reset to its original appearance. Press Save to write it.",
            ));
        }
        Message::SchedPolicySelected(policy) => select_sched_policy(app, policy),
        Message::SettingsReset => {
            app.settings.reset();
            app.status = Some(StatusMessage::info(
                "Unsaved setting changes were discarded.",
            ));
        }
        Message::SettingsSave => save_settings(app),
        Message::SettingsQueryChanged(query) => {
            app.settings_query = query;
        }
        Message::PerformAction(id) => return perform_action(app, id),
        Message::CopyText(text) => {
            app.status = Some(StatusMessage::info("Copied to clipboard."));
            return iced::clipboard::write(text);
        }
    }
    Task::none()
}

fn select_sched_policy(app: &mut App, policy: launcher_core::sched::SchedPolicy) {
    use launcher_core::sched::SchedPolicy;
    if policy != SchedPolicy::Default && !app.sched.supports(policy) {
        let reason = app
            .sched
            .selection_reason()
            .unwrap_or("this CPU cannot address that cache group");
        app.status = Some(StatusMessage::error(format!(
            "{} is unavailable here: {reason}. The previous selection stays active.",
            policy.label()
        )));
        return;
    }
    if app.launcher_config_path.as_os_str().is_empty() {
        app.status = Some(StatusMessage::error(
            "No launcher configuration path is available, so the scheduling choice cannot be saved.",
        ));
        return;
    }
    let mut config = LauncherConfig::load(&app.launcher_config_path).config;
    config.set_sched_policy(app.selected_game.id(), policy);
    if let Err(error) = config.save(&app.launcher_config_path) {
        app.status = Some(StatusMessage::error(format!(
            "The scheduling choice could not be saved: {error}"
        )));
        return;
    }
    app.request.sched = policy;
    app.sched = SchedView::detect(
        policy,
        &app.install_root.join("nxrt.ini"),
        &app.install_root.join("launch.env"),
    );
    let mut note = match policy {
        SchedPolicy::Default => {
            format!("Default scheduling selected for {}", app.selected_game)
        }
        _ => format!("{} selected for {}", policy.label(), app.selected_game),
    };
    if let Some(reason) = app.sched.override_reason() {
        note.push_str(&format!(
            "; the explicit override ({reason}) still decides the runtime pool"
        ));
    } else {
        note.push_str(
            "; it applies at the next Play. Setup, relinking and shader caches are not affected",
        );
    }
    app.status = Some(StatusMessage::info(note + "."));
}

fn saved_texture_override_enabled(app: &App) -> bool {
    app.settings
        .snapshot
        .value("settings.pbr_tex_override")
        .is_some_and(|value| {
            crate::model::setting_def("settings.pbr_tex_override")
                .is_some_and(|def| def.toggle_checked(value))
        })
}

fn saved_texture_override_dir(app: &App) -> String {
    app.settings
        .snapshot
        .value("settings.pbr_tex_override_dir")
        .unwrap_or("")
        .to_string()
}

fn refresh_texture_packs_setting(app: &mut App) {
    let enabled = saved_texture_override_enabled(app);
    let dir = saved_texture_override_dir(app);
    let root = TexturePackPaths::for_install_root(&app.install_root, &dir).root;
    let dir_changed = root != app.texture_packs.dir;
    app.texture_packs.enabled = enabled;
    if dir_changed {
        app.texture_packs.dir = root;
        app.texture_packs.snapshot = None;
        app.texture_packs.loaded = false;
        app.texture_packs.error = None;
        app.texture_packs.notice = None;
    }
    if app.selected_game == GameKind::Xc2 && app.tab == Tab::Mods && enabled {
        load_texture_packs(app, false);
    }
}

fn load_texture_packs(app: &mut App, announce: bool) {
    if app.selected_game != GameKind::Xc2 {
        return;
    }
    let enabled = saved_texture_override_enabled(app);
    let dir = saved_texture_override_dir(app);
    let root = app.install_root.clone();
    let summary = app.texture_packs.refresh(&root, &dir, enabled);
    if announce {
        if let Some(error) = app.texture_packs.error.clone() {
            app.status = Some(StatusMessage::error(format!("Texture pack scan: {error}")));
        } else {
            app.status = Some(StatusMessage::info(format!(
                "Rescanned texture packs; {summary}."
            )));
        }
    }
}

fn texture_packs_rescan(app: &mut App) {
    if app.selected_game != GameKind::Xc2 {
        app.status = Some(StatusMessage::info(
            "Texture packs apply to Xenoblade 2 only.",
        ));
        return;
    }
    load_texture_packs(app, true);
}

fn texture_packs_consent(app: &mut App) -> bool {
    if app.install_root_explicit {
        return true;
    }
    let message = "Texture pack changes need an explicitly chosen install root (XC2_INSTALL_ROOT or a folder picker).";
    app.texture_packs.error = Some(message.into());
    app.status = Some(StatusMessage::error(message));
    false
}

fn store_texture_packs_result(
    app: &mut App,
    result: Result<TexturePackSnapshot, launcher_core::texture_packs::TexturePacksError>,
    action: &str,
) {
    match result {
        Ok(snapshot) => {
            app.texture_packs.dir = snapshot.root.clone();
            app.texture_packs.loaded = true;
            app.texture_packs.enabled = saved_texture_override_enabled(app);
            app.texture_packs.error = snapshot.order_error.clone();
            let summary = crate::model::texture_packs_summary(&snapshot);
            app.texture_packs.snapshot = Some(snapshot);
            let message = format!("{action} texture pack; {summary}.");
            app.texture_packs.notice = Some(message.clone());
            app.status = Some(StatusMessage::info(message));
        }
        Err(error) => {
            let message = error.to_string();
            app.texture_packs.error = Some(message.clone());
            app.status = Some(StatusMessage::error(message));
        }
    }
}

fn texture_packs_set_enabled(app: &mut App, folder: &str, enabled: bool) {
    if !texture_packs_consent(app) {
        return;
    }
    let dir = saved_texture_override_dir(app);
    let manager = TexturePacksManager::from_install_root(&app.install_root, &dir);
    let result = manager.set_enabled(folder, enabled);
    store_texture_packs_result(app, result, if enabled { "Enabled" } else { "Disabled" });
}

fn texture_packs_move(app: &mut App, folder: &str, up: bool) {
    if !texture_packs_consent(app) {
        return;
    }
    let dir = saved_texture_override_dir(app);
    let manager = TexturePacksManager::from_install_root(&app.install_root, &dir);
    let result = manager.move_pack(folder, up);
    store_texture_packs_result(app, result, "Reordered");
}

fn open_texture_packs_folder(app: &mut App) {
    if app.selected_game != GameKind::Xc2 {
        return;
    }
    if !texture_packs_consent(app) {
        return;
    }
    let configured = saved_texture_override_dir(app);
    let dir = TexturePackPaths::for_install_root(&app.install_root, &configured).root;
    app.texture_packs.dir = dir.clone();
    match shell::open_directory(&opener(), &dir, true) {
        Ok(path) => {
            app.status = Some(StatusMessage::info(format!(
                "Opened the texture pack folder {}.",
                path.display()
            )))
        }
        Err(error) => app.status = Some(StatusMessage::error(error)),
    }
}

fn save_settings(app: &mut App) {
    if !app.install_root_explicit {
        let message = "Choose an installation folder before saving settings; an explicitly chosen install root (XC2_INSTALL_ROOT or a folder picker) is required.";
        app.settings.error = Some(message.into());
        app.status = Some(StatusMessage::error(message));
        return;
    }
    if let Some(message) = app.install_identity_conflict() {
        app.settings.error = Some(message.clone());
        app.status = Some(StatusMessage::error(message));
        return;
    }
    let edits = app.settings.edits();
    if let Some(edit) = edits.iter().find(|edit| edit.id == "settings.game_lang") {
        if app.translation.uses_translation() && edit.value != "Japanese" {
            let message = format!(
                "{UNBURGER_MOD_NAME} requires the Japanese game language slot. Select Original game (or disable the mod) before changing the game language."
            );
            // The blocked value never becomes the draft; the control snaps back to the
            // language the mod actually requires.
            app.settings.set("settings.game_lang", "Japanese");
            app.settings.error = Some(message.clone());
            app.status = Some(StatusMessage::error(message));
            return;
        }
    }
    if edits.is_empty() {
        app.settings.notice = Some("No setting changed.".into());
        app.status = Some(StatusMessage::info("No setting changed."));
        return;
    }
    let paths = SettingsPaths::from_install_root(&app.install_root);
    let rebuild_required = edits
        .iter()
        .any(|edit| crate::model::setting_def(&edit.id).is_some_and(|def| def.rebuild_required));
    match write_settings(&paths, &edits) {
        Ok(report) => {
            app.settings.reload(&paths);
            app.reload_character_customization_if_loaded();
            refresh_texture_packs_setting(app);
            refresh_upscaler_support(app);
            if let Ok(text) = std::fs::read_to_string(&app.layout.shared.config) {
                app.config = ConfigView::from_text(app.layout.shared.config.clone(), &text);
            }
            match launcher_core::config::launch::request_from_files(&paths) {
                Ok(mut request) => {
                    request.sched = app.sched.policy;
                    app.request = request;
                }
                Err(error) => {
                    app.settings.error = Some(error.to_string());
                }
            }
            app.refresh_backend();
            if rebuild_required {
                app.mark_readiness_stale(
                    "a saved setting requires a rebuild; run Setup before Play",
                );
            } else {
                // Runtime-only edits (FPS, language, audio) must not disable Play.
                app.refresh_readiness();
            }
            let mut message = report.summary();
            if !report.notes.is_empty() {
                message.push(' ');
                message.push_str(&report.notes.join("; "));
            }
            app.settings.notice = Some(message.clone());
            app.status = Some(StatusMessage::info(message));
        }
        Err(error) => {
            let message = error.to_string();
            app.settings.error = Some(message.clone());
            app.status = Some(StatusMessage::error(message));
        }
    }
}

fn save_character_settings(app: &mut App) {
    if !app.character_customization_supported() {
        let message = "Character settings belong to Xenoblade X only.";
        app.character_customization.error = Some(message.into());
        app.status = Some(StatusMessage::error(message));
        return;
    }
    if !app.install_state.is_ready() || !app.install_root_explicit {
        let message =
            "Saving character settings needs an explicitly chosen Xenoblade X installation.";
        app.character_customization.error = Some(message.into());
        app.status = Some(StatusMessage::error(message));
        return;
    }
    let edits = app.character_customization.edits();
    if edits.is_empty() {
        app.character_customization.notice = Some("No character setting changed.".into());
        app.status = Some(StatusMessage::info("No character setting changed."));
        return;
    }
    let nxrt_ini = SettingsPaths::from_install_root(&app.install_root).nxrt_ini;
    match launcher_core::character_prefs::write_bust_prefs(&nxrt_ini, &edits) {
        Ok(()) => {
            app.character_customization.mark_saved();
            if let Ok(text) = std::fs::read_to_string(&app.layout.shared.config) {
                app.config = ConfigView::from_text(app.layout.shared.config.clone(), &text);
            }
            let message = format!(
                "Saved {} character preference{} in [xcx].",
                edits.len(),
                if edits.len() == 1 { "" } else { "s" }
            );
            app.character_customization.notice = Some(message.clone());
            app.status = Some(StatusMessage::info(message));
        }
        Err(error) => {
            let message = error.to_string();
            app.character_customization.error = Some(message.clone());
            app.status = Some(StatusMessage::error(message));
        }
    }
}

/// Accept the read-only import offer. This only records consent: Start still has to run. The
/// orchestrator then re-verifies each artifact through `resume_completed_steps`.
fn accept_import(app: &mut App) {
    let availability = app.import_availability();
    if !availability.enabled {
        let reason = availability
            .reason
            .unwrap_or_else(|| crate::model::SETUP_IMPORT_REASON.into());
        app.status = Some(StatusMessage::error(reason));
        return;
    }
    app.import_accepted = true;
    let steps = if app.existing_install.verified_steps.is_empty() {
        "no step is reusable yet; Start will run the normal pipeline".to_string()
    } else {
        format!(
            "verified steps will be reused: {}",
            app.existing_install.verified_steps.join(", ")
        )
    };
    app.status = Some(StatusMessage::info(format!(
        "Existing installation accepted; {steps}. No file was moved or rewritten by the import."
    )));
}

fn setup_is_running(app: &App) -> bool {
    app.setup_session
        .as_ref()
        .is_some_and(SetupSession::is_running)
}

/// A running request is frozen. Changing a choice requires Pause/Cancel and an explicit
/// re-plan instead of silently diverging from the summary the player confirmed.
fn refuse_setup_change(app: &mut App) -> bool {
    if setup_is_running(app) {
        app.status = Some(StatusMessage::info(
            "Setup is running with the choices confirmed at Start. Pause or Cancel before changing them.",
        ));
        true
    } else {
        false
    }
}

/// One-line description of a game source, shared by the Setup summary and the restore notice.
fn game_input_line(input: &GameInput) -> String {
    match input {
        GameInput::Exefs { exefs, romfs } => {
            format!("ExeFS {} + RomFS {}", exefs.display(), romfs.display())
        }
        GameInput::Dump(path) => format!("dump folder {}", path.display()),
        GameInput::Nup(path) => format!(".nup package {}", path.display()),
    }
}

/// Run the maintenance action a failed readiness check named. It reuses the Setup session and
/// its resume revalidation: only the named step runs and every valid artifact before it is
/// skipped. Rebuild Shader Cache additionally discards the translated cache first, because a
/// cache the player asked to rebuild must not be refreshed in place.
fn start_maintenance(app: &mut App, scope: MaintenanceScope) {
    if setup_is_running(app) {
        app.status = Some(StatusMessage::info("Setup is already running."));
        return;
    }
    // A maintenance run needs the game source the installation already carries. When that is
    // genuinely missing or partial, send the player to Setup with the exact reason instead of
    // starting a run that cannot ingest.
    if let InstallInputState::NeedsAttention(detail) = &app.install_input {
        app.tab = Tab::Setup;
        app.status = Some(StatusMessage::error(detail.clone()));
        return;
    }
    if !app.install_input.is_restorable() {
        app.tab = Tab::Setup;
        app.status = Some(StatusMessage::error(crate::model::SETUP_INPUT_REASON));
        return;
    }
    app.maintenance_force = scope.force_step().into_iter().collect();
    // "Rebuild Shader Cache" is the explicit destructive action: discard the translations and the
    // preparation so the run rebuilds from the archive. When the translated `.spv` cache is
    // already complete and only `pipeline_cache.bin` is missing (for example after a crash that
    // left `pipeline_cache.bin.tmp` behind), keep the translated shaders and only force the
    // `shaders` step to re-prepare the pipeline cache. The reset happens inside `start_setup_with`
    // after every precondition check, so a refused run (the installation is owned by another
    // action, or the input is missing) leaves the cache untouched. The relink and resume scopes
    // stay non-destructive.
    let reset_shader_cache = scope == MaintenanceScope::ShaderCache
        && !only_pipeline_cache_missing(
            app.selected_game,
            &app.install_root,
            app.selected_backend,
        );
    start_setup_with(app, reset_shader_cache);
    app.maintenance_force.clear();
}

fn only_pipeline_cache_missing(
    game: GameKind,
    install_root: &Path,
    backend: BackendId,
) -> bool {
    let target = backend.build_target();
    let Ok(layout) =
        launcher_core::setup::archive_shaders::ArchiveShaderLayout::for_target(
            game,
            install_root,
            target,
        )
    else {
        return false;
    };
    if !launcher_core::setup::archive_shaders::scan_layout(&layout).native_complete() {
        return false;
    }
    let readiness = if backend == BackendId::NativeWindows {
        launcher_core::setup::native_windows::shader_readiness(install_root, game)
    } else {
        launcher_core::setup::archive_shaders::native_shaders_ready(game, install_root)
    };
    matches!(
        readiness,
        launcher_core::setup::prepare_signature::PrepareReadiness::Stale(detail)
            if detail.contains("pipeline_cache")
    )
}

fn start_setup(app: &mut App) {
    start_setup_with(app, false);
}

fn start_setup_with(app: &mut App, reset_shader_cache: bool) {
    if app
        .setup_session
        .as_ref()
        .is_some_and(SetupSession::is_running)
    {
        app.status = Some(StatusMessage::info("Setup is already running."));
        return;
    }
    if let Some(message) = owner_conflict(app.install_owner(), "Setup") {
        app.status = Some(StatusMessage::error(message));
        return;
    }
    if let Some(message) = app.install_identity_conflict() {
        app.status = Some(StatusMessage::error(message));
        return;
    }
    let availability = app.setup_availability();
    if !availability.enabled {
        let reason = availability
            .reason
            .unwrap_or_else(|| crate::model::SETUP_REASON.into());
        app.status = Some(StatusMessage::error(reason));
        return;
    }
    let input = match (
        &app.setup_inputs.exefs,
        &app.setup_inputs.romfs,
        &app.setup_inputs.dump,
    ) {
        (Some(exefs), Some(romfs), _) => GameInput::Exefs {
            exefs: exefs.clone(),
            romfs: romfs.clone(),
        },
        (_, _, Some(dump)) => GameInput::Dump(dump.clone()),
        _ => match app.install_input.clone() {
            // A validated installation already carries its ExeFS/RomFS (or its retained dump).
            // Reusing it is not a new import: the same shared validation runs again in the
            // orchestrator, and the doctor/ingest steps still prove identity and Build ID.
            InstallInputState::ValidImported(input) | InstallInputState::DerivedOnly(input) => {
                input
            }
            InstallInputState::NeedsAttention(detail) => {
                app.status = Some(StatusMessage::error(detail));
                return;
            }
            InstallInputState::NewNeedsInput => {
                if let Some(dump) = detect_existing_nup_dump(&app.install_root) {
                    // Existing input recovery: a finished NUP extraction is reused, never extracted again.
                    GameInput::Dump(dump)
                } else {
                    app.status = Some(StatusMessage::error(crate::model::SETUP_INPUT_REASON));
                    return;
                }
            }
        },
    };
    let python = match std::env::var_os("XC2_PYTHON").filter(|value| !value.is_empty()) {
        // An explicit interpreter override is authoritative; the doctor and venv report it
        // directly instead of replacing it with another PATH candidate.
        Some(value) => PathBuf::from(value),
        None => bundled_managed_python()
            .or_else(|| find_native_python(None, true))
            .unwrap_or_else(|| app.python.clone()),
    };
    let native = match std::env::var_os("XC2_ZIG").map(PathBuf::from) {
        Some(zig) => NativeLinuxSetup::with_zig(zig),
        None => NativeLinuxSetup::detected(),
    };
    let translation = app.translation.uses_translation();
    let voice = app.setup_voice_enabled();
    let source = match &input {
        GameInput::Dump(path) => format!("dump {}", path.display()),
        GameInput::Nup(path) => format!(".nup {}", path.display()),
        GameInput::Exefs { exefs, romfs } => {
            format!("ExeFS {} + RomFS {}", exefs.display(), romfs.display())
        }
    };
    app.setup_plan = Some(SetupPlan {
        source,
        translation: app.translation.selection.clone(),
        voice,
        game_language: app
            .request
            .language
            .clone()
            .unwrap_or_else(|| "auto".into()),
        proton: app
            .proton
            .active
            .clone()
            .unwrap_or_else(|| "automatic".into()),
        mode: app.setup_mode,
        backend: app.selected_backend,
        build_target: app.selected_backend.build_target().as_str(),
    });
    let request = SetupRequest {
        python,
        payload_root: InstallLayout::resolve(&app.install_root).payload_root,
        install_root: app.install_root.clone(),
        input,
        jobs: 0,
        dry_run: false,
        skip: Vec::new(),
        aoc_dir: None,
    };
    let bootstrap = match std::env::var_os("XC2_UPSTREAM_ARCHIVE").map(PathBuf::from) {
        Some(path) => {
            let sums = path
                .parent()
                .map(|parent| parent.join("SHA256SUMS.txt"))
                .filter(|candidate| candidate.is_file());
            BootstrapSource::Archive { path, sums }
        }
        None if app.network_allowed => BootstrapSource::Official,
        None => BootstrapSource::None,
    };
    let options = app.setup_run_options(translation, bootstrap);
    let hook: Option<Arc<dyn TranslationHook>> = if translation || voice {
        Some(Arc::new(UnburgerSetupHook {
            selection: app.translation.selection.clone(),
            voice,
            game: app.selected_game,
        }))
    } else {
        None
    };
    if reset_shader_cache {
        if let Err(detail) =
            launcher_core::setup::archive_shaders::reset_translated_cache_for_target(
                app.selected_game,
                &app.install_root,
                app.selected_backend.build_target(),
            )
        {
            app.status = Some(StatusMessage::error(format!(
                "Could not rebuild the shader cache: {detail}"
            )));
            return;
        }
    }
    app.setup_context = Some((app.selected_game, app.install_root.clone()));
    let session = SetupSession::start(
        SetupSessionConfig {
            request,
            options,
            native,
        },
        hook,
    );
    app.setup_snapshot = Some(session.snapshot());
    app.setup_session = Some(session);
    app.setup_finished_notified = false;
    app.status = Some(StatusMessage::info(
        "Setup started. Pause stops the running step; Start resumes from the completed artifacts.",
    ));
}

fn stop_setup(app: &mut App, pause: bool) {
    let Some(session) = app.setup_session.as_ref() else {
        app.status = Some(StatusMessage::info("No Setup run is active."));
        return;
    };
    if pause {
        session.pause();
    } else {
        session.cancel();
    }
    app.setup_snapshot = Some(session.snapshot());
    app.status = Some(StatusMessage::info(if pause {
        "Pause requested: the running step is being interrupted; completed steps stay reusable."
    } else {
        "Cancel requested: the running step is being interrupted."
    }));
}

fn poll_setup(app: &mut App) {
    let Some(session) = app.setup_session.as_ref() else {
        return;
    };
    let context_matches = app
        .setup_context
        .as_ref()
        .is_some_and(|(game, root)| *game == app.selected_game && *root == app.install_root);
    if !context_matches {
        // Setup for another profile/root; never apply its snapshot to this context.
        app.setup_session = None;
        app.setup_context = None;
        return;
    }
    let snapshot = session.snapshot();
    let finished = !snapshot.running;
    if finished && !app.setup_finished_notified {
        app.apply_setup_finished(&snapshot);
    } else {
        app.setup_snapshot = Some(snapshot);
    }
}

fn start_play(app: &mut App) {
    if app
        .play_session
        .as_ref()
        .is_some_and(PlaySession::is_running)
    {
        app.status = Some(StatusMessage::info(
            "The game is already running; stop it before starting again.",
        ));
        return;
    }
    if !app.install_root_explicit {
        app.status = Some(StatusMessage::error(crate::model::PLAY_CONSENT_REASON));
        return;
    }
    if let Some(message) = app.install_identity_conflict() {
        app.status = Some(StatusMessage::error(message));
        return;
    }
    if let Some(message) = owner_conflict(app.install_owner(), "Play") {
        app.status = Some(StatusMessage::error(message));
        return;
    }
    if let Some(reason) = app.readiness.play_reason() {
        app.status = Some(StatusMessage::error(reason));
        return;
    }
    let Some(backend) = app.backend_impl.as_ref().cloned() else {
        app.status = Some(StatusMessage::error(
            "No execution backend was discovered. Play stays disabled; this is not a launch failure.",
        ));
        return;
    };
    let config = PlaySessionConfig {
        target: app.target.clone(),
        request: app.request.clone(),
        backend,
        install_root: app.install_root.clone(),
        install_root_explicit: app.install_root_explicit,
    };
    match PlaySession::start(config) {
        Ok(session) => {
            app.play_snapshot = Some(session.snapshot());
            app.play_session = Some(session);
            app.play_context = Some((app.selected_game, app.install_root.clone()));
            app.play_finished_notified = false;
            app.status = Some(StatusMessage::info(
                "Game started. The session snapshot updates while it runs; Stop signals only this session's process group.",
            ));
        }
        Err(error) => {
            app.play_snapshot = None;
            app.status = Some(StatusMessage::error(error.to_string()));
        }
    }
}

fn cancel_play(app: &mut App) {
    let Some(session) = app.play_session.as_ref() else {
        app.status = Some(StatusMessage::info("No game session is running."));
        return;
    };
    session.cancel();
    app.play_snapshot = Some(session.snapshot());
    app.status = Some(StatusMessage::info(
        "Stop requested: only this session's process group is being terminated.",
    ));
}

fn poll_play(app: &mut App) {
    let Some(session) = app.play_session.as_ref() else {
        return;
    };
    let context_matches = app
        .play_context
        .as_ref()
        .is_some_and(|(game, root)| *game == app.selected_game && *root == app.install_root);
    if !context_matches {
        app.play_session = None;
        app.play_context = None;
        return;
    }
    let snapshot = session.snapshot();
    let finished = !snapshot.running;
    app.play_snapshot = Some(snapshot.clone());
    if finished && !app.play_finished_notified {
        app.play_finished_notified = true;
        app.status = Some(match snapshot.state {
            PlayRunState::Complete => StatusMessage::info(format!(
                "Game exited normally (exit code {}).",
                snapshot.exit_code.unwrap_or(0)
            )),
            PlayRunState::Cancelled => StatusMessage::info(
                "Game stopped by the launcher; only this session's process group was signalled.",
            ),
            PlayRunState::Failed => {
                StatusMessage::error(snapshot.error.clone().unwrap_or_else(|| {
                    match snapshot.exit_code {
                        Some(code) => format!("Game failed (exit code {code})."),
                        None => "Game failed; see the session log.".into(),
                    }
                }))
            }
            PlayRunState::Running => StatusMessage::info("Game is running."),
        });
        // A run can add save data or logs; recompute readiness so the next Play decision is
        // authoritative without requiring a launcher restart.
        app.refresh_readiness();
    }
}

/// Read-only summary of an existing installation for the import flow. It only reads the
/// executable and `build/install-manifest.json`; accepting the import is a separate consent step.
fn import_summary(root: &Path) -> String {
    let existing = detect_existing_install(root);
    let plan = plan_import(&existing, false);
    if existing.payload_root.is_none() && existing.executable.is_none() {
        return format!(
            "No reusable installation was found in {}. Setup can still build from a dump or package.",
            root.display()
        );
    }
    let reusable = if plan.skip.is_empty() {
        "no verified steps".to_string()
    } else {
        format!("verified steps: {}", plan.skip.join(", "))
    };
    let remaining = if plan.run.is_empty() {
        "nothing left to run".to_string()
    } else {
        format!("remaining steps: {}", plan.run.join(", "))
    };
    format!("Imported {}. {reusable}; {remaining}.", root.display())
}

fn request_restart(app: &mut App) {
    if let Some(reason) = app.restart_unavailable_reason() {
        app.restart_pending = false;
        app.restart_notice = Some(reason.clone());
        app.status = Some(StatusMessage::error(reason));
        return;
    }
    app.restart_pending = true;
    app.restart_notice = None;
    app.status = Some(StatusMessage::info(
        "Press Restart now to confirm. The launcher starts a new copy with the same arguments, environment and install root; the game and Setup must be idle.",
    ));
}

fn confirm_restart(app: &mut App) -> Task<Message> {
    if !app.restart_pending {
        let message = "Select Restart launcher before confirming.".to_string();
        app.restart_notice = Some(message.clone());
        app.status = Some(StatusMessage::error(message));
        return Task::none();
    }
    let Some(manager) = app.restart_manager.as_ref() else {
        app.restart_pending = false;
        let message =
            "restart is not available in this session; start the launcher from its own executable"
                .to_string();
        app.restart_notice = Some(message.clone());
        app.status = Some(StatusMessage::error(message));
        return Task::none();
    };
    let blockers = app.restart_blockers();
    match manager.restart(RestartConsent::granted(), &blockers) {
        Ok(outcome) => {
            app.restart_pending = false;
            app.restart_notice = Some(format!(
                "Started a new launcher (pid {}); closing this window.",
                outcome.pid
            ));
            app.status = Some(StatusMessage::info(format!(
                "Restarted {} (pid {}). Closing this window.",
                outcome.program.display(),
                outcome.pid
            )));
            iced::exit()
        }
        Err(error) => {
            app.restart_pending = false;
            let message = error.to_string();
            app.restart_notice = Some(message.clone());
            app.status = Some(StatusMessage::error(message));
            Task::none()
        }
    }
}

fn launcher_release_error(app: &mut App, message: String) {
    app.launcher_release.snapshot.error = Some(message.clone());
    app.status = Some(StatusMessage::error(message));
}

fn launcher_release_consent(game_running: bool) -> UpdateConsent {
    if game_running {
        UpdateConsent::during_game()
    } else {
        UpdateConsent::granted()
    }
}

fn ensure_launcher_release_session(app: &mut App) -> bool {
    if app.launcher_release_session.is_some() {
        return true;
    }
    match LauncherReleaseSession::from_env() {
        Ok(session) => {
            let snapshot = session.snapshot();
            app.launcher_release.apply_snapshot(&snapshot);
            app.launcher_release_session = Some(session);
            true
        }
        Err(error) => {
            launcher_release_error(app, error.to_string());
            false
        }
    }
}

fn refresh_launcher_release(app: &mut App) {
    let snapshot = app
        .launcher_release_session
        .as_ref()
        .map(LauncherReleaseSession::snapshot);
    if let Some(snapshot) = snapshot {
        app.launcher_release.apply_snapshot(&snapshot);
    }
}

fn start_launcher_release_check(app: &mut App) {
    let busy = app.launcher_release_running();
    if !app.launcher_release.can_check(busy) {
        let message = if busy {
            "A launcher update is already running; wait for it to finish.".to_string()
        } else {
            format!(
                "No launcher update source is configured. Set {RELEASE_INDEX_ENV} to an HTTPS index or a local JSON file."
            )
        };
        launcher_release_error(app, message);
        return;
    }
    if !ensure_launcher_release_session(app) {
        return;
    }
    let started = app
        .launcher_release_session
        .as_mut()
        .is_some_and(LauncherReleaseSession::check);
    if started {
        app.launcher_release_finished_notified = false;
        app.launcher_release_watch = true;
        app.launcher_release.snapshot.error = None;
        refresh_launcher_release(app);
        app.status = Some(StatusMessage::info("Checking for a launcher update."));
    } else {
        let message = app
            .launcher_release_session
            .as_ref()
            .and_then(|session| session.snapshot().error)
            .unwrap_or_else(|| "The launcher release check could not start.".into());
        launcher_release_error(app, message);
    }
}

fn start_launcher_release_install(app: &mut App) {
    let busy = app.launcher_release_running();
    let game_running = app.restart_blockers().game_running;
    if let Some(reason) = app.launcher_release.mutation_reason(busy, game_running) {
        launcher_release_error(app, reason);
        return;
    }
    let Some(version) = app.launcher_release.selected_version().map(str::to_string) else {
        launcher_release_error(
            app,
            "Choose a launcher release first; run a check to load the release list.".into(),
        );
        return;
    };
    if !ensure_launcher_release_session(app) {
        return;
    }
    let consent = launcher_release_consent(game_running);
    let started = app
        .launcher_release_session
        .as_mut()
        .is_some_and(|session| session.install_version(&version, consent));
    if started {
        app.launcher_release_finished_notified = false;
        app.launcher_release_watch = true;
        app.launcher_release.snapshot.error = None;
        refresh_launcher_release(app);
        app.status = Some(StatusMessage::info(format!(
            "Downloading and verifying launcher {version}; the previous image stays available for rollback."
        )));
    } else {
        let message = app
            .launcher_release_session
            .as_ref()
            .and_then(|session| session.snapshot().error)
            .unwrap_or_else(|| "The launcher update could not be started.".into());
        launcher_release_error(app, message);
    }
}

fn start_launcher_release_rollback(app: &mut App) {
    let busy = app.launcher_release_running();
    let game_running = app.restart_blockers().game_running;
    if let Some(reason) = app.launcher_release.mutation_reason(busy, game_running) {
        launcher_release_error(app, reason);
        return;
    }
    if !ensure_launcher_release_session(app) {
        return;
    }
    let consent = launcher_release_consent(game_running);
    let started = app
        .launcher_release_session
        .as_mut()
        .is_some_and(|session| session.rollback(consent));
    if started {
        app.launcher_release_finished_notified = false;
        app.launcher_release_watch = true;
        app.launcher_release.snapshot.error = None;
        refresh_launcher_release(app);
        app.status = Some(StatusMessage::info(
            "Restoring the retained launcher image.",
        ));
    } else {
        let message = app
            .launcher_release_session
            .as_ref()
            .and_then(|session| session.snapshot().error)
            .unwrap_or_else(|| "The launcher rollback could not start.".into());
        launcher_release_error(app, message);
    }
}

fn cancel_launcher_release(app: &mut App) {
    if let Some(session) = app.launcher_release_session.as_ref() {
        session.cancel();
        app.status = Some(StatusMessage::info(
            "Cancel requested; the partial launcher download is kept for resume.",
        ));
    }
}

/// Move to the Updates page with the available release selected, so its notes are visible. This
/// is the Overview notification's notes action and uses the same page state as the Updates card.
fn show_launcher_release_notes(app: &mut App) {
    if !app.tab_available(Tab::Updates) {
        return;
    }
    if let Some(version) = app
        .launcher_release
        .available_release()
        .map(|release| release.version.clone())
    {
        app.launcher_release.select(&version);
    }
    app.tab = Tab::Updates;
}

/// Open the official release asset for an unmanaged build. The launcher cannot replace a
/// development binary or an extracted image itself, so it sends the player to the published
/// AppImage instead of writing beside the running executable.
fn open_launcher_release_download(app: &mut App) {
    let url = app
        .launcher_release
        .download_url()
        .map(str::to_string)
        .or_else(|| {
            app.launcher_release
                .available_release()
                .and_then(|release| release.page_url.clone())
        })
        .unwrap_or_else(|| GITHUB_RELEASES_PAGE.to_string());
    match shell::open_url(&opener(), &url) {
        Ok(_) => {
            app.status = Some(StatusMessage::info(
                "Opened the official launcher release in the default browser.",
            ))
        }
        Err(error) => app.status = Some(StatusMessage::error(error)),
    }
}

fn poll_launcher_release(app: &mut App) {
    let Some(session) = app.launcher_release_session.as_ref() else {
        return;
    };
    let snapshot = session.snapshot();
    let finished = !snapshot.running;
    app.launcher_release.apply_snapshot(&snapshot);
    if finished {
        app.launcher_release_watch = false;
    }
    if finished && !app.launcher_release_finished_notified {
        app.launcher_release_finished_notified = true;
        app.status = Some(match snapshot.state {
            LauncherReleaseRunState::Done | LauncherReleaseRunState::Cancelled => {
                StatusMessage::info(snapshot.message)
            }
            LauncherReleaseRunState::Failed => StatusMessage::error(
                snapshot
                    .error
                    .unwrap_or_else(|| "The launcher update failed; see the Updates page.".into()),
            ),
            _ => StatusMessage::info(snapshot.message),
        });
    }
}

fn ensure_proton_session(app: &mut App) -> bool {
    if app.proton_session.is_none() {
        let session = ProtonInstallSession::new(app.proton_paths.clone());
        app.proton_snapshot = Some(session.snapshot());
        app.proton_session = Some(session);
    }
    app.proton_session.is_some()
}

fn start_proton_check(app: &mut App) {
    let availability = app.proton_download_availability();
    if !availability.check.enabled {
        let reason = availability
            .check
            .reason
            .unwrap_or_else(|| crate::model::PROTON_CONSENT_REASON.into());
        app.status = Some(StatusMessage::error(reason));
        return;
    }
    if !ensure_proton_session(app) {
        return;
    }
    let started = app
        .proton_session
        .as_mut()
        .is_some_and(ProtonInstallSession::fetch);
    if started {
        app.proton_finished_notified = false;
        app.status = Some(StatusMessage::info(
            "Fetching the official GE-Proton release list (read-only).",
        ));
    } else {
        app.status = Some(StatusMessage::error(
            "A GE-Proton operation is already running; wait for it to finish.",
        ));
    }
}

fn start_proton_install(app: &mut App) {
    let availability = app.proton_download_availability();
    if !availability.install.enabled {
        let reason = availability
            .install
            .reason
            .unwrap_or_else(|| crate::model::PROTON_CATALOG_REASON.into());
        app.status = Some(StatusMessage::error(reason));
        return;
    }
    let Some(version) = app
        .proton_snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.selected_version.clone())
    else {
        app.status = Some(StatusMessage::error(crate::model::PROTON_CATALOG_REASON));
        return;
    };
    let game_running = app
        .play_session
        .as_ref()
        .is_some_and(PlaySession::is_running);
    if !ensure_proton_session(app) {
        return;
    }
    let started = app.proton_session.as_mut().is_some_and(|session| {
        session.install_with_consent(
            &version,
            ProtonConsent::granted().with_game_running(game_running),
        )
    });
    if started {
        app.proton_finished_notified = false;
        app.status = Some(StatusMessage::info(format!(
            "Downloading GE-Proton {version}; the SHA-512 is verified before the manifest changes."
        )));
    } else {
        let message = app
            .proton_session
            .as_ref()
            .and_then(|session| session.snapshot().error)
            .unwrap_or_else(|| "The GE-Proton install could not be started.".into());
        app.status = Some(StatusMessage::error(message));
    }
}

fn cancel_proton(app: &mut App) {
    if let Some(session) = app.proton_session.as_ref() {
        session.cancel();
        app.status = Some(StatusMessage::info(
            "Cancel requested; the partial Proton download is kept for resume.",
        ));
    }
}

fn poll_proton(app: &mut App) {
    let Some(session) = app.proton_session.as_ref() else {
        return;
    };
    let snapshot = session.snapshot();
    let finished = !snapshot.running;
    let installed = snapshot.installed.is_some();
    if !snapshot.releases.is_empty() {
        app.proton.release_count = snapshot.releases.len();
        app.proton.available_version = snapshot
            .releases
            .first()
            .map(|release| release.version().to_string());
    }
    if installed {
        app.proton.apply_manifest(&snapshot.manifest);
    }
    app.proton_snapshot = Some(snapshot.clone());
    if finished && !app.proton_finished_notified {
        app.proton_finished_notified = true;
        app.status = Some(match snapshot.state {
            launcher_core::proton_manager::ProtonRunState::Done => {
                StatusMessage::info(snapshot.message)
            }
            launcher_core::proton_manager::ProtonRunState::Cancelled => {
                StatusMessage::info(snapshot.message)
            }
            launcher_core::proton_manager::ProtonRunState::Failed => StatusMessage::error(
                snapshot
                    .error
                    .unwrap_or_else(|| "The GE-Proton operation failed.".into()),
            ),
            _ => StatusMessage::info(snapshot.message),
        });
    }
}

fn ensure_unburger_session(app: &mut App) -> bool {
    if app.unburger_session.is_none() {
        let paths = launcher_unburger::UnburgerPaths::new(
            app.install_root.clone(),
            app.payload_root.clone(),
        );
        app.unburger_session = Some(UnburgerInstallSession::new(paths, app.python.clone()));
        app.unburger_snapshot = Some(UnburgerInstallSnapshot::new());
    }
    app.unburger_session.is_some()
}

fn start_unburger_install(app: &mut App) {
    if let Some(message) = app.install_identity_conflict() {
        app.status = Some(StatusMessage::error(message));
        return;
    }
    let availability = app.unburger_download_availability();
    if !availability.install.enabled {
        let reason = availability
            .install
            .reason
            .unwrap_or_else(|| crate::model::UNBURGER_CHOICE_REASON.into());
        app.status = Some(StatusMessage::error(reason));
        return;
    }
    let choice = app.translation.selection.to_choice();
    let context = app.context.clone();
    let game_running = app
        .play_session
        .as_ref()
        .is_some_and(PlaySession::is_running);
    if !ensure_unburger_session(app) {
        return;
    }
    let started = app.unburger_session.as_mut().is_some_and(|session| {
        session.install_with_consent(
            choice,
            context,
            UnburgerConsent::granted().with_game_running(game_running),
        )
    });
    if started {
        app.unburger_finished_notified = false;
        app.status = Some(StatusMessage::info(
            "Selecting and installing UNBURGER; the provider validates the archive before any mod file changes.",
        ));
    } else {
        let message = app
            .unburger_session
            .as_ref()
            .and_then(|session| session.snapshot().error)
            .unwrap_or_else(|| "The UNBURGER install could not be started.".into());
        app.status = Some(StatusMessage::error(message));
    }
}

fn cancel_unburger(app: &mut App) {
    if let Some(session) = app.unburger_session.as_ref() {
        session.cancel();
        app.status = Some(StatusMessage::info(
            "Cancel requested; the worker stops at the next safe checkpoint.",
        ));
    }
}

fn poll_unburger(app: &mut App) {
    let Some(session) = app.unburger_session.as_ref() else {
        return;
    };
    let snapshot = session.snapshot();
    let finished = !snapshot.running;
    let done = snapshot.state == launcher_unburger::UnburgerRunState::Done;
    app.unburger_snapshot = Some(snapshot.clone());
    if finished && !app.unburger_finished_notified {
        app.unburger_finished_notified = true;
        if done {
            refresh_mods(app);
        }
        app.status = Some(match snapshot.state {
            launcher_unburger::UnburgerRunState::Done => StatusMessage::info(snapshot.message),
            launcher_unburger::UnburgerRunState::Cancelled => StatusMessage::info(snapshot.message),
            launcher_unburger::UnburgerRunState::Failed => StatusMessage::error(
                snapshot
                    .error
                    .unwrap_or_else(|| "The UNBURGER install failed.".into()),
            ),
            _ => StatusMessage::info(snapshot.message),
        });
    }
}

/// Poll the shared update worker. On completion it refreshes the mods page and runs a cached
/// re-check so Overview and Mods both show the new installed version.
fn poll_unburger_update(app: &mut App) -> Task<Message> {
    let Some(session) = app.unburger_update_session.as_ref() else {
        return Task::none();
    };
    let snapshot = session.snapshot();
    app.sync_unburger_update_view();
    if snapshot.running || app.unburger_update_finished_notified {
        return Task::none();
    }
    app.unburger_update_finished_notified = true;
    match snapshot.state {
        launcher_unburger::UnburgerRunState::Done => {
            refresh_mods(app);
            refresh_translation_manifest(app);
            app.status = Some(StatusMessage::info(snapshot.message));
            app.check_unburger_update(false)
        }
        launcher_unburger::UnburgerRunState::Cancelled => {
            app.status = Some(StatusMessage::info(snapshot.message));
            Task::none()
        }
        launcher_unburger::UnburgerRunState::Failed => {
            app.status = Some(StatusMessage::error(
                snapshot
                    .error
                    .unwrap_or_else(|| "The UNBURGER update failed.".into()),
            ));
            Task::none()
        }
        _ => Task::none(),
    }
}

fn perform_action(app: &mut App, id: &'static str) -> Task<Message> {
    match id {
        "play.launch" => {
            start_play(app);
            Task::none()
        }
        "play.cancel" => {
            cancel_play(app);
            Task::none()
        }
        "play.refresh_preview" => {
            app.refresh_backend();
            app.refresh_setup();
            app.status = Some(StatusMessage::info(
                "Read-only backend plan and setup evidence refreshed.",
            ));
            Task::none()
        }
        "setup.run" => {
            start_setup(app);
            Task::none()
        }
        "maintenance.shaders" => {
            start_maintenance(app, MaintenanceScope::ShaderCache);
            Task::none()
        }
        "maintenance.game" => {
            start_maintenance(app, MaintenanceScope::Game);
            Task::none()
        }
        "maintenance.resume" => {
            start_maintenance(app, MaintenanceScope::Resume);
            Task::none()
        }
        "setup.import" => {
            accept_import(app);
            Task::none()
        }
        "about.copy_repo" => {
            app.status = Some(StatusMessage::info(
                "Repository link copied to the clipboard.",
            ));
            iced::clipboard::write(REPO_URL.to_string())
        }
        "settings.save" => {
            save_settings(app);
            Task::none()
        }
        "character.save" => {
            save_character_settings(app);
            Task::none()
        }
        "character.reset_all" => {
            app.character_customization.reset_all();
            app.status = Some(StatusMessage::info(
                "All shown characters reset to their original appearance. Press Save to write it.",
            ));
            Task::none()
        }
        "character.refresh" => {
            app.reload_character_customization();
            app.status = Some(StatusMessage::info(
                match &app.character_customization.error {
                    Some(error) => error.clone(),
                    None => format!(
                        "Read {} eligible character{}.",
                        app.character_customization.rows.len(),
                        if app.character_customization.rows.len() == 1 {
                            ""
                        } else {
                            "s"
                        }
                    ),
                },
            ));
            Task::none()
        }
        "mods.refresh" => {
            refresh_mods(app);
            Task::none()
        }
        "mods.import_file" => pick_mod_archive(),
        "mods.import_folder" => pick_folder(Message::ModFolderPicked),
        "mods.view_log" => {
            mods_view_log(app);
            Task::none()
        }
        "mods.rebuild_now" => {
            mods_rebuild(app);
            Task::none()
        }
        "mods.safe_mode_play" => {
            mods_safe_mode(app);
            Task::none()
        }
        "voice.refresh" => {
            refresh_voice(app);
            Task::none()
        }
        "voice.import_file" => pick_voice_pack(),
        "updates.launcher_check" => {
            start_launcher_release_check(app);
            Task::none()
        }
        "updates.launcher_install" => {
            start_launcher_release_install(app);
            Task::none()
        }
        "updates.launcher_cancel" => {
            cancel_launcher_release(app);
            Task::none()
        }
        "updates.launcher_rollback" => {
            start_launcher_release_rollback(app);
            Task::none()
        }
        "updates.restart" => {
            if app.restart_pending {
                return confirm_restart(app);
            }
            request_restart(app);
            Task::none()
        }
        "compat.proton_check" => {
            start_proton_check(app);
            Task::none()
        }
        "compat.proton_install" => {
            start_proton_install(app);
            Task::none()
        }
        "compat.proton_cancel" => {
            cancel_proton(app);
            Task::none()
        }
        "mods.unburger_install" => {
            start_unburger_install(app);
            Task::none()
        }
        "mods.unburger_cancel" => {
            cancel_unburger(app);
            Task::none()
        }
        "mods.unburger_check" => app.check_unburger_update(true),
        "mods.unburger_update" => {
            app.apply_unburger_update();
            Task::none()
        }
        "mods.unburger_force_update" => {
            app.request_unburger_force_update();
            Task::none()
        }
        "play.open_run_folder" => {
            open_run_folder(app);
            Task::none()
        }
        "play.open_mods_folder" => {
            open_mods_folder(app);
            Task::none()
        }
        "play.open_save_folder" => {
            open_save_folder(app);
            Task::none()
        }
        "play.import_saves" => pick_folder(Message::SavesPicked),
        "play.add_to_steam" => {
            add_to_steam(app);
            Task::none()
        }
        "play.open_voice_dir" => {
            open_voice_folder(app);
            Task::none()
        }
        "play.open_log" => {
            open_play_log(app);
            Task::none()
        }
        "play.record_report" => {
            record_report_action(app);
            Task::none()
        }
        "setup.validate_dump" => {
            validate_dump(app);
            Task::none()
        }
        "setup.pick_nup" => pick_nup(),
        "setup.use_files" => {
            record_game_files(app);
            Task::none()
        }
        "mods.deploy_runtime_dlls" => {
            deploy_runtime_dlls(app);
            Task::none()
        }
        "mods.apply_recompile" => {
            apply_recompile(app);
            Task::none()
        }
        "about.open_reports_dir" => {
            open_reports_dir(app);
            Task::none()
        }
        "downloads.manifest" => {
            show_upscaler_manifest(app);
            Task::none()
        }
        "downloads.dlss" => {
            start_upscaler(app, UpscalerKind::Dlss);
            Task::none()
        }
        "downloads.fsr" => {
            start_upscaler(app, UpscalerKind::Fsr);
            Task::none()
        }
        "downloads.install_dlss" => {
            install_dlss_components(app);
            Task::none()
        }
        "downloads.ngx" => {
            start_upscaler(app, UpscalerKind::Ngx);
            Task::none()
        }
        "downloads.ngx_sdk" => {
            start_upscaler(app, UpscalerKind::NgxSdk);
            Task::none()
        }
        "downloads.cancel" => {
            cancel_upscaler(app);
            Task::none()
        }
        "downloads.upscaler_files_check" => {
            check_upscaler_files(app);
            Task::none()
        }
        "locale.refresh" => {
            refresh_locale(app);
            Task::none()
        }
        _ => Task::none(),
    }
}

fn pick_folder(on_pick: fn(Option<PathBuf>) -> Message) -> Task<Message> {
    Task::perform(
        async {
            rfd::AsyncFileDialog::new()
                .pick_folder()
                .await
                .map(|handle| handle.path().to_path_buf())
        },
        on_pick,
    )
}

fn install_root_picked_create(path: Option<PathBuf>) -> Message {
    Message::InstallRootPicked {
        path,
        import: false,
    }
}

fn install_root_picked_import(path: Option<PathBuf>) -> Message {
    Message::InstallRootPicked { path, import: true }
}

/// Build the complete replacement shell for a validated root. Everything here is read-only with
/// respect to the install tree and safe to run on the executor; the event loop only installs the
/// result and writes the launcher-side config.
fn build_validated_app(
    context: RootApplyContext,
    root: PathBuf,
    import: bool,
    probe_now: bool,
) -> PreparedApp {
    let summary = import.then(|| import_summary(&root));
    let mut services = GuiServices::for_game_root_with_config(
        root.clone(),
        context.selected_game,
        true,
        context.launcher_config_path.clone(),
        context.proton_roots.clone(),
    );
    if context.backend_locked {
        services.backend = context.backend_impl.clone();
        services.backend_locked = true;
    }
    let mut rebuilt = App::with_library_probe(services, probe_now);
    rebuilt.prefs = context.prefs;
    rebuilt.system_theme = context.system_theme;
    rebuilt.tab = context.tab;
    rebuilt.selected_game = context.selected_game;
    for (id, path) in context.nup_sources {
        rebuilt.nup_sources.entry(id).or_insert(path);
    }
    rebuilt.apply_stored_game_backend();
    rebuilt.install_state = InstallState::Ready(root.clone());
    rebuilt.install_root_explicit = true;
    rebuilt.onboarding_notice = Some(InstallState::Ready(root.clone()).description());
    rebuilt.onboarding_import_summary = summary.clone();
    if summary.is_some() {
        rebuilt.import_accepted = rebuilt.existing_install.available;
    }
    PreparedApp {
        path: root,
        app: rebuilt,
        summary,
        import,
    }
}

/// Validate a candidate location without blocking the window. On success the complete replacement
/// shell is prepared on the same executor task; the update handler then installs it without
/// repeating filesystem work on the event-loop thread. Nothing is spawned and only
/// metadata/configuration is read.
fn validate_install_root(
    path: PathBuf,
    prepared_context: Option<(RootApplyContext, bool)>,
    slot: PreparedAppSlotHandle,
) -> Task<Message> {
    Task::perform(
        async move {
            let state = crate::services::evaluate_install_root(&path);
            if state.is_ready() {
                if let Some((context, import)) = prepared_context {
                    let prepared = build_validated_app(context, path.clone(), import, false);
                    let mut slot = lock_prepared(&slot);
                    slot.path = Some(path.clone());
                    slot.prepared = Some(prepared);
                }
            }
            (path, state)
        },
        |(path, state)| Message::InstallRootValidated { path, state },
    )
}

fn pick_archive(on_pick: fn(Option<PathBuf>) -> Message) -> Task<Message> {
    Task::perform(
        async {
            rfd::AsyncFileDialog::new()
                .add_filter("UNBURGER archive", &["zip"])
                .pick_file()
                .await
                .map(|handle| handle.path().to_path_buf())
        },
        on_pick,
    )
}

fn pick_nup() -> Task<Message> {
    Task::perform(
        async {
            rfd::AsyncFileDialog::new()
                .add_filter(".nup package", &["nup"])
                .pick_file()
                .await
                .map(|handle| handle.path().to_path_buf())
        },
        Message::NupPicked,
    )
}

fn consent(app: &mut App, what: &str) -> bool {
    if !app.install_root_explicit {
        let message = format!(
            "Choose an installation folder before {what}; an explicitly chosen install root (XC2_INSTALL_ROOT or a folder picker) is required."
        );
        app.status = Some(StatusMessage::error(message));
        return false;
    }
    if let Some(message) = app.install_identity_conflict() {
        app.status = Some(StatusMessage::error(message));
        return false;
    }
    true
}

fn opener() -> CommandOpener {
    CommandOpener::default()
}

/// Open the release page the update check offered. This is a read-only external action: it opens
/// the desktop browser and never touches the installation.
fn open_unburger_notes(app: &mut App) {
    let Some(url) = app.translation.update.notes_url.clone() else {
        app.status = Some(StatusMessage::error(
            "No UNBURGER release notes are available; check for updates first.",
        ));
        return;
    };
    match shell::open_url(&opener(), &url) {
        Ok(_) => {
            app.status = Some(StatusMessage::info(
                "Opened the UNBURGER release notes in the default browser.",
            ))
        }
        Err(error) => app.status = Some(StatusMessage::error(error)),
    }
}

fn open_reports_dir(app: &mut App) {
    let dir = app.layout.shared.root.join("work").join("reports");
    match shell::open_directory(&opener(), &dir, true) {
        Ok(path) => {
            app.status = Some(StatusMessage::info(format!(
                "Opened {} with the desktop opener.",
                path.display()
            )))
        }
        Err(error) => app.status = Some(StatusMessage::error(error)),
    }
}

fn open_run_folder(app: &mut App) {
    match shell::open_directory(&opener(), &app.layout.shared.root, false) {
        Ok(path) => {
            app.status = Some(StatusMessage::info(format!(
                "Opened the run folder {}.",
                path.display()
            )))
        }
        Err(error) => app.status = Some(StatusMessage::error(error)),
    }
}

fn open_mods_folder(app: &mut App) {
    match shell::open_directory(&opener(), &app.layout.shared.mods, true) {
        Ok(path) => {
            app.status = Some(StatusMessage::info(format!(
                "Opened the mods folder {}.",
                path.display()
            )))
        }
        Err(error) => app.status = Some(StatusMessage::error(error)),
    }
}

/// Open the backend-neutral save folder (`<install>/save`). Both backends share the same
/// `StorageLayout::shared.save` path, so this never guesses a Proton prefix or an XB2-only path.
fn open_save_folder(app: &mut App) {
    match shell::open_directory(&opener(), &app.layout.shared.save, true) {
        Ok(path) => {
            app.status = Some(StatusMessage::info(format!(
                "Opened the save folder {}.",
                path.display()
            )))
        }
        Err(error) => app.status = Some(StatusMessage::error(error)),
    }
}

fn open_voice_folder(app: &mut App) {
    match shell::open_voice_dir(&opener(), &app.layout) {
        Ok(path) => {
            app.status = Some(StatusMessage::info(format!(
                "Opened the voice subtitles folder {}.",
                path.display()
            )))
        }
        Err(error) => app.status = Some(StatusMessage::error(error)),
    }
}

fn open_play_log(app: &mut App) {
    match shell::newest_report_file(&app.layout.shared.root) {
        Some(path) => match shell::open_report_file(
            &opener(),
            &app.layout.shared.root,
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default(),
        ) {
            Ok(path) => {
                app.status = Some(StatusMessage::info(format!(
                    "Opened the newest report/log {}.",
                    path.display()
                )))
            }
            Err(error) => app.status = Some(StatusMessage::error(error)),
        },
        None => {
            app.status = Some(StatusMessage::error(
                "No fefw_crash.txt, fefw_freeze.txt, fefw_fatal.txt or fefw.log exists in the run folder yet.",
            ))
        }
    }
}

fn mods_open_folder(app: &mut App, name: &str) {
    match shell::open_mod_folder(&opener(), &app.layout, name) {
        Ok(path) => {
            app.status = Some(StatusMessage::info(format!(
                "Opened mod folder {}.",
                path.display()
            )))
        }
        Err(error) => app.status = Some(StatusMessage::error(error)),
    }
}

fn record_report_action(app: &mut App) {
    if !consent(app, "recording a report") {
        return;
    }
    match shell::record_report(&app.layout, app.selected_game) {
        Ok(report) => {
            app.status = Some(StatusMessage::info(format!(
                "Recorded a read-only report: {} and {}.",
                report.json.display(),
                report.text.display()
            )));
            app.recorded_report = Some(report);
        }
        Err(error) => app.status = Some(StatusMessage::error(error)),
    }
}

fn saves_import(app: &mut App, path: Option<&Path>) {
    let Some(path) = path else {
        app.status = Some(StatusMessage::info(
            "Save folder picker cancelled; nothing was imported.",
        ));
        return;
    };
    if !consent(app, "importing saves") {
        return;
    }
    match shell::import_saves(&app.layout, path) {
        Ok(import) => {
            let backup = import
                .backup
                .as_ref()
                .map(|path| format!(" Replaced files were backed up to {}.", path.display()))
                .unwrap_or_default();
            app.status = Some(StatusMessage::info(format!(
                "Imported {} of {} .sav file(s) into {}.{}",
                import.copied,
                import.seen,
                import.destination.display(),
                backup
            )));
        }
        Err(error) => app.status = Some(StatusMessage::error(error)),
    }
}

fn nup_import(app: &mut App, path: Option<&Path>) {
    let Some(path) = path else {
        app.status = Some(StatusMessage::info(
            ".nup picker cancelled; nothing was extracted.",
        ));
        return;
    };
    if app.nup_session.as_ref().is_some_and(NupSession::is_running) {
        app.status = Some(StatusMessage::info(
            "A .nup import is already running; wait for it or cancel it first.",
        ));
        return;
    }
    // Identify before extraction. This reads the title table and, when present, the base
    // `main` NSO0 header; the archive is never extracted on a guess.
    let identity = match dump::identify_nup(path) {
        Ok(identity) => identity,
        Err(error) => {
            let message = format!(
                "{} could not be identified, so nothing was extracted: {error}",
                path.display()
            );
            app.nup_identity = None;
            app.pending_nup = None;
            app.nup_notice = Some(message.clone());
            app.status = Some(StatusMessage::error(message));
            return;
        }
    };
    let plan = nup_import_plan(app.selected_game, &identity);
    app.nup_identity = Some(identity);
    app.nup_notice = Some(plan.message.clone());
    match plan.decision {
        NupImportDecision::Extract => {
            app.pending_nup = None;
            if !consent(app, "importing a .nup package") {
                return;
            }
            app.nup_sources
                .insert(app.selected_game.id().to_string(), path.to_path_buf());
            start_nup_extraction(app, path);
        }
        NupImportDecision::SwitchProfile { detected } => {
            // The source belongs to the detected game, not to the currently selected one.
            app.nup_sources
                .insert(detected.id().to_string(), path.to_path_buf());
            app.pending_nup = Some(plan);
            app.status = Some(StatusMessage::info(
                app.nup_notice.clone().unwrap_or_default(),
            ));
        }
        NupImportDecision::Unknown | NupImportDecision::Ambiguous => {
            app.pending_nup = None;
            app.status = Some(StatusMessage::error(
                app.nup_notice.clone().unwrap_or_default(),
            ));
        }
    }
}

/// Start the background extraction for the already-identified, already-consented package. The
/// target is the selected game's own root (`nup_dump`), never another profile's tree.
fn start_nup_extraction(app: &mut App, path: &Path) {
    let output = app.layout.shared.root.join("nup_dump");
    let session = NupSession::start(NupSessionConfig {
        nup_path: path.to_path_buf(),
        output: output.clone(),
        game: app.selected_game,
    });
    app.nup_snapshot = Some(session.snapshot());
    app.nup_session = Some(session);
    app.nup_notice = Some(format!(
        "Extracting {} for {} to {} in the background; the window stays responsive.",
        path.display(),
        app.selected_game,
        output.display()
    ));
    app.status = Some(StatusMessage::info(
        app.nup_notice.clone().unwrap_or_default(),
    ));
}

/// Confirm the "This looks like XB3, switch profile?" prompt. The switch only proceeds when the
/// detected game has its own configured root; otherwise the player is sent to its picker and the
/// package is not extracted.
fn nup_switch_game(app: &mut App) {
    let Some(plan) = app.pending_nup.clone() else {
        app.status = Some(StatusMessage::info(
            "There is no pending .nup profile switch.",
        ));
        return;
    };
    let Some(detected) = plan.detected else {
        app.pending_nup = None;
        app.status = Some(StatusMessage::error(
            "The .nup does not name a game this launcher can switch to.",
        ));
        return;
    };
    let path = app
        .nup_sources
        .get(detected.id())
        .cloned()
        .or_else(|| app.setup_inputs.nup.clone());
    app.select_game(detected);
    if app.selected_game != detected {
        // A running worker refused the switch; keep the prompt available.
        app.pending_nup = Some(plan);
        return;
    }
    app.pending_nup = None;
    let Some(path) = path else {
        app.nup_notice = Some(format!(
            "Profile switched to {detected}. Pick the .nup package again for this profile."
        ));
        app.status = Some(StatusMessage::info(
            app.nup_notice.clone().unwrap_or_default(),
        ));
        return;
    };
    if !app.install_state.is_ready() || !app.install_root_explicit {
        app.setup_inputs.nup = Some(path);
        app.nup_notice = Some(format!(
            "Profile switched to {detected}. Choose a separate {detected} installation folder, then import the .nup; nothing was extracted yet."
        ));
        app.status = Some(StatusMessage::info(
            app.nup_notice.clone().unwrap_or_default(),
        ));
        return;
    }
    if !consent(app, "importing a .nup package") {
        return;
    }
    app.nup_sources
        .insert(detected.id().to_string(), path.clone());
    start_nup_extraction(app, &path);
}

/// Poll the background NUP worker. The GUI reads only the cached snapshot: no filesystem walk or
/// extraction happens here.
fn poll_nup(app: &mut App) {
    let Some(session) = app.nup_session.as_ref() else {
        return;
    };
    let snapshot = session.snapshot();
    let finished = !snapshot.is_running();
    app.nup_snapshot = Some(snapshot.clone());
    if snapshot.game != app.selected_game {
        // A completion from another profile is never connected to this profile's Setup.
        app.nup_session = None;
        app.nup_notice = Some(format!(
            "Ignoring a {} import that finished after the profile changed to {}.",
            snapshot.game, app.selected_game
        ));
        app.status = Some(StatusMessage::info(
            app.nup_notice.clone().unwrap_or_default(),
        ));
        return;
    }
    let expected_output = app.layout.shared.root.join("nup_dump");
    if let Some(output) = snapshot.output.as_ref() {
        if output != &expected_output && finished {
            app.nup_session = None;
            app.nup_notice = Some(format!(
                "Ignoring an import completed at {}, which is not this profile's root {}.",
                output.display(),
                expected_output.display()
            ));
            app.status = Some(StatusMessage::info(
                app.nup_notice.clone().unwrap_or_default(),
            ));
            return;
        }
    }
    if !finished {
        return;
    }
    match snapshot.state {
        NupRunState::Complete => {
            let output = snapshot.output.clone().unwrap_or(expected_output);
            let summary = snapshot
                .report
                .as_ref()
                .map(|report| report.summary())
                .unwrap_or_else(|| "The .nup was extracted.".into());
            app.dump_report = snapshot.report.clone();
            app.setup_inputs.dump = Some(output.clone());
            let game = snapshot.game;
            let runtime = if game.runtime_available() {
                String::new()
            } else {
                format!(
                    " {} extraction is complete; lift/compile/link/shaders are not available for this profile.",
                    game
                )
            };
            app.nup_notice = Some(if snapshot.reused {
                // A matching `.nup_done` marker proved the package is already unpacked. Say so
                // instead of claiming an extraction that did not happen.
                format!(
                    "Reused the existing extraction at {} (nothing was re-extracted); connected it as the game dump for Setup. {summary}{runtime}",
                    output.display()
                )
            } else {
                format!(
                    "Extracted to {} and connected it as the game dump for Setup. {summary}{runtime}",
                    output.display()
                )
            });
            app.status = Some(StatusMessage::info(
                app.nup_notice.clone().unwrap_or_default(),
            ));
            app.nup_session = None;
        }
        NupRunState::Failed => {
            let error = snapshot
                .error
                .clone()
                .unwrap_or_else(|| "the .nup import failed".into());
            app.nup_notice = Some(error.clone());
            app.status = Some(StatusMessage::error(error));
            app.nup_session = None;
        }
        NupRunState::Cancelled => {
            app.nup_notice = Some(
                snapshot
                    .error
                    .clone()
                    .unwrap_or_else(|| "the .nup import was cancelled".into()),
            );
            app.status = Some(StatusMessage::info(
                app.nup_notice.clone().unwrap_or_default(),
            ));
            app.nup_session = None;
        }
        NupRunState::Running => {}
    }
}

fn cancel_nup(app: &mut App) {
    app.pending_nup = None;
    let Some(session) = app.nup_session.as_ref() else {
        app.status = Some(StatusMessage::info("No .nup import is running."));
        return;
    };
    session.cancel();
    app.nup_snapshot = Some(session.snapshot());
    app.status = Some(StatusMessage::info(
        "Cancelling the .nup extraction; no partial dump is used.",
    ));
}

fn validate_dump(app: &mut App) {
    let Some(path) = app.setup_inputs.dump.clone() else {
        app.status = Some(StatusMessage::error(
            "Choose a game dump folder first (Pick game dump).",
        ));
        return;
    };
    let report = dump::scan_for_game(&path, app.selected_game);
    let summary = report.summary();
    let usable = report.usable();
    app.dump_report = Some(report);
    if usable && consent(app, "saving the game-files path") {
        if let Err(error) = dump::save_dump_path(&app.install_root, &path) {
            app.status = Some(StatusMessage::error(error));
            return;
        }
        app.status = Some(StatusMessage::info(format!(
            "{summary}. Saved dump_dir in launcher.json."
        )));
    } else if usable {
        app.status = Some(StatusMessage::info(summary));
    } else {
        app.status = Some(StatusMessage::error(summary));
    }
}

fn record_game_files(app: &mut App) {
    if !consent(app, "recording the game-files paths") {
        return;
    }
    let (Some(exefs), Some(romfs)) = (
        app.setup_inputs.exefs.clone(),
        app.setup_inputs.romfs.clone(),
    ) else {
        app.status = Some(StatusMessage::error(
            "Choose both an ExeFS folder and a RomFS folder before using them.",
        ));
        return;
    };
    let mut updates = std::collections::BTreeMap::new();
    updates.insert(
        "exefs_dir".to_string(),
        serde_json::Value::String(exefs.to_string_lossy().into_owned()),
    );
    updates.insert(
        "romfs_dir".to_string(),
        serde_json::Value::String(romfs.to_string_lossy().into_owned()),
    );
    let path = app.install_root.join("launcher.json");
    match launcher_core::config::writer::write_launcher_json(&path, &updates) {
        Ok(()) => {
            app.status = Some(StatusMessage::info(format!(
                "Using {} and {}; recorded exefs_dir/romfs_dir in {}.",
                exefs.display(),
                romfs.display(),
                path.display()
            )))
        }
        Err(error) => app.status = Some(StatusMessage::error(error.to_string())),
    }
}

fn add_to_steam(app: &mut App) {
    if !consent(app, "preparing a Steam shortcut") {
        return;
    }
    let shortcut = shell::SteamShortcut::new(
        app.layout.platform.executable.clone(),
        app.layout.shared.root.clone(),
    );
    let plan = match shell::build_shortcut_vdf(&shortcut, None) {
        Ok(plan) => plan,
        Err(error) => {
            app.status = Some(StatusMessage::error(error));
            return;
        }
    };
    let output = app.layout.shared.root.join("work").join("steam");
    match shell::write_shortcut_plan(&output, &shortcut, &plan) {
        Ok(path) => {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default();
            let accounts = shell::discover_accounts(&home);
            let found = if accounts.is_empty() {
                "no Steam account folder was found; the plan is still ready to import".to_string()
            } else {
                format!(
                    "Steam account(s) found read-only: {}",
                    accounts
                        .iter()
                        .map(|account| account.account.clone())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            app.steam_account = accounts.first().map(|account| account.account.clone());
            app.steam_accounts = accounts;
            app.steam_write_pending = false;
            app.steam_remove_pending = false;
            app.steam_notice = None;
            app.steam_plan = Some(path.clone());
            app.status = Some(StatusMessage::info(format!(
                "Prepared {} ({found}). Steam itself was not modified; choose an account and confirm a write, or follow README-steam.txt.",
                path.display()
            )));
        }
        Err(error) => app.status = Some(StatusMessage::error(error)),
    }
}

fn steam_shortcut(app: &App) -> shell::SteamShortcut {
    shell::SteamShortcut::new(
        app.layout.platform.executable.clone(),
        app.layout.shared.root.clone(),
    )
}

fn steam_account(app: &App) -> Result<shell::SteamAccount, String> {
    let selected = app
        .steam_account
        .as_deref()
        .ok_or_else(|| "choose a discovered Steam account first".to_string())?;
    app.steam_accounts
        .iter()
        .find(|account| account.account == selected)
        .cloned()
        .ok_or_else(|| format!("Steam account {selected} is no longer in the discovered list"))
}

fn request_steam_write(app: &mut App) {
    if let Err(error) = steam_account(app) {
        app.steam_notice = Some(error.clone());
        app.status = Some(StatusMessage::error(error));
        return;
    }
    if shell::steam_is_running(Path::new("/proc")) {
        let message =
            "Steam is running; close it before writing shortcuts.vdf so Steam cannot overwrite the change"
                .to_string();
        app.steam_write_pending = false;
        app.steam_notice = Some(message.clone());
        app.status = Some(StatusMessage::error(message));
        return;
    }
    app.steam_write_pending = true;
    app.steam_remove_pending = false;
    app.steam_notice = Some(
        "Press Write now to confirm. A backup of shortcuts.vdf is written under work/steam/backups first."
            .into(),
    );
    app.status = Some(StatusMessage::info(
        "Steam write pending: confirm to modify the selected account's shortcuts.vdf.",
    ));
}

fn confirm_steam_write(app: &mut App) {
    if !app.steam_write_pending {
        app.status = Some(StatusMessage::error(
            "Select Write to selected account before confirming.",
        ));
        return;
    }
    let account = match steam_account(app) {
        Ok(account) => account,
        Err(error) => {
            app.steam_write_pending = false;
            app.steam_notice = Some(error.clone());
            app.status = Some(StatusMessage::error(error));
            return;
        }
    };
    let shortcut = steam_shortcut(app);
    let backups = app
        .layout
        .shared
        .root
        .join("work")
        .join("steam")
        .join("backups");
    let outcome = shell::write_shortcut_to_account(
        &account,
        &shortcut,
        shell::SteamConsent::granted(),
        shell::steam_is_running(Path::new("/proc")),
        &backups,
    );
    app.steam_write_pending = false;
    match outcome {
        Ok(outcome) => {
            let backup = outcome
                .backup
                .as_ref()
                .map(|path| format!("; backup {}", path.display()))
                .unwrap_or_default();
            let message = format!(
                "{} shortcut for account {}{}{}.",
                if outcome.updated { "Updated" } else { "Added" },
                account.account,
                backup,
                if outcome.duplicates_removed > 0 {
                    format!("; removed {} duplicate", outcome.duplicates_removed)
                } else {
                    String::new()
                }
            );
            app.steam_notice = Some(message.clone());
            app.status = Some(StatusMessage::info(message));
        }
        Err(error) => {
            app.steam_notice = Some(error.clone());
            app.status = Some(StatusMessage::error(error));
        }
    }
}

fn request_steam_remove(app: &mut App) {
    if let Err(error) = steam_account(app) {
        app.steam_notice = Some(error.clone());
        app.status = Some(StatusMessage::error(error));
        return;
    }
    if shell::steam_is_running(Path::new("/proc")) {
        let message =
            "Steam is running; close it before rewriting shortcuts.vdf so Steam cannot overwrite the change"
                .to_string();
        app.steam_remove_pending = false;
        app.steam_notice = Some(message.clone());
        app.status = Some(StatusMessage::error(message));
        return;
    }
    app.steam_remove_pending = true;
    app.steam_write_pending = false;
    app.steam_notice = Some(
        "Press Remove now to confirm. Only this launcher's shortcut is removed; other entries are preserved."
            .into(),
    );
    app.status = Some(StatusMessage::info(
        "Steam removal pending: confirm to remove only this launcher's entry.",
    ));
}

fn confirm_steam_remove(app: &mut App) {
    if !app.steam_remove_pending {
        app.status = Some(StatusMessage::error(
            "Select Remove from selected account before confirming.",
        ));
        return;
    }
    let account = match steam_account(app) {
        Ok(account) => account,
        Err(error) => {
            app.steam_remove_pending = false;
            app.steam_notice = Some(error.clone());
            app.status = Some(StatusMessage::error(error));
            return;
        }
    };
    let shortcut = steam_shortcut(app);
    let backups = app
        .layout
        .shared
        .root
        .join("work")
        .join("steam")
        .join("backups");
    let outcome = shell::remove_shortcut_from_account(
        &account,
        &shortcut,
        shell::SteamConsent::granted(),
        shell::steam_is_running(Path::new("/proc")),
        &backups,
    );
    app.steam_remove_pending = false;
    match outcome {
        Ok(outcome) => {
            let message = format!(
                "Removed this launcher's shortcut from account {}{}.",
                account.account,
                outcome
                    .backup
                    .as_ref()
                    .map(|path| format!("; backup {}", path.display()))
                    .unwrap_or_default()
            );
            app.steam_notice = Some(message.clone());
            app.status = Some(StatusMessage::info(message));
        }
        Err(error) => {
            app.steam_notice = Some(error.clone());
            app.status = Some(StatusMessage::error(error));
        }
    }
}

fn deploy_runtime_dlls(app: &mut App) {
    if !consent(app, "deploying runtime DLLs") {
        return;
    }
    match native_artifacts::deploy_runtime_dlls(&app.layout, false) {
        Ok(report) => app.status = Some(StatusMessage::info(format!(
            "Deployed {} DLL(s) and {} map(s) beside the executable; removed {} obsolete shipped DLL(s).",
            report.copied.len(),
            report.maps.len(),
            report.removed.len()
        ))),
        Err(error) => app.status = Some(StatusMessage::error(error)),
    }
}

fn apply_recompile(app: &mut App) {
    if !consent(app, "applying a pending rebuild") {
        return;
    }
    if let Some(message) = owner_conflict(app.install_owner(), "a recompile") {
        app.status = Some(StatusMessage::error(message));
        return;
    }
    let patch_pending = app
        .layout
        .shared
        .root
        .join("build")
        .join("m3_pending.json")
        .is_file()
        || app
            .layout
            .platform
            .build_dir
            .join(native_artifacts::RECOMPILE_PENDING_FILE)
            .is_file();
    let sites = app.layout.platform.build_dir.join("sites");
    // The lifter/hash input is the directory the lift actually consumed: patched when
    // `m3_state.json` + `main` exist, vanilla otherwise (`xc2_setup.py:1343-1344`). Hashing the
    // vanilla folder while lift used the patched one made a complete patch look stale forever.
    let effective_exefs = effective_exefs(&app.layout.shared.root);
    let plan = match native_artifacts::plan_recompile(
        &app.layout,
        &app.payload_root,
        &effective_exefs.path,
        &sites,
        patch_pending,
    ) {
        Ok(plan) => plan,
        Err(error) => {
            app.status = Some(StatusMessage::error(error));
            return;
        }
    };
    if !plan.relink && plan.stale_modules.is_empty() {
        app.status = Some(StatusMessage::info(
            "No patched module changed; nothing to rebuild.",
        ));
        return;
    }
    match native_artifacts::apply_recompile_plan(&app.layout, &plan) {
        Ok(removed) => {
            app.mark_readiness_stale("a recompile/link is pending; complete Setup before Play");
            app.status = Some(StatusMessage::info(format!(
                "Invalidated {} stale module output(s) and marked the link pending; removed {} path(s).",
                plan.stale_modules.len(),
                removed.len()
            )))
        }
        Err(error) => app.status = Some(StatusMessage::error(error)),
    }
}

fn refresh_locale(app: &mut App) {
    app.locale = LocaleCatalog::load(app.install_root.join("locales"));
    let list = app.locale.list();
    app.status = Some(StatusMessage::info(format!(
        "Launcher languages: {} installed, {} skipped.",
        list.len(),
        app.locale.skipped().len()
    )));
}

fn locale_selected(app: &mut App, code: &str) {
    match app.locale.set_active(code) {
        Ok(()) => {
            app.status = Some(StatusMessage::info(format!(
                "Language set to {} for this session.",
                app.locale.active()
            )))
        }
        Err(error) => app.status = Some(StatusMessage::error(error)),
    }
}

fn start_upscaler(app: &mut App, kind: UpscalerKind) {
    if !consent(app, "downloading an upscaler") {
        return;
    }
    let route = upscaler_route(app.selected_backend);
    let applies = match kind {
        UpscalerKind::Dlss => route.windows_dlss,
        UpscalerKind::Fsr => route.windows_fsr,
        UpscalerKind::Ngx | UpscalerKind::NgxSdk => route.native_ngx,
    };
    if !applies {
        let message = match kind {
            UpscalerKind::Dlss => {
                "This installation runs natively on Linux. DLSS uses the NVIDIA NGX Vulkan runtime, not the Windows Streamline files."
            }
            UpscalerKind::Fsr => {
                "This installation runs natively on Linux. FSR 3.1 is built into the runtime; the Windows FidelityFX DLLs are not needed."
            }
            UpscalerKind::Ngx | UpscalerKind::NgxSdk => {
                "The NVIDIA NGX runtime applies to native Linux installations. Switch the backend to Native Linux first."
            }
        };
        app.status = Some(StatusMessage::error(message));
        return;
    }
    if !app.network_allowed {
        app.status = Some(StatusMessage::error(
            "Downloads are disabled because XC2_OFFLINE is set.",
        ));
        return;
    }
    let game_running = app.play_availability().running;
    let consent = if game_running {
        UpscalerConsent::during_game()
    } else {
        UpscalerConsent::granted()
    };
    let session = app
        .upscaler_session
        .get_or_insert_with(UpscalerSession::new);
    match session.start(kind, app.install_root.clone(), consent) {
        Ok(()) => {
            app.upscaler_finished_notified = false;
            app.upscaler_snapshot = Some(session.snapshot());
            app.status = Some(StatusMessage::info(format!(
                "Starting {} download. The service owns the network; progress appears here.",
                kind.as_str()
            )));
        }
        Err(error) => app.status = Some(StatusMessage::error(error)),
    }
}

/// Install both NVIDIA components behind one action. The plan verifies every pinned file before
/// it skips a component, so a repeated press fetches only what is missing or mismatched.
fn install_dlss_components(app: &mut App) {
    if !consent(app, "installing the DLSS components") {
        return;
    }
    let route = upscaler_route(app.selected_backend);
    if !route.native_ngx {
        app.status = Some(StatusMessage::error(
            "The NVIDIA NGX runtime applies to native Linux installations. Switch the backend to Native Linux first.",
        ));
        return;
    }
    if !app.network_allowed {
        app.status = Some(StatusMessage::error(
            "Downloads are disabled because XC2_OFFLINE is set.",
        ));
        return;
    }
    if app.play_availability().running {
        app.status = Some(StatusMessage::error(
            "DLSS components cannot be installed while the game is running.",
        ));
        return;
    }
    let plan = dlss_install_plan(&app.install_root);
    if plan.is_empty() {
        refresh_upscaler_support(app);
        app.status = Some(StatusMessage::info(
            "The NGX runtime and the NGX build SDK are installed and match their pinned manifests.",
        ));
        return;
    }
    let names = plan
        .iter()
        .map(|kind| match kind {
            UpscalerKind::Ngx => "NGX Runtime",
            UpscalerKind::NgxSdk => "NGX Build SDK",
            other => other.as_str(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let session = app
        .upscaler_session
        .get_or_insert_with(UpscalerSession::new);
    match session.start_all(&plan, app.install_root.clone(), UpscalerConsent::granted()) {
        Ok(()) => {
            app.upscaler_finished_notified = false;
            app.upscaler_snapshot = Some(session.snapshot());
            app.status = Some(StatusMessage::info(format!(
                "Installing DLSS components: {names}. Progress appears in the upscaling card."
            )));
        }
        Err(error) => app.status = Some(StatusMessage::error(error)),
    }
}

fn cancel_upscaler(app: &mut App) {
    if let Some(session) = app.upscaler_session.as_ref() {
        session.cancel();
        app.upscaler_snapshot = Some(session.snapshot());
        app.status = Some(StatusMessage::info(
            "Cancel requested for the upscaler download.",
        ));
    } else {
        app.status = Some(StatusMessage::info("No upscaler download is running."));
    }
}

fn poll_upscaler(app: &mut App) {
    let Some(session) = app.upscaler_session.as_ref() else {
        return;
    };
    let snapshot = session.snapshot();
    let finished = !snapshot.running
        && matches!(
            snapshot.state,
            launcher_core::upscaler::UpscalerRunState::Done
                | launcher_core::upscaler::UpscalerRunState::Failed
                | launcher_core::upscaler::UpscalerRunState::Cancelled
        );
    if finished && !app.upscaler_finished_notified {
        app.upscaler_finished_notified = true;
        refresh_upscaler_support(app);
        app.status = Some(if let Some(error) = &snapshot.error {
            StatusMessage::error(error.clone())
        } else {
            StatusMessage::info(snapshot.message.clone())
        });
    }
    app.upscaler_snapshot = Some(snapshot);
}

fn refresh_upscaler_support(app: &mut App) {
    let build = launcher_core::setup::native_runtime::runtime_build_dir();
    app.dlss_components = dlss_components(&app.install_root, build.as_deref());
    app.dlss_support = upscaler_dlss_support(
        &app.install_root,
        build.as_deref(),
        app.settings.draft("settings.upscaler") == "dlss",
    );
}

fn check_upscaler_files(app: &mut App) {
    if app.selected_backend == BackendId::NativeLinux {
        refresh_upscaler_support(app);
        let summary = format!(
            "Native DLSS: {} ({}). FSR 3.1 is built into the runtime as embedded shaders; no download is needed.",
            app.dlss_support.label(),
            app.dlss_support.detail()
        );
        app.status = Some(StatusMessage::info(summary));
        return;
    }
    let files = upscaler_files_status(
        &app.layout.shared.root,
        &app.layout.shared.root,
        Path::new(""),
        Path::new(""),
    );
    let summary = format!(
        "FSR upscaling: {}; FSR frame generation: {}; DLSS: {}; DLSS frame generation: {}",
        files.fsr_upscaling.detail,
        files.fsr_framegen.detail,
        files.dlss.detail,
        files.dlss_framegen.detail
    );
    app.status = Some(StatusMessage::info(summary));
}

fn show_upscaler_manifest(app: &mut App) {
    let parts = [
        UpscalerKind::Dlss,
        UpscalerKind::Fsr,
        UpscalerKind::Ngx,
        UpscalerKind::NgxSdk,
    ]
    .into_iter()
    .map(|kind| {
        let manifest = launcher_core::upscaler::manifest(kind);
        format!(
            "{} {}: {} asset(s), {} bytes, {}",
            kind.as_str().to_uppercase(),
            manifest.version,
            manifest.assets.len(),
            manifest.total_bytes,
            manifest.license
        )
    })
    .collect::<Vec<_>>()
    .join("; ");
    app.status = Some(StatusMessage::info(format!(
        "Official upscaler manifests: {parts}."
    )));
}

fn picked_status(label: &str, path: &Option<PathBuf>) -> StatusMessage {
    match path {
        Some(path) => StatusMessage::info(format!(
            "{label} selected: {} (no files were read or written).",
            path.display()
        )),
        None => StatusMessage::info("File picker cancelled; no path changed."),
    }
}

/// Mod mutations require an install root selected by the player; the current directory is not
/// used as an implicit root.
fn mods_consent(app: &mut App) -> bool {
    if !app.install_root_explicit {
        let message = crate::model::MODS_CONSENT_REASON;
        app.mods.error = Some(message.to_string());
        app.status = Some(StatusMessage::error(message));
        return false;
    }
    if let Some(message) = app.install_identity_conflict() {
        app.mods.error = Some(message.clone());
        app.status = Some(StatusMessage::error(message));
        return false;
    }
    true
}

fn store_mods_result(app: &mut App, result: Result<ModsSnapshot, ModsError>, verb: &str) {
    match result {
        Ok(snapshot) => {
            app.mods.snapshot = snapshot;
            app.mods.error = None;
            let message = format!("{verb} {}.", app.mods.summary());
            app.mods.notice = Some(message.clone());
            app.status = Some(StatusMessage::info(message));
        }
        Err(error) => {
            let message = error.to_string();
            app.mods.error = Some(message.clone());
            app.status = Some(StatusMessage::error(message));
        }
    }
}

fn mods_import(app: &mut App, path: Option<&Path>) {
    let Some(path) = path else {
        app.status = Some(StatusMessage::info(
            "Mod picker cancelled; no file or folder was imported.",
        ));
        return;
    };
    if !mods_consent(app) {
        return;
    }
    let manager = ModsManager::from_layout(&app.layout, app.selected_game);
    match manager.import_path(path, None, false) {
        Ok(result) => {
            app.mods.snapshot = result.snapshot;
            app.mods.error = None;
            let mut message = format!(
                "Imported {:?} ({} file(s), {} byte(s)).",
                result.folder, result.outcome.files, result.outcome.bytes
            );
            for warning in &result.warnings {
                message.push(' ');
                message.push_str(warning);
            }
            app.mods.notice = Some(message.clone());
            app.status = Some(StatusMessage::info(message));
        }
        Err(error) => {
            let message = error.to_string();
            app.mods.error = Some(message.clone());
            app.status = Some(StatusMessage::error(message));
        }
    }
}

fn mods_set_enabled(app: &mut App, name: &str, enabled: bool) {
    if !mods_consent(app) {
        return;
    }
    // The UNBURGER provider owns the manifest's enabled flag and, for XB2/XB3, the applied patch
    // state. Use its enable/disable path so a later report cannot disagree with the folder.
    if name == launcher_unburger::MOD_DIR_NAME {
        match set_translation_enabled(app, enabled) {
            Ok(()) => {
                refresh_mods(app);
                refresh_translation_manifest(app);
                app.status = Some(StatusMessage::info(if enabled {
                    "Enabled UNBURGER; run Setup to apply the translated ExeFS."
                } else {
                    "Disabled UNBURGER; run Setup to relink the vanilla ExeFS."
                }));
            }
            Err(error) => {
                app.status = Some(StatusMessage::error(format!(
                    "The UNBURGER change failed: {error}"
                )));
            }
        }
        return;
    }
    let manager = ModsManager::from_layout(&app.layout, app.selected_game);
    let result = manager.set_enabled(name, enabled);
    store_mods_result(app, result, if enabled { "Enabled" } else { "Disabled" });
}

/// Enable or disable the installed UNBURGER translation through the provider that owns it. The
/// provider applies or removes the code patches as required by its own format.
fn set_translation_enabled(app: &App, enabled: bool) -> Result<(), String> {
    let root = app.layout.shared.root.clone();
    match app.selected_game {
        GameKind::Xc2 => {
            let provider = launcher_unburger::UnburgerProvider::new(
                launcher_unburger::UnburgerPaths::new(root, app.payload_root.clone()),
                app.python.clone(),
            );
            if enabled {
                provider.enable().map(|_| ())
            } else {
                provider.disable().map(|_| ())
            }
        }
        GameKind::Xc3 => {
            let provider = launcher_unburger::Xb3Provider::new(
                launcher_unburger::Xb3Paths::new(root),
                app.python.clone(),
                app.payload_root.clone(),
            );
            if enabled {
                provider.enable().map(|_| ())
            } else {
                provider.disable().map(|_| ())
            }
        }
        GameKind::Xc1 => {
            launcher_unburger::set_xb1_enabled(&launcher_unburger::Xb1Paths::new(root), enabled)
                .map(|_| ())
        }
        GameKind::Xcx => {
            launcher_unburger::set_xcx_enabled(&launcher_unburger::XcxPaths::new(root), enabled)
                .map(|_| ())
        }
    }
}

fn mods_move(app: &mut App, name: &str, up: bool) {
    if !mods_consent(app) {
        return;
    }
    let manager = ModsManager::from_layout(&app.layout, app.selected_game);
    let direction = if up {
        MoveDirection::Up
    } else {
        MoveDirection::Down
    };
    let result = manager.move_mod(name, direction);
    store_mods_result(app, result, "Reordered");
}

fn mods_delete(app: &mut App, name: &str) {
    if !mods_consent(app) {
        return;
    }
    // The UNBURGER provider owns its folder and the language slot it changed. Deleting the
    // folder alone would leave the manifest claiming an installation and the Japanese language
    // selected, so removal goes through the provider's own uninstall instead.
    if name == launcher_unburger::MOD_DIR_NAME {
        match uninstall_translation(app) {
            Ok(()) => {
                app.mods.pending_delete = None;
                refresh_mods(app);
                refresh_translation_manifest(app);
                app.status = Some(StatusMessage::info(
                    "Removed the UNBURGER Re-translation Mod and restored the previous game language.",
                ));
            }
            Err(error) => {
                app.status = Some(StatusMessage::error(format!(
                    "The UNBURGER uninstall failed: {error}"
                )));
            }
        }
        return;
    }
    let manager = ModsManager::from_layout(&app.layout, app.selected_game);
    let result = manager.delete(name).map(|result| result.snapshot);
    let succeeded = result.is_ok();
    store_mods_result(app, result, "Deleted");
    if succeeded {
        app.mods.pending_delete = None;
    }
}

/// Remove the installed UNBURGER translation through the provider that owns it. The provider
/// restores the language only when it was the one that changed it, and keeps every other mod's
/// order and state untouched.
fn uninstall_translation(app: &App) -> Result<(), String> {
    let root = app.layout.shared.root.clone();
    match app.selected_game {
        GameKind::Xc2 => launcher_unburger::UnburgerProvider::new(
            launcher_unburger::UnburgerPaths::new(root, app.payload_root.clone()),
            app.python.clone(),
        )
        .uninstall(true)
        .map(|_| ()),
        GameKind::Xc3 => launcher_unburger::Xb3Provider::new(
            launcher_unburger::Xb3Paths::new(root),
            app.python.clone(),
            app.payload_root.clone(),
        )
        .uninstall(true)
        .map(|_| ()),
        GameKind::Xc1 => {
            launcher_unburger::uninstall_xb1(&launcher_unburger::Xb1Paths::new(root), true)
        }
        GameKind::Xcx => {
            launcher_unburger::uninstall_xcx(&launcher_unburger::XcxPaths::new(root), true)
        }
    }
}

fn mods_set_option(app: &mut App, name: &str, key: &str, value: &str) {
    if !mods_consent(app) {
        return;
    }
    let manager = ModsManager::from_layout(&app.layout, app.selected_game);
    let result = manager.set_option(name, key, value);
    store_mods_result(app, result, "Saved option");
}

fn mods_set_cheat(app: &mut App, name: &str, title: &str, enabled: bool) {
    if !mods_consent(app) {
        return;
    }
    let manager = ModsManager::from_layout(&app.layout, app.selected_game);
    let result = manager.set_cheat(name, title, enabled);
    store_mods_result(app, result, "Updated cheat");
}

fn refresh_mods(app: &mut App) {
    let manager = ModsManager::from_layout(&app.layout, app.selected_game);
    app.mods.snapshot = manager.snapshot();
    app.mods.error = None;
    app.reload_character_customization_if_loaded();
    let message = format!("Rescanned mods; {}.", app.mods.summary());
    app.mods.notice = Some(message.clone());
    app.status = Some(StatusMessage::info(message));
}

/// Re-read the installed provider manifest after an update or uninstall, so the translation card
/// never shows the previous version or an installation that no longer exists.
fn refresh_translation_manifest(app: &mut App) {
    let root = app.layout.shared.root.clone();
    match app.selected_game {
        GameKind::Xc2 => {
            let paths = launcher_unburger::UnburgerPaths::new(root, app.payload_root.clone());
            let manifest = launcher_unburger::manifest::read_unburger(&paths.manifest);
            app.translation.installed_on_disk = manifest
                .installed
                .as_ref()
                .map(|installed| installed.version.clone());
            if let Some(model) = app.translation.model.as_mut() {
                model.installed = manifest.installed;
            }
        }
        GameKind::Xc3 => {
            let manifest = launcher_unburger::xb3::read_manifest(
                &launcher_unburger::Xb3Paths::new(&root).manifest,
            );
            app.translation.xb3_installed =
                manifest
                    .installed
                    .map(|installed| crate::model::Xb3InstalledView {
                        version: installed.version,
                        release_tag: installed.release_tag,
                        enabled: installed.enabled,
                        required_language: installed.required_language,
                    });
        }
        GameKind::Xc1 => {
            let manifest = launcher_unburger::xb1::read_manifest(
                &launcher_unburger::Xb1Paths::new(&root).manifest,
            );
            app.translation.xb1_installed =
                manifest
                    .installed
                    .map(|installed| crate::model::Xb1InstalledView {
                        version: installed.version,
                        release_tag: installed.release_tag,
                        enabled: installed.enabled,
                        required_language: installed.required_language,
                    });
        }
        GameKind::Xcx => {
            let manifest = launcher_unburger::xcx::read_manifest(
                &launcher_unburger::XcxPaths::new(&root).manifest,
            );
            app.translation.xcx_installed =
                manifest
                    .installed
                    .map(|installed| crate::model::XcxInstalledView {
                        version: installed.version,
                        release_tag: installed.release_tag,
                        enabled: installed.enabled,
                        required_language: installed.required_language,
                    });
        }
    }
}

fn mods_rebuild(app: &mut App) {
    if !mods_consent(app) {
        return;
    }
    let manager = ModsManager::from_layout(&app.layout, app.selected_game);
    match manager.mark_rebuild_pending() {
        Ok(plan) => {
            app.mods.snapshot = manager.snapshot();
            app.mods.error = None;
            let message = if plan.affected_modules.is_empty() {
                "No module fingerprint changed; nothing was marked pending.".to_string()
            } else {
                format!(
                    "Marked {} module(s) pending rebuild: {}. Run Setup to relink.",
                    plan.affected_modules.len(),
                    plan.affected_modules.join(", ")
                )
            };
            app.mods.notice = Some(message.clone());
            app.status = Some(StatusMessage::info(message));
        }
        Err(error) => {
            let message = error.to_string();
            app.mods.error = Some(message.clone());
            app.status = Some(StatusMessage::error(message));
        }
    }
}

fn mods_safe_mode(app: &mut App) {
    let manager = ModsManager::from_layout(&app.layout, app.selected_game);
    let plan = manager.safe_mode_plan();
    let env = plan
        .env_pairs()
        .into_iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(" ");
    let message = format!(
        "Safe-mode launch plan (no process started): {env}. {}",
        plan.note
    );
    app.mods.notice = Some(message.clone());
    app.status = Some(StatusMessage::info(message));
}

fn mods_view_log(app: &mut App) {
    let manager = ModsManager::from_layout(&app.layout, app.selected_game);
    let log = manager.log();
    let message = format!(
        "Loaded {} mod log line(s) and {} setup tail line(s).",
        log.lines.len(),
        log.setup_tail.len()
    );
    app.mods.error = None;
    app.mods.log = Some(log);
    app.mods.notice = Some(message.clone());
    app.status = Some(StatusMessage::info(message));
}

fn pick_mod_archive() -> Task<Message> {
    Task::perform(
        async {
            rfd::AsyncFileDialog::new()
                .add_filter("Mod archive", &["zip"])
                .pick_file()
                .await
                .map(|handle| handle.path().to_path_buf())
        },
        Message::ModArchivePicked,
    )
}

// ---------------------------------------------------------------------------------------------
// Voice subtitle mutations
// ---------------------------------------------------------------------------------------------

fn pick_voice_pack() -> Task<Message> {
    Task::perform(
        async {
            rfd::AsyncFileDialog::new()
                .add_filter("Voice subtitle pack", &["zip", "json"])
                .pick_file()
                .await
                .map(|handle| handle.path().to_path_buf())
        },
        Message::VoicePackPicked,
    )
}

/// Voice mutations require an install root selected by the player; the current directory is not
/// used as an implicit root. They also require the selected title to implement the overlay, so a
/// stale control or an inherited shortcut cannot write the XB2-only `[xc2]` keys into another
/// title's ini.
fn voice_consent(app: &mut App) -> bool {
    if !app.voice_subtitles_supported() {
        let message = format!(
            "Voice subtitles are not available for {}.",
            app.selected_game
        );
        app.voice.error = Some(message.clone());
        app.status = Some(StatusMessage::error(message));
        return false;
    }
    if !app.install_root_explicit {
        let message = crate::model::VOICE_CONSENT_REASON;
        app.voice.error = Some(message.to_string());
        app.status = Some(StatusMessage::error(message));
        return false;
    }
    if let Some(message) = app.install_identity_conflict() {
        app.voice.error = Some(message.clone());
        app.status = Some(StatusMessage::error(message));
        return false;
    }
    true
}

fn store_voice_result(app: &mut App, result: Result<VoiceStatus, VoiceError>, verb: &str) {
    match result {
        Ok(status) => {
            app.voice.status = status;
            app.voice.error = None;
            let message = format!("{verb}: {}", app.voice.status.summary());
            app.voice.notice = Some(message.clone());
            app.status = Some(StatusMessage::info(message));
        }
        Err(error) => {
            let message = error.to_string();
            app.voice.error = Some(message.clone());
            app.status = Some(StatusMessage::error(message));
        }
    }
}

fn voice_import(app: &mut App, path: Option<&Path>, replace: bool) {
    let Some(path) = path else {
        app.status = Some(StatusMessage::info(
            "Voice pack picker cancelled; no file was imported.",
        ));
        return;
    };
    if !voice_consent(app) {
        return;
    }
    let manager = VoiceManager::from_layout(&app.layout);
    match manager.import_path(path, replace) {
        Ok(result) => {
            app.voice.pending_import = None;
            app.voice.status = result.status;
            app.voice.error = None;
            let stems = result
                .outcome
                .installed
                .iter()
                .map(|pack| pack.stem.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let mut message = format!("Imported {} voice pack(s): {stems}.", result.outcome.files);
            if !result.outcome.replaced.is_empty() {
                message.push_str(&format!(
                    " Replaced {}.",
                    result.outcome.replaced.join(", ")
                ));
            }
            app.voice.notice = Some(message.clone());
            app.status = Some(StatusMessage::info(message));
        }
        Err(error) => {
            if matches!(error, VoiceError::Conflict(_)) {
                app.voice.pending_import = Some(path.to_path_buf());
            }
            let conflict = matches!(error, VoiceError::Conflict(_));
            let message = error.to_string();
            app.voice.error = Some(message.clone());
            app.status = Some(if conflict {
                StatusMessage::info(format!("{message}. Confirm replace or cancel."))
            } else {
                StatusMessage::error(message)
            });
        }
    }
}

fn voice_activate(app: &mut App, stem: &str) {
    if !voice_consent(app) {
        return;
    }
    let manager = VoiceManager::from_layout(&app.layout);
    let result = manager.activate(stem);
    store_voice_result(app, result, "Activated voice pack");
}

fn voice_language(app: &mut App, code: &str) {
    if !voice_consent(app) {
        return;
    }
    let manager = VoiceManager::from_layout(&app.layout);
    let result = manager.set_language(code);
    store_voice_result(app, result, "Set voice subtitle language");
}

fn voice_density(app: &mut App, density: &str) {
    if !voice_consent(app) {
        return;
    }
    let density = match VoiceDensity::parse(density) {
        Ok(density) => density,
        Err(error) => {
            let message = error.to_string();
            app.voice.error = Some(message.clone());
            app.status = Some(StatusMessage::error(message));
            return;
        }
    };
    let manager = VoiceManager::from_layout(&app.layout);
    let result = manager.set_density(density);
    store_voice_result(app, result, "Set voice subtitle density");
}

fn voice_toggle(app: &mut App, enabled: bool) {
    if !voice_consent(app) {
        return;
    }
    app.voice_explicit_off = !enabled;
    app.voice_auto_from_translation = false;
    let manager = VoiceManager::from_layout(&app.layout);
    let result = manager.set_subtitles(enabled);
    store_voice_result(app, result, "Updated voice subtitles toggle");
}

fn voice_delete(app: &mut App, stem: &str) {
    if !voice_consent(app) {
        return;
    }
    let manager = VoiceManager::from_layout(&app.layout);
    match manager.delete(stem) {
        Ok(result) => {
            app.voice.status = result.status;
            app.voice.error = None;
            app.voice.pending_delete = None;
            let message = format!(
                "Deleted voice pack {:?}; {} pack(s) remain.",
                result.deleted,
                app.voice.status.installed_count()
            );
            app.voice.notice = Some(message.clone());
            app.status = Some(StatusMessage::info(message));
        }
        Err(error) => {
            let message = error.to_string();
            app.voice.error = Some(message.clone());
            app.status = Some(StatusMessage::error(message));
        }
    }
}

fn refresh_voice(app: &mut App) {
    let manager = VoiceManager::from_layout(&app.layout);
    app.voice.status = manager.status();
    app.voice.error = None;
    let message = format!("Rescanned voice packs; {}.", app.voice.summary());
    app.voice.notice = Some(message.clone());
    app.status = Some(StatusMessage::info(message));
}

/// Whether Setup can install the selected translation for this profile. Each supported title has
/// a provider and a native runtime, so a translation selection is applied in the same Setup run.
fn setup_translation_wired(app: &App) -> bool {
    app.selected_game.runtime_available() || app.selected_game == GameKind::Xc1
}

/// Selecting the UNBURGER Re-translation Mod is one decision that implies the English
/// voice-subtitle pack and the Japanese game language. Both stay reversible; the voice pack is
/// also installable with the original game.
fn apply_unburger_defaults(app: &mut App, from_selection: bool) {
    if app.translation.uses_translation() {
        // The official voice pack belongs to the XB2 runtime. A title without the overlay records
        // the shared text language but never enables or installs that pack.
        if app.voice_subtitles_supported() {
            if from_selection {
                app.voice_explicit_off = false;
            }
            if !app.voice_explicit_off {
                auto_enable_voice(app);
            }
        }
        set_required_game_language(app);
    } else {
        restore_previous_game_language(app);
    }
}

fn auto_enable_voice(app: &mut App) {
    if !app.voice_subtitles_supported() {
        return;
    }
    app.voice_auto_from_translation = true;
    if !app.install_root_explicit {
        app.voice.notice = Some(format!(
            "Choose an installation folder to install and activate {UNBURGER_VOICE_NAME} during Setup."
        ));
        return;
    }
    let manager = VoiceManager::for_install_root(&app.install_root);
    let mut changed = false;
    if !app.voice.status.settings.subtitles {
        if let Ok(status) = manager.set_subtitles(true) {
            app.voice.status = status;
            changed = true;
        }
    }
    if !app
        .voice
        .status
        .active_language
        .eq_ignore_ascii_case(UNBURGER_VOICE_STEM)
    {
        if let Ok(status) = manager.set_language(UNBURGER_VOICE_STEM) {
            app.voice.status = status;
            changed = true;
        }
    }
    if changed {
        app.voice.notice = Some(format!(
            "{UNBURGER_VOICE_NAME} enabled automatically and [xc2] voice_lang set to {UNBURGER_VOICE_STEM}. Uncheck Voice Subtitles to keep the package unchanged."
        ));
    }
}

fn set_required_game_language(app: &mut App) {
    if app.request.language.as_deref() == Some("Japanese") {
        return;
    }
    if app.previous_game_language.is_none() {
        app.previous_game_language = Some(
            app.request
                .language
                .clone()
                .unwrap_or_else(|| "auto".into()),
        );
    }
    if app.install_root_explicit {
        if let Err(error) = persist_game_language(app, "Japanese") {
            app.settings.error = Some(error.clone());
            app.status = Some(StatusMessage::error(error));
        }
    } else {
        app.request.language = Some("Japanese".into());
        app.settings.set("settings.game_lang", "Japanese");
    }
}

fn restore_previous_game_language(app: &mut App) {
    let Some(previous) = app.previous_game_language.take() else {
        return;
    };
    if app.request.language.as_deref() != Some("Japanese") {
        return;
    }
    if app.install_root_explicit {
        let _ = persist_game_language(app, &previous);
    } else {
        app.request.language = Some(previous.clone());
        app.settings.set("settings.game_lang", previous);
    }
}

fn persist_game_language(app: &mut App, language: &str) -> Result<(), String> {
    app.request.language = Some(language.to_string());
    app.settings.set("settings.game_lang", language);
    if !app.install_root_explicit {
        return Ok(());
    }
    let paths = SettingsPaths::from_install_root(&app.install_root);
    write_settings(&paths, &[SettingEdit::new("settings.game_lang", language)])
        .map_err(|error| error.to_string())?;
    app.settings.reload(&paths);
    if let Ok(text) = std::fs::read_to_string(&app.layout.shared.config) {
        app.config = ConfigView::from_text(app.layout.shared.config.clone(), &text);
    }
    if let Ok(mut request) = launcher_core::config::launch::request_from_files(&paths) {
        request.sched = app.sched.policy;
        app.request = request;
    }
    app.refresh_backend();
    Ok(())
}

fn request_voice_download(app: &mut App) {
    if !voice_consent(app) {
        return;
    }
    if !app.network_allowed {
        app.status = Some(StatusMessage::error(
            "Downloads are disabled because XC2_OFFLINE is set.",
        ));
        return;
    }
    if app
        .voice
        .status
        .packs
        .iter()
        .any(|pack| pack.stem.eq_ignore_ascii_case(UNBURGER_VOICE_STEM))
    {
        app.voice.pending_download = true;
        app.status = Some(StatusMessage::info(
            "An official English voice pack is already installed. Press Confirm replace to download and replace it atomically.",
        ));
        return;
    }
    start_voice_download(app, false);
}

fn start_voice_download(app: &mut App, replace: bool) {
    if !voice_consent(app) {
        return;
    }
    if !app.network_allowed {
        app.status = Some(StatusMessage::error(
            "Downloads are disabled because XC2_OFFLINE is set.",
        ));
        return;
    }
    app.voice.pending_download = false;
    let config = VoiceDownloadConfig {
        root: app.layout.shared.voice_subtitles.clone(),
        url: OFFICIAL_VOICE_URL.to_string(),
        replace,
    };
    let session = VoiceDownloadSession::start(config);
    app.voice_download_snapshot = Some(session.snapshot());
    app.voice_download = Some(session);
    app.voice_download_finished_notified = false;
    app.status = Some(StatusMessage::info(format!(
        "Downloading {UNBURGER_VOICE_NAME}; the service validates the JSON before any file is replaced."
    )));
}

fn poll_voice_download(app: &mut App) {
    let Some(session) = app.voice_download.as_ref() else {
        return;
    };
    let snapshot = session.snapshot();
    let finished = !snapshot.running
        && matches!(
            snapshot.state,
            VoiceDownloadState::Complete
                | VoiceDownloadState::Failed
                | VoiceDownloadState::Cancelled
        );
    if finished && !app.voice_download_finished_notified {
        app.voice_download_finished_notified = true;
        match snapshot.state {
            VoiceDownloadState::Complete => {
                refresh_voice(app);
                let manager = VoiceManager::for_install_root(&app.install_root);
                if app.voice_subtitles_supported() && app.install_root_explicit {
                    let _ = manager.set_subtitles(true);
                    if let Ok(status) = manager.set_language(UNBURGER_VOICE_STEM) {
                        app.voice.status = status;
                    }
                }
                let sha = snapshot
                    .sha256
                    .as_ref()
                    .map(|sha| format!(" SHA-256 {sha}."))
                    .unwrap_or_default();
                let message = format!(
                    "{UNBURGER_VOICE_NAME} installed and activated.{sha} No recompile is needed."
                );
                app.voice.notice = Some(message.clone());
                app.status = Some(StatusMessage::info(message));
            }
            VoiceDownloadState::Cancelled => {
                app.status = Some(StatusMessage::info(
                    "Voice pack download cancelled; nothing was installed.",
                ));
            }
            VoiceDownloadState::Failed => {
                let message = snapshot
                    .error
                    .clone()
                    .unwrap_or_else(|| "Voice pack download failed.".into());
                app.voice.error = Some(message.clone());
                app.status = Some(StatusMessage::error(message));
            }
            VoiceDownloadState::Running => {}
        }
    }
    app.voice_download_snapshot = Some(snapshot);
}

fn cancel_voice_download(app: &mut App) {
    if let Some(session) = app.voice_download.as_ref() {
        session.cancel();
        app.voice_download_snapshot = Some(session.snapshot());
        app.status = Some(StatusMessage::info(
            "Cancel requested for the voice pack download.",
        ));
    } else {
        app.status = Some(StatusMessage::info("No voice pack download is running."));
    }
}

/// Rebuild the read-only diagnostics report. Nothing here starts a process or writes a file.
fn refresh_diagnostics(app: &mut App) {
    let capability = app
        .backend
        .capability
        .as_ref()
        .map(|view| CapabilityReport {
            backend: view.backend,
            available: view.available,
            reason: view.reason.clone(),
            details: view.details.clone(),
        });
    let upstream_version = launcher_core::setup::payload_display_version(&app.payload_root);
    let mut next = diagnostics_view_with_sources(
        &app.layout,
        session_stamp(),
        &DiagnosticsSources {
            proton_manifest: Some(&app.proton.manifest_path),
            upstream_version: upstream_version.as_deref(),
            capability: capability.as_ref(),
            target: Some(&app.target),
            game: app.selected_game,
        },
    );
    next.log_query = app.diagnostics.log_query.clone();
    next.log_level = app.diagnostics.log_level;
    next.refresh_log();
    app.diagnostics = next;
    app.status = Some(StatusMessage::info(
        "Diagnostics report refreshed from read-only files.",
    ));
}

fn session_stamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

/// First-start window: wide enough for the 245 px sidebar, page padding and an Overview content
/// column without horizontal compression.
pub fn default_window_size() -> Size {
    Size::new(1360.0, 860.0)
}

/// Never let the shell collapse below a readable Overview + sidebar. Fits a 1366×768 display.
pub fn minimum_window_size() -> Size {
    Size::new(1040.0, 640.0)
}

/// Upper bound for a restored size; protects against a hand-edited or corrupted launcher document.
const MAX_RESTORED_WINDOW_SIDE: f32 = 16384.0;

/// Read the remembered window size from the launcher document. Missing/invalid values fall back
/// to [`default_window_size`]; anything below the minimum is raised to it.
pub fn load_window_size(config_path: &Path) -> Size {
    let stored = LauncherConfig::load(config_path).config.window_size;
    let min = minimum_window_size();
    match stored {
        Some(size) => Size::new(
            (size.width as f32).clamp(min.width, MAX_RESTORED_WINDOW_SIDE),
            (size.height as f32).clamp(min.height, MAX_RESTORED_WINDOW_SIDE),
        ),
        None => default_window_size(),
    }
}

/// Persist the current logical window size in the launcher document (XDG config, never the game).
/// Called once when the window close is requested, not on every resize event.
fn persist_window_size(app: &App) -> Result<(), String> {
    if !app.window_size_dirty {
        return Ok(());
    }
    let mut config = LauncherConfig::load(&app.launcher_config_path).config;
    config.window_size = Some(WindowSize {
        width: app.window_size.width.round().max(1.0) as u32,
        height: app.window_size.height.round().max(1.0) as u32,
    });
    config
        .save(&app.launcher_config_path)
        .map_err(|error| error.to_string())
}

pub fn run() -> iced::Result {
    let config_path = default_launcher_config_path(&XdgRoots::from_environment());
    let initial_size = load_window_size(&config_path);
    iced::application(boot, update, crate::view::view)
        .title(title)
        .theme(App::theme)
        .subscription(subscription)
        .antialiasing(true)
        .window(iced::window::Settings {
            size: initial_size,
            min_size: Some(minimum_window_size()),
            // The close handler persists the window size before closing it.
            exit_on_close_request: false,
            ..iced::window::Settings::default()
        })
        .run()
}

pub fn boot() -> (App, Task<Message>) {
    // Deferred: remembered profile roots are checked by the two tasks below, never during
    // construction. That keeps window creation and the first frame independent of any slow mount.
    let mut app = App::new_deferred(GuiServices::detect());
    // One asynchronous release discovery per launch. It is independent of the game, the selected
    // install and Setup: the worker owns the request, and the shell polls only while it runs.
    start_launcher_release_check(&mut app);
    let task = Task::batch([
        iced::system::theme().map(Message::SystemTheme),
        app.startup_task(),
        app.library_readiness_task(),
        app.check_unburger_update(false),
    ]);
    (app, task)
}

pub fn title(app: &App) -> String {
    format!("Xenoblade Recomp Launcher - {}", app.tab.label())
}

pub fn subscription(app: &App) -> Subscription<Message> {
    let mut subscriptions = vec![
        iced::keyboard::listen().map(Message::Keyboard),
        iced::system::theme_changes().map(Message::SystemTheme),
        iced::window::resize_events().map(|(_id, size)| Message::WindowResized(size)),
        iced::window::close_requests().map(Message::WindowCloseRequested),
        iced::event::listen_with(|event, _status, _window| match event {
            iced::Event::Window(iced::window::Event::FileDropped(path)) => {
                Some(Message::FileDropped(path))
            }
            _ => None,
        }),
    ];
    if app.install_state.is_locating() {
        // A remembered location is being validated off-thread. Without this tick the pulse
        // froze until the answer arrived, which read as "stuck" on a slow mount.
        subscriptions.push(iced::Subscription::run(startup_poll_stream));
    }
    if app
        .setup_session
        .as_ref()
        .is_some_and(SetupSession::is_running)
    {
        // `thread-pool` has no timer backend (`iced::time::every` is unavailable), so the poll
        // stream owns one sleeping thread and stops as soon as the receiver is dropped.
        subscriptions.push(iced::Subscription::run(setup_poll_stream));
    }
    if app.nup_session.as_ref().is_some_and(NupSession::is_running) {
        subscriptions.push(iced::Subscription::run(nup_poll_stream));
    }
    if app.launcher_release_running() || app.launcher_release_watch {
        subscriptions.push(iced::Subscription::run(launcher_release_poll_stream));
    }
    if app
        .play_session
        .as_ref()
        .is_some_and(PlaySession::is_running)
    {
        subscriptions.push(iced::Subscription::run(play_poll_stream));
    }
    if app
        .proton_session
        .as_ref()
        .is_some_and(ProtonInstallSession::is_running)
    {
        subscriptions.push(iced::Subscription::run(proton_poll_stream));
    }
    if app
        .unburger_session
        .as_ref()
        .is_some_and(UnburgerInstallSession::is_running)
    {
        subscriptions.push(iced::Subscription::run(unburger_poll_stream));
    }
    if app
        .unburger_update_session
        .as_ref()
        .is_some_and(UnburgerUpdateSession::is_running)
    {
        subscriptions.push(iced::Subscription::run(unburger_update_poll_stream));
    }
    if app
        .upscaler_session
        .as_ref()
        .is_some_and(UpscalerSession::is_running)
    {
        subscriptions.push(iced::Subscription::run(upscaler_poll_stream));
    }
    if app
        .voice_download
        .as_ref()
        .is_some_and(VoiceDownloadSession::is_running)
    {
        subscriptions.push(iced::Subscription::run(voice_download_poll_stream));
    }
    Subscription::batch(subscriptions)
}

/// Pulse only. The subscription drops as soon as validation leaves `Locating`, which stops the
/// thread (the channel send fails) and schedules no further redraws.
fn startup_poll_stream() -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(
        8,
        |mut sender: iced::futures::channel::mpsc::Sender<Message>| async move {
            std::thread::spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_millis(120));
                if sender.try_send(Message::StartupTick).is_err() {
                    break;
                }
            });
            iced::futures::future::pending::<()>().await
        },
    )
}

fn setup_poll_stream() -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(
        8,
        |mut sender: iced::futures::channel::mpsc::Sender<Message>| async move {
            std::thread::spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_millis(250));
                if sender.try_send(Message::SetupTick).is_err() {
                    break;
                }
            });
            iced::futures::future::pending::<()>().await
        },
    )
}

fn nup_poll_stream() -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(
        8,
        |mut sender: iced::futures::channel::mpsc::Sender<Message>| async move {
            std::thread::spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_millis(200));
                if sender.try_send(Message::NupTick).is_err() {
                    break;
                }
            });
            iced::futures::future::pending::<()>().await
        },
    )
}

fn launcher_release_poll_stream() -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(
        8,
        |mut sender: iced::futures::channel::mpsc::Sender<Message>| async move {
            std::thread::spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_millis(200));
                if sender.try_send(Message::LauncherReleaseTick).is_err() {
                    break;
                }
            });
            iced::futures::future::pending::<()>().await
        },
    )
}

fn play_poll_stream() -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(
        8,
        |mut sender: iced::futures::channel::mpsc::Sender<Message>| async move {
            std::thread::spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_millis(250));
                if sender.try_send(Message::PlayTick).is_err() {
                    break;
                }
            });
            iced::futures::future::pending::<()>().await
        },
    )
}

fn proton_poll_stream() -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(
        8,
        |mut sender: iced::futures::channel::mpsc::Sender<Message>| async move {
            std::thread::spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_millis(200));
                if sender.try_send(Message::ProtonTick).is_err() {
                    break;
                }
            });
            iced::futures::future::pending::<()>().await
        },
    )
}

fn unburger_poll_stream() -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(
        8,
        |mut sender: iced::futures::channel::mpsc::Sender<Message>| async move {
            std::thread::spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_millis(200));
                if sender.try_send(Message::UnburgerTick).is_err() {
                    break;
                }
            });
            iced::futures::future::pending::<()>().await
        },
    )
}

fn unburger_update_poll_stream() -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(
        8,
        |mut sender: iced::futures::channel::mpsc::Sender<Message>| async move {
            std::thread::spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_millis(200));
                if sender.try_send(Message::UnburgerUpdateTick).is_err() {
                    break;
                }
            });
            iced::futures::future::pending::<()>().await
        },
    )
}

fn upscaler_poll_stream() -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(
        8,
        |mut sender: iced::futures::channel::mpsc::Sender<Message>| async move {
            std::thread::spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_millis(200));
                if sender.try_send(Message::UpscalerTick).is_err() {
                    break;
                }
            });
            iced::futures::future::pending::<()>().await
        },
    )
}

fn voice_download_poll_stream() -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(
        8,
        |mut sender: iced::futures::channel::mpsc::Sender<Message>| async move {
            std::thread::spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_millis(200));
                if sender.try_send(Message::VoiceDownloadTick).is_err() {
                    break;
                }
            });
            iced::futures::future::pending::<()>().await
        },
    )
}
