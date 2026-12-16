#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Regression tests for the bounded ELF and PE/COFF identity helpers."""
from __future__ import annotations

import hashlib
import pathlib
import struct
import sys
import tempfile

sys.dont_write_bytecode = True
HERE = pathlib.Path(__file__).resolve().parent
SHARED = HERE.parent
if str(SHARED) not in sys.path:
    sys.path.insert(0, str(SHARED))

import elf_identity as ELF  # noqa: E402
import pe_identity as PE  # noqa: E402


def align_up(value: int, alignment: int) -> int:
    return (value + alignment - 1) // alignment * alignment


def note(ntype: int, name: bytes, desc: bytes, alignment: int = 4, endian: str = "<") -> bytes:
    body = struct.pack(endian + "III", len(name), len(desc), ntype) + name
    body += b"\0" * (align_up(len(body), alignment) - len(body))
    body += desc
    body += b"\0" * (align_up(len(body), alignment) - len(body))
    return body


def make_elf(notes: bytes, alignment: int = 4, elf_class: int = 2, endian: str = "<",
             sections: bool = True) -> bytes:
    is64 = elf_class == 2
    header_size = 64 if is64 else 52
    note_offset = header_size
    if sections:
        shoff = note_offset + len(notes)
        total = shoff + (64 if is64 else 40)
    else:
        shoff = 0
        total = note_offset + len(notes) + 16
    data = bytearray(total)
    data[:4] = b"\x7fELF"
    data[4] = elf_class
    data[5] = 1 if endian == "<" else 2
    data[6] = 1
    pack = endian
    struct.pack_into(pack + "H", data, 16, 3)          # ET_DYN
    struct.pack_into(pack + "H", data, 18, 62)         # x86-64
    struct.pack_into(pack + "I", data, 20, 1)
    if is64:
        struct.pack_into(pack + "Q", data, 40, shoff)
        struct.pack_into(pack + "H", data, 52, header_size)
    else:
        struct.pack_into(pack + "I", data, 32, shoff)
        struct.pack_into(pack + "H", data, 40, header_size)
    data[note_offset:note_offset + len(notes)] = notes
    if is64:
        struct.pack_into(pack + "H", data, 58, 64)
        struct.pack_into(pack + "H", data, 60, 1 if sections else 0)
    else:
        struct.pack_into(pack + "H", data, 46, 40)
        struct.pack_into(pack + "H", data, 48, 1 if sections else 0)
    if sections:
        sh = shoff
        struct.pack_into(pack + "I", data, sh + 4, 7)  # SHT_NOTE
        if is64:
            struct.pack_into(pack + "Q", data, sh + 24, note_offset)
            struct.pack_into(pack + "Q", data, sh + 32, len(notes))
            struct.pack_into(pack + "Q", data, sh + 48, alignment)
        else:
            struct.pack_into(pack + "I", data, sh + 16, note_offset)
            struct.pack_into(pack + "I", data, sh + 20, len(notes))
            struct.pack_into(pack + "I", data, sh + 32, alignment)
    return bytes(data)


def make_elf_with_segment(notes: bytes, alignment: int = 4) -> bytes:
    note_offset = 64
    phoff = note_offset + len(notes)
    total = phoff + 56
    data = bytearray(total)
    data[:4] = b"\x7fELF"
    data[4] = 2
    data[5] = 1
    data[6] = 1
    struct.pack_into("<H", data, 16, 3)
    struct.pack_into("<H", data, 18, 62)
    struct.pack_into("<I", data, 20, 1)
    struct.pack_into("<Q", data, 32, phoff)
    struct.pack_into("<H", data, 52, 64)
    struct.pack_into("<H", data, 54, 56)
    struct.pack_into("<H", data, 56, 1)
    data[note_offset:note_offset + len(notes)] = notes
    struct.pack_into("<I", data, phoff, 4)  # PT_NOTE
    struct.pack_into("<Q", data, phoff + 8, note_offset)
    struct.pack_into("<Q", data, phoff + 32, len(notes))
    struct.pack_into("<Q", data, phoff + 48, alignment)
    return bytes(data)


def make_pe() -> bytes:
    data = bytearray(0x200)
    data[:2] = b"MZ"
    struct.pack_into("<I", data, 0x3C, 0x80)
    data[0x80:0x84] = b"PE\0\0"
    struct.pack_into("<HHIIIHH", data, 0x84, 0x8664, 1, 0x12345678, 0, 0, 0xF0, 0x22)
    struct.pack_into("<H", data, 0x98, 0x20B)
    return bytes(data)


def main() -> int:
    tests = 0

    def ok(label: str) -> None:
        nonlocal tests
        tests += 1
        print("ok:", label)

    with tempfile.TemporaryDirectory(prefix="nxrt-elf-test.") as tmp:
        root = pathlib.Path(tmp)
        counterexample_property = struct.pack("<IIII", 0, 6, 1, 0)
        retained_build_id = bytes.fromhex("904511bbbea07787ddbbb61081f248e3d0109ea3")
        notes = (
            note(5, b"GNU\0", counterexample_property)
            + note(3, b"GNU\0", retained_build_id)
        )
        path = root / "counterexample.elf"
        blob = make_elf(notes, alignment=4)
        path.write_bytes(blob)
        result = ELF.elf_identity(str(path))
        assert result["status"] == "ok", result
        assert result["build_id_status"] == "ok", result
        assert result["build_id"] == retained_build_id.hex(), result
        assert result["build_id_length"] == 20
        assert result["build_id_note"]["type"] == 3
        assert result["build_id_note"]["source"] == "section"
        # The old fixed-offset GNU marker search returned the property descriptor bytes.
        marker = blob.find(b"GNU\0")
        assert blob[marker + 4:marker + 20].hex() == "00000000060000000100000000000000"
        assert result["build_id"] != blob[marker + 4:marker + 20].hex()
        assert result["sha256"] == hashlib.sha256(blob).hexdigest()
        ok("GNU property note before type-3 build-id yields the full 20-byte descriptor")

        for size in (16, 20, 32):
            value = bytes(range(size))
            path.write_bytes(make_elf(note(3, b"GNU\0", value), alignment=4))
            result = ELF.elf_identity(str(path))
            assert result["build_id_status"] == "ok", result
            assert result["build_id"] == value.hex(), (size, result)
            assert result["build_id_length"] == size
        ok("16, 20 and 32 byte build IDs use the full descriptor length")

        path.write_bytes(make_elf(note(3, b"GNU\0", retained_build_id), alignment=8))
        result = ELF.elf_identity(str(path))
        assert result["build_id_status"] == "ok" and result["build_id_length"] == 20, result
        path.write_bytes(make_elf_with_segment(note(3, b"GNU\0", retained_build_id), alignment=4))
        result = ELF.elf_identity(str(path))
        assert result["build_id_status"] == "ok" and result["build_id"] == retained_build_id.hex()
        assert result["build_id_note"]["source"] == "segment"
        ok("aligned section and PT_NOTE segment notes are parsed")

        # ELF32 big-endian note.
        value = bytes(range(16))
        elf32 = make_elf(note(3, b"GNU\0", value, endian=">"), elf_class=1, endian=">")
        path.write_bytes(elf32)
        result = ELF.elf_identity(str(path))
        assert result["elf_class"] == "ELF32" and result["endianness"] == "big", result
        assert result["build_id_status"] == "ok" and result["build_id"] == value.hex(), result
        ok("ELF32 big-endian notes are decoded with the ELF endianness")

        path.write_bytes(make_elf(note(5, b"GNU\0", counterexample_property), alignment=4))
        result = ELF.elf_identity(str(path))
        assert result["status"] == "ok" and result["build_id_status"] == "absent", result
        path.write_bytes(make_elf(b"", alignment=4))
        result = ELF.elf_identity(str(path))
        assert result["build_id_status"] == "absent", result
        ok("a file without a type-3 GNU build-id reports absent explicitly")

        malformed_note = bytearray(make_elf(note(3, b"GNU\0", retained_build_id), alignment=4))
        struct.pack_into("<I", malformed_note, 64 + 4, 32)  # descriptor claims past the section
        path.write_bytes(bytes(malformed_note))
        result = ELF.elf_identity(str(path))
        assert result["build_id_status"] == "malformed", result
        assert result["status"] == "malformed"
        path.write_bytes(b"\x7fELF\x02\x01")
        result = ELF.elf_identity(str(path))
        assert result["status"] == "malformed", result
        bad_align = make_elf(note(3, b"GNU\0", retained_build_id), alignment=16)
        path.write_bytes(bad_align)
        result = ELF.elf_identity(str(path))
        assert result["status"] == "unsupported" and result["build_id_status"] == "unsupported", result
        path.write_bytes(b"\x7fELF\x09\x01" + b"\0" * 12)
        result = ELF.elf_identity(str(path))
        assert result["status"] == "unsupported", result
        ok("truncated headers, truncated notes and unsupported alignment/class are explicit")

        pe_blob = make_pe()
        pe_path = root / "fixture.exe"
        pe_path.write_bytes(pe_blob)
        pe_doc = PE.pe_identity(str(pe_path))
        assert pe_doc["status"] == "ok" and pe_doc["format"] == "PE/COFF", pe_doc
        assert pe_doc["platform_namespace"] == "windows-pe-coff"
        assert pe_doc["machine"] == 0x8664 and pe_doc["pe32_plus"] is True
        assert pe_doc["sha256"] == hashlib.sha256(pe_blob).hexdigest()
        path.write_bytes(make_elf(note(3, b"GNU\0", retained_build_id), alignment=4))
        assert PE.pe_identity(str(path))["status"] == "unsupported"
        elf_doc = ELF.elf_identity(str(pe_path))
        assert elf_doc["status"] == "unsupported" and elf_doc["format"] == "PE/COFF"
        assert elf_doc["sha256"] == hashlib.sha256(pe_blob).hexdigest()
        ok("ELF and PE/COFF identities stay separate with full SHA-256 identity")


    print(f"elf identity test: {tests} checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
