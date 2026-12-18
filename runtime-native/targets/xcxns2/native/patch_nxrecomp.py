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

Two base states are pinned because the installed package comes from two layouts: the pristine v0.4.0
source in the upstream engine payload, and the shared managed Python payload whose `program.py`
already carries the earlier extra-entry and branch-dispatch corrections. Each base has its own pinned
diff and pinned result; the shared-state diff preserves both earlier corrections at the same time. The
patch is pinned by the source hash, the patch hash and the result hash. `--check` proves the
installed file is a pinned source or a pinned result and that the diff for its base still produces
that result; `--apply` finishes the step from either state. The installed payload is the lifter the
lift actually runs with and the file the launcher's tool hash covers, so no other copy is edited.
Only writes the installed `program.py` (atomically) and a small JSON marker beside the package. Source
and result hashes use the file's raw bytes decoded as UTF-8 without newline translation, and the
result and marker are written as encoded bytes so a text-mode newline translation on Windows cannot
change the pinned result.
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
MARKER = ".nxrecomp-patch.json"

# One entry per pinned base state: (title, package-relative file, patch file name, patch sha256,
# base sha256, result sha256). The pristine v0.4.0 correction is first and keeps its original
# pinned diff and result; the second entry is the managed-payload state after the shared chain.
CORRECTIONS = (
    (
        "nxrecomp-bounded-discovery",
        "program.py",
        "nxrecomp-bounded-discovery.diff",
        "fcd671015d45c1ce230c226d932d96f5038ff5906993ddbe1abdfaab7ef96201",
        "6d4c0daecb07fb60af09fdb64c09bf56a65a6f6d29057fda7c6d56fa416e1663",  # v0.4.0 package bundled with the engine payload
        "0c878889db8d0788bb8f7054aad98dcfbdaa51deb4bbb5ef1caf4f94be03afff",
    ),
    (
        "nxrecomp-bounded-discovery-shared",
        "program.py",
        "nxrecomp-bounded-discovery-shared.diff",
        "d9af38a3b02182f315a5ca64e5ef356056ef2fe112333c2cb055ef6611302483",
        "86bdc6765b93a7f045a54ffdefd87fccae44309e74fc43b3db0ab2cca96883d8",  # shared payload after the earlier lifter corrections
        "dadfec9210eae6e1f065636779b3c849e5dec0924e8d65f0d9fbe8d79793fdb8",
    ),
)

# Compatibility alias for the pristine correction: existing diagnostic and test helpers name it.
CORRECTION = (
    CORRECTIONS[0][0],
    CORRECTIONS[0][1],
    CORRECTIONS[0][3],
    CORRECTIONS[0][4],
    CORRECTIONS[0][5],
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


def read_patch(correction) -> str:
    _, _, patch_name, patch_sha, _, _ = correction
    path = HERE / "patches" / patch_name
    if not path.is_file():
        sys.exit("patch_nxrecomp: patch is missing: %s" % path)
    data = path.read_bytes()
    got = sha256_bytes(data)
    if got != patch_sha:
        sys.exit(
            "patch_nxrecomp: %s is not the maintained diff (expected %s, found %s); "
            "restore the file instead of editing it in place" % (patch_name, patch_sha, got)
        )
    return data.decode("utf-8")


def patched_text(source: str, patch_text: str) -> str:
    applier = load_applier()
    return applier.apply(source, patch_text, "nxrecomp/program.py")


def write_marker(package: Path, correction) -> None:
    marker = package.parent / MARKER
    title, rel, patch_name, patch_sha, base_sha, result_sha = correction
    document = {
        "correction": title,
        "file": rel,
        "source_sha256": base_sha,
        "sha256": result_sha,
        "patch_sha256": patch_sha,
    }
    temporary = marker.with_suffix(".tmp")
    payload = (json.dumps(document, indent=2, sort_keys=True) + "\n").encode("utf-8")
    temporary.write_bytes(payload)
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
    source_file = package / "program.py"
    if not source_file.is_file():
        sys.exit("patch_nxrecomp: %s is missing" % source_file)

    # Verify every pinned diff in every state, so a rotated patch cannot hide behind an already
    # corrected installed file.
    patches = {correction[0]: read_patch(correction) for correction in CORRECTIONS}
    source_bytes = source_file.read_bytes()
    current = sha256_bytes(source_bytes)
    text = source_bytes.decode("utf-8")

    base = next((c for c in CORRECTIONS if c[4] == current), None)
    result = next((c for c in CORRECTIONS if c[5] == current), None)
    if result is not None:
        print("patch_nxrecomp: %s already applied (%s)" % (result[0], result[5]))
        if args.apply:
            write_marker(package, result)
        return 0
    if base is None:
        bases = ", ".join("%s=%s" % (c[0], c[4]) for c in CORRECTIONS)
        results = ", ".join("%s=%s" % (c[0], c[5]) for c in CORRECTIONS)
        sys.exit(
            "patch_nxrecomp: %s is neither a pinned source (%s) nor a maintained result (%s); "
            "found %s. Rebase the correction instead of applying it to an unknown file."
            % (source_file, bases, results, current)
        )

    text_out = patched_text(text, patches[base[0]])
    out_hash = sha256_bytes(text_out.encode("utf-8"))
    if out_hash != base[5]:
        sys.exit(
            "patch_nxrecomp: the diff produced %s, expected %s; the patch is not the maintained one"
            % (out_hash, base[5])
        )
    print("patch_nxrecomp: check ok %s" % base[0])
    print("  source %s" % base[4])
    print("  patch  %s" % base[3])
    print("  output %s" % base[5])

    if args.apply:
        temporary = source_file.with_suffix(".py.tmp")
        temporary.write_bytes(text_out.encode("utf-8"))
        os.replace(temporary, source_file)
        write_marker(package, base)
        print("patch_nxrecomp: applied %s" % source_file)
    return 0


if __name__ == "__main__":
    sys.exit(main())
