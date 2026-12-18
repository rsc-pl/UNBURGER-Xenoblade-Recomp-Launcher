#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Lift one title's ExeFS modules for the native Windows Setup.

The Windows engine stages the managed Python payload at ``<install>/app`` and this driver runs
from that payload. It is the same ``lift_module`` call the per-title Linux drivers make, with the
title's module bases, site list and game config, so the generated C++ is the same shape the
runtime was built against.

Inputs (read-only): the ``--exefs`` tree (``build/exefs-patched`` while an ExeFS code patch is
active, otherwise ``<install>/exefs``), the ``--sites`` directory and the installed ``nxrecomp``.
Outputs: ``<install>/build/lift/<module>/`` and
``<install>/work/native-windows/state/lift-records.json``. Nothing is executed from the game
dump and no bytecode is written into the payload.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import sys
import time
from pathlib import Path

sys.dont_write_bytecode = True

TITLES = {
    "xb2": {
        "game": "xc2ns2",
        "modules": ("main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld"),
        "bases": {
            "main": 0x7100000000,
            "sdk": 0x7500000000,
            "subsdk0": 0x7600000000,
            "subsdk1": 0x7640000000,
            "subsdk2": 0x7680000000,
            "subsdk3": 0x76C0000000,
            "rtld": 0x7700000000,
        },
    },
    "xb3": {
        "game": "xc3ns2",
        "modules": ("main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld"),
        "bases": {
            "main": 0x7100000000,
            "sdk": 0x7500000000,
            "subsdk0": 0x7600000000,
            "subsdk1": 0x7640000000,
            "subsdk2": 0x7680000000,
            "subsdk3": 0x76C0000000,
            "rtld": 0x7700000000,
        },
    },
    "xb1": {
        "game": "xc1de",
        "modules": ("main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld"),
        "bases": {
            "main": 0x7100000000,
            "sdk": 0x7500000000,
            "subsdk0": 0x7600000000,
            "subsdk1": 0x7640000000,
            "subsdk2": 0x7680000000,
            "subsdk3": 0x76C0000000,
            "rtld": 0x7700000000,
        },
    },
    "xbx": {
        "game": "xcxns2",
        "modules": ("main", "sdk", "subsdk0", "rtld"),
        "bases": {
            "main": 0x7100000000,
            "sdk": 0x7500000000,
            "subsdk0": 0x7600000000,
            "rtld": 0x7700000000,
        },
    },
}
BUCKET = 0x40000


def sha256_of(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def lifter_fingerprint(package: Path) -> str:
    h = hashlib.sha256()
    for path in sorted(package.rglob("*.py")):
        h.update(path.relative_to(package).as_posix().encode("utf-8"))
        h.update(b"\0")
        h.update(sha256_of(path).encode("ascii"))
        h.update(b"\n")
    return h.hexdigest()


def find_package(app: Path) -> Path:
    candidate = app / "tools" / "python" / "Lib" / "site-packages" / "nxrecomp"
    if (candidate / "program.py").is_file():
        return candidate
    raise SystemExit("lift: no installed nxrecomp package under %s" % app)


def import_root(package: Path, install: Path) -> Path:
    """An import root exposing only `nxrecomp` and its sibling `games` directory.

    `nxrecomp.config.load_game` resolves `games/<name>/config.py` beside the package. On Linux
    the per-title drivers link those two directories into `<install>/work`; a Windows process
    cannot create a directory link without a privilege, so this driver copies them once and
    reuses the copy while the source paths stay the same.
    """
    root = install / "work" / "native-windows" / "python-import"
    root.mkdir(parents=True, exist_ok=True)
    marker = root / ".source.json"
    sources = {"nxrecomp": str(package), "games": str(package.parent / "games")}
    try:
        previous = json.loads(marker.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        previous = None
    reusable = previous == sources
    for name, target in (("nxrecomp", package), ("games", package.parent / "games")):
        link = root / name
        if reusable and link.exists():
            continue
        if link.is_symlink() or link.exists():
            if link.is_dir() and not link.is_symlink():
                shutil.rmtree(link)
            else:
                link.unlink()
        try:
            os.symlink(target, link, target_is_directory=True)
        except OSError:
            shutil.copytree(target, link)
    marker.write_text(json.dumps(sources, indent=2) + "\n", encoding="utf-8")
    return root


def file_fingerprint_fast(path: Path) -> str:
    size = path.stat().st_size
    if size <= 262144:
        return "%d:%s" % (size, sha256_of(path))
    h = hashlib.sha256()
    with path.open("rb") as f:
        h.update(f.read(65536))
        f.seek(max(0, size - 65536))
        h.update(f.read(65536))
    return "%d:%s" % (size, h.hexdigest())


def lifted_inputs(exefs: Path, sites: Path, module: str) -> str:
    h = hashlib.sha256()
    h.update(file_fingerprint_fast(exefs / module).encode("ascii"))
    h.update(b"\n")
    site_file = sites / ("sites-%s.txt" % module)
    if site_file.is_file():
        h.update(sha256_of(site_file).encode("ascii"))
    return h.hexdigest()


def done(path: Path, module: str) -> bool:
    d = path / module
    return (d / ("module_%s.cpp" % module)).is_file() and d.is_dir()


def bounded_jobs(requested: int) -> int:
    if requested > 0:
        return max(1, min(32, requested))
    for name in ("LIFT_JOBS", "XC2_AGENT_JOBS", "NXRT_LIFT_JOBS"):
        value = os.environ.get(name, "")
        if value.isdigit() and int(value) >= 1:
            return max(1, min(32, int(value)))
    cpus = os.cpu_count() or 4
    return max(1, min(32, cpus - 1 if cpus > 1 else 1))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--install", required=True)
    parser.add_argument("--exefs", required=True)
    parser.add_argument("--sites", required=True)
    parser.add_argument("--game", required=True, choices=sorted(TITLES))
    parser.add_argument("--jobs", type=int, default=0)
    parser.add_argument("--force", action="store_true")
    args = parser.parse_args()

    spec = TITLES[args.game]
    install = Path(args.install).resolve()
    app = install / "app"
    exefs = Path(args.exefs).resolve()
    sites = Path(args.sites).resolve()
    modules = spec["modules"]
    lift = install / "build" / "lift"
    package = find_package(app)

    if not (sites / "sites-main.txt").is_file():
        raise SystemExit("lift: %s has no sites-main.txt; the site list is part of the payload" % sites)
    for module in modules:
        if not (exefs / module).is_file():
            raise SystemExit(
                "lift: missing %s; apply the ExeFS translation before the lift" % module
            )

    root = import_root(package, install)
    sys.path.insert(0, str(root))
    from nxrecomp.program import lift_module  # noqa: E402

    jobs = bounded_jobs(args.jobs)
    print("-- lift jobs: %d" % jobs)
    lifter = lifter_fingerprint(package)
    records_path = install / "work" / "native-windows" / "state" / "lift-records.json"
    try:
        previous = json.loads(records_path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        previous = {}
    previous_modules = previous.get("modules") or {}
    same_lifter = previous.get("lifter") == lifter
    records = {
        "producer": "launcher/windows_lift.py",
        "bucket": "0x%x" % BUCKET,
        "game": spec["game"],
        "lifter": lifter,
        "modules": {},
    }
    pending = []
    for module in modules:
        want = lifted_inputs(exefs, sites, module)
        prior = previous_modules.get(module) or {}
        reusable = (
            not args.force
            and done(lift, module)
            and same_lifter
            and prior.get("input") == want
        )
        if reusable:
            print("%s: already lifted" % module)
            records["modules"][module] = dict(prior, reused=True)
            continue
        pending.append((module, want))

    total_instr = 0
    for module, want in pending:
        if done(lift, module) and not args.force:
            print("%s: re-lifting" % module)
        site_file = sites / ("sites-%s.txt" % module)
        lift_spec = {
            "kind": "nso",
            "path": str(exefs / module),
            "base": spec["bases"][module],
            "name": module,
            "game": spec["game"],
            "patches": None,
            "sites": str(site_file) if site_file.is_file() else None,
            "census": None,
            "counters": None,
            "fps_sites": None,
            "index": None,
        }
        print("lift %s (base 0x%x, bucket 0x%x)" % (module, spec["bases"][module], BUCKET))
        started = time.time()
        out = lift / module
        out.mkdir(parents=True, exist_ok=True)
        result = lift_module(lift_spec, str(out), jobs=jobs, bucket=BUCKET)
        elapsed = time.time() - started
        total_instr += result["instructions"]
        records["modules"][module] = {
            "reused": False,
            "input": want,
            "functions": result["functions"],
            "files": len(result["files"]),
            "instructions": result["instructions"],
            "not_translated": result["not_translated"],
            "seconds": round(elapsed, 1),
        }
        print(
            "  %s: %d functions, %d files, %d instructions, %d not translated (%.1fs)"
            % (
                module,
                result["functions"],
                len(result["files"]),
                result["instructions"],
                result["not_translated"],
                elapsed,
            )
        )

    records_path.parent.mkdir(parents=True, exist_ok=True)
    records_path.write_text(json.dumps(records, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print("wrote %s" % records_path)
    print("LIFT_OK modules=%d newly_lifted=%d instructions=%d" % (len(modules), len(pending), total_instr))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
