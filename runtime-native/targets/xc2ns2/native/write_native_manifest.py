#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Write the native ELF install manifest (<install>/build/native/install-manifest.json).

The native target keeps its own manifest, separate from the Windows target's
<install>/build/install-manifest.json, and computes its ABI from the generated-code
contract (NXRECOMP_ABI_VERSION plus the nxrecomp headers) instead of xc2_rt.dll's PE
export table.

Lift reuse is by fingerprint, not "the file exists": the lift object is recomputed
from the exact patched ExeFS, the launcher's sites files and the installed lifter, and
must equal the Windows manifest's entry. A mismatch fails the run instead of writing
a manifest that claims a lift the archives were not compiled from.

Only reads inputs. Writes exactly one file: <install>/build/native/install-manifest.json.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import pathlib
import re
import struct
import sys

MODULES = ("rtld", "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3")
PACKAGE_BUCKET = 0x40000
CPU_VARIANT = "x86_64+cx16"   # build_native_boot.sh: -mcx16, no -march=native and no +fma


def sha256_of(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def file_fingerprint_fast(path: pathlib.Path) -> str:
    """Upstream xc2_setup.py::file_fingerprint_fast: size + whole SHA, or first/last 64 KiB."""
    try:
        size = path.stat().st_size
    except OSError:
        return ""
    if size <= 262144:
        return "%d:%s" % (size, sha256_of(path))
    h = hashlib.sha256()
    with path.open("rb") as f:
        h.update(f.read(65536))
        f.seek(max(0, size - 65536))
        h.update(f.read(65536))
    return "%d:%s" % (size, h.hexdigest())


def hash_named_files(pairs) -> str:
    """Upstream xc2_setup.py::_hash_named_files: sorted label\\0sha per readable file."""
    h = hashlib.sha256()
    for label, path in sorted(pairs, key=lambda kv: kv[0]):
        path = pathlib.Path(path)
        if path.is_file():
            h.update(label.encode("utf-8"))
            h.update(b"\0")
            h.update(sha256_of(path).encode("ascii"))
            h.update(b"\n")
    return h.hexdigest()


def lift_inputs_hash(install: pathlib.Path) -> dict:
    """Recompute the manifest's lift entry from the patched ExeFS and the installed sites."""
    nx_root = install / "app" / "tools" / "python" / "Lib" / "site-packages" / "nxrecomp"
    if not nx_root.is_dir():
        nx_root = install / "app" / "third_party" / "nxrecomp" / "recomp" / "nxrecomp"
    if not nx_root.is_dir():
        raise SystemExit("lift: no installed nxrecomp package under %s" % (install / "app"))
    nx_pairs = [("nxrecomp/" + f.relative_to(nx_root).as_posix(), f) for f in nx_root.rglob("*.py")]
    h_tool = hashlib.sha256()
    h_tool.update(("bucket=0x%x\n" % PACKAGE_BUCKET).encode("ascii"))
    h_tool.update(hash_named_files(nx_pairs).encode("ascii"))
    tool = h_tool.hexdigest()

    exefs = install / "build" / "exefs-patched"
    sites = install / "app" / "xc2" / "sites"
    mods = {}
    for module in MODULES:
        module_file = exefs / module
        if not module_file.is_file():
            raise SystemExit("lift: missing %s" % module_file)
        h = hashlib.sha256()
        h.update(file_fingerprint_fast(module_file).encode("ascii"))
        h.update(b"\n")
        site_file = sites / ("sites-%s.txt" % module)
        if site_file.is_file():
            h.update(sha256_of(site_file).encode("ascii"))
        mods[module] = h.hexdigest()
    return {"tool": tool, "modules": mods}


def native_abi(runtime_native: pathlib.Path) -> dict:
    """The compile-time generated-code ABI: NXRECOMP_ABI_VERSION plus the nxrecomp headers.

    This is the native replacement for runtime_abi_signature(), which hashes xc2_rt.dll's
    PE exports. An ELF target has no DLL and no PE export table.
    """
    ctx = runtime_native / "recomp" / "include" / "nxrecomp" / "ctx.h"
    nxrt_abi = runtime_native / "include" / "nxrt" / "abi.h"
    for needed in (ctx, nxrt_abi):
        if not needed.is_file():
            raise SystemExit("abi: missing %s" % needed)
    ctx_text = ctx.read_text(encoding="utf-8")
    m = re.search(r"^#define\s+NXRECOMP_ABI_VERSION\s+(\d+)", ctx_text, re.MULTILINE)
    if not m:
        raise SystemExit("abi: NXRECOMP_ABI_VERSION not found in %s" % ctx)
    version = int(m.group(1))
    abi_text = nxrt_abi.read_text(encoding="utf-8")
    m_abi = re.search(r"constexpr\s+uint32_t\s+kAbiVersion\s*=\s*(\d+)", abi_text)
    if not m_abi:
        raise SystemExit("abi: nxrt::kAbiVersion not found in %s" % nxrt_abi)
    k_abi_version = int(m_abi.group(1))
    if k_abi_version != version:
        raise SystemExit("abi: NXRECOMP_ABI_VERSION=%d but nxrt::kAbiVersion=%d" % (version, k_abi_version))

    headers = {}
    for header in sorted((runtime_native / "recomp" / "include" / "nxrecomp").glob("*.h")):
        headers["nxrecomp/" + header.name] = sha256_of(header)
    headers["nxrt/abi.h"] = sha256_of(nxrt_abi)
    signature = hash_named_files([(label, runtime_native / "recomp" / "include" / label)
                                  for label in headers if label.startswith("nxrecomp/")]
                                 + [("nxrt/abi.h", nxrt_abi)])
    return {
        "source": "nxrecomp_headers",
        "note": "NXRECOMP_ABI_VERSION + recomp headers; no PE exports (ELF target)",
        "version": version,
        "kAbiVersion": k_abi_version,
        "headers": headers,
        "count": len(headers),
        "sha256": signature,
    }


def read_elf_identity(exe: pathlib.Path) -> dict:
    data = exe.read_bytes()
    if len(data) < 64 or data[:4] != b"\x7fELF":
        raise SystemExit("artifact: %s is not an ELF file" % exe)
    ei_class, ei_data = data[4], data[5]
    if ei_class != 2 or ei_data != 1:
        raise SystemExit("artifact: %s is not a 64-bit little-endian ELF" % exe)
    e_type, e_machine = struct.unpack_from("<HH", data, 16)
    e_shoff = struct.unpack_from("<Q", data, 40)[0]
    e_shentsize, e_shnum = struct.unpack_from("<HH", data, 58)

    build_id = None
    for i in range(e_shnum):
        base = e_shoff + i * e_shentsize
        sh_type = struct.unpack_from("<I", data, base + 4)[0]
        sh_offset = struct.unpack_from("<Q", data, base + 24)[0]
        sh_size = struct.unpack_from("<Q", data, base + 32)[0]
        if sh_type != 7:   # SHT_NOTE
            continue
        pos, end = sh_offset, sh_offset + sh_size
        while pos + 12 <= end:
            namesz, descsz, ntype = struct.unpack_from("<III", data, pos)
            name_end = pos + 12 + ((namesz + 3) & ~3)
            desc_start = name_end
            desc_end = desc_start + descsz
            name = data[pos + 12:pos + 12 + namesz].rstrip(b"\0")
            if ntype == 3 and name == b"GNU" and desc_end <= end:
                build_id = data[desc_start:desc_end].hex()
                break
            pos = (desc_end + 3) & ~3
        if build_id:
            break
    if build_id is None:
        raise SystemExit("artifact: %s has no GNU build-id note" % exe)

    return {
        "path": "xc2_boot",
        "format": "ELF 64-bit LSB executable, x86-64",
        "elf_type": "EXEC" if e_type == 2 else "DYN" if e_type == 3 else str(e_type),
        "machine": e_machine,
        "size": len(data),
        "sha256": hashlib.sha256(data).hexdigest(),
        "build_id": build_id,
    }


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--install", required=True)
    parser.add_argument("--runtime-native", required=True)
    parser.add_argument("--upstream", required=True, help="runtime-native/vendor/xc2")
    parser.add_argument("--nav-patch", default="",
                        help="maintained patch applied to the XC2 navigation overlay; its SHA-256 joins the link fingerprint")
    args = parser.parse_args()

    install = pathlib.Path(args.install).resolve()
    runtime_native = pathlib.Path(args.runtime_native).resolve()
    upstream = pathlib.Path(args.upstream).resolve()

    exe = install / "xc2_boot"
    if not exe.is_file():
        raise SystemExit("artifact: %s is missing; run build_native_boot.sh first" % exe)
    windows_manifest = install / "build" / "install-manifest.json"
    previous = json.loads(windows_manifest.read_text(encoding="utf-8")).get("lift")
    if not isinstance(previous, dict) or not previous.get("modules"):
        raise SystemExit("%s has no lift entry to reuse" % windows_manifest)

    lift = lift_inputs_hash(install)
    if lift != previous:
        raise SystemExit(
            "lift mismatch: the Windows manifest does not match the current patched ExeFS/lifter.\n"
            "  manifest tool=%s modules=%s\n  recomputed tool=%s modules=%s"
            % (previous.get("tool"), previous.get("modules"), lift["tool"], lift["modules"])
        )

    abi = native_abi(runtime_native)
    stub = hash_named_files([
        ("xc2/src/xc2_stub.cpp", upstream / "src" / "xc2_stub.cpp"),
        ("xc2/src/xc2_modules.h", upstream / "src" / "xc2_modules.h"),
    ])
    # The maintained production patch is part of the build fingerprint: changing the chrome
    # correction changes the link hash even when the lift and the ABI are unchanged. The Rust
    # `nav_patch_payload`/`native_link_hash` (launcher setup/native_build.rs) records the identical
    # entry and a unit test pins the hash against Python's `json.dumps(sort_keys=True)`.
    nav_patch = {}
    if args.nav_patch:
        patch_path = pathlib.Path(args.nav_patch).resolve()
        if not patch_path.is_file():
            raise SystemExit("nav patch: missing %s" % patch_path)
        nav_patch = {"name": patch_path.name, "sha256": sha256_of(patch_path)}
    payload = {"abi": abi, "cpu": CPU_VARIANT, "stub": stub, "lift": lift, "nav_patch": nav_patch}
    link = hashlib.sha256(json.dumps(payload, sort_keys=True).encode("utf-8")).hexdigest()

    document = {
        "version": 1,
        "lift": lift,
        "link": link,
        "abi": abi,
        "cpu": CPU_VARIANT,
        "stub": stub,
        "nav_patch": nav_patch,
        "artifact": read_elf_identity(exe),
        "lift_reused_from": "build/install-manifest.json",
    }
    out = install / "build" / "native" / "install-manifest.json"
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(document, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print("wrote %s" % out)
    print("  abi  %s (%d headers, version %d)" % (abi["sha256"], abi["count"], abi["version"]))
    print("  link %s" % link)
    if nav_patch:
        print("  nav  %s (%s)" % (nav_patch["sha256"], nav_patch["name"]))
    print("  elf  %s, %d bytes, build-id %s" % (document["artifact"]["elf_type"], document["artifact"]["size"], document["artifact"]["build_id"]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
