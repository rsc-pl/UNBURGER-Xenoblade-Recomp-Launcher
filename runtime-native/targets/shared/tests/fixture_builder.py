#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Hermetic fixture runner for the four native boot builders.

Creates a synthetic repository, install and runtime build tree under a
temporary directory, copies the production builder and shared identity
scripts into it, and drives the builder with a fake compiler that records each
translation unit, link, archive command and manifest write. The manifest helper,
lifter driver, patch helper and runtime preparation are small stubs that model
the same input/output boundaries as the production tools.
"""
from __future__ import annotations

import hashlib
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True

REPO = pathlib.Path(__file__).resolve().parents[4]
SHARED = REPO / "runtime-native/targets/shared"
SHARED_FILES = [
    "codegen_signature.sh",
    "build_identity_lib.py",
    "write_build_identity.py",
    "elf_identity.py",
    "pe_identity.py",
    "parallel_jobs.sh",
    "native_manifest_lib.py",
]
sys.path.insert(0, str(SHARED))
import native_manifest_lib as NM  # noqa: E402

TITLE_CONFIG = {
    "xc1de": {
        "id": "xc1de",
        "env": "XC1_INSTALL",
        "python_env": "XC1_PYTHON",
        "exe": "xc1_boot",
        "prefix": "xc1",
        "modules": ["rtld", "main", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "sdk"],
        "upstream": "vendor/xc3",
        "historical_files": 108,
        "complete_provenance": False,
        "lift_driver": True,
        "boot_relative": [
            ("target", "xc1_boot.cpp"),
            ("repo", "runtime-native/games/xc1de/xc1de_data.cpp"),
            ("repo", "runtime-native/games/xc1de/xc1de_core.cpp"),
            ("upstream", "src/x2_opus301.cpp"),
            ("upstream", "src/x2_audio301.cpp"),
        ],
        "app_sites": "app/xc1/sites",
        "config_target": "games/xc1de/config.py",
        "sites": ["sites-main.txt", "sites-rtld.txt", "sites-sdk.txt"],
    },
    "xc2ns2": {
        "id": "xc2ns2",
        "env": "XC2_INSTALL",
        "exefs_env": "XC2_EXEFS",
        "python_env": "XC2_PYTHON",
        "exe": "xc2_boot",
        "prefix": "xc2",
        "modules": ["rtld", "main", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "sdk"],
        "upstream": "vendor/xc2",
        "historical_files": 116,
        "complete_provenance": True,
        "lift_driver": False,
        "boot_relative": [
            ("upstream", "src/xc2_boot.cpp"),
            ("upstream", "src/x2_opus301.cpp"),
            ("upstream", "src/x2_audio301.cpp"),
            ("work", "src/xc2_nav_overlay.cpp"),
            ("upstream", "src/xc2_nav_mesh.cpp"),
            ("upstream", "src/xc2_party_overlay.cpp"),
            ("upstream", "src/xc2_party_switch.cpp"),
            ("upstream", "src/xc2_prompts.cpp"),
            ("upstream", "src/xc2_game_state.cpp"),
            ("upstream", "src/xc2_gfx_enhance.cpp"),
            ("upstream", "src/xc2_toon_grad.cpp"),
            ("upstream", "src/xc2_wardrobe.cpp"),
            ("upstream", "src/voice/xc2_voice_db.cpp"),
            ("upstream", "src/voice/xc2_voice_director.cpp"),
            ("upstream", "src/voice/xc2_voice_hooks.cpp"),
            ("upstream", "src/voice/xc2_voice_overlay.cpp"),
            ("upstream", "src/voice/xc2_voice_renderer.cpp"),
            ("repo", "runtime-native/games/xc2ns2/xc2ns2_data.cpp"),
            ("repo", "runtime-native/games/xc2ns2/xc2ns2_core.cpp"),
            ("target", "boot_compat.cpp"),
        ],
        "app_sites": "app/xc2/sites",
        "config_target": None,
        "sites": ["sites-main.txt", "sites-rtld.txt", "sites-sdk.txt"],
        "manifest": True,
    },
    "xc3ns2": {
        "id": "xc3ns2",
        "env": "XC3_INSTALL",
        "exefs_env": "XC3_EXEFS",
        "python_env": "XC3_PYTHON",
        "exe": "xc3_boot",
        "prefix": "xc3",
        "modules": ["rtld", "main", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "sdk"],
        "upstream": "vendor/xc3",
        "historical_files": 151,
        "complete_provenance": True,
        "lift_driver": True,
        "boot_relative": [
            ("upstream", "src/xc3_boot.cpp"),
            ("upstream", "src/xc3_fixes.cpp"),
            ("upstream", "src/x2_audio301.cpp"),
            ("upstream", "src/x2_opus301.cpp"),
            ("repo", "runtime-native/games/xc3ns2/xc3ns2_data.cpp"),
            ("repo", "runtime-native/games/xc3ns2/xc3ns2_core.cpp"),
            ("repo", "runtime-native/games/xc3ns2/xc3ns2_game.cpp"),
        ],
        "app_sites": "app/xc3/sites",
        "config_target": "games/xc3ns2/config.py",
        "sites": ["sites-main.txt", "sites-rtld.txt", "sites-sdk.txt", "sites-subsdk0.txt", "sites-subsdk1.txt", "sites-subsdk2.txt", "sites-subsdk3.txt"],
        "manifest": True,
        "lift_state": True,
        "patched_boot": True,
    },
    "xcxns2": {
        "id": "xcxns2",
        "env": "XCX_INSTALL",
        "exefs_env": "XCX_EXEFS",
        "python_env": "XCX_PYTHON",
        "exe": "xcx_boot",
        "prefix": "xcx",
        "modules": ["rtld", "main", "subsdk0", "sdk"],
        "upstream": "vendor/xc3",
        "historical_files": 139,
        "complete_provenance": False,
        "lift_driver": True,
        "boot_relative": [
            ("target", "xcx_boot.cpp"),
            ("upstream", "src/x2_opus301.cpp"),
            ("upstream", "src/x2_audio301.cpp"),
        ],
        "app_sites": "app/xcx/sites",
        "config_target": "games/xcxns2/config.py",
        "sites": ["sites-main.txt", "sites-rtld.txt", "sites-sdk.txt"],
    },
}


def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def write_executable(path: pathlib.Path, text: str) -> None:
    path.write_text(text, encoding="utf-8")
    path.chmod(0o755)


FAKE_COMPILER = r'''#!{python}
import hashlib, os, pathlib, struct, sys

args = sys.argv[1:]
if args and args[0] == "--version":
    print(os.environ.get("FAKE_CXX_VERSION", "fixture-clang 23.1.7"))
    sys.exit(0)
if args and args[0] == "-dumpmachine":
    print("x86_64-fixture-linux-gnu")
    sys.exit(0)
if args and args[0] == "-dM":
    print("#define __x86_64__ 1\n#define __LP64__ 1")
    sys.exit(0)

compile_flag = False
out = ""
dep = ""
src = ""
i = 0
while i < len(args):
    arg = args[i]
    if arg == "-c":
        compile_flag = True
    elif arg == "-o":
        out = args[i + 1]
        i += 1
    elif arg == "-MF":
        dep = args[i + 1]
        i += 1
    elif arg.endswith(".cpp"):
        src = arg
    i += 1

if compile_flag:
    import time
    started = time.time()
    log = os.environ.get("FAKE_COMPILE_LOG")
    if log:
        with open(log, "a", encoding="utf-8") as handle:
            handle.write(src + "\n")
    fail = os.environ.get("FAKE_FAIL_COMPILE", "")
    if fail and (fail == "all" or os.path.basename(src) == fail):
        sys.stderr.write("fake compiler failure: " + src + "\n")
        sys.exit(1)
    sleep_s = os.environ.get("FAKE_COMPILE_SLEEP", "")
    if sleep_s:
        time.sleep(float(sleep_s))
    h = hashlib.sha256()
    h.update(os.environ.get("FAKE_CXX_VERSION", "fixture-clang 23.1.7").encode())
    for idx, arg in enumerate(args):
        if idx > 0 and args[idx - 1] in ("-o", "-MF"):
            continue
        if arg in ("-o", "-MF", "-c"):
            continue
        if os.path.isfile(arg):
            h.update(arg.encode())
            h.update(pathlib.Path(arg).read_bytes())
        else:
            h.update(arg.encode())
    header = os.environ.get("FAKE_HEADER")
    header_only = os.environ.get("FAKE_HEADER_ONLY", "")
    headers = []
    j = 0
    while j < len(args):
        if args[j] in ("-include", "-imacros") and j + 1 < len(args):
            headers.append(args[j + 1])
            j += 2
            continue
        if args[j].startswith("-I"):
            candidate = pathlib.Path(args[j][2:]) / "nxrecomp" / "ctx.h"
            if candidate.is_file():
                headers.append(str(candidate))
        j += 1
    if header:
        if header_only:
            if header_only in src:
                headers.append(header)
        elif "/build/lift/" not in src:
            headers.append(header)
    headers = [p for p in headers if os.path.isfile(p)]
    for path in headers:
        h.update(path.encode())
        h.update(pathlib.Path(path).read_bytes())
    pathlib.Path(out).write_text("OBJ " + h.hexdigest() + "\n", encoding="utf-8")
    if dep:
        prereqs = [src] + headers
        lines = [out + ": " + " ".join(prereqs) + "\n"]
        for path in prereqs:
            lines.append(path + ":\n")
        pathlib.Path(dep).write_text("".join(lines), encoding="utf-8")
    events = os.environ.get("FAKE_COMPILE_EVENTS")
    if events:
        import json
        with open(events, "a", encoding="utf-8") as handle:
            handle.write(json.dumps({"src": src, "start": started, "end": time.time(), "pid": os.getpid()}) + "\n")
else:
    fail = os.environ.get("FAKE_FAIL_LINK", "")
    if fail:
        sys.stderr.write("fake linker failure\n")
        sys.exit(1)
    link_log = os.environ.get("FAKE_LINK_LOG")
    if link_log:
        with open(link_log, "a", encoding="utf-8") as handle:
            handle.write("link\n")
    h = hashlib.sha256()
    h.update(os.environ.get("FAKE_CXX_VERSION", "fixture-clang 23.1.7").encode())
    i = 0
    while i < len(args):
        arg = args[i]
        if arg == "-o" or arg == "-Wl,-Map=":
            i += 2
            continue
        if arg.startswith("-Wl,-Map="):
            pathlib.Path(arg[len("-Wl,-Map="):]).write_text("map\n", encoding="utf-8")
            i += 1
            continue
        if arg == "-Wl,-Map=":
            i += 1
            continue
        if os.path.isfile(arg):
            h.update(os.path.basename(arg).encode())
            h.update(pathlib.Path(arg).read_bytes())
        else:
            h.update(arg.encode())
        i += 1
    if out:
        bid = h.digest()[:20]
        def note(ntype, desc):
            name = b"GNU\0"
            body = struct.pack("<III", len(name), len(desc), ntype) + name
            while len(body) % 4:
                body += b"\0"
            body += desc
            while len(body) % 4:
                body += b"\0"
            return body
        property_desc = struct.pack("<IIII", 0, 6, 1, 0)
        notes = note(5, property_desc) + note(3, bid)
        offset = 64
        shoff = offset + len(notes)
        data = bytearray(shoff + 64)
        data[:4] = b"\x7fELF"
        data[4] = 2
        data[5] = 1
        data[6] = 1
        struct.pack_into("<H", data, 16, 3)
        struct.pack_into("<H", data, 18, 62)
        struct.pack_into("<I", data, 20, 1)
        struct.pack_into("<Q", data, 40, shoff)
        struct.pack_into("<H", data, 52, 64)
        struct.pack_into("<H", data, 58, 64)
        struct.pack_into("<H", data, 60, 1)
        data[offset:offset + len(notes)] = notes
        struct.pack_into("<I", data, shoff + 4, 7)
        struct.pack_into("<Q", data, shoff + 24, offset)
        struct.pack_into("<Q", data, shoff + 32, len(notes))
        struct.pack_into("<Q", data, shoff + 48, 4)
        pathlib.Path(out).write_bytes(bytes(data))
'''

FAKE_LIFT = r'''#!{python}
import argparse, hashlib, json, os, pathlib, sys

parser = argparse.ArgumentParser()
parser.add_argument("--install", required=True)
parser.add_argument("--exefs", default="")
parser.add_argument("--jobs", default="1")
parser.add_argument("--force", action="store_true")
parser.add_argument("--module", action="append")
args = parser.parse_args()
install = pathlib.Path(args.install)
lift = install / "build" / "lift"
logs = install / "work" / "native" / "logs"
records_path = logs / "lift-records.json"
logs.mkdir(parents=True, exist_ok=True)
log = os.environ.get("FAKE_LIFT_LOG")
if log:
    with open(log, "a", encoding="utf-8") as handle:
        handle.write("invoke\n")
if os.environ.get("FAKE_FAIL_LIFT") == "1":
    sys.stderr.write("fake lift failure\n")
    sys.exit(1)
records = {}
if records_path.is_file():
    try:
        records = json.loads(records_path.read_text(encoding="utf-8"))
    except ValueError:
        records = {}
lifter = os.environ.get("FAKE_LIFTER_VERSION") or records.get("lifter") or "lifter-v1"
modules = records.get("modules") or {}
regenerate = os.environ.get("FAKE_LIFT_REGENERATE", "") == "1"
existing_dirs = {p.name for p in lift.iterdir() if p.is_dir()} if lift.is_dir() else set()
module_names = sorted(set(modules) | existing_dirs)
for name in module_names:
    directory = lift / name
    directory.mkdir(parents=True, exist_ok=True)
    entry = dict(modules.get(name) or {})
    if "input" not in entry:
        entry["input"] = hashlib.sha256(("input-" + name).encode()).hexdigest()
    cpp0 = directory / "c_0000.cpp"
    cpp1 = directory / "c_0001.cpp"
    base0 = "// generated %s\n" % name
    base1 = "// generated second %s\n" % name
    if regenerate:
        stamp = os.environ.get("FAKE_LIFT_STAMP", str(os.getpid()))
        cpp0.write_text("// regenerated %s %s\n" % (name, stamp), encoding="utf-8")
        if not cpp1.is_file():
            cpp1.write_text(base1, encoding="utf-8")
        entry["reused"] = False
    elif args.force or not cpp0.is_file() or not cpp1.is_file():
        cpp0.write_text(base0, encoding="utf-8")
        cpp1.write_text(base1, encoding="utf-8")
        entry["reused"] = False
    else:
        entry["reused"] = True
    entry["seconds"] = float(os.environ.get("FAKE_LIFT_SECONDS", "0")) + 0.125
    entry["functions"] = len(list(directory.glob("*.cpp")))
    entry["files"] = len(list(directory.glob("*.cpp")))
    modules[name] = entry
records = {
    "producer": "runtime-native/targets/%s/native/lift_native.py" % os.environ.get("FAKE_TITLE", "unknown"),
    "bucket": "0x40000",
    "lifter": lifter,
    "modules": modules,
}
records_path.write_text(json.dumps(records, indent=2, sort_keys=True) + "\n", encoding="utf-8")
print("LIFT_OK modules=%d" % len(modules))
'''


class Fixture:
    def __init__(self, title: str, provenance_mode: str | None = None):
        self.title = title
        self.cfg = dict(TITLE_CONFIG[title])
        self.work = pathlib.Path(tempfile.mkdtemp(prefix="nxrt-fixture-" + title + ".", dir=os.environ.get("TMPDIR", "/tmp")))
        self.root = self.work / "root"
        self.repo = self.root
        self.rt = self.root / "runtime-native"
        self.upstream = self.rt / self.cfg["upstream"]
        self.native = self.rt / "targets" / title / "native"
        self.install = self.root / "install"
        self.exefs = self.root / "exefs"
        self.runtime_build = self.root / "runtime-build"
        self.logs = self.work / "logs"
        self.bin = self.work / "bin"
        self.logs.mkdir(parents=True, exist_ok=True)
        self.bin.mkdir(parents=True, exist_ok=True)
        self.fake_cxx = self.work / "fake-cxx"
        self.env = dict(os.environ)
        self.base_env = None
        self.extra_env = {}
        self._setup(provenance_mode)

    def close(self) -> None:
        shutil.rmtree(self.work, ignore_errors=True)

    def _setup(self, provenance_mode: str | None) -> None:
        cfg = self.cfg
        dirs = [
            self.native / "patches",
            self.native / "sites",
            self.native / "games" / self.title,
            self.native / "windows_shim",
            self.rt / "include/nxrt",
            self.rt / "recomp/include/nxrecomp",
            self.rt / "src/gfx/play",
            self.rt / "games" / self.title,
            self.rt / "targets/shared",
            self.upstream / "src",
            self.upstream / "src/voice",
            self.exefs,
            self.runtime_build / "_deps/sdl3-build",
            self.install / "app/tools/python/Lib/site-packages/nxrecomp",
            self.install / cfg["app_sites"],
            self.install / "build/lift",
            self.install / "work/python-venv/bin",
            self.install / "work/native/logs",
            self.install / "build/native/lift",
            self.work / "home",
            self.work / "cache",
        ]
        if cfg.get("patched_boot"):
            dirs.append(self.install / "work/native/src")
        for directory in dirs:
            directory.mkdir(parents=True, exist_ok=True)
        shutil.copy2(REPO / f"runtime-native/targets/{self.title}/native/build_native_boot.sh", self.native / "build_native_boot.sh")
        if self.title == "xc3ns2":
            for patch_name in ("xc3_boot-shared-screenshot.diff", "xc3_boot-binding-engine-mouse.diff"):
                shutil.copy2(REPO / f"runtime-native/targets/xc3ns2/native/patches/{patch_name}", self.native / "patches" / patch_name)
        for name in SHARED_FILES:
            shutil.copy2(SHARED / name, self.rt / "targets/shared" / name)
        # Use the production canonical manifest writers for every title; wrap the real body so a
        # fixture failure injection can still abort the write.
        real_writer = self.native / "write_native_manifest_real.py"
        shutil.copy2(REPO / "runtime-native/targets" / self.title / "native" / "write_native_manifest.py", real_writer)
        (self.native / "write_native_manifest.py").write_text(
            "import os, runpy, sys\n"
            "if os.environ.get('FAKE_FAIL_MANIFEST') == '1':\n"
            "    raise SystemExit('fake manifest failure')\n"
            "here = os.path.dirname(os.path.abspath(__file__))\n"
            "runpy.run_path(os.path.join(here, 'write_native_manifest_real.py'), run_name='__main__')\n",
            encoding="utf-8",
        )
        os.symlink(sys.executable, self.install / "work/python-venv/bin/python")
        (self.install / "app/tools/python/Lib/site-packages/nxrecomp/program.py").write_text("# stub\n", encoding="utf-8")
        (self.rt / "recomp/include/nxrecomp/ctx.h").write_text("#pragma once\n#define NXRECOMP_ABI_VERSION 3\n// context\n", encoding="utf-8")
        (self.rt / "include/nxrt/abi.h").write_text("constexpr uint32_t kAbiVersion = 3;\n", encoding="utf-8")
        (self.rt / "include/nxrt/nvn_backend.h").write_text("#pragma once\n// backend fixture\n", encoding="utf-8")
        for site in cfg["sites"]:
            (self.native / "sites" / site).write_text("# fixture sites\n", encoding="utf-8")
        if cfg.get("config_target"):
            (self.native / cfg["config_target"]).write_text("# fixture config\n", encoding="utf-8")
        (self.native / "msvc_int64_compat.h").write_text("// fixture\n", encoding="utf-8")
        (self.native / "windows_shim/windows.h").write_text("// fixture\n", encoding="utf-8")
        (self.native / "apply_upstream_patch.py").write_text(
            "import argparse, filecmp, os, shutil\n"
            "p = argparse.ArgumentParser()\n"
            "p.add_argument('--source', required=True)\n"
            "p.add_argument('--patch', required=True)\n"
            "p.add_argument('--output', required=True)\n"
            "a = p.parse_args()\n"
            "if not os.path.exists(a.output) or not filecmp.cmp(a.source, a.output, shallow=False):\n"
            "    os.makedirs(os.path.dirname(a.output), exist_ok=True)\n"
            "    shutil.copyfile(a.source, a.output)\n",
            encoding="utf-8",
        )
        (self.native / "patch_nxrecomp.py").write_text("import sys\nsys.exit(0)\n", encoding="utf-8")
        for patch in ("xc2_nav_overlay-ui-language.diff", "xc3_boot-shared-screenshot.diff", "xc3_boot-binding-engine-mouse.diff", "nxrecomp-bounded-discovery.diff"):
            p = self.native / "patches" / patch
            if not p.exists():
                p.write_text("", encoding="utf-8")
        if cfg["lift_driver"]:
            write_executable(self.native / "lift_native.py", FAKE_LIFT.replace("{python}", sys.executable))
        prepare_stub = '''managed_runtime_build_dir() { printf '%s\\n' "${NXRT_GFX_BUILD:-}"; }
runtime_build_dir() { printf '%s\\n' "${NXRT_GFX_BUILD:-}"; }
ngx_sdk_dir() { printf ''; }
ngx_sdk_present() { return 1; }
runtime_inputs_verdict() { RUNTIME_INPUT_FP=fixture; RUNTIME_INPUT_STALE=""; RUNTIME_INPUT_STALE_REASON=""; }
runtime_input_stale() { :; }
check_runtime_inputs() { exit 0; }
prepare_runtime_build() { :; }
NXRT_HOST_MEDIA_INCLUDES=(); NXRT_HOST_MEDIA_LDFLAGS=()
'''
        (self.rt / "targets/shared/prepare_runtime_build.sh").write_text(prepare_stub, encoding="utf-8")
        (self.rt / "targets/shared/runtime_freshness.sh").write_text("", encoding="utf-8")
        write_executable(self.fake_cxx, FAKE_COMPILER.replace("{python}", sys.executable))
        real_ar = shutil.which("ar")
        if not real_ar:
            raise RuntimeError("ar is required for the builder fixture")
        ar_log = self.logs / "ar.log"
        write_executable(
            self.bin / "ar",
            "#!/usr/bin/env bash\n"
            "set -euo pipefail\n"
            "printf '%s\\n' \"$*\" >> \"${FAKE_AR_LOG:-/dev/null}\"\n"
            "if [[ \"${FAKE_FAIL_ARCHIVE:-0}\" == 1 ]]; then echo 'fake archive failure' >&2; exit 1; fi\n"
            f"exec '{real_ar}' \"$@\"\n",
        )
        self.ar_log = ar_log
        # Generated lift sources: one C++ translation unit per module plus synthetic headers so the
        # generated trees reach the historical counts 108, 116, 151 and 139 files.
        total = cfg["historical_files"]
        module_count = len(cfg["modules"])
        china = []
        for module in cfg["modules"]:
            directory = self.install / "build/lift" / module
            directory.mkdir(parents=True, exist_ok=True)
            (directory / f"c_0000.cpp").write_text(f"// generated {module}\n", encoding="utf-8")
            (directory / f"c_0001.cpp").write_text(f"// generated second {module}\n", encoding="utf-8")
            (directory / f"module_{module}.h").write_text(f"// header {module}\n", encoding="utf-8")
            china.append(directory)
        remaining = total - module_count * 3
        header_index = 0
        while remaining > 0:
            directory = china[header_index % module_count]
            (directory / f"shard_{header_index:04d}.h").write_text(f"// shard {header_index}\n", encoding="utf-8")
            header_index += 1
            remaining -= 1
        for module in cfg["modules"]:
            (self.exefs / module).write_text("", encoding="utf-8")
        app_sites = self.install / cfg["app_sites"]
        app_sites.mkdir(parents=True, exist_ok=True)
        for site in cfg["sites"]:
            (app_sites / site).write_text("# fixture sites\n", encoding="utf-8")
        if self.title in ("xc1de", "xcxns2"):
            staged = self.install / "build" / "exefs-patched"
            if staged.is_symlink() or staged.exists():
                if staged.is_dir() and not staged.is_symlink():
                    shutil.rmtree(staged)
                else:
                    staged.unlink()
            staged.symlink_to("../../exefs", target_is_directory=True)
        for archive in ("libnxrt_gfx.a", "libnxrt.a", "libnxrt_imgui.a", "libnxrt_volk.a", "libnxrt_tiling.a", "libnxrt_astc2bc7.a", "libnxrt_zstd.a", "_deps/sdl3-build/libSDL3.a"):
            (self.runtime_build / archive).write_text(f"archive {archive}\n", encoding="utf-8")
        for kind, rel in cfg["boot_relative"]:
            if kind == "target":
                base = self.native
            elif kind == "upstream":
                base = self.upstream
            elif kind == "repo":
                base = self.root
            else:
                base = self.install / "work/native"
            path = base / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(f"// fixture {rel}\n", encoding="utf-8")
        if self.title == "xc2ns2":
            source = self.upstream / "src/xc2_nav_overlay.cpp"
            source.write_text("// upstream nav overlay\n", encoding="utf-8")
        if self.title == "xc3ns2":
            source = self.upstream / "src/xc3_boot.cpp"
            source.write_text("// upstream xc3 boot\n", encoding="utf-8")
        # Lift records / manifest and pre-migration old-schema artifacts.
        fixture_sites = self.install / cfg["app_sites"]
        real_lift = NM.lift_inputs_hash(
            self.install / "app", self.exefs, fixture_sites, cfg["modules"]
        )
        records = {
            "producer": f"runtime-native/targets/{self.title}/native/lift_native.py",
            "bucket": "0x40000",
            "lifter": "lifter-v1",
            "modules": {
                module: {
                    "input": real_lift["modules"][module],
                    "reused": False,
                    "seconds": 1.0,
                    "files": 1,
                }
                for module in cfg["modules"]
            },
        }
        if cfg["lift_driver"]:
            (self.install / "work/native/logs/lift-records.json").write_text(json.dumps(records, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        if self.title == "xc2ns2":
            lift = real_lift
            manifest = {
                "version": 1,
                "lift": lift,
                "link": "unrelated-link-field",
                "abi": {"sha256": "unrelated-abi"},
                "artifact": {"sha256": "unrelated-artifact"},
            }
            (self.install / "build/install-manifest.json").write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        for module in cfg["modules"]:
            old_dir = self.install / "work/native/obj/lift" / module
            old_dir.mkdir(parents=True, exist_ok=True)
            (old_dir / "old.o").write_text("old object\n", encoding="utf-8")
        (self.install / "work/native/obj/boot").mkdir(parents=True, exist_ok=True)
        for module in cfg["modules"]:
            archive = self.install / "build/native/lift" / f"lib{cfg['prefix']}_{module}.a"
            stale = self.work / "stale.o"
            stale.write_text("stale member\n", encoding="utf-8")
            subprocess.run([real_ar, "rcs", str(archive), str(stale)], check=True)
        if self.title == "xc3ns2":
            (self.install / "work/native/obj/lift.flags").write_text("d4e5f40bba2cbd35\n", encoding="utf-8")
        self.provenance_mode = provenance_mode
        self.write_provenance(provenance_mode)

    def identity_tool(self, *args: str) -> str:
        command = [sys.executable, "-B", str(self.rt / "targets/shared/build_identity_lib.py"), *args]
        result = subprocess.run(command, text=True, capture_output=True, check=True)
        return result.stdout.strip()

    def generated_root_inventory(self) -> dict:
        return json.loads(self.identity_tool(
            "root-inventory", "--dir", str(self.install / "build/lift"),
            "--rt", str(self.rt), "--install", str(self.install),
            "--runtime-build", str(self.runtime_build), "--query", "json",
        ))

    def write_provenance(self, mode: str | None) -> None:
        path = self.install / "work/native/logs/lift-provenance.json"
        if mode is None:
            mode = "complete" if self.cfg["complete_provenance"] else "incomplete"
        if mode == "none":
            if path.exists():
                path.unlink()
            return
        if mode == "complete":
            inventory = self.generated_root_inventory()
            document = {
                "schema": "nxrt.lift-provenance/1",
                "title": self.title,
                "complete": True,
                "tree": {
                    "files": inventory["count"],
                    "sha256": inventory["digest"],
                    "files_list": inventory["files"],
                },
            }
        elif mode == "incomplete":
            main = self.install / "build/lift/main/c_0000.cpp"
            document = {
                "schema": "nxrt.lift-provenance/1",
                "title": self.title,
                "complete": False,
                "main_cpp_sha256": sha256_file(main),
                "observed_files": self.cfg["historical_files"],
            }
        else:
            raise ValueError("unknown provenance mode: " + mode)
        path.write_text(json.dumps(document, indent=2, sort_keys=True) + "\n", encoding="utf-8")

    def base_environment(self) -> dict:
        env = dict(self.env)
        for key in ("XC2_AGENT_JOBS", "CMAKE_BUILD_PARALLEL_LEVEL", "NXRT_BUILD_JOBS", "NXRT_LIFT_JOBS"):
            env.pop(key, None)
        env.update({
            self.cfg["env"]: str(self.install),
            self.cfg["python_env"]: str(self.install / "work/python-venv/bin/python"),
            "CXX": str(self.fake_cxx),
            "LIFT_JOBS": "1",
            "NXRT_GFX_BUILD": str(self.runtime_build),
            "FAKE_HEADER": str(self.rt / "include/nxrt/nvn_backend.h"),
            "FAKE_COMPILE_LOG": str(self.logs / "compile.log"),
            "FAKE_COMPILE_EVENTS": str(self.logs / "events.log"),
            "FAKE_LINK_LOG": str(self.logs / "link.log"),
            "FAKE_LIFT_LOG": str(self.logs / "lift.log"),
            "FAKE_AR_LOG": str(self.ar_log),
            "FAKE_TITLE": self.title,
            "HOME": str(self.work / "home"),
            "XDG_CACHE_HOME": str(self.work / "cache"),
            "TMPDIR": str(self.work / "tmp"),
            "PATH": str(self.bin) + os.pathsep + env.get("PATH", ""),
            "PYTHONDONTWRITEBYTECODE": "1",
        })
        (self.work / "tmp").mkdir(exist_ok=True)
        if self.cfg.get("exefs_env"):
            env[self.cfg["exefs_env"]] = str(self.exefs)
        if self.title == "xc1de":
            env["XC1_EXEFS"] = str(self.exefs)
        return env

    def run(self, extra_env: dict | None = None, expect_success: bool = True, cwd: pathlib.Path | None = None) -> dict:
        for log in ("compile.log", "link.log", "lift.log", "ar.log", "events.log"):
            path = self.logs / log
            if path.exists():
                path.write_text("", encoding="utf-8")
            else:
                path.write_text("", encoding="utf-8")
        env = self.base_environment()
        env.update(self.extra_env)
        if extra_env:
            env.update(extra_env)
        for key in ("XC2_AGENT_JOBS", "CMAKE_BUILD_PARALLEL_LEVEL", "NXRT_BUILD_JOBS", "NXRT_LIFT_JOBS", "LIFT_JOBS"):
            if extra_env and key in extra_env and extra_env[key] is None:
                env.pop(key, None)
        env = {key: value for key, value in env.items() if value is not None}
        command = ["bash", str(self.native / "build_native_boot.sh")]
        if extra_env and extra_env.get("FIXTURE_ARGS"):
            command += [extra_env["FIXTURE_ARGS"]]
        result = subprocess.run(
            command,
            cwd=str(cwd or self.install),
            env=env,
            text=True,
            capture_output=True,
            timeout=180,
        )
        log = self.logs / "compile.log"
        compiles = log.read_text(encoding="utf-8").splitlines() if log.is_file() else []
        link_log = self.logs / "link.log"
        links = link_log.read_text(encoding="utf-8").splitlines() if link_log.is_file() else []
        lift_log = self.logs / "lift.log"
        lift_calls = lift_log.read_text(encoding="utf-8").splitlines() if lift_log.is_file() else []
        ar_log = self.ar_log
        ar_calls = ar_log.read_text(encoding="utf-8").splitlines() if ar_log.is_file() else []
        events = []
        events_path = self.logs / "events.log"
        if events_path.is_file():
            for line in events_path.read_text(encoding="utf-8").splitlines():
                if line.strip():
                    try:
                        events.append(json.loads(line))
                    except ValueError:
                        pass
        if expect_success and result.returncode != 0:
            raise AssertionError(
                "builder failed with %d\nstdout:\n%s\nstderr:\n%s"
                % (result.returncode, result.stdout[-4000:], result.stderr[-4000:])
            )
        return {
            "rc": result.returncode,
            "stdout": result.stdout,
            "stderr": result.stderr,
            "compiles": compiles,
            "boot_compiles": [line for line in compiles if "/build/lift/" not in line],
            "lift_compiles": [line for line in compiles if "/build/lift/" in line],
            "links": links,
            "lift_calls": lift_calls,
            "ar_calls": ar_calls,
            "compile_events": events,
            "env": env,
        }

    def diagnostic(self, option: str, extra_env: dict | None = None) -> subprocess.CompletedProcess:
        env = self.base_environment()
        env.update(self.extra_env)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            ["bash", str(self.native / "build_native_boot.sh"), option],
            cwd=str(self.install),
            env=env,
            text=True,
            capture_output=True,
            timeout=120,
        )

    def build_identity(self) -> dict:
        return json.loads((self.install / "work/native/build-identity.json").read_text(encoding="utf-8"))

    def state(self) -> dict:
        return json.loads((self.install / "work/native/obj/state.json").read_text(encoding="utf-8"))

    def module_marker(self, module: str) -> dict:
        return json.loads((self.install / "work/native/obj/lift" / module / ".generated-source").read_text(encoding="utf-8"))

    def snapshot_tree(self, paths: list[pathlib.Path]) -> dict:
        result = {}
        for base in paths:
            if base.is_file():
                result[str(base)] = (sha256_file(base), base.stat().st_mtime_ns)
            elif base.is_dir():
                for path in sorted(base.rglob("*")):
                    if path.is_file():
                        result[str(path)] = (sha256_file(path), path.stat().st_mtime_ns)
        return result
