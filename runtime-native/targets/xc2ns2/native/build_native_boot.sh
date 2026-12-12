#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Native XC2 ELF boot: compile the unchanged upstream boot + the xc2ns2 adapter,
# recompile the portable lifted C++ for x86_64-linux, and link one monolithic xc2_boot.
#
# Inputs (read-only):
#   runtime-native/vendor/xc2/src/           the upstream boot sources, unchanged
#   <install>/build/lift/<module>/           the player's lifted C++ (Windows target produced it)
#   <install>/build/exefs-patched/           ExeFS with the UNBURGER IPS applied (m3)
#   <runtime build>                          the NXRT_BUILD_GFX=ON runtime archives (prepared here)
# Outputs (new files only):
#   <install>/xc2_boot                       the native ELF (no .exe)
#   <install>/build/native/                  map, lifted archives, install manifest
#   <install>/work/native/                   objects, logs, shim links
#   <runtime build>/.nxrt-inputs.fingerprint the named runtime input set the archives were
#                                            verified against (deletion/rename detection)
#
# The shared runtime archives are rebuilt (or the link is refused) when a runtime input is newer
# than the archive that compiles it, or when the named input set changed. No `shader_cache/` file
# is written here; the launcher's link step owns the prepare marker.
#
# Usage:
#   XC2_INSTALL=<install> build_native_boot.sh          build/link the boot
#   build_native_boot.sh --check-runtime-inputs         read-only freshness verdict for the
#                                                       shared runtime archives (exit 0 fresh,
#                                                       1 stale, 2 missing archive/usage)
#
# `XC2_INSTALL` is required for a build; the script never guesses an install root.
#
# The lift C++ is target-independent (nxrecomp ABI only); only the object code is rebuilt for
# ELF. No re-lift, no NUP extraction, no write to build/lift, build/exefs-patched, mods/, save/,
# nxrt.ini, shader_cache/ or the Windows xc2_boot.exe / xc2_rt.dll.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../../../.." && pwd)"
GAME="${XC2_INSTALL:-}"
RT="$ROOT/runtime-native"
UP="$RT/vendor/xc2/src"
SHIM="$RT/targets/xc2ns2/native/windows_shim"
PREPARE_LIB="$RT/targets/shared/prepare_runtime_build.sh"
[[ -f "$PREPARE_LIB" ]] || {
  echo "missing shared runtime preparation contract: $PREPARE_LIB" >&2
  exit 2
}
# shellcheck source=../../shared/prepare_runtime_build.sh
source "$PREPARE_LIB"
RUNTIME_BUILD="$(runtime_build_dir)" || exit 2
INPUT_FP_FILE="$RUNTIME_BUILD/.nxrt-inputs.fingerprint"
MODULES=(rtld main subsdk0 subsdk1 subsdk2 subsdk3 sdk)

# ---- runtime archive freshness ------------------------------------------------------------
# The shared archives are rebuilt (or the link is refused) from the configured CMake/Ninja build
# graph: `ninja -t query` names the objects each archive link consumes and `ninja -t deps` returns
# their real transitive compiler prerequisites from `.ninja_deps`, so a header belongs only to the
# archives whose objects include it. The named input set is still fingerprinted for
# added/deleted/renamed detection. The implementation is shared with the XB3 builder; the caller
# sets RT, RUNTIME_BUILD and INPUT_FP_FILE above.
FRESHNESS_LIB="$RT/targets/shared/runtime_freshness.sh"
[[ -f "$FRESHNESS_LIB" ]] || {
  echo "missing shared runtime freshness contract: $FRESHNESS_LIB" >&2
  exit 2
}
# shellcheck source=../../shared/runtime_freshness.sh
source "$FRESHNESS_LIB"

case "${1:-}" in
  --check-runtime-inputs) check_runtime_inputs ;;
  "") ;;
  *)
    echo "usage: $(basename "$0") [--check-runtime-inputs]" >&2
    exit 2
    ;;
esac

[[ -n "${XC2_INSTALL:-}" ]] || {
  echo "XC2_INSTALL is not set; point it at the XB2 install root (it is never guessed)" >&2
  exit 2
}
GAME="$XC2_INSTALL"
BUILD="$GAME/build/native"
WORK="$GAME/work/native"
OBJ_BOOT="$WORK/obj/boot"
OBJ_LIFT="$WORK/obj/lift"
LOG="$WORK/logs"
EXEFS_LINKS="$WORK"          # files literally named 'exefs\<module>' (see below)

mkdir -p "$BUILD" "$BUILD/lift" "$OBJ_BOOT" "$OBJ_LIFT" "$LOG"
exec > >(tee -a "$LOG/build.log") 2>&1
echo "== native XC2 boot build $(date -Is)"

# The shared runtime archives, their headers and the pinned dependency sources are prepared
# before any boot translation unit is compiled. A missing or relocated build tree is configured
# here; the freshness contract and the link step then run against the same directory.
prepare_runtime_build || exit 2

# The unchanged boot opens ExeFS members with the literal Windows path "exefs\\<module>". A
# POSIX directory cannot contain a backslash, so create one symlink per module with that literal
# name under work/native and pass --exefs exefs from there. These are new links in work/, never
# writes to build/exefs-patched/.
mkdir -p "$EXEFS_LINKS"
for m in "${MODULES[@]}"; do
  link="$EXEFS_LINKS/exefs\\$m"
  [[ -L "$link" ]] || ln -s "$GAME/build/exefs-patched/$m" "$link"
done

# ---- toolchain flags -------------------------------------------------------------------------
INCS=(-I"$SHIM" -I"$RT/include" -I"$RT/recomp/include" -I"$UP" -I"$RT/games" -I"$RT/src/gfx/play"
      -I"$RT/src/gfx/nvn/third_party" -I"$RT/src/gfx" -I"$RT/src/gfx/nvn"
      -I"$RT/third_party/gfx-tools/tiling/include" -I"$RT/third_party/gfx-tools/textures/include"
      -I"$RUNTIME_BUILD/_deps/sdl3-build/include-revision" -I"$RUNTIME_BUILD/_deps/sdl3-src/include"
      -isystem /usr/include/opus -isystem "$RUNTIME_BUILD/_deps/volk-src"
      -isystem "$RUNTIME_BUILD/_deps/vulkan_headers-src/include" -isystem "$RUNTIME_BUILD/_deps/vma-src/include"
      -isystem "$RUNTIME_BUILD/_deps/imgui-src" -isystem "$RUNTIME_BUILD/_deps/imgui-src/backends"
      -isystem "$RUNTIME_BUILD/_deps/zstd-src/lib")
DEFS=(-DIMGUI_IMPL_VULKAN_USE_VOLK -DNOMINMAX -DVK_NO_PROTOTYPES -DVMA_DYNAMIC_VULKAN_FUNCTIONS=1
      -DVMA_STATIC_VULKAN_FUNCTIONS=0 -DWIN32_LEAN_AND_MEAN -D_CRT_SECURE_NO_WARNINGS -D_WIN32_WINNT=0x0A00
      -DXC2_MODULES_7=1 '-DXC2_BUILD_STAMP="native-xc2"')
# Same generated-code flags as the XC3 Linux reference (docs/LINUX_LINK_REFERENCE.md), plus
# -fno-pie so the host image can sit low and leave 0x71_0000_0000 free for the guest maps.
FLAGS=(-std=c++20 -O1 -w -fno-exceptions -fno-rtti -fno-stack-protector -fno-strict-aliasing
       -ffp-contract=off -fno-math-errno -mcx16 -fno-pie)
CXX="${CXX:-clang++}"

need() { [[ -e "$1" ]] || { echo "missing: $1" >&2; exit 1; }; }

# ---- maintained upstream patch: runtime UI language -------------------------------------------
# The vendored upstream boot sources are immutable. The runtime UI-language correction is a small,
# maintained production patch applied to a generated copy here, never to the vendored copy. It makes
# xc2_nav_overlay.cpp's nav_strings() read nxrt::ui::language() (controls.ini [fps] menu_lang) instead
# of the title's [system] language slot, so UNBURGER's required Japanese slot no longer forces
# Japanese chrome. The same patch feeds the CMake consumer test (cmake/xc2_nav.cmake).
NAV_PATCH="$HERE/patches/xc2_nav_overlay-ui-language.diff"
NAV_SRC="$WORK/src/xc2_nav_overlay.cpp"
need "$NAV_PATCH"
need "$UP/xc2_nav_overlay.cpp"
mkdir -p "$WORK/src"
echo "-- upstream patch: xc2_nav_overlay UI language"
python3 "$HERE/apply_upstream_patch.py" --source "$UP/xc2_nav_overlay.cpp" --patch "$NAV_PATCH" --output "$NAV_SRC"

# ---- stage 1: boot + adapter objects ----------------------------------------------------------
BOOT_SRCS=(
  "$UP/xc2_boot.cpp"
  "$UP/x2_opus301.cpp"
  "$UP/x2_audio301.cpp"
  "$NAV_SRC"
  "$UP/xc2_nav_mesh.cpp"
  "$UP/xc2_party_overlay.cpp"
  "$UP/xc2_party_switch.cpp"
  "$UP/xc2_prompts.cpp"
  # The game half of the enhancement groups: the boot includes their headers and calls
  # arm_301()/sync_config()/ensure_loaded()/f1_choices(). A source missing from this list is
  # silently absent from the ELF, so the link fails instead of the feature quietly disappearing.
  "$UP/xc2_game_state.cpp"
  "$UP/xc2_gfx_enhance.cpp"
  "$UP/xc2_toon_grad.cpp"
  "$UP/xc2_wardrobe.cpp"
  "$UP/voice/xc2_voice_db.cpp"
  "$UP/voice/xc2_voice_director.cpp"
  "$UP/voice/xc2_voice_hooks.cpp"
  "$UP/voice/xc2_voice_overlay.cpp"
  "$UP/voice/xc2_voice_renderer.cpp"
  "$RT/games/xc2ns2/xc2ns2_data.cpp"
  "$RT/games/xc2ns2/xc2ns2_core.cpp"
  "$RT/targets/xc2ns2/native/boot_compat.cpp"
)
BOOT_OBJS=()
for src in "${BOOT_SRCS[@]}"; do
  name="$(basename "${src%.cpp}")"
  obj="$OBJ_BOOT/$name.o"
  if [[ ! -f "$obj" || "$src" -nt "$obj" ]]; then
    echo "-- boot: $name"
    extra=()
    [[ "$name" == "xc2_boot" ]] && extra=(-include "$HERE/msvc_int64_compat.h")
    "$CXX" "${FLAGS[@]}" "${DEFS[@]}" "${INCS[@]}" "${extra[@]}" -c "$src" -o "$obj"
  fi
  BOOT_OBJS+=("$obj")
done

# ---- stage 2: lifted objects (recompile of the portable C++ only) -----------------------------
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
  ar rcs "$BUILD/lift/libxc2_$m.a" "$out"/*.o
  LIFT_ARCHIVES+=("$BUILD/lift/libxc2_$m.a")
done

# ---- stage 3: link ---------------------------------------------------------------------------
RUNTIME_ARCHIVES=(
  "$RUNTIME_BUILD/libnxrt_gfx.a" "$RUNTIME_BUILD/libnxrt.a"
  "$RUNTIME_BUILD/libnxrt_imgui.a" "$RUNTIME_BUILD/libnxrt_volk.a"
  "$RUNTIME_BUILD/libnxrt_tiling.a" "$RUNTIME_BUILD/libnxrt_astc2bc7.a"
  "$RUNTIME_BUILD/libnxrt_zstd.a" "$RUNTIME_BUILD/_deps/sdl3-build/libSDL3.a"
)
for a in "${RUNTIME_ARCHIVES[@]}"; do need "$a"; done

# ---- serialization: one link at a time against the shared runtime archives -----------------
# Every install links the same `$RUNTIME_BUILD` archives. A concurrent Setup (or a manual
# cmake/ninja rebuild of the gfx group) must not be able to swap an archive between the freshness
# check, the link and the manifest write. Hold an advisory lock for the whole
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


# The shared archives are built outside this script; a source edit that was compiled or not must
# never be masked by linking the previous archive. Freshness is judged from the same Ninja
# dependency graph the build uses (targets/shared/runtime_freshness.sh): an object older than one
# of its recorded compiler prerequisites, or an archive older than one of its own objects, is
# stale. A gfx-only header that libnxrt.a never includes cannot demand a libnxrt.a rebuild, and a
# Ninja no-op over current outputs is accepted. The input-set check still catches an added,
# removed or renamed file.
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
  still_stale="$(runtime_input_stale)"
  if [[ -n "$still_stale" ]]; then
    echo "ERROR: the runtime rebuild did not refresh the archives (a compiler input is still newer than its object, or an object is still newer than its archive)" >&2
    printf '%s\n' "$still_stale" | sed 's/^/   /' >&2
    echo "ERROR: refusing to link stale libraries" >&2
    exit 2
  fi
  # Record the input set the freshly built archives were verified against; a fingerprint mismatch
  # is expected here (that is why the rebuild ran) and is not re-checked.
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
# write: a concurrent archive replacement must fail the stage instead of producing a manifest that
# describes libraries the executable does not contain.
ARCHIVE_DIGESTS="$(sha256sum "${LINK_ARCHIVES[@]}")"
echo "-- runtime archives (sha256):"
printf '%s\n' "$ARCHIVE_DIGESTS" | sed 's/^/   /'
verify_archives_unchanged() {
  if ! printf '%s\n' "$ARCHIVE_DIGESTS" | sha256sum --check --status; then
    echo "ERROR: a shared runtime archive changed during the link ($1); the manifest would not describe the linked libraries" >&2
    exit 2
  fi
}

echo "-- link $GAME/xc2_boot"
"$CXX" -o "$GAME/xc2_boot" -no-pie -rdynamic -pthread \
  -Wl,-Map="$BUILD/xc2_boot.map" \
  "${BOOT_OBJS[@]}" \
  -Wl,--start-group "${LIFT_ARCHIVES[@]}" -Wl,--end-group \
  "${LINK_ARCHIVES[@]}" \
  -lm -ldl -lopus -lvpx -lvorbis -ldav1d
verify_archives_unchanged "between the freshness check and the link"

# ---- stage 4: separate native install manifest ------------------------------------------------
# Lift fingerprints are recomputed from the patched ExeFS and must equal the Windows manifest's
# entry; the ABI comes from NXRECOMP_ABI_VERSION + the nxrecomp headers, never a PE export table.
echo "-- manifest"
python3 "$HERE/write_native_manifest.py" --install "$GAME" --runtime-native "$RT" --upstream "$RT/vendor/xc2" --nav-patch "$NAV_PATCH"
verify_archives_unchanged "between the link and the manifest write"

echo "-- done"
file "$GAME/xc2_boot"
