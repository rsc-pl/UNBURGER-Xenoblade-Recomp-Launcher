#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Apply the maintained XBX lifter correction to the installed `nxrecomp` package.

The correction is the discovery extent rule in `program.py`. Upstream v0.4.0 gives every branch
target found while lifting an end taken from the *original* function starts. Code that no FDE
covers (a large gap between two exact functions) has no start of its own, so the first found entry
runs to the next exact start, and every further entry found inside it receives that same end. Each
one is then lifted as a full copy of the same stretch: Xenoblade X `main` produced a 2.59 GB
translation unit from one 236 KB gap, which the compiler cannot represent.

The correction makes a found entry end at the next *known* entry (exact or found), and rescans an
entry whose end shrank when a later entry appears inside it. Exact FDE and symbol ends are never
changed. The result is a partition in which no stretch of discovered code is lifted into more than
one function (exact FDE ranges are left as the binary states them), so the bucket's
translation units stay bounded.

The patch is pinned by the source hash, the patch hash and the result hash. `--check` proves the
installed file is the pinned source or the pinned result and that the diff still produces that
result; `--apply` finishes the step from either state. The installed payload is the lifter the
lift actually runs with and the file the launcher's tool hash covers, so no other copy is edited.
Only writes the installed `program.py` (atomically) and a small JSON marker beside the package.
"""
from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
PATCH = HERE / "patches" / "nxrecomp-bounded-discovery.diff"
MARKER = ".nxrecomp-patch.json"

# (title, package-relative file, patch sha256, upstream sha256, patched sha256)
CORRECTION = (
    "nxrecomp-bounded-discovery",
    "program.py",
    "fcd671015d45c1ce230c226d932d96f5038ff5906993ddbe1abdfaab7ef96201",
    "6d4c0daecb07fb60af09fdb64c09bf56a65a6f6d29057fda7c6d56fa416e1663",  # nxrecomp package bundled with the v0.4.0 engine payload
    "0c878889db8d0788bb8f7054aad98dcfbdaa51deb4bbb5ef1caf4f94be03afff",
)


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def load_applier():
    """The generic byte-exact unified-diff applier the XC2 target maintains.

    It is imported by path instead of duplicated: one applier, one set of refusal rules (no fuzz,
    no offset guessing, exact hunk counts).
    """
    path = HERE.parents[1] / "xc2ns2" / "native" / "apply_upstream_patch.py"
    if not path.is_file():
        sys.exit("patch_nxrecomp: shared applier is missing: %s" % path)
    spec = importlib.util.spec_from_file_location("nxrt_apply_upstream_patch", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def read_patch() -> str:
    if not PATCH.is_file():
        sys.exit("patch_nxrecomp: patch is missing: %s" % PATCH)
    data = PATCH.read_bytes()
    got = sha256_bytes(data)
    if got != CORRECTION[2]:
        sys.exit(
            "patch_nxrecomp: %s is not the maintained diff (expected %s, found %s); "
            "restore the file instead of editing it in place" % (PATCH.name, CORRECTION[2], got)
        )
    return data.decode("utf-8")


def patched_text(source: str, patch_text: str) -> str:
    applier = load_applier()
    return applier.apply(source, patch_text, "nxrecomp/" + CORRECTION[1])


def write_marker(package: Path) -> None:
    marker = package.parent / MARKER
    document = {
        "correction": CORRECTION[0],
        "file": CORRECTION[1],
        "sha256": CORRECTION[4],
        "patch_sha256": CORRECTION[2],
    }
    temporary = marker.with_suffix(".tmp")
    temporary.write_text(json.dumps(document, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    os.replace(temporary, marker)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--package", required=True, help="installed nxrecomp package directory")
    parser.add_argument("--apply", action="store_true", help="write the correction when needed")
    parser.add_argument("--check", action="store_true", help="verify only (the default)")
    args = parser.parse_args()
    if args.apply and args.check:
        parser.error("choose --apply or --check, not both")

    package = Path(args.package).resolve()
    source_file = package / CORRECTION[1]
    if not source_file.is_file():
        sys.exit("patch_nxrecomp: %s is missing" % source_file)

    patch_text = read_patch()
    text = source_file.read_text(encoding="utf-8")
    current = sha256_bytes(text.encode("utf-8"))
    upstream, result = CORRECTION[3], CORRECTION[4]

    if current == result:
        print("patch_nxrecomp: %s already applied (%s)" % (CORRECTION[0], result))
        if args.apply:
            write_marker(package)
        return 0
    if current != upstream:
        sys.exit(
            "patch_nxrecomp: %s is neither the pinned v0.4.0 source (%s) nor the maintained result "
            "(%s); found %s. Rebase the correction instead of applying it to an unknown file."
            % (source_file, upstream, result, current)
        )

    text_out = patched_text(text, patch_text)
    out_hash = sha256_bytes(text_out.encode("utf-8"))
    if out_hash != result:
        sys.exit(
            "patch_nxrecomp: the diff produced %s, expected %s; the patch is not the maintained one"
            % (out_hash, result)
        )
    print("patch_nxrecomp: check ok %s" % CORRECTION[0])
    print("  source %s" % upstream)
    print("  patch  %s" % CORRECTION[2])
    print("  output %s" % result)

    if args.apply:
        temporary = source_file.with_suffix(".py.tmp")
        temporary.write_text(text_out, encoding="utf-8")
        os.replace(temporary, source_file)
        write_marker(package)
        print("patch_nxrecomp: applied %s" % source_file)
    return 0


if __name__ == "__main__":
    sys.exit(main())
