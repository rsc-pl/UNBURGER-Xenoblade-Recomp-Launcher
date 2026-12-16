#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Write the native XC2 ELF install manifest through the shared canonical writer."""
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
    parser.add_argument("--nav-patch", default="")
    args = parser.parse_args()
    install = pathlib.Path(args.install).resolve()
    exefs = pathlib.Path(args.exefs).resolve()
    runtime_build = pathlib.Path(args.runtime_build).resolve() if args.runtime_build else M.runtime_build_dir()
    document, _ = M.build_document(
        "xc2ns2", install, exefs,
        pathlib.Path(args.runtime_native).resolve(),
        pathlib.Path(args.upstream).resolve(),
        runtime_build, args.compiler, nav_patch_arg=args.nav_patch,
    )
    M.write_manifest_document(install, document)
    return 0


if __name__ == "__main__":
    sys.exit(main())
