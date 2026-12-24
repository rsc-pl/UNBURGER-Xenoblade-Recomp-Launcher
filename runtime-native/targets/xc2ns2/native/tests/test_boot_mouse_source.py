#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check the XB2 native boot source converts mouse counts per presented frame.

The XB2 boot input source compiles the shared play_mouse_cam.h MouseCamera and samples it with
play::frame_clock().frames, which is the only frame counter XB2 has. This read-only check reads
the runtime source tree from this script's location and verifies the include, the frame-counter
call, the live stick scale and Y-invert inputs, the release reset, and the absence of the old
per-poll decaying accumulator.
"""
from __future__ import annotations

import pathlib
import re
import sys

sys.dont_write_bytecode = True

HERE = pathlib.Path(__file__).resolve().parent
RUNTIME = HERE.parents[3]
BOOT_SOURCE = RUNTIME / "vendor/xc2/src/xc2_boot.cpp"
MOUSE_HEADER = RUNTIME / "src/gfx/play/play_mouse_cam.h"
BUILD_SCRIPT = RUNTIME / "targets/xc2ns2/native/build_native_boot.sh"


def block_after(text: str, marker: str) -> str:
    start = text.find(marker)
    if start < 0:
        raise AssertionError("missing source block: %s" % marker)
    open_index = text.find("{", start)
    if open_index < 0:
        raise AssertionError("missing opening brace after %s" % marker)
    depth = 0
    for index in range(open_index, len(text)):
        char = text[index]
        if char == "{":
            depth += 1
        elif char == "}":
            depth -= 1
            if depth == 0:
                return text[start : index + 1]
    raise AssertionError("unbalanced source block: %s" % marker)


def main() -> int:
    for path in (BOOT_SOURCE, MOUSE_HEADER, BUILD_SCRIPT):
        if not path.is_file():
            raise AssertionError("missing input: %s" % path)

    source = BOOT_SOURCE.read_text(encoding="utf-8")
    header = MOUSE_HEADER.read_text(encoding="utf-8")
    build = BUILD_SCRIPT.read_text(encoding="utf-8")
    checks: list[str] = []

    def expect(condition: bool, message: str) -> None:
        if not condition:
            raise AssertionError(message)
        checks.append(message)

    expect("class MouseCamera" in header, "shared play_mouse_cam.h defines MouseCamera")
    expect(
        re.search(r'(?m)^#include "play_mouse_cam\.h"', source) is not None,
        "xc2_boot.cpp includes play_mouse_cam.h",
    )
    expect(
        '-I"$RT/src/gfx/play"' in build,
        "XC2 native boot build adds runtime-native/src/gfx/play to the include path",
    )
    expect(
        re.search(
            r"static\s+nxrt::play::MouseCamera\s+mouse_cam_state\s*;",
            source,
        )
        is not None,
        "LiveInput::live keeps a static nxrt::play::MouseCamera state",
    )

    capture = block_after(source, "if (want_mouse != mouse_held)")
    expect(
        "nxrt::play::set_external_mouse_capture(mouse_held);" in capture
        and "nxrt::platform::set_relative_mouse(mouse_held);" in capture,
        "capture edges still call the capture and relative-mouse setters",
    )
    expect(
        re.search(r"if\s*\(\s*mouse_held\s*\)\s*nxrt::input::mouse_delta_take\s*\(\s*\)\s*;", capture)
        is not None,
        "enabling capture drains the stale mouse delta",
    )
    expect(
        re.search(r"\belse\s+mouse_cam_state\.reset\s*\(\s*\)\s*;", capture) is not None,
        "releasing capture resets the MouseCamera state",
    )

    mouse_branch = block_after(source, "if (mouse_held) {")
    expect(
        re.search(
            r"const\s+nxrt::input::MouseDelta\s+d\s*=\s*nxrt::input::mouse_delta_take\s*\(\s*\)\s*;",
            mouse_branch,
        )
        is not None,
        "the mouse branch takes the relative delta once per poll",
    )
    expect(
        re.search(
            r"if\s*\(\s*d\.dx\s*!=\s*0\.0\s*\|\|\s*d\.dy\s*!=\s*0\.0\s*\)\s*mouse_moved\s*=\s*true\s*;",
            mouse_branch,
        )
        is not None,
        "a nonzero delta still marks mouse_moved",
    )
    expect(
        re.search(r"mouse_cam_state\.add\s*\(\s*d\.dx\s*,\s*d\.dy\s*\)\s*;", mouse_branch) is not None,
        "the mouse branch adds the delta to the shared MouseCamera",
    )
    expect(
        re.search(
            r"const\s+double\s+full\s*=\s*\(std::max\)\s*\(\s*1\.0\s*,\s*"
            r"static_cast<double>\s*\(\s*nxrt::play::live_pad_config\s*\(\s*\)\.mouse_stick_scale\s*\)\s*\)\s*;",
            mouse_branch,
        )
        is not None,
        "the mouse branch reads mouse_stick_scale with the at-least-one floor",
    )
    expect(
        re.search(
            r"const\s+uint64_t\s+frame\s*=\s*nxrt::play::frame_clock\s*\(\s*\)\.frames\s*;",
            mouse_branch,
        )
        is not None,
        "the mouse branch reads nxrt::play::frame_clock().frames",
    )
    expect(
        re.search(
            r"const\s+nxrt::play::MouseCamera::Output\s+out\s*=\s*mouse_cam_state\.sample\s*\(\s*"
            r"frame\s*,\s*full\s*,\s*mouse_invert_y\s*\)\s*;",
            mouse_branch,
        )
        is not None,
        "the sample call passes the frame clock count, mouse_stick_scale, and mouse_invert_y",
    )
    expect(
        re.search(r"sample\s*\(\s*nxrt::play::stats\s*\(\s*\)\.frames", mouse_branch) is None,
        "the sample call does not use stats().frames (it stays zero without an Update hook)",
    )
    expect(
        re.search(
            r"klx\s*\+=\s*static_cast<int>\s*\(\s*std::lround\s*\(\s*out\.x\s*\*\s*32767\.0\s*\)\s*\)\s*;",
            mouse_branch,
        )
        is not None
        and re.search(
            r"kly\s*\+=\s*static_cast<int>\s*\(\s*std::lround\s*\(\s*out\.y\s*\*\s*32767\.0\s*\)\s*\)\s*;",
            mouse_branch,
        )
        is not None,
        "the stick output keeps the lround(out * 32767.0) conversion",
    )

    old_patterns = (
        (r"\bacc_x\s*\*=\s*0\.55", "old acc_x *= 0.55 decay"),
        (r"\bacc_y\s*\*=\s*0\.55", "old acc_y *= 0.55 decay"),
        (r"\bacc_[xy]\s*\+=", "old accumulating acc_x/acc_y"),
        (r"\bcarry_[xy]\s*=", "old local carry_x/carry_y state"),
        (r"\bframe_scale\b", "old frame_scale normalisation"),
    )
    for pattern, label in old_patterns:
        expect(re.search(pattern, source) is None, "xc2_boot.cpp no longer carries the %s" % label)

    print("xb2 boot mouse source: %d passed, 0 failed" % len(checks))
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except AssertionError as error:
        print("FAIL: %s" % error, file=sys.stderr)
        sys.exit(1)
