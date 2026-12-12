// SPDX-License-Identifier: GPL-3.0-or-later
//! ExeFS code-patch validation and the process boundary that applies patches.
//!
//! Upstream `tools/mods/exefs_patch.py` remains the only implementation that actually applies
//! IPS/IPS32 records and `.pchtxt` byte writes to an NSO copy. Rust only performs the read-only
//! checks needed before a mod is accepted:
//!
//! * IPS / IPS32 framing (`PATCH`..`EOF`, `IPS32`..`EEOF`) and record presence,
//! * the Build ID carried by the IPS filename, matched against the NSO0 module headers,
//! * `.pchtxt` header (`@nsobid-`, `@enabled`, `@stop`) and record presence.
//!
//! The application itself is invoked through [`CommandRunner`], so tests inject a fake runner and
//! no test ever spawns Python. This mirrors `ips.rs` in the UNBURGER provider, but launcher-core
//! cannot depend on that crate (the dependency points the other way).

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::setup::{AdapterCommand, CommandOutput, CommandRunner};

/// Retail 3.0.1 `main` Build ID, 16 hex characters.
pub const RETAIL_BUILD_ID: &str = "8BEF68ED1EEBC24B";
/// Retail 3.0.1 `main` Build ID, 40 hex characters (the form used by IPS filenames).
pub const TARGET_MAIN_BUILD_ID_40: &str = "8bef68ed1eebc24bf7278040e63b83f6e417e2e2";
/// Application title ID shared by the NS1 and NS2 releases.
pub const APP_ID: &str = "0100E95004038000";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpsMagic {
    Ips,
    Ips32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IpsInfo {
    pub build_id: String,
    pub magic: IpsMagic,
    pub records: usize,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PchtxtInfo {
    pub build_id: String,
    pub records: usize,
    pub enabled: bool,
    pub valid: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NsoInfo {
    pub build_id: String,
    pub text_end: u64,
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

pub fn is_hex(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Mirror of `exefs_patch.py:build_id_matches`.
pub fn build_id_matches(patch_build_id: &str, module_build_id: &str) -> bool {
    let patch = patch_build_id.trim().to_ascii_lowercase();
    let module = module_build_id.trim().to_ascii_lowercase();
    if patch.len() < 16 || !is_hex(&patch) || module.len() != 64 || !is_hex(&module) {
        return false;
    }
    if patch == module {
        return true;
    }
    if patch.len() < 64
        && module.starts_with(&patch)
        && module[patch.len()..].bytes().all(|b| b == b'0')
    {
        return true;
    }
    patch.len() >= 40 && module.starts_with(&patch)
}

/// True when the Build ID is the retail 3.0.1 `main` this launcher targets.
pub fn is_target_main(build_id: &str) -> bool {
    build_id_matches(TARGET_MAIN_BUILD_ID_40, build_id)
        || build_id.eq_ignore_ascii_case(RETAIL_BUILD_ID)
}

/// Parse IPS / IPS32 framing without applying anything.
pub fn parse_ips(data: &[u8], build_id_hint: &str) -> Result<IpsInfo, String> {
    let build_id = build_id_hint.trim().to_ascii_lowercase();
    if !is_hex(&build_id) || build_id.len() < 16 {
        return Err(format!(
            "the .ips filename must carry the target Build ID hex (got {build_id_hint:?})"
        ));
    }
    let (magic, offset_len, footer): (IpsMagic, usize, &[u8]) = if data.starts_with(b"IPS32") {
        (IpsMagic::Ips32, 4, b"EEOF")
    } else if data.starts_with(b"PATCH") {
        (IpsMagic::Ips, 3, b"EOF")
    } else {
        return Err(format!(
            "unknown IPS magic {:?}; expected PATCH or IPS32",
            &data[..data.len().min(5)]
        ));
    };

    let mut position = 5usize;
    let mut records = 0usize;
    while position < data.len() {
        if data[position..].starts_with(footer) {
            if records == 0 {
                return Err("the IPS archive contains no patch records".into());
            }
            return Ok(IpsInfo {
                build_id,
                magic,
                records,
                bytes: data.len() as u64,
                sha256: sha256_hex(data),
            });
        }
        if position + offset_len + 2 > data.len() {
            return Err(format!("truncated IPS record at byte {position}"));
        }
        position += offset_len;
        let size = u16::from_be_bytes([data[position], data[position + 1]]) as usize;
        position += 2;
        if size == 0 {
            if position + 3 > data.len() {
                return Err(format!("truncated IPS RLE record at byte {position}"));
            }
            position += 3;
        } else {
            if position + size > data.len() {
                return Err(format!("truncated IPS payload at byte {position}"));
            }
            position += size;
        }
        records += 1;
    }
    Err(format!(
        "missing {} footer in the IPS archive",
        String::from_utf8_lossy(footer)
    ))
}

fn strip_pchtxt_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_quote = false;
    let mut index = 0;
    while index < bytes.len() {
        let ch = bytes[index];
        if ch == b'"' && (index == 0 || bytes[index - 1] != b'\\') {
            in_quote = !in_quote;
        } else if !in_quote
            && (ch == b'#' || (ch == b'/' && index + 1 < bytes.len() && bytes[index + 1] == b'/'))
        {
            return &line[..index];
        }
        index += 1;
    }
    line
}

/// Parse a `.pchtxt` header and count enabled byte records. Application stays in Python.
pub fn parse_pchtxt(text: &str) -> PchtxtInfo {
    let mut build_id = String::new();
    let mut enabled = false;
    let mut records = 0usize;
    for raw in text.lines() {
        let line = strip_pchtxt_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix('@') {
            let lower = rest.to_ascii_lowercase();
            if let Some(value) = lower.strip_prefix("nsobid-") {
                let candidate = value.trim();
                if candidate.len() >= 16 && is_hex(candidate) {
                    build_id = candidate.to_string();
                }
            } else if lower == "enabled" {
                enabled = true;
            } else if lower == "disabled" {
                enabled = false;
            } else if lower == "stop" {
                break;
            }
            continue;
        }
        if enabled && line.split_whitespace().count() >= 2 {
            records += 1;
        }
    }
    PchtxtInfo {
        valid: !build_id.is_empty() && records > 0,
        build_id,
        records,
        enabled,
    }
}

/// Read the 64-hex Build ID and the end of the `.text` section from an NSO0 header.
pub fn read_nso_info(path: &Path) -> Option<NsoInfo> {
    let mut file = File::open(path).ok()?;
    let mut header = [0u8; 0x60];
    file.read_exact(&mut header).ok()?;
    if &header[..4] != b"NSO0" {
        return None;
    }
    let text_mem_offset = u32::from_le_bytes(header[0x14..0x18].try_into().ok()?) as u64;
    let text_size = u32::from_le_bytes(header[0x18..0x1C].try_into().ok()?) as u64;
    let build_id = header[0x40..0x60]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Some(NsoInfo {
        build_id,
        text_end: text_mem_offset.saturating_add(text_size),
    })
}

pub fn read_nso_build_id(path: &Path) -> Option<String> {
    read_nso_info(path).map(|info| info.build_id)
}

/// Build the `exefs_patch.py` invocation. No shell is involved and no archive script is run.
#[allow(clippy::too_many_arguments)]
pub fn exefs_patch_command(
    python: &Path,
    script: &Path,
    vanilla_exefs: &Path,
    mods_root: &Path,
    output_exefs: &Path,
    ini: Option<&Path>,
    app_id: &str,
    dry_run: bool,
) -> AdapterCommand {
    let mut args = vec![
        "-u".to_string(),
        script.to_string_lossy().into_owned(),
        "--exefs".to_string(),
        vanilla_exefs.to_string_lossy().into_owned(),
        "--mods".to_string(),
        mods_root.to_string_lossy().into_owned(),
        "--out".to_string(),
        output_exefs.to_string_lossy().into_owned(),
        "--app-id".to_string(),
        app_id.to_string(),
    ];
    if let Some(ini) = ini {
        args.push("--ini".to_string());
        args.push(ini.to_string_lossy().into_owned());
    }
    if dry_run {
        args.push("--dry-run".to_string());
    }
    AdapterCommand {
        program: python.to_path_buf(),
        args,
        cwd: vanilla_exefs
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")),
        env: Vec::new(),
    }
}

/// Apply the patches through the injected runner. A non-zero exit is a hard failure; the caller
/// never treats a partial state as success.
pub fn apply_exefs_patches(
    runner: &dyn CommandRunner,
    command: &AdapterCommand,
) -> Result<CommandOutput, String> {
    let output = runner.run(command)?;
    if output.status != 0 {
        return Err(format!(
            "exefs_patch.py exited with status {}: {}",
            output.status,
            output.stderr.trim()
        ));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ips_and_ips32_framing_are_validated() {
        let mut ips = b"PATCH".to_vec();
        ips.extend_from_slice(&[0x00, 0x10, 0x00, 0x00, 0x02, 0xaa, 0xbb]);
        ips.extend_from_slice(b"EOF");
        let info = parse_ips(&ips, RETAIL_BUILD_ID).unwrap();
        assert_eq!(info.magic, IpsMagic::Ips);
        assert_eq!(info.records, 1);

        let mut ips32 = b"IPS32".to_vec();
        ips32.extend_from_slice(&[0, 0, 0, 0x20, 0x00, 0x02, 0xaa, 0xbb]);
        ips32.extend_from_slice(b"EEOF");
        let info = parse_ips(&ips32, TARGET_MAIN_BUILD_ID_40).unwrap();
        assert_eq!(info.magic, IpsMagic::Ips32);
        assert_eq!(info.records, 1);
    }

    #[test]
    fn truncated_and_empty_ips_are_rejected() {
        assert!(parse_ips(b"NOPE", RETAIL_BUILD_ID).is_err());
        assert!(parse_ips(b"PATCHEOF", RETAIL_BUILD_ID).is_err());
        let mut truncated = b"PATCH".to_vec();
        truncated.extend_from_slice(&[0, 0, 0x10, 0x00]);
        assert!(parse_ips(&truncated, RETAIL_BUILD_ID).is_err());
    }

    #[test]
    fn pchtxt_header_and_records_are_parsed() {
        let text = "@nsobid-8BEF68ED1EEBC24BF7278040E63B83F6E417E2E2\n@enabled\n00100000 00000001\n@stop\n";
        let info = parse_pchtxt(text);
        assert!(info.valid);
        assert_eq!(info.records, 1);
        assert_eq!(info.build_id, "8bef68ed1eebc24bf7278040e63b83f6e417e2e2");
        assert!(!parse_pchtxt("@disabled\n00100000 00000001\n").valid);
        assert!(!parse_pchtxt("@nsobid-8BEF68ED1EEBC24B\n").valid);
    }

    #[test]
    fn build_id_matching_accepts_40_hex_and_zero_padding_only() {
        let full = "8bef68ed1eebc24bf7278040e63b83f6e417e2e2aabbccddeeff001122334455";
        assert!(build_id_matches(TARGET_MAIN_BUILD_ID_40, full));
        assert!(build_id_matches(
            RETAIL_BUILD_ID,
            &format!("{RETAIL_BUILD_ID}000000000000000000000000000000000000000000000000")
        ));
        assert!(!build_id_matches("8BEF68ED1EEBC24B", full));
        assert!(!build_id_matches(
            "deadbeef1eebc24bf7278040e63b83f6e417e2e2",
            full
        ));
        assert!(is_target_main(full));
    }

    struct FakeRunner {
        status: i32,
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, _command: &AdapterCommand) -> Result<CommandOutput, String> {
            Ok(CommandOutput {
                status: self.status,
                stdout: String::new(),
                stderr: "boom".into(),
            })
        }
    }

    #[test]
    fn exefs_patch_command_targets_the_script_without_a_shell() {
        let command = exefs_patch_command(
            Path::new("/usr/bin/python3"),
            Path::new("/tools/mods/exefs_patch.py"),
            Path::new("/game/exefs"),
            Path::new("/game/mods"),
            Path::new("/game/build/exefs-patched"),
            Some(Path::new("/game/nxrt.ini")),
            APP_ID,
            true,
        );
        assert_eq!(command.program, Path::new("/usr/bin/python3"));
        assert!(command
            .args
            .windows(2)
            .any(|pair| pair[0] == "--exefs" && pair[1] == "/game/exefs"));
        assert!(command.args.iter().any(|arg| arg == "--dry-run"));
        assert!(!command.args.iter().any(|arg| arg == "sh" || arg == "-c"));
        assert!(apply_exefs_patches(&FakeRunner { status: 0 }, &command).is_ok());
        assert!(apply_exefs_patches(&FakeRunner { status: 1 }, &command).is_err());
    }
}
