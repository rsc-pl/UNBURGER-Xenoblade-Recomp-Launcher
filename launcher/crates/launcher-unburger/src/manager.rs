// SPDX-License-Identifier: GPL-3.0-or-later
//! UNBURGER provider: strict release selection, transactional import, patch planning and the
//! mod-page lifecycle.
//!
//! The provider owns *download/install/mod state*. It does not own the GUI, the setup engine or
//! the IPS implementation. The setup orchestrator runs `ingest`, then [`UnburgerProvider::prepare_before_lift`],
//! then `lift`; the upstream `exefs_patch.py` remains the applier.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use launcher_core::setup::{pipeline_steps, SetupMode, SetupStepSpec};

use crate::archive::{extract_voice_pack, file_sha256, inspect_archive, ValidatedPackage};
use crate::http::{HttpClient, UreqHttp};
use crate::ips::{matching_module, read_nso_build_id};
use crate::manifest::{
    write_unburger, CompileState, ExefsRecord, InstalledUnburger, IpsRecord, LanguageRecord,
    LinkState, VoiceRecord,
};
use crate::mods_ini::{self, LanguageRestore};
use crate::patch::{self, CommandRunner, PatchState, SystemRunner};
use crate::profile::{
    select_compatible_release, CandidateProbe, CompatibilityContext, GithubAsset, GithubRelease,
    ProbeResult, SelectionError, AUTHOR, MOD_DIR_NAME, RELEASES_API, REPO, REPO_URL,
    REQUIRED_LANGUAGE, TARGET_GAME_VERSION, VOICE_PACK_CODE,
};
use crate::update::{
    self, ContentDiff, InstalledUpdateFacts, UpdateCheck, UpdatePolicy, UpdateTitle,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnburgerPaths {
    pub install_root: PathBuf,
    pub payload_root: PathBuf,
    pub mods: PathBuf,
    pub mod_dir: PathBuf,
    pub exefs: PathBuf,
    pub patched_exefs: PathBuf,
    pub ini: PathBuf,
    pub manifest: PathBuf,
    pub work: PathBuf,
    pub archives: PathBuf,
    pub staging: PathBuf,
    pub voice_subtitles: PathBuf,
}

impl UnburgerPaths {
    pub fn new(install_root: impl Into<PathBuf>, payload_root: impl Into<PathBuf>) -> Self {
        let root: PathBuf = install_root.into();
        let work = root.join("work").join("unburger");
        Self {
            mods: root.join("mods"),
            mod_dir: root.join("mods").join(MOD_DIR_NAME),
            exefs: root.join("exefs"),
            patched_exefs: root.join("build").join("exefs-patched"),
            ini: root.join("nxrt.ini"),
            manifest: root.join("build").join("install-manifest.json"),
            archives: work.join("archives"),
            staging: work.join("staging"),
            work,
            voice_subtitles: root.join("voice_subtitles"),
            payload_root: payload_root.into(),
            install_root: root,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranslationChoice {
    /// Keep the original Japanese script.
    Original,
    /// Newest release with a uniquely compatible Switch 2 archive; older releases are searched.
    LatestCompatible,
    /// Newest compatible official release with fresh metadata and a fresh archive download. The
    /// action may reinstall the same version when its asset was replaced.
    ForceLatest,
    /// A specific release tag, still requiring a compatible Switch 2 archive.
    Release(String),
    /// A player-provided official archive. It is validated, never executed.
    LocalArchive(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedPackage {
    pub path: PathBuf,
    pub release: Option<GithubRelease>,
    pub asset: Option<GithubAsset>,
    pub validated: ValidatedPackage,
    pub source: String,
    pub skipped_newer: bool,
    /// How the installation should follow the repository after this package is applied.
    pub update_policy: UpdatePolicy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallOutcome {
    pub installed: InstalledUnburger,
    pub changed_modules: Vec<String>,
    pub patch_state: PatchState,
    pub language_restore: LanguageRestore,
    /// Non-fatal information from an incremental update, such as a voice-subtitle refresh that
    /// was unavailable while the translation itself was applied.
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationReport {
    pub ok: bool,
    pub issues: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConflictKind {
    ExePatchBuildId,
    RomfsPath,
    Language,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    pub other_mod: String,
    pub kind: ConflictKind,
    pub detail: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkPolicy {
    /// The default on Linux: native Linux Zig, still targeting the Windows PE.
    NativeLinuxZig,
    /// Only ever chosen by an explicit user opt-in, never as a silent fallback.
    WindowsZigUnderProtonExplicit,
}

pub fn select_link_policy(
    host_is_linux: bool,
    native_zig_available: bool,
    explicit_windows_under_proton: bool,
) -> Result<LinkPolicy, String> {
    if host_is_linux && native_zig_available {
        return Ok(LinkPolicy::NativeLinuxZig);
    }
    if explicit_windows_under_proton {
        return Ok(LinkPolicy::WindowsZigUnderProtonExplicit);
    }
    Err("native Linux Zig is not available; install a native Linux Zig or explicitly opt in to the Windows Zig path under Proton. Silent fallback is disabled.".into())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChangeRequest {
    Install {
        package: SelectedPackage,
        enable: bool,
    },
    Update {
        package: SelectedPackage,
        enable: bool,
    },
    Enable,
    Disable,
    Uninstall,
    Rollback,
    Reinstall,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangePlan {
    pub request: String,
    pub translation_only: bool,
    pub requires_relift: bool,
    pub requires_relink: bool,
    pub affected_modules: Vec<String>,
    pub stale_artifacts: Vec<PathBuf>,
    pub language: LanguageRestore,
    pub link: LinkPolicy,
    pub steps: Vec<String>,
    pub warnings: Vec<String>,
}

/// The inspected difference between the installed payload and a selected update. This is produced
/// before any write, so the UI can show that a recompile is needed only after the package content
/// was actually compared.
pub use crate::update::UpdatePlan;

pub struct UnburgerProvider {
    paths: UnburgerPaths,
    http: Box<dyn HttpClient>,
    runner: Box<dyn CommandRunner>,
    python: PathBuf,
    host_is_linux: bool,
    /// Set by the setup layer after its doctor/capability check. The provider never probes a
    /// toolchain and never falls back to Windows Zig under Proton on its own.
    native_zig_available: bool,
}

impl UnburgerProvider {
    pub fn new(paths: UnburgerPaths, python: impl Into<PathBuf>) -> Self {
        Self {
            paths,
            http: Box::new(UreqHttp),
            runner: Box::new(SystemRunner),
            python: python.into(),
            host_is_linux: cfg!(target_os = "linux"),
            native_zig_available: false,
        }
    }

    pub fn with_io(
        paths: UnburgerPaths,
        python: impl Into<PathBuf>,
        http: Box<dyn HttpClient>,
        runner: Box<dyn CommandRunner>,
        host_is_linux: bool,
    ) -> Self {
        Self {
            paths,
            http,
            runner,
            python: python.into(),
            host_is_linux,
            native_zig_available: false,
        }
    }

    /// Record the real capability the Setup doctor observed. Planning refuses a silent Proton
    /// fallback while this is false; it does not guess.
    pub fn set_native_zig_available(&mut self, available: bool) {
        self.native_zig_available = available;
    }

    pub fn paths(&self) -> &UnburgerPaths {
        &self.paths
    }

    pub fn fetch_releases(&self) -> Result<Vec<GithubRelease>, String> {
        let text = self.http.get_text(RELEASES_API)?;
        serde_json::from_str(&text)
            .map_err(|e| format!("GitHub releases JSON could not be parsed: {e}"))
    }

    /// Select and download a package according to [`TranslationChoice`]. The release selector
    /// never considers Switch 1 assets, searches older releases when the newest Switch 2 archive
    /// is incompatible, and aborts if no unique compatible archive exists.
    pub fn select(
        &self,
        choice: &TranslationChoice,
        ctx: &CompatibilityContext,
    ) -> Result<SelectedPackage, String> {
        let update_policy = match choice {
            TranslationChoice::Original => UpdatePolicy::Unknown,
            TranslationChoice::LatestCompatible | TranslationChoice::ForceLatest => {
                UpdatePolicy::LatestCompatible
            }
            TranslationChoice::Release(tag) => UpdatePolicy::Pinned(tag.clone()),
            TranslationChoice::LocalArchive(_) => UpdatePolicy::LocalArchive,
        };
        match choice {
            TranslationChoice::Original => {
                Err("the original translation has no UNBURGER package to select".into())
            }
            TranslationChoice::LocalArchive(path) => {
                let p =
                    inspect_archive(path, Some(&ctx.main_build_id)).map_err(|e| e.to_string())?;
                if !p.compatible() {
                    return Err(format!(
                        "local archive is not a compatible Switch 2 UNBURGER package: {}",
                        p.reason.unwrap_or_else(|| "unknown reason".into())
                    ));
                }
                Ok(SelectedPackage {
                    path: path.clone(),
                    release: None,
                    asset: None,
                    validated: p,
                    source: "local-archive".into(),
                    skipped_newer: false,
                    update_policy: update_policy.clone(),
                })
            }
            TranslationChoice::LatestCompatible
            | TranslationChoice::ForceLatest
            | TranslationChoice::Release(_) => {
                let fresh = matches!(choice, TranslationChoice::ForceLatest);
                let mut releases = self.fetch_releases()?;
                if let TranslationChoice::Release(tag) = choice {
                    releases.retain(|r| r.tag_name == *tag);
                    if releases.is_empty() {
                        return Err(format!("UNBURGER release {tag} was not found"));
                    }
                }
                fs::create_dir_all(self.paths.archives.clone()).map_err(|e| e.to_string())?;
                let dir = self.paths.work.join("downloads");
                fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let mut probe = DownloadProbe {
                    http: self.http.as_ref(),
                    dir: &dir,
                    ctx,
                    fresh,
                    downloaded: std::cell::RefCell::new(BTreeMap::new()),
                };
                let selected = select_compatible_release(&releases, &mut probe)
                    .map_err(|e: SelectionError| e.to_string())?;
                let path = probe
                    .downloaded_path(&selected.release.tag_name, &selected.asset.name)
                    .ok_or_else(|| "the selected archive was not downloaded".to_string())?;
                let validated =
                    inspect_archive(&path, Some(&ctx.main_build_id)).map_err(|e| e.to_string())?;
                if !validated.compatible() {
                    return Err(format!(
                        "selected archive failed validation: {}",
                        validated.reason.unwrap_or_else(|| "unknown".into())
                    ));
                }
                Ok(SelectedPackage {
                    path,
                    release: Some(selected.release),
                    asset: Some(selected.asset),
                    validated,
                    source: "github-release".into(),
                    skipped_newer: selected.skipped_newer,
                    update_policy: update_policy.clone(),
                })
            }
        }
    }

    pub fn install(
        &self,
        package: &SelectedPackage,
        enable: bool,
    ) -> Result<InstallOutcome, String> {
        let context = self.install_context()?;
        self.validate_package_for_install(package, &context)?;
        // Cache the exact validated bytes before changing any player state, so rollback is
        // possible even if a later step fails.
        self.cache_archive(&package.path)?;
        let old_manifest = crate::manifest::read_unburger(&self.paths.manifest);
        let old_state = patch::read_state_file(&self.paths.install_root).unwrap_or_default();
        let previous_language = mods_ini::read_language(&self.paths.ini);
        let old_ini = fs::read(&self.paths.ini).ok();

        let stamp = unique_stamp();
        let stage_root = self.paths.staging.join(format!("install-{stamp}"));
        let stage_mod = stage_root.join(MOD_DIR_NAME);
        if stage_root.exists() {
            fs::remove_dir_all(&stage_root).map_err(|e| e.to_string())?;
        }
        crate::archive::extract_archive(&package.path, &stage_mod).map_err(|e| e.to_string())?;

        let backup = self.paths.work.join(format!("backup-{stamp}"));
        let had_mod = self.paths.mod_dir.exists();
        if had_mod {
            fs::create_dir_all(backup.parent().unwrap()).map_err(|e| e.to_string())?;
            fs::rename(&self.paths.mod_dir, &backup).map_err(|e| e.to_string())?;
        }

        let commit = (|| -> Result<(), String> {
            fs::create_dir_all(&self.paths.mods).map_err(|e| e.to_string())?;
            fs::rename(&stage_mod, &self.paths.mod_dir).map_err(|e| e.to_string())?;
            if enable {
                mods_ini::set_enabled(&self.paths.ini, MOD_DIR_NAME, true)?;
            } else {
                mods_ini::set_enabled(&self.paths.ini, MOD_DIR_NAME, false)?;
            }
            Ok(())
        })();

        if let Err(err) = commit {
            self.restore_after_failure(&backup, had_mod, old_ini.as_deref());
            let _ = fs::remove_dir_all(&stage_root);
            return Err(err);
        }

        // Updating/reinstalling while enabled must not overwrite the player's original language
        // with the UNBURGER slot. Only the first enabling install records a new "previous".
        let recorded_previous = if old_manifest.language.changed_by_unburger {
            old_manifest.language.previous.clone()
        } else {
            previous_language.clone()
        };
        let language_restore = if enable {
            mods_ini::set_language(&self.paths.ini, REQUIRED_LANGUAGE)?;
            LanguageRestore::Restore(recorded_previous.clone().unwrap_or_else(|| "auto".into()))
        } else {
            LanguageRestore::Keep
        };

        let patch_result = if enable {
            self.apply_patches(false)
        } else {
            Ok(PatchState::default())
        };

        let patch_state = match patch_result {
            Ok(s) => s,
            Err(err) => {
                self.restore_after_failure(&backup, had_mod, old_ini.as_deref());
                let _ = fs::remove_dir_all(&stage_root);
                return Err(format!("applying the UNBURGER IPS failed: {err}"));
            }
        };

        let changed_modules = patch_state.changed_modules(&old_state);
        let compile_state = if !enable || changed_modules.is_empty() {
            CompileState::NotRequired
        } else {
            CompileState::Pending
        };
        let link_state = if compile_state == CompileState::Pending {
            LinkState::Pending
        } else {
            LinkState::NotRequired
        };

        let installed = self.installed_record(
            package,
            &context,
            enable,
            changed_modules.clone(),
            compile_state,
            link_state,
        )?;

        let mut manifest = old_manifest.clone();
        manifest.installed = Some(installed.clone());
        manifest.previous = old_manifest.installed.clone();
        manifest.language = LanguageRecord {
            required: REQUIRED_LANGUAGE.into(),
            previous: recorded_previous,
            changed_by_unburger: enable || old_manifest.language.changed_by_unburger,
            current: mods_ini::read_language(&self.paths.ini),
        };
        write_unburger(&self.paths.manifest, &manifest)?;
        let _ = fs::remove_dir_all(&stage_root);
        if had_mod {
            let _ = fs::remove_dir_all(&backup);
        }

        Ok(InstallOutcome {
            installed,
            changed_modules,
            patch_state,
            language_restore,
            warnings: Vec::new(),
        })
    }

    /// Run the upstream patcher now, before lift. This is the explicit IPS-before-lift step.
    pub fn prepare_before_lift(&self) -> Result<PatchState, String> {
        self.apply_patches(false)
    }

    /// Update an installed translation by comparing the actual payload. A version string alone
    /// never invalidates a build: when the effective IPS patch set is unchanged, only the RomFS
    /// payload is replaced and the patched ExeFS, lift, link and shader artifacts stay valid.
    /// A changed effective patch set uses the full transactional install path and reports the
    /// affected modules. An update never changes the enabled state; a disabled mod stays disabled.
    /// `force` marks a Force Update: it refreshes the payload and sets the policy to follow the
    /// latest compatible release, while maintenance still comes only from the content difference.
    pub fn update(
        &self,
        package: &SelectedPackage,
        enable: bool,
        force: bool,
    ) -> Result<InstallOutcome, String> {
        let context = self.install_context()?;
        self.validate_package_for_install(package, &context)?;
        let manifest = crate::manifest::read_unburger(&self.paths.manifest);
        let Some(installed) = manifest.installed.clone() else {
            return self.install(package, enable);
        };
        let effective_enable = installed.enabled;
        let (stage_root, stage_mod, mut diff) = self.stage_update(package)?;
        let affected_modules = if diff.exefs_changed {
            match self.target_modules(package) {
                Ok(modules) => modules,
                Err(error) => {
                    let _ = fs::remove_dir_all(&stage_root);
                    return Err(error);
                }
            }
        } else {
            Vec::new()
        };
        diff.affected_modules = affected_modules.clone();

        if diff.exefs_changed {
            let _ = fs::remove_dir_all(&stage_root);
            let mut updated = package.clone();
            // Follow the installed policy unless this is an explicit Force Update. In that case
            // the freshly applied official release becomes the new latest-compatible baseline.
            updated.update_policy = if force {
                UpdatePolicy::LatestCompatible
            } else {
                installed.effective_update_policy()
            };
            let mut outcome = self.install(&updated, effective_enable)?;
            let mut warnings = std::mem::take(&mut outcome.warnings);
            if let Some(tag) = updated
                .release
                .as_ref()
                .map(|release| release.tag_name.clone())
            {
                self.refresh_voice_pack(Some(&tag), &mut warnings, force);
            }
            outcome.warnings = warnings;
            return Ok(outcome);
        }

        let mut manifest = manifest;
        let payload_changed = diff.has_payload_change();
        let backup = self.paths.work.join(format!("backup-{}", unique_stamp()));
        let had_mod = self.paths.mod_dir.exists();
        if payload_changed {
            if had_mod {
                fs::create_dir_all(&self.paths.mods).map_err(|error| error.to_string())?;
                fs::rename(&self.paths.mod_dir, &backup).map_err(|error| error.to_string())?;
            }
            if let Err(error) = fs::rename(&stage_mod, &self.paths.mod_dir) {
                if had_mod {
                    let _ = fs::rename(&backup, &self.paths.mod_dir);
                }
                let _ = fs::remove_dir_all(&stage_root);
                return Err(error.to_string());
            }
        }

        let committed = (|| -> Result<InstalledUnburger, String> {
            let mut updated = installed.clone();
            updated.version = package
                .release
                .as_ref()
                .map(|release| release.tag_name.clone())
                .unwrap_or_else(|| installed.version.clone());
            updated.release_tag = updated.version.clone();
            updated.asset_name = package
                .asset
                .as_ref()
                .map(|asset| asset.name.clone())
                .unwrap_or_else(|| {
                    package
                        .path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default()
                });
            updated.asset_url = package
                .asset
                .as_ref()
                .map(|asset| asset.browser_download_url.clone())
                .unwrap_or_else(|| package.path.to_string_lossy().into_owned());
            updated.source = package.source.clone();
            updated.archive_sha256 = package.validated.archive_sha256.clone();
            updated.archive_bytes = package.validated.archive_bytes;
            updated.payload_sha256 = tree_sha256(&self.paths.mod_dir)?;
            updated.romfs_sha256 = tree_sha256(&self.paths.mod_dir.join("romfs"))?;
            updated.ips = package
                .validated
                .structure
                .ips
                .iter()
                .map(|ips| IpsRecord {
                    file_name: ips.file_name.clone(),
                    build_id: ips.info.build_id.clone(),
                    sha256: ips.info.sha256.clone(),
                    records: ips.info.records,
                    bytes: ips.info.bytes,
                })
                .collect();
            updated.enabled = effective_enable;
            updated.compile_state = CompileState::NotRequired;
            updated.link_state = LinkState::NotRequired;
            updated.installed_at = timestamp();
            updated.update_policy = if force {
                UpdatePolicy::LatestCompatible
            } else {
                installed.effective_update_policy()
            };

            manifest.previous = Some(installed.clone());
            manifest.installed = Some(updated.clone());
            manifest.language.current = mods_ini::read_language(&self.paths.ini);
            self.cache_archive(&package.path)?;
            write_unburger(&self.paths.manifest, &manifest)?;
            Ok(updated)
        })();

        let updated = match committed {
            Ok(updated) => updated,
            Err(error) => {
                if payload_changed {
                    let _ = fs::remove_dir_all(&self.paths.mod_dir);
                    if had_mod && backup.is_dir() {
                        let _ = fs::rename(&backup, &self.paths.mod_dir);
                    }
                }
                let _ = fs::remove_dir_all(&stage_root);
                return Err(error);
            }
        };
        if payload_changed && had_mod {
            let _ = fs::remove_dir_all(&backup);
        }
        let _ = fs::remove_dir_all(&stage_root);

        let mut warnings = Vec::new();
        if let Some(tag) = package
            .release
            .as_ref()
            .map(|release| release.tag_name.clone())
        {
            self.refresh_voice_pack(Some(&tag), &mut warnings, force);
        }
        Ok(InstallOutcome {
            installed: updated,
            changed_modules: Vec::new(),
            patch_state: patch::read_state_file(&self.paths.install_root).unwrap_or_default(),
            language_restore: LanguageRestore::Keep,
            warnings,
        })
    }

    /// Inspect a package without writing to the installation. The staged extraction is removed
    /// before returning; the caller sees only the content difference and its maintenance.
    pub fn plan_incremental_update(&self, package: &SelectedPackage) -> Result<UpdatePlan, String> {
        let (stage_root, _stage_mod, mut diff) = self.stage_update(package)?;
        let affected_modules = if diff.exefs_changed {
            match self.target_modules(package) {
                Ok(modules) => modules,
                Err(error) => {
                    let _ = fs::remove_dir_all(&stage_root);
                    return Err(error);
                }
            }
        } else {
            Vec::new()
        };
        diff.affected_modules = affected_modules.clone();
        let maintenance = update::plan_maintenance(&diff, false);
        let stale_artifacts = stale_artifacts(&self.paths.install_root, &affected_modules);
        let translation_only = !diff.exefs_changed;
        let _ = fs::remove_dir_all(&stage_root);
        Ok(UpdatePlan {
            diff,
            maintenance,
            affected_modules,
            stale_artifacts,
            translation_only,
        })
    }

    /// Check the repository for a newer release. The installed manifest supplies the policy and
    /// the current version; a metadata-only check never downloads a package.
    pub fn check_update(&self, manual: bool, now: u64) -> UpdateCheck {
        let manifest = crate::manifest::read_unburger(&self.paths.manifest);
        let installed = manifest
            .installed
            .as_ref()
            .map(|installed| InstalledUpdateFacts {
                title: UpdateTitle::Xc2,
                version: installed.version.clone(),
                release_tag: installed.release_tag.clone(),
                enabled: installed.enabled,
                source: installed.source.clone(),
            });
        let policy = manifest
            .installed
            .as_ref()
            .map(InstalledUnburger::effective_update_policy)
            .unwrap_or_default();
        // The release index is fetched lazily: a missing installation answers without a request
        // and a fresh automatic cache can answer for any policy. A pinned or local installation
        // still discovers a newer compatible release; its policy keeps it from being offered.
        update::check_from_fetch(
            &self.update_cache_path(),
            REPO,
            installed.as_ref(),
            &policy,
            manual,
            now,
            || self.fetch_releases(),
        )
    }

    fn update_cache_path(&self) -> PathBuf {
        self.paths.work.join("update-check-xc2.json")
    }

    /// Extract a package into a fresh staging tree and compare it with the installed mod folder.
    /// The caller owns the returned stage root and must remove it.
    fn stage_update(
        &self,
        package: &SelectedPackage,
    ) -> Result<(PathBuf, PathBuf, ContentDiff), String> {
        let stamp = unique_stamp();
        let stage_root = self.paths.staging.join(format!("update-{stamp}"));
        let stage_mod = stage_root.join(MOD_DIR_NAME);
        if stage_root.exists() {
            fs::remove_dir_all(&stage_root).map_err(|error| error.to_string())?;
        }
        crate::archive::extract_archive(&package.path, &stage_mod)
            .map_err(|error| error.to_string())?;
        let diff = update::diff_trees(&self.paths.mod_dir, &stage_mod)?;
        Ok((stage_root, stage_mod, diff))
    }

    /// Refresh the optional voice-subtitle JSON from the same release when a pack is installed.
    /// The player's voice language, the enable flag and both `nxrt.ini` keys are never changed.
    /// A failure keeps the old pack and records a warning instead of failing the translation
    /// update.
    fn refresh_voice_pack(&self, tag: Option<&str>, warnings: &mut Vec<String>, fresh: bool) {
        let Some(tag) = tag else {
            return;
        };
        let manifest = crate::manifest::read_unburger(&self.paths.manifest);
        let Some(mut voice) = manifest.voice.clone() else {
            return;
        };
        let result = (|| -> Result<VoiceRecord, String> {
            let releases = self.fetch_releases()?;
            let release = releases
                .into_iter()
                .find(|release| release.tag_name == tag)
                .ok_or_else(|| format!("release {tag} was not found in the catalog"))?;
            let asset = release
                .switch2_voice_assets()
                .into_iter()
                .next()
                .cloned()
                .ok_or_else(|| format!("release {tag} has no Switch 2 voice-subtitle asset"))?;
            let directory = self.paths.work.join("downloads");
            fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
            let destination = if fresh {
                directory.join(format!(
                    "force-{}-{}-{}",
                    unique_stamp(),
                    tag.replace('/', "_"),
                    asset.name
                ))
            } else {
                directory.join(format!("{}-{}", tag.replace('/', "_"), asset.name))
            };
            if fresh || !destination.is_file() {
                self.http
                    .download(&asset.browser_download_url, &destination)?;
            }
            let stage = self.paths.staging.join(format!("voice-{}", unique_stamp()));
            let files =
                extract_voice_pack(&destination, &stage).map_err(|error| error.to_string())?;
            let (name, json_sha256) = files
                .into_iter()
                .find(|(name, _)| name == &format!("{VOICE_PACK_CODE}.json"))
                .ok_or_else(|| {
                    format!("the archive does not contain voice_subtitles/{VOICE_PACK_CODE}.json")
                })?;
            let text = fs::read_to_string(stage.join(&name)).map_err(|error| error.to_string())?;
            let value: serde_json::Value =
                serde_json::from_str(&text).map_err(|error| error.to_string())?;
            if value
                .get("cues")
                .and_then(|cues| cues.as_object())
                .is_none_or(|cues| cues.is_empty())
            {
                return Err(format!("{name} has no non-empty cues object"));
            }
            fs::create_dir_all(&self.paths.voice_subtitles).map_err(|error| error.to_string())?;
            fs::copy(stage.join(&name), self.paths.voice_subtitles.join(&name))
                .map_err(|error| error.to_string())?;
            let _ = fs::remove_dir_all(&stage);
            voice.version = tag.to_string();
            voice.asset_name = asset.name;
            voice.asset_url = asset.browser_download_url;
            voice.archive_sha256 = file_sha256(&destination).map_err(|error| error.to_string())?;
            voice.json_sha256 = json_sha256;
            voice.installed_at = timestamp();
            Ok(voice)
        })();
        match result {
            Ok(record) => {
                let mut manifest = crate::manifest::read_unburger(&self.paths.manifest);
                manifest.voice = Some(record);
                if let Err(error) = write_unburger(&self.paths.manifest, &manifest) {
                    warnings.push(format!(
                        "the voice-subtitle pack was updated but its manifest record could not be written: {error}"
                    ));
                }
            }
            Err(error) => warnings.push(format!(
                "the installed voice-subtitle pack was kept; the update could not refresh it: {error}"
            )),
        }
    }

    pub fn enable(&self) -> Result<InstallOutcome, String> {
        let mut manifest = crate::manifest::read_unburger(&self.paths.manifest);
        let installed = manifest
            .installed
            .clone()
            .ok_or_else(|| "UNBURGER is not installed".to_string())?;
        let old_state = patch::read_state_file(&self.paths.install_root).unwrap_or_default();
        mods_ini::set_enabled(&self.paths.ini, MOD_DIR_NAME, true)?;
        let previous = mods_ini::read_language(&self.paths.ini);
        // If the player picked another language after UNBURGER set Japanese, that new choice
        // becomes the value a later disable/uninstall offers. If the slot is still Japanese,
        // keep the original pre-UNBURGER value.
        let prior = match previous.as_deref() {
            Some(REQUIRED_LANGUAGE) | None => {
                manifest.language.previous.clone().or(previous.clone())
            }
            Some(_) => previous.clone(),
        };
        mods_ini::set_language(&self.paths.ini, REQUIRED_LANGUAGE)?;
        let patch_state = self.apply_patches(false)?;
        let changed = patch_state.changed_modules(&old_state);
        let compile = if changed.is_empty() {
            CompileState::NotRequired
        } else {
            CompileState::Pending
        };
        let mut updated = installed.clone();
        updated.enabled = true;
        updated.compile_state = compile;
        updated.link_state = if compile == CompileState::Pending {
            LinkState::Pending
        } else {
            LinkState::NotRequired
        };
        updated.patched_exefs = Some(self.exefs_record()?);
        manifest.installed = Some(updated.clone());
        manifest.language = LanguageRecord {
            required: REQUIRED_LANGUAGE.into(),
            previous: prior,
            changed_by_unburger: true,
            current: mods_ini::read_language(&self.paths.ini),
        };
        write_unburger(&self.paths.manifest, &manifest)?;
        Ok(InstallOutcome {
            installed: updated,
            changed_modules: changed,
            patch_state,
            language_restore: LanguageRestore::Keep,
            warnings: Vec::new(),
        })
    }

    pub fn disable(&self) -> Result<InstallOutcome, String> {
        let mut manifest = crate::manifest::read_unburger(&self.paths.manifest);
        let installed = manifest
            .installed
            .clone()
            .ok_or_else(|| "UNBURGER is not installed".to_string())?;
        let old_state = patch::read_state_file(&self.paths.install_root).unwrap_or_default();
        mods_ini::set_enabled(&self.paths.ini, MOD_DIR_NAME, false)?;
        let patch_state = self.apply_patches(false)?;
        let changed = patch_state.changed_modules(&old_state);
        let current = mods_ini::read_language(&self.paths.ini);
        let decision = mods_ini::restore_decision(
            current.as_deref(),
            manifest.language.previous.as_deref(),
            manifest.language.changed_by_unburger,
        );
        let mut updated = installed.clone();
        updated.enabled = false;
        updated.compile_state = if changed.is_empty() {
            CompileState::NotRequired
        } else {
            CompileState::Pending
        };
        updated.link_state = if updated.compile_state == CompileState::Pending {
            LinkState::Pending
        } else {
            LinkState::NotRequired
        };
        updated.patched_exefs = Some(self.exefs_record()?);
        manifest.installed = Some(updated.clone());
        manifest.language.current = current;
        write_unburger(&self.paths.manifest, &manifest)?;
        Ok(InstallOutcome {
            installed: updated,
            changed_modules: changed,
            patch_state,
            language_restore: decision,
            warnings: Vec::new(),
        })
    }

    pub fn uninstall(&self, restore_language: bool) -> Result<LanguageRestore, String> {
        let mut manifest = crate::manifest::read_unburger(&self.paths.manifest);
        let installed = manifest.installed.clone();
        let old_state = patch::read_state_file(&self.paths.install_root).unwrap_or_default();
        mods_ini::set_enabled(&self.paths.ini, MOD_DIR_NAME, false)?;
        mods_ini::remove_mod(&self.paths.ini, MOD_DIR_NAME)?;
        if self.paths.mod_dir.exists() {
            fs::remove_dir_all(&self.paths.mod_dir).map_err(|e| e.to_string())?;
        }
        self.apply_patches(false)?;
        let current = mods_ini::read_language(&self.paths.ini);
        let decision = mods_ini::restore_decision(
            current.as_deref(),
            manifest.language.previous.as_deref(),
            manifest.language.changed_by_unburger,
        );
        if restore_language {
            if let LanguageRestore::Restore(prev) = &decision {
                mods_ini::set_language(&self.paths.ini, prev)?;
            }
        }
        manifest.previous = installed;
        manifest.installed = None;
        manifest.language.current = mods_ini::read_language(&self.paths.ini);
        write_unburger(&self.paths.manifest, &manifest)?;
        let _ = old_state;
        Ok(decision)
    }

    pub fn rollback(&self, enable: bool) -> Result<InstallOutcome, String> {
        let mut manifest = crate::manifest::read_unburger(&self.paths.manifest);
        let previous = manifest.previous.clone().ok_or_else(|| {
            "no previous UNBURGER installation is available for rollback".to_string()
        })?;
        let archive = self.archive_for_sha(&previous.archive_sha256)?;
        let validated = inspect_archive(&archive, Some(&previous.target_build_id))
            .map_err(|e| e.to_string())?;
        if !validated.compatible() {
            return Err(format!(
                "the cached rollback archive is no longer compatible: {}",
                validated.reason.unwrap_or_else(|| "unknown".into())
            ));
        }
        let package = SelectedPackage {
            path: archive,
            release: None,
            asset: None,
            validated,
            source: "rollback-cache".into(),
            skipped_newer: false,
            update_policy: previous.effective_update_policy(),
        };
        let outcome = self.install(&package, enable)?;
        manifest = crate::manifest::read_unburger(&self.paths.manifest);
        manifest.previous = None;
        write_unburger(&self.paths.manifest, &manifest)?;
        Ok(outcome)
    }

    pub fn reinstall(&self, enable: bool) -> Result<InstallOutcome, String> {
        let manifest = crate::manifest::read_unburger(&self.paths.manifest);
        let installed = manifest
            .installed
            .clone()
            .ok_or_else(|| "UNBURGER is not installed".to_string())?;
        let archive = self.archive_for_sha(&installed.archive_sha256)?;
        let validated = inspect_archive(&archive, Some(&installed.target_build_id))
            .map_err(|e| e.to_string())?;
        if !validated.compatible() {
            return Err("the cached archive is no longer compatible".into());
        }
        let package = SelectedPackage {
            path: archive,
            release: None,
            asset: None,
            validated,
            source: "reinstall-cache".into(),
            skipped_newer: false,
            update_policy: installed.effective_update_policy(),
        };
        self.install(&package, enable)
    }

    /// Recovery after an interrupted install/update. Staging directories are disposable; if the
    /// mod directory is missing but a backup exists, the newest backup is restored.
    pub fn recover(&self) -> Result<bool, String> {
        let mut recovered = false;
        if self.paths.staging.exists() {
            for e in fs::read_dir(&self.paths.staging)
                .map_err(|e| e.to_string())?
                .flatten()
            {
                let p = e.path();
                if p.is_dir() {
                    fs::remove_dir_all(&p).map_err(|e| e.to_string())?;
                    recovered = true;
                }
            }
        }
        if !self.paths.mod_dir.exists() {
            let mut backups: Vec<PathBuf> = fs::read_dir(&self.paths.work)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_dir()
                        && p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("backup-"))
                })
                .collect();
            backups.sort();
            if let Some(latest) = backups.pop() {
                fs::create_dir_all(&self.paths.mods).map_err(|e| e.to_string())?;
                fs::rename(&latest, &self.paths.mod_dir).map_err(|e| e.to_string())?;
                recovered = true;
            }
        }
        Ok(recovered)
    }

    fn exefs_record(&self) -> Result<ExefsRecord, String> {
        let modules = patch::read_state_file(&self.paths.install_root)
            .map(|s| s.patched_modules())
            .unwrap_or_default();
        Ok(ExefsRecord {
            vanilla_sha256: patch::tree_sha256(&self.paths.exefs)?,
            patched_sha256: patch::tree_sha256(&self.paths.patched_exefs).unwrap_or_default(),
            patched_state: self
                .paths
                .patched_exefs
                .join("m3_state.json")
                .to_string_lossy()
                .into_owned(),
            modules,
        })
    }

    pub fn validate(&self) -> ValidationReport {
        let mut issues = Vec::new();
        let mut warnings = Vec::new();
        let manifest = crate::manifest::read_unburger(&self.paths.manifest);
        let Some(installed) = manifest.installed.clone() else {
            return ValidationReport {
                ok: false,
                issues: vec!["UNBURGER is not installed".into()],
                warnings,
            };
        };
        if !self.paths.mod_dir.is_dir() {
            issues.push(format!("{} is missing", self.paths.mod_dir.display()));
        }
        let main = self.paths.exefs.join("main");
        let bid = read_nso_build_id(&main);
        match bid {
            Some(bid) if crate::ips::build_id_matches(&installed.target_build_id, &bid) => {}
            Some(bid) => issues.push(format!(
                "installed main Build ID {bid} does not match the UNBURGER target {}",
                installed.target_build_id
            )),
            None => issues.push("the installed exefs/main is missing or not an NSO0 module".into()),
        }
        for rec in &installed.ips {
            let p = self.paths.mod_dir.join("exefs").join(&rec.file_name);
            match file_sha256(&p) {
                Ok(h) if h == rec.sha256 => {}
                Ok(h) => issues.push(format!(
                    "{} was modified (sha256 {h}, expected {})",
                    rec.file_name, rec.sha256
                )),
                Err(e) => issues.push(format!("{} cannot be read: {e}", rec.file_name)),
            }
        }
        let current = mods_ini::read_language(&self.paths.ini);
        if installed.enabled && current.as_deref() != Some(REQUIRED_LANGUAGE) {
            warnings.push(format!(
                "UNBURGER is enabled but [system] language is {:?}; the Switch 2 translation needs {REQUIRED_LANGUAGE}",
                current
            ));
        }
        if let Some(rec) = &installed.patched_exefs {
            if !rec.patched_sha256.is_empty() {
                let current = patch::tree_sha256(&self.paths.patched_exefs).unwrap_or_default();
                if current != rec.patched_sha256 {
                    warnings.push(
                        "the patched ExeFS hash differs from the recorded build; run Setup to lift/link the current modules"
                            .into(),
                    );
                }
            }
        }
        if installed.compile_state == CompileState::Pending {
            warnings.push("the patched ExeFS changed; run Setup to lift/link before Play".into());
        }
        let state = patch::read_state_file(&self.paths.install_root);
        if installed.enabled && state.as_ref().is_some_and(|s| !s.active) {
            issues.push("UNBURGER is enabled but build/exefs-patched is not active".into());
        }
        ValidationReport {
            ok: issues.is_empty(),
            issues,
            warnings,
        }
    }

    pub fn conflicts(&self) -> Result<Vec<Conflict>, String> {
        let mut out = Vec::new();
        let manifest = crate::manifest::read_unburger(&self.paths.manifest);
        let Some(installed) = manifest.installed else {
            return Ok(out);
        };
        if !self.paths.mods.is_dir() {
            return Ok(out);
        }
        let our_ips: BTreeSet<String> = installed
            .ips
            .iter()
            .map(|i| i.build_id.to_ascii_uppercase())
            .collect();
        let our_romfs = tree_rel_paths(&self.paths.mod_dir.join("romfs"))?;
        let mods_state = mods_ini::read_mods(&self.paths.ini);
        for entry in fs::read_dir(&self.paths.mods)
            .map_err(|e| e.to_string())?
            .flatten()
        {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name == MOD_DIR_NAME || !mods_state.enabled(&name) {
                continue;
            }
            let their_romfs = tree_rel_paths(&dir.join("romfs")).unwrap_or_default();
            for p in our_romfs.intersection(&their_romfs) {
                out.push(Conflict {
                    other_mod: name.clone(),
                    kind: ConflictKind::RomfsPath,
                    detail: p.clone(),
                });
            }
            if let Ok(rd) = fs::read_dir(dir.join("exefs")) {
                for f in rd.flatten() {
                    if f.path().extension().and_then(|e| e.to_str()) == Some("ips") {
                        let stem = f
                            .path()
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_ascii_uppercase();
                        if our_ips.contains(&stem) {
                            out.push(Conflict {
                                other_mod: name.clone(),
                                kind: ConflictKind::ExePatchBuildId,
                                detail: f.file_name().to_string_lossy().into_owned(),
                            });
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn plan_change(&self, request: &ChangeRequest) -> Result<ChangePlan, String> {
        let manifest = crate::manifest::read_unburger(&self.paths.manifest);
        let installed = manifest.installed.clone();
        let old_state = patch::read_state_file(&self.paths.install_root).unwrap_or_default();
        let link = select_link_policy(self.host_is_linux, self.native_zig_available(), false)?;
        let mut warnings = Vec::new();
        let (name, translation_only, affected, language, steps) = match request {
            ChangeRequest::Install { package, enable } => {
                let modules = self.target_modules(package)?;
                let language = if *enable {
                    LanguageRestore::Restore(
                        mods_ini::read_language(&self.paths.ini).unwrap_or_else(|| "auto".into()),
                    )
                } else {
                    LanguageRestore::Keep
                };
                (
                    "install".to_string(),
                    false,
                    modules,
                    language,
                    vec![
                        "validate dump Build ID",
                        "validate Switch 2 archive (naming + structure + IPS)",
                        "import romfs/ub and exefs IPS into the official mod system",
                        "enable the mod and set the Japanese language slot",
                        "apply IPS to build/exefs-patched",
                        "invalidate affected lift/link artifacts",
                        "lift affected modules from the patched ExeFS",
                        "link with native Linux Zig",
                        "continue shaders/done",
                        "validate mod and configuration",
                    ],
                )
            }
            ChangeRequest::Update {
                package,
                enable: _enable,
            } => {
                let inspected = self.plan_incremental_update(package)?;
                // An update never changes the enabled state, so the enabled flag does not turn a
                // content-identical update into a full re-lift; enabling is its own request.
                let translation_only = inspected.translation_only;
                if translation_only {
                    warnings.push(
                        "the effective ExeFS patch set is unchanged; this is a translation-only update, so no re-lift or recompile is needed"
                            .into(),
                    );
                    (
                        "update-translation-only".into(),
                        true,
                        Vec::new(),
                        LanguageRestore::Keep,
                        vec![
                            "validate Switch 2 archive",
                            "replace romfs/ub BDAT payload",
                            "keep the installed IPS and patched ExeFS",
                            "update the provider manifest",
                        ],
                    )
                } else {
                    (
                        "update-ips".into(),
                        false,
                        inspected.affected_modules,
                        // An update never changes the recorded restore target: the enabled path
                        // keeps the existing previous value, and the disabled path changes no slot.
                        LanguageRestore::Keep,
                        vec![
                            "validate Switch 2 archive",
                            "replace romfs/ub BDAT payload and exefs IPS",
                            "recompute patched ExeFS hashes",
                            "invalidate only affected modules",
                            "re-lift affected modules from the patched ExeFS",
                            "re-link with native Linux Zig",
                            "update provider and build manifests",
                        ],
                    )
                }
            }
            ChangeRequest::Enable => (
                "enable".into(),
                false,
                installed
                    .as_ref()
                    .map(|i| i.ips.iter().map(|x| x.file_name.clone()).collect())
                    .unwrap_or_default(),
                LanguageRestore::Keep,
                vec![
                    "enable the mod",
                    "set the Japanese language slot",
                    "apply IPS to build/exefs-patched",
                    "re-lift/link changed modules if the patch state changed",
                ],
            ),
            ChangeRequest::Disable => (
                "disable".into(),
                false,
                old_state.patched_modules(),
                mods_ini::restore_decision(
                    mods_ini::read_language(&self.paths.ini).as_deref(),
                    manifest.language.previous.as_deref(),
                    manifest.language.changed_by_unburger,
                ),
                vec![
                    "disable the mod",
                    "apply the now-empty patch state",
                    "offer to restore the previous language slot",
                    "re-lift/link modules that are no longer patched",
                ],
            ),
            ChangeRequest::Uninstall => (
                "uninstall".into(),
                false,
                old_state.patched_modules(),
                mods_ini::restore_decision(
                    mods_ini::read_language(&self.paths.ini).as_deref(),
                    manifest.language.previous.as_deref(),
                    manifest.language.changed_by_unburger,
                ),
                vec![
                    "remove only mods/UNBURGER",
                    "update [mods] and apply the empty patch state",
                    "offer language restore",
                    "preserve saves, other mods and settings",
                ],
            ),
            ChangeRequest::Rollback => (
                "rollback".into(),
                false,
                installed
                    .as_ref()
                    .map(|i| i.ips.iter().map(|x| x.file_name.clone()).collect())
                    .unwrap_or_default(),
                LanguageRestore::Keep,
                vec![
                    "restore the previous cached official archive",
                    "validate edition, structure and Build ID",
                    "apply IPS and invalidate only changed modules",
                    "re-lift/link if needed",
                ],
            ),
            ChangeRequest::Reinstall => (
                "reinstall".into(),
                false,
                installed
                    .as_ref()
                    .map(|i| i.ips.iter().map(|x| x.file_name.clone()).collect())
                    .unwrap_or_default(),
                LanguageRestore::Keep,
                vec![
                    "verify the cached archive SHA-256",
                    "re-import the official layout",
                    "re-apply IPS and validate",
                ],
            ),
        };

        let affected_modules = if translation_only {
            Vec::new()
        } else {
            self.resolve_modules(&affected)?
        };
        let stale_artifacts = stale_artifacts(&self.paths.install_root, &affected_modules);
        Ok(ChangePlan {
            request: name,
            translation_only,
            requires_relift: !affected_modules.is_empty(),
            requires_relink: !affected_modules.is_empty(),
            affected_modules,
            stale_artifacts,
            language,
            link,
            steps: steps.into_iter().map(str::to_string).collect(),
            warnings,
        })
    }

    pub fn link_policy(
        &self,
        native_zig_available: bool,
        explicit_windows_under_proton: bool,
    ) -> Result<LinkPolicy, String> {
        select_link_policy(
            self.host_is_linux,
            native_zig_available,
            explicit_windows_under_proton,
        )
    }

    pub fn install_voice_pack(
        &self,
        package: &SelectedPackage,
        activate: bool,
    ) -> Result<VoiceRecord, String> {
        let stage = self.paths.staging.join(format!("voice-{}", unique_stamp()));
        let files = extract_voice_pack(&package.path, &stage).map_err(|e| e.to_string())?;
        let (name, json_sha) = files
            .into_iter()
            .find(|(n, _)| n == &format!("{VOICE_PACK_CODE}.json"))
            .ok_or_else(|| {
                format!(
                    "the official voice pack archive does not contain voice_subtitles/{VOICE_PACK_CODE}.json"
                )
            })?;
        let text = fs::read_to_string(stage.join(&name)).map_err(|e| e.to_string())?;
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("{name} is not valid JSON: {e}"))?;
        if value
            .get("cues")
            .and_then(|c| c.as_object())
            .is_none_or(|c| c.is_empty())
        {
            return Err(format!("{name} has no non-empty cues object"));
        }
        fs::create_dir_all(&self.paths.voice_subtitles).map_err(|e| e.to_string())?;
        let out = self.paths.voice_subtitles.join(&name);
        fs::copy(stage.join(&name), &out).map_err(|e| e.to_string())?;
        if activate {
            mods_ini::set_key(&self.paths.ini, "xc2", "voice_subtitles", "true")?;
            mods_ini::set_key(&self.paths.ini, "xc2", "voice_lang", VOICE_PACK_CODE)?;
        }
        let record = VoiceRecord {
            code: VOICE_PACK_CODE.into(),
            version: package
                .release
                .as_ref()
                .map(|r| r.tag_name.clone())
                .unwrap_or_else(|| "local".into()),
            asset_name: package
                .asset
                .as_ref()
                .map(|a| a.name.clone())
                .unwrap_or_default(),
            asset_url: package
                .asset
                .as_ref()
                .map(|a| a.browser_download_url.clone())
                .unwrap_or_default(),
            archive_sha256: package.validated.archive_sha256.clone(),
            json_sha256: json_sha,
            enabled: activate,
            installed_at: timestamp(),
        };
        let mut manifest = crate::manifest::read_unburger(&self.paths.manifest);
        manifest.voice = Some(record.clone());
        write_unburger(&self.paths.manifest, &manifest)?;
        let _ = fs::remove_dir_all(&stage);
        Ok(record)
    }

    pub fn uninstall_voice_pack(&self) -> Result<(), String> {
        let p = self
            .paths
            .voice_subtitles
            .join(format!("{VOICE_PACK_CODE}.json"));
        if p.exists() {
            fs::remove_file(&p).map_err(|e| e.to_string())?;
        }
        let mut manifest = crate::manifest::read_unburger(&self.paths.manifest);
        manifest.voice = None;
        write_unburger(&self.paths.manifest, &manifest)
    }

    /// The Setup UI receives this structure. It does not download or choose an asset itself.
    pub fn ui_model(
        &self,
        releases: &[GithubRelease],
        ctx: &CompatibilityContext,
    ) -> TranslationUiModel {
        let mut choices = Vec::new();
        for r in releases.iter().filter(|r| !r.draft) {
            for a in r.switch2_translation_assets() {
                choices.push(ReleaseChoiceView {
                    version: r.tag_name.clone(),
                    name: r.display_name(),
                    description: format!(
                        "Xenoblade UNBURGER {}: JP → EN retranslation for the Switch 2 recomp",
                        r.display_name()
                    ),
                    published_at: r.published_at.clone().unwrap_or_default(),
                    size: a.size,
                    changelog: r.body.clone().unwrap_or_default(),
                    asset_name: a.name.clone(),
                    asset_url: a.browser_download_url.clone(),
                    sha256: a
                        .digest
                        .clone()
                        .and_then(|d| d.strip_prefix("sha256:").map(str::to_owned)),
                    compatibility: CompatibilityView::RequiresValidation,
                    reason: Some(format!(
                        "must be downloaded and checked against main Build ID {}",
                        ctx.main_build_id
                    )),
                });
            }
        }
        TranslationUiModel {
            section_title: "Translation & Voice".into(),
            original_label: "Original game".into(),
            original_description:
                "Keep the retail script and language; no UNBURGER files, IPS or language change."
                    .into(),
            unburger_label: "UNBURGER Re-translation Mod".into(),
            author: AUTHOR.into(),
            repo_url: REPO_URL.into(),
            required_language: REQUIRED_LANGUAGE.into(),
            language_explanation:
                "UNBURGER provides an English re-translation through the game's Japanese language slot. The required game language is configured automatically."
                    .into(),
            audio_recommendation:
                "Japanese audio is recommended; the translation uses the Japanese runtime text slot."
                    .into(),
            modes: vec![
                "latest-compatible".into(),
                "specific-release".into(),
                "local-archive".into(),
            ],
            choices,
            installed: crate::manifest::read_unburger(&self.paths.manifest).installed,
            error: None,
        }
    }

    pub fn voice_choices(releases: &[GithubRelease]) -> Vec<VoiceChoiceView> {
        let mut out = Vec::new();
        for r in releases.iter().filter(|r| !r.draft) {
            for a in r.switch2_voice_assets() {
                out.push(VoiceChoiceView {
                    version: r.tag_name.clone(),
                    asset_name: a.name.clone(),
                    asset_url: a.browser_download_url.clone(),
                    size: a.size,
                    published: true,
                });
            }
        }
        out
    }

    /// Build the launcher step list. This is the single place that expresses IPS-before-lift.
    pub fn setup_steps(mode: SetupMode, translation: bool) -> Vec<SetupStepSpec> {
        pipeline_steps(mode, translation)
    }

    fn apply_patches(&self, dry_run: bool) -> Result<PatchState, String> {
        let command = patch::invocation(
            &self.python,
            &self.paths.payload_root,
            &self.paths.install_root,
            dry_run,
        );
        patch::apply(self.runner.as_ref(), &command)
    }

    fn install_context(&self) -> Result<CompatibilityContext, String> {
        let main = self.paths.exefs.join("main");
        let bid = read_nso_build_id(&main).ok_or_else(|| {
            format!(
                "cannot read the game Build ID from {}; run Setup ingest first",
                main.display()
            )
        })?;
        Ok(CompatibilityContext {
            game_version: if crate::ips::is_target_main(&bid) {
                TARGET_GAME_VERSION.into()
            } else {
                "unknown".into()
            },
            main_build_id: bid,
            patched_exefs_sha256: None,
        })
    }

    fn validate_package_for_install(
        &self,
        package: &SelectedPackage,
        ctx: &CompatibilityContext,
    ) -> Result<(), String> {
        // The archive must still be the exact bytes that were inspected, even if the file was
        // replaced between selection and import.
        let actual = file_sha256(&package.path).map_err(|e| e.to_string())?;
        if actual != package.validated.archive_sha256 {
            return Err(format!(
                "the archive changed after validation (sha256 {actual}, expected {})",
                package.validated.archive_sha256
            ));
        }
        if !package.validated.compatible() {
            return Err(format!(
                "refusing to install an incompatible archive: {}",
                package
                    .validated
                    .reason
                    .clone()
                    .unwrap_or_else(|| "unknown".into())
            ));
        }
        if package.validated.structure.ips.is_empty() {
            return Err("the archive has no ExeFS IPS patch".into());
        }
        for ips in &package.validated.structure.ips {
            if !crate::ips::build_id_matches(&ips.info.build_id, &ctx.main_build_id) {
                return Err(format!(
                    "the IPS {} targets {}, not this dump's main Build ID {}",
                    ips.file_name, ips.info.build_id, ctx.main_build_id
                ));
            }
        }
        if ctx.game_version != TARGET_GAME_VERSION {
            return Err(format!(
                "UNBURGER requires game version {TARGET_GAME_VERSION}; this dump reports {}. A newer version needs matching release metadata and executable validation before installation.",
                ctx.game_version
            ));
        }
        Ok(())
    }

    fn target_modules(&self, package: &SelectedPackage) -> Result<Vec<String>, String> {
        let mut modules = Vec::new();
        let entries = module_files(&self.paths.exefs)?;
        for ips in &package.validated.structure.ips {
            match matching_module(&ips.info.build_id, &entries) {
                Some(m) => modules.push(m.to_string()),
                None => {
                    return Err(format!(
                        "IPS {} does not match any installed NSO module",
                        ips.file_name
                    ))
                }
            }
        }
        modules.sort();
        modules.dedup();
        Ok(modules)
    }

    fn resolve_modules(&self, names: &[String]) -> Result<Vec<String>, String> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let known: BTreeSet<String> = module_files(&self.paths.exefs)?
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        let mut out = Vec::new();
        for n in names {
            // `Enable` stores IPS file names; map them if they are not module names.
            if known.contains(n) {
                out.push(n.clone());
                continue;
            }
            let mut matched = false;
            for ips in fs::read_dir(self.paths.mod_dir.join("exefs"))
                .ok()
                .into_iter()
                .flatten()
                .flatten()
            {
                let p = ips.path();
                if p.file_name().and_then(|x| x.to_str()) != Some(n) {
                    continue;
                }
                let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                if let Some(m) = matching_module(stem, &module_files(&self.paths.exefs)?) {
                    out.push(m.to_string());
                    matched = true;
                }
            }
            if !matched {
                out.push(n.clone());
            }
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    fn installed_record(
        &self,
        package: &SelectedPackage,
        ctx: &CompatibilityContext,
        enabled: bool,
        changed_modules: Vec<String>,
        compile_state: CompileState,
        link_state: LinkState,
    ) -> Result<InstalledUnburger, String> {
        let mod_root = &self.paths.mod_dir;
        let payload_sha256 = tree_sha256(mod_root)?;
        let romfs_sha256 = tree_sha256(&mod_root.join("romfs"))?;
        let patched = patch::read_state_file(&self.paths.install_root);
        let patched_sha = patch::tree_sha256(&self.paths.patched_exefs).unwrap_or_default();
        let vanilla_sha = tree_sha256(&self.paths.exefs)?;
        let modules = changed_modules.clone();
        let ips = package
            .validated
            .structure
            .ips
            .iter()
            .map(|i| IpsRecord {
                file_name: i.file_name.clone(),
                build_id: i.info.build_id.clone(),
                sha256: i.info.sha256.clone(),
                records: i.info.records,
                bytes: i.info.bytes,
            })
            .collect();
        Ok(InstalledUnburger {
            version: package
                .release
                .as_ref()
                .map(|r| r.tag_name.clone())
                .unwrap_or_else(|| "local".into()),
            release_tag: package
                .release
                .as_ref()
                .map(|r| r.tag_name.clone())
                .unwrap_or_else(|| "local".into()),
            asset_name: package
                .asset
                .as_ref()
                .map(|a| a.name.clone())
                .unwrap_or_else(|| {
                    package
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                }),
            asset_url: package
                .asset
                .as_ref()
                .map(|a| a.browser_download_url.clone())
                .unwrap_or_else(|| package.path.to_string_lossy().into_owned()),
            source: package.source.clone(),
            archive_sha256: package.validated.archive_sha256.clone(),
            archive_bytes: package.validated.archive_bytes,
            payload_sha256,
            romfs_sha256,
            ips,
            target_build_id: ctx.main_build_id.clone(),
            game_version: ctx.game_version.clone(),
            mod_name: MOD_DIR_NAME.into(),
            enabled,
            required_language: REQUIRED_LANGUAGE.into(),
            installed_at: timestamp(),
            patched_exefs: Some(ExefsRecord {
                vanilla_sha256: vanilla_sha,
                patched_sha256: patched_sha,
                patched_state: self
                    .paths
                    .patched_exefs
                    .join("m3_state.json")
                    .to_string_lossy()
                    .into_owned(),
                modules: patched.map(|p| p.patched_modules()).unwrap_or(modules),
            }),
            compile_state,
            link_state,
            compile_source: self.paths.manifest.to_string_lossy().into_owned(),
            update_policy: package.update_policy.clone(),
            // Keep the field used by the language record explicit in the manifest.
        })
    }

    fn cache_archive(&self, source: &Path) -> Result<PathBuf, String> {
        fs::create_dir_all(&self.paths.archives).map_err(|e| e.to_string())?;
        let sha = file_sha256(source).map_err(|e| e.to_string())?;
        let dest = self.paths.archives.join(format!("{sha}.zip"));
        if !dest.exists() {
            fs::copy(source, &dest).map_err(|e| e.to_string())?;
        }
        Ok(dest)
    }

    fn archive_for_sha(&self, sha: &str) -> Result<PathBuf, String> {
        let p = self.paths.archives.join(format!("{sha}.zip"));
        if p.is_file() {
            Ok(p)
        } else {
            Err(format!(
                "the cached UNBURGER archive for SHA-256 {sha} is missing; use a release download instead"
            ))
        }
    }

    fn restore_after_failure(&self, backup: &Path, had_mod: bool, old_ini: Option<&[u8]>) {
        let _ = fs::remove_dir_all(&self.paths.mod_dir);
        if had_mod && backup.is_dir() {
            let _ = fs::rename(backup, &self.paths.mod_dir);
        }
        match old_ini {
            Some(bytes) => {
                let _ = fs::write(&self.paths.ini, bytes);
            }
            None => {
                let _ = fs::remove_file(&self.paths.ini);
            }
        }
        // The staging tree may be half-written; lift must never consume it.
        let _ = fs::remove_dir_all(&self.paths.patched_exefs);
    }

    fn native_zig_available(&self) -> bool {
        self.native_zig_available
    }
}

fn unique_stamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

fn timestamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_default()
}

fn module_files(exefs: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    const MODULES: &[&str] = &[
        "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
    ];
    let mut out = Vec::new();
    for m in MODULES {
        let p = exefs.join(m);
        if p.is_file() {
            out.push(((*m).to_string(), p));
        }
    }
    Ok(out)
}

fn tree_sha256(root: &Path) -> Result<String, String> {
    patch::tree_sha256(root)
}

fn tree_rel_paths(root: &Path) -> Result<BTreeSet<String>, String> {
    let mut out = BTreeSet::new();
    fn walk(root: &Path, dir: &Path, out: &mut BTreeSet<String>) -> std::io::Result<()> {
        if !dir.is_dir() {
            return Ok(());
        }
        for e in fs::read_dir(dir)?.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(root, &p, out)?;
            } else if p.is_file() {
                out.insert(
                    p.strip_prefix(root)
                        .unwrap_or(&p)
                        .to_string_lossy()
                        .to_ascii_lowercase(),
                );
            }
        }
        Ok(())
    }
    walk(root, root, &mut out).map_err(|e| e.to_string())?;
    Ok(out)
}

fn stale_artifacts(install: &Path, modules: &[String]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for m in modules {
        out.push(install.join("build").join("lift").join(m));
        out.push(install.join("build").join("obj-zig").join(m));
    }
    if !modules.is_empty() {
        // Native object caches are keyed by input hash; invalidating the module dirs is enough.
        out.push(install.join("build").join("obj-zig-linux"));
        out.push(install.join("xc2_boot.exe"));
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompatibilityView {
    Compatible,
    Incompatible,
    RequiresValidation,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseChoiceView {
    pub version: String,
    pub name: String,
    pub description: String,
    pub published_at: String,
    pub size: u64,
    pub changelog: String,
    pub asset_name: String,
    pub asset_url: String,
    pub sha256: Option<String>,
    pub compatibility: CompatibilityView,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranslationUiModel {
    pub section_title: String,
    pub original_label: String,
    pub original_description: String,
    pub unburger_label: String,
    pub author: String,
    pub repo_url: String,
    pub required_language: String,
    pub language_explanation: String,
    pub audio_recommendation: String,
    /// Selection modes the UI must offer. The provider accepts all three, plus Original.
    pub modes: Vec<String>,
    pub choices: Vec<ReleaseChoiceView>,
    pub installed: Option<InstalledUnburger>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceChoiceView {
    pub version: String,
    pub asset_name: String,
    pub asset_url: String,
    pub size: u64,
    pub published: bool,
}

struct DownloadProbe<'a> {
    http: &'a dyn HttpClient,
    dir: &'a Path,
    ctx: &'a CompatibilityContext,
    fresh: bool,
    downloaded: std::cell::RefCell<BTreeMap<String, PathBuf>>,
}

impl<'a> DownloadProbe<'a> {
    fn downloaded_path(&self, tag: &str, asset: &str) -> Option<PathBuf> {
        self.downloaded
            .borrow()
            .get(&format!("{tag}/{asset}"))
            .cloned()
    }
}

impl CandidateProbe for DownloadProbe<'_> {
    fn probe(
        &mut self,
        release: &GithubRelease,
        asset: &GithubAsset,
    ) -> Result<ProbeResult, String> {
        if !asset
            .browser_download_url
            .starts_with("https://github.com/rsc-pl/Xenoblade-2-Unburger/releases/download/")
        {
            return Err("asset URL is not an official UNBURGER release URL".into());
        }
        let path = if self.fresh {
            self.dir
                .join(format!("force-{}-{}", unique_stamp(), asset.name))
        } else {
            self.dir.join(&release.tag_name).join(&asset.name)
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let size = self.http.download(&asset.browser_download_url, &path)?;
        if asset.size != 0 && size != asset.size {
            return Err(format!(
                "downloaded {size} bytes, release metadata says {}",
                asset.size
            ));
        }
        let sha = file_sha256(&path).map_err(|e| e.to_string())?;
        if let Some(digest) = &asset.digest {
            let expected = digest.strip_prefix("sha256:").unwrap_or(digest);
            if !expected.eq_ignore_ascii_case(&sha) {
                return Err(format!(
                    "asset SHA-256 {sha} does not match the release digest {expected}"
                ));
            }
        }
        let archive =
            inspect_archive(&path, Some(&self.ctx.main_build_id)).map_err(|e| e.to_string())?;
        let reason = archive.reason.clone();
        self.downloaded
            .borrow_mut()
            .insert(format!("{}/{}", release.tag_name, asset.name), path);
        Ok(ProbeResult {
            archive_sha256: archive.archive_sha256.clone(),
            structure_switch2: archive.structure.is_switch2_layout(),
            ips_build_ids: archive.ips_build_ids.clone(),
            build_id_compatible: archive.build_id_compatible,
            patched_exefs_sha256: None,
            reason,
        })
    }
}
