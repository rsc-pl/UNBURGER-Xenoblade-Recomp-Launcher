#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check the Windows XB3 runtime build compiles the maintained boot source.

The Windows runtime DLL compiles its boot body from a build-tree copy of the vendored
xc3_boot.cpp with the two maintained diffs applied in the same order as the native Linux link.
This check reads the production CMake wiring, runs the production patch function from
cmake/windows_dll.cmake in a temporary project, and compares its output byte for byte with
applying both diffs through apply_upstream_patch.py. A direct vendored source, a missing patch,
or a reordered chain fails the check.
"""
from __future__ import annotations

import os
import pathlib
import re
import shutil
import signal
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True

HERE = pathlib.Path(__file__).resolve().parent
RUNTIME = HERE.parents[3]
SHOT_PATCH = "targets/xc3ns2/native/patches/xc3_boot-shared-screenshot.diff"
MOUSE_PATCH = "targets/xc3ns2/native/patches/xc3_boot-binding-engine-mouse.diff"
APPLIER = "targets/xc3ns2/native/apply_upstream_patch.py"
VENDOR_SOURCE = "vendor/xc3/src/xc3_boot.cpp"


def run_command(command: list[str], cwd: pathlib.Path | None = None, timeout: int = 180) -> tuple[int, str]:
    env = os.environ.copy()
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    options: dict[str, object] = {}
    if os.name == "nt":
        options["creationflags"] = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
    else:
        options["start_new_session"] = True
    process = subprocess.Popen(
        command,
        cwd=str(cwd) if cwd else None,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        env=env,
        **options,
    )
    try:
        output, _ = process.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        if os.name == "nt":
            process.terminate()
        else:
            os.killpg(process.pid, signal.SIGTERM)
        try:
            output, _ = process.communicate(timeout=5)
        except subprocess.TimeoutExpired:
            if os.name == "nt":
                process.kill()
            else:
                os.killpg(process.pid, signal.SIGKILL)
            output, _ = process.communicate()
        raise AssertionError("command timed out after %d s: %s\n%s" % (timeout, " ".join(command), output))
    return process.returncode, output


def balanced_call(text: str, marker: str) -> tuple[int, int, str]:
    start = text.find(marker)
    if start < 0:
        raise AssertionError("missing CMake call: %s" % marker)
    open_index = text.find("(", start)
    if open_index < 0:
        raise AssertionError("missing opening parenthesis after %s" % marker)
    depth = 0
    for index in range(open_index, len(text)):
        char = text[index]
        if char == "(":
            depth += 1
        elif char == ")":
            depth -= 1
            if depth == 0:
                return start, index + 1, text[start : index + 1]
    raise AssertionError("unbalanced CMake call: %s" % marker)


def check_windows_cmake_wiring(cmake_text: str) -> None:
    win32_start = cmake_text.find("if(WIN32 AND TARGET nxrt_gfx AND NXRT_BUILD_GAMES)")
    if win32_start < 0:
        raise AssertionError("CMakeLists.txt lost the Windows runtime DLL block")
    if VENDOR_SOURCE in cmake_text:
        raise AssertionError("CMakeLists.txt compiles the vendored xc3_boot.cpp directly")

    source_call = re.search(
        r"(?m)^[ \t]*nxrt_xc3_boot_source\(\s*([A-Za-z_][A-Za-z0-9_]*)\s*\)[ \t]*(?:#.*)?$",
        cmake_text,
    )
    if source_call is None:
        raise AssertionError("CMakeLists.txt does not call nxrt_xc3_boot_source for the Windows xc3_rt target")
    variable = source_call.group(1)
    call_start = source_call.start()
    if call_start < win32_start:
        raise AssertionError("nxrt_xc3_boot_source is called before the Windows runtime DLL block")

    add_start, _, add_call = balanced_call(cmake_text, "nxrt_add_runtime_dll(xc3_rt")
    if call_start > add_start:
        raise AssertionError("nxrt_xc3_boot_source is called after nxrt_add_runtime_dll(xc3_rt)")
    xc3_block = cmake_text.rfind('if("xc3ns2" IN_LIST NXRT_GAMES)', win32_start, call_start)
    if xc3_block < win32_start:
        raise AssertionError("nxrt_xc3_boot_source is outside the xc3ns2 runtime DLL block")

    sources = re.search(r"\bSOURCES\b(.*?)\bLIBRARIES\b", add_call, re.S)
    if sources is None:
        raise AssertionError("nxrt_add_runtime_dll(xc3_rt) has no SOURCES list")
    if f"${{{variable}}}" not in sources.group(1):
        raise AssertionError("xc3_rt SOURCES does not use the generated boot source ${%s}" % variable)
    if "xc3_boot.cpp" in sources.group(1):
        raise AssertionError("xc3_rt SOURCES names a boot source file directly instead of the generated one")


def expect(condition: bool, message: str, results: list[str]) -> None:
    if not condition:
        raise AssertionError(message)
    results.append(message)


def main() -> int:
    cmake = shutil.which("cmake")
    if cmake is None:
        raise AssertionError("cmake is not on PATH")
    python = sys.executable

    cmake_text = (RUNTIME / "CMakeLists.txt").read_text(encoding="utf-8")
    check_windows_cmake_wiring(cmake_text)

    source = RUNTIME / VENDOR_SOURCE
    shot_patch = RUNTIME / SHOT_PATCH
    mouse_patch = RUNTIME / MOUSE_PATCH
    applier = RUNTIME / APPLIER
    for path in (source, shot_patch, mouse_patch, applier, RUNTIME / "cmake/windows_dll.cmake"):
        if not path.is_file():
            raise AssertionError("missing input: %s" % path)

    results: list[str] = []
    expect(True, "Windows CMake wiring uses nxrt_xc3_boot_source", results)

    with tempfile.TemporaryDirectory(prefix="nxrt-xc3-windows-boot-") as temp_name:
        temp = pathlib.Path(temp_name)
        fixture = temp / "fixture"
        copies = {
            "cmake/windows_dll.cmake": RUNTIME / "cmake/windows_dll.cmake",
            VENDOR_SOURCE: source,
            SHOT_PATCH: shot_patch,
            MOUSE_PATCH: mouse_patch,
            APPLIER: applier,
        }
        for relative, original in copies.items():
            destination = fixture / relative
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(original, destination)
        (fixture / "CMakeLists.txt").write_text(
            "cmake_minimum_required(VERSION 3.25)\n"
            "project(nxrt_xc3_boot_source_contract LANGUAGES NONE)\n"
            "include(cmake/windows_dll.cmake)\n"
            "nxrt_xc3_boot_source(_boot)\n"
            'file(GENERATE OUTPUT "${CMAKE_BINARY_DIR}/generated-path.txt" CONTENT "${_boot}\\n")\n'
            "add_custom_target(nxrt_xc3_boot_source_contract ALL DEPENDS \"${_boot}\")\n",
            encoding="utf-8",
        )
        build = temp / "build"
        configure = [cmake, "-S", str(fixture), "-B", str(build)]
        ninja = shutil.which("ninja")
        if ninja is not None:
            configure += ["-G", "Ninja"]
        configure += ["-DCMAKE_BUILD_TYPE=Release"]
        rc, output = run_command(configure)
        if rc != 0:
            raise AssertionError("CMake configure failed (%d):\n%s" % (rc, output))
        rc, output = run_command([cmake, "--build", str(build), "--target", "nxrt_xc3_boot_source_contract"])
        if rc != 0:
            raise AssertionError("CMake build of the generated boot source failed (%d):\n%s" % (rc, output))

        generated_path = pathlib.Path((build / "generated-path.txt").read_text(encoding="utf-8").strip()).resolve()
        expect(
            generated_path == (build / "xc3_upstream" / "xc3_boot.cpp").resolve(),
            "Windows boot source is generated under the build tree",
            results,
        )
        expect(generated_path.is_file(), "generated Windows boot source exists", results)
        expect(generated_path != source.resolve(), "generated Windows boot source is not the vendored file", results)

        expected_shot = temp / "expected.screenshot.cpp"
        expected = temp / "expected.cpp"
        rc, output = run_command(
            [python, "-B", str(applier), "--source", str(source), "--patch", str(shot_patch), "--output", str(expected_shot)]
        )
        if rc != 0:
            raise AssertionError("independent shared-screenshot patch application failed (%d):\n%s" % (rc, output))
        rc, output = run_command(
            [python, "-B", str(applier), "--source", str(expected_shot), "--patch", str(mouse_patch), "--output", str(expected)]
        )
        if rc != 0:
            raise AssertionError("independent binding-engine-mouse patch application failed (%d):\n%s" % (rc, output))

        intermediate = build / "xc3_upstream" / "xc3_boot.screenshot.cpp"
        expect(intermediate.is_file(), "first maintained patch output exists", results)
        expect(
            intermediate.read_bytes() == expected_shot.read_bytes(),
            "Windows build applies the shared-screenshot patch first",
            results,
        )
        expect(
            generated_path.read_bytes() == expected.read_bytes(),
            "Windows build output equals both maintained patches applied in Linux order",
            results,
        )
        generated_text = generated_path.read_text(encoding="utf-8")
        expect("xc3_rt_main" in generated_text, "generated Windows boot source keeps the xc3_rt entry", results)
        expect("XC3_INPUT_PROBE" in generated_text, "generated Windows boot source keeps the maintained input changes", results)
        module_map = generated_text.find("for (const ModEntry &g : module_table())")
        play_start = generated_text.find("nxrt::play::start(po);")
        input_source = generated_text.find("nxrt::hid::set_input_source(input_src);")
        expect(
            module_map >= 0 and play_start > module_map and input_source > play_start,
            "generated Windows boot source starts play mode after module mapping and registers its input source last",
            results,
        )

    print("windows boot source: %d passed, 0 failed" % len(results))
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except AssertionError as error:
        print("FAIL: %s" % error, file=sys.stderr)
        sys.exit(1)
