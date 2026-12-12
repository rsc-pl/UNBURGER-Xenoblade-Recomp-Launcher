// SPDX-License-Identifier: GPL-3.0-or-later
//! SHA-256 helpers and the `SHA256SUMS.txt` parser.
//!
//! Setup uses the parser for the pinned package download. Names are plain file names. A duplicate
//! or malformed entry, or an empty document, fails closed so a truncated or hostile document cannot
//! select the wrong hash. The launcher-release channel hashes files with its own streaming reader.

use std::collections::BTreeMap;
use std::fmt;

use sha2::{Digest, Sha256};

/// SHA-256 of a byte slice, lowercase hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

/// Parsed `SHA256SUMS.txt`. Names are plain file names; duplicates and malformed lines fail
/// closed so a truncated or hostile document cannot silently select the wrong hash.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sha256Sums {
    entries: BTreeMap<String, String>,
}

impl Sha256Sums {
    pub fn parse(text: &str) -> Result<Self, ChecksumError> {
        let mut entries = BTreeMap::new();
        for (index, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split_whitespace();
            let Some(hash) = parts.next() else { continue };
            if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(ChecksumError::ChecksumLine(index + 1));
            }
            let Some(name) = parts.next() else {
                return Err(ChecksumError::ChecksumLine(index + 1));
            };
            let name = name.trim_start_matches('*');
            if !asset_name_is_safe(name) {
                return Err(ChecksumError::UnsafeAssetName(name.to_string()));
            }
            let hash = hash.to_ascii_lowercase();
            if entries.insert(name.to_string(), hash).is_some() {
                return Err(ChecksumError::DuplicateChecksum(name.to_string()));
            }
        }
        if entries.is_empty() {
            return Err(ChecksumError::EmptyChecksums);
        }
        Ok(Self { entries })
    }

    pub fn get(&self, asset: &str) -> Option<&str> {
        self.entries.get(asset).map(String::as_str)
    }

    /// The hash for `asset`, or `MissingChecksum`.
    pub fn require(&self, asset: &str) -> Result<String, ChecksumError> {
        self.get(asset)
            .map(str::to_string)
            .ok_or_else(|| ChecksumError::MissingChecksum {
                asset: asset.to_string(),
            })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn asset_name_is_safe(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name != "."
        && !name.starts_with('-')
}

#[derive(Debug)]
pub enum ChecksumError {
    UnsafeAssetName(String),
    ChecksumLine(usize),
    DuplicateChecksum(String),
    EmptyChecksums,
    MissingChecksum { asset: String },
}

impl fmt::Display for ChecksumError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChecksumError::UnsafeAssetName(name) => {
                write!(f, "checksum entry name {name:?} is not a plain file name")
            }
            ChecksumError::ChecksumLine(line) => {
                write!(f, "SHA256SUMS.txt line {line} is not a 64-hex SHA-256 line")
            }
            ChecksumError::DuplicateChecksum(name) => {
                write!(f, "SHA256SUMS.txt lists {name} more than once")
            }
            ChecksumError::EmptyChecksums => f.write_str("SHA256SUMS.txt contains no checksums"),
            ChecksumError::MissingChecksum { asset } => {
                write!(f, "SHA256SUMS.txt has no entry for {asset}")
            }
        }
    }
}

impl std::error::Error for ChecksumError {}
