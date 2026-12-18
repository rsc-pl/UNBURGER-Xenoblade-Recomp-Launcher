// SPDX-License-Identifier: GPL-3.0-or-later
//! UI messages. Most are pure view state, a read-only refresh, a native picker result, or a
//! clipboard write. `PlayStart`/`PlayCancel` ask the `launcher-core` application service to
//! start/stop a session; the GUI itself never constructs a process.

use std::path::PathBuf;

use launcher_core::setup::{MaintenanceScope, SetupMode};
use launcher_core::upscaler::UpscalerKind;

use crate::model::{LogLevelChoice, TranslationSelection};
use crate::nav::Tab;
use crate::theme::{GameThemeChoice, MotionChoice, ThemeChoice};

#[derive(Debug, Clone)]
pub enum Message {
    TabSelected(Tab),
    /// Select a game in the always-visible library. This switches the whole per-game context.
    GameSelected(crate::model::GameKind),
    NextTab,
    PreviousTab,
    Keyboard(iced::keyboard::Event),
    SystemTheme(iced::theme::Mode),
    /// The OS window changed size (logical pixels). Kept in memory; persisted on close.
    WindowResized(iced::Size),
    /// The player asked to close the window. The handler persists the window size, then closes.
    WindowCloseRequested(iced::window::Id),
    ThemeSelected(ThemeChoice),
    /// Appearance: pin a game skin or follow the selected library game.
    GameThemeSelected(GameThemeChoice),
    /// Appearance: allow cheap transitions or hold everything settled.
    MotionSelected(MotionChoice),
    ScaleUp,
    ScaleDown,
    ScaleReset,
    SetupModeSelected(SetupMode),
    SetupAdvancedToggle,
    PlayAdvancedToggle,
    SetupStart,
    /// Run one direct maintenance action derived from a failed readiness check. It reuses the
    /// Setup session and forces only the named step.
    MaintenanceStart(MaintenanceScope),
    SetupPause,
    SetupCancel,
    SetupImport,
    SetupTick,
    /// Animate the onboarding bar while a remembered location is being validated. The
    /// validation itself runs off-thread; this tick only advances the pulse, so the indicator
    /// never looks stopped while a slow mount is checked.
    StartupTick,
    /// A Setup worker published a terminal snapshot. The production poll path uses the same
    /// handler; tests can drive the real state transition without a worker thread.
    SetupFinished(launcher_core::setup::SetupSnapshot),
    /// Switch the execution backend without reinstalling the game.
    BackendSelected(launcher_core::backend::BackendId),
    PlayStart,
    PlayCancel,
    PlayTick,
    /// The recompile/link worker finished. Readiness is recomputed from the new artifacts.
    RecompileComplete,
    SteamAccountSelected(String),
    SteamWriteRequest,
    SteamWriteConfirm,
    SteamWriteCancel,
    SteamRemoveRequest,
    SteamRemoveConfirm,
    SteamRemoveCancel,
    PickExefs,
    PickRomfs,
    PickDump,
    PickLocalArchive,
    PickNup,
    PickSaves,
    /// First-run welcome: create a new installation via the native folder picker.
    PickInstallRoot,
    /// First-run welcome: import an existing installation via the native folder picker.
    PickImportRoot,
    /// "Change installation location" from the normal shell.
    ChangeInstallRoot,
    /// Retry the remembered location when it is temporarily unavailable.
    RetryInstallRoot,
    /// The native picker returned. `None` means the player cancelled.
    InstallRootPicked {
        path: Option<PathBuf>,
        import: bool,
    },
    /// Asynchronous validation result for a picked or remembered location.
    InstallRootValidated {
        path: PathBuf,
        state: crate::model::InstallState,
    },
    /// Background readiness answer for one remembered library root. `path` guards against a root
    /// the player changed while the probe was in flight; the handler drops a stale answer.
    LibraryReadiness {
        game: crate::model::GameKind,
        path: PathBuf,
        ready: bool,
    },
    ExefsPicked(Option<PathBuf>),
    RomfsPicked(Option<PathBuf>),
    DumpPicked(Option<PathBuf>),
    LocalArchivePicked(Option<PathBuf>),
    NupPicked(Option<PathBuf>),
    /// Confirm "This looks like <game>, switch profile?" for an identified `.nup`.
    NupSwitchGame,
    NupTick,
    NupCancel,
    SavesPicked(Option<PathBuf>),
    OpenReportsDir,
    FileDropped(PathBuf),
    PickModArchive,
    PickModFolder,
    ModArchivePicked(Option<PathBuf>),
    ModFolderPicked(Option<PathBuf>),
    ModToggle(String, bool),
    ModMove(String, bool),
    ModDelete(String),
    ModDeleteRequest(String),
    ModDeleteConfirm,
    ModDeleteCancel,
    ModOpenFolder(String),
    ModOptionSet(String, String, String),
    ModCheatSet(String, String, bool),
    ModRefresh,
    ModRebuildNow,
    ModSafeModePlay,
    ModViewLog,
    TexturePacksRescan,
    TexturePackToggle(String, bool),
    TexturePackMove(String, bool),
    TexturePacksOpenFolder,
    VoiceRefresh,
    PickVoicePack,
    VoicePackPicked(Option<PathBuf>),
    VoiceActivate(String),
    VoiceLanguageSelected(String),
    VoiceDensitySelected(String),
    VoiceToggle(bool),
    VoiceDeleteRequest(String),
    VoiceDeleteConfirm,
    VoiceDeleteCancel,
    VoiceReplaceConfirm,
    VoiceReplaceCancel,
    VoiceOfficialDownload,
    VoiceOfficialDownloadConfirm,
    VoiceOfficialDownloadCancel,
    VoiceDownloadTick,
    TranslationSelected(TranslationSelection),
    ReleaseSelected(String),
    UpdatesRestartRequest,
    UpdatesRestartConfirm,
    UpdatesRestartCancel,
    LauncherReleaseCheck,
    LauncherReleaseSelected(String),
    LauncherReleaseInstall,
    /// Install the newest available release from the Overview notification. The Updates card
    /// keeps installing the release the player selected.
    LauncherReleaseInstallAvailable,
    LauncherReleaseCancel,
    LauncherReleaseRollback,
    /// Show the notes of the available release on the Updates page.
    LauncherReleaseShowNotes,
    /// Open the official release download entry point for an unmanaged build.
    LauncherReleaseOpenDownload,
    LauncherReleaseTick,
    ProtonCheck,
    ProtonReleaseSelected(String),
    ProtonInstall,
    ProtonCancel,
    ProtonTick,
    UnburgerInstall,
    UnburgerCancel,
    UnburgerTick,
    /// Metadata-only release check. `manual` bypasses the one-hour cache.
    UnburgerCheckUpdate {
        manual: bool,
    },
    /// The completed (or failed) release check, produced off the event loop.
    UnburgerUpdateChecked(Result<launcher_unburger::UpdateCheck, String>),
    /// Apply the offered update using the shared update worker.
    UnburgerUpdate,
    /// Request or confirm a fresh-discovery, fresh-download reinstall.
    UnburgerForceUpdate,
    UnburgerForceUpdateConfirm,
    UnburgerForceUpdateCancel,
    UnburgerUpdateTick,
    /// Open the offered UNBURGER release page in the default browser.
    OpenUnburgerNotes,
    DiagnosticsRefresh,
    DiagnosticsLogQuery(String),
    DiagnosticsLogLevel(LogLevelChoice),
    LocaleRefresh,
    LocaleSelected(String),
    UpscalerStart(UpscalerKind),
    /// One action that installs every DLSS component the installation is missing.
    UpscalerInstallDlss,
    UpscalerCancel,
    UpscalerTick,
    UpscalerRefresh,
    RefreshPreview,
    SettingChanged(String, String),
    /// Move one character slider. The value is a percentage; the page clamps it to 20 to 140.
    CharacterBustChanged(u32, u8),
    /// Return one character to its original appearance (100 percent) in the draft only.
    CharacterRowReset(u32),
    /// Choose the per-game CPU scheduling policy. Persisted in the launcher document; it applies
    /// at the next Play and never starts Setup or invalidates the shader cache.
    SchedPolicySelected(launcher_core::sched::SchedPolicy),
    SettingsSave,
    SettingsReset,
    SettingsQueryChanged(String),
    PerformAction(&'static str),
    CopyText(String),
}
