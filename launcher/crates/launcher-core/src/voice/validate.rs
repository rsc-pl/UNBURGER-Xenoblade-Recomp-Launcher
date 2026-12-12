// SPDX-License-Identifier: GPL-3.0-or-later
//! Voice subtitle pack validation.
//!
//! Upstream validates only that `cues` is a non-empty object. The launcher keeps that rule and
//! adds the checks the upstream documentation already promises, so a malformed pack fails at
//! import time with a clear message instead of producing empty cards in-game:
//!
//! * top-level document is a JSON object;
//! * `cues` is a non-empty object and every cue carries `speaker_id` (integer) and `text_full`
//!   (string); optional `priority` is `0..=3`, `tag` is a string, `duration_sec` is a number and
//!   `text_compact` is a string;
//! * `speakers`, when present, is an object whose entries carry a non-empty `name` string;
//! * an optional `format_version` / `schema_version` (top level or `meta`) selects the schema.
//!   Version 1 (also written as `1.0`, `1.x` or `v1`) is supported; a higher major version is
//!   rejected as incompatible instead of being imported half-working.
//!
//! `meta.pack_version` is the *pack release* (for example `1.3`), not the schema version, and is
//! reported as metadata only.

use std::fs;
use std::path::Path;

use serde_json::{Map, Value};

use super::VoiceError;

/// Schema version understood by this launcher. A pack without an explicit version is treated as
/// version 1 because that is the only format upstream has ever produced.
pub const SUPPORTED_FORMAT_VERSION: u32 = 1;

/// A text pack is small (the official UNBURGER pack is under 3 MB); the cap leaves room for
/// large community packs but refuses an accidental binary or an archive bomb.
pub const MAX_PACK_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_CUES: usize = 1_000_000;
pub const MAX_SPEAKERS: usize = 100_000;
const MAX_DISPLAY_NAME_CHARS: usize = 64;

/// Facts extracted from one validated pack. Counts are the actual object lengths, not estimates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackMetadata {
    pub display_name: Option<String>,
    pub language: Option<String>,
    pub pack_version: Option<String>,
    pub format_version: u32,
    pub cues: usize,
    pub speakers: usize,
}

impl PackMetadata {
    /// `meta.display_name`, or `None` when the pack has no readable label.
    pub fn label(&self) -> Option<&str> {
        self.display_name.as_deref()
    }
}

/// Read and validate a pack from disk. The file name is only used in error messages.
pub fn validate_pack_file(path: &Path) -> Result<PackMetadata, VoiceError> {
    let size = fs::metadata(path)
        .map_err(|error| VoiceError::Io(error.to_string()))?
        .len();
    if size > MAX_PACK_BYTES {
        return Err(VoiceError::TooLarge(format!(
            "{} is {size} bytes (max {MAX_PACK_BYTES})",
            path.display()
        )));
    }
    let bytes = fs::read(path).map_err(|error| VoiceError::Io(error.to_string()))?;
    validate_pack_bytes(&path.display().to_string(), &bytes)
}

/// Validate one UTF-8 JSON document. `file` is a display name used in error messages.
pub fn validate_pack_bytes(file: &str, bytes: &[u8]) -> Result<PackMetadata, VoiceError> {
    if bytes.len() as u64 > MAX_PACK_BYTES {
        return Err(VoiceError::TooLarge(format!(
            "{file} is {} bytes (max {MAX_PACK_BYTES})",
            bytes.len()
        )));
    }
    let bytes = strip_utf8_bom(bytes);
    let value: Value = serde_json::from_slice(bytes).map_err(|error| VoiceError::InvalidJson {
        file: file.to_string(),
        message: format!(
            "line {}, column {}: {}",
            error.line(),
            error.column(),
            error
        ),
    })?;
    let root = value.as_object().ok_or_else(|| VoiceError::MissingField {
        file: file.to_string(),
        field: "top-level JSON object".into(),
    })?;

    let format_version = detect_format_version(file, root)?;
    if format_version != SUPPORTED_FORMAT_VERSION {
        return Err(VoiceError::UnsupportedVersion {
            file: file.to_string(),
            found: format_version,
            supported: SUPPORTED_FORMAT_VERSION,
        });
    }

    let cues = root
        .get("cues")
        .ok_or_else(|| VoiceError::MissingField {
            file: file.to_string(),
            field: "cues".into(),
        })?
        .as_object()
        .ok_or_else(|| VoiceError::InvalidField {
            file: file.to_string(),
            field: "cues".into(),
            message: "expected an object keyed by Wwise event name or cue id".into(),
        })?;
    if cues.is_empty() {
        return Err(VoiceError::InvalidField {
            file: file.to_string(),
            field: "cues".into(),
            message: "the object is empty; a pack needs at least one cue".into(),
        });
    }
    if cues.len() > MAX_CUES {
        return Err(VoiceError::TooLarge(format!(
            "{file} has {} cues (max {MAX_CUES})",
            cues.len()
        )));
    }
    for (event, cue) in cues {
        validate_cue(file, event, cue)?;
    }

    let speakers = match root.get("speakers") {
        None | Some(Value::Null) => 0,
        Some(value) => {
            let object = value.as_object().ok_or_else(|| VoiceError::InvalidField {
                file: file.to_string(),
                field: "speakers".into(),
                message: "expected an object keyed by voice id".into(),
            })?;
            if object.len() > MAX_SPEAKERS {
                return Err(VoiceError::TooLarge(format!(
                    "{file} has {} speakers (max {MAX_SPEAKERS})",
                    object.len()
                )));
            }
            for (voice_id, speaker) in object {
                validate_speaker(file, voice_id, speaker)?;
            }
            object.len()
        }
    };

    let meta = match root.get("meta") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_object().ok_or_else(|| VoiceError::InvalidField {
            file: file.to_string(),
            field: "meta".into(),
            message: "expected an object".into(),
        })?),
    };
    let display_name = meta
        .and_then(|meta| meta.get("display_name"))
        .and_then(|value| {
            let name = value.as_str()?.trim();
            if name.is_empty() {
                None
            } else {
                Some(name.chars().take(MAX_DISPLAY_NAME_CHARS).collect())
            }
        });
    let language = meta
        .and_then(|meta| meta.get("language"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let pack_version = meta
        .and_then(|meta| meta.get("pack_version"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    Ok(PackMetadata {
        display_name,
        language,
        pack_version,
        format_version,
        cues: cues.len(),
        speakers,
    })
}

fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

fn detect_format_version(file: &str, root: &Map<String, Value>) -> Result<u32, VoiceError> {
    for key in ["format_version", "schema_version"] {
        if let Some(value) = root.get(key) {
            return parse_version(file, key, value);
        }
    }
    if let Some(meta) = root.get("meta").and_then(Value::as_object) {
        for key in ["format_version", "schema_version"] {
            if let Some(value) = meta.get(key) {
                return parse_version(file, &format!("meta.{key}"), value);
            }
        }
    }
    // No explicit version: every pack upstream ever wrote is version 1.
    Ok(SUPPORTED_FORMAT_VERSION)
}

fn parse_version(file: &str, field: &str, value: &Value) -> Result<u32, VoiceError> {
    let number = match value {
        Value::Number(number) => number.as_u64().ok_or_else(|| VoiceError::InvalidField {
            file: file.to_string(),
            field: field.into(),
            message: format!("{number} is not a non-negative integer"),
        })?,
        Value::String(text) => {
            let text = text.trim();
            let digits: String = text
                .strip_prefix('v')
                .unwrap_or(text)
                .chars()
                .take_while(|character| character.is_ascii_digit())
                .collect();
            if digits.is_empty() {
                return Err(VoiceError::InvalidField {
                    file: file.to_string(),
                    field: field.into(),
                    message: format!("{text:?} does not start with a schema version number"),
                });
            }
            digits
                .parse::<u64>()
                .map_err(|_| VoiceError::InvalidField {
                    file: file.to_string(),
                    field: field.into(),
                    message: format!("{text:?} is not a schema version number"),
                })?
        }
        other => {
            return Err(VoiceError::InvalidField {
                file: file.to_string(),
                field: field.into(),
                message: format!("expected an integer or a string, got {other}"),
            })
        }
    };
    u32::try_from(number).map_err(|_| VoiceError::InvalidField {
        file: file.to_string(),
        field: field.into(),
        message: format!("{number} does not fit in a 32-bit schema version"),
    })
}

fn validate_cue(file: &str, event: &str, cue: &Value) -> Result<(), VoiceError> {
    let Some(cue) = cue.as_object() else {
        return Err(VoiceError::InvalidField {
            file: file.to_string(),
            field: format!("cues.{event}"),
            message: "expected an object".into(),
        });
    };
    match cue.get("speaker_id") {
        None => {
            return Err(VoiceError::MissingField {
                file: file.to_string(),
                field: format!("cues.{event}.speaker_id"),
            })
        }
        Some(value) if value.as_i64().is_none() && value.as_u64().is_none() => {
            return Err(VoiceError::InvalidField {
                file: file.to_string(),
                field: format!("cues.{event}.speaker_id"),
                message: "expected an integer voice id".into(),
            })
        }
        Some(_) => {}
    }
    match cue.get("text_full") {
        None => {
            return Err(VoiceError::MissingField {
                file: file.to_string(),
                field: format!("cues.{event}.text_full"),
            })
        }
        Some(Value::String(_)) => {}
        Some(_) => {
            return Err(VoiceError::InvalidField {
                file: file.to_string(),
                field: format!("cues.{event}.text_full"),
                message: "expected a string".into(),
            })
        }
    }
    if let Some(priority) = cue.get("priority") {
        let valid = priority
            .as_i64()
            .is_some_and(|value| (0..=3).contains(&value))
            || priority.as_u64().is_some_and(|value| value <= 3);
        if !valid {
            return Err(VoiceError::InvalidField {
                file: file.to_string(),
                field: format!("cues.{event}.priority"),
                message: "expected an integer between 0 and 3".into(),
            });
        }
    }
    for field in ["tag", "text_compact"] {
        if let Some(value) = cue.get(field) {
            if !value.is_string() && !value.is_null() {
                return Err(VoiceError::InvalidField {
                    file: file.to_string(),
                    field: format!("cues.{event}.{field}"),
                    message: "expected a string".into(),
                });
            }
        }
    }
    if let Some(duration) = cue.get("duration_sec") {
        if !duration.is_number() && !duration.is_null() {
            return Err(VoiceError::InvalidField {
                file: file.to_string(),
                field: format!("cues.{event}.duration_sec"),
                message: "expected a number".into(),
            });
        }
    }
    Ok(())
}

fn validate_speaker(file: &str, voice_id: &str, speaker: &Value) -> Result<(), VoiceError> {
    let Some(speaker) = speaker.as_object() else {
        return Err(VoiceError::InvalidField {
            file: file.to_string(),
            field: format!("speakers.{voice_id}"),
            message: "expected an object".into(),
        });
    };
    match speaker.get("name") {
        None => {
            return Err(VoiceError::MissingField {
                file: file.to_string(),
                field: format!("speakers.{voice_id}.name"),
            })
        }
        Some(Value::String(name)) if !name.trim().is_empty() => {}
        Some(Value::String(_)) => {
            return Err(VoiceError::InvalidField {
                file: file.to_string(),
                field: format!("speakers.{voice_id}.name"),
                message: "the display name is empty".into(),
            })
        }
        Some(_) => {
            return Err(VoiceError::InvalidField {
                file: file.to_string(),
                field: format!("speakers.{voice_id}.name"),
                message: "expected a string".into(),
            })
        }
    }
    for field in ["role", "element", "color_hex"] {
        if let Some(value) = speaker.get(field) {
            if !value.is_string() && !value.is_null() {
                return Err(VoiceError::InvalidField {
                    file: file.to_string(),
                    field: format!("speakers.{voice_id}.{field}"),
                    message: "expected a string".into(),
                });
            }
        }
    }
    if let Some(partner) = speaker.get("partner_id") {
        if partner.as_i64().is_none() && partner.as_u64().is_none() && !partner.is_null() {
            return Err(VoiceError::InvalidField {
                file: file.to_string(),
                field: format!("speakers.{voice_id}.partner_id"),
                message: "expected an integer voice id".into(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal() -> Vec<u8> {
        br#"{"cues":{"voice_01010101_Play":{"speaker_id":1,"text_full":"Line"}}}"#.to_vec()
    }

    #[test]
    fn accepts_the_minimal_upstream_shape() {
        let metadata = validate_pack_bytes("min.json", &minimal()).unwrap();
        assert_eq!(metadata.cues, 1);
        assert_eq!(metadata.speakers, 0);
        assert_eq!(metadata.format_version, 1);
        assert_eq!(metadata.display_name, None);
    }

    #[test]
    fn strips_a_utf8_bom() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(&minimal());
        assert!(validate_pack_bytes("bom.json", &bytes).is_ok());
    }

    #[test]
    fn string_versions_with_a_minor_part_are_version_one() {
        for text in ["1", "1.0", "1.3", "v1"] {
            let json = format!(
                r#"{{"format_version":"{text}","cues":{{"voice_1_Play":{{"speaker_id":1,"text_full":"x"}}}}}}"#
            );
            assert_eq!(
                validate_pack_bytes("v.json", json.as_bytes())
                    .unwrap()
                    .format_version,
                1,
                "{text}"
            );
        }
    }

    #[test]
    fn a_newer_major_version_is_incompatible() {
        let json =
            br#"{"format_version":2,"cues":{"voice_1_Play":{"speaker_id":1,"text_full":"x"}}}"#;
        assert!(matches!(
            validate_pack_bytes("v2.json", json),
            Err(VoiceError::UnsupportedVersion { found: 2, .. })
        ));
    }
}
