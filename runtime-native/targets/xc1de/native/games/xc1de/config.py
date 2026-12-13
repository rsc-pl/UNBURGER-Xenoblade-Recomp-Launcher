# SPDX-License-Identifier: GPL-3.0-or-later
"""Xenoblade 1 Definitive Edition - Switch 2 Edition, as a `nxrecomp` game config.

This file is game data for the installed lifter. It uses only the `GameConfig` / `ModuleSpec`
interface that the pinned payload already exposes, so the same `lift_module` call that lifts the
other titles lifts this one.

Verified facts and their source
-------------------------------
* The Switch 2 program is 0400FF500E34A001 (display version 2.0.0); the full game RomFS belongs to
  program index 0, title 0400FF500E34A000, and the game reads it through
  `OpenDataStorageWithProgramIndex(0)`.
* `main` Build ID `BB7B2F62784F5FAA1282AA5F5C61EF168763DCD7`, read from the installed NSO0 header
  at 0x40. The lifter is only ever pointed at the player's own extracted ExeFS.
* `sdk`, `subsdk0`, `subsdk1`, `subsdk2`, `subsdk3` and `rtld` carry the same Build IDs as the
  XC2 3.0.1 modules. They are therefore the same images, and they use the module bases the other
  Xenoblade targets use. A base is needed only for cross-module call targets; lifting itself is
  base-relative inside one module.
* `rtld` offset 0 is the process entry the console loader calls. `rtld` offset 0x1470 is the PLT0
  lazy-resolution stub reached by a `br` from the PLT entries; the FDE map sees it as
  mid-function, but the guest calls it as an entry, so it is rooted explicitly.
"""

import os
import sys

sys.path.insert(
    0, os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
)
from nxrecomp.config import GameConfig, ModuleSpec  # noqa: E402


class Config(GameConfig):
    name = "xc1de"
    title_id = "0400FF500E34A001"
    version = "NS2 Edition 2.0.0"
    build_id = "BB7B2F62784F5FAA1282AA5F5C61EF168763DCD7"
    build_ids = {
        "main": "BB7B2F62784F5FAA1282AA5F5C61EF168763DCD7",
        "sdk": "41D4DE4A3B78214AD20C896960DF0E5EA0ED595F",
        "subsdk0": "593524E167FECD3C7A42A184C9DA3963B207F7C4",
        "subsdk1": "E07DB55579B1943E3CD867967ED9A05A309BF2CD",
        "subsdk2": "9A28F421C8E4E9FDA325FDCD963C93F9AA05E12B",
        "subsdk3": "07E685D1C23A77A389FD205288AE904C34E059A0",
        "rtld": "D7A368B573CE3DEF3C8EF1ADEBE16D91DC45608F",
    }
    # Load order. The module index is the top 12 bits of an import id, so it must stay stable and
    # match `targets/xc1de/target.json`.
    modules = [
        ModuleSpec("main", 0x7100000000, "main"),
        ModuleSpec("sdk", 0x7500000000, "sdk"),
        ModuleSpec("subsdk0", 0x7600000000, "subsdk0"),
        ModuleSpec("rtld", 0x7700000000, "rtld"),
        ModuleSpec("subsdk1", 0x7640000000, "subsdk1"),
        ModuleSpec("subsdk2", 0x7680000000, "subsdk2"),
        ModuleSpec("subsdk3", 0x76C0000000, "subsdk3"),
    ]
    overrides = {}
    # rtld 0x0: process entry. rtld 0x1470: PLT0 stub called as an entry from the PLT.
    extra_entries = {"rtld": [0x0, 0x1470]}
    patches = None
