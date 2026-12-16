#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Shared canonical identities for the native boot builders and the build-identity record.

The same functions compute the compile-action identity, the generated-source
inventory, the canonical per-module lifter inputs, the boot-object identity, the
archive membership and the successful generation pointer. All digests are full
SHA-256 values, all file labels are rooted or external-absolute labels (never a
bare basename) and every canonical document carries the platform namespace.

The module is Python-only: it uses no shell utilities and no fixed /dev/null or
os.uname assumption, so it also runs for the retained Windows identity helper.
ELF and PE/COFF executable parsing live in their own platform-specific modules.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True

SCHEMA_CONTEXT = "nxrt.identity-context/1"
SCHEMA_COMPILE = "nxrt.compile-action/1"
SCHEMA_LIFT_ACTION = "nxrt.lift-action/1"
SCHEMA_MODULE_ACTION = "nxrt.lift-module-action/1"
SCHEMA_INVENTORY = "nxrt.generated-source-inventory/1"
SCHEMA_LIFTER = "nxrt.lifter-inputs/1"
SCHEMA_LIFTER_MODULE = "nxrt.lifter-module-input/1"
SCHEMA_BOOT_OBJECT = "nxrt.boot-object-identity/1"
SCHEMA_PROVENANCE = "nxrt.lift-provenance/1"
SCHEMA_MODULE_MARKER = "nxrt.lift-module-generation/1"
SCHEMA_BOOT_MARKER = "nxrt.boot-object-generation/1"
SCHEMA_ARCHIVE = "nxrt.archive-membership/1"
SCHEMA_STATE = "nxrt.build-generation-state/1"
SCHEMA_LIFT_OBJECT = "nxrt.lift-object-identity/1"
SCHEMA_LIFT_OBJECT_MARKER = "nxrt.lift-object-generation/1"

# Only a complete historical inventory or a verified current-schema regeneration authenticates
# generated output. An unchanged lifter input or a rewritten marker records observed bytes and
# never makes an unverified tree fresh-reuse eligible.
VERIFIED_PROVENANCE_STATUSES = ("verified-complete", "verified-reproduced")


def canonical_bytes(value) -> bytes:
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=True).encode(
        "utf-8"
    )


def canonical_digest(value) -> str:
    return hashlib.sha256(canonical_bytes(value)).hexdigest()


def provenance_is_verified(status: str | None) -> bool:
    return status in VERIFIED_PROVENANCE_STATUSES


def valid_reproduction_proof(proof) -> bool:
    if not isinstance(proof, dict):
        return False
    if proof.get("lifter_invoked") != "true" or proof.get("lifter_regenerated") != "true":
        return False
    before = proof.get("lifter_before")
    after = proof.get("lifter_after")
    if not before or not after:
        return False
    return before != after or proof.get("forced") == "true"


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: str | Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def platform_namespace() -> str:
    system = platform.system().lower()
    if system == "linux":
        return "linux-elf"
    if system == "windows":
        return "windows-pe-coff"
    if system == "darwin":
        return "darwin-macho"
    return "generic-" + (system or "unknown")


def host_machine() -> str:
    return platform.machine() or "unknown"


def host_abi_bits() -> int:
    return 64 if sys.maxsize > 2**32 else 32


_ABS_PATH_RE = re.compile(
    r"(?<![A-Za-z0-9._+@%~/-])(?:(?:/[A-Za-z0-9._+@%~-]+)+|(?:[A-Za-z]:[\\/][^\s\"']+))"
)


class Roots:
    """Rooted path labels that stay stable when the checkout or install moves."""

    def __init__(self, rt: str | Path, install: str | Path, runtime_build: str | Path | None,
                 stage_maps: list[tuple[str, str]] | None = None):
        repo = os.path.abspath(os.path.join(str(rt), ".."))
        self.entries: list[tuple[str, str]] = []
        self.stage_maps: list[tuple[str, str]] = []
        for old, new in stage_maps or []:
            self.stage_maps.append((os.path.abspath(old), os.path.abspath(new)))
        candidates = [
            ("repo", repo),
            ("install", os.path.abspath(str(install))),
        ]
        if runtime_build:
            candidates.append(("runtime-build", os.path.abspath(str(runtime_build))))
        for label, path in candidates:
            self.entries.append((label, os.path.realpath(path)))
            self.entries.append((label, os.path.abspath(path)))
        self.entries.sort(key=lambda item: len(item[1]), reverse=True)
        self.roots_raw = {
            "repo": repo,
            "install": os.path.abspath(str(install)),
            "runtime-build": os.path.abspath(str(runtime_build)) if runtime_build else "",
        }

    def _map(self, path: str) -> str:
        raw = os.path.abspath(path)
        resolved = os.path.realpath(raw) if os.path.lexists(raw) else raw
        mapped_raw, mapped_resolved = raw, resolved
        for old, new in self.stage_maps:
            if raw == old or raw.startswith(old + os.sep):
                mapped_raw = new + raw[len(old):]
            if resolved == old or resolved.startswith(old + os.sep):
                mapped_resolved = new + resolved[len(old):]
        return mapped_raw, mapped_resolved

    def resolve_existing(self, path: str | Path) -> str:
        text = str(path)
        if re.match(r"^[A-Za-z]:[\\/]", text):
            return text
        raw = os.path.abspath(text)
        if os.path.exists(raw):
            return raw
        mapped_raw, mapped_resolved = self._map(text)
        if os.path.exists(mapped_raw):
            return mapped_raw
        if os.path.exists(mapped_resolved):
            return mapped_resolved
        parts = [part for part in mapped_raw.replace("\\", "/").split("/") if part and part != "."]
        seen_roots = []
        for _label, root in self.entries:
            if root not in seen_roots:
                seen_roots.append(root)
        for root in seen_roots:
            for index in range(len(parts) - 1):
                candidate = os.path.join(root, *parts[index:])
                if os.path.exists(candidate):
                    return candidate
        return raw

    def label(self, path: str | Path) -> str:
        text = str(path)
        if re.match(r"^[A-Za-z]:[\\/]", text):
            normalized = text.replace("\\", "/")
            return "external/win/" + normalized[0] + "/" + normalized[3:].lstrip("/")
        mapped_raw, mapped_resolved = self._map(text)
        for candidate in (mapped_resolved, mapped_raw):
            for label, root in self.entries:
                if candidate == root:
                    return label
                if candidate.startswith(root + os.sep):
                    rel = os.path.relpath(candidate, root).replace(os.sep, "/")
                    return label + "/" + rel
        stripped = mapped_raw.lstrip("/").replace("\\", "/")
        return "external/" + stripped if stripped else "external/root"

    def normalize_text(self, text: str) -> str:
        if not text:
            return text
        value = text
        for old, new in self.stage_maps:
            value = value.replace(old + os.sep, new + os.sep)
            value = value.replace(old, new)
        for label, root in self.entries:
            value = value.replace(root + os.sep, "<" + label + ">/")
            value = value.replace(root, "<" + label + ">")
        value = _ABS_PATH_RE.sub("<abs>", value)
        return value

    def normalize_flag(self, token: str) -> str:
        return self.normalize_text(token)

    def normalize_includes(self, tokens: list[str]) -> list[str]:
        out: list[str] = []
        index = 0
        while index < len(tokens):
            token = tokens[index]
            if token in ("-isystem", "-iquote", "-idirafter") and index + 1 < len(tokens):
                out.append(token)
                out.append(self.label(tokens[index + 1]))
                index += 2
                continue
            if token.startswith("-isystem") and len(token) > len("-isystem"):
                out.append("-isystem" + self.label(token[len("-isystem"):]))
                index += 1
                continue
            if token == "-I" and index + 1 < len(tokens):
                out.append("-I")
                out.append(self.label(tokens[index + 1]))
                index += 2
                continue
            if token.startswith("-I") and len(token) > 2:
                out.append("-I" + self.label(token[2:]))
                index += 1
                continue
            out.append(self.normalize_flag(token))
            index += 1
        return out


def file_digest(path: str | Path, roots: Roots | None = None) -> str:
    text = str(path)
    if roots is not None and re.match(r"^[A-Za-z]:[\\/]", text):
        return "missing"
    try:
        if os.path.isfile(text):
            return sha256_file(text)
    except OSError:
        return "unreadable"
    return "missing"


def normalize_compiler_text(text: str, roots: Roots) -> str:
    lines = text.replace("\r\n", "\n").replace("\r", "\n").splitlines()
    return "\n".join(roots.normalize_text(line) for line in lines).strip("\n")


def run_text(args: list[str], timeout: int = 30) -> tuple[int, str, str]:
    env = dict(os.environ)
    env.setdefault("LC_ALL", "C")
    try:
        completed = subprocess.run(
            args,
            capture_output=True,
            timeout=timeout,
            check=False,
            env=env,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        return 127, "", str(exc)
    return (
        completed.returncode,
        completed.stdout.decode("utf-8", "replace"),
        completed.stderr.decode("utf-8", "replace"),
    )


def compiler_identity(cxx: str, roots: Roots) -> dict:
    command = os.path.basename(cxx)
    resolved = cxx
    if os.sep in cxx or (os.altsep and os.altsep in cxx):
        resolved = os.path.abspath(cxx)
    else:
        found = shutil.which(cxx)
        if found:
            resolved = found
    executable_sha = "missing"
    status = "missing"
    if resolved and os.path.isfile(resolved):
        try:
            target = os.path.realpath(resolved)
            executable_sha = sha256_file(target)
            status = "ok"
        except OSError:
            executable_sha = "unreadable"
            status = "unreadable"
    version_rc, version_out, _ = run_text([cxx, "--version"])
    machine_rc, machine_out, _ = run_text([cxx, "-dumpmachine"])
    macros_rc, macros_out, _ = run_text(
        [cxx, "-dM", "-E", "-x", "c++", os.devnull]
    )
    version_norm = normalize_compiler_text(version_out, roots) if version_rc == 0 else "unavailable"
    machine_norm = (
        normalize_compiler_text(machine_out, roots).splitlines()[0] if machine_rc == 0 and machine_out else "unavailable"
    )
    if macros_rc == 0:
        macro_lines = sorted(
            line for line in normalize_compiler_text(macros_out, roots).splitlines() if line
        )
        macros_sha = canonical_digest({
            "schema": "nxrt.compiler-macros/1",
            "platform_namespace": platform_namespace(),
            "lines": macro_lines,
        })
    else:
        macro_lines = ["unavailable"]
        macros_sha = canonical_digest({
            "schema": "nxrt.compiler-macros/1",
            "platform_namespace": platform_namespace(),
            "lines": macro_lines,
        })
    return {
        "command": command,
        "executable_sha256": executable_sha,
        "status": status,
        "version_lines": version_norm.splitlines() if version_norm else [],
        "version_sha256": sha256_bytes(version_norm.encode("utf-8")),
        "target_sha256": sha256_bytes(machine_norm.encode("utf-8")),
        "target_machine": machine_norm,
        "isa_abi_macros_sha256": macros_sha,
        "isa_abi_macro_count": len(macro_lines),
        "host_machine": host_machine(),
        "host_abi_bits": host_abi_bits(),
    }


def header_inventory(rt: Path, roots: Roots, extra_roots: list[str]) -> dict:
    entries = []
    base = rt / "recomp" / "include"
    if not base.is_dir():
        raise SystemExit("identity: missing helper header directory %s" % base)
    for path in sorted(base.rglob("*")):
        if path.is_file():
            entries.append({
                "label": roots.label(path),
                "sha256": sha256_file(path),
            })
    for raw in extra_roots:
        if not raw:
            continue
        root = Path(raw)
        if not root.is_dir():
            entries.append({"label": roots.label(root), "sha256": "missing"})
            continue
        for path in sorted(root.rglob("*")):
            if path.is_file():
                entries.append({
                    "label": roots.label(path),
                    "sha256": sha256_file(path),
                })
    entries.sort(key=lambda item: item["label"])
    return {
        "schema": "nxrt.helper-header-inventory/1",
        "platform_namespace": platform_namespace(),
        "files": entries,
        "digest": canonical_digest({
            "schema": "nxrt.helper-header-inventory/1",
            "platform_namespace": platform_namespace(),
            "files": entries,
        }),
    }


def extra_file_inventory(paths: list[str], roots: Roots) -> dict:
    entries = []
    seen = set()
    for raw in paths:
        if not raw or raw in seen:
            continue
        seen.add(raw)
        entries.append({
            "label": roots.label(raw),
            "sha256": file_digest(raw, roots),
        })
    entries.sort(key=lambda item: item["label"])
    return {
        "schema": "nxrt.extra-file-inventory/1",
        "platform_namespace": platform_namespace(),
        "files": entries,
        "digest": canonical_digest({
            "schema": "nxrt.extra-file-inventory/1",
            "platform_namespace": platform_namespace(),
            "files": entries,
        }),
    }


def parse_lifter_inputs(record_path: str | None, kind: str) -> dict:
    base = {
        "schema": SCHEMA_LIFTER,
        "platform_namespace": platform_namespace(),
        "kind": kind or "records",
        "status": "missing",
        "reason": "",
        "lifter": "",
        "bucket": "",
        "modules": {},
        "lifter_identity": "",
        "module_inputs_sha256": "",
        "digest": "",
    }
    if not record_path or not os.path.isfile(record_path):
        base["reason"] = "lifter record is missing"
        base["lifter_identity"] = canonical_digest({
            "schema": "nxrt.lifter-identity/1",
            "platform_namespace": platform_namespace(),
            "status": "missing",
        })
        base["digest"] = canonical_digest({k: v for k, v in base.items() if k != "digest"})
        return base
    try:
        document = json.loads(Path(record_path).read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        base["status"] = "malformed"
        base["reason"] = "lifter record is not valid JSON: %s" % exc
        base["lifter_identity"] = canonical_digest({
            "schema": "nxrt.lifter-identity/1",
            "platform_namespace": platform_namespace(),
            "status": "malformed",
        })
        base["digest"] = canonical_digest({k: v for k, v in base.items() if k != "digest"})
        return base
    if kind == "manifest":
        lift = document.get("lift") if isinstance(document, dict) else None
        if not isinstance(lift, dict):
            base["status"] = "malformed"
            base["reason"] = "manifest has no lift object"
            base["lifter_identity"] = canonical_digest({
                "schema": "nxrt.lifter-identity/1",
                "platform_namespace": platform_namespace(),
                "status": "malformed",
            })
            base["digest"] = canonical_digest({k: v for k, v in base.items() if k != "digest"})
            return base
        lifter = lift.get("tool")
        modules = lift.get("modules")
    else:
        lifter = document.get("lifter") if isinstance(document, dict) else None
        if lifter is None and isinstance(document, dict):
            lifter = document.get("tool")
        modules = document.get("modules") if isinstance(document, dict) else None
    if not isinstance(lifter, str) or not lifter:
        base["status"] = "malformed"
        base["reason"] = "lifter identity is missing or not a string"
        base["lifter_identity"] = canonical_digest({
            "schema": "nxrt.lifter-identity/1",
            "platform_namespace": platform_namespace(),
            "status": "malformed",
        })
        base["digest"] = canonical_digest({k: v for k, v in base.items() if k != "digest"})
        return base
    if not isinstance(modules, dict):
        base["status"] = "malformed"
        base["reason"] = "lifter module table is missing"
        base["lifter_identity"] = canonical_digest({
            "schema": "nxrt.lifter-identity/1",
            "platform_namespace": platform_namespace(),
            "status": "malformed",
        })
        base["digest"] = canonical_digest({k: v for k, v in base.items() if k != "digest"})
        return base
    parsed_modules = {}
    for name in sorted(modules):
        entry = modules[name]
        if isinstance(entry, dict):
            value = entry.get("input")
        else:
            value = entry
        if not isinstance(value, str) or not value:
            base["status"] = "malformed"
            base["reason"] = "lifter input for module %s is missing" % name
            base["lifter_identity"] = canonical_digest({
                "schema": "nxrt.lifter-identity/1",
                "platform_namespace": platform_namespace(),
                "status": "malformed",
            })
            base["digest"] = canonical_digest({k: v for k, v in base.items() if k != "digest"})
            return base
        parsed_modules[name] = value
    bucket = ""
    if isinstance(document, dict):
        raw_bucket = document.get("bucket")
        if raw_bucket is None and isinstance(document.get("lift"), dict):
            raw_bucket = document["lift"].get("bucket")
        if isinstance(raw_bucket, str):
            bucket = raw_bucket
    lifter_identity = canonical_digest({
        "schema": "nxrt.lifter-identity/1",
        "platform_namespace": platform_namespace(),
        "lifter": lifter,
        "bucket": bucket,
    })
    module_entries = []
    module_digests = {}
    for name in sorted(parsed_modules):
        digest = canonical_digest({
            "schema": SCHEMA_LIFTER_MODULE,
            "platform_namespace": platform_namespace(),
            "lifter_identity": lifter_identity,
            "module": name,
            "input": parsed_modules[name],
        })
        module_digests[name] = digest
        module_entries.append({"module": name, "input": parsed_modules[name], "digest": digest})
    base.update({
        "status": "ok",
        "reason": "",
        "lifter": lifter,
        "bucket": bucket,
        "modules": parsed_modules,
        "module_digests": module_digests,
        "lifter_identity": lifter_identity,
        "module_inputs_sha256": canonical_digest({
            "schema": "nxrt.lifter-module-inputs/1",
            "platform_namespace": platform_namespace(),
            "entries": module_entries,
        }),
    })
    base["digest"] = canonical_digest({k: v for k, v in base.items() if k != "digest"})
    return base


def generated_inventory(module_dir: str | Path, roots: Roots) -> dict:
    directory = Path(module_dir)
    result = {
        "schema": SCHEMA_INVENTORY,
        "platform_namespace": platform_namespace(),
        "root_label": roots.label(directory),
        "status": "missing",
        "reason": "",
        "files": [],
        "count": 0,
        "digest": "",
    }
    if not directory.is_dir():
        result["reason"] = "module directory is missing"
        result["digest"] = canonical_digest({
            "schema": SCHEMA_INVENTORY,
            "platform_namespace": platform_namespace(),
            "root_label": result["root_label"],
            "status": "missing",
        })
        return result
    entries = []
    for path in sorted(directory.rglob("*")):
        if not path.is_file():
            continue
        if path.suffix not in (".cpp", ".h"):
            continue
        try:
            digest = sha256_file(path)
        except OSError:
            result["status"] = "unreadable"
            result["reason"] = "cannot read %s" % roots.label(path)
            result["digest"] = canonical_digest({
                "schema": SCHEMA_INVENTORY,
                "platform_namespace": platform_namespace(),
                "root_label": result["root_label"],
                "status": "unreadable",
            })
            return result
        entries.append({
            "path": path.relative_to(directory).as_posix(),
            "sha256": digest,
        })
    result.update({
        "status": "ok",
        "files": entries,
        "count": len(entries),
    })
    result["digest"] = canonical_digest({
        "schema": SCHEMA_INVENTORY,
        "platform_namespace": platform_namespace(),
        "root_label": result["root_label"],
        "files": entries,
    })
    return result


def generated_root_inventory(generated_root: str | Path, roots: Roots) -> dict:
    directory = Path(generated_root)
    entries = []
    status = "ok"
    reason = ""
    if not directory.is_dir():
        status = "missing"
        reason = "generated root is missing"
    else:
        for path in sorted(directory.rglob("*")):
            if not path.is_file():
                continue
            try:
                digest = sha256_file(path)
            except OSError:
                status = "unreadable"
                reason = "cannot read %s" % roots.label(path)
                break
            entries.append({
                "path": path.relative_to(directory).as_posix(),
                "sha256": digest,
            })
    document = {
        "schema": SCHEMA_INVENTORY,
        "platform_namespace": platform_namespace(),
        "root_label": roots.label(directory),
        "status": status,
        "reason": reason,
        "files": entries,
        "count": len(entries),
    }
    document["digest"] = canonical_digest({
        "schema": SCHEMA_INVENTORY,
        "platform_namespace": platform_namespace(),
        "root_label": document["root_label"],
        "status": status,
        "files": entries,
    })
    return document


def compile_action(kind: str, title: str, compiler: dict, flags: list[str],
                   defines: list[str], includes: list[str], profile: str,
                   headers: dict, roots: Roots) -> dict:
    spec = {
        "schema": SCHEMA_COMPILE,
        "platform_namespace": platform_namespace(),
        "kind": kind,
        "title": title,
        "compiler": compiler,
        "flags": [roots.normalize_flag(token) for token in flags],
        "defines": [roots.normalize_flag(token) for token in defines],
        "include_args": roots.normalize_includes(includes),
        "profile": profile or "none",
        "helper_headers": {
            "digest": headers["digest"],
            "files": headers["files"],
        },
    }
    digest = canonical_digest(spec)
    return {"spec": spec, "digest": digest, "signature": digest}


def compile_action_scoped(kind: str, title: str, compiler: dict, flags: list[str],
                          defines: list[str], includes: list[str], profile: str,
                          roots: Roots) -> dict:
    """Compile action whose header dependencies are the object's own depfile.

    The global compile action keeps the helper-header inventory for ABI/code-generation
    identity. Per-object reuse compares compiler, target, ordered flags, defines, includes and
    profile here and verifies every actually included header through the object's `-MMD`
    depfile, so an unrelated helper header never recompiles an object that does not include it.
    """
    spec = {
        "schema": SCHEMA_COMPILE,
        "platform_namespace": platform_namespace(),
        "kind": kind,
        "title": title,
        "compiler": compiler,
        "flags": [roots.normalize_flag(token) for token in flags],
        "defines": [roots.normalize_flag(token) for token in defines],
        "include_args": roots.normalize_includes(includes),
        "profile": profile or "none",
        "helper_headers": {
            "digest": "object-depfile",
            "files": [],
        },
    }
    digest = canonical_digest(spec)
    return {"spec": spec, "digest": digest, "signature": digest}


def lift_action_spec(title: str, compile_spec: dict, extra_files: dict,
                     lifter_inputs: dict, lifter_record_label: str) -> dict:
    spec = {
        "schema": SCHEMA_LIFT_ACTION,
        "platform_namespace": platform_namespace(),
        "title": title,
        "compile_action": compile_spec["digest"],
        "compile_action_spec": compile_spec,
        "extra_files": extra_files,
        "lifter_identity": lifter_inputs["lifter_identity"],
        "lifter_status": lifter_inputs["status"],
        "lifter_record": lifter_record_label,
    }
    digest = canonical_digest(spec)
    return {"spec": spec, "digest": digest, "signature": digest}


def module_action_spec(title: str, module: str, lift_action: dict,
                       module_include_label: str, generated: dict,
                       lifter_input_digest: str, provenance_status: str) -> dict:
    spec = {
        "schema": SCHEMA_MODULE_ACTION,
        "platform_namespace": platform_namespace(),
        "title": title,
        "module": module,
        "lift_action": lift_action["digest"],
        "module_include": module_include_label,
        "generated_source_inventory": generated["digest"],
        "generated_source_count": generated["count"],
        "lifter_module_input": lifter_input_digest,
        "provenance_status": provenance_status,
    }
    digest = canonical_digest(spec)
    return {"spec": spec, "digest": digest, "identity": digest}


def depfile_prereqs(dep_path: str | Path) -> tuple[str, list[str], str]:
    """Parse the first prerequisite list of a make-style depfile.

    Returns (status, prerequisites, reason). Escaped spaces, escaped colons,
    backslash continuations, drive-letter colons and -MP lines are handled.
    """
    try:
        text = Path(dep_path).read_text(encoding="utf-8", errors="replace")
    except OSError as exc:
        return "missing", [], "dependency file cannot be read: %s" % exc
    if not text.strip():
        return "malformed", [], "dependency file is empty"
    logical = []
    current = []
    lines = text.replace("\r\n", "\n").replace("\r", "\n").split("\n")
    for line in lines:
        trailing = 0
        index = len(line) - 1
        while index >= 0 and line[index] == "\\":
            trailing += 1
            index -= 1
        if trailing % 2 == 1:
            current.append(line[:-1])
            continue
        current.append(line)
        logical.append("".join(current))
        current = []
        break
    if not logical:
        return "malformed", [], "dependency file has no complete rule"
    first = logical[0]
    # Locate the rule separator colon, skipping escaped colons and a drive-letter colon.
    colon = -1
    escaped = False
    token_start = True
    index = 0
    while index < len(first):
        ch = first[index]
        if escaped:
            escaped = False
            index += 1
            continue
        if ch == "\\":
            escaped = True
            index += 1
            continue
        if ch == ":":
            if (
                index == 1
                and first[0].isalpha()
                and index + 1 < len(first)
                and first[index + 1] in "\\/"
            ):
                index += 1
                continue
            # A drive letter can also follow whitespace in a target list.
            if (
                index >= 2
                and first[index - 1].isalpha()
                and (index == 2 or first[index - 2].isspace())
                and index + 1 < len(first)
                and first[index + 1] in "\\/"
            ):
                index += 1
                continue
            colon = index
            break
        index += 1
    if colon < 0:
        return "malformed", [], "dependency file has no target separator"
    rhs = first[colon + 1:]
    prereqs = []
    token = []
    escaped = False
    for ch in rhs:
        if escaped:
            token.append(ch)
            escaped = False
            continue
        if ch == "\\":
            escaped = True
            continue
        if ch in " \t":
            if token:
                prereqs.append("".join(token))
                token = []
            continue
        if ch == "$" and token and token[-1] == "$":
            token.pop()
            token.append("$")
            continue
        token.append(ch)
    if escaped:
        token.append("\\")
    if token:
        prereqs.append("".join(token))
    return "ok", prereqs, ""


def dep_identity(dep_path: str | Path, source_path: str | Path, roots: Roots) -> dict:
    status, prereqs, reason = depfile_prereqs(dep_path)
    file_entries = []
    if status == "ok":
        seen = set()
        for item in prereqs:
            resolved = roots.resolve_existing(item)
            label = roots.label(resolved)
            if label in seen:
                continue
            seen.add(label)
            file_entries.append({
                "label": label,
                "path_is_source": os.path.abspath(resolved) == os.path.abspath(str(source_path)),
                "sha256": file_digest(resolved, roots),
            })
        file_entries.sort(key=lambda entry: (entry["label"], entry["path_is_source"]))
        if not file_entries:
            status = "malformed"
            reason = "dependency file lists no prerequisites"
    digest = canonical_digest({
        "schema": "nxrt.dep-contents/1",
        "platform_namespace": platform_namespace(),
        "status": status,
        "files": file_entries,
    })
    return {
        "status": status,
        "reason": reason,
        "files": file_entries,
        "digest": digest,
    }


def boot_object_spec(title: str, source: str, extras: list[str], boot_action: dict,
                     depfile: str, roots: Roots) -> dict:
    source_digest = file_digest(source, roots)
    source_label = roots.label(source)
    normalized_extras = [roots.normalize_flag(extra) for extra in extras]
    extra_files = []
    index = 0
    while index < len(extras):
        token = extras[index]
        if token in ("-include", "-imacros") and index + 1 < len(extras):
            path = extras[index + 1]
            extra_files.append({
                "arg": token,
                "label": roots.label(path),
                "sha256": file_digest(path, roots),
            })
            index += 2
            continue
        index += 1
    dep = dep_identity(depfile, source, roots)
    spec = {
        "schema": SCHEMA_BOOT_OBJECT,
        "platform_namespace": platform_namespace(),
        "title": title,
        "boot_compile_action": boot_action["signature"],
        "source": {"label": source_label, "sha256": source_digest},
        "per_source_extras": normalized_extras,
        "per_source_extra_files": extra_files,
        "depfile": dep,
    }
    digest = canonical_digest(spec)
    return {"spec": spec, "digest": digest, "identity": digest, "depfile": dep}


def lift_object_spec(title: str, module: str, object_name: str, source: str | Path,
                     depfile: str | Path, scoped_compile: dict, lift_base: dict,
                     lifter_module_input: str, module_include_label: str,
                     roots: Roots) -> dict:
    dep_path = str(depfile) if depfile else ""
    dep = dep_identity(dep_path, str(source), roots)
    spec = {
        "schema": SCHEMA_LIFT_OBJECT,
        "platform_namespace": platform_namespace(),
        "title": title,
        "module": module,
        "object": object_name,
        "compile_action": scoped_compile["signature"],
        "lift_action": lift_base["digest"],
        "module_include": module_include_label,
        "lifter_module_input": lifter_module_input,
        "source": {"label": roots.label(source), "sha256": file_digest(source, roots)},
        "depfile": dep,
    }
    digest = canonical_digest(spec)
    return {
        "spec": spec,
        "digest": digest,
        "identity": digest,
        "depfile": dep,
        "depfile_status": dep["status"],
        "depfile_reason": dep["reason"],
    }


def lift_object_marker_document(title: str, module: str, object_name: str,
                                identity: dict, object_sha: str, source: str,
                                roots: Roots) -> dict:
    document = {
        "schema": SCHEMA_LIFT_OBJECT_MARKER,
        "platform_namespace": platform_namespace(),
        "title": title,
        "module": module,
        "object": object_name,
        "identity": identity["identity"],
        "object_sha256": object_sha,
        "source_label": roots.label(source),
        "depfile_digest": identity["depfile"]["digest"],
    }
    document["marker_digest"] = canonical_digest({
        k: v for k, v in document.items() if k != "marker_digest"
    })
    return document


def _provenance_files(entries, modules: list[str]):
    """Validate a provenance file list and group it by module, or return None."""
    if not isinstance(entries, list):
        return None
    recorded_paths = []
    recorded_by_module = {name: [] for name in modules}
    for entry in entries:
        if not isinstance(entry, dict):
            return None
        rel = entry.get("path", "")
        digest = entry.get("sha256", "")
        if not isinstance(rel, str) or not isinstance(digest, str) or "/" not in rel:
            return None
        top, rest = rel.split("/", 1)
        if top not in recorded_by_module or not rest or rest.startswith("/") or ".." in rest.split("/"):
            return None
        recorded_paths.append(rel)
        recorded_by_module[top].append({"path": rest, "sha256": digest})
    if len(recorded_paths) != len(set(recorded_paths)):
        return None
    for name in modules:
        recorded_by_module[name].sort(key=lambda item: item["path"])
    return recorded_by_module


def assess_provenance(generated_root: str | Path, modules: list[str],
                      provenance_path: str | None, roots: Roots,
                      expected_title: str | None = None) -> dict:
    document = {
        "schema": "nxrt.provenance-assessment/1",
        "platform_namespace": platform_namespace(),
        "record": roots.label(provenance_path) if provenance_path else "none",
        "status": "incomplete",
        "reason": "",
        "verified_modules": [],
        "isolated_modules": list(modules),
        "module_status": {name: "unverified-incomplete" for name in modules},
        "tree": None,
        "module_inventories": {},
    }
    if not provenance_path or not os.path.isfile(provenance_path):
        document["reason"] = "no complete historical generated-source inventory record"
        return document
    try:
        record = json.loads(Path(provenance_path).read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        document["status"] = "malformed"
        document["reason"] = "provenance record is not valid JSON: %s" % exc
        return document
    if not isinstance(record, dict) or record.get("schema") != SCHEMA_PROVENANCE:
        document["status"] = "malformed"
        document["reason"] = "provenance record has an unsupported schema"
        return document
    if expected_title and record.get("title") != expected_title:
        document["status"] = "malformed"
        document["reason"] = "provenance record title does not match this title"
        return document
    inventories = {}
    for module in modules:
        inventories[module] = generated_inventory(
            Path(generated_root) / module, roots
        )
    document["module_inventories"] = inventories
    if record.get("complete") is not True:
        document["reason"] = "record does not declare complete historical provenance"
        return document
    root_inv = generated_root_inventory(generated_root, roots)
    tree = record.get("tree")
    tree_files = None
    tree_ok = False
    if isinstance(tree, dict):
        document["tree"] = {"files": root_inv["count"], "sha256": root_inv["digest"]}
        files_list = tree.get("files_list")
        if files_list is not None:
            parsed_tree = _provenance_files(files_list, modules)
            if parsed_tree is None:
                document["status"] = "malformed"
                document["reason"] = "provenance files_list has an invalid or duplicate entry or references an unknown module"
                return document
            # The recorded list must be internally consistent with the tree header it belongs to.
            tree_entries = []
            for module in modules:
                for item in parsed_tree[module]:
                    tree_entries.append({"path": module + "/" + item["path"], "sha256": item["sha256"]})
            tree_entries.sort(key=lambda item: item["path"])
            recorded_digest = canonical_digest({
                "schema": SCHEMA_INVENTORY,
                "platform_namespace": platform_namespace(),
                "root_label": roots.label(generated_root),
                "status": "ok",
                "files": tree_entries,
            })
            if isinstance(tree.get("files"), int) and tree.get("files") != len(tree_entries):
                document["status"] = "changed"
                document["reason"] = "generated-root inventory file count does not match the complete record"
                document["module_status"] = {name: "unverified-changed" for name in modules}
                document["isolated_modules"] = list(modules)
                return document
            if isinstance(tree.get("sha256"), str) and tree.get("sha256") != recorded_digest:
                document["status"] = "malformed"
                document["reason"] = "generated-root inventory digest does not match the complete record's files_list"
                return document
            tree_files = parsed_tree
            if root_inv["status"] == "ok" and tree.get("files") == root_inv["count"] and tree.get("sha256") == root_inv["digest"]:
                if sorted(entry["path"] for entry in tree_entries) == sorted(entry["path"] for entry in root_inv["files"]):
                    tree_ok = True
        else:
            if tree.get("files") == root_inv["count"] and tree.get("sha256") == root_inv["digest"]:
                tree_ok = True

    recorded_modules = record.get("modules")
    if recorded_modules is not None and not isinstance(recorded_modules, dict):
        document["status"] = "malformed"
        document["reason"] = "provenance modules table is not an object"
        return document
    recorded_modules = recorded_modules or {}
    any_recorded_module = False
    for module in modules:
        entry = recorded_modules.get(module)
        entry_dict = entry if isinstance(entry, dict) else {}
        if entry is not None:
            any_recorded_module = True
        current = inventories[module]
        expected_files = sorted(current["files"], key=lambda item: item["path"])
        matched = False
        recorded_status = "verified-complete"
        if entry_dict:
            entry_status = entry_dict.get("status")
            if entry_status == "verified-reproduced":
                if valid_reproduction_proof(entry_dict.get("proof")):
                    recorded_status = "verified-reproduced"
                else:
                    recorded_status = "unverified-reproduced"
            elif entry_status in VERIFIED_PROVENANCE_STATUSES:
                recorded_status = entry_status
            module_list = entry_dict.get("files_list")
            if module_list is not None:
                parsed = _provenance_files([
                    {"path": module + "/" + item.get("path", ""), "sha256": item.get("sha256", "")}
                    for item in module_list if isinstance(item, dict)
                ], [module])
                if parsed is None:
                    document["status"] = "malformed"
                    document["reason"] = "provenance module %s has a malformed files_list" % module
                    return document
                if tree_files is not None and parsed[module] != tree_files[module]:
                    document["status"] = "malformed"
                    document["reason"] = "provenance module %s files_list disagrees with the tree record" % module
                    return document
                matched = current["status"] == "ok" and parsed[module] == expected_files
            elif "files" in entry_dict or "sha256" in entry_dict:
                matched = (
                    current["status"] == "ok"
                    and entry_dict.get("files") == current["count"]
                    and entry_dict.get("sha256") == current["digest"]
                )
            elif tree_files is not None:
                matched = current["status"] == "ok" and tree_files[module] == expected_files
        elif tree_files is not None:
            matched = current["status"] == "ok" and tree_files[module] == expected_files
        elif tree_ok:
            matched = current["status"] == "ok"
        if matched and provenance_is_verified(recorded_status):
            document["module_status"][module] = recorded_status
        else:
            document["module_status"][module] = "unverified-changed" if (tree is not None or entry is not None) else "unverified-incomplete"

    verified = [name for name in modules if provenance_is_verified(document["module_status"][name])]
    isolated = [name for name in modules if name not in verified]
    document["verified_modules"] = verified
    document["isolated_modules"] = isolated
    statuses = {document["module_status"][name] for name in modules}
    if not isolated:
        if statuses == {"verified-complete"}:
            document["status"] = "verified-complete"
            document["reason"] = "complete generated-root inventory matches the historical record"
        else:
            document["status"] = "verified-reproduced"
            document["reason"] = "per-module generated-source records match the verified inventory"
    elif verified:
        document["status"] = "partial"
        document["reason"] = "generated sources match the record only for %s" % ", ".join(verified)
    elif tree is not None or any_recorded_module:
        document["status"] = "changed"
        document["reason"] = "generated sources differ from the complete historical record for %s" % ", ".join(isolated)
    else:
        document["status"] = "incomplete"
        document["reason"] = "record has no complete generated-root or per-module inventory"
    return document


def parse_ar_archive(path: str | Path) -> dict:
    data = Path(path).read_bytes()
    result = {
        "schema": SCHEMA_ARCHIVE,
        "platform_namespace": platform_namespace(),
        "status": "malformed",
        "reason": "",
        "sha256": sha256_bytes(data),
        "size": len(data),
        "members": [],
    }
    if not data.startswith(b"!<arch>\n"):
        result["reason"] = "not a Unix ar archive"
        return result
    offset = 8
    long_names = b""
    members = []
    while offset < len(data):
        if offset + 60 > len(data):
            result["status"] = "malformed"
            result["reason"] = "truncated ar member header"
            return result
        header = data[offset:offset + 60]
        if header[58:60] != b"`\n":
            result["status"] = "malformed"
            result["reason"] = "invalid ar member header trailer"
            return result
        raw_name = header[:16].decode("ascii", "replace").rstrip(" ")
        try:
            size = int(header[48:58].decode("ascii").strip() or "0")
        except ValueError:
            result["status"] = "malformed"
            result["reason"] = "invalid ar member size"
            return result
        body_start = offset + 60
        body_end = body_start + size
        if body_end > len(data):
            result["status"] = "malformed"
            result["reason"] = "ar member extends beyond the archive end"
            return result
        body = data[body_start:body_end]
        name = ""
        if raw_name == "/":
            pass
        elif raw_name == "//":
            long_names = body
        elif raw_name.startswith("#1/"):
            try:
                name_len = int(raw_name[3:])
            except ValueError:
                result["status"] = "malformed"
                result["reason"] = "invalid BSD ar long-name length"
                return result
            name = body[:name_len].decode("utf-8", "replace")
            body = body[name_len:]
        elif raw_name.startswith("/") and raw_name[1:].isdigit():
            name_off = int(raw_name[1:])
            end = long_names.find(b"/\n", name_off)
            if end < 0:
                end = long_names.find(b"\n", name_off)
            if end < 0:
                result["status"] = "malformed"
                result["reason"] = "invalid GNU ar long-name reference"
                return result
            name = long_names[name_off:end].decode("utf-8", "replace")
        else:
            name = raw_name.rstrip("/")
        if name:
            members.append({
                "name": name,
                "size": len(body),
                "sha256": sha256_bytes(body),
            })
        offset = body_end + (size & 1)
    result["members"] = members
    result["status"] = "ok"
    result["reason"] = ""
    return result


def module_marker_document(title: str, module: str, module_action: dict,
                           generated: dict, lifter: dict, provenance_status: str,
                           objects: list[dict], archive: dict, mode: str = "generated",
                           lift_object_markers: dict | None = None) -> dict:
    module_lifter = (lifter.get("module_digests") or {}).get(module, "missing")
    module_lifter_input = (lifter.get("modules") or {}).get(module, "missing")
    document = {
        "schema": SCHEMA_MODULE_MARKER,
        "platform_namespace": platform_namespace(),
        "title": title,
        "module": module,
        "mode": mode,
        "module_identity": module_action["identity"],
        "compile_action": module_action["spec"]["lift_action"],
        "lifter_identity": lifter.get("lifter_identity", "missing"),
        "lifter_module_input": module_lifter_input,
        "lifter_module_input_digest": module_lifter,
        "provenance_status": provenance_status,
        "generated_source_adoption": (
            provenance_status if provenance_is_verified(provenance_status) else "isolated-unverified"
        ),
        "fresh_reuse_eligible": provenance_is_verified(provenance_status),
        "generated_source_inventory": generated,
        "objects": sorted(objects, key=lambda item: item["name"]),
        "lift_object_markers": lift_object_markers or {},
        "archive": archive,
    }
    document["object_generation_digest"] = canonical_digest({
        "schema": "nxrt.lift-object-generation/1",
        "platform_namespace": platform_namespace(),
        "module": module,
        "objects": document["objects"],
    })
    document["marker_digest"] = canonical_digest({
        k: v for k, v in document.items() if k != "marker_digest"
    })
    return document


def boot_marker_document(title: str, name: str, identity: dict, object_sha: str,
                         source: str, roots: Roots) -> dict:
    document = {
        "schema": SCHEMA_BOOT_MARKER,
        "platform_namespace": platform_namespace(),
        "title": title,
        "object": name,
        "identity": identity["identity"],
        "object_sha256": object_sha,
        "source_label": roots.label(source),
        "depfile": identity["depfile"],
    }
    document["marker_digest"] = canonical_digest({
        k: v for k, v in document.items() if k != "marker_digest"
    })
    return document


def archive_expectation(module: str, objects: list[dict], archive_sha: str,
                        archive_label: str) -> dict:
    members = sorted(
        [{"name": obj["name"], "sha256": obj["sha256"]} for obj in objects],
        key=lambda item: item["name"],
    )
    document = {
        "schema": SCHEMA_ARCHIVE,
        "platform_namespace": platform_namespace(),
        "module": module,
        "archive": archive_label,
        "archive_sha256": archive_sha,
        "members": members,
    }
    document["membership_digest"] = canonical_digest({
        "schema": "nxrt.archive-members/1",
        "platform_namespace": platform_namespace(),
        "module": module,
        "members": members,
    })
    return document


def build_context(args) -> dict:
    rt = Path(args.rt)
    install = Path(args.install)
    runtime_build = args.runtime_build or None
    roots = Roots(rt, install, runtime_build, [
        tuple(item.split("=", 1)) for item in args.stage_map if "=" in item
    ])
    title = args.title
    modules = list(dict.fromkeys(args.module))
    compiler = compiler_identity(args.compiler, roots)
    headers = header_inventory(rt, roots, list(args.extra_header_root))
    extras = extra_file_inventory(list(args.extra_file), roots)
    lifter_record_label = roots.label(args.lifter_record) if args.lifter_record else "none"
    lifter = parse_lifter_inputs(args.lifter_record, args.lifter_kind)
    generated_root = Path(args.generated_root)
    generated_modules = {}
    for name in modules:
        generated_modules[name] = generated_inventory(generated_root / name, roots)
    generated_combined = generated_root_inventory(generated_root, roots)
    provenance_path = args.provenance or None
    provenance = assess_provenance(generated_root, modules, provenance_path, roots, title)
    reproduced_modules = list(getattr(args, "reproduced_module", []) or [])
    reproduced_modules = [name for name in modules if name in reproduced_modules]
    reproduction_proof = {
        "lifter_invoked": getattr(args, "lifter_invoked", ""),
        "lifter_regenerated": getattr(args, "lifter_regenerated", ""),
        "lifter_before": getattr(args, "lifter_before", ""),
        "lifter_after": getattr(args, "lifter_after", ""),
        "forced": getattr(args, "lifter_forced", ""),
    }
    if reproduced_modules and not valid_reproduction_proof(reproduction_proof):
        reproduced_modules = []
    if reproduced_modules:
        for name in reproduced_modules:
            provenance["module_status"][name] = "verified-reproduced"
            if name not in provenance["verified_modules"]:
                provenance["verified_modules"].append(name)
            if name in provenance["isolated_modules"]:
                provenance["isolated_modules"].remove(name)
        provenance["verified_modules"] = [name for name in modules if name in provenance["verified_modules"]]
        provenance["isolated_modules"] = [name for name in modules if name in provenance["isolated_modules"]]
        if not provenance["isolated_modules"]:
            statuses = set(provenance["module_status"].values())
            provenance["status"] = "verified-complete" if statuses == {"verified-complete"} else "verified-reproduced"
            provenance["reason"] = "generated sources were reproduced in this build for %s" % ", ".join(reproduced_modules)
        elif provenance["verified_modules"]:
            provenance["status"] = "partial"
    provenance["reproduced_modules"] = reproduced_modules
    provenance["reproduction_proof"] = reproduction_proof if reproduced_modules else None
    provenance_status = {name: provenance["module_status"].get(name, "unverified-incomplete")
                         for name in modules}
    profile = args.profile or "none"

    lift_compile = compile_action(
        "lift", title, compiler, list(args.flag), [],
        list(args.lift_include), profile, headers, roots
    )
    lift_compile_scoped = compile_action_scoped(
        "lift", title, compiler, list(args.flag), [],
        list(args.lift_include), profile, roots
    )
    boot_compile = compile_action(
        "boot", title, compiler, list(args.flag), list(args.define),
        list(args.include), profile, headers, roots
    )
    boot_compile_scoped = compile_action_scoped(
        "boot", title, compiler, list(args.flag), list(args.define),
        list(args.include), profile, roots
    )
    lift_sig = lift_action_spec(title, lift_compile, extras, lifter, lifter_record_label)
    lift_base = lift_action_spec(title, lift_compile_scoped, extras, lifter, lifter_record_label)
    module_actions = {}
    for name in modules:
        module_include_label = roots.label(generated_root / name)
        module_lifter = (lifter.get("module_digests") or {}).get(name, "missing")
        module_actions[name] = module_action_spec(
            title, name, lift_sig, module_include_label, generated_modules[name],
            module_lifter, provenance_status.get(name, "unverified-incomplete"),
        )

    lift_obj_root = Path(args.lift_obj_root) if getattr(args, "lift_obj_root", "") else None
    lift_objects = {}
    for name in modules:
        generated_dir = generated_root / name
        module_include_label = roots.label(generated_dir)
        module_lifter = (lifter.get("module_digests") or {}).get(name, "missing")
        objects = {}
        if generated_dir.is_dir():
            for source_path in sorted(generated_dir.glob("*.cpp")):
                obj_name = source_path.stem + ".o"
                dep_path = ""
                if lift_obj_root is not None:
                    dep_path = str(lift_obj_root / name / (source_path.stem + ".o.d"))
                spec = lift_object_spec(
                    title, name, obj_name, source_path, dep_path, lift_compile_scoped,
                    lift_base, module_lifter, module_include_label, roots,
                )
                dep_status, dep_raw, dep_reason = depfile_prereqs(dep_path)
                objects[obj_name] = {
                    "object_name": obj_name,
                    "source_name": source_path.name,
                    "source_path": str(source_path),
                    "source_label": roots.label(source_path),
                    "depfile_path": dep_path,
                    "identity": spec["identity"],
                    "digest": spec["digest"],
                    "spec": spec["spec"],
                    "depfile": spec["depfile"],
                    "depfile_status": dep_status,
                    "depfile_reason": dep_reason,
                    "depfile_prerequisites_raw": dep_raw,
                }
        lift_objects[name] = objects

    boot_sources = list(args.boot_source)
    per_source_extras: dict[str, list[str]] = {}
    for item in args.per_source_extra:
        if "\t" not in item:
            continue
        source, extra = item.split("\t", 1)
        per_source_extras.setdefault(source, []).append(extra)
    boot_objects = {}
    for source in boot_sources:
        name = Path(source).stem
        depfile = args.boot_depfile_for.get(source) if args.boot_depfile_for else None
        if not depfile:
            if args.boot_obj_dir:
                depfile = str(Path(args.boot_obj_dir) / (name + ".o.d"))
            else:
                depfile = ""
        spec = boot_object_spec(
            title, source, per_source_extras.get(source, []), boot_compile_scoped,
            depfile, roots,
        )
        dep_status, dep_raw, dep_reason = depfile_prereqs(depfile)
        boot_objects[name] = {
            "source": roots.label(source),
            "source_path": source,
            "depfile_path": depfile,
            "identity": spec["identity"],
            "digest": spec["digest"],
            "spec": spec["spec"],
            "depfile": spec["depfile"],
            "depfile_status": dep_status,
            "depfile_reason": dep_reason,
            "depfile_prerequisites_raw": dep_raw,
        }

    runtime_archives = []
    for raw in args.runtime_archive:
        runtime_archives.append({
            "label": roots.label(raw),
            "path": raw,
            "sha256": file_digest(raw, roots),
        })
    lift_archives = []
    for raw in args.lift_archive:
        lift_archives.append({
            "label": roots.label(raw),
            "path": raw,
            "sha256": file_digest(raw, roots),
        })
    module_archives = {}
    for item in getattr(args, "module_archive", []) or []:
        if "=" not in item:
            continue
        name, raw = item.split("=", 1)
        module_archives[name] = {
            "path": raw,
            "label": roots.label(raw),
            "sha256": file_digest(raw, roots),
        }
    link_args_norm = [roots.normalize_flag(token) for token in args.link_arg]
    link_closure = {
        "schema": "nxrt.linked-closure/1",
        "platform_namespace": platform_namespace(),
        "title": title,
        "boot_compile_action": boot_compile["signature"],
        "lift_action": lift_sig["signature"],
        "boot_objects": [
            {"name": name, "source": info["source"], "identity": info["identity"]}
            for name, info in sorted(boot_objects.items())
        ],
        "lift_objects": {
            module: {
                obj: {"source": info["source_label"], "identity": info["identity"]}
                for obj, info in sorted(objects.items())
            }
            for module, objects in sorted(lift_objects.items())
        },
        "runtime_archives": runtime_archives,
        "lift_archives": lift_archives,
        "module_archives": module_archives,
        "link_args": link_args_norm,
    }
    link_closure["digest"] = canonical_digest(link_closure)

    return {
        "schema": SCHEMA_CONTEXT,
        "platform_namespace": platform_namespace(),
        "title": title,
        "roots": roots.roots_raw,
        "rt": str(rt.resolve()) if rt.exists() else str(rt),
        "install": str(install.resolve()) if install.exists() else str(install),
        "runtime_build": str(Path(runtime_build).resolve()) if runtime_build and Path(runtime_build).exists() else (str(runtime_build) if runtime_build else ""),
        "generated_root": str(generated_root.resolve()) if generated_root.exists() else str(generated_root),
        "compiler": compiler,
        "helper_headers": headers,
        "extra_files": extras,
        "lifter_inputs": lifter,
        "lifter_record_label": lifter_record_label,
        "generated_sources": {
            "root_label": roots.label(generated_root),
            "combined": generated_combined,
            "modules": generated_modules,
        },
        "provenance": provenance,
        "compile_actions": {
            "lift": lift_compile,
            "lift_scoped": lift_compile_scoped,
            "boot": boot_compile,
            "boot_scoped": boot_compile_scoped,
            "modules": module_actions,
        },
        "lift_action": lift_sig,
        "lift_action_base": lift_base,
        "lift_objects": lift_objects,
        "boot_objects": boot_objects,
        "linked_closure": link_closure,
        "runtime_archives": runtime_archives,
        "lift_archives": lift_archives,
        "module_archives": module_archives,
        "link_args": link_args_norm,
        "profile": profile,
        "flags": [roots.normalize_flag(token) for token in args.flag],
        "defines": [roots.normalize_flag(token) for token in args.define],
        "include_args": roots.normalize_includes(list(args.include)),
        "lift_include_args": roots.normalize_includes(list(args.lift_include)),
        "modules": modules,
        "boot_sources": boot_sources,
        "per_source_extras": {k: [roots.normalize_flag(x) for x in v] for k, v in per_source_extras.items()},
        "per_source_extras_raw": per_source_extras,
        "stage_maps": [list(item.split("=", 1)) for item in args.stage_map if "=" in item],
        "lifter_action": {
            "invoked": getattr(args, "lifter_invoked", ""),
            "regenerated": getattr(args, "lifter_regenerated", ""),
            "before": getattr(args, "lifter_before", ""),
            "after": getattr(args, "lifter_after", ""),
            "forced": getattr(args, "lifter_forced", ""),
        },
    }


def _copy_or_skip(src: str, dst: str) -> None:
    dst_path = Path(dst)
    src_path = Path(src)
    if dst_path.is_file():
        try:
            if sha256_file(dst_path) == sha256_file(src_path):
                return
        except OSError:
            pass
    dst_path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=dst_path.name + ".tmp-", dir=str(dst_path.parent))
    os.close(fd)
    try:
        shutil.copy2(src_path, tmp_name)
        os.replace(tmp_name, dst_path)
    finally:
        if os.path.exists(tmp_name):
            os.unlink(tmp_name)


def _dir_matches(src: str, dst: str) -> bool:
    src_root = Path(src)
    dst_root = Path(dst)
    if not src_root.is_dir() or not dst_root.is_dir():
        return False
    src_files = {p.relative_to(src_root).as_posix(): p for p in src_root.rglob("*") if p.is_file()}
    dst_files = {p.relative_to(dst_root).as_posix(): p for p in dst_root.rglob("*") if p.is_file()}
    if set(src_files) != set(dst_files):
        return False
    for rel, path in src_files.items():
        try:
            if sha256_file(path) != sha256_file(dst_files[rel]):
                return False
        except OSError:
            return False
    return True


def publish_generation(journal: str, pointer: str, state_file: str,
                       file_pairs: list[tuple[str, str]],
                       dir_pairs: list[tuple[str, str]]) -> int:
    journal_path = Path(journal)
    pointer_path = Path(pointer)
    # Nothing changed and the successful pointer already matches: leave every published output
    # and marker mtime untouched.
    unchanged = pointer_path.is_file() and pointer_path.read_bytes() == Path(state_file).read_bytes()
    if unchanged:
        for src, dst in file_pairs:
            if not Path(dst).is_file() or sha256_file(src) != sha256_file(dst):
                unchanged = False
                break
    if unchanged:
        for src, dst in dir_pairs:
            if not _dir_matches(src, dst):
                unchanged = False
                break
    if unchanged:
        return 0
    journal_path.parent.mkdir(parents=True, exist_ok=True)
    journal_path.write_text(canonical_bytes({
        "schema": "nxrt.publish-journal/1",
        "files": [list(pair) for pair in file_pairs],
        "dirs": [list(pair) for pair in dir_pairs],
    }).decode("utf-8") + "\n", encoding="utf-8")
    # An interrupted earlier publication never gets to keep an authoritative pointer.
    try:
        if pointer_path.exists():
            pointer_path.unlink()
    except OSError:
        pass
    file_backups: list[tuple[str, str | None]] = []
    dir_backups: list[tuple[str, str | None]] = []
    skipped_files: set[str] = set()
    skipped_dirs: set[str] = set()
    try:
        for src, dst in file_pairs:
            dst_path = Path(dst)
            if dst_path.is_file():
                try:
                    if sha256_file(src) == sha256_file(dst_path):
                        skipped_files.add(dst)
                        continue
                except OSError:
                    pass
            backup = None
            if dst_path.is_file():
                backup = dst + ".publish-old"
                try:
                    os.replace(dst_path, backup)
                except OSError:
                    backup = None
            file_backups.append((dst, backup))
            _copy_or_skip(src, dst)
        for src, dst in dir_pairs:
            dst_path = Path(dst)
            if _dir_matches(src, dst):
                skipped_dirs.add(dst)
                continue
            backup = None
            if dst_path.is_dir():
                backup = dst + ".publish-old"
                if Path(backup).exists():
                    shutil.rmtree(backup)
                os.replace(dst_path, backup)
            elif dst_path.exists():
                dst_path.unlink()
            dir_backups.append((dst, backup))
            tmp_new = dst + ".publish-new"
            if Path(tmp_new).exists():
                shutil.rmtree(tmp_new)
            shutil.copytree(src, tmp_new, copy_function=shutil.copy2)
            os.replace(tmp_new, dst_path)
        # Verify every published file and directory before committing the pointer.
        for src, dst in file_pairs:
            if not Path(dst).is_file() or sha256_file(src) != sha256_file(dst):
                raise RuntimeError("published file does not match the staged output: %s" % dst)
        for src, dst in dir_pairs:
            if not _dir_matches(src, dst):
                raise RuntimeError("published directory does not match the staged output: %s" % dst)
        state_bytes = Path(state_file).read_bytes()
        if not (pointer_path.is_file() and pointer_path.read_bytes() == state_bytes):
            tmp_state = str(pointer_path) + ".tmp"
            Path(tmp_state).write_bytes(state_bytes)
            os.replace(tmp_state, pointer_path)
        for _dst, backup in file_backups:
            if backup and os.path.exists(backup):
                os.unlink(backup)
        for _dst, backup in dir_backups:
            if backup and os.path.exists(backup):
                shutil.rmtree(backup)
        journal_path.unlink()
        return 0
    except Exception:
        for dst, backup in reversed(file_backups):
            try:
                if backup and os.path.exists(backup):
                    if os.path.isdir(dst):
                        shutil.rmtree(dst)
                    elif os.path.exists(dst):
                        os.unlink(dst)
                    os.replace(backup, dst)
                elif not backup and os.path.exists(dst):
                    os.unlink(dst)
            except OSError:
                pass
        for dst, backup in reversed(dir_backups):
            try:
                if backup and os.path.exists(backup):
                    if os.path.isdir(dst):
                        shutil.rmtree(dst)
                    elif os.path.exists(dst):
                        os.unlink(dst)
                    os.replace(backup, dst)
            except OSError:
                pass
        raise


def query_field(document, key: str):
    value = document
    for part in key.split("."):
        if isinstance(value, dict):
            value = value.get(part)
        elif isinstance(value, list):
            value = value[int(part)]
        else:
            return None
    return value


def render_field(value) -> str:
    if value is None:
        return ""
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (dict, list)):
        return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=True)
    return str(value)


def context_cli(argv: list[str]) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", default="")
    parser.add_argument("--title", required=True)
    parser.add_argument("--rt", required=True)
    parser.add_argument("--install", required=True)
    parser.add_argument("--runtime-build", default="")
    parser.add_argument("--compiler", required=True)
    parser.add_argument("--flag", action="append", default=[])
    parser.add_argument("--define", action="append", default=[])
    parser.add_argument("--include", action="append", default=[])
    parser.add_argument("--lift-include", action="append", default=[])
    parser.add_argument("--extra-file", action="append", default=[])
    parser.add_argument("--extra-header-root", action="append", default=[])
    parser.add_argument("--profile", default="none")
    parser.add_argument("--lifter-record", default="")
    parser.add_argument("--lifter-kind", choices=["records", "manifest"], default="records")
    parser.add_argument("--generated-root", required=True)
    parser.add_argument("--module", action="append", default=[])
    parser.add_argument("--boot-source", action="append", default=[])
    parser.add_argument("--per-source-extra", action="append", default=[])
    parser.add_argument("--boot-obj-dir", default="")
    parser.add_argument("--lift-obj-root", default="")
    parser.add_argument("--boot-depfile", nargs=2, action="append", default=[])
    parser.add_argument("--stage-map", action="append", default=[])
    parser.add_argument("--provenance", default="")
    parser.add_argument("--reproduced-module", action="append", default=[])
    parser.add_argument("--runtime-archive", action="append", default=[])
    parser.add_argument("--lift-archive", action="append", default=[])
    parser.add_argument("--module-archive", action="append", default=[])
    parser.add_argument("--link-arg", action="append", default=[])
    parser.add_argument("--lifter-invoked", default="")
    parser.add_argument("--lifter-regenerated", default="")
    parser.add_argument("--lifter-forced", default="")
    parser.add_argument("--lifter-before", default="")
    parser.add_argument("--lifter-after", default="")
    parser.add_argument("--query", default="")
    args = parser.parse_args(argv)
    args.boot_depfile_for = {src: dep for src, dep in args.boot_depfile}
    document = build_context(args)
    encoded = json.dumps(document, indent=2, sort_keys=True) + "\n"
    if args.out:
        Path(args.out).parent.mkdir(parents=True, exist_ok=True)
        tmp = args.out + ".tmp"
        Path(tmp).write_text(encoded, encoding="utf-8")
        os.replace(tmp, args.out)
    if args.query:
        print(render_field(query_field(document, args.query)))
    elif not args.out:
        print(encoded, end="")
    return 0




def root_inventory_cli(argv: list[str]) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dir", required=True)
    parser.add_argument("--rt", default="")
    parser.add_argument("--install", default="")
    parser.add_argument("--runtime-build", default="")
    parser.add_argument("--stage-map", action="append", default=[])
    parser.add_argument("--query", default="digest")
    args = parser.parse_args(argv)
    rt = args.rt or os.path.abspath(os.path.join(args.dir, "..", "..", "..", "..", "runtime-native"))
    install = args.install or os.path.abspath(os.path.join(args.dir, "..", "..", "..", ".."))
    roots = Roots(rt, install, args.runtime_build or None, [
        tuple(item.split("=", 1)) for item in args.stage_map if "=" in item
    ])
    document = generated_root_inventory(args.dir, roots)
    if args.query == "json":
        print(json.dumps(document, indent=2, sort_keys=True))
    else:
        print(render_field(query_field(document, args.query)))
    return 0


def write_boot_marker_cli(argv: list[str]) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--context", required=True)
    parser.add_argument("--name", required=True)
    parser.add_argument("--obj-dir", required=True)
    parser.add_argument("--out", required=True)
    args = parser.parse_args(argv)
    context = json.loads(Path(args.context).read_text(encoding="utf-8"))
    roots = Roots(context["rt"], context["install"], context.get("runtime_build") or None,
                  [tuple(item) for item in context.get("stage_maps", [])])
    info = context["boot_objects"][args.name]
    obj_path = Path(args.obj_dir) / (args.name + ".o")
    if not obj_path.is_file():
        raise SystemExit("boot marker: object is missing: %s" % obj_path)
    document = boot_marker_document(
        context["title"], args.name,
        {"identity": info["identity"], "depfile": info["depfile"]},
        sha256_file(obj_path), info["source_path"], roots,
    )
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    tmp = out.with_name(out.name + ".tmp")
    tmp.write_text(json.dumps(document, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    os.replace(tmp, out)
    return 0


def write_lift_object_marker_cli(argv: list[str]) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--context", required=True)
    parser.add_argument("--module", required=True)
    parser.add_argument("--name", required=True)
    parser.add_argument("--obj-dir", required=True)
    parser.add_argument("--out", required=True)
    args = parser.parse_args(argv)
    context = json.loads(Path(args.context).read_text(encoding="utf-8"))
    roots = Roots(context["rt"], context["install"], context.get("runtime_build") or None,
                  [tuple(item) for item in context.get("stage_maps", [])])
    module = args.module
    name = args.name
    info = (context.get("lift_objects") or {}).get(module, {}).get(name)
    if not isinstance(info, dict):
        raise SystemExit("lift object marker: unknown object %s/%s" % (module, name))
    obj_path = Path(args.obj_dir) / name
    if not obj_path.is_file():
        raise SystemExit("lift object marker: object is missing: %s" % obj_path)
    source = Path(context["generated_root"]) / module / info["source_name"]
    dep_path = info.get("depfile_path") or str(Path(args.obj_dir) / (name[:-2] + ".o.d"))
    module_include_label = roots.label(Path(context["generated_root"]) / module)
    lifter_module = ((context.get("lifter_inputs") or {}).get("module_digests") or {}).get(module, "missing")
    spec = lift_object_spec(
        context["title"], module, name, source, dep_path,
        context["compile_actions"]["lift_scoped"], context["lift_action_base"],
        lifter_module, module_include_label, roots,
    )
    if spec["identity"] != info["identity"]:
        raise SystemExit("lift object marker: identity context does not describe the staged object %s/%s" % (module, name))
    document = lift_object_marker_document(
        context["title"], module, name, spec, sha256_file(obj_path), str(source), roots
    )
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    tmp = out.with_name(out.name + ".tmp")
    tmp.write_text(json.dumps(document, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    os.replace(tmp, out)
    return 0


def write_module_marker_cli(argv: list[str]) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--context", required=True)
    parser.add_argument("--module", required=True)
    parser.add_argument("--obj-dir", required=True)
    parser.add_argument("--archive", required=True)
    parser.add_argument("--out", required=True)
    args = parser.parse_args(argv)
    context = json.loads(Path(args.context).read_text(encoding="utf-8"))
    roots = Roots(context["rt"], context["install"], context.get("runtime_build") or None,
                  [tuple(item) for item in context.get("stage_maps", [])])
    module = args.module
    obj_dir = Path(args.obj_dir)
    objects = []
    for path in sorted(obj_dir.glob("*.o")):
        objects.append({"name": path.name, "sha256": sha256_file(path)})
    if not objects:
        raise SystemExit("module marker: no object files for %s" % module)
    lift_object_markers = {}
    for obj in objects:
        marker_path = obj_dir / (obj["name"] + ".identity.json")
        if not marker_path.is_file():
            raise SystemExit("module marker: lift object marker is missing for %s/%s" % (module, obj["name"]))
        lift_object_markers[obj["name"]] = sha256_file(marker_path)
    archive_info = parse_ar_archive(args.archive)
    if archive_info["status"] != "ok":
        raise SystemExit("module marker: archive is malformed: %s" % archive_info["reason"])
    expected_members = sorted(
        [{"name": item["name"], "sha256": item["sha256"]} for item in objects],
        key=lambda item: item["name"],
    )
    actual_members = sorted(
        [{"name": item["name"], "sha256": item["sha256"]} for item in archive_info["members"]],
        key=lambda item: item["name"],
    )
    if actual_members != expected_members:
        raise SystemExit("module marker: archive members do not match the object set for %s" % module)
    archive_doc = archive_expectation(
        module, objects, archive_info["sha256"], roots.label(args.archive)
    )
    generated = context["generated_sources"]["modules"][module]
    current_generated = generated_inventory(Path(context["generated_root"]) / module, roots)
    if current_generated["digest"] != generated["digest"]:
        raise SystemExit("module marker: generated sources changed for %s" % module)
    provenance_status = context["provenance"]["module_status"].get(
        module, "unverified-incomplete"
    )
    document = module_marker_document(
        context["title"], module, context["compile_actions"]["modules"][module],
        generated, context["lifter_inputs"], provenance_status, objects, archive_doc,
        lift_object_markers=lift_object_markers,
    )
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    tmp = out.with_name(out.name + ".tmp")
    tmp.write_text(json.dumps(document, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    os.replace(tmp, out)
    return 0


def write_provenance_cli(argv: list[str]) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--context", required=True)
    parser.add_argument("--out", required=True)
    args = parser.parse_args(argv)
    context = json.loads(Path(args.context).read_text(encoding="utf-8"))
    roots = Roots(context["rt"], context["install"], context.get("runtime_build") or None,
                  [tuple(item) for item in context.get("stage_maps", [])])
    generated_root = Path(context["generated_root"])
    modules = context["modules"]
    statuses = context["provenance"]["module_status"]
    for module in modules:
        status = statuses.get(module, "unverified-incomplete")
        if not provenance_is_verified(status):
            raise SystemExit("provenance: refusing to record an unverified module %s (%s)" % (module, status))
    proof = context["provenance"].get("reproduction_proof")
    module_entries = {}
    for module in modules:
        inv = generated_inventory(generated_root / module, roots)
        if inv["status"] != "ok":
            raise SystemExit("provenance: generated sources are unreadable for %s" % module)
        status = statuses.get(module, "verified-complete")
        entry = {
            "status": status,
            "files": inv["count"],
            "sha256": inv["digest"],
            "files_list": inv["files"],
        }
        if status == "verified-reproduced" and proof:
            entry["proof"] = proof
        module_entries[module] = entry
    root_inv = generated_root_inventory(generated_root, roots)
    if root_inv["status"] != "ok":
        raise SystemExit("provenance: generated root inventory is not readable")
    lifter_action = context.get("lifter_action") or {}
    document = {
        "schema": SCHEMA_PROVENANCE,
        "title": context["title"],
        "complete": True,
        "modules": module_entries,
        "tree": {
            "files": root_inv["count"],
            "sha256": root_inv["digest"],
            "files_list": root_inv["files"],
        },
        "evidence": {
            "source": "native build generation",
            "lifter_invoked": lifter_action.get("invoked", ""),
            "lifter_regenerated": lifter_action.get("regenerated", ""),
            "lifter_before": lifter_action.get("before", ""),
            "lifter_after": lifter_action.get("after", ""),
        },
    }
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    tmp = out.with_name(out.name + ".tmp")
    tmp.write_text(json.dumps(document, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    os.replace(tmp, out)
    return 0


def _safe_reason(text: str) -> str:
    return (text or "").replace("\t", " ").replace("\n", " ").replace("\r", " ")


def _load_reuse_pointer(args, title: str):
    pointer = None
    source = "missing"
    note = ""
    if not args.recovered and args.pointer and os.path.isfile(args.pointer):
        try:
            candidate = json.loads(Path(args.pointer).read_text(encoding="utf-8"))
            if isinstance(candidate, dict) and candidate.get("schema") == SCHEMA_STATE:
                pointer = candidate
                source = "pointer"
        except (OSError, ValueError):
            pointer = None
    if pointer is None and not args.recovered:
        identity_path = getattr(args, "build_identity", "") or ""
        if identity_path and os.path.isfile(identity_path):
            try:
                doc = json.loads(Path(identity_path).read_text(encoding="utf-8"))
            except (OSError, ValueError):
                doc = None
            if isinstance(doc, dict) and doc.get("title") == title:
                state = doc.get("state")
                if isinstance(state, dict) and state.get("schema") == SCHEMA_STATE:
                    pointer = state
                    source = "build-identity"
                    note = "generation pointer bootstrapped from validated build-identity state"
    return pointer, source, note


def _lift_object_reuse(module_dir: Path, obj_name: str, info: dict, provenance_verified: bool,
                       recovered: bool, expected_provenance: str):
    reason = ""
    if not provenance_verified:
        reason = (
            "generated-source provenance is %s (isolated unverified; "
            "re-derivation proof required before fresh reuse)" % expected_provenance
        )
        return {"fresh": False, "reason": reason, "marker_sha256": "", "actual_sha": ""}
    if recovered:
        return {"fresh": False, "reason": "an interrupted publication journal is present", "marker_sha256": "", "actual_sha": ""}
    obj_path = module_dir / obj_name
    dep_path = Path(info["depfile_path"]) if info.get("depfile_path") else module_dir / (obj_name[:-2] + ".o.d")
    marker_path = module_dir / (obj_name + ".identity.json")
    if not obj_path.is_file():
        return {"fresh": False, "reason": "lift object is missing", "marker_sha256": "", "actual_sha": ""}
    if not dep_path.is_file():
        return {"fresh": False, "reason": "lift dependency file is missing", "marker_sha256": "", "actual_sha": ""}
    if not marker_path.is_file():
        return {"fresh": False, "reason": "lift object marker is missing", "marker_sha256": "", "actual_sha": ""}
    try:
        marker = json.loads(marker_path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        marker = None
    try:
        actual_sha = sha256_file(obj_path)
    except OSError:
        actual_sha = "unreadable"
    marker_sha = file_digest(marker_path)
    if marker is None or not isinstance(marker, dict) or marker.get("schema") != SCHEMA_LIFT_OBJECT_MARKER:
        reason = "lift object marker is missing or invalid"
    elif marker.get("identity") != info["identity"]:
        reason = "lift object source, dependency content or compile action changed"
    elif marker.get("object_sha256") != actual_sha:
        reason = "lift object differs from its marker"
    elif marker.get("source_label") != info["source_label"]:
        reason = "lift object source label differs from its marker"
    elif marker.get("depfile_digest") != info["depfile"]["digest"]:
        reason = "lift dependency contents differ from the object marker"
    elif info.get("depfile_status") != "ok":
        reason = "lift dependency file is not readable (%s)" % (info.get("depfile_reason") or info.get("depfile_status") or "missing")
    return {"fresh": not reason, "reason": reason, "marker_sha256": marker_sha, "actual_sha": actual_sha}


def _boot_object_reuse(boot_dir: Path, name: str, info: dict, recovered: bool):
    if recovered:
        return {"fresh": False, "reason": "an interrupted publication journal is present"}
    obj_path = boot_dir / (name + ".o")
    dep_path = boot_dir / (name + ".o.d")
    marker_path = boot_dir / (name + ".o.identity.json")
    if not obj_path.is_file():
        return {"fresh": False, "reason": "boot object is missing"}
    if not dep_path.is_file():
        return {"fresh": False, "reason": "boot dependency file is missing"}
    if not marker_path.is_file():
        return {"fresh": False, "reason": "boot object marker is missing"}
    try:
        marker = json.loads(marker_path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        marker = None
    try:
        actual_sha = sha256_file(obj_path)
    except OSError:
        actual_sha = "unreadable"
    if marker is None or not isinstance(marker, dict) or marker.get("schema") != SCHEMA_BOOT_MARKER:
        return {"fresh": False, "reason": "boot object marker is missing or invalid"}
    if info.get("depfile_status") != "ok":
        return {"fresh": False, "reason": "boot dependency file is not readable (%s)" % (info.get("depfile_reason") or info.get("depfile_status") or "missing")}
    if marker.get("identity") != info["identity"]:
        return {"fresh": False, "reason": "boot object source, dependency content or compile action changed"}
    if marker.get("object_sha256") != actual_sha:
        return {"fresh": False, "reason": "boot object differs from its marker"}
    return {"fresh": True, "reason": ""}


def check_reuse(args) -> dict:
    context = json.loads(Path(args.context).read_text(encoding="utf-8"))
    roots = Roots(context["rt"], context["install"], context.get("runtime_build") or None,
                  [tuple(item) for item in context.get("stage_maps", [])])
    pointer, pointer_source, pointer_note = _load_reuse_pointer(args, context["title"])
    lift_primary_status = "missing"
    lift_primary_value = ""
    if os.path.isfile(args.lift_flags):
        try:
            lift_primary_value = Path(args.lift_flags).read_text(encoding="utf-8").splitlines()[0].strip()
        except (OSError, IndexError):
            lift_primary_value = ""
        if not lift_primary_value:
            lift_primary_status = "conflict"
        elif lift_primary_value == context["lift_action_base"]["signature"]:
            lift_primary_status = "ok"
        else:
            lift_primary_status = "conflict"
    lift_allowed = not args.recovered
    if args.recovered:
        lift_reason = "an interrupted publication journal is present"
    elif pointer is None:
        lift_reason = "no generation pointer; object markers decide reuse"
    else:
        lift_reason = ""
    if pointer_note:
        lift_reason = (lift_reason + "; " if lift_reason else "") + pointer_note
    boot_primary_status = "missing"
    if os.path.isfile(args.boot_flags):
        try:
            boot_value = Path(args.boot_flags).read_text(encoding="utf-8").splitlines()[0].strip()
        except (OSError, IndexError):
            boot_value = ""
        if not boot_value:
            boot_primary_status = "conflict"
        elif boot_value == context["compile_actions"]["boot_scoped"]["signature"]:
            boot_primary_status = "ok"
        else:
            boot_primary_status = "conflict"
    boot_allowed = not args.recovered
    if args.recovered:
        boot_reason = "an interrupted publication journal is present"
    elif pointer is None:
        boot_reason = "no generation pointer; object markers decide reuse"
    else:
        boot_reason = ""
    decisions = {
        "lift": {
            "allowed": lift_allowed,
            "primary": lift_primary_status,
            "reason": lift_reason,
            "modules": {},
            "objects": {},
            "pointer": pointer_source,
        },
        "boot": {
            "allowed": boot_allowed,
            "primary": boot_primary_status,
            "reason": boot_reason,
            "objects": {},
        },
    }
    for module in context["modules"]:
        decision = {"fresh": False, "reason": "", "archive_fresh": False, "archive_reason": "", "objects": {}}
        module_dir = Path(args.lift_obj_root) / module
        expected_objects = context.get("lift_objects", {}).get(module, {})
        expected_provenance = context["provenance"]["module_status"].get(
            module, "unverified-incomplete"
        )
        provenance_verified = provenance_is_verified(expected_provenance)
        primary_conflict = lift_primary_status == "conflict"
        object_reasons = []
        for obj_name, info in sorted(expected_objects.items()):
            if primary_conflict:
                obj_decision = {
                    "fresh": False,
                    "reason": "lift primary marker conflicts with the current lift action",
                    "marker_sha256": "",
                    "actual_sha": "",
                }
            else:
                obj_decision = _lift_object_reuse(
                    module_dir, obj_name, info, provenance_verified, args.recovered, expected_provenance
                )
            decision["objects"][obj_name] = obj_decision
            decisions["lift"]["objects"]["%s/%s" % (module, obj_name)] = obj_decision
            if not obj_decision["fresh"]:
                object_reasons.append("%s: %s" % (obj_name, obj_decision["reason"]))
        extra_objects = []
        if module_dir.is_dir():
            known = set(expected_objects)
            for obj_path in sorted(module_dir.glob("*.o")):
                if obj_path.name not in known:
                    extra_objects.append(obj_path.name)
        if not expected_objects:
            reason = "no generated translation units are present for the module"
        elif object_reasons:
            reason = "; ".join(object_reasons[:3]) + (" ..." if len(object_reasons) > 3 else "")
        elif extra_objects:
            reason = "unexpected lift object(s) are present: %s" % ", ".join(extra_objects)
        elif not provenance_verified:
            reason = "generated-source provenance is %s" % expected_provenance
        else:
            reason = ""
        decision["fresh"] = not reason
        decision["reason"] = reason
        # Archive reuse is verified from the archive membership itself: every member must match
        # the current object bytes and the set must be exact, so a missing/lost pointer cannot
        # invalidate a provably current archive and a changed object always rebuilds it.
        archive_entry = (context.get("module_archives") or {}).get(module)
        archive_reason = ""
        if not provenance_verified:
            archive_reason = "generated-source provenance is not verified"
        elif args.recovered:
            archive_reason = "an interrupted publication journal is present"
        elif not decision["fresh"]:
            archive_reason = "lift objects changed"
        elif not archive_entry:
            archive_reason = "no archived path is configured"
        else:
            archive_path = Path(archive_entry["path"])
            if not archive_path.is_file():
                archive_reason = "lift archive is missing"
            else:
                archive_info = parse_ar_archive(archive_path)
                if archive_info["status"] != "ok":
                    archive_reason = "lift archive is malformed: %s" % archive_info["reason"]
                else:
                    expected_members = []
                    for obj_name in sorted(expected_objects):
                        obj_path = module_dir / obj_name
                        try:
                            expected_members.append({"name": obj_name, "sha256": sha256_file(obj_path)})
                        except OSError:
                            expected_members.append({"name": obj_name, "sha256": "unreadable"})
                    actual_members = sorted(
                        [{"name": item["name"], "sha256": item["sha256"]} for item in archive_info["members"]],
                        key=lambda item: item["name"],
                    )
                    if actual_members != expected_members:
                        archive_reason = "archive members do not match the object set"
        decision["archive_fresh"] = not archive_reason
        decision["archive_reason"] = archive_reason
        decisions["lift"]["modules"][module] = decision
    for source in context["boot_sources"]:
        name = Path(source).stem
        info = context["boot_objects"][name]
        if boot_primary_status == "conflict":
            decision = {
                "fresh": False,
                "reason": "boot primary marker conflicts with the current boot compile action",
            }
        else:
            decision = _boot_object_reuse(Path(args.boot_obj_dir), name, info, args.recovered)
        decisions["boot"]["objects"][name] = {
            "fresh": decision["fresh"],
            "reason": decision["reason"],
        }
    return decisions


def check_reuse_cli(argv: list[str]) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--context", required=True)
    parser.add_argument("--pointer", required=True)
    parser.add_argument("--build-identity", default="")
    parser.add_argument("--recovered", default="0")
    parser.add_argument("--lift-flags", required=True)
    parser.add_argument("--boot-flags", required=True)
    parser.add_argument("--lift-obj-root", required=True)
    parser.add_argument("--boot-obj-dir", required=True)
    parser.add_argument("--script", default="")
    parser.add_argument("--json-out", default="")
    args = parser.parse_args(argv)
    args.recovered = args.recovered in ("1", "true", "yes")
    decisions = check_reuse(args)
    if args.json_out:
        Path(args.json_out).write_text(json.dumps(decisions, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print("lift\tallowed\t%d\t%s" % (1 if decisions["lift"]["allowed"] else 0, _safe_reason(decisions["lift"]["reason"])))
    print("lift\tprimary\t%s\t%s" % (decisions["lift"]["primary"], ""))
    print("boot\tallowed\t%d\t%s" % (1 if decisions["boot"]["allowed"] else 0, _safe_reason(decisions["boot"]["reason"])))
    print("boot\tprimary\t%s\t%s" % (decisions["boot"]["primary"], ""))
    for module, decision in decisions["lift"]["modules"].items():
        print("module\t%s\t%d\t%s" % (module, 1 if decision["fresh"] else 0, _safe_reason(decision["reason"])))
        print("module_archive\t%s\t%d\t%s" % (module, 1 if decision["archive_fresh"] else 0, _safe_reason(decision["archive_reason"])))
        for obj_name, obj in decision.get("objects", {}).items():
            print("lift_object\t%s/%s\t%d\t%s" % (
                module, obj_name, 1 if obj["fresh"] else 0, _safe_reason(obj["reason"])
            ))
    for name, decision in decisions["boot"]["objects"].items():
        print("boot_object\t%s\t%d\t%s" % (name, 1 if decision["fresh"] else 0, _safe_reason(decision["reason"])))
    return 0


def changed_modules_cli(argv: list[str]) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--before", required=True)
    parser.add_argument("--after", required=True)
    parser.add_argument("--module", action="append", default=[])
    args = parser.parse_args(argv)
    def load(path):
        try:
            doc = json.loads(Path(path).read_text(encoding="utf-8"))
        except (OSError, ValueError):
            return {}
        files = {}
        for entry in doc.get("files", []) or []:
            rel = entry.get("path", "")
            if "/" in rel:
                top, rest = rel.split("/", 1)
                files.setdefault(top, {})[rest] = entry.get("sha256", "")
        return files
    before = load(args.before)
    after = load(args.after)
    changed = []
    for module in args.module:
        if before.get(module) != after.get(module):
            changed.append(module)
    for module in changed:
        print(module)
    return 0

def signature_cli(argv: list[str]) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--kind", choices=["lift", "boot"], required=True)
    parser.add_argument("--rt", required=True)
    parser.add_argument("--install", default="")
    parser.add_argument("--runtime-build", default="")
    parser.add_argument("--title", default="")
    parser.add_argument("--compiler", default=os.environ.get("CODEGEN_CXX", "clang++"))
    parser.add_argument("--flag", action="append", default=[])
    parser.add_argument("--define", action="append", default=[])
    parser.add_argument("--include", action="append", default=[])
    parser.add_argument("--extra-file", action="append", default=[])
    parser.add_argument("--extra-header-root", action="append", default=[])
    parser.add_argument("--profile", default="none")
    parser.add_argument("--lifter-record", default="")
    parser.add_argument("--lifter-kind", choices=["records", "manifest"], default="records")
    parser.add_argument("--stage-map", action="append", default=[])
    args = parser.parse_args(argv)
    rt = Path(args.rt)
    install = args.install or os.path.abspath(os.path.join(str(rt), ".."))
    roots = Roots(rt, install, args.runtime_build or None, [
        tuple(item.split("=", 1)) for item in args.stage_map if "=" in item
    ])
    compiler = compiler_identity(args.compiler, roots)
    headers = header_inventory(rt, roots, list(args.extra_header_root))
    action = compile_action(
        args.kind, args.title, compiler, list(args.flag), list(args.define),
        list(args.include), args.profile, headers, roots,
    )
    if args.kind == "boot":
        print(action["signature"])
        return 0
    extras = extra_file_inventory(list(args.extra_file), roots)
    lifter = parse_lifter_inputs(args.lifter_record or None, args.lifter_kind)
    lift_record_label = roots.label(args.lifter_record) if args.lifter_record else "none"
    lift = lift_action_spec(args.title, action, extras, lifter, lift_record_label)
    print(lift["signature"])
    return 0


def inventory_cli(argv: list[str]) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dir", required=True)
    parser.add_argument("--rt", default="")
    parser.add_argument("--install", default="")
    parser.add_argument("--runtime-build", default="")
    parser.add_argument("--stage-map", action="append", default=[])
    parser.add_argument("--query", default="digest")
    args = parser.parse_args(argv)
    rt = args.rt or os.path.abspath(os.path.join(args.dir, "..", "..", "..", "..", "runtime-native"))
    install = args.install or os.path.abspath(os.path.join(args.dir, "..", "..", "..", ".."))
    roots = Roots(rt, install, args.runtime_build or None, [
        tuple(item.split("=", 1)) for item in args.stage_map if "=" in item
    ])
    document = generated_inventory(args.dir, roots)
    if args.query == "json":
        print(json.dumps(document, indent=2, sort_keys=True))
    else:
        print(render_field(query_field(document, args.query)))
    return 0 if document.get("status") == "ok" else 1


def main(argv: list[str] | None = None) -> int:
    argv = list(sys.argv[1:] if argv is None else argv)
    if not argv:
        print("usage: build_identity_lib.py <context|field|depfile|archive-info|publish>", file=sys.stderr)
        return 2
    command = argv[0]
    rest = argv[1:]
    if command == "context":
        return context_cli(rest)
    if command == "signature":
        return signature_cli(rest)
    if command == "inventory":
        return inventory_cli(rest)
    if command == "root-inventory":
        return root_inventory_cli(rest)
    if command == "write-boot-marker":
        return write_boot_marker_cli(rest)
    if command == "write-lift-object-marker":
        return write_lift_object_marker_cli(rest)
    if command == "write-module-marker":
        return write_module_marker_cli(rest)
    if command == "write-provenance":
        return write_provenance_cli(rest)
    if command == "check-reuse":
        return check_reuse_cli(rest)
    if command == "changed-modules":
        return changed_modules_cli(rest)
    if command == "field":
        parser = argparse.ArgumentParser()
        parser.add_argument("--file", required=True)
        parser.add_argument("--key", required=True)
        args = parser.parse_args(rest)
        document = json.loads(Path(args.file).read_text(encoding="utf-8"))
        print(render_field(query_field(document, args.key)))
        return 0
    if command == "depfile":
        parser = argparse.ArgumentParser()
        parser.add_argument("path")
        args = parser.parse_args(rest)
        status, prereqs, reason = depfile_prereqs(args.path)
        if status != "ok":
            print(reason, file=sys.stderr)
            return 1
        for item in prereqs:
            print(item)
        return 0
    if command == "archive-info":
        parser = argparse.ArgumentParser()
        parser.add_argument("path")
        args = parser.parse_args(rest)
        info = parse_ar_archive(args.path)
        print(json.dumps(info, indent=2, sort_keys=True))
        return 0 if info["status"] == "ok" else 1
    if command == "publish":
        parser = argparse.ArgumentParser()
        parser.add_argument("--journal", required=True)
        parser.add_argument("--pointer", required=True)
        parser.add_argument("--state-file", required=True)
        parser.add_argument("--file", action="append", default=[])
        parser.add_argument("--dir", action="append", default=[])
        args = parser.parse_args(rest)
        file_pairs = []
        for item in args.file:
            if "=" not in item:
                print("publish: --file needs SRC=DST", file=sys.stderr)
                return 2
            src, dst = item.split("=", 1)
            file_pairs.append((src, dst))
        dir_pairs = []
        for item in args.dir:
            if "=" not in item:
                print("publish: --dir needs SRC=DST", file=sys.stderr)
                return 2
            src, dst = item.split("=", 1)
            dir_pairs.append((src, dst))
        return publish_generation(args.journal, args.pointer, args.state_file, file_pairs, dir_pairs)
    print("unknown command: %s" % command, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main())
