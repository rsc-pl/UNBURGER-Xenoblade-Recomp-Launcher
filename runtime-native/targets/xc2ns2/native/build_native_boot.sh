#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Native XC2 ELF boot: compile the unchanged upstream boot + the xc2ns2 adapter,
# recompile the portable lifted C++ for x86_64-linux, and link one monolithic xc2_boot.
#
# Inputs (read-only):
#   runtime-native/vendor/xc2/src/           the upstream boot sources, unchanged
#   <install>/build/lift/<module>/           the player's lifted C++ (Windows target produced it)
#   <ExeFS input>                            the tree the lift consumed: build/exefs-patched
#                                            while an ExeFS code patch is active, otherwise
#                                            <install>/exefs. XC2_EXEFS names it explicitly.
#   <runtime build>                          the NXRT_BUILD_GFX=ON runtime archives (prepared here)
# Outputs (new files only):
#   <install>/xc2_boot                       the native ELF (no .exe)
#   <install>/build/native/                  map, lifted archives, install manifest
#   <install>/work/native/                   objects, markers, logs, build identity
#   <runtime build>/.nxrt-inputs.fingerprint the named runtime input set the archives were
#                                            verified against (deletion/rename detection)
#
# Each generation is staged under <install>/work/native/obj/.stage.* under an install build
# lock. Object, archive, executable, manifest and identity outputs are verified in the staging
# area before one atomic publication replaces the previous generation. A failed compile, link
# or manifest write leaves the previous successful generation and its markers untouched.
#
# Usage:
#   XC2_INSTALL=<install> XC2_EXEFS=<tree> build_native_boot.sh   build/link the boot
#   XC2_INSTALL=<install> build_native_boot.sh --check-boot-inputs
#   XC2_INSTALL=<install> build_native_boot.sh --check-runtime-inputs
#   XC2_INSTALL=<install> XC2_EXEFS=<tree> build_native_boot.sh --check-codegen-signature
set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1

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
PARALLEL_LIB="$RT/targets/shared/parallel_jobs.sh"
[[ -f "$PARALLEL_LIB" ]] || {
  echo "missing shared parallelism contract: $PARALLEL_LIB" >&2
  exit 2
}
# shellcheck source=../../shared/parallel_jobs.sh
source "$PARALLEL_LIB"
RUNTIME_BUILD="$(runtime_build_dir)" || exit 2
INPUT_FP_FILE="$RUNTIME_BUILD/.nxrt-inputs.fingerprint"
MODULES=(rtld main subsdk0 subsdk1 subsdk2 subsdk3 sdk)

# ---- boot object inputs -------------------------------------------------------------------
boot_paths() {
  GAME="$XC2_INSTALL"
  BUILD="$GAME/build/native"
  WORK="$GAME/work/native"
  OBJ_BOOT="$WORK/obj/boot"
  OBJ_LIFT="$WORK/obj/lift"
  LIFT_SIG_FILE="$WORK/obj/lift.flags"
  LOG="$WORK/logs"
  NAV_SRC="$WORK/src/xc2_nav_overlay.cpp"
  EXEFS_LINKS="$WORK"
  PROV_PATH="${NXRT_LIFT_PROVENANCE:-$LOG/lift-provenance.json}"
}

boot_sources() {
  printf '%s\n' \
    "$UP/xc2_boot.cpp" \
    "$UP/x2_opus301.cpp" \
    "$UP/x2_audio301.cpp" \
    "$NAV_SRC" \
    "$UP/xc2_nav_mesh.cpp" \
    "$UP/xc2_party_overlay.cpp" \
    "$UP/xc2_party_switch.cpp" \
    "$UP/xc2_prompts.cpp" \
    "$UP/xc2_game_state.cpp" \
    "$UP/xc2_gfx_enhance.cpp" \
    "$UP/xc2_toon_grad.cpp" \
    "$UP/xc2_wardrobe.cpp" \
    "$UP/voice/xc2_voice_db.cpp" \
    "$UP/voice/xc2_voice_director.cpp" \
    "$UP/voice/xc2_voice_hooks.cpp" \
    "$UP/voice/xc2_voice_overlay.cpp" \
    "$UP/voice/xc2_voice_renderer.cpp" \
    "$RT/games/xc2ns2/xc2ns2_data.cpp" \
    "$RT/games/xc2ns2/xc2ns2_core.cpp" \
    "$RT/targets/xc2ns2/native/boot_compat.cpp"
}

boot_object_name() {
  basename "${1%.cpp}"
}

boot_source_extras() {
  local src="$1" name
  name="$(boot_object_name "$src")"
  if [[ "$name" == "xc2_boot" ]]; then
    printf '%s\n' -include "$HERE/msvc_int64_compat.h"
  fi
}

boot_depfile_prereqs() {
  local dep="$1"
  identity_tool depfile "$dep" 2>/dev/null || true
}

# Shared toolchain definition used by the build and the read-only diagnostics.
setup_toolchain() {
  INCS=(-I"$SHIM" -I"$RT/include" -I"$RT/recomp/include" -I"$UP" -I"$RT/games" -I"$RT/src/gfx/play"
        -I"$RT/src/gfx/nvn/third_party" -I"$RT/src/gfx" -I"$RT/src/gfx/nvn"
        -I"$RT/third_party/gfx-tools/tiling/include" -I"$RT/third_party/gfx-tools/textures/include"
        -I"$RUNTIME_BUILD/_deps/sdl3-build/include-revision" -I"$RUNTIME_BUILD/_deps/sdl3-src/include"
        -isystem /usr/include/opus -isystem "$RUNTIME_BUILD/_deps/volk-src"
        -isystem "$RUNTIME_BUILD/_deps/vulkan_headers-src/include" -isystem "$RUNTIME_BUILD/_deps/vma-src/include"
        -isystem "$RUNTIME_BUILD/_deps/imgui-src" -isystem "$RUNTIME_BUILD/_deps/imgui-src/backends"
        -isystem "$RUNTIME_BUILD/_deps/zstd-src/lib"
        "${NXRT_HOST_MEDIA_INCLUDES[@]}")
  DEFS=(-DIMGUI_IMPL_VULKAN_USE_VOLK -DNOMINMAX -DVK_NO_PROTOTYPES -DVMA_DYNAMIC_VULKAN_FUNCTIONS=1
        -DVMA_STATIC_VULKAN_FUNCTIONS=0 -DWIN32_LEAN_AND_MEAN -D_CRT_SECURE_NO_WARNINGS -D_WIN32_WINNT=0x0A00
        -DXC2_MODULES_7=1 '-DXC2_BUILD_STAMP="native-xc2"')
  mapfile -t FLAGS < <(codegen_flags)
  CXX="${CXX:-clang++}"
  codegen_prepare_env
}

# ---- runtime archive freshness ------------------------------------------------------------
FRESHNESS_LIB="$RT/targets/shared/runtime_freshness.sh"
[[ -f "$FRESHNESS_LIB" ]] || {
  echo "missing shared runtime freshness contract: $FRESHNESS_LIB" >&2
  exit 2
}
# shellcheck source=../../shared/runtime_freshness.sh
source "$FRESHNESS_LIB"

# ---- lifted-object code-generation signature ----------------------------------------------
CODEGEN_SIG_LIB="$RT/targets/shared/codegen_signature.sh"
[[ -f "$CODEGEN_SIG_LIB" ]] || {
  echo "missing shared code-generation signature contract: $CODEGEN_SIG_LIB" >&2
  exit 2
}
# shellcheck source=../../shared/codegen_signature.sh
source "$CODEGEN_SIG_LIB"

codegen_flags() {
  printf '%s\n' -std=c++20 -O1 -w -fno-exceptions -fno-rtti -fno-stack-protector \
    -fno-strict-aliasing -ffp-contract=off -fno-math-errno -mcx16 -fno-pie
}

codegen_identity_files() {
  printf '%s\n' \
    "$HERE/apply_upstream_patch.py" \
    "$HERE/patches/xc2_nav_overlay-ui-language.diff"
}

codegen_prepare_env() {
  export CODEGEN_CXX="${CXX:-clang++}"
  export CODEGEN_EXTRA_FILES="$(codegen_identity_files)"
  export CODEGEN_LIFTER_RECORD="$GAME/build/install-manifest.json"
  export CODEGEN_LIFTER_KIND=manifest
  export CODEGEN_PROFILE_IDENTITY="${CODEGEN_PROFILE_IDENTITY:-none}"
  export CODEGEN_TITLE=xc2ns2
  export CODEGEN_INSTALL="$GAME"
  export CODEGEN_RUNTIME_BUILD="$RUNTIME_BUILD"
}

boot_compile_signature() {
  local -a flags=()
  mapfile -t flags < <(codegen_flags)
  setup_toolchain
  local -a args=(signature --kind boot --rt "$RT" --install "$GAME" --runtime-build "$RUNTIME_BUILD"
    --title xc2ns2 --compiler "$CXX")
  local item
  for item in "${FLAGS[@]}"; do args+=("--flag=$item"); done
  for item in "${DEFS[@]}"; do args+=("--define=$item"); done
  for item in "${INCS[@]}"; do args+=("--include=$item"); done
  args+=("--profile=${CODEGEN_PROFILE_IDENTITY:-none}")
  codegen_py "${args[@]}"
}

# Fill ID_COMMON_ARGS with the common builder identity options.
fill_common_identity_args() {
  ID_COMMON_ARGS=(context --title xc2ns2 --rt "$RT" --install "$GAME" --runtime-build "$RUNTIME_BUILD"
    --compiler "$CXX")
  local item
  for item in "${FLAGS[@]}"; do ID_COMMON_ARGS+=("--flag=$item"); done
  for item in "${DEFS[@]}"; do ID_COMMON_ARGS+=("--define=$item"); done
  for item in "${INCS[@]}"; do ID_COMMON_ARGS+=("--include=$item"); done
  ID_COMMON_ARGS+=("--lift-include=-I$RT/recomp/include")
  while IFS= read -r item; do
    [[ -n "$item" ]] && ID_COMMON_ARGS+=("--extra-file=$item")
  done <<<"${CODEGEN_EXTRA_FILES:-}"
  ID_COMMON_ARGS+=(--lifter-record "$GAME/build/install-manifest.json" --lifter-kind manifest)
  ID_COMMON_ARGS+=("--profile=${CODEGEN_PROFILE_IDENTITY:-none}")
  ID_COMMON_ARGS+=("--generated-root=$GAME/build/lift" "--provenance=$PROV_PATH")
  local m src extra
  for m in "${MODULES[@]}"; do ID_COMMON_ARGS+=(--module "$m"); done
  while IFS= read -r src; do
    ID_COMMON_ARGS+=(--boot-source "$src")
    while IFS= read -r extra; do
      [[ -n "$extra" ]] && ID_COMMON_ARGS+=("--per-source-extra=${src}"$'\t'"${extra}")
    done < <(boot_source_extras "$src")
  done < <(boot_sources)
}

fill_module_archive_args() {
  local archive_dir="$1" m
  for m in "${MODULES[@]}"; do
    ID_COMMON_ARGS+=(--module-archive "$m=$archive_dir/libxc2_$m.a")
  done
}

# ---- diagnostics ---------------------------------------------------------------------------
check_boot_inputs() {
  [[ -n "${XC2_INSTALL:-}" ]] || {
    echo "XC2_INSTALL is not set; point it at the XB2 install root (it is never guessed)" >&2
    exit 2
  }
  boot_paths
  PY="$(identity_resolve_python "${XC2_PYTHON:-}" "$GAME")" || exit 2
  export NXRT_BUILD_PYTHON="$PY"
  setup_toolchain
  local tmp
  tmp="$(mktemp -d "${TMPDIR:-/tmp}/xc2-boot-check.XXXXXX")"
  trap 'rm -rf "$tmp"' EXIT
  fill_common_identity_args
  fill_module_archive_args "$BUILD/lift"
  local -a args=("${ID_COMMON_ARGS[@]}" --out "$tmp/context.json" --boot-obj-dir "$OBJ_BOOT" --lift-obj-root "$OBJ_LIFT")
  identity_tool "${args[@]}" >/dev/null
  identity_tool check-reuse --context "$tmp/context.json" --pointer "$WORK/obj/state.json" \
    --build-identity "$WORK/build-identity.json" \
    --recovered "$([[ -f "$WORK/obj/.publish-pending" ]] && echo 1 || echo 0)" \
    --lift-flags "$LIFT_SIG_FILE" --boot-flags "$OBJ_BOOT/boot.flags" \
    --lift-obj-root "$OBJ_LIFT" --boot-obj-dir "$OBJ_BOOT" --script "$HERE/build_native_boot.sh" \
    >"$tmp/reuse.tsv"
  identity_parse_reuse_tsv "$tmp/reuse.tsv"
  local src name obj reason n=0 stale=0
  local -a details=()
  while IFS= read -r src; do
    n=$((n + 1))
    name="$(boot_object_name "$src")"
    obj="$OBJ_BOOT/$name.o"
    if [[ "${DEC_BOOT_FRESH[$name]:-0}" == 1 ]]; then
      reason=""
    else
      reason="${DEC_BOOT_REASON[$name]:-stale}"
    fi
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
  printf 'boot compile identity: %s (recorded: %s)\n' \
    "$(identity_field "$tmp/context.json" compile_actions.boot_scoped.signature)" \
    "$(head -n 1 "$OBJ_BOOT/boot.flags" 2>/dev/null || printf none)"
  echo "verdict: fresh (every object matches its compile action, dependency contents and the generation pointer)"
  exit 0
}

check_codegen_signature() {
  [[ -n "${XC2_INSTALL:-}" ]] || {
    echo "XC2_INSTALL is not set; point it at the XB2 install root (it is never guessed)" >&2
    exit 2
  }
  boot_paths
  [[ -n "${XC2_EXEFS:-}" ]] || {
    echo "XC2_EXEFS is not set; the launcher resolves the ExeFS input (build/exefs-patched while a code patch is active, otherwise <install>/exefs)" >&2
    exit 2
  }
  PY="$(identity_resolve_python "${XC2_PYTHON:-}" "$GAME")" || exit 2
  export NXRT_BUILD_PYTHON="$PY"
  setup_toolchain
  local tmp
  tmp="$(mktemp -d "${TMPDIR:-/tmp}/xc2-codegen-check.XXXXXX")"
  trap 'rm -rf "$tmp"' EXIT
  fill_common_identity_args
  fill_module_archive_args "$BUILD/lift"
  local -a args=("${ID_COMMON_ARGS[@]}" --out "$tmp/context.json" --boot-obj-dir "$OBJ_BOOT" --lift-obj-root "$OBJ_LIFT")
  identity_tool "${args[@]}" >/dev/null
  local sig
  sig="$(identity_field "$tmp/context.json" lift_action.signature)"
  printf 'code-generation signature: %s\n' "$sig"
  if [[ -f "$LIFT_SIG_FILE" ]]; then
    printf 'recorded: %s (%s)\n' "$(head -n 1 "$LIFT_SIG_FILE")" "$LIFT_SIG_FILE"
  else
    printf 'recorded: none (%s)\n' "$LIFT_SIG_FILE"
  fi
  identity_check_provenance_status "$tmp/context.json" || true
  identity_tool check-reuse --context "$tmp/context.json" --pointer "$WORK/obj/state.json" \
    --build-identity "$WORK/build-identity.json" \
    --recovered "$([[ -f "$WORK/obj/.publish-pending" ]] && echo 1 || echo 0)" \
    --lift-flags "$LIFT_SIG_FILE" --boot-flags "$OBJ_BOOT/boot.flags" \
    --lift-obj-root "$OBJ_LIFT" --boot-obj-dir "$OBJ_BOOT" --script "$HERE/build_native_boot.sh" \
    >"$tmp/reuse.tsv"
  identity_parse_reuse_tsv "$tmp/reuse.tsv"
  local m stale=0
  for m in "${MODULES[@]}"; do
    if [[ "${DEC_MODULE_FRESH[$m]:-0}" != 1 ]]; then
      stale=1
      printf 'module %s: stale (%s)\n' "$m" "${DEC_MODULE_REASON[$m]:-unknown}"
    fi
  done
  if [[ "${DEC_LIFT_ALLOWED[0]:-0}" != 1 ]]; then
    [[ -n "${DEC_LIFT_REASON[0]:-}" ]] && printf 'lift: %s\n' "${DEC_LIFT_REASON[0]}"
    echo "verdict: stale (stage 2 recompiles the lift objects that the current identity does not describe)"
    exit 1
  fi
  if ! identity_provenance_verified "$tmp/context.json"; then
    echo "verdict: isolated-unverified (generated sources are preserved for recovery but not authenticated; re-derive with proof or supply a complete provenance record)"
    exit 1
  fi
  if [[ "$stale" == 1 ]]; then
    echo "verdict: stale (stage 2 recompiles the lift objects that the current identity does not describe)"
    exit 1
  fi
  echo "verdict: fresh (generated-source provenance verified)"
  exit 0
}

case "${1:-}" in
  --check-runtime-inputs) check_runtime_inputs ;;
  --check-boot-inputs) check_boot_inputs ;;
  --check-codegen-signature) check_codegen_signature ;;
  "") ;;
  *)
    echo "usage: $(basename "$0") [--check-runtime-inputs|--check-boot-inputs|--check-codegen-signature]" >&2
    exit 2
    ;;
esac

[[ -n "${XC2_INSTALL:-}" ]] || {
  echo "XC2_INSTALL is not set; point it at the XB2 install root (it is never guessed)" >&2
  exit 2
}
boot_paths
EXEFS="${XC2_EXEFS:-}"
[[ -n "$EXEFS" ]] || {
  echo "XC2_EXEFS is not set; the launcher resolves the ExeFS input (build/exefs-patched while a code patch is active, otherwise <install>/exefs)" >&2
  exit 2
}
[[ -d "$EXEFS" ]] || {
  echo "the ExeFS input $EXEFS is not a directory" >&2
  exit 2
}
for m in "${MODULES[@]}"; do
  [[ -f "$EXEFS/$m" ]] || {
    echo "the ExeFS input is missing $m: $EXEFS/$m" >&2
    exit 2
  }
done

PY="$(identity_resolve_python "${XC2_PYTHON:-}" "$GAME")" || exit 2
export NXRT_BUILD_PYTHON="$PY"
mkdir -p "$WORK" "$WORK/obj"
identity_build_lock "$WORK" || exit 2
STAGE="$(mktemp -d "$WORK/obj/.stage.XXXXXX")"
cleanup_stage() { rm -rf "$STAGE"; }
trap cleanup_stage EXIT
STAGE_INSTALL="$STAGE/install"
identity_prepare_stage "$STAGE"
STAGE_OBJ_BOOT="$STAGE_INSTALL/work/native/obj/boot"
STAGE_OBJ_LIFT="$STAGE_INSTALL/work/native/obj/lift"
STAGE_BUILD_LIFT="$STAGE_INSTALL/build/native/lift"
STAGE_OBJ="$STAGE_INSTALL/xc2_boot"
STAGE_MAP_FILE="$STAGE_INSTALL/build/native/xc2_boot.map"
JOURNAL="$WORK/obj/.publish-pending"
POINTER="$WORK/obj/state.json"
RECOVERED=0
[[ -f "$JOURNAL" ]] && RECOVERED=1

mkdir -p "$BUILD" "$BUILD/lift" "$OBJ_BOOT" "$OBJ_LIFT" "$LOG"
exec > >(tee -a "$LOG/build.log") 2>&1
echo "== native XC2 boot build $(date -Is)"
echo "-- ExeFS input: $EXEFS"

IFS=$'\t' read -r LIFT_JOBS_VALUE LIFT_JOBS_REASON < <(nxrt_resolve_jobs lift LIFT_JOBS XC2_AGENT_JOBS NXRT_LIFT_JOBS)
IFS=$'\t' read -r BUILD_JOBS_VALUE BUILD_JOBS_REASON < <(nxrt_resolve_jobs runtime CMAKE_BUILD_PARALLEL_LEVEL NXRT_BUILD_JOBS XC2_AGENT_JOBS)
export NXRT_EFFECTIVE_BUILD_JOBS="$BUILD_JOBS_VALUE"
echo "-- jobs: compile=$LIFT_JOBS_VALUE ($LIFT_JOBS_REASON); runtime=$BUILD_JOBS_VALUE ($BUILD_JOBS_REASON)"

prepare_runtime_build || exit 2

# The unchanged boot opens ExeFS members with the literal Windows path "exefs\\<module>". A
# POSIX directory cannot contain a backslash, so create one symlink per module with that literal
# name under work/native and pass --exefs exefs from there. These are new links in work/, never
# writes to the ExeFS input.
mkdir -p "$EXEFS_LINKS"
for m in "${MODULES[@]}"; do
  link="$EXEFS_LINKS/exefs\\$m"
  ln -sfn "$EXEFS/$m" "$link"
done

setup_toolchain
need() { [[ -e "$1" ]] || { echo "missing: $1" >&2; exit 1; }; }

# ---- maintained upstream patch: runtime UI language -------------------------------------------
NAV_PATCH="$HERE/patches/xc2_nav_overlay-ui-language.diff"
need "$NAV_PATCH"
need "$UP/xc2_nav_overlay.cpp"
mkdir -p "$WORK/src"
echo "-- upstream patch: xc2_nav_overlay UI language"
"$PY" "$HERE/apply_upstream_patch.py" --source "$UP/xc2_nav_overlay.cpp" --patch "$NAV_PATCH" --output "$NAV_SRC"

# ---- pre-context and reuse decisions ----------------------------------------------------------
fill_common_identity_args
fill_module_archive_args "$BUILD/lift"
CTX_PRE="$STAGE/context-pre.json"
PRE_ARGS=("${ID_COMMON_ARGS[@]}" --out "$CTX_PRE" --boot-obj-dir "$OBJ_BOOT" --lift-obj-root "$OBJ_LIFT"
  --lifter-invoked false --lifter-regenerated false)
identity_tool "${PRE_ARGS[@]}" >/dev/null
if ! identity_check_provenance_status "$CTX_PRE"; then
  echo "-- provenance: refusing screenable boot publication: generated sources are isolated-unverified; supply a complete provenance record or re-derive with proof" >&2
  exit 2
fi
DECISIONS="$STAGE/reuse.tsv"
identity_tool check-reuse --context "$CTX_PRE" --pointer "$POINTER" \
  --build-identity "$WORK/build-identity.json" --recovered "$RECOVERED" \
  --lift-flags "$LIFT_SIG_FILE" --boot-flags "$OBJ_BOOT/boot.flags" \
  --lift-obj-root "$OBJ_LIFT" --boot-obj-dir "$OBJ_BOOT" --script "$HERE/build_native_boot.sh" \
  >"$DECISIONS"
identity_parse_reuse_tsv "$DECISIONS"
if [[ "$RECOVERED" == 1 ]]; then
  echo "-- recovery: interrupted publication detected; existing markers are not reused"
fi
BOOT_SIG="$(identity_field "$CTX_PRE" compile_actions.boot_scoped.signature)"
LIFT_SIG="$(identity_field "$CTX_PRE" lift_action_base.signature)"

# ---- stage 1: boot + adapter objects ----------------------------------------------------------
BOOT_OBJS=()
BOOT_COMPILED=()
BOOT_TASKS=()
mkdir -p "$STAGE/boot-tasks"
while IFS= read -r src; do
  need "$src"
  name="$(boot_object_name "$src")"
  obj="$STAGE_OBJ_BOOT/$name.o"
  dep="$obj.d"
  if [[ "${DEC_BOOT_FRESH[$name]:-0}" == 1 ]]; then
    cp -p "$OBJ_BOOT/$name.o" "$obj"
    cp -p "$OBJ_BOOT/$name.o.d" "$dep"
    cp -p "$OBJ_BOOT/$name.o.identity.json" "$STAGE_OBJ_BOOT/$name.o.identity.json"
  else
    echo "-- boot: $name (${DEC_BOOT_REASON[$name]:-stale})"
    mapfile -t extra < <(boot_source_extras "$src")
    task="$STAGE/boot-tasks/$name.sh"
    nxrt_write_task_script "$task" "$CXX" "${FLAGS[@]}" "${DEFS[@]}" "${INCS[@]}" \
      "${extra[@]}" -MMD -MP -MF "$dep" -c "$src" -o "$obj"
    BOOT_TASKS+=("$task")
    BOOT_COMPILED+=("$name")
  fi
  BOOT_OBJS+=("$obj")
done < <(boot_sources)
if ((${#BOOT_TASKS[@]} > 0)); then
  if ! nxrt_run_task_scripts "$LIFT_JOBS_VALUE" "${BOOT_TASKS[@]}"; then
    echo "ERROR: compiling boot objects failed; no link was attempted" >&2
    exit 2
  fi
fi
printf '%s\n' "$BOOT_SIG" >"$STAGE_OBJ_BOOT/boot.flags"

# ---- stage 2: lifted objects (recompile of the portable C++ only) -----------------------------
LIFT_ARCHIVES=()
mkdir -p "$STAGE/lift-tasks"
for m in "${MODULES[@]}"; do
  dir="$GAME/build/lift/$m"
  need "$dir"
  out="$STAGE_OBJ_LIFT/$m"
  archive="$STAGE_BUILD_LIFT/libxc2_$m.a"
  mkdir -p "$out"
  lift_tasks=()
  compiled=0
  reused=0
  mapfile -t sources < <(find "$dir" -maxdepth 1 -name '*.cpp' -print | LC_ALL=C sort)
  for src in "${sources[@]}"; do
    base="$(basename "${src%.cpp}")"
    obj_name="$base.o"
    obj="$out/$obj_name"
    dep="$out/$base.o.d"
    marker="$out/$obj_name.identity.json"
    key="$m/$obj_name"
    if [[ "${DEC_LIFT_OBJECT_FRESH[$key]:-0}" == 1 ]]; then
      cp -p "$OBJ_LIFT/$m/$obj_name" "$obj"
      cp -p "$OBJ_LIFT/$m/$base.o.d" "$dep"
      cp -p "$OBJ_LIFT/$m/$obj_name.identity.json" "$marker"
      reused=$((reused + 1))
    else
      echo "-- lift compile: $m/$obj_name (${DEC_LIFT_OBJECT_REASON[$key]:-stale})"
      task="$STAGE/lift-tasks/$m-$base.sh"
      nxrt_write_task_script "$task" "$CXX" "${FLAGS[@]}" -I"$RT/recomp/include" -I"$dir" \
        -MMD -MP -MF "$dep" -c "$src" -o "$obj"
      lift_tasks+=("$task")
      compiled=$((compiled + 1))
    fi
  done
  if [[ "${DEC_MODULE_FRESH[$m]:-0}" == 1 ]]; then
    echo "-- lift: $m (reuse ${DEC_MODULE_REASON[$m]:-unchanged})"
  else
    echo "-- lift: $m (${DEC_MODULE_REASON[$m]:-stale}; objects compiled=$compiled reused=$reused)"
  fi
  if ((${#lift_tasks[@]} > 0)); then
    if ! nxrt_run_task_scripts "$LIFT_JOBS_VALUE" "${lift_tasks[@]}"; then
      echo "ERROR: compiling lifted $m failed; no link was attempted" >&2
      exit 2
    fi
  fi
  if [[ "${DEC_MODULE_FRESH[$m]:-0}" == 1 && "${DEC_MODULE_ARCHIVE_FRESH[$m]:-0}" == 1 ]]; then
    cp -p "$BUILD/lift/libxc2_$m.a" "$archive"
  else
    mapfile -t objs < <(find "$out" -maxdepth 1 -name '*.o' -print | LC_ALL=C sort)
    ((${#objs[@]} > 0)) || { echo "ERROR: no lifted objects for $m" >&2; exit 2; }
    rm -f "$archive"
    ar rcs "$archive" "${objs[@]}"
  fi
  LIFT_ARCHIVES+=("$archive")
done
printf '%s\n' "$LIFT_SIG" >"$STAGE_INSTALL/work/native/obj/lift.flags"

# ---- stage 3: link ---------------------------------------------------------------------------
RUNTIME_ARCHIVES=(
  "$RUNTIME_BUILD/libnxrt_gfx.a" "$RUNTIME_BUILD/libnxrt.a"
  "$RUNTIME_BUILD/libnxrt_imgui.a" "$RUNTIME_BUILD/libnxrt_volk.a"
  "$RUNTIME_BUILD/libnxrt_tiling.a" "$RUNTIME_BUILD/libnxrt_astc2bc7.a"
  "$RUNTIME_BUILD/libnxrt_zstd.a" "$RUNTIME_BUILD/_deps/sdl3-build/libSDL3.a"
)
for a in "${RUNTIME_ARCHIVES[@]}"; do need "$a"; done

LOCK_FILE="$RUNTIME_BUILD/.nxrt-link.lock"
if ! exec 9>>"$LOCK_FILE"; then
  echo "cannot create the runtime link lock $LOCK_FILE (the archive directory must be writable)" >&2
  exit 2
fi
if ! flock -w "${NXRT_LINK_LOCK_WAIT:-1800}" 9; then
  echo "timed out waiting for the runtime link lock $LOCK_FILE (another Setup is linking)" >&2
  exit 2
fi

runtime_inputs_verdict
if [[ -n "$RUNTIME_INPUT_STALE" ]]; then
  echo "-- runtime archives are stale ($RUNTIME_INPUT_STALE_REASON)"
  printf '%s\n' "$RUNTIME_INPUT_STALE" | sed 's/^/   /'
  if [[ ! -f "$RUNTIME_BUILD/CMakeCache.txt" ]] || ! command -v cmake >/dev/null 2>&1; then
    echo "ERROR: $RUNTIME_BUILD has stale runtime archives and no configured CMake tree to rebuild them; rebuild nxrt_gfx before Setup" >&2
    exit 2
  fi
  cmake --build "$RUNTIME_BUILD" --target nxrt_gfx nxrt -- -j "$BUILD_JOBS_VALUE"
  still_stale="$(runtime_input_stale)"
  if [[ -n "$still_stale" ]]; then
    echo "ERROR: the runtime rebuild did not refresh the archives (a compiler input is still newer than its object, or an object is still newer than its archive)" >&2
    printf '%s\n' "$still_stale" | sed 's/^/   /' >&2
    echo "ERROR: refusing to link stale libraries" >&2
    exit 2
  fi
  if ! printf '%s\n' "$RUNTIME_INPUT_FP" >"$INPUT_FP_FILE"; then
    echo "ERROR: cannot record the runtime input set in $INPUT_FP_FILE (the archive directory must be writable)" >&2
    exit 2
  fi
  echo "-- runtime input set verified and recorded: $RUNTIME_INPUT_FP"
fi

NGX_ARCHIVES=()
if grep -q "NXRT_HAVE_NGX_LINUX=1" "$RUNTIME_BUILD/build.ninja" 2>/dev/null; then
  NGX_SDK="$(ngx_sdk_dir)"
  if ! ngx_sdk_present "$NGX_SDK"; then
    echo "ERROR: the runtime archives were built with NVIDIA NGX, but the SDK is missing in '$NGX_SDK'" >&2
    exit 2
  fi
  NGX_ARCHIVES=("$NGX_SDK/lib/libnvsdk_ngx.a")
  export NXRT_NGX_SDK_DIR="$NGX_SDK"
fi
LINK_ARCHIVES=("${RUNTIME_ARCHIVES[@]}" "${NGX_ARCHIVES[@]}")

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
"$CXX" -o "$STAGE_OBJ" -no-pie -rdynamic -pthread \
  -Wl,-Map="$STAGE_MAP_FILE" \
  "${NXRT_HOST_MEDIA_LDFLAGS[@]}" \
  "${BOOT_OBJS[@]}" \
  -Wl,--start-group "${LIFT_ARCHIVES[@]}" -Wl,--end-group \
  "${LINK_ARCHIVES[@]}" \
  -lm -ldl -lopus -lvpx -lvorbis -ldav1d
verify_archives_unchanged "between the freshness check and the link"

# ---- stage 4: separate native install manifest (written in the staged install view) ----------
echo "-- manifest"
mkdir -p "$STAGE_INSTALL/build/native"
ln -sfn "$GAME/app" "$STAGE_INSTALL/app"
ln -sfn "$GAME/build/lift" "$STAGE_INSTALL/build/lift"
ln -sfn "$GAME/build/install-manifest.json" "$STAGE_INSTALL/build/install-manifest.json"
"$PY" "$HERE/write_native_manifest.py" --install "$STAGE_INSTALL" --exefs "$EXEFS" --runtime-native "$RT" --upstream "$RT/vendor/xc2" --runtime-build "$RUNTIME_BUILD" --compiler "$CXX" --nav-patch "$NAV_PATCH"
verify_archives_unchanged "between the link and the manifest write"

# ---- final identity context and markers -------------------------------------------------------
fill_common_identity_args
fill_module_archive_args "$STAGE_BUILD_LIFT"
CTX_FINAL="$STAGE/context-final.json"
FINAL_ARGS=("${ID_COMMON_ARGS[@]}" --out "$CTX_FINAL" --boot-obj-dir "$STAGE_OBJ_BOOT" --lift-obj-root "$STAGE_OBJ_LIFT")
for a in "${LINK_ARCHIVES[@]}"; do FINAL_ARGS+=("--runtime-archive" "$a"); done
for m in "${MODULES[@]}"; do FINAL_ARGS+=("--lift-archive" "$STAGE_BUILD_LIFT/libxc2_$m.a"); done
FINAL_ARGS+=(--link-arg=-no-pie --link-arg=-rdynamic --link-arg=-pthread
  "--link-arg=-Wl,-Map=$STAGE_MAP_FILE" "--link-arg=-Wl,--start-group" "--link-arg=-Wl,--end-group"
  --link-arg=-lm --link-arg=-ldl --link-arg=-lopus --link-arg=-lvpx --link-arg=-lvorbis --link-arg=-ldav1d)
FINAL_ARGS+=("--stage-map=$STAGE_INSTALL=$GAME")
FINAL_ARGS+=(--lifter-invoked false --lifter-regenerated false)
LIFT_BEFORE="$(identity_tool root-inventory --dir "$GAME/build/lift" --rt "$RT" --install "$GAME" --runtime-build "$RUNTIME_BUILD" --query digest 2>/dev/null || true)"
FINAL_ARGS+=("--lifter-before=$LIFT_BEFORE" "--lifter-after=$LIFT_BEFORE")
identity_tool "${FINAL_ARGS[@]}" >/dev/null
for name in "${BOOT_COMPILED[@]}"; do
  identity_tool write-boot-marker --context "$CTX_FINAL" --name "$name" --obj-dir "$STAGE_OBJ_BOOT" \
    --out "$STAGE_OBJ_BOOT/$name.o.identity.json"
done
for m in "${MODULES[@]}"; do
  for obj_file in "$STAGE_OBJ_LIFT/$m"/*.o; do
    [[ -e "$obj_file" ]] || continue
    obj_name="$(basename "$obj_file")"
    identity_tool write-lift-object-marker --context "$CTX_FINAL" --module "$m" --name "$obj_name" \
      --obj-dir "$STAGE_OBJ_LIFT/$m" --out "$STAGE_OBJ_LIFT/$m/$obj_name.identity.json"
  done
done
for m in "${MODULES[@]}"; do
  identity_tool write-module-marker --context "$CTX_FINAL" --module "$m" --obj-dir "$STAGE_OBJ_LIFT/$m" \
    --archive "$STAGE_BUILD_LIFT/libxc2_$m.a" --out "$STAGE_OBJ_LIFT/$m/.generated-source"
done
"$PY" -B "$RT/targets/shared/write_build_identity.py" --context "$CTX_FINAL" \
  --out "$STAGE_INSTALL/work/native/build-identity.json" \
  --state-out "$STAGE_INSTALL/work/native/obj/state.json" \
  --exe "$STAGE_OBJ" --boot-obj-dir "$STAGE_OBJ_BOOT" --lift-obj-root "$STAGE_OBJ_LIFT" \
  --manifest "$STAGE_INSTALL/build/native/install-manifest.json" --manifest-kind xc2
verify_archives_unchanged "between the link and the build-identity write"

# ---- publish the verified generation -----------------------------------------------------------
identity_publish_generation "$JOURNAL" "$POINTER" "$STAGE_INSTALL/work/native/obj/state.json" \
  --file "$STAGE_OBJ=$GAME/xc2_boot" \
  --file "$STAGE_MAP_FILE=$BUILD/xc2_boot.map" \
  --file "$STAGE_INSTALL/build/native/install-manifest.json=$BUILD/install-manifest.json" \
  --file "$STAGE_INSTALL/work/native/build-identity.json=$WORK/build-identity.json" \
  --file "$STAGE_INSTALL/work/native/obj/lift.flags=$LIFT_SIG_FILE" \
  --dir "$STAGE_OBJ_BOOT=$OBJ_BOOT" \
  --dir "$STAGE_OBJ_LIFT=$OBJ_LIFT" \
  --dir "$STAGE_BUILD_LIFT=$BUILD/lift"

echo "-- done"
file "$STAGE_OBJ"
