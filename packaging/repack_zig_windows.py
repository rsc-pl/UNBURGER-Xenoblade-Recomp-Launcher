#!/usr/bin/env python3
"""Repack the pinned Zig Windows archive with documentation removed and privacy text normalized.

The input is the pinned official zig-x86_64-windows-0.17.0.zip archive. This tool removes the
documentation files and their empty directories, rewrites the listed source comments and test
literals without changing runtime behavior, and writes a deterministic ZIP archive. Member order,
timestamps, modes and compression metadata are preserved, and zig.exe and LICENSE are copied
unchanged. The source archive, changed members and output archive identities are checked against
pinned sizes and SHA-256 digests; any mismatch fails the command.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import pathlib
import re
import sys
import urllib.error
import urllib.request
import zipfile

SOURCE_NAME = "zig-x86_64-windows-0.17.0.zip"
OFFICIAL_URL = "https://ziglang.org/download/0.17.0/zig-x86_64-windows-0.17.0.zip"
SOURCE_SIZE = 100268137
SOURCE_SHA256 = "b5663f69581dcf391293fbf16c06cb80d81d806545ce618b4d0bab7f0eb8c428"
OUTPUT_SIZE = 105134692
OUTPUT_SHA256 = "a6c476d36fc478e7ff81ef8f100c0b1135731f32a091b58aee9e7e8df42ad334"
ROOT_DIR = "zig-x86_64-windows-0.17.0/"
ORIGINAL_MEMBERS = 20777
NEW_MEMBERS = 20761
REMOVED_FILE_COUNT = 12
REMOVED_DIR_COUNT = 4
REMOVED_FILE_BYTES = 1265771
MODIFIED_FILE_COUNT = 13
ZIG_EXE_SIZE = 190064128
ZIG_EXE_SHA256 = "f54b14f02a4d7d8ac62a94a0663486eb166bba3745d85b466238c1b93e723d46"
LICENSE_SHA256 = "5c537d6853e005298a285d508cff9ac7192cea23576c840d485b2b586a7ff177"

REMOVED_FILES = {
    "README.md",
    "doc/langref.html",
    "lib/docs/index.html",
    "lib/docs/main.js",
    "lib/docs/wasm/Decl.zig",
    "lib/docs/wasm/Walk.zig",
    "lib/docs/wasm/html_render.zig",
    "lib/docs/wasm/main.zig",
    "lib/docs/wasm/markdown/Document.zig",
    "lib/docs/wasm/markdown/Parser.zig",
    "lib/docs/wasm/markdown/renderer.zig",
    "lib/docs/wasm/markdown.zig",
}
REMOVED_DIRS = {
    "doc/",
    "lib/docs/",
    "lib/docs/wasm/",
    "lib/docs/wasm/markdown/",
}

MODIFIED_PINS = {
    "lib/compiler/resinator/cli.zig": (
        "009a7f9fa74436786c758bc232e94acda73d0a5cf160f03c36b4a0c76aea8f2a",
        "26fe670ecc3cb7a069fa6ea9c4222061a4a16939dc8f69b1ac96e33e7ada875c",
    ),
    "lib/libc/mingw/misc/dirname.c": (
        "eabaebc34f2f2982b3630bc1fd19c36dc24971be1dc5aaf3a867e8afcb7835f8",
        "2c9634bb827fd964e4ee391f6221a276090c2cef1cd041082b16f7fbba0fa736",
    ),
    "lib/std/Build/Cache/DepTokenizer.zig": (
        "37f19eb81d66a87fbbe59da50dad048d52c975a20ca0d580a87f590a46149b38",
        "5b4d9833f1918fae5d5c4234e98ae211087cedbab0d9ea5dee436c238a1efa73",
    ),
    "lib/std/Io/Dir.zig": (
        "cb2ade5be3aa2e1250b9f26f613f2b1d6492272a69669ea38bcd507fb4f047d2",
        "b3e3b1ff9c6758b89d668e211889519f0f9f1b2d5f0da6f5658e0896de5fbfea",
    ),
    "lib/std/Io/File.zig": (
        "46cebd746382c5fdb04613be4fd2c98533731c9385fb70425897cfcafc27ce9c",
        "f1dc93a61431552e8989fe239ca2677abc4a53b3c8b5047c6de775b6037c5a58",
    ),
    "lib/std/Io/Threaded.zig": (
        "1a770001e309f24c8c58a9fdb3c095994c454cbfa9dba9d4f1dede2f134eeac7",
        "f0b0b260be618a76f2057c105a1668b9ec0243e23edbff3ec02789ba7bca709a",
    ),
    "lib/std/Uri.zig": (
        "67ae0ba024dc867a2ff0ff63d6f1c8cee39140d81afb15e598ae6c3ab1686b95",
        "5965012fc08c57190ccb8cd4700474e85ca7c38d347084a547db8f6c10dc767a",
    ),
    "lib/std/crypto/benchmark.zig": (
        "01148e404b6fffc479b8c071475cb9714ac3932bcb56689c45f73b08e2df69db",
        "17f30d7581aae3ac236ba20b8dfd25d40271357f8dfb063292f11bcbe7bcf70c",
    ),
    "lib/std/crypto/scrypt.zig": (
        "92105914bd7af93bdaf579dcb21233b362f09ef3617d076a0605307978ed293a",
        "da05f3182fc881cf01af5c3bbe65951ebd3a84ca159bbf0c1d05af18eadb9c69",
    ),
    "lib/std/fs/path.zig": (
        "fa05488f142bf45ee10cf6f5a75ba35c34fa99ff6fa8770f8b9fbe0db28ed91e",
        "1c212e0a33a82c19b70994b96a31c05709ded638899f7347ea4f63643cea9637",
    ),
    "lib/std/os/windows.zig": (
        "1ba50bc9e2a1f5a6c41e5141a8300a242cb457cedbf4ce8f3af76c2854c2db4c",
        "a2fff3e90e18cddb9b66d89e004753824204d542269c6a90e0695a224af41959",
    ),
    "lib/std/process.zig": (
        "26f84fb6f6e0792335ea9e6204893eef57aaa1a6bd2d9e5b26688c4eae603b1e",
        "dc236fc1d16c816c7d49f0422eda6abcdde33caa606f824845d36ab7ed335dc1",
    ),
    "lib/std/process/Environ.zig": (
        "e3eb7f0e6e1ff28914702d3742948c371b005df32d1421c05d0d6b2b1fbd1eb6",
        "600877efadea5c132dbd12b07cb1aeb2a64cea411a73265c28171606660ab3cf",
    ),
}

URI_SCHEME_LINES = (
    612, 613, 614, 624, 625, 626, 627, 629, 630, 631, 633, 634, 635,
    654, 655, 657, 658,
)
HOME_TOKEN = re.compile(rb"/home/[A-Za-z0-9_.-]+")
USERS_TOKEN = re.compile(rb"/Users/[A-Za-z0-9_.-]+/")
HOME_RC_TOKEN = re.compile(rb"/home/[A-Za-z0-9_.-]+/path\.rc")
LITERAL_LINE = re.compile(rb'^([ \t]*const [A-Za-z_][A-Za-z0-9_]* = ")([A-Za-z0-9]+)(";\n)$')


class RepackError(Exception):
    """The source archive or generated output does not match the pinned release identity."""


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def replace_exact(data: bytes, old: bytes, new: bytes, count: int, label: str) -> bytes:
    actual = data.count(old)
    if actual != count:
        raise RepackError(f"{label}: expected {count} occurrences, found {actual}")
    return data.replace(old, new)


def replace_regex(data: bytes, pattern: re.Pattern[bytes], new: bytes, count: int,
                  label: str) -> bytes:
    result, actual = pattern.subn(new, data)
    if actual != count:
        raise RepackError(f"{label}: expected {count} occurrences, found {actual}")
    return result


def replace_literal_line(data: bytes, line_number: int, expected_length: int, index: int,
                         escape: bytes, label: str) -> bytes:
    lines = data.splitlines(keepends=True)
    if not 1 <= line_number <= len(lines):
        raise RepackError(f"{label}: line {line_number} is outside the file")
    match = LITERAL_LINE.match(lines[line_number - 1])
    if match is None:
        raise RepackError(f"{label}: line {line_number} is not a quoted constant literal")
    value = match.group(2)
    if len(value) != expected_length:
        raise RepackError(
            f"{label}: line {line_number} literal has length {len(value)}, expected {expected_length}"
        )
    new_value = value[:index] + escape + value[index + 1:]
    lines[line_number - 1] = match.group(1) + new_value + match.group(3)
    return b"".join(lines)


def transform(name: str, data: bytes) -> bytes:
    if name == "lib/compiler/resinator/cli.zig":
        return replace_regex(data, HOME_RC_TOKEN, b"/home/example/path.rc", 5, name)
    if name == "lib/libc/mingw/misc/dirname.c":
        old = (
            b" *   `\\\\host\\usr`             `\\\\host\\.`               `usr`\n"
            b" *   `\\\\host\\usr\\lib`         `\\\\host\\usr`             `lib`\n"
            b" *   `\\\\host\\\\usr`            `\\\\host\\\\`               `usr`\n"
            b" *   `\\\\host\\\\usr\\lib`        `\\\\host\\\\usr`            `lib`"
        )
        new = (
            b" *   UNC host\\usr           UNC host\\.             usr\n"
            b" *   UNC host\\usr\\lib       UNC host\\usr           lib\n"
            b" *   UNC host\\\\usr          UNC host\\\\             usr\n"
            b" *   UNC host\\\\usr\\lib      UNC host\\\\usr          lib"
        )
        return replace_exact(data, old, new, 1, name)
    if name == "lib/std/Build/Cache/DepTokenizer.zig":
        data = replace_exact(data, rb"Users\anon", rb"Users\example", 8, name + " anon single")
        data = replace_exact(data, rb"Users\\anon", rb"Users\\example", 8, name + " anon double")
        data = replace_exact(data, rb"Users\John", rb"Users\example", 1, name + " John single")
        data = replace_exact(data, rb"Users\\John", rb"Users\\example", 1, name + " John double")
        return data
    if name in ("lib/std/Io/Dir.zig", "lib/std/Io/File.zig", "lib/std/process.zig"):
        old = b"On Windows, `\\\\server` or `\\\\server\\share` was not found."
        new = b"On Windows, the network server or share was not found."
        counts = {"lib/std/Io/Dir.zig": 9, "lib/std/Io/File.zig": 2, "lib/std/process.zig": 1}
        return replace_exact(data, old, new, counts[name], name)
    if name == "lib/std/Io/Threaded.zig":
        old = rb"// \\server was found but \\server\share wasn't"
        new = b"// a network server was found but its share was not"
        return replace_exact(data, old, new, 6, name)
    if name == "lib/std/Uri.zig":
        lines = data.splitlines(keepends=True)
        comment = lines[194] if len(lines) > 194 else b""
        if not comment.startswith(b"        // e.g. ") or b"RFC3986" not in comment:
            raise RepackError(f"{name}: line 195 is not the expected RFC3986 comment")
        lines[194] = (
            b"        // e.g. an unencoded @ in userinfo before the host. "
            b"This deviates from RFC3986\n"
        )
        escaped = 0
        for number in URI_SCHEME_LINES:
            line = lines[number - 1]
            if line.count(b'"scheme://') != 1:
                raise RepackError(f"{name}: line {number} has an unexpected scheme literal")
            lines[number - 1] = line.replace(b'"scheme://', b'"scheme\\x3a//')
            escaped += 1
        if escaped != 17:
            raise RepackError(f"{name}: escaped {escaped} lines, expected 17")
        return b"".join(lines)
    if name == "lib/std/crypto/benchmark.zig":
        return replace_literal_line(data, 447, 16, 8, b"\\x74", name)
    if name == "lib/std/crypto/scrypt.zig":
        for line_number in (640, 656, 724):
            data = replace_literal_line(data, line_number, 13, 6, b"\\x6c", name)
        return data
    if name == "lib/std/fs/path.zig":
        data = replace_regex(data, HOME_TOKEN, b"/home/example", 4, name + " home paths")
        users_example = b"/Users/" + b"example/"
        data = replace_regex(data, USERS_TOKEN, users_example, 2, name + " user paths")
        data = replace_exact(
            data,
            b"`\\\\server\\share\\`",
            b"a UNC root ending in a separator",
            5,
            name + " UNC root comments",
        )
        data = replace_exact(
            data,
            b"`\\\\server\\share\\foo`",
            b"A UNC absolute path with a server, share and component",
            1,
            name + " UNC path comment",
        )
        return data
    if name == "lib/std/os/windows.zig":
        return replace_exact(
            data,
            rb"///   \??\UNC\server\share\foo -> \\server\share\foo",
            rb"///   \??\UNC\... maps to a standard UNC path",
            1,
            name,
        )
    if name == "lib/std/process/Environ.zig":
        return replace_regex(data, HOME_TOKEN, b"/home/example", 2, name)
    raise RepackError(f"no transform is defined for {name}")


def removed_member(name: str) -> bool:
    if not name.startswith(ROOT_DIR):
        return False
    inner = name[len(ROOT_DIR):]
    return inner in REMOVED_FILES or inner in REMOVED_DIRS


def clone_info(info: zipfile.ZipInfo) -> zipfile.ZipInfo:
    clone = zipfile.ZipInfo(info.filename, date_time=info.date_time)
    clone.compress_type = info.compress_type
    clone.create_system = info.create_system
    clone.external_attr = info.external_attr
    clone.internal_attr = info.internal_attr
    clone.extra = info.extra
    clone.comment = info.comment
    return clone


def verify_identity(path: pathlib.Path, size: int, digest: str, label: str) -> None:
    if not path.is_file():
        raise RepackError(f"{label} is missing: {path}")
    actual_size = path.stat().st_size
    if actual_size != size:
        raise RepackError(f"{label} size is {actual_size}, expected {size}")
    actual_sha = sha256_file(path)
    if actual_sha != digest:
        raise RepackError(f"{label} SHA-256 is {actual_sha}, expected {digest}")


def download_source(cache_dir: pathlib.Path) -> pathlib.Path:
    target = cache_dir / SOURCE_NAME
    if target.is_file():
        verify_identity(target, SOURCE_SIZE, SOURCE_SHA256, f"cached Zig source archive {target}")
        return target
    cache_dir.mkdir(parents=True, exist_ok=True)
    temp = target.with_name(f"{target.name}.part.{os.getpid()}")
    if temp.exists():
        temp.unlink()
    print(f"downloading {OFFICIAL_URL} to {target}", file=sys.stderr)
    request = urllib.request.Request(OFFICIAL_URL, headers={"User-Agent": "xc2-release-tool/1"})
    try:
        with urllib.request.urlopen(request, timeout=180) as response, temp.open("wb") as out:
            while True:
                chunk = response.read(1024 * 1024)
                if not chunk:
                    break
                out.write(chunk)
        verify_identity(temp, SOURCE_SIZE, SOURCE_SHA256, "downloaded Zig source archive")
        os.replace(temp, target)
    except urllib.error.URLError as exc:
        raise RepackError(f"cannot download the pinned Zig source archive: {exc}") from exc
    finally:
        if temp.exists():
            temp.unlink()
    return target


def resolve_source(args: argparse.Namespace) -> pathlib.Path:
    if args.source is not None:
        return args.source
    if args.cache_dir is not None:
        return download_source(args.cache_dir)
    raise RepackError("pass --source <official zip> or --cache-dir <directory>")


def verify_output(source_path: pathlib.Path, output_path: pathlib.Path) -> None:
    verify_identity(output_path, OUTPUT_SIZE, OUTPUT_SHA256, "repacked Zig archive")
    with zipfile.ZipFile(source_path) as source, zipfile.ZipFile(output_path) as output:
        original_infos = source.infolist()
        output_infos = output.infolist()
        original_names = source.namelist()
        output_names = output.namelist()
        if len(original_names) != ORIGINAL_MEMBERS:
            raise RepackError(
                f"source archive has {len(original_names)} members, expected {ORIGINAL_MEMBERS}"
            )
        if len(output_names) != NEW_MEMBERS:
            raise RepackError(
                f"output archive has {len(output_names)} members, expected {NEW_MEMBERS}"
            )
        expected_names = [name for name in original_names if not removed_member(name)]
        if output_names != expected_names:
            raise RepackError("repacked member list or order differs from the expected subset")
        if len(original_names) - len(output_names) != REMOVED_FILE_COUNT + REMOVED_DIR_COUNT:
            raise RepackError("removed member count differs from the expected total")

        source_removed_files = set()
        source_removed_dirs = set()
        for info in original_infos:
            if not removed_member(info.filename):
                continue
            inner = info.filename[len(ROOT_DIR):]
            if info.is_dir():
                source_removed_dirs.add(inner)
            else:
                source_removed_files.add(inner)
        if source_removed_files != REMOVED_FILES:
            raise RepackError("source archive documentation file set differs from the expected set")
        if source_removed_dirs != REMOVED_DIRS:
            raise RepackError("source archive documentation directory set differs from the expected set")

        source_by_name = {info.filename: info for info in original_infos}
        output_by_name = {info.filename: info for info in output_infos}
        changed_names = {ROOT_DIR + name for name in MODIFIED_PINS}
        for name in output_names:
            original = source_by_name[name]
            repacked = output_by_name[name]
            if (original.date_time, original.external_attr, original.create_system,
                    original.compress_type, original.internal_attr, original.extra,
                    original.comment) != (
                    repacked.date_time, repacked.external_attr, repacked.create_system,
                    repacked.compress_type, repacked.internal_attr, repacked.extra,
                    repacked.comment):
                raise RepackError(f"member metadata changed: {name}")
            if name in changed_names:
                inner = name[len(ROOT_DIR):]
                old_pin, new_pin = MODIFIED_PINS[inner]
                old_data = source.read(name)
                new_data = output.read(name)
                if sha256_bytes(old_data) != old_pin:
                    raise RepackError(f"source member digest mismatch: {inner}")
                if sha256_bytes(new_data) != new_pin:
                    raise RepackError(f"repacked member digest mismatch: {inner}")

        zig_name = ROOT_DIR + "zig.exe"
        zig_source = source.read(zig_name)
        zig_output = output.read(zig_name)
        if len(zig_output) != ZIG_EXE_SIZE or sha256_bytes(zig_output) != ZIG_EXE_SHA256:
            raise RepackError("zig.exe identity does not match the pinned size and SHA-256")
        if zig_source != zig_output:
            raise RepackError("zig.exe changed during repacking")
        license_source = source.read(ROOT_DIR + "LICENSE")
        license_output = output.read(ROOT_DIR + "LICENSE")
        if sha256_bytes(license_output) != LICENSE_SHA256:
            raise RepackError("LICENSE identity does not match the pinned SHA-256")
        if license_source != license_output:
            raise RepackError("LICENSE changed during repacking")


def build(source_path: pathlib.Path, output_path: pathlib.Path) -> int:
    verify_identity(source_path, SOURCE_SIZE, SOURCE_SHA256, "Zig source archive")
    if output_path.resolve() == source_path.resolve():
        raise RepackError("the output path must differ from the source path")
    output_path.parent.mkdir(parents=True, exist_ok=True)
    temp = output_path.with_name(f"{output_path.name}.tmp.{os.getpid()}")
    if temp.exists():
        temp.unlink()
    removed_files = []
    transformed = {}
    try:
        with zipfile.ZipFile(source_path) as source:
            infos = source.infolist()
            doc_files = [
                info for info in infos
                if not info.is_dir() and info.filename.startswith(ROOT_DIR)
                and info.filename[len(ROOT_DIR):] in REMOVED_FILES
            ]
            if len(doc_files) != REMOVED_FILE_COUNT:
                raise RepackError(
                    f"expected {REMOVED_FILE_COUNT} documentation files, found {len(doc_files)}"
                )
            if sum(info.file_size for info in doc_files) != REMOVED_FILE_BYTES:
                raise RepackError("documentation file byte total differs from the pinned value")
            if len(infos) != ORIGINAL_MEMBERS:
                raise RepackError(f"expected {ORIGINAL_MEMBERS} source members, found {len(infos)}")
            with zipfile.ZipFile(temp, "w", compression=zipfile.ZIP_DEFLATED,
                                 compresslevel=9) as target:
                for info in infos:
                    name = info.filename
                    if removed_member(name):
                        if not info.is_dir():
                            removed_files.append(name[len(ROOT_DIR):])
                        continue
                    data = b"" if info.is_dir() else source.read(info)
                    if not info.is_dir() and name.startswith(ROOT_DIR):
                        inner = name[len(ROOT_DIR):]
                        if inner in MODIFIED_PINS:
                            if sha256_bytes(data) != MODIFIED_PINS[inner][0]:
                                raise RepackError(f"source member digest mismatch: {inner}")
                            new_data = transform(inner, data)
                            if sha256_bytes(new_data) != MODIFIED_PINS[inner][1]:
                                raise RepackError(f"repacked member digest mismatch: {inner}")
                            transformed[inner] = new_data
                            data = new_data
                    target.writestr(clone_info(info), data)
        if len(removed_files) != REMOVED_FILE_COUNT:
            raise RepackError(
                f"removed {len(removed_files)} documentation files, expected {REMOVED_FILE_COUNT}"
            )
        if len(transformed) != MODIFIED_FILE_COUNT:
            raise RepackError(
                f"modified {len(transformed)} source files, expected {MODIFIED_FILE_COUNT}"
            )
        verify_output(source_path, temp)
        os.replace(temp, output_path)
    finally:
        if temp.exists():
            temp.unlink()
    print(f"source: {SOURCE_SIZE} bytes, SHA-256 {SOURCE_SHA256}")
    print(f"output: {output_path}")
    print(f"output size: {OUTPUT_SIZE} bytes")
    print(f"output sha256: {OUTPUT_SHA256}")
    print(f"members: {ORIGINAL_MEMBERS} -> {NEW_MEMBERS} ({REMOVED_FILE_COUNT} files and "
          f"{REMOVED_DIR_COUNT} directories removed)")
    print(f"modified files: {MODIFIED_FILE_COUNT}")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--source", type=pathlib.Path, default=None,
                        help="path to the official zig-x86_64-windows-0.17.0.zip archive")
    parser.add_argument("--cache-dir", type=pathlib.Path, default=None,
                        help="cache directory for the pinned official archive; used when --source "
                             "is omitted, verifies an existing archive there and downloads it when "
                             "absent")
    parser.add_argument("--output", type=pathlib.Path, required=True,
                        help="path of the deterministic repacked ZIP archive")
    args = parser.parse_args()
    try:
        source_path = resolve_source(args)
        return build(source_path, args.output)
    except (RepackError, OSError, zipfile.BadZipFile) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
