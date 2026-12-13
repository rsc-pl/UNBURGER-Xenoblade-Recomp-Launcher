#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Native XB3 ELF boot: compile the XC3 boot + adapter, recompile the player's lifted C++ for
# x86_64-linux, and link one monolithic xc3_boot. The shared runtime-native runtime is linked
# unchanged; only the game adapter and the XC3 boot body are game-specific.
#
# Inputs (read-only):
#   <XC3_UPSTREAM>/src/                     XC3 boot, fixes and audio adapters (default
#                                            runtime-native/vendor/xc3; override with XC3_UPSTREAM)
#   <install>/build/lift/<module>/           the player's lifted C++ (Windows/XC3 lift output)
#   <install>/build/exefs-patched/           ExeFS with the UNBURGER IPS applied (m3)
#   <runtime build>                          the shared NXRT_BUILD_GFX=ON runtime archives (prepared here)
# Outputs (new files only):
#   <install>/xc3_boot                       the native ELF (no .exe)
#   <install>/build/native/                  map, lifted archives, install manifest
#   <install>/work/native/                   objects, logs
#   <runtime build>/.nxrt-inputs.fingerprint the named runtime input set the archives were
#                                            verified against (deletion/rename detection)
#
# The lift C++ is target-independent (nxrecomp ABI only); only the object code is rebuilt for
# ELF. No re-lift, no NUP extraction, no write to build/lift, build/exefs-patched, mods/, save/,
# nxrt.ini, shader_cache/ or any XB2 install. Nothing is executed from an archive.
#
# The XC3 boot includes nxrt/win_compat.h directly on Linux and reaches a window-icon/GDI block
# that the POSIX shim does not model. windows_shim/windows.h force-includes win_compat and adds
# those inert declarations exactly as the XC2 target does; it is a new file, the boot is not
# edited.
#
# Usage:
#   XC3_INSTALL=<install> build_native_boot.sh          build/link the boot
#   build_native_boot.sh --check-runtime-inputs         read-only freshness verdict for the
#                                                       shared runtime archives (exit 0 fresh,
#                                                       1 stale, 2 missing archive/usage)
#   XC3_INSTALL=<install> build_native_boot.sh --check-boot-inputs
#                                                       read-only freshness verdict for the
#                                                       boot/adapter objects (exit 0 fresh,
#                                                       1 stale, 2 missing install/usage)
#   XC3_INSTALL=<install> build_native_boot.sh --check-codegen-signature
#                                                       read-only verdict for the lifted objects'
#                                                       code-generation signature (flags +
#                                                       recomp/include; exit 0 fresh, 1 stale,
#                                                       2 missing install/usage)
#
# Each boot object records its own header closure in `$obj.d` (`-MMD -MP`). The build and the
# diagnostic both judge freshness from that file, not from a hand-maintained header glob: the TUs
# include `nxrt/*.h`, `nxrecomp/*.h`, `src/gfx/play/*.h`, the game headers and the Windows shim,
# and a dependency file is the only list that cannot silently miss one. A missing or unreadable
# dependency file is stale-safe, and so is a newer build script (flags/inputs changed).
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../../../.." && pwd)"
RT="$ROOT/runtime-native"
PREPARE_LIB="$RT/targets/shared/prepare_runtime_build.sh"
[[ -f "$PREPARE_LIB" ]] || {
  echo "missing shared runtime preparation contract: $PREPARE_LIB" >&2
  exit 2
}
# shellcheck source=../../shared/prepare_runtime_build.sh
source "$PREPARE_LIB"
RUNTIME_BUILD="$(runtime_build_dir)" || exit 2
INPUT_FP_FILE="$RUNTIME_BUILD/.nxrt-inputs.fingerprint"

# ---- runtime archive freshness ------------------------------------------------------------
# The shared archives are rebuilt (or the link is refused) from the configured CMake/Ninja build
# graph: `ninja -t query` names the objects each archive link consumes and `ninja -t deps` returns
# their real transitive compiler prerequisites from `.ninja_deps`, so a header belongs only to the
# archives whose objects include it. The named input set is still fingerprinted for
# added/deleted/renamed detection. The implementation is shared with the XB2 builder; the caller
# sets RT, RUNTIME_BUILD and INPUT_FP_FILE above.
FRESHNESS_LIB="$RT/targets/shared/runtime_freshness.sh"
[[ -f "$FRESHNESS_LIB" ]] || {
  echo "missing shared runtime freshness contract: $FRESHNESS_LIB" >&2
  exit 2
}
# shellcheck source=../../shared/runtime_freshness.sh
source "$FRESHNESS_LIB"

# ---- lifted-object code-generation signature ----------------------------------------------
# Shared with the XB2 target: flags + `recomp/include` hash recorded beside the lift objects
# (see targets/shared/codegen_signature.sh).
CODEGEN_SIG_LIB="$RT/targets/shared/codegen_signature.sh"
[[ -f "$CODEGEN_SIG_LIB" ]] || {
  echo "missing shared code-generation signature contract: $CODEGEN_SIG_LIB" >&2
  exit 2
}
# shellcheck source=../../shared/codegen_signature.sh
source "$CODEGEN_SIG_LIB"

# ---- boot object inputs -------------------------------------------------------------------
# Every path below is derived from `XC3_INSTALL` (and the optional `XC3_UPSTREAM`), so the build
# and the read-only diagnostic resolve the exact same files.
boot_paths() {
  GAME="$XC3_INSTALL"
  UP="${XC3_UPSTREAM:-$RT/vendor/xc3}"
  BUILD="$GAME/build/native"
  WORK="$GAME/work/native"
  OBJ_ROOT="$WORK/obj"
  OBJ_BOOT="$WORK/obj/boot"
  OBJ_LIFT="$WORK/obj/lift"
  LIFT_SIG_FILE="$WORK/obj/lift.flags"
  LOG="$WORK/logs"
}

# The lifted-object compile flags. One definition: stage 2 and the read-only
# `--check-codegen-signature` diagnostic must hash the same list, or the diagnostic would answer
# about a flag set the build never used. `-O1` (not the reference's `-O2`-plus-native-ISA) is the
# XC2 native target's choice, kept for build time; docs/LINUX_LINK_REFERENCE.md has the rationale.
codegen_flags() {
  printf '%s\n' -std=c++20 -O1 -w -fno-exceptions -fno-rtti -fno-stack-protector \
    -fno-strict-aliasing -ffp-contract=off -fno-math-errno -mcx16 -fno-pie
}

# The translation units that make up the boot + adapter. `xc3_boot.cpp` is the generated patched
# copy (stage 1); the other six are the immutable upstream and game sources.
boot_sources() {
  printf '%s\n' \
    "$WORK/src/xc3_boot.cpp" \
    "$UP/src/xc3_fixes.cpp" \
    "$UP/src/x2_audio301.cpp" \
    "$UP/src/x2_opus301.cpp" \
    "$RT/games/xc3ns2/xc3ns2_data.cpp" \
    "$RT/games/xc3ns2/xc3ns2_core.cpp" \
    "$RT/games/xc3ns2/xc3ns2_game.cpp"
}

boot_object_name() {
  basename "${1%.cpp}"
}

# Print the prerequisites of the first logical line of a `-MMD -MP` dependency file:
#   <obj>: <prereq> <prereq> ... 
# That line may be split with a trailing backslash; the following `-MP` lines are phony targets
# (`<header>:`) and must not be read as prerequisites. A malformed/empty file prints nothing and
# the caller treats it as stale.
boot_depfile_prereqs() {
  local dep="$1" line="" l
  local -a prereqs=()
  while IFS= read -r l || [[ -n "$l" ]]; do
    line+="${l%\\}"
    [[ "$l" == *\\ ]] || break
    line+=" "
  done < "$dep"
  line="${line#*:}"
  # `read -a` splits on IFS without pathname expansion, so a prerequisite is never a glob.
  read -r -a prereqs <<<"$line"
  printf '%s\n' "${prereqs[@]}"
}

# Empty stdout = fresh. Any other stdout is the reason the object must be rebuilt. The diagnostic
# and the build call this same function, so a header class the diagnostic sees is one the build
# sees. Missing objects/dependency files (including a tree built before `-MMD` was added) are
# stale-safe: the object is rebuilt instead of trusting a timestamp with no recorded header set.
boot_object_stale() {
  local obj="$1" src="$2" dep="$1.d" p found=0
  [[ -f "$obj" ]] || { printf 'object is missing\n'; return 0; }
  [[ -f "$src" ]] || { printf 'source %s is missing\n' "$src"; return 0; }
  [[ "$src" -nt "$obj" ]] && { printf 'source %s is newer\n' "$src"; return 0; }
  [[ -f "$dep" ]] || { printf 'dependency file %s is missing\n' "$dep"; return 0; }
  if [[ "$HERE/build_native_boot.sh" -nt "$obj" ]]; then
    printf 'build script %s is newer\n' "$HERE/build_native_boot.sh"
    return 0
  fi
  while IFS= read -r p; do
    [[ -n "$p" ]] || continue
    found=1
    [[ -e "$p" ]] || { printf 'prerequisite %s is missing\n' "$p"; return 0; }
    [[ "$p" -nt "$obj" ]] && { printf 'prerequisite %s is newer\n' "$p"; return 0; }
  done < <(boot_depfile_prereqs "$dep")
  [[ "$found" == 1 ]] || { printf 'dependency file %s lists no prerequisites\n' "$dep"; return 0; }
  return 0
}

# Read-only diagnostic: no lock, no mkdir, no write, no source/object mtime touched. Missing
# objects are a stale verdict (a rebuild is required), not an error.
check_boot_inputs() {
  [[ -n "${XC3_INSTALL:-}" ]] || {
    echo "XC3_INSTALL is not set; point it at the XB3 install root (it is never guessed)" >&2
    exit 2
  }
  boot_paths
  local src name obj reason n=0 stale=0
  local -a details=()
  while IFS= read -r src; do
    n=$((n + 1))
    name="$(boot_object_name "$src")"
    obj="$OBJ_BOOT/$name.o"
    reason="$(boot_object_stale "$obj" "$src")"
    if [[ -n "$reason" ]]; then
      stale=$((stale + 1))
      details+=("$name.o: $reason")
    fi
  done < <(boot_sources)
  printf 'boot inputs: %d objects (%s)\n' "$n" "$OBJ_BOOT"
  echo "objects:"
  local o found=0
  for o in "$OBJ_BOOT"/*.o; do
    [[ -e "$o" ]] || continue
    found=1
    stat -c '   %n  %s bytes  mtime %y' "$o"
  done
  ((found == 1)) || echo "   (none)"
  echo "dependency files:"
  found=0
  for o in "$OBJ_BOOT"/*.o.d; do
    [[ -e "$o" ]] || continue
    found=1
    stat -c '   %n  %s bytes  mtime %y' "$o"
  done
  ((found == 1)) || echo "   (none)"
  if ((stale > 0)); then
    printf 'stale: %d of %d boot objects need a rebuild\n' "$stale" "$n"
    printf '%s\n' "${details[@]}" | sed 's/^/   /'
    echo "verdict: stale (a rebuild is required)"
    exit 1
  fi
  echo "verdict: fresh (each object is newer than its source, dependency-file prerequisites and this script)"
  exit 0
}

# The signature a previous successful build recorded in `build/lift-state.json`
# (`provenance.codegen.signature`). The launcher's Rust manifest writer rewrites
# `build/native/install-manifest.json` but never this file, so the identity survives a Setup. Empty
# stdout means no historical identity exists (a first run of the signature contract).
historic_codegen_signature() {
  python3 - "$GAME/build/lift-state.json" <<'PY'
import json, sys
try:
    document = json.load(open(sys.argv[1], encoding="utf-8"))
except (OSError, ValueError):
    print("")
else:
    codegen = (document.get("provenance") or {}).get("codegen") or {}
    print(codegen.get("signature") or "")
PY
}

# Read-only: does the recorded lifted-object code-generation signature still describe this tree?
# A signature covers the flag list and every file under `recomp/include`; a mismatch means stage 2
# will delete and recompile every module, which is the answer a "why is the exe older than my
# header edit" question needs. A missing record is stale: without a historical identity stage 2
# regenerates the objects instead of adopting them (an object set built before the signature
# existed is not proof that it was built with these flags and headers).
check_codegen_signature() {
  [[ -n "${XC3_INSTALL:-}" ]] || {
    echo "XC3_INSTALL is not set; point it at the XB3 install root (it is never guessed)" >&2
    exit 2
  }
  boot_paths
  local -a FLAGS=()
  mapfile -t FLAGS < <(codegen_flags)
  local sig
  sig="$(codegen_signature "$RT" "${FLAGS[@]}")" || {
    echo "cannot compute the signature (recomp/include is unreadable?)" >&2
    exit 2
  }
  printf 'code-generation signature: %s\n' "$sig"
  local historic
  historic="$(historic_codegen_signature)"
  if [[ -f "$LIFT_SIG_FILE" ]]; then
    printf 'recorded: %s (%s)\n' "$(head -n 1 "$LIFT_SIG_FILE")" "$LIFT_SIG_FILE"
  elif [[ -n "$historic" ]]; then
    printf 'recorded: none (%s); historical identity %s (build/lift-state.json)\n' \
      "$LIFT_SIG_FILE" "$historic"
  else
    printf 'recorded: none (%s); no historical identity, so stage 2 regenerates the objects\n' \
      "$LIFT_SIG_FILE"
  fi
  if codegen_signature_stale "$LIFT_SIG_FILE" "$sig" "$historic"; then
    if [[ ! -f "$LIFT_SIG_FILE" && -z "$historic" ]]; then
      echo "verdict: stale (no recorded or historical signature; stage 2 regenerates the lift objects rather than adopting them)"
    else
      echo "verdict: stale (stage 2 recompiles every lift module)"
    fi
    exit 1
  fi
  echo "verdict: fresh"
  exit 0
}

# Delete only the lifted object directories that are not provably newer than every input that can
# change the generated object code. This is the safe first-run fallback when neither a signature
# file nor a historical identity exists: adopting the objects would bless an unknown flag/header
# set, while deleting every module would force an unrelated recompile. Modules whose every object
# is newer than the `recomp/include` closure and the build/shared scripts are kept; the per-source
# mtime check in the module loop still recompiles a module whose lifted C++ changed.
drop_unproven_lift_objects() {
  local newest="" f d any
  while IFS= read -r -d '' f; do
    if [[ -z "$newest" || "$f" -nt "$newest" ]]; then newest="$f"; fi
  done < <(find "$RT/recomp/include" -type f -print0 2>/dev/null)
  for f in "$HERE/build_native_boot.sh" \
           "$RT/targets/shared/codegen_signature.sh" \
           "$RT/targets/shared/runtime_freshness.sh"; do
    if [[ -f "$f" ]]; then
      if [[ -z "$newest" || "$f" -nt "$newest" ]]; then newest="$f"; fi
    fi
  done
  [[ -n "$newest" ]] || return 0
  for d in "$OBJ_LIFT"/*; do
    [[ -d "$d" ]] || continue
    any="$(find "$d" -maxdepth 1 -name '*.o' -print -quit 2>/dev/null)"
    if [[ -z "$any" ]]; then
      rm -rf "$d"
      echo "   ${d#"$OBJ_LIFT"/}: no objects"
    elif [[ -n "$(find "$d" -maxdepth 1 -name '*.o' ! -newer "$newest" -print -quit 2>/dev/null)" ]]; then
      rm -rf "$d"
      echo "   ${d#"$OBJ_LIFT"/}: an object is older than ${newest#"$ROOT"/}"
    fi
  done
}

# Read-only diagnostic: does build/lift describe the current patched ExeFS + sites list?
# Stage 0c decides reuse from lift-records.json and stage 4 writes lift-state.json; both must name
# the same per-module input `lifted_inputs` hashes now. Also requires every lifted .cpp to be older
# than the archive built from it. A custom relink that skips stage 0c otherwise links archives
# that are newer than their stale sources and ships a
# boot whose scene-management callouts are absent. No lock, no write, no mtime touched.
check_lift_inputs() {
  [[ -n "${XC3_INSTALL:-}" ]] || {
    echo "XC3_INSTALL is not set; point it at the XB3 install root (it is never guessed)" >&2
    exit 2
  }
  boot_paths
  python3 - "$HERE" "$GAME" <<'PY'
import json
import sys
from pathlib import Path

here, game = Path(sys.argv[1]), Path(sys.argv[2])
sys.path.insert(0, str(here))
import lift_native as L  # noqa: E402  (stdlib-only module; the lifter import happens in main())

modules = ("rtld", "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3")


def read(path):
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}


exefs = game / "build" / "exefs-patched"
sites = L.find_sites(game / "app")
records = read(game / "work" / "native" / "logs" / "lift-records.json").get("modules") or {}
state = read(game / "build" / "lift-state.json").get("modules") or {}
bad = 0
for module in modules:
    want = L.lifted_inputs(exefs, sites, module)
    rec = (records.get(module) or {}).get("input")
    st = state.get(module)
    st = (st.get("input") if isinstance(st, dict) else st) or "none"
    src = game / "build" / "lift" / module
    cpp = sorted(src.glob("*.cpp")) if src.is_dir() else []
    archive = game / "build" / "native" / "lift" / ("libxc3_%s.a" % module)
    issues = []
    if not cpp:
        issues.append("no lifted C++ under build/lift/%s" % module)
    if rec != want:
        issues.append("lift-records input %s != current %s" % ((rec or "none")[:16], want[:16]))
    if st != want:
        issues.append("lift-state input %s != current %s" % (st[:16], want[:16]))
    if not archive.is_file():
        issues.append("missing archive %s" % archive)
    elif cpp and max(p.stat().st_mtime for p in cpp) > archive.stat().st_mtime + 0.001:
        issues.append("lifted C++ newer than archive")
    if issues:
        bad += 1
        print("%s: STALE" % module)
        for issue in issues:
            print("   " + issue)
    else:
        print("%s: fresh (%s)" % (module, want[:16]))
print("verdict: %s" % ("stale (run lift_native.py --force/--module before linking)" if bad else "fresh"))
sys.exit(1 if bad else 0)
PY
  exit 0
}

main() {
  if [[ -z "${XC3_INSTALL:-}" ]]; then
    echo "XC3_INSTALL is not set; point it at the XB3 install root (it is never guessed)" >&2
    exit 2
  fi
  boot_paths
  MODULES=(rtld main subsdk0 subsdk1 subsdk2 subsdk3 sdk)

  mkdir -p "$BUILD" "$BUILD/lift" "$OBJ_BOOT" "$OBJ_LIFT" "$LOG"
  echo "== native XB3 boot build $(date -Is)"
  echo "   install: $GAME"
  echo "   upstream: $UP"

  # Prepare the shared runtime before any boot translation unit is compiled. The same directory is
  # then used by the freshness check and the link, and by the launcher's closure identity.
  prepare_runtime_build || exit 2

  # ---- toolchain flags ---------------------------------------------------------------------
  INCS=(-I"$HERE/windows_shim" -I"$RT/include" -I"$RT/recomp/include" -I"$UP/src" -I"$RT/games"
        -I"$RT/src/gfx/play" -I"$RT/src/gfx/nvn/third_party" -I"$RT/src/gfx" -I"$RT/src/gfx/nvn"
        -I"$RT/third_party/gfx-tools/tiling/include" -I"$RT/third_party/gfx-tools/textures/include"
        -I"$RUNTIME_BUILD/_deps/sdl3-build/include-revision" -I"$RUNTIME_BUILD/_deps/sdl3-src/include"
        -isystem /usr/include/opus -isystem "$RUNTIME_BUILD/_deps/volk-src"
        -isystem "$RUNTIME_BUILD/_deps/vulkan_headers-src/include" -isystem "$RUNTIME_BUILD/_deps/vma-src/include"
        -isystem "$RUNTIME_BUILD/_deps/imgui-src" -isystem "$RUNTIME_BUILD/_deps/imgui-src/backends"
        -isystem "$RUNTIME_BUILD/_deps/zstd-src/lib")
  DEFS=(-DIMGUI_IMPL_VULKAN_USE_VOLK -DNOMINMAX -DVK_NO_PROTOTYPES -DVMA_DYNAMIC_VULKAN_FUNCTIONS=1
        -DVMA_STATIC_VULKAN_FUNCTIONS=0 -DWIN32_LEAN_AND_MEAN -D_CRT_SECURE_NO_WARNINGS -D_WIN32_WINNT=0x0A00
        -DXC2_MODULES_7=1 '-DXC2_BUILD_STAMP="native-xc3"')
  # Same generated-code flags as the XC2 native target (docs/LINUX_LINK_REFERENCE.md), plus
  # -fno-pie so the host image can sit low and leave 0x71_0000_0000 free for the guest maps.
  # `codegen_flags` (top of file) is the single definition; stage 2's signature hashes this list.
  mapfile -t FLAGS < <(codegen_flags)
  CXX="${CXX:-clang++}"

  # The lifter needs capstone/lz4/zstandard. The launcher's managed venv is the packaged
  # interpreter; `XC3_PYTHON` overrides it for a host that has them installed. Never the bundled
  # Windows python.exe: it is a PE and cannot run here.
  PY="${XC3_PYTHON:-$GAME/work/python-venv/bin/python}"
  if [[ ! -x "$PY" ]]; then
    echo "missing lifter interpreter: $PY (create the managed venv, or set XC3_PYTHON)" >&2
    exit 2
  fi

  need() { [[ -e "$1" ]] || { echo "missing: $1" >&2; exit 1; }; }

  # ---- stage 0: install the XB3 lift site lists into the payload ---------------------------
  # The v0.3.6 payload ships XC2 sites only. The XB3 lists are game data, so they live in this
  # target and are installed beside the payload's existing sites (a new directory, never an
  # overwrite). lift_inputs_hash and the lifter then read the same bytes.
  SITES_SRC="$HERE/sites"
  if [[ -d "$SITES_SRC" ]]; then
    SITES_DIR="$GAME/app/xc3/sites"
    need "$SITES_SRC/sites-main.txt"
    mkdir -p "$SITES_DIR"
    for f in "$SITES_SRC"/sites-*.txt; do
      [[ -e "$f" ]] || continue
      dest="$SITES_DIR/$(basename "$f")"
      if ! cmp -s "$f" "$dest"; then
        echo "-- sites: $(basename "$f")"
        cp "$f" "$dest"
      fi
    done
  fi

  # ---- stage 0b: the game config and the lifter correction ---------------------------------
  # `nxrecomp.config.load_game('xc3ns2')` reads `games/xc3ns2/config.py` beside the package. The
  # config is game data (bases, Build IDs, extra_entries) and is installed, never edited in place
  # from here. The lifter correction is the maintained diff in patches/: v0.3.6 gives every
  # extra_entries address a 4-byte extent, so the sixteen libjpeg-turbo NEON routines lift to one
  # instruction plus a trap. Applying it to the installed package (the file the manifest's `tool`
  # hash covers) is what makes the lift and the manifest describe the same lifter.
  PKG_DIR="$GAME/app/tools/python/Lib/site-packages"
  if [[ -d "$PKG_DIR/nxrecomp" ]]; then
    mkdir -p "$PKG_DIR/games/xc3ns2"
    if ! cmp -s "$HERE/games/xc3ns2/config.py" "$PKG_DIR/games/xc3ns2/config.py"; then
      echo "-- game config: games/xc3ns2/config.py"
      cp "$HERE/games/xc3ns2/config.py" "$PKG_DIR/games/xc3ns2/config.py"
    fi
    echo "-- lifter: nxrecomp/{program.py,lift/a64.py,lift/tier2/misc.py} (four maintained corrections)"
    "$PY" "$HERE/patch_nxrecomp.py" --apply --package "$PKG_DIR/nxrecomp"
    "$PY" "$HERE/patch_nxrecomp.py" --check --package "$PKG_DIR/nxrecomp"
  fi

  # ---- stage 0c: lift the seven modules ----------------------------------------------------
  # The lift is part of this build, not a manual prerequisite: it reads only the patched ExeFS
  # and the installed sites, re-lifts a module only when the lifter or its inputs changed, and
  # writes only build/lift. The manifest below then recomputes the same entry from the same bytes.
  echo "-- lift modules"
  "$PY" "$HERE/lift_native.py" --install "$GAME" --jobs "${LIFT_JOBS:-8}"

  # ---- stage 1: boot + adapter objects -----------------------------------------------------
  # The XC3 boot is compiled from a generated copy built by two maintained patches. The first
  # removes the boot's own F12 screenshot capture, which the shared screenshot module now handles
  # for every title; keeping both would capture through the old swapchain as well and handle F12
  # twice. The second replaces the hardcoded WASD/IJKL map with the shared play binding engine
  # (F1-rebindable, d-pad, mouse camera), the same shape Xenoblade 2 has. The vendored copy stays
  # byte-identical; a copy that no longer matches either patch is a hard error
  # (apply_upstream_patch.py, the same step as the XC2 target).
  BOOT_SHOT_PATCH="$HERE/patches/xc3_boot-shared-screenshot.diff"
  BOOT_PATCH="$HERE/patches/xc3_boot-binding-engine-mouse.diff"
  BOOT_PATCHED="$WORK/src/xc3_boot.screenshot.cpp"
  BOOT_SRC="$WORK/src/xc3_boot.cpp"
  need "$BOOT_SHOT_PATCH"
  need "$BOOT_PATCH"
  need "$UP/src/xc3_boot.cpp"
  mkdir -p "$WORK/src"
  echo "-- upstream patch: xc3_boot shared screenshot capture"
  python3 "$HERE/apply_upstream_patch.py" --source "$UP/src/xc3_boot.cpp" --patch "$BOOT_SHOT_PATCH" --output "$BOOT_PATCHED"
  echo "-- upstream patch: xc3_boot binding engine + mouse camera"
  python3 "$HERE/apply_upstream_patch.py" --source "$BOOT_PATCHED" --patch "$BOOT_PATCH" --output "$BOOT_SRC"

  BOOT_OBJS=()
  while IFS= read -r src; do
    need "$src"
    name="$(boot_object_name "$src")"
    obj="$OBJ_BOOT/$name.o"
    dep="$obj.d"
    # The object records its own header closure in `$dep` (`-MMD -MP`). Rebuild when the source,
    # any recorded prerequisite or this script is newer; missing depfiles are stale-safe (a tree
    # built before depfiles existed rebuilds once and then records its closure).
    reason="$(boot_object_stale "$obj" "$src")"
    if [[ -n "$reason" ]]; then
      echo "-- boot: $name ($reason)"
      extra=(-include "$HERE/windows_shim/windows.h")
      [[ "$name" == "xc3_boot" ]] && extra+=(-include "$HERE/msvc_int64_compat.h")
      # The boot always links nxrt_gfx (stage 3), so its core object registers the play table that
      # xc3ns2_game.cpp defines. CMake sets the same define for the module's graphics build.
      [[ "$name" == "xc3ns2_core" ]] && extra+=(-DNXRT_XC3_GAME_PLAY=1)
      "$CXX" "${FLAGS[@]}" "${DEFS[@]}" "${INCS[@]}" "${extra[@]}" -MMD -MP -MF "$dep" -c "$src" -o "$obj"
    fi
    BOOT_OBJS+=("$obj")
  done < <(boot_sources)

  # ---- stage 2: lifted objects (recompile of the portable C++ only) ------------------------
  # A lifted object records nothing about the flags or the recomp headers that produced it, and the
  # per-source check below (`$src -ot $obj`) cannot see either: a FLAGS edit or an
  # `recomp/include/nxrecomp/*.h` edit would reuse objects the build no longer describes. The
  # signature (targets/shared/codegen_signature.sh, the same idea as the reference's
  # `build/obj/.flags`) is checked once and drops every module's objects on a mismatch.
  LIFT_SIG="$(codegen_signature "$RT" "${FLAGS[@]}")" || {
    echo "ERROR: cannot compute the lifted-object code-generation signature" >&2
    exit 2
  }
  LIFT_HISTORIC="$(historic_codegen_signature)"
  if codegen_signature_stale "$LIFT_SIG_FILE" "$LIFT_SIG" "$LIFT_HISTORIC"; then
    if [[ -f "$LIFT_SIG_FILE" ]]; then
      echo "-- lift: code-generation signature changed ($LIFT_SIG); recompiling every module"
      rm -rf "$OBJ_LIFT"
    elif [[ -n "$LIFT_HISTORIC" ]]; then
      echo "-- lift: recorded historical identity $LIFT_HISTORIC differs from $LIFT_SIG; recompiling every module"
      rm -rf "$OBJ_LIFT"
    else
      echo "-- lift: no code-generation signature or historical identity; regenerating lift objects that are not provably newer than recomp/include and the build scripts"
      drop_unproven_lift_objects
    fi
  fi
  LIFT_ARCHIVES=()
  for m in "${MODULES[@]}"; do
    dir="$GAME/build/lift/$m"
    need "$dir"
    out="$OBJ_LIFT/$m"; mkdir -p "$out"
    echo "-- lift: $m"
    # Every translation unit depends only on <nxrecomp/ctx.h> and the module's funcs.h.
    find "$dir" -maxdepth 1 -name '*.cpp' -print0 | xargs -0 -P "${LIFT_JOBS:-8}" -I{} bash -c '
      set -e; src="$1"; dir="$2"; out="$3"; cxx="$4"; shift 4
      obj="$out/$(basename "${src%.cpp}").o"
      [[ -f "$obj" && "$src" -ot "$obj" ]] && exit 0
      "$cxx" "$@" -I"$dir" -c "$src" -o "$obj"
    ' _ {} "$dir" "$out" "$CXX" "${FLAGS[@]}" -I"$RT/recomp/include"
    ar rcs "$BUILD/lift/libxc3_$m.a" "$out"/*.o
    LIFT_ARCHIVES+=("$BUILD/lift/libxc3_$m.a")
  done
  # Only a completed stage 2 records the signature: a failure above leaves the previous value (or
  # none) in place, so the next run recompiles instead of trusting a half-built object set.
  printf '%s\n' "$LIFT_SIG" >"$LIFT_SIG_FILE"

  # ---- stage 3: link -----------------------------------------------------------------------
  RUNTIME_ARCHIVES=(
    "$RUNTIME_BUILD/libnxrt_gfx.a" "$RUNTIME_BUILD/libnxrt.a"
    "$RUNTIME_BUILD/libnxrt_imgui.a" "$RUNTIME_BUILD/libnxrt_volk.a"
    "$RUNTIME_BUILD/libnxrt_tiling.a" "$RUNTIME_BUILD/libnxrt_astc2bc7.a"
    "$RUNTIME_BUILD/libnxrt_zstd.a" "$RUNTIME_BUILD/_deps/sdl3-build/libSDL3.a"
  )
  for archive in "${RUNTIME_ARCHIVES[@]}"; do need "$archive"; done

  # ---- serialization: one link at a time against the shared runtime archives ---------------
  # Every install links the same `$RUNTIME_BUILD` archives. A concurrent Setup (or a manual
  # cmake/ninja rebuild of the gfx group) must not be able to swap an archive between the
  # freshness check, the link and the manifest write. Hold an advisory lock for the whole
  # archive-check -> link -> manifest section; the lock is advisory so a read-only archive tree
  # that cannot create the lock file is a hard error instead of a silent race.
  LOCK_FILE="$RUNTIME_BUILD/.nxrt-link.lock"
  if ! exec 9>>"$LOCK_FILE"; then
    echo "cannot create the runtime link lock $LOCK_FILE (the archive directory must be writable)" >&2
    exit 2
  fi
  if ! flock -w "${NXRT_LINK_LOCK_WAIT:-1800}" 9; then
    echo "timed out waiting for the runtime link lock $LOCK_FILE (another Setup is linking)" >&2
    exit 2
  fi


  # The shared archives are built outside this script; a source edit that was compiled or not
  # must never be masked by linking the previous archive. Freshness is judged from the same Ninja
  # dependency graph the build uses (targets/shared/runtime_freshness.sh): an object older than
  # one of its recorded compiler prerequisites, or an archive older than one of its own objects,
  # is stale. A gfx-only header that libnxrt.a never includes cannot demand a libnxrt.a rebuild,
  # and a Ninja no-op over current outputs is accepted. The input-set check still catches an
  # added, removed or renamed file. `games/xc3ns2/*.cpp` is compiled by this script into the boot
  # objects (stage 1, which has its own source/header check) and `games/xc3ns2/tests` is not
  # linked at all, so neither is an archive input.
  runtime_inputs_verdict
  if [[ -n "$RUNTIME_INPUT_STALE" ]]; then
    echo "-- runtime archives are stale ($RUNTIME_INPUT_STALE_REASON)"
    printf '%s\n' "$RUNTIME_INPUT_STALE" | sed 's/^/   /'
    if [[ ! -f "$RUNTIME_BUILD/CMakeCache.txt" ]] || ! command -v cmake >/dev/null 2>&1; then
      echo "ERROR: $RUNTIME_BUILD has stale runtime archives and no configured CMake tree to rebuild them; rebuild nxrt_gfx before Setup" >&2
      exit 2
    fi
    # Serialized by the flock above: no other Setup can link while these archives are replaced.
    cmake --build "$RUNTIME_BUILD" --target nxrt_gfx nxrt -- -j "${NXRT_BUILD_JOBS:-8}"
    local still_stale
    still_stale="$(runtime_input_stale)"
    if [[ -n "$still_stale" ]]; then
      echo "ERROR: the runtime rebuild did not refresh the archives (a compiler input is still newer than its object, or an object is still newer than its archive)" >&2
      printf '%s\n' "$still_stale" | sed 's/^/   /' >&2
      echo "ERROR: refusing to link stale libraries" >&2
      exit 2
    fi
    # Record the input set the freshly built archives were verified against; a fingerprint
    # mismatch is expected here (that is why the rebuild ran) and is not re-checked.
    if ! printf '%s\n' "$RUNTIME_INPUT_FP" >"$INPUT_FP_FILE"; then
      echo "ERROR: cannot record the runtime input set in $INPUT_FP_FILE (the archive directory must be writable)" >&2
      exit 2
    fi
    echo "-- runtime input set verified and recorded: $RUNTIME_INPUT_FP"
  fi

  # A runtime configured with the NGX SDK leaves unsatisfied NVSDK_NGX_* symbols in libnxrt_gfx.a;
  # the boot links the static SDK to resolve them. The DLSS runtime library itself is loaded from
  # the install at run time, so it is not linked here. A runtime built with NGX and a missing SDK
  # is a real error, not a silently disabled feature. The decision is made under the link lock, so
  # the configuration and the archives described by the manifest agree.
  NGX_ARCHIVES=()
  if grep -q "NXRT_HAVE_NGX_LINUX=1" "$RUNTIME_BUILD/build.ninja" 2>/dev/null; then
    NGX_SDK="$(ngx_sdk_dir)"
    if ! ngx_sdk_present "$NGX_SDK"; then
      echo "ERROR: the runtime archives were built with NVIDIA NGX, but the SDK is missing in '$NGX_SDK'" >&2
      exit 2
    fi
    NGX_ARCHIVES=("$NGX_SDK/lib/libnvsdk_ngx.a")
    # The manifest writer resolves the same directory; pin it instead of letting the child guess a
    # different cache path from its own environment.
    export NXRT_NGX_SDK_DIR="$NGX_SDK"
  fi
  LINK_ARCHIVES=("${RUNTIME_ARCHIVES[@]}" "${NGX_ARCHIVES[@]}")

  # Digest exactly what the link consumes, and re-check it after the link and after the manifest
  # write: a concurrent archive replacement must fail the stage instead of producing a manifest
  # that describes libraries the executable does not contain.
  ARCHIVE_DIGESTS="$(sha256sum "${LINK_ARCHIVES[@]}")"
  echo "-- runtime archives (sha256):"
  printf '%s\n' "$ARCHIVE_DIGESTS" | sed 's/^/   /'
  verify_archives_unchanged() {
    if ! printf '%s\n' "$ARCHIVE_DIGESTS" | sha256sum --check --status; then
      echo "ERROR: a shared runtime archive changed during the link ($1); the manifest would not describe the linked libraries" >&2
      exit 2
    fi
  }

  echo "-- link $GAME/xc3_boot"
  "$CXX" -o "$GAME/xc3_boot" -no-pie -rdynamic -pthread \
    -Wl,-Map="$BUILD/xc3_boot.map" \
    "${BOOT_OBJS[@]}" \
    -Wl,--start-group "${LIFT_ARCHIVES[@]}" -Wl,--end-group \
    "${LINK_ARCHIVES[@]}" \
    -lm -ldl -lopus -lvpx -lvorbis -logg -ldav1d
  verify_archives_unchanged "between the freshness check and the link"

  # ---- stage 4: separate native install manifest -------------------------------------------
  # The lift entry is recomputed from the patched ExeFS, the sites and the installed lifter, and
  # must equal the record this run just wrote (or the upstream manifest's entry, when one exists).
  # The ABI comes from NXRECOMP_ABI_VERSION + the nxrecomp headers, never a PE export table.
  echo "-- manifest"
  lift_records="$WORK/logs/lift-records.json"
  # Merge, never replace: lift_native.py owns the `lifter` hash that decides reuse on the next run,
  # and a rewrite that dropped it would re-lift every module on every build. This step only adds
  # the file counts and byte sizes of what is on disk.
  python3 - "$GAME" "$lift_records" "$LIFT_SIG" <<'PY'
import json, pathlib, sys
install, out, codegen = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2]), sys.argv[3]
records = {}
if out.is_file():
    try:
        records = json.loads(out.read_text(encoding="utf-8"))
    except ValueError:
        records = {}
modules = dict(records.get("modules") or {})
for name in ("rtld", "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3"):
    d = install / "build" / "lift" / name
    files = sorted(p for p in d.glob("*.cpp")) if d.is_dir() else []
    modules[name] = dict(modules.get(name) or {},
                         files=len(files), bytes=sum(p.stat().st_size for p in files))
merged = {"producer": "runtime-native/targets/xc3ns2/native/build_native_boot.sh",
          "bucket": "0x40000", "modules": modules}
if records.get("lifter"):
    merged["lifter"] = records["lifter"]
# The code-generation identity this stage-2 object set was compiled with. It is what makes the
# signature survivable across Setup runs (the launcher's Rust manifest writer replaces
# install-manifest.json but never build/lift-state.json) so a later first run without
# work/native/obj/lift.flags can adopt the objects through a matching historical identity instead
# of regenerating them.
merged["codegen"] = {"signature": codegen}
out.parent.mkdir(parents=True, exist_ok=True)
out.write_text(json.dumps(merged, indent=2, sort_keys=True) + "\n", encoding="utf-8")
PY
  python3 "$HERE/write_native_manifest.py" --install "$GAME" \
    --runtime-native "$RT" --upstream "$UP" --write-lift-state --lift-records "$lift_records"
  python3 "$HERE/write_native_manifest.py" --install "$GAME" --runtime-native "$RT" --upstream "$UP"
  verify_archives_unchanged "between the link and the manifest write"

  echo "-- done"
  file "$GAME/xc3_boot"
}

case "${1:-}" in
  --check-runtime-inputs) check_runtime_inputs ;;
  --check-boot-inputs) check_boot_inputs ;;
  --check-lift-inputs) check_lift_inputs ;;
  --check-codegen-signature) check_codegen_signature ;;
  "") ;;
  *)
    echo "usage: $(basename "$0") [--check-runtime-inputs|--check-boot-inputs|--check-lift-inputs|--check-codegen-signature]" >&2
    exit 2
    ;;
esac

: "${XC3_INSTALL:?XC3_INSTALL must point at the XB3 install root}"
mkdir -p "$XC3_INSTALL/work/native/logs"
main 2>&1 | tee -a "$XC3_INSTALL/work/native/logs/build.log"
