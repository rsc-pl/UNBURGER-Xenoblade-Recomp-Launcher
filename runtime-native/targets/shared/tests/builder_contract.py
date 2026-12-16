#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Builder fixture checks for one native title.

Exercises the first migration, unchanged cycles, single-module and generated
shard changes, helper and boot header changes with preserved mtimes, compiler,
flag, lifter and link changes, compile/link/manifest/archive failures, journal
recovery and relocation. Each check asserts exact compile, link, archive and
lifter invocation counts and the recorded artifact identities.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import shutil
import subprocess
import sys

sys.dont_write_bytecode = True
HERE = pathlib.Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))
import fixture_builder as F


def assert_eq(label: str, got, wanted) -> None:
    if got != wanted:
        raise AssertionError(f"{label}: got {got!r}, wanted {wanted!r}")


def assert_true(label: str, value) -> None:
    if not value:
        raise AssertionError(label)


def hash_file(path: pathlib.Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def counts(result: dict) -> tuple[int, int, int]:
    return len(result["boot_compiles"]), len(result["lift_compiles"]), len(result["ar_calls"])


def run_unchanged(fx: F.Fixture, label: str, expected_lift_calls: int | None = None,
                  expected_lift_compiles: int | None = None,
                  expected_archives: int | None = None) -> dict:
    before = fx.snapshot_tree([
        fx.install / "work/native/obj/lift",
        fx.install / "work/native/obj/boot",
        fx.install / "build/native/lift",
        fx.install / "xc1_boot",
        fx.install / "xc2_boot",
        fx.install / "xc3_boot",
        fx.install / "xcx_boot",
        fx.install / "work/native/build-identity.json",
        fx.install / "work/native/obj/state.json",
        fx.install / "work/native/obj/lift.flags",
        fx.install / "build/native/install-manifest.json",
        fx.install / "build/lift-state.json",
        fx.install / "build/native/xc1_boot.map",
        fx.install / "build/native/xc2_boot.map",
        fx.install / "build/native/xc3_boot.map",
        fx.install / "build/native/xcx_boot.map",
    ])
    result = fx.run()
    verified = fx.cfg["complete_provenance"]
    module_count = len(fx.cfg["modules"])
    lift_object_count = module_count * 2
    if expected_lift_compiles is None:
        expected_lift_compiles = 0 if verified else lift_object_count
    if expected_archives is None:
        expected_archives = 0 if verified else module_count
    assert_eq(f"{label} boot compiles", len(result["boot_compiles"]), 0)
    assert_eq(f"{label} lift compiles", len(result["lift_compiles"]), expected_lift_compiles)
    assert_eq(f"{label} archive commands", len(result["ar_calls"]), expected_archives)
    if expected_lift_calls is None:
        expected_lift_calls = 1 if fx.cfg["lift_driver"] else 0
    assert_eq(f"{label} lifter driver invocations", len(result["lift_calls"]), expected_lift_calls)
    after = fx.snapshot_tree([
        fx.install / "work/native/obj/lift",
        fx.install / "work/native/obj/boot",
        fx.install / "build/native/lift",
        fx.install / "xc1_boot",
        fx.install / "xc2_boot",
        fx.install / "xc3_boot",
        fx.install / "xcx_boot",
        fx.install / "work/native/build-identity.json",
        fx.install / "work/native/obj/state.json",
        fx.install / "work/native/obj/lift.flags",
        fx.install / "build/native/install-manifest.json",
        fx.install / "build/lift-state.json",
        fx.install / "build/native/xc1_boot.map",
        fx.install / "build/native/xc2_boot.map",
        fx.install / "build/native/xc3_boot.map",
        fx.install / "build/native/xcx_boot.map",
    ])
    # Files absent on this title are ignored; every present output must keep its bytes and mtime.
    for key, value in before.items():
        assert_true(f"{label} output present {key}", key in after)
        assert_eq(f"{label} content {key}", after[key][0], value[0])
        assert_eq(f"{label} mtime {key}", after[key][1], value[1])
    doc = fx.build_identity()
    assert_eq(f"{label} lifter action regenerated", doc["lifter_action"].get("regenerated"), "false")
    return result


def published_outputs(fx: F.Fixture) -> list[pathlib.Path]:
    cfg = fx.cfg
    outputs = [
        fx.install / cfg["exe"],
        fx.install / "work/native/build-identity.json",
        fx.install / "work/native/obj/state.json",
        fx.install / "work/native/obj/lift.flags",
        fx.install / "work/native/obj/boot",
        fx.install / "work/native/obj/lift",
        fx.install / "build/native/lift",
    ]
    if cfg.get("manifest"):
        outputs.append(fx.install / "build/native/install-manifest.json")
    return outputs


def test_title(title: str, full: bool) -> int:
    checks = 0
    fx = F.Fixture(title)
    try:
        cfg = fx.cfg
        if not cfg["complete_provenance"]:
            # The builder contract exercises the full compile/link/publication machinery
            # with a verified record; incomplete-provenance refusal is covered separately.
            fx.write_provenance("complete")
            cfg["complete_provenance"] = True
        boot_count = len(cfg["boot_relative"])
        module_count = len(cfg["modules"])
        lift_object_count = module_count * 2
        generated_files = {}
        for path in sorted((fx.install / "build/lift").rglob("*")):
            if path.is_file():
                generated_files[str(path)] = (hash_file(path), path.stat().st_mtime_ns)

        # 1. First migration: old objects and archives exist without new markers or pointer.
        r = fx.run()
        assert_eq("first migration boot compiles", len(r["boot_compiles"]), boot_count)
        assert_eq("first migration lift compiles", len(r["lift_compiles"]), lift_object_count)
        assert_eq("first migration archive builds", len(r["ar_calls"]), module_count)
        assert_eq("first migration lifter invocations", len(r["lift_calls"]), 1 if cfg["lift_driver"] else 0)
        assert_true("old lift object removed", not (fx.install / "work/native/obj/lift/main/old.o").exists())
        for module in cfg["modules"]:
            marker = fx.module_marker(module)
            assert_eq("marker schema", marker["schema"], "nxrt.lift-module-generation/1")
            assert_eq("marker module", marker["module"], module)
            assert_true("marker inventory digest", len(marker["generated_source_inventory"]["digest"]) == 64)
            assert_true("marker object generation", marker["objects"])
            assert_eq("marker objects exact", sorted(p.name for p in (fx.install / "work/native/obj/lift" / module).glob("*.o")),
                      sorted(item["name"] for item in marker["objects"]))
            archive = fx.install / "build/native/lift" / f"lib{cfg['prefix']}_{module}.a"
            info = json.loads(fx.identity_tool("archive-info", str(archive)))
            assert_eq("archive status", info["status"], "ok")
            assert_eq("archive exact members", sorted(item["name"] for item in info["members"]),
                      sorted(item["name"] for item in marker["objects"]))
            assert_true("stale archive member absent", "stale.o" not in [item["name"] for item in info["members"]])
            expected_provenance = "verified-complete" if cfg["complete_provenance"] else "unverified-incomplete"
            assert_eq("marker provenance", marker["provenance_status"], expected_provenance)
            assert_eq("marker adoption", marker["generated_source_adoption"],
                      expected_provenance if cfg["complete_provenance"] else "isolated-unverified")
            assert_eq("marker fresh-reuse eligible", marker["fresh_reuse_eligible"], cfg["complete_provenance"])
        for path, value in generated_files.items():
            current = pathlib.Path(path)
            assert_eq("generated source content preserved", hash_file(current), value[0])
            assert_eq("generated source mtime preserved", current.stat().st_mtime_ns, value[1])
        doc = fx.build_identity()
        assert_eq("schema", doc["schema"], "nxrt.native-build-identity/2")
        assert_eq("platform namespace", doc["platform_namespace"], "linux-elf")
        assert_true("no absolute fixture path in identity", str(fx.work) not in json.dumps(doc))
        assert_eq("executable format", doc["executable"]["format"], "ELF")
        assert_eq("executable build-id status", doc["executable"]["build_id_status"], "ok")
        assert_eq("executable build-id length", doc["executable"]["build_id_length"], 20)
        assert_true("build-id is not property counterexample",
                    doc["executable"]["build_id"] != "00000000060000000100000000000000")
        assert_eq("executable sha authoritative", doc["executable"]["sha256"],
                  hash_file(fx.install / cfg["exe"]))
        assert_eq("lifter action invoked", doc["lifter_action"].get("invoked"),
                  "true" if cfg["lift_driver"] else "false")
        assert_eq("lifter action regenerated", doc["lifter_action"].get("regenerated"), "false")
        expected_adoption = "verified" if cfg["complete_provenance"] else "isolated-unverified"
        if cfg["complete_provenance"]:
            assert_eq("provenance status", doc["provenance"]["status"], "verified-complete")
            assert_eq("provenance verified", doc["provenance"]["verified_modules"], cfg["modules"])
            assert_eq("provenance isolated", doc["provenance"]["isolated_modules"], [])
        else:
            assert_eq("provenance incomplete", doc["provenance"]["status"], "incomplete")
            assert_eq("provenance verified none", doc["provenance"]["verified_modules"], [])
            assert_eq("provenance isolated all", doc["provenance"]["isolated_modules"], cfg["modules"])
        assert_eq("provenance adoption", doc["provenance"]["adoption"], expected_adoption)
        assert_eq("state provenance adoption", doc["state"]["provenance_adoption"], expected_adoption)
        assert_eq("state generated sources adopted", doc["state"]["generated_sources_adopted"],
                  cfg["complete_provenance"])
        for module in cfg["modules"]:
            assert_eq(f"module fresh-reuse eligible {module}",
                      doc["modules"][module]["fresh_reuse_eligible"], cfg["complete_provenance"])
            assert_eq(f"state module fresh-reuse eligible {module}",
                      doc["state"]["modules"][module]["fresh_reuse_eligible"], cfg["complete_provenance"])
        if title == "xc3ns2":
            flags_value = (fx.install / "work/native/obj/lift.flags").read_text(encoding="utf-8").strip()
            assert_true("old XB3 signature replaced", flags_value != "d4e5f40bba2cbd35" and len(flags_value) == 64)
        checks += 8

        # Diagnostics on a fresh build.
        diag = fx.diagnostic("--check-boot-inputs")
        assert_eq("diagnostic --check-boot-inputs exit", diag.returncode, 0)
        assert_true("diagnostic --check-boot-inputs fresh", "verdict: fresh" in diag.stdout)
        diag = fx.diagnostic("--check-codegen-signature")
        if cfg["complete_provenance"]:
            assert_eq("diagnostic --check-codegen-signature exit", diag.returncode, 0)
            assert_true("diagnostic --check-codegen-signature fresh",
                        "verdict: fresh (generated-source provenance verified)" in diag.stdout)
        else:
            assert_eq("diagnostic --check-codegen-signature exit", diag.returncode, 1)
            assert_true("diagnostic --check-codegen-signature isolated",
                        "verdict: isolated-unverified" in diag.stdout)
            assert_true("diagnostic --check-codegen-signature provenance",
                        "provenance: incomplete" in diag.stdout)

        # 2. Two unchanged Setup-equivalent cycles.
        run_unchanged(fx, "unchanged cycle 1")
        run_unchanged(fx, "unchanged cycle 2")
        diag = fx.diagnostic("--check-boot-inputs")
        assert_eq("diagnostic after unchanged exit", diag.returncode, 0)
        diag = fx.diagnostic("--check-codegen-signature")
        assert_eq("diagnostic after unchanged codegen exit", diag.returncode,
                  0 if cfg["complete_provenance"] else 1)
        if not cfg["complete_provenance"]:
            assert_true("diagnostic after unchanged codegen isolated",
                        "verdict: isolated-unverified" in diag.stdout)
        checks += 4
        if not full:
            print(f"builder contract {title}: {checks} checks passed")
            return checks

        # 3. A generated-source tamper is recovered only through a tracked lift.
        outputs = published_outputs(fx)
        main_cpp = fx.install / "build/lift/main/c_0000.cpp"
        main_original = main_cpp.read_bytes()
        main_stat = main_cpp.stat()
        main_cpp.write_text("// changed generated main\n", encoding="utf-8")
        if cfg["lift_driver"]:
            r = fx.run()
            checks += 1
            assert_true("tampered generated source recovered by tracked lift",
                        main_cpp.read_text(encoding="utf-8").startswith("// generated main"))
            backup = fx.install / "work/native/recovery/lift-before-provenance-recovery/lift/main/c_0000.cpp"
            assert_true("pre-recovery generated bytes preserved",
                        backup.is_file() and "changed generated main" in backup.read_text(encoding="utf-8"))
            doc_recovered = fx.build_identity()
            assert_true("recovered provenance verified",
                        doc_recovered["provenance"]["status"] in ("verified-reproduced", "verified-complete"))
            assert_eq("recovered lift compiles after tamper", len(r["lift_compiles"]), 0)
            fx.run()
            run_unchanged(fx, "after tracked recovery")
            checks += 5
        else:
            before_edit = fx.snapshot_tree(outputs)
            doc_before = fx.build_identity()
            r = fx.run(expect_success=False)
            assert_true("changed generated source exits nonzero", r["rc"] != 0)
            assert_true("changed generated source refusal message",
                        "refusing screenable boot publication" in (r["stdout"] + r["stderr"]))
            assert_eq("changed generated source leaves active generation",
                      fx.snapshot_tree(outputs), before_edit)
            doc_refused = fx.build_identity()
            assert_eq("changed generated source keeps published identity",
                      doc_refused["executable"]["sha256"], doc_before["executable"]["sha256"])
            main_cpp.write_text("// generated main\n", encoding="utf-8")
            r = fx.run()
            assert_eq("restored main boot compiles", len(r["boot_compiles"]), 0)
            assert_eq("restored main lift compiles", len(r["lift_compiles"]), 0)
            assert_eq("restored main archive builds", len(r["ar_calls"]), 0)
            doc_restored = fx.build_identity()
            assert_eq("restored main provenance verified",
                      doc_restored["provenance"]["status"], "verified-complete")
            run_unchanged(fx, "after restored generated source")
            checks += 7

        # 4. An added generated shard is removed by tracked recovery or refuses publication.
        mdir = fx.install / "build/lift/sdk"
        extra = mdir / "c_9999.cpp"
        extra.write_text("// extra shard\n", encoding="utf-8")
        if cfg["lift_driver"]:
            r = fx.run()
            assert_true("added shard removed by tracked recovery", not extra.exists())
            backup = fx.install / "work/native/recovery/lift-before-provenance-recovery/lift/sdk/c_9999.cpp"
            assert_true("added shard preserved as recovery input", backup.is_file())
            assert_eq("removed shard lift compiles", len(r["lift_compiles"]), 0)
            assert_eq("removed shard archive builds", len(r["ar_calls"]), 0)
            fx.run()
            run_unchanged(fx, "after removed shard")
            checks += 4
        else:
            before_shard = fx.snapshot_tree(outputs)
            r = fx.run(expect_success=False)
            assert_true("added shard exits nonzero", r["rc"] != 0)
            assert_true("added shard refusal message",
                        "refusing screenable boot publication" in (r["stdout"] + r["stderr"]))
            assert_eq("added shard leaves active generation", fx.snapshot_tree(outputs), before_shard)
            extra.unlink()
            r = fx.run()
            assert_eq("removed shard lift compiles", len(r["lift_compiles"]), 0)
            assert_eq("removed shard archive builds", len(r["ar_calls"]), 0)
            fx.run()
            run_unchanged(fx, "after removed shard")
            checks += 6

        # 5. Boot dependency content change with the original mtime preserved.
        header = fx.rt / "include/nxrt/nvn_backend.h"
        original_header = header.read_bytes()
        original_mtime = header.stat().st_mtime_ns
        header.write_text("#pragma once\n// changed boot header\n", encoding="utf-8")
        os.utime(header, ns=(original_mtime, original_mtime))
        r = fx.run()
        assert_eq("preserved-mtime boot header boot compiles", len(r["boot_compiles"]), boot_count)
        header_lift = 0
        assert_eq("preserved-mtime boot header lift compiles", len(r["lift_compiles"]), header_lift)
        assert_eq("preserved-mtime boot header archive builds", len(r["ar_calls"]), header_lift)
        header.write_bytes(original_header)
        os.utime(header, ns=(original_mtime, original_mtime))
        r = fx.run()
        assert_eq("restored boot header boot compiles", len(r["boot_compiles"]), boot_count)
        run_unchanged(fx, "after boot header restore")
        checks += 4

        # 6. Helper header change recompiles boot objects and every lifted module.
        helper = fx.rt / "recomp/include/nxrecomp/ctx.h"
        original_helper = helper.read_bytes()
        helper.write_text("#pragma once\n#define NXRECOMP_ABI_VERSION 3\n// changed helper header\n", encoding="utf-8")
        doc_before_helper = fx.build_identity()
        r = fx.run()
        assert_eq("helper header boot compiles", len(r["boot_compiles"]), boot_count)
        assert_eq("helper header lift compiles", len(r["lift_compiles"]), lift_object_count)
        assert_eq("helper header archive builds", len(r["ar_calls"]), module_count)
        doc_after_helper = fx.build_identity()
        assert_true("helper header changed compile actions",
                    doc_after_helper["compile_actions"]["boot"]["signature"]
                    != doc_before_helper["compile_actions"]["boot"]["signature"]
                    and doc_after_helper["compile_actions"]["lift"]["signature"]
                    != doc_before_helper["compile_actions"]["lift"]["signature"])
        assert_true("helper header changed executable",
                    doc_after_helper["executable"]["sha256"] != doc_before_helper["executable"]["sha256"])
        helper.write_bytes(original_helper)
        r = fx.run()
        assert_eq("helper restore boot compiles", len(r["boot_compiles"]), boot_count)
        run_unchanged(fx, "after helper header restore")
        checks += 4

        # 7. Compiler identity change.
        doc_before_compiler = fx.build_identity()
        r = fx.run({"FAKE_CXX_VERSION": "fixture-clang 23.1.8"})
        fx.extra_env = {"FAKE_CXX_VERSION": "fixture-clang 23.1.8"}
        assert_eq("compiler boot compiles", len(r["boot_compiles"]), boot_count)
        assert_eq("compiler lift compiles", len(r["lift_compiles"]), lift_object_count)
        assert_eq("compiler archive builds", len(r["ar_calls"]), module_count)
        doc_after_compiler = fx.build_identity()
        assert_true("compiler changed executable",
                    doc_after_compiler["executable"]["sha256"] != doc_before_compiler["executable"]["sha256"])
        assert_true("compiler changed state generation",
                    doc_after_compiler["state"]["generation"] != doc_before_compiler["state"]["generation"])
        run_unchanged(fx, "after compiler change", expected_lift_calls=1 if cfg["lift_driver"] else 0)
        checks += 4

        # 8. Ordered flag change in the copied builder.
        builder = fx.native / "build_native_boot.sh"
        original_builder = builder.read_bytes()
        builder_stat = builder.stat()
        builder_text = builder.read_text(encoding="utf-8")
        marker = "-std=c++20 -O1"
        assert_true("flag needle present", marker in builder_text)
        builder.write_text(builder_text.replace(marker, "-std=c++20 -O2", 1), encoding="utf-8")
        doc_before_flag = fx.build_identity()
        r = fx.run()
        assert_eq("flag boot compiles", len(r["boot_compiles"]), boot_count)
        assert_eq("flag lift compiles", len(r["lift_compiles"]), lift_object_count)
        assert_eq("flag archive builds", len(r["ar_calls"]), module_count)
        doc_flag = fx.build_identity()
        assert_true("flag recorded", "-O2" in doc_flag["flags"])
        assert_true("flag changed executable",
                    doc_flag["executable"]["sha256"] != doc_before_flag["executable"]["sha256"])
        builder.write_bytes(original_builder)
        os.utime(builder, ns=(builder_stat.st_atime_ns, builder_stat.st_mtime_ns))
        r = fx.run()
        assert_eq("flag restore boot compiles", len(r["boot_compiles"]), boot_count)
        run_unchanged(fx, "after flag restore")
        checks += 4

        # 9. Lifter identity and per-module lifter input changes.
        payload = fx.install / "app"
        sites = fx.install / cfg["app_sites"]
        exefs = fx.exefs
        modules = cfg["modules"]
        package_file = fx.install / "app/tools/python/Lib/site-packages/nxrecomp/program.py"
        package_file.write_text(package_file.read_text(encoding="utf-8") + "# lifter-v2\n", encoding="utf-8")
        new_lift = F.NM.lift_inputs_hash(payload, exefs, sites, modules)
        if title == "xc2ns2":
            manifest_path = fx.install / "build/install-manifest.json"
            manifest_doc = json.loads(manifest_path.read_text(encoding="utf-8"))
            manifest_doc["lift"] = new_lift
            manifest_path.write_text(json.dumps(manifest_doc, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        else:
            records_path = fx.install / "work/native/logs/lift-records.json"
            records_doc = json.loads(records_path.read_text(encoding="utf-8"))
            records_doc["lifter"] = "lifter-v2"
            for module in modules:
                records_doc["modules"][module]["input"] = new_lift["modules"][module]
            records_path.write_text(json.dumps(records_doc, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        doc_before_lifter = fx.build_identity()
        r = fx.run()
        assert_eq("lifter identity boot compiles", len(r["boot_compiles"]), 0)
        assert_eq("lifter identity lift compiles", len(r["lift_compiles"]), lift_object_count)
        assert_eq("lifter identity archive builds", len(r["ar_calls"]), module_count)
        doc_after_lifter = fx.build_identity()
        assert_true("lifter identity changed lift action",
                    doc_after_lifter["compile_actions"]["lift"]["signature"]
                    != doc_before_lifter["compile_actions"]["lift"]["signature"])
        assert_true("lifter identity changed build identity",
                    doc_after_lifter["state"]["generation"] != doc_before_lifter["state"]["generation"])
        assert_eq("lifter identity kept boot action",
                  doc_after_lifter["compile_actions"]["boot"]["signature"],
                  doc_before_lifter["compile_actions"]["boot"]["signature"])
        (exefs / "main").write_text("changed exefs main\n", encoding="utf-8")
        new_lift = F.NM.lift_inputs_hash(payload, exefs, sites, modules)
        if title == "xc2ns2":
            manifest_doc["lift"] = new_lift
            manifest_path.write_text(json.dumps(manifest_doc, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        else:
            for module in modules:
                records_doc["modules"][module]["input"] = new_lift["modules"][module]
            records_path.write_text(json.dumps(records_doc, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        doc_before_input = fx.build_identity()
        r = fx.run()
        assert_eq("module lifter input boot compiles", len(r["boot_compiles"]), 0)
        input_lift = 2 if cfg["complete_provenance"] else lift_object_count
        input_archives = 1 if cfg["complete_provenance"] else module_count
        assert_eq("module lifter input lift compiles", len(r["lift_compiles"]), input_lift)
        assert_eq("module lifter input archive builds", len(r["ar_calls"]), input_archives)
        doc_after_input = fx.build_identity()
        assert_true("module lifter input changed main module identity",
                    doc_after_input["modules"]["main"]["compile_action"]["identity"]
                    != doc_before_input["modules"]["main"]["compile_action"]["identity"])
        assert_eq("module lifter input kept sdk module identity",
                  doc_after_input["modules"]["sdk"]["compile_action"]["identity"],
                  doc_before_input["modules"]["sdk"]["compile_action"]["identity"])
        assert_true("module lifter input changed build identity",
                    doc_after_input["state"]["generation"] != doc_before_input["state"]["generation"])
        checks += 6

        # 10. Link input change (runtime archive contents).
        before_link = fx.build_identity()
        (fx.runtime_build / "libnxrt.a").write_text("new runtime archive payload\n", encoding="utf-8")
        r = fx.run()
        assert_eq("link change boot compiles", len(r["boot_compiles"]), 0)
        link_lift = 0 if cfg["complete_provenance"] else lift_object_count
        link_archives = 0 if cfg["complete_provenance"] else module_count
        assert_eq("link change lift compiles", len(r["lift_compiles"]), link_lift)
        assert_eq("link change archive builds", len(r["ar_calls"]), link_archives)
        after_link = fx.build_identity()
        assert_true("link closure changed",
                    after_link["linked_closure"]["digest"] != before_link["linked_closure"]["digest"])
        assert_true("executable changed after link change",
                    after_link["executable"]["sha256"] != before_link["executable"]["sha256"])
        run_unchanged(fx, "after link change")
        checks += 5

        # 11. A -> failed B -> A recovery; published outputs remain byte-identical.
        before_fail = fx.snapshot_tree(outputs)
        first_boot = cfg["boot_relative"][0][1]
        fail_source = pathlib.Path(first_boot).name
        r = fx.run({"FAKE_CXX_VERSION": "fixture-clang 23.1.9", "FAKE_FAIL_COMPILE": fail_source}, expect_success=False)
        assert_true("failed compile exits nonzero", r["rc"] != 0)
        after_fail = fx.snapshot_tree(outputs)
        assert_eq("failed compile leaves published state", after_fail, before_fail)
        r = fx.run()
        recovery_lift = 0 if cfg["complete_provenance"] else lift_object_count
        recovery_archives = 0 if cfg["complete_provenance"] else module_count
        assert_eq("A recovery boot compiles", len(r["boot_compiles"]), 0)
        assert_eq("A recovery lift compiles", len(r["lift_compiles"]), recovery_lift)
        assert_eq("A recovery archive builds", len(r["ar_calls"]), recovery_archives)
        checks += 4

        # 12. Link and manifest failures leave the published generation untouched.
        r = fx.run({"FAKE_FAIL_LINK": "1"}, expect_success=False)
        assert_true("failed link exits nonzero", r["rc"] != 0)
        assert_eq("failed link leaves published state", fx.snapshot_tree(outputs), before_fail)
        r = fx.run()
        assert_eq("link retry compiles", len(r["boot_compiles"]), 0)
        if cfg.get("manifest"):
            r = fx.run({"FAKE_FAIL_MANIFEST": "1"}, expect_success=False)
            assert_true("failed manifest exits nonzero", r["rc"] != 0)
            assert_eq("failed manifest leaves published state", fx.snapshot_tree(outputs), before_fail)
            r = fx.run()
            assert_eq("manifest retry compiles", len(r["boot_compiles"]), 0)
        # Archive failure after a verified module edit leaves the previous generation.
        provenance_path = fx.install / "work/native/logs/lift-provenance.json"
        provenance_original = provenance_path.read_bytes()
        main_cpp.write_text("// source for archive failure\n", encoding="utf-8")
        fx.write_provenance("complete")
        r = fx.run({"FAKE_FAIL_ARCHIVE": "1"}, expect_success=False)
        assert_true("failed archive exits nonzero", r["rc"] != 0)
        assert_eq("failed archive leaves published state", fx.snapshot_tree(outputs), before_fail)
        main_cpp.write_bytes(main_original)
        os.utime(main_cpp, ns=(main_stat.st_atime_ns, main_stat.st_mtime_ns))
        provenance_path.write_bytes(provenance_original)
        r = fx.run()
        retry_lift = 0
        assert_eq("archive retry compiles", len(r["lift_compiles"]), retry_lift)
        assert_eq("archive retry boot compiles", len(r["boot_compiles"]), 0)
        run_unchanged(fx, "after failed archive recovery")
        checks += 6

        # 13. Interrupted publication journal invalidates reuse once.
        journal = fx.install / "work/native/obj/.publish-pending"
        journal.write_text('{"schema":"interrupted"}\n', encoding="utf-8")
        r = fx.run()
        assert_eq("recovery boot compiles", len(r["boot_compiles"]), boot_count)
        assert_eq("recovery lift compiles", len(r["lift_compiles"]), lift_object_count)
        assert_eq("recovery archive builds", len(r["ar_calls"]), module_count)
        assert_true("journal removed", not journal.exists())
        run_unchanged(fx, "after journal recovery", expected_lift_calls=1 if cfg["lift_driver"] else 0)
        checks += 4

        # 14. Relocation of the complete fixture tree keeps the identity and avoids rebuilds.
        newwork = pathlib.Path(fx.work.parent) / ("relocated-" + fx.work.name)
        shutil.copytree(fx.work, newwork, copy_function=shutil.copy2)
        moved = pathlib.Path(fx.work.parent) / ("moved-" + fx.work.name)
        os.replace(fx.work, moved)
        try:
            newroot = newwork / "root"
            new_rt = newroot / "runtime-native"
            new_install = newroot / "install"
            new_exefs = newroot / "exefs"
            new_rb = newroot / "runtime-build"
            env = dict(os.environ)
            env.update({
                "PATH": str(newwork / "bin") + os.pathsep + os.environ.get("PATH", ""),
                "HOME": str(newwork / "home"),
                "XDG_CACHE_HOME": str(newwork / "cache"),
                "PYTHONDONTWRITEBYTECODE": "1",
                "CXX": str(newwork / "fake-cxx"),
                "LIFT_JOBS": "1",
                "NXRT_GFX_BUILD": str(new_rb),
                "FAKE_CXX_VERSION": "fixture-clang 23.1.8",
                "FAKE_HEADER": str(new_rt / "include/nxrt/nvn_backend.h"),
                "FAKE_COMPILE_LOG": str(newwork / "logs/compile.log"),
                "FAKE_LINK_LOG": str(newwork / "logs/link.log"),
                "FAKE_LIFT_LOG": str(newwork / "logs/lift.log"),
                "FAKE_AR_LOG": str(newwork / "logs/ar.log"),
                "FAKE_TITLE": title,
                cfg["env"]: str(new_install),
                cfg["python_env"]: str(new_install / "work/python-venv/bin/python"),
            })
            if cfg.get("exefs_env"):
                env[cfg["exefs_env"]] = str(new_exefs)
            if title == "xc1de":
                env["XC1_EXEFS"] = str(new_exefs)
            for log in ("compile.log", "link.log", "lift.log", "ar.log"):
                (newwork / "logs" / log).write_text("", encoding="utf-8")
            proc = subprocess.run(
                ["bash", str(new_rt / f"targets/{title}/native/build_native_boot.sh")],
                cwd=str(new_install), env=env, text=True, capture_output=True, timeout=180,
            )
            assert_eq("relocated build exit", proc.returncode, 0)
            compiles = (newwork / "logs/compile.log").read_text(encoding="utf-8").splitlines()
            relocated_lift = 0 if cfg["complete_provenance"] else lift_object_count
            assert_eq("relocated boot compiles", len([x for x in compiles if "/build/lift/" not in x]), 0)
            assert_eq("relocated lift compiles", len([x for x in compiles if "/build/lift/" in x]), relocated_lift)
            assert_eq("relocated archive builds", len((newwork / "logs/ar.log").read_text(encoding="utf-8").splitlines()), relocated_lift)
            relocated_doc = json.loads((new_install / "work/native/build-identity.json").read_text(encoding="utf-8"))
            moved_doc = json.loads((moved / "root/install/work/native/build-identity.json").read_text(encoding="utf-8"))
            assert_eq("relocated lift action stable",
                      relocated_doc["compile_actions"]["lift"]["signature"],
                      moved_doc["compile_actions"]["lift"]["signature"])
            assert_eq("relocated boot action stable",
                      relocated_doc["compile_actions"]["boot"]["signature"],
                      moved_doc["compile_actions"]["boot"]["signature"])
            assert_eq("relocated generated inventory stable",
                      relocated_doc["generated_sources"]["combined"]["digest"],
                      moved_doc["generated_sources"]["combined"]["digest"])
            if cfg["complete_provenance"]:
                assert_eq("relocated identity generation",
                          relocated_doc["state"]["generation"], moved_doc["state"]["generation"])
            else:
                assert_eq("relocated isolated adoption",
                          relocated_doc["provenance"]["adoption"], "isolated-unverified")
                for module in cfg["modules"]:
                    assert_eq(f"relocated module not fresh {module}",
                              relocated_doc["modules"][module]["fresh_reuse_eligible"], False)
            assert_true("relocated identity has no old path", str(newwork) not in json.dumps(relocated_doc))
        finally:
            shutil.rmtree(newwork, ignore_errors=True)
            shutil.rmtree(moved, ignore_errors=True)
        checks += 5
        print(f"builder contract {title}: {checks} checks passed")
        return checks
    finally:
        fx.close()


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("title", choices=sorted(F.TITLE_CONFIG))
    parser.add_argument("--quick", action="store_true")
    args = parser.parse_args()
    test_title(args.title, not args.quick)
    return 0


if __name__ == "__main__":
    sys.exit(main())
