# SPDX-License-Identifier: GPL-3.0-or-later
# Shared preparation of the native runtime build tree used by both title adapters.
#
# Both `build_native_boot.sh` targets source this file. It resolves one build directory, configures
# it with the maintained CMake project when needed, builds the production graphics runtime and
# proves that every header and archive the boot scripts include or link exists. The result is the
# same tree the freshness contract and the Rust launcher resolve.
#
# The caller sets RT to the runtime-native directory. The caller may set NXRT_GFX_BUILD to an
# explicit build directory; otherwise the managed per-user cache is used. A value that names the
# managed directory itself is still managed, so an invalid cache there can be replaced.
#
# The preparation is serialised by an advisory lock in the build directory. A second Setup waits
# for the first to finish instead of racing it. The lock is released before the caller takes the
# link lock, so the ordering is prepare -> link and cannot deadlock.

# The managed location, shared by the source tree and a packaged launcher. Kept outside the public
# tree so a read-only package can still build.
managed_runtime_build_dir() {
  local cache
  if [[ -n "${XDG_CACHE_HOME:-}" ]]; then
    cache="$XDG_CACHE_HOME"
  elif [[ -n "${HOME:-}" ]]; then
    cache="$HOME/.cache"
  else
    echo "cannot choose a runtime build directory: HOME and XDG_CACHE_HOME are unset" >&2
    return 2
  fi
  printf '%s/xenoblade-launcher/runtime-build\n' "$cache"
}

# The effective directory. An explicit NXRT_GFX_BUILD always wins; it is the documented developer
# override and is never guessed from the current working directory.
runtime_build_dir() {
  if [[ -n "${NXRT_GFX_BUILD:-}" ]]; then
    printf '%s\n' "$NXRT_GFX_BUILD"
  else
    managed_runtime_build_dir
  fi
}

# The NGX SDK directory. The launcher installs the official SDK into the same managed cache so a
# read-only package can rebuild the runtime; NXRT_NGX_SDK_DIR points at a local copy instead.
managed_ngx_sdk_dir() {
  local cache
  if [[ -n "${XDG_CACHE_HOME:-}" ]]; then
    cache="$XDG_CACHE_HOME"
  elif [[ -n "${HOME:-}" ]]; then
    cache="$HOME/.cache"
  else
    return 1
  fi
  printf '%s/xenoblade-launcher/ngx-sdk\n' "$cache"
}

ngx_sdk_dir() {
  if [[ -n "${NXRT_NGX_SDK_DIR:-}" ]]; then
    printf '%s\n' "$NXRT_NGX_SDK_DIR"
  else
    managed_ngx_sdk_dir || true
  fi
}

ngx_sdk_present() {
  local dir="$1"
  [[ -n "$dir" && -f "$dir/include/nvsdk_ngx_vk.h" && -f "$dir/lib/libnvsdk_ngx.a" ]]
}

runtime_archive_list() {
  printf '%s\n' \
    libnxrt_gfx.a libnxrt.a libnxrt_imgui.a libnxrt_volk.a libnxrt_tiling.a \
    libnxrt_astc2bc7.a libnxrt_zstd.a _deps/sdl3-build/libSDL3.a
}

runtime_header_paths() {
  printf '%s\n' \
    "_deps/sdl3-src/include/SDL3/SDL.h" \
    "_deps/sdl3-build/include-revision/SDL3/SDL_revision.h" \
    "_deps/volk-src/volk.h" \
    "_deps/vulkan_headers-src/include/vulkan/vulkan.h" \
    "_deps/vma-src/include/vk_mem_alloc.h" \
    "_deps/imgui-src/imgui.h" \
    "_deps/imgui-src/backends/imgui_impl_vulkan.h" \
    "_deps/zstd-src/lib/zstd.h"
}

runtime_cache_matches() {
  local build="$1" cache="$build/CMakeCache.txt"
  [[ -f "$cache" ]] || return 1
  local home gen
  home="$(sed -n 's/^CMAKE_HOME_DIRECTORY:INTERNAL=//p' "$cache" | head -n1)"
  gen="$(sed -n 's/^CMAKE_GENERATOR:INTERNAL=//p' "$cache" | head -n1)"
  [[ "$home" == "$RT" ]] || return 1
  [[ "$gen" == "Ninja" ]] || return 1
  grep -q '^NXRT_BUILD_GFX:BOOL=ON$' "$cache" || return 1
  return 0
}

runtime_prereqs() {
  local missing=() tool
  for tool in cmake ninja cc; do
    command -v "$tool" >/dev/null 2>&1 || missing+=("$tool")
  done
  tool="${CXX:-clang++}"
  command -v "$tool" >/dev/null 2>&1 || missing+=("$tool")
  if ((${#missing[@]})); then
    printf 'missing host tool(s): %s\n' "${missing[*]}" >&2
    printf 'install CMake, Ninja and a C/C++ compiler, then run Setup again\n' >&2
    return 2
  fi
  if command -v pkg-config >/dev/null 2>&1; then
    local lib
    for lib in opus vpx vorbis ogg dav1d; do
      if ! pkg-config --exists "$lib"; then
        missing+=("$lib (pkg-config)")
      fi
    done
  else
    missing+=("pkg-config")
  fi
  if ((${#missing[@]})); then
    printf 'missing development package(s): %s\n' "${missing[*]}" >&2
    printf 'install the dev packages (for example libopus-dev libvpx-dev libvorbis-dev libdav1d-dev) and run Setup again\n' >&2
    return 2
  fi
  return 0
}

# Remove a managed tree whose cache names a different source or generator. An explicit developer
# directory is never deleted: report it and let the user decide. The managed directory stays
# managed even when `NXRT_GFX_BUILD` names it: a caller that pins the default must not turn a
# recoverable cache mismatch into a hard failure.
runtime_reset_invalid_tree() {
  local build="$1" managed="" managed_abs="" build_abs=""
  managed="$(managed_runtime_build_dir)" || managed=""
  if [[ -n "${NXRT_GFX_BUILD:-}" ]]; then
    if [[ -n "$managed" ]]; then
      managed_abs="$(cd "$managed" 2>/dev/null && pwd -P)" || managed_abs=""
      build_abs="$(cd "$build" 2>/dev/null && pwd -P)" || build_abs=""
    fi
    if [[ -z "$managed_abs" || "$build_abs" != "$managed_abs" ]]; then
      echo "ERROR: $build is not a usable CMake tree for $RT (wrong source directory, generator or options)" >&2
      echo "ERROR: remove or reconfigure that explicit NXRT_GFX_BUILD directory, or unset it to use the managed cache" >&2
      return 2
    fi
  fi
  echo "-- runtime: replacing the managed build tree (its CMake cache no longer matches $RT)"
  # Keep the lock file so a waiting Setup still waits on the same inode.
  find "$build" -mindepth 1 -maxdepth 1 ! -name '.nxrt-prepare.lock' -exec rm -rf -- {} +
}

runtime_configure() {
  local build="$1"
  local -a args=(
    -S "$RT" -B "$build" -G Ninja
    -DCMAKE_BUILD_TYPE=Release
    -DNXRT_BUILD_GFX=ON
    -DNXRT_BUILD_TESTS=OFF
    -DNXRT_BUILD_GAMES=OFF
    -DNXRT_ASTC2BC7=ON
    -DNXRT_DAV1D=ON
  )
  if [[ -n "${NXRT_DEPS_DIR:-}" ]]; then
    args+=(-DNXRT_DEPS_DIR="$NXRT_DEPS_DIR")
  fi
  if [[ -n "${CC:-}" ]]; then args+=(-DCMAKE_C_COMPILER="$CC"); fi
  if [[ -n "${CXX:-}" ]]; then args+=(-DCMAKE_CXX_COMPILER="$CXX"); fi
  args+=(-DNXRT_NGX_SDK_DIR="$(ngx_sdk_dir)")
  echo "-- runtime: configure $build"
  cmake "${args[@]}"
}

runtime_verify_outputs() {
  local build="$1" missing=() f
  while IFS= read -r f; do
    [[ -f "$build/$f" ]] || missing+=("$f")
  done < <(runtime_header_paths)
  while IFS= read -r f; do
    [[ -f "$build/$f" ]] || missing+=("$f")
  done < <(runtime_archive_list)
  if ((${#missing[@]})); then
    printf 'runtime preparation did not produce:\n' >&2
    printf '   %s\n' "${missing[@]}" >&2
    return 2
  fi
}

# Configure if the tree is absent or invalid, then build. A valid tree is left to Ninja, whose
# dependency graph decides what is actually stale; a no-op build reuses every archive.
prepare_runtime_build() {
  runtime_prereqs || return 2
  local build
  build="$(runtime_build_dir)" || return 2
  mkdir -p "$build"

  local lock="$build/.nxrt-prepare.lock"
  if ! exec 8>>"$lock"; then
    echo "cannot create the runtime preparation lock $lock" >&2
    return 2
  fi
  if ! flock -w "${NXRT_PREPARE_LOCK_WAIT:-3600}" 8; then
    echo "timed out waiting for the runtime preparation lock $lock (another Setup is preparing the runtime)" >&2
    return 2
  fi

  # A runtime that gains or loses the NGX SDK must be configured again, or CMake would keep the
  # old compile definitions and the capability change would never reach the archive. A game is
  # not re-lifted: only the runtime archives and the executable link change. The marker is
  # written after the configure, so an interrupted build stays detectable.
  local ngx_dir ngx_now ngx_recorded
  ngx_dir="$(ngx_sdk_dir)"
  if ngx_sdk_present "$ngx_dir"; then ngx_now="$ngx_dir"; else ngx_now="-"; fi
  ngx_recorded="$(cat "$build/.nxrt-ngx-sdk" 2>/dev/null || true)"
  # A tree with no marker and no SDK was built the same way the default configuration builds
  # it, so it does not need a one-time reconfigure. An SDK path that appears or disappears is a
  # real capability change and always reconfigures, and so is a build.ninja that disagrees with
  # the current availability (a tree configured by hand, or one whose marker was lost).
  local ngx_changed=0 ngx_configured=0
  if [[ "$ngx_now" != "$ngx_recorded" ]]; then ngx_changed=1; fi
  local ngx_built=0 ngx_expected=0
  if grep -q "NXRT_HAVE_NGX_LINUX=1" "$build/build.ninja" 2>/dev/null; then ngx_built=1; fi
  if [[ "$ngx_now" != "-" ]]; then ngx_expected=1; fi
  if [[ "$ngx_built" != "$ngx_expected" ]]; then ngx_changed=1; fi

  if ! runtime_cache_matches "$build"; then
    if [[ -f "$build/CMakeCache.txt" ]]; then
      runtime_reset_invalid_tree "$build" || { exec 8>&-; return 2; }
    fi
    runtime_configure "$build" || { exec 8>&-; return 2; }
    ngx_configured=1
  elif [[ "$ngx_changed" == 1 && ( -n "$ngx_recorded" || "$ngx_now" != "-" || "$ngx_built" != "$ngx_expected" ) ]]; then
    echo "-- runtime: NGX SDK availability changed ($ngx_now); reconfiguring"
    runtime_configure "$build" || { exec 8>&-; return 2; }
    ngx_configured=1
  fi
  if [[ "$ngx_changed" == 1 || "$ngx_configured" == 1 ]]; then
    printf '%s\n' "$ngx_now" >"$build/.nxrt-ngx-sdk" || {
      echo "cannot record the NGX SDK state in $build/.nxrt-ngx-sdk" >&2
      exec 8>&-; return 2
    }
  fi

  echo "-- runtime: build production archives in $build"
  cmake --build "$build" --target nxrt_gfx nxrt -- -j "${NXRT_BUILD_JOBS:-8}" \
    || { exec 8>&-; return 2; }
  runtime_verify_outputs "$build" || { exec 8>&-; return 2; }

  # Judge freshness against Ninja's dependency graph after the build. The recorded input-set
  # fingerprint is not consulted here: a tree that was just configured has no record yet, and a
  # build that regenerated its graph has just described the current set. A stale object or archive
  # after the build is a real failure. The fingerprint is recorded only once the graph is clean, so
  # the later link-side check compares against what this build actually verified.
  if declare -F runtime_input_stale >/dev/null 2>&1; then
    local stale
    stale="$(runtime_input_stale)"
    if [[ -n "$stale" ]]; then
      echo "ERROR: the runtime build is still stale after building:" >&2
      printf '%s\n' "$stale" | sed 's/^/   /' >&2
      exec 8>&-; return 2
    fi
    printf '%s\n' "$(runtime_input_fingerprint)" >"$build/.nxrt-inputs.fingerprint" || {
      echo "cannot record the runtime input set in $build/.nxrt-inputs.fingerprint" >&2
      exec 8>&-; return 2
    }
  fi
  exec 8>&-
  echo "-- runtime: ready ($build)"
  return 0
}
