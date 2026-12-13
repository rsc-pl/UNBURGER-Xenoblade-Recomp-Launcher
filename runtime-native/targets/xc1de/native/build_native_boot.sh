#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Native XB1 DE ELF boot: lift the seven ExeFS modules, compile the boot and the game identity,
# recompile the lifted C++ for x86_64-linux and link one monolithic xc1_boot.
#
# Inputs (read-only): <install>/build/exefs-patched/, the installed nxrecomp payload and the
# shared runtime build. Outputs: <install>/xc1_boot, <install>/build/lift/, <install>/build/native/
# and <install>/work/native/. The script never writes to the player's ExeFS or RomFS.
#
# Usage: XC1_INSTALL=<install> [XC1_PYTHON=<python>] [NXRT_GFX_BUILD=<dir>] build_native_boot.sh
set -euo pipefail
# The lifter imports this directory's `config.py`; never leave `__pycache__` in the source tree.
export PYTHONDONTWRITEBYTECODE=1

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../../../.." && pwd)"
RT="$ROOT/runtime-native"
UP="$RT/vendor/xc3"
GAME="${XC1_INSTALL:-}"
[[ -n "$GAME" ]] || { echo "XC1_INSTALL is not set; point it at the XB1 DE install root" >&2; exit 2; }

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
EXEFS="$GAME/build/exefs-patched"
LOG="$WORK/logs"
MODULES=(rtld main subsdk0 subsdk1 subsdk2 subsdk3 sdk)

mkdir -p "$BUILD" "$BUILD/lift" "$OBJ_BOOT" "$OBJ_LIFT" "$LOG"
exec > >(tee -a "$LOG/build.log") 2>&1
echo "== native XB1 DE boot build $(date -Is)"
echo "   install: $GAME"
echo "   upstream: $UP"

prepare_runtime_build || exit 2

PY="${XC1_PYTHON:-$GAME/work/python-venv/bin/python}"
[[ -x "$PY" ]] || { echo "missing lifter interpreter: $PY (set XC1_PYTHON)" >&2; exit 2; }

# Stage 0: put the XB1 site lists and game config beside the installed lifter. A dev install may
# point app/tools at a payload through symlinks; the target's own files are copied, never edited.
SITES_SRC="$HERE/sites"
if [[ -d "$GAME/app" ]]; then
  SITES_DIR="$GAME/app/xc1/sites"
  mkdir -p "$SITES_DIR"
  for f in "$SITES_SRC"/sites-*.txt; do cp -f "$f" "$SITES_DIR/$(basename "$f")"; done
  PKG_DIR="$GAME/app/tools/python/Lib/site-packages"
  if [[ -d "$PKG_DIR/nxrecomp" ]]; then
    mkdir -p "$PKG_DIR/games/xc1de"
    cp -f "$HERE/games/xc1de/config.py" "$PKG_DIR/games/xc1de/config.py"
  fi
fi

echo "-- lift modules"
"$PY" "$HERE/lift_native.py" --install "$GAME" --jobs "${LIFT_JOBS:-8}"

INCS=(-I"$RT/include" -I"$RT/recomp/include" -I"$UP/src" -I"$RT/games" -I"$RT/games/xc1de"
      -I"$RT/src/gfx/play" -I"$RT/src/gfx/nvn/third_party" -I"$RT/src/gfx" -I"$RT/src/gfx/nvn"
      -I"$RT/third_party/gfx-tools/tiling/include" -I"$RT/third_party/gfx-tools/textures/include"
      -I"$RUNTIME_BUILD/_deps/sdl3-build/include-revision" -I"$RUNTIME_BUILD/_deps/sdl3-src/include"
      -isystem /usr/include/opus -isystem "$RUNTIME_BUILD/_deps/volk-src"
      -isystem "$RUNTIME_BUILD/_deps/vulkan_headers-src/include" -isystem "$RUNTIME_BUILD/_deps/vma-src/include"
      -isystem "$RUNTIME_BUILD/_deps/imgui-src" -isystem "$RUNTIME_BUILD/_deps/imgui-src/backends"
      -isystem "$RUNTIME_BUILD/_deps/zstd-src/lib")
DEFS=(-DIMGUI_IMPL_VULKAN_USE_VOLK -DNOMINMAX -DVK_NO_PROTOTYPES -DVMA_DYNAMIC_VULKAN_FUNCTIONS=1
      -DVMA_STATIC_VULKAN_FUNCTIONS=0 -DWIN32_LEAN_AND_MEAN -D_CRT_SECURE_NO_WARNINGS -D_WIN32_WINNT=0x0A00
      -DXC2_MODULES_7=1 '-DXC2_BUILD_STAMP="native-xc1"')
FLAGS=(-std=c++20 -O1 -w -fno-exceptions -fno-rtti -fno-stack-protector -fno-strict-aliasing
       -ffp-contract=off -fno-math-errno -mcx16 -fno-pie)
CXX="${CXX:-clang++}"

BOOT_OBJS=()
for src in "$HERE/xc1_boot.cpp" "$RT/games/xc1de/xc1de_data.cpp" "$RT/games/xc1de/xc1de_core.cpp" \
           "$UP/src/x2_opus301.cpp" "$UP/src/x2_audio301.cpp"; do
  name="$(basename "${src%.cpp}")"
  obj="$OBJ_BOOT/$name.o"
  echo "-- boot: $name"
  "$CXX" "${FLAGS[@]}" "${DEFS[@]}" "${INCS[@]}" -MMD -MP -MF "$obj.d" -c "$src" -o "$obj"
  BOOT_OBJS+=("$obj")
done

LIFT_ARCHIVES=()
for m in "${MODULES[@]}"; do
  dir="$LIFT/$m"
  [[ -d "$dir" ]] || { echo "missing lift output: $dir" >&2; exit 2; }
  out="$OBJ_LIFT/$m"; mkdir -p "$out"
  echo "-- lift: $m"
  find "$dir" -maxdepth 1 -name '*.cpp' -print0 | xargs -0 -P "${LIFT_JOBS:-8}" -I{} bash -c '
    set -e; src="$1"; dir="$2"; out="$3"; cxx="$4"; shift 4
    obj="$out/$(basename "${src%.cpp}").o"
    [[ -f "$obj" && "$src" -ot "$obj" ]] && exit 0
    "$cxx" "$@" -I"$dir" -c "$src" -o "$obj"
  ' _ {} "$dir" "$out" "$CXX" "${FLAGS[@]}" -I"$RT/recomp/include"
  ar rcs "$BUILD/lift/libxc1_$m.a" "$out"/*.o
  LIFT_ARCHIVES+=("$BUILD/lift/libxc1_$m.a")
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

echo "-- link $GAME/xc1_boot"
"$CXX" -o "$GAME/xc1_boot" -no-pie -rdynamic -pthread \
  -Wl,-Map="$BUILD/xc1_boot.map" \
  "${BOOT_OBJS[@]}" \
  -Wl,--start-group "${LIFT_ARCHIVES[@]}" "${RUNTIME_ARCHIVES[@]}" -Wl,--end-group \
  -lm -ldl -lopus -lvpx -lvorbis -logg -ldav1d
file "$GAME/xc1_boot"
echo "-- done"
