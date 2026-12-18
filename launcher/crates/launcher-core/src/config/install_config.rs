// SPDX-License-Identifier: GPL-3.0-or-later
//! Launcher-side install locations, persisted outside the install tree.
//!
//! Upstream keeps its Tauri configuration in `launcher.json` inside the (run) folder. The native
//! launcher needs a location *before* an install folder exists, including the first-run welcome
//! screen, so this document lives under the XDG config root instead:
//!
//! ```text
//! <XDG_CONFIG_HOME>/xenoblade-launcher/launcher.json
//! ```
//!
//! The schema is deliberately separate from the game directory and multi-game ready:
//!
//! ```json
//! {
//!   "version": 1,
//!   "install_root": "/games/xc2",
//!   "last_used_unix": 1790000000,
//!   "installs": [
//!     { "id": "…", "game": "xc2", "path": "/games/xc2", "name": "XC2" }
//!   ]
//! }
//! ```
//!
//! Nothing here is game data. A save only happens after an explicit user choice (the welcome
//! picker or the "change location" control) and never migrates, deletes or rewrites an install.
//! A malformed existing document is refused instead of being replaced, matching the config
//! writer's rule for `launcher.json` inside an install.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::backend::BackendId;
use crate::game::{self, GameKind};
use crate::proton_manager::XdgRoots;

/// File name below the XDG config launcher directory.
pub const CONFIG_FILE_NAME: &str = "launcher.json";
/// Current schema version. Readers accept older versions and fill defaults.
pub const CONFIG_VERSION: u32 = 1;
/// Launcher-owned game ids. They are ours (short and stable), not upstream title ids.
pub const GAME_XB2: &str = "xb2";
pub const GAME_XB3: &str = "xb3";
pub const GAME_XB1DE: &str = "xb1de";
/// Xenoblade X Definitive Edition.
pub const GAME_XBXDE: &str = "xbxde";
/// Backward-compatible alias for the Xenoblade 2 record id. New records use [`GAME_XB2`].
pub const GAME_XC2: &str = GAME_XB2;

/// The persisted launcher document. Unknown keys are ignored by serde; missing keys fall back to
/// defaults so a forward-written document degrades instead of failing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LauncherConfig {
    pub version: u32,
    /// The location the launcher should restore at startup. `None` means first run.
    pub install_root: Option<PathBuf>,
    /// Unix seconds of the last explicit selection. Missing in older documents.
    pub last_used_unix: Option<u64>,
    /// Every location the player has chosen, in insertion order. Multi-game ready.
    pub installs: Vec<InstallRecord>,
    /// Last logical window size, stored in the launcher document (XDG config), never in the game.
    pub window_size: Option<WindowSize>,
    /// The launcher-wide execution-backend choice (`proton`, `native-linux` or
    /// `native-windows`). Missing means no stored choice. This key is also written beside a
    /// per-game choice for older readers; see [`LauncherConfig::execution_mode`] for how the two
    /// are resolved.
    pub backend: Option<String>,
    /// Per-game execution-backend choice, keyed by the launcher game id (`xb2`/`xb3`/`xb1de`).
    /// Each game keeps its own target instead of inheriting the other profile's last choice. Only
    /// an explicit selection writes an entry, so an entry is explicit evidence.
    #[serde(default)]
    pub game_backends: BTreeMap<String, String>,
    /// The game the launcher was last operating on. This is deliberately separate from
    /// `install_root`: the root is resolved *through* this game's own record, so a stale global
    /// path can never select one title while pointing at the other title's tree.
    #[serde(default)]
    pub active_game: Option<String>,
    /// Persisted per-game install root. This is the authoritative game -> root binding. The
    /// legacy `install_root` remains for older readers and mirrors the active game's root.
    #[serde(default)]
    pub game_roots: BTreeMap<String, PathBuf>,
    /// Last picked `.nup` source per launcher game id. Kept in the launcher document so a restart
    /// can re-identify and resume an import without borrowing the other profile's archive.
    #[serde(default)]
    pub nup_sources: BTreeMap<String, PathBuf>,
    /// Per-game CPU scheduling policy, keyed by launcher game id (`xb2`, `xb3`, `xb1de`). An
    /// absent entry means default scheduling. This is launcher-owned state; the runtime's
    /// `[sched] host_cpus` stays untouched and takes precedence as an advanced override.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub game_sched: BTreeMap<String, String>,
}

/// Where a resolved execution-mode choice came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionModeSource {
    /// The player selected this mode and `game_backends` recorded it.
    Explicit,
    /// The launcher-wide `backend` key from a document written before per-game choices existed.
    /// Such a key may be an older explicit selection or the old implicit default, and the document
    /// cannot tell them apart. It is preserved and the caller can report the limitation.
    LegacyAmbiguous,
    /// No stored choice; the fresh host default applies.
    Default,
}

/// A resolved execution mode plus the provenance of the stored value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionModeChoice {
    pub backend: BackendId,
    pub source: ExecutionModeSource,
    /// Set for an unrecognised stored value or an unsupported title/backend combination.
    pub notice: Option<String>,
}

/// One repaired (or ignored) persisted binding. Used by the startup repair path to explain what
/// changed without touching any game tree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GameBindingReport {
    pub changed: bool,
    pub notes: Vec<String>,
}

impl GameBindingReport {
    fn record(&mut self, note: impl Into<String>) {
        self.changed = true;
        self.notes.push(note.into());
    }
}

/// Identity evidence read from an existing install tree. It never executes anything and never
/// writes; at most a launcher-owned marker and a 0x60-byte ExeFS header are read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InstallIdentity {
    pub game: Option<GameKind>,
    pub evidence: Vec<String>,
}

/// Identify the title bound to an install root from existing metadata. A launcher-owned
/// `.launcher-game` marker wins; otherwise the `main` NSO Build ID or the manifest's recorded
/// Build ID is matched against the pinned profiles. `None` means "not proven" (a brand-new empty
/// folder, for example) and must never be guessed.
pub fn identify_install_game(root: &Path) -> InstallIdentity {
    let mut evidence = Vec::new();
    for candidate in [root.join(crate::setup::dump::GAME_MARKER_FILE)] {
        if let Ok(text) = fs::read_to_string(&candidate) {
            let id = text.trim().to_ascii_lowercase();
            if let Some(game) = GameKind::from_id(&id) {
                evidence.push(format!("{} marker", candidate.display()));
                return InstallIdentity {
                    game: Some(game),
                    evidence,
                };
            }
        }
    }

    for relative in [
        "nup_dump/exefs/main",
        "nup_dump/base/exefs/main",
        "exefs/main",
        "base/exefs/main",
    ] {
        if let Some(build_id) = read_nso_build_id(&root.join(relative)) {
            let matches = game::identify(&[], Some(&build_id));
            if let [profile] = matches.as_slice() {
                evidence.push(format!(
                    "{} main Build ID {}",
                    root.join(relative).display(),
                    build_id
                ));
                return InstallIdentity {
                    game: Some(profile.kind),
                    evidence,
                };
            }
        }
    }

    for relative in [
        "build/install-manifest.json",
        "build/native/install-manifest.json",
        "launcher.json",
    ] {
        if let Some(value) = read_json(&root.join(relative)) {
            let mut strings = Vec::new();
            collect_json_strings(&value, &mut strings);
            for value in strings {
                for profile in game::PROFILES {
                    if profile
                        .supported_main_build_ids
                        .iter()
                        .any(|known| known.eq_ignore_ascii_case(&value))
                    {
                        evidence.push(format!(
                            "{} records Build ID {}",
                            root.join(relative).display(),
                            value
                        ));
                        return InstallIdentity {
                            game: Some(profile.kind),
                            evidence,
                        };
                    }
                }
            }
        }
    }

    InstallIdentity {
        game: None,
        evidence,
    }
}

/// Read the 0x60-byte NSO0 header and return its Build ID. A missing/non-NSO file is `None`.
fn read_nso_build_id(path: &Path) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let mut header = [0u8; 0x60];
    file.read_exact(&mut header).ok()?;
    if &header[..4] != b"NSO0" {
        return None;
    }
    Some(
        header[0x40..0x60]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

fn read_json(path: &Path) -> Option<serde_json::Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn collect_json_strings(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(text) => out.push(text.clone()),
        serde_json::Value::Array(values) => {
            for value in values {
                collect_json_strings(value, out);
            }
        }
        serde_json::Value::Object(values) => {
            for value in values.values() {
                collect_json_strings(value, out);
            }
        }
        _ => {}
    }
}

/// A remembered logical window size. Values are whole logical pixels and are clamped by the GUI
/// to its minimum on restore.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowSize {
    pub width: u32,
    pub height: u32,
}

impl Default for LauncherConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            install_root: None,
            last_used_unix: None,
            installs: Vec::new(),
            window_size: None,
            backend: None,
            game_backends: BTreeMap::new(),
            active_game: None,
            game_roots: BTreeMap::new(),
            nup_sources: BTreeMap::new(),
            game_sched: BTreeMap::new(),
        }
    }
}

/// One remembered installation. `id` is stable for a `(game, path)` pair and never reused for a
/// different folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallRecord {
    pub id: String,
    pub game: String,
    pub path: PathBuf,
    pub name: String,
}

/// Result of reading the document. A missing file is not an error; a malformed one is reported
/// and the default is returned so the caller can show a neutral recovery hint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigLoad {
    pub config: LauncherConfig,
    pub existed: bool,
    pub errors: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigError {
    Malformed(String),
    Io { path: PathBuf, message: String },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Malformed(reason) => {
                write!(f, "launcher config is not valid JSON: {reason}")
            }
            ConfigError::Io { path, message } => {
                write!(f, "cannot access {}: {message}", path.display())
            }
        }
    }
}

impl std::error::Error for ConfigError {}

/// `<XDG_CONFIG_HOME>/xenoblade-launcher/launcher.json`.
pub fn config_path(roots: &XdgRoots) -> PathBuf {
    roots.launcher_config().join(CONFIG_FILE_NAME)
}

/// Current Unix time in seconds, saturating at 0 before the epoch.
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

/// Stable id for a game/path pair. FNV-1a keeps the id deterministic without a dependency and
/// avoids leaking a hash of user content.
pub fn stable_id(game: &str, path: &Path) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in game
        .as_bytes()
        .iter()
        .chain(path.to_string_lossy().as_bytes())
    {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

impl LauncherConfig {
    /// Read the document without creating anything. Missing = default with `existed == false`.
    pub fn load(path: &Path) -> ConfigLoad {
        match fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<LauncherConfig>(&text) {
                Ok(mut config) => {
                    if config.version == 0 {
                        config.version = CONFIG_VERSION;
                    }
                    // Records written before the launcher identity rename used `xc2`. Keep the
                    // path and name, but move the game id to the canonical short id.
                    for record in &mut config.installs {
                        if record.game == "xc2" {
                            record.game = GAME_XB2.to_string();
                            record.id = stable_id(GAME_XB2, &record.path);
                        }
                    }
                    ConfigLoad {
                        config,
                        existed: true,
                        errors: Vec::new(),
                    }
                }
                Err(error) => ConfigLoad {
                    config: LauncherConfig::default(),
                    existed: true,
                    errors: vec![format!(
                        "{} is not a valid launcher config: {error}",
                        path.display()
                    )],
                },
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => ConfigLoad {
                config: LauncherConfig::default(),
                existed: false,
                errors: Vec::new(),
            },
            Err(error) => ConfigLoad {
                config: LauncherConfig::default(),
                existed: true,
                errors: vec![format!("cannot read {}: {error}", path.display())],
            },
        }
    }

    /// The restored location, ignoring an empty path (which is never a valid install root).
    pub fn selected_root(&self) -> Option<&Path> {
        self.install_root
            .as_deref()
            .filter(|path| !path.as_os_str().is_empty())
    }

    /// Record an explicit choice: set the restored root, timestamp it and upsert the record.
    pub fn select(&mut self, path: &Path, game: &str, name: &str, now_unix: u64) {
        self.version = CONFIG_VERSION;
        self.install_root = Some(path.to_path_buf());
        self.last_used_unix = Some(now_unix);
        let id = stable_id(game, path);
        if let Some(record) = self
            .installs
            .iter_mut()
            .find(|record| record.game == game && record.path == path)
        {
            record.id = id;
            if !name.is_empty() {
                record.name = name.to_string();
            }
            return;
        }
        self.installs.push(InstallRecord {
            id,
            game: game.to_string(),
            path: path.to_path_buf(),
            name: if name.is_empty() {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("Installation")
                    .to_string()
            } else {
                name.to_string()
            },
        });
    }

    /// Forget one location. The currently restored root is cleared too, so the next start shows
    /// the welcome screen instead of a dead path.
    pub fn forget(&mut self, path: &Path) {
        self.installs.retain(|record| record.path != path);
        self.game_roots.retain(|_, root| root != path);
        if self.selected_root() == Some(path) {
            self.install_root = None;
            self.last_used_unix = None;
        }
    }

    /// The game the launcher was last operating on, if the stored id is known.
    pub fn active_game_kind(&self) -> Option<GameKind> {
        self.active_game.as_deref().and_then(GameKind::from_id)
    }

    /// The persisted install root for one game. This is the authoritative read and never falls
    /// back to another game's root, so a shared/legacy `install_root` cannot leak across titles.
    pub fn root_for(&self, game: &str) -> Option<&Path> {
        self.game_roots
            .get(game)
            .map(PathBuf::as_path)
            .filter(|path| !path.as_os_str().is_empty())
    }

    /// Resolve the execution mode for one title without changing the document.
    ///
    /// A per-game entry wins because only an explicit selection writes one. The launcher-wide
    /// `backend` key is accepted next for documents written before per-game choices existed; its
    /// provenance is ambiguous, so it is preserved as [`ExecutionModeSource::LegacyAmbiguous`].
    /// With neither key the fresh default follows the host: Native Linux on Linux, native Windows
    /// elsewhere. A title without a Windows/Zig target never resolves to Proton, even when an old
    /// document names it.
    pub fn execution_mode(&self, game: GameKind, host_is_linux: bool) -> ExecutionModeChoice {
        // Each host has exactly one target that runs without a compatibility layer, so the fresh
        // default never depends on the title. Proton stays reachable as an explicit choice on the
        // titles that have a Windows/Zig artifact.
        let default = if host_is_linux {
            BackendId::NativeLinux
        } else {
            BackendId::NativeWindows
        };
        let (raw, source) = if let Some(raw) = self.game_backends.get(game.id()) {
            (raw.as_str(), ExecutionModeSource::Explicit)
        } else if let Some(raw) = self.backend.as_deref() {
            (raw, ExecutionModeSource::LegacyAmbiguous)
        } else {
            return ExecutionModeChoice {
                backend: default,
                source: ExecutionModeSource::Default,
                notice: None,
            };
        };
        let Some(backend) = BackendId::parse(raw) else {
            return ExecutionModeChoice {
                backend: default,
                source: ExecutionModeSource::Default,
                notice: Some(format!(
                    "the saved {} execution mode {raw:?} is not recognised; using {default}",
                    game.id()
                )),
            };
        };
        if backend == BackendId::Proton && !game.supports_proton() {
            return ExecutionModeChoice {
                backend: default,
                source,
                notice: Some(format!(
                    "{} has no Windows/Zig target; using {default}",
                    game.id()
                )),
            };
        }
        let notice = (source == ExecutionModeSource::LegacyAmbiguous).then(|| {
            format!(
                "the launcher-wide execution mode {raw:?} has no per-game record; it may be an older explicit choice or the old implicit default, so it is preserved"
            )
        });
        ExecutionModeChoice {
            backend,
            source,
            notice,
        }
    }

    /// Select a root **for one game**. The per-game binding is authoritative; the legacy global
    /// `install_root` is only mirrored for older readers.
    pub fn select_for_game(&mut self, path: &Path, game: &str, name: &str, now: u64) {
        self.select(path, game, name, now);
        self.active_game = Some(game.to_string());
        self.game_roots.insert(game.to_string(), path.to_path_buf());
    }

    /// Switch the active profile without changing, dropping or re-identifying any root. When the
    /// target profile has no root yet, the legacy mirror is cleared instead of keeping the other
    /// game's path.
    pub fn set_active_game(&mut self, game: &str) {
        self.active_game = Some(game.to_string());
        self.install_root = self.root_for(game).map(Path::to_path_buf);
    }

    /// Remember the `.nup` source picked for one game so a restart resumes that archive only.
    pub fn remember_nup_source(&mut self, game: &str, path: &Path) {
        self.nup_sources
            .insert(game.to_string(), path.to_path_buf());
    }

    pub fn nup_source_for(&self, game: &str) -> Option<&Path> {
        self.nup_sources
            .get(game)
            .map(PathBuf::as_path)
            .filter(|path| !path.as_os_str().is_empty())
    }

    /// The CPU scheduling policy stored for one game. An absent or unknown value is default
    /// scheduling, which is the behavior every existing installation already has.
    pub fn sched_policy_for(&self, game: &str) -> crate::sched::SchedPolicy {
        self.game_sched
            .get(game)
            .map(|value| crate::sched::SchedPolicy::parse(value))
            .unwrap_or_default()
    }

    /// Store or clear one game's scheduling policy. Default removes the launcher-owned entry only;
    /// `nxrt.ini`, `launch.env` and any advanced `host_cpus` override are never touched.
    pub fn set_sched_policy(&mut self, game: &str, policy: crate::sched::SchedPolicy) {
        if policy == crate::sched::SchedPolicy::Default {
            self.game_sched.remove(game);
        } else {
            self.game_sched
                .insert(game.to_string(), policy.id().to_string());
        }
    }

    /// Forget one game's root and archive source without touching any other profile or any
    /// directory on disk.
    pub fn forget_game(&mut self, game: &str) {
        let root = self.game_roots.remove(game);
        self.installs
            .retain(|record| record.game != game && root.as_deref() != Some(record.path.as_path()));
        self.nup_sources.remove(game);
        self.game_sched.remove(game);
        if self.active_game.as_deref() == Some(game) {
            self.install_root = None;
            self.last_used_unix = None;
            self.active_game = None;
        }
    }

    /// Repair the persisted game -> root bindings from evidence already present inside each
    /// install tree (launcher marker, ExeFS Build ID, install manifest). The repair is purely
    /// in-memory; the caller persists only when [`GameBindingReport::changed`] is true.
    ///
    /// Rules, all non-destructive:
    /// * A record whose folder identifies as another title is **not** rebound silently. If that
    ///   title already owns the same folder, the mislabelled duplicate is dropped. Otherwise the
    ///   record is corrected to the identified title and noted.
    /// * A second, different folder for a title that already has a binding is dropped rather than
    ///   overwriting the first: one game's stored root is never replaced by another's.
    /// * A missing `active_game` is inferred from the legacy `install_root` only when that path
    ///   is (or becomes) a bound root.
    /// * Empty/unidentifiable folders keep their record and are never guessed.
    pub fn repair_install_bindings(&mut self) -> GameBindingReport {
        let mut report = GameBindingReport::default();
        // A per-game binding is only trusted when the folder does not positively identify a
        // different title. A corrupted `{ xb2: XB3-folder }` must not survive just because the
        // record list also contains a correct XB2 folder.
        let mut valid_roots: BTreeMap<String, PathBuf> = BTreeMap::new();
        for (game, root) in std::mem::take(&mut self.game_roots) {
            match identify_install_game(&root)
                .game
                .filter(|identified| identified.id() != game)
            {
                Some(other) => {
                    report.record(format!(
                        "the {} binding {} points at a {} installation; dropped",
                        game,
                        root.display(),
                        other
                    ));
                    report.changed = true;
                }
                None => {
                    valid_roots.insert(game, root);
                }
            }
        }
        self.game_roots = valid_roots;
        let mut identified: BTreeMap<String, PathBuf> = self.game_roots.clone();

        let mut kept: Vec<InstallRecord> = Vec::with_capacity(self.installs.len());
        for mut record in self.installs.drain(..) {
            let identity = identify_install_game(&record.path);
            let Some(game) = identity.game else {
                // No proof inside the folder: never guess from its name. The launcher's own
                // persisted record is still a binding the player made, so it is kept as a
                // *fallback* binding, first record wins, and never overrides an evidence-based
                // binding.
                let game_id = record.game.clone();
                if let std::collections::btree_map::Entry::Vacant(entry) =
                    self.game_roots.entry(game_id)
                {
                    entry.insert(record.path.clone());
                    report.changed = true;
                }
                kept.push(record);
                continue;
            };
            let game_id = game.id().to_string();
            if record.game != game_id {
                report.record(format!(
                    "{} was recorded as {} but its metadata identifies {}; the mislabelled binding was not kept",
                    record.path.display(),
                    record.game,
                    game_id
                ));
                // The path already belongs to the identified title: this is a duplicate label.
                if self
                    .game_roots
                    .get(&game_id)
                    .is_some_and(|root| root == &record.path)
                    || kept
                        .iter()
                        .any(|entry| entry.game == game_id && entry.path == record.path)
                {
                    continue;
                }
                // Otherwise correct the label; the folder itself is left untouched.
                record.game = game_id.clone();
                record.id = stable_id(&game_id, &record.path);
            }
            match identified.get(&game_id) {
                Some(existing) if existing != &record.path => {
                    report.record(format!(
                        "{} also identifies as {}; keeping the first bound root {} and ignoring the duplicate",
                        record.path.display(),
                        game_id,
                        existing.display()
                    ));
                    continue;
                }
                _ => {
                    identified.insert(game_id.clone(), record.path.clone());
                    if let std::collections::btree_map::Entry::Vacant(entry) =
                        self.game_roots.entry(game_id)
                    {
                        entry.insert(record.path.clone());
                        report.changed = true;
                    }
                }
            }
            kept.push(record);
        }
        self.installs = kept;

        // A legacy document only has `install_root`. Bind it when its folder identifies and no
        // per-game binding exists yet.
        if let Some(legacy) = self.install_root.clone() {
            let identity = identify_install_game(&legacy);
            if let Some(game) = identity.game {
                let game_id = game.id().to_string();
                if let std::collections::btree_map::Entry::Vacant(entry) =
                    self.game_roots.entry(game_id)
                {
                    entry.insert(legacy);
                    report.changed = true;
                }
            }
        }

        if self.active_game.is_none() {
            if let Some(legacy) = self.install_root.as_ref() {
                if let Some(game) = self
                    .game_roots
                    .iter()
                    .find(|(_, root)| *root == legacy)
                    .and_then(|(game, _)| GameKind::from_id(game))
                {
                    self.active_game = Some(game.id().to_string());
                    report.record(format!(
                        "active game inferred as {} from the remembered install root",
                        game.id()
                    ));
                }
            }
        }

        // Keep the legacy mirror consistent with the active game. If the active game has no
        // valid binding, clear the mirror instead of leaving the other profile's root there.
        if let Some(active) = self.active_game_kind() {
            let expected = self.root_for(active.id()).map(Path::to_path_buf);
            if self.install_root != expected {
                self.install_root = expected;
                if self.install_root.is_none() {
                    self.last_used_unix = None;
                }
                report.changed = true;
            }
        }

        report
    }

    /// Serialize deterministically (serde field order, two-space pretty JSON, trailing newline).
    pub fn to_json_text(&self) -> Result<String, ConfigError> {
        let mut text = serde_json::to_string_pretty(self)
            .map_err(|error| ConfigError::Malformed(error.to_string()))?;
        text.push('\n');
        Ok(text)
    }

    /// Write atomically. An existing malformed document is refused, never replaced.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        if path.is_file() {
            let text = fs::read_to_string(path).map_err(|error| ConfigError::Io {
                path: path.to_path_buf(),
                message: error.to_string(),
            })?;
            if serde_json::from_str::<LauncherConfig>(&text).is_err() {
                return Err(ConfigError::Malformed(format!(
                    "{} exists but is not a launcher config; refusing to overwrite it",
                    path.display()
                )));
            }
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| ConfigError::Io {
                path: parent.to_path_buf(),
                message: error.to_string(),
            })?;
        }
        let text = self.to_json_text()?;
        // Write to a unique temporary file, then replace the destination atomically.
        // On Windows, retry if a reader holds the destination open.
        crate::platform::fs::HostFs::atomic_write(
            &crate::platform::fs::SystemHostFs,
            path,
            text.as_bytes(),
        )
        .map_err(|error| ConfigError::Io {
            path: path.to_path_buf(),
            message: error.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "xc2-install-config-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn missing_document_is_a_default_not_an_error() {
        let root = temp("missing");
        let load = LauncherConfig::load(&root.join("launcher.json"));
        assert!(!load.existed);
        assert!(load.errors.is_empty());
        assert_eq!(load.config, LauncherConfig::default());
        assert!(load.config.selected_root().is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn select_persist_and_restore_round_trip() {
        let root = temp("round-trip");
        let path = root.join("config").join("launcher.json");
        let install = root.join("game");
        let mut config = LauncherConfig::default();
        config.select(&install, GAME_XC2, "XC2", 123);
        config.save(&path).unwrap();

        let load = LauncherConfig::load(&path);
        assert!(load.existed);
        assert!(load.errors.is_empty());
        assert_eq!(load.config.selected_root(), Some(install.as_path()));
        assert_eq!(load.config.last_used_unix, Some(123));
        assert_eq!(load.config.installs.len(), 1);
        assert_eq!(load.config.installs[0].game, GAME_XC2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn window_size_round_trips_in_the_launcher_document() {
        let root = temp("window-size");
        let path = root.join("launcher.json");
        let config = LauncherConfig {
            window_size: Some(WindowSize {
                width: 1360,
                height: 860,
            }),
            ..LauncherConfig::default()
        };
        config.save(&path).unwrap();

        let load = LauncherConfig::load(&path);
        assert!(load.errors.is_empty());
        assert_eq!(
            load.config.window_size,
            Some(WindowSize {
                width: 1360,
                height: 860
            })
        );
        let value: serde_json::Value = serde_json::from_str(&load.config.to_json_text().unwrap())
            .expect("launcher document remains valid JSON");
        assert_eq!(value["window_size"]["width"], 1360);
        assert_eq!(value["window_size"]["height"], 860);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn every_install_is_remembered_and_ids_are_stable() {
        let root = temp("multi");
        let mut config = LauncherConfig::default();
        let a = root.join("a");
        let b = root.join("b");
        config.select(&a, GAME_XC2, "A", 1);
        config.select(&b, GAME_XC2, "B", 2);
        config.select(&a, GAME_XC2, "A renamed", 3);
        assert_eq!(config.installs.len(), 2);
        assert_eq!(config.selected_root(), Some(a.as_path()));
        assert_eq!(config.installs[0].name, "A renamed");
        assert_eq!(
            config.installs[0].id,
            stable_id(GAME_XC2, a.as_path()),
            "the id must not change when the display name changes"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn other_games_share_the_schema() {
        let root = temp("games");
        let mut config = LauncherConfig::default();
        config.select(&root.join("xb2"), GAME_XB2, "XC2", 1);
        config.select(&root.join("xb3"), GAME_XB3, "XC3", 2);
        assert_eq!(config.installs.len(), 2);
        assert_eq!(config.installs[0].game, "xb2");
        assert_eq!(config.installs[1].game, "xb3");
        assert_ne!(config.installs[0].id, config.installs[1].id);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn per_game_scheduling_policy_round_trips_and_default_removes_only_its_entry() {
        let root = temp("game-sched");
        let path = root.join("launcher.json");
        let mut config = LauncherConfig::default();
        config.set_sched_policy(GAME_XB2, crate::sched::SchedPolicy::CacheRich);
        config.set_sched_policy(GAME_XB3, crate::sched::SchedPolicy::Standard);
        config.save(&path).unwrap();

        let loaded = LauncherConfig::load(&path).config;
        assert_eq!(
            loaded.sched_policy_for(GAME_XB2),
            crate::sched::SchedPolicy::CacheRich
        );
        assert_eq!(
            loaded.sched_policy_for(GAME_XB3),
            crate::sched::SchedPolicy::Standard
        );
        assert_eq!(
            loaded.sched_policy_for(GAME_XB1DE),
            crate::sched::SchedPolicy::Default
        );

        let mut loaded = loaded;
        loaded.set_sched_policy(GAME_XB2, crate::sched::SchedPolicy::Default);
        assert!(!loaded.game_sched.contains_key(GAME_XB2));
        assert!(loaded.game_sched.contains_key(GAME_XB3));
        loaded.save(&path).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(value["game_sched"].get("xb2").is_none());
        assert_eq!(value["game_sched"]["xb3"], "standard");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_empty_scheduling_map_is_not_written_to_the_document() {
        let root = temp("empty-sched");
        let path = root.join("launcher.json");
        LauncherConfig::default().save(&path).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(value.get("game_sched").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn forgetting_the_active_root_clears_the_selection() {
        let root = temp("forget");
        let a = root.join("a");
        let mut config = LauncherConfig::default();
        config.select(&a, GAME_XC2, "A", 1);
        config.forget(&a);
        assert!(config.installs.is_empty());
        assert!(config.selected_root().is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn malformed_document_is_refused_not_overwritten() {
        let root = temp("malformed");
        let path = root.join("launcher.json");
        fs::write(&path, "{not json").unwrap();
        let load = LauncherConfig::load(&path);
        assert!(load.existed);
        assert!(!load.errors.is_empty());
        let mut config = LauncherConfig::default();
        config.select(&root.join("game"), GAME_XC2, "XC2", 1);
        assert!(matches!(config.save(&path), Err(ConfigError::Malformed(_))));
        assert_eq!(fs::read_to_string(&path).unwrap(), "{not json");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn document_shape_is_multi_game_ready() {
        let root = temp("shape");
        let mut config = LauncherConfig::default();
        config.select(&root.join("game"), GAME_XC2, "XC2", 7);
        let value: serde_json::Value =
            serde_json::from_str(&config.to_json_text().unwrap()).unwrap();
        assert_eq!(value["version"], 1);
        assert_eq!(
            value["install_root"],
            root.join("game").to_string_lossy().as_ref()
        );
        assert_eq!(value["last_used_unix"], 7);
        let install = &value["installs"][0];
        assert_eq!(install["game"], "xb2");
        assert!(install["id"].as_str().is_some_and(|id| id.len() == 16));
        assert_eq!(install["name"], "XC2");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_fresh_linux_profile_defaults_to_native_for_every_title() {
        let config = LauncherConfig::default();
        for game in GameKind::ALL {
            let choice = config.execution_mode(game, true);
            assert_eq!(choice.backend, BackendId::NativeLinux, "{game}");
            assert_eq!(choice.source, ExecutionModeSource::Default, "{game}");
            assert!(choice.notice.is_none(), "{game}: {:?}", choice.notice);
        }
    }

    #[test]
    fn a_non_linux_host_defaults_every_title_to_native_windows() {
        let config = LauncherConfig::default();
        for game in GameKind::ALL {
            let choice = config.execution_mode(game, false);
            assert_eq!(choice.backend, BackendId::NativeWindows, "{game}");
            assert_eq!(choice.source, ExecutionModeSource::Default, "{game}");
            assert!(choice.notice.is_none(), "{game}: {:?}", choice.notice);
        }
    }

    #[test]
    fn a_windows_host_keeps_an_explicit_proton_choice_for_the_title_that_has_one() {
        let mut config = LauncherConfig::default();
        config
            .game_backends
            .insert(GAME_XB2.to_string(), "proton".into());
        let choice = config.execution_mode(GameKind::Xc2, false);
        assert_eq!(choice.backend, BackendId::Proton);
        assert_eq!(choice.source, ExecutionModeSource::Explicit);
        assert!(choice.notice.is_none());
    }

    #[test]
    fn an_explicit_per_game_choice_is_preserved() {
        let mut config = LauncherConfig::default();
        config
            .game_backends
            .insert(GAME_XB2.to_string(), "proton".into());
        config
            .game_backends
            .insert(GAME_XB3.to_string(), "native-linux".into());
        let proton = config.execution_mode(GameKind::Xc2, true);
        assert_eq!(proton.backend, BackendId::Proton);
        assert_eq!(proton.source, ExecutionModeSource::Explicit);
        assert!(proton.notice.is_none());
        let native = config.execution_mode(GameKind::Xc3, true);
        assert_eq!(native.backend, BackendId::NativeLinux);
        assert_eq!(native.source, ExecutionModeSource::Explicit);
    }

    #[test]
    fn a_launcher_wide_key_is_preserved_but_reported_as_ambiguous() {
        let config = LauncherConfig {
            backend: Some("proton".into()),
            ..LauncherConfig::default()
        };
        let choice = config.execution_mode(GameKind::Xc2, true);
        assert_eq!(choice.backend, BackendId::Proton);
        assert_eq!(choice.source, ExecutionModeSource::LegacyAmbiguous);
        let notice = choice.notice.expect("the ambiguity is reported");
        assert!(notice.contains("no per-game record"), "{notice}");
    }

    #[test]
    fn an_unrecognised_stored_value_falls_back_to_native_with_a_notice() {
        let mut config = LauncherConfig::default();
        config
            .game_backends
            .insert(GAME_XB2.to_string(), "not-a-mode".into());
        let choice = config.execution_mode(GameKind::Xc2, true);
        assert_eq!(choice.backend, BackendId::NativeLinux);
        assert_eq!(choice.source, ExecutionModeSource::Default);
        let notice = choice.notice.expect("the invalid value is reported");
        assert!(notice.contains("not recognised"), "{notice}");
    }

    #[test]
    fn adding_xcx_keeps_every_other_game_binding_and_source_independent() {
        let root =
            std::env::temp_dir().join(format!("xc2-config-xcx-isolation-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let xb2 = root.join("xb2");
        let xbx = root.join("xbxde");
        let mut config = LauncherConfig::default();
        config.select_for_game(&xb2, GAME_XB2, "XB2", 1);
        config.remember_nup_source(GAME_XB2, &root.join("xc2.nup"));
        config.set_sched_policy(GAME_XB2, crate::sched::SchedPolicy::CacheRich);
        config.select_for_game(&xbx, GAME_XBXDE, "XBX", 2);
        config.remember_nup_source(GAME_XBXDE, &root.join("xcx.nup"));
        config.set_sched_policy(GAME_XBXDE, crate::sched::SchedPolicy::Standard);

        assert_eq!(config.root_for(GAME_XB2), Some(xb2.as_path()));
        assert_eq!(config.root_for(GAME_XBXDE), Some(xbx.as_path()));
        assert_eq!(
            config.nup_source_for(GAME_XB2),
            Some(root.join("xc2.nup").as_path())
        );
        assert_eq!(
            config.nup_source_for(GAME_XBXDE),
            Some(root.join("xcx.nup").as_path())
        );
        assert_eq!(
            config.sched_policy_for(GAME_XB2),
            crate::sched::SchedPolicy::CacheRich
        );
        assert_eq!(
            config.sched_policy_for(GAME_XBXDE),
            crate::sched::SchedPolicy::Standard
        );

        // Removing XBX leaves XB2's record, archive source and scheduling entry untouched.
        config.forget_game(GAME_XBXDE);
        assert_eq!(config.root_for(GAME_XB2), Some(xb2.as_path()));
        assert_eq!(
            config.nup_source_for(GAME_XB2),
            Some(root.join("xc2.nup").as_path())
        );
        assert_eq!(
            config.sched_policy_for(GAME_XB2),
            crate::sched::SchedPolicy::CacheRich
        );
        assert!(config.root_for(GAME_XBXDE).is_none());
        assert!(config.nup_source_for(GAME_XBXDE).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_xcx_folder_is_identified_by_its_build_id_or_marker() {
        let root =
            std::env::temp_dir().join(format!("xc2-config-xcx-identify-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let install = root.join("xcx");
        fs::create_dir_all(install.join("exefs")).unwrap();
        let mut header = [0u8; 0x60];
        header[..4].copy_from_slice(b"NSO0");
        let build = "cecd404955035a51747c746cfa652e10d3ebbbb2";
        for index in 0..20 {
            header[0x40 + index] =
                u8::from_str_radix(&build[index * 2..index * 2 + 2], 16).unwrap();
        }
        fs::write(install.join("exefs").join("main"), header).unwrap();
        let identity = identify_install_game(&install);
        assert_eq!(identity.game, Some(GameKind::Xcx));

        fs::write(install.join(crate::setup::dump::GAME_MARKER_FILE), "xbxde").unwrap();
        assert_eq!(identify_install_game(&install).game, Some(GameKind::Xcx));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_proton_value_does_not_reach_a_title_without_a_windows_target() {
        for game in [GameKind::Xc3, GameKind::Xc1] {
            let mut config = LauncherConfig::default();
            config
                .game_backends
                .insert(game.id().to_string(), "proton".into());
            let choice = config.execution_mode(game, true);
            assert_eq!(choice.backend, BackendId::NativeLinux, "{game}");
            assert_eq!(choice.source, ExecutionModeSource::Explicit, "{game}");
            let notice = choice.notice.expect("the unsupported mode is reported");
            assert!(notice.contains("no Windows/Zig target"), "{notice}");
        }
    }
}
