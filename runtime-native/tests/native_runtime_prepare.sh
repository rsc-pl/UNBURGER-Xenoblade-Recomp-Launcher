#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Prove that the shared native runtime preparation works from an empty build directory.
#
# The check creates a disposable build tree, runs the same preparation the title build scripts
# use, verifies every header and archive the boot link consumes, and compiles a translation unit
# against the generated headers. It then removes one archive and the recorded input fingerprint and
# proves that a second preparation restores them. The managed-tree classification check uses its own
# cache under the temporary directory, so nothing is written to the repository or to the real
# managed runtime build directory.
#
# Usage:
#   runtime-native/tests/native_runtime_prepare.sh
#   NXRT_DEPS_DIR=/path/to/deps runtime-native/tests/native_runtime_prepare.sh   # offline reuse
#
# The pinned dependency archives are fetched into the normal dependency cache (`NXRT_DEPS_DIR`,
# default `$XDG_CACHE_HOME/nxrt/deps` or `$HOME/.cache/nxrt/deps`), so a second run reuses them.
# Network access is used only when that cache is empty; CMake verifies each SHA-256.
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." >/dev/null 2>&1 && pwd -P)"
RT="$ROOT/runtime-native"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/nxrt-prepare-test.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT INT TERM

export NXRT_GFX_BUILD="$WORK/build"

# shellcheck source=../targets/shared/prepare_runtime_build.sh
source "$RT/targets/shared/prepare_runtime_build.sh"
# shellcheck source=../targets/shared/runtime_freshness.sh
source "$RT/targets/shared/runtime_freshness.sh"

# The freshness contract reads these two variables; the boot scripts set them from the same
# resolver before they call the preparation.
RUNTIME_BUILD="$NXRT_GFX_BUILD"
INPUT_FP_FILE="$RUNTIME_BUILD/.nxrt-inputs.fingerprint"

# A launcher may pin the managed directory in NXRT_GFX_BUILD. A cache configured for another
# source tree is still replaceable then; a genuinely explicit directory is not touched.
echo "-- classifying a pinned managed tree and an explicit tree"
(
  export XDG_CACHE_HOME="$WORK/cache"
  export NXRT_GFX_BUILD="$(managed_runtime_build_dir)"
  mkdir -p "$NXRT_GFX_BUILD"
  printf 'CMAKE_HOME_DIRECTORY:INTERNAL=/elsewhere/runtime-native\n' >"$NXRT_GFX_BUILD/CMakeCache.txt"
  touch "$NXRT_GFX_BUILD/stale-marker"
  runtime_reset_invalid_tree "$NXRT_GFX_BUILD"
  [[ ! -e "$NXRT_GFX_BUILD/stale-marker" ]] || { echo "a pinned managed tree was not replaced" >&2; exit 1; }
)
explicit="$WORK/explicit"
mkdir -p "$explicit"
touch "$explicit/dev-marker"
if NXRT_GFX_BUILD="$explicit" runtime_reset_invalid_tree "$explicit" 2>/dev/null; then
  echo "an explicit tree was replaced" >&2
  exit 1
fi
[[ -e "$explicit/dev-marker" ]] || { echo "an explicit tree was deleted" >&2; exit 1; }

echo "-- preparing an empty runtime build tree"
prepare_runtime_build

echo "-- verifying the headers and archives the boot link consumes"
while IFS= read -r file; do
  [[ -f "$NXRT_GFX_BUILD/$file" ]] || { echo "missing $file" >&2; exit 1; }
done < <(runtime_header_paths)
while IFS= read -r file; do
  [[ -f "$NXRT_GFX_BUILD/$file" ]] || { echo "missing $file" >&2; exit 1; }
done < <(runtime_archive_list)

echo "-- compiling a probe against the prepared headers"
cat >"$WORK/probe.cpp" <<'CPP'
#include <SDL3/SDL.h>
#include <volk.h>
#include <vulkan/vulkan.h>
#include <vk_mem_alloc.h>
#include <imgui.h>
#include <zstd.h>
int main() { return SDL_GetVersion() == 0 ? 1 : 0; }
CPP
c++ -std=c++20 -fsyntax-only \
  -I"$NXRT_GFX_BUILD/_deps/sdl3-src/include" \
  -I"$NXRT_GFX_BUILD/_deps/sdl3-build/include-revision" \
  -I"$NXRT_GFX_BUILD/_deps/volk-src" \
  -I"$NXRT_GFX_BUILD/_deps/vulkan_headers-src/include" \
  -I"$NXRT_GFX_BUILD/_deps/vma-src/include" \
  -I"$NXRT_GFX_BUILD/_deps/imgui-src" \
  -I"$NXRT_GFX_BUILD/_deps/zstd-src/lib" \
  "$WORK/probe.cpp"

echo "-- recovering a missing archive and fingerprint"
rm -f "$NXRT_GFX_BUILD/libnxrt_zstd.a" "$NXRT_GFX_BUILD/.nxrt-inputs.fingerprint"
prepare_runtime_build
[[ -f "$NXRT_GFX_BUILD/libnxrt_zstd.a" ]] || { echo "libnxrt_zstd.a was not rebuilt" >&2; exit 1; }
[[ -f "$NXRT_GFX_BUILD/.nxrt-inputs.fingerprint" ]] || { echo "input fingerprint was not recorded" >&2; exit 1; }

echo "PASS: native runtime preparation"
