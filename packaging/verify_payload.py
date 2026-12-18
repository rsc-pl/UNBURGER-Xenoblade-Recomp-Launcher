#!/usr/bin/env python3
"""Verify compatibility and closure of a launcher package payload.

The checker inspects the launcher ELF, the assembled AppDir, an extracted AppImage
filesystem, the outer AppImage runtime, every managed Python payload file and every nested
release archive. It enforces the selected GLIBC baseline and names the required versions
and symbols behind a violation, rejects incompatible system or bundled dependencies, walks
the bundled dependency graph to report the chain behind an unresolved import, rejects
duplicate bundled SONAMEs and bundled host libraries or graphics drivers, rejects absolute
or escaping RPATH/RUNPATH entries, checks the package manifest, the managed Python payload
identity and files, the runtime source closure and licence notices, verifies AppRun and the
launcher startup dependencies, and confirms that no unexpected ELF file is bundled.

Usage:
  python3 packaging/verify_payload.py --appdir dist/AppDir --max-glibc 2.35
  python3 packaging/verify_payload.py --appdir <extracted> --max-glibc 2.35 \
      --expect-manifest dist/AppDir/usr/share/xenoblade-launcher/manifest.json
  python3 packaging/verify_payload.py --appimage <image.AppImage> --max-glibc 2.35
  python3 packaging/verify_payload.py --elf <binary> --role first-party --max-glibc 2.35
  python3 packaging/verify_payload.py --archive <harness.tar.xz> --max-glibc 2.35
  python3 packaging/verify_payload.py --self-test

The GLIBC version selects the matching libstdc++ symbol ceilings for the oldest
distribution in that baseline. An unsupported version still enforces the GLIBC ceiling
and uses the ceilings of the closest older supported baseline when one exists.
"""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import zipfile
from dataclasses import dataclass, field
from pathlib import Path, PurePosixPath

MANIFEST_REL = "usr/share/xenoblade-launcher/manifest.json"
LAUNCHER_REL = "usr/bin/xenoblade-launcher"
RUNTIME_REL = "usr/share/xenoblade-launcher/runtime-native"
HARNESS_DIR_REL = "usr/share/xenoblade-launcher/shader-harness"
PYTHON_PAYLOAD_REL = "usr/share/xenoblade-launcher/python-payload"
PYTHON_PAYLOAD_VERSION = "3.13.18"
PYTHON_PAYLOAD_ABI = "cpython-313-x86_64-linux-gnu"
PYTHON_PAYLOAD_MANIFEST_SHA256 = (
    "515323c0b0f108a10be65955a024b3ab7629f1e362b81925c2602d161861ee27"
)
PYTHON_PAYLOAD_TREE_DIGEST = (
    "18a5466729a9a560a7fea7dab50e5c6c30af9f382c72af0b0fccdbb6c465591e"
)
PYTHON_PAYLOAD_LICENSES_DIGEST = (
    "3c389af8e3996aa1f0f281fce1c1ee00069fae09203e60504f90721f3eff21a4"
)
PYTHON_PAYLOAD_DEPENDENCIES = {
    "capstone": "5.0.9",
    "lz4": "4.4.5",
    "zstandard": "0.25.0",
    "pillow": "12.3.0",
    "numpy": "2.3.5",
}
PYTHON_PAYLOAD_REQUIRED_IMPORTS = (
    "capstone", "lz4.block", "zstandard", "nxrecomp", "PIL", "numpy",
)
PYTHON_PAYLOAD_REQUIRED_FILES = (
    "tools/python/bin/python3",
    "tools/python/lib/python3.13/site-packages/capstone/__init__.py",
    "tools/python/lib/python3.13/site-packages/lz4/__init__.py",
    "tools/python/lib/python3.13/site-packages/lz4/block/__init__.py",
    "tools/python/lib/python3.13/site-packages/zstandard/__init__.py",
    "tools/python/lib/python3.13/site-packages/PIL/__init__.py",
    "tools/python/lib/python3.13/site-packages/PIL/_imaging.cpython-313-x86_64-linux-gnu.so",
    "tools/python/lib/python3.13/site-packages/numpy/__init__.py",
    "tools/python/lib/python3.13/site-packages/numpy/_core/_multiarray_umath.cpython-313-x86_64-linux-gnu.so",
    "tools/python/lib/python3.13/site-packages/numpy.libs/libscipy_openblas64_-fdde5778.so",
    "tools/python/lib/python3.13/site-packages/nxrecomp/__init__.py",
    "tools/python/lib/python3.13/site-packages/games/xc2ns2/config.py",
)
PYTHON_PAYLOAD_REQUIRED_NOTICES = (
    "tools/python/LICENSE.txt",
    "licenses/BUNDLED_TOOLS.txt",
    "licenses/PYTHON-PSF.txt",
    "licenses/capstone-LICENSE.TXT",
    "licenses/lz4-LICENSE",
    "licenses/zstandard-LICENSE",
    "licenses/pillow-LICENSE",
    "licenses/numpy-LICENSE",
    "licenses/nxrecomp-GPL-3.0.txt",
    "licenses/NXRECOMP-PROVENANCE.txt",
    "licenses/DEPENDENCY-PROVENANCE.txt",
)

ALLOWED_TOP_LEVEL = {
    "AppRun", ".DirIcon", "xenoblade-launcher.desktop", "xenoblade-launcher.png", "usr",
}
ALLOWED_ROOT_LINKS = {
    "AppRun": LAUNCHER_REL,
    ".DirIcon": "xenoblade-launcher.png",
    "xenoblade-launcher.desktop": "usr/share/applications/xenoblade-launcher.desktop",
    "xenoblade-launcher.png": "usr/share/icons/hicolor/256x256/apps/xenoblade-launcher.png",
}
TITLE_BUILD_SCRIPTS = (
    RUNTIME_REL + "/targets/xc2ns2/native/build_native_boot.sh",
    RUNTIME_REL + "/targets/xc3ns2/native/build_native_boot.sh",
    RUNTIME_REL + "/targets/xc1de/native/build_native_boot.sh",
    RUNTIME_REL + "/targets/xcxns2/native/build_native_boot.sh",
)
RUNTIME_REQUIRED_FILES = (
    "CMakeLists.txt",
    "LICENSE",
    "THIRD_PARTY_NOTICES.md",
    "cmake/gfx.cmake",
    "cmake/gfx_deps.cmake",
    "cmake/launcher.cmake",
    "cmake/media_deps.cmake",
    "cmake/xc2_nav.cmake",
    "include/nxrt/abi.h",
    "include/nxrt/config.h",
    "include/nxrt/kernel.h",
    "include/nxrt/nvn_backend.h",
    "recomp/include/nxrecomp/ctx.h",
    "targets/shared/build_identity_lib.py",
    "targets/shared/codegen_signature.sh",
    "targets/shared/native_manifest_lib.py",
    "targets/shared/parallel_jobs.sh",
    "targets/shared/prepare_runtime_build.sh",
    "targets/shared/runtime_freshness.sh",
    "targets/shared/write_build_identity.py",
    "targets/xc1de/native/build_native_boot.sh",
    "targets/xc1de/native/write_native_manifest.py",
    "targets/xc1de/native/xc1_boot.cpp",
    "targets/xc1de/target.json",
    "targets/xc2ns2/native/boot_compat.cpp",
    "targets/xc2ns2/native/build_native_boot.sh",
    "targets/xc2ns2/native/write_native_manifest.py",
    "targets/xc2ns2/target.json",
    "targets/xc3ns2/native/build_native_boot.sh",
    "targets/xc3ns2/native/lift_native.py",
    "targets/xc3ns2/native/patch_nxrecomp.py",
    "targets/xc3ns2/native/write_native_manifest.py",
    "targets/xc3ns2/target.json",
    "targets/xcxns2/native/build_native_boot.sh",
    "targets/xcxns2/native/lift_native.py",
    "targets/xcxns2/native/patch_nxrecomp.py",
    "targets/xcxns2/native/write_native_manifest.py",
    "targets/xcxns2/native/xcx_boot.cpp",
    "targets/xcxns2/target.json",
    "third_party/dav1d/CMakeLists.txt",
    "third_party/dav1d/include/dav1d/dav1d.h",
    "third_party/gfx-tools/UPSTREAM-PROVENANCE.md",
    "vendor/xc2/UPSTREAM-PROVENANCE.md",
    "vendor/xc2/setup/xc2_setup.py",
    "vendor/xc3/UPSTREAM-PROVENANCE.md",
)
FORBIDDEN_PAYLOAD_NAMES = {
    ".local", "AGENTS" + ".md", ".git", "nxrt.log", "nxrt.log.prev",
    ".ssh", ".aws", ".netrc", "__pycache__",
}
FORBIDDEN_RUNTIME_SUFFIXES = (".pyc", ".pyo", ".o", ".a", ".so", ".log", ".tmp", ".bak",
                              ".orig", ".rej", ".swp", ".swo")
FORBIDDEN_RUNTIME_TOP_DIRS = {"tests", "assets", "build"}
FORBIDDEN_RUNTIME_ANY_DIRS = {".git", "__pycache__"}

# Runtime libraries present in the supported glibc baselines. The launcher is allowed
# only these; the bundled .NET runtime additionally needs libstdc++.
BASELINE_SYSTEM_LIBRARIES = frozenset({
    "libc.so.6",
    "libm.so.6",
    "libdl.so.2",
    "libpthread.so.0",
    "librt.so.1",
    "libresolv.so.2",
    "libutil.so.1",
    "libgcc_s.so.1",
    "ld-linux-x86-64.so.2",
})
FIRST_PARTY_SYSTEM_LIBRARIES = BASELINE_SYSTEM_LIBRARIES
# Third-party payloads may also link the system C++ runtime and, through Pillow's
# manylinux extensions, the system zlib that every supported glibc baseline provides.
THIRD_PARTY_SYSTEM_LIBRARIES = BASELINE_SYSTEM_LIBRARIES | {
    "libstdc++.so.6",
    "libz.so.1",
}
OPTIONAL_THIRD_PARTY_DEPENDENCIES = {
    ("libcoreclrtraceptprovider.so", "liblttng-ust.so.0"):
        "the .NET event tracing provider links liblttng-ust and is not loaded for normal "
        "harness startup",
}
ALLOWED_INTERPRETERS = frozenset({
    "/lib64/ld-linux-x86-64.so.2",
    "/lib/ld-linux-x86-64.so.2",
})

# Host libraries that must come from the target distribution, never from the payload. The
# baseline system libraries above are reported separately; this list covers libraries a C or
# graphics dependency could pull in from the build host.
HOST_LIBRARY_FAMILIES = frozenset({
    "libGL", "libEGL", "libGLX", "libvulkan", "libX11", "libwayland-client",
    "libasound", "libpulse", "libudev", "libsystemd", "libdbus-1", "libfontconfig",
    "libfreetype", "libharfbuzz", "libpng", "libpng16", "libjpeg", "libzstd", "liblzma",
    "libbz2", "libcurl", "libnghttp2", "libxml2", "libz", "libssl", "libcrypto",
    "libffi", "libexpat", "libgomp", "libatomic",
    "ld-linux", "ld-linux-x86-64", "ld-musl-x86_64",
})
# Graphics stacks and their driver components belong to the target distribution. A driver
# bundled beside the launcher could load on one GPU or distribution and conflict elsewhere.
HOST_DRIVER_PREFIXES = (
    "libvulkan", "libGL", "libEGL", "libGLES", "libOpenGL", "libGLX", "libGLdispatch",
    "libdrm", "libgbm", "libnvidia", "libcuda", "libamdgpu", "libvdpau", "libva",
    "libxcb", "libX11", "libXext", "libXrandr", "libXcursor", "libXi", "libxkbcommon",
    "libwayland", "libSDL", "libasound", "libpulse", "libudev", "libsystemd", "libdbus",
    "libfontconfig", "libfreetype", "libharfbuzz", "libpng", "libjpeg", "libzstd",
    "liblzma", "libbz2", "libcurl", "libnghttp2", "libxml2", "libssl", "libcrypto",
    "libffi", "libexpat", "libgomp", "libatomic", "libLLVM", "libgallium", "libswrast",
)

# GLIBC ceiling -> (GLIBCXX ceiling, CXXABI ceiling) for the oldest distribution in
# that baseline: Debian 10, Ubuntu 20.04, Ubuntu 22.04 and Ubuntu 24.04.
PROFILE_CEILINGS = (
    ("2.28", "3.4.25", "1.3.11"),
    ("2.31", "3.4.28", "1.3.12"),
    ("2.35", "3.4.30", "1.3.13"),
    ("2.39", "3.4.32", "1.3.14"),
)

MAX_ARCHIVE_MEMBERS = 100000
MAX_ARCHIVE_MEMBER_BYTES = 512 * 1024 * 1024
MAX_ARCHIVE_TOTAL_BYTES = 2 * 1024 * 1024 * 1024


@dataclass
class Limits:
    glibc: str | None = None
    glibcxx: str | None = None
    cxxabi: str | None = None


@dataclass
class ElfInfo:
    rel: str
    root_rel: str = ""
    role: str = "third-party"
    max_glibc: str = "0"
    max_glibcxx: str = "0"
    max_cxxabi: str = "0"
    needed: list[str] = field(default_factory=list)
    soname: str | None = None
    rpath: list[str] = field(default_factory=list)
    runpath: list[str] = field(default_factory=list)
    interpreter: str | None = None
    search_dirs: set[Path] = field(default_factory=set)
    # Required symbol versions mapped to the libraries that provide them, and the
    # undefined symbols in each version with their binding class.
    version_needs: dict[str, list[str]] = field(default_factory=dict)
    symbol_versions: dict[str, dict[str, list[str]]] = field(default_factory=dict)

    @property
    def relative(self) -> str:
        return self.root_rel or self.rel

    def as_report(self) -> dict[str, object]:
        return {
            "path": self.rel,
            "role": self.role,
            "max_glibc": self.max_glibc,
            "max_glibcxx": self.max_glibcxx,
            "max_cxxabi": self.max_cxxabi,
            "needed": list(self.needed),
            "soname": self.soname,
            "interpreter": self.interpreter,
            "rpath": list(self.rpath),
            "runpath": list(self.runpath),
        }


class Report:
    def __init__(self):
        self.findings: list[dict[str, str]] = []
        self.notices: list[dict[str, str]] = []
        self._seen: set[tuple[str, str, str, str]] = set()

    def add(self, code: str, path: str, detail: str) -> None:
        key = ("BLOCK", code, path, detail)
        if key not in self._seen:
            self._seen.add(key)
            self.findings.append({"code": code, "path": path, "detail": detail})

    def notice(self, code: str, path: str, detail: str) -> None:
        key = ("NOTICE", code, path, detail)
        if key not in self._seen:
            self._seen.add(key)
            self.notices.append({"code": code, "path": path, "detail": detail})

    @property
    def ok(self) -> bool:
        return not self.findings


def version_key(value: str) -> tuple[int, ...]:
    return tuple(int(part) for part in re.findall(r"\d+", value))


def compare_version(left: str, right: str) -> int:
    a, b = version_key(left), version_key(right)
    size = max(len(a), len(b))
    a += (0,) * (size - len(a))
    b += (0,) * (size - len(b))
    return (a > b) - (a < b)


def profile_limits(ceiling: str | None) -> Limits:
    if not ceiling:
        return Limits()
    chosen = ("3.4.22", "1.3.7")
    matched = False
    for version, glibcxx, cxxabi in PROFILE_CEILINGS:
        if compare_version(ceiling, version) >= 0:
            chosen = (glibcxx, cxxabi)
            matched = True
    if not matched:
        return Limits(glibc=ceiling)
    return Limits(glibc=ceiling, glibcxx=chosen[0], cxxabi=chosen[1])


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def is_elf(path: Path) -> bool:
    try:
        with open(path, "rb") as handle:
            return handle.read(4) == b"\x7fELF"
    except OSError:
        return False


def appimage_type(path: Path) -> int | None:
    try:
        with open(path, "rb") as handle:
            head = handle.read(11)
    except OSError:
        return None
    if len(head) < 11 or head[:4] != b"\x7fELF":
        return None
    if head[8:11] == b"AI\x02":
        return 2
    if head[8:11] == b"AI\x01":
        return 1
    return None


def archive_kind(path: Path) -> str | None:
    try:
        with open(path, "rb") as handle:
            head = handle.read(512)
    except OSError:
        return None
    if head.startswith(b"PK\x03\x04"):
        return "zip"
    if head.startswith((b"\x1f\x8b", b"\xfd7zXZ\x00", b"\x28\xb5\x2f\xfd")):
        return "tar"
    if len(head) >= 265 and head[257:262] == b"ustar":
        return "tar"
    return None


def readelf_text(path: Path, args: list[str]) -> str | None:
    env = dict(os.environ)
    env["LC_ALL"] = "C"
    try:
        proc = subprocess.run(
            ["readelf", *args, str(path)],
            capture_output=True,
            text=True,
            errors="replace",
            timeout=120,
            env=env,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None
    if proc.returncode != 0:
        return None
    return proc.stdout


def max_version(values: list[str]) -> str:
    result = "0"
    for value in values:
        if value != "0" and compare_version(value, result) > 0:
            result = value
    return result


def parse_version_info(text: str) -> dict[str, str]:
    found = {"GLIBC": [], "GLIBCXX": [], "CXXABI": []}
    for family, number in re.findall(r"\b(GLIBC(?:XX)?|CXXABI)_([0-9.]+)", text):
        if family in found:
            found[family].append(number)
    return {family: max_version(values) for family, values in found.items()}


def parse_version_needs(text: str) -> dict[str, list[str]]:
    """Map each required GLIBC, GLIBCXX and CXXABI version to its providing libraries."""
    start = text.find("Version needs section")
    if start < 0:
        return {}
    body = text[start:]
    end = body.find("Version definition section")
    if end >= 0:
        body = body[:end]
    needs: dict[str, list[str]] = {}
    current_file: str | None = None
    for line in body.splitlines():
        match = re.search(r"Version:\s+\d+\s+File:\s+(\S+)", line)
        if match:
            current_file = match.group(1)
            continue
        match = re.search(r"\bName:\s+(GLIBC(?:XX)?|CXXABI)_([0-9.]+)\b", line)
        if not match:
            continue
        version = f"{match.group(1)}_{match.group(2)}"
        files = needs.setdefault(version, [])
        if current_file and current_file not in files:
            files.append(current_file)
    return needs


def parse_symbol_versions(text: str) -> dict[str, dict[str, list[str]]]:
    """Group undefined dynamic symbols by their required GLIBC, GLIBCXX or CXXABI version."""
    found: dict[str, dict[str, set[str]]] = {}
    for line in text.splitlines():
        parts = line.split()
        if len(parts) < 8 or not parts[0].endswith(":"):
            continue
        bind, section, name = parts[4], parts[6], parts[7]
        if section != "UND" or "@" not in name:
            continue
        symbol, version = name.split("@", 1)
        version = version.lstrip("@")
        if not re.fullmatch(r"(?:GLIBC(?:XX)?|CXXABI)_[0-9.]+", version):
            continue
        entry = found.setdefault(version, {"strong": set(), "weak": set()})
        entry["weak" if bind == "WEAK" else "strong"].add(symbol)
    return {
        version: {kind: sorted(symbols) for kind, symbols in entry.items()}
        for version, entry in found.items()
    }


def parse_dynamic(text: str) -> dict[str, object]:
    needed = re.findall(r"\(NEEDED\)\s+Shared library: \[([^\]]+)\]", text)
    sonames = re.findall(r"\(SONAME\)\s+Library soname: \[([^\]]+)\]", text)
    search = []
    for tag in ("RPATH", "RUNPATH"):
        for match in re.findall(
            r"\((?:%s)\)\s+Library (?:rpath|runpath): \[([^\]]*)\]" % tag, text
        ):
            search.append((tag, match.split(":")))
    return {
        "needed": needed,
        "soname": sonames[0] if sonames else None,
        "rpath": [entry for tag, entries in search if tag == "RPATH" for entry in entries],
        "runpath": [entry for tag, entries in search if tag == "RUNPATH" for entry in entries],
    }


def parse_interpreter(text: str) -> str | None:
    match = re.search(r"Requesting program interpreter: ([^\]\s]+)", text)
    return match.group(1) if match else None


def inspect_appimage(path: Path, limits: Limits, report: Report) -> ElfInfo | None:
    kind = appimage_type(path)
    if kind != 2:
        report.add("appimage-format", path.name,
                   "the outer file is not a type 2 AppImage runtime")
        return None
    info = inspect_elf(path, path.name, report)
    if info is None:
        return None
    info.role = "appimage-runtime"
    evaluate_elf_rules(info, "third-party", limits, report)
    for lib in info.needed:
        if "/" in lib or lib not in FIRST_PARTY_SYSTEM_LIBRARIES:
            report.add("incompatible-appimage-runtime-dependency", info.rel, lib)
    check_search_paths(info, None, report)
    return info


def inspect_elf(path: Path, rel: str, report: Report) -> ElfInfo | None:
    header = readelf_text(path, ["-h", "-W"])
    if header is None:
        report.add("readelf-header-failed", rel, "readelf could not read the ELF header")
        return None
    if "ELF64" not in header:
        report.add("unsupported-elf-class", rel, "the payload ELF must be 64-bit")
    if "Advanced Micro Devices X86-64" not in header:
        report.add("unsupported-elf-machine", rel, "the payload ELF must target x86-64")

    version = readelf_text(path, ["-V", "-W"])
    if version is None:
        report.add("readelf-version-failed", rel, "readelf could not read version symbols")
        version = ""
    version_needs = parse_version_needs(version)
    if version_needs:
        versions = {
            family: max_version([
                name[len(family) + 1:]
                for name in version_needs
                if name.startswith(family + "_")
            ])
            for family in ("GLIBC", "GLIBCXX", "CXXABI")
        }
    else:
        versions = parse_version_info(version)
    symbols = readelf_text(path, ["--dyn-syms", "-W"])
    symbol_versions = parse_symbol_versions(symbols) if symbols else {}

    dynamic = readelf_text(path, ["-d", "-W"])
    if dynamic is None:
        report.add("readelf-dynamic-failed", rel, "readelf could not read the dynamic section")
        dynamic = ""
    parsed = parse_dynamic(dynamic)

    program = readelf_text(path, ["-l", "-W"])
    interpreter = parse_interpreter(program) if program else None
    return ElfInfo(
        rel=rel,
        max_glibc=versions["GLIBC"],
        max_glibcxx=versions["GLIBCXX"],
        max_cxxabi=versions["CXXABI"],
        needed=list(parsed["needed"]),
        soname=parsed["soname"],
        rpath=list(parsed["rpath"]),
        runpath=list(parsed["runpath"]),
        interpreter=interpreter,
        version_needs=version_needs,
        symbol_versions=symbol_versions,
    )


def check_search_paths(info: ElfInfo, root: Path | None, report: Report) -> None:
    base = (root / PurePosixPath(info.relative).parent).resolve() if root is not None else None
    resolved_root = root.resolve() if root is not None else None
    for tag, entries in (("RPATH", info.rpath), ("RUNPATH", info.runpath)):
        for entry in entries:
            if not entry:
                report.add("invalid-search-path", info.rel, f"empty {tag} entry")
                continue
            match = re.match(r"^(?:\$ORIGIN|\$\{ORIGIN\})(.*)$", entry)
            if not match:
                report.add(
                    "non-origin-search-path", info.rel,
                    f"{tag} entry {entry!r} is not relative to $ORIGIN",
                )
                continue
            remainder = match.group(1)
            if remainder.startswith("/"):
                remainder = remainder[1:]
            if remainder.startswith("/"):
                report.add("non-origin-search-path", info.rel, f"{tag} entry {entry!r}")
                continue
            parts = PurePosixPath(remainder).parts if remainder else ()
            if base is None or resolved_root is None:
                if any(part == ".." for part in parts):
                    report.add("unsafe-search-path", info.rel,
                               f"{tag} entry {entry!r} cannot be checked without a payload root")
                continue
            target = (base / remainder).resolve() if remainder else base
            try:
                target.relative_to(resolved_root)
            except ValueError:
                report.add("escaping-search-path", info.rel, f"{tag} entry {entry!r} leaves the payload")
                continue
            if not target.is_dir():
                report.add("search-path-not-directory", info.rel, f"{tag} entry {entry!r} is not a directory")
                continue
            info.search_dirs.add(target)


def version_violations(info: ElfInfo, family: str, ceiling: str) -> list[str]:
    return sorted(
        (
            version for version in info.version_needs
            if version.startswith(family + "_")
            and compare_version(version[len(family) + 1:], ceiling) > 0
        ),
        key=version_key,
    )


def limit_items(items: list[str], keep: int = 12) -> list[str]:
    if len(items) <= keep:
        return items
    return items[:keep] + [f"and {len(items) - keep} more"]


def describe_ceiling_violation(
    info: ElfInfo, family: str, maximum: str, ceiling: str
) -> str:
    versions = version_violations(info, family, ceiling)
    if not versions:
        return f"requires {family}_{maximum}, ceiling {ceiling}"
    entries: list[str] = []
    for version in versions:
        files = info.version_needs.get(version, [])
        label = version + (f" ({', '.join(sorted(files))})" if files else "")
        providers = info.symbol_versions.get(version, {})
        symbols = [f"{symbol}@{version}" for symbol in sorted(providers.get("strong", []))]
        symbols += [
            f"{symbol}@{version} [weak]" for symbol in sorted(providers.get("weak", []))
        ]
        if symbols:
            label += ": " + ", ".join(limit_items(symbols))
        entries.append(label)
    return "requires " + "; ".join(limit_items(entries, 6)) + f"; ceiling {ceiling}"


def evaluate_elf_rules(info: ElfInfo, role: str, limits: Limits, report: Report) -> None:
    if limits.glibc and info.max_glibc != "0" and compare_version(info.max_glibc, limits.glibc) > 0:
        report.add(
            "glibc-too-new", info.rel,
            describe_ceiling_violation(info, "GLIBC", info.max_glibc, limits.glibc),
        )
    if role == "first-party":
        if info.max_glibc == "0":
            report.add("no-versioned-glibc", info.rel, "the launcher imports no versioned GLIBC symbols")
        if info.max_glibcxx != "0" or info.max_cxxabi != "0":
            detail = []
            if info.max_glibcxx != "0":
                detail.append(f"GLIBCXX_{info.max_glibcxx}")
            if info.max_cxxabi != "0":
                detail.append(f"CXXABI_{info.max_cxxabi}")
            report.add("cxx-runtime-in-first-party", info.rel, ", ".join(detail))
        if info.interpreter is None:
            report.add("missing-interpreter", info.rel, "the launcher has no program interpreter")
        elif info.interpreter not in ALLOWED_INTERPRETERS:
            report.add("unexpected-interpreter", info.rel, info.interpreter)
    else:
        if limits.glibcxx and info.max_glibcxx != "0" and compare_version(info.max_glibcxx, limits.glibcxx) > 0:
            report.add(
                "glibcxx-too-new", info.rel,
                describe_ceiling_violation(info, "GLIBCXX", info.max_glibcxx, limits.glibcxx),
            )
        if limits.cxxabi and info.max_cxxabi != "0" and compare_version(info.max_cxxabi, limits.cxxabi) > 0:
            report.add(
                "cxxabi-too-new", info.rel,
                describe_ceiling_violation(info, "CXXABI", info.max_cxxabi, limits.cxxabi),
            )
        if info.interpreter is not None and info.interpreter not in ALLOWED_INTERPRETERS:
            report.add("unexpected-interpreter", info.rel, info.interpreter)


def bundle_sonames(infos: list[ElfInfo]) -> dict[str, list[str]]:
    bundled: dict[str, list[str]] = {}
    for info in infos:
        name = info.soname
        if not name and ".so" in PurePosixPath(info.rel).name:
            name = PurePosixPath(info.rel).name
        if name:
            bundled.setdefault(name, []).append(info.relative)
    return bundled


def library_family(name: str) -> str | None:
    match = re.fullmatch(r"(ld-linux[^.]*|lib[^.]+)\.so(?:\..*)?", PurePosixPath(name).name)
    return match.group(1) if match else None


AUDITWHEEL_LIBRARY_RE = re.compile(r"^lib.+?(?:-[0-9a-f]{8,})+(?:\.so(?:\.[0-9.]+)?)$")


def is_host_library_name(name: str) -> bool:
    if library_family(name) in HOST_LIBRARY_FAMILIES:
        return True
    base = PurePosixPath(name).name
    # auditwheel vendors a private copy under a hash-suffixed filename. Such a name cannot
    # collide with the distribution library; the unhashed name below is still rejected.
    if AUDITWHEEL_LIBRARY_RE.fullmatch(base):
        return False
    return any(base.startswith(prefix) for prefix in HOST_DRIVER_PREFIXES)


def check_bundled_library_names(infos: list[ElfInfo], report: Report) -> None:
    providers: dict[str, str] = {}
    for info in sorted(infos, key=lambda item: item.rel):
        name = info.soname
        if not name and ".so" in PurePosixPath(info.rel).name:
            name = PurePosixPath(info.rel).name
        if name:
            if name in providers:
                report.add(
                    "duplicate-bundled-soname", info.rel,
                    f"{name} is also provided by {providers[name]}",
                )
            else:
                providers[name] = info.rel
        for candidate in sorted({value for value in (info.soname, PurePosixPath(info.rel).name) if value}):
            if (
                is_host_library_name(candidate)
                and candidate not in BASELINE_SYSTEM_LIBRARIES
                and candidate not in THIRD_PARTY_SYSTEM_LIBRARIES
            ):
                report.add("bundled-host-library", info.rel, f"bundles host library {candidate}")


def dependency_chains(
    infos: list[ElfInfo], root: Path | None, role_of: dict[str, str]
) -> dict[tuple[str, str], list[str]]:
    """Return the shortest dependency chain for each unresolved DT_NEEDED entry."""
    bundled = bundle_sonames(infos)
    by_relative = {info.relative: info for info in infos}
    edges: dict[str, list[tuple[str, str, str | None]]] = {}
    incoming: set[str] = set()
    for info in sorted(infos, key=lambda item: item.rel):
        role = role_of.get(info.rel, "third-party")
        node_edges: list[tuple[str, str, str | None]] = []
        for lib in info.needed:
            if "/" in lib:
                node_edges.append((lib, "unresolved", None))
                continue
            if role == "first-party":
                if lib in FIRST_PARTY_SYSTEM_LIBRARIES:
                    node_edges.append((lib, "system", None))
                else:
                    node_edges.append((lib, "unresolved", None))
                continue
            optional_key = (PurePosixPath(info.rel).name, lib)
            if optional_key in OPTIONAL_THIRD_PARTY_DEPENDENCIES:
                node_edges.append((lib, "optional", None))
                continue
            if lib in THIRD_PARTY_SYSTEM_LIBRARIES:
                node_edges.append((lib, "system", None))
                continue
            if lib in bundled:
                resolved = None
                candidates = bundled[lib]
                if root is None:
                    resolved = candidates[0] if len(candidates) == 1 else None
                else:
                    matching = [
                        rel for rel in candidates
                        if (root / PurePosixPath(rel).parent).resolve() in info.search_dirs
                    ]
                    resolved = matching[0] if matching else None
                target = by_relative.get(resolved) if resolved is not None else None
                if target is not None:
                    node_edges.append((lib, "bundled", target.rel))
                    incoming.add(target.rel)
                else:
                    node_edges.append((lib, "unresolved-bundled", None))
                continue
            node_edges.append((lib, "unresolved", None))
        edges[info.rel] = node_edges

    roots = sorted(rel for rel in edges if rel not in incoming)
    chains: dict[str, list[str]] = {}
    queue: list[str] = []

    def seed(rel: str) -> None:
        chains[rel] = [rel]
        queue.append(rel)

    for rel in roots:
        seed(rel)
    unresolved: dict[tuple[str, str], list[str]] = {}
    index = 0
    while True:
        while index < len(queue):
            node = queue[index]
            index += 1
            chain = chains[node]
            for lib, kind, target in edges.get(node, []):
                if kind == "bundled" and target is not None:
                    if target not in chains:
                        chains[target] = chain + [target]
                        queue.append(target)
                elif kind in ("unresolved", "unresolved-bundled"):
                    key = (node, lib)
                    candidate = chain + [lib]
                    if key not in unresolved or len(candidate) < len(unresolved[key]):
                        unresolved[key] = candidate
        remaining = sorted(rel for rel in edges if rel not in chains)
        if not remaining:
            break
        for rel in remaining:
            seed(rel)
    return unresolved


def evaluate_dependencies(
    infos: list[ElfInfo], root: Path | None, role_of: dict[str, str], report: Report
) -> None:
    bundled = bundle_sonames(infos)
    if root is not None:
        check_bundled_library_names(infos, report)
    for soname in sorted(bundled):
        if soname in BASELINE_SYSTEM_LIBRARIES or soname in THIRD_PARTY_SYSTEM_LIBRARIES:
            report.add(
                "bundled-system-library", bundled[soname][0],
                f"payload bundles a system library name: {soname}",
            )
    chains = dependency_chains(infos, root, role_of)

    def chain_detail(detail: str, info: ElfInfo, lib: str) -> str:
        chain = chains.get((info.rel, lib))
        if chain and len(chain) > 2:
            return f"{detail} (required via {' -> '.join(chain)})"
        return detail

    for info in sorted(infos, key=lambda item: item.rel):
        role = role_of.get(info.rel, "third-party")
        for lib in info.needed:
            if "/" in lib:
                report.add("invalid-needed-entry", info.rel, lib)
                continue
            if role == "first-party":
                if lib in FIRST_PARTY_SYSTEM_LIBRARIES:
                    continue
                report.add(
                    "incompatible-dependency", info.rel,
                    chain_detail(lib, info, lib),
                )
                continue
            optional_key = (PurePosixPath(info.rel).name, lib)
            if optional_key in OPTIONAL_THIRD_PARTY_DEPENDENCIES:
                report.notice("optional-system-dependency", info.rel,
                              f"{lib}: {OPTIONAL_THIRD_PARTY_DEPENDENCIES[optional_key]}")
                continue
            if lib in THIRD_PARTY_SYSTEM_LIBRARIES:
                continue
            if lib in bundled:
                if root is None:
                    continue
                targets = {
                    (root / PurePosixPath(rel).parent).resolve()
                    for rel in bundled[lib]
                }
                if info.search_dirs & targets:
                    continue
                report.add(
                    "bundled-dependency-not-resolvable", info.rel,
                    chain_detail(
                        f"{lib} is bundled but no RPATH/RUNPATH resolves to its directory",
                        info, lib,
                    ),
                )
                continue
            report.add(
                "incompatible-dependency", info.rel,
                chain_detail(lib, info, lib),
            )


def safe_member_parts(name: str) -> list[str] | None:
    if not name or "\x00" in name or "\\" in name:
        return None
    if name.startswith("/") or re.match(r"^[A-Za-z]:", name):
        return None
    parts = [part for part in name.split("/") if part not in ("", ".")]
    if not parts or any(part == ".." for part in parts):
        return None
    return parts


def extract_archive(archive: Path, dest: Path, rel: str, report: Report) -> bool:
    dest.mkdir(parents=True, exist_ok=True)
    kind = archive_kind(archive)
    seen: set[str] = set()
    total = 0
    start_findings = len(report.findings)

    def validate(name: str, size: int) -> list[str] | None:
        nonlocal total
        parts = safe_member_parts(name)
        if parts is None:
            report.add("archive-unsafe-path", rel, f"unsafe archive member: {name}")
            return None
        key = "/".join(parts)
        if key in seen:
            report.add("archive-duplicate-member", rel, f"duplicate archive member: {key}")
            return None
        seen.add(key)
        if len(seen) > MAX_ARCHIVE_MEMBERS:
            report.add("archive-member-limit", rel, "archive has too many members")
            return None
        if size > MAX_ARCHIVE_MEMBER_BYTES or total + size > MAX_ARCHIVE_TOTAL_BYTES:
            report.add("archive-size-limit", rel, f"archive member exceeds the extraction bound: {key}")
            return None
        total += size
        return parts

    try:
        if kind == "zip":
            with zipfile.ZipFile(archive) as handle:
                for entry in handle.infolist():
                    if entry.is_dir():
                        validate(entry.filename, 0)
                        continue
                    mode = (entry.external_attr >> 16) & 0o170000
                    if mode == 0o120000:
                        report.add("archive-special-member", rel, f"symlink member: {entry.filename}")
                        continue
                    parts = validate(entry.filename, entry.file_size)
                    if parts is None:
                        continue
                    target = dest.joinpath(*parts)
                    target.parent.mkdir(parents=True, exist_ok=True)
                    with handle.open(entry) as source, open(target, "wb") as out:
                        shutil.copyfileobj(source, out)
        elif kind == "tar":
            with tarfile.open(archive, "r:*") as handle:
                for member in handle.getmembers():
                    if member.isdir():
                        validate(member.name, 0)
                        continue
                    if not member.isfile():
                        report.add("archive-special-member", rel, f"non-regular member: {member.name}")
                        continue
                    parts = validate(member.name, member.size)
                    if parts is None:
                        continue
                    target = dest.joinpath(*parts)
                    target.parent.mkdir(parents=True, exist_ok=True)
                    source = handle.extractfile(member)
                    if source is None:
                        report.add("archive-unreadable", rel, f"member cannot be read: {member.name}")
                        continue
                    with source, open(target, "wb") as out:
                        shutil.copyfileobj(source, out)
        else:
            report.add("archive-unreadable", rel, "file is not a supported tar or zip archive")
            return False
    except (tarfile.TarError, zipfile.BadZipFile, OSError, EOFError, RuntimeError) as exc:
        report.add("archive-unreadable", rel, f"archive could not be read: {exc}")
        return False
    return len(report.findings) == start_findings


def verify_bundle_manifest(
    root: Path,
    prefix: str,
    report: Report,
    expected_version: str | None = None,
) -> str | None:
    manifest_path = root / "manifest.json"
    try:
        data = json.loads(manifest_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        report.add("bundle-manifest-invalid", prefix, f"manifest.json cannot be read: {exc}")
        return None
    for key in ("version", "contract", "source_digest", "executable", "executable_sha256", "files"):
        if key not in data:
            report.add("bundle-manifest-missing", prefix, f"manifest is missing {key}")
    if expected_version is not None and data.get("version") != expected_version:
        report.add(
            "bundle-version-mismatch", prefix,
            f"bundle version {data.get('version')!r} is not {expected_version!r}",
        )
    listed: dict[str, dict] = {}
    for entry in data.get("files", []):
        if not isinstance(entry, dict):
            report.add("bundle-manifest-entry", prefix, "file entry is not an object")
            continue
        rel = entry.get("path")
        parts = safe_member_parts(rel) if isinstance(rel, str) else None
        if parts is None:
            report.add("bundle-manifest-path", prefix, f"invalid file path: {rel!r}")
            continue
        key = "/".join(parts)
        if key in listed:
            report.add("bundle-manifest-duplicate", prefix, f"duplicate file entry: {key}")
            continue
        listed[key] = entry
    actual: set[str] = set()
    for path in sorted(root.rglob("*")):
        if path.is_symlink():
            report.add("bundle-symlink", prefix, path.relative_to(root).as_posix())
            continue
        if not path.is_file():
            continue
        rel = path.relative_to(root).as_posix()
        if rel == "manifest.json":
            continue
        actual.add(rel)
        if rel not in listed:
            report.add("bundle-unexpected-file", f"{prefix}/{rel}", "file is not listed in the bundle manifest")
    for rel, entry in sorted(listed.items()):
        path = root / rel
        if not path.is_file():
            report.add("bundle-missing-file", f"{prefix}/{rel}", "file is listed in the manifest but absent")
            continue
        if path.stat().st_size != entry.get("size"):
            report.add("bundle-size-mismatch", f"{prefix}/{rel}", "size differs from the manifest")
        if sha256_file(path) != entry.get("sha256"):
            report.add("bundle-checksum-mismatch", f"{prefix}/{rel}", "SHA-256 differs from the manifest")
    executable = data.get("executable")
    if isinstance(executable, str):
        entry = listed.get(executable)
        if entry is None:
            report.add("bundle-executable-unlisted", prefix, f"executable {executable} is not listed")
        elif entry.get("sha256") != data.get("executable_sha256"):
            report.add("bundle-executable-identity", prefix, "executable identity disagrees with its file entry")
    return sha256_file(manifest_path)


def inspect_tree(
    root: Path,
    prefix: str,
    role_of: dict[str, str],
    limits: Limits,
    report: Report,
) -> tuple[list[ElfInfo], list[str]]:
    infos: list[ElfInfo] = []
    files: list[str] = []
    for path in sorted(root.rglob("*")):
        rel = path.relative_to(root).as_posix()
        label = f"{prefix}/{rel}" if prefix else rel
        if path.is_symlink():
            report.add("payload-symlink", label, "symlinks are not allowed inside inspected trees")
            continue
        if not path.is_file():
            continue
        files.append(rel)
        if is_elf(path):
            info = inspect_elf(path, label, report)
            if info is not None:
                info.root_rel = rel
                role = role_of.get(info.rel, "third-party")
                info.role = role
                infos.append(info)
                evaluate_elf_rules(info, role, limits, report)
    for info in infos:
        check_search_paths(info, root, report)
    evaluate_dependencies(infos, root, role_of, report)
    return infos, files


def scan_archive(
    archive: Path,
    prefix: str,
    limits: Limits,
    report: Report,
    work: Path,
    expected_version: str | None = None,
    require_manifest: bool = False,
    collected: list[ElfInfo] | None = None,
) -> dict[str, object]:
    dest = work / ("archive-" + hashlib.sha256(prefix.encode()).hexdigest()[:16])
    if dest.exists():
        shutil.rmtree(dest, ignore_errors=True)
    result: dict[str, object] = {"path": prefix, "manifest_sha256": None, "elf_count": 0, "files": []}
    if not extract_archive(archive, dest, prefix, report):
        return result
    content_root = dest
    if (dest / "dist").is_dir() and (dest / "dist" / "manifest.json").is_file():
        content_root = dest / "dist"
    if not (content_root / "manifest.json").is_file():
        if require_manifest:
            report.add("bundle-manifest-missing", prefix, "archive has no manifest.json")
        else:
            report.add("archive-unsupported", prefix, "archive has no content root manifest")
            return result
    else:
        manifest_sha = verify_bundle_manifest(content_root, prefix, report, expected_version)
        result["manifest_sha256"] = manifest_sha
    infos, files = inspect_tree(content_root, prefix, {}, limits, report)
    if collected is not None:
        collected.extend(infos)
    result["elf_count"] = len(infos)
    result["files"] = files
    return result


def tree_digest(root: Path) -> str:
    entries: list[tuple[str, str]] = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames.sort()
        for name in filenames:
            path = Path(dirpath) / name
            if path.is_symlink() or not path.is_file():
                continue
            rel = path.relative_to(root).as_posix()
            entries.append((rel, sha256_file(path)))
    entries.sort(key=lambda item: os.fsencode(item[0]))
    text = "".join(f"{digest}  {rel}\n" for rel, digest in entries)
    return hashlib.sha256(text.encode()).hexdigest()


def check_manifest(
    root: Path,
    expected_version: str | None,
    expected_harness_version: str | None,
    expect_manifest: Path | None,
    report: Report,
) -> dict | None:
    manifest_path = root / MANIFEST_REL
    if not manifest_path.is_file():
        report.add("manifest-missing", MANIFEST_REL, "the payload manifest is missing")
        return None
    if expect_manifest is not None:
        if not expect_manifest.is_file() or sha256_file(expect_manifest) != sha256_file(manifest_path):
            report.add("manifest-mismatch", MANIFEST_REL, "manifest differs from the expected packaged file")
    try:
        data = json.loads(manifest_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        report.add("manifest-invalid", MANIFEST_REL, f"manifest cannot be read: {exc}")
        return None
    if data.get("schema") != 1:
        report.add("manifest-schema", MANIFEST_REL, f"unexpected schema {data.get('schema')!r}")
    if data.get("platform") != "linux-x86_64":
        report.add("manifest-platform", MANIFEST_REL, f"unexpected platform {data.get('platform')!r}")
    if expected_version is not None and data.get("version") != expected_version:
        report.add("manifest-version", MANIFEST_REL,
                   f"manifest version {data.get('version')!r} is not {expected_version!r}")

    launcher = data.get("launcher") or {}
    launcher_path = root / LAUNCHER_REL
    if launcher.get("path") != LAUNCHER_REL:
        report.add("manifest-launcher", MANIFEST_REL, "launcher path is not usr/bin/xenoblade-launcher")
    if not launcher_path.is_file():
        report.add("launcher-missing", LAUNCHER_REL, "the packaged launcher is missing")
    else:
        if launcher.get("sha256") != sha256_file(launcher_path):
            report.add("manifest-launcher-sha", LAUNCHER_REL, "launcher SHA-256 disagrees with the manifest")
        if not os.access(launcher_path, os.X_OK):
            report.add("launcher-not-executable", LAUNCHER_REL, "launcher mode has no execute bit")
        if not is_elf(launcher_path):
            report.add("launcher-not-elf", LAUNCHER_REL, "the packaged launcher is not an ELF executable")

    harness = data.get("shader_harness") or {}
    if expected_harness_version is not None and harness.get("version") != expected_harness_version:
        report.add("manifest-harness-version", MANIFEST_REL,
                   f"harness version {harness.get('version')!r} is not {expected_harness_version!r}")
    archive_rel = harness.get("archive")
    manifest_rel = harness.get("manifest")
    for key, rel, expected_sha in (
        ("archive", archive_rel, harness.get("archive_sha256")),
        ("manifest", manifest_rel, harness.get("manifest_sha256")),
    ):
        if not isinstance(rel, str) or not rel.startswith(HARNESS_DIR_REL + "/"):
            report.add("manifest-harness-path", MANIFEST_REL, f"invalid harness {key} path")
            continue
        path = root / rel
        if not path.is_file():
            report.add("harness-file-missing", rel, f"harness {key} is missing")
        elif expected_sha != sha256_file(path):
            report.add("manifest-harness-sha", rel, f"harness {key} SHA-256 disagrees with the manifest")
    if not harness.get("source_digest"):
        report.add("manifest-harness-source", MANIFEST_REL, "harness source_digest is empty")

    runtime = data.get("runtime_sources") or {}
    runtime_root = root / RUNTIME_REL
    if runtime.get("path") != RUNTIME_REL:
        report.add("manifest-runtime-path", MANIFEST_REL, "runtime_sources path is not the documented location")
    if runtime_root.is_dir():
        if runtime.get("digest") != tree_digest(runtime_root):
            report.add("manifest-runtime-digest", RUNTIME_REL, "runtime source digest disagrees with the manifest")
    else:
        report.add("runtime-missing", RUNTIME_REL, "the runtime source closure is missing")

    python_payload = data.get("python_payload") or {}
    if not isinstance(python_payload, dict):
        report.add("manifest-python-payload", MANIFEST_REL, "the python_payload entry is not an object")
        python_payload = {}
    if not python_payload:
        report.add("manifest-python-payload-missing", MANIFEST_REL,
                   "the package manifest has no python_payload entry")
    else:
        if python_payload.get("version") != PYTHON_PAYLOAD_VERSION:
            report.add("manifest-python-payload-version", MANIFEST_REL,
                       f"python payload version {python_payload.get('version')!r} is not {PYTHON_PAYLOAD_VERSION!r}")
        if python_payload.get("manifest") != PYTHON_PAYLOAD_REL + "/manifest.json":
            report.add("manifest-python-payload-path", MANIFEST_REL,
                       "python payload manifest path is not the documented location")
        if python_payload.get("manifest_sha256") != PYTHON_PAYLOAD_MANIFEST_SHA256:
            report.add("manifest-python-payload-sha", MANIFEST_REL,
                       "python payload manifest SHA-256 is not the pinned identity")
        if python_payload.get("tree_digest") != PYTHON_PAYLOAD_TREE_DIGEST:
            report.add("manifest-python-payload-tree", MANIFEST_REL,
                       "python payload tree digest is not the pinned identity")
        if python_payload.get("licenses") != PYTHON_PAYLOAD_REL + "/licenses":
            report.add("manifest-python-payload-licenses", MANIFEST_REL,
                       "python payload licence path is not the documented location")
        if python_payload.get("licenses_digest") != PYTHON_PAYLOAD_LICENSES_DIGEST:
            report.add("manifest-python-payload-licenses-sha", MANIFEST_REL,
                       "python payload licence digest is not the pinned identity")
    verify_python_payload(root, report)

    notices = data.get("notices") or {}
    for key, rel in (
        ("license", (notices.get("license") or {}).get("path")),
        ("third_party", (notices.get("third_party") or {}).get("path")),
    ):
        entry = notices.get(key) or {}
        if not isinstance(rel, str) or not rel.startswith("usr/share/xenoblade-launcher/"):
            report.add("manifest-notice-path", MANIFEST_REL, f"invalid {key} notice path")
            continue
        path = root / rel
        if not path.is_file():
            report.add("notice-missing", rel, f"{key} notice is missing")
        elif path.stat().st_size == 0:
            report.add("notice-empty", rel, f"{key} notice is empty")
        elif entry.get("sha256") != sha256_file(path):
            report.add("manifest-notice-sha", rel, f"{key} notice SHA-256 disagrees with the manifest")
    licenses = notices.get("shader_harness_licenses") or {}
    licenses_rel = licenses.get("path")
    licenses_dir = root / HARNESS_DIR_REL / "licenses"
    if licenses_rel != HARNESS_DIR_REL + "/licenses" or not licenses_dir.is_dir():
        report.add("manifest-harness-licenses", MANIFEST_REL, "harness licence directory is not declared or missing")
    elif not any(path.is_file() for path in licenses_dir.rglob("*")):
        report.add("harness-licenses-empty", HARNESS_DIR_REL + "/licenses",
                   "harness licence directory has no licence text")
    elif licenses.get("digest") != tree_digest(licenses_dir):
        report.add("manifest-harness-licenses-sha", HARNESS_DIR_REL + "/licenses",
                   "harness licence digest disagrees with the manifest")
    runtime_notices = notices.get("runtime_native") or {}
    for key in ("license", "third_party"):
        rel = runtime_notices.get(key)
        expected_sha = runtime_notices.get(key + "_sha256")
        if not isinstance(rel, str) or not rel.startswith(RUNTIME_REL + "/"):
            report.add("manifest-runtime-notice-path", MANIFEST_REL, f"invalid runtime {key} notice path")
            continue
        path = root / rel
        if not path.is_file():
            report.add("runtime-notice-missing", rel, f"runtime {key} notice is missing")
        elif path.stat().st_size == 0:
            report.add("runtime-notice-empty", rel, f"runtime {key} notice is empty")
        elif not isinstance(expected_sha, str) or expected_sha != sha256_file(path):
            report.add("manifest-runtime-notice-sha", rel,
                       f"runtime {key} notice SHA-256 disagrees with the manifest")
    return data


def verify_python_payload(root: Path, report: Report) -> None:
    payload_root = root / PYTHON_PAYLOAD_REL
    manifest_path = payload_root / "manifest.json"
    if not payload_root.is_dir():
        report.add("python-payload-missing", PYTHON_PAYLOAD_REL,
                   "the managed Python payload is missing")
        return
    if not manifest_path.is_file():
        report.add("python-payload-manifest-missing", PYTHON_PAYLOAD_REL + "/manifest.json",
                   "the managed Python payload manifest is missing")
        return
    digest = sha256_file(manifest_path)
    if digest != PYTHON_PAYLOAD_MANIFEST_SHA256:
        report.add("python-payload-manifest-sha", PYTHON_PAYLOAD_REL + "/manifest.json",
                   f"manifest SHA-256 {digest} is not {PYTHON_PAYLOAD_MANIFEST_SHA256}")
    licenses_dir = payload_root / "licenses"
    if not licenses_dir.is_dir():
        report.add("python-payload-licenses-missing", PYTHON_PAYLOAD_REL + "/licenses",
                   "the managed Python payload licence directory is missing")
    elif tree_digest(licenses_dir) != PYTHON_PAYLOAD_LICENSES_DIGEST:
        report.add("python-payload-licenses-digest", PYTHON_PAYLOAD_REL + "/licenses",
                   "the managed Python payload licence digest does not match the pinned identity")
    if tree_digest(payload_root) != PYTHON_PAYLOAD_TREE_DIGEST:
        report.add("python-payload-tree-digest", PYTHON_PAYLOAD_REL,
                   "the managed Python payload tree digest does not match the pinned identity")
    try:
        data = json.loads(manifest_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        report.add("python-payload-manifest-invalid", PYTHON_PAYLOAD_REL + "/manifest.json",
                   f"manifest cannot be read: {exc}")
        return
    if data.get("schema") != 1:
        report.add("python-payload-manifest-schema", PYTHON_PAYLOAD_REL + "/manifest.json",
                   f"unexpected schema {data.get('schema')!r}")
    if data.get("kind") != "managed-python-payload":
        report.add("python-payload-manifest-kind", PYTHON_PAYLOAD_REL + "/manifest.json",
                   f"unexpected kind {data.get('kind')!r}")
    if data.get("version") != PYTHON_PAYLOAD_VERSION:
        report.add("python-payload-version", PYTHON_PAYLOAD_REL + "/manifest.json",
                   f"payload version {data.get('version')!r} is not {PYTHON_PAYLOAD_VERSION!r}")
    if data.get("platform") != "linux-x86_64":
        report.add("python-payload-platform", PYTHON_PAYLOAD_REL + "/manifest.json",
                   f"unexpected platform {data.get('platform')!r}")
    if data.get("machine") != "x86_64" or data.get("bits") != 64:
        report.add("python-payload-architecture", PYTHON_PAYLOAD_REL + "/manifest.json",
                   "the managed Python payload is not x86_64 64-bit")
    if data.get("abi") != PYTHON_PAYLOAD_ABI:
        report.add("python-payload-abi", PYTHON_PAYLOAD_REL + "/manifest.json",
                   f"unexpected ABI {data.get('abi')!r}")
    if data.get("glibc_ceiling") != "2.35":
        report.add("python-payload-glibc-ceiling", PYTHON_PAYLOAD_REL + "/manifest.json",
                   f"unexpected GLIBC ceiling {data.get('glibc_ceiling')!r}")
    python = data.get("python") or {}
    if python.get("implementation") != "cpython" or python.get("version") != PYTHON_PAYLOAD_VERSION:
        report.add("python-payload-python", PYTHON_PAYLOAD_REL + "/manifest.json",
                   "the managed Python interpreter version or implementation is unexpected")
    if python.get("executable") != "tools/python/bin/python3":
        report.add("python-payload-executable", PYTHON_PAYLOAD_REL + "/manifest.json",
                   "the managed Python executable path is not tools/python/bin/python3")
    if python.get("license") != "tools/python/LICENSE.txt":
        report.add("python-payload-license-path", PYTHON_PAYLOAD_REL + "/manifest.json",
                   "the managed Python licence path is not tools/python/LICENSE.txt")
    dependencies = {}
    for entry in data.get("dependencies") or []:
        if isinstance(entry, dict) and isinstance(entry.get("name"), str):
            dependencies[entry["name"]] = entry
    for name, version in PYTHON_PAYLOAD_DEPENDENCIES.items():
        entry = dependencies.get(name)
        if entry is None:
            report.add("python-payload-dependency", PYTHON_PAYLOAD_REL + "/manifest.json",
                       f"pinned dependency {name} is not recorded")
            continue
        if entry.get("version") != version:
            report.add("python-payload-dependency", PYTHON_PAYLOAD_REL + "/manifest.json",
                       f"{name} version {entry.get('version')!r} is not {version!r}")
        if not isinstance(entry.get("url"), str) or not entry.get("url"):
            report.add("python-payload-dependency", PYTHON_PAYLOAD_REL + "/manifest.json",
                       f"{name} has no wheel URL")
        license_file = entry.get("license_file")
        if isinstance(license_file, str):
            path = payload_root / license_file
            if not path.is_file() or path.stat().st_size == 0:
                report.add("python-payload-dependency-license", PYTHON_PAYLOAD_REL + "/" + license_file,
                           f"{name} licence text is missing or empty")
    if list(data.get("required_imports") or []) != list(PYTHON_PAYLOAD_REQUIRED_IMPORTS):
        report.add("python-payload-imports", PYTHON_PAYLOAD_REL + "/manifest.json",
                   "the required import list does not match the managed payload contract")
    entries = data.get("files")
    if not isinstance(entries, list):
        report.add("python-payload-files", PYTHON_PAYLOAD_REL + "/manifest.json",
                   "the managed Python payload manifest has no file list")
        return
    listed: dict[str, dict] = {}
    total_bytes = 0
    for entry in entries:
        if not isinstance(entry, dict) or not isinstance(entry.get("path"), str):
            report.add("python-payload-file-entry", PYTHON_PAYLOAD_REL + "/manifest.json",
                       "a managed payload file entry is malformed")
            continue
        rel = entry["path"]
        parts = PurePosixPath(rel).parts
        if not rel or rel.startswith("/") or "\\" in rel or ".." in parts:
            report.add("python-payload-unsafe-path", PYTHON_PAYLOAD_REL + "/" + rel,
                       "managed payload file entry has an unsafe path")
            continue
        if rel in listed:
            report.add("python-payload-duplicate", PYTHON_PAYLOAD_REL + "/" + rel,
                       "managed payload manifest lists a file twice")
            continue
        listed[rel] = entry
        size = entry.get("size")
        if not isinstance(size, int) or size < 0:
            report.add("python-payload-size", PYTHON_PAYLOAD_REL + "/" + rel,
                       "managed payload file entry has an invalid size")
            continue
        total_bytes += size
    actual: set[str] = set()
    for path in sorted(payload_root.rglob("*")):
        rel = path.relative_to(payload_root).as_posix()
        if path.is_symlink():
            report.add("python-payload-symlink", PYTHON_PAYLOAD_REL + "/" + rel,
                       "symlinks are not allowed in the managed Python payload")
            continue
        if not path.is_file():
            continue
        if rel == "manifest.json":
            continue
        actual.add(rel)
        if "__pycache__" in rel.split("/") or rel.endswith((".pyc", ".pyo")) or rel.endswith("Python.h"):
            report.add("python-payload-generated", PYTHON_PAYLOAD_REL + "/" + rel,
                       "generated bytecode or a development header is present in the managed payload")
        entry = listed.get(rel)
        if entry is None:
            report.add("python-payload-unlisted", PYTHON_PAYLOAD_REL + "/" + rel,
                       "file is not listed in the managed payload manifest")
            continue
        if path.stat().st_size != entry.get("size"):
            report.add("python-payload-file-size", PYTHON_PAYLOAD_REL + "/" + rel,
                       "size disagrees with the managed payload manifest")
        if sha256_file(path) != entry.get("sha256"):
            report.add("python-payload-file-sha", PYTHON_PAYLOAD_REL + "/" + rel,
                       "SHA-256 disagrees with the managed payload manifest")
    for rel in sorted(set(listed) - actual):
        report.add("python-payload-missing-file", PYTHON_PAYLOAD_REL + "/" + rel,
                   "listed file is missing from the managed payload")
    expected_count = len(listed)
    if data.get("file_count") != expected_count:
        report.add("python-payload-file-count", PYTHON_PAYLOAD_REL + "/manifest.json",
                   f"file_count {data.get('file_count')!r} does not match {expected_count}")
    if data.get("total_bytes") != total_bytes:
        report.add("python-payload-total-bytes", PYTHON_PAYLOAD_REL + "/manifest.json",
                   f"total_bytes {data.get('total_bytes')!r} does not match {total_bytes}")
    python_path = payload_root / "tools/python/bin/python3"
    if not python_path.is_file():
        report.add("python-payload-interpreter-missing", PYTHON_PAYLOAD_REL + "/tools/python/bin/python3",
                   "the managed Python interpreter is missing")
    elif not os.access(python_path, os.X_OK) or not is_elf(python_path):
        report.add("python-payload-interpreter-invalid", PYTHON_PAYLOAD_REL + "/tools/python/bin/python3",
                   "the managed Python interpreter is not an executable ELF")
    for rel in PYTHON_PAYLOAD_REQUIRED_FILES:
        if not (payload_root / rel).is_file():
            report.add("python-payload-required-missing", PYTHON_PAYLOAD_REL + "/" + rel,
                       "required managed Python payload file is missing")
    for module in PYTHON_PAYLOAD_REQUIRED_IMPORTS:
        top = module.split(".")[0]
        if not (payload_root / "tools/python/lib/python3.13/site-packages" / top).is_dir():
            report.add("python-payload-import", PYTHON_PAYLOAD_REL + "/tools/python/lib/python3.13/site-packages/" + top,
                       f"required import {module} has no package directory")
    for rel in PYTHON_PAYLOAD_REQUIRED_NOTICES:
        path = payload_root / rel
        if not path.is_file() or path.stat().st_size == 0:
            report.add("python-payload-notice", PYTHON_PAYLOAD_REL + "/" + rel,
                       "required managed payload licence or notice is missing or empty")


def check_symlinks(root: Path, report: Report) -> None:
    allowed = ALLOWED_ROOT_LINKS
    resolved_root = root.resolve()
    for path in sorted(root.rglob("*")):
        if not path.is_symlink():
            continue
        rel = path.relative_to(root).as_posix()
        target = os.readlink(path)
        if rel not in allowed:
            report.add("unexpected-symlink", rel, f"symlink target {target}")
            continue
        if target != allowed[rel]:
            report.add("unexpected-symlink-target", rel, f"{target} is not {allowed[rel]}")
        candidate = (path.parent / target).resolve()
        try:
            candidate.relative_to(resolved_root)
        except ValueError:
            report.add("symlink-escape", rel, f"symlink target {target} leaves the payload")
            continue
        if not candidate.exists():
            report.add("broken-symlink", rel, f"symlink target {target} does not exist")
    for name in allowed:
        if not (root / name).is_symlink():
            report.add("root-link-missing", name, "the expected AppDir link is absent")
    apprun = root / "AppRun"
    if apprun.is_symlink() and apprun.resolve() != (root / LAUNCHER_REL).resolve():
        report.add("apprun-target", "AppRun", "AppRun does not resolve to the packaged launcher")
    if apprun.exists():
        target = apprun.resolve()
        if not target.is_file():
            report.add("apprun-not-file", "AppRun", "the AppRun target is not a regular file")
        elif not os.access(target, os.X_OK):
            report.add("apprun-not-executable", "AppRun", "the AppRun target is not executable")
        elif not is_elf(target):
            report.add("apprun-not-elf", "AppRun", "the AppRun target is not an ELF executable")


def check_payload_tree(root: Path, report: Report) -> list[Path]:
    archives: list[Path] = []
    for path in sorted(root.rglob("*")):
        if path.is_symlink() or not path.is_file():
            continue
        rel = path.relative_to(root).as_posix()
        parts = PurePosixPath(rel).parts
        if any(part in FORBIDDEN_PAYLOAD_NAMES for part in parts):
            report.add("forbidden-payload-entry", rel, "private or generated entry in the package payload")
            continue
        if rel.startswith(RUNTIME_REL + "/"):
            runtime_rel = rel[len(RUNTIME_REL) + 1:]
            runtime_parts = PurePosixPath(runtime_rel).parts
            if runtime_parts and runtime_parts[0] in FORBIDDEN_RUNTIME_TOP_DIRS:
                report.add("runtime-generated-entry", rel, "excluded directory present in the runtime source closure")
            if any(part in FORBIDDEN_RUNTIME_ANY_DIRS for part in runtime_parts):
                report.add("runtime-generated-entry", rel, "excluded directory present in the runtime source closure")
            if runtime_rel.endswith(FORBIDDEN_RUNTIME_SUFFIXES):
                report.add("runtime-generated-file", rel, "excluded file type present in the runtime source closure")
            if is_elf(path):
                report.add("unexpected-elf", rel, "compiled ELF inside the runtime source closure")
            continue
        if rel == LAUNCHER_REL:
            continue
        if rel in {
            "usr/share/applications/xenoblade-launcher.desktop",
            "usr/share/icons/hicolor/256x256/apps/xenoblade-launcher.png",
            "usr/share/xenoblade-launcher/LICENSE",
            "usr/share/xenoblade-launcher/THIRD_PARTY_NOTICES.md",
            MANIFEST_REL,
        }:
            continue
        if rel.startswith(HARNESS_DIR_REL + "/"):
            sub = rel[len(HARNESS_DIR_REL) + 1:]
            if sub == "manifest.json" or sub.startswith("licenses/"):
                continue
            if archive_kind(path) is not None:
                archives.append(path)
                continue
            report.add("unexpected-payload-file", rel, "unexpected file in the shader-harness directory")
            continue
        if rel.startswith(PYTHON_PAYLOAD_REL + "/"):
            continue
        if archive_kind(path) is not None:
            report.add("unexpected-archive", rel, "unexpected nested archive in the package payload")
            continue
        report.add("unexpected-payload-file", rel, "file is outside the declared package closure")
    for script in TITLE_BUILD_SCRIPTS:
        path = root / script
        if not path.is_file():
            report.add("runtime-script-missing", script, "required title build script is missing")
        elif path.stat().st_size == 0:
            report.add("runtime-script-empty", script, "required title build script is empty")
        elif not os.access(path, os.X_OK):
            report.add("runtime-script-not-executable", script, "title build script has no execute bit")
    runtime_root = root / RUNTIME_REL
    for rel in RUNTIME_REQUIRED_FILES:
        path = runtime_root / rel
        label = f"{RUNTIME_REL}/{rel}"
        if rel in [entry[len(RUNTIME_REL) + 1:] for entry in TITLE_BUILD_SCRIPTS]:
            continue
        if not path.is_file():
            report.add("runtime-required-missing", label, "required runtime source file is missing")
        elif path.stat().st_size == 0:
            report.add("runtime-required-empty", label, "required runtime source file is empty")
    return archives


def verify_appdir(
    root: Path,
    limits: Limits,
    expected_version: str | None,
    expected_harness_version: str | None,
    expect_manifest: Path | None,
    report: Report,
    work: Path,
) -> tuple[dict[str, object], list[ElfInfo]]:
    result: dict[str, object] = {"mode": "appdir", "files": 0, "elf_files": [], "archives": []}
    if not root.is_dir():
        report.add("appdir-missing", str(root), "the AppDir does not exist")
        return result, []
    top = {entry.name for entry in root.iterdir()}
    unexpected = top - ALLOWED_TOP_LEVEL
    for name in sorted(unexpected):
        report.add("unexpected-root-entry", name, "entry is not part of the declared AppDir layout")
    check_symlinks(root, report)
    manifest = check_manifest(root, expected_version, expected_harness_version, expect_manifest, report)

    archives = check_payload_tree(root, report)
    allowed_archive = None
    if manifest:
        rel = (manifest.get("shader_harness") or {}).get("archive")
        if isinstance(rel, str):
            allowed_archive = root / rel
    infos: list[ElfInfo] = []
    all_files = 0
    for path in sorted(root.rglob("*")):
        if path.is_symlink() or not path.is_file():
            continue
        rel = path.relative_to(root).as_posix()
        parts = PurePosixPath(rel).parts
        if any(part in FORBIDDEN_PAYLOAD_NAMES for part in parts):
            continue
        if rel.startswith(RUNTIME_REL + "/"):
            continue
        if path in archives:
            continue
        all_files += 1
        if is_elf(path):
            payload_file = rel.startswith(PYTHON_PAYLOAD_REL + "/")
            if rel != LAUNCHER_REL and not payload_file:
                report.add("unexpected-elf", rel, "ELF file outside the declared launcher and harness bundle")
            info = inspect_elf(path, rel, report)
            if info is not None:
                role = "first-party" if rel == LAUNCHER_REL else "third-party"
                info.role = role
                infos.append(info)
                evaluate_elf_rules(info, role, limits, report)
    for info in infos:
        check_search_paths(info, root, report)
    role_map = {info.rel: info.role for info in infos}
    evaluate_dependencies(infos, root, role_map, report)
    result["files"] = all_files

    for archive in archives:
        rel = archive.relative_to(root).as_posix()
        if allowed_archive is None or archive != allowed_archive:
            report.add("unexpected-archive", rel, "archive is not the declared shader-harness bundle")
            continue
        expected_bundle_version = expected_harness_version
        if manifest:
            harness = manifest.get("shader_harness") or {}
            if expected_bundle_version is None:
                expected_bundle_version = harness.get("version")
        archive_result = scan_archive(
            archive, rel, limits, report, work,
            expected_version=expected_bundle_version, require_manifest=True,
            collected=infos,
        )
        result["archives"].append(archive_result)
        if manifest and archive_result.get("manifest_sha256"):
            expected_sha = (manifest.get("shader_harness") or {}).get("manifest_sha256")
            if archive_result["manifest_sha256"] != expected_sha:
                report.add("harness-manifest-mismatch", rel,
                           "manifest inside the archive differs from the packaged manifest")
        all_files += len(archive_result.get("files", []))
    if len(infos) > 1:
        check_bundled_library_names(infos, report)
    launcher_info = next((info for info in infos if info.rel == LAUNCHER_REL), None)
    startup: dict[str, object] = {
        "apprun": "AppRun",
        "target": LAUNCHER_REL,
        "interpreter": None,
        "needed": [],
        "resolved": False,
    }
    if launcher_info is not None:
        resolved = (
            launcher_info.interpreter in ALLOWED_INTERPRETERS
            and all(lib in FIRST_PARTY_SYSTEM_LIBRARIES for lib in launcher_info.needed)
        )
        startup = {
            "apprun": "AppRun",
            "target": LAUNCHER_REL,
            "interpreter": launcher_info.interpreter,
            "needed": sorted(launcher_info.needed),
            "resolved": resolved,
        }
        if not resolved and launcher_info.interpreter in ALLOWED_INTERPRETERS:
            for lib in sorted(launcher_info.needed):
                if lib not in FIRST_PARTY_SYSTEM_LIBRARIES:
                    report.add("startup-dependency", LAUNCHER_REL,
                               f"AppRun target needs non-baseline library {lib}")
    result["startup"] = startup
    result["files"] = all_files
    result["elf_files"] = sorted(info.rel for info in infos)
    return result, infos


def summarize(result: dict[str, object], infos: list[ElfInfo], limits: Limits) -> dict[str, object]:
    result = dict(result)
    result["max_glibc"] = max_version([info.max_glibc for info in infos])
    result["max_glibcxx"] = max_version([info.max_glibcxx for info in infos])
    result["max_cxxabi"] = max_version([info.max_cxxabi for info in infos])
    result["elf_count"] = len(infos)
    result["elf_files"] = sorted(info.rel for info in infos)
    result["elf_details"] = [info.as_report() for info in sorted(infos, key=lambda item: item.rel)]
    result["ceilings"] = {
        "glibc": limits.glibc,
        "glibcxx": limits.glibcxx,
        "cxxabi": limits.cxxabi,
    }
    return result


def selftest() -> int:
    checks: list[tuple[str, bool, str]] = []

    def check(name: str, condition: bool, detail: str = "") -> None:
        checks.append((name, bool(condition), detail))
        print(("%s %-52s %s" % ("ok  " if condition else "FAIL", name, detail)).rstrip())

    check("glibc version order", compare_version("2.44", "2.35") > 0 and compare_version("2.34", "2.35") < 0)
    check("cxx version order", compare_version("3.4.22", "3.4.30") < 0 and compare_version("1.3.13", "1.3.7") > 0)
    limits = profile_limits("2.35")
    check("2.35 profile ceilings", limits.glibc == "2.35" and limits.glibcxx == "3.4.30"
          and limits.cxxabi == "1.3.13")
    check("unsupported profile keeps glibc ceiling",
          profile_limits("2.30").glibc == "2.30" and profile_limits("2.30").glibcxx == "3.4.25")

    parsed = parse_version_info(
        "Name: GLIBC_2.34\nName: GLIBC_2.27\nName: GLIBCXX_3.4.22\nName: CXXABI_1.3.7\n"
    )
    check("version-info parsing", parsed == {"GLIBC": "2.34", "GLIBCXX": "3.4.22", "CXXABI": "1.3.7"})
    needs_text = (
        "Version needs section '.gnu.version_r' contains 2 entries:\n"
        "  000000: Version: 1  File: libc.so.6  Cnt: 2\n"
        "  0x0030:   Name: GLIBC_2.2.5  Flags: none  Version: 6\n"
        "  0x0040:   Name: GLIBC_2.38  Flags: none  Version: 7\n"
        "  0010: Version: 1  File: libm.so.6  Cnt: 1\n"
        "  0x0050:   Name: GLIBC_2.35  Flags: none  Version: 8\n"
        "Version definition section '.gnu.version_d' contains 1 entry:\n"
        "  000000: Rev: 1  Flags: BASE  Index: 1  Cnt: 1  Name: libc.so.6\n"
    )
    parsed_needs = parse_version_needs(needs_text)
    check("version-needs parsing (structured section)",
          parsed_needs == {"GLIBC_2.2.5": ["libc.so.6"], "GLIBC_2.38": ["libc.so.6"],
                           "GLIBC_2.35": ["libm.so.6"]})
    symbols_text = (
        "    40: 0000000000000000     0 FUNC    GLOBAL DEFAULT  UND __isoc23_sscanf@GLIBC_2.38 (10)\n"
        "   184: 0000000000000000     0 FUNC    WEAK   DEFAULT  UND pidfd_getpid@GLIBC_2.39 (23)\n"
        "    12: 0000000000000000     0 FUNC    GLOBAL DEFAULT   10 defined@GLIBC_2.39\n"
    )
    parsed_symbols = parse_symbol_versions(symbols_text)
    check("symbol-version parsing",
          parsed_symbols.get("GLIBC_2.38") == {"strong": ["__isoc23_sscanf"], "weak": []}
          and parsed_symbols.get("GLIBC_2.39") == {"strong": [], "weak": ["pidfd_getpid"]})
    check("host library family parsing",
          library_family("libc.so.6") == "libc"
          and library_family("libSystem.Native.so") is None
          and library_family("ld-linux-x86-64.so.2") == "ld-linux-x86-64")
    dyn = parse_dynamic(
        " 0x01 (NEEDED) Shared library: [libc.so.6]\n"
        " 0x1d (RUNPATH) Library runpath: [$ORIGIN]\n"
        " 0x0e (SONAME) Library soname: [libexample.so]\n"
    )
    check("dynamic parsing", dyn["needed"] == ["libc.so.6"] and dyn["runpath"] == ["$ORIGIN"]
          and dyn["soname"] == "libexample.so")

    work = Path(tempfile.mkdtemp(prefix="xc2-compat-selftest-"))
    try:
        root = work / "root"
        (root / "usr" / "bin").mkdir(parents=True)
        (root / "usr" / "lib").mkdir(parents=True)
        elf = root / "usr" / "bin" / "tool"
        elf.write_bytes(b"x")
        info = ElfInfo(rel="usr/bin/tool", needed=["libc.so.6"], runpath=["$ORIGIN/../lib"])
        report = Report()
        check_search_paths(info, root, report)
        check("origin runpath accepted", report.ok and (root / "usr" / "lib").resolve() in info.search_dirs)
        info = ElfInfo(rel="usr/bin/tool", needed=["libc.so.6"], runpath=["/opt/build/lib"])
        report = Report()
        check_search_paths(info, root, report)
        check("absolute runpath rejected", any(f["code"] == "non-origin-search-path" for f in report.findings))
        info = ElfInfo(rel="usr/bin/tool", needed=["libc.so.6"], runpath=["$ORIGIN/../../../etc"])
        report = Report()
        check_search_paths(info, root, report)
        check("escaping runpath rejected",
              any(f["code"] in ("unsafe-search-path", "escaping-search-path") for f in report.findings))

        first = ElfInfo(rel="usr/bin/xenoblade-launcher", max_glibc="2.34",
                        needed=["libc.so.6"], interpreter="/lib64/ld-linux-x86-64.so.2")
        report = Report()
        evaluate_elf_rules(first, "first-party", profile_limits("2.35"), report)
        evaluate_dependencies([first], root, {first.rel: "first-party"}, report)
        check("baseline first-party ELF accepted", report.ok)
        too_new = ElfInfo(rel="usr/bin/xenoblade-launcher", max_glibc="2.39",
                          needed=["libc.so.6"], interpreter="/lib64/ld-linux-x86-64.so.2")
        report = Report()
        evaluate_elf_rules(too_new, "first-party", profile_limits("2.35"), report)
        check("glibc violation detected", any(f["code"] == "glibc-too-new" for f in report.findings))
        detailed = ElfInfo(
            rel="usr/bin/xenoblade-launcher", max_glibc="2.39",
            needed=["libc.so.6"], interpreter="/lib64/ld-linux-x86-64.so.2",
            version_needs={"GLIBC_2.38": ["libc.so.6"], "GLIBC_2.39": ["libc.so.6"]},
            symbol_versions={
                "GLIBC_2.38": {"strong": ["__isoc23_sscanf"], "weak": []},
                "GLIBC_2.39": {"strong": [], "weak": ["pidfd_getpid"]},
            },
        )
        report = Report()
        evaluate_elf_rules(detailed, "first-party", profile_limits("2.35"), report)
        detail = next((f["detail"] for f in report.findings if f["code"] == "glibc-too-new"), "")
        check("glibc violation names versions and symbols",
              "__isoc23_sscanf@GLIBC_2.38" in detail and "pidfd_getpid@GLIBC_2.39 [weak]" in detail
              and "GLIBC_2.38 (libc.so.6)" in detail)
        cxx = ElfInfo(rel="usr/bin/xenoblade-launcher", max_glibc="2.34", max_glibcxx="3.4.22",
                      needed=["libc.so.6"], interpreter="/lib64/ld-linux-x86-64.so.2")
        report = Report()
        evaluate_elf_rules(cxx, "first-party", profile_limits("2.35"), report)
        check("cxx runtime in launcher rejected",
              any(f["code"] == "cxx-runtime-in-first-party" for f in report.findings))
        third = ElfInfo(rel="dist/libcoreclrtraceptprovider.so", max_glibc="2.4",
                        max_glibcxx="3.4.22", max_cxxabi="1.3.7",
                        needed=["libstdc++.so.6", "liblttng-ust.so.0"])
        report = Report()
        evaluate_elf_rules(third, "third-party", profile_limits("2.35"), report)
        evaluate_dependencies([third], work, {third.rel: "third-party"}, report)
        check("optional lttng dependency reported as notice",
              report.ok and any(n["code"] == "optional-system-dependency" for n in report.notices))
        unknown = ElfInfo(rel="dist/spirv_harness", max_glibc="2.16",
                          needed=["libstdc++.so.6", "libhostleak.so.1"])
        report = Report()
        evaluate_dependencies([unknown], work, {unknown.rel: "third-party"}, report)
        check("unknown dependency rejected",
              any(f["code"] == "incompatible-dependency" for f in report.findings))
        bundled_a = ElfInfo(rel="dist/libb.so", soname="libb.so", needed=["libc.so.6"])
        bundled_b = ElfInfo(rel="dist/liba.so", soname="liba.so", needed=["libb.so"], runpath=["$ORIGIN"])
        bundle_root = work / "bundle"
        (bundle_root / "dist").mkdir(parents=True)
        check_search_paths(bundled_b, bundle_root, Report())
        report = Report()
        evaluate_dependencies([bundled_a, bundled_b], bundle_root,
                              {bundled_a.rel: "third-party", bundled_b.rel: "third-party"}, report)
        check("bundled sibling resolves through $ORIGIN",
              not any(f["code"] == "bundled-dependency-not-resolvable" for f in report.findings))

        duplicate_a = ElfInfo(rel="dist/one/libsame.so", soname="libsame.so", needed=["libc.so.6"])
        duplicate_b = ElfInfo(rel="dist/two/libsame.so", soname="libsame.so", needed=["libc.so.6"])
        report = Report()
        evaluate_dependencies(
            [duplicate_a, duplicate_b], work,
            {duplicate_a.rel: "third-party", duplicate_b.rel: "third-party"}, report,
        )
        check("duplicate bundled soname rejected",
              any(f["code"] == "duplicate-bundled-soname" for f in report.findings))

        host_lib = ElfInfo(rel="dist/libX11.so.6", soname="libX11.so.6", needed=["libc.so.6"])
        report = Report()
        evaluate_dependencies([host_lib], work, {host_lib.rel: "third-party"}, report)
        check("bundled host library rejected",
              any(f["code"] == "bundled-host-library" for f in report.findings))
        vendored = ElfInfo(
            rel="dist/libfreetype-9fc94c80.so.6.20.6",
            soname="libfreetype-9fc94c80.so.6.20.6", needed=["libc.so.6"],
        )
        report = Report()
        evaluate_dependencies([vendored], work, {vendored.rel: "third-party"}, report)
        check("hash-suffixed auditwheel library accepted",
              not any(f["code"] == "bundled-host-library" for f in report.findings))
        vk_driver = ElfInfo(rel="dist/libvulkan_lvp.so", soname="libvulkan_lvp.so",
                            needed=["libc.so.6"])
        report = Report()
        evaluate_dependencies([vk_driver], work, {vk_driver.rel: "third-party"}, report)
        check("bundled Vulkan driver rejected",
              any(f["code"] == "bundled-host-library" for f in report.findings))
        gl_driver = ElfInfo(rel="dist/libnvidia-glcore.so.1", soname="libnvidia-glcore.so.1",
                            needed=["libc.so.6"])
        report = Report()
        evaluate_dependencies([gl_driver], work, {gl_driver.rel: "third-party"}, report)
        check("bundled GL driver rejected",
              any(f["code"] == "bundled-host-library" for f in report.findings))

        closure_root = work / "closure"
        (closure_root / "usr" / "bin").mkdir(parents=True)
        (closure_root / "usr" / "lib").mkdir(parents=True)
        closure_app = ElfInfo(
            rel="usr/bin/tool", needed=["liba.so"], runpath=["$ORIGIN/../lib"],
            max_glibc="2.34",
        )
        closure_lib = ElfInfo(
            rel="usr/lib/liba.so", soname="liba.so", needed=["libmissing.so"],
            max_glibc="2.34",
        )
        check_search_paths(closure_app, closure_root, Report())
        check_search_paths(closure_lib, closure_root, Report())
        report = Report()
        evaluate_dependencies(
            [closure_app, closure_lib], closure_root,
            {closure_app.rel: "third-party", closure_lib.rel: "third-party"}, report,
        )
        finding = next(
            (f for f in report.findings
             if f["code"] == "incompatible-dependency" and f["path"] == "usr/lib/liba.so"),
            None,
        )
        check("transitive dependency chain reported",
              finding is not None
              and "usr/bin/tool -> usr/lib/liba.so -> libmissing.so" in finding["detail"])

        payload_fixture = work / "python-payload-fixture"
        payload_root = payload_fixture / PYTHON_PAYLOAD_REL
        (payload_root / "licenses").mkdir(parents=True)
        (payload_root / "manifest.json").write_text("{}", encoding="utf-8")
        (payload_root / "licenses" / "PYTHON-PSF.txt").write_text("license\n", encoding="utf-8")
        report = Report()
        check_payload_tree(payload_fixture, report)
        check("python payload tree accepted by payload closure",
              not any(f["code"] == "unexpected-payload-file" for f in report.findings))
        report = Report()
        verify_python_payload(payload_fixture, report)
        check("python payload manifest pin enforced",
              any(f["code"] == "python-payload-manifest-sha" for f in report.findings))

        # Archive safety: traversal and symlinks are refused, regular files extract.
        bad = work / "bad.tar"
        with tarfile.open(bad, "w") as archive:
            data = b"bad"
            entry = tarfile.TarInfo("../escape.txt")
            entry.size = len(data)
            archive.addfile(entry, io.BytesIO(data))
            link = tarfile.TarInfo("link")
            link.type = tarfile.SYMTYPE
            link.linkname = "target"
            archive.addfile(link)
        report = Report()
        dest = work / "bad-out"
        check("unsafe archive refused", not extract_archive(bad, dest, "bad.tar", report)
              and not (work / "escape.txt").exists()
              and any(f["code"] in ("archive-unsafe-path", "archive-special-member") for f in report.findings))
        good = work / "good.tar"
        with tarfile.open(good, "w") as archive:
            payload = b"hello"
            entry = tarfile.TarInfo("dist/hello.txt")
            entry.size = len(payload)
            archive.addfile(entry, io.BytesIO(payload))
        report = Report()
        good_root = work / "good-out"
        check("regular archive extracts", extract_archive(good, good_root, "good.tar", report)
              and (good_root / "dist" / "hello.txt").read_bytes() == b"hello")

        type2 = work / "fake-type2.AppImage"
        type2.write_bytes(b"\x7fELF\x02\x01\x01\x00AI\x02" + b"\x00" * 16)
        type1 = work / "fake-type1.AppImage"
        type1.write_bytes(b"\x7fELF\x02\x01\x01\x00AI\x01" + b"\x00" * 16)
        plain = work / "plain.bin"
        plain.write_bytes(b"not an ELF image")
        check("AppImage type 2 magic recognized",
              appimage_type(type2) == 2 and appimage_type(type1) == 1
              and appimage_type(plain) is None)

        appdir_fixture = work / "appdir-fixture"
        (appdir_fixture / "usr" / "bin").mkdir(parents=True)
        (appdir_fixture / "usr" / "share" / "applications").mkdir(parents=True)
        (appdir_fixture / "usr" / "share" / "icons" / "hicolor" / "256x256" / "apps").mkdir(
            parents=True)
        launcher_fixture = appdir_fixture / "usr" / "bin" / "xenoblade-launcher"
        launcher_fixture.write_bytes(b"\x7fELF" + b"\x00" * 60)
        launcher_fixture.chmod(0o755)
        (appdir_fixture / "usr" / "share" / "applications" /
         "xenoblade-launcher.desktop").write_text("[Desktop Entry]\n", encoding="utf-8")
        (appdir_fixture / "usr" / "share" / "icons" / "hicolor" / "256x256" / "apps" /
         "xenoblade-launcher.png").write_bytes(b"\x89PNG\r\n\x1a\n")
        (appdir_fixture / "AppRun").symlink_to("usr/bin/xenoblade-launcher")
        (appdir_fixture / ".DirIcon").symlink_to("xenoblade-launcher.png")
        (appdir_fixture / "xenoblade-launcher.desktop").symlink_to(
            "usr/share/applications/xenoblade-launcher.desktop")
        (appdir_fixture / "xenoblade-launcher.png").symlink_to(
            "usr/share/icons/hicolor/256x256/apps/xenoblade-launcher.png")
        report = Report()
        check_symlinks(appdir_fixture, report)
        check("AppRun and root links accepted", report.ok)
        launcher_fixture.write_bytes(b"not an ELF")
        report = Report()
        check_symlinks(appdir_fixture, report)
        check("non-ELF AppRun target rejected",
              any(f["code"] == "apprun-not-elf" for f in report.findings))
    finally:
        shutil.rmtree(work, ignore_errors=True)
    passed = sum(1 for _, condition, _ in checks if condition)
    print("\nself-test: %d/%d passed" % (passed, len(checks)))
    return 0 if passed == len(checks) else 1


def write_json(path: Path, data: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    temp = path.with_suffix(path.suffix + ".tmp")
    temp.write_text(json.dumps(data, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    os.replace(temp, path)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Verify launcher payload compatibility and closure")
    parser.add_argument("--appdir", help="AppDir or extracted AppImage root to inspect")
    parser.add_argument("--appimage", help="outer AppImage runtime ELF to inspect")
    parser.add_argument("--elf", help="single ELF file to inspect")
    parser.add_argument("--archive", help="nested release archive to inspect")
    parser.add_argument("--role", choices=("first-party", "third-party"), default="third-party",
                        help="role for --elf or --archive inspection")
    parser.add_argument("--max-glibc", help="GLIBC ceiling, for example 2.35")
    parser.add_argument("--expected-version", help="required manifest version")
    parser.add_argument("--expected-harness-version", help="required harness version")
    parser.add_argument("--expect-manifest", help="packaged manifest file the AppDir manifest must equal")
    parser.add_argument("--json", dest="json_path", help="write a JSON report to this path")
    parser.add_argument("--self-test", action="store_true", help="run disposable self-tests")
    args = parser.parse_args(argv)

    if args.self_test:
        return selftest()
    modes = sum(bool(value) for value in (args.appdir, args.appimage, args.elf, args.archive))
    if modes != 1:
        parser.error("supply exactly one of --appdir, --appimage, --elf, --archive or --self-test")
    if args.max_glibc and not re.fullmatch(r"[0-9]+\.[0-9]+(\.[0-9]+)?", args.max_glibc):
        parser.error("--max-glibc expects a version such as 2.35")
    if shutil.which("readelf") is None:
        print("error: readelf is required (install binutils)", file=sys.stderr)
        return 2
    limits = profile_limits(args.max_glibc)
    report = Report()
    result: dict[str, object] = {"mode": "unknown"}
    infos: list[ElfInfo] = []
    work = Path(tempfile.mkdtemp(prefix="xc2-compat-"))
    try:
        if args.elf:
            path = Path(args.elf).resolve()
            if not path.is_file():
                report.add("elf-missing", str(path), "ELF file does not exist")
            elif not is_elf(path):
                report.add("not-elf", str(path), "file is not an ELF executable or library")
            else:
                info = inspect_elf(path, path.name, report)
                if info is not None:
                    info.role = args.role
                    infos = [info]
                    evaluate_elf_rules(info, args.role, limits, report)
                    check_search_paths(info, None, report)
                    evaluate_dependencies([info], None, {info.rel: args.role}, report)
            result = {"mode": "elf", "role": args.role, "elf_files": [info.rel for info in infos]}
        elif args.appimage:
            image = Path(args.appimage).resolve()
            if not image.is_file():
                report.add("appimage-missing", str(image), "AppImage does not exist")
            else:
                info = inspect_appimage(image, limits, report)
                if info is not None:
                    infos = [info]
                result = {
                    "mode": "appimage",
                    "runtime": info.as_report() if info is not None else None,
                }
        elif args.archive:
            archive = Path(args.archive).resolve()
            if not archive.is_file():
                report.add("archive-missing", str(archive), "archive does not exist")
            else:
                scanned = scan_archive(archive, archive.name, limits, report, work,
                                       expected_version=args.expected_harness_version,
                                       require_manifest=args.role == "third-party" and
                                       args.expected_harness_version is not None,
                                       collected=infos)
                result = {"mode": "archive", "role": args.role, "archives": [scanned]}
        else:
            root = Path(args.appdir).resolve()
            expect = Path(args.expect_manifest).resolve() if args.expect_manifest else None
            result, infos = verify_appdir(
                root, limits, args.expected_version, args.expected_harness_version,
                expect, report, work,
            )
    finally:
        shutil.rmtree(work, ignore_errors=True)
    result = summarize(result, infos, limits)
    result["findings"] = sorted(report.findings, key=lambda f: (f["code"], f["path"], f["detail"]))
    result["notices"] = sorted(report.notices, key=lambda f: (f["code"], f["path"], f["detail"]))
    result["ok"] = report.ok
    if args.json_path:
        write_json(Path(args.json_path), result)
    if not report.ok:
        for finding in result["findings"]:
            print("error: %s: %s: %s" % (finding["code"], finding["path"], finding["detail"]),
                  file=sys.stderr)
        print("payload verification: %d finding(s)" % len(report.findings), file=sys.stderr)
        return 1
    print(
        "payload compatibility: max GLIBC=%s (ceiling=%s), GLIBCXX=%s (ceiling=%s), "
        "CXXABI=%s (ceiling=%s); %d ELF file(s)" % (
            result["max_glibc"], result["ceilings"]["glibc"] or "none",
            result["max_glibcxx"], result["ceilings"]["glibcxx"] or "none",
            result["max_cxxabi"], result["ceilings"]["cxxabi"] or "none",
            result["elf_count"],
        )
    )
    for notice in result["notices"]:
        print("notice: %s: %s: %s" % (notice["code"], notice["path"], notice["detail"]))
    if result["mode"] == "appdir":
        print("payload closure verified")
    elif result["mode"] == "appimage":
        print("AppImage outer runtime verified")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
