#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Bounded ELF identity and GNU Build ID parser for Linux ELF executables.

The full file SHA-256 is always the authoritative executable identity. The GNU
Build ID is read from a bounded SHT_NOTE section or PT_NOTE segment: the parser
checks the ELF class, data encoding, note alignment (4 or 8), note type and name,
and the complete descriptor length. An absent, malformed or unsupported note is
reported explicitly instead of returning a guessed byte range.

This module is ELF-specific. PE/COFF images are handled by pe_identity.py.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import struct
import sys

sys.dont_write_bytecode = True

SHT_NOTE = 7
PT_NOTE = 4
NT_GNU_BUILD_ID = 3
ELF_MAGIC = b"\x7fELF"
PE_MAGIC = b"MZ"
MAX_NOTE_REGION = 4 * 1024 * 1024
MAX_NOTE_COUNT = 1024
MAX_NOTESZ = 4096
MAX_DESCSZ = 1024


class ElfParseError(Exception):
    def __init__(self, status: str, reason: str):
        super().__init__(reason)
        self.status = status
        self.reason = reason


def sha256_stream(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def align_up(value: int, alignment: int) -> int:
    return (value + alignment - 1) // alignment * alignment


def _read_exact(handle, offset: int, size: int, total: int) -> bytes:
    if offset < 0 or size < 0 or offset > total or size > total - offset:
        raise ElfParseError("malformed", "ELF structure extends beyond the file end")
    handle.seek(offset)
    data = handle.read(size)
    if len(data) != size:
        raise ElfParseError("malformed", "short read while reading ELF structure")
    return data


def _parse_note_region_endian(handle, total: int, offset: int, size: int, align: int, endian: str, source: str):
    """Parse one bounded note region, returning (notes, errors)."""
    notes = []
    errors = []
    if size < 0 or offset < 0 or offset > total or size > total - offset:
        return notes, ["note region extends beyond the file end"]
    if size > MAX_NOTE_REGION:
        return notes, ["note region is too large to scan"]
    if align not in (4, 8):
        return notes, ["unsupported note alignment %d" % align]
    data = _read_exact(handle, offset, size, total)
    pos = 0
    while pos < size:
        if len(notes) >= MAX_NOTE_COUNT:
            errors.append("too many ELF notes")
            break
        if pos + 12 > size:
            errors.append("truncated ELF note header at offset %d" % (offset + pos))
            break
        namesz, descsz, ntype = struct.unpack_from(endian + "III", data, pos)
        if namesz > MAX_NOTESZ or descsz > MAX_DESCSZ:
            errors.append("ELF note header size is out of bounds at offset %d" % (offset + pos))
            break
        name_start = pos + 12
        if name_start + namesz > size:
            errors.append("truncated ELF note name at offset %d" % (offset + pos))
            break
        name = data[name_start:name_start + namesz].rstrip(b"\x00")
        desc_start = align_up(name_start + namesz, align)
        desc_end = desc_start + descsz
        if desc_end > size:
            errors.append("truncated ELF note descriptor at offset %d" % (offset + pos))
            break
        next_pos = align_up(desc_end, align)
        if next_pos <= pos:
            errors.append("ELF note does not advance at offset %d" % (offset + pos))
            break
        descriptor = data[desc_start:desc_end]
        notes.append({
            "name": name.decode("latin-1"),
            "type": ntype,
            "descsz": descsz,
            "descriptor": descriptor,
            "alignment": align,
            "source": source,
            "offset": offset + pos,
        })
        pos = next_pos
    return notes, errors


def _elf_type_name(value: int) -> str:
    return {0: "NONE", 1: "REL", 2: "EXEC", 3: "DYN", 4: "CORE"}.get(value, "OTHER")


def _machine_name(value: int) -> str:
    return {3: "x86", 40: "arm", 62: "x86-64", 183: "aarch64", 243: "riscv"}.get(value, "")


def identity_from_bytes_view(path: str) -> dict:
    """Parse one ELF file from disk with bounded reads."""
    result = {
        "format": "unknown",
        "platform_namespace": "linux-elf",
        "status": "malformed",
        "reason": "",
        "sha256": "",
        "size": 0,
        "elf_class": "",
        "endianness": "",
        "elf_type": "",
        "machine": 0,
        "machine_name": "",
        "build_id_status": "absent",
        "build_id": None,
        "build_id_length": 0,
        "build_id_note": None,
    }
    try:
        size = os.path.getsize(path)
        result["size"] = size
    except OSError as exc:
        result["status"] = "unsupported"
        result["reason"] = "cannot stat file: %s" % exc
        return result
    try:
        result["sha256"] = sha256_stream(path)
    except OSError as exc:
        result["status"] = "unsupported"
        result["reason"] = "cannot read file: %s" % exc
        return result
    try:
        handle = open(path, "rb")
    except OSError as exc:
        result["status"] = "unsupported"
        result["reason"] = "cannot open file: %s" % exc
        return result
    try:
        with handle:
            head = _read_exact(handle, 0, min(size, 16), size) if size >= 16 else b""
            if len(head) < 4:
                result["status"] = "malformed"
                result["build_id_status"] = "malformed"
                result["reason"] = "file is too short to be an ELF image"
                return result
            if head[:2] == PE_MAGIC:
                result["format"] = "PE/COFF"
                result["platform_namespace"] = "windows-pe-coff"
                result["status"] = "unsupported"
                result["reason"] = "PE/COFF image; use pe_identity.py for Windows PE/COFF identity"
                return result
            if head[:4] != ELF_MAGIC:
                result["format"] = "unknown"
                result["status"] = "unsupported"
                result["reason"] = "not an ELF image (missing ELF magic)"
                return result
            result["format"] = "ELF"
            if len(head) < 16:
                result["status"] = "malformed"
                result["build_id_status"] = "malformed"
                result["reason"] = "truncated ELF identification header"
                return result
            ei_class, ei_data, ei_version = head[4], head[5], head[6]
            if ei_class not in (1, 2):
                result["status"] = "unsupported"
                result["reason"] = "unsupported ELF class %d" % ei_class
                result["build_id_status"] = "unsupported"
                return result
            if ei_data not in (1, 2):
                result["status"] = "unsupported"
                result["reason"] = "unsupported ELF data encoding %d" % ei_data
                result["build_id_status"] = "unsupported"
                return result
            if ei_version != 1:
                result["status"] = "unsupported"
                result["reason"] = "unsupported ELF identification version %d" % ei_version
                result["build_id_status"] = "unsupported"
                return result
            is64 = ei_class == 2
            endian = "<" if ei_data == 1 else ">"
            result["elf_class"] = "ELF64" if is64 else "ELF32"
            result["endianness"] = "little" if ei_data == 1 else "big"
            header_size = 64 if is64 else 52
            if size < header_size:
                result["status"] = "malformed"
                result["build_id_status"] = "malformed"
                result["reason"] = "truncated ELF header"
                return result
            header = _read_exact(handle, 0, header_size, size)
            if is64:
                e_type, e_machine = struct.unpack_from(endian + "HH", header, 16)
                e_version = struct.unpack_from(endian + "I", header, 20)[0]
                e_phoff = struct.unpack_from(endian + "Q", header, 32)[0]
                e_shoff = struct.unpack_from(endian + "Q", header, 40)[0]
                e_ehsize, e_phentsize, e_phnum, e_shentsize, e_shnum = struct.unpack_from(
                    endian + "HHHHH", header, 52
                )
                min_phentsize, min_shentsize = 56, 64
                sh_offset_pos, sh_size_pos, sh_align_pos = 24, 32, 48
                ph_offset_pos, ph_filesz_pos, ph_align_pos = 8, 32, 48
            else:
                e_type, e_machine = struct.unpack_from(endian + "HH", header, 16)
                e_version = struct.unpack_from(endian + "I", header, 20)[0]
                e_phoff = struct.unpack_from(endian + "I", header, 28)[0]
                e_shoff = struct.unpack_from(endian + "I", header, 32)[0]
                e_ehsize, e_phentsize, e_phnum, e_shentsize, e_shnum = struct.unpack_from(
                    endian + "HHHHH", header, 40
                )
                min_phentsize, min_shentsize = 32, 40
                sh_offset_pos, sh_size_pos, sh_align_pos = 16, 20, 32
                ph_offset_pos, ph_filesz_pos, ph_align_pos = 4, 16, 28
            result["elf_type"] = _elf_type_name(e_type)
            result["machine"] = e_machine
            result["machine_name"] = _machine_name(e_machine)
            if e_version != 1:
                result["status"] = "unsupported"
                result["reason"] = "unsupported ELF header version %d" % e_version
                result["build_id_status"] = "unsupported"
                return result
            if e_ehsize < header_size:
                result["status"] = "malformed"
                result["build_id_status"] = "malformed"
                result["reason"] = "ELF header size field is too small"
                return result

            regions = []
            if e_shoff and e_shnum:
                if e_shentsize < min_shentsize:
                    result["status"] = "malformed"
                    result["build_id_status"] = "malformed"
                    result["reason"] = "ELF section header entry size is too small"
                    return result
                if e_shoff > size or e_shnum * e_shentsize > size - e_shoff:
                    result["status"] = "malformed"
                    result["build_id_status"] = "malformed"
                    result["reason"] = "ELF section header table extends beyond the file end"
                    return result
                for index in range(e_shnum):
                    entry = _read_exact(handle, e_shoff + index * e_shentsize, min_shentsize, size)
                    sh_type = struct.unpack_from(endian + "I", entry, 4)[0]
                    if sh_type != SHT_NOTE:
                        continue
                    if is64:
                        sh_offset = struct.unpack_from(endian + "Q", entry, sh_offset_pos)[0]
                        sh_size = struct.unpack_from(endian + "Q", entry, sh_size_pos)[0]
                        sh_align = struct.unpack_from(endian + "Q", entry, sh_align_pos)[0]
                    else:
                        sh_offset = struct.unpack_from(endian + "I", entry, sh_offset_pos)[0]
                        sh_size = struct.unpack_from(endian + "I", entry, sh_size_pos)[0]
                        sh_align = struct.unpack_from(endian + "I", entry, sh_align_pos)[0]
                    regions.append((sh_offset, sh_size, sh_align, "section"))

            if e_phoff and e_phnum:
                if e_phentsize < min_phentsize:
                    result["status"] = "malformed"
                    result["build_id_status"] = "malformed"
                    result["reason"] = "ELF program header entry size is too small"
                    return result
                if e_phoff > size or e_phnum * e_phentsize > size - e_phoff:
                    result["status"] = "malformed"
                    result["build_id_status"] = "malformed"
                    result["reason"] = "ELF program header table extends beyond the file end"
                    return result
                for index in range(e_phnum):
                    entry = _read_exact(handle, e_phoff + index * e_phentsize, min_phentsize, size)
                    p_type = struct.unpack_from(endian + "I", entry, 0)[0]
                    if p_type != PT_NOTE:
                        continue
                    if is64:
                        p_offset = struct.unpack_from(endian + "Q", entry, ph_offset_pos)[0]
                        p_filesz = struct.unpack_from(endian + "Q", entry, ph_filesz_pos)[0]
                        p_align = struct.unpack_from(endian + "Q", entry, ph_align_pos)[0]
                    else:
                        p_offset = struct.unpack_from(endian + "I", entry, ph_offset_pos)[0]
                        p_filesz = struct.unpack_from(endian + "I", entry, ph_filesz_pos)[0]
                        p_align = struct.unpack_from(endian + "I", entry, ph_align_pos)[0]
                    regions.append((p_offset, p_filesz, p_align, "segment"))

            notes = []
            errors = []
            seen_regions = set()
            for offset, length, align, source in regions:
                key = (offset, length, align)
                if key in seen_regions:
                    continue
                seen_regions.add(key)
                region_notes, region_errors = _parse_note_region_endian(
                    handle, size, offset, length, align, endian, source
                )
                notes.extend(region_notes)
                errors.extend(region_errors)

            selected = None
            for note in notes:
                if note["type"] == NT_GNU_BUILD_ID and note["name"] == "GNU":
                    if note["descsz"] <= 0:
                        result["build_id_status"] = "malformed"
                        result["reason"] = "GNU Build ID note has an empty descriptor"
                        result["status"] = "malformed"
                        result["build_id_status"] = "malformed"
                        return result
                    selected = note
                    break

            if selected is not None:
                result["status"] = "ok"
                result["build_id_status"] = "ok"
                result["build_id"] = selected["descriptor"].hex()
                result["build_id_length"] = selected["descsz"]
                result["build_id_note"] = {
                    "name": selected["name"],
                    "type": selected["type"],
                    "descsz": selected["descsz"],
                    "alignment": selected["alignment"],
                    "source": selected["source"],
                }
                return result
            if errors:
                if any("unsupported note alignment" in item for item in errors):
                    result["status"] = "unsupported"
                    result["build_id_status"] = "unsupported"
                    result["reason"] = next(item for item in errors if "unsupported note alignment" in item)
                    return result
                result["status"] = "malformed"
                result["build_id_status"] = "malformed"
                result["reason"] = errors[0]
                return result
            if any(align not in (4, 8) for _offset, _length, align, _source in regions):
                result["status"] = "unsupported"
                result["build_id_status"] = "unsupported"
                result["reason"] = "unsupported ELF note alignment"
                return result
            result["status"] = "ok"
            result["build_id_status"] = "absent"
            result["build_id"] = None
            result["build_id_length"] = 0
            result["reason"] = "no GNU Build ID note"
            return result
    except ElfParseError as exc:
        result["status"] = exc.status
        if exc.status in ("malformed", "unsupported"):
            result["build_id_status"] = exc.status
        result["reason"] = exc.reason
        return result
    except (OSError, struct.error) as exc:
        result["status"] = "malformed"
        result["build_id_status"] = "malformed"
        result["reason"] = "ELF parse failure: %s" % exc
        return result


def elf_identity(path: str) -> dict:
    return identity_from_bytes_view(path)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("path", help="ELF file to inspect")
    args = parser.parse_args()
    try:
        document = elf_identity(args.path)
    except OSError as exc:
        print(json.dumps({
            "format": "unknown",
            "platform_namespace": "linux-elf",
            "status": "unsupported",
            "reason": str(exc),
            "sha256": "",
            "size": 0,
            "build_id_status": "absent",
            "build_id": None,
        }, indent=2, sort_keys=True))
        return 2
    print(json.dumps(document, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
