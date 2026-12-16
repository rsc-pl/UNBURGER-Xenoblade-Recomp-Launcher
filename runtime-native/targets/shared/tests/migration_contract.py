#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Migration fixture across all four titles: 25 module pairs, historical tree counts,
complete and incomplete provenance, unchanged cycles and isolated unverified outputs."""
from __future__ import annotations

import hashlib
import json
import pathlib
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


def module_inputs(fx: F.Fixture) -> dict:
    if fx.title == "xc2ns2":
        doc = json.loads((fx.install / "build/install-manifest.json").read_text(encoding="utf-8"))
        return dict(doc["lift"]["modules"])
    doc = json.loads((fx.install / "work/native/logs/lift-records.json").read_text(encoding="utf-8"))
    return {name: entry["input"] for name, entry in doc["modules"].items()}


def main() -> int:
    checks = 0
    for title in ("xc1de", "xc2ns2", "xc3ns2", "xcxns2"):
        fx = F.Fixture(title)
        try:
            cfg = fx.cfg
            if not cfg["complete_provenance"]:
                # Exercise the full migration cycle with a verified record; the isolated
                # refusal path is checked in the provenance gate cases below.
                fx.write_provenance("complete")
                cfg["complete_provenance"] = True
            generated = sorted((fx.install / "build/lift").rglob("*"))
            file_count = sum(1 for path in generated if path.is_file())
            assert_eq(f"{title} historical generated file count", file_count, cfg["historical_files"])
            source_snapshot = {
                str(path): (hash_file(path), path.stat().st_mtime_ns)
                for path in generated if path.is_file()
            }
            inputs_before = module_inputs(fx)
            assert_eq(f"{title} module pair count", len(inputs_before), len(cfg["modules"]))
            if cfg["complete_provenance"]:
                record = json.loads((fx.install / "work/native/logs/lift-provenance.json").read_text(encoding="utf-8"))
                assert_true(f"{title} complete historical record", record["complete"] is True)
                assert_eq(f"{title} historical record file count", record["tree"]["files"], cfg["historical_files"])
            else:
                record = json.loads((fx.install / "work/native/logs/lift-provenance.json").read_text(encoding="utf-8"))
                assert_true(f"{title} incomplete historical record", record["complete"] is False)
                assert_true(f"{title} record lacks complete tree", "tree" not in record)

            result = fx.run()
            assert_eq(f"{title} first migration boot compiles", len(result["boot_compiles"]), len(cfg["boot_relative"]))
            assert_eq(f"{title} first migration lift compiles", len(result["lift_compiles"]), len(cfg["modules"]) * 2)
            assert_eq(f"{title} first migration archive builds", len(result["ar_calls"]), len(cfg["modules"]))
            assert_eq(f"{title} first migration lifter invocations",
                      len(result["lift_calls"]), 1 if cfg["lift_driver"] else 0)
            assert_true(f"{title} old lift object removed", not (fx.install / "work/native/obj/lift/main/old.o").exists())
            for path, value in source_snapshot.items():
                current = pathlib.Path(path)
                assert_eq(f"{title} source bytes preserved {path}", hash_file(current), value[0])
                assert_eq(f"{title} source mtime preserved {path}", current.stat().st_mtime_ns, value[1])
            doc = fx.build_identity()
            expected_provenance = "verified-complete" if cfg["complete_provenance"] else "unverified-incomplete"
            expected_adoption = "verified" if cfg["complete_provenance"] else "isolated-unverified"
            if cfg["complete_provenance"]:
                assert_eq(f"{title} provenance verified", doc["provenance"]["status"], "verified-complete")
                assert_eq(f"{title} verified modules", doc["provenance"]["verified_modules"], cfg["modules"])
                assert_eq(f"{title} isolated modules", doc["provenance"]["isolated_modules"], [])
            else:
                assert_eq(f"{title} provenance incomplete", doc["provenance"]["status"], "incomplete")
                assert_eq(f"{title} verified modules", doc["provenance"]["verified_modules"], [])
                assert_eq(f"{title} isolated modules", doc["provenance"]["isolated_modules"], cfg["modules"])
            assert_eq(f"{title} provenance adoption", doc["provenance"]["adoption"], expected_adoption)
            assert_eq(f"{title} state provenance adoption", doc["state"]["provenance_adoption"], expected_adoption)
            assert_eq(f"{title} state generated sources adopted", doc["state"]["generated_sources_adopted"],
                      cfg["complete_provenance"])
            for module in cfg["modules"]:
                marker = fx.module_marker(module)
                assert_eq(f"{title} marker provenance {module}", marker["provenance_status"], expected_provenance)
                assert_eq(f"{title} marker adoption {module}", marker["generated_source_adoption"],
                          expected_provenance if cfg["complete_provenance"] else "isolated-unverified")
                assert_eq(f"{title} marker fresh-reuse eligible {module}", marker["fresh_reuse_eligible"],
                          cfg["complete_provenance"])
                assert_eq(f"{title} module fresh-reuse eligible {module}",
                          doc["modules"][module]["fresh_reuse_eligible"], cfg["complete_provenance"])
                assert_eq(f"{title} state module fresh-reuse eligible {module}",
                          doc["state"]["modules"][module]["fresh_reuse_eligible"], cfg["complete_provenance"])
                assert_true(f"{title} marker describes bytes {module}", marker["generated_source_inventory"]["digest"])
            assert_eq(f"{title} lifter action invoked", doc["lifter_action"].get("invoked"),
                      "true" if cfg["lift_driver"] else "false")
            assert_eq(f"{title} lifter action regenerated", doc["lifter_action"].get("regenerated"), "false")
            if title == "xc3ns2":
                assert_true("XB3 old object signature replaced",
                            (fx.install / "work/native/obj/lift.flags").read_text(encoding="utf-8").strip()
                            != "d4e5f40bba2cbd35")

            for cycle in (1, 2):
                result = fx.run()
                unchanged_lift = 0 if cfg["complete_provenance"] else len(cfg["modules"]) * 2
                assert_eq(f"{title} unchanged {cycle} boot compiles", len(result["boot_compiles"]), 0)
                assert_eq(f"{title} unchanged {cycle} lift compiles", len(result["lift_compiles"]), unchanged_lift)
                assert_eq(f"{title} unchanged {cycle} archive builds", len(result["ar_calls"]), unchanged_lift)
                assert_eq(f"{title} unchanged {cycle} lifter invocations",
                          len(result["lift_calls"]), 1 if cfg["lift_driver"] else 0)
                doc_cycle = fx.build_identity()
                assert_eq(f"{title} unchanged {cycle} provenance status",
                          doc_cycle["provenance"]["status"], doc["provenance"]["status"])
                assert_eq(f"{title} unchanged {cycle} provenance adoption",
                          doc_cycle["provenance"]["adoption"], expected_adoption)
                assert_eq(f"{title} unchanged {cycle} lifter regenerated",
                          doc_cycle["lifter_action"].get("regenerated"), "false")
                for path, value in source_snapshot.items():
                    assert_eq(f"{title} unchanged {cycle} source mtime {path}",
                              pathlib.Path(path).stat().st_mtime_ns, value[1])
            assert_eq(f"{title} module inputs preserved", module_inputs(fx), inputs_before)
            checks += 8
        finally:
            fx.close()
    # Total modules across the four migration fixtures.
    total_modules = sum(len(F.TITLE_CONFIG[title]["modules"]) for title in ("xc1de", "xc2ns2", "xc3ns2", "xcxns2"))
    assert_eq("total module pairs", total_modules, 25)
    checks += 1

    # A changed input on a verified tree refuses to publish and leaves the active generation intact.
    fx = F.Fixture("xc2ns2")
    try:
        fx.run()
        outputs = [
            fx.install / fx.cfg["exe"],
            fx.install / "work/native/build-identity.json",
            fx.install / "work/native/obj/state.json",
            fx.install / "work/native/obj/lift.flags",
            fx.install / "work/native/obj/boot",
            fx.install / "work/native/obj/lift",
            fx.install / "build/native/lift",
            fx.install / "build/native/install-manifest.json",
        ]
        before = fx.snapshot_tree(outputs)
        main_cpp = fx.install / "build/lift/main/c_0000.cpp"
        main_cpp.write_text("// changed after historical provenance\n", encoding="utf-8")
        result = fx.run(expect_success=False)
        assert_true("changed provenance exits nonzero", result["rc"] != 0)
        assert_true("changed provenance refusal message",
                    "refusing screenable boot publication" in (result["stdout"] + result["stderr"]))
        assert_eq("changed provenance leaves active generation", fx.snapshot_tree(outputs), before)
        checks += 3
    finally:
        fx.close()

    # Missing and partial provenance automatically recover through a tracked relift.
    for mode in ("none", "incomplete"):
        fx = F.Fixture("xc1de", provenance_mode=mode)
        try:
            result = fx.run()
            doc = fx.build_identity()
            assert_true(f"{mode} provenance recovered with tracked lift",
                        doc["provenance"]["status"] in ("verified-reproduced", "verified-complete"))
            backup = fx.install / "work/native/recovery/lift-before-provenance-recovery/lift/main/c_0000.cpp"
            assert_true(f"{mode} previous generated bytes preserved", backup.is_file())
            checks += 2
        finally:
            fx.close()

    # XB2 has no embedded lifter driver: missing provenance refuses publication and creates no pointer.
    for mode in ("none", "incomplete"):
        fx = F.Fixture("xc2ns2", provenance_mode=mode)
        try:
            outputs = [
                fx.install / "work/native/obj/lift",
                fx.install / "work/native/obj/boot",
                fx.install / "build/native/lift",
                fx.install / "xc2_boot",
                fx.install / "work/native/obj/state.json",
                fx.install / "work/native/build-identity.json",
            ]
            before = fx.snapshot_tree(outputs)
            result = fx.run(expect_success=False)
            assert_true(f"{mode} provenance exits nonzero", result["rc"] != 0)
            assert_true(f"{mode} provenance refusal message",
                        "refusing screenable boot publication" in (result["stdout"] + result["stderr"]))
            assert_eq(f"{mode} provenance leaves active generation", fx.snapshot_tree(outputs), before)
            assert_true(f"{mode} provenance writes no pointer", not (fx.install / "work/native/obj/state.json").exists())
            checks += 3
        finally:
            fx.close()

    # Malformed provenance blocks XB2; for a lift-driver title a failed tracked relift restores bytes.
    fx = F.Fixture("xc2ns2", provenance_mode="none")
    try:
        (fx.install / "work/native/logs/lift-provenance.json").write_text("{bad json", encoding="utf-8")
        before = fx.snapshot_tree([fx.install / "work/native/obj", fx.install / "build/native/lift", fx.install / "xc2_boot"])
        result = fx.run(expect_success=False)
        assert_true("malformed provenance exits nonzero", result["rc"] != 0)
        assert_true("malformed provenance reported", "malformed" in (result["stdout"] + result["stderr"]))
        assert_eq("malformed provenance leaves active generation",
                  fx.snapshot_tree([fx.install / "work/native/obj", fx.install / "build/native/lift", fx.install / "xc2_boot"]), before)
        checks += 3
    finally:
        fx.close()
    fx = F.Fixture("xc1de", provenance_mode="none")
    try:
        (fx.install / "work/native/logs/lift-provenance.json").write_text("{bad json", encoding="utf-8")
        before_src = fx.snapshot_tree([fx.install / "build/lift"])
        result = fx.run({"FAKE_FAIL_LIFT": "1"}, expect_success=False)
        assert_true("failed recovery exits nonzero", result["rc"] != 0)
        assert_eq("failed recovery restores generated bytes", fx.snapshot_tree([fx.install / "build/lift"]), before_src)
        assert_true("failed recovery writes no pointer", not (fx.install / "work/native/obj/state.json").exists())
        checks += 3
    finally:
        fx.close()

    # Reproduced lift output is accepted as authoritative without a historical record.
    fx = F.Fixture("xc1de")
    try:
        fx.run({"FAKE_LIFT_REGENERATE": "1"})
        doc = fx.build_identity()
        assert_eq("reproduced provenance status", doc["provenance"]["status"], "verified-reproduced")
        assert_eq("reproduced verified modules", doc["provenance"]["verified_modules"], fx.cfg["modules"])
        assert_eq("reproduced isolated modules", doc["provenance"]["isolated_modules"], [])
        assert_eq("reproduced lifter action", doc["lifter_action"].get("regenerated"), "true")
        proof = doc["provenance"]["reproduction_proof"]
        assert_eq("reproduced proof present", isinstance(proof, dict), True)
        assert_eq("reproduced proof invoked", proof["lifter_invoked"], "true")
        assert_eq("reproduced proof regenerated", proof["lifter_regenerated"], "true")
        assert_true("reproduced proof distinct before and after",
                    proof["lifter_before"] and proof["lifter_after"] and proof["lifter_before"] != proof["lifter_after"])
        assert_eq("reproduced provenance adoption", doc["provenance"]["adoption"], "verified")
        for module in fx.cfg["modules"]:
            marker = fx.module_marker(module)
            assert_eq(f"reproduced marker {module}", marker["provenance_status"], "verified-reproduced")
            assert_eq(f"reproduced marker adoption {module}", marker["generated_source_adoption"], "verified-reproduced")
            assert_eq(f"reproduced marker fresh-reuse eligible {module}", marker["fresh_reuse_eligible"], True)
        checks += 8
    finally:
        fx.close()

    # Malformed or mismatched records never authenticate generated sources and block publication.
    record_variants = (
        ("wrong title", lambda d: d.__setitem__("title", "xc3ns2")),
        ("missing complete", lambda d: d.pop("complete", None)),
        ("duplicate files_list path", lambda d: d["tree"]["files_list"].append(dict(d["tree"]["files_list"][0]))),
        ("unknown files_list module", lambda d: d["tree"]["files_list"][0].__setitem__("path", "bogus/" + d["tree"]["files_list"][0]["path"].split("/", 1)[1])),
        ("partial files_list digest", lambda d: d["tree"]["files_list"][0].__setitem__("sha256", "0" * 64)),
        ("tree digest mismatch", lambda d: d["tree"].__setitem__("sha256", "0" * 64)),
    )
    for label, mutate in record_variants:
        fx = F.Fixture("xc2ns2")
        try:
            path = fx.install / "work/native/logs/lift-provenance.json"
            record = json.loads(path.read_text(encoding="utf-8"))
            mutate(record)
            path.write_text(json.dumps(record, indent=2, sort_keys=True) + "\n", encoding="utf-8")
            before = fx.snapshot_tree([fx.install / "work/native/obj", fx.install / "build/native/lift", fx.install / "xc2_boot"])
            result = fx.run(expect_success=False)
            assert_true(f"{label} exits nonzero", result["rc"] != 0)
            assert_true(f"{label} refusal message",
                        "refusing screenable boot publication" in (result["stdout"] + result["stderr"]))
            assert_eq(f"{label} leaves active generation",
                      fx.snapshot_tree([fx.install / "work/native/obj", fx.install / "build/native/lift", fx.install / "xc2_boot"]), before)
            checks += 3
        finally:
            fx.close()

    # Replacing a complete record over an active XB2 generation refuses without a lifter; an
    # XB1 active generation recovers through a tracked lift and preserves recovery input.
    for mode in ("none", "incomplete"):
        fx = F.Fixture("xc2ns2")
        try:
            fx.write_provenance("complete")
            fx.run()
            outputs = [
                fx.install / "xc2_boot",
                fx.install / "work/native/build-identity.json",
                fx.install / "work/native/obj/state.json",
                fx.install / "work/native/obj/lift.flags",
                fx.install / "work/native/obj/boot",
                fx.install / "work/native/obj/lift",
                fx.install / "build/native/lift",
            ]
            before = fx.snapshot_tree(outputs)
            fx.write_provenance(mode)
            result = fx.run(expect_success=False)
            assert_true(f"active {mode} provenance exits nonzero", result["rc"] != 0)
            assert_true(f"active {mode} provenance refusal message",
                        "refusing screenable boot publication" in (result["stdout"] + result["stderr"]))
            assert_eq(f"active {mode} provenance leaves published generation",
                      fx.snapshot_tree(outputs), before)
            checks += 3
        finally:
            fx.close()
        fx = F.Fixture("xc1de")
        try:
            fx.write_provenance("complete")
            fx.run()
            fx.write_provenance(mode)
            result = fx.run()
            assert_true(f"active {mode} provenance recovers", result["rc"] == 0)
            doc = fx.build_identity()
            assert_true(f"active {mode} provenance recovered verified",
                        doc["provenance"]["status"] in ("verified-reproduced", "verified-complete"))
            backup = fx.install / "work/native/recovery/lift-before-provenance-recovery/lift/main/c_0000.cpp"
            assert_true(f"active {mode} previous bytes preserved", backup.is_file())
            checks += 2
        finally:
            fx.close()

    # A failed first build never stamps markers on arbitrary pre-existing output.
    fx = F.Fixture("xc1de")
    try:
        fx.write_provenance("complete")
        result = fx.run({"FAKE_FAIL_COMPILE": "xc1_boot.cpp"}, expect_success=False)
        assert_true("failed first build exits nonzero", result["rc"] != 0)
        assert_true("no lift marker stamped", not list((fx.install / "work/native/obj/lift").rglob(".generated-source")))
        assert_true("no success pointer written", not (fx.install / "work/native/obj/state.json").exists())
        assert_true("old lift object preserved until publication",
                    (fx.install / "work/native/obj/lift/main/old.o").is_file())
        result = fx.run()
        assert_eq("post-failure first build boot compiles", len(result["boot_compiles"]), len(fx.cfg["boot_relative"]))
        assert_eq("post-failure first build lift compiles", len(result["lift_compiles"]), len(fx.cfg["modules"]) * 2)
        assert_true("post-failure markers written", (fx.install / "work/native/obj/lift/main/.generated-source").is_file())
        assert_true("old lift object removed after success",
                    not (fx.install / "work/native/obj/lift/main/old.o").exists())
        checks += 6
    finally:
        fx.close()

    print(f"migration contract: {checks} checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
