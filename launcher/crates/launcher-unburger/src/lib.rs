// SPDX-License-Identifier: GPL-3.0-or-later
//! First-class UNBURGER provider for the Xenoblade launcher.
//!
//! UNBURGER is part of the initial Setup flow, not a later manual step, and stays manageable
//! from the normal Mods page afterwards. This crate owns the parts that are specific to that mod:
//!
//! * [`profile`]: the real release/asset naming convention and the strict Switch 2 selection
//!   rule. A Switch 1 archive is never a fallback, and an ambiguous result aborts.
//! * [`archive`]: read-only inspection and transactional extraction of the official archive,
//!   preserving `romfs/ub` and `exefs/<build-id>.ips` exactly.
//! * [`ips`]: early read-only IPS framing and Build ID validation. The *application* stays in
//!   upstream `tools/mods/exefs_patch.py`; see [`patch`].
//! * [`patch`]: the bridge to that upstream script and to `build/exefs-patched/m3_state.json`.
//! * [`mods_ini`]: edits to the existing `[mods]` and `[system] language` keys only.
//! * [`manifest`]: the provider's facts under one `unburger` key of the upstream
//!   `build/install-manifest.json`, with build state still owned by upstream.
//! * [`manager`]: the provider itself: selection, transactional install, enable/disable,
//!   update/rollback/reinstall/uninstall, compatibility and conflict checks, ChangePlan.
//!
//! The crate does not own the GUI, the setup engine or process launching. Its only network
//! traffic is to the official GitHub repository, and its only executables are the upstream
//! Python tools that the launcher already ships.

pub mod archive;
pub mod http;
pub mod ips;
pub mod manager;
pub mod manifest;
pub mod mods_ini;
pub mod patch;
pub mod profile;
pub mod session;
pub mod update;
pub mod xb1;
pub mod xb3;
pub mod xb3_nso;
pub mod xcx;

pub use manager::{
    select_link_policy, ChangePlan, ChangeRequest, CompatibilityView, Conflict, ConflictKind,
    InstallOutcome, LinkPolicy, ReleaseChoiceView, SelectedPackage, TranslationChoice,
    TranslationUiModel, UnburgerPaths, UnburgerProvider, ValidationReport, VoiceChoiceView,
};
pub use manifest::{CompileState, InstalledUnburger, UnburgerManifest};
pub use mods_ini::LanguageRestore;
pub use profile::{
    classify_asset, classify_repository_asset, select_compatible_release, AssetKind,
    CandidateProbe, CompatibilityContext, Edition, GithubAsset, GithubRelease, ProbeResult,
    RepositoryAssetStems, SelectedRelease, SelectionError, AUTHOR, MOD_DIR_NAME, REPO, REPO_URL,
    REQUIRED_LANGUAGE, TARGET_BUILD_ID_16, TARGET_BUILD_ID_40, TARGET_GAME_VERSION,
    VOICE_PACK_CODE,
};
pub use session::{
    UnburgerConsent, UnburgerInstallSession, UnburgerInstallSnapshot, UnburgerInstallSummary,
    UnburgerRunState, UnburgerUpdateSession, UpdateRequest, UpdateTarget,
};
pub use update::{
    compare_versions, plan_maintenance, ContentDiff, InstalledUpdateFacts, IpsIdentity,
    MaintenanceNeeds, UpdateAvailability, UpdateCheck, UpdatePlan, UpdatePolicy, UpdateTitle,
};
pub use xb1::{
    classify_asset as classify_xb1_asset, default_manifest as xb1_default_manifest,
    inspect_archive as inspect_xb1_archive, install_archive as install_xb1_archive,
    is_switch2_translation as is_xb1_switch2_translation, read_manifest as read_xb1_manifest,
    select_compatible_release as select_xb1_release, set_enabled as set_xb1_enabled,
    uninstall as uninstall_xb1, validate as validate_xb1, write_manifest as write_xb1_manifest,
    xb1_build_id_matches, Xb1CandidateProbe, Xb1InstallOutcome, Xb1Paths, Xb1Provider,
    Xb1SelectedPackage, Xb1SelectedRelease, Xb1SelectionError, Xb1TranslationChoice,
    Xb1ValidatedPackage, Xb1ValidationReport, MOD_DIR_NAME as XB1_MOD_DIR_NAME,
    RELEASES_API as XB1_RELEASES_API, RELEASE_020_ASSET, RELEASE_020_BDAT_FILES, RELEASE_020_BYTES,
    RELEASE_020_SHA256, RELEASE_020_TAG, RELEASE_020_VERSION, REPO as XB1_REPO,
    REPO_URL as XB1_REPO_URL, REQUIRED_LANGUAGE as XB1_REQUIRED_LANGUAGE,
    TARGET_BUILD_ID_40 as XB1_TARGET_BUILD_ID_40, TARGET_GAME_VERSION as XB1_TARGET_GAME_VERSION,
};
pub use xb3::{
    classify_asset as classify_xb3_asset, inspect_archive as inspect_xb3_archive,
    read_manifest as read_xb3_manifest, select_compatible_release as select_xb3_release,
    write_manifest as write_xb3_manifest, Xb3CandidateProbe, Xb3CompatibilityContext,
    Xb3InstallOutcome, Xb3Installed, Xb3Language, Xb3Manifest, Xb3PackageStructure, Xb3Paths,
    Xb3Provider, Xb3SelectedPackage, Xb3SelectedRelease, Xb3SelectionError, Xb3TranslationChoice,
    Xb3ValidatedPackage, MOD_DIR_NAME as XB3_MOD_DIR_NAME, RELEASE_050_ASSET,
    RELEASE_050_BDAT_FILES, RELEASE_050_SHA256, RELEASE_050_TAG, REPO as XB3_REPO,
    REPO_URL as XB3_REPO_URL, REQUIRED_LANGUAGE as XB3_REQUIRED_LANGUAGE,
    TARGET_BUILD_ID_40 as XB3_TARGET_BUILD_ID_40, TARGET_GAME_VERSION as XB3_TARGET_GAME_VERSION,
};
pub use xcx::{
    classify_asset as classify_xcx_asset, default_manifest as xcx_default_manifest,
    inspect_archive as inspect_xcx_archive, install_archive as install_xcx_archive,
    read_manifest as read_xcx_manifest, select_compatible_release as select_xcx_release,
    set_enabled as set_xcx_enabled, uninstall as uninstall_xcx, validate as validate_xcx,
    write_manifest as write_xcx_manifest, xcx_build_id_matches, XcxCandidateProbe,
    XcxInstallOutcome, XcxPaths, XcxProvider, XcxSelectedPackage, XcxSelectedRelease,
    XcxSelectionError, XcxTranslationChoice, XcxValidatedPackage, XcxValidationReport,
    MOD_DIR_NAME as XCX_MOD_DIR_NAME, RELEASE_050_ASSET as XCX_RELEASE_050_ASSET,
    RELEASE_050_BDAT_FILES as XCX_RELEASE_050_BDAT_FILES,
    RELEASE_050_BYTES as XCX_RELEASE_050_BYTES, RELEASE_050_SHA256 as XCX_RELEASE_050_SHA256,
    RELEASE_050_TAG as XCX_RELEASE_050_TAG, RELEASE_050_VERSION as XCX_RELEASE_050_VERSION,
    REPO as XCX_REPO, REPO_URL as XCX_REPO_URL, REQUIRED_LANGUAGE as XCX_REQUIRED_LANGUAGE,
    TARGET_BUILD_ID_40 as XCX_TARGET_BUILD_ID_40, TARGET_GAME_VERSION as XCX_TARGET_GAME_VERSION,
};
