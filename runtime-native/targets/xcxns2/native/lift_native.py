#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Lift the four Xenoblade X (Switch 2 Edition) modules with the installed `nxrecomp` package.

The native target owns its lift because the shared payload has no XBX game config or site lists:
`build_native_boot.sh` installs `games/xcxns2/config.py` and `app/xcx/sites/*` beside the
payload's `nxrecomp`, then runs this driver. It is the same `lift_module` call the upstream engine
makes, with the XBX bases, site lists and game name, and it lifts only modules whose output is
missing or whose inputs changed.

The ExeFS is four modules - main, sdk, subsdk0, rtld - not the seven the Xenoblade 1/2/3 Switch 2
dumps carry. The loader order is rtld, main, subsdk0, sdk; the module index that orders the
generated code is main, sdk, subsdk0, rtld.

The lifter it imports is the *installed* one, so the lift cannot be produced by a different
lifter than the one the launcher's manifest describes.

Inputs (read-only): `<install>/build/exefs-patched/<module>`, `<install>/app/xcx/sites/`.
Outputs: `<install>/build/lift/<module>/` and `<install>/work/native/logs/lift-records.json`.
Nothing is executed from an archive or from a reference snapshot.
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

# The target's `config.py` sits in this source tree; importing it must not leave bytecode there.
sys.dont_write_bytecode = True

MODULES = ("main", "sdk", "subsdk0", "rtld")
BASES = {
    "main": 0x7100000000,
    "sdk": 0x7500000000,
    "subsdk0": 0x7600000000,
    "rtld": 0x7700000000,
}
BUCKET = 0x40000
GAME = "xcxns2"


def sha256_of(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def lifter_fingerprint(package: Path) -> str:
    """Fingerprint the whole installed lifter package, not just `program.py`.

    The translation rules live in `nxrecomp/lift/a64.py` as much as in `program.py`. Hashing only
    `program.py` would let a re-lift reuse generated C++ that a different set of rules produced -
    the one thing the lift reuse rule must never allow. The label is the package-relative path, so
    a file being added or removed also changes the fingerprint.
    """
    h = hashlib.sha256()
    for path in sorted(package.rglob("*.py")):
        h.update(path.relative_to(package).as_posix().encode("utf-8"))
        h.update(b"\0")
        h.update(sha256_of(path).encode("ascii"))
        h.update(b"\n")
    return h.hexdigest()


def partition_fingerprint(bucket: int, discovery: str) -> str:
    """The partition rule, so a changed bucket or discovery rule invalidates a lift.

    The bucket and the discovery rule decide which generated files exist and what each contains.
    The installed lifter package carries both values, so the package hash already covers them;
    this fingerprint records the pair in the reuse decision as well, and keeps the record readable.
    """
    return hashlib.sha256(
        ("bucket=0x%x\ndiscovery=%s\n" % (bucket, discovery)).encode("ascii")
    ).hexdigest()


def find_sites(app: Path) -> Path:
    for candidate in (app / "xcx" / "sites", app / "sites", app / "xcxns2" / "sites"):
        if (candidate / "sites-main.txt").is_file():
            return candidate
    raise SystemExit("lift: no sites-main.txt under %s; run build_native_boot.sh first" % app)


def find_package(app: Path) -> Path:
    for candidate in (
        app / "tools" / "python" / "Lib" / "site-packages" / "nxrecomp",
        app / "third_party" / "nxrecomp" / "recomp" / "nxrecomp",
    ):
        if (candidate / "program.py").is_file():
            return candidate
    raise SystemExit("lift: no installed nxrecomp package under %s" % app)


def file_fingerprint_fast(path: Path) -> str:
    """Upstream `lift::file_fingerprint_fast`/`native_artifacts::file_fingerprint`.

    Whole SHA-256 for a file up to 256 KiB, otherwise the first and last 64 KiB. The XBX modules
    are megabytes; this is the value `lift_inputs_hash` already records, so reuse is decided by
    the same bytes the manifest reports.
    """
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
    """The same per-module fingerprint `lift_inputs_hash` records in the manifest."""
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


def import_root(package: Path) -> Path:
    """An import root that exposes only `nxrecomp` and its sibling `games` directory.

    `nxrecomp.config.load_game` resolves `games/<name>/config.py` as a sibling of the package, but
    the install's `site-packages` also carries an `lz4`/`zstandard` copy that shadows the real
    wheels, so that directory must never be on `sys.path`. Putting the payload's package and
    `games` behind symlinks in `<install>/work` gives the engine exactly the shape the launcher's
    managed venv creates, and leaves capstone/lz4/zstandard to the interpreter that runs this
    script.
    """
    existing = None
    for ancestor in package.parents:
        candidate = ancestor / "work" / "python-venv" / "nxrecomp-path"
        if (candidate / "nxrecomp" / "program.py").is_file():
            existing = candidate
            break
    if existing is not None:
        return existing
    install = None
    for ancestor in package.parents:
        if (ancestor / "build" / "lift").is_dir() or (ancestor / "app").is_dir():
            install = ancestor
            break
    if install is None:
        raise SystemExit("lift: could not locate the install root above %s" % package)
    root = install / "work" / "xcx-lift-import"
    root.mkdir(parents=True, exist_ok=True)
    sources = {
        "nxrecomp": str(package.resolve()),
        "games": str((package.parent / "games").resolve()),
    }
    marker = root / ".sources.json"
    try:
        reusable = json.loads(marker.read_text(encoding="utf-8")) == sources
    except (OSError, ValueError):
        reusable = False
    for name, target in (
        ("nxrecomp", package.resolve()),
        ("games", (package.parent / "games").resolve()),
    ):
        link = root / name
        if link.is_symlink():
            if link.resolve() == target:
                continue
            link.unlink()
        elif link.exists():
            if reusable:
                continue
            if link.is_dir():
                shutil.rmtree(link)
            else:
                link.unlink()
        try:
            link.symlink_to(target, target_is_directory=True)
        except OSError:
            # A Windows process without the symlink privilege cannot create a directory link.
            # A copy exposes the same import shape and the payload is hash-verified first.
            shutil.copytree(target, link)
    marker.write_text(json.dumps(sources, indent=2) + "\n", encoding="utf-8")
    return root


def bounded_auto_jobs() -> tuple[int, str]:
    """Bounded lift worker count from effective CPUs and the 2 GiB/job memory budget."""
    try:
        cpus = len(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else (os.cpu_count() or 4)
    except OSError:
        cpus = os.cpu_count() or 4
    quota_note = ""
    try:
        text = Path("/sys/fs/cgroup/cpu.max").read_text(encoding="ascii").strip().split()
        if len(text) == 2 and text[0].isdigit() and text[1].isdigit() and int(text[1]) > 0:
            quota = max(1, (int(text[0]) + int(text[1]) - 1) // int(text[1]))
            if quota < cpus:
                cpus = quota
                quota_note = ", cgroup CPU quota"
    except OSError:
        pass
    if cpus > 1:
        cpus -= 1
    memory = 24 * 1024 * 1024 * 1024
    try:
        for line in Path("/proc/meminfo").read_text(encoding="ascii").splitlines():
            if line.startswith("MemAvailable:"):
                available = int(line.split()[1]) * 1024
                memory = min(memory, available)
                break
    except (OSError, ValueError, IndexError):
        pass
    for path in ("/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/memory/memory.limit_in_bytes"):
        try:
            value = Path(path).read_text(encoding="ascii").strip()
            if value.isdigit() and 0 < int(value) < (1 << 60):
                memory = min(memory, int(value))
                break
        except OSError:
            continue
    by_memory = max(1, min(32, memory // (2 * 1024 * 1024 * 1024)))
    jobs = max(1, min(32, cpus, by_memory))
    return jobs, "auto: %d effective CPU(s)%s, %.1f GiB memory budget at 2 GiB/job" % (
        cpus, quota_note, memory / (1024 * 1024 * 1024)
    )


def resolve_jobs(requested: int) -> tuple[int, str]:
    if requested > 0:
        return max(1, min(32, requested)), "explicit --jobs"
    for name in ("LIFT_JOBS", "XC2_AGENT_JOBS", "NXRT_LIFT_JOBS"):
        value = os.environ.get(name, "")
        if value.isdigit() and int(value) >= 1:
            return max(1, min(32, int(value))), "explicit %s" % name
    return bounded_auto_jobs()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--install", required=True, help="XBX install root (the module's own tree)")
    parser.add_argument("--jobs", type=int, default=0, help="worker processes (default: cores-1)")
    parser.add_argument("--force", action="store_true", help="re-lift every module")
    parser.add_argument(
        "--module", action="append", default=None, help="lift only this module (repeatable)"
    )
    args = parser.parse_args()

    install = Path(args.install).resolve()
    app = install / "app"
    exefs = install / "build" / "exefs-patched"
    lift = install / "build" / "lift"
    logs = install / "work" / "native" / "logs"
    package = find_package(app)
    sites = find_sites(app)

    modules = tuple(args.module) if args.module else MODULES
    for module in modules:
        if module not in MODULES:
            raise SystemExit("lift: unknown module %r" % module)
        if not (exefs / module).is_file():
            raise SystemExit("lift: missing %s; apply the IPS to the ExeFS first" % (exefs / module))

    sys.path.insert(0, str(import_root(package)))
    from nxrecomp.program import (  # noqa: E402
        PARTITION_BUCKET,
        PARTITION_DISCOVERY,
        lift_module,
    )
    bucket = PARTITION_BUCKET
    discovery = PARTITION_DISCOVERY

    jobs, jobs_reason = resolve_jobs(args.jobs)
    print("-- lift jobs: %d (%s)" % (jobs, jobs_reason))
    lifter = hashlib.sha256(
        (lifter_fingerprint(package) + partition_fingerprint(bucket, discovery)).encode("ascii")
    ).hexdigest()
    records_path = logs / "lift-records.json"
    previous = {}
    if records_path.is_file():
        try:
            previous = json.loads(records_path.read_text(encoding="utf-8"))
        except ValueError:
            previous = {}
    previous_modules = previous.get("modules") or {}
    # A lift is reused only when the lifter AND the module inputs are unchanged: a patched lifter
    # must never inherit output that a different lifter wrote.
    same_lifter = previous.get("lifter") == lifter
    records = {"producer": "runtime-native/targets/xcxns2/native/lift_native.py",
               "bucket": "0x%x" % bucket,
               "partition": "address-bucket; discovery=%s" % discovery,
               "lifter": lifter, "modules": {}}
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
            print("%s: already lifted (lifter %s, input %s)" % (module, lifter[:16], want[:16]))
            records["modules"][module] = dict(prior, reused=True)
            continue
        if done(lift, module) and not args.force:
            print("%s: re-lifting (lifter %s, input %s)"
                  % (module, "changed" if not same_lifter else lifter[:16], want[:16]))
        pending.append((module, want))

    total_instr = 0
    for module, want in pending:
        site_file = sites / ("sites-%s.txt" % module)
        spec = {
            "kind": "nso",
            "path": str(exefs / module),
            "base": BASES[module],
            "name": module,
            "game": GAME,
            "patches": None,
            "sites": str(site_file) if site_file.is_file() else None,
            "census": None,
            "counters": None,
            "fps_sites": None,
            "index": None,
        }
        print("lift %s (base 0x%x, bucket 0x%x, jobs %d)" % (module, BASES[module], bucket, jobs))
        started = time.time()
        out = lift / module
        out.mkdir(parents=True, exist_ok=True)
        result = lift_module(spec, str(out), jobs=jobs, bucket=bucket)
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
        print("  %s: %d functions, %d files, %d instructions, %d not translated (%.1fs)"
              % (module, result["functions"], len(result["files"]),
                 result["instructions"], result["not_translated"], elapsed))

    logs.mkdir(parents=True, exist_ok=True)
    records_path = logs / "lift-records.json"
    records_path.write_text(json.dumps(records, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print("wrote %s" % records_path)
    print("LIFT_OK modules=%d newly_lifted=%d instructions=%d" % (len(modules), len(pending), total_instr))
    return 0


if __name__ == "__main__":
    sys.exit(main())
