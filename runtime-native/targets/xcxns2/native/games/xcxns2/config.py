# SPDX-License-Identifier: GPL-3.0-or-later
"""Xenoblade X Definitive Edition - Switch 2 Edition, as a `nxrecomp` game config.

This file is game data for the installed lifter. It uses only the `GameConfig` / `ModuleSpec`
interface the pinned payload exposes, so the same `lift_module` call that lifts the other titles
lifts this one.

Verified facts and their source
-------------------------------
* The Switch 2 program is 0400453019AA8001 (display version 2.0.0); the base application title is
  0100453019AA8000. The Switch 1 update 0100453019AA8800 belongs to a different release.
* The Switch 2 program's module Build IDs, read from each NSO0 header at 0x40: main
  `CECD404955035A51747C746CFA652E10D3EBBBB2`, sdk
  `DFB937C3D3E764F8393C5CE38DD276BF49B6BFE8`, subsdk0
  `03D74164C82E09504DCC218AE4493F62292EA21D` and rtld
  `E8D03A20F69A04DE1AA5EE3AF3DF0FCE64FBBF15`. The main id also names the ExeFS IPS of the
  Switch 2 UNBURGER release. The Switch 1 base set has different Build IDs and is never mixed in.
* The ExeFS is four NSO0 modules: `main`, `sdk`, `subsdk0` and `rtld`. There is no subsdk1..3.
  The loader order is rtld, main, subsdk0, sdk; the module index (the top bits of an import id)
  follows this file's `modules` order.
* `main` is mapped at the console loader's 0x7100000000. `sdk`, `subsdk0` and `rtld` use the
  0x7500000000 / 0x7600000000 / 0x7700000000 positions the reference boot uses. A base matters
  only for cross-module call targets; lifting itself is base-relative inside one module.
* `rtld` offset 0 is the process entry the console loader calls. Offset 0x16b0 is the helper at
  the point the XC2 image has its PLT0 helper; it sets a flag and returns, and the reference run
  never reached it.

No address from another title's `main` is declared here. The SDK-level sites that the reference
boot needs are listed in the target's `sites/` directory, where the lifter reads them.
"""

import os
import sys

sys.path.insert(
    0, os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
)
from nxrecomp.config import GameConfig, ModuleSpec  # noqa: E402


class Config(GameConfig):
    name = "xcxns2"
    title_id = "0400453019AA8001"
    version = "NS2 Edition 2.0.0"
    build_id = "CECD404955035A51747C746CFA652E10D3EBBBB2"
    # The verified Switch 2 program set. The lifter still reads each module's own NSO0 header;
    # these values are the contract a coherent dump must satisfy.
    build_ids = {
        "main": "CECD404955035A51747C746CFA652E10D3EBBBB2",
        "sdk": "DFB937C3D3E764F8393C5CE38DD276BF49B6BFE8",
        "subsdk0": "03D74164C82E09504DCC218AE4493F62292EA21D",
        "rtld": "E8D03A20F69A04DE1AA5EE3AF3DF0FCE64FBBF15",
    }
    # Load order, so the module index stays stable and matches `targets/xcxns2/target.json`.
    modules = [
        ModuleSpec("main", 0x7100000000, "main"),
        ModuleSpec("sdk", 0x7500000000, "sdk"),
        ModuleSpec("subsdk0", 0x7600000000, "subsdk0"),
        ModuleSpec("rtld", 0x7700000000, "rtld"),
    ]
    overrides = {}
    # rtld 0x0: process entry. rtld 0x16b0: the flag-setting helper reached by the same path the
    # XC2 image uses for its 0x1470 helper.
    extra_entries = {"rtld": [0x0, 0x16B0]}
    patches = None
