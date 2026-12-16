// SPDX-License-Identifier: GPL-3.0-or-later
//! Static PE/ELF image identification without executing the image.
//!
//! The Windows toolchain and artifact checks use the PE fields: format (`PE32`/`PE32+`),
//! machine, subsystem, DLL flag, `HIGH_ENTROPY_VA`, file size, imports and exports. Parsing is
//! bounded and never trusts offsets beyond the file.

use std::fmt;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageError {
    NotImage(&'static str),
    Truncated(&'static str),
    Invalid(String),
}

impl fmt::Display for ImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImageError::NotImage(kind) => write!(f, "not a valid {kind} image"),
            ImageError::Truncated(kind) => write!(f, "{kind} image is truncated"),
            ImageError::Invalid(message) => write!(f, "invalid image: {message}"),
        }
    }
}

impl std::error::Error for ImageError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeIdentity {
    /// `PE32+` for an x86-64 optional header, `PE32` otherwise.
    pub format: String,
    pub machine: u16,
    pub subsystem: u16,
    pub is_dll: bool,
    pub high_entropy_va: bool,
    pub size: u64,
    pub imports: Vec<String>,
    pub exports: Vec<String>,
}

impl PeIdentity {
    pub fn machine_hex(&self) -> String {
        format!("0x{:04x}", self.machine)
    }

    pub fn subsystem_name(&self) -> &'static str {
        match self.subsystem {
            0 => "unknown",
            1 => "native",
            2 => "windows",
            3 => "console",
            7 => "posix",
            9 => "windows_ce",
            10 => "efi_application",
            11 => "efi_boot_service_driver",
            12 => "efi_runtime_driver",
            13 => "efi_rom",
            14 => "xbox",
            16 => "windows_boot_application",
            _ => "other",
        }
    }

    pub fn is_pe32_plus_x64(&self) -> bool {
        self.format == "PE32+" && self.machine == 0x8664
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageIdentity {
    Pe(PeIdentity),
    Elf {
        format: String,
        machine: u16,
        size: u64,
    },
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    let slice = bytes.get(offset..offset.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn read_c_string(bytes: &[u8], offset: usize, limit: usize) -> Option<String> {
    let tail = bytes.get(offset..)?;
    let cap = tail.len().min(4096);
    let end = tail[..cap]
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(cap);
    if end == cap && limit > 0 && cap == limit {
        return None;
    }
    Some(String::from_utf8_lossy(&tail[..end]).into_owned())
}

struct Section {
    virtual_address: u32,
    virtual_size: u32,
    raw_size: u32,
    raw_pointer: u32,
}

fn rva_to_offset(sections: &[Section], header_size: u32, rva: u32) -> Option<usize> {
    if rva == 0 {
        return None;
    }
    if rva < header_size {
        return Some(rva as usize);
    }
    for section in sections {
        let span = section.virtual_size.max(section.raw_size);
        if rva >= section.virtual_address
            && (rva as u64) < section.virtual_address as u64 + span as u64
        {
            let delta = rva - section.virtual_address;
            return Some(section.raw_pointer.saturating_add(delta) as usize);
        }
    }
    None
}

/// Parse a PE/COFF image header, export table and import table from a byte slice.
pub fn parse_pe_identity(bytes: &[u8]) -> Result<PeIdentity, ImageError> {
    if bytes.len() < 64 {
        return Err(ImageError::Truncated("PE"));
    }
    if &bytes[0..2] != b"MZ" {
        return Err(ImageError::NotImage("PE"));
    }
    let pe_offset = read_u32(bytes, 0x3c).ok_or(ImageError::Truncated("PE"))? as usize;
    if bytes.get(pe_offset..pe_offset + 4) != Some(b"PE\0\0") {
        return Err(ImageError::NotImage("PE"));
    }
    let coff = pe_offset + 4;
    let machine = read_u16(bytes, coff).ok_or(ImageError::Truncated("PE"))?;
    let section_count = read_u16(bytes, coff + 2).ok_or(ImageError::Truncated("PE"))? as usize;
    if section_count == 0 || section_count > 96 {
        return Err(ImageError::Invalid(format!(
            "unexpected section count {section_count}"
        )));
    }
    let optional_size = read_u16(bytes, coff + 16).ok_or(ImageError::Truncated("PE"))? as usize;
    let characteristics = read_u16(bytes, coff + 18).ok_or(ImageError::Truncated("PE"))?;
    let optional = coff + 20;
    let optional_end = optional
        .checked_add(optional_size)
        .ok_or(ImageError::Truncated("PE"))?;
    if bytes.len() < optional_end || optional_size < 96 {
        return Err(ImageError::Truncated("PE optional header"));
    }
    let magic = read_u16(bytes, optional).ok_or(ImageError::Truncated("PE"))?;
    let (format, directory_start, directory_count_offset) = match magic {
        0x20b => ("PE32+", optional + 112, optional + 108),
        0x10b => ("PE32", optional + 96, optional + 92),
        other => {
            return Err(ImageError::Invalid(format!(
                "unknown optional header magic 0x{other:04x}"
            )))
        }
    };
    let subsystem = read_u16(bytes, optional + 68).ok_or(ImageError::Truncated("PE"))?;
    let dll_characteristics = read_u16(bytes, optional + 70).ok_or(ImageError::Truncated("PE"))?;
    let section_table = optional_end;
    let section_table_end = section_table
        .checked_add(section_count * 40)
        .ok_or(ImageError::Truncated("PE section table"))?;
    if bytes.len() < section_table_end {
        return Err(ImageError::Truncated("PE section table"));
    }
    let mut sections = Vec::with_capacity(section_count);
    for index in 0..section_count {
        let base = section_table + index * 40;
        sections.push(Section {
            virtual_size: read_u32(bytes, base + 8).ok_or(ImageError::Truncated("PE"))?,
            virtual_address: read_u32(bytes, base + 12).ok_or(ImageError::Truncated("PE"))?,
            raw_size: read_u32(bytes, base + 16).ok_or(ImageError::Truncated("PE"))?,
            raw_pointer: read_u32(bytes, base + 20).ok_or(ImageError::Truncated("PE"))?,
        });
    }
    let header_size = read_u32(bytes, optional + 60).ok_or(ImageError::Truncated("PE"))?;
    let directory_count = read_u32(bytes, directory_count_offset)
        .ok_or(ImageError::Truncated("PE"))?
        .min(16) as usize;
    let mut directories = Vec::with_capacity(directory_count);
    for index in 0..directory_count {
        let base = directory_start + index * 8;
        let rva = read_u32(bytes, base).unwrap_or(0);
        let size = read_u32(bytes, base + 4).unwrap_or(0);
        directories.push((rva, size));
    }

    let exports = directories
        .first()
        .and_then(|(rva, _)| parse_exports(bytes, &sections, header_size, *rva))
        .unwrap_or_default();
    let imports = directories
        .get(1)
        .and_then(|(rva, _)| parse_imports(bytes, &sections, header_size, *rva, format == "PE32+"))
        .unwrap_or_default();

    Ok(PeIdentity {
        format: format.to_string(),
        machine,
        subsystem,
        is_dll: characteristics & 0x2000 != 0,
        high_entropy_va: dll_characteristics & 0x0020 != 0,
        size: bytes.len() as u64,
        imports,
        exports,
    })
}

fn parse_exports(
    bytes: &[u8],
    sections: &[Section],
    header_size: u32,
    rva: u32,
) -> Option<Vec<String>> {
    if rva == 0 {
        return None;
    }
    let base = rva_to_offset(sections, header_size, rva)?;
    let name_count = read_u32(bytes, base + 24)? as usize;
    let names_rva = read_u32(bytes, base + 32)?;
    if name_count == 0 || name_count > 65_536 {
        return None;
    }
    let names = rva_to_offset(sections, header_size, names_rva)?;
    let mut out = Vec::with_capacity(name_count.min(1024));
    for index in 0..name_count.min(4096) {
        let Some(name_rva) = read_u32(bytes, names + index * 4) else {
            break;
        };
        let Some(offset) = rva_to_offset(sections, header_size, name_rva) else {
            continue;
        };
        if let Some(name) = read_c_string(bytes, offset, 0) {
            out.push(name);
        }
    }
    Some(out)
}

fn parse_imports(
    bytes: &[u8],
    sections: &[Section],
    header_size: u32,
    rva: u32,
    pe32_plus: bool,
) -> Option<Vec<String>> {
    if rva == 0 {
        return None;
    }
    let mut descriptor = rva_to_offset(sections, header_size, rva)?;
    let mut out = Vec::new();
    for _ in 0..4096 {
        let name_rva = read_u32(bytes, descriptor + 12);
        let first_thunk = read_u32(bytes, descriptor + 16);
        let (Some(name_rva), Some(first_thunk)) = (name_rva, first_thunk) else {
            break;
        };
        if name_rva == 0 && first_thunk == 0 {
            break;
        }
        let dll = rva_to_offset(sections, header_size, name_rva)
            .and_then(|offset| read_c_string(bytes, offset, 0))
            .unwrap_or_default();
        if let Some(thunk_base) = rva_to_offset(sections, header_size, first_thunk) {
            let stride = if pe32_plus { 8 } else { 4 };
            for index in 0..65_536 {
                let offset = thunk_base + index * stride;
                let value = if pe32_plus {
                    read_u64(bytes, offset).unwrap_or(0)
                } else {
                    read_u32(bytes, offset).unwrap_or(0) as u64
                };
                if value == 0 {
                    break;
                }
                let ordinal_bit = if pe32_plus { 1_u64 << 63 } else { 1_u64 << 31 };
                if value & ordinal_bit != 0 {
                    out.push(format!("{dll}!#{}", value & 0xffff));
                    continue;
                }
                let hint_rva = (value & 0x7fff_ffff) as u32;
                let Some(hint_offset) = rva_to_offset(sections, header_size, hint_rva) else {
                    continue;
                };
                if let Some(name) = read_c_string(bytes, hint_offset + 2, 0) {
                    out.push(format!("{dll}!{name}"));
                }
            }
        }
        descriptor += 20;
    }
    Some(out)
}

fn parse_elf_identity(bytes: &[u8], size: u64) -> Result<ImageIdentity, ImageError> {
    if bytes.len() < 20 {
        return Err(ImageError::Truncated("ELF"));
    }
    if &bytes[0..4] != b"\x7fELF" {
        return Err(ImageError::NotImage("ELF"));
    }
    let class = match bytes[4] {
        1 => "ELF32",
        2 => "ELF64",
        _ => return Err(ImageError::Invalid("unknown ELF class".into())),
    };
    let machine = if bytes[5] == 2 {
        u16::from_be_bytes([bytes[18], bytes[19]])
    } else {
        u16::from_le_bytes([bytes[18], bytes[19]])
    };
    Ok(ImageIdentity::Elf {
        format: class.to_string(),
        machine,
        size,
    })
}

/// Identify an image by its magic and header. A missing or unreadable file is an error.
pub fn image_identity_from_path(path: &Path) -> Result<ImageIdentity, ImageError> {
    let bytes = std::fs::read(path).map_err(|error| {
        ImageError::Invalid(format!("could not read {}: {error}", path.display()))
    })?;
    if bytes.starts_with(b"MZ") {
        parse_pe_identity(&bytes).map(ImageIdentity::Pe)
    } else if bytes.starts_with(b"\x7fELF") {
        parse_elf_identity(&bytes, bytes.len() as u64)
    } else {
        Err(ImageError::NotImage("PE/ELF"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal PE32+ x64 console image with no sections, imports or exports.
    fn minimal_pe(machine: u16, subsystem: u16, dll_char: u16, dll: bool) -> Vec<u8> {
        let mut bytes = vec![0_u8; 0x200];
        bytes[0..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&0x80_u32.to_le_bytes());
        bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
        let coff = 0x84;
        bytes[coff..coff + 2].copy_from_slice(&machine.to_le_bytes());
        bytes[coff + 2..coff + 4].copy_from_slice(&1_u16.to_le_bytes());
        bytes[coff + 16..coff + 18].copy_from_slice(&240_u16.to_le_bytes());
        let characteristics: u16 = if dll { 0x2000 | 0x0022 } else { 0x0022 };
        bytes[coff + 18..coff + 20].copy_from_slice(&characteristics.to_le_bytes());
        let optional = coff + 20;
        bytes[optional..optional + 2].copy_from_slice(&0x20b_u16.to_le_bytes());
        bytes[optional + 68..optional + 70].copy_from_slice(&subsystem.to_le_bytes());
        bytes[optional + 70..optional + 72].copy_from_slice(&dll_char.to_le_bytes());
        bytes[optional + 108..optional + 112].copy_from_slice(&16_u32.to_le_bytes());
        let section = optional + 240;
        bytes[section + 8..section + 12].copy_from_slice(&0x100_u32.to_le_bytes());
        bytes[section + 12..section + 16].copy_from_slice(&0x1000_u32.to_le_bytes());
        bytes[section + 16..section + 20].copy_from_slice(&0x100_u32.to_le_bytes());
        bytes[section + 20..section + 24].copy_from_slice(&0x200_u32.to_le_bytes());
        bytes
    }

    #[test]
    fn parses_pe32_plus_characteristics() {
        let bytes = minimal_pe(0x8664, 3, 0x0120, false);
        let identity = parse_pe_identity(&bytes).unwrap();
        assert_eq!(identity.format, "PE32+");
        assert_eq!(identity.machine, 0x8664);
        assert_eq!(identity.machine_hex(), "0x8664");
        assert_eq!(identity.subsystem, 3);
        assert_eq!(identity.subsystem_name(), "console");
        assert!(!identity.is_dll);
        assert!(identity.high_entropy_va);
        assert_eq!(identity.size, 0x200);
        assert!(identity.is_pe32_plus_x64());
    }

    #[test]
    fn rejects_non_pe_inputs() {
        assert!(parse_pe_identity(b"not a pe").is_err());
        assert!(matches!(
            parse_pe_identity(&[0_u8; 64]),
            Err(ImageError::NotImage("PE"))
        ));
    }
}
