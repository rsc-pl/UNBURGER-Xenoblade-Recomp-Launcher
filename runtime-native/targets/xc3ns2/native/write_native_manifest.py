#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Write the native XB3 ELF install manifest and lift-state through the shared writer."""
from __future__ import annotations

import argparse
import os
import pathlib
import sys

sys.dont_write_bytecode = True
SHARED = pathlib.Path(__file__).resolve().parent.parent.parent / "shared"
sys.path.insert(0, str(SHARED))
import native_manifest_lib as M  # noqa: E402


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--install", required=True)
    parser.add_argument("--exefs", required=True)
    parser.add_argument("--runtime-native", required=True)
    parser.add_argument("--upstream", required=True)
    parser.add_argument("--runtime-build", default="")
    parser.add_argument("--compiler", default=os.environ.get("CXX", "clang++"))
    parser.add_argument("--write-lift-state", action="store_true")
    parser.add_argument("--lift-records", default="")
    parser.add_argument("--require-upstream-lift", action="store_true")
    args = parser.parse_args()
    install = pathlib.Path(args.install).resolve()
    exefs = pathlib.Path(args.exefs).resolve()
    runtime_build = pathlib.Path(args.runtime_build).resolve() if args.runtime_build else M.runtime_build_dir()
    if args.write_lift_state:
        records = pathlib.Path(args.lift_records) if args.lift_records else None
        M.write_lift_state(install, records, exefs)
        return 0
    document, _ = M.build_document(
        "xc3ns2", install, exefs,
        pathlib.Path(args.runtime_native).resolve(),
        pathlib.Path(args.upstream).resolve(),
        runtime_build, args.compiler, strict=args.require_upstream_lift,
    )
    M.write_manifest_document(install, document)
    return 0


if __name__ == "__main__":
    sys.exit(main())
