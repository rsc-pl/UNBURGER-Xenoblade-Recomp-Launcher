#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Hermetic test for the maintained nxrecomp lifter corrections
# (runtime-native/targets/xc3ns2/native/patch_nxrecomp.py).
#
# It copies the pinned v0.3.6 nxrecomp package bundled with the v0.4.0 engine payload into a /tmp
# fixture and drives the real scripts against the copy:
#
#   * --check on the untouched payload replays every patch and must reproduce its pinned output;
#   * --apply writes the exact chain results (per-file sha256);
#   * the STLR correction is present (seq_cst store, no release store) and the marker names it;
#   * the `br`-dispatch correction captures the caller's return address and returns on it;
#   * a second --check is idempotent ("already applied");
#   * the exact state of an install built before the last two corrections (the production payload:
#     program.py 4880268d, a64.py 9875715a) is named as an intermediate chain state, and --apply
#     finishes it to the chain end (the upgrade path, not a corrupt-file error);
#   * an unknown edit to an installed file is rejected as "not a pinned chain state";
#   * a rotated/hand-edited patch file is rejected by the patch-hash pin, even on an install that
#     already carries it.
#
# No game, Proton or install binary is executed; only the system python3 runs the copied
# scripts. Every process is bounded by `timeout` and the fixture is removed by the exit trap.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../../../../.." && pwd)"
SCRIPT="$HERE/../patch_nxrecomp.py"
APPLIER="$REPO/runtime-native/targets/xc2ns2/native/apply_upstream_patch.py"
PKG="${NXCOMP_PKG:-}"
[[ -f "$SCRIPT" ]] || { echo "missing script: $SCRIPT" >&2; exit 2; }
[[ -f "$APPLIER" ]] || { echo "missing applier: $APPLIER" >&2; exit 2; }
if [[ -z "$PKG" || ! -d "$PKG" ]]; then
  echo "skip: set NXCOMP_PKG to the installed nxrecomp package" >&2
  exit 0
fi

WORK="$(mktemp -d "${TMPDIR:-/tmp}/xc3-nxrecomp-patch.XXXXXX")"
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT

TESTS=0
ok() { printf 'ok: %s\n' "$1"; TESTS=$((TESTS + 1)); }
fail() { printf 'FAIL %s\n%s\n' "$1" "${2:-}" >&2; exit 1; }

# A private copy of the payload, and a private copy of the script tree so the patch file can be
# rotated without touching the repository.
cp -r "$PKG" "$WORK/nxrecomp"
NATIVE="$WORK/repo/runtime-native/targets/xc3ns2/native"
SHARED="$WORK/repo/runtime-native/targets/xc2ns2/native"
mkdir -p "$NATIVE/patches" "$SHARED"
cp "$SCRIPT" "$NATIVE/patch_nxrecomp.py"
cp "$REPO"/runtime-native/targets/xc3ns2/native/patches/*.diff "$NATIVE/patches/"
cp "$APPLIER" "$SHARED/apply_upstream_patch.py"

# The chain results of the pinned v0.3.6 base, per file. Kept in lockstep with CORRECTIONS.
FINAL_A64=8d54d5a5059a1e1076e6fe3150cfb1745fbc3e719ecef5020788299c7fd028f6
FINAL_PROGRAM=86bdc6765b93a7f045a54ffdefd87fccae44309e74fc43b3db0ab2cca96883d8
FINAL_MISC=a96efd35aae064bb95b1672e55abefd127b6a36aaaa1f54f6dae5d4bcdbed9dd
CORRECTIONS=6

run() { # <script> <args...> -> stdout+stderr in $RUN_OUT, exit status in $RUN_RC
  set +e
  RUN_OUT="$(timeout --signal=TERM --kill-after=5s 60s python3 "$@" 2>&1)"
  RUN_RC=$?
  set -e
}

# ---- 1. --check on the untouched payload: the whole chain must replay ----------------------
run "$NATIVE/patch_nxrecomp.py" --check --package "$WORK/nxrecomp"
[[ "$RUN_RC" == 0 ]] || fail "check on the pinned payload" "$RUN_OUT"
[[ "$RUN_OUT" == *"check ok nxrecomp-stlr-seqcst"* ]] || fail "chain names the STLR correction" "$RUN_OUT"
[[ "$RUN_OUT" == *"check ok nxrecomp-extra-entry-extent"* ]] || fail "chain names every correction" "$RUN_OUT"
ok "the maintained chain replays onto the pinned v0.3.6 payload"

# ---- 2. --apply writes the exact pinned chain results --------------------------------------
run "$NATIVE/patch_nxrecomp.py" --apply --package "$WORK/nxrecomp"
[[ "$RUN_RC" == 0 ]] || fail "apply" "$RUN_OUT"
[[ "$(sha256sum "$WORK/nxrecomp/lift/a64.py" | cut -d' ' -f1)" == "$FINAL_A64" ]] \
  || fail "a64.py end-of-chain hash" "$(sha256sum "$WORK/nxrecomp/lift/a64.py")"
[[ "$(sha256sum "$WORK/nxrecomp/program.py" | cut -d' ' -f1)" == "$FINAL_PROGRAM" ]] \
  || fail "program.py end-of-chain hash" "$(sha256sum "$WORK/nxrecomp/program.py")"
[[ "$(sha256sum "$WORK/nxrecomp/lift/tier2/misc.py" | cut -d' ' -f1)" == "$FINAL_MISC" ]] \
  || fail "misc.py end-of-chain hash" "$(sha256sum "$WORK/nxrecomp/lift/tier2/misc.py")"
ok "--apply produces the pinned a64.py / program.py / misc.py"

# ---- 3. STLR is a seq_cst store, and the marker records the correction ---------------------
# Two seq_cst uses: the DMB fence and the STLR store. Exactly one of them is a store.
[[ "$(grep -c '__ATOMIC_SEQ_CST);' "$WORK/nxrecomp/lift/a64.py")" == 2 ]] \
  || fail "the DMB fence and the STLR store are the two seq_cst uses"
[[ "$(grep -c '__atomic_store_n.*__ATOMIC_SEQ_CST);' "$WORK/nxrecomp/lift/a64.py")" == 1 ]] \
  || fail "exactly one seq_cst store in a64.py"
[[ "$(grep -c '__ATOMIC_RELEASE);' "$WORK/nxrecomp/lift/a64.py" || true)" == 0 ]] \
  || fail "no release store left in a64.py"
grep -q 'STLR is a seq_cst store (xchg)' "$WORK/nxrecomp/lift/a64.py" \
  || fail "the STLR correction's rationale comment is absent"
[[ "$(grep -c 'const uint64_t lr0 = c->x\[30\];' "$WORK/nxrecomp/program.py")" == 1 ]] \
  || fail "program.py does not capture the caller's return address at entry"
[[ "$(grep -c 'if (jt == lr0) return;' "$WORK/nxrecomp/program.py")" == 1 ]] \
  || fail "the br dispatch default does not treat the caller's return address as a return"

# Decode two STLR words and one LDAR word with the installed (patched) a64.py: the store must be
# seq_cst and the load acquire. This is the instruction-level effect, not just the text.
DECODED="$(timeout --signal=TERM --kill-after=5s 30s python3 - "$WORK/nxrecomp/lift/a64.py" <<'PY'
import importlib.util, sys
spec = importlib.util.spec_from_file_location("a64_patched", sys.argv[1])
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)
class Env:
    def word(self, pc): return 0
    def call(self, a): return "return;"
fn = m.Fn(0x1000, 0x1004, Env())
print(fn.lift(0x889FFD48, 0x1000))   # stlr w8, [x10]
print(fn.lift(0x089FFD48, 0x1000))   # stlrb w8, [x10]
print(fn.lift(0x88DFFD48, 0x1000))   # ldar w8, [x10]
PY
)"
[[ "$(printf '%s\n' "$DECODED" | grep -c '__ATOMIC_SEQ_CST')" == 2 ]] \
  || fail "stlr/stlrb do not decode to __ATOMIC_SEQ_CST" "$DECODED"
[[ "$(printf '%s\n' "$DECODED" | grep -c '__ATOMIC_RELEASE')" == 0 ]] \
  || fail "a release store is still emitted" "$DECODED"
[[ "$(printf '%s\n' "$DECODED" | grep -c '__ATOMIC_ACQUIRE')" == 1 ]] \
  || fail "ldar does not decode to __ATOMIC_ACQUIRE" "$DECODED"
[[ "$(grep -c '"patch":' "$WORK/nxrecomp/.nxrecomp-patch.json")" == "$CORRECTIONS" ]] \
  || fail "marker lists all corrections" "$(cat "$WORK/nxrecomp/.nxrecomp-patch.json")"
grep -q '"nxrecomp-stlr-seqcst"' "$WORK/nxrecomp/.nxrecomp-patch.json" \
  || fail "marker names the STLR correction"
ok "STLR lifts to __ATOMIC_SEQ_CST and the marker records it"

# ---- 4. --check on the patched install is idempotent --------------------------------------
run "$NATIVE/patch_nxrecomp.py" --check --package "$WORK/nxrecomp"
[[ "$RUN_RC" == 0 ]] || fail "check on the patched install" "$RUN_OUT"
[[ "$RUN_OUT" == *"already applied"* ]] || fail "patched install reports the chain end" "$RUN_OUT"
ok "a second --check is idempotent"

# ---- 5. an install at an earlier chain state is finished, not called corrupt -----------------
# The production payload sits at a named intermediate chain state: four corrections are applied and
# br-dispatch-lr and stlr-seqcst are not. Build that exact state from a second pristine copy (apply
# the chain with the two new corrections filtered out), prove it is the installed hashes, then prove
# --check names it and --apply finishes it.
cp -r "$PKG" "$WORK/nxrecomp-mid"
timeout --signal=TERM --kill-after=5s 30s python3 - "$NATIVE/patch_nxrecomp.py" "$WORK/nxrecomp-mid" <<'PY'
import importlib.util, pathlib, sys
spec = importlib.util.spec_from_file_location("pnc", sys.argv[1])
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)
skip = {"nxrecomp-br-dispatch-lr", "nxrecomp-stlr-seqcst"}
for rel, chain in m.file_chains():
    keep = [correction for correction in chain if correction[0] not in skip]
    if keep:
        m._apply_chain(pathlib.Path(sys.argv[2]), rel, keep)
PY
[[ "$(sha256sum "$WORK/nxrecomp-mid/program.py" | cut -d' ' -f1)" == "4880268d1aef5e9dad3b5af3b11e2122da04938a64e4f979331e6abb792b9edf" ]] \
  || fail "the intermediate program.py is the pre-br-dispatch install" "$(sha256sum "$WORK/nxrecomp-mid/program.py")"
[[ "$(sha256sum "$WORK/nxrecomp-mid/lift/a64.py" | cut -d' ' -f1)" == "9875715a66bd89d014f6dd359e22b49f8552c204369cdf3a9551e678ccc1aa31" ]] \
  || fail "the intermediate a64.py is the pre-STLR install" "$(sha256sum "$WORK/nxrecomp-mid/lift/a64.py")"
run "$NATIVE/patch_nxrecomp.py" --check --package "$WORK/nxrecomp-mid"
[[ "$RUN_RC" != 0 ]] || fail "an intermediate install is not yet a finished one"
[[ "$RUN_OUT" == *"is at the pinned chain state after"* ]] \
  || fail "--check names the intermediate state" "$RUN_OUT"
[[ "$RUN_OUT" == *"run --apply to finish"* ]] || fail "--check points at --apply" "$RUN_OUT"
run "$NATIVE/patch_nxrecomp.py" --apply --package "$WORK/nxrecomp-mid"
[[ "$RUN_RC" == 0 ]] || fail "--apply finishes an intermediate install" "$RUN_OUT"
[[ "$(sha256sum "$WORK/nxrecomp-mid/program.py" | cut -d' ' -f1)" == "$FINAL_PROGRAM" ]] \
  || fail "the upgrade path reaches the program.py chain end" "$(sha256sum "$WORK/nxrecomp-mid/program.py")"
[[ "$(sha256sum "$WORK/nxrecomp-mid/lift/a64.py" | cut -d' ' -f1)" == "$FINAL_A64" ]] \
  || fail "the upgrade path reaches the a64.py chain end" "$(sha256sum "$WORK/nxrecomp-mid/lift/a64.py")"
run "$NATIVE/patch_nxrecomp.py" --check --package "$WORK/nxrecomp-mid"
[[ "$RUN_RC" == 0 ]] || fail "--check passes after the upgrade" "$RUN_OUT"
ok "an install from before the last correction is finished by --apply"

# ---- 5b. a genuinely edited installed file is not a pinned chain state ----------------------
cp "$WORK/nxrecomp/lift/a64.py" "$WORK/a64.keep"
printf '\n// not a maintained correction\n' >> "$WORK/nxrecomp/lift/a64.py"
run "$NATIVE/patch_nxrecomp.py" --check --package "$WORK/nxrecomp"
[[ "$RUN_RC" != 0 ]] || fail "an edited install must be rejected"
[[ "$RUN_OUT" == *"not the pinned v0.3.6 source or a pinned chain state"* ]] \
  || fail "the rejection names the pin" "$RUN_OUT"
run "$NATIVE/patch_nxrecomp.py" --apply --package "$WORK/nxrecomp"
[[ "$RUN_RC" != 0 ]] || fail "an edited install must not be re-patched"
[[ "$RUN_OUT" == *"is not a pinned chain state"* ]] || fail "the apply rejection names the pin" "$RUN_OUT"
cp "$WORK/a64.keep" "$WORK/nxrecomp/lift/a64.py"
ok "an edited installed file is rejected, not silently re-patched"

# ---- 6. a rotated patch file fails the patch pin even on a patched install ----------------
cp "$NATIVE/patches/nxrecomp-stlr-seqcst.diff" "$WORK/stlr.keep"
sed -i 's/\(__atomic_store_n.*\)__ATOMIC_SEQ_CST);/\1__ATOMIC_RELEASE);/' "$NATIVE/patches/nxrecomp-stlr-seqcst.diff"
run "$NATIVE/patch_nxrecomp.py" --check --package "$WORK/nxrecomp"
[[ "$RUN_RC" != 0 ]] || fail "a rotated patch must be rejected"
[[ "$RUN_OUT" == *"is not the maintained diff"* ]] || fail "the rejection names the patch pin" "$RUN_OUT"
cp "$WORK/stlr.keep" "$NATIVE/patches/nxrecomp-stlr-seqcst.diff"
run "$NATIVE/patch_nxrecomp.py" --check --package "$WORK/nxrecomp"
[[ "$RUN_RC" == 0 ]] || fail "restoring the patch restores the check" "$RUN_OUT"
ok "a rotated patch file is rejected, and restoring it passes again"

echo "nxrecomp patch-chain test: $TESTS checks passed"
