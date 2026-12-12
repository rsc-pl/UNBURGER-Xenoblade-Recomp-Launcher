#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Write the native XB3 ELF install manifest (<install>/build/native/install-manifest.json).

The native target keeps its own manifest, separate from the Windows target's
<install>/build/install-manifest.json, and computes its ABI from the generated-code contract
(NXRECOMP_ABI_VERSION plus the nxrecomp headers) instead of a PE export table.

Lift reuse is by fingerprint, not "the file exists": the lift object is recomputed from the
exact patched ExeFS, the installed sites files and the installed lifter, and must equal the
Windows manifest's entry. A mismatch fails the run instead of writing a manifest that claims a
lift the archives were not compiled from.

The `link` payload covers the ABI, the CPU variant, the stub (module table + adapter +
play-defaults headers) and the runtime closure (runtime sources, game adapter, boot units, the
build script and the archives it links). The closure is what makes a shared-runtime change force
a relink instead of letting Setup reuse the previously linked ELF.

Only reads inputs. Writes exactly one file: <install>/build/native/install-manifest.json.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import re
import struct
import sys

MODULES = ("rtld", "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3")
PACKAGE_BUCKET = 0x40000
CPU_VARIANT = "x86_64+cx16"   # build_native_boot.sh: -mcx16, no -march=native and no +fma
EXECUTABLE = "xc3_boot"


def sha256_of(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def file_fingerprint_fast(path: pathlib.Path) -> str:
    """Upstream lift::file_fingerprint_fast: size + whole SHA, or first/last 64 KiB."""
    try:
        size = path.stat().st_size
    except OSError:
        return ""
    if size <= 262144:
        return "%d:%s" % (size, sha256_of(path))
    h = hashlib.sha256()
    with path.open("rb") as f:
        h.update(f.read(65536))
        f.seek(max(0, size - 65536))
        h.update(f.read(65536))
    return "%d:%s" % (size, h.hexdigest())


def hash_named_files(pairs) -> str:
    """Upstream _hash_named_files: sorted label\\0sha per readable file."""
    h = hashlib.sha256()
    for label, path in sorted(pairs, key=lambda kv: kv[0]):
        path = pathlib.Path(path)
        if path.is_file():
            h.update(label.encode("utf-8"))
            h.update(b"\0")
            h.update(sha256_of(path).encode("ascii"))
            h.update(b"\n")
    return h.hexdigest()


def find_sites(install: pathlib.Path) -> pathlib.Path:
    """The XB3 package places its site lists under app/xc3/sites (or app/sites).

    The path is discovered, not guessed: a directory without sites-main.txt is not accepted.
    """
    for candidate in (
        install / "app" / "xc3" / "sites",
        install / "app" / "sites",
        install / "app" / "xc3ns2" / "sites",
    ):
        if (candidate / "sites-main.txt").is_file():
            return candidate
    raise SystemExit(
        "lift: no sites-main.txt under %s; the XB3 package must install its lift site lists"
        % (install / "app")
    )


def lift_inputs_hash(install: pathlib.Path) -> dict:
    """Recompute the manifest's lift entry from the patched ExeFS and the installed sites."""
    nx_root = install / "app" / "tools" / "python" / "Lib" / "site-packages" / "nxrecomp"
    if not nx_root.is_dir():
        nx_root = install / "app" / "third_party" / "nxrecomp" / "recomp" / "nxrecomp"
    if not nx_root.is_dir():
        raise SystemExit("lift: no installed nxrecomp package under %s" % (install / "app"))
    nx_pairs = [("nxrecomp/" + f.relative_to(nx_root).as_posix(), f) for f in nx_root.rglob("*.py")]
    h_tool = hashlib.sha256()
    h_tool.update(("bucket=0x%x\n" % PACKAGE_BUCKET).encode("ascii"))
    h_tool.update(hash_named_files(nx_pairs).encode("ascii"))
    tool = h_tool.hexdigest()

    exefs = install / "build" / "exefs-patched"
    sites = find_sites(install)
    mods = {}
    for module in MODULES:
        module_file = exefs / module
        if not module_file.is_file():
            raise SystemExit("lift: missing %s" % module_file)
        h = hashlib.sha256()
        h.update(file_fingerprint_fast(module_file).encode("ascii"))
        h.update(b"\n")
        site_file = sites / ("sites-%s.txt" % module)
        if site_file.is_file():
            h.update(sha256_of(site_file).encode("ascii"))
        mods[module] = h.hexdigest()
    return {"tool": tool, "modules": mods}


def native_abi(runtime_native: pathlib.Path) -> dict:
    """The compile-time generated-code ABI: NXRECOMP_ABI_VERSION plus the nxrecomp headers."""
    ctx = runtime_native / "recomp" / "include" / "nxrecomp" / "ctx.h"
    nxrt_abi = runtime_native / "include" / "nxrt" / "abi.h"
    for needed in (ctx, nxrt_abi):
        if not needed.is_file():
            raise SystemExit("abi: missing %s" % needed)
    ctx_text = ctx.read_text(encoding="utf-8")
    m = re.search(r"^#define\s+NXRECOMP_ABI_VERSION\s+(\d+)", ctx_text, re.MULTILINE)
    if not m:
        raise SystemExit("abi: NXRECOMP_ABI_VERSION not found in %s" % ctx)
    version = int(m.group(1))
    abi_text = nxrt_abi.read_text(encoding="utf-8")
    m_abi = re.search(r"constexpr\s+uint32_t\s+kAbiVersion\s*=\s*(\d+)", abi_text)
    if not m_abi:
        raise SystemExit("abi: nxrt::kAbiVersion not found in %s" % nxrt_abi)
    k_abi_version = int(m_abi.group(1))
    if k_abi_version != version:
        raise SystemExit("abi: NXRECOMP_ABI_VERSION=%d but nxrt::kAbiVersion=%d" % (version, k_abi_version))

    headers = {}
    for header in sorted((runtime_native / "recomp" / "include" / "nxrecomp").glob("*.h")):
        headers["nxrecomp/" + header.name] = sha256_of(header)
    headers["nxrt/abi.h"] = sha256_of(nxrt_abi)
    signature = hash_named_files([(label, runtime_native / "recomp" / "include" / label)
                                  for label in headers if label.startswith("nxrecomp/")]
                                 + [("nxrt/abi.h", nxrt_abi)])
    return {
        "source": "nxrecomp_headers",
        "note": "NXRECOMP_ABI_VERSION + recomp headers; no PE exports (ELF target)",
        "version": version,
        "kAbiVersion": k_abi_version,
        "headers": headers,
        "count": len(headers),
        "sha256": signature,
    }


def read_elf_identity(exe: pathlib.Path) -> dict:
    data = exe.read_bytes()
    if len(data) < 64 or data[:4] != b"\x7fELF":
        raise SystemExit("artifact: %s is not an ELF file" % exe)
    ei_class, ei_data = data[4], data[5]
    if ei_class != 2 or ei_data != 1:
        raise SystemExit("artifact: %s is not a 64-bit little-endian ELF" % exe)
    e_type, e_machine = struct.unpack_from("<HH", data, 16)
    e_shoff = struct.unpack_from("<Q", data, 40)[0]
    e_shentsize, e_shnum = struct.unpack_from("<HH", data, 58)

    build_id = None
    for i in range(e_shnum):
        base = e_shoff + i * e_shentsize
        sh_type = struct.unpack_from("<I", data, base + 4)[0]
        sh_offset = struct.unpack_from("<Q", data, base + 24)[0]
        sh_size = struct.unpack_from("<Q", data, base + 32)[0]
        if sh_type != 7:   # SHT_NOTE
            continue
        pos, end = sh_offset, sh_offset + sh_size
        while pos + 12 <= end:
            namesz, descsz, ntype = struct.unpack_from("<III", data, pos)
            name_end = pos + 12 + ((namesz + 3) & ~3)
            desc_start = name_end
            desc_end = desc_start + descsz
            name = data[pos + 12:pos + 12 + namesz].rstrip(b"\0")
            if ntype == 3 and name == b"GNU" and desc_end <= end:
                build_id = data[desc_start:desc_end].hex()
                break
            pos = (desc_end + 3) & ~3
        if build_id:
            break
    if build_id is None:
        raise SystemExit("artifact: %s has no GNU build-id note" % exe)

    return {
        "path": EXECUTABLE,
        "format": "ELF 64-bit LSB executable, x86-64",
        "elf_type": "EXEC" if e_type == 2 else "DYN" if e_type == 3 else str(e_type),
        "machine": e_machine,
        "size": len(data),
        "sha256": hashlib.sha256(data).hexdigest(),
        "build_id": build_id,
    }


def native_stub_hash(runtime_native: pathlib.Path, upstream: pathlib.Path) -> str:
    """The module hand-off source, the XC3 equivalent of the XC2 stub hash.

    A monolithic ELF has no DLL border, so the stable identity of the hand-off is the module
    table header, the game adapter header and the registered game's play-default table. The
    play-defaults header is pure data compiled into the boot body, so a binding-only revision
    leaves the lift untouched; hashing it forces a relink. All three are source files, not a PE
    export table.
    """
    return hash_named_files([
        ("xc3/src/xc2_modules.h", upstream / "src" / "xc2_modules.h"),
        ("xc3ns2/xc3ns2_game.h", runtime_native / "games" / "xc3ns2" / "xc3ns2_game.h"),
        (
            "xc3ns2/xc3ns2_play_defaults.h",
            runtime_native / "games" / "xc3ns2" / "xc3ns2_play_defaults.h",
        ),
    ])


# The shared runtime archives build_native_boot.sh links into xc3_boot, in the script's own order.
RUNTIME_ARCHIVES = (
    "libnxrt_gfx.a",
    "libnxrt.a",
    "libnxrt_imgui.a",
    "libnxrt_volk.a",
    "libnxrt_tiling.a",
    "libnxrt_astc2bc7.a",
    "libnxrt_zstd.a",
    "_deps/sdl3-build/libSDL3.a",
)
# The upstream translation units the script compiles into the boot (BOOT_SRCS).
BOOT_UPSTREAM_SOURCES = ("xc3_boot.cpp", "xc3_fixes.cpp", "x2_audio301.cpp", "x2_opus301.cpp")
# The fixed files beside this script that decide the ELF: flags/includes/defines, the force-included
# shim and the int64 compatibility header.
BOOT_TARGET_FILES = (
    "build_native_boot.sh",
    "msvc_int64_compat.h",
    "windows_shim/windows.h",
)


def _collect_tree(root: pathlib.Path, label_prefix: str, skip_dirs=()) -> list:
    """Every regular file under `root` as (label, path); the walk is deterministic."""
    out = []
    if not root.is_dir():
        return out
    for path in sorted(root.rglob("*")):
        if not path.is_file():
            continue
        if any(part in skip_dirs for part in path.relative_to(root).parts[:-1]):
            continue
        out.append((label_prefix + "/" + path.relative_to(root).as_posix(), path))
    return out


def native_closure_hash(runtime_native: pathlib.Path, upstream: pathlib.Path) -> str:
    """Everything that decides xc3_boot apart from the lift.

    The fingerprint covers the runtime sources and headers, the game adapter, the boot target
    files, the shared build contracts and the linked runtime archives. A change to any of them
    changes the `link` identity and forces a relink, so an incremental update cannot reuse an ELF
    built from different inputs. The Rust `xb3_native_closure_hash` computes the same label set
    with the same algorithm.
    """
    pairs = []
    pairs += _collect_tree(runtime_native / "src", "src", ("tests",))
    pairs += _collect_tree(runtime_native / "include", "include", ("tests",))
    pairs += _collect_tree(runtime_native / "recomp" / "include", "recomp")
    pairs += _collect_tree(runtime_native / "games" / "xc3ns2", "games/xc3ns2", ("tests",))
    target = runtime_native / "targets" / "xc3ns2" / "native"
    for name in BOOT_TARGET_FILES:
        pairs.append(("target/" + name, target / name))
    pairs += _collect_tree(target / "patches", "target/patches")
    # The build script sources two contracts from `targets/shared/`: the runtime archive freshness
    # graph and the lifted-object code-generation signature. Editing either changes the produced
    # ELF without touching `build_native_boot.sh`, so they belong to the same closure the Rust
    # `xb3_native_closure_hash` already hashes. Keeping the two label sets identical is what stops
    # the launcher from rejecting the script's manifest ("runtime closure changed after the build
    # script's link") on every shared-contract edit.
    pairs += _collect_tree(runtime_native / "targets" / "shared", "target/shared")
    for name in BOOT_UPSTREAM_SOURCES:
        pairs.append(("upstream/src/" + name, upstream / "src" / name))
    build = runtime_build_dir(runtime_native)
    if build is not None:
        for name in RUNTIME_ARCHIVES:
            pairs.append(("runtime/" + name, build / name))
        # The boot also links the static NGX loader when the runtime was configured with the SDK.
        # The Rust `ngx_link_archive` adds the same label under the same conditions, so a changed
        # SDK forces a relink and the launcher accepts this manifest instead of rejecting it.
        ngx = ngx_link_archive(build)
        if ngx is not None:
            pairs.append(("runtime/ngx/libnvsdk_ngx.a", ngx))
    return hash_named_files(pairs)


def ngx_sdk_dir() -> pathlib.Path | None:
    """The SDK directory the build script resolves: an explicit override, then the managed cache."""
    explicit = os.environ.get("NXRT_NGX_SDK_DIR")
    if explicit:
        return pathlib.Path(explicit)
    cache = os.environ.get("XDG_CACHE_HOME")
    if cache:
        return pathlib.Path(cache) / "xenoblade-launcher" / "ngx-sdk"
    home = os.environ.get("HOME")
    if home:
        return pathlib.Path(home) / ".cache" / "xenoblade-launcher" / "ngx-sdk"
    return None


def ngx_link_archive(build: pathlib.Path) -> pathlib.Path | None:
    """`lib/libnvsdk_ngx.a` when the prepared build has the NGX path and the SDK exists."""
    try:
        ninja = (build / "build.ninja").read_text(encoding="utf-8", errors="replace")
    except OSError:
        return None
    if "NXRT_HAVE_NGX_LINUX=1" not in ninja:
        return None
    sdk = ngx_sdk_dir()
    if sdk is None:
        return None
    archive = sdk / "lib" / "libnvsdk_ngx.a"
    return archive if archive.is_file() else None


def runtime_build_dir(runtime_native: pathlib.Path) -> pathlib.Path | None:
    """$NXRT_GFX_BUILD when set (the script honours the same variable), else the repo gfx tree."""
    explicit = os.environ.get("NXRT_GFX_BUILD")
    if explicit:
        return pathlib.Path(explicit)
    if runtime_native.parent:
        return runtime_native.parent / "build"
    return None


def write_lift_state(install: pathlib.Path, records: pathlib.Path | None) -> dict:
    """Record the lift entry this build was compiled from.

    The Windows target learns the same object from the engine; the native target has no
    engine step that writes it, so this script owns it. It is still recomputed from the exact
    patched ExeFS, sites and lifter, never accepted from the caller, and `records` only adds
    the provenance of who lifted and how long it took.
    """
    lift = lift_inputs_hash(install)
    provenance = {}
    if records is not None and records.is_file():
        provenance = json.loads(records.read_text(encoding="utf-8"))
    state = dict(lift)
    state["provenance"] = provenance
    path = install / "build" / "lift-state.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(state, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print("wrote %s" % path)
    return state


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--install", required=True)
    parser.add_argument("--runtime-native", required=True)
    parser.add_argument("--upstream", required=True, help="runtime-native/vendor/xc3")
    parser.add_argument(
        "--write-lift-state",
        action="store_true",
        help="record build/lift-state.json from the current patched ExeFS (no artifact needed)",
    )
    parser.add_argument(
        "--lift-records",
        help="optional JSON with lifter provenance (tool, elapsed, module counts)",
    )
    parser.add_argument(
        "--require-upstream-lift",
        action="store_true",
        help="only accept a lift entry that an upstream/legacy manifest recorded (strict mode)",
    )
    args = parser.parse_args()

    install = pathlib.Path(args.install).resolve()
    runtime_native = pathlib.Path(args.runtime_native).resolve()
    upstream = pathlib.Path(args.upstream).resolve()

    if args.write_lift_state:
        write_lift_state(
            install,
            pathlib.Path(args.lift_records) if args.lift_records else None,
        )
        return 0

    exe = install / EXECUTABLE
    if not exe.is_file():
        raise SystemExit("artifact: %s is missing; run build_native_boot.sh first" % exe)

    lift = lift_inputs_hash(install)
    windows_manifest = install / "build" / "install-manifest.json"
    previous = None
    if windows_manifest.is_file():
        previous = json.loads(windows_manifest.read_text(encoding="utf-8")).get("lift")
    if isinstance(previous, dict) and previous.get("modules"):
        if lift != previous:
            raise SystemExit(
                "lift mismatch: the recorded manifest does not match the current patched ExeFS/lifter.\n"
                "  manifest tool=%s modules=%s\n  recomputed tool=%s modules=%s"
                % (previous.get("tool"), previous.get("modules"), lift["tool"], lift["modules"])
            )
        reused_from = "build/install-manifest.json"
    else:
        if args.require_upstream_lift:
            raise SystemExit(
                "%s has no lift entry, and strict mode was requested" % windows_manifest
            )
        # No upstream record exists. The entry is still recomputed from the patched ExeFS, sites
        # and lifter; provenance says who produced the archives so this is never mistaken for an
        # upstream-verified lift.
        own = install / "build" / "lift-state.json"
        recorded = json.loads(own.read_text(encoding="utf-8")) if own.is_file() else None
        if isinstance(recorded, dict) and recorded.get("modules"):
            recorded.pop("provenance", None)
            if recorded != lift:
                raise SystemExit(
                    "lift mismatch: build/lift-state.json does not match the current patched "
                    "ExeFS/lifter; re-run the lift"
                )
        reused_from = "build/lift-state.json (launcher-owned; no upstream lift record present)"

    abi = native_abi(runtime_native)
    stub = native_stub_hash(runtime_native, upstream)
    closure = native_closure_hash(runtime_native, upstream)
    payload = {
        "abi": abi,
        "cpu": CPU_VARIANT,
        "stub": stub,
        "closure": closure,
        "lift": lift,
    }
    link = hashlib.sha256(json.dumps(payload, sort_keys=True).encode("utf-8")).hexdigest()

    document = {
        "version": 1,
        "target": "xc3ns2",
        "lift": lift,
        "link": link,
        "abi": abi,
        "cpu": CPU_VARIANT,
        "stub": stub,
        "closure": closure,
        "artifact": read_elf_identity(exe),
        "lift_reused_from": reused_from,
    }
    out = install / "build" / "native" / "install-manifest.json"
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(document, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print("wrote %s" % out)
    print("  lift %s" % reused_from)
    print("  abi  %s (%d headers, version %d)" % (abi["sha256"], abi["count"], abi["version"]))
    print("  link %s" % link)
    print("  elf  %s, %d bytes, build-id %s" % (document["artifact"]["elf_type"], document["artifact"]["size"], document["artifact"]["build_id"]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
