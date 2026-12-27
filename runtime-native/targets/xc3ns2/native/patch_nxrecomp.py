#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Apply the maintained XB3 lifter corrections to the installed `nxrecomp` package.

The corrections, ported from the older XC3 port's own lifter rules into v0.3.6 rather than
replacing it:

1. `extra_entries` extents (`program.py`). v0.3.6 gives every `GameConfig.extra_entries` address a
   hard-coded 4-byte extent (`Env.compute_starts`: `self.ends[a] = self.base + off + 4`). For a
   module-qualified entry that discovery cannot see - no FDE, no symbol, no `bl`/relocation/`b`
   into it - that leaves the callee at one instruction followed by
   `guest_trap("fell off the end of a function")`. The sixteen libjpeg-turbo NEON routines that
   `nn::image::JpegDecoder` reaches through the pointer table at `sdk+0xe74ef8` are exactly that
   shape. `patches/nxrecomp-extra-entry-extent.diff` widens such an entry to the next entry, or to
   the end of the analysed function that contains it, and leaves `rtld` alone (its two entries are
   the one-word process entry and the PLT0 stub). That is the reference lifter's own rule
   (`program.py:201-220` of the older XC3 port). This file's cut of the process, titled
   `nxrecomp-extra-entry-extent`, was the first correction.

2. `br` dispatch that is a return (`program.py`, chained after 1). A function with an unresolved
   `br xN` ends in a `L_dispatch` switch over its own instructions, with `default: call_indirect`.
   A routine that returns through a register other than x30 (after restoring x30 itself) makes
   that `br` target the caller's return address, which is not a function entry; the default then
   calls into the middle of the caller from its prologue instead of returning. Both reference
   lineages capture `lr0 = c->x[30]` at entry and emit `default: if (jt == lr0) return; ...`
   (`program.py:334/359` of the source-tar v0.3.6, `:347/372` of the older XC3 port).
   `patches/nxrecomp-br-dispatch-lr.diff` restores that rule; every other dispatch target is
   byte-identical.

3. `ret` that is an intra-function branch (`lift/a64.py`). `ret` is `br x30`, and v0.3.6 always
   translates it to a lifted-function `return;`. Nintendo's own IPS32 patch cave uses `adr x30, L`
   to call a helper and resume at `L` inside the same function; the helper ends in `ret`. Lifting
   that `ret` as a return makes the cave skip its own epilogue and its caller's epilogue both, so
   the guest stack leaks 0x340 bytes per call and the first frame slot read afterwards is the
   wrong one. `patches/nxrecomp-intra-function-ret.diff` emits
   `switch (c->x[30]) { case L: goto L; ... default: return; }` when the function itself loads x30
   with an in-function address, and leaves every other `ret` byte-identical.

4. `dp1 opcode2` (`lift/a64.py`, chained after the ret correction). The data-processing (1 source) branch decodes
   every `sf 1 0 11010110 opcode2 opcode Rn Rd` word as RBIT/REV16/REV32/REV/CLZ/CLS and ignores
   `opcode2`. ARMv8.3 puts the register forms of pointer authentication in that space
   (`opcode2 == 1`), so the retail `nnSdk` `pacib x30, sp` (`0xdac107fe`) lifts as `rev16_64(0)`
   and `autib x30, sp` (`0xdac117fe`) as `cls64(0)`, overwriting the destination register instead of
   leaving it alone. `patches/nxrecomp-dp1-opcode2-pac.diff` adds the guard the reference lifter
   has (`a64.py:543-544` of the older XC3 port): `opcode2 != 0` raises `Unimpl`, which hands the
   mnemonic to tier 2 instead of mis-decoding it. Unallocated `opcode2` forms therefore become
   "not translated" rather than silently wrong.

5. STLR ordering (`lift/a64.py`, chained after the dp1 correction). The package-dist lineage lifts `stlr` to
   `__atomic_store_n(..., __ATOMIC_RELEASE)`, while both reference lifter lineages use
   `__ATOMIC_SEQ_CST`: AArch64 orders an `stlr` before a later `ldar` (the RCsc property), and x86
   lets a later load pass a plain release store, so a store-then-check handshake reads stale
   values. This is the one place where the installed v0.3.6 payload diverges from both references
   on an instruction semantic (the source-tar and the older XC3 port both say `__ATOMIC_SEQ_CST`
   with a comment naming exactly this hazard). `patches/nxrecomp-stlr-seqcst.diff` restores it.

6. PAC register forms (`lift/tier2/misc.py`). The dp1 guard above only routes the words; the tier-2
   handlers make them the identity. The runtime does not model pointer authentication - the 1716
   hint forms and XPACI/STG already do nothing - so PAC* leaves the pointer plain and AUT* never
   fails, and the destination register keeps its value. `patches/nxrecomp-tier2-pac-register.diff`
   adds `i_pacia`..`i_autdzb`, `i_xpaci` and `i_xpacd` as `i_nop`; `i_pacga` already existed.

The reference snapshots are never edited here. This
target owns the corrections and applies them to the *installed* payload copy - the lifter the lift
actually runs with, and the only `nxrecomp` that `lift_inputs_hash` hashes - so the install
manifest cannot claim a lift that a different lifter produced.

The source hashes are pinned, and so is the chain: two corrections against the same file are
applied in order, each one pinned to the hash the previous one produced. `--check` applies the
whole chain to the pinned source and requires the installed file at the end of it; an install
made before a correction was added sits at a named intermediate result and is told to run
`--apply` (it is not a corrupt file). `--apply` accepts any state in the chain and finishes it. An upstream update that changes a file makes this
step fail instead of silently losing a correction or applying it to a file it was not written
against. The *patches* are pinned too, and that pin is checked on every run including an
already-patched one, so a rotated or hand-edited diff fails rather than passing because there is
nothing left to compare.

Only writes the installed `program.py`, `lift/a64.py` and `lift/tier2/misc.py` (atomically, and
only when the file still has a pinned hash in its chain) plus a small JSON marker beside the
package. No process is started.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
from pathlib import Path

# One entry per maintained correction: (title, package-relative source, patch file, patch sha256,
# upstream sha256, patched sha256). The order is the order they are applied; entries for the same
# file form a chain, and each chain entry's `upstream_sha256` is the previous entry's
# `patched_sha256`. All three hashes are always checked, in every state. Pinning the *patch* hash as
# well as the before/after hashes is what makes a rotated or hand-edited diff fail even on an
# install that already carries it: without it, --check on a patched package would have nothing left
# to compare and a rotted diff would pass.
CORRECTIONS = (
    (
        "nxrecomp-extra-entry-extent",
        "program.py",
        "nxrecomp-extra-entry-extent.diff",
        "b5055d7917c5a40e5fbbba36a76f15af56f5ac88e9da04530f89795ed4d77ea7",
        "6d4c0daecb07fb60af09fdb64c09bf56a65a6f6d29057fda7c6d56fa416e1663",  # v0.3.6, 821 lines
        "4880268d1aef5e9dad3b5af3b11e2122da04938a64e4f979331e6abb792b9edf",
    ),
    (
        "nxrecomp-br-dispatch-lr",
        "program.py",
        "nxrecomp-br-dispatch-lr.diff",
        "accab5d705d4e7752b7502946538973bc80f9aadcf297013f194f9e2dc5cda80",
        "4880268d1aef5e9dad3b5af3b11e2122da04938a64e4f979331e6abb792b9edf",  # after the extra-entry extents
        "86bdc6765b93a7f045a54ffdefd87fccae44309e74fc43b3db0ab2cca96883d8",
    ),
    (
        "nxrecomp-intra-function-ret",
        "lift/a64.py",
        "nxrecomp-intra-function-ret.diff",
        "72073f116d1d0edc8916a00de99a22fed4a6ea63e95e375d98de005f24b94e60",
        "b1521e918e6fb2f3cc60c00871914860df981c0c52a0a0a4120a6bf52a9faadd",  # v0.3.6
        "1547a3fc00d71b92b2af166e28233fe49cc26f893512bdfbfd722894c345a384",
    ),
    (
        "nxrecomp-dp1-opcode2-pac",
        "lift/a64.py",
        "nxrecomp-dp1-opcode2-pac.diff",
        "27be8beb2528a1c6b24a3725e9987cf18df21b160725810e284d19a72d481d28",
        "1547a3fc00d71b92b2af166e28233fe49cc26f893512bdfbfd722894c345a384",  # after the ret correction
        "9875715a66bd89d014f6dd359e22b49f8552c204369cdf3a9551e678ccc1aa31",
    ),
    (
        "nxrecomp-stlr-seqcst",
        "lift/a64.py",
        "nxrecomp-stlr-seqcst.diff",
        "31b4bb2e926aad83b0425d18f1d96570d92f42de265bc492f062265b25f20cc1",
        "9875715a66bd89d014f6dd359e22b49f8552c204369cdf3a9551e678ccc1aa31",  # after the dp1 opcode2 correction
        "8d54d5a5059a1e1076e6fe3150cfb1745fbc3e719ecef5020788299c7fd028f6",
    ),
    (
        "nxrecomp-tier2-pac-register",
        "lift/tier2/misc.py",
        "nxrecomp-tier2-pac-register.diff",
        "64fa29d294b5f9fef79e54b2ab406fe446df40fcbae2d9ef5a962c82f28664b5",
        "2e8af3f9ad13ec3f8ad84b7a8954a5e467ed65c4fc6b61e80d2787712ebe5f94",  # v0.3.6
        "a96efd35aae064bb95b1672e55abefd127b6a36aaaa1f54f6dae5d4bcdbed9dd",
    ),
)

HERE = Path(__file__).resolve().parent
MARKER = ".nxrecomp-patch.json"


def patch_path(name: str) -> Path:
    return HERE / "patches" / name


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def load_applier():
    """The generic byte-exact unified-diff applier the XC2 target already maintains.

    It is imported by path instead of duplicated: one applier, one set of refusal rules (no fuzz,
    no offsets, exact hunk counts).
    """
    import importlib.util

    path = HERE.parents[1] / "xc2ns2" / "native" / "apply_upstream_patch.py"
    if not path.is_file():
        sys.exit("patch_nxrecomp: shared applier is missing: %s" % path)
    spec = importlib.util.spec_from_file_location("nxrt_apply_upstream_patch", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def build_patched_text(source_text: str, patch_text: str, label: str) -> str:
    applier = load_applier()
    return applier.apply(source_text, patch_text, label)


def patch_text_for(correction) -> str:
    """Read one maintained patch and prove it still hashes to the pinned diff.

    This runs in every state, including "already applied": it is the only check that can catch a
    diff file that was rotated, reformatted or hand-edited after the correction landed, because the
    installed file's hash then matches `patched_sha` and there is nothing else left to compare.
    """
    title, rel, patch_name, patch_sha, upstream_sha, patched_sha = correction
    patch_file = patch_path(patch_name)
    if not patch_file.is_file():
        sys.exit("patch_nxrecomp: patch is missing: %s" % patch_file)
    patch_bytes = patch_file.read_bytes()
    got = sha256_bytes(patch_bytes)
    if got != patch_sha:
        sys.exit(
            "patch_nxrecomp: %s is not the maintained diff (expected %s, found %s); "
            "restore patches/%s instead of editing it in place" % (patch_name, patch_sha, got, patch_name)
        )
    return patch_bytes.decode("utf-8")


def file_chains():
    """Group `CORRECTIONS` into per-file chains, in application order.

    A file appears once; its entries are applied in the order they appear in `CORRECTIONS`, and the
    chain is only well formed if each entry's `upstream_sha256` is the previous entry's
    `patched_sha256`. That invariant is checked here rather than assumed, so a mis-ordered table is
    a startup error, not a silent double-apply.
    """
    order = []
    by_file = {}
    for correction in CORRECTIONS:
        rel = correction[1]
        if rel not in by_file:
            by_file[rel] = []
            order.append(rel)
        by_file[rel].append(correction)
    chains = []
    for rel in order:
        chain = by_file[rel]
        if chain[0][4] == chain[0][5]:
            sys.exit("patch_nxrecomp: %s: upstream and patched hash are equal" % chain[0][0])
        for previous, correction in zip(chain, chain[1:]):
            if correction[4] != previous[5]:
                sys.exit(
                    "patch_nxrecomp: %s: chain break, upstream %s is not %s's result %s"
                    % (correction[0], correction[4], previous[0], previous[5])
                )
        chains.append((rel, chain))
    return chains


def _report_at_chain_end(chain) -> None:
    """Say what the installed (final) file carries, without implying an intermediate hash is the
    installed bytes."""
    last = len(chain) - 1
    for index, correction in enumerate(chain):
        title, _, _, _, _, patched_sha = correction
        if index == last:
            print("patch_nxrecomp: %s already applied (%s)" % (title, patched_sha))
        else:
            print(
                "patch_nxrecomp: %s applied in chain, superseded by the next correction (%s)"
                % (title, patched_sha)
            )


def _check_chain(package: Path, rel: str, chain) -> int:
    """Verify one file: every patch is the maintained one, and the installed file is either the
    pinned source (the whole chain is then replayed and must reproduce every pinned result) or the
    end of the chain. An intermediate state is not a finished install."""
    patch_texts = [patch_text_for(correction) for correction in chain]

    source = package / rel
    if not source.is_file():
        sys.exit("patch_nxrecomp: %s is missing" % source)
    source_text = source.read_text(encoding="utf-8")
    got = sha256_bytes(source_text.encode("utf-8"))
    base = chain[0][4]
    final = chain[-1][5]
    if got == final:
        _report_at_chain_end(chain)
        return 0
    if got != base:
        states = [base] + [correction[5] for correction in chain]
        if got in states:
            # A real upgrade path, not a corrupt file: an install made before the last correction(s) was added is
            # exactly at one of these intermediate results. `--apply` finishes it, so say so instead of sending the
            # reader to rebase diffs that are already correct. (The current production payload is such a state: the
            # four corrections that predate `nxrecomp-br-dispatch-lr` / `nxrecomp-stlr-seqcst`.)
            done = states.index(got)
            last = chain[max(done - 1, 0)][0]
            sys.exit(
                "patch_nxrecomp: %s is at the pinned chain state after %s (%d of %d corrections); "
                "run --apply to finish (the installed file is not yet the maintained result)"
                % (source, last, done, len(chain))
            )
        sys.exit(
            "patch_nxrecomp: %s is not the pinned v0.3.6 source or a pinned chain state "
            "(expected %s or a later result, found %s); rebase the maintained patches"
            % (source, base, got)
        )
    text = source_text
    for correction, patch_text in zip(chain, patch_texts):
        title, _, patch_name, patch_sha, upstream_sha, patched_sha = correction
        if sha256_bytes(text.encode("utf-8")) != upstream_sha:
            sys.exit("patch_nxrecomp: %s: chain state does not match %s" % (title, upstream_sha))
        text = build_patched_text(text, patch_text, "nxrecomp/" + rel)
        out = sha256_bytes(text.encode("utf-8"))
        if out != patched_sha:
            sys.exit(
                "patch_nxrecomp: %s produced %s, expected %s; the diff is not the maintained one"
                % (patch_name, out, patched_sha)
            )
        print("patch_nxrecomp: check ok %s" % title)
        print("  source %s" % upstream_sha)
        print("  patch  %s" % patch_sha)
        print("  output %s" % patched_sha)
    if sha256_bytes(text.encode("utf-8")) != final:
        sys.exit("patch_nxrecomp: %s chain did not end at %s" % (rel, final))
    return 0


def _apply_chain(package: Path, rel: str, chain) -> None:
    """Apply the remaining corrections of one chain, accepting any pinned state as the start."""
    patch_texts = [patch_text_for(correction) for correction in chain]

    source = package / rel
    if not source.is_file():
        sys.exit("patch_nxrecomp: %s is missing" % source)
    text = source.read_text(encoding="utf-8")
    current = sha256_bytes(text.encode("utf-8"))
    states = [chain[0][4]] + [correction[5] for correction in chain]
    if current == states[-1]:
        _report_at_chain_end(chain)
        return
    try:
        index = states.index(current)
    except ValueError:
        sys.exit(
            "patch_nxrecomp: %s is not a pinned chain state (found %s); rebase the maintained "
            "patches instead of patching an unknown file" % (source, current)
        )
    for correction, patch_text in zip(chain[index:], patch_texts[index:]):
        title, _, patch_name, patch_sha, upstream_sha, patched_sha = correction
        if sha256_bytes(text.encode("utf-8")) != upstream_sha:
            sys.exit("patch_nxrecomp: %s: chain state does not match %s" % (title, upstream_sha))
        text = build_patched_text(text, patch_text, "nxrecomp/" + rel)
        out = sha256_bytes(text.encode("utf-8"))
        if out != patched_sha:
            sys.exit("patch_nxrecomp: unexpected result %s (expected %s)" % (out, patched_sha))
        print("patch_nxrecomp: applied %s" % patch_name)
        print("  package %s" % package)
        print("  source  %s" % upstream_sha)
        print("  patch   %s" % patch_sha)
        print("  output  %s" % patched_sha)
    temporary = source.with_name(source.name + ".nxrecomp-tmp")
    temporary.write_bytes(text.encode("utf-8"))
    os.replace(temporary, source)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--package",
        help="installed nxrecomp package directory (e.g. <install>/app/tools/python/"
        "Lib/site-packages/nxrecomp)",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="verify the pinned sources and that each patch chain reproduces its pinned result; no writes",
    )
    parser.add_argument(
        "--apply",
        action="store_true",
        help="apply the maintained corrections to the installed package in place (idempotent, atomic, pinned)",
    )
    args = parser.parse_args()

    if not args.check and not args.apply:
        parser.error("one of --check or --apply is required")
    if not args.package:
        parser.error("--package is required for both --check and --apply")
    package = Path(args.package)

    for rel, chain in file_chains():
        if args.check:
            rc = _check_chain(package, rel, chain)
            if rc:
                return rc
            continue
        _apply_chain(package, rel, chain)

    if args.apply:
        _write_marker(package)
    return 0


def _write_marker(package: Path) -> None:
    """Record which corrections the installed lifter carries.

    A `.json` file: `lift_inputs_hash` hashes `*.py` only, so the marker cannot perturb the
    tool hash it documents.
    """
    corrections = []
    for title, rel, patch_name, patch_sha, upstream_sha, patched_sha in CORRECTIONS:
        corrections.append(
            {
                "patch": title,
                "file": "nxrecomp/" + rel,
                "patch_sha256": patch_sha,
                "upstream_sha256": upstream_sha,
                "patched_sha256": patched_sha,
            }
        )
    payload = {"corrections": corrections}
    text = json.dumps(payload, indent=2, sort_keys=True) + "\n"
    marker = package / MARKER
    if marker.is_file() and marker.read_text(encoding="utf-8") == text:
        return
    marker.write_text(text, encoding="utf-8", newline="\n")


if __name__ == "__main__":
    sys.exit(main())
