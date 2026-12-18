#!/usr/bin/env python3
"""Verify a managed Windows x64 Python payload without executing it.

The checker reads the payload manifest, the file list, the licence files, every PE module and the
tree identity. When the input is an archive it also checks the archive path rules, the single top
folder and the archive identity, extracts the archive into a temporary directory and verifies the
extracted tree. The default pin file records the expected manifest, tree, licence and archive
identities.

Usage:
  python3 packaging/verify_python_payload_windows.py \
      --payload dist/python-payload-win-x64-3.13.18.zip
  python3 packaging/verify_python_payload_windows.py \
      --payload dist/python-payload-win-x64-3.13.18
"""

from __future__ import annotations

import argparse
import hashlib
import json
import pathlib
import shutil
import sys
import tempfile
import zipfile
from dataclasses import dataclass, field

HERE = pathlib.Path(__file__).resolve().parent
DEFAULT_PINS = HERE / "python-payload-pins-windows.json"

REQUIRED_FILES = (
    "tools/python/python.exe",
    "tools/python/python3.dll",
    "tools/python/python313.dll",
    "tools/python/vcruntime140.dll",
    "tools/python/vcruntime140_1.dll",
    "tools/python/LICENSE.txt",
    "tools/python/Lib/os.py",
    "tools/python/Lib/site.py",
    "tools/python/Lib/encodings/__init__.py",
    "tools/python/Lib/site-packages/capstone/__init__.py",
    "tools/python/Lib/site-packages/lz4/__init__.py",
    "tools/python/Lib/site-packages/lz4/block/__init__.py",
    "tools/python/Lib/site-packages/zstandard/__init__.py",
    "tools/python/Lib/site-packages/PIL/__init__.py",
    "tools/python/Lib/site-packages/PIL/_imaging.cp313-win_amd64.pyd",
    "tools/python/Lib/site-packages/numpy/__init__.py",
    "tools/python/Lib/site-packages/numpy/_core/_multiarray_umath.cp313-win_amd64.pyd",
    "tools/python/Lib/site-packages/numpy.libs/libscipy_openblas64_-9e3e5a4229c1ca39f10dc82bba9e2b2b.dll",
    "tools/python/Lib/site-packages/numpy.libs/msvcp140-a4c2229bdc2a2a630acdc095b4d86008.dll",
    "tools/python/Lib/site-packages/nxrecomp/__init__.py",
    "tools/python/Lib/site-packages/games/xc2ns2/config.py",
    "tools/python/Lib/site-packages/games/xc3ns2/config.py",
)
REQUIRED_IMPORTS = ("capstone", "lz4.block", "zstandard", "nxrecomp", "PIL", "numpy")
PE_SUFFIXES = (".exe", ".dll", ".pyd")
INBOX_WINDOWS_DLLS = frozenset({
    "advapi32.dll", "bcrypt.dll", "comctl32.dll", "comdlg32.dll", "crypt32.dll",
    "dbghelp.dll", "dwmapi.dll", "gdi32.dll", "iphlpapi.dll", "kernel32.dll",
    "msvcrt.dll", "netapi32.dll", "normaliz.dll", "ntdll.dll", "ole32.dll",
    "oleaut32.dll", "powrprof.dll", "propsys.dll", "psapi.dll", "rpcrt4.dll",
    "secur32.dll", "setupapi.dll", "shell32.dll", "shlwapi.dll", "ucrtbase.dll",
    "user32.dll", "userenv.dll", "version.dll", "winhttp.dll", "wininet.dll",
    "winmm.dll", "wintrust.dll", "ws2_32.dll", "wtsapi32.dll",
})


@dataclass
class Findings:
    items: list[tuple[str, str, str]] = field(default_factory=list)

    def add(self, code: str, path: str, detail: str) -> None:
        self.items.append((code, path, detail))

    @property
    def ok(self) -> bool:
        return not self.items

    def print(self, stream=sys.stderr) -> None:
        for code, path, detail in self.items:
            print(f"error: {code}: {path}: {detail}", file=stream)


def sha256_file(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def tree_digest(root: pathlib.Path) -> str:
    rows = []
    for path in sorted(root.rglob("*"), key=lambda p: p.as_posix()):
        if path.is_symlink() or not path.is_file():
            continue
        rows.append((path.relative_to(root).as_posix(), sha256_file(path)))
    rows.sort(key=lambda row: row[0].encode())
    text = "".join(f"{digest}  {rel}\n" for rel, digest in rows)
    return sha256_bytes(text.encode())


def pe_identity(path: pathlib.Path) -> dict:
    data = path.read_bytes()
    if data[:2] != b"MZ":
        raise ValueError("no MZ signature")
    offset = int.from_bytes(data[0x3C:0x40], "little")
    if data[offset:offset + 4] != b"PE\0\0":
        raise ValueError("no PE signature")
    characteristics = int.from_bytes(data[offset + 22:offset + 24], "little")
    optional_header = offset + 24
    return {
        "machine": int.from_bytes(data[offset + 4:offset + 6], "little"),
        "magic": int.from_bytes(data[optional_header:optional_header + 2], "little"),
        "subsystem": int.from_bytes(data[optional_header + 68:optional_header + 70], "little"),
        "dll": bool(characteristics & 0x2000),
        "high_entropy_va": bool(
            int.from_bytes(data[optional_header + 70:optional_header + 72], "little") & 0x20
        ),
    }


def pe_imported_dlls(path: pathlib.Path) -> list[str]:
    data = path.read_bytes()
    if data[:2] != b"MZ":
        return []
    pe_offset = int.from_bytes(data[0x3C:0x40], "little")
    if data[pe_offset:pe_offset + 4] != b"PE\0\0":
        return []
    section_count = int.from_bytes(data[pe_offset + 6:pe_offset + 8], "little")
    optional_size = int.from_bytes(data[pe_offset + 20:pe_offset + 22], "little")
    optional = pe_offset + 24
    if int.from_bytes(data[optional:optional + 2], "little") != 0x20B:
        return []
    data_dir = optional + 112
    import_rva = int.from_bytes(data[data_dir + 8:data_dir + 12], "little")
    if import_rva == 0:
        return []
    section_table = optional + optional_size
    sections = []
    for index in range(section_count):
        entry = section_table + index * 40
        if entry + 40 > len(data):
            break
        virtual_size = int.from_bytes(data[entry + 8:entry + 12], "little")
        virtual_address = int.from_bytes(data[entry + 12:entry + 16], "little")
        raw_size = int.from_bytes(data[entry + 16:entry + 20], "little")
        raw_pointer = int.from_bytes(data[entry + 20:entry + 24], "little")
        sections.append((virtual_address, virtual_size, raw_pointer, raw_size))

    def rva_to_offset(rva: int) -> int | None:
        for va, vsize, rptr, rsize in sections:
            if va <= rva < va + max(vsize, rsize):
                return rptr + (rva - va)
        return None

    offset = rva_to_offset(import_rva)
    if offset is None:
        return []
    names: list[str] = []
    for _ in range(4096):
        if offset + 20 > len(data):
            break
        descriptor = data[offset:offset + 20]
        if descriptor == b"\0" * 20:
            break
        name_rva = int.from_bytes(descriptor[12:16], "little")
        if name_rva:
            name_offset = rva_to_offset(name_rva)
            if name_offset is not None:
                end = data.find(b"\0", name_offset)
                if end != -1 and end - name_offset < 256:
                    names.append(data[name_offset:end].decode("ascii", "replace"))
        offset += 20
    return names


def safe_member_parts(name: str) -> list[str] | None:
    if not name or "\x00" in name or "\\" in name:
        return None
    if name.startswith("/") or (len(name) > 1 and name[1] == ":"):
        return None
    parts = []
    for part in name.split("/"):
        if part in ("", "."):
            return None
        if part == "..":
            return None
        parts.append(part)
    return parts or None


def check_manifest(root: pathlib.Path, pins: dict, findings: Findings) -> dict:
    manifest_path = root / "manifest.json"
    if not manifest_path.is_file():
        findings.add("payload-manifest-missing", "manifest.json", "the payload manifest is missing")
        return {}
    try:
        data = json.loads(manifest_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        findings.add("payload-manifest-invalid", "manifest.json", f"cannot be read: {exc}")
        return {}

    expected_fields = {
        "schema": 1,
        "kind": "managed-python-payload",
        "version": pins["payload_version"],
        "platform": pins["platform"],
        "machine": pins["machine"],
        "bits": 64,
        "abi": pins["python"]["abi"],
        "executable_format": "PE32+",
        "pe_machine": "0x8664",
    }
    for key, value in expected_fields.items():
        if data.get(key) != value:
            findings.add("payload-manifest-field", "manifest.json",
                         f"{key} is {data.get(key)!r}, expected {value!r}")

    python = data.get("python") or {}
    if python.get("implementation") != pins["python"]["implementation"]:
        findings.add("payload-python", "manifest.json", "implementation does not match the pins")
    if python.get("version") != pins["python"]["version"]:
        findings.add("payload-python", "manifest.json", "version does not match the pins")
    if python.get("executable") != pins["python"]["executable"]:
        findings.add("payload-python", "manifest.json", "executable does not match the pins")
    source = python.get("source") or {}
    expected_source = {
        "repository": pins["python"]["source"],
        "release": pins["python"]["release"],
        "asset": pins["python"]["asset"],
        "sha256": pins["python"]["sha256"],
        "size": pins["python"]["size"],
    }
    for key, wanted in expected_source.items():
        if source.get(key) != wanted:
            findings.add("payload-python-source", "manifest.json",
                         f"interpreter source {key} does not match the pins")

    if list(data.get("runtime_dlls") or []) != list(pins["runtime_dlls"]):
        findings.add("payload-runtime-dlls", "manifest.json",
                     "runtime DLL list does not match the pins")

    dependencies = {}
    for entry in data.get("dependencies") or []:
        if isinstance(entry, dict) and isinstance(entry.get("name"), str):
            dependencies[entry["name"]] = entry
    for pin in pins["dependencies"]:
        entry = dependencies.get(pin["name"])
        if entry is None:
            findings.add("payload-dependency", "manifest.json",
                         f"dependency {pin['name']} is not recorded")
            continue
        for key, wanted in (
            ("version", pin["version"]),
            ("license", pin["license"]),
            ("wheel", pin["wheel"]),
            ("url", pin["url"]),
            ("wheel_sha256", pin["sha256"]),
            ("wheel_size", pin["size"]),
            ("license_file", pin["license_target"]),
            ("bundled_native_libraries", list(pin.get("bundled_native_libraries", []))),
        ):
            if entry.get(key) != wanted:
                findings.add("payload-dependency", "manifest.json",
                             f"{pin['name']} {key} does not match the pins")
        license_path = root / pin["license_target"]
        if not license_path.is_file() or license_path.stat().st_size == 0:
            findings.add("payload-dependency-license", pin["license_target"],
                         f"{pin['name']} licence text is missing or empty")
    for rel in pins["runtime_dlls"]:
        if not (root / rel).is_file():
            findings.add("payload-runtime-dll", rel, "runtime DLL recorded in the pins is missing")

    nxrecomp = data.get("nxrecomp") or {}
    for key in (
        "version",
        "license",
        "source_repository",
        "source_tag",
        "source_commit",
        "source_package",
        "source_package_sha256",
        "tree_sha256",
    ):
        if nxrecomp.get(key) != pins["nxrecomp"][key]:
            findings.add("payload-nxrecomp", "manifest.json",
                         f"nxrecomp {key} does not match the pins")

    if list(data.get("required_imports") or []) != list(REQUIRED_IMPORTS):
        findings.add("payload-imports", "manifest.json",
                     "required import list does not match the payload contract")

    files = data.get("files")
    if not isinstance(files, list):
        findings.add("payload-files", "manifest.json", "the file list is missing")
        return data
    listed: dict[str, dict] = {}
    total = 0
    for entry in files:
        if not isinstance(entry, dict) or not isinstance(entry.get("path"), str):
            findings.add("payload-file-entry", "manifest.json", "a file entry is malformed")
            continue
        rel = entry["path"]
        parts = safe_member_parts(rel)
        if parts is None:
            findings.add("payload-file-path", rel, "unsafe file path")
            continue
        if rel in listed:
            findings.add("payload-file-duplicate", rel, "file is listed twice")
            continue
        listed[rel] = entry
        size = entry.get("size")
        if not isinstance(size, int) or size < 0:
            findings.add("payload-file-size", rel, "invalid file size")
            continue
        total += size
    if data.get("file_count") != len(listed):
        findings.add("payload-file-count", "manifest.json",
                     f"file_count {data.get('file_count')!r} does not match {len(listed)}")
    if data.get("total_bytes") != total:
        findings.add("payload-total-bytes", "manifest.json",
                     f"total_bytes {data.get('total_bytes')!r} does not match {total}")

    actual: set[str] = set()
    for path in sorted(root.rglob("*"), key=lambda p: p.as_posix()):
        rel = path.relative_to(root).as_posix()
        if path.is_symlink():
            findings.add("payload-symlink", rel, "symlinks are not allowed")
            continue
        if not path.is_file() or rel == "manifest.json":
            continue
        actual.add(rel)
        lowered = rel.lower()
        if lowered.endswith((".pyc", ".pyo")) or "__pycache__" in lowered.split("/"):
            findings.add("payload-bytecode", rel, "bytecode is not allowed")
        if lowered == "tools/python/include/python.h" or lowered.startswith("tools/python/include/"):
            findings.add("payload-header", rel, "development headers are not allowed")
        if lowered.startswith("tools/python/libs/") or lowered.endswith(".lib"):
            findings.add("payload-import-lib", rel, "import libraries are not allowed")
        if lowered.startswith("tools/python/tcl/") or "/tkinter/" in lowered:
            findings.add("payload-tcl", rel, "tcl/tk is not allowed")
        if "/pip/" in lowered or lowered.startswith("tools/python/scripts/"):
            findings.add("payload-scripts", rel, "pip and Scripts are not allowed")
        entry = listed.get(rel)
        if entry is None:
            findings.add("payload-unlisted", rel, "file is not listed in the manifest")
            continue
        if path.stat().st_size != entry.get("size"):
            findings.add("payload-file-size", rel, "size disagrees with the manifest")
        if sha256_file(path) != entry.get("sha256"):
            findings.add("payload-file-sha", rel, "SHA-256 disagrees with the manifest")
    for rel in sorted(set(listed) - actual):
        findings.add("payload-missing-file", rel, "listed file is missing")

    for rel in REQUIRED_FILES:
        if not (root / rel).is_file():
            findings.add("payload-required", rel, "required payload file is missing")
    for rel in pins["license_notices"]["required"]:
        path = root / rel
        if not path.is_file() or path.stat().st_size == 0:
            findings.add("payload-licence", rel, "required licence is missing or empty")
    bundled_notice = root / "licenses/BUNDLED_TOOLS.txt"
    if bundled_notice.is_file():
        notice = bundled_notice.read_text(encoding="utf-8")
        for name in ("capstone", "lz4", "zstandard", "pillow", "numpy", "nxrecomp"):
            if name not in notice:
                findings.add("payload-notice", "licenses/BUNDLED_TOOLS.txt",
                             f"the bundled-tools notice does not name {name}")
    vcruntime_notice = root / "licenses/VCRUNTIME-NOTICE.txt"
    if vcruntime_notice.is_file():
        notice = vcruntime_notice.read_text(encoding="utf-8")
        if "msvcp140" not in notice or "vcruntime140.dll" not in notice:
            findings.add("payload-notice", "licenses/VCRUNTIME-NOTICE.txt",
                         "the runtime notice does not cover the bundled Visual C++ runtime DLLs")
    for module in REQUIRED_IMPORTS:
        top = module.split(".")[0]
        if not (root / "tools/python/Lib/site-packages" / top).is_dir():
            findings.add("payload-import", module, "required package directory is missing")

    payload_dlls: set[str] = set()
    for path in sorted(root.rglob("*"), key=lambda p: p.as_posix()):
        if path.is_file() and not path.is_symlink():
            payload_dlls.add(path.name.lower())
    for path in sorted(root.rglob("*"), key=lambda p: p.as_posix()):
        if path.is_symlink() or not path.is_file() or path.suffix.lower() not in PE_SUFFIXES:
            continue
        rel = path.relative_to(root).as_posix()
        try:
            identity = pe_identity(path)
        except (OSError, ValueError) as exc:
            findings.add("payload-pe", rel, f"cannot be read as a PE image: {exc}")
            continue
        if identity["magic"] != 0x20B or identity["machine"] != 0x8664:
            findings.add("payload-pe", rel, "module is not PE32+ x86-64")
        try:
            imported = pe_imported_dlls(path)
        except OSError as exc:
            findings.add("payload-pe-import", rel, f"cannot read PE imports: {exc}")
            continue
        for dll in imported:
            lowered = dll.lower()
            if lowered in payload_dlls:
                continue
            if lowered in INBOX_WINDOWS_DLLS or lowered.startswith(("api-ms-win-", "ext-ms-win-")):
                continue
            findings.add("payload-pe-import", rel,
                         f"imports DLL {dll} that is neither bundled nor a Windows inbox DLL")
    for rel, expect_dll in (
        ("tools/python/python.exe", False),
        ("tools/python/python313.dll", True),
        ("tools/python/python3.dll", True),
        ("tools/python/DLLs/_socket.pyd", True),
    ):
        path = root / rel
        if not path.is_file():
            continue
        try:
            identity = pe_identity(path)
        except (OSError, ValueError):
            continue
        if identity["dll"] != expect_dll:
            findings.add("payload-pe-dll-flag", rel,
                         f"DLL flag is {identity['dll']}, expected {expect_dll}")

    expected = pins.get("expected") or {}
    manifest_sha = sha256_file(manifest_path)
    tree = tree_digest(root)
    licences = tree_digest(root / "licenses") if (root / "licenses").is_dir() else ""
    for name, actual, wanted in (
        ("manifest sha256", manifest_sha, expected.get("manifest_sha256")),
        ("tree digest", tree, expected.get("tree_digest")),
        ("licenses digest", licences, expected.get("licenses_digest")),
        ("file count", data.get("file_count"), expected.get("file_count")),
        ("total bytes", data.get("total_bytes"), expected.get("total_bytes")),
    ):
        if wanted is not None and actual != wanted:
            findings.add("payload-identity", name, f"{actual!r} is not the pinned {wanted!r}")
    return {
        "manifest": data,
        "manifest_sha256": manifest_sha,
        "tree_digest": tree,
        "licenses_digest": licences,
        "file_count": data.get("file_count"),
        "total_bytes": data.get("total_bytes"),
    }


def verify_payload_tree(
    root: pathlib.Path, pins: dict, findings: Findings
) -> dict:
    result = check_manifest(root, pins, findings)
    result["root"] = root
    return result


def verify_payload_archive(
    archive: pathlib.Path,
    pins: dict,
    findings: Findings,
    work_root: pathlib.Path,
) -> dict:
    if not archive.is_file():
        findings.add("payload-archive-missing", str(archive), "the payload archive is missing")
        return {}
    archive_sha = sha256_file(archive)
    archive_size = archive.stat().st_size
    expected = pins.get("expected") or {}
    if expected.get("archive_sha256") is not None and archive_sha != expected["archive_sha256"]:
        findings.add("payload-archive-sha", str(archive),
                     f"{archive_sha} is not the pinned {expected['archive_sha256']}")
    if expected.get("archive_size") is not None and archive_size != expected["archive_size"]:
        findings.add("payload-archive-size", str(archive),
                     f"{archive_size} is not the pinned {expected['archive_size']}")

    top_name = pins["payload_name"]
    dest = work_root / "python-payload"
    if dest.exists():
        shutil.rmtree(dest)
    dest.mkdir(parents=True)
    seen: set[str] = set()
    try:
        with zipfile.ZipFile(archive) as handle:
            for entry in handle.infolist():
                name = entry.filename
                parts = safe_member_parts(name)
                if parts is None:
                    findings.add("payload-archive-path", name, "unsafe archive member")
                    continue
                if parts[0] != top_name:
                    findings.add("payload-archive-top", name,
                                 f"member is outside the {top_name}/ top folder")
                    continue
                key = "/".join(parts)
                if key in seen and not entry.is_dir():
                    findings.add("payload-archive-duplicate", key, "duplicate archive member")
                    continue
                seen.add(key)
                if entry.is_dir():
                    continue
                mode = (entry.external_attr >> 16) & 0o170000
                if mode == 0o120000:
                    findings.add("payload-archive-symlink", name, "symlink member")
                    continue
                target = dest.joinpath(*parts[1:])
                target.parent.mkdir(parents=True, exist_ok=True)
                with handle.open(entry) as source, target.open("wb") as out:
                    shutil.copyfileobj(source, out)
    except (OSError, zipfile.BadZipFile, RuntimeError) as exc:
        findings.add("payload-archive-unreadable", str(archive), f"cannot be read: {exc}")
        return {}
    result = verify_payload_tree(dest, pins, findings)
    result["archive"] = archive
    result["archive_sha256"] = archive_sha
    result["archive_size"] = archive_size
    return result


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--payload", type=pathlib.Path, required=True,
                        help="payload directory or deterministic payload archive")
    parser.add_argument("--pins", type=pathlib.Path, default=DEFAULT_PINS)
    parser.add_argument("--json", dest="json_path", type=pathlib.Path, default=None)
    args = parser.parse_args()

    pins = json.loads(args.pins.read_text(encoding="utf-8"))
    findings = Findings()
    work_root = pathlib.Path(tempfile.mkdtemp(prefix="xc2-win-payload-verify-"))
    try:
        if args.payload.is_dir():
            result = verify_payload_tree(args.payload, pins, findings)
        elif args.payload.is_file():
            result = verify_payload_archive(args.payload, pins, findings, work_root)
        else:
            findings.add("payload-missing", str(args.payload), "the payload does not exist")
            result = {}
    finally:
        shutil.rmtree(work_root, ignore_errors=True)

    report = {
        "ok": findings.ok,
        "payload": str(args.payload),
        "manifest_sha256": result.get("manifest_sha256"),
        "tree_digest": result.get("tree_digest"),
        "licenses_digest": result.get("licenses_digest"),
        "archive_sha256": result.get("archive_sha256"),
        "archive_size": result.get("archive_size"),
        "file_count": result.get("file_count"),
        "total_bytes": result.get("total_bytes"),
        "findings": [{"code": code, "path": path, "detail": detail}
                     for code, path, detail in findings.items],
    }
    if args.json_path is not None:
        args.json_path.parent.mkdir(parents=True, exist_ok=True)
        args.json_path.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n",
                                  encoding="utf-8")
    if not findings.ok:
        findings.print()
        print(f"payload verification: {len(findings.items)} finding(s)", file=sys.stderr)
        return 1
    print(f"payload: {args.payload}")
    print(f"files: {report['file_count']} total_bytes: {report['total_bytes']}")
    print(f"manifest sha256: {report['manifest_sha256']}")
    print(f"tree digest: {report['tree_digest']}")
    print(f"licenses digest: {report['licenses_digest']}")
    if report["archive_sha256"]:
        print(f"archive size {report['archive_size']} sha256 {report['archive_sha256']}")
    print("payload verification: ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
