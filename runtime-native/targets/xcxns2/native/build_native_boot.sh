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
#        XCX_INSTALL=<install> build_native_boot.sh --check-boot-inputs
#        XCX_INSTALL=<install> XCX_EXEFS=<tree> build_native_boot.sh --check-codegen-signature
set -euo pipefail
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
PARALLEL_LIB="$RT/targets/shared/parallel_jobs.sh"
[[ -f "$PARALLEL_LIB" ]] || { echo "missing $PARALLEL_LIB" >&2; exit 2; }
# shellcheck source=../../shared/parallel_jobs.sh
source "$PARALLEL_LIB"
RUNTIME_BUILD="$(runtime_build_dir)" || exit 2
INPUT_FP_FILE="$RUNTIME_BUILD/.nxrt-inputs.fingerprint"

FRESHNESS_LIB="$RT/targets/shared/runtime_freshness.sh"
[[ -f "$FRESHNESS_LIB" ]] || { echo "missing shared runtime freshness contract: $FRESHNESS_LIB" >&2; exit 2; }
# shellcheck source=../../shared/runtime_freshness.sh
source "$FRESHNESS_LIB"

CODEGEN_SIG_LIB="$RT/targets/shared/codegen_signature.sh"
[[ -f "$CODEGEN_SIG_LIB" ]] || { echo "missing $CODEGEN_SIG_LIB" >&2; exit 2; }
# shellcheck source=../../shared/codegen_signature.sh
source "$CODEGEN_SIG_LIB"

BUILD="$GAME/build/native"
WORK="$GAME/work/native"
OBJ_BOOT="$WORK/obj/boot"
OBJ_LIFT="$WORK/obj/lift"
LIFT="$GAME/build/lift"
APP="$GAME/app"
LOG="$WORK/logs"
LIFT_SIG_FILE="$WORK/obj/lift.flags"
PROV_PATH="${NXRT_LIFT_PROVENANCE:-$LOG/lift-provenance.json}"
MODULES=(rtld main subsdk0 sdk)

codegen_flags() {
  printf '%s\n' -std=c++20 -O1 -w -fno-exceptions -fno-rtti -fno-stack-protector \
    -fno-strict-aliasing -ffp-contract=off -fno-math-errno -mcx16 -fno-pie
}

codegen_identity_files() {
  printf '%s\n' "$HERE/lift_native.py" "$HERE/patch_nxrecomp.py" "$HERE/games/xcxns2/config.py" "$HERE/patches/nxrecomp-bounded-discovery.diff" "$HERE"/sites/sites-*.txt
}

codegen_prepare_env() {
  export CODEGEN_CXX="${CXX:-clang++}"
  export CODEGEN_EXTRA_FILES="$(codegen_identity_files)"
  export CODEGEN_LIFTER_RECORD="$WORK/logs/lift-records.json"
  export CODEGEN_LIFTER_KIND=records
  export CODEGEN_PROFILE_IDENTITY="${CODEGEN_PROFILE_IDENTITY:-none}"
  export CODEGEN_TITLE=xcxns2
  export CODEGEN_INSTALL="$GAME"
  export CODEGEN_RUNTIME_BUILD="$RUNTIME_BUILD"
}

resolve_boot_sources() {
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
  ADAPTER_SRCS=()
  if [[ -d "$RT/games/xcxns2" ]]; then
    mapfile -t ADAPTER_SRCS < <(find "$RT/games/xcxns2" -maxdepth 1 -name '*.cpp' -print 2>/dev/null | sort)
  fi
  BOOT_SRCS=()
  local src seen duplicate
  for src in "${ADAPTER_SRCS[@]}" "$BOOT_BODY" "$UP/src/x2_opus301.cpp" "$UP/src/x2_audio301.cpp"; do
    [[ -n "$src" ]] || continue
    duplicate=0
    for seen in "${BOOT_SRCS[@]}"; do
      [[ "$seen" == "$src" ]] && duplicate=1 && break
    done
    [[ "$duplicate" == 1 ]] || BOOT_SRCS+=("$src")
  done
  [[ ${#BOOT_SRCS[@]} -gt 0 ]] || { echo "no boot sources resolved" >&2; exit 2; }
}

setup_toolchain() {
  INCS=(-I"$HERE" -I"$RT/include" -I"$RT/recomp/include" -I"$UP/src" -I"$RT/games" -I"$RT/games/xcxns2"
        -I"$RT/src/gfx/play" -I"$RT/src/gfx/nvn/third_party" -I"$RT/src/gfx" -I"$RT/src/gfx/nvn"
        -I"$RT/third_party/gfx-tools/tiling/include" -I"$RT/third_party/gfx-tools/textures/include"
        -I"$RUNTIME_BUILD/_deps/sdl3-build/include-revision" -I"$RUNTIME_BUILD/_deps/sdl3-src/include"
        -isystem /usr/include/opus -isystem "$RUNTIME_BUILD/_deps/volk-src"
        -isystem "$RUNTIME_BUILD/_deps/vulkan_headers-src/include" -isystem "$RUNTIME_BUILD/_deps/vma-src/include"
        -isystem "$RUNTIME_BUILD/_deps/imgui-src" -isystem "$RUNTIME_BUILD/_deps/imgui-src/backends"
        -isystem "$RUNTIME_BUILD/_deps/zstd-src/lib"
        "${NXRT_HOST_MEDIA_INCLUDES[@]}")
  DEFS=(-DIMGUI_IMPL_VULKAN_USE_VOLK -DNOMINMAX -DVK_NO_PROTOTYPES -DVMA_DYNAMIC_VULKAN_FUNCTIONS=1
        -DVMA_STATIC_VULKAN_FUNCTIONS=0 -DWIN32_LEAN_AND_MEAN -D_CRT_SECURE_NO_WARNINGS -D_WIN32_WINNT=0x0A00
        -DNXRT_XCX_HAVE_ZSTD=1
        '-DXCX_BUILD_STAMP="native-xcx"')
  mapfile -t FLAGS < <(codegen_flags)
  CXX="${CXX:-clang++}"
  resolve_boot_sources
  codegen_prepare_env
}

fill_common_identity_args() {
  ID_COMMON_ARGS=(context --title xcxns2 --rt "$RT" --install "$GAME" --runtime-build "$RUNTIME_BUILD"
    --compiler "$CXX")
  local item src
  for item in "${FLAGS[@]}"; do ID_COMMON_ARGS+=("--flag=$item"); done
  for item in "${DEFS[@]}"; do ID_COMMON_ARGS+=("--define=$item"); done
  for item in "${INCS[@]}"; do ID_COMMON_ARGS+=("--include=$item"); done
  ID_COMMON_ARGS+=("--lift-include=-I$RT/recomp/include")
  while IFS= read -r item; do
    [[ -n "$item" ]] && ID_COMMON_ARGS+=("--extra-file=$item")
  done <<<"${CODEGEN_EXTRA_FILES:-}"
  ID_COMMON_ARGS+=(--lifter-record "$WORK/logs/lift-records.json" --lifter-kind records)
  ID_COMMON_ARGS+=("--profile=${CODEGEN_PROFILE_IDENTITY:-none}")
  ID_COMMON_ARGS+=("--generated-root=$LIFT" "--provenance=$PROV_PATH")
  for item in "${MODULES[@]}"; do ID_COMMON_ARGS+=(--module "$item"); done
  for src in "${BOOT_SRCS[@]}"; do ID_COMMON_ARGS+=(--boot-source "$src"); done
}

fill_module_archive_args() {
  local archive_dir="$1" m
  for m in "${MODULES[@]}"; do
    ID_COMMON_ARGS+=(--module-archive "$m=$archive_dir/libxcx_$m.a")
  done
}

check_boot_inputs() {
  boot_paths_diag() {
    GAME="$XCX_INSTALL"
    BUILD="$GAME/build/native"
    WORK="$GAME/work/native"
    OBJ_BOOT="$WORK/obj/boot"
    OBJ_LIFT="$WORK/obj/lift"
    LIFT_SIG_FILE="$WORK/obj/lift.flags"
    LOG="$WORK/logs"
    LIFT="$GAME/build/lift"
    APP="$GAME/app"
    PROV_PATH="${NXRT_LIFT_PROVENANCE:-$LOG/lift-provenance.json}"
  }
  [[ -n "${XCX_INSTALL:-}" ]] || { echo "XCX_INSTALL is not set; point it at the XBX install root" >&2; exit 2; }
  boot_paths_diag
  PY="$(identity_resolve_python "${XCX_PYTHON:-}" "$GAME")" || exit 2
  export NXRT_BUILD_PYTHON="$PY"
  setup_toolchain
  local tmp
  tmp="$(mktemp -d "${TMPDIR:-/tmp}/xcx-boot-check.XXXXXX")"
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
  local src name stale=0 n=0 reason
  local -a details=()
  for src in "${BOOT_SRCS[@]}"; do
    n=$((n + 1))
    name="$(basename "${src%.cpp}")"
    if [[ "${DEC_BOOT_FRESH[$name]:-0}" == 1 ]]; then reason=""; else reason="${DEC_BOOT_REASON[$name]:-stale}"; fi
    if [[ -n "$reason" ]]; then stale=$((stale + 1)); details+=("$name.o: $reason"); fi
  done
  printf 'boot inputs: %d objects (%s)\n' "$n" "$OBJ_BOOT"
  if ((stale > 0)); then
    printf 'stale: %d of %d boot objects need a rebuild\n' "$stale" "$n"
    printf '%s\n' "${details[@]}" | sed 's/^/   /'
    echo "verdict: stale (a rebuild is required)"
    exit 1
  fi
  echo "verdict: fresh (every object matches its compile action, dependency contents and the generation pointer)"
  exit 0
}

check_codegen_signature() {
  boot_paths_diag() {
    GAME="$XCX_INSTALL"
    BUILD="$GAME/build/native"
    WORK="$GAME/work/native"
    OBJ_BOOT="$WORK/obj/boot"
    OBJ_LIFT="$WORK/obj/lift"
    LIFT_SIG_FILE="$WORK/obj/lift.flags"
    LOG="$WORK/logs"
    LIFT="$GAME/build/lift"
    APP="$GAME/app"
    PROV_PATH="${NXRT_LIFT_PROVENANCE:-$LOG/lift-provenance.json}"
  }
  [[ -n "${XCX_INSTALL:-}" ]] || { echo "XCX_INSTALL is not set; point it at the XBX install root" >&2; exit 2; }
  boot_paths_diag
  PY="$(identity_resolve_python "${XCX_PYTHON:-}" "$GAME")" || exit 2
  export NXRT_BUILD_PYTHON="$PY"
  setup_toolchain
  local tmp
  tmp="$(mktemp -d "${TMPDIR:-/tmp}/xcx-codegen-check.XXXXXX")"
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
    if [[ "${DEC_MODULE_FRESH[$m]:-0}" != 1 ]]; then stale=1; printf 'module %s: stale (%s)\n' "$m" "${DEC_MODULE_REASON[$m]:-unknown}"; fi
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
  --check-boot-inputs) check_boot_inputs ;;
  --check-codegen-signature) check_codegen_signature ;;
  "") ;;
  *) echo "usage: $(basename "$0") [--check-boot-inputs|--check-codegen-signature]" >&2; exit 2 ;;
esac

[[ -d "$RT/games/xcxns2" ]] || { echo "missing game adapter directory: $RT/games/xcxns2" >&2; exit 2; }
for shim in "$UP/src/x2_opus301.cpp" "$UP/src/x2_audio301.cpp"; do
  [[ -f "$shim" ]] || { echo "missing upstream audio shim: $shim (set XCX_UPSTREAM)" >&2; exit 2; }
done
PY="$(identity_resolve_python "${XCX_PYTHON:-}" "$GAME")" || exit 2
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
STAGE_OBJ="$STAGE_INSTALL/xcx_boot"
STAGE_MAP_FILE="$STAGE_INSTALL/build/native/xcx_boot.map"
JOURNAL="$WORK/obj/.publish-pending"
POINTER="$WORK/obj/state.json"
RECOVERED=0
[[ -f "$JOURNAL" ]] && RECOVERED=1

mkdir -p "$BUILD" "$BUILD/lift" "$OBJ_BOOT" "$OBJ_LIFT" "$LOG"
exec > >(tee -a "$LOG/build.log") 2>&1
echo "== native Xenoblade X boot build $(date -Is)"
echo "   install: $GAME"
echo "   upstream: $UP"

IFS=$'\t' read -r LIFT_JOBS_VALUE LIFT_JOBS_REASON < <(nxrt_resolve_jobs lift LIFT_JOBS XC2_AGENT_JOBS NXRT_LIFT_JOBS)
IFS=$'\t' read -r BUILD_JOBS_VALUE BUILD_JOBS_REASON < <(nxrt_resolve_jobs runtime CMAKE_BUILD_PARALLEL_LEVEL NXRT_BUILD_JOBS XC2_AGENT_JOBS)
export NXRT_EFFECTIVE_BUILD_JOBS="$BUILD_JOBS_VALUE"
echo "-- jobs: compile=$LIFT_JOBS_VALUE ($LIFT_JOBS_REASON); runtime=$BUILD_JOBS_VALUE ($BUILD_JOBS_REASON)"

prepare_runtime_build || exit 2
setup_toolchain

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

PATCH_PKG=""
for candidate in "$APP/tools/python/Lib/site-packages/nxrecomp" \
                 "$APP/third_party/nxrecomp/recomp/nxrecomp"; do
  if [[ -f "$candidate/program.py" ]]; then PATCH_PKG="$candidate"; break; fi
done
[[ -n "$PATCH_PKG" ]] || { echo "missing installed nxrecomp package under $APP" >&2; exit 2; }
echo "-- lifter: nxrecomp/program.py (bounded discovery correction)"
"$PY" "$HERE/patch_nxrecomp.py" --apply --package "$PATCH_PKG"
"$PY" "$HERE/patch_nxrecomp.py" --check --package "$PATCH_PKG"

LIFT_ROOTS_ARGS=(--dir "$LIFT" --rt "$RT" --install "$GAME" --runtime-build "$RUNTIME_BUILD")
LIFT_BEFORE_JSON="$STAGE/lift-before.json"
LIFT_AFTER_JSON="$STAGE/lift-after.json"
LIFT_FORCED=false
LIFTER_REGENERATED=false
run_lift_phase() {
  local mode="${1:-}"
  identity_tool root-inventory "${LIFT_ROOTS_ARGS[@]}" --query json >"$LIFT_BEFORE_JSON"
  echo "-- lift modules (jobs $LIFT_JOBS_VALUE)"
  if [[ "$mode" == force ]]; then
    "$PY" "$HERE/lift_native.py" --install "$GAME" --jobs "$LIFT_JOBS_VALUE" --force
  else
    "$PY" "$HERE/lift_native.py" --install "$GAME" --jobs "$LIFT_JOBS_VALUE"
  fi
  identity_tool root-inventory "${LIFT_ROOTS_ARGS[@]}" --query json >"$LIFT_AFTER_JSON"
  LIFT_BEFORE="$(identity_field "$LIFT_BEFORE_JSON" digest)"
  LIFT_AFTER="$(identity_field "$LIFT_AFTER_JSON" digest)"
  REPRODUCED_MODULES=()
  while IFS= read -r line; do [[ -n "$line" ]] && REPRODUCED_MODULES+=("$line"); done < <(identity_tool changed-modules --before "$LIFT_BEFORE_JSON" --after "$LIFT_AFTER_JSON" $(for m in "${MODULES[@]}"; do printf -- '--module=%s\n' "$m"; done))
  if [[ "$mode" == force ]]; then
    LIFTER_REGENERATED=true
    REPRODUCED_MODULES=("${MODULES[@]}")
  elif [[ -n "$LIFT_BEFORE" && "$LIFT_BEFORE" == "$LIFT_AFTER" ]]; then
    LIFTER_REGENERATED=false
  else
    LIFTER_REGENERATED=true
  fi
}
LIFT_BEFORE=""
LIFT_AFTER=""
REPRODUCED_MODULES=()
run_lift_phase

build_ctx_pre() {
  fill_common_identity_args
  fill_module_archive_args "$BUILD/lift"
  CTX_PRE="$STAGE/context-pre.json"
  PRE_ARGS=("${ID_COMMON_ARGS[@]}" --out "$CTX_PRE" --boot-obj-dir "$OBJ_BOOT" --lift-obj-root "$OBJ_LIFT"
    --lifter-invoked true "--lifter-regenerated=$LIFTER_REGENERATED" "--lifter-forced=$LIFT_FORCED"
    "--lifter-before=$LIFT_BEFORE" "--lifter-after=$LIFT_AFTER")
  for _m in "${REPRODUCED_MODULES[@]:-}"; do [[ -n "$_m" ]] && PRE_ARGS+=(--reproduced-module "$_m"); done
  identity_tool "${PRE_ARGS[@]}" >/dev/null
}
recover_lift_provenance() {
  local backup="$WORK/recovery/lift-before-provenance-recovery"
  rm -rf "$backup"
  mkdir -p "$backup"
  if [[ -d "$LIFT" ]]; then
    mv "$LIFT" "$backup/lift"
  fi
  if ! run_lift_phase force; then
    rm -rf "$LIFT"
    if [[ -d "$backup/lift" ]]; then mv "$backup/lift" "$LIFT"; fi
    return 1
  fi
  return 0
}
LIFT_FORCED=false
build_ctx_pre
if ! identity_check_provenance_status "$CTX_PRE"; then
  echo "-- provenance: recovering isolated or incomplete generated sources with an automatic tracked lift (previous bytes preserved in $WORK/recovery)"
  LIFT_FORCED=true
  recover_lift_provenance || { echo "ERROR: tracked lift recovery failed; previous generated sources restored" >&2; exit 2; }
  REPRODUCED_MODULES=("${MODULES[@]}")
  build_ctx_pre
  if ! identity_check_provenance_status "$CTX_PRE"; then
    echo "-- provenance: refusing screenable boot publication: generated sources are isolated-unverified after a tracked relift" >&2
    exit 2
  fi
fi
DECISIONS="$STAGE/reuse.tsv"
identity_tool check-reuse --context "$CTX_PRE" --pointer "$POINTER" \
  --build-identity "$WORK/build-identity.json" --recovered "$RECOVERED" \
  --lift-flags "$LIFT_SIG_FILE" --boot-flags "$OBJ_BOOT/boot.flags" \
  --lift-obj-root "$OBJ_LIFT" --boot-obj-dir "$OBJ_BOOT" --script "$HERE/build_native_boot.sh" \
  >"$DECISIONS"
identity_parse_reuse_tsv "$DECISIONS"
if [[ "$RECOVERED" == 1 ]]; then echo "-- recovery: interrupted publication detected; existing markers are not reused"; fi
BOOT_SIG="$(identity_field "$CTX_PRE" compile_actions.boot_scoped.signature)"
LIFT_SIG="$(identity_field "$CTX_PRE" lift_action_base.signature)"

BOOT_OBJS=()
BOOT_COMPILED=()
BOOT_TASKS=()
mkdir -p "$STAGE/boot-tasks"
for src in "${BOOT_SRCS[@]}"; do
  name="$(basename "${src%.cpp}")"
  obj="$STAGE_OBJ_BOOT/$name.o"
  dep="$obj.d"
  if [[ "${DEC_BOOT_FRESH[$name]:-0}" == 1 ]]; then
    cp -p "$OBJ_BOOT/$name.o" "$obj"
    cp -p "$OBJ_BOOT/$name.o.d" "$dep"
    cp -p "$OBJ_BOOT/$name.o.identity.json" "$STAGE_OBJ_BOOT/$name.o.identity.json"
  else
    echo "-- boot: $name (${DEC_BOOT_REASON[$name]:-stale})"
    task="$STAGE/boot-tasks/$name.sh"
    nxrt_write_task_script "$task" "$CXX" "${FLAGS[@]}" "${DEFS[@]}" "${INCS[@]}" \
      -MMD -MP -MF "$dep" -c "$src" -o "$obj"
    BOOT_TASKS+=("$task")
    BOOT_COMPILED+=("$name")
  fi
  BOOT_OBJS+=("$obj")
done
if ((${#BOOT_TASKS[@]} > 0)); then
  if ! nxrt_run_task_scripts "$LIFT_JOBS_VALUE" "${BOOT_TASKS[@]}"; then
    echo "error: compiling boot sources failed; no link was attempted" >&2
    exit 2
  fi
fi
printf '%s\n' "$BOOT_SIG" >"$STAGE_OBJ_BOOT/boot.flags"

LIFT_ARCHIVES=()
mkdir -p "$STAGE/lift-tasks"
for m in "${MODULES[@]}"; do
  dir="$LIFT/$m"
  [[ -d "$dir" ]] || { echo "missing lift output: $dir" >&2; exit 2; }
  out="$STAGE_OBJ_LIFT/$m"
  archive="$STAGE_BUILD_LIFT/libxcx_$m.a"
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
      nxrt_write_failing_task_script "$task" "compile failed: $src" \
        "$CXX" "${FLAGS[@]}" -I"$RT/recomp/include" -I"$dir" -MMD -MP -MF "$dep" -c "$src" -o "$obj"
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
      echo "error: compiling lifted $m failed; the compiler error above names the source. No link was attempted." >&2
      echo "       If Clang reports an oversized translation unit, verify the installed lifter correction and the provenance of the generated module (patch_nxrecomp.py --check)." >&2
      exit 2
    fi
  fi
  for o in "$out"/*.o; do
    [[ -e "$o" ]] || continue
    base="$(basename "$o" .o)"
    [[ -f "$dir/$base.cpp" ]] || rm -f "$o"
  done
  if [[ "${DEC_MODULE_FRESH[$m]:-0}" == 1 && "${DEC_MODULE_ARCHIVE_FRESH[$m]:-0}" == 1 ]]; then
    cp -p "$BUILD/lift/libxcx_$m.a" "$archive"
  else
    mapfile -t objs < <(find "$out" -maxdepth 1 -name '*.o' -print | LC_ALL=C sort)
    ((${#objs[@]} > 0)) || { echo "ERROR: no lifted objects for $m" >&2; exit 2; }
    rm -f "$archive"
    ar rcs "$archive" "${objs[@]}"
  fi
  LIFT_ARCHIVES+=("$archive")
done
printf '%s\n' "$LIFT_SIG" >"$STAGE_INSTALL/work/native/obj/lift.flags"

RUNTIME_ARCHIVES=(
  "$RUNTIME_BUILD/libnxrt_gfx.a" "$RUNTIME_BUILD/libnxrt.a"
  "$RUNTIME_BUILD/libnxrt_imgui.a" "$RUNTIME_BUILD/libnxrt_volk.a"
  "$RUNTIME_BUILD/libnxrt_tiling.a" "$RUNTIME_BUILD/libnxrt_astc2bc7.a"
  "$RUNTIME_BUILD/libnxrt_zstd.a" "$RUNTIME_BUILD/_deps/sdl3-build/libSDL3.a"
)
NGX_ARCHIVE="$(ngx_sdk_dir)/lib/libnvsdk_ngx.a"
if [[ -f "$NGX_ARCHIVE" ]] && grep -q "NXRT_HAVE_NGX_LINUX=1" "$RUNTIME_BUILD/build.ninja"; then
  RUNTIME_ARCHIVES+=("$NGX_ARCHIVE")
fi
for a in "${RUNTIME_ARCHIVES[@]}"; do [[ -e "$a" ]] || { echo "missing: $a" >&2; exit 1; }; done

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

ARCHIVE_DIGESTS="$(sha256sum "${RUNTIME_ARCHIVES[@]}")"
echo "-- runtime archives (sha256):"
printf '%s\n' "$ARCHIVE_DIGESTS" | sed 's/^/   /'
verify_archives_unchanged() {
  if ! printf '%s\n' "$ARCHIVE_DIGESTS" | sha256sum --check --status; then
    echo "ERROR: a shared runtime archive changed during the link ($1); the manifest would not describe the linked libraries" >&2
    exit 2
  fi
}

echo "-- link $GAME/xcx_boot"
"$CXX" -o "$STAGE_OBJ" -no-pie -rdynamic -pthread \
  -Wl,-Map="$STAGE_MAP_FILE" \
  "${NXRT_HOST_MEDIA_LDFLAGS[@]}" \
  "${BOOT_OBJS[@]}" \
  -Wl,--start-group "${LIFT_ARCHIVES[@]}" "${RUNTIME_ARCHIVES[@]}" -Wl,--end-group \
  -lm -ldl -lopus -lvpx -lvorbis -logg -ldav1d
verify_archives_unchanged "between the freshness check and the link"

echo "-- manifest"
XCX_EXEFS_PATH="$GAME/build/exefs-patched"
mkdir -p "$STAGE_INSTALL/build/native" "$STAGE_INSTALL/work/native"
ln -sfn "$GAME/app" "$STAGE_INSTALL/app"
ln -sfn "$GAME/build/lift" "$STAGE_INSTALL/build/lift"
ln -sfn "$WORK/logs" "$STAGE_INSTALL/work/native/logs"
"$PY" "$HERE/write_native_manifest.py" --install "$STAGE_INSTALL" --exefs "$XCX_EXEFS_PATH" \
  --runtime-native "$RT" --upstream "$UP" --runtime-build "$RUNTIME_BUILD" --compiler "$CXX"
verify_archives_unchanged "between the link and the manifest write"

fill_common_identity_args
fill_module_archive_args "$STAGE_BUILD_LIFT"
CTX_FINAL="$STAGE/context-final.json"
FINAL_ARGS=("${ID_COMMON_ARGS[@]}" --out "$CTX_FINAL" --boot-obj-dir "$STAGE_OBJ_BOOT" --lift-obj-root "$STAGE_OBJ_LIFT")
for a in "${RUNTIME_ARCHIVES[@]}"; do FINAL_ARGS+=("--runtime-archive" "$a"); done
for m in "${MODULES[@]}"; do FINAL_ARGS+=("--lift-archive" "$STAGE_BUILD_LIFT/libxcx_$m.a"); done
FINAL_ARGS+=(--link-arg=-no-pie --link-arg=-rdynamic --link-arg=-pthread
  "--link-arg=-Wl,-Map=$STAGE_MAP_FILE" "--link-arg=-Wl,--start-group" "--link-arg=-Wl,--end-group"
  --link-arg=-lm --link-arg=-ldl --link-arg=-lopus --link-arg=-lvpx --link-arg=-lvorbis --link-arg=-logg --link-arg=-ldav1d)
FINAL_ARGS+=("--stage-map=$STAGE_INSTALL=$GAME")
FINAL_ARGS+=(--lifter-invoked true "--lifter-regenerated=$LIFTER_REGENERATED" "--lifter-forced=$LIFT_FORCED" "--lifter-before=$LIFT_BEFORE" "--lifter-after=$LIFT_AFTER")
for _m in "${REPRODUCED_MODULES[@]:-}"; do [[ -n "$_m" ]] && FINAL_ARGS+=(--reproduced-module "$_m"); done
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
    --archive "$STAGE_BUILD_LIFT/libxcx_$m.a" --out "$STAGE_OBJ_LIFT/$m/.generated-source"
done
PROVENANCE_PUBLISH=()
if [[ "$LIFTER_REGENERATED" == true || ! -f "$PROV_PATH" ]]; then
  PROV_STAGED="$STAGE_INSTALL/work/native/logs/lift-provenance.json"
  mkdir -p "$(dirname "$PROV_STAGED")"
  identity_tool write-provenance --context "$CTX_FINAL" --out "$PROV_STAGED"
  PROVENANCE_PUBLISH=(--file "$PROV_STAGED=$PROV_PATH")
fi
"$PY" -B "$RT/targets/shared/write_build_identity.py" --context "$CTX_FINAL" \
  --out "$STAGE_INSTALL/work/native/build-identity.json" \
  --state-out "$STAGE_INSTALL/work/native/obj/state.json" \
  --exe "$STAGE_OBJ" --boot-obj-dir "$STAGE_OBJ_BOOT" --lift-obj-root "$STAGE_OBJ_LIFT" \
  --manifest "$STAGE_INSTALL/build/native/install-manifest.json" --manifest-kind xcx
verify_archives_unchanged "between the link and the build-identity write"

identity_publish_generation "$JOURNAL" "$POINTER" "$STAGE_INSTALL/work/native/obj/state.json" \
  --file "$STAGE_OBJ=$GAME/xcx_boot" \
  --file "$STAGE_MAP_FILE=$BUILD/xcx_boot.map" \
  --file "$STAGE_INSTALL/build/native/install-manifest.json=$BUILD/install-manifest.json" \
  --file "$STAGE_INSTALL/work/native/build-identity.json=$WORK/build-identity.json" \
  --file "$STAGE_INSTALL/work/native/obj/lift.flags=$LIFT_SIG_FILE" \
  ${PROVENANCE_PUBLISH[@]+"${PROVENANCE_PUBLISH[@]}"} \
  --dir "$STAGE_OBJ_BOOT=$OBJ_BOOT" \
  --dir "$STAGE_OBJ_LIFT=$OBJ_LIFT" \
  --dir "$STAGE_BUILD_LIFT=$BUILD/lift"

echo "-- done"
file "$STAGE_OBJ"
