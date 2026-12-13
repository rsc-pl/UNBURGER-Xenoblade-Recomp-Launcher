#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Consistency test for the Xenoblade X target facts.

The target states the same four-module contract in three places: `target.json` (the declarative
description the launcher reads), `games/xcxns2/config.py` (what the lifter loads) and the
`sites/*.txt` lists (the addresses the lifter turns into hooks). A mismatch between them produces
either an accepted dump that cannot lift, or a lift whose generated hook addresses point nowhere.

This test reads the files; it starts no process and executes no guest code.
"""
from __future__ import annotations

import ast
import json
import re
import sys
from pathlib import Path

NATIVE = Path(__file__).resolve().parent.parent
TARGET = NATIVE.parent
CONFIG = NATIVE / "games" / "xcxns2" / "config.py"
BOOT = NATIVE / "xcx_boot.cpp"
SITES = NATIVE / "sites"

MAIN_ID = "CECD404955035A51747C746CFA652E10D3EBBBB2"
OTHER_MAIN_IDS = {
    "8BEF68ED1EEBC24BF7278040E63B83F6E417E2E2",  # Xenoblade 2
    "D93B70BCB9347C11C815F29B6F18BDA0C4ACBEF1",  # Xenoblade 3
    "BB7B2F62784F5FAA1282AA5F5C61EF168763DCD7",  # Xenoblade 1 DE
    "EC4ED46BBC4A9EBBE7CE0AF7A4A8EBBC09E5724A",  # XBX Switch 1 base program
}

checks = 0


def ok(name: str) -> None:
    global checks
    checks += 1
    print("ok: %s" % name)


def fail(name: str, detail: str = "") -> None:
    print("FAIL %s\n%s" % (name, detail), file=sys.stderr)
    raise SystemExit(1)


def load_target() -> dict:
    with (TARGET / "target.json").open(encoding="utf-8") as handle:
        return json.load(handle)


def load_config() -> tuple[dict, set[int]]:
    """Return Config's scalar assignments and the decimal module bases."""
    tree = ast.parse(CONFIG.read_text(encoding="utf-8"), filename=str(CONFIG))
    config = next(
        (node for node in tree.body if isinstance(node, ast.ClassDef) and node.name == "Config"),
        None,
    )
    if config is None:
        fail("config.py defines class Config")
    values: dict = {}
    bases: set[int] = set()
    for node in config.body:
        if not isinstance(node, ast.Assign) or len(node.targets) != 1:
            continue
        target = node.targets[0]
        if not isinstance(target, ast.Name):
            continue
        if target.id in ("name", "title_id", "version", "build_id"):
            try:
                values[target.id] = ast.literal_eval(node.value)
            except ValueError:
                fail("config.py %s is a literal" % target.id)
        elif target.id == "modules":
            modules = []
            for call in node.value.elts:
                if not isinstance(call, ast.Call):
                    fail("config.py modules holds ModuleSpec calls")
                args = [ast.literal_eval(arg) for arg in call.args]
                modules.append(tuple(args))
                bases.add(args[1])
            values["modules"] = modules
        elif target.id == "extra_entries":
            values["extra_entries"] = ast.literal_eval(node.value)
    return values, bases


def site_addresses(path: Path) -> set[str]:
    addresses = set()
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.split("#", 1)[0].strip()
        if not line:
            continue
        parts = line.split()
        if parts[0] not in ("entryhook", "midhook", "inline"):
            fail("%s uses an unknown site kind %r" % (path.name, parts[0]))
        if len(parts) != 2 or not re.fullmatch(r"[0-9a-fA-F]{8,16}", parts[1]):
            fail("%s has a malformed site line %r" % (path.name, line))
        addresses.add(parts[1].lower())
    return addresses


def main() -> int:
    target = load_target()
    config, bases = load_config()

    # ---- identity ---------------------------------------------------------------------------
    if target.get("schema") != "nxrt.game_target/1":
        fail("target.json schema", repr(target.get("schema")))
    if target.get("id") != "xcxns2":
        fail("target id is xcxns2")
    ok("target schema and id")

    ids = {
        name: target.get(name)
        for name in ("base_title_id", "runtime_program_id", "recompiled_program_id")
    }
    for name, value in ids.items():
        if not isinstance(value, str) or not re.fullmatch(r"[0-9A-F]{16}", value):
            fail("target.json %s is 16 uppercase hex digits" % name, repr(value))
    if ids["base_title_id"] != "0100453019AA8000":
        fail("base title id", ids["base_title_id"])
    if ids["runtime_program_id"] != ids["base_title_id"]:
        fail("runtime program id is the base title id")
    if ids["recompiled_program_id"] != "0400453019AA8001":
        fail("recompiled program id", ids["recompiled_program_id"])
    ok("title and program ids")

    if target.get("user_version") != "NS2 Edition 2.0.0":
        fail("user version is the Switch 2 Edition 2.0.0", repr(target.get("user_version")))
    ok("Switch 2 Edition version")

    # ---- main Build ID ----------------------------------------------------------------------
    if target.get("main_build_id") != MAIN_ID:
        fail("main build id", repr(target.get("main_build_id")))
    if not re.fullmatch(r"[0-9A-F]{40}", MAIN_ID):
        fail("main build id is the published 40-hex prefix")
    for other in OTHER_MAIN_IDS:
        if other == MAIN_ID:
            fail("another title's main Build ID was transplanted")
    for name in ("base_title_id", "runtime_program_id", "recompiled_program_id"):
        if target[name] == "0100453019AA8800":
            fail("the Switch 1 update id is used as a Switch 2 identity", name)
    ok("main Build ID and no transplanted identity")

    # ---- four modules -----------------------------------------------------------------------
    modules = target.get("modules") or []
    names = [item.get("name") for item in modules]
    if names != ["main", "sdk", "subsdk0", "rtld"]:
        fail("target module list", repr(names))
    if target.get("release_module_count") != 4 or target.get("retail_module_count") != 4:
        fail("target declares four retail modules")
    if target.get("loader_order") != ["rtld", "main", "subsdk0", "sdk"]:
        fail("loader order", repr(target.get("loader_order")))
    if target.get("module_index_order") != ["main", "sdk", "subsdk0", "rtld"]:
        fail("module index order", repr(target.get("module_index_order")))
    exefs = target.get("exefs_layout") or {}
    if exefs.get("npdm_size") != 1860:
        fail("main.npdm size", repr(exefs.get("npdm_size")))
    if sorted(target["module_index_order"]) != sorted(names):
        fail("module index order covers every module exactly once")
    if sorted(target["loader_order"]) != sorted(names):
        fail("loader order covers every module exactly once")
    ok("four-module contract and both orders")

    expected_bases = {
        "main": 0x7100000000,
        "sdk": 0x7500000000,
        "subsdk0": 0x7600000000,
        "rtld": 0x7700000000,
    }
    expected_modules = {
        "main": (MAIN_ID, 18159082),
        "sdk": ("DFB937C3D3E764F8393C5CE38DD276BF49B6BFE8", 7325970),
        "subsdk0": ("03D74164C82E09504DCC218AE4493F62292EA21D", 748651),
        "rtld": ("E8D03A20F69A04DE1AA5EE3AF3DF0FCE64FBBF15", 10477),
    }
    for item in modules:
        base = int(item["base"], 16)
        if base != expected_bases[item["name"]]:
            fail("module base for %s" % item["name"], item["base"])
        build_id, size = expected_modules[item["name"]]
        if item.get("build_id") != build_id:
            fail("module build id for %s" % item["name"], repr(item.get("build_id")))
        if item.get("size") != size:
            fail("module size for %s" % item["name"], repr(item.get("size")))
    ok("module bases and verified Switch 2 module identities")

    # ---- config.py agrees -------------------------------------------------------------------
    if config.get("name") != "xcxns2":
        fail("config name", repr(config.get("name")))
    if config.get("title_id") != "0400453019AA8001":
        fail("config title id", repr(config.get("title_id")))
    if config.get("version") != "NS2 Edition 2.0.0":
        fail("config version", repr(config.get("version")))
    if config.get("build_id") != MAIN_ID:
        fail("config build id", repr(config.get("build_id")))
    ok("config.py identity")

    config_modules = config.get("modules") or []
    if [entry[0] for entry in config_modules] != names:
        fail("config module order", repr([entry[0] for entry in config_modules]))
    if bases != set(expected_bases.values()):
        fail("config module bases", repr(sorted(hex(base) for base in bases)))
    ok("config.py module list and bases")

    extra = config.get("extra_entries") or {}
    def as_int(value):
        return int(value, 16) if isinstance(value, str) else int(value)

    rtld_entries = {as_int(value) for value in extra.get("rtld", [])}
    wanted = {as_int(value) for value in target["entry_points"]["extra_entries"]["rtld"]}
    if rtld_entries != wanted:
        fail("config extra entries match target.json", repr(sorted(rtld_entries)))
    ok("extra entry points agree")

    # ---- sites agree ------------------------------------------------------------------------
    for name in ("main", "sdk", "rtld"):
        path = SITES / ("sites-%s.txt" % name)
        if not path.is_file():
            fail("sites-%s.txt exists" % name)
    main_sites = site_addresses(SITES / "sites-main.txt")
    if main_sites != {"7100340c2c", "7100340d44", "7100194a70"}:
        fail("sites-main.txt holds the verified character appearance entries",
             repr(sorted(main_sites)))
    if MAIN_ID not in (SITES / "sites-main.txt").read_text(encoding="utf-8"):
        fail("sites-main.txt records the verified main Build ID")
    header = (TARGET.parent.parent / "games" / "xcxns2" / "xcxns2_character.h").read_text(
        encoding="utf-8"
    )
    for constant in (
        "kCharacterBustScaleEntry",
        "kCharacterAppearanceApplyEntry",
        "kCharacterModelUpdateEntry",
    ):
        hook = re.search(constant + r"\s*=\s*0x([0-9a-fA-F]+)", header)
        if hook is None or hook.group(1).lower() not in main_sites:
            fail("the runtime hook address matches sites-main.txt", constant)
    ok("sites-main.txt holds the verified character appearance entries")

    sdk_sites = site_addresses(SITES / "sites-sdk.txt")
    rtld_sites = site_addresses(SITES / "sites-rtld.txt")
    if sdk_sites != {"7500150244", "750014e040"}:
        fail("sdk site addresses", repr(sorted(sdk_sites)))
    if rtld_sites != {"77000016b0"}:
        fail("rtld site addresses", repr(sorted(rtld_sites)))
    ok("site files hold the declared addresses")

    declared = {
        (entry["module"], entry["offset"].lower()): entry for entry in target.get("hook_sites", [])
    }
    for module, addresses in (("sdk", sdk_sites), ("rtld", rtld_sites)):
        base = expected_bases[module]
        for address in addresses:
            absolute = int(address, 16)
            offset = "0x%x" % (absolute - base)
            if (module, offset) not in declared:
                fail("%s offset %s is declared in target.json hook_sites" % (module, offset))
            item = declared[(module, offset)]
            if item.get("absolute", "").lower().removeprefix("0x") != address:
                fail("%s %s absolute address" % (module, offset), item.get("absolute", ""))
    ok("hook_sites match the site lists")

    for entry in target.get("hook_sites", []):
        base = expected_bases[entry["module"]]
        if int(entry["absolute"], 16) != base + int(entry["offset"], 16):
            fail("hook absolute = base + offset", entry["module"])
    ok("every hook absolute address is base + offset")

    # ---- the boot body agrees with the declared hooks --------------------------------------
    boot = BOOT.read_text(encoding="utf-8")
    for needle in (
        "extern const NxModule nxmod_main, nxmod_sdk, nxmod_subsdk0, nxmod_rtld;",
        '{"rtld", &nxmod_rtld',
        '{"main", &nxmod_main',
        '{"subsdk0", &nxmod_subsdk0',
        '{"sdk", &nxmod_sdk',
        '"0x0100453019AA8000"',
        "kSdkBase + 0x150244",
        "kSdkBase + 0xddfbd0",
        "kSdkBase + 0x14e040",
        "kSdkBase + 0x14de3c",
        "kRtldBase + 0x16b0",
        "kRtldBase + 0x3000",
    ):
        if needle not in boot:
            fail("boot body carries %r" % needle)
    ok("boot body maps the four modules and the declared hooks")

    for former in ("0x170030", "0xe75408", "0x16dcc0", "0x16daa0", "0x1470"):
        if former in boot:
            fail("another title's hook address remains in xcx_boot.cpp", former)
    if "0x69fb7c" in boot:
        fail("another title's nnMain address remains in xcx_boot.cpp")
    ok("boot body carries no other title's addresses")

    print("\ntarget metadata test: %d checks passed" % checks)
    return 0


if __name__ == "__main__":
    sys.exit(main())
