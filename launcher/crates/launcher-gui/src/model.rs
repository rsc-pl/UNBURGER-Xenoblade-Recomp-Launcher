// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure view models for the launcher shell.
//!
//! Everything here is derived from `launcher-core` / `launcher-unburger` contracts. There is no
//! process construction, no file mutation and no hard-coded Proton or Python path. Widgets read
//! these structures; they do not call engine APIs themselves.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use launcher_core::backend::selection::CompatSelection;
use launcher_core::backend::{
    select_backend, BackendId, CapabilityReport, ExecutionBackend, LaunchPlan, LaunchRequest,
    LaunchTarget,
};
use launcher_core::config::writer::{read_settings, SettingEdit, SettingsPaths, SettingsSnapshot};
use launcher_core::config::{model as setting_model, parse_ini, IniEntry};
use launcher_core::diagnostics::{
    collect_diagnostics, read_log_tail_since, DiagnosticReport, DiagnosticRequest,
    DiagnosticsLayout, LogFilter, LogLevel, LogTail, DEFAULT_LOG_TAIL,
};
use launcher_core::game::NupLayout;
use launcher_core::mods::{ModLogView, ModsManager, ModsSnapshot};
use launcher_core::proton_manager::{
    discover_external, ExternalProton, ExternalScanRoots, ManagedVersion, ProtonFlavor,
    ProtonManager, ProtonManifest, ProtonPaths, ReleaseCatalog, UpdateDecision, UpdateMode,
};
use launcher_core::runtime::BuildTarget;
use launcher_core::setup::{
    detect_existing_install, pipeline_steps, plan_import, probe_native_link,
    resume_completed_steps, AbiCheck, ExistingInstall, ManifestState, MigrationNeed,
    NativeLinkProbe, NativeLinkReason, NupIdentity, SetupMode, SetupRequest, SetupStepSpec,
};
use launcher_core::storage::StorageLayout;
use launcher_core::texture_packs::{
    TexturePack, TexturePackPaths, TexturePackSnapshot, TexturePacksManager,
};
use launcher_core::updates::{
    LauncherMode, LauncherPaths, LauncherRelease, LauncherReleaseRunState, LauncherReleaseSnapshot,
    ReleaseSourceConfig, LAUNCHER_VERSION, RELEASE_INDEX_ENV,
};
use launcher_core::voice::{VoiceManager, VoiceStatus};
use launcher_unburger::{
    CompatibilityContext, GithubRelease, ReleaseChoiceView, TranslationChoice, TranslationUiModel,
    UnburgerProvider, UpdateCheck,
};

use crate::nav::Tab;

// ---------------------------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------------------------

/// Whether a control is enabled. A disabled action always carries the user-visible reason; an
/// action whose backend is absent is never shown as available.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionState {
    Enabled,
    Disabled { reason: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Action {
    pub id: &'static str,
    pub label: &'static str,
    pub state: ActionState,
}

impl Action {
    pub fn enabled(id: &'static str, label: &'static str) -> Self {
        Self {
            id,
            label,
            state: ActionState::Enabled,
        }
    }

    pub fn disabled(id: &'static str, label: &'static str, reason: impl Into<String>) -> Self {
        Self {
            id,
            label,
            state: ActionState::Disabled {
                reason: reason.into(),
            },
        }
    }

    pub fn is_enabled(&self) -> bool {
        matches!(self.state, ActionState::Enabled)
    }

    pub fn reason(&self) -> Option<&str> {
        match &self.state {
            ActionState::Disabled { reason } => Some(reason),
            ActionState::Enabled => None,
        }
    }
}

pub const LAUNCH_REASON: &str =
    "To play, choose an installation folder (or set XC2_INSTALL_ROOT), select an available backend and run Setup if the game executable is missing.";
/// Shown when Play is unavailable because no install root was selected explicitly.
pub const PLAY_CONSENT_REASON: &str =
    "Choose a game installation folder before starting Play; Play needs an explicitly chosen install root (XC2_INSTALL_ROOT or a folder picker).";
/// Shown only when the default (headless) action list is rendered. The live Setup tab uses
/// [`SetupAvailability`], which names the exact missing prerequisite.
pub const SETUP_REASON: &str =
    "Choose an installation folder before starting Setup; Setup needs an explicitly chosen install root and a game dump, ExeFS+RomFS pair, or an existing installation to import.";
pub const SETUP_CONSENT_REASON: &str =
    "Choose an installation folder before starting Setup; Setup needs an explicitly chosen install root (XC2_INSTALL_ROOT or a folder picker).";
pub const SETUP_INPUT_REASON: &str =
    "Choose both an ExeFS and a RomFS folder, a game dump folder, or accept the existing-installation import before starting Setup.";
pub const SETUP_IMPORT_REASON: &str =
    "Import needs an existing built game executable or payload under an explicitly chosen install root.";
pub const SETUP_RUNNING_REASON: &str =
    "Setup is already running; Pause or Cancel stops the in-flight step before starting again.";
pub const VOICE_CONSENT_REASON: &str =
    "Choose a game installation before changing voice subtitles; voice subtitle changes need an explicitly chosen install root (XC2_INSTALL_ROOT or a folder picker).";
pub const OPEN_REASON: &str = "Open the folder or link directly using the path shown on this page.";
pub const COMPAT_REASON: &str =
    "Compatibility is revalidated by Setup or by Refresh on the Overview and Play pages.";
pub const PROTON_CONSENT_REASON: &str =
    "Choose a game installation before managing Proton; managed GE-Proton discovery and install need an explicitly chosen install root (XC2_INSTALL_ROOT or a folder picker).";
pub const PROTON_NETWORK_REASON: &str =
    "GE-Proton discovery and install require network access; the launcher was started offline (XC2_OFFLINE).";
pub const PROTON_RUNNING_REASON: &str =
    "A GE-Proton operation is already running; Cancel stops the download before extraction.";
pub const PROTON_GAME_REASON: &str =
    "A managed Proton install is blocked while the game is running; stop the game first.";
pub const PROTON_CATALOG_REASON: &str =
    "Fetch the official GE-Proton catalog first, then choose a stable release to install.";
pub const UNBURGER_CONSENT_REASON: &str =
    "Choose a game installation before installing UNBURGER; UNBURGER installs need an explicitly chosen install root (XC2_INSTALL_ROOT or a folder picker).";
pub const UNBURGER_NETWORK_REASON: &str =
    "UNBURGER release discovery and download require network access; the launcher was started offline (XC2_OFFLINE).";
pub const UNBURGER_RUNNING_REASON: &str =
    "A UNBURGER install is already running; wait for it or cancel at the next checkpoint.";
pub const UNBURGER_GAME_REASON: &str =
    "A UNBURGER install is blocked while the game is running; stop the game first.";
pub const UNBURGER_CHOICE_REASON: &str =
    "Choose a compatible UNBURGER release or a local archive on the Setup page before installing.";
pub const UNBURGER_UPDATE_IDLE_REASON: &str =
    "No compatible newer UNBURGER release is offered; check again first.";
pub const UNBURGER_UPDATE_PINNED_REASON: &str =
    "This installation is pinned or came from a local archive; choose another release explicitly to change it.";
pub const UNBURGER_FORCE_INSTALL_REASON: &str = "Install UNBURGER before forcing a fresh download.";
pub const UNBURGER_FORCE_TOOLTIP: &str =
    "Re-fetches metadata and the newest compatible SW2 archive, even at the same version. Keeps settings and repairs a corrupt payload.";

/// Replacing a pinned or local installation needs the explicit Force Update confirmation.
pub fn force_update_needs_confirmation(policy: &launcher_unburger::UpdatePolicy) -> bool {
    matches!(
        policy,
        launcher_unburger::UpdatePolicy::Pinned(_) | launcher_unburger::UpdatePolicy::LocalArchive
    )
}

/// User-facing names for the re-translation mod and its English voice-subtitle pack. Every label
/// shown to a player uses these names.
pub const UNBURGER_MOD_NAME: &str = "UNBURGER Re-translation Mod";
pub const UNBURGER_VOICE_NAME: &str = "UNBURGER English Voice Subtitles";
/// The only standalone voice pack stem the official download may install.
pub const UNBURGER_VOICE_STEM: &str = "unburger_en";

/// Dynamic Play control state. Play is enabled only when the backend is available, the executable
/// exists and the install root was chosen explicitly. Running a game disables a second launch and
/// offers Stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayAvailability {
    pub enabled: bool,
    pub running: bool,
    pub pid: Option<u32>,
    pub reason: Option<String>,
}

impl PlayAvailability {
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            enabled: false,
            running: false,
            pid: None,
            reason: Some(reason.into()),
        }
    }

    pub fn enabled() -> Self {
        Self {
            enabled: true,
            running: false,
            pid: None,
            reason: None,
        }
    }

    /// Evaluate the hard prerequisites and the running state. Pure; no filesystem access beyond
    /// the caller-provided `entry` check. `entry_label` names it in the refusal (for example
    /// `xc3_boot` or `the developer launch script`).
    pub fn evaluate(
        backend_available: bool,
        backend_reason: Option<&str>,
        entry: &Path,
        entry_label: &str,
        explicit_root: bool,
        running: bool,
        pid: Option<u32>,
    ) -> Self {
        if running {
            let suffix = pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default();
            return Self {
                enabled: false,
                running: true,
                pid,
                reason: Some(format!(
                    "The game is already running{suffix}. Stop it before starting again."
                )),
            };
        }
        if !backend_available {
            return Self::unavailable(backend_reason.filter(|reason| !reason.trim().is_empty()).unwrap_or(
                "No execution backend was discovered. Play stays disabled; this is not a launch failure.",
            ));
        }
        if !entry.is_file() {
            return Self::unavailable(format!(
                "{entry_label} was not found at {}; run Setup first.",
                entry.display()
            ));
        }
        if !explicit_root {
            return Self::unavailable(PLAY_CONSENT_REASON);
        }
        Self::enabled()
    }
}

/// One card on the Play page, in render order. The full game session card is deliberately not a
/// Play card; it is rendered on Diagnostics. [`PlayCard::Files`] is always last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayCard {
    Play,
    ExecutionBackend,
    AdvancedBackend,
    PlanPreview,
    LaunchRequest,
    AdvancedToggle,
    PlanNote,
    Files,
}

/// The Play page order for the current advanced state. Pure, so a regression test can prove that
/// the session card stays off Play and the files card stays last.
pub fn play_card_order(advanced_open: bool) -> Vec<PlayCard> {
    let mut cards = vec![PlayCard::Play, PlayCard::ExecutionBackend];
    if advanced_open {
        cards.extend([
            PlayCard::AdvancedBackend,
            PlayCard::PlanPreview,
            PlayCard::LaunchRequest,
        ]);
    }
    cards.push(PlayCard::AdvancedToggle);
    cards.push(PlayCard::PlanNote);
    cards.push(PlayCard::Files);
    cards
}

/// One required (or informational) installation fact behind the single Play decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadinessCheck {
    pub id: &'static str,
    pub label: String,
    pub ok: bool,
    pub detail: String,
}

impl ReadinessCheck {
    pub fn passed(id: &'static str, label: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            id,
            label: label.into(),
            ok: true,
            detail: detail.into(),
        }
    }

    pub fn failed(id: &'static str, label: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            id,
            label: label.into(),
            ok: false,
            detail: detail.into(),
        }
    }
}

/// The one authoritative answer to "can this installation be played right now?".
///
/// The shell never re-derives Play availability from a mix of cached services, live file probes
/// and backend state. It caches this value and recomputes it only when the installation can have
/// changed: an explicit Refresh, successful Setup/recompile completion, and Play end. A settings
/// save that cannot require a rebuild leaves it untouched; a failed or cancelled operation
/// restores the previous value instead of leaving a half-written tree as "ready".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallationReadiness {
    pub checks: Vec<ReadinessCheck>,
    /// Backend these checks describe. Switching backends recomputes the same check ids against
    /// that backend's executable and manifest.
    pub backend: Option<BackendId>,
    /// Backend summary shown on the Overview page (for example `proton · GE-Proton11-17`).
    pub backend_label: Option<String>,
    /// The resolved Proton/UMU version, when discovery named one.
    pub proton_selected: Option<String>,
    /// DLC payload was observed. Informational only; absence never blocks Play.
    pub dlc_present: bool,
    /// A mod/relink change means the on-disk artifacts no longer match the configured mods.
    pub stale: bool,
}

impl InstallationReadiness {
    /// No installation has been validated yet. One concrete failed check explains the state.
    pub fn unknown(reason: impl Into<String>) -> Self {
        Self {
            checks: vec![ReadinessCheck::failed(
                "install",
                "Installation",
                reason.into(),
            )],
            backend: None,
            backend_label: None,
            proton_selected: None,
            dlc_present: false,
            stale: false,
        }
    }

    pub fn evaluate(
        checks: Vec<ReadinessCheck>,
        backend_label: Option<String>,
        backend: Option<BackendId>,
        proton_selected: Option<String>,
        dlc_present: bool,
    ) -> Self {
        let stale = checks
            .iter()
            .any(|check| check.id == "rebuild" && !check.ok);
        Self {
            checks,
            backend,
            backend_label,
            proton_selected,
            dlc_present,
            stale,
        }
    }

    pub fn check(&self, id: &str) -> Option<&ReadinessCheck> {
        self.checks.iter().find(|check| check.id == id)
    }

    /// First failed check in contract order, or `None` when every required fact is present.
    pub fn failed(&self) -> Option<&ReadinessCheck> {
        self.checks.iter().find(|check| !check.ok)
    }

    pub fn play_enabled(&self) -> bool {
        self.failed().is_none()
    }

    /// Concrete reason Play is disabled, suitable for a tooltip and the status line.
    pub fn play_reason(&self) -> Option<String> {
        self.failed()
            .map(|check| format!("{}: {}", check.label, check.detail))
    }

    /// The direct maintenance action for the first failed check, when the failure names work the
    /// Setup orchestrator can do without a new import.
    pub fn maintenance(&self) -> Option<launcher_core::setup::MaintenanceAction> {
        // When several checks fail, offer the action that fixes the most upstream work: a
        // restoration before a relink, and a relink before a shader-only rebuild, because the new
        // executable invalidates the old preparation anyway.
        self.failed_checks()
            .filter_map(|check| {
                launcher_core::setup::maintenance_for_failure(check.id, &check.detail)
            })
            .min_by_key(|action| action.scope.priority())
    }

    fn failed_checks(&self) -> impl Iterator<Item = &ReadinessCheck> {
        self.checks.iter().filter(|check| !check.ok)
    }

    /// Force the rebuild check to fail without disturbing the other cached facts. Used when a
    /// settings save changes a key whose definition declares `rebuild_required`.
    pub fn mark_stale(&mut self, detail: impl Into<String>) {
        let detail = detail.into();
        if let Some(check) = self.checks.iter_mut().find(|check| check.id == "rebuild") {
            check.ok = false;
            check.detail = detail;
        } else {
            self.checks
                .push(ReadinessCheck::failed("rebuild", "Mod rebuild", detail));
        }
        self.stale = true;
    }

    pub fn summary(&self) -> String {
        let total = self.checks.len();
        let passed = self.checks.iter().filter(|check| check.ok).count();
        match self.failed() {
            Some(check) => format!(
                "{} of {total} checks pass; {} needs attention ({})",
                passed, check.label, check.detail
            ),
            None => format!("All {total} readiness checks pass."),
        }
    }
}

/// Launcher-image update facts shared by the Overview notification and the Updates page. Both
/// pages read the one [`crate::app::App::launcher_release`] page and its session, so a check,
/// download or rollback shown on one page is the same operation on the other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LauncherUpdateSummary {
    pub installed_version: String,
    pub available_version: Option<String>,
    pub managed: bool,
    pub checking: bool,
    pub error: Option<String>,
    /// Official AppImage URL when a release with a compatible, digest-verified asset was found.
    pub download_url: Option<String>,
    /// Release page for notes. Falls back to the repository's releases page on an unmanaged
    /// build, where the launcher cannot replace itself safely.
    pub release_page_url: Option<String>,
}

/// Read-only summary rendered on the Overview page. Built only from cached App state; the view
/// never calls this with filesystem work pending.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverviewView {
    pub title: String,
    pub subtitle: String,
    pub version: Option<String>,
    pub runtime: String,
    pub readiness: InstallationReadiness,
    pub backend: String,
    /// `None` when the selected backend is the native ELF. Proton/UMU is then not used at all and
    /// the row is hidden (never shown as an irrelevant "not selected" fact).
    pub proton: Option<String>,
    pub dlc: String,
    pub translation: String,
    pub voice: String,
    pub updates: String,
    pub launcher_update: LauncherUpdateSummary,
    pub install_root: PathBuf,
}

impl OverviewView {
    pub fn ready_line(&self) -> String {
        if self.readiness.play_enabled() {
            "Ready to play.".into()
        } else {
            self.readiness
                .play_reason()
                .unwrap_or_else(|| "Not ready yet.".into())
        }
    }
}

/// Dynamic Setup control state. `setup.run` is enabled only when an explicit root was chosen and
/// there is something to run: a dump, an ExeFS+RomFS pair, or an accepted existing install.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupAvailability {
    pub enabled: bool,
    pub running: bool,
    pub reason: Option<String>,
}

impl SetupAvailability {
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            enabled: false,
            running: false,
            reason: Some(reason.into()),
        }
    }

    pub fn enabled() -> Self {
        Self {
            enabled: true,
            running: false,
            reason: None,
        }
    }

    /// Pure evaluation. `has_dump`, `has_exefs_romfs` and `has_import` are observed by the caller;
    /// this function never touches the filesystem itself.
    pub fn evaluate(
        explicit_root: bool,
        running: bool,
        has_dump: bool,
        has_exefs_romfs: bool,
        has_import: bool,
    ) -> Self {
        if running {
            return Self {
                enabled: false,
                running: true,
                reason: Some(SETUP_RUNNING_REASON.into()),
            };
        }
        if !explicit_root {
            return Self::unavailable(SETUP_CONSENT_REASON);
        }
        if !(has_dump || has_exefs_romfs || has_import) {
            return Self::unavailable(SETUP_INPUT_REASON);
        }
        Self::enabled()
    }

    /// Game-aware evaluation. The front half (import, ingest, translation staging) is independent
    /// of the runtime half, so a title without a runtime adapter can still run Setup as far as its
    /// steps go and stop with `IncompleteLift`; only a title with no front half is refused here.
    pub fn for_game(
        game: GameKind,
        explicit_root: bool,
        running: bool,
        has_dump: bool,
        has_exefs_romfs: bool,
        has_import: bool,
    ) -> Self {
        let base = Self::evaluate(
            explicit_root,
            running,
            has_dump,
            has_exefs_romfs,
            has_import,
        );
        if base.running {
            return base;
        }
        if !game.setup_available() {
            return Self::unavailable(format!(
                "{} has no import or setup pipeline in this build.",
                game
            ));
        }
        base
    }
}

/// Whether the "Import existing installation" control can be pressed. It is a separate action
/// because accepting the offer is a consent step, not the same thing as starting a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportAvailability {
    pub enabled: bool,
    pub reason: Option<String>,
}

impl ImportAvailability {
    pub fn evaluate(explicit_root: bool, available: bool, running: bool, accepted: bool) -> Self {
        if accepted {
            return Self {
                enabled: false,
                reason: Some("The existing installation import was already accepted; Start resumes from the verified steps.".into()),
            };
        }
        if running {
            return Self {
                enabled: false,
                reason: Some(SETUP_RUNNING_REASON.into()),
            };
        }
        if !explicit_root {
            return Self {
                enabled: false,
                reason: Some(SETUP_IMPORT_REASON.into()),
            };
        }
        if !available {
            return Self {
                enabled: false,
                reason: Some(SETUP_IMPORT_REASON.into()),
            };
        }
        Self {
            enabled: true,
            reason: None,
        }
    }
}

/// One button state for a network or mutation control. The reason is always concrete: a missing
/// install root, offline mode, a running worker, a running game, or a missing catalog/selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadAvailability {
    pub enabled: bool,
    pub reason: Option<String>,
}

impl DownloadAvailability {
    pub fn enabled() -> Self {
        Self {
            enabled: true,
            reason: None,
        }
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            enabled: false,
            reason: Some(reason.into()),
        }
    }
}

/// Dynamic state of the three GE-Proton controls on the Compatibility page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtonDownloadAvailability {
    pub check: DownloadAvailability,
    pub install: DownloadAvailability,
    pub cancel: DownloadAvailability,
}

impl ProtonDownloadAvailability {
    pub fn evaluate(
        explicit_root: bool,
        network_allowed: bool,
        running: bool,
        game_running: bool,
        has_catalog: bool,
        has_selection: bool,
    ) -> Self {
        let blocked = if running {
            Some(PROTON_RUNNING_REASON)
        } else if !explicit_root {
            Some(PROTON_CONSENT_REASON)
        } else if !network_allowed {
            Some(PROTON_NETWORK_REASON)
        } else if game_running {
            Some(PROTON_GAME_REASON)
        } else {
            None
        };
        if let Some(reason) = blocked {
            return Self {
                check: DownloadAvailability::unavailable(reason),
                install: DownloadAvailability::unavailable(reason),
                cancel: if running {
                    DownloadAvailability::enabled()
                } else {
                    DownloadAvailability::unavailable(PROTON_RUNNING_REASON)
                },
            };
        }
        let install = if !has_catalog || !has_selection {
            DownloadAvailability::unavailable(PROTON_CATALOG_REASON)
        } else {
            DownloadAvailability::enabled()
        };
        Self {
            check: DownloadAvailability::enabled(),
            install,
            cancel: DownloadAvailability::unavailable(PROTON_RUNNING_REASON),
        }
    }
}

/// Dynamic state of the two UNBURGER controls on the Mods page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnburgerDownloadAvailability {
    pub install: DownloadAvailability,
    pub cancel: DownloadAvailability,
    /// Metadata-only release check; blocked only while another UNBURGER worker is busy.
    pub check: DownloadAvailability,
    /// Apply an available update; enabled only when the check actually found one.
    pub update: DownloadAvailability,
    /// Fresh metadata and a fresh archive download; available even when up to date.
    pub force_update: DownloadAvailability,
}

impl UnburgerDownloadAvailability {
    pub fn evaluate(
        explicit_root: bool,
        network_allowed: bool,
        running: bool,
        game_running: bool,
        has_choice: bool,
    ) -> Self {
        let blocked = if running {
            Some(UNBURGER_RUNNING_REASON)
        } else if !explicit_root {
            Some(UNBURGER_CONSENT_REASON)
        } else if !network_allowed {
            Some(UNBURGER_NETWORK_REASON)
        } else if game_running {
            Some(UNBURGER_GAME_REASON)
        } else if !has_choice {
            Some(UNBURGER_CHOICE_REASON)
        } else {
            None
        };
        Self {
            install: match blocked {
                Some(reason) => DownloadAvailability::unavailable(reason),
                None => DownloadAvailability::enabled(),
            },
            cancel: if running {
                DownloadAvailability::enabled()
            } else {
                DownloadAvailability::unavailable(UNBURGER_RUNNING_REASON)
            },
            check: if running {
                DownloadAvailability::unavailable(UNBURGER_RUNNING_REASON)
            } else {
                DownloadAvailability::enabled()
            },
            update: DownloadAvailability::unavailable(UNBURGER_UPDATE_IDLE_REASON),
            force_update: DownloadAvailability::unavailable(UNBURGER_FORCE_INSTALL_REASON),
        }
    }

    /// Substitute the live check/update gate. `update_available` is the only fact that enables an
    /// update; a reason is carried when it is not available.
    pub fn with_update(mut self, update_available: bool, blocked: Option<&str>) -> Self {
        self.update = match blocked {
            Some(reason) => DownloadAvailability::unavailable(reason),
            None if update_available => DownloadAvailability::enabled(),
            None => DownloadAvailability::unavailable(UNBURGER_UPDATE_IDLE_REASON),
        };
        self
    }

    /// Force Update depends on an installed payload, not on a discovery result. It is available
    /// while the installed release is up to date.
    pub fn with_force(mut self, installed: bool, blocked: Option<&str>) -> Self {
        self.force_update = match blocked {
            Some(reason) => DownloadAvailability::unavailable(reason),
            None if installed => DownloadAvailability::enabled(),
            None => DownloadAvailability::unavailable(UNBURGER_FORCE_INSTALL_REASON),
        };
        self
    }
}

/// The shared update answer for the selected game. Overview and Mods render the same value, so a
/// check or an applied update can never leave the two pages disagreeing.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct UnburgerUpdateView {
    /// One short line for the Overview fact row.
    pub status: String,
    pub installed: Option<String>,
    pub latest: Option<String>,
    /// A concrete newer compatible release is offered.
    pub available: bool,
    /// The update can be applied now (installed, not busy, not pinned/local).
    pub can_update: bool,
    pub checking: bool,
    pub applying: bool,
    /// A check or apply failure; the previous installation is unchanged.
    pub error: Option<String>,
    /// The release page for the offered tag. The Mods card opens it in the default browser.
    pub notes_url: Option<String>,
}

impl UnburgerUpdateView {
    pub fn from_check(check: &UpdateCheck, checking: bool, applying: bool) -> Self {
        let available = check.update_available();
        let can_update = available && !checking && !applying;
        let notes_url = check
            .latest
            .as_ref()
            .map(|tag| format!("https://github.com/{}/releases/tag/{tag}", check.repo));
        Self {
            status: check.status_line(),
            installed: check.installed.clone(),
            latest: check.latest.clone(),
            available,
            can_update,
            checking,
            applying,
            error: check.error.clone(),
            notes_url,
        }
    }

    pub fn idle() -> Self {
        Self {
            status: "Not checked yet".into(),
            ..Self::default()
        }
    }
}

/// Static actions for a page without a live `App`. Entries whose availability depends on the
/// running shell are replaced by [`page_actions_with_downloads`] or by the live view. The remaining
/// enabled entries have handlers in `App::perform_action`; disabled entries carry a reason that
/// tells the player what is unavailable or where the action is offered instead.
pub fn page_actions(tab: Tab) -> Vec<Action> {
    page_actions_with(tab, &PlayAvailability::unavailable(LAUNCH_REASON))
}

/// Drop actions that describe a capability the selected title does not implement. The action list
/// stays pure data; the shell applies the title's capability before it renders the groups. Voice
/// subtitles exist only for the title whose runtime draws the overlay, so its folder action is not
/// offered for the other titles.
pub fn filter_supported_actions(actions: &mut Vec<Action>, game: GameKind) {
    if !game.supports_voice_subtitles() {
        actions.retain(|action| action.id != "play.open_voice_dir");
    }
}

/// Page actions with the live Play availability substituted in. Every other page is unchanged.
pub fn page_actions_with(tab: Tab, play: &PlayAvailability) -> Vec<Action> {
    match tab {
        Tab::Overview => {
            let launch = if play.enabled {
                Action::enabled("play.launch", "Launch game")
            } else {
                Action::disabled(
                    "play.launch",
                    "Launch game",
                    play.reason
                        .clone()
                        .unwrap_or_else(|| LAUNCH_REASON.to_string()),
                )
            };
            vec![
                launch,
                Action::enabled("play.refresh_preview", "Refresh installation readiness"),
            ]
        }
        Tab::Play => {
            let mut actions = Vec::new();
            if play.running {
                actions.push(Action::enabled("play.cancel", "Stop game"));
            }
            let launch = if play.enabled {
                Action::enabled("play.launch", "Launch game")
            } else {
                Action::disabled(
                    "play.launch",
                    "Launch game",
                    play.reason
                        .clone()
                        .unwrap_or_else(|| LAUNCH_REASON.to_string()),
                )
            };
            actions.push(launch);
            actions.push(Action::enabled(
                "play.refresh_preview",
                "Refresh installation status",
            ));
            actions.push(Action::enabled("play.open_run_folder", "Open game folder"));
            actions.push(Action::enabled("play.open_mods_folder", "Open mods folder"));
            actions.push(Action::enabled("play.open_save_folder", "Open save folder"));
            actions.push(Action::enabled("play.import_saves", "Import save files"));
            actions.push(Action::enabled(
                "play.add_to_steam",
                "Prepare Steam shortcut",
            ));
            actions.push(Action::enabled(
                "play.open_voice_dir",
                "Open voice subtitles folder",
            ));
            actions.push(Action::enabled(
                "play.open_log",
                "Open latest game log/report",
            ));
            actions.push(Action::enabled("play.record_report", "Record a report"));
            actions
        }
        _ => page_actions_static(tab),
    }
}

/// Page actions with the live Play, Setup and import availability substituted in. Kept separate
/// from [`page_actions_with`] so callers that only render the static shell keep their contract.
pub fn page_actions_with_setup(
    tab: Tab,
    play: &PlayAvailability,
    setup: &SetupAvailability,
    import: &ImportAvailability,
) -> Vec<Action> {
    let mut actions = page_actions_with(tab, play);
    if tab == Tab::Setup {
        for action in &mut actions {
            match action.id {
                "setup.run" if setup.enabled => {
                    *action = Action::enabled("setup.run", "Run setup pipeline");
                }
                "setup.run" => {
                    *action = Action::disabled(
                        "setup.run",
                        "Run setup pipeline",
                        setup.reason.clone().unwrap_or_else(|| SETUP_REASON.into()),
                    );
                }
                _ => {}
            }
        }
        let import_action = if import.enabled {
            Action::enabled("setup.import", "Import existing installation")
        } else {
            Action::disabled(
                "setup.import",
                "Import existing installation",
                import
                    .reason
                    .clone()
                    .unwrap_or_else(|| SETUP_IMPORT_REASON.into()),
            )
        };
        // Keep the original order understandable: run, import, finish-upgrade.
        let position = actions
            .iter()
            .position(|action| action.id == "setup.finish_upgrade")
            .unwrap_or(actions.len());
        actions.insert(position, import_action);
    }
    actions
}

/// Page actions with the live Play, Setup, import and download availability substituted in. This
/// is the list the shell renders before the view substitutes the live restart state. The static
/// list keeps a disabled reason for actions without a handler; the live list enables the Proton
/// and UNBURGER download controls when consent and inputs allow.
pub fn page_actions_with_downloads(
    tab: Tab,
    play: &PlayAvailability,
    setup: &SetupAvailability,
    import: &ImportAvailability,
    proton: &ProtonDownloadAvailability,
    unburger: &UnburgerDownloadAvailability,
) -> Vec<Action> {
    let mut actions = page_actions_with_setup(tab, play, setup, import);
    match tab {
        Tab::Overview => {
            actions.push(action_for(
                "mods.unburger_check",
                "Check for UNBURGER updates",
                &unburger.check,
            ));
            actions.push(action_for(
                "mods.unburger_update",
                "Update UNBURGER Re-translation Mod",
                &unburger.update,
            ));
            actions.push(action_for(
                "mods.unburger_force_update",
                "Force UNBURGER update",
                &unburger.force_update,
            ));
        }
        Tab::Compatibility => {
            actions.retain(|action| action.id != "compat.proton_install");
            let position = actions
                .iter()
                .position(|action| action.id == "compat.proton_switch")
                .unwrap_or(actions.len());
            let inserted = [
                action_for(
                    "compat.proton_check",
                    "Discover GE-Proton releases",
                    &proton.check,
                ),
                action_for(
                    "compat.proton_install",
                    "Download and install selected GE-Proton",
                    &proton.install,
                ),
                action_for(
                    "compat.proton_cancel",
                    "Cancel Proton download",
                    &proton.cancel,
                ),
            ];
            for (offset, action) in inserted.into_iter().enumerate() {
                actions.insert(position + offset, action);
            }
        }
        Tab::Mods => {
            let position = actions
                .iter()
                .position(|action| action.id == "mods.safe_mode_play")
                .map(|position| position + 1)
                .unwrap_or(actions.len());
            actions.insert(
                position,
                action_for(
                    "mods.unburger_install",
                    "Download and install UNBURGER Re-translation Mod",
                    &unburger.install,
                ),
            );
            actions.insert(
                position + 1,
                action_for(
                    "mods.unburger_cancel",
                    "Cancel UNBURGER Re-translation Mod install",
                    &unburger.cancel,
                ),
            );
            actions.insert(
                position + 2,
                action_for(
                    "mods.unburger_check",
                    "Check for UNBURGER updates",
                    &unburger.check,
                ),
            );
            actions.insert(
                position + 3,
                action_for(
                    "mods.unburger_update",
                    "Update UNBURGER Re-translation Mod",
                    &unburger.update,
                ),
            );
            actions.insert(
                position + 4,
                action_for(
                    "mods.unburger_force_update",
                    "Force UNBURGER update",
                    &unburger.force_update,
                ),
            );
        }
        _ => {}
    }
    actions
}

/// One titled column in the Actions card. The Play page groups by task (Game, Folders, Utilities,
/// Diagnostics); every other page renders a single "Actions" group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionGroup {
    pub id: &'static str,
    pub title: &'static str,
    pub glyph: &'static str,
    pub actions: Vec<Action>,
}

impl ActionGroup {
    pub fn new(
        id: &'static str,
        title: &'static str,
        glyph: &'static str,
        actions: Vec<Action>,
    ) -> Self {
        Self {
            id,
            title,
            glyph,
            actions,
        }
    }
}

/// The Play page group order and labels. Keeping it here makes the grouping a view-model contract
/// that the view cannot silently reorder.
pub const PLAY_ACTION_GROUPS: [(&str, &str, &str); 4] = [
    ("game", "Game", "◆"),
    ("folders", "Folders", "▤"),
    ("utilities", "Utilities", "▦"),
    ("diagnostics", "Diagnostics", "◈"),
];

/// Group the page's actions for the multi-column Actions card. The Play page is grouped by task;
/// other pages keep one group so their actions still flow through the same component language.
pub fn action_groups(tab: Tab, actions: Vec<Action>) -> Vec<ActionGroup> {
    if tab != Tab::Play {
        return vec![ActionGroup::new("actions", "Actions", "◆", actions)];
    }

    let mut buckets: [Vec<Action>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    let mut leftovers = Vec::new();
    for action in actions {
        let index = match action.id {
            "play.launch" | "play.cancel" | "play.refresh_preview" => Some(0),
            "maintenance.shaders" | "maintenance.game" | "maintenance.resume" => Some(0),
            "play.open_run_folder"
            | "play.open_mods_folder"
            | "play.open_save_folder"
            | "play.open_voice_dir" => Some(1),
            "play.import_saves" | "play.add_to_steam" => Some(2),
            "play.open_log" | "play.record_report" => Some(3),
            _ => None,
        };
        match index {
            Some(index) => buckets[index].push(action),
            None => leftovers.push(action),
        }
    }

    let mut groups = Vec::new();
    for (index, (id, title, glyph)) in PLAY_ACTION_GROUPS.iter().enumerate() {
        if !buckets[index].is_empty() {
            groups.push(ActionGroup::new(
                id,
                title,
                glyph,
                std::mem::take(&mut buckets[index]),
            ));
        }
    }
    if !leftovers.is_empty() {
        groups.push(ActionGroup::new("more", "More", "◆", leftovers));
    }
    groups
}

fn action_for(
    id: &'static str,
    label: &'static str,
    availability: &DownloadAvailability,
) -> Action {
    if availability.enabled {
        Action::enabled(id, label)
    } else {
        Action::disabled(
            id,
            label,
            availability
                .reason
                .clone()
                .unwrap_or_else(|| "This action is not available.".into()),
        )
    }
}

fn page_actions_static(tab: Tab) -> Vec<Action> {
    match tab {
        Tab::Overview => vec![
            Action::disabled("play.launch", "Launch game", LAUNCH_REASON),
            Action::enabled("play.refresh_preview", "Refresh installation readiness"),
        ],
        Tab::Play => vec![
            Action::disabled("play.launch", "Launch game", LAUNCH_REASON),
            Action::enabled("play.refresh_preview", "Refresh installation status"),
            Action::enabled("play.open_run_folder", "Open game folder"),
            Action::enabled("play.open_mods_folder", "Open mods folder"),
            Action::enabled("play.open_save_folder", "Open save folder"),
            Action::enabled("play.import_saves", "Import save files"),
            Action::enabled("play.add_to_steam", "Prepare Steam shortcut"),
            Action::enabled("play.open_voice_dir", "Open voice subtitles folder"),
            Action::enabled("play.open_log", "Open latest game log/report"),
            Action::enabled("play.record_report", "Record a report"),
        ],
        Tab::Setup => vec![
            Action::disabled("setup.run", "Run setup pipeline", SETUP_REASON),
            Action::enabled("setup.validate_dump", "Validate game dump path"),
            Action::enabled("setup.pick_nup", "Import a .nup package"),
            Action::enabled("setup.use_files", "Use these game files"),
            Action::disabled("setup.finish_upgrade", "Finish upgrade", SETUP_REASON),
        ],
        Tab::Graphics => vec![
            Action::enabled("settings.save", "Save changed settings"),
            Action::enabled("downloads.manifest", "Show DLSS/FSR download manifest"),
            Action::enabled("downloads.dlss", "Download and install DLSS (Proton)"),
            Action::enabled("downloads.fsr", "Download and install FSR (Proton)"),
            Action::enabled(
                "downloads.install_dlss",
                "Install DLSS components (NGX runtime and build SDK)",
            ),
            Action::enabled("downloads.ngx", "Install NVIDIA NGX runtime (native Linux)"),
            Action::enabled("downloads.ngx_sdk", "Install NVIDIA NGX build SDK"),
            Action::enabled("downloads.cancel", "Cancel upscaler download"),
            Action::enabled("downloads.upscaler_files_check", "Check upscaler support"),
        ],
        Tab::Audio => vec![Action::enabled("settings.save", "Save changed settings")],
        Tab::Controls => vec![Action::enabled("settings.save", "Save changed settings")],
        Tab::InGameFeatures => vec![Action::enabled("settings.save", "Save changed settings")],
        Tab::CharacterCustomization => vec![
            Action::enabled("character.save", "Save character settings"),
            Action::enabled("character.reset_all", "Reset all characters to original"),
            Action::enabled("character.refresh", "Refresh character data"),
        ],
        Tab::VoiceSubtitles => vec![
            Action::enabled("voice.refresh", "Refresh voice packs"),
            Action::enabled("voice.import_file", "Import ZIP/JSON pack"),
            Action::disabled("voice.open_dir", "Open subtitles folder", OPEN_REASON),
        ],
        Tab::Mods => vec![
            Action::enabled("mods.refresh", "Refresh mod list"),
            Action::enabled("mods.import_file", "Import mod ZIP"),
            Action::enabled("mods.import_folder", "Import mod folder"),
            Action::enabled("mods.view_log", "View mod log"),
            Action::enabled("mods.rebuild_now", "Mark code patches pending"),
            Action::enabled("mods.apply_recompile", "Apply pending rebuild"),
            Action::enabled("mods.deploy_runtime_dlls", "Deploy runtime DLLs"),
            Action::enabled("mods.safe_mode_play", "Safe-mode launch plan"),
        ],
        Tab::Compatibility => vec![
            Action::disabled(
                "compat.revalidate",
                "Re-validate compatibility",
                COMPAT_REASON,
            ),
            Action::disabled(
                "compat.proton_install",
                "Install managed Proton",
                PROTON_MUTATION_REASON,
            ),
            Action::disabled(
                "compat.proton_switch",
                "Switch active Proton",
                "Switching the active Proton version is not available in this session.",
            ),
        ],
        Tab::Updates => vec![
            Action::enabled("updates.launcher_check", "Check for launcher updates"),
            Action::enabled(
                "updates.launcher_install",
                "Install selected launcher release",
            ),
            Action::enabled("updates.launcher_cancel", "Cancel launcher download"),
            Action::enabled("updates.launcher_rollback", "Roll back the launcher image"),
            Action::disabled("updates.restart", "Restart launcher", UPDATE_RESTART_REASON),
            Action::disabled(
                "updates.proton_check",
                "Discover GE-Proton releases",
                PROTON_SERVICE_REASON,
            ),
            Action::disabled(
                "updates.proton_apply",
                "Download and install GE-Proton",
                PROTON_MUTATION_REASON,
            ),
            Action::disabled(
                "updates.proton_rollback",
                "Roll back Proton",
                "Rolling back the previous Proton version is not available in this session.",
            ),
            Action::disabled(
                "updates.proton_remove",
                "Remove unused Proton versions",
                "Removing unused Proton versions is not available in this session.",
            ),
        ],
        Tab::Diagnostics => vec![
            Action::disabled("diagnostics.open_logs", "Open log folder", OPEN_REASON),
            Action::disabled("diagnostics.open_setup_log", "Open setup log", OPEN_REASON),
        ],
        Tab::About => vec![
            Action::enabled("about.copy_repo", "Copy upstream repository link"),
            Action::enabled("about.open_reports_dir", "Open reports folder"),
            Action::disabled("about.open_repo", "Open repository in browser", OPEN_REASON),
        ],
        Tab::Settings => vec![
            Action::enabled("settings.save", "Save changed settings"),
            Action::enabled("locale.refresh", "Refresh launcher languages"),
        ],
    }
}

// ---------------------------------------------------------------------------------------------
// Status line
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusLevel {
    /// A neutral instruction or confirmation. Never rendered with the danger colour.
    Info,
    /// A neutral first-run / missing-optional hint. Rendered like Info but reads as guidance.
    Hint,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusMessage {
    pub level: StatusLevel,
    pub text: String,
}

impl StatusMessage {
    pub fn info(text: impl Into<String>) -> Self {
        Self {
            level: StatusLevel::Info,
            text: text.into(),
        }
    }

    /// Neutral guidance for an unconfigured launcher or a missing optional component. The view
    /// renders this without the danger colour; it is not a failure.
    pub fn hint(text: impl Into<String>) -> Self {
        Self {
            level: StatusLevel::Hint,
            text: text.into(),
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            level: StatusLevel::Error,
            text: text.into(),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Installation state
// ---------------------------------------------------------------------------------------------

/// Where the launcher is in choosing an installation. The first-run launcher is
/// [`InstallState::Unconfigured`], which is a normal state, not a red error. A path only becomes
/// [`InstallState::Ready`] after validation; the process working directory and the executable
/// directory are never used as an implicit root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallState {
    /// No location has been chosen yet. The welcome screen is shown.
    Unconfigured,
    /// A remembered or picked location is being validated off the UI thread.
    Locating { path: PathBuf },
    /// The location exists and can be used.
    Ready(PathBuf),
    /// The location was remembered but is currently unavailable (for example an unmounted drive).
    Unavailable { path: PathBuf, reason: String },
    /// The remembered value or the chosen path cannot be an installation root at all.
    Invalid { reason: String },
}

impl InstallState {
    pub fn is_ready(&self) -> bool {
        matches!(self, InstallState::Ready(_))
    }

    pub fn is_unconfigured(&self) -> bool {
        matches!(self, InstallState::Unconfigured)
    }

    pub fn is_locating(&self) -> bool {
        matches!(self, InstallState::Locating { .. })
    }

    /// The path behind a state, when it has one.
    pub fn path(&self) -> Option<&Path> {
        match self {
            InstallState::Ready(path)
            | InstallState::Locating { path }
            | InstallState::Unavailable { path, .. } => Some(path),
            InstallState::Unconfigured | InstallState::Invalid { .. } => None,
        }
    }

    /// The neutral sentence shown next to the location. Never uses failure wording for a first
    /// run or a missing optional folder.
    pub fn description(&self) -> String {
        match self {
            InstallState::Unconfigured => {
                "No installation directory selected. Create a new installation or import an existing one."
                    .into()
            }
            InstallState::Locating { path } => {
                format!("Checking {}…", path.display())
            }
            InstallState::Ready(path) => {
                format!("Installation directory: {}.", path.display())
            }
            InstallState::Unavailable { path, reason } => format!(
                "{} is currently unavailable: {reason}. Choose the folder again or reconnect the drive.",
                path.display()
            ),
            InstallState::Invalid { reason } => format!(
                "That location cannot be used as an installation directory: {reason}. Choose another folder."
            ),
        }
    }
}

/// A real failure that the user must act on. The first-run state is *not* represented here; only
/// an actual I/O/config/validation error or a busy operation is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OperationError {
    /// A game, setup or update worker still owns the install.
    Busy(String),
    /// The picked location cannot become an install root.
    InvalidInstall { path: PathBuf, reason: String },
    /// Persisting the launcher configuration failed.
    Config(String),
}

impl std::fmt::Display for OperationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OperationError::Busy(reason) => write!(f, "{reason}"),
            OperationError::InvalidInstall { path, reason } => {
                write!(f, "{} cannot be used: {reason}", path.display())
            }
            OperationError::Config(reason) => {
                write!(f, "the launcher configuration could not be saved: {reason}")
            }
        }
    }
}

impl std::error::Error for OperationError {}

/// Neutral per-tab guidance for a launcher with no installation. Every page has a sentence; none
/// of them calls the first run an error or tells the player to read a developer diagnostic.
pub fn tab_readiness(tab: Tab, state: &InstallState) -> TabReadiness {
    if state.is_ready() {
        return TabReadiness {
            available: true,
            hint: String::new(),
        };
    }
    TabReadiness {
        available: false,
        hint: tab_unconfigured_hint(tab).to_string(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabReadiness {
    pub available: bool,
    pub hint: String,
}

fn tab_unconfigured_hint(tab: Tab) -> &'static str {
    match tab {
        Tab::Overview => "Overview appears after an installation directory is chosen.",
        Tab::Play => "Choose an installation directory first, then Play will show the launch plan.",
        Tab::Setup => "Setup becomes available after you create or import an installation.",
        Tab::Graphics => {
            "Graphics options are read from an installation's nxrt.ini; choose a folder first."
        }
        Tab::Audio => {
            "Audio options are read from an installation's nxrt.ini; choose a folder first."
        }
        Tab::Controls => {
            "Controller and keyboard options live inside an installation; choose a folder first."
        }
        Tab::InGameFeatures => {
            "In-game switches are read from an installation; choose a folder first."
        }
        Tab::CharacterCustomization => {
            "Character data is read from an installation; choose a folder first."
        }
        Tab::VoiceSubtitles => {
            "Voice subtitle packs are managed inside an installation; choose a folder first."
        }
        Tab::Mods => "Mods are managed inside an installation; choose a folder first.",
        Tab::Compatibility => "Compatibility facts appear once an installation is selected.",
        Tab::Updates => "Launcher updates appear once the launcher shell is opened.",
        Tab::Diagnostics => "Diagnostics become available after an installation is selected.",
        Tab::About => "About and version information appear once the launcher shell is opened.",
        Tab::Settings => "Launcher settings become available after an installation is selected.",
    }
}

// ---------------------------------------------------------------------------------------------
// Backend / launch plan
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapabilityView {
    pub backend: BackendId,
    pub available: bool,
    pub reason: Option<String>,
    pub details: Vec<String>,
}

impl From<CapabilityReport> for CapabilityView {
    fn from(report: CapabilityReport) -> Self {
        Self {
            backend: report.backend,
            available: report.available,
            reason: report.reason,
            details: report.details,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanPreview {
    pub backend: BackendId,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub env_remove: Vec<String>,
    pub notes: Vec<String>,
}

impl From<LaunchPlan> for PlanPreview {
    fn from(plan: LaunchPlan) -> Self {
        Self {
            backend: plan.backend,
            program: plan.program,
            args: plan.args,
            cwd: plan.cwd,
            env: plan.env,
            env_remove: plan.env_remove,
            notes: plan.notes,
        }
    }
}

/// The game selected in the library. The facts live in `launcher_core::game` so Setup, the
/// `.nup` importer and the shell cannot disagree about a title id or a supported Build ID.
pub use launcher_core::game::GameKind;

/// One row of the always-visible game library. Every known title is selectable; the state only
/// says whether a separate installation is already remembered for that game.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GameLibraryEntry {
    pub game: GameKind,
    pub selected: bool,
    /// The remembered root for this game, never the other game's root.
    pub install_root: Option<PathBuf>,
    /// True when the remembered root still exists and can be used.
    pub ready: bool,
    /// True once the background readiness check for this remembered root has answered. A
    /// remembered root that is still being checked is neither "ready" nor "needs attention"; the
    /// shell says "checking…" instead of blocking the draw on a filesystem probe.
    pub checked: bool,
    /// Extraction is available for every title; `runtime_available` mirrors the profile's runtime
    /// flag.
    pub setup_available: bool,
    pub runtime_available: bool,
    pub support_note: &'static str,
}

/// What the shell should do with an identified `.nup`, before any byte is extracted. The GUI
/// never guesses the title from the archive name and never extracts one game into another game's
/// root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NupImportDecision {
    /// The package names the selected game; extract into its own root.
    Extract,
    /// The package is another known game. Do not extract; offer the profile switch.
    SwitchProfile { detected: GameKind },
    /// No profile matched the title table or the `main` Build ID.
    Unknown,
    /// More than one profile matched; refuse rather than guess.
    Ambiguous,
}

/// The view-model result of reading a `.nup` title table. `target` is the game whose root would
/// receive the extraction and is `None` unless the decision is [`NupImportDecision::Extract`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NupImportPlan {
    pub decision: NupImportDecision,
    pub target: Option<GameKind>,
    pub detected: Option<GameKind>,
    pub main_build_id: Option<String>,
    pub output_layout: Option<NupLayout>,
    pub message: String,
}

/// Decide how a picked `.nup` relates to the selected game.
///
/// A matching profile alone is not enough to extract: the detected profile must be exactly the
/// selected one. A different known game produces a switch prompt and leaves both roots untouched.
pub fn nup_import_plan(selected: GameKind, identity: &NupIdentity) -> NupImportPlan {
    let build = identity.main_build_id.clone();
    match identity.detected {
        Some(detected) if detected == selected => NupImportPlan {
            decision: NupImportDecision::Extract,
            target: Some(detected),
            detected: Some(detected),
            main_build_id: build.clone(),
            output_layout: Some(detected.profile().nup_layout),
            message: format!(
                "{} .nup identified{}. Extracting into the {} installation; the original archive is not moved.",
                detected,
                build
                    .as_deref()
                    .map(|id| format!(" (main Build ID {id})"))
                    .unwrap_or_default(),
                detected,
            ),
        },
        Some(detected) => NupImportPlan {
            decision: NupImportDecision::SwitchProfile { detected },
            target: None,
            detected: Some(detected),
            main_build_id: build,
            output_layout: None,
            message: format!(
                "This looks like {}. Switch profile to {} before extracting; the {} installation will not be touched.",
                detected.display_name(),
                detected,
                selected,
            ),
        },
        None if identity.candidates.len() > 1 => NupImportPlan {
            decision: NupImportDecision::Ambiguous,
            target: None,
            detected: None,
            main_build_id: build,
            output_layout: None,
            message: format!(
                "The .nup matches more than one profile ({}); nothing was extracted. Report this package instead of guessing.",
                identity
                    .candidates
                    .iter()
                    .map(|profile| profile.label)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        },
        None => NupImportPlan {
            decision: NupImportDecision::Unknown,
            target: None,
            detected: None,
            main_build_id: build,
            output_layout: None,
            message: "The .nup title table does not identify a supported game; nothing was extracted. Choose the package that belongs to this installation."
                .into(),
        },
    }
}

/// The known UNBURGER facts for one profile. Selection is per game; each title has its own
/// provider, and `install_wired == false` means no provider can install that profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnburgerGameView {
    pub game: GameKind,
    pub repo_url: &'static str,
    pub release: &'static str,
    pub asset: &'static str,
    pub sha256: Option<&'static str>,
    pub main_build_id: &'static str,
    pub required_game_version: &'static str,
    pub required_language: &'static str,
    pub bdat_files: Option<u32>,
    pub support_files: &'static [&'static str],
    pub install_wired: bool,
    pub note: String,
}

impl UnburgerGameView {
    /// The concrete GitHub release tag when the profile records one (for example `v0.5.0` for
    /// XB3), or `None` when no fixed tag is recorded (XB2). A recorded tag is selectable in the
    /// shell; `install_wired == false` means no provider can install it.
    pub fn recorded_release_tag(&self) -> Option<&'static str> {
        self.release
            .strip_prefix('v')
            .or_else(|| self.release.strip_prefix('V'))
            .map(|_| self.release)
    }
}

pub fn unburger_game_view(game: GameKind) -> UnburgerGameView {
    match game {
        GameKind::Xc2 => UnburgerGameView {
            game,
            repo_url: "https://github.com/rsc-pl/Xenoblade-2-Unburger",
            release: "latest compatible release",
            asset: "Xenoblade-2-Unburger-Switch2-*.zip",
            sha256: None,
            main_build_id: game.profile().main_build_id(),
            required_game_version: game.profile().unburger.required_game_version,
            required_language: "Japanese",
            bdat_files: None,
            support_files: &[],
            install_wired: true,
            note: "Installs the Switch 2 translation (RomFS text and the matching IPS patch). Setup applies the executable patch before recompiling; the translation requires the Japanese text slot."
                .into(),
        },
        GameKind::Xc1 => UnburgerGameView {
            game,
            repo_url: "https://github.com/rsc-pl/Xenoblade-DE-Unburger",
            release: "V0.2.0",
            asset: "Xenoblade-1-DE-Unburger-SW2-0-2.zip",
            sha256: None,
            main_build_id: game.profile().main_build_id(),
            required_game_version: game.profile().unburger.required_game_version,
            required_language: "Japanese",
            bdat_files: Some(60),
            support_files: &[],
            install_wired: true,
            note: "Installs the Switch 2 translation (RomFS text and the matching IPS32 patch). Setup applies the executable patch before recompiling; the translation requires the Japanese text slot."
                .into(),
        },
        GameKind::Xc3 => UnburgerGameView {
            game,
            repo_url: "https://github.com/rsc-pl/Xenoblade-3-Unburger",
            release: "v0.5.0",
            asset: "Xenoblade-3-Unburger-Switch2-0.5.0.zip",
            sha256: Some("49b815135395c849767d30c2e682a996955734b91db000faa0c6729a509a7c53"),
            main_build_id: game.profile().main_build_id(),
            required_game_version: "3.0.0",
            required_language: "Japanese",
            bdat_files: Some(4200),
            support_files: &["sortkey.bin"],
            install_wired: true,
            note: "Installs the Switch 2 translation (RomFS text, sortkey.bin and the matching IPS32 patch). Setup applies the executable patch before recompiling; the translation requires the Japanese text slot."
                .into(),
        },
        GameKind::Xcx => UnburgerGameView {
            game,
            repo_url: "https://github.com/rsc-pl/Xenoblade-X-DE-Unburger",
            release: "V0.5.0",
            asset: "Xenoblade-X-DE-Unburger-SW2-0-5-0.zip",
            sha256: Some("0f7cca0660d66f6f60f810af8163a7fa84ba49df1278fc99462ca842bf7ce739"),
            main_build_id: game.profile().main_build_id(),
            required_game_version: "2.0.0",
            required_language: "Japanese",
            bdat_files: Some(1802),
            support_files: &[],
            install_wired: true,
            note: "Installs the Switch 2 translation and matching IPS patch. Setup applies the patch before recompiling; the translation requires the Japanese text slot."
                .into(),
        },
    }
}

/// The compile/link target derived from the one selected backend. Setup, the summary, the
/// Compatibility page and Play all read this instead of re-deriving a target from a second state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupDispatch {
    pub backend: BackendId,
    pub build_target: &'static str,
    /// `<title>_boot.exe` for Windows targets, `<title>_boot` for the native ELF.
    pub program: PathBuf,
    /// `build/install-manifest.json`, `build/native/install-manifest.json` or the native Windows
    /// `build/native-windows/install-manifest.json`.
    pub manifest: PathBuf,
    /// User-facing description of the link step; never a fallback.
    pub link_step: String,
    /// Proton/UMU runner, prefix and download controls are hidden, not disabled, for native.
    pub proton_section_visible: bool,
}

impl SetupDispatch {
    pub fn from_backend(backend: BackendId, layout: &StorageLayout) -> Self {
        Self::for_game(backend, layout, GameKind::Xc2)
    }

    /// Game-aware dispatch: the artifact name and the link description come from the profile, so
    /// XB3 never shows an `xc2_boot.exe` target that Setup cannot produce.
    pub fn for_game(backend: BackendId, layout: &StorageLayout, game: GameKind) -> Self {
        match backend {
            BackendId::Proton => Self {
                backend,
                build_target: match game {
                    GameKind::Xc2 => "x86_64-pc-windows-gnu (Windows Zig -> xc2_boot.exe)",
                    GameKind::Xc3 => "x86_64-pc-windows-gnu (Windows Zig -> xc3_boot.exe)",
                    GameKind::Xc1 => "no Windows target (XB1 DE runs only as a native ELF)",
                    GameKind::Xcx => "no Windows target (XBX DE runs only as a native ELF)",
                },
                program: layout.platform.executable.clone(),
                manifest: layout.platform.manifest.clone(),
                link_step: "Windows-Zig link; native ELF link is never substituted".into(),
                proton_section_visible: true,
            },
            BackendId::NativeLinux => Self {
                backend,
                build_target: match game {
                    GameKind::Xc2 => "x86_64-unknown-linux-gnu (native ELF -> xc2_boot)",
                    GameKind::Xc3 => "x86_64-unknown-linux-gnu (native ELF -> xc3_boot)",
                    GameKind::Xc1 => "x86_64-unknown-linux-gnu (native ELF -> xc1_boot)",
                    GameKind::Xcx => "x86_64-unknown-linux-gnu (native ELF -> xcx_boot)",
                },
                program: layout.platform.executable.clone(),
                manifest: layout.platform.manifest.clone(),
                link_step: "native build script -> monolithic ELF; no Windows-Zig/Proton fallback"
                    .into(),
                proton_section_visible: false,
            },
            BackendId::NativeWindows => Self {
                backend,
                build_target: match game {
                    GameKind::Xc2 => "x86_64-pc-windows-native (MSVC ABI -> xc2_boot.exe)",
                    GameKind::Xc3 => "x86_64-pc-windows-native (MSVC ABI -> xc3_boot.exe)",
                    GameKind::Xc1 => "x86_64-pc-windows-native (MSVC ABI -> xc1_boot.exe)",
                    GameKind::Xcx => "x86_64-pc-windows-native (MSVC ABI -> xcx_boot.exe)",
                },
                program: layout.platform.executable.clone(),
                manifest: layout.platform.manifest.clone(),
                link_step:
                    "Windows link against the per-title runtime DLL; no Wine/Proton fallback".into(),
                proton_section_visible: false,
            },
        }
    }
}

/// A read-only backend selection + plan. `program` is displayed, never executed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendView {
    pub selected: Option<BackendId>,
    pub capability: Option<CapabilityView>,
    pub plan: Option<PlanPreview>,
    pub selection_error: Option<String>,
    pub plan_error: Option<String>,
}

impl BackendView {
    /// A view for "the player selected this backend, but no executable backend object was
    /// discovered". Selection and capability are separate: the backend is still named on every
    /// page, while Play stays disabled for the stated reason.
    pub fn unavailable_selected(backend: BackendId, reason: impl Into<String>) -> Self {
        Self {
            selected: Some(backend),
            capability: None,
            plan: None,
            selection_error: Some(reason.into()),
            plan_error: None,
        }
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            selected: None,
            capability: None,
            plan: None,
            selection_error: Some(reason.into()),
            plan_error: None,
        }
    }

    pub fn is_available(&self) -> bool {
        self.selected.is_some() && self.plan.is_some()
    }

    pub fn summary(&self) -> String {
        match self.selected {
            Some(backend) => format!("{backend} selected"),
            None => "no backend selected".into(),
        }
    }
}

/// Describe the one backend the shell already selected.
///
/// `backend_view` is not a multi-backend arbitration: the caller passes exactly the backend named
/// by [`crate::app::App::selected_backend`]. `selected` therefore always names that backend;
/// `capability.available` and `plan` say whether it can currently execute. This keeps the displayed
/// selection and the readiness backend on one source instead of showing "no backend selected" for a
/// backend the player explicitly chose but whose executable is not built yet.
/// Planning is documented as side-effect free; this function only reads capability and returns data.
pub fn backend_view(
    target: &LaunchTarget,
    request: &LaunchRequest,
    backend: &dyn ExecutionBackend,
) -> BackendView {
    let capability = CapabilityView::from(backend.capability(target));
    let selected = backend.id();
    let backends: [&dyn ExecutionBackend; 1] = [backend];
    let selection_error = select_backend(target, &backends)
        .err()
        .map(|error| error.to_string());
    let plan = if capability.available {
        match backend.plan(target, request) {
            Ok(plan) => Some(PlanPreview::from(plan)),
            Err(error) => {
                return BackendView {
                    selected: Some(selected),
                    capability: Some(capability),
                    plan: None,
                    selection_error,
                    plan_error: Some(error.to_string()),
                }
            }
        }
    } else {
        None
    };
    BackendView {
        selected: Some(selected),
        capability: Some(capability),
        plan,
        selection_error,
        plan_error: None,
    }
}

// ---------------------------------------------------------------------------------------------
// Setup checklist
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepState {
    /// No evidence has been observed. This is not success and not failure.
    Pending,
    /// A read-only filesystem fact was observed. The text says what was found.
    Observed { evidence: String },
    /// A prerequisite is missing or an input is unusable.
    Blocked { reason: String },
}

impl StepState {
    pub fn is_blocked(&self) -> bool {
        matches!(self, StepState::Blocked { .. })
    }

    pub fn is_observed(&self) -> bool {
        matches!(self, StepState::Observed { .. })
    }

    pub fn label(&self) -> String {
        match self {
            StepState::Pending => "not observed yet".into(),
            StepState::Observed { evidence } => format!("observed: {evidence}"),
            StepState::Blocked { reason } => format!("blocked: {reason}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupStepView {
    pub id: &'static str,
    pub title: &'static str,
    pub requires: Vec<&'static str>,
    pub state: StepState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupEvidence {
    pub doctor: StepState,
    pub ingest: bool,
    pub translation: StepState,
    pub lift: bool,
    pub link: bool,
    pub shaders: bool,
    pub done: bool,
}

impl SetupEvidence {
    /// Observe only real filesystem facts. A missing directory means "not observed", never a
    /// fabricated failure. `doctor` and `translation` come from the backend/provider.
    ///
    /// Lift and shader evidence are the same contracts Play uses, not a bare directory check: a
    /// `build/lift/` folder without the recorded manifest entry, or a `shader_cache/` folder
    /// without translated and prepared shaders, is not a completed step. A native target also
    /// requires the recorded lift to still describe the current inputs, so an interrupted lift
    /// cannot leave the previous executable looking ready.
    pub fn from_layout(
        layout: &StorageLayout,
        doctor: StepState,
        translation: StepState,
        game: GameKind,
    ) -> Self {
        let shared = &layout.shared;
        let lift =
            launcher_core::setup::target_lift_ready(&shared.root, game, layout.platform.target);
        let shaders = match layout.platform.target {
            BuildTarget::LinuxGnu => {
                launcher_core::setup::archive_shaders::native_shaders_ready(game, &shared.root)
                    .playable()
            }
            // The native Windows helper passes the `.exe`, Windows discovery inbox and install-root
            // working directory to the shared readiness decision, so Play growth and pending
            // prewarm are observed exactly as on Native Linux.
            BuildTarget::WindowsNative => {
                launcher_core::setup::native_windows::shader_readiness(&shared.root, game)
                    .playable()
            }
            BuildTarget::WindowsGnu => {
                launcher_core::setup::ShaderCachePolicy::for_install(&shared.root).entries() > 0
            }
        };
        Self {
            doctor,
            ingest: shared.exefs.join("main").is_file() && shared.romfs.is_dir(),
            translation,
            // The real lift output is `<install>/build/lift`, independent of which backend's
            // artifact tree the layout names (the native build_dir is `build/native`, whose own
            // `lift/` holds the compiled archives, not the lifted C++).
            lift,
            // Link evidence comes from the selected target's authoritative predicate first, then
            // the title's executable and manifest names.
            link: launcher_core::setup::target_link_ready(
                &shared.root,
                game,
                layout.platform.target,
            ),
            shaders,
            done: shared.config.is_file()
                && match layout.platform.target {
                    BuildTarget::WindowsNative => {
                        launcher_core::setup::native_windows::done_complete(&shared.root, game)
                    }
                    BuildTarget::LinuxGnu => match game {
                        GameKind::Xc3 => launcher_core::setup::xb3::xb3_native_ready(&shared.root),
                        GameKind::Xc2 => shared.launch_env.is_file(),
                        GameKind::Xc1 => {
                            launcher_core::setup::xb1::xb1_native_ready(&shared.root)
                                && launcher_core::setup::xb1::xb1_lift_current(&shared.root)
                        }
                        GameKind::Xcx => {
                            launcher_core::setup::xcx::xcx_native_ready(&shared.root)
                                && launcher_core::setup::xcx::xcx_lift_current(&shared.root)
                        }
                    },
                    BuildTarget::WindowsGnu => shared.launch_env.is_file(),
                },
        }
    }
}

/// One visible Setup card. The view renders the same list the tests assert, so a hidden
/// Proton/UMU section cannot leave a gap in the numbering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupSection {
    pub id: &'static str,
    pub number: usize,
    pub title: &'static str,
}

/// Ordered, numbered Setup sections for the one selected backend. The compatibility card exists
/// only for the Proton target; the advanced card exists only when the disclosure is open.
pub fn setup_sections(backend: BackendId, advanced_open: bool) -> Vec<SetupSection> {
    let mut sections: Vec<SetupSection> = Vec::new();
    let mut push = |id: &'static str, title: &'static str| {
        let number = sections.len() + 1;
        sections.push(SetupSection { id, number, title });
    };
    push("location", "Installation location");
    push("source", "Game source");
    push("backend", "Execution backend");
    push("version", "Game version and components");
    push("translation", "Translation & Voice");
    if backend == BackendId::Proton {
        push("compatibility", "Proton / compatibility");
    }
    if advanced_open {
        push("advanced", "Advanced options");
    }
    push("summary", "Installation summary");
    push("execution", "Setup execution");
    sections
}

/// Build the ordered checklist from `pipeline_steps`, preserving the translation insertion.
pub fn setup_checklist(
    mode: SetupMode,
    translation: bool,
    evidence: &SetupEvidence,
) -> Vec<SetupStepView> {
    pipeline_steps(mode, translation)
        .into_iter()
        .map(|spec: SetupStepSpec| {
            let state = match spec.id {
                "doctor" => evidence.doctor.clone(),
                "ingest" if evidence.ingest => StepState::Observed {
                    evidence: "exefs/main and romfs/ are present".into(),
                },
                "translation" => evidence.translation.clone(),
                "lift" if evidence.lift => StepState::Observed {
                    evidence: "the recorded lift matches the current inputs and every module source is present".into(),
                },
                "link" if evidence.link => StepState::Observed {
                    evidence: "the executable and its link evidence are present".into(),
                },
                "shaders" if evidence.shaders => StepState::Observed {
                    evidence: "the translated shader cache and pipeline preparation are present"
                        .into(),
                },
                "done" if evidence.done => StepState::Observed {
                    evidence: "the installation configuration and launch artifacts are present"
                        .into(),
                },
                _ => StepState::Pending,
            };
            SetupStepView {
                id: spec.id,
                title: spec.title,
                requires: spec.requires.to_vec(),
                state,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Native link capability
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeLinkView {
    /// False when the selected build target does not use the Windows Zig adapter (the native
    /// Linux ELF target links with clang). An inapplicable probe is never reported as a failure.
    pub applicable: bool,
    pub available: bool,
    pub reason: Option<String>,
    pub detail: String,
    pub zig: Option<PathBuf>,
}

impl NativeLinkView {
    /// The Windows Zig adapter is not part of the selected target. The detail names the toolchain
    /// that actually applies instead of implying a missing prerequisite.
    pub fn not_applicable(detail: impl Into<String>) -> Self {
        Self {
            applicable: false,
            available: false,
            reason: None,
            detail: detail.into(),
            zig: None,
        }
    }
}

pub fn native_link_reason_text(reason: NativeLinkReason) -> &'static str {
    match reason {
        NativeLinkReason::UnsupportedHost => {
            "The native-link adapter only runs on a Linux host; Windows Zig under Proton is not a fallback."
        }
        NativeLinkReason::MissingZig => {
            "No native Linux Zig was found; install Zig or configure its path."
        }
        NativeLinkReason::NotElf => {
            "The configured Zig is not a native Linux ELF executable; a Windows zig.exe is rejected."
        }
        NativeLinkReason::IncompleteLift => {
            "The lift stage is incomplete; finish the lift step before native linking."
        }
        NativeLinkReason::ManifestMismatch => {
            "The install manifest does not describe a completed lift."
        }
    }
}

/// Probe the real prerequisites through `launcher-core`. No toolchain is fabricated.
pub fn native_link_view(
    host_is_linux: bool,
    install_root: &Path,
    zig: Option<&Path>,
    search_path: bool,
) -> NativeLinkView {
    let probe = NativeLinkProbe {
        host_is_linux,
        zig,
        search_path,
        install_root,
    };
    let capability = probe_native_link(&probe);
    NativeLinkView {
        applicable: true,
        available: capability.available,
        reason: capability
            .reason
            .map(|reason| format!("{}: {}", reason.as_str(), native_link_reason_text(reason))),
        detail: capability.detail,
        zig: capability.zig,
    }
}

// ---------------------------------------------------------------------------------------------
// Existing install import
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExistingInstallView {
    /// True when the root looks like it already holds a payload or an executable.
    pub available: bool,
    pub importable_without_rebuild: bool,
    pub next_step: &'static str,
    pub needs_migration: bool,
    /// Pipeline steps whose artifacts and manifest evidence were observed. Accepting the import
    /// lets the orchestrator reuse exactly these steps; it never fabricates a skip.
    pub verified_steps: Vec<&'static str>,
    pub lines: Vec<String>,
}

impl ExistingInstallView {
    pub fn absent() -> Self {
        Self {
            available: false,
            importable_without_rebuild: false,
            next_step: "ingest",
            needs_migration: false,
            verified_steps: Vec::new(),
            lines: vec![
                "no existing game executable or payload was found; a normal Setup run is required"
                    .into(),
            ],
        }
    }
}

/// Read-only import offer. The player still has to press Start; this function never moves,
/// links or recompiles anything. `build_target` makes the re-verification match the backend the
/// player selected, so a Windows boot executable never counts as a completed native link.
pub fn existing_install_view(
    install_root: &Path,
    translation: bool,
    build_target: BuildTarget,
    game: GameKind,
) -> ExistingInstallView {
    let existing: ExistingInstall = detect_existing_install(install_root);
    let available = existing.payload_root.is_some()
        || existing.executable.is_some()
        || existing.manifest.is_some();
    if !available {
        return ExistingInstallView::absent();
    }
    let plan = plan_import(&existing, translation);
    let mut lines = Vec::new();
    lines.push(match &existing.abi {
        AbiCheck::Compatible => {
            "the existing executable imports xc2_rt.dll (ABI-compatible)".into()
        }
        AbiCheck::MissingImport(reason) => format!("ABI check failed: {reason}"),
        AbiCheck::NotPe(reason) => format!("the existing executable is not a PE image: {reason}"),
        AbiCheck::Unreadable(reason) => format!("the existing executable is unusable: {reason}"),
    });
    lines.push(match &existing.manifest_state {
        ManifestState::LiftAndLink => "install-manifest.json records both lift and link".into(),
        ManifestState::LiftOnly => "install-manifest.json records lift but no link".into(),
        ManifestState::Empty => "install-manifest.json has no lift/link entry".into(),
        ManifestState::Absent => "build/install-manifest.json is absent".into(),
        ManifestState::Invalid(error) => format!("install-manifest.json is invalid: {error}"),
    });
    if let MigrationNeed::Needed { folders } = &existing.migration {
        lines.push(format!(
            "flat package payload must move into app/: {}",
            folders.join(", ")
        ));
    }
    if existing.migration == MigrationNeed::Interrupted {
        lines.push("the previous app/ migration was interrupted (.migrating marker)".into());
    }
    lines.extend(plan.notes.iter().cloned());
    // The import offer is target-aware. A Windows boot executable is not a completed native
    // link, so a Proton install switching to Native still has to run the native link; only the
    // shared stages (dump, translation, lift, shaders) are reusable.
    let no_rebuild = match build_target {
        BuildTarget::LinuxGnu => match game {
            GameKind::Xc3 => launcher_core::setup::xb3::xb3_native_ready(install_root),
            GameKind::Xc2 => launcher_core::setup::native_build::native_ready(install_root),
            GameKind::Xc1 => launcher_core::setup::xb1::xb1_native_ready(install_root),
            GameKind::Xcx => launcher_core::setup::xcx::xcx_native_ready(install_root),
        },
        BuildTarget::WindowsGnu => existing.importable_without_rebuild,
        BuildTarget::WindowsNative => {
            launcher_core::setup::native_windows::link_current(install_root, game)
        }
    };
    let next_step = if build_target == BuildTarget::LinuxGnu {
        if no_rebuild {
            // The step gate decides whether a recorded pipeline key set still needs the XB1
            // preparation; the preview must agree, or it would offer a step the run skips.
            if launcher_core::setup::archive_shaders::native_shaders_step_complete(
                game,
                install_root,
            ) {
                "done"
            } else {
                "shaders"
            }
        } else if match game {
            GameKind::Xc3 => launcher_core::setup::xb3::xb3_lift_complete(install_root),
            GameKind::Xc2 => launcher_core::setup::cache::lift_is_reusable(install_root),
            GameKind::Xc1 => launcher_core::setup::xb1::xb1_patched_exefs_complete(install_root),
            GameKind::Xcx => launcher_core::setup::xcx::xcx_patched_exefs_complete(install_root),
        } {
            "link"
        } else {
            existing.next_step
        }
    } else {
        existing.next_step
    };
    lines.push(format!(
        "next step if you accept: {} · recompile required: {}",
        next_step,
        plan.requires_recompile || (build_target == BuildTarget::LinuxGnu && !no_rebuild)
    ));
    let request = SetupRequest {
        python: PathBuf::new(),
        payload_root: install_root.to_path_buf(),
        install_root: install_root.to_path_buf(),
        input: launcher_core::setup::GameInput::Dump(install_root.to_path_buf()),
        jobs: 0,
        dry_run: false,
        skip: Vec::new(),
        aoc_dir: None,
    };
    let verified_steps = resume_completed_steps(
        &request,
        SetupMode::Package,
        translation,
        build_target,
        game,
        None,
        None,
        None,
        None,
    )
    .into_iter()
    .filter(|step| *step != "doctor")
    .collect::<Vec<_>>();
    if !verified_steps.is_empty() {
        lines.push(format!(
            "verified reusable steps: {}",
            verified_steps.join(", ")
        ));
    }
    ExistingInstallView {
        available,
        importable_without_rebuild: no_rebuild,
        next_step,
        needs_migration: matches!(
            existing.migration,
            MigrationNeed::Needed { .. } | MigrationNeed::Interrupted
        ),
        verified_steps,
        lines,
    }
}

// ---------------------------------------------------------------------------------------------
// Translation (UNBURGER)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum TranslationSelection {
    Original,
    /// The default: the UNBURGER Re-translation Mod at its latest compatible release.
    /// `Original` remains an explicit, reversible choice.
    #[default]
    LatestCompatible,
    Release(String),
    LocalArchive(PathBuf),
}

impl TranslationSelection {
    pub fn to_choice(&self) -> TranslationChoice {
        match self {
            TranslationSelection::Original => TranslationChoice::Original,
            TranslationSelection::LatestCompatible => TranslationChoice::LatestCompatible,
            TranslationSelection::Release(tag) => TranslationChoice::Release(tag.clone()),
            TranslationSelection::LocalArchive(path) => {
                TranslationChoice::LocalArchive(path.clone())
            }
        }
    }

    /// The XB3 provider's choice enum. `Release` is the recorded v0.5.0 tag when the profile names
    /// one; the provider still validates the archive before installing.
    pub fn to_xb3_choice(&self) -> launcher_unburger::Xb3TranslationChoice {
        use launcher_unburger::Xb3TranslationChoice;
        match self {
            TranslationSelection::Original => Xb3TranslationChoice::Original,
            TranslationSelection::LatestCompatible => Xb3TranslationChoice::LatestCompatible,
            TranslationSelection::Release(tag) => Xb3TranslationChoice::Release(tag.clone()),
            TranslationSelection::LocalArchive(path) => {
                Xb3TranslationChoice::LocalArchive(path.clone())
            }
        }
    }

    /// The XB1 provider's choice enum. Kept separate from XB2/XB3 so a selection is never
    /// handed to a provider that does not own the archive format.
    pub fn to_xb1_choice(&self) -> launcher_unburger::Xb1TranslationChoice {
        use launcher_unburger::Xb1TranslationChoice;
        match self {
            TranslationSelection::Original => Xb1TranslationChoice::Original,
            TranslationSelection::LatestCompatible => Xb1TranslationChoice::LatestCompatible,
            TranslationSelection::Release(tag) => Xb1TranslationChoice::Release(tag.clone()),
            TranslationSelection::LocalArchive(path) => {
                Xb1TranslationChoice::LocalArchive(path.clone())
            }
        }
    }

    /// The XBX provider's choice enum. Kept separate from every other title so a selection is
    /// never handed to a provider that does not own the archive format.
    pub fn to_xcx_choice(&self) -> launcher_unburger::XcxTranslationChoice {
        use launcher_unburger::XcxTranslationChoice;
        match self {
            TranslationSelection::Original => XcxTranslationChoice::Original,
            TranslationSelection::LatestCompatible => XcxTranslationChoice::LatestCompatible,
            TranslationSelection::Release(tag) => XcxTranslationChoice::Release(tag.clone()),
            TranslationSelection::LocalArchive(path) => {
                XcxTranslationChoice::LocalArchive(path.clone())
            }
        }
    }

    pub fn uses_translation(&self) -> bool {
        !matches!(self, TranslationSelection::Original)
    }

    pub fn label(&self) -> String {
        match self {
            TranslationSelection::Original => "Original game".into(),
            TranslationSelection::LatestCompatible => {
                format!("{UNBURGER_MOD_NAME}: latest compatible release")
            }
            TranslationSelection::Release(tag) => {
                format!("{UNBURGER_MOD_NAME}: release {tag}")
            }
            TranslationSelection::LocalArchive(path) => {
                format!("{UNBURGER_MOD_NAME}: local archive {}", path.display())
            }
        }
    }
}

impl fmt::Display for TranslationSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranslationView {
    /// `None` when the provider could not be initialised; the reason is shown instead of a fake
    /// model. `Some` is the verbatim `UnburgerProvider::ui_model` result.
    pub model: Option<TranslationUiModel>,
    pub selection: TranslationSelection,
    pub local_archive: Option<PathBuf>,
    pub unavailable: Option<String>,
    /// XB3's provider is real but has no `TranslationUiModel`; its installed state is carried
    /// here so the same page renders the per-title states independently.
    pub xb3_installed: Option<Xb3InstalledView>,
    /// The installed XB1 provider state, kept separate from XB3 so one title's manifest can never
    /// be shown on another title's page.
    pub xb1_installed: Option<Xb1InstalledView>,
    /// The installed XBX provider state, kept separate from every other title.
    pub xcx_installed: Option<XcxInstalledView>,
    /// True only when the XB3 provider is available in this session. Together with
    /// `model.is_some()` it is what makes a translation selection real.
    pub xb3_wired: bool,
    /// True only when the XB1 provider is available in this session.
    pub xb1_wired: bool,
    /// True only when the XBX provider is available in this session.
    pub xcx_wired: bool,
    /// Installed UNBURGER version read from the install manifest independently of the provider.
    /// A release-index or provider failure must not turn an installed translation into "missing".
    pub installed_on_disk: Option<String>,
    /// Shared check/update answer. Both Overview and Mods render this exact value.
    pub update: UnburgerUpdateView,
}

/// The installed UNBURGER Switch 2 state for XB3, copied from the provider manifest. Never a
/// guessed version: a missing manifest leaves it `None`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb3InstalledView {
    pub version: String,
    pub release_tag: String,
    pub enabled: bool,
    pub required_language: String,
}

/// The installed UNBURGER state for XB1 DE, read from its own manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb1InstalledView {
    pub version: String,
    pub release_tag: String,
    pub enabled: bool,
    pub required_language: String,
}

/// The installed UNBURGER state for XBX, read from its own manifest. The shape matches XB1 DE
/// because both providers stage the same Switch 2 RomFS override plus IPS.
pub type XcxInstalledView = Xb1InstalledView;

impl TranslationView {
    /// XB3 provider view. The selection defaults to the recorded release (v0.5.0) when the profile
    /// names one; `Original` stays selectable and reversible.
    pub fn for_xb3(installed: Option<Xb3InstalledView>, wired: bool) -> Self {
        let unavailable = (!wired).then(|| {
            "The XB3 UNBURGER provider is not initialised in this session; selection is shown but installation is unavailable."
                .to_string()
        });
        Self {
            model: None,
            selection: if wired {
                TranslationSelection::LatestCompatible
            } else {
                TranslationSelection::Original
            },
            local_archive: None,
            unavailable,
            xb3_installed: installed,
            xb1_installed: None,
            xcx_installed: None,
            xb3_wired: wired,
            xb1_wired: false,
            xcx_wired: false,
            installed_on_disk: None,
            update: UnburgerUpdateView::idle(),
        }
    }

    /// XB1 provider view. The provider is discovered from its own manifest; a selection of
    /// `LatestCompatible` means the next Setup run resolves the official release. Setup stages the
    /// validated RomFS override and IPS before the native lift, like the other providers.
    pub fn for_xb1(installed: Option<Xb1InstalledView>, wired: bool) -> Self {
        let unavailable = (!wired).then(|| {
            "The XB1 DE UNBURGER provider is not initialised in this session; selection is shown but installation is unavailable."
                .to_string()
        });
        Self {
            model: None,
            selection: if wired {
                TranslationSelection::LatestCompatible
            } else {
                TranslationSelection::Original
            },
            local_archive: None,
            unavailable,
            xb3_installed: None,
            xb1_installed: installed,
            xcx_installed: None,
            xb3_wired: false,
            xb1_wired: wired,
            xcx_wired: false,
            installed_on_disk: None,
            update: UnburgerUpdateView::idle(),
        }
    }

    /// XBX provider view. The selection defaults to the latest compatible release; `Original`
    /// stays selectable and reversible. The Japanese text slot is the provider's language
    /// requirement; the audio choice is not part of the mod.
    pub fn for_xcx(installed: Option<XcxInstalledView>, wired: bool) -> Self {
        let unavailable = (!wired).then(|| {
            "The XBX UNBURGER provider is not initialised in this session; selection is shown but installation is unavailable."
                .to_string()
        });
        Self {
            model: None,
            selection: if wired {
                TranslationSelection::LatestCompatible
            } else {
                TranslationSelection::Original
            },
            local_archive: None,
            unavailable,
            xb3_installed: None,
            xb1_installed: None,
            xcx_installed: installed,
            xb3_wired: false,
            xb1_wired: false,
            xcx_wired: wired,
            installed_on_disk: None,
            update: UnburgerUpdateView::idle(),
        }
    }

    pub fn from_model(model: TranslationUiModel) -> Self {
        Self {
            model: Some(model),
            // Default to the UNBURGER Re-translation Mod. `Original` stays selectable.
            selection: TranslationSelection::LatestCompatible,
            local_archive: None,
            unavailable: None,
            xb3_installed: None,
            xb1_installed: None,
            xcx_installed: None,
            xb3_wired: false,
            xb1_wired: false,
            xcx_wired: false,
            installed_on_disk: None,
            update: UnburgerUpdateView::idle(),
        }
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            model: None,
            selection: TranslationSelection::Original,
            local_archive: None,
            unavailable: Some(reason.into()),
            xb3_installed: None,
            xb1_installed: None,
            xcx_installed: None,
            xb3_wired: false,
            xb1_wired: false,
            xcx_wired: false,
            installed_on_disk: None,
            update: UnburgerUpdateView::idle(),
        }
    }

    pub fn choices(&self) -> &[ReleaseChoiceView] {
        self.model
            .as_ref()
            .map(|model| model.choices.as_slice())
            .unwrap_or(&[])
    }

    pub fn installed_version(&self) -> Option<&str> {
        self.model
            .as_ref()
            .and_then(|model| model.installed.as_ref())
            .map(|installed| installed.version.as_str())
            .or_else(|| {
                self.xb3_installed
                    .as_ref()
                    .map(|installed| installed.version.as_str())
            })
            .or_else(|| {
                self.xb1_installed
                    .as_ref()
                    .map(|installed| installed.version.as_str())
            })
            .or_else(|| {
                self.xcx_installed
                    .as_ref()
                    .map(|installed| installed.version.as_str())
            })
            .or(self.installed_on_disk.as_deref())
    }

    /// Whether the next Setup run would install the selected translation. This is the planning
    /// question, not the runtime question: a disabled installation is still selected here.
    pub fn uses_translation(&self) -> bool {
        self.selection.uses_translation()
            && (self.model.is_some()
                || self.xb3_wired
                || self.xb3_installed.is_some()
                || self.xb1_wired
                || self.xb1_installed.is_some()
                || self.xcx_wired
                || self.xcx_installed.is_some()
                || self.installed_on_disk.is_some())
    }

    /// Whether the translation is *effectively* active right now. The runtime serves the
    /// translated text only while the selected mod is also enabled in its manifest; a disabled
    /// install, or `Original`, leaves the original game active. The term shown on Overview and
    /// Mods reads this value so an update, disable or switch never leaves a stale selection.
    pub fn effective_translation_active(&self) -> bool {
        if !self.selection.uses_translation() {
            return false;
        }
        if let Some(model) = &self.model {
            if let Some(installed) = &model.installed {
                return installed.enabled;
            }
        }
        if let Some(installed) = &self.xb3_installed {
            return installed.enabled;
        }
        if let Some(installed) = &self.xb1_installed {
            return installed.enabled;
        }
        if let Some(installed) = &self.xcx_installed {
            return installed.enabled;
        }
        // The selection asks for the translation but the manifest could not be read. Keep the
        // term consistent with the selection instead of claiming the original game.
        true
    }

    pub fn select(&mut self, selection: TranslationSelection) {
        if let TranslationSelection::LocalArchive(path) = &selection {
            self.local_archive = Some(path.clone());
        }
        self.selection = selection;
    }

    pub fn select_release(&mut self, tag: impl Into<String>) {
        self.selection = TranslationSelection::Release(tag.into());
    }

    /// The only place the GUI obtains UNBURGER's model. No download and no mutation.
    pub fn from_provider(
        provider: &UnburgerProvider,
        releases: &[GithubRelease],
        context: &CompatibilityContext,
    ) -> Self {
        Self::from_model(provider.ui_model(releases, context))
    }
}

/// Human-readable byte size for release cards.
pub fn format_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    if bytes >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.2} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

// ---------------------------------------------------------------------------------------------
// Configuration and diagnostics
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigView {
    pub path: PathBuf,
    pub entries: Vec<IniEntry>,
    pub error: Option<String>,
}

impl ConfigView {
    pub fn from_text(path: impl Into<PathBuf>, text: &str) -> Self {
        Self {
            path: path.into(),
            entries: parse_ini(text),
            error: None,
        }
    }

    pub fn unavailable(path: impl Into<PathBuf>, reason: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            entries: Vec::new(),
            error: Some(reason.into()),
        }
    }

    pub fn section<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a IniEntry> + 'a {
        let name = name.to_string();
        self.entries
            .iter()
            .filter(move |entry| entry.section == name)
    }

    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|entry| entry.section == section && entry.key == key)
            .map(|entry| entry.value.as_str())
    }
}

/// The CPU scheduling card on the Graphics page.
///
/// The topology is read once when the shell is built (and again after a policy change) so the
/// widget layer never touches sysfs while drawing. The launch path re-reads it at Play time; a
/// CPU hotplug or a new affinity restriction between the two is therefore reflected in the plan,
/// not hidden by this cached view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchedView {
    pub policy: launcher_core::sched::SchedPolicy,
    pub topology: launcher_core::sched::Topology,
    pub selection: launcher_core::sched::CacheSelection,
    pub preview: launcher_core::sched::SchedResolution,
    pub ini_host_cpus: Option<String>,
    pub launch_env_host_cpus: bool,
    pub process_host_cpus: bool,
    pub runtime_affinity: Option<String>,
    pub console_cores_disabled: bool,
}

impl SchedView {
    pub fn detect(
        policy: launcher_core::sched::SchedPolicy,
        nxrt_ini: &Path,
        launch_env: &Path,
    ) -> Self {
        use launcher_core::sched;
        let topology = sched::detect_topology(Path::new(sched::SYSFS_ROOT));
        let selection = topology.cache_selection();
        let preview = sched::resolve(policy, &topology, sched::CONSOLE_CORES);
        let ini = sched::read_ini_sched(nxrt_ini).unwrap_or_default();
        let launch_env_host_cpus =
            launcher_core::config::read_launch_env(launch_env).contains_key(sched::HOST_CPUS_ENV);
        Self {
            policy,
            topology,
            selection,
            preview,
            ini_host_cpus: ini.host_cpus,
            launch_env_host_cpus,
            process_host_cpus: std::env::var_os(sched::HOST_CPUS_ENV).is_some(),
            runtime_affinity: ini.affinity,
            console_cores_disabled: ini.console_cores == Some(false),
        }
    }

    /// Whether an asymmetry-based selection can be offered. Default scheduling always can.
    pub fn supports(&self, policy: launcher_core::sched::SchedPolicy) -> bool {
        match policy {
            launcher_core::sched::SchedPolicy::Default => true,
            _ => {
                !self.console_cores_disabled
                    && matches!(
                        self.selection,
                        launcher_core::sched::CacheSelection::Supported(_)
                    )
            }
        }
    }

    pub fn selection_reason(&self) -> Option<&str> {
        match &self.selection {
            launcher_core::sched::CacheSelection::Unsupported(reason) => Some(reason),
            launcher_core::sched::CacheSelection::Supported(_) => None,
        }
    }

    /// The explicit advanced override that stops the launcher policy from applying, if any.
    pub fn override_reason(&self) -> Option<String> {
        if let Some(value) = &self.ini_host_cpus {
            return Some(format!("nxrt.ini [sched] host_cpus = {value}"));
        }
        if self.launch_env_host_cpus {
            return Some("launch.env sets NXRT_SCHED_HOST_CPUS".into());
        }
        if self.process_host_cpus {
            return Some("NXRT_SCHED_HOST_CPUS is set in the launcher environment".into());
        }
        None
    }

    pub fn preview_for(
        &self,
        policy: launcher_core::sched::SchedPolicy,
    ) -> launcher_core::sched::SchedResolution {
        launcher_core::sched::resolve(policy, &self.topology, launcher_core::sched::CONSOLE_CORES)
    }

    /// The policy that will really be used at the next Play, including the advanced override and
    /// the disabled console-core model.
    pub fn effective_preview(&self) -> launcher_core::sched::SchedResolution {
        let mut preview = self.preview.clone();
        if self.console_cores_disabled && self.policy != launcher_core::sched::SchedPolicy::Default
        {
            let reason =
                "the runtime console core model is disabled ([sched] console_cores = 0)".into();
            preview.state = launcher_core::sched::SchedState::Unsupported { reason };
        } else if let Some(reason) = self.override_reason() {
            if self.policy != launcher_core::sched::SchedPolicy::Default {
                preview.state = launcher_core::sched::SchedState::Overridden { reason };
            }
        }
        preview
    }
}

/// Editable settings state shared by the Graphics, Audio, Controls, In-Game Features and Settings
/// pages. Drafts start from the on-disk values; nothing is written until the user presses Save.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsPage {
    pub snapshot: SettingsSnapshot,
    pub drafts: BTreeMap<String, String>,
    pub error: Option<String>,
    pub notice: Option<String>,
}

impl SettingsPage {
    pub fn load(paths: &SettingsPaths) -> Self {
        let snapshot = read_settings(paths);
        let drafts = snapshot.values.clone();
        Self {
            snapshot,
            drafts,
            error: None,
            notice: None,
        }
    }

    pub fn draft(&self, id: &str) -> &str {
        self.drafts.get(id).map(String::as_str).unwrap_or_default()
    }

    pub fn set(&mut self, id: &str, value: impl Into<String>) {
        self.drafts.insert(id.to_string(), value.into());
        self.error = None;
        self.notice = None;
    }

    /// Drafts that differ from the normalised on-disk value.
    pub fn edits(&self) -> Vec<SettingEdit> {
        self.drafts
            .iter()
            .filter(|(id, value)| {
                self.snapshot
                    .value(id)
                    .is_some_and(|current| current != value.as_str())
            })
            .map(|(id, value)| SettingEdit::new(id.clone(), value.clone()))
            .collect()
    }

    pub fn is_dirty(&self) -> bool {
        !self.edits().is_empty()
    }

    pub fn reset(&mut self) {
        self.drafts = self.snapshot.values.clone();
        self.error = None;
        self.notice = None;
    }

    pub fn reload(&mut self, paths: &SettingsPaths) {
        *self = Self::load(paths);
    }

    pub fn controls_enabled(&self) -> bool {
        self.snapshot.controls_enabled()
    }
}

/// One editable definition plus its current draft, for the view layer.
pub fn setting_def(id: &str) -> Option<&'static setting_model::SettingDef> {
    setting_model::find(id)
}

/// The settings rows shown on the Graphics page, in display order.
pub fn graphics_setting_ids() -> &'static [&'static str] {
    &[
        "settings.resolution",
        "settings.operation_mode",
        "settings.upscaler",
        "settings.lock_render_size",
        "settings.prep_mode",
        "settings.mirror_capture",
        "settings.present_ahead",
        "settings.fsr_dll",
        "settings.frame_gen",
        "settings.present_mode",
        "settings.hwdec_backend",
        "settings.fps",
        "settings.vsync_cap",
        "settings.ultrawide",
    ]
}

/// The persisted value for a select option's display label. The labels come from
/// `launcher_core::config::model::option_label`; an unrecognised label is kept as the value.
pub fn selected_option_value(id: &str, options: &[String], label: &str) -> String {
    options
        .iter()
        .find(|value| launcher_core::config::model::option_label(id, value) == label)
        .cloned()
        .unwrap_or_else(|| label.to_string())
}

/// The settings rows shown on the In-Game Features page for one title. Voice-subtitle rows are
/// listed only for a title whose runtime implements the overlay; every other title keeps the
/// shared language and navigation rows without an unavailable voice section.
pub fn in_game_feature_setting_ids(game: GameKind) -> Vec<&'static str> {
    let mut ids = vec![
        "settings.game_lang",
        "settings.nav_overlay",
        "settings.nav_picker",
        "settings.nav_color",
    ];
    if game.supports_voice_subtitles() {
        ids.extend([
            "settings.voice_subtitles",
            "settings.voice_density",
            "settings.voice_lang",
        ]);
    }
    if game == GameKind::Xc2 {
        ids.extend([
            "settings.pbr_world",
            "settings.pbr_grass_distance",
            "settings.pbr_shadow_distance",
            "settings.pbr_shadow_quality",
            "settings.xc2_lod_dist_mult",
            "settings.xc2_lod_smart_cap",
            "settings.xc2_lod_affect_shadow",
            "settings.xc2_npc_dist_mult",
            "settings.xc2_npc_pool_guard",
            "settings.pbr_tex_override",
            "settings.pbr_tex_override_dir",
            "settings.pbr_workbench",
        ]);
    }
    ids
}

/// Settings search matches id, name, ini key and description (tooltip), case-insensitively.
pub fn setting_matches_query(id: &str, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return true;
    }
    let Some(def) = setting_def(id) else {
        return id.to_lowercase().contains(&query);
    };
    def.id.to_lowercase().contains(&query)
        || def.name.to_lowercase().contains(&query)
        || def.key.to_lowercase().contains(&query)
        || def.tooltip.to_lowercase().contains(&query)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevelChoice {
    All,
    Error,
    Warn,
    Info,
    Debug,
}

impl LogLevelChoice {
    pub const ALL: [LogLevelChoice; 5] = [
        LogLevelChoice::All,
        LogLevelChoice::Error,
        LogLevelChoice::Warn,
        LogLevelChoice::Info,
        LogLevelChoice::Debug,
    ];

    pub fn filter(self) -> LogFilter {
        match self {
            LogLevelChoice::All => LogFilter::all(),
            LogLevelChoice::Error => LogFilter::level(LogLevel::Error),
            LogLevelChoice::Warn => LogFilter::level(LogLevel::Warn),
            LogLevelChoice::Info => LogFilter::level(LogLevel::Info),
            LogLevelChoice::Debug => LogFilter::level(LogLevel::Debug),
        }
    }
}

impl fmt::Display for LogLevelChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            LogLevelChoice::All => "all levels",
            LogLevelChoice::Error => "errors",
            LogLevelChoice::Warn => "warnings",
            LogLevelChoice::Info => "info",
            LogLevelChoice::Debug => "debug",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnosticsView {
    pub backend: BackendId,
    pub session_logs: PathBuf,
    pub platform_logs: PathBuf,
    pub setup_log: PathBuf,
    pub play_log: PathBuf,
    pub play_stderr: PathBuf,
    pub install_root: PathBuf,
    pub config_path: PathBuf,
    pub mods_path: PathBuf,
    pub voice_path: PathBuf,
    pub report: DiagnosticReport,
    pub log: LogTail,
    pub log_query: String,
    pub log_level: LogLevelChoice,
}

/// Optional read-only sources the composition root already discovered. Tests use the defaults.
#[derive(Clone, Debug, Default)]
pub struct DiagnosticsSources<'a> {
    pub proton_manifest: Option<&'a Path>,
    pub upstream_version: Option<&'a str>,
    pub capability: Option<&'a CapabilityReport>,
    pub target: Option<&'a LaunchTarget>,
    pub game: GameKind,
}

impl DiagnosticsView {
    /// Re-read the log tail with the current query/level. Read-only: the file is never modified.
    pub fn refresh_log(&mut self) {
        let path = self
            .report
            .logs
            .iter()
            .find(|log| log.path.is_file() && !log.path.as_os_str().is_empty())
            .map(|log| log.path.clone())
            .unwrap_or_else(|| self.play_log.clone());
        let mut filter = self.log_level.filter();
        if !self.log_query.trim().is_empty() {
            filter.search = Some(self.log_query.clone());
        }
        let marker = (path == self.setup_log).then_some(launcher_core::setup::SETUP_LOG_RUN_MARKER);
        self.log = read_log_tail_since(&path, marker, DEFAULT_LOG_TAIL, &filter);
    }
}

pub fn diagnostics_view(layout: &StorageLayout, stamp: u64) -> DiagnosticsView {
    diagnostics_view_with_sources(layout, stamp, &DiagnosticsSources::default())
}

/// Read-only About facts. Keeping them in the model means the view cannot silently disagree
/// with the version/licence/renderer facts the diagnostics report also exposes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AboutFacts {
    pub version: &'static str,
    pub license: &'static str,
    pub renderer: &'static str,
    pub upstream: String,
    pub repository: &'static str,
    pub credits: &'static str,
    pub legal: &'static str,
}

pub fn about_facts() -> AboutFacts {
    AboutFacts {
        version: LAUNCHER_VERSION,
        license: "GPL-3.0-or-later",
        renderer: if cfg!(feature = "wgpu") {
            "wgpu (hardware default; Vulkan/EGL adapter selected at startup, Wayland/X11 and fractional scale preserved)"
        } else {
            "tiny-skia (software fallback build)"
        },
        upstream: format!(
            "v{}",
            launcher_core::setup::native_link::CURRENT_NATIVE_LINK_UPSTREAM_VERSION
        ),
        repository: "https://github.com/weile10000/xc2-ns2-recomp",
        credits: "Xenoblade recompilation project contributors; launcher shell: Rust + Iced",
        legal: "Bundled third-party notices and licences ship with the release package.",
    }
}

pub fn diagnostics_view_with_sources(
    layout: &StorageLayout,
    stamp: u64,
    sources: &DiagnosticsSources<'_>,
) -> DiagnosticsView {
    let diagnostics = DiagnosticsLayout::from_storage(layout);
    let play_log = diagnostics.play_log(stamp);
    let play_stderr = diagnostics.play_stderr(stamp);
    let mut request = DiagnosticRequest::for_layout(layout, sources.game);
    if let Some(path) = sources.proton_manifest {
        request.proton_manifest = Some(path.to_path_buf());
    }
    if let Some(version) = sources.upstream_version {
        request.upstream_version = Some(version.to_string());
    }
    if let (Some(capability), Some(target)) = (sources.capability, sources.target) {
        request = request.with_capability(capability, target);
    }
    let report = collect_diagnostics(&request);
    let log = report
        .logs
        .iter()
        .find(|log| !log.lines.is_empty() || log.error.is_some())
        .cloned()
        .unwrap_or_else(|| LogTail::missing(play_log.clone()));
    DiagnosticsView {
        backend: diagnostics.backend,
        session_logs: diagnostics.session_logs.clone(),
        platform_logs: diagnostics.platform_logs.clone(),
        setup_log: diagnostics.setup_log.clone(),
        play_log,
        play_stderr,
        install_root: layout.shared.root.clone(),
        config_path: layout.shared.config.clone(),
        mods_path: layout.shared.mods.clone(),
        voice_path: layout.shared.voice_subtitles.clone(),
        report,
        log,
        log_query: String::new(),
        log_level: LogLevelChoice::All,
    }
}

// ---------------------------------------------------------------------------------------------
// Compatibility facts
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompatibilityFacts {
    pub game_version: String,
    pub main_build_id: String,
    pub patched_exefs_sha256: Option<String>,
}

impl From<&CompatibilityContext> for CompatibilityFacts {
    fn from(context: &CompatibilityContext) -> Self {
        Self {
            game_version: context.game_version.clone(),
            main_build_id: context.main_build_id.clone(),
            patched_exefs_sha256: context.patched_exefs_sha256.clone(),
        }
    }
}

/// Read-only rows for the Compatibility page's "Effective compatibility" card. The same resolved
/// selection drives Play, Setup, the headless prefill and safe mode, so the prefix shown here is
/// the one that will actually be used.
pub fn compat_display_rows(compat: Option<&CompatSelection>) -> Vec<(String, String)> {
    let Some(compat) = compat else {
        return Vec::new();
    };
    let mut rows = vec![
        ("backend".into(), compat.kind.as_str().into()),
        ("version".into(), compat.version.clone()),
        (
            "runner".into(),
            compat
                .words
                .first()
                .cloned()
                .unwrap_or_else(|| "none".into()),
        ),
        (
            "WINEPREFIX".into(),
            compat.wine_prefix.display().to_string(),
        ),
        (
            "STEAM_COMPAT_DATA_PATH".into(),
            compat.compat_data_path.display().to_string(),
        ),
    ];
    if compat.custom_prefix.is_some() {
        rows.push(("custom prefix".into(), "Advanced override is active".into()));
    }
    rows
}

// ---------------------------------------------------------------------------------------------
// Proton Manager
// ---------------------------------------------------------------------------------------------

pub const PROTON_SERVICE_REASON: &str =
    "Use Discover GE-Proton releases on the Compatibility page.";
pub const PROTON_MUTATION_REASON: &str =
    "Use the Compatibility controls to download and install a GE-Proton release.";
pub const PROTON_EXTERNAL_REASON: &str =
    "External Proton builds are discovered read-only and are never modified by the launcher.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedRunnerView {
    pub version: String,
    pub folder: String,
    pub sha512: String,
    pub url: String,
    pub installed_at: String,
    pub source: String,
    pub size: u64,
    pub active: bool,
    pub previous: bool,
    pub release_notes: Option<String>,
    pub path: PathBuf,
}

impl From<&ManagedVersion> for ManagedRunnerView {
    fn from(entry: &ManagedVersion) -> Self {
        Self {
            version: entry.version.clone(),
            folder: entry.folder.clone(),
            sha512: entry.sha512.clone(),
            url: entry.url.clone(),
            installed_at: entry.installed_at.clone(),
            source: entry.source.clone(),
            size: entry.size,
            active: false,
            previous: false,
            release_notes: entry.release_notes.clone(),
            path: PathBuf::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalRunnerView {
    pub flavor: ProtonFlavor,
    pub version: String,
    pub path: PathBuf,
    pub source: String,
}

impl From<&ExternalProton> for ExternalRunnerView {
    fn from(runner: &ExternalProton) -> Self {
        Self {
            flavor: runner.flavor,
            version: runner.version.clone(),
            path: runner.path.clone(),
            source: runner.source.clone(),
        }
    }
}

/// Read-only Proton page model. `load` only reads the manifest and directory entries; the
/// optional release snapshot is an already-fetched JSON document, never a network request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtonManagerView {
    pub managed_root: PathBuf,
    pub manifest_path: PathBuf,
    pub active: Option<String>,
    pub previous: Option<String>,
    pub update_mode: UpdateMode,
    pub decision: UpdateDecision,
    pub available_version: Option<String>,
    pub release_count: usize,
    pub versions: Vec<ManagedRunnerView>,
    pub external: Vec<ExternalRunnerView>,
    pub errors: Vec<String>,
    pub note: &'static str,
}

impl ProtonManagerView {
    pub fn load(
        paths: &ProtonPaths,
        update_mode: UpdateMode,
        release_snapshot: Option<&str>,
        game_running: bool,
    ) -> Self {
        let manager = ProtonManager::new(paths.clone());
        let mut errors = Vec::new();
        let manifest = match manager.load_manifest() {
            Ok(manifest) => manifest,
            Err(error) => {
                errors.push(error.to_string());
                launcher_core::proton_manager::ProtonManifest::default()
            }
        };
        let mut versions = manifest
            .versions
            .iter()
            .map(|entry| {
                let mut view = ManagedRunnerView::from(entry);
                view.active = manifest.active.as_deref() == Some(entry.version.as_str());
                view.previous = manifest.previous.as_deref() == Some(entry.version.as_str());
                view.path = paths.runners.join(&entry.folder).join("proton");
                view
            })
            .collect::<Vec<_>>();
        versions.sort_by(|a, b| {
            launcher_core::proton_manager::version_key(&b.version)
                .cmp(&launcher_core::proton_manager::version_key(&a.version))
        });

        let mut available_version = None;
        let mut release_count = 0;
        if let Some(snapshot) = release_snapshot {
            match ReleaseCatalog::parse(snapshot) {
                Ok(catalog) => {
                    release_count = catalog.all().len();
                    available_version = catalog.latest_stable().map(|r| r.version().to_string());
                }
                Err(error) => errors.push(format!("release snapshot: {error}")),
            }
        }
        let decision = launcher_core::proton_manager::update_decision(
            update_mode,
            manifest.active.as_deref(),
            available_version.as_deref(),
            game_running,
        );
        let external = discover_external(&ExternalScanRoots::for_home(
            &paths.roots.home,
            None,
            Vec::new(),
        ))
        .iter()
        .map(ExternalRunnerView::from)
        .collect();

        Self {
            managed_root: paths.managed_root.clone(),
            manifest_path: paths.manifest.clone(),
            active: manifest.active,
            previous: manifest.previous,
            update_mode,
            decision,
            available_version,
            release_count,
            versions,
            external,
            errors,
            note: "Managed runner: SHA-512 verified, staged and atomically installed. External builds are read-only.",
        }
    }

    /// No filesystem access; used by the headless GUI test.
    pub fn empty(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            manifest_path: root.join("manifest.json"),
            managed_root: root,
            active: None,
            previous: None,
            update_mode: UpdateMode::Notify,
            decision: UpdateDecision::UpToDate,
            available_version: None,
            release_count: 0,
            versions: Vec::new(),
            external: Vec::new(),
            errors: Vec::new(),
            note: "No Proton manifest is loaded in this headless session.",
        }
    }

    pub fn active_runner(&self) -> Option<&ManagedRunnerView> {
        self.versions.iter().find(|runner| runner.active)
    }

    pub fn policy_summary(&self) -> String {
        match &self.decision {
            UpdateDecision::UpToDate => "up to date".into(),
            UpdateDecision::Notify { available } => {
                format!("{}: {available} is available", self.update_mode)
            }
            UpdateDecision::AutoInstall { available } => {
                format!("{}: {available} may be installed", self.update_mode)
            }
            UpdateDecision::BlockedByGame { available } => {
                format!("blocked while a game runs; {available} is available")
            }
            UpdateDecision::RequiresConsent { active, available } => {
                format!("consent required to switch {active} -> {available}")
            }
        }
    }

    /// Replace the manifest-derived rows after a session install. External discovery is not
    /// repeated; it is read-only and unrelated to the managed manifest.
    pub fn apply_manifest(&mut self, manifest: &ProtonManifest) {
        self.active = manifest.active.clone();
        self.previous = manifest.previous.clone();
        self.versions = manifest
            .versions
            .iter()
            .map(|entry| {
                let mut view = ManagedRunnerView::from(entry);
                view.active = manifest.active.as_deref() == Some(entry.version.as_str());
                view.previous = manifest.previous.as_deref() == Some(entry.version.as_str());
                view.path = self
                    .managed_root
                    .join("runners")
                    .join(&entry.folder)
                    .join("proton");
                view
            })
            .collect();
        self.versions.sort_by(|a, b| {
            launcher_core::proton_manager::version_key(&b.version)
                .cmp(&launcher_core::proton_manager::version_key(&a.version))
        });
    }
}

/// Reason in the static action list for the restart entry. The live Updates page replaces the
/// action state with `App::restart_unavailable_reason`, which reports whether a composed restart
/// service can start a new launcher image.
pub const UPDATE_RESTART_REASON: &str = "Close and reopen the launcher to load a new image.";

// ---------------------------------------------------------------------------------------------
// Launcher release page
// ---------------------------------------------------------------------------------------------

/// Read-only launcher-release state for the Updates page. The AppImage backend owns the check,
/// download, verification and replacement; this struct only reflects its last snapshot and the
/// release the player selected.
#[derive(Clone, Debug, PartialEq)]
pub struct LauncherReleasePage {
    pub snapshot: LauncherReleaseSnapshot,
    /// Player selection for the next install. The backend records its own selection only after an
    /// install, so the page keeps the choice while the release list is on screen.
    pub selected_version: Option<String>,
}

impl LauncherReleasePage {
    /// Initial state that does not read the launcher state file or hash the running image. The
    /// first check fills in the recorded installed version.
    pub fn detect() -> Self {
        let configured = ReleaseSourceConfig::from_env().is_configured();
        let mode = LauncherPaths::discover()
            .map(|paths| paths.mode())
            .unwrap_or_else(|error| LauncherMode::Unmanaged(error.to_string()));
        Self::unchecked(configured, mode)
    }

    pub fn unchecked(configured: bool, mode: LauncherMode) -> Self {
        let message = if configured {
            "No launcher update check has run in this session.".to_string()
        } else {
            format!(
                "No launcher update source is configured. Set {RELEASE_INDEX_ENV} to an HTTPS index or a local JSON file."
            )
        };
        Self {
            snapshot: LauncherReleaseSnapshot {
                running: false,
                state: LauncherReleaseRunState::Idle,
                message,
                downloaded: 0,
                total: None,
                installed_version: LAUNCHER_VERSION.to_string(),
                mode,
                releases: Vec::new(),
                selected_version: None,
                outcome: None,
                error: None,
                endpoint_configured: configured,
            },
            selected_version: None,
        }
    }

    pub fn apply_snapshot(&mut self, snapshot: &LauncherReleaseSnapshot) {
        self.snapshot = snapshot.clone();
        // A completed install or rollback names the image that is now active. Other snapshots
        // leave the player's selection alone while it is still in the fetched list; the backend
        // can carry a selection from a previous operation into the next one.
        if let Some(outcome) = &snapshot.outcome {
            self.selected_version = Some(outcome.version.clone());
            return;
        }
        let selection_listed = self.selected_version.as_deref().is_some_and(|version| {
            snapshot
                .releases
                .iter()
                .any(|release| release.version == version)
        });
        if !selection_listed {
            self.selected_version = snapshot
                .selected_release()
                .map(|release| release.version.clone());
        }
    }

    pub fn select(&mut self, version: &str) -> bool {
        if !self
            .snapshot
            .releases
            .iter()
            .any(|release| release.version == version)
        {
            return false;
        }
        self.selected_version = Some(version.to_string());
        self.snapshot.error = None;
        true
    }

    pub fn selected_version(&self) -> Option<&str> {
        self.selected_version.as_deref()
    }

    pub fn selected_release(&self) -> Option<&LauncherRelease> {
        self.selected_version.as_deref().and_then(|version| {
            self.snapshot
                .releases
                .iter()
                .find(|release| release.version == version)
        })
    }

    /// The release the Overview notification refers to. A checked list always selects the newest
    /// available release, so this is normally the same release the Updates page shows.
    pub fn available_release(&self) -> Option<&LauncherRelease> {
        self.snapshot
            .available_version()
            .and_then(|version| {
                self.snapshot
                    .releases
                    .iter()
                    .find(|release| release.version == version)
            })
            .or_else(|| self.snapshot.latest())
    }

    /// The verified official AppImage URL, when discovery produced one.
    pub fn download_url(&self) -> Option<&str> {
        self.available_release()
            .map(|release| release.appimage.url.as_str())
    }

    pub fn installed_version(&self) -> &str {
        &self.snapshot.installed_version
    }

    pub fn available_label(&self) -> &str {
        if self.snapshot.releases.is_empty() {
            return "not checked";
        }
        self.snapshot.available_version().unwrap_or("none")
    }

    pub fn progress_label(&self) -> String {
        match (self.snapshot.total, self.snapshot.state) {
            (Some(total), LauncherReleaseRunState::Downloading) => {
                format!("{} / {} bytes", self.snapshot.downloaded, total)
            }
            (_, state) => state.as_str().to_string(),
        }
    }

    pub fn manual_instructions(&self) -> Option<&str> {
        self.snapshot.mode.manual_instructions()
    }

    pub fn can_check(&self, busy: bool) -> bool {
        self.snapshot.endpoint_configured && !busy
    }

    pub fn mutation_reason(&self, busy: bool, game_running: bool) -> Option<String> {
        if busy {
            return Some("a launcher update is already running".into());
        }
        if !self.snapshot.endpoint_configured {
            return Some(format!(
                "No launcher update source is configured. Set {RELEASE_INDEX_ENV} to an HTTPS index or a local JSON file."
            ));
        }
        if let Some(reason) = self.snapshot.mode.manual_instructions() {
            return Some(reason.to_string());
        }
        if game_running {
            return Some(
                "the game is running; stop it before updating or rolling back the launcher".into(),
            );
        }
        None
    }

    pub fn can_install(&self, busy: bool, game_running: bool) -> bool {
        self.mutation_reason(busy, game_running).is_none()
            && self.selected_release().is_some()
            && self.selected_version.as_deref() != Some(self.snapshot.installed_version.as_str())
    }

    pub fn can_rollback(&self, busy: bool, game_running: bool) -> bool {
        self.mutation_reason(busy, game_running).is_none()
    }
}

// ---------------------------------------------------------------------------------------------
// Mods page
// ---------------------------------------------------------------------------------------------

/// Reason shown when a mod mutation is requested without an explicitly chosen install root.
pub const MODS_CONSENT_REASON: &str =
    "Mod changes need an explicitly chosen install root (XC2_INSTALL_ROOT or a folder picker).";

/// Read-only snapshot plus the last import/refresh diagnostics. Mutations are performed by
/// `launcher-core::mods::ModsManager`; this struct only keeps the resulting view.
#[derive(Clone, Debug, Default)]
pub struct ModsPage {
    pub snapshot: ModsSnapshot,
    pub log: Option<ModLogView>,
    pub error: Option<String>,
    pub notice: Option<String>,
    /// Folder awaiting a second Delete press; a single press never deletes.
    pub pending_delete: Option<String>,
}

impl ModsPage {
    /// Read-only scan using the same shared layout and selected title as the rest of the shell.
    pub fn from_layout(layout: &StorageLayout, game: GameKind) -> Self {
        let manager = ModsManager::from_layout(layout, game);
        Self {
            snapshot: manager.snapshot(),
            log: None,
            error: None,
            notice: None,
            pending_delete: None,
        }
    }

    pub fn total(&self) -> usize {
        self.snapshot.mods.len()
    }

    pub fn summary(&self) -> String {
        format!(
            "{} mod(s): {} enabled, {} disabled, {} conflict group(s), {} pending rebuild",
            self.total(),
            self.snapshot.enabled_count(),
            self.snapshot.disabled_count(),
            self.snapshot.conflict_count(),
            self.snapshot.pending_count()
        )
    }

    pub fn has_snapshot(&self) -> bool {
        !self.snapshot.mods_dir.as_os_str().is_empty()
    }
}

/// Texture-pack state for the Mods page. The folder is resolved at construction without reading
/// it; a scan only happens on an explicit rescan or when the Mods page is opened for Xenoblade 2
/// while texture replacement is enabled.
#[derive(Clone, Debug, Default)]
pub struct TexturePacksPage {
    pub loaded: bool,
    pub enabled: bool,
    pub dir: PathBuf,
    pub snapshot: Option<TexturePackSnapshot>,
    pub error: Option<String>,
    pub notice: Option<String>,
}

impl TexturePacksPage {
    /// Compute the resolved folder path without touching the filesystem.
    pub fn idle(install_root: &Path, configured_dir: &str, enabled: bool) -> Self {
        let paths = TexturePackPaths::for_install_root(install_root, configured_dir);
        Self {
            loaded: false,
            enabled,
            dir: paths.root,
            snapshot: None,
            error: None,
            notice: None,
        }
    }

    /// Scan the folder now. This is the only path that reads the texture tree.
    pub fn refresh(&mut self, install_root: &Path, configured_dir: &str, enabled: bool) -> String {
        self.enabled = enabled;
        let manager = TexturePacksManager::from_install_root(install_root, configured_dir);
        self.dir = manager.paths().root.clone();
        let snapshot = manager.snapshot();
        if let Some(error) = snapshot.order_error.clone() {
            self.error = Some(error);
        } else if let Some(error) = snapshot.errors.first().cloned() {
            self.error = Some(error);
        } else {
            self.error = None;
        }
        let summary = texture_packs_summary(&snapshot);
        self.snapshot = Some(snapshot);
        self.loaded = true;
        self.notice = Some(summary.clone());
        summary
    }

    pub fn pack(&self, folder: &str) -> Option<&TexturePack> {
        self.snapshot.as_ref()?.pack(folder)
    }

    pub fn summary(&self) -> String {
        match &self.snapshot {
            Some(snapshot) => texture_packs_summary(snapshot),
            None => "Texture packs have not been scanned yet.".into(),
        }
    }
}

pub fn texture_packs_summary(snapshot: &TexturePackSnapshot) -> String {
    format!(
        "{} pack(s): {} enabled, {} disabled, {} conflict(s), {} root loose file(s), {} DDS / {} PNG / {} unique hash(es), {} bytes",
        snapshot.packs.len(),
        snapshot.enabled_count(),
        snapshot.disabled_count(),
        snapshot.conflict_count(),
        snapshot.root_loose.len(),
        snapshot.active_dds_count,
        snapshot.active_png_count,
        snapshot.active_unique_hashes,
        snapshot.active_bytes
    )
}

// ---------------------------------------------------------------------------------------------
// Voice Subtitles page
// ---------------------------------------------------------------------------------------------

/// Base labels upstream always offers, even when no pack file exists yet.
pub const VOICE_BASE_LANGUAGES: [&str; 4] = ["zh_hans", "zh_hant", "en", "ja"];

/// Read-only status plus the last import/refresh diagnostics. Mutations are performed by
/// `launcher-core::voice::VoiceManager`; the page only keeps the resulting snapshot and the
/// pending confirmations.
#[derive(Clone, Debug)]
pub struct VoicePage {
    pub status: VoiceStatus,
    pub error: Option<String>,
    pub notice: Option<String>,
    /// Stem awaiting a second Delete press; a single press never deletes.
    pub pending_delete: Option<String>,
    /// Import path awaiting an explicit replace confirmation.
    pub pending_import: Option<PathBuf>,
    /// Official standalone download awaiting an explicit replace confirmation.
    pub pending_download: bool,
}

impl VoicePage {
    pub fn load(install_root: &Path) -> Self {
        let layout = StorageLayout::proton_package(install_root, install_root.join("prefix"));
        Self::from_layout(&layout)
    }

    pub fn from_layout(layout: &StorageLayout) -> Self {
        let status = VoiceManager::from_layout(layout).status();
        Self {
            status,
            error: None,
            notice: None,
            pending_delete: None,
            pending_import: None,
            pending_download: false,
        }
    }

    pub fn total(&self) -> usize {
        self.status.installed_count()
    }

    pub fn summary(&self) -> String {
        self.status.summary()
    }

    /// Base labels followed by every installed stem, deduplicated case-insensitively. The active
    /// language is always included so a manually edited nxrt.ini is not silently shown as blank.
    pub fn language_options(&self) -> Vec<String> {
        let mut options: Vec<String> = VOICE_BASE_LANGUAGES
            .iter()
            .map(|code| (*code).to_string())
            .collect();
        let mut append = |code: &str| {
            if !code.is_empty()
                && !options
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(code))
            {
                options.push(code.to_string());
            }
        };
        for pack in &self.status.packs {
            append(&pack.stem);
        }
        append(&self.status.active_language);
        options
    }

    pub fn active_label(&self) -> String {
        self.status
            .active_pack()
            .map(|pack| pack.label().to_string())
            .unwrap_or_else(|| self.status.active_language.clone())
    }
}
