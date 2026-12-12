# SPDX-License-Identifier: GPL-3.0-or-later
"""Xenoblade 3 - Nintendo Switch 2 Edition, as a `nxrecomp` game config.

This is game **data**, not lifter code: it uses only the `GameConfig` / `ModuleSpec` API that the
current upstream `nxrecomp` (v0.4.0) exposes, so the same lifter that lifts Xenoblade 2 lifts
Xenoblade 3.

Facts and where they come from
------------------------------
* program id `040074F013262001` (recompiler) / `010074F013262000` (base): the XC3 Switch 2 adapter
  and the NUP title tree.
* `main` Build ID `D93B70BCB9347C11C815F29B6F18BDA0C4ACBEF1`: published 40-hex prefix; the
  installed NSO0 header carries it in `0x40..0x60` followed by zeros. Verified locally against
  `nup_dump/exefs/main`, never padded by the launcher.
* module bases: `main` is the console loader's `0x7100000000`. `sdk`/`subsdk0..3`/`rtld` are
  byte-identical to Xenoblade 2 NS2 3.0.1 (same Build IDs), so they reuse the XC2 retail bases.
  Lifting is base-relative within a module, so a wrong secondary base changes cross-module call
  targets, not a module's own code. The target descriptor records the secondary bases as
  unconfirmed without an XC3 boot trace.
* the sixteen `sdk` `extra_entries`: NEON libjpeg-turbo colour/upsampling routines that
  `nn::image::JpegDecoder` calls through the pointer table at `sdk+0xe74ef8`. They carry no
  symbol, no FDE and no branch into them, so discovery cannot see them at all. This is the
  XB3-specific *data*: the addresses. It is expressed through the API upstream already provides
  (`GameConfig.extra_entries`).

  The addresses alone are not sufficient on v0.3.6: `program.py::Env.compute_starts` hard-codes a
  four-byte extent for every extra entry, so each of these sixteen lifted to one instruction plus
  `guest_trap("fell off the end of a function")`. The *extent rule* is lifter behaviour, not game
  data, so it is carried by the maintained correction
  `patches/nxrecomp-extra-entry-extent.diff` (applied to the installed payload by
  `patch_nxrecomp.py`), not by this config.

  The correction exempts `rtld` because Xenoblade 2 declares the same two `rtld` entries and its
  existing artifacts must not change. Of those two, `0x0` is an already-analysed one-word row and
  is untouched by the rule anyway; `0x1470` is a 27-instruction PLT0 resolver that the guard
  leaves truncated, because `sites-rtld.txt` declares `entryhook 7700001470` and the host hook
  returns before the body executes.
"""

import os
import sys

sys.path.insert(
    0, os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
)
from nxrecomp.config import GameConfig, ModuleSpec  # noqa: E402


class Config(GameConfig):
    name = "xc3ns2"
    title_id = "040074F013262001"
    version = "NS2 Edition 3.0.0"
    build_id = "D93B70BCB9347C11C815F29B6F18BDA0C4ACBEF1"
    build_ids = {
        "main": "D93B70BCB9347C11C815F29B6F18BDA0C4ACBEF1",
        "sdk": "41D4DE4A3B78214AD20C896960DF0E5EA0ED595F",
        "subsdk0": "593524E167FECD3C7A42A184C9DA3963B207F7C4",
        "subsdk1": "E07DB55579B1943E3CD867967ED9A05A309BF2CD",
        "subsdk2": "9A28F421C8E4E9FDA325FDCD963C93F9AA05E12B",
        "subsdk3": "07E685D1C23A77A389FD205288AE904C34E059A0",
        "rtld": "D7A368B573CE3DEF3C8EF1ADEBE16D91DC45608F",
    }
    # Load order, so the module index stays stable and matches `targets/xc3ns2/target.json`.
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
    # rtld 0x0: process entry. rtld 0x1470: PLT0 lazy-resolution stub reached by `br` from the
    # PLT entries (a mid-function root in the FDE map). The sdk list is the libjpeg-turbo NEON
    # table above.
    extra_entries = {
        "rtld": [0x0, 0x1470],
        "sdk": [
            0x5BF50,
            0x5C1B8,
            0x5C420,
            0x5C688,
            0x5C8F0,
            0x5CB58,
            0x5D034,
            0x5D354,
            0x5D674,
            0x5D938,
            0x5DBFC,
            0x5DEC0,
            0x5E184,
            0x5E448,
            0x5E70C,
            0x5EA88,
        ],
    }
    patches = None
