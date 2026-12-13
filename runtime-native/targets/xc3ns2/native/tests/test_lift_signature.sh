#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Hermetic test for the lifted-object code-generation signature
# (runtime-native/targets/shared/codegen_signature.sh), the guard that makes a FLAGS or
# `recomp/include/nxrecomp/*.h` edit invalidate every stage-2 object instead of reusing objects the
# build no longer describes. Fixtures live in a temporary directory; no compiler, install or staging
# binary is run as a production input.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_TARGETS="$HERE/../../.."                       # runtime-native/targets
LIB="$REPO_TARGETS/shared/codegen_signature.sh"
SCRIPT="$HERE/../build_native_boot.sh"
[[ -f "$LIB" ]] || { echo "missing library: $LIB" >&2; exit 2; }
[[ -f "$SCRIPT" ]] || { echo "missing script: $SCRIPT" >&2; exit 2; }

WORK="$(mktemp -d "${TMPDIR:-/tmp}/xc3-lift-signature.XXXXXX")"
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT

# shellcheck source=../../shared/codegen_signature.sh
source "$LIB"

TESTS=0
fail() { printf 'FAIL %s\n%s\n' "$1" "${2:-}" >&2; exit 1; }
ok() { printf 'ok: %s\n' "$1"; TESTS=$((TESTS + 1)); }

# ---- fixture: a runtime root with the lifted code's header closure -------------------------
mktree() { # <root>
  local rt="$1"
  mkdir -p "$rt/recomp/include/nxrecomp" "$rt/recomp/include/nxrt"
  printf '#pragma once\n// context\n' >"$rt/recomp/include/nxrecomp/ctx.h"
  printf '#pragma once\n// neon\n' >"$rt/recomp/include/nxrecomp/neon.h"
  printf '#pragma once\n// public\n' >"$rt/recomp/include/nxrt/public.h"
}
RT="$WORK/rt"
mktree "$RT"

FLAGS=(-std=c++20 -O1 -w -ffp-contract=off -mcx16 -fno-pie)
BASE="$(codegen_signature "$RT" "${FLAGS[@]}")"

[[ "$BASE" =~ ^[0-9a-f]{16}$ ]] || fail "signature is 16 hex chars" "$BASE"
ok "signature is 16 hex chars"

[[ "$(codegen_signature "$RT" "${FLAGS[@]}")" == "$BASE" ]] || fail "stable across calls"
ok "same inputs give the same signature"

# ---- flag changes ---------------------------------------------------------------------------
MOD=("${FLAGS[@]/-O1/-O2}")
[[ "$(codegen_signature "$RT" "${MOD[@]}")" != "$BASE" ]] || fail "flag value change"
ok "-O1 -> -O2 changes the signature"

MOD=("${FLAGS[@]}" -mf16c)
[[ "$(codegen_signature "$RT" "${MOD[@]}")" != "$BASE" ]] || fail "flag added"
ok "an added flag changes the signature"

MOD=(-w "${FLAGS[@]/-w/}")
[[ "$(codegen_signature "$RT" "${MOD[@]}")" != "$BASE" ]] || fail "flag order"
ok "flag order changes the signature"

# ---- header-closure changes ----------------------------------------------------------------
printf '#pragma once\n// context, edited\n' >"$RT/recomp/include/nxrecomp/ctx.h"
[[ "$(codegen_signature "$RT" "${FLAGS[@]}")" != "$BASE" ]] || fail "header edit"
ok "a recomp header edit changes the signature"
printf '#pragma once\n// context\n' >"$RT/recomp/include/nxrecomp/ctx.h"
[[ "$(codegen_signature "$RT" "${FLAGS[@]}")" == "$BASE" ]] || fail "header restored"
ok "restoring the header restores the signature"

printf '#pragma once\n// new\n' >"$RT/recomp/include/nxrecomp/added.h"
[[ "$(codegen_signature "$RT" "${FLAGS[@]}")" != "$BASE" ]] || fail "header added"
ok "an added header changes the signature"
rm -f "$RT/recomp/include/nxrecomp/added.h"
[[ "$(codegen_signature "$RT" "${FLAGS[@]}")" == "$BASE" ]] || fail "header removed back"
ok "removing it restores the signature"

# A file in a nested directory counts too (the closure is recursive, not `include/*.h`).
mkdir -p "$RT/recomp/include/nxrt/deep"
printf '#pragma once\n// deep\n' >"$RT/recomp/include/nxrt/deep/nested.h"
[[ "$(codegen_signature "$RT" "${FLAGS[@]}")" != "$BASE" ]] || fail "nested header"
ok "a header in a nested directory changes the signature"
rm -rf "$RT/recomp/include/nxrt/deep"

# ---- path independence ----------------------------------------------------------------------
MOVED="$WORK/elsewhere/rt"
mkdir -p "$(dirname "$MOVED")"
cp -a "$RT" "$MOVED"
[[ "$(codegen_signature "$MOVED" "${FLAGS[@]}")" == "$BASE" ]] || fail "path independence"
ok "the same tree at another absolute path yields the same signature"

# ---- stale decision -------------------------------------------------------------------------
SIG="$WORK/lift.flags"
codegen_signature_stale "$SIG" "$BASE" || fail "missing signature must rebuild"
codegen_signature_stale "$SIG" "$BASE" "$BASE" && fail "matching historical identity must adopt"
ok "a missing record rebuilds unless a matching historical identity proves the objects"

printf '%s\n' "$BASE" >"$SIG"
codegen_signature_stale "$SIG" "$BASE" && fail "matching signature must reuse"
ok "a matching signature reuses the objects"

codegen_signature_stale "$SIG" "$(codegen_signature "$RT" "${MOD[@]}")" || fail "mismatch must rebuild"
ok "a different signature recompiles the objects"

# A signature file written for a partial build (garbage/empty) is a mismatch, not a crash.
: >"$SIG"
codegen_signature_stale "$SIG" "$BASE" || fail "empty signature file must rebuild"
ok "an empty signature file recompiles the objects"

# ---- production wiring ----------------------------------------------------------------------
bash -n "$SCRIPT" || fail "build_native_boot.sh does not parse"
ok "build_native_boot.sh parses"

for needle in 'codegen_signature "$RT" "${FLAGS[@]}"' \
              'codegen_signature_stale "$LIFT_SIG_FILE" "$LIFT_SIG" "$LIFT_HISTORIC"' \
              'LIFT_SIG" >"$LIFT_SIG_FILE"'; do
  grep -Fq -- "$needle" "$SCRIPT" || fail "stage 2 does not use the signature" "missing: $needle"
done
ok "stage 2 computes, checks and records the signature"

# The record must be written after the module loop, so a failed compile leaves it stale.
awk '/# ---- stage 2/,/# ---- stage 3/' "$SCRIPT" >"$WORK/stage2.txt"
RECORD_LINE="$(grep -n '>"\$LIFT_SIG_FILE"' "$WORK/stage2.txt" | head -n 1 | cut -d: -f1)"
LOOP_END="$(grep -n '^  done$' "$WORK/stage2.txt" | head -n 1 | cut -d: -f1)"
[[ -n "$RECORD_LINE" && -n "$LOOP_END" && "$RECORD_LINE" -gt "$LOOP_END" ]] ||
  fail "signature is recorded before the module loop finishes" "record=$RECORD_LINE loop_end=$LOOP_END"
ok "the signature is recorded only after every module compiled"

# ---- the production diagnostic, driven end to end -------------------------------------------
# Same fake-tree technique as test_boot_inputs.sh: copy the script and the shared contracts into a
# /tmp root and ask `--check-codegen-signature`. This covers the flag function, the object root and
# the recorded-file path as the build sees them, not just the library functions.
FAKE="$WORK/root"
NATIVE="$FAKE/runtime-native/targets/xc3ns2/native"
FRT="$FAKE/runtime-native"
INSTALL="$FAKE/install"
mkdir -p "$NATIVE" "$FRT/targets/shared" "$FRT/recomp/include/nxrecomp" "$FRT/recomp/include/nxrt" \
  "$INSTALL/work/native/obj"
cp "$SCRIPT" "$NATIVE/build_native_boot.sh"
cp "$REPO_TARGETS/shared/prepare_runtime_build.sh" "$FRT/targets/shared/prepare_runtime_build.sh"
cp "$REPO_TARGETS/shared/runtime_freshness.sh" "$FRT/targets/shared/runtime_freshness.sh"
cp "$REPO_TARGETS/shared/codegen_signature.sh" "$FRT/targets/shared/codegen_signature.sh"
printf '#pragma once\n// ctx\n' >"$FRT/recomp/include/nxrecomp/ctx.h"
printf '#pragma once\n// neon\n' >"$FRT/recomp/include/nxrecomp/neon.h"

diag() { # -> output in $OUT, exit status in $RC
  set +e
  OUT="$(XC3_INSTALL="$INSTALL" bash "$NATIVE/build_native_boot.sh" --check-codegen-signature 2>&1)"
  RC=$?
  set -e
}
expect_diag() { # <exit> <needle> <label>
  [[ "$RC" == "$1" ]] || fail "$3" "exit $RC, wanted $1: $OUT"
  [[ "$OUT" == *"$2"* ]] || fail "$3" "output does not contain '$2': $OUT"
  ok "$3"
}

diag
expect_diag 1 "no historical identity" "no record: the diagnostic reports a rebuild, not adoption"
SIG_FROM_DIAG="$(printf '%s\n' "$OUT" | sed -n 's/^code-generation signature: //p' | head -n 1)"
[[ "$SIG_FROM_DIAG" =~ ^[0-9a-f]{16}$ ]] || fail "diagnostic signature" "$OUT"
printf '%s\n' "$SIG_FROM_DIAG" >"$INSTALL/work/native/obj/lift.flags"

diag
expect_diag 0 "verdict: fresh" "a recorded matching signature is fresh"

printf '#pragma once\n// ctx, edited\n' >"$FRT/recomp/include/nxrecomp/ctx.h"
diag
expect_diag 1 "verdict: stale" "a header edit makes the diagnostic stale"

printf '#pragma once\n// ctx\n' >"$FRT/recomp/include/nxrecomp/ctx.h"
diag
expect_diag 0 "verdict: fresh" "restoring the header makes it fresh again"

# An unset install is a usage error, never a guessed path (nothing to inspect).
set +e
OUT="$(env -u XC3_INSTALL bash "$NATIVE/build_native_boot.sh" --check-codegen-signature 2>&1)"
RC=$?
set -e
expect_diag 2 "XC3_INSTALL is not set" "an unset install is a usage error"

echo "lift signature test: $TESTS checks passed"
