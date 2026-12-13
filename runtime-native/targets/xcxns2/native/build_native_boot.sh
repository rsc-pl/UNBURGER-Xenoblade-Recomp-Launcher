#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Native Xenoblade X ELF boot: lift the four ExeFS modules, compile the boot and the game identity,
# recompile the lifted C++ for x86_64-linux and link one monolithic xcx_boot.
#
# Inputs (read-only): <install>/build/exefs-patched/, the installed nxrecomp payload and the
# shared runtime build. Outputs: <install>/xcx_boot, <install>/build/lift/, <install>/build/native/
# and <install>/work/native/. The script never writes to the player's ExeFS, RomFS, ini file,
# saves or shader cache.
#
# The ExeFS is four modules (main, sdk, subsdk0, rtld); the loader order is rtld, main, subsdk0,
# sdk. The XBX game identity and adapter live in runtime-native/games/xcxns2; this target supplies
# the boot body, the site lists and the lift config.
#
# Usage: XCX_INSTALL=<install> [XCX_UPSTREAM=<dir>] [XCX_PYTHON=<python>] [NXRT_GFX_BUILD=<dir>] build_native_boot.sh
set -euo pipefail
# The lifter imports this directory's `config.py`; never leave `__pycache__` in the source tree.
export PYTHONDONTWRITEBYTECODE=1

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../../../.." && pwd)"
RT="$ROOT/runtime-native"
UP="${XCX_UPSTREAM:-$RT/vendor/xc3}"
GAME="${XCX_INSTALL:-}"
[[ -n "$GAME" ]] || { echo "XCX_INSTALL is not set; point it at the XBX install root" >&2; exit 2; }

PREPARE_LIB="$RT/targets/shared/prepare_runtime_build.sh"
[[ -f "$PREPARE_LIB" ]] || { echo "missing $PREPARE_LIB" >&2; exit 2; }
# shellcheck source=../../shared/prepare_runtime_build.sh
source "$PREPARE_LIB"
RUNTIME_BUILD="$(runtime_build_dir)" || exit 2

BUILD="$GAME/build/native"
WORK="$GAME/work/native"
OBJ_BOOT="$WORK/obj/boot"
OBJ_LIFT="$WORK/obj/lift"
LIFT="$GAME/build/lift"
APP="$GAME/app"
LOG="$WORK/logs"
MODULES=(rtld main subsdk0 sdk)

mkdir -p "$BUILD" "$BUILD/lift" "$OBJ_BOOT" "$OBJ_LIFT" "$LOG"
exec > >(tee -a "$LOG/build.log") 2>&1
echo "== native Xenoblade X boot build $(date -Is)"
echo "   install: $GAME"
echo "   upstream: $UP"

# The adapter directory must exist: the boot links the identity and adapter it holds, and a build
# without it would fail at the link with an unrelated error.
[[ -d "$RT/games/xcxns2" ]] || {
  echo "missing game adapter directory: $RT/games/xcxns2" >&2
  exit 2
}
# The boot body is the target's own source when present; otherwise the game adapter supplies it.
BOOT_BODY=""
for candidate in "$HERE/xcx_boot.cpp" "$RT/games/xcxns2/xcx_boot.cpp" \
                 "$RT/games/xcxns2/xcxns2_boot.cpp"; do
  if [[ -f "$candidate" ]]; then
    BOOT_BODY="$candidate"
    break
  fi
done
[[ -n "$BOOT_BODY" ]] || {
  echo "no XBX boot body: expected targets/xcxns2/native/xcx_boot.cpp, games/xcxns2/xcx_boot.cpp or games/xcxns2/xcxns2_boot.cpp" >&2
  exit 2
}
for shim in "$UP/src/x2_opus301.cpp" "$UP/src/x2_audio301.cpp"; do
  [[ -f "$shim" ]] || {
    echo "missing upstream audio shim: $shim (set XCX_UPSTREAM)" >&2
    exit 2
  }
done

prepare_runtime_build || exit 2

PY="${XCX_PYTHON:-$GAME/work/python-venv/bin/python}"
[[ -x "$PY" ]] || { echo "missing lifter interpreter: $PY (set XCX_PYTHON)" >&2; exit 2; }

# Stage 0: put the XBX site lists and game config beside the installed lifter. A dev install may
# point app/tools at a payload through symlinks; the target's own files are copied, never edited.
SITES_SRC="$HERE/sites"
if [[ -d "$APP" ]]; then
  SITES_DIR="$APP/xcx/sites"
  mkdir -p "$SITES_DIR"
  for f in "$SITES_SRC"/sites-*.txt; do cp -f "$f" "$SITES_DIR/$(basename "$f")"; done
  for PKG_DIR in "$APP/tools/python/Lib/site-packages" \
                 "$APP/third_party/nxrecomp/recomp"; do
    if [[ -d "$PKG_DIR/nxrecomp" ]]; then
      mkdir -p "$PKG_DIR/games/xcxns2"
      cp -f "$HERE/games/xcxns2/config.py" "$PKG_DIR/games/xcxns2/config.py"
    fi
  done
fi

# The installed lifter is the one the lift runs with and the one the launcher's tool hash covers.
# The correction makes discovery shorten a found entry when a later entry appears inside it, so a
# gap between exact functions is not lifted once per branch target.
PATCH_PKG=""
for candidate in "$APP/tools/python/Lib/site-packages/nxrecomp" \
                 "$APP/third_party/nxrecomp/recomp/nxrecomp"; do
  if [[ -f "$candidate/program.py" ]]; then PATCH_PKG="$candidate"; break; fi
done
[[ -n "$PATCH_PKG" ]] || { echo "missing installed nxrecomp package under $APP" >&2; exit 2; }
echo "-- lifter: nxrecomp/program.py (bounded discovery correction)"
"$PY" "$HERE/patch_nxrecomp.py" --apply --package "$PATCH_PKG"
"$PY" "$HERE/patch_nxrecomp.py" --check --package "$PATCH_PKG"

echo "-- lift modules"
"$PY" "$HERE/lift_native.py" --install "$GAME" --jobs "${LIFT_JOBS:-${XC2_AGENT_JOBS:-8}}"

INCS=(-I"$HERE" -I"$RT/include" -I"$RT/recomp/include" -I"$UP/src" -I"$RT/games" -I"$RT/games/xcxns2"
      -I"$RT/src/gfx/play" -I"$RT/src/gfx/nvn/third_party" -I"$RT/src/gfx" -I"$RT/src/gfx/nvn"
      -I"$RT/third_party/gfx-tools/tiling/include" -I"$RT/third_party/gfx-tools/textures/include"
      -I"$RUNTIME_BUILD/_deps/sdl3-build/include-revision" -I"$RUNTIME_BUILD/_deps/sdl3-src/include"
      -isystem /usr/include/opus -isystem "$RUNTIME_BUILD/_deps/volk-src"
      -isystem "$RUNTIME_BUILD/_deps/vulkan_headers-src/include" -isystem "$RUNTIME_BUILD/_deps/vma-src/include"
      -isystem "$RUNTIME_BUILD/_deps/imgui-src" -isystem "$RUNTIME_BUILD/_deps/imgui-src/backends"
      -isystem "$RUNTIME_BUILD/_deps/zstd-src/lib")
DEFS=(-DIMGUI_IMPL_VULKAN_USE_VOLK -DNOMINMAX -DVK_NO_PROTOTYPES -DVMA_DYNAMIC_VULKAN_FUNCTIONS=1
      -DVMA_STATIC_VULKAN_FUNCTIONS=0 -DWIN32_LEAN_AND_MEAN -D_CRT_SECURE_NO_WARNINGS -D_WIN32_WINNT=0x0A00
      -DNXRT_XCX_HAVE_ZSTD=1
      '-DXCX_BUILD_STAMP="native-xcx"')
FLAGS=(-std=c++20 -O1 -w -fno-exceptions -fno-rtti -fno-stack-protector -fno-strict-aliasing
       -ffp-contract=off -fno-math-errno -mcx16 -fno-pie)
CXX="${CXX:-clang++}"

# The adapter's translation units. The boot body is added once, whether it lives in this target or
# in the game adapter directory. The SDK audio and Opus shims are the upstream ones the other
# Switch 2 targets compile; they resolve the SDK entry points by export name, which this title's
# sdk image has not been validated for, so the XBX boot arms them only under an explicit switch.
mapfile -t ADAPTER_SRCS < <(find "$RT/games/xcxns2" -maxdepth 1 -name '*.cpp' -print 2>/dev/null | sort)
BOOT_SRCS=()
for src in "${ADAPTER_SRCS[@]}" "$BOOT_BODY" "$UP/src/x2_opus301.cpp" "$UP/src/x2_audio301.cpp"; do
  [[ -n "$src" ]] || continue
  duplicate=0
  for seen in "${BOOT_SRCS[@]}"; do
    [[ "$seen" == "$src" ]] && duplicate=1 && break
  done
  [[ "$duplicate" == 1 ]] || BOOT_SRCS+=("$src")
done
[[ ${#BOOT_SRCS[@]} -gt 0 ]] || { echo "no boot sources resolved" >&2; exit 2; }

BOOT_OBJS=()
for src in "${BOOT_SRCS[@]}"; do
  name="$(basename "${src%.cpp}")"
  obj="$OBJ_BOOT/$name.o"
  echo "-- boot: $name"
  if ! "$CXX" "${FLAGS[@]}" "${DEFS[@]}" "${INCS[@]}" -MMD -MP -MF "$obj.d" -c "$src" -o "$obj"; then
    echo "error: compiling boot source $src failed; no link was attempted" >&2
    exit 2
  fi
  BOOT_OBJS+=("$obj")
done

LIFT_ARCHIVES=()
for m in "${MODULES[@]}"; do
  dir="$LIFT/$m"
  [[ -d "$dir" ]] || { echo "missing lift output: $dir" >&2; exit 2; }
  out="$OBJ_LIFT/$m"; mkdir -p "$out"
  echo "-- lift: $m"
  if ! find "$dir" -maxdepth 1 -name '*.cpp' -print0 | xargs -0 -P "${LIFT_JOBS:-${XC2_AGENT_JOBS:-8}}" -I{} bash -c '
    set -e; src="$1"; dir="$2"; out="$3"; cxx="$4"; shift 4
    obj="$out/$(basename "${src%.cpp}").o"
    [[ -f "$obj" && "$src" -ot "$obj" ]] && exit 0
    "$cxx" "$@" -I"$dir" -c "$src" -o "$obj" || { echo "compile failed: $src" >&2; exit 1; }
  ' _ {} "$dir" "$out" "$CXX" "${FLAGS[@]}" -I"$RT/recomp/include"; then
    echo "error: compiling lifted $m failed; the compiler error above names the source. No link was attempted." >&2
    echo "       If the error says the translation unit is too large, the lifter correction is not applied: run patch_nxrecomp.py --check." >&2
    exit 2
  fi
  # Drop objects whose translation unit the lift no longer emits. Only this module's object
  # directory is touched; an unchanged source keeps its object and mtime.
  for o in "$out"/*.o; do
    [[ -e "$o" ]] || continue
    base="$(basename "$o" .o)"
    [[ -f "$dir/$base.cpp" ]] || rm -f "$o"
  done
  ar rcs "$BUILD/lift/libxcx_$m.a" "$out"/*.o
  LIFT_ARCHIVES+=("$BUILD/lift/libxcx_$m.a")
done

RUNTIME_ARCHIVES=(
  "$RUNTIME_BUILD/libnxrt_gfx.a" "$RUNTIME_BUILD/libnxrt.a"
  "$RUNTIME_BUILD/libnxrt_imgui.a" "$RUNTIME_BUILD/libnxrt_volk.a"
  "$RUNTIME_BUILD/libnxrt_tiling.a" "$RUNTIME_BUILD/libnxrt_astc2bc7.a"
  "$RUNTIME_BUILD/libnxrt_zstd.a" "$RUNTIME_BUILD/_deps/sdl3-build/libSDL3.a"
)
# The runtime may have been configured with the official NGX SDK. Its static archive resolves the
# NVSDK_NGX_* references libnxrt_gfx.a carries; the runtime library is loaded from the install at
# run time, so only the SDK stub is linked here.
NGX_ARCHIVE="$(ngx_sdk_dir)/lib/libnvsdk_ngx.a"
if [[ -f "$NGX_ARCHIVE" ]] && grep -q "NXRT_HAVE_NGX_LINUX=1" "$RUNTIME_BUILD/build.ninja"; then
  RUNTIME_ARCHIVES+=("$NGX_ARCHIVE")
fi

echo "-- link $GAME/xcx_boot"
"$CXX" -o "$GAME/xcx_boot" -no-pie -rdynamic -pthread \
  -Wl,-Map="$BUILD/xcx_boot.map" \
  "${BOOT_OBJS[@]}" \
  -Wl,--start-group "${LIFT_ARCHIVES[@]}" "${RUNTIME_ARCHIVES[@]}" -Wl,--end-group \
  -lm -ldl -lopus -lvpx -lvorbis -logg -ldav1d
file "$GAME/xcx_boot"
echo "-- done"
