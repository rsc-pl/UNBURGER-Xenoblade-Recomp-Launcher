#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Static and usage-path checks for the Xenoblade X native build driver.
#
# The driver cannot be run end to end here: it needs the player's ExeFS and the installed lifter.
# This test proves the parts that are independent of the dump - syntax, the four-module set, the
# shared toolchain wiring, the site/config staging and the refusal to guess an install root.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
NATIVE="$HERE/.."
SCRIPT="$NATIVE/build_native_boot.sh"
DRIVER="$NATIVE/lift_native.py"
TARGET="$NATIVE/.."

for file in "$SCRIPT" "$DRIVER" "$TARGET/target.json"; do
  [[ -f "$file" ]] || { echo "missing required file: $file" >&2; exit 2; }
done

TESTS=0
fail() { printf 'FAIL %s\n%s\n' "$1" "${2:-}" >&2; exit 1; }
ok() { printf 'ok: %s\n' "$1"; TESTS=$((TESTS + 1)); }

bash -n "$SCRIPT" || fail "build_native_boot.sh parses"
ok "build_native_boot.sh parses"

python3 - "$DRIVER" <<'PY' || fail "lift_native.py parses and compiles"
import sys
source = open(sys.argv[1], encoding="utf-8").read()
compile(source, sys.argv[1], "exec")
PY
ok "lift_native.py compiles"

[[ -x "$SCRIPT" ]] || fail "build_native_boot.sh is executable"
[[ -x "$DRIVER" ]] || fail "lift_native.py is executable"
ok "both drivers are executable"

need() { # <needle> <label>
  grep -Fq -- "$1" "$SCRIPT" || fail "$2" "missing: $1"
  ok "$2"
}

need 'MODULES=(rtld main subsdk0 sdk)' "the driver lifts four modules in loader order"
need 'prepare_runtime_build' "the shared runtime preparation contract is used"
need 'lift_native.py' "the driver runs the target's lift"
need 'patch_nxrecomp.py' "the lifter correction is applied before the lift"
need 'error: compiling lifted $m failed' "a lifted compile failure is named, not reported as a link failure"
need 'compile failed: $src' "the failing translation unit is named in the log"
need 'base="$(basename "$o" .o)"' "objects whose translation unit disappeared are pruned"
need 'SITES_DIR="$APP/xcx/sites"' "the site lists are staged beside the installed lifter"
need 'games/xcxns2/config.py' "the game config is staged beside the installed lifter"
need 'libxcx_$m.a' "each lifted module becomes one archive"
need 'x2_opus301.cpp' "the upstream Opus shim is compiled into the boot"
need 'x2_audio301.cpp' "the upstream audio shim is compiled into the boot"
need '-Wl,--start-group' "the lifted and runtime archives are group-linked"
need '-lvpx' "the VP9 movie decoder library is linked"
need '-DXCX_BUILD_STAMP="native-xcx"' "the boot records its own build stamp"
need 'XCX_INSTALL is not set' "an unset install root is a usage error"
need 'no XBX boot body' "a missing boot body names the accepted locations"
need 'missing game adapter directory' "a missing game adapter is refused explicitly"

# The install root is never guessed, and the refusal happens before any build work.
set +e
OUT="$(env -u XCX_INSTALL bash "$SCRIPT" 2>&1)"
RC=$?
set -e
[[ "$RC" == 2 ]] || fail "unset XCX_INSTALL exits 2" "exit $RC: $OUT"
[[ "$OUT" == *"XCX_INSTALL is not set"* ]] || fail "unset XCX_INSTALL explains the input" "$OUT"
ok "an unset install root is refused with status 2"

# No Git in the build path, direct or indirect.
if grep -Eq '(^|[;&|] *)(git|git-lfs)( +|$)' "$SCRIPT" "$DRIVER"; then
  fail "the drivers invoke no Git"
fi
ok "the drivers invoke no Git"

# The four-module contract is not the seven-module one; the script must not pass the XC2 define.
if grep -Fq -- '-DXC2_MODULES_7' "$SCRIPT"; then
  fail "the four-module build does not request the seven-module table"
fi
ok "the build does not request the seven-module table"

echo "build driver test: $TESTS checks passed"
