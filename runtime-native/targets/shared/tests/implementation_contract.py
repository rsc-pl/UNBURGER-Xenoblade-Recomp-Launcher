#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Implementation matrix for all four titles: parallelism, invalidation and publication.

Each title runs the same nine cases through the production build script with the hermetic fake
compiler: fresh preparation, unchanged second preparation, runtime implementation (archive)
change, shared header change, single generated-source change, compiler/codegen change, explicit
parallelism override, automatic parallelism selection, and manifest/provenance consistency. The
contract measures actual compile/link/archive invocations, observed worker concurrency, elapsed
time and which objects were recompiled, and prints one JSON summary line per case.
"""
from __future__ import annotations

import hashlib
import json
import os
import pathlib
import sys
import time

sys.dont_write_bytecode = True
HERE = pathlib.Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))
import fixture_builder as F

# Never spawn more than four concurrent fixture workers on a shared host.
try:
    allowed = sorted(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else []
    if len(allowed) > 4:
        os.sched_setaffinity(0, set(allowed[:4]))
except (OSError, AttributeError):
    pass


def assert_eq(label: str, got, wanted) -> None:
    if got != wanted:
        raise AssertionError(f"{label}: got {got!r}, wanted {wanted!r}")


def assert_true(label: str, value) -> None:
    if not value:
        raise AssertionError(label)


def max_concurrency(events: list[dict]) -> int:
    points = []
    for event in events:
        points.append((float(event["start"]), 1))
        points.append((float(event["end"]), -1))
    points.sort(key=lambda item: (item[0], item[1]))
    active = best = 0
    for _, delta in points:
        active += delta
        if active > best:
            best = active
    return best


def observed(result: dict) -> dict:
    events = result.get("compile_events") or []
    return {
        "boot_compiles": len(result["boot_compiles"]),
        "lift_compiles": len(result["lift_compiles"]),
        "archives": len(result["ar_calls"]),
        "links": len(result["links"]),
        "lifter_invocations": len(result["lift_calls"]),
        "max_concurrency": max_concurrency(events),
        "compile_events": len(events),
    }


def log_jobs(stdout: str) -> tuple[str, str]:
    for line in stdout.splitlines():
        if line.startswith("-- jobs: "):
            return line.split("compile=", 1)[1].split(";", 1)[0], line
    return "", ""


def run_measured(fx: F.Fixture, title: str, case: str, extra_env=None, expect_success=True) -> tuple[dict, dict]:
    started = time.perf_counter()
    result = fx.run(extra_env=extra_env, expect_success=expect_success)
    elapsed = time.perf_counter() - started
    obs = observed(result)
    obs["elapsed_s"] = round(elapsed, 4)
    obs["case"] = case
    obs["title"] = title
    print("CASE " + json.dumps(obs, sort_keys=True), flush=True)
    return result, obs


def check_publication(fx: F.Fixture, title: str) -> dict:
    doc = fx.build_identity()
    manifest_path = fx.install / "build/native/install-manifest.json"
    manifest_bytes = manifest_path.read_bytes()
    manifest = json.loads(manifest_bytes)
    manifest_sha = hashlib.sha256(manifest_bytes).hexdigest()
    assert_eq(f"{title} manifest identity matches disk", doc["state"]["manifest_sha256"], manifest_sha)
    assert_true(f"{title} manifest has compiler identity", manifest.get("compiler", {}).get("identity"))
    assert_true(f"{title} manifest link is a full digest", len(manifest.get("link", "")) == 64)
    assert_true(f"{title} manifest lift present", isinstance(manifest.get("lift", {}).get("modules"), dict))
    provenance_path = fx.install / "work/native/logs/lift-provenance.json"
    assert_true(f"{title} provenance record exists", provenance_path.is_file())
    provenance = json.loads(provenance_path.read_text(encoding="utf-8"))
    assert_eq(f"{title} provenance schema", provenance["schema"], "nxrt.lift-provenance/1")
    assert_eq(f"{title} provenance complete", provenance["complete"], True)
    module_entries = provenance.get("modules") or {}
    assert_true(f"{title} provenance modules", all(
        entry.get("status") in ("verified-complete", "verified-reproduced")
        for entry in module_entries.values()
    ))
    actual = {}
    for module in fx.cfg["modules"]:
        root = fx.install / "build/lift" / module
        for path in sorted(root.rglob("*")):
            if path.is_file():
                actual[module + "/" + path.relative_to(root).as_posix()] = hashlib.sha256(path.read_bytes()).hexdigest()
    recorded = {entry["path"]: entry["sha256"] for entry in provenance["tree"]["files_list"]}
    assert_eq(f"{title} provenance files match generated tree", recorded, actual)
    status = module_entries.get("main", {}).get("status", "verified-complete")
    return {
        "manifest_sha256": manifest_sha,
        "compiler_identity": manifest["compiler"]["identity"],
        "provenance_status": status,
    }


def main() -> int:
    for title in ("xc1de", "xc2ns2", "xc3ns2", "xcxns2"):
        fx = F.Fixture(title)
        try:
            cfg = fx.cfg
            boot_count = len(cfg["boot_relative"])
            module_count = len(cfg["modules"])
            lift_objects = module_count * 2
            if not cfg["complete_provenance"]:
                # Leave the fixture's incomplete provenance in place for the fresh case so the
                # automatic tracked-lift recovery and persistence are exercised.
                pass
            # 1. Fresh preparation (incomplete provenance recovers and persists automatically).
            r, obs = run_measured(fx, title, "fresh_prep", {"FAKE_COMPILE_SLEEP": "0.01"})
            assert_eq(f"{title} fresh boot compiles", obs["boot_compiles"], boot_count)
            assert_eq(f"{title} fresh lift compiles", obs["lift_compiles"], lift_objects)
            assert_eq(f"{title} fresh archive builds", obs["archives"], module_count)
            assert_eq(f"{title} fresh links", obs["links"], 1)
            assert_true(f"{title} fresh jobs line visible", log_jobs(r["stdout"])[1] != "")
            pub = check_publication(fx, title)
            assert_true(f"{title} fresh provenance persisted", pub["provenance_status"] in (
                "verified-complete", "verified-reproduced"))
            if not cfg["complete_provenance"]:
                backup = fx.install / "work/native/recovery/lift-before-provenance-recovery/lift/main/c_0000.cpp"
                assert_true(f"{title} recovery input preserved", backup.is_file())
                cfg["complete_provenance"] = True

            # 2. Unchanged second preparation: no compile, no archive, one direct link invocation.
            r, obs = run_measured(fx, title, "unchanged_second_prep")
            assert_eq(f"{title} unchanged boot compiles", obs["boot_compiles"], 0)
            assert_eq(f"{title} unchanged lift compiles", obs["lift_compiles"], 0)
            assert_eq(f"{title} unchanged archives", obs["archives"], 0)
            assert_eq(f"{title} unchanged links", obs["links"], 1)

            # 3. Runtime implementation change (archive bytes changed): relink only, never the
            # generated game objects.
            before_link = fx.build_identity()["linked_closure"]["digest"]
            archive = fx.runtime_build / "libnxrt.a"
            archive.write_bytes(archive.read_bytes() + b"runtime-impl-change\n")
            r, obs = run_measured(fx, title, "runtime_impl_change")
            assert_eq(f"{title} runtime impl boot compiles", obs["boot_compiles"], 0)
            assert_eq(f"{title} runtime impl lift compiles", obs["lift_compiles"], 0)
            assert_eq(f"{title} runtime impl archives", obs["archives"], 0)
            assert_eq(f"{title} runtime impl links", obs["links"], 1)
            assert_true(f"{title} runtime impl changed closure",
                        fx.build_identity()["linked_closure"]["digest"] != before_link)

            # 4. Shared header change: every boot object that includes it recompiles, no lift
            # object or archive changes, and the link runs.
            header = fx.rt / "include/nxrt/nvn_backend.h"
            original_header = header.read_bytes()
            header.write_text("#pragma once\n// shared header changed\n", encoding="utf-8")
            r, obs = run_measured(fx, title, "shared_header_change")
            assert_eq(f"{title} shared header boot compiles", obs["boot_compiles"], boot_count)
            assert_eq(f"{title} shared header lift compiles", obs["lift_compiles"], 0)
            assert_eq(f"{title} shared header archives", obs["archives"], 0)
            assert_eq(f"{title} shared header links", obs["links"], 1)
            header.write_bytes(original_header)
            fx.run()

            # 5. One generated source change with a tracked provenance record: only that one
            # object recompiles, its archive rebuilds, and the link runs.
            source = fx.install / "build/lift/main/c_0001.cpp"
            original_source = source.read_bytes()
            source.write_text("// tracked generated change\n", encoding="utf-8")
            fx.write_provenance("complete")
            r, obs = run_measured(fx, title, "generated_source_change")
            assert_eq(f"{title} one source boot compiles", obs["boot_compiles"], 0)
            assert_eq(f"{title} one source lift compiles", obs["lift_compiles"], 1)
            assert_true(f"{title} one source compiles only the changed object",
                        r["lift_compiles"][0].endswith("main/c_0001.cpp"))
            assert_eq(f"{title} one source archives", obs["archives"], 1)
            assert_eq(f"{title} one source links", obs["links"], 1)
            source.write_bytes(original_source)
            fx.write_provenance("complete")
            fx.run()

            # 6. Compiler/codegen configuration change: every object whose action identity
            # includes the compiler recompiles.
            r, obs = run_measured(fx, title, "compiler_codegen_change",
                                  {"FAKE_CXX_VERSION": "fixture-clang 23.1.8"})
            assert_eq(f"{title} compiler boot compiles", obs["boot_compiles"], boot_count)
            assert_eq(f"{title} compiler lift compiles", obs["lift_compiles"], lift_objects)
            assert_eq(f"{title} compiler archives", obs["archives"], module_count)
            assert_eq(f"{title} compiler links", obs["links"], 1)
            fx.extra_env = {"FAKE_CXX_VERSION": "fixture-clang 23.1.8"}
            fx.run()

            # 7. Explicit parallelism override and documented precedence.
            r, obs = run_measured(fx, title, "explicit_parallel_override", {
                "FAKE_CXX_VERSION": "fixture-clang 23.1.9",
                "LIFT_JOBS": "3",
                "XC2_AGENT_JOBS": "2",
                "CMAKE_BUILD_PARALLEL_LEVEL": "2",
                "FAKE_COMPILE_SLEEP": "0.03",
            })
            compile_jobs, jobs_line = log_jobs(r["stdout"])
            assert_true(f"{title} explicit compile jobs log", "compile=3 (LIFT_JOBS=3 (explicit))" in jobs_line)
            assert_true(f"{title} explicit runtime jobs precedence", "runtime=2 (CMAKE_BUILD_PARALLEL_LEVEL=2 (explicit))" in jobs_line)
            assert_true(f"{title} explicit concurrency observed", 2 <= obs["max_concurrency"] <= 3)
            fx.extra_env = {"FAKE_CXX_VERSION": "fixture-clang 23.1.9"}

            # 8. Automatic parallelism selection (affinity-capped to four CPUs in this fixture).
            r, obs = run_measured(fx, title, "automatic_parallel_selection", {
                "FAKE_CXX_VERSION": "fixture-clang 23.1.10",
                "LIFT_JOBS": None,
                "XC2_AGENT_JOBS": None,
                "NXRT_LIFT_JOBS": None,
                "NXRT_BUILD_JOBS": None,
                "CMAKE_BUILD_PARALLEL_LEVEL": None,
                "FAKE_COMPILE_SLEEP": "0.05",
            })
            _, jobs_line = log_jobs(r["stdout"])
            assert_true(f"{title} automatic jobs selected", "compile=" in jobs_line and "(auto:" in jobs_line)
            selected = int(jobs_line.split("compile=", 1)[1].split(" ", 1)[0])
            assert_true(f"{title} automatic selection is not 1 on a capable host: {jobs_line}", selected >= 2)
            assert_true(f"{title} automatic bounded selection <=4", selected <= 4)
            assert_true(f"{title} automatic concurrency observed", 2 <= obs["max_concurrency"] <= selected)
            fx.extra_env = {"FAKE_CXX_VERSION": "fixture-clang 23.1.10"}

            # 9. Manifest + provenance consistency through the builder publication path.
            pub = check_publication(fx, title)
            manifest_path = fx.install / "build/native/install-manifest.json"
            before_manifest = manifest_path.read_bytes()
            r, obs = run_measured(fx, title, "manifest_provenance_consistency")
            assert_eq(f"{title} consistency unchanged boot compiles", obs["boot_compiles"], 0)
            assert_eq(f"{title} consistency unchanged lift compiles", obs["lift_compiles"], 0)
            assert_eq(f"{title} consistency unchanged archives", obs["archives"], 0)
            assert_eq(f"{title} consistency manifest bytes stable", manifest_path.read_bytes(), before_manifest)
            assert_eq(f"{title} consistency identity manifest hash",
                      fx.build_identity()["state"]["manifest_sha256"],
                      hashlib.sha256(before_manifest).hexdigest())
            print("PUBLICATION " + json.dumps({"title": title, **pub}, sort_keys=True), flush=True)

            # 10. A build-script comment/mtime edit alone invalidates no object (content/config
            # identity, not script mtime).
            builder = fx.native / "build_native_boot.sh"
            builder.write_text(builder.read_text(encoding="utf-8") + "\n# comment-only edit\n", encoding="utf-8")
            r, obs = run_measured(fx, title, "script_comment_no_invalidation")
            assert_eq(f"{title} script comment boot compiles", obs["boot_compiles"], 0)
            assert_eq(f"{title} script comment lift compiles", obs["lift_compiles"], 0)
            assert_eq(f"{title} script comment archives", obs["archives"], 0)

            # 11. A missing generation pointer bootstrap reuses validated object markers.
            pointer = fx.install / "work/native/obj/state.json"
            pointer.unlink()
            r, obs = run_measured(fx, title, "pointer_bootstrap")
            assert_eq(f"{title} pointer bootstrap boot compiles", obs["boot_compiles"], 0)
            assert_eq(f"{title} pointer bootstrap lift compiles", obs["lift_compiles"], 0)
            assert_eq(f"{title} pointer bootstrap archives", obs["archives"], 0)
            assert_true(f"{title} pointer bootstrap republished state", pointer.is_file())
        finally:
            fx.close()
    print("implementation contract: 4 titles x 9 required cases + 2 regression checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
