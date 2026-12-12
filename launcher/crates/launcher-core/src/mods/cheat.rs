// SPDX-License-Identifier: GPL-3.0-or-later
//! Atmosphère DMNT cheat parsing.
//!
//! Cheat files live at `mods/<name>/cheats/<build-id>.txt`. A section is `[Title]` followed by
//! 8-hex words. A section is classified as a static `code` patch only when every record is a
//! Type-0 write into `main .text` below the section end; anything with a runtime operation is a
//! `memory` cheat. That distinction matters: memory cheats apply at runtime, code cheats need a
//! Setup rebuild and can invalidate the `main` module.

use std::collections::BTreeSet;
use std::path::Path;

use super::patch::is_hex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheatKind {
    Memory,
    Code,
}

impl CheatKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            CheatKind::Memory => "memory",
            CheatKind::Code => "code",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheatItem {
    pub title: String,
    pub kind: CheatKind,
    pub enabled: bool,
    pub file: String,
}

const NSO_HEADER_SIZE: u64 = 0x100;

/// Parse every `[Title]` section. `main_text_end` comes from the NSO0 header; zero disables the
/// code/memory distinction for a title because there is no verified target.
pub fn parse_cheat_text(
    text: &str,
    file_name: &str,
    main_text_end: u64,
    enabled_titles: Option<&BTreeSet<String>>,
) -> Vec<CheatItem> {
    let mut out = Vec::new();
    let mut title: Option<String> = None;
    let mut words: Vec<u32> = Vec::new();

    let flush = |title: Option<String>, words: &mut Vec<u32>, out: &mut Vec<CheatItem>| {
        let Some(title) = title else {
            words.clear();
            return;
        };
        if words.is_empty() {
            return;
        }
        let is_code = is_pure_text_write(words, main_text_end);
        let enabled = enabled_titles.is_some_and(|set| set.contains(&title));
        out.push(CheatItem {
            title,
            kind: if is_code {
                CheatKind::Code
            } else {
                CheatKind::Memory
            },
            enabled,
            file: file_name.to_string(),
        });
        words.clear();
    };

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') && line.len() >= 2 {
            flush(title.take(), &mut words, &mut out);
            let candidate = line[1..line.len() - 1].trim();
            if !candidate.is_empty() {
                title = Some(candidate.to_string());
            }
            continue;
        }
        if title.is_none() {
            continue;
        }
        let code = line
            .split('#')
            .next()
            .unwrap_or(line)
            .split("//")
            .next()
            .unwrap_or(line);
        for token in code.split_whitespace() {
            if token.len() == 8 && is_hex(token) {
                if let Ok(word) = u32::from_str_radix(token, 16) {
                    words.push(word);
                }
            }
        }
    }
    flush(title, &mut words, &mut out);
    out
}

fn is_pure_text_write(words: &[u32], main_text_end: u64) -> bool {
    if words.is_empty() || main_text_end == 0 {
        return false;
    }
    let mut index = 0usize;
    let mut wrote = false;
    while index < words.len() {
        let word = words[index];
        if (word >> 28) & 0xF != 0 {
            return false;
        }
        let width = (word >> 24) & 0xF;
        let region = (word >> 20) & 0xF;
        let need = if width == 8 { 4 } else { 3 };
        if !matches!(width, 1 | 2 | 4 | 8) || index + need > words.len() {
            return false;
        }
        let address = (((word & 0xFF) as u64) << 32) | words[index + 1] as u64;
        if region != 0 || address >= main_text_end {
            return false;
        }
        wrote = true;
        index += need;
    }
    let _ = NSO_HEADER_SIZE;
    wrote
}

/// Read one cheat file. Missing files yield no titles; an unreadable file is not a crash.
pub fn parse_cheat_file(
    path: &Path,
    main_text_end: u64,
    enabled_titles: Option<&BTreeSet<String>>,
) -> Vec<CheatItem> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    parse_cheat_text(
        &String::from_utf8_lossy(&bytes),
        file_name,
        main_text_end,
        enabled_titles,
    )
}
