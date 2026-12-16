#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Bounded PE/COFF identity parser for the retained Windows target.

This parser is independent of the Linux ELF helper: it recognizes the MZ/DOS
header, PE signature, COFF file header, optional header magic and section
table, and reports the full file SHA-256 together with the COFF metadata. An
ELF image is not parsed as PE/COFF and is reported as unsupported.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import struct
import sys

sys.dont_write_bytecode = True

ELF_MAGIC = b"\x7fELF"
PE_SIGNATURE = b"PE\x00\x00"
MAX_SECTIONS = 4096


class PeParseError(Exception):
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


def _read(handle, offset: int, size: int, total: int) -> bytes:
    if offset < 0 or size < 0 or offset > total or size > total - offset:
        raise PeParseError("malformed", "PE/COFF structure extends beyond the file end")
    handle.seek(offset)
    data = handle.read(size)
    if len(data) != size:
        raise PeParseError("malformed", "short read while reading PE/COFF structure")
    return data


def _machine_name(value: int) -> str:
    return {
        0x014C: "i386",
        0x8664: "x86-64",
        0xAA64: "arm64",
        0x01C4: "arm",
    }.get(value, "")


def pe_identity(path: str) -> dict:
    result = {
        "format": "unknown",
        "platform_namespace": "windows-pe-coff",
        "status": "malformed",
        "reason": "",
        "sha256": "",
        "size": 0,
        "machine": 0,
        "machine_name": "",
        "coff_timestamp": 0,
        "coff_characteristics": 0,
        "pe32_plus": False,
        "optional_header_magic": 0,
        "sections": 0,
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
        with open(path, "rb") as handle:
            head = _read(handle, 0, min(size, 4), size) if size >= 4 else b""
            if len(head) < 2 or head[:2] != b"MZ":
                if head[:4] == ELF_MAGIC:
                    result["format"] = "ELF"
                    result["platform_namespace"] = "linux-elf"
                    result["status"] = "unsupported"
                    result["reason"] = "ELF image; use elf_identity.py for Linux ELF identity"
                else:
                    result["status"] = "unsupported"
                    result["reason"] = "not a PE/COFF image (missing MZ header)"
                return result
            result["format"] = "PE/COFF"
            if size < 64:
                result["status"] = "malformed"
                result["reason"] = "truncated DOS header"
                return result
            dos = _read(handle, 0, 64, size)
            e_lfanew = struct.unpack_from("<I", dos, 0x3C)[0]
            pe_offset = e_lfanew
            if pe_offset > size or pe_offset + 24 > size:
                result["status"] = "malformed"
                result["reason"] = "PE header offset extends beyond the file end"
                return result
            pe = _read(handle, pe_offset, 24, size)
            if pe[:4] != PE_SIGNATURE:
                result["status"] = "malformed"
                result["reason"] = "missing PE signature"
                return result
            (
                machine,
                sections,
                timestamp,
                _symbol_table,
                _symbol_count,
                optional_size,
                characteristics,
            ) = struct.unpack_from("<HHIIIHH", pe, 4)
            result["machine"] = machine
            result["machine_name"] = _machine_name(machine)
            result["coff_timestamp"] = timestamp
            result["coff_characteristics"] = characteristics
            result["sections"] = sections
            if sections > MAX_SECTIONS:
                result["status"] = "unsupported"
                result["reason"] = "unsupported COFF section count %d" % sections
                return result
            optional_offset = pe_offset + 24
            if optional_size < 2 or optional_offset + optional_size > size:
                result["status"] = "malformed"
                result["reason"] = "truncated or out-of-bounds PE optional header"
                return result
            optional = _read(handle, optional_offset, optional_size, size)
            magic = struct.unpack_from("<H", optional, 0)[0]
            result["optional_header_magic"] = magic
            if magic == 0x10B:
                result["pe32_plus"] = False
                min_optional = 96
            elif magic == 0x20B:
                result["pe32_plus"] = True
                min_optional = 112
            else:
                result["status"] = "unsupported"
                result["reason"] = "unknown PE optional-header magic 0x%x" % magic
                return result
            if optional_size < min_optional:
                result["status"] = "malformed"
                result["reason"] = "truncated PE optional header"
                return result
            section_offset = optional_offset + optional_size
            if section_offset + sections * 40 > size:
                result["status"] = "malformed"
                result["reason"] = "PE section table extends beyond the file end"
                return result
            result["status"] = "ok"
            result["reason"] = ""
            return result
    except PeParseError as exc:
        result["status"] = exc.status
        result["reason"] = exc.reason
        return result
    except (OSError, struct.error) as exc:
        result["status"] = "malformed"
        result["reason"] = "PE/COFF parse failure: %s" % exc
        return result


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("path", help="PE/COFF file to inspect")
    args = parser.parse_args()
    try:
        document = pe_identity(args.path)
    except OSError as exc:
        print(json.dumps({
            "format": "unknown",
            "platform_namespace": "windows-pe-coff",
            "status": "unsupported",
            "reason": str(exc),
            "sha256": "",
            "size": 0,
        }, indent=2, sort_keys=True))
        return 2
    print(json.dumps(document, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
