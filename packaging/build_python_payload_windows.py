#!/usr/bin/env python3
"""Assemble the managed Windows x64 Python payload for the native Windows launcher.

The payload mirrors the Linux managed payload: a CPython interpreter, its standard library, the
pinned capstone, lz4, zstandard, Pillow and NumPy wheels, and the pinned nxrecomp lifter with the
maintained XB3 corrections. The interpreter, the site-packages tree, the licences and the manifest
are assembled from inputs that are verified against the pinned SHA-256 and size values before use.
No Windows binary is executed.

Output layout:

  python-payload-win-x64-3.13.18/
    manifest.json
    licenses/
      BUNDLED_TOOLS.txt  PYTHON-PSF.txt  VCRUNTIME-NOTICE.txt  NXRECOMP-PROVENANCE.txt
      DEPENDENCY-PROVENANCE.txt  nxrecomp-GPL-3.0.txt  capstone-LICENSE.TXT  lz4-LICENSE
      zstandard-LICENSE  pillow-LICENSE  numpy-LICENSE
    tools/python/
      python.exe  python313.dll  python3.dll  vcruntime140.dll  vcruntime140_1.dll  LICENSE.txt
      DLLs/  Lib/  Lib/site-packages/{capstone,lz4,zstandard,PIL,numpy,numpy.libs,nxrecomp,games}

The archive is deterministic: entries are sorted, timestamps are fixed, and modes are explicit.
A rebuild from unchanged inputs produces the same manifest, tree digest, licence digest and
archive.

Unused wheel content (NumPy tests, static link archives and wheel repair metadata) is excluded
while installing wheels. The NumPy, ntpath and json decoder sources are normalized byte for byte
with their original line endings, and the build fails if an excluded member remains or a pinned
normalization no longer matches.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import zipfile
import urllib.request

HERE = pathlib.Path(__file__).resolve().parent
REPO_ROOT = HERE.parent
PINS_PATH = HERE / "python-payload-pins-windows.json"
NXRECOMP_PATCH_SCRIPT = (
    REPO_ROOT / "runtime-native" / "targets" / "xc3ns2" / "native" / "patch_nxrecomp.py"
)
NXRECOMP_GAME_CONFIG = (
    REPO_ROOT
    / "runtime-native"
    / "targets"
    / "xc3ns2"
    / "native"
    / "games"
    / "xc3ns2"
    / "config.py"
)
GPL_TEXT = REPO_ROOT / "LICENSE"

# The official CPython Windows distribution carries build, interactive and optional material that
# the launcher does not use. The payload keeps the interpreter, the runtime DLLs it loads, the
# standard library and the pinned tool packages.
REMOVE_TREES = [
    "include",
    "libs",
    "tcl",
    "Scripts",
    "Lib/tkinter",
    "Lib/turtledemo",
    "Lib/idlelib",
    "Lib/venv",
    "Lib/ensurepip",
    "Lib/curses",
    "Lib/site-packages",
]
REMOVE_FILES = [
    "pythonw.exe",
    "DLLs/_tkinter.pyd",
    "DLLs/tcl86t.dll",
    "DLLs/tk86t.dll",
    "DLLs/_ctypes_test.pyd",
    "DLLs/_testbuffer.pyd",
    "DLLs/_testcapi.pyd",
    "DLLs/_testclinic.pyd",
    "DLLs/_testclinic_limited.pyd",
    "DLLs/_testconsole.pyd",
    "DLLs/_testimportmultiple.pyd",
    "DLLs/_testinternalcapi.pyd",
    "DLLs/_testlimitedcapi.pyd",
    "DLLs/_testmultiphase.pyd",
    "DLLs/_testsinglephase.pyd",
]

REQUIRED_FILES = [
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
]

# Wheel content that is not part of the runtime payload (NumPy tests and wheel repair
# metadata) is excluded by name; .lib link libraries are filtered by suffix.
NORMALIZE_DATASOURCE = (
    (b"/home/guido.foobar.txt", b"/home/example/foobar.txt", 1),
    # The pinned source has eight occurrences; all are documentation or comment
    # example paths.
    (b"/home/guido", b"/home/example", 8),
    (b"/home/alex", b"/home/example", 2),
)
NORMALIZED_DATASOURCE_SHA256 = (
    "66673bc4cfcfda7e32dd9d4d0f7f82410abc9f6aae7bbc07bd7f36e66dfb5bf1"
)
# Build-account prefixes in NumPy's generated config are matched by their generic
# Windows profile shape rather than by a literal account name.
NORMALIZE_CONFIG = (
    (re.compile(rb"C:/Users/[^/]+/AppData/Local/Temp/"), b"/build/", 4),
    (
        re.compile(
            rb"C:\\Users\\[^\\]+\\AppData\\Local\\Temp\\"
            rb"build-env-d_fxr4of\\Scripts\\python\.exe"
        ),
        b"/build/build-env-d_fxr4of/Scripts/python.exe",
        1,
    ),
)
NORMALIZED_CONFIG_SHA256 = (
    "018986af9603e130975c90527a90bfb3647ffdd47a563b02b88ab608cc90a90c"
)
NORMALIZE_NTPATH = (
    (
        b"# UNC drives, e.g. \\\\server\\share or \\\\?\\UNC\\server\\share",
        b"# UNC drives, e.g. a server-and-share pair or the extended UNC prefix",
        1,
    ),
    (
        b"# Any share UNC (eg \\\\server\\share)",
        b"# Any share UNC (e.g. the server-and-share form)",
        1,
    ),
)
NORMALIZED_NTPATH_SHA256 = (
    "338f6a86dd5b03153a75ca2905b3b9dc02cfa88e4387ab4e33ced56e6c290ff7"
)
NORMALIZE_DECODER = (
    (
        b"""(.*?)(["\\\\\\x00-\\x1f])""",
        b"""(.*?)([\\x00-\\x1f\\x22\\x5c])""",
        1,
    ),
)
NORMALIZED_DECODER_SHA256 = (
    "72373f01cbe277580997c8b2e2612ed27ff05b8db20fddf64c50bf03912ee65e"
)

INBOX_WINDOWS_DLLS = frozenset({
    "advapi32.dll", "bcrypt.dll", "comctl32.dll", "comdlg32.dll", "crypt32.dll",
    "dbghelp.dll", "dwmapi.dll", "gdi32.dll", "iphlpapi.dll", "kernel32.dll",
    "msvcrt.dll", "netapi32.dll", "normaliz.dll", "ntdll.dll", "ole32.dll",
    "oleaut32.dll", "powrprof.dll", "propsys.dll", "psapi.dll", "rpcrt4.dll",
    "secur32.dll", "setupapi.dll", "shell32.dll", "shlwapi.dll", "ucrtbase.dll",
    "user32.dll", "userenv.dll", "version.dll", "winhttp.dll", "wininet.dll",
    "winmm.dll", "wintrust.dll", "ws2_32.dll", "wtsapi32.dll",
})

VCRUNTIME_NOTICE = """Microsoft Visual C++ runtime DLLs
=================================

tools/python/vcruntime140.dll and tools/python/vcruntime140_1.dll are the unmodified runtime
files shipped inside the official CPython 3.13.18 Windows x86_64 distribution from
astral-sh/python-build-standalone release 20261211 (PSF-licensed distribution of CPython).

tools/python/Lib/site-packages/numpy.libs/msvcp140-a4c2229bdc2a2a630acdc095b4d86008.dll is the
Microsoft Visual C++ runtime DLL redistributed inside the pinned NumPy 2.3.5 Windows wheel. The
NumPy extension modules import this private copy together with the bundled vcruntime140.dll and
vcruntime140_1.dll.

These files are redistributed under the Microsoft Visual Studio 2015-2022 redistributable terms
that allow an application to deploy the Visual C++ runtime files with it. They are not built by
this project, are not modified, and are used only so that the bundled python.exe, the pinned
CPython 3.13 extension modules and the pinned NumPy extension modules can load on a Windows
machine that has no Visual C++ Redistributable installed. The Universal C Runtime (ucrtbase.dll
and api-ms-win-crt-*.dll) is a Windows component and is not bundled.

No warranty is given for these files; the authoritative terms are Microsoft's.
"""


def sha256_file(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def verify_file(path: pathlib.Path, expected_sha: str, expected_size: int) -> None:
    if not path.is_file():
        raise SystemExit(f"missing pinned input: {path}")
    actual_size = path.stat().st_size
    if actual_size != expected_size:
        raise SystemExit(f"size mismatch for {path.name}: {actual_size} != {expected_size}")
    actual = sha256_file(path)
    if actual != expected_sha:
        raise SystemExit(f"sha256 mismatch for {path.name}: {actual} != {expected_sha}")


def download(url: str, dest: pathlib.Path) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    tmp = dest.with_name(dest.name + ".part")
    print(f"downloading {url}")
    with urllib.request.urlopen(url, timeout=120) as response, tmp.open("wb") as out:
        shutil.copyfileobj(response, out, length=1 << 20)
    tmp.replace(dest)


def ensure_input(
    cache: pathlib.Path,
    name: str,
    url: str,
    sha: str,
    size: int,
    allow_download: bool,
) -> pathlib.Path:
    path = cache / name
    if not path.is_file():
        if not allow_download:
            raise SystemExit(f"missing input {path}; rerun with --download")
        download(url, path)
    verify_file(path, sha, size)
    return path


def remove_path(path: pathlib.Path) -> None:
    if path.is_symlink() or path.is_file():
        path.unlink()
    elif path.is_dir():
        shutil.rmtree(path)


def pe_identity(path: pathlib.Path) -> dict:
    data = path.read_bytes()
    if data[:2] != b"MZ":
        raise SystemExit(f"{path} is not a PE file (no MZ signature)")
    offset = int.from_bytes(data[0x3C:0x40], "little")
    if data[offset:offset + 4] != b"PE\0\0":
        raise SystemExit(f"{path} has no PE signature")
    machine = int.from_bytes(data[offset + 4:offset + 6], "little")
    characteristics = int.from_bytes(data[offset + 22:offset + 24], "little")
    magic = int.from_bytes(data[offset + 24:offset + 26], "little")
    subsystem = int.from_bytes(data[offset + 92:offset + 94], "little")
    optional_header = offset + 24
    dll_char = int.from_bytes(data[optional_header + 70:optional_header + 72], "little")
    return {
        "machine": machine,
        "magic": magic,
        "subsystem": subsystem,
        "dll": bool(characteristics & 0x2000),
        "high_entropy_va": bool(dll_char & 0x20),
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


def extract_python(archive: pathlib.Path, dest: pathlib.Path) -> pathlib.Path:
    with tarfile.open(archive, "r:gz") as tar:
        for member in tar.getmembers():
            if member.issym() or member.islnk():
                raise SystemExit(f"unexpected link in the CPython archive: {member.name}")
            if member.name.startswith("/") or ".." in pathlib.PurePosixPath(member.name).parts:
                raise SystemExit(f"unsafe tar member: {member.name}")
        tar.extractall(dest)
    root = dest / "python"
    for name in ("python.exe", "python313.dll", "python3.dll", "LICENSE.txt"):
        if not (root / name).is_file():
            raise SystemExit(f"the CPython archive has no {name}")
    return root


def prune_python(root: pathlib.Path) -> None:
    for rel in REMOVE_TREES:
        remove_path(root / rel)
    for rel in REMOVE_FILES:
        remove_path(root / rel)
    for cache in sorted(root.rglob("__pycache__"), key=lambda p: p.as_posix(), reverse=True):
        shutil.rmtree(cache)
    for path in sorted(root.rglob("*.pyc"), key=lambda p: p.as_posix()):
        path.unlink()
    for path in sorted(root.rglob("*"), key=lambda p: p.as_posix()):
        if path.is_symlink():
            raise SystemExit(f"unexpected symlink in the CPython distribution: {path}")
    for path in sorted(
        (p for p in root.rglob("*") if p.is_dir()), key=lambda p: len(p.parts), reverse=True
    ):
        if not any(path.iterdir()):
            path.rmdir()


def is_excluded_wheel_member(name: str) -> bool:
    parts = pathlib.PurePosixPath(name).parts
    if not parts:
        return False
    if parts[0] == "numpy" and "tests" in parts[1:]:
        return True
    return parts[-1] == "DELVEWHEEL"


def install_wheel(wheel: pathlib.Path, site_packages: pathlib.Path) -> list[str]:
    names: list[str] = []
    with zipfile.ZipFile(wheel) as archive:
        for info in archive.infolist():
            name = info.filename
            parts = pathlib.PurePosixPath(name).parts
            if not parts or name.startswith("/") or ".." in parts or "\\" in name:
                raise SystemExit(f"unsafe wheel member {name!r} in {wheel.name}")
            if info.is_dir():
                continue
            if info.external_attr >> 16 & 0o170000 == 0o120000:
                raise SystemExit(f"symlink in wheel {wheel.name}: {name}")
            if is_excluded_wheel_member(name):
                continue
            # Import and static libraries are link-time inputs, not runtime payload files.
            if name.lower().endswith(".lib"):
                continue
            target = site_packages.joinpath(*parts)
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(archive.read(info))
            names.append(name)
    return names


def normalize_file(
    path: pathlib.Path,
    replacements: tuple[tuple[bytes | re.Pattern, bytes, int], ...],
    expected_sha256: str,
) -> None:
    if not path.is_file():
        raise SystemExit(f"required normalization target is missing: {path}")
    data = path.read_bytes()
    for old, new, count in replacements:
        if isinstance(old, re.Pattern):
            data, actual = old.subn(new, data)
        else:
            actual = data.count(old)
            if actual == count:
                data = data.replace(old, new)
        if actual != count:
            raise SystemExit(
                f"normalization pattern {old!r} occurs {actual} times in {path.name}, expected {count}"
            )
    actual_sha = sha256_bytes(data)
    if actual_sha != expected_sha256:
        raise SystemExit(
            f"normalized {path.name} has SHA-256 {actual_sha}, expected {expected_sha256}"
        )
    path.write_bytes(data)


def normalize_wheel_sources(tools_python: pathlib.Path) -> None:
    normalize_file(
        tools_python / "Lib" / "site-packages" / "numpy" / "lib" / "_datasource.py",
        NORMALIZE_DATASOURCE,
        NORMALIZED_DATASOURCE_SHA256,
    )
    normalize_file(
        tools_python / "Lib" / "site-packages" / "numpy" / "__config__.py",
        NORMALIZE_CONFIG,
        NORMALIZED_CONFIG_SHA256,
    )
    normalize_file(
        tools_python / "Lib" / "ntpath.py",
        NORMALIZE_NTPATH,
        NORMALIZED_NTPATH_SHA256,
    )
    normalize_file(
        tools_python / "Lib" / "json" / "decoder.py",
        NORMALIZE_DECODER,
        NORMALIZED_DECODER_SHA256,
    )


def assert_excluded_members_absent(site_packages: pathlib.Path) -> None:
    offenders: list[str] = []
    for path in sorted(site_packages.rglob("*"), key=lambda p: p.as_posix()):
        if not path.is_file():
            continue
        rel = path.relative_to(site_packages).as_posix()
        if is_excluded_wheel_member(rel) or path.suffix.lower() in (".a", ".lib"):
            offenders.append(rel)
    if offenders:
        raise SystemExit(
            "excluded wheel members remain after installation: " + ", ".join(offenders[:10])
        )


def extract_nxrecomp_from_package(package: pathlib.Path, dest: pathlib.Path) -> pathlib.Path:
    packages = dest / "tools" / "python" / "Lib" / "site-packages"
    prefix = "tools/python/Lib/site-packages/"
    with zipfile.ZipFile(package) as archive:
        for info in archive.infolist():
            name = info.filename
            if not name.startswith(prefix) or info.is_dir():
                continue
            rel = name[len(prefix):]
            if not (rel == "nxrecomp" or rel.startswith("nxrecomp/")
                    or rel == "games" or rel.startswith("games/")):
                continue
            parts = pathlib.PurePosixPath(rel).parts
            if not parts or ".." in parts or rel.startswith("/") or "\\" in rel:
                raise SystemExit(f"unsafe package member {name!r}")
            target = packages.joinpath(*parts)
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(archive.read(info))
    return packages


def copy_nxrecomp_tree(
    source_packages: pathlib.Path, site_packages: pathlib.Path, pins: dict
) -> None:
    for component in pins["nxrecomp"]["components"]:
        root = source_packages / component
        if not root.is_dir():
            raise SystemExit(f"missing nxrecomp source {root}")
        for path in sorted(root.rglob("*"), key=lambda p: p.as_posix()):
            if path.is_symlink():
                raise SystemExit(f"symlink in nxrecomp source: {path}")
            if not path.is_file() or "__pycache__" in path.parts or path.suffix == ".pyc":
                continue
            rel = path.relative_to(source_packages).as_posix()
            target = site_packages.joinpath(*pathlib.PurePosixPath(rel).parts)
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(path, target)
    if not NXRECOMP_PATCH_SCRIPT.is_file():
        raise SystemExit(f"the maintained nxrecomp patch script is missing: {NXRECOMP_PATCH_SCRIPT}")
    if not NXRECOMP_GAME_CONFIG.is_file():
        raise SystemExit(f"the maintained XC3 game config is missing: {NXRECOMP_GAME_CONFIG}")
    env = dict(os.environ)
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    subprocess.run(
        [sys.executable, str(NXRECOMP_PATCH_SCRIPT), "--apply",
         "--package", str(site_packages / "nxrecomp")],
        check=True,
        env=env,
    )
    target_config = site_packages / "games" / "xc3ns2" / "config.py"
    target_config.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(NXRECOMP_GAME_CONFIG, target_config)
    entries: list[tuple[str, str]] = []
    for component in pins["nxrecomp"]["components"]:
        root = site_packages / component
        for path in sorted(root.rglob("*"), key=lambda p: p.as_posix()):
            if path.is_symlink():
                raise SystemExit(f"symlink in assembled nxrecomp: {path}")
            if not path.is_file() or "__pycache__" in path.parts or path.suffix == ".pyc":
                continue
            entries.append((path.relative_to(site_packages).as_posix(), sha256_file(path)))
    entries.sort(key=lambda item: item[0].encode())
    text = "".join(f"{digest}  {rel}\n" for rel, digest in entries)
    digest = sha256_bytes(text.encode())
    if digest != pins["nxrecomp"]["tree_sha256"]:
        raise SystemExit(
            f"nxrecomp source digest mismatch: {digest} != {pins['nxrecomp']['tree_sha256']}"
        )
    if len(entries) != pins["nxrecomp"]["tree_files"]:
        raise SystemExit(f"nxrecomp source file count mismatch: {len(entries)}")


def dependency_versions(pins: dict) -> dict[str, str]:
    return {dep["name"]: dep["version"] for dep in pins["dependencies"]}


def native_runtime_files(names: list[str]) -> list[str]:
    native: list[str] = []
    for name in names:
        lower = name.lower()
        if lower.endswith((".so", ".dll", ".pyd", ".dylib")) or ".so." in lower:
            native.append(name)
    native.sort(key=lambda item: item.encode())
    return native


def write_dependency_provenance(
    licenses: pathlib.Path,
    pins: dict,
    installed: dict[str, list[str]],
) -> None:
    lines = [
        "Bundled Python payload dependency provenance",
        "============================================",
        "",
        f"Platform: {pins['platform']}",
        f"Python: CPython {pins['python']['version']}",
        "",
    ]
    for dep in pins["dependencies"]:
        name = dep["name"]
        declared = list(dep.get("bundled_native_libraries", []))
        actual_native = native_runtime_files(installed.get(name, []))
        missing = [rel for rel in declared if rel not in installed.get(name, [])]
        if missing:
            raise SystemExit(
                f"wheel {name} does not contain the declared native libraries: {', '.join(missing)}"
            )
        lines.extend(
            [
                f"Name: {name}",
                f"Version: {dep['version']}",
                f"License: {dep['license']}",
                f"Wheel: {dep['wheel']}",
                f"URL: {dep['url']}",
                f"Size: {dep['size']}",
                f"SHA-256: {dep['sha256']}",
                f"License text: {dep['license_target']}",
            ]
        )
        if actual_native:
            lines.append("Native files:")
            for rel in actual_native:
                lines.append(f"  {rel}")
        else:
            lines.append("Native files: none")
        if declared:
            lines.append("Bundled native libraries:")
            for rel in declared:
                lines.append(f"  {rel}")
        else:
            lines.append("Bundled native libraries: none")
        if dep.get("bundled_library_note"):
            lines.append(f"Bundled library note: {dep['bundled_library_note']}")
        lines.append("")
    (licenses / "DEPENDENCY-PROVENANCE.txt").write_text(
        "\n".join(lines) + "\n", encoding="utf-8", newline="\n"
    )


def write_license_files(
    payload_root: pathlib.Path,
    python_root: pathlib.Path,
    pins: dict,
    installed: dict[str, list[str]],
) -> None:
    licenses = payload_root / "licenses"
    licenses.mkdir(parents=True, exist_ok=True)
    psf = python_root / "LICENSE.txt"
    text = psf.read_text(encoding="utf-8")
    if "Python Software Foundation" not in text:
        raise SystemExit("the Python licence text does not name the Python Software Foundation")
    shutil.copyfile(psf, licenses / "PYTHON-PSF.txt")
    versions = dependency_versions(pins)
    bundled = (
        "Bundled Python payload tools, each with its own licence:\n"
        "  tools/python         Python {version} (PSF-2.0) with capstone {capstone} (BSD-3-Clause), "
        "lz4 {lz4} (BSD-2-Clause), zstandard {zstandard} (BSD-3-Clause), pillow {pillow} "
        "(MIT-CMU), numpy {numpy} (BSD-3-Clause), nxrecomp (GPL-3.0-or-later)\n"
        "  nxrecomp and games/  pure-Python lifter from {repo} tag {tag}, package {package} "
        "(SHA-256 {package_sha})\n"
        "  dependency wheels  URLs, SHA-256 values, licence files and bundled native libraries are "
        "recorded in licenses/DEPENDENCY-PROVENANCE.txt\n"
        "  tools/python/vcruntime140*.dll and numpy.libs/msvcp140-*.dll  Microsoft Visual C++ "
        "runtime from the official CPython Windows build and the pinned NumPy wheel (see "
        "VCRUNTIME-NOTICE.txt)\n"
        "Licence texts are in tools/python/LICENSE.txt and licenses/.\n"
    ).format(
        version=pins["python"]["version"],
        capstone=versions["capstone"],
        lz4=versions["lz4"],
        zstandard=versions["zstandard"],
        pillow=versions["pillow"],
        numpy=versions["numpy"],
        repo=pins["nxrecomp"]["source_repository"],
        tag=pins["nxrecomp"]["source_tag"],
        package=pins["nxrecomp"]["source_package"],
        package_sha=pins["nxrecomp"]["source_package_sha256"],
    )
    (licenses / "BUNDLED_TOOLS.txt").write_text(bundled, encoding="utf-8", newline="\n")
    write_dependency_provenance(licenses, pins, installed)
    if pins["license_notices"].get("dependency_provenance") != "licenses/DEPENDENCY-PROVENANCE.txt":
        raise SystemExit("the dependency provenance path in the pins is not licenses/DEPENDENCY-PROVENANCE.txt")
    provenance = (
        "nxrecomp provenance\n"
        "repository: {repo}\n"
        "tag: {tag}\n"
        "commit: {commit}\n"
        "package: {package}\n"
        "package_sha256: {package_sha}\n"
        "subdirectory: {subdir}\n"
        "included: {components}\n"
        "tree_sha256: {tree_sha}\n"
        "licence: GPL-3.0-or-later; full licence text in nxrecomp-GPL-3.0.txt\n"
    ).format(
        repo=pins["nxrecomp"]["source_repository"],
        tag=pins["nxrecomp"]["source_tag"],
        commit=pins["nxrecomp"]["source_commit"],
        package=pins["nxrecomp"]["source_package"],
        package_sha=pins["nxrecomp"]["source_package_sha256"],
        subdir=pins["nxrecomp"]["source_subdirectory"],
        components=", ".join(pins["nxrecomp"]["components"]),
        tree_sha=pins["nxrecomp"]["tree_sha256"],
    )
    (licenses / "NXRECOMP-PROVENANCE.txt").write_text(provenance, encoding="utf-8", newline="\n")
    gpl_text = GPL_TEXT.read_text(encoding="utf-8")
    if "GNU GENERAL PUBLIC LICENSE" not in gpl_text or "Version 3" not in gpl_text:
        raise SystemExit(f"the project licence at {GPL_TEXT} is not GPL-3.0")
    (licenses / "nxrecomp-GPL-3.0.txt").write_text(gpl_text, encoding="utf-8", newline="\n")
    (licenses / "VCRUNTIME-NOTICE.txt").write_text(
        VCRUNTIME_NOTICE, encoding="utf-8", newline="\n"
    )


def normalize_modes(payload_root: pathlib.Path) -> None:
    for path in sorted(payload_root.rglob("*"), key=lambda p: p.as_posix()):
        if not path.is_file() or path.name == "manifest.json":
            continue
        executable = path.suffix.lower() in (".exe", ".dll", ".pyd")
        os.chmod(path, 0o755 if executable else 0o644)


def validate_payload(payload_root: pathlib.Path, pins: dict) -> None:
    problems: list[str] = []
    for rel in REQUIRED_FILES:
        if not (payload_root / rel).is_file():
            problems.append(f"missing required file {rel}")
    for path in sorted(payload_root.rglob("*"), key=lambda p: p.as_posix()):
        if path.is_symlink():
            problems.append(f"symlink {path}")
        if path.is_dir():
            continue
        rel = path.relative_to(payload_root).as_posix()
        lowered = rel.lower()
        if lowered.endswith(".pyc") or "__pycache__" in lowered:
            problems.append(f"bytecode {rel}")
        if lowered == "tools/python/include/python.h" or lowered.startswith("tools/python/include/"):
            problems.append(f"Python development header {rel}")
        if lowered.startswith("tools/python/libs/") or lowered.endswith(".lib"):
            problems.append(f"import library {rel}")
        if lowered.startswith("tools/python/tcl/") or "/tkinter/" in lowered:
            problems.append(f"tcl/tk {rel}")
        if "/pip/" in lowered or lowered.startswith("tools/python/scripts/"):
            problems.append(f"pip/scripts {rel}")
        if path.suffix.lower() in (".exe", ".dll", ".pyd"):
            identity = pe_identity(path)
            if identity["magic"] != 0x20B or identity["machine"] != 0x8664:
                problems.append(f"non-PE32+ x64 module {rel}")
    for rel, expect_dll in (
        ("tools/python/python.exe", False),
        ("tools/python/python313.dll", True),
        ("tools/python/python3.dll", True),
        ("tools/python/DLLs/_socket.pyd", True),
    ):
        if (payload_root / rel).is_file():
            identity = pe_identity(payload_root / rel)
            if identity["dll"] != expect_dll:
                problems.append(f"{rel} DLL flag is {identity['dll']}")
    for rel in pins["license_notices"]["required"]:
        if not (payload_root / rel).is_file() or (payload_root / rel).stat().st_size == 0:
            problems.append(f"missing licence {rel}")
    for dep in pins["dependencies"]:
        path = payload_root / dep["license_target"]
        if not path.is_file() or path.stat().st_size == 0:
            problems.append(f"missing licence {dep['license_target']}")
    for module in pins["required_imports"]:
        top = module.split(".")[0]
        if not (payload_root / "tools/python/Lib/site-packages" / top).exists():
            problems.append(f"required import {module} has no package directory")
    for rel in pins["runtime_dlls"]:
        path = payload_root / rel
        if not path.is_file():
            problems.append(f"runtime DLL {rel} is missing")
    bundled_notice = payload_root / "licenses" / "BUNDLED_TOOLS.txt"
    if bundled_notice.is_file():
        notice = bundled_notice.read_text(encoding="utf-8")
        for name in ("capstone", "lz4", "zstandard", "pillow", "numpy", "nxrecomp"):
            if name not in notice:
                problems.append(f"BUNDLED_TOOLS.txt does not name {name}")
    vcruntime_notice = payload_root / "licenses" / "VCRUNTIME-NOTICE.txt"
    if vcruntime_notice.is_file():
        notice = vcruntime_notice.read_text(encoding="utf-8")
        if "msvcp140" not in notice or "vcruntime140.dll" not in notice:
            problems.append("VCRUNTIME-NOTICE.txt does not cover the bundled Visual C++ runtime DLLs")
    payload_files = {}
    for path in sorted(payload_root.rglob("*"), key=lambda p: p.as_posix()):
        if path.is_file() and not path.is_symlink():
            rel = path.relative_to(payload_root).as_posix()
            payload_files[path.name.lower()] = rel
    for path in sorted(payload_root.rglob("*"), key=lambda p: p.as_posix()):
        if path.is_symlink() or not path.is_file() or path.suffix.lower() not in (".exe", ".dll", ".pyd"):
            continue
        rel = path.relative_to(payload_root).as_posix()
        try:
            imported = pe_imported_dlls(path)
        except OSError as exc:
            problems.append(f"cannot read imports of {rel}: {exc}")
            continue
        for dll in imported:
            lowered = dll.lower()
            if lowered in payload_files:
                continue
            if lowered in INBOX_WINDOWS_DLLS or lowered.startswith(("api-ms-win-", "ext-ms-win-")):
                continue
            problems.append(f"{rel} imports DLL {dll} that is neither bundled nor a Windows inbox DLL")
    if problems:
        raise SystemExit("payload validation failed: " + "; ".join(problems))


def tree_digest(root: pathlib.Path) -> str:
    rows = []
    for path in sorted(root.rglob("*"), key=lambda p: p.as_posix()):
        if not path.is_file():
            continue
        rows.append((path.relative_to(root).as_posix(), sha256_file(path)))
    rows.sort(key=lambda row: row[0].encode())
    text = "".join(f"{digest}  {rel}\n" for rel, digest in rows)
    return sha256_bytes(text.encode())


def build_manifest(payload_root: pathlib.Path, pins: dict) -> dict:
    files = []
    for path in sorted(payload_root.rglob("*"), key=lambda p: p.as_posix()):
        rel = path.relative_to(payload_root).as_posix()
        if rel == "manifest.json" or not path.is_file():
            continue
        files.append({
            "path": rel,
            "size": path.stat().st_size,
            "sha256": sha256_file(path),
            "mode": f"{path.stat().st_mode & 0o777:04o}",
        })
    files.sort(key=lambda entry: entry["path"].encode())
    licenses = sorted(
        {
            pins["license_notices"]["python_license"],
            pins["license_notices"]["bundled_tools"],
            pins["license_notices"]["python_license_copy"],
            pins["license_notices"]["nxrecomp_gpl"],
            pins["license_notices"]["nxrecomp_provenance"],
            pins["license_notices"]["dependency_provenance"],
            pins["license_notices"]["vcruntime_notice"],
        }
        | {dep["license_target"] for dep in pins["dependencies"]}
    )
    return {
        "schema": 1,
        "kind": "managed-python-payload",
        "version": pins["payload_version"],
        "platform": pins["platform"],
        "machine": pins["machine"],
        "bits": 64,
        "abi": pins["python"]["abi"],
        "executable_format": "PE32+",
        "pe_machine": "0x8664",
        "python": {
            "implementation": pins["python"]["implementation"],
            "version": pins["python"]["version"],
            "major": pins["python"]["major"],
            "minor": pins["python"]["minor"],
            "patch": pins["python"]["patch"],
            "executable": pins["python"]["executable"],
            "license": pins["license_notices"]["python_license"],
            "source": {
                "repository": pins["python"]["source"],
                "release": pins["python"]["release"],
                "asset": pins["python"]["asset"],
                "sha256": pins["python"]["sha256"],
                "size": pins["python"]["size"],
            },
        },
        "runtime_dlls": pins["runtime_dlls"],
        "dependencies": [
            {
                "name": dep["name"],
                "version": dep["version"],
                "license": dep["license"],
                "wheel": dep["wheel"],
                "url": dep["url"],
                "wheel_sha256": dep["sha256"],
                "wheel_size": dep["size"],
                "license_file": dep["license_target"],
                "bundled_native_libraries": dep.get("bundled_native_libraries", []),
            }
            for dep in pins["dependencies"]
        ],
        "nxrecomp": {
            "version": pins["nxrecomp"]["version"],
            "license": pins["nxrecomp"]["license"],
            "source_repository": pins["nxrecomp"]["source_repository"],
            "source_tag": pins["nxrecomp"]["source_tag"],
            "source_commit": pins["nxrecomp"]["source_commit"],
            "source_package": pins["nxrecomp"]["source_package"],
            "source_package_sha256": pins["nxrecomp"]["source_package_sha256"],
            "tree_sha256": pins["nxrecomp"]["tree_sha256"],
        },
        "required_imports": pins["required_imports"],
        "licenses": licenses,
        "files": files,
        "file_count": len(files),
        "total_bytes": sum(entry["size"] for entry in files),
    }


def write_zip(payload_root: pathlib.Path, archive: pathlib.Path, top_name: str) -> None:
    tmp = archive.with_name(archive.name + ".tmp")
    if tmp.exists():
        tmp.unlink()
    paths = sorted(
        (p for p in payload_root.rglob("*") if p.is_file()),
        key=lambda p: p.relative_to(payload_root).as_posix().encode(),
    )
    with zipfile.ZipFile(tmp, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as z:
        for path in paths:
            rel = path.relative_to(payload_root).as_posix()
            info = zipfile.ZipInfo(f"{top_name}/{rel}", date_time=(1980, 1, 1, 0, 0, 0))
            info.compress_type = zipfile.ZIP_DEFLATED
            info.create_system = 3
            mode = 0o755 if path.suffix.lower() in (".exe", ".dll", ".pyd") else 0o644
            info.external_attr = (0o100000 | mode) << 16
            z.writestr(info, path.read_bytes())
    tmp.replace(archive)


def check_expected(pins: dict, manifest: dict, manifest_path: pathlib.Path,
                   payload_root: pathlib.Path, archive: pathlib.Path | None) -> None:
    expected = pins.get("expected") or {}
    if not expected:
        return
    actual_manifest = sha256_file(manifest_path)
    actual_tree = tree_digest(payload_root)
    actual_licenses = tree_digest(payload_root / "licenses")
    checks = [
        ("manifest sha256", actual_manifest, expected.get("manifest_sha256")),
        ("tree digest", actual_tree, expected.get("tree_digest")),
        ("licenses digest", actual_licenses, expected.get("licenses_digest")),
        ("file count", manifest["file_count"], expected.get("file_count")),
        ("total bytes", manifest["total_bytes"], expected.get("total_bytes")),
    ]
    if archive is not None:
        checks.extend([
            ("archive sha256", sha256_file(archive), expected.get("archive_sha256")),
            ("archive size", archive.stat().st_size, expected.get("archive_size")),
        ])
    problems = [name for name, actual, wanted in checks if wanted is not None and actual != wanted]
    if problems:
        details = ", ".join(
            f"{name}={actual} (expected {wanted})"
            for (name, actual, wanted), problem in zip(checks, problems)
            if problem
        )
        raise SystemExit(f"payload identities do not match the pins: {details}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pins", type=pathlib.Path, default=PINS_PATH)
    parser.add_argument("--downloads-cache", "--downloads", dest="downloads",
                        type=pathlib.Path, required=True,
                        help="directory holding the pinned inputs; reused without modification")
    parser.add_argument("--upstream-package", type=pathlib.Path, default=None,
                        help="pinned XC2-package-dist-0.4.0.zip; downloaded when absent")
    parser.add_argument("--output", type=pathlib.Path, required=True)
    parser.add_argument("--archive", type=pathlib.Path, default=None)
    parser.add_argument("--download", action="store_true",
                        help="download missing pinned inputs into the cache")
    args = parser.parse_args()

    pins = json.loads(args.pins.read_text(encoding="utf-8"))
    args.downloads.mkdir(parents=True, exist_ok=True)
    python_archive = ensure_input(
        args.downloads,
        pins["python"]["asset"],
        pins["python"]["url"],
        pins["python"]["sha256"],
        pins["python"]["size"],
        args.download,
    )
    wheels: dict[str, pathlib.Path] = {}
    for dep in pins["dependencies"]:
        wheels[dep["name"]] = ensure_input(
            args.downloads, dep["wheel"], dep["url"], dep["sha256"], dep["size"], args.download
        )

    package = args.upstream_package
    if package is None:
        package = ensure_input(
            args.downloads,
            pins["nxrecomp"]["source_package"],
            pins["nxrecomp"]["source_package_url"],
            pins["nxrecomp"]["source_package_sha256"],
            pins["nxrecomp"]["source_package_size"],
            args.download,
        )
    else:
        verify_file(
            package,
            pins["nxrecomp"]["source_package_sha256"],
            pins["nxrecomp"]["source_package_size"],
        )

    output = args.output
    output.parent.mkdir(parents=True, exist_ok=True)
    if output.exists():
        shutil.rmtree(output)
    output.mkdir(parents=True)
    tools_python = output / "tools" / "python"
    with tempfile.TemporaryDirectory(prefix="xc2-win-python-", dir=str(output.parent)) as tmp:
        raw = pathlib.Path(tmp)
        python_root = extract_python(python_archive, raw)
        prune_python(python_root)
        tools_python.parent.mkdir(parents=True, exist_ok=True)
        shutil.move(str(python_root), str(tools_python))

    site_packages = tools_python / "Lib" / "site-packages"
    site_packages.mkdir(parents=True, exist_ok=True)
    installed: dict[str, list[str]] = {}
    for dep in pins["dependencies"]:
        installed[dep["name"]] = install_wheel(wheels[dep["name"]], site_packages)
        license_source = site_packages / dep["license_source"]
        if not license_source.is_file():
            raise SystemExit(f"wheel {dep['name']} has no licence file {dep['license_source']}")
        target = output / dep["license_target"]
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(license_source, target)

    normalize_wheel_sources(tools_python)
    assert_excluded_members_absent(site_packages)
    with tempfile.TemporaryDirectory(prefix="xc2-win-nxrecomp-", dir=str(output.parent)) as tmp:
        upstream_root = pathlib.Path(tmp)
        upstream_packages = extract_nxrecomp_from_package(package, upstream_root)
        copy_nxrecomp_tree(upstream_packages, site_packages, pins)

    write_license_files(output, tools_python, pins, installed)
    for cache in sorted(output.rglob("__pycache__"), key=lambda p: p.as_posix(), reverse=True):
        shutil.rmtree(cache)
    for path in sorted(output.rglob("*.pyc"), key=lambda p: p.as_posix()):
        path.unlink()
    for path in sorted(
        (p for p in output.rglob("*") if p.is_dir()), key=lambda p: len(p.parts), reverse=True
    ):
        if not any(path.iterdir()):
            path.rmdir()
    normalize_modes(output)
    validate_payload(output, pins)
    manifest = build_manifest(output, pins)
    manifest_path = output / "manifest.json"
    manifest_path.write_text(
        json.dumps(manifest, sort_keys=True, indent=2) + "\n",
        encoding="utf-8",
        newline="\n",
    )
    os.chmod(manifest_path, 0o644)
    if args.archive is not None:
        write_zip(output, args.archive, pins["payload_name"])

    check_expected(pins, manifest, manifest_path, output, args.archive)
    print(f"payload: {output}")
    print(f"files: {manifest['file_count']} total_bytes: {manifest['total_bytes']}")
    print(f"manifest sha256: {sha256_file(manifest_path)}")
    print(f"tree digest: {tree_digest(output)}")
    print(f"licenses digest: {tree_digest(output / 'licenses')}")
    if args.archive is not None:
        print(
            f"archive: {args.archive} size {args.archive.stat().st_size} "
            f"sha256 {sha256_file(args.archive)}"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
