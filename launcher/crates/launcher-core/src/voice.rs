// SPDX-License-Identifier: GPL-3.0-or-later
//! Voice subtitle packs. Packs are pure JSON text keyed by Wwise event names and are read by the
//! game runtime, not by the launcher. They therefore belong to the shared tree: switching from
//! Proton to a future native backend must not require reinstalling or copying them.
//!
//! Facts preserved from upstream v0.3.6:
//! * Location: `<install>/voice_subtitles/<stem>.json`; `[xc2] voice_lang` is the file stem.
//! * Required top-level `cues` object; optional `speakers` and `meta`.
//! * A cue key is a Wwise event name (`voice_########_Play`) or a decimal cue id.
//! * Cue fields: `speaker_id`, `priority` (0–3, default 2), `tag`, `duration_sec`,
//!   `text_full`, optional `text_compact`.
//! * `meta.display_name` is the only metadata field the launcher reads; it labels the selector.
//! * `[xc2] voice_max_lines` defaults to 3; `[xc2] voice_debug` defaults to false.
//!
//! The general manager wraps those facts:
//! * [`validate`] parses a pack and rejects JSON/schema/field problems with a user-visible error.
//! * [`import`] safely extracts a ZIP or a loose `.json`, with the same limits as the mod
//!   importer, and never overwrites an existing stem without an explicit replace request.
//! * [`manager`] lists installed packs, reads/writes `[xc2] voice_subtitles`,
//!   `voice_density` and `voice_lang`, and deletes exactly `voice_subtitles/<stem>.json`.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::storage::SharedLayout;

pub mod import;
pub mod manager;
pub mod session;
pub mod validate;

pub use import::{
    import_json, import_path, import_zip, install_remote_json, ImportOutcome, ImportedPack,
    RemoteImport, MAX_ENTRIES, MAX_UNCOMPRESSED_BYTES, UNBURGER_VOICE_STEM, UNBURGER_VOICE_URL,
};
pub use manager::{
    DeleteResult, VoiceDensity, VoiceManager, VoicePackInfo, VoicePaths, VoiceSettings, VoiceStatus,
};
pub use session::{
    fetch_and_install, VoiceDownloadConfig, VoiceDownloadSession, VoiceDownloadSnapshot,
    VoiceDownloadState, OFFICIAL_VOICE_URL,
};
pub use validate::{
    validate_pack_bytes, validate_pack_file, PackMetadata, SUPPORTED_FORMAT_VERSION,
};

/// The only file extension a pack may use. `voice_lang` is the file stem.
pub const PACK_EXTENSION: &str = "json";
/// The directory name inside the install. Never localized or configurable.
pub const VOICE_DIR: &str = "voice_subtitles";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceLayout {
    pub root: PathBuf,
}

impl VoiceLayout {
    pub fn from_layout(shared: &SharedLayout) -> Self {
        Self {
            root: shared.voice_subtitles.clone(),
        }
    }

    /// `voice_lang` is used verbatim as a file stem; no allow-list of languages exists.
    pub fn pack(&self, language_code: &str) -> PathBuf {
        self.root.join(format!("{language_code}.json"))
    }

    /// True when the code can safely be used as a single file stem (no separators, not `.`/`..`).
    pub fn valid_language_code(code: &str) -> bool {
        !code.is_empty()
            && code != "."
            && code != ".."
            && !code.contains('/')
            && !code.contains('\\')
            && !code.contains('\0')
    }
}

/// Validity facts a pack importer may rely on without parsing the whole document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoicePackFacts {
    pub has_non_empty_cues: bool,
    pub has_speakers: bool,
    pub display_name: Option<String>,
    pub runtime_neutral: bool,
}

/// The format does not encode a platform; every backend reads the same file.
pub fn is_runtime_neutral(_path: &Path) -> bool {
    true
}

/// Every failure the voice manager can report. Each variant carries a message the GUI can show
/// without translating a Rust error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VoiceError {
    Io(String),
    Zip(String),
    InvalidJson {
        file: String,
        message: String,
    },
    MissingField {
        file: String,
        field: String,
    },
    InvalidField {
        file: String,
        field: String,
        message: String,
    },
    UnsupportedVersion {
        file: String,
        found: u32,
        supported: u32,
    },
    UnsafePath(String),
    Symlink(String),
    TooLarge(String),
    Duplicate(String),
    InvalidName(String),
    /// One or more stems already exist and no replace was requested.
    Conflict(Vec<String>),
    NotFound(String),
    UnsafeTarget(String),
    Empty(String),
    UnsupportedType(String),
    Settings(String),
}

impl fmt::Display for VoiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VoiceError::Io(message) => write!(f, "I/O error: {message}"),
            VoiceError::Zip(message) => write!(f, "invalid ZIP archive: {message}"),
            VoiceError::InvalidJson { file, message } => {
                write!(f, "{file} is not valid JSON: {message}")
            }
            VoiceError::MissingField { file, field } => {
                write!(f, "{file} is missing the required field {field}")
            }
            VoiceError::InvalidField {
                file,
                field,
                message,
            } => write!(f, "{file} has an invalid {field}: {message}"),
            VoiceError::UnsupportedVersion {
                file,
                found,
                supported,
            } => write!(
                f,
                "{file} uses voice subtitle format version {found}; this launcher supports version {supported}"
            ),
            VoiceError::UnsafePath(path) => write!(f, "unsafe path in archive: {path}"),
            VoiceError::Symlink(path) => write!(f, "symlink or special file: {path}"),
            VoiceError::TooLarge(message) => {
                write!(f, "voice pack exceeds the safety limit: {message}")
            }
            VoiceError::Duplicate(stem) => {
                write!(f, "more than one imported pack uses the stem {stem:?}")
            }
            VoiceError::InvalidName(name) => write!(f, "invalid voice pack stem: {name:?}"),
            VoiceError::Conflict(stems) => write!(
                f,
                "a voice pack already exists for {}; confirm replace to overwrite",
                stems
                    .iter()
                    .map(|stem| format!("{stem:?}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            VoiceError::NotFound(stem) => write!(
                f,
                "voice pack {stem:?} is not installed in voice_subtitles/"
            ),
            VoiceError::UnsafeTarget(path) => {
                write!(f, "refusing to modify outside voice_subtitles/: {path}")
            }
            VoiceError::Empty(message) => write!(f, "{message}"),
            VoiceError::UnsupportedType(name) => write!(
                f,
                "unsupported file type {name:?}; select a .zip or .json voice subtitle pack"
            ),
            VoiceError::Settings(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for VoiceError {}

#[cfg(test)]
#[path = "voice/tests.rs"]
mod scenario_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_path_is_the_language_stem() {
        let v = VoiceLayout {
            root: PathBuf::from("/g/voice_subtitles"),
        };
        assert_eq!(
            v.pack("zh_hans"),
            PathBuf::from("/g/voice_subtitles/zh_hans.json")
        );
        assert!(VoiceLayout::valid_language_code("en_unburger"));
        assert!(!VoiceLayout::valid_language_code("../escape"));
        assert!(!VoiceLayout::valid_language_code(""));
    }

    #[test]
    fn packs_are_shared_between_backends() {
        let p = crate::storage::StorageLayout::proton_package("/g", "/p");
        let n = crate::storage::StorageLayout::isolated(
            "/g",
            crate::backend::BackendId::NativeLinux,
            crate::runtime::BuildTarget::LinuxGnu,
            "/n",
        );
        assert_eq!(
            VoiceLayout::from_layout(&p.shared).root,
            VoiceLayout::from_layout(&n.shared).root
        );
    }

    #[test]
    fn voice_root_is_outside_the_replaceable_artifact_tree() {
        let native = crate::storage::StorageLayout::isolated(
            "/g",
            crate::backend::BackendId::NativeLinux,
            crate::runtime::BuildTarget::LinuxGnu,
            "/n",
        );
        assert!(native.artifacts_are_isolated());
        assert_eq!(
            native.shared.voice_subtitles,
            PathBuf::from("/g/voice_subtitles")
        );
        assert!(!native
            .shared
            .voice_subtitles
            .starts_with(&native.platform.platform_root));
    }
}
