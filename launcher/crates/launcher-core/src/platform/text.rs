// SPDX-License-Identifier: GPL-3.0-or-later
//! Strict UTF-8/UTF-16 conversion and Windows command-line quoting.
//!
//! Host paths and child arguments never pass through a lossy conversion. A value that cannot be
//! represented in UTF-16 or UTF-8 is rejected with an explicit error rather than replaced.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConversionError {
    /// A NUL code unit cannot appear in a Windows string.
    Nul,
    /// UTF-16 input contained an unpaired surrogate.
    UnpairedSurrogate,
    /// Host bytes are not valid UTF-8.
    InvalidUtf8,
}

impl fmt::Display for ConversionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConversionError::Nul => f.write_str("string contains a NUL character"),
            ConversionError::UnpairedSurrogate => {
                f.write_str("UTF-16 string has an unpaired surrogate")
            }
            ConversionError::InvalidUtf8 => f.write_str("path is not valid UTF-8"),
        }
    }
}

impl std::error::Error for ConversionError {}

/// Encode UTF-8 text to UTF-16, rejecting an embedded NUL.
pub fn to_wide_strict(text: &str) -> Result<Vec<u16>, ConversionError> {
    if text.contains('\0') {
        return Err(ConversionError::Nul);
    }
    Ok(text.encode_utf16().collect())
}

/// Decode UTF-16 to UTF-8, rejecting unpaired surrogates and embedded NUL code units.
pub fn from_wide_strict(units: &[u16]) -> Result<String, ConversionError> {
    if units.contains(&0) {
        return Err(ConversionError::Nul);
    }
    let mut out = String::with_capacity(units.len());
    for decoded in char::decode_utf16(units.iter().copied()) {
        match decoded {
            Ok(character) => out.push(character),
            Err(_) => return Err(ConversionError::UnpairedSurrogate),
        }
    }
    Ok(out)
}

/// Strict conversion of a host path or argument to UTF-8.
///
/// On Unix the bytes must be valid UTF-8. On Windows the wide form must be well-formed UTF-16
/// without unpaired surrogates. This is the contract used before a path enters a child argv or a
/// manifest/log string; the spawn boundary itself still passes wide values on Windows.
pub fn os_str_to_utf8_strict(value: &OsStr) -> Result<String, ConversionError> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = value.as_bytes();
        if bytes.contains(&0) {
            return Err(ConversionError::Nul);
        }
        std::str::from_utf8(bytes)
            .map(str::to_string)
            .map_err(|_| ConversionError::InvalidUtf8)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let units: Vec<u16> = value.encode_wide().collect();
        from_wide_strict(&units)
    }
    #[cfg(not(any(unix, windows)))]
    {
        value
            .to_str()
            .map(str::to_string)
            .ok_or(ConversionError::InvalidUtf8)
    }
}

pub fn path_to_utf8_strict(path: &Path) -> Result<String, ConversionError> {
    os_str_to_utf8_strict(path.as_os_str())
}

/// Add the Win32 extended-length prefix to an absolute Windows path that reaches 260 UTF-16
/// units. Shorter paths and paths that already use a `\\?\` prefix are returned unchanged.
/// Values passed to child argv, manifests or logs keep the unmodified path.
pub fn win32_api_path(path: &Path) -> Cow<'_, Path> {
    let Some(text) = path.to_str() else {
        return Cow::Borrowed(path);
    };
    if text.starts_with(r"\\?\") {
        return Cow::Borrowed(path);
    }
    if text.encode_utf16().count() < 260 {
        return Cow::Borrowed(path);
    }
    let normalized = text.replace('/', r"\");
    let extended = if let Some(rest) = normalized.strip_prefix(r"\\") {
        if rest.is_empty() {
            return Cow::Borrowed(path);
        }
        format!(r"\\?\UNC\{rest}")
    } else if normalized.len() >= 3
        && normalized.as_bytes()[0].is_ascii_alphabetic()
        && normalized.as_bytes()[1] == b':'
        && normalized.as_bytes()[2] == b'\\'
    {
        format!(r"\\?\{normalized}")
    } else {
        return Cow::Borrowed(path);
    };
    Cow::Owned(PathBuf::from(extended))
}

/// Quote one argument with the CRT/`CommandLineToArgvW` alphabet. Every argument is quoted,
/// matching the always-quoted canonical form.
pub fn quote_windows_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0_usize;
    for character in arg.chars() {
        if character == '\\' {
            backslashes += 1;
        } else if character == '"' {
            for _ in 0..backslashes * 2 + 1 {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(character);
        }
    }
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Build a complete Windows command line from a program and its arguments. No shell is
/// involved; metacharacters and `%` are literal.
pub fn windows_command_line(program: &str, args: &[String]) -> String {
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(quote_windows_arg(program));
    for arg in args {
        parts.push(quote_windows_arg(arg));
    }
    parts.join(" ")
}

/// Parse a Windows command line with the `CommandLineToArgvW`/CRT rules. Used to prove the quoting
/// contract on every host and to parse a peer command line in tests.
pub fn parse_windows_command_line(line: &str) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    let mut args = Vec::new();
    let mut index = 0_usize;
    let length = chars.len();
    while index < length {
        while index < length && (chars[index] == ' ' || chars[index] == '\t') {
            index += 1;
        }
        if index >= length {
            break;
        }
        let mut arg = String::new();
        let mut in_quotes = false;
        while index < length {
            let character = chars[index];
            if character == '\\' {
                let mut count = 0_usize;
                while index < length && chars[index] == '\\' {
                    count += 1;
                    index += 1;
                }
                if index < length && chars[index] == '"' {
                    for _ in 0..count / 2 {
                        arg.push('\\');
                    }
                    if count % 2 == 1 {
                        arg.push('"');
                        index += 1;
                    } else {
                        in_quotes = !in_quotes;
                        index += 1;
                    }
                } else {
                    for _ in 0..count {
                        arg.push('\\');
                    }
                }
            } else if character == '"' {
                if in_quotes && index + 1 < length && chars[index + 1] == '"' {
                    arg.push('"');
                    index += 2;
                } else {
                    in_quotes = !in_quotes;
                    index += 1;
                }
            } else if (character == ' ' || character == '\t') && !in_quotes {
                break;
            } else {
                arg.push(character);
                index += 1;
            }
        }
        args.push(arg);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_round_trip_is_strict() {
        let text = "日本語 パス\\ファイル.exe";
        let wide = to_wide_strict(text).unwrap();
        assert_eq!(from_wide_strict(&wide).unwrap(), text);
        assert_eq!(to_wide_strict("a\0b"), Err(ConversionError::Nul));
        assert_eq!(
            from_wide_strict(&[0xD800]),
            Err(ConversionError::UnpairedSurrogate)
        );
        assert_eq!(from_wide_strict(&[0]), Err(ConversionError::Nul));
    }

    #[test]
    fn extended_prefix_applies_only_to_long_absolute_windows_paths() {
        let short = Path::new(r"C:\Games\Xenoblade");
        assert_eq!(win32_api_path(short), short);

        let long_tail = "segment\\".repeat(40);
        let long = PathBuf::from(format!(r"C:\Games\{long_tail}file.bin"));
        let extended = win32_api_path(&long);
        assert!(extended.to_string_lossy().starts_with(r"\\?\C:\Games\"));
        let extended_path = extended.as_ref().to_path_buf();
        assert_eq!(win32_api_path(&extended_path).as_ref(), extended.as_ref());

        let unc = PathBuf::from(format!(r"\\server\share\{long_tail}file.bin"));
        let extended_unc = win32_api_path(&unc);
        assert!(extended_unc
            .to_string_lossy()
            .starts_with(r"\\?\UNC\server\share\"));

        let relative = PathBuf::from(format!("relative\\{long_tail}file.bin"));
        assert_eq!(win32_api_path(&relative), relative.as_path());
    }

    #[test]
    fn quoting_round_trips_through_the_crt_parser() {
        let args = vec![
            "--exefs".to_string(),
            "C:\\Games\\Xenoblade 2\\exefs\\".to_string(),
            "a\"b".to_string(),
            "日本語 パス".to_string(),
        ];
        let line = windows_command_line("C:\\Program Files\\xenoblade-launcher.exe", &args);
        let mut expected = vec!["C:\\Program Files\\xenoblade-launcher.exe".to_string()];
        expected.extend(args);
        assert_eq!(parse_windows_command_line(&line), expected);
    }
}
