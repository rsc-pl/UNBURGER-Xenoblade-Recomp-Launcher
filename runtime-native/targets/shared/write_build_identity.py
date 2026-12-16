#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Validate one staged native build generation and write its build-identity record.

The builder computes the canonical identity context with build_identity_lib.py.
This script checks the staged objects, markers, archives, executable and
manifest against that context before writing the identity document and the
successful-generation state. It never publishes anything itself; the builder
publishes the staged files atomically after this script succeeds.

The document separates the generated-source inventory, compile actions, object
generation, archive membership, linked closure and executable identity. All
digests are full SHA-256 values and all recorded paths are rooted labels.
A successful generation record describes the bytes observed and the compile
actions applied; it does not authenticate generated sources. Only
verified-complete or verified-reproduced modules are fresh-reuse eligible.
"""
from __future__ import annotations

import argparse
import json
import os
import pathlib
import sys

sys.dont_write_bytecode = True
HERE = pathlib.Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import build_identity_lib as BI  # noqa: E402
import elf_identity as ELF  # noqa: E402
import pe_identity as PE  # noqa: E402


def sha256_file(path: pathlib.Path) -> str:
    return BI.sha256_file(path)


def load_json(path: pathlib.Path):
    return json.loads(path.read_text(encoding="utf-8"))


def fail(message: str) -> None:
    raise SystemExit("build-identity: " + message)


def executable_document(path: pathlib.Path, label: str) -> dict:
    if not path.is_file():
        fail("executable is missing: %s" % label)
    try:
        with path.open("rb") as handle:
            magic = handle.read(4)
    except OSError as exc:
        fail("cannot read executable %s: %s" % (label, exc))
    if magic[:4] == b"\x7fELF":
        document = ELF.elf_identity(str(path))
    elif magic[:2] == b"MZ":
        document = PE.pe_identity(str(path))
    else:
        document = {
            "format": "unknown",
            "platform_namespace": BI.platform_namespace(),
            "status": "unsupported",
            "reason": "unrecognized executable format",
            "sha256": sha256_file(path),
            "size": path.stat().st_size,
        }
    document["path"] = label
    document["authoritative_identity"] = "sha256"
    return document


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--context", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--state-out", default="")
    parser.add_argument("--exe", required=True)
    parser.add_argument("--boot-obj-dir", required=True)
    parser.add_argument("--lift-obj-root", required=True)
    parser.add_argument("--manifest", default="")
    parser.add_argument("--manifest-kind", default="")
    args = parser.parse_args()

    context_path = pathlib.Path(args.context)
    if not context_path.is_file():
        fail("identity context is missing: %s" % context_path)
    context = load_json(context_path)
    if context.get("schema") != BI.SCHEMA_CONTEXT:
        fail("unsupported identity context schema")
    title = context["title"]
    roots = BI.Roots(
        context["rt"], context["install"], context.get("runtime_build") or None,
        [tuple(item) for item in context.get("stage_maps", [])],
    )
    install_root = pathlib.Path(context["install"])
    boot_obj_dir = pathlib.Path(args.boot_obj_dir)
    lift_obj_root = pathlib.Path(args.lift_obj_root)

    # ---- generated sources and provenance ------------------------------------------------
    generated_root = pathlib.Path(context["generated_root"])
    generated_doc = {
        "root_label": context["generated_sources"]["root_label"],
        "combined": context["generated_sources"]["combined"],
        "modules": {},
    }
    provenance = context["provenance"]
    reproduced_status = bool(provenance.get("reproduced_modules"))
    proof = provenance.get("reproduction_proof") or {}
    if reproduced_status and not BI.valid_reproduction_proof(proof):
        fail("verified-reproduced provenance requires recorded lifter regeneration proof")
    validated_modules = {}

    for module in context["modules"]:
        expected_inventory = context["generated_sources"]["modules"][module]
        current_inventory = BI.generated_inventory(generated_root / module, roots)
        if current_inventory["digest"] != expected_inventory["digest"]:
            fail("generated sources changed after the identity context for %s" % module)
        generated_doc["modules"][module] = {
            "status": current_inventory["status"],
            "count": current_inventory["count"],
            "digest": current_inventory["digest"],
            "files": current_inventory["files"],
        }
        module_obj_dir = lift_obj_root / module
        marker_path = module_obj_dir / ".generated-source"
        if not marker_path.is_file():
            fail("missing lift generation marker for %s" % module)
        marker = load_json(marker_path)
        expected_action = context["compile_actions"]["modules"][module]
        if marker.get("schema") != BI.SCHEMA_MODULE_MARKER:
            fail("unsupported lift marker schema for %s" % module)
        if marker.get("module") != module or marker.get("module_identity") != expected_action["identity"]:
            fail("lift marker identity does not match the compile action for %s" % module)
        if marker.get("generated_source_inventory", {}).get("digest") != current_inventory["digest"]:
            fail("lift marker inventory does not match current generated sources for %s" % module)
        if marker.get("generated_source_inventory", {}).get("files") != current_inventory["files"]:
            fail("lift marker file list does not match current generated sources for %s" % module)
        expected_provenance = provenance["module_status"].get(module, "unverified-incomplete")
        expected_verified = BI.provenance_is_verified(expected_provenance)
        expected_adoption = expected_provenance if expected_verified else "isolated-unverified"
        if marker.get("provenance_status") != expected_provenance:
            fail("lift marker provenance status does not match the record for %s" % module)
        if marker.get("generated_source_adoption") != expected_adoption:
            fail("lift marker adoption status does not match the record for %s" % module)
        if marker.get("fresh_reuse_eligible") is not expected_verified:
            fail("lift marker fresh-reuse eligibility does not match the record for %s" % module)
        actual_objects = []
        for obj_path in sorted(module_obj_dir.glob("*.o")):
            actual_objects.append({
                "name": obj_path.name,
                "sha256": sha256_file(obj_path),
            })
        marker_objects = sorted(marker.get("objects", []), key=lambda item: item.get("name", ""))
        if actual_objects != marker_objects:
            fail("lift object generation does not match the marker for %s" % module)
        if not actual_objects:
            fail("lift module %s has no objects" % module)
        expected_object_digest = BI.canonical_digest({
            "schema": "nxrt.lift-object-generation/1",
            "platform_namespace": BI.platform_namespace(),
            "module": module,
            "objects": marker_objects,
        })
        if marker.get("object_generation_digest") != expected_object_digest:
            fail("lift object-generation digest does not match the marker for %s" % module)
        expected_objects = (context.get("lift_objects") or {}).get(module, {})
        actual_names = sorted(obj["name"] for obj in actual_objects)
        if actual_names != sorted(expected_objects):
            fail("lift objects do not match the current generated source set for %s" % module)
        module_include_label = roots.label(generated_root / module)
        module_lifter = (context["lifter_inputs"].get("module_digests") or {}).get(module, "missing")
        object_markers = {}
        for obj_name in sorted(expected_objects):
            info = expected_objects[obj_name]
            obj_path = module_obj_dir / obj_name
            if not obj_path.is_file():
                fail("lift object is missing for %s/%s" % (module, obj_name))
            dep_path = info.get("depfile_path") or str(module_obj_dir / (obj_name[:-2] + ".o.d"))
            source = generated_root / module / info["source_name"]
            spec = BI.lift_object_spec(
                title, module, obj_name, source, dep_path,
                context["compile_actions"]["lift_scoped"], context["lift_action_base"],
                module_lifter, module_include_label, roots,
            )
            if spec["identity"] != info["identity"]:
                fail("lift object identity context is stale for %s/%s" % (module, obj_name))
            object_marker_path = module_obj_dir / (obj_name + ".identity.json")
            if not object_marker_path.is_file():
                fail("lift object marker is missing for %s/%s" % (module, obj_name))
            object_marker = load_json(object_marker_path)
            if object_marker.get("schema") != BI.SCHEMA_LIFT_OBJECT_MARKER:
                fail("unsupported lift object marker schema for %s/%s" % (module, obj_name))
            if object_marker.get("identity") != spec["identity"]:
                fail("lift object marker identity does not match the compile action for %s/%s" % (module, obj_name))
            if object_marker.get("object_sha256") != sha256_file(obj_path):
                fail("lift object bytes do not match the object marker for %s/%s" % (module, obj_name))
            if object_marker.get("source_label") != roots.label(source):
                fail("lift object source label does not match the object marker for %s/%s" % (module, obj_name))
            if object_marker.get("depfile_digest") != spec["depfile"]["digest"]:
                fail("lift object dependency contents do not match the object marker for %s/%s" % (module, obj_name))
            object_markers[obj_name] = sha256_file(object_marker_path)
        if marker.get("lift_object_markers") != object_markers:
            fail("lift object marker set does not match the module marker for %s" % module)
        archive_entry = (context.get("module_archives") or {}).get(module)
        if not archive_entry:
            fail("missing lift archive path for module %s" % module)
        archive_path = pathlib.Path(archive_entry["path"])
        if not archive_path.is_file():
            fail("lift archive is missing for module %s" % module)
        archive_info = BI.parse_ar_archive(archive_path)
        if archive_info["status"] != "ok":
            fail("lift archive %s is malformed: %s" % (module, archive_info["reason"]))
        expected_members = sorted(
            [{"name": obj["name"], "sha256": obj["sha256"]} for obj in actual_objects],
            key=lambda item: item["name"],
        )
        actual_members = sorted(
            [{"name": item["name"], "sha256": item["sha256"]} for item in archive_info["members"]],
            key=lambda item: item["name"],
        )
        if actual_members != expected_members:
            fail("lift archive membership does not match the object set for %s" % module)
        actual_archive_sha = sha256_file(archive_path)
        membership_digest = BI.canonical_digest({
            "schema": "nxrt.archive-members/1",
            "platform_namespace": BI.platform_namespace(),
            "module": module,
            "members": expected_members,
        })
        if marker.get("archive", {}).get("archive_sha256") != actual_archive_sha:
            fail("lift archive hash does not match the marker for %s" % module)
        if marker.get("archive", {}).get("membership_digest") != membership_digest:
            fail("lift archive membership digest does not match the marker for %s" % module)
        validated_modules[module] = {
            "module_identity": expected_action["identity"],
            "inventory_digest": current_inventory["digest"],
            "objects": actual_objects,
            "object_generation_digest": expected_object_digest,
            "marker_sha256": sha256_file(marker_path),
            "lift_object_markers": object_markers,
            "archive": {
                "label": roots.label(archive_path),
                "sha256": actual_archive_sha,
                "members": expected_members,
                "membership_digest": membership_digest,
            },
        }

    # ---- boot objects --------------------------------------------------------------------
    validated_boot = {}
    for source in context["boot_sources"]:
        name = pathlib.Path(source).stem
        info = context["boot_objects"][name]
        obj_path = boot_obj_dir / (name + ".o")
        dep_path = boot_obj_dir / (name + ".o.d")
        marker_path = boot_obj_dir / (name + ".o.identity.json")
        if not obj_path.is_file():
            fail("boot object is missing: %s" % name)
        if not dep_path.is_file():
            fail("boot depfile is missing: %s" % name)
        if not marker_path.is_file():
            fail("boot object marker is missing: %s" % name)
        marker = load_json(marker_path)
        if marker.get("schema") != BI.SCHEMA_BOOT_MARKER:
            fail("unsupported boot marker schema for %s" % name)
        if marker.get("object") != name or marker.get("identity") != info["identity"]:
            fail("boot marker identity does not match the compile action for %s" % name)
        object_sha = sha256_file(obj_path)
        if marker.get("object_sha256") != object_sha:
            fail("boot object hash does not match the marker for %s" % name)
        extras = (context.get("per_source_extras_raw") or {}).get(source, [])
        current_spec = BI.boot_object_spec(
            title, source, extras, context["compile_actions"]["boot_scoped"], str(dep_path), roots
        )
        if current_spec["identity"] != info["identity"]:
            fail("boot object dependencies or source changed after the identity context for %s" % name)
        validated_boot[name] = {
            "identity": info["identity"],
            "source": info["source"],
            "object_sha256": object_sha,
            "marker_sha256": sha256_file(marker_path),
        }

    # ---- runtime archives and linked closure --------------------------------------------
    runtime_docs = []
    for entry in context["runtime_archives"]:
        path = pathlib.Path(entry["path"])
        if not path.is_file():
            fail("runtime archive is missing: %s" % entry["label"])
        actual = sha256_file(path)
        if actual != entry["sha256"]:
            fail("runtime archive changed after the identity context: %s" % entry["label"])
        runtime_docs.append({"label": entry["label"], "sha256": actual})
    lift_archive_docs = []
    for module in context["modules"]:
        validated = validated_modules[module]
        lift_archive_docs.append({
            "module": module,
            "label": validated["archive"]["label"],
            "sha256": validated["archive"]["sha256"],
        })
    linked_closure = {
        "schema": "nxrt.linked-closure/1",
        "platform_namespace": BI.platform_namespace(),
        "title": title,
        "boot_compile_action": context["compile_actions"]["boot"]["signature"],
        "lift_action": context["lift_action"]["signature"],
        "boot_objects": [
            {"name": name, "source": info["source"], "identity": info["identity"]}
            for name, info in sorted(validated_boot.items())
        ],
        "runtime_archives": runtime_docs,
        "lift_archives": lift_archive_docs,
        "link_args": context["link_args"],
    }
    linked_closure["digest"] = BI.canonical_digest(linked_closure)

    # ---- executable and manifest ---------------------------------------------------------
    exe_path = pathlib.Path(args.exe)
    exe_doc = executable_document(exe_path, roots.label(exe_path))
    manifest_doc = None
    if args.manifest:
        manifest_path = pathlib.Path(args.manifest)
        if not manifest_path.is_file():
            fail("native manifest is missing: %s" % roots.label(manifest_path))
        try:
            load_json(manifest_path)
        except ValueError as exc:
            fail("native manifest is not valid JSON: %s" % exc)
        manifest_doc = {
            "kind": args.manifest_kind or "native",
            "path": roots.label(manifest_path),
            "sha256": sha256_file(manifest_path),
        }

    modules_public = {}
    for module in context["modules"]:
        validated = validated_modules[module]
        action = context["compile_actions"]["modules"][module]
        modules_public[module] = {
            "compile_action": {
                "identity": action["identity"],
                "spec_digest": action["spec"]["lift_action"],
            },
            "generated_source_inventory": generated_doc["modules"][module],
            "provenance_status": provenance["module_status"].get(module, "unverified-incomplete"),
            "generated_source_adoption": (
                provenance["module_status"].get(module, "unverified-incomplete")
                if BI.provenance_is_verified(provenance["module_status"].get(module, "unverified-incomplete"))
                else "isolated-unverified"
            ),
            "fresh_reuse_eligible": BI.provenance_is_verified(
                provenance["module_status"].get(module, "unverified-incomplete")
            ),
            "object_generation": {
                "objects": validated["objects"],
                "digest": validated["object_generation_digest"],
                "marker_sha256": validated["marker_sha256"],
                "object_markers": validated["lift_object_markers"],
            },
            "archive_membership": {
                "label": validated["archive"]["label"],
                "sha256": validated["archive"]["sha256"],
                "members": validated["archive"]["members"],
                "digest": validated["archive"]["membership_digest"],
            },
        }

    state = {
        "schema": BI.SCHEMA_STATE,
        "platform_namespace": BI.platform_namespace(),
        "title": title,
        "lift_signature": context["lift_action"]["signature"],
        "boot_signature": context["compile_actions"]["boot"]["signature"],
        "modules": {
            module: {
                "module_identity": validated_modules[module]["module_identity"],
                "inventory_digest": validated_modules[module]["inventory_digest"],
                "object_generation_digest": validated_modules[module]["object_generation_digest"],
                "marker_sha256": validated_modules[module]["marker_sha256"],
                "lift_object_markers": validated_modules[module]["lift_object_markers"],
                "objects": validated_modules[module]["objects"],
                "archive_sha256": validated_modules[module]["archive"]["sha256"],
                "archive_membership_digest": validated_modules[module]["archive"]["membership_digest"],
                "generated_source_adoption": (
                    provenance["module_status"].get(module, "unverified-incomplete")
                    if BI.provenance_is_verified(provenance["module_status"].get(module, "unverified-incomplete"))
                    else "isolated-unverified"
                ),
                "fresh_reuse_eligible": BI.provenance_is_verified(
                    provenance["module_status"].get(module, "unverified-incomplete")
                ),
            }
            for module in context["modules"]
        },
        "boot_objects": validated_boot,
        "executable_sha256": exe_doc["sha256"],
        "executable_build_id": exe_doc.get("build_id"),
        "executable_build_id_status": exe_doc.get("build_id_status", ""),
        "manifest_sha256": manifest_doc["sha256"] if manifest_doc else None,
        "provenance_status": provenance["status"],
        "provenance_module_status": provenance["module_status"],
        "generated_sources_adopted": all(
            BI.provenance_is_verified(provenance["module_status"].get(m, "unverified-incomplete"))
            for m in context["modules"]
        ),
        "provenance_adoption": (
            "verified"
            if all(BI.provenance_is_verified(provenance["module_status"].get(m, "unverified-incomplete")) for m in context["modules"])
            else "isolated-unverified"
        ),
        "linked_closure_digest": linked_closure["digest"],
    }
    state["generation"] = BI.canonical_digest(state)

    document = {
        "schema": "nxrt.native-build-identity/2",
        "title": title,
        "platform_namespace": BI.platform_namespace(),
        "compiler": context["compiler"],
        "flags": context["flags"],
        "defines": context["defines"],
        "include_args": context["include_args"],
        "lift_include_args": context["lift_include_args"],
        "profile": context["profile"],
        "helper_headers": context["helper_headers"],
        "lifter_title_patches": {
            "files": context["extra_files"]["files"],
            "digest": context["extra_files"]["digest"],
            "lifter_record": context["lifter_record_label"],
        },
        "lifter_inputs": {
            "status": context["lifter_inputs"]["status"],
            "lifter_identity": context["lifter_inputs"]["lifter_identity"],
            "module_inputs_sha256": context["lifter_inputs"]["module_inputs_sha256"],
            "digest": context["lifter_inputs"]["digest"],
            "modules": {
                module: {
                    "input": context["lifter_inputs"]["modules"].get(module, ""),
                    "digest": (context["lifter_inputs"].get("module_digests") or {}).get(module, ""),
                }
                for module in context["modules"]
            },
        },
        "generated_sources": generated_doc,
        "provenance": {
            "record": provenance["record"],
            "status": provenance["status"],
            "reason": provenance["reason"],
            "verified_modules": provenance["verified_modules"],
            "isolated_modules": provenance["isolated_modules"],
            "module_status": provenance["module_status"],
            "adoption": (
                "verified"
                if all(BI.provenance_is_verified(provenance["module_status"].get(m, "unverified-incomplete")) for m in context["modules"])
                else "isolated-unverified"
            ),
            "tree": provenance.get("tree"),
            "reproduced_modules": provenance.get("reproduced_modules", []),
            "reproduction_proof": provenance.get("reproduction_proof"),
        },
        "lifter_action": context.get("lifter_action", {}),
        "compile_actions": {
            "lift": {
                "signature": context["lift_action"]["signature"],
                "spec_digest": context["lift_action"]["digest"],
                "spec": context["lift_action"]["spec"],
            },
            "boot": {
                "signature": context["compile_actions"]["boot"]["signature"],
                "spec_digest": context["compile_actions"]["boot"]["digest"],
                "spec": context["compile_actions"]["boot"]["spec"],
            },
        },
        "modules": modules_public,
        "boot_objects": {
            "backend": "linux-elf" if exe_doc.get("format") == "ELF" else exe_doc.get("format", ""),
            "objects": {
                name: {
                    "identity": info["identity"],
                    "object_sha256": info["object_sha256"],
                    "marker_sha256": info["marker_sha256"],
                }
                for name, info in sorted(validated_boot.items())
            },
        },
        "linked_closure": linked_closure,
        "executable": exe_doc,
        "manifest": manifest_doc,
        "state": state,
    }

    out = pathlib.Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    tmp = out.with_name(out.name + ".tmp")
    tmp.write_text(json.dumps(document, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    os.replace(tmp, out)
    if args.state_out:
        state_out = pathlib.Path(args.state_out)
        state_out.parent.mkdir(parents=True, exist_ok=True)
        tmp_state = state_out.with_name(state_out.name + ".tmp")
        tmp_state.write_text(json.dumps(state, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        os.replace(tmp_state, state_out)
    print("  build identity %s (lift %s, boot %s, executable %s, build-id %s)"
          % (args.out, state["lift_signature"], state["boot_signature"],
             exe_doc.get("sha256", ""), exe_doc.get("build_id") or exe_doc.get("build_id_status", "")))
    return 0


if __name__ == "__main__":
    sys.exit(main())
