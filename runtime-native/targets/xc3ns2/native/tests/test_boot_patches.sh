#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# The maintained XB3 boot patches must apply exactly to the vendored upstream xc3_boot.cpp.
#
# build_native_boot.sh applies both diffs with apply_upstream_patch.py, which refuses any byte or
# line mismatch (no fuzz, no offset search). This check replays both diffs against the real
# vendored source in a temporary directory, so an upstream change that leaves the patches drifted
# fails here before a Setup link does. It also checks that the combined source keeps the shared
# display-plan boot window and the upstream build stamp while carrying the binding-engine/mouse
# camera change and no duplicate local screenshot capture.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../../../../.." && pwd)"
NATIVE="$HERE/.."
APPLIER="$NATIVE/apply_upstream_patch.py"
SOURCE="$REPO/runtime-native/vendor/xc3/src/xc3_boot.cpp"
SHOT_PATCH="$NATIVE/patches/xc3_boot-shared-screenshot.diff"
BOOT_PATCH="$NATIVE/patches/xc3_boot-binding-engine-mouse.diff"

for file in "$APPLIER" "$SOURCE" "$SHOT_PATCH" "$BOOT_PATCH"; do
    [[ -f "$file" ]] || { echo "missing: $file" >&2; exit 2; }
done

WORK="$(mktemp -d "${TMPDIR:-/tmp}/xc3-boot-patches.XXXXXX")"
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT

TESTS=0
ok() { printf 'ok: %s\n' "$1"; TESTS=$((TESTS + 1)); }
fail() { printf 'FAIL: %s\n' "$1" >&2; exit 1; }

apply_patch() { # <source> <patch> <output> <label>
    local output rc=0
    output="$(timeout --signal=TERM --kill-after=5s 30s python3 -B "$APPLIER" \
        --source "$1" --patch "$2" --output "$3" 2>&1)" || rc=$?
    if [[ "$rc" != 0 ]]; then
        printf '%s\n' "$output" >&2
        fail "$4 (apply_upstream_patch exit $rc)"
    fi
    ok "$4"
}

require_line() { # <pattern> <file> <label>
    grep -Fq -- "$1" "$2" || fail "$3"
    ok "$3"
}

forbid_line() { # <pattern> <file> <label>
    if grep -Fq -- "$1" "$2"; then fail "$3"; fi
    ok "$3"
}

apply_patch "$SOURCE" "$SHOT_PATCH" "$WORK/xc3_boot.screenshot.cpp" \
    "shared-screenshot patch applies to vendored xc3_boot.cpp"
apply_patch "$WORK/xc3_boot.screenshot.cpp" "$BOOT_PATCH" "$WORK/xc3_boot.cpp" \
    "binding-engine-mouse patch applies after shared-screenshot"

require_line 'nxrt::display_plan::boot_window_size(' "$WORK/xc3_boot.cpp" \
    "patched source keeps the shared display-plan boot window"
require_line 'nxrt::platform::desktop_size(' "$WORK/xc3_boot.cpp" \
    "patched source keeps the desktop-size fallback"
require_line 'xc3_rt_build_stamp' "$WORK/xc3_boot.cpp" \
    "patched source keeps the XB3 build stamp export"
require_line 'XC3_INPUT_PROBE' "$WORK/xc3_boot.cpp" \
    "patched source carries the binding-engine input probe"
require_line 'nxrt::play::binding_output(' "$WORK/xc3_boot.cpp" \
    "patched source reads the binding engine"
require_line 'nxrt::play::start(po);' "$WORK/xc3_boot.cpp" \
    "patched source keeps the play start order"
forbid_line 'write_raw_frame' "$WORK/xc3_boot.cpp" \
    "patched source has no duplicate local raw screenshot writer"
forbid_line 'NXRT_SHOT_BURST' "$WORK/xc3_boot.cpp" \
    "patched source has no duplicate local screenshot burst"
forbid_line 'g_renderer' "$WORK/xc3_boot.cpp" \
    "patched source has no duplicate local screenshot renderer pointer"

printf 'boot patches: %d passed, 0 failed\n' "$TESTS"
# The Windows runtime DLL compiles a build-tree copy of the same patched boot source; guard its CMake wiring.
PYTHONDONTWRITEBYTECODE=1 python3 -B "$HERE/test_windows_boot_source.py"
leftover=()
printf 'leftover: [%s]\n' "$(IFS=,; echo "${leftover[*]}")"
