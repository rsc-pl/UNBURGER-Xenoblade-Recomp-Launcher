#!/usr/bin/env python3
"""Assemble the deterministic managed Python payload for supported Linux hosts.

Inputs are fixed by pins.json: the python-build-standalone CPython archive and the
pinned binary wheels (capstone, lz4, zstandard, Pillow and NumPy) are verified against
their recorded SHA-256 and size before use. The pure-Python nxrecomp package and its
games/ sibling are copied from the pinned upstream v0.4.0 payload, the maintained XB3
lifter corrections from `runtime-native/targets/xc3ns2/native/patches/` are applied
through the pinned patch script, the maintained `games/xc3ns2/config.py` is installed,
and the resulting tree is checked against the pinned digest.

The output layout is:

  python-payload/
    manifest.json
    tools/python/bin/python3
    tools/python/lib/python3.13/...
    tools/python/lib/python3.13/site-packages/{capstone,lz4,zstandard,pillow.libs,numpy,numpy.libs,PIL,nxrecomp,games}
    tools/python/LICENSE.txt
    licenses/BUNDLED_TOOLS.txt
    licenses/PYTHON-PSF.txt
    licenses/capstone-LICENSE.TXT
    licenses/lz4-LICENSE
    licenses/zstandard-LICENSE
    licenses/pillow-LICENSE
    licenses/numpy-LICENSE
    licenses/nxrecomp-GPL-3.0.txt
    licenses/NXRECOMP-PROVENANCE.txt
    licenses/DEPENDENCY-PROVENANCE.txt

The assembled tree contains no symlinks, no bytecode, no Python headers and no
source archives. It is reproducible: a rebuild from the pinned inputs produces the
same manifest and file hashes.

Unused wheel content (NumPy tests, static link archives and wheel repair metadata) is
excluded while installing wheels, and the NumPy docstring example paths in
numpy/lib/_datasource.py are normalized byte for byte. The build fails if an excluded
member remains in site-packages or if a pinned normalization no longer matches.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import lzma
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import zipfile

HERE = pathlib.Path(__file__).resolve().parent
REPO_ROOT = HERE.parent
PINS_PATH = HERE / "python-payload-pins.json"
FIXED_MTIME = 1704067200  # 2024-01-01T00:00:00Z
NXRECOMP_PATCH_SCRIPT = (
    REPO_ROOT / "runtime-native" / "targets" / "xc3ns2" / "native" / "patch_nxrecomp.py"
)
NXRECOMP_GAME_CONFIG = (
    REPO_ROOT / "runtime-native" / "targets" / "xc3ns2" / "native" / "games" / "xc3ns2"
    / "config.py"
)

REMOVE_FROM_PYTHON = [
    "include",
    "share",
    "lib/itcl4.3.9",
    "lib/pkgconfig",
    "lib/tcl9",
    "lib/tcl9.0",
    "lib/thread3.0.7",
    "lib/tk9.0",
    "lib/libtcl9.0.so",
    "lib/libtcl9tk9.0.so",
    "lib/libncursesw.so.6",
    "lib/libpython3.so",
    "lib/libpython3.13.so",
    "lib/libpython3.13.so.1.0",
    "lib/python3.13/config-3.13-x86_64-linux-gnu",
    "lib/python3.13/ensurepip",
    "lib/python3.13/idlelib",
    "lib/python3.13/tkinter",
    "lib/python3.13/turtledemo",
    "lib/python3.13/venv",
    "lib/python3.13/site-packages",
]

REMOVE_BIN = [
    "idle3",
    "idle3.13",
    "pip",
    "pip3",
    "pip3.13",
    "pydoc3",
    "pydoc3.13",
    "python",
    "python3.13-config",
    "python3-config",
]

REMOVE_DYNLOAD_PREFIXES = ("_curses", "_tkinter", "readline")

# Wheel members that are not part of the runtime payload. NumPy ships its test
# suite and static link archives; wheel repair metadata is not imported.
EXCLUDED_WHEEL_FILES = frozenset({
    "numpy/_core/lib/libnpymath.a",
    "numpy/random/lib/libnpyrandom.a",
})

# Byte-exact source normalizations for pinned wheels. Each replacement count and the
# final digest are checked so a changed wheel fails the build instead of shipping the
# docstring example paths.
NORMALIZE_DATASOURCE = (
    (b"/home/guido.foobar.txt", b"/home/example/foobar.txt", 1),
    # The pinned source has eight occurrences; all are documentation or comment
    # example paths.
    (b"/home/guido", b"/home/example", 8),
    (b"/home/alex", b"/home/example", 2),
)
NORMALIZED_DATASOURCE_SHA256 = (
    "cfb943043f7942387fa7a7388baf0d65c854828c638aed6d1ef208cdb428efc5"
)
EXPECTED_LICENSES_DIGEST = (
    "3c389af8e3996aa1f0f281fce1c1ee00069fae09203e60504f90721f3eff21a4"
)


def sha256_file(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def verify_file(path: pathlib.Path, expected_sha: str, expected_size: int | None = None) -> None:
    if not path.is_file():
        raise SystemExit(f"missing pinned input: {path}")
    actual_size = path.stat().st_size
    if expected_size is not None and actual_size != expected_size:
        raise SystemExit(f"size mismatch for {path.name}: {actual_size} != {expected_size}")
    actual = sha256_file(path)
    if actual != expected_sha:
        raise SystemExit(f"sha256 mismatch for {path.name}: {actual} != {expected_sha}")


def download(url: str, dest: pathlib.Path) -> None:
    import urllib.request

    dest.parent.mkdir(parents=True, exist_ok=True)
    tmp = dest.with_name(dest.name + ".part")
    print(f"downloading {url}")
    with urllib.request.urlopen(url, timeout=120) as response, tmp.open("wb") as out:
        shutil.copyfileobj(response, out, length=1 << 20)
    tmp.replace(dest)


def ensure_input(downloads: pathlib.Path, name: str, url: str, sha: str, size: int, allow_download: bool) -> pathlib.Path:
    path = downloads / name
    if not path.is_file():
        if not allow_download:
            raise SystemExit(f"missing download {path}; rerun with --download")
        download(url, path)
    verify_file(path, sha, size)
    return path


def iter_regular_files(root: pathlib.Path):
    for path in sorted(root.rglob("*"), key=lambda p: p.as_posix()):
        if path.is_symlink():
            raise SystemExit(f"unexpected symlink in payload staging: {path}")
        if path.is_file():
            yield path


def remove_path(path: pathlib.Path) -> None:
    if path.is_symlink() or path.is_file():
        path.unlink()
    elif path.is_dir():
        shutil.rmtree(path)


def extract_python(archive: pathlib.Path, dest: pathlib.Path) -> pathlib.Path:
    with tarfile.open(archive, "r:gz") as tar:
        for member in tar.getmembers():
            if member.issym() or member.islnk():
                continue
            if member.name.startswith("/") or ".." in pathlib.PurePosixPath(member.name).parts:
                raise SystemExit(f"unsafe tar member: {member.name}")
        tar.extractall(dest)
    python_root = dest / "python"
    if not (python_root / "bin" / "python3.13").is_file():
        raise SystemExit("the Python archive has no bin/python3.13")
    return python_root


def prune_python(python_root: pathlib.Path) -> None:
    # Resolve the interpreter before removing symlinks: the Linux release is static enough
    # that bin/python3.13 needs only the baseline system libraries.
    for rel in REMOVE_FROM_PYTHON:
        remove_path(python_root / rel)
    bin_dir = python_root / "bin"
    for name in REMOVE_BIN:
        remove_path(bin_dir / name)
    # Convert bin/python3.13 to the canonical non-symlink bin/python3 entry point.
    shutil.move(str(bin_dir / "python3.13"), str(bin_dir / "python3"))
    # Remove every remaining symlink (for example man/terminfo or config links).
    for path in sorted(python_root.rglob("*"), key=lambda p: p.as_posix()):
        if path.is_symlink():
            path.unlink()
    # Drop curses/readline/tk extensions whose bundled libs were removed above.
    dynload = python_root / "lib" / "python3.13" / "lib-dynload"
    if dynload.is_dir():
        for path in sorted(dynload.iterdir()):
            if path.name.startswith(REMOVE_DYNLOAD_PREFIXES):
                remove_path(path)
    # Drop bytecode caches; the payload ships Python sources only and never writes bytecode.
    for path in sorted(python_root.rglob("__pycache__"), key=lambda p: p.as_posix(), reverse=True):
        remove_path(path)
    for path in sorted(python_root.rglob("*.pyc"), key=lambda p: p.as_posix()):
        path.unlink()
    # Empty directories are omitted from the payload.
    for path in sorted((p for p in python_root.rglob("*") if p.is_dir()), key=lambda p: len(p.parts), reverse=True):
        if not any(path.iterdir()):
            path.rmdir()


def is_excluded_wheel_member(name: str) -> bool:
    parts = pathlib.PurePosixPath(name).parts
    if not parts:
        return False
    if parts[0] == "numpy" and "tests" in parts[1:]:
        return True
    if "/".join(parts) in EXCLUDED_WHEEL_FILES:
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
            if is_excluded_wheel_member(name):
                continue
            target = site_packages.joinpath(*parts)
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(archive.read(info))
            names.append(name)
    return names


def normalize_file(
    path: pathlib.Path,
    replacements: tuple[tuple[bytes, bytes, int], ...],
    expected_sha256: str,
) -> None:
    if not path.is_file():
        raise SystemExit(f"required normalization target is missing: {path}")
    data = path.read_bytes()
    for old, new, count in replacements:
        actual = data.count(old)
        if actual != count:
            raise SystemExit(
                f"normalization pattern {old!r} occurs {actual} times in {path.name}, expected {count}"
            )
        data = data.replace(old, new)
    actual_sha = sha256_bytes(data)
    if actual_sha != expected_sha256:
        raise SystemExit(
            f"normalized {path.name} has SHA-256 {actual_sha}, expected {expected_sha256}"
        )
    path.write_bytes(data)


def normalize_wheel_sources(tools_python: pathlib.Path) -> None:
    normalize_file(
        tools_python / "lib" / "python3.13" / "site-packages" / "numpy" / "lib" / "_datasource.py",
        NORMALIZE_DATASOURCE,
        NORMALIZED_DATASOURCE_SHA256,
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


def tree_digest(root: pathlib.Path) -> str:
    rows = []
    for path in sorted(root.rglob("*"), key=lambda p: p.as_posix()):
        if path.is_file() and not path.is_symlink():
            rows.append((path.relative_to(root).as_posix(), sha256_file(path)))
    rows.sort(key=lambda row: row[0].encode())
    text = "".join(f"{digest}  {rel}\n" for rel, digest in rows)
    return sha256_bytes(text.encode())


def extract_nxrecomp_from_package(package: pathlib.Path, dest: pathlib.Path) -> pathlib.Path:
    """Extract only tools/python/Lib/site-packages/{nxrecomp,games} from the pinned package."""
    packages = dest / "tools" / "python" / "Lib" / "site-packages"
    prefix = "tools/python/Lib/site-packages/"
    with zipfile.ZipFile(package) as archive:
        for info in archive.infolist():
            name = info.filename
            if not name.startswith(prefix) or info.is_dir():
                continue
            rel = name[len(prefix):]
            if not (rel == "nxrecomp" or rel.startswith("nxrecomp/") or rel == "games" or rel.startswith("games/")):
                continue
            parts = pathlib.PurePosixPath(rel).parts
            if not parts or ".." in parts or rel.startswith("/") or "\\" in rel:
                raise SystemExit(f"unsafe package member {name!r}")
            target = packages.joinpath(*parts)
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(archive.read(info))
    return packages


def copy_nxrecomp_tree(source_packages: pathlib.Path, site_packages: pathlib.Path, pins: dict) -> None:
    for component in pins["nxrecomp"]["components"]:
        root = source_packages / component
        if not root.is_dir():
            raise SystemExit(f"missing nxrecomp source {root}")
        for path in sorted(root.rglob("*"), key=lambda p: p.as_posix()):
            if path.is_symlink():
                raise SystemExit(f"symlink in nxrecomp source: {path}")
            if not path.is_file():
                continue
            if "__pycache__" in path.parts or path.suffix == ".pyc":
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
            if not path.is_file():
                continue
            if "__pycache__" in path.parts or path.suffix == ".pyc":
                continue
            rel = path.relative_to(site_packages).as_posix()
            entries.append((rel, sha256_file(path)))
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
    platform_name: str,
) -> None:
    lines = [
        "Bundled Python payload dependency provenance",
        "============================================",
        "",
        f"Platform: {platform_name}",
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
    upstream_root: pathlib.Path,
    installed: dict[str, list[str]],
) -> None:
    licenses = payload_root / "licenses"
    licenses.mkdir(parents=True, exist_ok=True)
    psf = python_root / "lib" / "python3.13" / "LICENSE.txt"
    if not psf.is_file():
        raise SystemExit("the Python distribution has no LICENSE.txt")
    text = psf.read_text(encoding="utf-8")
    if "Python Software Foundation" not in text:
        raise SystemExit("the Python licence text does not name the Python Software Foundation")
    shutil.copyfile(psf, python_root / "LICENSE.txt")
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
    write_dependency_provenance(licenses, pins, installed, pins["platform"])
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
    (licenses / "NXRECOMP-PROVENANCE.txt").write_text(provenance, encoding="utf-8")
    gpl_candidates = [
        upstream_root / "licenses" / "LICENSE",
        HERE.parent / "LICENSE",
    ]
    gpl_text = None
    for candidate in gpl_candidates:
        if candidate.is_file():
            candidate_text = candidate.read_text(encoding="utf-8")
            if "GNU GENERAL PUBLIC LICENSE" in candidate_text and "Version 3" in candidate_text:
                gpl_text = candidate_text
                break
    if gpl_text is None:
        raise SystemExit("could not find the GPL-3.0 licence text")
    (licenses / "nxrecomp-GPL-3.0.txt").write_text(gpl_text, encoding="utf-8", newline="\n")


def validate_payload(payload_root: pathlib.Path, site_packages: pathlib.Path, pins: dict) -> None:
    problems: list[str] = []
    for rel in pins["license_notices"].get("required", []):
        path = payload_root / rel
        if not path.is_file() or path.stat().st_size == 0:
            problems.append(f"missing or empty licence {rel}")
    for dep in pins["dependencies"]:
        path = payload_root / dep["license_target"]
        if not path.is_file() or path.stat().st_size == 0:
            problems.append(f"missing or empty licence {dep['license_target']}")
    for module in pins["required_imports"]:
        top = module.split(".")[0]
        if not (site_packages / top).is_dir():
            problems.append(f"required import {module} has no package directory")
    bundled = payload_root / "licenses" / "BUNDLED_TOOLS.txt"
    if bundled.is_file():
        notice = bundled.read_text(encoding="utf-8")
        for name in ("capstone", "lz4", "zstandard", "pillow", "numpy", "nxrecomp"):
            if name not in notice:
                problems.append(f"BUNDLED_TOOLS.txt does not name {name}")
    if problems:
        raise SystemExit("payload validation failed: " + "; ".join(problems))


def normalize_modes(payload_root: pathlib.Path) -> None:
    for path in iter_regular_files(payload_root):
        if path == payload_root / "manifest.json":
            continue
        mode = 0o755 if (path.name == "python3" and path.parent.name == "bin") or path.suffix == ".so" else 0o644
        os.chmod(path, mode)


def elf_glibc_max(payload_root: pathlib.Path) -> str:
    if shutil.which("readelf") is None:
        raise SystemExit("readelf is required to compute the payload GLIBC requirement")
    maximum = (0,)
    maximum_text = "none"
    for path in iter_regular_files(payload_root):
        with path.open("rb") as handle:
            if handle.read(4) != b"\x7fELF":
                continue
        output = subprocess.run(
            ["readelf", "-V", "-W", str(path)],
            capture_output=True,
            text=True,
            check=True,
            env={**os.environ, "LC_ALL": "C"},
        ).stdout
        for match in re.findall(r"\bGLIBC_([0-9]+(?:\.[0-9]+)+)", output):
            version = tuple(int(part) for part in match.split("."))
            if version > maximum:
                maximum = version
                maximum_text = match
    return maximum_text


def build_manifest(payload_root: pathlib.Path, pins: dict, glibc_max: str) -> dict:
    files = []
    for path in iter_regular_files(payload_root):
        rel = path.relative_to(payload_root).as_posix()
        if rel == "manifest.json":
            continue
        files.append(
            {
                "path": rel,
                "size": path.stat().st_size,
                "sha256": sha256_file(path),
                "mode": f"{path.stat().st_mode & 0o777:04o}",
            }
        )
    files.sort(key=lambda entry: entry["path"].encode())
    licenses = [
        pins["license_notices"]["python_license"],
        pins["license_notices"]["bundled_tools"],
        pins["license_notices"]["python_license_copy"],
        pins["license_notices"]["nxrecomp_gpl"],
        pins["license_notices"]["nxrecomp_provenance"],
        pins["license_notices"]["dependency_provenance"],
    ] + [dep["license_target"] for dep in pins["dependencies"]]
    manifest = {
        "schema": 1,
        "kind": "managed-python-payload",
        "version": pins["payload_version"],
        "platform": pins["platform"],
        "machine": pins["machine"],
        "bits": 64,
        "abi": pins["python"]["abi"],
        "glibc_ceiling": pins["glibc_ceiling"],
        "elf_glibc_max": glibc_max,
        "python": {
            "implementation": pins["python"]["implementation"],
            "version": pins["python"]["version"],
            "major": pins["python"]["major"],
            "minor": pins["python"]["minor"],
            "patch": pins["python"]["patch"],
            "executable": "tools/python/bin/python3",
            "license": pins["license_notices"]["python_license"],
            "source": {
                "repository": pins["python"]["source"],
                "release": pins["python"]["release"],
                "asset": pins["python"]["asset"],
                "sha256": pins["python"]["sha256"],
                "size": pins["python"]["size"],
            },
        },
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
        "licenses": sorted(set(licenses)),
        "files": files,
        "file_count": len(files),
        "total_bytes": sum(entry["size"] for entry in files),
    }
    return manifest


def write_archive(payload_root: pathlib.Path, archive_path: pathlib.Path, top_name: str = "python-payload") -> None:
    tmp = archive_path.with_name(archive_path.name + ".tmp")
    with lzma.open(tmp, "wb", format=lzma.FORMAT_XZ, preset=6) as compressed:
        with tarfile.open(fileobj=compressed, mode="w", format=tarfile.GNU_FORMAT) as tar:
            for path in sorted(payload_root.rglob("*"), key=lambda p: (not p.is_dir(), p.relative_to(payload_root).as_posix().encode())):
                rel = path.relative_to(payload_root).as_posix()
                info = tar.gettarinfo(str(path), arcname=f"{top_name}/{rel}")
                info.uid = 0
                info.gid = 0
                info.uname = "root"
                info.gname = "root"
                info.mtime = FIXED_MTIME
                info.mode = 0o755 if path.is_dir() else (path.stat().st_mode & 0o777)
                if path.is_file():
                    with path.open("rb") as handle:
                        tar.addfile(info, handle)
                else:
                    tar.addfile(info)
    tmp.replace(archive_path)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pins", type=pathlib.Path, default=PINS_PATH)
    parser.add_argument("--output", type=pathlib.Path, required=True)
    parser.add_argument("--downloads", type=pathlib.Path, required=True)
    parser.add_argument(
        "--upstream-payload",
        type=pathlib.Path,
        default=None,
        help="optional extracted pinned upstream v0.4.0 payload root carrying tools/python/Lib/site-packages",
    )
    parser.add_argument(
        "--upstream-package",
        type=pathlib.Path,
        default=None,
        help="pinned XC2-package-dist-0.4.0.zip; used when --upstream-payload is absent",
    )
    parser.add_argument("--archive", type=pathlib.Path, default=None)
    parser.add_argument("--download", action="store_true", help="download missing pinned inputs")
    args = parser.parse_args()

    pins = json.loads(args.pins.read_text(encoding="utf-8"))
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

    nxrecomp_tmp = None
    upstream_root: pathlib.Path | None = None
    if args.upstream_payload is not None:
        upstream_packages = args.upstream_payload / "tools" / "python" / "Lib" / "site-packages"
        if not upstream_packages.is_dir():
            raise SystemExit(
                f"the pinned upstream payload packages are missing at {upstream_packages}"
            )
        upstream_root = args.upstream_payload
    else:
        package = args.upstream_package
        if package is None:
            package = ensure_input(
                args.downloads,
                pins["nxrecomp"]["source_package"],
                pins["nxrecomp"]["source_package_url"],
                pins["nxrecomp"]["source_package_sha256"],
                pins["nxrecomp"].get("source_package_size"),
                args.download,
            )
        else:
            verify_file(
                package,
                pins["nxrecomp"]["source_package_sha256"],
                pins["nxrecomp"].get("source_package_size"),
            )
        nxrecomp_tmp = tempfile.TemporaryDirectory(prefix="xc2-python-upstream-", dir=str(args.downloads))
        upstream_root = pathlib.Path(nxrecomp_tmp.name)
        upstream_packages = extract_nxrecomp_from_package(package, upstream_root)

    output = args.output
    if output.exists():
        shutil.rmtree(output)
    output.mkdir(parents=True)
    tools_python = output / "tools" / "python"
    with tempfile.TemporaryDirectory(prefix="xc2-python-payload-", dir=str(args.downloads)) as tmp:
        raw = pathlib.Path(tmp)
        python_root = extract_python(python_archive, raw)
        prune_python(python_root)
        tools_python.parent.mkdir(parents=True, exist_ok=True)
        shutil.move(str(python_root), str(tools_python))

    site_packages = tools_python / "lib" / "python3.13" / "site-packages"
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
    copy_nxrecomp_tree(upstream_packages, site_packages, pins)
    write_license_files(output, tools_python, pins, upstream_root, installed)
    licenses_digest = tree_digest(output / "licenses")
    if licenses_digest != EXPECTED_LICENSES_DIGEST:
        raise SystemExit(
            f"licenses digest {licenses_digest} != expected {EXPECTED_LICENSES_DIGEST}"
        )
    # Remove any bytecode or cache directory created while staging.
    for path in sorted(output.rglob("__pycache__"), key=lambda p: p.as_posix(), reverse=True):
        shutil.rmtree(path)
    for path in sorted(output.rglob("*.pyc"), key=lambda p: p.as_posix()):
        path.unlink()
    for path in sorted((p for p in output.rglob("*") if p.is_dir()), key=lambda p: len(p.parts), reverse=True):
        if not any(path.iterdir()):
            path.rmdir()
    normalize_modes(output)
    validate_payload(output, site_packages, pins)
    # The ceiling covers every ELF in the tree: the interpreter, the standard-library
    # extensions, the wheel extension modules and the bundled wheel shared libraries.
    glibc_max = elf_glibc_max(output)
    if tuple(int(part) for part in glibc_max.split(".")) > tuple(
        int(part) for part in pins["glibc_ceiling"].split(".")
    ):
        raise SystemExit(f"payload requires GLIBC_{glibc_max}, above {pins['glibc_ceiling']}")
    manifest = build_manifest(output, pins, glibc_max)
    manifest_path = output / "manifest.json"
    manifest_path.write_text(json.dumps(manifest, sort_keys=True, indent=2) + "\n", encoding="utf-8")
    os.chmod(manifest_path, 0o644)
    if args.archive is not None:
        write_archive(output, args.archive)
    if nxrecomp_tmp is not None:
        nxrecomp_tmp.cleanup()
    digest = sha256_file(manifest_path)
    print(f"payload: {output}")
    print(f"files: {manifest['file_count']} total_bytes: {manifest['total_bytes']} glibc_max: {glibc_max}")
    print(f"manifest sha256: {digest}")
    if args.archive is not None:
        print(f"archive: {args.archive} sha256 {sha256_file(args.archive)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
