#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Hermetic test for the Xenoblade X lift driver's planning logic.

It exercises the module set, the fingerprint and the site/config discovery against temporary
fixtures. No nxrecomp package is imported and no module is lifted; the test proves the rules that
decide *whether* a lift is reused, not the translation itself.
"""
from __future__ import annotations

import importlib.util
import json
import os
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
NATIVE = HERE.parent
TARGET = NATIVE.parent
DRIVER = NATIVE / "lift_native.py"

checks = 0


def ok(name: str) -> None:
    global checks
    checks += 1
    print("ok: %s" % name)


def fail(name: str, detail: str = "") -> None:
    print("FAIL %s\n%s" % (name, detail), file=sys.stderr)
    raise SystemExit(1)


def load_driver():
    spec = importlib.util.spec_from_file_location("xcx_lift_native", DRIVER)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


def main() -> int:
    driver = load_driver()
    target = json.loads((TARGET / "target.json").read_text(encoding="utf-8"))

    # ---- the module contract ----------------------------------------------------------------
    if driver.MODULES != ("main", "sdk", "subsdk0", "rtld"):
        fail("driver module set", repr(driver.MODULES))
    if [item["name"] for item in target["modules"]] != list(driver.MODULES):
        fail("driver and target.json agree on the module set")
    if list(driver.MODULES) != target["module_index_order"]:
        fail("driver module order is the module index order")
    if driver.BUCKET != 0x40000:
        fail("lift bucket", hex(driver.BUCKET))
    if driver.GAME != target["id"]:
        fail("lift game name", driver.GAME)
    want_bases = {item["name"]: int(item["base"], 16) for item in target["modules"]}
    if driver.BASES != want_bases:
        fail("driver bases", repr(driver.BASES))
    ok("module set, order, bucket and bases match target.json")

    # The partition rule is part of the lift reuse identity: another bucket or discovery rule must
    # not adopt files produced by this one.
    partition = driver.partition_fingerprint(driver.BUCKET, "next-known-entry")
    if partition != driver.partition_fingerprint(driver.BUCKET, "next-known-entry"):
        fail("the partition fingerprint is stable")
    if partition == driver.partition_fingerprint(0x20000, "next-known-entry"):
        fail("a different bucket changes the partition fingerprint")
    if partition == driver.partition_fingerprint(driver.BUCKET, "other"):
        fail("a different discovery rule changes the partition fingerprint")
    ok("the partition rule joins the lift reuse identity")

    with tempfile.TemporaryDirectory(prefix="xcx-lift-plan.") as tmp:
        root = Path(tmp)

        # ---- fast fingerprint ---------------------------------------------------------------
        small = root / "small.bin"
        small.write_bytes(b"abc")
        if driver.file_fingerprint_fast(small) != "3:" + __import__("hashlib").sha256(b"abc").hexdigest():
            fail("small file fingerprint is size:whole-sha")
        ok("small module fingerprints use size and whole SHA-256")

        large = root / "large.bin"
        large.write_bytes(b"\x00" * (300 * 1024))
        base = driver.file_fingerprint_fast(large)
        if not base.startswith("307200:"):
            fail("large file fingerprint records the size", base)
        if driver.file_fingerprint_fast(large) != base:
            fail("large file fingerprint is stable")
        with large.open("r+b") as handle:      # a middle byte is outside the sampled ends
            handle.seek(150 * 1024)
            handle.write(b"\xff")
        if driver.file_fingerprint_fast(large) != base:
            fail("large file fingerprint samples first and last 64 KiB only")
        with large.open("r+b") as handle:
            handle.seek(0)
            handle.write(b"\xfe")
        if driver.file_fingerprint_fast(large) == base:
            fail("large file fingerprint sees a change in the sampled head")
        ok("large module fingerprints sample the ends and change on head edits")

        # ---- site/config discovery ----------------------------------------------------------
        app = root / "install" / "app"
        (app / "xcx" / "sites").mkdir(parents=True)
        (app / "xcx" / "sites" / "sites-main.txt").write_text("# empty\n", encoding="utf-8")
        if driver.find_sites(app) != app / "xcx" / "sites":
            fail("find_sites prefers app/xcx/sites")
        ok("find_sites resolves app/xcx/sites")

        package = app / "tools" / "python" / "Lib" / "site-packages" / "nxrecomp"
        package.mkdir(parents=True)
        (package / "program.py").write_text("# fixture\n", encoding="utf-8")
        if driver.find_package(app) != package:
            fail("find_package resolves the installed payload")
        ok("find_package resolves the installed nxrecomp package")

        empty = root / "no-payload" / "app"
        empty.mkdir(parents=True)
        try:
            driver.find_sites(empty)
        except SystemExit:
            pass
        else:
            fail("find_sites refuses an app tree without sites-main.txt")
        try:
            driver.find_package(empty)
        except SystemExit:
            pass
        else:
            fail("find_package refuses an app tree without nxrecomp")
        ok("missing payload inputs are reported, never guessed")

        # ---- per-module lift input ----------------------------------------------------------
        exefs = root / "exefs"
        sites = root / "sites"
        exefs.mkdir()
        sites.mkdir()
        (exefs / "main").write_bytes(b"\x01" * 4096)
        (sites / "sites-main.txt").write_text("# empty\n", encoding="utf-8")
        first = driver.lifted_inputs(exefs, sites, "main")
        if driver.lifted_inputs(exefs, sites, "main") != first:
            fail("lift input is stable across calls")
        (sites / "sites-main.txt").write_text("entryhook 7100000100\n", encoding="utf-8")
        if driver.lifted_inputs(exefs, sites, "main") == first:
            fail("a site edit changes the lift input")
        (sites / "sites-main.txt").write_text("# empty\n", encoding="utf-8")
        if driver.lifted_inputs(exefs, sites, "main") != first:
            fail("restoring the site restores the lift input")
        (exefs / "main").write_bytes(b"\x02" * 4096)
        if driver.lifted_inputs(exefs, sites, "main") == first:
            fail("an ExeFS edit changes the lift input")
        ok("lift reuse input covers the ExeFS bytes and the site list")

        # ---- completed lift detection -------------------------------------------------------
        lift = root / "lift"
        (lift / "main").mkdir(parents=True)
        if driver.done(lift, "main"):
            fail("an empty module directory is not a completed lift")
        (lift / "main" / "module_main.cpp").write_text("// fixture\n", encoding="utf-8")
        if not driver.done(lift, "main"):
            fail("module_main.cpp marks a completed lift")
        ok("completed lift detection requires the module translation unit")

    # ---- the driver is compilable -----------------------------------------------------------
    source = DRIVER.read_text(encoding="utf-8")
    compile(source, str(DRIVER), "exec")
    if "PYTHONDONTWRITEBYTECODE" not in source and "dont_write_bytecode" not in source:
        fail("driver prevents bytecode next to the target sources")
    ok("driver compiles and disables bytecode writes")

    print("\nlift plan test: %d checks passed" % checks)
    return 0


if __name__ == "__main__":
    sys.exit(main())
