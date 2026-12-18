#!/usr/bin/env python3
"""Assemble and verify the portable Windows x64 launcher package.

The package is a single top folder named `Xenoblade-Recomp-Launcher-<version>-windows-x64`. It
contains the launcher executable, the package manifest, the public runtime-native source closure,
the four prebuilt runtime DLL, import-library and map sets, the win-x64 shader harness, the
managed Python payload with its pinned wheels and licence provenance, the pinned Zig toolchain,
the notices and a short README.

The assembler is deterministic for unchanged inputs: entries are sorted, timestamps and modes are
fixed, and every input hash is verified before use. It never executes a Windows binary. The
verifier checks the package manifest and file identities, the PE32+ and CRT rules, the shader
harness manifest, the Python payload and Zig toolchain identities, the runtime source closure and
its exclusions, the notices and codec notes, the deterministic archive structure (one top folder
and sorted entries with fixed timestamps and modes), and the package layout and entry rules. Its
path-privacy scan checks shipped text and binary files, the one-level members of the Python
payload and shader-harness ZIP archives, and the Zig archive member names for personal home paths,
the build-account home path, the checkout path or its parent directory name, and Cargo registry
paths. A successful verification is structural and identity verification, not the separate
release privacy check of the final artifact.

Typical use, with `PRODUCT_VERSION` set to the launcher product version:

  python3 packaging/build_windows_package.py \
      --launcher dist/xenoblade-launcher.exe \
      --windows-runtime dist/windows-runtime \
      --harness-archive dist/spirv-harness-win-x64-0.3.6-p18.zip \
      --python-payload dist/python-payload-win-x64-3.13.18.zip \
      --zig dist/zig-x86_64-windows-0.17.0.zip \
      --output "dist/Xenoblade-Recomp-Launcher-${PRODUCT_VERSION}-windows-x64" \
      --archive "dist/Xenoblade-Recomp-Launcher-${PRODUCT_VERSION}-windows-x64.zip"

  python3 packaging/build_windows_package.py --mode verify \
      --package "dist/Xenoblade-Recomp-Launcher-${PRODUCT_VERSION}-windows-x64.zip"
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import re
import shutil
import sys
import tempfile
import zipfile
from dataclasses import dataclass, field

HERE = pathlib.Path(__file__).resolve().parent
REPO_ROOT = HERE.parent
PINS_WINDOWS = HERE / "python-payload-pins-windows.json"
CODECS_NOTE_SOURCE = HERE / "runtime-native-codecs-note.md"

HARNESS_VERSION = "0.3.6-p18"
HARNESS_CONTRACT = 1
HARNESS_SOURCE_DIGEST = "c78985e789904fbb0e1df0e4b9488cbef0da24ca0b956758347f1e9db8821345"
HARNESS_EXECUTABLE = "spirv_harness.exe"
HARNESS_ARCHIVE_NAME = "spirv-harness-win-x64-0.3.6-p18.zip"
HARNESS_ARCHIVE_REL = f"share/shader-harness/{HARNESS_ARCHIVE_NAME}"
HARNESS_MANIFEST_REL = "share/shader-harness/manifest.json"

PYTHON_PAYLOAD_DIR = "share/python-payload"
PYTHON_PAYLOAD_ARCHIVE_NAME = "python-payload-win-x64-3.13.18.zip"
PYTHON_PAYLOAD_ARCHIVE_REL = f"{PYTHON_PAYLOAD_DIR}/{PYTHON_PAYLOAD_ARCHIVE_NAME}"
PYTHON_PAYLOAD_MANIFEST_REL = f"{PYTHON_PAYLOAD_DIR}/manifest.json"

ZIG_VERSION = "0.17.0"
ZIG_ARCHIVE_NAME = "zig-x86_64-windows-0.17.0.zip"
ZIG_ARCHIVE_REL = f"share/toolchain/{ZIG_ARCHIVE_NAME}"
ZIG_SIZE = 105134692
ZIG_SHA256 = "a6c476d36fc478e7ff81ef8f100c0b1135731f32a091b58aee9e7e8df42ad334"
ZIG_EXE_REL = "zig-x86_64-windows-0.17.0/zig.exe"
ZIG_EXE_SIZE = 190064128
ZIG_EXE_SHA256 = "f54b14f02a4d7d8ac62a94a0663486eb166bba3745d85b466238c1b93e723d46"

TITLES = ("xc2", "xc3", "xc1", "xcx")
TOP_PREFIX = "Xenoblade-Recomp-Launcher"
WINDOWS_X64 = "windows-x86_64"

SOURCE_EXCLUDED_TOP = {"build", "tests", "assets"}
SOURCE_EXCLUDED_DIRS = {".git", "__pycache__", "tests"}
SOURCE_EXCLUDED_SUFFIXES = (".pyc", ".pyo", ".o", ".a", ".so", ".orig", ".rej")

CRT_PREFIXES = ("vcruntime", "msvcp", "msvcr")
VENDOR_NAMES = (
    "nvngx_dlss.dll",
    "sl.interposer.dll",
    "sl.common.dll",
    "sl.dlss.dll",
    "libxess.dll",
    "amdxcffx64.dll",
    "amd_fidelityfx",
    "ffx_",
)

PLACEHOLDER_USERS = {
    "example", "user", "users", "username", "someone", "your-user", "your_user",
    "alice", "bob", "test", "tester", "testing", "demo", "foo", "bar", "name",
    "placeholder", "redacted", "xxxx", "private", "local", "me", "p", "q",
    "yourname", "you",
}

CODEC_REQUIRED = (
    ("dav1d", "bsd-2-clause", "x86inc", "isc"),
    ("libvpx", "bsd-3-clause"),
    ("libvorbis", "libogg", "bsd-3-clause"),
    ("libopus", "bsd-3-clause"),
    ("libc++abi", "apache-2.0 with llvm-exception"),
)

RESERVED_BASENAMES = {
    "con", "prn", "aux", "nul",
    *(f"com{index}" for index in range(1, 10)),
    *(f"lpt{index}" for index in range(1, 10)),
}


class PackageError(Exception):
    """A package cannot be assembled from the supplied inputs."""


@dataclass
class Findings:
    errors: list[tuple[str, str, str]] = field(default_factory=list)
    warnings: list[tuple[str, str, str]] = field(default_factory=list)

    def error(self, code: str, path: str, detail: str) -> None:
        self.errors.append((code, path, detail))

    def warning(self, code: str, path: str, detail: str) -> None:
        self.warnings.append((code, path, detail))

    @property
    def ok(self) -> bool:
        return not self.errors

    def print(self) -> None:
        for code, path, detail in self.errors:
            print(f"error: {code}: {path}: {detail}", file=sys.stderr)
        for code, path, detail in self.warnings:
            print(f"warning: {code}: {path}: {detail}", file=sys.stderr)


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def tree_digest(root: pathlib.Path, rel_prefix: str = "") -> str:
    """Digest a file tree with the package and AppImage layout, sorted by path bytes."""
    rows = []
    for path in sorted(root.rglob("*"), key=lambda p: p.as_posix()):
        if path.is_symlink() or not path.is_file():
            continue
        rel = path.relative_to(root).as_posix()
        if rel_prefix:
            rel = f"{rel_prefix}/{rel}"
        rows.append((rel, sha256_file(path)))
    rows.sort(key=lambda row: row[0].encode())
    text = "".join(f"{digest}  {rel}\n" for rel, digest in rows)
    return sha256_bytes(text.encode("utf-8"))


def read_product_version(path: pathlib.Path) -> str:
    text = path.read_text(encoding="utf-8")
    match = re.search(
        r'pub\s+const\s+LAUNCHER_PRODUCT_VERSION\s*:\s*&str\s*=\s*"([0-9.]+)"', text
    )
    if not match:
        raise PackageError(f"cannot read LAUNCHER_PRODUCT_VERSION from {path}")
    return match.group(1)


def check_version(value: str) -> bool:
    parts = value.split(".")
    return len(parts) == 4 and all(part.isdigit() for part in parts)


def safe_rel(rel: str) -> bool:
    if not rel or "\x00" in rel or "\\" in rel:
        return False
    if rel.startswith("/") or (len(rel) > 1 and rel[1] == ":"):
        return False
    parts = rel.split("/")
    if any(part in ("", ".", "..") for part in parts):
        return False
    for part in parts:
        stem = part.split(".")[0].lower()
        if stem in RESERVED_BASENAMES:
            return False
        if part.endswith((" ", ".")):
            return False
    return True


def pe_identity(path: pathlib.Path) -> dict:
    data = path.read_bytes()
    if len(data) < 0x40 or data[:2] != b"MZ":
        raise PackageError(f"{path} is not a PE file")
    pe = int.from_bytes(data[0x3C:0x40], "little")
    if pe + 24 > len(data) or data[pe:pe + 4] != b"PE\0\0":
        raise PackageError(f"{path} has no PE signature")
    coff = pe + 4
    machine = int.from_bytes(data[coff:coff + 2], "little")
    sections = int.from_bytes(data[coff + 2:coff + 4], "little")
    optional_size = int.from_bytes(data[coff + 16:coff + 18], "little")
    characteristics = int.from_bytes(data[coff + 18:coff + 20], "little")
    optional = coff + 20
    if optional + 2 > len(data):
        raise PackageError(f"{path} has a truncated optional header")
    magic = int.from_bytes(data[optional:optional + 2], "little")
    if magic != 0x20B:
        raise PackageError(f"{path} is not PE32+")
    subsystem = int.from_bytes(data[optional + 68:optional + 70], "little")
    dll_char = int.from_bytes(data[optional + 70:optional + 72], "little")
    directory_count = int.from_bytes(data[optional + 108:optional + 112], "little")
    directories = optional + 112
    section_table = optional + optional_size
    sections_list = []
    for index in range(sections):
        entry = section_table + index * 40
        if entry + 40 > len(data):
            break
        virtual_size = int.from_bytes(data[entry + 8:entry + 12], "little")
        virtual_address = int.from_bytes(data[entry + 12:entry + 16], "little")
        raw_size = int.from_bytes(data[entry + 16:entry + 20], "little")
        raw_pointer = int.from_bytes(data[entry + 20:entry + 24], "little")
        sections_list.append((virtual_address, virtual_size, raw_pointer, raw_size))

    def rva_to_offset(rva: int) -> int | None:
        for address, virtual_size, raw_pointer, raw_size in sections_list:
            if address <= rva < address + max(virtual_size, raw_size):
                delta = rva - address
                if delta < raw_size:
                    return raw_pointer + delta
        return None

    def read_cstr(offset: int) -> str:
        end = data.find(b"\0", offset)
        if end < 0:
            return ""
        return data[offset:end].decode("ascii", "replace")

    imports: list[str] = []

    def read_imports(index: int) -> None:
        if index >= directory_count:
            return
        rva = int.from_bytes(data[directories + index * 8:directories + index * 8 + 4],
                             "little")
        if not rva:
            return
        offset = rva_to_offset(rva)
        if offset is None:
            return
        stride = 20 if index == 1 else 32
        name_offset = 12 if index == 1 else 4
        while offset + stride <= len(data):
            descriptor = data[offset:offset + stride]
            if descriptor == b"\0" * stride:
                break
            name_rva = int.from_bytes(
                descriptor[name_offset:name_offset + 4], "little"
            )
            name_pointer = rva_to_offset(name_rva)
            if name_pointer is not None:
                name = read_cstr(name_pointer)
                if name:
                    imports.append(name)
            offset += stride

    read_imports(1)
    read_imports(13)
    return {
        "machine": machine,
        "magic": magic,
        "subsystem": subsystem,
        "dll": bool(characteristics & 0x2000),
        "high_entropy_va": bool(dll_char & 0x20),
        "imports": imports,
    }


def pe_pdb_paths(path: pathlib.Path) -> list[str]:
    data = path.read_bytes()
    if len(data) < 0x40 or data[:2] != b"MZ":
        return []
    pe = int.from_bytes(data[0x3C:0x40], "little")
    if pe + 24 > len(data) or data[pe:pe + 4] != b"PE\0\0":
        return []
    coff = pe + 4
    sections = int.from_bytes(data[coff + 2:coff + 4], "little")
    optional_size = int.from_bytes(data[coff + 16:coff + 18], "little")
    optional = coff + 20
    if int.from_bytes(data[optional:optional + 2], "little") != 0x20B:
        return []
    directory_count = int.from_bytes(data[optional + 108:optional + 112], "little")
    directories = optional + 112
    section_table = optional + optional_size
    sections_list = []
    for index in range(sections):
        entry = section_table + index * 40
        if entry + 40 > len(data):
            break
        sections_list.append((
            int.from_bytes(data[entry + 12:entry + 16], "little"),
            int.from_bytes(data[entry + 8:entry + 12], "little"),
            int.from_bytes(data[entry + 20:entry + 24], "little"),
            int.from_bytes(data[entry + 16:entry + 20], "little"),
        ))

    def rva_to_offset(rva: int) -> int | None:
        for address, virtual_size, raw_pointer, raw_size in sections_list:
            if address <= rva < address + max(virtual_size, raw_size):
                delta = rva - address
                if delta < raw_size:
                    return raw_pointer + delta
        return None

    if directory_count <= 6:
        return []
    rva = int.from_bytes(data[directories + 6 * 8:directories + 6 * 8 + 4], "little")
    size = int.from_bytes(data[directories + 6 * 8 + 4:directories + 6 * 8 + 8], "little")
    offset = rva_to_offset(rva) if rva else None
    if offset is None:
        return []
    paths = []
    count = size // 28
    for index in range(count):
        entry = offset + index * 28
        if entry + 28 > len(data):
            break
        debug_type = int.from_bytes(data[entry + 12:entry + 16], "little")
        data_size = int.from_bytes(data[entry + 16:entry + 20], "little")
        raw_pointer = int.from_bytes(data[entry + 24:entry + 28], "little")
        if debug_type != 2 or data_size < 24 or raw_pointer + data_size > len(data):
            continue
        if data[raw_pointer:raw_pointer + 4] != b"RSDS":
            continue
        name = data[raw_pointer + 24:raw_pointer + data_size]
        end = name.find(b"\0")
        if end >= 0:
            name = name[:end]
        text = name.decode("utf-8", "replace").strip()
        if text:
            paths.append(text)
    return paths


def forbidden_crt_import(imports: list[str]) -> str | None:
    for name in imports:
        lowered = name.lower()
        if lowered.startswith(CRT_PREFIXES):
            return name
        if lowered in ("ucrtbase.dll",) or lowered.startswith("api-ms-win-crt-"):
            return name
    return None


def validate_pe(path: pathlib.Path, role: str, require_dll: bool | None = None,
                findings: Findings | None = None) -> dict | None:
    def report(code: str, detail: str) -> None:
        if findings is not None:
            findings.error(code, role, detail)

    try:
        identity = pe_identity(path)
    except (OSError, PackageError) as exc:
        report("package-pe", str(exc))
        return None
    if identity["magic"] != 0x20B or identity["machine"] != 0x8664:
        report("package-pe", "image is not PE32+ x86-64")
    if require_dll is not None and identity["dll"] != require_dll:
        report("package-pe", f"DLL flag is {identity['dll']}, expected {require_dll}")
    if identity["subsystem"] not in (2, 3):
        report("package-pe", f"subsystem {identity['subsystem']} is not console or windows")
    crt = forbidden_crt_import(identity["imports"])
    if crt:
        report("package-crt", f"imports dynamic CRT {crt}")
    return identity


def copy_runtime_sources(source: pathlib.Path, dest: pathlib.Path) -> str:
    def included(parts: tuple[str, ...], name: str) -> bool:
        if parts and parts[0] in SOURCE_EXCLUDED_TOP:
            return False
        if name in SOURCE_EXCLUDED_DIRS or any(part in SOURCE_EXCLUDED_DIRS for part in parts):
            return False
        return not name.endswith(SOURCE_EXCLUDED_SUFFIXES)

    dest.mkdir(parents=True, exist_ok=True)
    for dirpath, dirnames, filenames in os.walk(source):
        rel_dir = pathlib.Path(dirpath).relative_to(source)
        parts = rel_dir.parts if rel_dir != pathlib.Path(".") else ()
        dirnames[:] = sorted(name for name in dirnames if included(parts + (name,), name))
        for name in sorted(filenames):
            if not included(parts, name):
                continue
            path = pathlib.Path(dirpath) / name
            if path.is_symlink():
                raise PackageError(f"the runtime source closure contains a symlink: {path}")
            if not path.is_file():
                continue
            rel = (rel_dir / name).as_posix()
            target = dest.joinpath(*pathlib.PurePosixPath(rel).parts)
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(path, target)
    return tree_digest(dest)


def build_harness_archive(bundle: pathlib.Path, archive: pathlib.Path) -> None:
    tmp = archive.with_name(archive.name + ".tmp")
    if tmp.exists():
        tmp.unlink()
    archive.parent.mkdir(parents=True, exist_ok=True)
    paths = sorted(
        (path for path in bundle.rglob("*") if path.is_file()),
        key=lambda path: path.relative_to(bundle).as_posix().encode(),
    )
    with zipfile.ZipFile(tmp, "w", compression=zipfile.ZIP_DEFLATED,
                         compresslevel=9) as handle:
        for path in paths:
            if path.is_symlink():
                raise PackageError(f"the shader harness bundle contains a symlink: {path}")
            rel = path.relative_to(bundle).as_posix()
            if rel.lower().endswith(".pdb"):
                raise PackageError(f"the shader harness bundle contains a PDB: {rel}")
            info = zipfile.ZipInfo(f"dist/{rel}", date_time=(1980, 1, 1, 0, 0, 0))
            info.compress_type = zipfile.ZIP_DEFLATED
            info.create_system = 3
            mode = 0o755 if path.suffix.lower() in (".exe", ".dll", ".pyd") else 0o644
            info.external_attr = (0o100000 | mode) << 16
            handle.writestr(info, path.read_bytes())
    tmp.replace(archive)


def verify_harness(archive: pathlib.Path, manifest_path: pathlib.Path,
                   findings: Findings, work: pathlib.Path) -> dict | None:
    if not archive.is_file():
        findings.error("harness-archive", str(archive), "the harness archive is missing")
        return None
    if not manifest_path.is_file():
        findings.error("harness-manifest", str(manifest_path), "the harness manifest is missing")
        return None
    try:
        manifest_bytes = manifest_path.read_bytes()
        manifest = json.loads(manifest_bytes.decode("utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        findings.error("harness-manifest", str(manifest_path), f"cannot be read: {exc}")
        return None
    if manifest.get("schema") != 1 or manifest.get("contract") != HARNESS_CONTRACT:
        findings.error("harness-manifest", "manifest.json", "schema or contract mismatch")
    if manifest.get("version") != HARNESS_VERSION:
        findings.error("harness-manifest", "manifest.json",
                       f"version is {manifest.get('version')!r}")
    if manifest.get("runtime_identifier") != "win-x64":
        findings.error("harness-manifest", "manifest.json", "runtime_identifier is not win-x64")
    if manifest.get("executable") != HARNESS_EXECUTABLE:
        findings.error("harness-manifest", "manifest.json", "executable is not the harness")
    if manifest.get("source_digest") != HARNESS_SOURCE_DIGEST:
        findings.error("harness-manifest", "manifest.json",
                       "source_digest does not match the accepted harness")
    files = manifest.get("files")
    if not isinstance(files, list) or not files:
        findings.error("harness-manifest", "manifest.json", "the file list is missing")
        return manifest
    listed = {}
    for entry in files:
        if not isinstance(entry, dict) or not isinstance(entry.get("path"), str):
            findings.error("harness-manifest", "manifest.json", "a file entry is malformed")
            continue
        rel = entry["path"]
        if not safe_rel(rel):
            findings.error("harness-path", rel, "unsafe harness file path")
            continue
        listed[rel] = entry
    executable = manifest.get("executable")
    if executable in listed:
        if listed[executable].get("sha256") != manifest.get("executable_sha256"):
            findings.error("harness-manifest", "manifest.json",
                           "the executable identity disagrees with its file entry")
    else:
        findings.error("harness-manifest", "manifest.json",
                       "the executable is not in the file list")

    extract_root = work / "harness"
    if extract_root.exists():
        shutil.rmtree(extract_root)
    extract_root.mkdir(parents=True)
    seen = set()
    try:
        with zipfile.ZipFile(archive) as handle:
            for info in handle.infolist():
                name = info.filename
                if not name or "\\" in name or name.startswith("/") or ".." in name.split("/"):
                    findings.error("harness-archive-path", name, "unsafe archive member")
                    continue
                parts = name.split("/", 1)
                if len(parts) != 2 or parts[0] != "dist":
                    findings.error("harness-archive-top", name,
                                   "member is outside the dist/ top folder")
                    continue
                rel = parts[1]
                if info.is_dir():
                    continue
                if not safe_rel(rel):
                    findings.error("harness-path", rel, "unsafe harness archive member")
                    continue
                if rel.lower().endswith(".pdb"):
                    findings.error("harness-pdb", rel, "the harness archive contains a PDB")
                if rel in seen:
                    findings.error("harness-duplicate", rel, "duplicate archive member")
                    continue
                seen.add(rel)
                target = extract_root.joinpath(*pathlib.PurePosixPath(rel).parts)
                target.parent.mkdir(parents=True, exist_ok=True)
                with handle.open(info) as source, target.open("wb") as out:
                    shutil.copyfileobj(source, out)
    except (OSError, zipfile.BadZipFile, RuntimeError) as exc:
        findings.error("harness-archive", str(archive), f"cannot be read: {exc}")
        return manifest
    for rel, entry in listed.items():
        path = extract_root.joinpath(*pathlib.PurePosixPath(rel).parts)
        if not path.is_file():
            findings.error("harness-missing", rel, "the harness archive is missing this file")
            continue
        if path.stat().st_size != entry.get("size"):
            findings.error("harness-size", rel, "the file size disagrees with the manifest")
        if sha256_file(path) != entry.get("sha256"):
            findings.error("harness-sha", rel, "the SHA-256 disagrees with the manifest")
    extras = {
        path.relative_to(extract_root).as_posix()
        for path in extract_root.rglob("*")
        if path.is_file()
    } - set(listed) - {"manifest.json"}
    for rel in sorted(extras):
        findings.warning("harness-extra", rel, "the harness archive has an unlisted file")
    return manifest


def read_zip_member_sha(archive: pathlib.Path, name: str) -> tuple[int, str] | None:
    try:
        with zipfile.ZipFile(archive) as handle:
            info = handle.getinfo(name)
            digest = hashlib.sha256()
            with handle.open(info) as reader:
                for chunk in iter(lambda: reader.read(1 << 20), b""):
                    digest.update(chunk)
            return info.file_size, digest.hexdigest()
    except (KeyError, OSError, zipfile.BadZipFile, RuntimeError):
        return None


def verify_zig(archive: pathlib.Path, findings: Findings) -> None:
    if not archive.is_file():
        findings.error("toolchain-archive", str(archive), "the Zig archive is missing")
        return
    size = archive.stat().st_size
    if size != ZIG_SIZE:
        findings.error("toolchain-size", str(archive), f"size {size} is not {ZIG_SIZE}")
    if sha256_file(archive) != ZIG_SHA256:
        findings.error("toolchain-sha", str(archive), "the Zig archive hash does not match")
    member = read_zip_member_sha(archive, ZIG_EXE_REL)
    if member is None:
        findings.error("toolchain-zig", ZIG_EXE_REL, "zig.exe is missing from the archive")
        return
    member_size, member_sha = member
    if member_size != ZIG_EXE_SIZE:
        findings.error("toolchain-zig", ZIG_EXE_REL, f"zig.exe size {member_size}")
    if member_sha != ZIG_EXE_SHA256:
        findings.error("toolchain-zig", ZIG_EXE_REL, "zig.exe hash does not match")
    try:
        with zipfile.ZipFile(archive) as handle:
            names = handle.namelist()
    except (OSError, zipfile.BadZipFile) as exc:
        findings.error("toolchain-archive", str(archive), f"cannot be read: {exc}")
        return
    top = {name.split("/", 1)[0] for name in names if "/" in name}
    expected_top = f"zig-x86_64-windows-{ZIG_VERSION}"
    if top != {expected_top}:
        findings.error("toolchain-top", str(archive),
                       f"top folders are {sorted(top)}, expected {expected_top}")
    for name in names:
        if name.lower().endswith(".pdb"):
            findings.error("toolchain-pdb", name, "the Zig archive contains a PDB")


def load_payload_pins(path: pathlib.Path) -> dict:
    data = json.loads(path.read_text(encoding="utf-8"))
    expected = data.get("expected") or {}
    for key in ("manifest_sha256", "tree_digest", "licenses_digest", "archive_sha256"):
        value = expected.get(key)
        if not isinstance(value, str) or len(value) != 64:
            raise PackageError(f"the Windows payload pins have no valid {key}")
    return data


def verify_payload(archive: pathlib.Path, pins: dict, findings: Findings,
                   work: pathlib.Path) -> dict | None:
    if not archive.is_file():
        findings.error("payload-archive", str(archive), "the payload archive is missing")
        return None
    expected = pins["expected"]
    size = archive.stat().st_size
    if size != expected.get("archive_size"):
        findings.error("payload-size", str(archive),
                       f"size {size} is not {expected.get('archive_size')}")
    if sha256_file(archive) != expected.get("archive_sha256"):
        findings.error("payload-sha", str(archive), "the payload archive hash does not match")
    top = pins["payload_name"]
    extract_root = work / "payload"
    if extract_root.exists():
        shutil.rmtree(extract_root)
    extract_root.mkdir(parents=True)
    try:
        with zipfile.ZipFile(archive) as handle:
            for info in handle.infolist():
                name = info.filename
                if not name or "\\" in name or name.startswith("/") or ".." in name.split("/"):
                    findings.error("payload-archive-path", name, "unsafe archive member")
                    continue
                parts = name.split("/", 1)
                if len(parts) != 2 or parts[0] != top:
                    findings.error("payload-archive-top", name,
                                   f"member is outside the {top}/ top folder")
                    continue
                rel = parts[1]
                if info.is_dir():
                    continue
                if not safe_rel(rel):
                    findings.error("payload-archive-path", rel, "unsafe payload archive member")
                    continue
                mode = (info.external_attr >> 16) & 0o170000
                if mode == 0o120000:
                    findings.error("payload-archive-symlink", rel, "symlink archive member")
                    continue
                target = extract_root.joinpath(*pathlib.PurePosixPath(rel).parts)
                target.parent.mkdir(parents=True, exist_ok=True)
                with handle.open(info) as source, target.open("wb") as out:
                    shutil.copyfileobj(source, out)
    except (OSError, zipfile.BadZipFile, RuntimeError) as exc:
        findings.error("payload-archive", str(archive), f"cannot be read: {exc}")
        return None
    manifest_path = extract_root / "manifest.json"
    if not manifest_path.is_file():
        findings.error("payload-manifest", "manifest.json", "the payload manifest is missing")
        return None
    manifest_sha = sha256_file(manifest_path)
    if manifest_sha != expected.get("manifest_sha256"):
        findings.error("payload-manifest", "manifest.json",
                       "the payload manifest hash does not match the pins")
    try:
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        findings.error("payload-manifest", "manifest.json", f"cannot be read: {exc}")
        return None
    tree = tree_digest(extract_root)
    if tree != expected.get("tree_digest"):
        findings.error("payload-tree", "payload", "the payload tree digest does not match")
    licenses = tree_digest(extract_root / "licenses")
    if licenses != expected.get("licenses_digest"):
        findings.error("payload-licenses", "licenses",
                       "the payload licence digest does not match")
    if manifest.get("file_count") != expected.get("file_count"):
        findings.error("payload-count", "manifest.json", "the file count does not match")
    if manifest.get("total_bytes") != expected.get("total_bytes"):
        findings.error("payload-bytes", "manifest.json", "the total bytes do not match")
    manifest_dependencies = {
        entry.get("name"): entry.get("version")
        for entry in manifest.get("dependencies") or []
        if isinstance(entry, dict) and isinstance(entry.get("name"), str)
    }
    pinned_dependencies = {
        entry["name"]: entry["version"] for entry in pins.get("dependencies") or []
    }
    if manifest_dependencies != pinned_dependencies:
        findings.error("payload-dependencies", "manifest.json",
                       "the dependency pins do not match the payload pins")
    if list(manifest.get("required_imports") or []) != list(pins.get("required_imports") or []):
        findings.error("payload-imports", "manifest.json",
                       "the required import list does not match the payload pins")
    for rel in (pins.get("license_notices") or {}).get("required") or []:
        path = extract_root / rel
        if not path.is_file() or path.stat().st_size == 0:
            findings.error("payload-notice", rel, "required licence or notice is missing or empty")
    return {
        "manifest": manifest,
        "manifest_sha256": manifest_sha,
        "tree_digest": tree,
        "licenses_digest": licenses,
    }


_OWNER_PATTERNS: tuple[list[re.Pattern[str]], list[re.Pattern[str]]] | None = None


def owner_patterns() -> tuple[list[re.Pattern[str]], list[re.Pattern[str]]]:
    global _OWNER_PATTERNS
    if _OWNER_PATTERNS is not None:
        return _OWNER_PATTERNS
    home = pathlib.Path.home().as_posix()
    user = pathlib.Path.home().name
    hard = [
        re.compile(re.escape(home) + r"(?:/|\b)", re.IGNORECASE),
        re.compile(r"(?<![\w.-])/home/" + re.escape(user) + r"(?:/|\b)", re.IGNORECASE),
        re.compile(r"(?<![\w.-])/Users/" + re.escape(user) + r"(?:/|\b)", re.IGNORECASE),
        re.compile(r"[A-Za-z]:\\+Users\\+" + re.escape(user) + r"(?:\\|\b)", re.IGNORECASE),
        re.compile(re.escape(str(REPO_ROOT)), re.IGNORECASE),
        re.compile(re.escape(REPO_ROOT.parent.name), re.IGNORECASE),
        re.compile(r"\.cargo/registry", re.IGNORECASE),
    ]
    generic_compiled = [
        re.compile(r"(?<![\w.-])/home/([A-Za-z0-9._-]+)(?=/|\b)", re.IGNORECASE),
        re.compile(r"(?<![\w.-])/Users/([A-Za-z0-9._-]+)(?=/|\b)", re.IGNORECASE),
        re.compile(r"[A-Za-z]:\\+Users\\+([A-Za-z0-9._ -]+?)(?=\\|\b)", re.IGNORECASE),
    ]
    _OWNER_PATTERNS = (hard, generic_compiled)
    return _OWNER_PATTERNS


def scan_bytes(data: bytes, rel: str, findings: Findings, dry_run: bool,
               allow_paths: set[str], review_generic: bool = False) -> None:
    if rel in allow_paths:
        if dry_run:
            findings.warning("scan-skipped", rel,
                             "path-privacy scan skipped for the development launcher")
        return
    hard_patterns, generic_patterns = owner_patterns()
    texts = [data.decode("latin-1", "ignore")]
    if len(data) >= 2:
        texts.append(data.decode("utf-16-le", "ignore"))
    for text in texts:
        hard_hit = False
        for pattern in hard_patterns:
            for match in pattern.finditer(text):
                hard_hit = True
                findings.error("owner-path", rel,
                               "personal home, build-account, workspace or Cargo registry path "
                               f"{match.group(0)[:120]}")
        if not hard_hit:
            for pattern in generic_patterns:
                for match in pattern.finditer(text):
                    user = (match.group(1) or "").strip().lower()
                    if user in PLACEHOLDER_USERS:
                        continue
                    detail = f"personal home path {match.group(0)[:120]}"
                    if dry_run:
                        findings.warning("generic-personal-path", rel, detail)
                    elif review_generic:
                        findings.warning("third-party-personal-path", rel, detail)
                    else:
                        findings.error("generic-personal-path", rel, detail)


def scan_tree(root: pathlib.Path, findings: Findings, dry_run: bool,
              allow_paths: set[str]) -> None:
    nested = {PYTHON_PAYLOAD_ARCHIVE_REL, HARNESS_ARCHIVE_REL, ZIG_ARCHIVE_REL}
    for path in sorted(root.rglob("*"), key=lambda p: p.as_posix()):
        if path.is_symlink() or not path.is_file():
            continue
        rel = path.relative_to(root).as_posix()
        if rel in nested:
            continue
        try:
            data = path.read_bytes()
        except OSError as exc:
            findings.error("package-read", rel, f"cannot be read: {exc}")
            continue
        scan_bytes(data, rel, findings, dry_run, allow_paths)
    for rel, archive in (
        (PYTHON_PAYLOAD_ARCHIVE_REL, root / PYTHON_PAYLOAD_ARCHIVE_REL),
        (HARNESS_ARCHIVE_REL, root / HARNESS_ARCHIVE_REL),
    ):
        if archive.is_file():
            scan_nested_archive(archive, rel, findings, dry_run)
    zig = root / ZIG_ARCHIVE_REL
    if zig.is_file():
        try:
            with zipfile.ZipFile(zig) as handle:
                for name in handle.namelist():
                    scan_bytes(name.encode("utf-8"), f"{ZIG_ARCHIVE_REL}!{name}",
                               findings, dry_run, set())
        except (OSError, zipfile.BadZipFile) as exc:
            findings.error("toolchain-archive", ZIG_ARCHIVE_REL, f"cannot be read: {exc}")


def scan_nested_archive(archive: pathlib.Path, prefix: str, findings: Findings,
                        dry_run: bool) -> None:
    try:
        with zipfile.ZipFile(archive) as handle:
            for info in handle.infolist():
                name = info.filename
                if info.is_dir():
                    continue
                rel = f"{prefix}!{name}"
                if name.lower().endswith(".pdb"):
                    findings.error("nested-pdb", rel, "a nested archive contains a PDB")
                    continue
                if name.lower().endswith(('.zip', '.tar', '.gz', '.xz', '.7z', '.rar')):
                    findings.warning("nested-archive-skip", rel,
                                     "a nested archive inside this archive was not scanned")
                    continue
                try:
                    data = handle.read(info)
                except (OSError, RuntimeError, zipfile.BadZipFile) as exc:
                    findings.error("nested-read", rel, f"cannot be read: {exc}")
                    continue
                scan_bytes(data, rel, findings, dry_run, set(), review_generic=True)
    except (OSError, zipfile.BadZipFile) as exc:
        findings.error("nested-archive", prefix, f"cannot be read: {exc}")


def layout_rule(rel: str) -> str | None:
    parts = rel.split("/")
    if not safe_rel(rel):
        return "unsafe path"
    if len(parts) == 1:
        if parts[0] not in ("xenoblade-launcher.exe", "manifest.json", "README.txt"):
            return "unexpected top-level file"
        return None
    if parts[0] not in ("share", "licenses"):
        return "unexpected top-level directory"
    if parts[0] == "licenses":
        return None
    if len(parts) == 2:
        return "unexpected file directly under share"
    if len(parts) >= 3 and parts[0] == "share":
        group = parts[1]
        if group == "runtime-native":
            if parts[2] in SOURCE_EXCLUDED_TOP:
                return "excluded runtime-native directory"
            if any(part in SOURCE_EXCLUDED_DIRS for part in parts[2:]):
                return "generated or test directory in the source closure"
        elif group == "windows-runtime":
            if len(parts) == 3:
                if parts[2] not in {f"{title}_rt.{suffix}" for title in TITLES
                                    for suffix in ("dll", "lib", "map")}:
                    return "unexpected windows-runtime entry"
            elif parts[2] != "fonts":
                return "unexpected windows-runtime subdirectory"
        elif group == "shader-harness":
            if len(parts) == 3:
                if parts[2] not in (HARNESS_ARCHIVE_NAME, "manifest.json"):
                    return "unexpected shader-harness entry"
            elif parts[2] != "licenses":
                return "unexpected shader-harness subdirectory"
        elif group == "python-payload":
            if len(parts) != 3 or parts[2] not in (
                PYTHON_PAYLOAD_ARCHIVE_NAME, "manifest.json"
            ):
                return "unexpected python-payload entry"
        elif group == "toolchain":
            if len(parts) != 3 or parts[2] != ZIG_ARCHIVE_NAME:
                return "unexpected toolchain entry"
        else:
            return "unexpected share subdirectory"
    return None


def check_entry_rules(rel: str, findings: Findings) -> None:
    lowered = rel.lower()
    name = rel.rsplit("/", 1)[-1].lower()
    if lowered.endswith((".pdb", ".pyc", ".pyo", ".orig", ".rej")):
        findings.error("package-entry", rel, "PDB, bytecode or patch-residue entry")
    parts = rel.split("/")
    if any(part.startswith(".") for part in parts[:-1]):
        findings.error("package-entry", rel, "hidden path segment or metadata")
    if parts[-1].startswith(".") and not rel.startswith("share/runtime-native/"):
        findings.error("package-entry", rel, "hidden file outside the source closure")
    if "__pycache__" in parts:
        findings.error("package-entry", rel, "generated bytecode directory")
    if pathlib.PurePosixPath(rel).stem.lower() == "agents":
        findings.error("package-entry", rel, "private assistant instruction file")
    if "nxrt.log" in lowered or lowered.endswith(".log"):
        findings.error("package-entry", rel, "generated log")
    if lowered.startswith(("app/", "tools/")):
        findings.error("package-entry", rel, "upstream application payload")
    if name.endswith((".dll", ".exe")) and (
        name in VENDOR_NAMES or any(name.startswith(prefix) for prefix in VENDOR_NAMES)
    ):
        findings.error("package-vendor-binary", rel, "vendor graphics binary")
    if name.endswith(".dll") and (
        name.startswith(CRT_PREFIXES)
        or name in ("ucrtbase.dll",)
        or name.startswith("api-ms-win-crt-")
    ):
        findings.error("package-crt-dll", rel, "dynamic CRT DLL")
    rule = layout_rule(rel)
    if rule:
        findings.error("package-layout", rel, rule)


def manifest_paths(data: dict) -> list[str]:
    launcher = data.get("launcher") or {}
    harness = data.get("shader_harness") or {}
    runtime_sources = data.get("runtime_sources") or {}
    notices = data.get("notices") or {}
    notice_license = notices.get("license") or {}
    notice_third = notices.get("third_party") or {}
    harness_licenses = notices.get("shader_harness_licenses") or {}
    runtime_notices = notices.get("runtime_native") or {}
    titles = (data.get("windows_runtime") or {}).get("titles") or {}
    paths = [
        launcher.get("path"),
        harness.get("archive"),
        harness.get("manifest"),
        runtime_sources.get("path"),
        notice_license.get("path"),
        notice_third.get("path"),
        harness_licenses.get("path"),
        runtime_notices.get("license"),
        runtime_notices.get("third_party"),
        runtime_notices.get("codec_notices"),
    ]
    for title in TITLES:
        entry = titles.get(title) or {}
        paths.extend((entry.get("dll"), entry.get("import_lib"), entry.get("map")))
    payload = data.get("python_payload") or {}
    paths.extend((payload.get("archive"), payload.get("manifest")))
    toolchain = data.get("toolchain") or {}
    zig = toolchain.get("zig") if isinstance(toolchain, dict) else None
    if isinstance(zig, dict):
        paths.append(zig.get("archive"))
    return [rel for rel in paths if isinstance(rel, str)]


def verify_manifest(root: pathlib.Path, findings: Findings, version_hint: str | None,
                    dry_run: bool) -> dict | None:
    manifest_path = root / "manifest.json"
    if not manifest_path.is_file():
        findings.error("package-manifest", "manifest.json", "the package manifest is missing")
        return None
    try:
        data = json.loads(manifest_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        findings.error("package-manifest", "manifest.json", f"cannot be read: {exc}")
        return None
    if data.get("schema") != 1:
        findings.error("package-manifest", "schema", "schema is not 1")
    version = data.get("version")
    if not isinstance(version, str) or not check_version(version):
        findings.error("package-manifest", "version", "version is not four numeric components")
    elif version_hint is not None and version != version_hint:
        findings.error("package-manifest", "version",
                       f"version {version} is not {version_hint}")
    if data.get("platform") != WINDOWS_X64:
        findings.error("package-manifest", "platform", "platform is not windows-x86_64")

    def field_error(section: str, key: str, detail: str) -> None:
        findings.error("package-manifest", f"{section}.{key}", detail)

    launcher = data.get("launcher") or {}
    if launcher.get("path") != "xenoblade-launcher.exe":
        field_error("launcher", "path", "launcher path is not xenoblade-launcher.exe")
    hex64(launcher.get("sha256"), "launcher.sha256", findings)

    harness = data.get("shader_harness") or {}
    for key, wanted in (
        ("version", HARNESS_VERSION),
        ("archive", HARNESS_ARCHIVE_REL),
        ("manifest", HARNESS_MANIFEST_REL),
        ("runtime_identifier", "win-x64"),
        ("executable", HARNESS_EXECUTABLE),
        ("source_digest", HARNESS_SOURCE_DIGEST),
    ):
        if harness.get(key) != wanted:
            field_error("shader_harness", key, f"is {harness.get(key)!r}, expected {wanted!r}")
    if harness.get("contract") != HARNESS_CONTRACT:
        field_error("shader_harness", "contract", "contract is not 1")
    for key in ("archive_sha256", "manifest_sha256"):
        hex64(harness.get(key), f"shader_harness.{key}", findings)

    runtime_sources = data.get("runtime_sources") or {}
    if runtime_sources.get("path") != "share/runtime-native":
        field_error("runtime_sources", "path", "path mismatch")
    hex64(runtime_sources.get("digest"), "runtime_sources.digest", findings)

    windows_runtime = data.get("windows_runtime") or {}
    if windows_runtime.get("abi_version") != 3:
        field_error("windows_runtime", "abi_version", "abi_version is not 3")
    titles = windows_runtime.get("titles") or {}
    if set(titles) != set(TITLES):
        field_error("windows_runtime", "titles", "the four title entries are not present")
    for title in TITLES:
        entry = titles.get(title) or {}
        for key, wanted in (
            ("dll", f"share/windows-runtime/{title}_rt.dll"),
            ("import_lib", f"share/windows-runtime/{title}_rt.lib"),
            ("map", f"share/windows-runtime/{title}_rt.map"),
        ):
            if entry.get(key) != wanted:
                field_error(f"windows_runtime.{title}", key, f"is {entry.get(key)!r}")
        for key in ("dll_sha256", "import_lib_sha256", "map_sha256"):
            hex64(entry.get(key), f"windows_runtime.{title}.{key}", findings)

    notices = data.get("notices") or {}
    notice_license = notices.get("license") or {}
    if notice_license.get("path") != "licenses/LICENSE":
        field_error("notices.license", "path", "path mismatch")
    hex64(notice_license.get("sha256"), "notices.license.sha256", findings)
    notice_third = notices.get("third_party") or {}
    if notice_third.get("path") != "licenses/THIRD_PARTY_NOTICES.md":
        field_error("notices.third_party", "path", "path mismatch")
    hex64(notice_third.get("sha256"), "notices.third_party.sha256", findings)
    harness_licenses = notices.get("shader_harness_licenses") or {}
    if harness_licenses.get("path") != "licenses/shader-harness":
        field_error("notices.shader_harness_licenses", "path", "path mismatch")
    hex64(harness_licenses.get("digest"), "notices.shader_harness_licenses.digest", findings)
    runtime_notices = notices.get("runtime_native") or {}
    for key, wanted in (
        ("license", "licenses/runtime-native/LICENSE"),
        ("third_party", "licenses/runtime-native/THIRD_PARTY_NOTICES.md"),
        ("codec_notices", "licenses/runtime-native/CODECS_NOTE.md"),
    ):
        if runtime_notices.get(key) != wanted:
            field_error("notices.runtime_native", key, f"is {runtime_notices.get(key)!r}")
    for rel in manifest_paths(data):
        if not safe_rel(rel):
            findings.error("package-manifest-path", rel, "the manifest path is not safe")
    return data


def hex64(value, name: str, findings: Findings) -> None:
    if not isinstance(value, str) or not re.fullmatch(r"[0-9a-fA-F]{64}", value):
        findings.error("package-manifest", name, "is not 64 hex characters")


def verify_manifest_files(root: pathlib.Path, data: dict, findings: Findings,
                          work: pathlib.Path, dry_run: bool) -> None:
    if any(not safe_rel(rel) for rel in manifest_paths(data)):
        return
    launcher_rel = data["launcher"]["path"]
    launcher = root / launcher_rel
    if not launcher.is_file():
        findings.error("package-launcher", launcher_rel, "the launcher is missing")
    else:
        validate_pe(launcher, launcher_rel, require_dll=False, findings=findings)
        if sha256_file(launcher) != data["launcher"]["sha256"]:
            findings.error("package-launcher", launcher_rel, "the SHA-256 does not match")
        pdb_paths = pe_pdb_paths(launcher)
        if pdb_paths:
            if dry_run:
                findings.warning("launcher-pdb", launcher_rel,
                                 f"embeds a PDB reference {pdb_paths[0]}")
            else:
                findings.error("launcher-pdb", launcher_rel,
                               f"embeds a PDB reference {pdb_paths[0]}")

    harness = data["shader_harness"]
    harness_archive = root / harness["archive"]
    if harness_archive.is_file():
        if sha256_file(harness_archive) != harness["archive_sha256"]:
            findings.error("harness-archive", harness["archive"], "SHA-256 does not match")
    else:
        findings.error("harness-archive", harness["archive"], "the harness archive is missing")
    manifest_path = root / harness["manifest"]
    if manifest_path.is_file():
        if sha256_file(manifest_path) != harness["manifest_sha256"]:
            findings.error("harness-manifest", harness["manifest"], "SHA-256 does not match")
        verify_harness(harness_archive, manifest_path, findings, work)
    else:
        findings.error("harness-manifest", harness["manifest"], "the harness manifest is missing")

    runtime_sources = root / data["runtime_sources"]["path"]
    if not runtime_sources.is_dir():
        findings.error("runtime-sources", data["runtime_sources"]["path"],
                       "the source closure is missing")
    else:
        digest = tree_digest(runtime_sources)
        if digest != data["runtime_sources"]["digest"]:
            findings.error("runtime-sources", data["runtime_sources"]["path"],
                           "the source closure digest does not match")
        for path in runtime_sources.rglob("*"):
            if path.is_symlink():
                findings.error("runtime-sources", path.relative_to(root).as_posix(),
                               "the source closure contains a symlink")
                continue
            rel_parts = path.relative_to(runtime_sources).parts
            if rel_parts and rel_parts[0] in SOURCE_EXCLUDED_TOP:
                findings.error("runtime-sources", path.relative_to(root).as_posix(),
                               "the source closure contains an excluded directory")
            if any(part in SOURCE_EXCLUDED_DIRS for part in rel_parts):
                findings.error("runtime-sources", path.relative_to(root).as_posix(),
                               "the source closure contains a generated or test directory")
            if path.is_file() and path.name.endswith(SOURCE_EXCLUDED_SUFFIXES):
                findings.error("runtime-sources", path.relative_to(root).as_posix(),
                               "the source closure contains a generated file")

    for title in TITLES:
        entry = data["windows_runtime"]["titles"][title]
        dll = root / entry["dll"]
        if not dll.is_file():
            findings.error("windows-runtime", entry["dll"], "the runtime DLL is missing")
        else:
            validate_pe(dll, entry["dll"], require_dll=True, findings=findings)
            if sha256_file(dll) != entry["dll_sha256"]:
                findings.error("windows-runtime", entry["dll"], "SHA-256 does not match")
        for key, role in (("import_lib", "import library"), ("map", "map")):
            path = root / entry[key]
            if not path.is_file():
                findings.error("windows-runtime", entry[key], f"the {role} is missing")
            elif sha256_file(path) != entry[f"{key}_sha256"]:
                findings.error("windows-runtime", entry[key], f"the {role} SHA-256 does not match")

    notices = data["notices"]
    for key, rel in (
        ("license", notices["license"]["path"]),
        ("third_party", notices["third_party"]["path"]),
    ):
        path = root / rel
        if not path.is_file():
            findings.error("package-notice", rel, "the notice is missing")
        elif key == "license" and sha256_file(path) != notices["license"]["sha256"]:
            findings.error("package-notice", rel, "the licence SHA-256 does not match")
        elif key == "third_party" and sha256_file(path) != notices["third_party"]["sha256"]:
            findings.error("package-notice", rel, "the notice SHA-256 does not match")
    harness_licenses = root / notices["shader_harness_licenses"]["path"]
    if not harness_licenses.is_dir():
        findings.error("package-notice", notices["shader_harness_licenses"]["path"],
                       "the harness licence directory is missing")
    else:
        digest = tree_digest(harness_licenses)
        if digest != notices["shader_harness_licenses"]["digest"]:
            findings.error("package-notice", notices["shader_harness_licenses"]["path"],
                           "the harness licence digest does not match")
    for key in ("license", "third_party", "codec_notices"):
        rel = notices["runtime_native"][key]
        if not (root / rel).is_file():
            findings.error("package-notice", rel, "the runtime-native notice is missing")
    codec_note = root / notices["runtime_native"]["codec_notices"]
    if codec_note.is_file():
        text = codec_note.read_text(encoding="utf-8", errors="replace").lower()
        for group in CODEC_REQUIRED:
            missing = [token for token in group if token not in text]
            if missing:
                findings.error("codec-notice", notices["runtime_native"]["codec_notices"],
                               f"missing {', '.join(missing)}")

    payload = data.get("python_payload")
    if not isinstance(payload, dict):
        findings.error("package-manifest", "python_payload", "the payload entry is missing")
    else:
        for key, wanted in (
            ("archive", PYTHON_PAYLOAD_ARCHIVE_REL),
            ("manifest", PYTHON_PAYLOAD_MANIFEST_REL),
        ):
            if payload.get(key) != wanted:
                findings.error("package-manifest", f"python_payload.{key}",
                               f"is {payload.get(key)!r}")
        hex64(payload.get("archive_sha256"), "python_payload.archive_sha256", findings)
        hex64(payload.get("manifest_sha256"), "python_payload.manifest_sha256", findings)
        hex64(payload.get("tree_digest"), "python_payload.tree_digest", findings)
        hex64(payload.get("licenses_digest"), "python_payload.licenses_digest", findings)
        archive = root / payload["archive"]
        if not archive.is_file():
            findings.error("payload-archive", payload["archive"], "the payload archive is missing")
        else:
            if sha256_file(archive) != payload["archive_sha256"]:
                findings.error("payload-archive", payload["archive"], "SHA-256 does not match")
            if archive.stat().st_size != payload.get("archive_size"):
                findings.error("payload-archive", payload["archive"], "size does not match")
        payload_manifest = root / payload["manifest"]
        if payload_manifest.is_file():
            if sha256_file(payload_manifest) != payload["manifest_sha256"]:
                findings.error("payload-manifest", payload["manifest"], "SHA-256 does not match")
        else:
            findings.error("payload-manifest", payload["manifest"], "the payload manifest is missing")

    toolchain = data.get("toolchain")
    if toolchain is not None:
        zig = toolchain.get("zig") if isinstance(toolchain, dict) else None
        if not isinstance(zig, dict):
            findings.error("package-manifest", "toolchain.zig", "the Zig entry is malformed")
        else:
            if zig.get("archive") != ZIG_ARCHIVE_REL:
                findings.error("package-manifest", "toolchain.zig.archive", "path mismatch")
            hex64(zig.get("archive_sha256"), "toolchain.zig.archive_sha256", findings)
            if zig.get("archive_size") != ZIG_SIZE:
                findings.error("package-manifest", "toolchain.zig.archive_size", "size mismatch")
            archive = root / ZIG_ARCHIVE_REL
            if not archive.is_file():
                findings.error("toolchain-archive", ZIG_ARCHIVE_REL, "the Zig archive is missing")
            else:
                if sha256_file(archive) != ZIG_SHA256:
                    findings.error("toolchain-archive", ZIG_ARCHIVE_REL, "SHA-256 does not match")
                if archive.stat().st_size != ZIG_SIZE:
                    findings.error("toolchain-archive", ZIG_ARCHIVE_REL, "size does not match")


def required_entries(root: pathlib.Path, data: dict, findings: Findings) -> None:
    required = {
        "xenoblade-launcher.exe",
        "manifest.json",
        "README.txt",
        data["shader_harness"]["archive"],
        data["shader_harness"]["manifest"],
        data["runtime_sources"]["path"],
        data["notices"]["license"]["path"],
        data["notices"]["third_party"]["path"],
        data["notices"]["shader_harness_licenses"]["path"],
        data["notices"]["runtime_native"]["license"],
        data["notices"]["runtime_native"]["third_party"],
        data["notices"]["runtime_native"]["codec_notices"],
        data["python_payload"]["archive"],
        data["python_payload"]["manifest"],
    }
    for title in TITLES:
        entry = data["windows_runtime"]["titles"][title]
        required.update((entry["dll"], entry["import_lib"], entry["map"]))
    if isinstance(data.get("toolchain"), dict) and data["toolchain"].get("zig"):
        required.add(ZIG_ARCHIVE_REL)
    for rel in sorted(required):
        if not (root / rel).exists():
            findings.error("package-required", rel, "required entry is missing")


def verify_payload_identity(root: pathlib.Path, data: dict, findings: Findings,
                            work: pathlib.Path) -> None:
    pins = load_payload_pins(PINS_WINDOWS)
    expected = pins["expected"]
    entry = data.get("python_payload") or {}
    if entry.get("version") != pins["payload_version"]:
        findings.error("package-payload", "python_payload.version", "version mismatch")
    if entry.get("abi") != pins["python"]["abi"]:
        findings.error("package-payload", "python_payload.abi", "ABI mismatch")
    for key, wanted in (
        ("manifest_sha256", expected["manifest_sha256"]),
        ("tree_digest", expected["tree_digest"]),
        ("licenses_digest", expected["licenses_digest"]),
        ("archive_sha256", expected["archive_sha256"]),
        ("archive_size", expected["archive_size"]),
    ):
        if entry.get(key) != wanted:
            findings.error("package-payload", f"python_payload.{key}",
                           f"{entry.get(key)!r} is not {wanted!r}")
    archive = root / PYTHON_PAYLOAD_ARCHIVE_REL
    if not archive.is_file():
        return
    result = verify_payload(archive, pins, findings, work / "payload-identity")
    copied = root / PYTHON_PAYLOAD_MANIFEST_REL
    archive_manifest = work / "payload-identity" / "payload" / "manifest.json"
    if result is not None and copied.is_file() and archive_manifest.is_file():
        if copied.read_bytes() != archive_manifest.read_bytes():
            findings.error("package-payload", PYTHON_PAYLOAD_MANIFEST_REL,
                           "the copied manifest differs from the archive manifest")


def verify_tree(root: pathlib.Path, findings: Findings, version_hint: str | None,
                dry_run: bool, work: pathlib.Path) -> dict | None:
    if not root.is_dir():
        findings.error("package-root", str(root), "the package folder is missing")
        return None
    entries = []
    for path in root.rglob("*"):
        if path.is_symlink():
            findings.error("package-symlink", path.relative_to(root).as_posix(),
                           "symlinks are not allowed")
            continue
        if path.is_file():
            entries.append(path.relative_to(root).as_posix())
    entries.sort(key=lambda rel: rel.encode())
    lower = {}
    for rel in entries:
        lowered = rel.lower()
        if lowered in lower and lower[lowered] != rel:
            findings.error("package-case-collision", rel,
                           f"collides with {lower[lowered]}")
        lower[lowered] = rel
        check_entry_rules(rel, findings)
    data = verify_manifest(root, findings, version_hint, dry_run)
    if data is None:
        return None
    required_entries(root, data, findings)
    verify_manifest_files(root, data, findings, work, dry_run)
    verify_payload_identity(root, data, findings, work)
    allow_paths = {"xenoblade-launcher.exe"} if dry_run else set()
    scan_tree(root, findings, dry_run, allow_paths)
    return data


def verify_zip(archive: pathlib.Path, findings: Findings, version_hint: str | None,
               dry_run: bool, work: pathlib.Path) -> dict | None:
    if not archive.is_file():
        findings.error("package-archive", str(archive), "the package archive is missing")
        return None
    try:
        with zipfile.ZipFile(archive) as handle:
            infos = handle.infolist()
    except (OSError, zipfile.BadZipFile) as exc:
        findings.error("package-archive", str(archive), f"cannot be read: {exc}")
        return None
    if not infos:
        findings.error("package-archive", str(archive), "the archive is empty")
        return None
    tops = set()
    names = []
    seen_names = set()
    for info in infos:
        name = info.filename
        if not name or "\\" in name or name.startswith("/") or ".." in name.split("/"):
            findings.error("package-archive-path", name, "unsafe archive member")
            continue
        parts = name.split("/", 1)
        if len(parts) != 2:
            findings.error("package-archive-top", name, "member has no top folder")
            continue
        if name in seen_names:
            findings.error("package-archive-duplicate", name, "duplicate archive member")
            continue
        seen_names.add(name)
        tops.add(parts[0])
        names.append(name)
        if info.is_dir():
            findings.error("package-archive-dir", name, "directory entries are not expected")
            continue
        if info.date_time != (1980, 1, 1, 0, 0, 0):
            findings.error("package-archive-time", name, "timestamp is not fixed")
        if info.create_system != 3:
            findings.error("package-archive-system", name, "create_system is not 3")
        mode = (info.external_attr >> 16) & 0o777
        expected = 0o755 if name.lower().endswith((".exe", ".dll", ".pyd")) else 0o644
        if mode != expected:
            findings.error("package-archive-mode", name,
                           f"mode {mode:04o}, expected {expected:04o}")
        if info.external_attr & 0o170000 == 0o120000:
            findings.error("package-archive-symlink", name, "symlink archive member")
        if info.flag_bits & 0x1:
            findings.error("package-archive-encrypted", name, "encrypted archive member")
        if info.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED):
            findings.error("package-archive-compression", name, "unsupported compression")
        if info.extra or info.comment:
            findings.error("package-archive-extra", name, "extra fields or comments are not fixed")
        if info.create_version > 20 or info.extract_version > 20:
            findings.error("package-archive-version", name, "zip version is not fixed")
        if info.is_dir():
            continue
        check_entry_rules(parts[1], findings)
    if len(tops) != 1:
        findings.error("package-archive-top", str(archive),
                       f"expected one top folder, found {sorted(tops)}")
        return None
    top = tops.pop()
    if not top.startswith(TOP_PREFIX + "-") or not top.endswith("-windows-x64"):
        findings.error("package-archive-top", top, "top folder name is not the package name")
    version = top[len(TOP_PREFIX) + 1: -len("-windows-x64")]
    if not check_version(version):
        findings.error("package-archive-top", top, "top folder has no four-part version")
    if not names == sorted(names, key=lambda rel: rel.encode()):
        findings.error("package-archive-order", top, "entries are not sorted")
    lower = {}
    for name in names:
        lowered = name.lower()
        if lowered in lower and lower[lowered] != name:
            findings.error("package-case-collision", name, f"collides with {lower[lowered]}")
        lower[lowered] = name
    extract_root = work / "package"
    if extract_root.exists():
        shutil.rmtree(extract_root)
    extract_root.mkdir(parents=True)
    try:
        with zipfile.ZipFile(archive) as handle:
            for info in handle.infolist():
                if info.is_dir():
                    continue
                name = info.filename
                parts = name.split("/", 1)
                if len(parts) != 2 or not safe_rel(parts[1]):
                    continue
                target = extract_root.joinpath(*pathlib.PurePosixPath(parts[1]).parts)
                target.parent.mkdir(parents=True, exist_ok=True)
                with handle.open(info) as source, target.open("wb") as out:
                    shutil.copyfileobj(source, out)
    except (OSError, zipfile.BadZipFile, RuntimeError) as exc:
        findings.error("package-archive", str(archive), f"cannot be extracted: {exc}")
        return None
    return verify_tree(extract_root, findings, version_hint or version, dry_run, work)


def write_readme(root: pathlib.Path, version: str) -> None:
    text = f"""Xenoblade Recomp Launcher {version} for Windows x64
========================================================

This folder is a portable launcher package for Xenoblade 2, Xenoblade 3, Xenoblade 1 Definitive
Edition and Xenoblade X Definitive Edition. Start xenoblade-launcher.exe from this folder. Setup
prepares a native Windows build for the selected title in the install folder you choose, and Play
starts the prepared build.

Setup uses the runtime-native sources under share/, the managed Python payload under
share/python-payload, the pinned Zig toolchain under share/toolchain and the per-title runtime DLL,
import library and map under share/windows-runtime. Shader preparation uses the win-x64 harness
under share/shader-harness. The launcher does not copy game data into this package and does not
modify, replace or decrypt a game installation.

Contents
--------

xenoblade-launcher.exe        The launcher.
manifest.json                The package manifest and its file identities.
share/runtime-native         The public native runtime sources used by Setup.
share/windows-runtime        The prebuilt runtime DLL, import library and map for each title.
share/shader-harness         The win-x64 shader harness bundle and its manifest.
share/python-payload         The managed Python payload used by Setup and the optional PBR Workbench.
share/toolchain              The pinned Zig toolchain used by Setup.
licenses                     The project, runtime, harness and bundled-tool notices.

Licences
--------

The launcher and the native runtime are GPL-3.0-or-later. The licences and the third-party
notices are under licenses/. Read licenses/THIRD_PARTY_NOTICES.md and
licenses/runtime-native/CODECS_NOTE.md before redistributing this package.
"""
    (root / "README.txt").write_text(text, encoding="utf-8")


def write_manifest(root: pathlib.Path, version: str, launcher: pathlib.Path,
                   runtime_digest: str, runtime_dir: pathlib.Path,
                   harness_archive: pathlib.Path, harness_manifest: pathlib.Path,
                   payload: dict, payload_archive: pathlib.Path,
                   payload_manifest: pathlib.Path, include_zig: bool) -> dict:
    titles = {}
    for title in TITLES:
        entry = {
            "dll": f"share/windows-runtime/{title}_rt.dll",
            "import_lib": f"share/windows-runtime/{title}_rt.lib",
            "map": f"share/windows-runtime/{title}_rt.map",
            "dll_sha256": sha256_file(runtime_dir / f"{title}_rt.dll"),
            "import_lib_sha256": sha256_file(runtime_dir / f"{title}_rt.lib"),
            "map_sha256": sha256_file(runtime_dir / f"{title}_rt.map"),
        }
        titles[title] = entry
    manifest = {
        "schema": 1,
        "version": version,
        "platform": WINDOWS_X64,
        "launcher": {
            "path": "xenoblade-launcher.exe",
            "sha256": sha256_file(launcher),
        },
        "shader_harness": {
            "version": HARNESS_VERSION,
            "contract": HARNESS_CONTRACT,
            "archive": HARNESS_ARCHIVE_REL,
            "archive_sha256": sha256_file(harness_archive),
            "manifest": HARNESS_MANIFEST_REL,
            "manifest_sha256": sha256_file(harness_manifest),
            "source_digest": HARNESS_SOURCE_DIGEST,
            "runtime_identifier": "win-x64",
            "executable": HARNESS_EXECUTABLE,
        },
        "runtime_sources": {
            "path": "share/runtime-native",
            "digest": runtime_digest,
        },
        "windows_runtime": {
            "abi_version": 3,
            "titles": titles,
        },
        "python_payload": {
            "version": payload["manifest"]["version"],
            "abi": payload["manifest"]["abi"],
            "archive": PYTHON_PAYLOAD_ARCHIVE_REL,
            "archive_sha256": sha256_file(payload_archive),
            "archive_size": payload_archive.stat().st_size,
            "manifest": PYTHON_PAYLOAD_MANIFEST_REL,
            "manifest_sha256": payload["manifest_sha256"],
            "tree_digest": payload["tree_digest"],
            "licenses_digest": payload["licenses_digest"],
        },
        "notices": {
            "license": {
                "path": "licenses/LICENSE",
                "sha256": sha256_file(root / "licenses" / "LICENSE"),
            },
            "third_party": {
                "path": "licenses/THIRD_PARTY_NOTICES.md",
                "sha256": sha256_file(root / "licenses" / "THIRD_PARTY_NOTICES.md"),
            },
            "shader_harness_licenses": {
                "path": "licenses/shader-harness",
                "digest": tree_digest(root / "licenses" / "shader-harness"),
            },
            "runtime_native": {
                "license": "licenses/runtime-native/LICENSE",
                "third_party": "licenses/runtime-native/THIRD_PARTY_NOTICES.md",
                "codec_notices": "licenses/runtime-native/CODECS_NOTE.md",
            },
        },
    }
    if include_zig:
        manifest["toolchain"] = {
            "zig": {
                "version": ZIG_VERSION,
                "archive": ZIG_ARCHIVE_REL,
                "archive_sha256": ZIG_SHA256,
                "archive_size": ZIG_SIZE,
                "license": "licenses/zig-LICENSE",
            }
        }
    return manifest


def copy_notices(root: pathlib.Path, source_root: pathlib.Path,
                 harness_licenses: pathlib.Path) -> None:
    licenses = root / "licenses"
    licenses.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source_root / "LICENSE", licenses / "LICENSE")
    shutil.copyfile(source_root / "THIRD_PARTY_NOTICES.md", licenses / "THIRD_PARTY_NOTICES.md")
    runtime_dir = licenses / "runtime-native"
    runtime_dir.mkdir(parents=True, exist_ok=True)
    for name in ("LICENSE", "THIRD_PARTY_NOTICES.md"):
        shutil.copyfile(source_root / "runtime-native" / name, runtime_dir / name)
    shutil.copyfile(CODECS_NOTE_SOURCE, runtime_dir / "CODECS_NOTE.md")
    harness_target = licenses / "shader-harness"
    harness_target.mkdir(parents=True, exist_ok=True)
    if not harness_licenses.is_dir():
        raise PackageError(f"the shader-harness licence directory is missing: {harness_licenses}")
    for path in sorted(harness_licenses.iterdir(), key=lambda p: p.name):
        if path.is_file():
            shutil.copyfile(path, harness_target / path.name)
    share_licenses = root / "share" / "shader-harness" / "licenses"
    share_licenses.mkdir(parents=True, exist_ok=True)
    for path in sorted(harness_target.iterdir(), key=lambda p: p.name):
        if path.is_file():
            shutil.copyfile(path, share_licenses / path.name)


def normalize_modes(root: pathlib.Path) -> None:
    for path in sorted(root.rglob("*"), key=lambda p: p.as_posix()):
        if path.is_symlink():
            raise PackageError(f"the package contains a symlink: {path}")
        if not path.is_file():
            continue
        executable = path.suffix.lower() in (".exe", ".dll", ".pyd")
        os.chmod(path, 0o755 if executable else 0o644)


def write_zip(root: pathlib.Path, archive: pathlib.Path, top: str) -> None:
    tmp = archive.with_name(archive.name + ".tmp")
    if tmp.exists():
        tmp.unlink()
    archive.parent.mkdir(parents=True, exist_ok=True)
    paths = sorted(
        (path for path in root.rglob("*") if path.is_file()),
        key=lambda path: path.relative_to(root).as_posix().encode(),
    )
    with zipfile.ZipFile(tmp, "w", compression=zipfile.ZIP_DEFLATED,
                         compresslevel=9) as handle:
        for path in paths:
            rel = path.relative_to(root).as_posix()
            mode = 0o755 if path.suffix.lower() in (".exe", ".dll", ".pyd") else 0o644
            info = zipfile.ZipInfo(f"{top}/{rel}", date_time=(1980, 1, 1, 0, 0, 0))
            info.compress_type = zipfile.ZIP_DEFLATED
            info.create_system = 3
            info.external_attr = (0o100000 | mode) << 16
            handle.writestr(info, path.read_bytes())
    tmp.replace(archive)


def assemble(args: argparse.Namespace) -> int:
    version = args.version or read_product_version(
        REPO_ROOT / "launcher" / "crates" / "launcher-core" / "src" / "version.rs"
    )
    if not check_version(version):
        raise PackageError(f"the product version {version!r} is not four numeric components")
    top = f"{TOP_PREFIX}-{version}-windows-x64"
    output = args.output
    output = output.resolve()
    archive = (args.archive or (output.parent / f"{top}.zip")).resolve()
    if output == REPO_ROOT.resolve() or REPO_ROOT.resolve().is_relative_to(output):
        raise PackageError("the output folder must not contain the repository root")
    runtime_sources = args.runtime_sources.resolve()
    if output.is_relative_to(runtime_sources):
        raise PackageError("the output folder must not be inside the runtime source closure")
    windows_runtime = args.windows_runtime.resolve()
    for title in TITLES:
        for suffix in ("dll", "lib", "map"):
            path = windows_runtime / f"{title}_rt.{suffix}"
            if not path.is_file():
                raise PackageError(f"the runtime artifact is missing: {path}")
    launcher = args.launcher.resolve()
    if not launcher.is_file():
        raise PackageError(f"the launcher is missing: {launcher}")
    launcher_findings = Findings()
    if validate_pe(launcher, str(launcher), findings=launcher_findings) is None or \
            not launcher_findings.ok:
        launcher_findings.print()
        raise PackageError(f"the launcher is not a valid PE image: {launcher}")
    if not args.dry_run and pe_pdb_paths(launcher):
        raise PackageError("the launcher embeds a PDB reference; use --dry-run for a layout test")

    pins = load_payload_pins(args.payload_pins)
    if output.exists():
        shutil.rmtree(output)
    output.mkdir(parents=True)
    work = output.parent / f".{output.name}.work"
    if work.exists():
        shutil.rmtree(work)
    work.mkdir(parents=True)
    try:
        shutil.copyfile(launcher, output / "xenoblade-launcher.exe")
        runtime_digest = copy_runtime_sources(runtime_sources, output / "share" / "runtime-native")
        runtime_dir = output / "share" / "windows-runtime"
        runtime_dir.mkdir(parents=True, exist_ok=True)
        for title in TITLES:
            for suffix in ("dll", "lib", "map"):
                shutil.copyfile(windows_runtime / f"{title}_rt.{suffix}",
                                runtime_dir / f"{title}_rt.{suffix}")

        harness_archive = args.harness_archive
        if harness_archive is None:
            if args.harness_dir is None:
                raise PackageError("pass --harness-archive or --harness-dir")
            harness_archive = work / "shader-harness" / HARNESS_ARCHIVE_NAME
            harness_archive.parent.mkdir(parents=True, exist_ok=True)
            build_harness_archive(args.harness_dir.resolve(), harness_archive)
        harness_archive = harness_archive.resolve()
        harness_manifest = (args.harness_manifest or
                            (args.harness_dir.resolve() / "manifest.json"
                             if args.harness_dir else
                             harness_archive.with_name("manifest.json"))).resolve()
        harness_findings = Findings()
        verify_harness(harness_archive, harness_manifest, harness_findings, work / "harness-check")
        if not harness_findings.ok:
            harness_findings.print()
            raise PackageError("the shader harness did not pass verification")
        harness_target = output / "share" / "shader-harness"
        harness_target.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(harness_archive, harness_target / HARNESS_ARCHIVE_NAME)
        shutil.copyfile(harness_manifest, harness_target / "manifest.json")

        payload_archive = args.python_payload.resolve()
        payload_findings = Findings()
        payload = verify_payload(payload_archive, pins, payload_findings, work / "payload-check")
        if not payload_findings.ok or payload is None:
            payload_findings.print()
            raise PackageError("the Python payload did not pass verification")
        payload_dir = output / PYTHON_PAYLOAD_DIR
        payload_dir.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(payload_archive, payload_dir / PYTHON_PAYLOAD_ARCHIVE_NAME)
        extracted_manifest = work / "payload-check" / "payload" / "manifest.json"
        if not extracted_manifest.is_file():
            raise PackageError("the payload archive has no manifest")
        shutil.copyfile(extracted_manifest, payload_dir / "manifest.json")

        if args.zig is not None:
            zig = args.zig.resolve()
            zig_findings = Findings()
            verify_zig(zig, zig_findings)
            if not zig_findings.ok:
                zig_findings.print()
                raise PackageError("the Zig archive did not pass verification")
            toolchain_dir = output / "share" / "toolchain"
            toolchain_dir.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(zig, toolchain_dir / ZIG_ARCHIVE_NAME)
            with zipfile.ZipFile(zig) as handle:
                license_text = handle.read("zig-x86_64-windows-0.17.0/LICENSE")
            (output / "licenses").mkdir(parents=True, exist_ok=True)
            (output / "licenses" / "zig-LICENSE").write_bytes(license_text)

        copy_notices(output, args.licenses_source.resolve(),
                     args.harness_licenses.resolve())
        write_readme(output, version)
        manifest = write_manifest(
            output, version, output / "xenoblade-launcher.exe", runtime_digest, runtime_dir,
            output / "share" / "shader-harness" / HARNESS_ARCHIVE_NAME,
            output / "share" / "shader-harness" / "manifest.json",
            payload, payload_dir / PYTHON_PAYLOAD_ARCHIVE_NAME,
            payload_dir / "manifest.json", args.zig is not None,
        )
        (output / "manifest.json").write_text(
            json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8"
        )
        normalize_modes(output)

        findings = Findings()
        verify_tree(output, findings, version, args.dry_run, work / "tree-check")
        if not findings.ok:
            findings.print()
            raise PackageError("the assembled package did not pass verification")
        findings.print()
        write_zip(output, archive, top)
        archive_findings = Findings()
        verify_zip(archive, archive_findings, version, args.dry_run, work / "archive-check")
        if not archive_findings.ok:
            archive_findings.print()
            raise PackageError("the package archive did not pass verification")
        archive_findings.print()
        print(f"package: {output}")
        print(f"archive: {archive}")
        print(f"archive size: {archive.stat().st_size}")
        print(f"archive sha256: {sha256_file(archive)}")
        print(f"launcher sha256: {manifest['launcher']['sha256']}")
        print(f"runtime sources digest: {runtime_digest}")
        print(f"python payload manifest: {manifest['python_payload']['manifest_sha256']}")
        print(f"warnings: {len(findings.warnings) + len(archive_findings.warnings)}")
        return 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


def verify(args: argparse.Namespace) -> int:
    target = args.package.resolve()
    version = args.version
    work = pathlib.Path(tempfile.mkdtemp(prefix="xc2-win-package-verify-"))
    findings = Findings()
    try:
        if target.is_dir():
            data = verify_tree(target, findings, version, args.dry_run, work)
        elif target.is_file():
            data = verify_zip(target, findings, version, args.dry_run, work)
        else:
            findings.error("package", str(target), "the package does not exist")
            data = None
    finally:
        shutil.rmtree(work, ignore_errors=True)
    findings.print()
    report = {
        "ok": findings.ok,
        "package": str(target),
        "version": data.get("version") if data else None,
        "errors": len(findings.errors),
        "warnings": len(findings.warnings),
    }
    if args.json_path is not None:
        args.json_path.parent.mkdir(parents=True, exist_ok=True)
        args.json_path.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n",
                                  encoding="utf-8")
    if not findings.ok:
        print(f"package verification: {len(findings.errors)} error(s), "
              f"{len(findings.warnings)} warning(s)", file=sys.stderr)
        return 1
    print(f"package verification: ok ({len(findings.warnings)} warning(s))")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=("assemble", "verify"), default="assemble")
    parser.add_argument("--version", default=None,
                        help="product version; defaults to LAUNCHER_PRODUCT_VERSION")
    parser.add_argument("--launcher", type=pathlib.Path, default=None)
    parser.add_argument("--runtime-sources", type=pathlib.Path,
                        default=REPO_ROOT / "runtime-native")
    parser.add_argument("--windows-runtime", type=pathlib.Path, default=None)
    parser.add_argument("--harness-archive", type=pathlib.Path, default=None)
    parser.add_argument("--harness-dir", type=pathlib.Path, default=None)
    parser.add_argument("--harness-manifest", type=pathlib.Path, default=None)
    parser.add_argument("--harness-licenses", type=pathlib.Path,
                        default=REPO_ROOT / "shader-harness" / "licenses")
    parser.add_argument("--python-payload", type=pathlib.Path, default=None)
    parser.add_argument("--payload-pins", type=pathlib.Path, default=PINS_WINDOWS)
    parser.add_argument("--zig", type=pathlib.Path, default=None)
    parser.add_argument("--licenses-source", type=pathlib.Path, default=REPO_ROOT)
    parser.add_argument("--output", type=pathlib.Path, default=None)
    parser.add_argument("--archive", type=pathlib.Path, default=None)
    parser.add_argument("--package", type=pathlib.Path, default=None)
    parser.add_argument("--dry-run", action="store_true",
                        help="permit a development launcher with a PDB reference")
    parser.add_argument("--json", dest="json_path", type=pathlib.Path, default=None)
    args = parser.parse_args()
    if args.mode == "assemble":
        if args.launcher is None or args.windows_runtime is None or args.python_payload is None:
            parser.error("assemble mode needs --launcher, --windows-runtime and --python-payload")
        if args.output is None:
            parser.error("assemble mode needs --output")
        return assemble(args)
    if args.package is None:
        parser.error("verify mode needs --package")
    return verify(args)


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except PackageError as error:
        print(f"error: {error}", file=sys.stderr)
        raise SystemExit(1)
