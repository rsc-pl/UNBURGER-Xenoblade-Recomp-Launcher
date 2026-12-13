#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Hermetic test for build_native_boot.sh's boot-object freshness contract.
#
# It builds a fake runtime-native/install tree under /tmp only, copies the production script into
# it, and drives the read-only `--check-boot-inputs` diagnostic. Each dependency-file header class
# (runtime include, nxrt include, nxrecomp include, gfx/play, game headers, windows shim, build
# script) is touched in turn; the diagnostic must flip from fresh to stale. Missing objects and
# missing/empty dependency files must be stale-safe. No compiler, install or staging binary is run
# as a production input; the optional clang check only compiles a two-line fixture under /tmp.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPT="$HERE/../build_native_boot.sh"
[[ -f "$SCRIPT" ]] || { echo "missing script: $SCRIPT" >&2; exit 2; }

WORK="$(mktemp -d "${TMPDIR:-/tmp}/xc3-boot-inputs.XXXXXX")"
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT

FAKE="$WORK/root"
NATIVE="$FAKE/runtime-native/targets/xc3ns2/native"
RT="$FAKE/runtime-native"
OBJ="$FAKE/install/work/native/obj/boot"
UP="$FAKE/upstream"
mkdir -p "$NATIVE" "$RT/include/nxrt" "$RT/recomp/include/nxrecomp" \
  "$RT/src/gfx/play" "$RT/games/xc3ns2" "$RT/windows_shim" \
  "$RT/targets/shared" "$OBJ" "$UP/src" "$FAKE/install/work/native/src"
cp "$SCRIPT" "$NATIVE/build_native_boot.sh"
# The production script sources three shared contracts from targets/shared/; the fixture must
# carry them or every invocation would exit 2 on the contract check rather than on the tree under
# test. prepare_runtime_build.sh is sourced unconditionally at the top of the build script, before
# any diagnostic branch runs.
cp "$HERE/../../../shared/prepare_runtime_build.sh" "$RT/targets/shared/prepare_runtime_build.sh"
cp "$HERE/../../../shared/runtime_freshness.sh" "$RT/targets/shared/runtime_freshness.sh"
cp "$HERE/../../../shared/codegen_signature.sh" "$RT/targets/shared/codegen_signature.sh"

HDRS=(
  "$RT/include/nxrt/win_compat.h"
  "$RT/include/nxrt_public.h"
  "$RT/recomp/include/nxrecomp/ctx.h"
  "$RT/src/gfx/play/play.h"
  "$RT/games/xc3ns2/xc3ns2_game.h"
  "$RT/windows_shim/windows.h"
)
SRCS=(
  "$FAKE/install/work/native/src/xc3_boot.cpp"
  "$UP/src/xc3_fixes.cpp"
  "$UP/src/x2_audio301.cpp"
  "$UP/src/x2_opus301.cpp"
  "$RT/games/xc3ns2/xc3ns2_data.cpp"
  "$RT/games/xc3ns2/xc3ns2_core.cpp"
  "$RT/games/xc3ns2/xc3ns2_game.cpp"
)
OBJS=(xc3_boot xc3_fixes x2_audio301 x2_opus301 xc3ns2_data xc3ns2_core xc3ns2_game)

for h in "${HDRS[@]}"; do printf '#pragma once\n' >"$h"; done
for s in "${SRCS[@]}"; do printf '// fixture\n' >"$s"; done

# A clang-style `-MMD -MP` file: the target line is backslash-continued, then one phony target
# per header. All six header classes plus the source are prerequisites of every object.
write_dep() {
  local obj="$1" src="$2" i last
  last=$((${#HDRS[@]} - 1))
  {
    printf '%s: %s \\\n' "$obj" "$src"
    for i in "${!HDRS[@]}"; do
      if ((i == last)); then
        printf ' %s\n' "${HDRS[$i]}"
      else
        printf ' %s \\\n' "${HDRS[$i]}"
      fi
    done
    for i in "${!HDRS[@]}"; do printf '%s:\n' "${HDRS[$i]}"; done
  } >"$obj.d"
}
for name in "${OBJS[@]}"; do
  case "$name" in
    xc3_boot) src="${SRCS[0]}" ;;
    xc3_fixes) src="${SRCS[1]}" ;;
    x2_audio301) src="${SRCS[2]}" ;;
    x2_opus301) src="${SRCS[3]}" ;;
    xc3ns2_data) src="${SRCS[4]}" ;;
    xc3ns2_core) src="${SRCS[5]}" ;;
    xc3ns2_game) src="${SRCS[6]}" ;;
  esac
  : >"$OBJ/$name.o"
  write_dep "$OBJ/$name.o" "$src"
done

OLD='2020-01-01 00:00:00'
NEW='2020-01-02 00:00:00'
TOUCHED='2021-01-01 00:00:00'
for f in "${HDRS[@]}" "${SRCS[@]}" "$NATIVE/build_native_boot.sh"; do touch -d "$OLD" "$f"; done
for name in "${OBJS[@]}"; do touch -d "$NEW" "$OBJ/$name.o" "$OBJ/$name.o.d"; done

TESTS=0
CHECK_OUT=""
check() { # <expected-exit> <label> [needle]
  local expected="$1" label="$2" needle="${3:-}" rc
  set +e
  CHECK_OUT="$(XC3_INSTALL="$FAKE/install" XC3_UPSTREAM="$UP" \
    bash "$NATIVE/build_native_boot.sh" --check-boot-inputs 2>&1)"
  rc=$?
  set -e
  if [[ "$rc" != "$expected" ]]; then
    printf 'FAIL %s: exit %s, wanted %s\n%s\n' "$label" "$rc" "$expected" "$CHECK_OUT" >&2
    exit 1
  fi
  if [[ -n "$needle" && "$CHECK_OUT" != *"$needle"* ]]; then
    printf 'FAIL %s: output does not name %s\n%s\n' "$label" "$needle" "$CHECK_OUT" >&2
    exit 1
  fi
  printf 'ok: %s (exit %s)\n' "$label" "$rc"
  TESTS=$((TESTS + 1))
}
expect_fresh() { check 0 "$1" "verdict: fresh"; }
expect_stale() { check 1 "$1" "verdict: stale"; }

expect_fresh "fresh tree with every dependency file present"

# Each header class is a recorded prerequisite, so touching it must invalidate the object.
for h in "${HDRS[@]}"; do
  touch -d "$TOUCHED" "$h"
  expect_stale "touched ${h#"$RT"/}"
  touch -d "$OLD" "$h"
  expect_fresh "restored ${h#"$RT"/}"
done

touch -d "$TOUCHED" "${SRCS[0]}"
expect_stale "touched source"
touch -d "$OLD" "${SRCS[0]}"

touch -d "$TOUCHED" "$NATIVE/build_native_boot.sh"
expect_stale "touched build script"
touch -d "$OLD" "$NATIVE/build_native_boot.sh"

mv "$OBJ/xc3ns2_game.o.d" "$WORK/game.o.d.keep"
expect_stale "missing dependency file"
mv "$WORK/game.o.d.keep" "$OBJ/xc3ns2_game.o.d"

: >"$OBJ/xc3ns2_game.o.d"
expect_stale "empty dependency file"
write_dep "$OBJ/xc3ns2_game.o" "${SRCS[6]}"
touch -d "$NEW" "$OBJ/xc3ns2_game.o.d"

mv "$OBJ/xc3ns2_game.o" "$WORK/game.o.keep"
expect_stale "missing object"
mv "$WORK/game.o.keep" "$OBJ/xc3ns2_game.o"

expect_fresh "tree fresh again after restoration"

# Prove the parser accepts an actual clang depfile, not just the hand-written form above.
if command -v clang++ >/dev/null 2>&1; then
  REAL="$WORK/real"
  mkdir -p "$REAL/inc"
  printf '#pragma once\n' >"$REAL/inc/fixture_header.h"
  printf '#include "fixture_header.h"\nint fixture_value = 1;\n' >"$REAL/unit.cpp"
  cp "$OBJ/xc3ns2_game.o.d" "$WORK/real.d.keep"
  if timeout 60s clang++ -std=c++20 -MMD -MP -MF "$OBJ/xc3ns2_game.o.d" \
      -I"$REAL/inc" -c "$REAL/unit.cpp" -o "$REAL/unit.o" 2>/dev/null; then
    touch -d "$OLD" "$REAL/unit.cpp"
    touch -d "$TOUCHED" "$REAL/inc/fixture_header.h"
    check 1 "real clang -MMD dependency file" "fixture_header.h"
    cp "$WORK/real.d.keep" "$OBJ/xc3ns2_game.o.d"
    touch -d "$NEW" "$OBJ/xc3ns2_game.o.d"
  else
    cp "$WORK/real.d.keep" "$OBJ/xc3ns2_game.o.d"
    echo "skip: clang++ could not compile the fixture"
  fi
else
  echo "skip: clang++ not found (hand-written depfile form already covered)"
fi

expect_fresh "final tree fresh"

echo "boot inputs test: $TESTS checks passed"
