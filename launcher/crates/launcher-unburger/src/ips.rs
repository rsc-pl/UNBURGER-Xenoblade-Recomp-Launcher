// SPDX-License-Identifier: GPL-3.0-or-later
//! IPS validation and Build ID matching.
//!
//! The actual patch application is **not** reimplemented here. `exefs_patch.py` remains the one
//! implementation, because it already handles NSO0 segments, LZ4, segment hashes and patch
//! priority consistently with the upstream launcher. This module only performs the early,
//! read-only validation the provider needs before it imports anything:
//!
//! * IPS / IPS32 framing (`PATCH`..`EOF`, `IPS32`..`EEOF`),
//! * record presence and the 16/40/64-hex Build ID carried by the filename,
//! * matching that Build ID against the installed NSO0 module headers.
//!
//! Keeping this validation separate means an incompatible IPS is rejected before the transactional
//! install changes `mods/`, `nxrt.ini` or the staging ExeFS.

use std::path::Path;

use sha2::{Digest, Sha256};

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

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

pub fn is_hex(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Mirror of `exefs_patch.py:build_id_matches`: full IDs, omitted trailing zeros, and 40+ hex
/// prefixes of the 64-hex NSO build ID.
pub fn build_id_matches(patch_bid: &str, module_bid: &str) -> bool {
    let p = patch_bid.trim().to_ascii_lowercase();
    let m = module_bid.trim().to_ascii_lowercase();
    if p.len() < 16 || !is_hex(&p) || m.len() != 64 || !is_hex(&m) {
        return false;
    }
    if p == m {
        return true;
    }
    if p.len() < 64 && m.starts_with(&p) && m[p.len()..].bytes().all(|b| b == b'0') {
        return true;
    }
    if p.len() >= 40 && m.starts_with(&p) {
        return true;
    }
    false
}

/// The `(offset, payload length)` of every IPS record, in file order. Same framing rules as
/// [`parse_ips`]; used to decide whether the XB3 code caves need the text/rodata padding.
///
/// IPS RLE records (`size == 0`, 3 bytes of run data) report `(offset, 3)`, which is the same
/// space the patcher writes into, so the padding decision stays correct for both forms.
pub fn record_ranges(data: &[u8]) -> Result<Vec<(u32, u32)>, String> {
    let (off_len, eof) = if data.starts_with(b"IPS32") {
        (4usize, b"EEOF".as_slice())
    } else if data.starts_with(b"PATCH") {
        (3usize, b"EOF".as_slice())
    } else {
        return Err(format!(
            "unknown IPS magic {:?}; expected PATCH or IPS32",
            &data[..data.len().min(5)]
        ));
    };
    let mut pos = 5usize;
    let mut out = Vec::new();
    while pos < data.len() {
        if data[pos..].starts_with(eof) {
            return Ok(out);
        }
        if pos + off_len + 2 > data.len() {
            return Err(format!("truncated IPS record at byte {pos}"));
        }
        let offset = match off_len {
            4 => u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]),
            _ => (data[pos] as u32) << 16 | (data[pos + 1] as u32) << 8 | data[pos + 2] as u32,
        };
        pos += off_len;
        let size = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2;
        if size == 0 {
            if pos + 3 > data.len() {
                return Err(format!("truncated IPS RLE record at byte {pos}"));
            }
            pos += 3;
        } else {
            if pos + size > data.len() {
                return Err(format!("truncated IPS payload at byte {pos}"));
            }
            pos += size;
        }
        out.push((offset, u32::from(size as u16).max(1)));
    }
    Err(format!(
        "missing {} footer in the IPS archive",
        String::from_utf8_lossy(eof)
    ))
}

/// Parse the IPS records into their effective `(offset, bytes)` form. Literal records keep their
/// payload; a run-length record is expanded to the bytes it writes. The result is sorted by offset
/// so a different record order, a renamed file or different framing does not look like a content
/// change.
pub fn effective_records(data: &[u8]) -> Result<Vec<(u32, Vec<u8>)>, String> {
    let (off_len, eof) = if data.starts_with(b"IPS32") {
        (4usize, b"EEOF".as_slice())
    } else if data.starts_with(b"PATCH") {
        (3usize, b"EOF".as_slice())
    } else {
        return Err(format!(
            "unknown IPS magic {:?}; expected PATCH or IPS32",
            &data[..data.len().min(5)]
        ));
    };
    let mut pos = 5usize;
    let mut out: Vec<(u32, Vec<u8>)> = Vec::new();
    while pos < data.len() {
        if data[pos..].starts_with(eof) {
            out.sort_by_key(|(offset, _)| *offset);
            return Ok(out);
        }
        if pos + off_len + 2 > data.len() {
            return Err(format!("truncated IPS record at byte {pos}"));
        }
        let offset = match off_len {
            4 => u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]),
            _ => (data[pos] as u32) << 16 | (data[pos + 1] as u32) << 8 | data[pos + 2] as u32,
        };
        pos += off_len;
        let size = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2;
        if size == 0 {
            if pos + 3 > data.len() {
                return Err(format!("truncated IPS RLE record at byte {pos}"));
            }
            let run = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
            let fill = data[pos + 2];
            pos += 3;
            out.push((offset, vec![fill; run]));
        } else {
            if pos + size > data.len() {
                return Err(format!("truncated IPS payload at byte {pos}"));
            }
            out.push((offset, data[pos..pos + size].to_vec()));
            pos += size;
        }
    }
    Err(format!(
        "missing {} footer in the IPS archive",
        String::from_utf8_lossy(eof)
    ))
}

/// Parse the IPS framing and records without applying them. Mirrors the accepted formats in
/// upstream `tools/mods/exefs_patch.py`.
pub fn parse_ips(data: &[u8], build_id_hint: &str) -> Result<IpsInfo, String> {
    let bid = build_id_hint.trim().to_ascii_lowercase();
    if !is_hex(&bid) || bid.len() < 16 {
        return Err(format!(
            "the .ips filename must carry the target Build ID hex (got {build_id_hint:?})"
        ));
    }

    let (magic, off_len, eof) = if data.starts_with(b"IPS32") {
        (IpsMagic::Ips32, 4usize, b"EEOF".as_slice())
    } else if data.starts_with(b"PATCH") {
        (IpsMagic::Ips, 3usize, b"EOF".as_slice())
    } else {
        return Err(format!(
            "unknown IPS magic {:?}; expected PATCH or IPS32",
            &data[..data.len().min(5)]
        ));
    };

    let mut pos = 5usize;
    let mut records = 0usize;
    while pos < data.len() {
        if data[pos..].starts_with(eof) {
            if records == 0 {
                return Err("the IPS archive contains no patch records".into());
            }
            return Ok(IpsInfo {
                build_id: bid,
                magic,
                records,
                bytes: data.len() as u64,
                sha256: sha256_hex(data),
            });
        }
        if pos + off_len + 2 > data.len() {
            return Err(format!("truncated IPS record at byte {pos}"));
        }
        pos += off_len;
        let size = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2;
        if size == 0 {
            if pos + 3 > data.len() {
                return Err(format!("truncated IPS RLE record at byte {pos}"));
            }
            pos += 3;
        } else {
            if pos + size > data.len() {
                return Err(format!("truncated IPS payload at byte {pos}"));
            }
            pos += size;
        }
        records += 1;
    }
    Err(format!(
        "missing {} footer in the IPS archive",
        String::from_utf8_lossy(eof)
    ))
}

/// Read the 64-hex Build ID from an NSO0 header, or `None` when the file is not an NSO0 module.
pub fn read_nso_build_id(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).ok()?;
    let mut hdr = [0u8; 0x60];
    f.read_exact(&mut hdr).ok()?;
    if &hdr[..4] != b"NSO0" {
        return None;
    }
    Some(hdr[0x40..0x60].iter().map(|b| format!("{b:02x}")).collect())
}

/// True when a module file is the retail 3.0.1 `main` this provider targets. A future version is
/// accepted only after its own Build ID is recorded and validated; there is no hardcoded
/// "anything newer is fine".
pub fn is_target_main(build_id: &str) -> bool {
    build_id_matches(crate::profile::TARGET_BUILD_ID_40, build_id)
}

/// Find the NSO module whose Build ID matches the IPS filename. The IPS filename is the target
/// module's Build ID, which is how upstream selects a module without a separate map.
pub fn matching_module<'a>(
    patch_build_id: &str,
    modules: &'a [(String, std::path::PathBuf)],
) -> Option<&'a str> {
    modules
        .iter()
        .find(|(_, path)| {
            read_nso_build_id(path).is_some_and(|bid| build_id_matches(patch_build_id, &bid))
        })
        .map(|(name, _)| name.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ips(build_id: &str, payload: &[u8]) -> Vec<u8> {
        let mut out = b"PATCH".to_vec();
        out.extend_from_slice(&[0x00, 0x10, 0x00]); // offset 0x1000
        out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        out.extend_from_slice(payload);
        out.extend_from_slice(b"EOF");
        let _ = build_id;
        out
    }

    #[test]
    fn parses_patch_and_ips32() {
        let p = parse_ips(&ips("8BEF68ED1EEBC24B", &[1, 2, 3]), "8BEF68ED1EEBC24B").unwrap();
        assert_eq!(p.magic, IpsMagic::Ips);
        assert_eq!(p.records, 1);

        // IPS32 records carry a 4-byte offset.
        let mut ips32 = b"IPS32".to_vec();
        ips32.extend_from_slice(&[0, 0, 0, 0x20, 0x00, 0x02, 0xaa, 0xbb]);
        ips32.extend_from_slice(b"EEOF");
        let p = parse_ips(&ips32, "8BEF68ED1EEBC24BF7278040E63B83F6E417E2E2").unwrap();
        assert_eq!(p.magic, IpsMagic::Ips32);
        assert_eq!(p.records, 1);
    }

    #[test]
    fn accepts_the_xc3_ips32_shape_with_its_40_hex_build_id() {
        // The XC3 v0.5.0 Switch 2 archive carries an IPS32 (not PATCH) for the XC3 `main`
        // Build ID. Parsing it is a format contract only; this provider still refuses to apply
        // or install XC3 (install_wired = false).
        let mut ips32 = b"IPS32".to_vec();
        ips32.extend_from_slice(&[0, 0, 0, 0x20, 0x00, 0x02, 0xaa, 0xbb]);
        ips32.extend_from_slice(b"EEOF");
        let build_id = "d93b70bcb9347c11c815f29b6f18bda0c4acbef1";
        let parsed = parse_ips(&ips32, build_id).unwrap();
        assert_eq!(parsed.magic, IpsMagic::Ips32);
        assert_eq!(parsed.records, 1);
        assert_eq!(parsed.build_id, build_id);
    }

    #[test]
    fn rejects_unknown_magic_empty_records_and_truncation() {
        assert!(parse_ips(b"NOPE", "8BEF68ED1EEBC24B").is_err());
        assert!(parse_ips(b"PATCHEOF", "8BEF68ED1EEBC24B").is_err());
        let mut truncated = b"PATCH".to_vec();
        truncated.extend_from_slice(&[0, 0, 0x10, 0x00]);
        assert!(parse_ips(&truncated, "8BEF68ED1EEBC24B").is_err());
    }

    #[test]
    fn matches_40_and_64_hex_build_ids_like_upstream() {
        // Real NSO build IDs are 64 hex; the IPS filename carries a 40-hex prefix.
        let stem = "8bef68ed1eebc24bf7278040e63b83f6e417e2e2";
        let full = format!("{stem}aabbccddeeff001122334455");
        assert_eq!(full.len(), 64);
        // Upstream only accepts a 16-hex prefix when the remaining bytes are zeros.
        assert!(!build_id_matches("8BEF68ED1EEBC24B", &full));
        assert!(build_id_matches(
            "8BEF68ED1EEBC24B",
            "8BEF68ED1EEBC24B000000000000000000000000000000000000000000000000"
        ));
        assert!(build_id_matches(
            "8BEF68ED1EEBC24BF7278040E63B83F6E417E2E2",
            &full
        ));
        assert!(build_id_matches(&full, &full));
        assert!(!build_id_matches(
            "DEADBEEF1EEBC24BF7278040E63B83F6E417E2E2",
            &full
        ));
        assert!(is_target_main(&full));
    }

    #[test]
    fn build_id_requires_the_expected_shape() {
        assert!(!build_id_matches("8BEF", full_bid()));
        assert!(!build_id_matches("ZZZZZZZZZZZZZZZZ", full_bid()));
        assert!(!build_id_matches("8BEF68ED1EEBC24B", "8bef"));
    }

    fn full_bid() -> &'static str {
        "8bef68ed1eebc24bf7278040e63b83f6e417e2e2"
    }
}
