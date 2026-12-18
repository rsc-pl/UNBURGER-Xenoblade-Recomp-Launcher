#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Synthetic regression for the bounded discovery rule in the installed `nxrecomp` lifter.

A gap in the unwind data (a stretch of code that no FDE or symbol covers) has no function entry of
its own. Upstream discovery gives the first entry found in that gap an end taken from the original
starts, so it runs to the next exact function; every further entry found inside it receives the
same end. Each one is then lifted as a full copy of the same code. Xenoblade X `main` hit this with
a 236 KB gap: one translation unit grew to 2.59 GB and the compiler refused it.

This test builds a tiny image with the same shape (one exact function, then a gap whose code
branches from entry to entry), runs the installed lifter once without the correction and once with
it, and checks that the corrected lift emits each instruction once. It also checks the emitted
partition is deterministic and that an unchanged second lift does not rewrite its files.

The lifter needs the payload's Python dependencies (capstone), so run it with the managed
interpreter and point it at the install:

    XCX_INSTALL=/path/to/install \\
        /path/to/install/work/python-venv/bin/python \\
        runtime-native/targets/xcxns2/native/tests/test_bounded_discovery.py

No game code is executed. The install is read-only: both lifter copies are made under TMPDIR.
"""
from __future__ import annotations

import hashlib
import importlib.util
import os
import shutil
import struct
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True

HERE = Path(__file__).resolve().parent
NATIVE = HERE.parent
PATCH = NATIVE / "patches" / "nxrecomp-bounded-discovery.diff"
APPLIER = NATIVE.parents[1] / "xc2ns2" / "native" / "apply_upstream_patch.py"
PATCHER = NATIVE / "patch_nxrecomp.py"

BASE = 0x7100000000
TEXT_OFF = 0x100
TEXT_SIZE = 0x3000
GAP_START = 0x2000
GAP_STEP = 0x10

checks = 0


def ok(name: str) -> None:
    global checks
    checks += 1
    print("ok: %s" % name)


def fail(name: str, detail: str = "") -> None:
    print("FAIL %s\n%s" % (name, detail), file=sys.stderr)
    raise SystemExit(1)


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def load_patcher():
    spec = importlib.util.spec_from_file_location("xcx_patch_nxrecomp", PATCHER)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


def find_package(install: Path) -> Path:
    for candidate in (
        install / "app" / "tools" / "python" / "Lib" / "site-packages" / "nxrecomp",
        install / "app" / "third_party" / "nxrecomp" / "recomp" / "nxrecomp",
    ):
        if (candidate / "program.py").is_file():
            return candidate
    raise SystemExit(
        "no installed nxrecomp package under %s; set XCX_INSTALL to an XBX install" % install
    )


def copy_package(source: Path, destination: Path) -> Path:
    shutil.copytree(
        source,
        destination,
        ignore=shutil.ignore_patterns("__pycache__", "*.pyc"),
    )
    return destination


def apply_patch(package: Path, patcher) -> str:
    """Bring the copy to the pinned corrected state, accepting a base or corrected source.

    The installed package may be the pristine v0.4.0 base or the shared managed-payload base
    (which already carries the XC3 corrections). Each pinned base has its own diff and result;
    return the result hash the copy ended at.
    """
    source_file = package / "program.py"
    source_bytes = source_file.read_bytes()
    text = source_bytes.decode("utf-8")
    current = hashlib.sha256(source_bytes).hexdigest()
    for correction in patcher.CORRECTIONS:
        if current == correction[5]:
            return correction[5]
        if current != correction[4]:
            continue
        out = patcher.patched_text(text, patcher.read_patch(correction))
        encoded = out.encode("utf-8")
        if hashlib.sha256(encoded).hexdigest() != correction[5]:
            fail("the maintained patch produces the pinned result for %s" % correction[0])
        source_file.write_bytes(encoded)
        return correction[5]
    fail("the copied lifter is the pinned source or result", current)
    return ""


def make_image(package_name: str):
    """The synthetic module: one exact function and a gap of branch-chained entries."""
    image_module = __import__(package_name + ".image", fromlist=["Image"])
    Image = image_module.Image
    mem = bytearray(TEXT_OFF + TEXT_SIZE)
    struct.pack_into("<I", mem, 0, 0)          # word 0 is not a branch: the module header is data
    struct.pack_into("<I", mem, 4, 0x100000)   # MOD0 offset far beyond .text: the gap scan finds no run
    words = [0xD503201F] * (TEXT_SIZE // 4)    # nop

    def put_bl(at: int, to: int) -> None:
        words[(at - TEXT_OFF) // 4] = 0x94000000 | (((to - at) // 4) & 0x3FFFFFF)

    def put_ret(at: int) -> None:
        words[(at - TEXT_OFF) // 4] = 0xD65F03C0

    put_bl(0x1000, GAP_START)
    put_ret(0x1004)
    for address in range(GAP_START, TEXT_OFF + TEXT_SIZE, GAP_STEP):
        if address + GAP_STEP < TEXT_OFF + TEXT_SIZE:
            put_bl(address, address + GAP_STEP)
        else:
            put_ret(address)
        put_ret(address + 4)
    mem[TEXT_OFF:] = struct.pack("<%dI" % len(words), *words)

    image = Image("main", BASE, bytes(mem), (TEXT_OFF, TEXT_SIZE))
    image.mod0 = 1
    image.nsym = 0
    image.dt = {}
    rows = [{"start": 0x1000, "end": 0x1008, "src": "E", "end_from": "exact", "names": []}]
    return image, rows


def lift(package_name: str, outdir: Path, fresh: bool = True) -> dict:
    program = __import__(package_name + ".program", fromlist=["lift_module"])
    funcs = __import__(package_name + ".funcs", fromlist=["analyse"])
    config = __import__(package_name + ".config", fromlist=["GameConfig"])
    image, rows = make_image(package_name)

    program.open_image = lambda spec: image
    config.load_game = lambda name: config.GameConfig()
    funcs.analyse = lambda img: (rows, {})
    program.ehmod.all_fdes = lambda img: ([], {})

    spec = {
        "kind": "nso",
        "path": "synthetic",
        "base": BASE,
        "name": "main",
        "game": "xcxns2",
        "patches": None,
        "sites": None,
        "census": None,
        "counters": None,
        "fps_sites": None,
        "index": None,
    }
    if fresh and outdir.is_dir():
        shutil.rmtree(outdir)
    return program.lift_module(spec, str(outdir), jobs=1, bucket=0x40000, log=lambda message: None)


def tree_manifest(root: Path) -> dict:
    return {
        path.name: (sha256_file(path), path.stat().st_mtime_ns)
        for path in sorted(root.iterdir())
        if path.is_file()
    }


def check_symbols(root: Path) -> int:
    header = (root / "funcs.h").read_text(encoding="utf-8")
    declared = set()
    for line in header.splitlines():
        if line.startswith("void f_"):
            declared.add(line.split("(", 1)[0].split()[-1])
    defined = set()
    for path in root.glob("c_*.cpp"):
        for line in path.read_text(encoding="utf-8").splitlines():
            if line.startswith("void f_") or line.startswith("NX_OPTNONE void f_"):
                defined.add(line.split("(", 1)[0].split()[-1])
    missing = declared - defined
    if missing:
        fail("every declared function has a definition", ", ".join(sorted(missing)[:5]))
    table = (root / "module_main.cpp").read_text(encoding="utf-8")
    entries = sum(1 for line in table.splitlines() if line.strip().startswith("{ 0x"))
    if entries != len(declared):
        fail("the module table lists every function", "%d entries, %d declared" % (entries, len(declared)))
    return len(declared)


def main() -> int:
    install = Path(os.environ.get("XCX_INSTALL", ""))
    if not str(install) or not install.is_dir():
        print(
            "XCX_INSTALL is not set; point it at an XBX install with the installed lifter",
            file=sys.stderr,
        )
        return 2
    if not PATCH.is_file() or not APPLIER.is_file() or not PATCHER.is_file():
        print("the maintained patch, applier or patcher is missing", file=sys.stderr)
        return 2

    patcher = load_patcher()
    source = find_package(install)
    tmp = Path(tempfile.mkdtemp(prefix="xcx-bounded-discovery.", dir=os.environ.get("TMPDIR")))
    try:
        patched_root = tmp / "patched"
        original_root = tmp / "original"
        patched_root.mkdir()
        original_root.mkdir()
        copy_package(source, patched_root / "nxrecomp")
        copy_package(source, original_root / "nxrecomp_orig")
        result_hash = apply_patch(patched_root / "nxrecomp", patcher)
        if sha256_file(patched_root / "nxrecomp" / "program.py") != result_hash:
            fail("the patched copy carries the pinned result")

        sys.path.insert(0, str(patched_root))
        sys.path.insert(0, str(original_root))
        patched = lift("nxrecomp", tmp / "out-patched")
        original = lift("nxrecomp_orig", tmp / "out-original")

        unique = 2 + (TEXT_OFF + TEXT_SIZE - GAP_START) // 4
        if patched["instructions"] > unique * 2:
            fail(
                "the corrected lift emits each instruction once",
                "%d instructions for %d unique" % (patched["instructions"], unique),
            )
        if original["instructions"] < patched["instructions"] * 20:
            fail(
                "the uncorrected lift reproduces the duplication",
                "%d vs %d" % (original["instructions"], patched["instructions"]),
            )
        ok(
            "corrected %d instructions, uncorrected %d (unique %d)"
            % (patched["instructions"], original["instructions"], unique)
        )

        patched_bytes = sum(p.stat().st_size for p in (tmp / "out-patched").iterdir() if p.is_file())
        original_bytes = sum(p.stat().st_size for p in (tmp / "out-original").iterdir() if p.is_file())
        if patched_bytes >= 200 * 1024:
            fail("the corrected partition is bounded", "%d bytes" % patched_bytes)
        if original_bytes < patched_bytes * 10:
            fail("the uncorrected partition is unbounded", "%d bytes" % original_bytes)
        ok("corrected output %d bytes, uncorrected %d bytes" % (patched_bytes, original_bytes))

        declared = check_symbols(tmp / "out-patched")
        ok("all %d declared functions are defined and listed" % declared)

        first = tree_manifest(tmp / "out-patched")
        again = lift("nxrecomp", tmp / "out-patched", fresh=False)
        second = tree_manifest(tmp / "out-patched")
        if first != second:
            fail("an unchanged second lift does not rewrite its files")
        if again["instructions"] != patched["instructions"]:
            fail("the second lift is deterministic", "%d vs %d" % (again["instructions"], patched["instructions"]))
        ok("the partition is deterministic and reused unchanged files")

        # A second run into a fresh directory must be byte-identical.
        third = lift("nxrecomp", tmp / "out-patched-2")
        fresh = tree_manifest(tmp / "out-patched-2")
        if {name: digest for name, (digest, _) in first.items()} != {
            name: digest for name, (digest, _) in fresh.items()
        }:
            fail("the same inputs produce the same files")
        if third["instructions"] != patched["instructions"]:
            fail("a fresh lift has the same instruction count")
        ok("a fresh lift is byte-identical to the reused one")

        print("\nbounded discovery test: %d checks passed" % checks)
        return 0
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
