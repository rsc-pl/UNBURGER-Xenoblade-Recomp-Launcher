#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check the Windows XC2 runtime build compiles the maintained navigation overlay source.

The Windows runtime DLL compiles its navigation overlay from a build-tree copy of the vendored
xc2_nav_overlay.cpp with the maintained runtime UI-language diff applied. This check reads the
production CMake wiring, runs the production patch function from cmake/windows_dll.cmake in a
temporary project, rejects a missing required input or Python interpreter, and compares the
generated output byte for byte with applying the diff through apply_upstream_patch.py. A direct
vendored source or an unpatched fallback fails the check.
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
PATCH = "targets/xc2ns2/native/patches/xc2_nav_overlay-ui-language.diff"
APPLIER = "targets/xc2ns2/native/apply_upstream_patch.py"
VENDOR_SOURCE = "vendor/xc2/src/xc2_nav_overlay.cpp"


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


def check_windows_cmake_wiring(cmake_text: str, helper_text: str) -> None:
    win32_start = cmake_text.find("if(WIN32 AND TARGET nxrt_gfx AND NXRT_BUILD_GAMES)")
    if win32_start < 0:
        raise AssertionError("CMakeLists.txt lost the Windows runtime DLL block")
    if VENDOR_SOURCE in cmake_text:
        raise AssertionError("CMakeLists.txt compiles the vendored xc2_nav_overlay.cpp directly")

    source_call = re.search(
        r"(?m)^[ \t]*nxrt_xc2_nav_source\(\s*([A-Za-z_][A-Za-z0-9_]*)\s*\)[ \t]*(?:#.*)?$",
        cmake_text,
    )
    if source_call is None:
        raise AssertionError("CMakeLists.txt does not call nxrt_xc2_nav_source for the Windows xc2_rt target")
    variable = source_call.group(1)
    call_start = source_call.start()
    if call_start < win32_start:
        raise AssertionError("nxrt_xc2_nav_source is called before the Windows runtime DLL block")

    add_start, _, add_call = balanced_call(cmake_text, "nxrt_add_runtime_dll(xc2_rt")
    if call_start > add_start:
        raise AssertionError("nxrt_xc2_nav_source is called after nxrt_add_runtime_dll(xc2_rt)")
    xc2_block = cmake_text.rfind('if("xc2ns2" IN_LIST NXRT_GAMES)', win32_start, call_start)
    if xc2_block < win32_start:
        raise AssertionError("nxrt_xc2_nav_source is outside the xc2ns2 runtime DLL block")

    sources = re.search(r"\bSOURCES\b(.*?)\bLIBRARIES\b", add_call, re.S)
    if sources is None:
        raise AssertionError("nxrt_add_runtime_dll(xc2_rt) has no SOURCES list")
    if f"${{{variable}}}" not in sources.group(1):
        raise AssertionError("xc2_rt SOURCES does not use the generated navigation source ${%s}" % variable)
    if "xc2_nav_overlay.cpp" in sources.group(1):
        raise AssertionError("xc2_rt SOURCES names a navigation source file directly instead of the generated one")

    function_start = re.search(r"function\(\s*nxrt_xc2_nav_source\b", helper_text)
    if function_start is None:
        raise AssertionError("cmake/windows_dll.cmake lost nxrt_xc2_nav_source")
    function_end = helper_text.find("endfunction()", function_start.end())
    if function_end < 0:
        raise AssertionError("nxrt_xc2_nav_source has no endfunction()")
    helper = helper_text[function_start.start() : function_end]
    for required in (
        "vendor/xc2/src/xc2_nav_overlay.cpp",
        "patches/xc2_nav_overlay-ui-language.diff",
        "targets/xc2ns2/native/apply_upstream_patch.py",
    ):
        if required not in helper:
            raise AssertionError("nxrt_xc2_nav_source no longer requires %s" % required)
    find_python = re.search(r"find_package\(\s*Python3\b([^)]*)\)", helper)
    if find_python is None:
        raise AssertionError("nxrt_xc2_nav_source does not require a Python interpreter")
    python_args = find_python.group(1)
    if "QUIET" in python_args:
        raise AssertionError("nxrt_xc2_nav_source still searches for Python optionally")
    if not re.search(r"\bREQUIRED\b", python_args):
        raise AssertionError("nxrt_xc2_nav_source does not require a Python interpreter")
    if not re.search(r"\bCOMPONENTS\b[^)]*\bInterpreter\b", python_args):
        raise AssertionError("nxrt_xc2_nav_source does not request the Python interpreter component")
    if "FATAL_ERROR" not in helper:
        raise AssertionError("nxrt_xc2_nav_source does not stop the build on a missing input")
    if "Python3_Interpreter_FOUND" in helper or "message(STATUS" in helper:
        raise AssertionError("nxrt_xc2_nav_source still has a vendored-source fallback")
    if re.search(r'set\(\s*\$\{out\}\s+"\$\{_src\}"', helper):
        raise AssertionError("nxrt_xc2_nav_source still returns the vendored source")
    if "add_custom_command" not in helper:
        raise AssertionError("nxrt_xc2_nav_source does not generate the patched source")


def expect(condition: bool, message: str, results: list[str]) -> None:
    if not condition:
        raise AssertionError(message)
    results.append(message)


def create_fixture(fixture: pathlib.Path, copies: dict[str, pathlib.Path]) -> None:
    for relative, original in copies.items():
        destination = fixture / relative
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(original, destination)
    (fixture / "CMakeLists.txt").write_text(
        "cmake_minimum_required(VERSION 3.25)\n"
        "project(nxrt_xc2_nav_source_contract LANGUAGES NONE)\n"
        "include(cmake/windows_dll.cmake)\n"
        "nxrt_xc2_nav_source(_nav)\n"
        'file(GENERATE OUTPUT "${CMAKE_BINARY_DIR}/generated-path.txt" CONTENT "${_nav}\\n")\n'
        'add_custom_target(nxrt_xc2_nav_source_contract ALL DEPENDS "${_nav}")\n',
        encoding="utf-8",
    )


def configure_fixture(
    cmake: str,
    fixture: pathlib.Path,
    build: pathlib.Path,
    extra: list[str] | None = None,
) -> tuple[int, str]:
    command = [cmake, "-S", str(fixture), "-B", str(build)]
    ninja = shutil.which("ninja")
    if ninja is not None:
        command += ["-G", "Ninja"]
    command += ["-DCMAKE_BUILD_TYPE=Release"]
    if extra:
        command += extra
    return run_command(command)


def main() -> int:
    cmake = shutil.which("cmake")
    if cmake is None:
        raise AssertionError("cmake is not on PATH")
    python = sys.executable

    cmake_text = (RUNTIME / "CMakeLists.txt").read_text(encoding="utf-8")
    helper_text = (RUNTIME / "cmake" / "windows_dll.cmake").read_text(encoding="utf-8")
    check_windows_cmake_wiring(cmake_text, helper_text)

    source = RUNTIME / VENDOR_SOURCE
    patch = RUNTIME / PATCH
    applier = RUNTIME / APPLIER
    for path in (source, patch, applier, RUNTIME / "cmake/windows_dll.cmake"):
        if not path.is_file():
            raise AssertionError("missing input: %s" % path)

    results: list[str] = []
    expect(True, "Windows CMake wiring uses nxrt_xc2_nav_source and requires its inputs", results)

    copies = {
        "cmake/windows_dll.cmake": RUNTIME / "cmake/windows_dll.cmake",
        VENDOR_SOURCE: source,
        PATCH: patch,
        APPLIER: applier,
    }

    with tempfile.TemporaryDirectory(prefix="nxrt-xc2-windows-nav-") as temp_name:
        temp = pathlib.Path(temp_name)
        fixture = temp / "fixture"
        create_fixture(fixture, copies)
        build = temp / "build"
        rc, output = configure_fixture(cmake, fixture, build)
        if rc != 0:
            raise AssertionError("CMake configure failed (%d):\n%s" % (rc, output))
        rc, output = run_command([cmake, "--build", str(build), "--target", "nxrt_xc2_nav_source_contract"])
        if rc != 0:
            raise AssertionError("CMake build of the generated navigation source failed (%d):\n%s" % (rc, output))

        generated_path = pathlib.Path((build / "generated-path.txt").read_text(encoding="utf-8").strip()).resolve()
        expect(
            generated_path == (build / "xc2_upstream" / "xc2_nav_overlay.cpp").resolve(),
            "Windows navigation source is generated under the build tree",
            results,
        )
        expect(generated_path.is_file(), "generated Windows navigation source exists", results)
        expect(generated_path != source.resolve(), "generated Windows navigation source is not the vendored file", results)

        expected = temp / "expected.cpp"
        rc, output = run_command(
            [python, "-B", str(applier), "--source", str(source), "--patch", str(patch), "--output", str(expected)]
        )
        if rc != 0:
            raise AssertionError("independent navigation patch application failed (%d):\n%s" % (rc, output))
        expect(
            generated_path.read_bytes() == expected.read_bytes(),
            "Windows build output equals the maintained navigation patch applied to the vendored source",
            results,
        )
        generated_text = generated_path.read_text(encoding="utf-8")
        expect(
            "nxrt::ui::language()" in generated_text,
            "generated Windows navigation source keeps the runtime UI-language correction",
            results,
        )

        for label, relative in (
            ("the vendored source", VENDOR_SOURCE),
            ("the maintained patch", PATCH),
            ("the patch applier", APPLIER),
        ):
            case = temp / ("missing-" + pathlib.Path(relative).stem)
            case_fixture = case / "fixture"
            create_fixture(case_fixture, copies)
            (case_fixture / relative).unlink()
            rc, output = configure_fixture(cmake, case_fixture, case / "build")
            expect(rc != 0, "CMake configure fails when %s is missing" % label, results)

        disabled = temp / "python-disabled"
        create_fixture(disabled / "fixture", copies)
        rc, output = configure_fixture(
            cmake,
            disabled / "fixture",
            disabled / "build",
            ["-DCMAKE_DISABLE_FIND_PACKAGE_Python3=TRUE"],
        )
        expect(rc != 0, "CMake configure fails when the Python interpreter is unavailable", results)

    print("windows nav source: %d passed, 0 failed" % len(results))
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except AssertionError as error:
        print("FAIL: %s" % error, file=sys.stderr)
        sys.exit(1)
