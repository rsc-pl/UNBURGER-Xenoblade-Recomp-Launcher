#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Hermetic test for the shared-payload XBX lifter correction chain.

The shared managed Python payload ships `nxrecomp/program.py` after the earlier extra-entry and
branch-dispatch corrections. Its pinned hash is different from the pristine v0.4.0 package used
by the upstream engine payload, so the XBX bounded-discovery correction has a second pinned base
and diff. This test copies the fixture program (the shared payload's pinned file) into a temporary
package and runs the real `patch_nxrecomp.py` CLI on it: `--check` replays the diff, `--apply`
writes the combined result, the result keeps both earlier rules and the bounded-discovery rules,
a second `--check` is idempotent, and an unknown edit is refused.

It also checks exact bytes: the applied result must be 41,409 bytes at the canonical LF hash
`dadfec92...` with no CRLF, the marker must be canonical LF bytes, the Windows text-mode CRLF
variant of the result (`870774...`) is refused by both `--check` and `--apply`, and a simulated
Windows text-mode write cannot change the result or marker.
"""
from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True

HERE = Path(__file__).resolve().parent
NATIVE = HERE.parent
PATCHER = NATIVE / "patch_nxrecomp.py"
FIXTURE = HERE / "fixtures" / "nxrecomp-program-shared.py"

SHARED_BASE = "86bdc6765b93a7f045a54ffdefd87fccae44309e74fc43b3db0ab2cca96883d8"
SHARED_RESULT = "dadfec9210eae6e1f065636779b3c849e5dec0924e8d65f0d9fbe8d79793fdb8"
SHARED_PATCH = "d9af38a3b02182f315a5ca64e5ef356056ef2fe112333c2cb055ef6611302483"
CRLF_FAILURE_HASH = "870774c236ceb2087b16144cd49c1c05abb7767698edd236c4c55b9a5b9ed441"
RESULT_SIZE = 41409

checks = 0


def ok(name: str) -> None:
    global checks
    checks += 1
    print("ok: %s" % name)


def fail(name: str, detail: str = "") -> None:
    print("FAIL %s\n%s" % (name, detail), file=sys.stderr)
    raise SystemExit(1)


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256(path: Path) -> str:
    return sha256_bytes(path.read_bytes())


def run_patcher(*args: str) -> subprocess.CompletedProcess:
    env = dict(os.environ)
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    return subprocess.run(
        [sys.executable, "-B", str(PATCHER), *args],
        capture_output=True,
        text=True,
        env=env,
        timeout=30,
        check=False,
    )


def expected_marker() -> bytes:
    document = {
        "correction": "nxrecomp-bounded-discovery-shared",
        "file": "program.py",
        "source_sha256": SHARED_BASE,
        "sha256": SHARED_RESULT,
        "patch_sha256": SHARED_PATCH,
    }
    return (json.dumps(document, indent=2, sort_keys=True) + "\n").encode("utf-8")


def run_patcher_with_windows_write_translation(package: Path) -> int:
    """Run `main()` with Path.write_text emulating Windows newline translation."""
    spec = importlib.util.spec_from_file_location("xcx_shared_patcher_sim", PATCHER)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    original_write_text = Path.write_text

    def windows_write_text(self, data, encoding=None, errors=None, newline=None):
        if newline is None and isinstance(data, str):
            data = data.replace("\r\n", "\n").replace("\r", "\n").replace("\n", "\r\n")
        return original_write_text(self, data, encoding=encoding, errors=errors, newline="")

    original_argv = sys.argv[:]
    try:
        sys.argv = [str(PATCHER), "--apply", "--package", str(package)]
        Path.write_text = windows_write_text
        return module.main()
    finally:
        Path.write_text = original_write_text
        sys.argv = original_argv


def main() -> int:
    if not FIXTURE.is_file():
        fail("the shared payload fixture exists", str(FIXTURE))
    if sha256(FIXTURE) != SHARED_BASE:
        fail("the fixture is the shared payload base", sha256(FIXTURE))

    tmp = Path(tempfile.mkdtemp(prefix="xcx-shared-lifter.", dir=os.environ.get("TMPDIR")))
    try:
        package = tmp / "nxrecomp"
        package.mkdir(parents=True)
        shutil.copyfile(FIXTURE, package / "program.py")
        (package / "__init__.py").write_bytes(b"")

        checked = run_patcher("--check", "--package", str(package))
        if checked.returncode != 0 or "check ok nxrecomp-bounded-discovery-shared" not in checked.stdout:
            fail("--check replays the shared-base diff", checked.stdout + checked.stderr)
        if sha256(package / "program.py") != SHARED_BASE:
            fail("--check does not write the installed file")
        ok("the shared-base correction is pinned and --check replays it")

        applied = run_patcher("--apply", "--package", str(package))
        if applied.returncode != 0:
            fail("--apply succeeds", applied.stdout + applied.stderr)
        result_bytes = (package / "program.py").read_bytes()
        if len(result_bytes) != RESULT_SIZE:
            fail("--apply writes the canonical result size", str(len(result_bytes)))
        if sha256(package / "program.py") != SHARED_RESULT:
            fail("--apply writes the combined pinned result", sha256(package / "program.py"))
        if b"\r\n" in result_bytes or b"\r" in result_bytes:
            fail("--apply writes LF bytes with no CR")
        if sha256_bytes(result_bytes.replace(b"\n", b"\r\n")) != CRLF_FAILURE_HASH:
            fail("the canonical LF bytes map to the Windows CRLF hash")
        combined = result_bytes.decode("utf-8")
        for needle, label in (
            ("PARTITION_BUCKET = 0x40000", "the XBX bucket constant"),
            ("PARTITION_DISCOVERY = 'next-known-entry'", "the XBX discovery rule"),
            ("for a, end in entries:", "the bounded-discovery scan"),
            ("const uint64_t lr0 = c->x[30];", "the shared-payload branch-dispatch capture"),
            ("if (jt == lr0) return; call_indirect(c, jt); return;", "the shared-payload branch-dispatch return"),
            ("An extra entry with no analysed extent of its own", "the shared-payload extra-entry extent"),
        ):
            if needle not in combined:
                fail("the combined lifter keeps %s" % label, needle)
        ok("the combined result preserves the earlier rules and adds bounded discovery")

        marker = package.parent / ".nxrecomp-patch.json"
        if not marker.is_file():
            fail("--apply records the marker beside the package")
        marker_bytes = marker.read_bytes()
        if marker_bytes != expected_marker():
            fail("the marker is deterministic LF UTF-8 bytes", repr(marker_bytes))
        if "nxrecomp-bounded-discovery-shared" not in marker_bytes.decode("utf-8") or SHARED_RESULT not in marker_bytes.decode("utf-8"):
            fail("the marker names the shared correction and result", marker_bytes.decode("utf-8"))
        ok("--apply records the shared correction marker as canonical LF bytes")

        again = run_patcher("--check", "--package", str(package))
        if again.returncode != 0 or "already applied" not in again.stdout:
            fail("a second --check is idempotent", again.stdout + again.stderr)
        ok("a corrected shared payload reports already applied")

        edited = tmp / "edited"
        shutil.copytree(package, edited)
        with (edited / "program.py").open("ab") as handle:
            handle.write(b"\n# unknown edit\n")
        refused = run_patcher("--apply", "--package", str(edited))
        if refused.returncode == 0:
            fail("an unknown edit is refused rather than re-patched")
        ok("an unknown edit is refused")

        # The failed Windows state is the CRLF variant of the canonical result. The patcher must
        # not normalize CRLF on read and report it as already applied, and must not write a
        # patched file from it.
        crlf_root = tmp / "crlf"
        crlf_package = crlf_root / "nxrecomp"
        crlf_package.mkdir(parents=True)
        crlf_bytes = result_bytes.replace(b"\n", b"\r\n")
        if sha256_bytes(crlf_bytes) != CRLF_FAILURE_HASH:
            fail("the CRLF result hash matches the recorded failure hash", sha256_bytes(crlf_bytes))
        (crlf_package / "program.py").write_bytes(crlf_bytes)
        for flag in ("--check", "--apply"):
            refused_crlf = run_patcher(flag, "--package", str(crlf_package))
            if refused_crlf.returncode == 0:
                fail("CRLF result is refused by %s" % flag, refused_crlf.stdout + refused_crlf.stderr)
            if "neither a pinned source" not in refused_crlf.stdout + refused_crlf.stderr:
                fail("CRLF rejection names the pin", refused_crlf.stdout + refused_crlf.stderr)
        if sha256(crlf_package / "program.py") != CRLF_FAILURE_HASH:
            fail("a refused CRLF result is left unchanged")
        if (crlf_root / ".nxrecomp-patch.json").exists():
            fail("a refused CRLF result does not write a marker")
        ok("the CRLF failure state is refused unchanged, not mistaken for already applied")

        simulated_root = tmp / "simulated-windows"
        simulated = simulated_root / "nxrecomp"
        simulated.mkdir(parents=True)
        shutil.copyfile(FIXTURE, simulated / "program.py")
        if run_patcher_with_windows_write_translation(simulated) != 0:
            fail("the patcher succeeds under simulated Windows text-mode write")
        simulated_bytes = (simulated / "program.py").read_bytes()
        if sha256_bytes(simulated_bytes) != SHARED_RESULT or b"\r\n" in simulated_bytes:
            fail(
                "simulated Windows newline translation cannot change the applied bytes",
                sha256_bytes(simulated_bytes),
            )
        simulated_marker = (simulated_root / ".nxrecomp-patch.json").read_bytes()
        if simulated_marker != expected_marker():
            fail("simulated Windows newline translation cannot change the marker bytes", repr(simulated_marker))
        ok("simulated Windows text-mode write keeps canonical LF bytes and marker")

        print("\nshared lifter correction test: %d checks passed" % checks)
        return 0
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
