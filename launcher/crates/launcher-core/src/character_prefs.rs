// SPDX-License-Identifier: GPL-3.0-or-later
//! Xenoblade X character appearance preferences.
//!
//! The launcher stores one integer percentage per character in the title-specific `[xcx]` section
//! of `nxrt.ini`. The key is `body_<pc_id>_bust` for a party id (1 to 22) and `body_avatar_bust`
//! for the Avatar. A key holds the percentage the runtime applies to the character's original
//! bust-scale vector; it never holds a name, a FaceID, a model path or a value in another
//! language.
//!
//! The value range is 70 to 140. A missing key means 100, which is the original appearance. The
//! writer changes only the edited keys: comments, unknown keys, other sections and line endings in
//! `nxrt.ini` stay as they are. Keys for a character that the current data no longer marks as
//! eligible are ignored by the reader and are not applied.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::writer::Ini;
use crate::xcx_character::PcId;

/// The `nxrt.ini` section that holds XBX character appearance preferences.
pub const SECTION: &str = "xcx";
/// The smallest percentage the launcher writes for one character.
pub const MIN_PERCENT: u8 = 70;
/// The largest percentage the launcher writes for one character.
pub const MAX_PERCENT: u8 = 140;
/// The percentage that keeps the character's original appearance.
pub const ORIGINAL_PERCENT: u8 = 100;

const KEY_PREFIX: &str = "body_";
const KEY_SUFFIX: &str = "_bust";
const AVATAR_KEY: &str = "body_avatar_bust";

/// True when an id is a canonical XBX character id: the Avatar (0) or a party row (1 to 22).
pub fn is_canonical_pc_id(pc_id: PcId) -> bool {
    pc_id.is_avatar() || pc_id.is_party()
}

/// The `nxrt.ini` key for one character's bust preference.
pub fn bust_key(pc_id: PcId) -> String {
    if pc_id.is_avatar() {
        AVATAR_KEY.to_string()
    } else {
        format!("{KEY_PREFIX}{}{KEY_SUFFIX}", pc_id.get())
    }
}

/// Read a canonical character id from a `[xcx]` key. A key for any other id, or a key with a
/// different shape, is not a bust preference.
pub fn parse_bust_key(key: &str) -> Option<PcId> {
    if key == AVATAR_KEY {
        return Some(PcId::AVATAR);
    }
    let digits = key.strip_prefix(KEY_PREFIX)?.strip_suffix(KEY_SUFFIX)?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let pc_id = PcId::new(digits.parse::<u32>().ok()?);
    pc_id.is_party().then_some(pc_id)
}

/// Clamp a user or file value to the accepted range.
pub fn clamp_percent(value: i64) -> u8 {
    value.clamp(i64::from(MIN_PERCENT), i64::from(MAX_PERCENT)) as u8
}

/// Validate a value for writing. The error text is user visible.
pub fn validate_percent(value: i64) -> Result<u8, String> {
    if (i64::from(MIN_PERCENT)..=i64::from(MAX_PERCENT)).contains(&value) {
        Ok(value as u8)
    } else {
        Err(format!(
            "{value} is outside the accepted range {MIN_PERCENT} to {MAX_PERCENT}"
        ))
    }
}

/// The percentages read from one configuration file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BustPrefs {
    values: BTreeMap<PcId, u8>,
}

impl BustPrefs {
    /// Build a preference set from explicit pairs. Values are clamped to the accepted range.
    pub fn from_rows(rows: impl IntoIterator<Item = (PcId, u8)>) -> Self {
        let values = rows
            .into_iter()
            .filter(|(pc_id, _)| is_canonical_pc_id(*pc_id))
            .map(|(pc_id, percent)| (pc_id, clamp_percent(i64::from(percent))))
            .collect();
        Self { values }
    }

    /// The percentage for one character. A missing key is the original appearance.
    pub fn percent(&self, pc_id: PcId) -> u8 {
        self.values.get(&pc_id).copied().unwrap_or(ORIGINAL_PERCENT)
    }

    /// True when the character keeps its original appearance.
    pub fn is_original(&self, pc_id: PcId) -> bool {
        self.percent(pc_id) == ORIGINAL_PERCENT
    }

    /// Every stored preference, in canonical id order.
    pub fn iter(&self) -> impl Iterator<Item = (PcId, u8)> + '_ {
        self.values
            .iter()
            .map(|(pc_id, percent)| (*pc_id, *percent))
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

/// Read the character preferences from `nxrt.ini`.
///
/// A missing or unreadable file, a missing key, a non-integer value or a key that does not name a
/// canonical character all mean the original appearance for that character. An integer outside
/// the accepted range is clamped, so a hand-edited file cannot drive the runtime past the range
/// the page offers.
pub fn read_bust_prefs(nxrt_ini: &Path) -> BustPrefs {
    let text = fs::read_to_string(nxrt_ini).unwrap_or_default();
    let ini = Ini::parse(&text);
    let mut values = BTreeMap::new();
    for (name, value) in ini.all() {
        let Some((section, key)) = name.split_once('.') else {
            continue;
        };
        if section != SECTION {
            continue;
        }
        let Some(pc_id) = parse_bust_key(key) else {
            continue;
        };
        let Ok(percent) = value.trim().parse::<i64>() else {
            continue;
        };
        values.insert(pc_id, clamp_percent(percent));
    }
    BustPrefs { values }
}

/// A preference file could not be written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CharacterPrefsError {
    InvalidPercent { pc_id: PcId, percent: u8 },
    NonCanonical(PcId),
    Io { path: PathBuf, message: String },
}

impl fmt::Display for CharacterPrefsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CharacterPrefsError::InvalidPercent { pc_id, percent } => write!(
                f,
                "character {pc_id}: {percent} is outside the accepted range {MIN_PERCENT} to {MAX_PERCENT}"
            ),
            CharacterPrefsError::NonCanonical(pc_id) => {
                write!(f, "character {pc_id} is not a canonical XBX character id")
            }
            CharacterPrefsError::Io { path, message } => {
                write!(f, "cannot write {}: {message}", path.display())
            }
        }
    }
}

impl std::error::Error for CharacterPrefsError {}

/// Write the supplied character preferences and leave every other byte of `nxrt.ini` unchanged.
///
/// Every value is validated before the file is touched. An unknown character id is refused rather
/// than written, because the page only edits canonical ids. An empty update list is a no-op.
pub fn write_bust_prefs(
    nxrt_ini: &Path,
    updates: &BTreeMap<PcId, u8>,
) -> Result<(), CharacterPrefsError> {
    if updates.is_empty() {
        return Ok(());
    }
    let mut prepared = Vec::with_capacity(updates.len());
    for (pc_id, percent) in updates {
        if !is_canonical_pc_id(*pc_id) {
            return Err(CharacterPrefsError::NonCanonical(*pc_id));
        }
        validate_percent(i64::from(*percent)).map_err(|_| CharacterPrefsError::InvalidPercent {
            pc_id: *pc_id,
            percent: *percent,
        })?;
        prepared.push((*pc_id, *percent));
    }

    let original = match fs::read_to_string(nxrt_ini) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(CharacterPrefsError::Io {
                path: nxrt_ini.to_path_buf(),
                message: error.to_string(),
            })
        }
    };
    let mut ini = Ini::parse(&original);
    for (pc_id, percent) in prepared {
        ini.set(SECTION, &bust_key(pc_id), &percent.to_string());
    }
    let text = ini.to_text();
    if text != original || !nxrt_ini.exists() {
        write_atomic(nxrt_ini, &text)?;
    }
    Ok(())
}

fn write_atomic(path: &Path, text: &str) -> Result<(), CharacterPrefsError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| CharacterPrefsError::Io {
            path: parent.to_path_buf(),
            message: error.to_string(),
        })?;
    }
    let temp = PathBuf::from(format!("{}.tmp", path.display()));
    fs::write(&temp, text).map_err(|error| CharacterPrefsError::Io {
        path: temp.clone(),
        message: error.to_string(),
    })?;
    fs::rename(&temp, path).map_err(|error| {
        let _ = fs::remove_file(&temp);
        CharacterPrefsError::Io {
            path: path.to_path_buf(),
            message: error.to_string(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xcx-character-prefs-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("clock")
                    .as_nanos()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }

        fn ini(&self) -> PathBuf {
            self.0.join("nxrt.ini")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_missing_file_means_the_original_appearance() {
        let dir = TempDir::new("missing");
        let prefs = read_bust_prefs(&dir.ini());
        assert!(prefs.is_empty());
        assert_eq!(prefs.percent(PcId::AVATAR), ORIGINAL_PERCENT);
        assert_eq!(prefs.percent(PcId::new(11)), ORIGINAL_PERCENT);
        assert!(prefs.is_original(PcId::new(21)));
    }

    #[test]
    fn keys_are_read_by_canonical_id_only_in_the_xcx_section() {
        let dir = TempDir::new("read");
        fs::write(
            dir.ini(),
            "[system]\nlanguage = Japanese\n\n[xcx]\nbody_avatar_bust = 120\nbody_11_bust = 105\n\
             body_13_bust = 70\nbody_50_bust = 130\nbody_11_scale = 110\nfuture_key = 7\n\n\
             [xc2]\nbody_11_bust = 30\n",
        )
        .expect("fixture");
        let prefs = read_bust_prefs(&dir.ini());
        assert_eq!(prefs.percent(PcId::AVATAR), 120);
        assert_eq!(prefs.percent(PcId::new(11)), 105);
        assert_eq!(prefs.percent(PcId::new(13)), 70);
        assert_eq!(
            prefs.percent(PcId::new(50)),
            ORIGINAL_PERCENT,
            "row 50 is not a canonical id"
        );
        assert_eq!(
            prefs.percent(PcId::new(11)),
            105,
            "the [xc2] key must not win"
        );
        assert_eq!(prefs.percent(PcId::new(14)), ORIGINAL_PERCENT);
    }

    #[test]
    fn written_values_clamp_and_non_integer_values_mean_the_original() {
        let dir = TempDir::new("clamp");
        fs::write(
            dir.ini(),
            "[xcx]\nbody_11_bust = 5\nbody_13_bust = 999\nbody_14_bust = wide\n",
        )
        .expect("fixture");
        let prefs = read_bust_prefs(&dir.ini());
        assert_eq!(prefs.percent(PcId::new(11)), MIN_PERCENT);
        assert_eq!(prefs.percent(PcId::new(13)), MAX_PERCENT);
        assert_eq!(prefs.percent(PcId::new(14)), ORIGINAL_PERCENT);
    }

    #[test]
    fn writing_one_character_preserves_comments_and_other_sections() {
        let dir = TempDir::new("write");
        let original = "# player notes\r\n[system]\r\nlanguage = Japanese\r\n\r\n[xcx]\r\n\
                        ; keep this comment\r\nfuture_key = 7\r\nbody_13_bust = 120\r\n\r\n\
                        [xc2]\r\nbody_11_bust = 30\r\n";
        fs::write(dir.ini(), original).expect("fixture");
        let updates = BTreeMap::from([(PcId::new(11), 105), (PcId::new(13), 100)]);
        write_bust_prefs(&dir.ini(), &updates).expect("write");
        let text = fs::read_to_string(dir.ini()).expect("read back");
        assert!(text.contains("# player notes\r\n"));
        assert!(text.contains("; keep this comment\r\n"));
        assert!(text.contains("future_key = 7\r\n"));
        assert!(text.contains("body_11_bust = 105\r\n"));
        assert!(text.contains("body_13_bust = 100\r\n"));
        assert!(text.contains("[xc2]\r\nbody_11_bust = 30\r\n"));
        let prefs = read_bust_prefs(&dir.ini());
        assert_eq!(prefs.percent(PcId::new(11)), 105);
        assert_eq!(prefs.percent(PcId::new(13)), ORIGINAL_PERCENT);
    }

    #[test]
    fn an_invalid_value_is_refused_without_touching_the_file() {
        let dir = TempDir::new("refuse");
        let original = "[xcx]\nbody_11_bust = 105\n";
        fs::write(dir.ini(), original).expect("fixture");
        let updates = BTreeMap::from([(PcId::new(13), 69)]);
        assert!(write_bust_prefs(&dir.ini(), &updates).is_err());
        assert_eq!(fs::read_to_string(dir.ini()).expect("read back"), original);
        let unknown = BTreeMap::from([(PcId::new(50), 100)]);
        assert!(write_bust_prefs(&dir.ini(), &unknown).is_err());
        assert_eq!(fs::read_to_string(dir.ini()).expect("read back"), original);
    }

    #[test]
    fn key_and_range_helpers_round_trip_the_contract() {
        assert_eq!(bust_key(PcId::new(0)), "body_avatar_bust");
        assert_eq!(bust_key(PcId::new(22)), "body_22_bust");
        assert_eq!(parse_bust_key("body_avatar_bust"), Some(PcId::AVATAR));
        assert_eq!(parse_bust_key("body_22_bust"), Some(PcId::new(22)));
        assert_eq!(parse_bust_key("body_0_bust"), None);
        assert_eq!(parse_bust_key("body_23_bust"), None);
        assert_eq!(parse_bust_key("body__bust"), None);
        assert_eq!(parse_bust_key("body_11_scale"), None);
        assert_eq!(clamp_percent(-1), MIN_PERCENT);
        assert_eq!(clamp_percent(100), ORIGINAL_PERCENT);
        assert_eq!(clamp_percent(141), MAX_PERCENT);
        assert!(validate_percent(69).is_err());
        assert_eq!(validate_percent(70), Ok(70));
        assert_eq!(validate_percent(140), Ok(140));
    }
}
