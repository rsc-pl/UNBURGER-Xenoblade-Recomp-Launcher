// SPDX-License-Identifier: GPL-3.0-or-later
//! NSO0 layout surgery for the XB3 UNBURGER IPS32.
//!
//! The v0.5.0 Switch 2 archive patches five 4-byte call sites **and** injects two code caves
//! that live in the padding between the text and rodata segments. Upstream
//! `tools/mods/exefs_patch.py` maps an IPS offset to `nso_off - 0x100` and requires every record
//! to fall inside a declared segment, so it rejects those two caves:
//!
//! ```text
//! text   dsize 0x1494790
//! gap          0x1494790 .. 0x1495000   (0x870 bytes: the two caves, 612 + 416, fit)
//! rodata mem   0x1495000
//! ```
//!
//! Measured evidence for the offset convention (mem = nso_off - 0x100):
//!
//! * site `0x144c8c0` patches the vanilla `add x1, x21, #0x94` at `0x144c7c0` with a `b` to a
//!   cave that re-executes that instruction and branches back to `0x144c7c4`;
//! * the second cave's last instruction `b #0x144ca4c` resumes right after the re-executed
//!   `mov w8,#0x90; umaddl; ldr` sequence at `0x144ca40`.
//!
//! So the records are correct and the tool's placement rule is the only obstacle. This module
//! performs the narrowest legitimate preparation: it decodes the three NSO0 segments, extends the
//! **text** `dsize` over the unused padding so the caves belong to text, rewrites the segment
//! table (uncompressed, like the upstream patcher) and leaves every byte of image content
//! untouched. The IPS is then applied by the unmodified upstream script.
//!
//! Safety properties:
//!
//! * growth never crosses the next segment's `mem_off`, never enters `bss`, and never overlaps;
//! * each decoded segment is checked against its NSO0 SHA-256 before the rewrite;
//! * a record that cannot be placed inside a segment or that padding cannot reach fails closed;
//! * input that is not a complete NSO0 (missing/short header, non-NSO files in fixtures) is
//!   passed through unchanged, so the caller's behaviour is identical to before for XB2 and for
//!   synthetic ExeFS trees.
//!
//! No third-party dependency is added: the LZ4 block decoder is the same format the upstream
//! fallback implements and is validated against the segment hashes the NSO0 header already
//! carries.

use sha2::{Digest, Sha256};

pub const NSO_MAGIC: &[u8; 4] = b"NSO0";
pub const NSO_HDR_SIZE: usize = 0x100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NsoSegment {
    pub file_off: u32,
    pub mem_off: u32,
    pub dsize: u32,
    pub csize: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NsoHeader {
    /// LZ4 flags, bit *i* for segment *i*.
    pub flags: u32,
    pub segments: [NsoSegment; 3],
    pub bss: u32,
    /// Raw `0x40..0x60` Build ID (64 hex chars), as stored.
    pub build_id: [u8; 32],
}

impl NsoHeader {
    /// Parse the fixed NSO0 header, or `None` when `data` is not a complete NSO0 image.
    pub fn parse(data: &[u8]) -> Option<Self> {
        if data.len() < NSO_HDR_SIZE || &data[..4] != NSO_MAGIC {
            return None;
        }
        let rd32 = |offset: usize| -> u32 {
            u32::from_le_bytes([
                data[offset],
                data[offset + 1],
                data[offset + 2],
                data[offset + 3],
            ])
        };
        let flags = rd32(0x0C);
        let mut segments = [NsoSegment {
            file_off: 0,
            mem_off: 0,
            dsize: 0,
            csize: 0,
        }; 3];
        for (index, segment) in segments.iter_mut().enumerate() {
            let header = 0x10 + 0x10 * index;
            let compressed = 0x60 + 4 * index;
            *segment = NsoSegment {
                file_off: rd32(header),
                mem_off: rd32(header + 4),
                dsize: rd32(header + 8),
                csize: rd32(compressed),
            };
        }
        let bss = rd32(0x3C);
        let mut build_id = [0u8; 32];
        build_id.copy_from_slice(&data[0x40..0x60]);
        Some(Self {
            flags,
            segments,
            bss,
            build_id,
        })
    }

    /// The stored image of one segment, decompressed when its flag says so, verified against the
    /// header SHA-256.
    pub fn segment_image(&self, data: &[u8], index: usize) -> Result<Vec<u8>, String> {
        let segment = self.segments[index];
        let start = segment.file_off as usize;
        let end = start
            .checked_add(segment.csize as usize)
            .ok_or_else(|| format!("segment {index}: compressed range overflows"))?;
        let stored = data
            .get(start..end)
            .ok_or_else(|| format!("segment {index}: stored range is outside the file"))?;
        let raw = if (self.flags >> index) & 1 == 1 {
            lz4_block_decompress(stored, segment.dsize as usize)
                .map_err(|error| format!("segment {index}: {error}"))?
        } else {
            stored.to_vec()
        };
        if raw.len() != segment.dsize as usize {
            return Err(format!(
                "segment {index}: decoded {} bytes, header says {}",
                raw.len(),
                segment.dsize
            ));
        }
        let mut hasher = Sha256::new();
        hasher.update(&raw);
        let expected = &data[0xA0 + index * 0x20..0xC0 + index * 0x20];
        if hasher.finalize().as_slice() != expected {
            return Err(format!(
                "segment {index}: SHA-256 does not match the NSO0 header (refusing to rewrite a modified module)"
            ));
        }
        Ok(raw)
    }
}

/// One raw LZ4 block (no frame header). Mirrors the upstream pure-Python fallback byte for byte,
/// including its error conditions.
pub fn lz4_block_decompress(src: &[u8], expected: usize) -> Result<Vec<u8>, String> {
    let mut dst: Vec<u8> = Vec::with_capacity(expected);
    let mut index = 0usize;
    let length = src.len();
    while index < length {
        let token = src[index];
        index += 1;
        let mut literals = (token >> 4) as usize;
        if literals == 15 {
            loop {
                let byte = *src
                    .get(index)
                    .ok_or_else(|| "truncated literal length".to_string())?;
                index += 1;
                literals += byte as usize;
                if byte != 255 {
                    break;
                }
            }
        }
        let literal_end = index
            .checked_add(literals)
            .filter(|end| *end <= length)
            .ok_or_else(|| "truncated literal run".to_string())?;
        dst.extend_from_slice(&src[index..literal_end]);
        index = literal_end;
        if index >= length {
            break;
        }
        let offset = *src
            .get(index)
            .ok_or_else(|| "truncated match offset".to_string())? as usize
            | ((*src
                .get(index + 1)
                .ok_or_else(|| "truncated match offset".to_string())? as usize)
                << 8);
        index += 2;
        if offset == 0 {
            return Err(format!("bad LZ4 offset 0 at {index}"));
        }
        let mut match_length = (token & 15) as usize;
        if match_length == 15 {
            loop {
                let byte = *src
                    .get(index)
                    .ok_or_else(|| "truncated match length".to_string())?;
                index += 1;
                match_length += byte as usize;
                if byte != 255 {
                    break;
                }
            }
        }
        match_length += 4;
        if offset > dst.len() {
            return Err("LZ4 back-reference before start".to_string());
        }
        let start = dst.len() - offset;
        for index in 0..match_length {
            let byte = dst[start + index];
            dst.push(byte);
        }
    }
    if dst.len() != expected {
        return Err(format!(
            "LZ4 size mismatch: decoded {} bytes, expected {expected}",
            dst.len()
        ));
    }
    Ok(dst)
}

/// The result of preparing a module for the upstream IPS step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WidenedMain {
    /// The rewritten NSO0 (uncompressed, every segment hash recomputed).
    pub bytes: Vec<u8>,
    pub text_dsize_before: u32,
    pub text_dsize_after: u32,
    /// Record ranges that needed the text/rodata padding, as `start..start+len` in NSO offsets.
    pub gap_records: Vec<(u32, u32)>,
}

impl WidenedMain {
    pub fn widened(&self) -> bool {
        self.text_dsize_after > self.text_dsize_before
    }
}

/// Make the IPS records placeable by extending the text `dsize` over unused padding.
///
/// Returns `Ok(None)` when `main` is not a complete NSO0 image (the caller then stages the file
/// unchanged, which is what every synthetic fixture and XB2 module expects).
pub fn widen_text_for_ips(
    main: &[u8],
    records: &[(u32, u32)],
) -> Result<Option<WidenedMain>, String> {
    let Some(header) = NsoHeader::parse(main) else {
        return Ok(None);
    };
    // The IPS offset space is `nso_off - 0x100`.
    let mut required_growth = 0u32;
    let mut gap_records = Vec::new();
    for (offset, length) in records {
        let Some(mem_off) = offset.checked_sub(NSO_HDR_SIZE as u32) else {
            return Err(format!(
                "patch offset 0x{offset:x} targets the NSO header (< 0x{NSO_HDR_SIZE:x})"
            ));
        };
        let end = mem_off
            .checked_add(*length)
            .ok_or_else(|| format!("patch [0x{offset:x}..] overflows the module address space"))?;
        let inside = header.segments.iter().position(|segment| {
            segment.mem_off <= mem_off && end <= segment.mem_off + segment.dsize
        });
        if inside.is_some() {
            continue;
        }
        // Not inside a declared image. The only documented padding is between text and rodata,
        // so the text `dsize` may grow up to (but not over) rodata's `mem_off`. Any other
        // placement would be a guess and is refused.
        let text = header.segments[0];
        let rodata_start = header.segments[1].mem_off;
        let placed = text.mem_off <= mem_off && end <= rodata_start;
        if placed {
            required_growth = required_growth.max(end - text.mem_off);
            gap_records.push((*offset, *offset + *length));
        }
        if !placed {
            return Err(format!(
                "patch [0x{offset:x}..0x{end:x}) fits neither a declared segment nor the text/rodata padding (rodata starts at 0x{rodata_start:x})"
            ));
        }
    }

    let mut images: Vec<Vec<u8>> = (0..3)
        .map(|index| header.segment_image(main, index))
        .collect::<Result<_, _>>()?;

    let text_before = header.segments[0].dsize;
    let text_after = text_before.max(required_growth);
    if text_after > text_before {
        let needed = (text_after - text_before) as usize;
        images[0].extend(std::iter::repeat_n(0u8, needed));
    }

    // Re-emit an uncompressed NSO0, exactly like `exefs_patch.patch_nso_bytes`: flags bits 0..2
    // cleared, segment data concatenated from 0x100, sizes and per-segment digests updated.
    let mut out = Vec::with_capacity(NSO_HDR_SIZE + images.iter().map(Vec::len).sum::<usize>());
    out.extend_from_slice(&main[..NSO_HDR_SIZE]);
    let flags = header.flags & !0x7;
    out[0x0C..0x10].copy_from_slice(&flags.to_le_bytes());
    let mut cursor = NSO_HDR_SIZE as u32;
    for (index, image) in images.iter().enumerate() {
        let segment = header.segments[index];
        let header_offset = 0x10 + 0x10 * index;
        let compressed_offset = 0x60 + 4 * index;
        out[header_offset..header_offset + 4].copy_from_slice(&cursor.to_le_bytes());
        out[header_offset + 4..header_offset + 8].copy_from_slice(&segment.mem_off.to_le_bytes());
        out[header_offset + 8..header_offset + 12]
            .copy_from_slice(&(image.len() as u32).to_le_bytes());
        out[compressed_offset..compressed_offset + 4]
            .copy_from_slice(&(image.len() as u32).to_le_bytes());
        let mut hasher = Sha256::new();
        hasher.update(image);
        out[0xA0 + index * 0x20..0xC0 + index * 0x20].copy_from_slice(&hasher.finalize());
        out.extend_from_slice(image);
        cursor += image.len() as u32;
    }

    Ok(Some(WidenedMain {
        bytes: out,
        text_dsize_before: text_before,
        text_dsize_after: text_after,
        gap_records,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lz4_literals(payload: &[u8]) -> Vec<u8> {
        // One literal-only LZ4 block: token = len<<4 (with the 15 escape when needed) + literals.
        let mut out = Vec::new();
        let mut remaining = payload.len();
        let mut header = Vec::new();
        if remaining < 15 {
            header.push((remaining as u8) << 4);
            remaining = 0;
        } else {
            header.push(0xF0);
            remaining -= 15;
            while remaining >= 255 {
                header.push(255);
                remaining -= 255;
            }
            header.push(remaining as u8);
            remaining = 0;
        }
        assert_eq!(remaining, 0);
        out.extend_from_slice(&header);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn lz4_decoder_handles_literals_and_overlapping_matches() {
        let text = b"xenoblade 3 unburger switch 2 edition".to_vec();
        let block = lz4_literals(&text);
        assert_eq!(lz4_block_decompress(&block, text.len()).unwrap(), text);
        // token 0x13: 1 literal 'A', then offset 1, match length 3+4 = 7 -> "AAAAAAAA"
        let block = vec![0x13, b'A', 0x01, 0x00];
        assert_eq!(
            lz4_block_decompress(&block, 8).unwrap(),
            b"AAAAAAAA".to_vec()
        );
        assert!(lz4_block_decompress(&[0x10, b'A', 0x00, 0x00], 1).is_err());
    }

    fn nso(segments: [&[u8]; 3], mem: [u32; 3], bss: u32) -> Vec<u8> {
        let mut out = vec![0u8; NSO_HDR_SIZE];
        out[..4].copy_from_slice(NSO_MAGIC);
        out[0x0C..0x10].copy_from_slice(&0u32.to_le_bytes()); // no LZ4: fixtures stay readable
        out[0x3C..0x40].copy_from_slice(&bss.to_le_bytes());
        out[0x40..0x60].copy_from_slice(&[0xAB; 32]);
        let mut cursor = NSO_HDR_SIZE as u32;
        for (index, data) in segments.iter().enumerate() {
            let header = 0x10 + 0x10 * index;
            out[header..header + 4].copy_from_slice(&cursor.to_le_bytes());
            out[header + 4..header + 8].copy_from_slice(&mem[index].to_le_bytes());
            out[header + 8..header + 12].copy_from_slice(&(data.len() as u32).to_le_bytes());
            out[0x60 + 4 * index..0x64 + 4 * index]
                .copy_from_slice(&(data.len() as u32).to_le_bytes());
            let mut hasher = Sha256::new();
            hasher.update(data);
            out[0xA0 + index * 0x20..0xC0 + index * 0x20].copy_from_slice(&hasher.finalize());
            out.extend_from_slice(data);
            cursor += data.len() as u32;
        }
        out
    }

    #[test]
    fn text_grows_over_the_padding_and_the_image_content_is_untouched() {
        let text = vec![0x11u8; 0x100];
        let rodata = vec![0x22u8; 0x80];
        let data = vec![0x33u8; 0x40];
        let main = nso([&text, &rodata, &data], [0, 0x200, 0x300], 0x100);

        // Inside text: no growth.
        let inside = widen_text_for_ips(&main, &[(0x110, 4)]).unwrap().unwrap();
        assert!(!inside.widened());
        assert_eq!(inside.text_dsize_before, 0x100);
        assert!(inside.gap_records.is_empty());

        // In the padding after text (mem 0x1A0..0x1C0): growth to 0x1C0, image bytes preserved.
        let padded = widen_text_for_ips(&main, &[(0x2A0, 0x20)])
            .unwrap()
            .unwrap();
        assert!(padded.widened());
        assert_eq!(padded.text_dsize_after, 0x1C0);
        assert_eq!(padded.gap_records, vec![(0x2A0, 0x2C0)]);
        let header = NsoHeader::parse(&padded.bytes).unwrap();
        assert_eq!(header.flags, 0);
        assert_eq!(header.segments[0].dsize, 0x1C0);
        assert_eq!(header.segments[1].mem_off, 0x200);
        let image = header.segment_image(&padded.bytes, 0).unwrap();
        assert_eq!(&image[..0x100], &text[..]);
        assert!(image[0x100..].iter().all(|byte| *byte == 0));
        assert_eq!(header.segment_image(&padded.bytes, 1).unwrap(), rodata);
        assert_eq!(header.segment_image(&padded.bytes, 2).unwrap(), data);
    }

    #[test]
    fn a_record_beyond_the_padding_or_inside_the_last_segment_fails_closed() {
        let main = nso(
            [&[0x11; 0x100], &[0x22; 0x80], &[0x33; 0x40]],
            [0, 0x200, 0x300],
            0x100,
        );
        // mem 0x1F0 + 0x20 crosses rodata's mem_off: refused.
        assert!(widen_text_for_ips(&main, &[(0x2F0, 0x20)]).is_err());
        // mem 0x2C0 is padding between rodata and data, not text padding: refused.
        assert!(widen_text_for_ips(&main, &[(0x3C0, 4)]).is_err());
        // Below the header: refused.
        assert!(widen_text_for_ips(&main, &[(0x40, 4)]).is_err());
    }

    #[test]
    fn a_non_nso_input_is_passed_through_and_a_corrupt_segment_is_refused() {
        assert!(widen_text_for_ips(b"NSO0", &[(0x110, 4)])
            .unwrap()
            .is_none());
        assert!(widen_text_for_ips(b"not a module", &[(0x110, 4)])
            .unwrap()
            .is_none());
        let mut main = nso(
            [&[0x11; 0x100], &[0x22; 0x80], &[0x33; 0x40]],
            [0, 0x200, 0x300],
            0x100,
        );
        main[NSO_HDR_SIZE + 8] ^= 0xFF;
        assert!(widen_text_for_ips(&main, &[(0x110, 4)]).is_err());
    }
}
