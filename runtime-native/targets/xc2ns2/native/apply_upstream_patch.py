#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Apply a maintained unified-diff patch to a copy of the immutable upstream source.

The upstream source is a byte-identical reference and is never edited. Production builds
compile a generated copy: this script reads the upstream file, applies the patch in
targets/<id>/native/patches/ exactly (no fuzz, no offset guessing), and writes the result. A
snapshot that no longer matches the patch is a hard error, so an upstream update cannot silently
lose the runtime UI-language correction.

Only the standard library is used, so the same deterministic step runs on Linux, Windows and in
the CMake test build. Writes exactly one file: --output.
"""
from __future__ import annotations

import argparse
import hashlib
import re
import sys
from pathlib import Path

HUNK = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")


def die(message: str) -> None:
    sys.exit("apply_upstream_patch: " + message)


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def parse_hunks(patch_text: str):
    lines = patch_text.splitlines(keepends=True)
    hunks = []
    i = 0
    while i < len(lines):
        m = HUNK.match(lines[i])
        if not m:
            i += 1
            continue
        old_start = int(m.group(1))
        old_count = int(m.group(2)) if m.group(2) is not None else 1
        new_start = int(m.group(3))
        new_count = int(m.group(4)) if m.group(4) is not None else 1
        i += 1
        body = []
        while i < len(lines) and not HUNK.match(lines[i]) and not lines[i].startswith("--- "):
            body.append(lines[i])
            i += 1
        hunks.append((old_start, old_count, new_start, new_count, body))
    return hunks


def apply(source: str, patch_text: str, label: str) -> str:
    src = source.splitlines(keepends=True)
    hunks = parse_hunks(patch_text)
    if not hunks:
        die("no @@ hunks in the patch")

    out = []
    pos = 0   # 0-based index in src
    for index, (old_start, old_count, new_start, new_count, body) in enumerate(hunks, 1):
        target = old_start - 1
        if target < 0 or target < pos:
            die("hunk %d: old start %d is out of order" % (index, old_start))
        old_lines = []
        new_lines = []
        for line in body:
            if line.startswith("\\"):   # "\ No newline at end of file"
                continue
            if not line:
                die("hunk %d: empty line inside a hunk" % index)
            tag, text = line[0], line[1:]
            if tag == " ":
                old_lines.append(text)
                new_lines.append(text)
            elif tag == "-":
                old_lines.append(text)
            elif tag == "+":
                new_lines.append(text)
            else:
                die("hunk %d: unexpected line %r" % (index, line[:40]))
        if len(old_lines) != old_count or len(new_lines) != new_count:
            die("hunk %d: header says -%d,+%d but the body has -%d,+%d"
                % (index, old_count, new_count, len(old_lines), len(new_lines)))
        if target + len(old_lines) > len(src):
            die("hunk %d: old range %d..%d is past the end of %s"
                % (index, old_start, old_start + old_count - 1, label))
        found = src[target:target + len(old_lines)]
        if found != old_lines:
            first = next((n for n, (a, b) in enumerate(zip(found, old_lines)) if a != b), 0)
            die("hunk %d: %s no longer matches at line %d (expected %r, found %r); "
                "rebase targets/.../patches/ onto the new upstream source"
                % (index, label, old_start + first,
                   old_lines[first].rstrip("\n") if first < len(old_lines) else "",
                   found[first].rstrip("\n") if first < len(found) else ""))
        out.extend(src[pos:target])
        out.extend(new_lines)
        pos = target + len(old_lines)
    out.extend(src[pos:])
    return "".join(out)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--source", required=True, help="immutable upstream file to read")
    parser.add_argument("--patch", required=True, help="maintained unified diff to apply")
    parser.add_argument("--output", required=True, help="generated production source to write")
    args = parser.parse_args()

    source_path = Path(args.source)
    patch_path = Path(args.patch)
    output_path = Path(args.output)
    for path, what in ((source_path, "source"), (patch_path, "patch")):
        if not path.is_file():
            die("%s is missing: %s" % (what, path))

    source_bytes = source_path.read_bytes()
    patch_bytes = patch_path.read_bytes()
    if b"\r\n" in source_bytes:
        die("%s has CRLF line endings; the maintained patch is LF only" % source_path)
    source_text = source_bytes.decode("utf-8")
    patch_text = patch_bytes.decode("utf-8")
    result = apply(source_text, patch_text, source_path.name)
    encoded = result.encode("utf-8")

    # A build reruns this step on every configure. Rewriting an identical generated file would
    # move its mtime and force every translation unit that includes it through a full compile,
    # even though the upstream source and the maintained patch did not change. Write only when
    # the bytes differ; a first run (or a changed source/patch) still writes normally.
    current = output_path.read_bytes() if output_path.is_file() else None
    if current != encoded:
        output_path.parent.mkdir(parents=True, exist_ok=True)
        output_path.write_bytes(encoded)
    print("applied %d hunk(s) from %s" % (len(parse_hunks(patch_text)), patch_path.name))
    print("  source %s" % sha256(source_bytes))
    print("  patch  %s" % sha256(patch_bytes))
    print("  output %s%s" % (
        sha256(encoded),
        "" if current != encoded else " (unchanged)",
    ))
    return 0


if __name__ == "__main__":
    sys.exit(main())
